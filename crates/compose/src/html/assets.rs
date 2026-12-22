//! Document asset URLs, redirects, and local/HTTP/data reads. An HTTP asset is streamed
//! to a temporary file, so only the disk bounds it; an asset is read into memory when the
//! memory available holds it. One that cannot be read is left out of the page.

use std::collections::HashMap;
use std::io::{Read, Seek};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ureq::ResponseExt;
use url::Url;

/// How long a fetch may go without progress before it fails: resolving the host,
/// connecting, and each read or write of the connection must finish within it. A fetch
/// that keeps receiving bytes runs as long as it takes.
const STALL: Duration = Duration::from_secs(30);

pub struct Asset {
    pub url: Url,
    pub bytes: Vec<u8>,
}

pub struct Assets {
    agent: ureq::Agent,
    cache: Mutex<HashMap<Url, Option<Arc<Asset>>>>,
    /// Only `data:` URIs are read: images inside a document package name nothing else
    /// that may be fetched.
    offline: bool,
}

impl Assets {
    pub fn new() -> Self {
        Self::with_stall(STALL)
    }

    /// Assets that read `data:` URIs only.
    pub fn offline() -> Self {
        Self {
            offline: true,
            ..Self::new()
        }
    }

    /// Assets fetched with `stall` as the window a fetch may go without progress.
    fn with_stall(stall: Duration) -> Self {
        let config = ureq::Agent::config_builder()
            .timeout_resolve(Some(stall))
            .timeout_connect(Some(stall))
            .timeout_per_read(Some(stall))
            .timeout_per_write(Some(stall))
            .build();
        Self {
            agent: config.into(),
            cache: Mutex::new(HashMap::new()),
            offline: false,
        }
    }

    pub fn fetch(&self, base: &Url, reference: &str) -> Option<Arc<Asset>> {
        let mut url = base.join(reference.trim()).ok()?;
        url.set_fragment(None);
        if let Some(found) = self.cache.lock().ok()?.get(&url) {
            return found.clone();
        }
        let asset = self.read(&url).map(Arc::new);
        self.cache.lock().ok()?.insert(url, asset.clone());
        asset
    }

    fn read(&self, url: &Url) -> Option<Asset> {
        if self.offline && url.scheme() != "data" {
            return None;
        }
        match url.scheme() {
            "file" => Some(Asset {
                url: url.clone(),
                bytes: pdf_host::file::read(&url.to_file_path().ok()?).ok()?,
            }),
            "http" | "https" => {
                let mut response = self.agent.get(url.as_str()).call().ok()?;
                let final_url = Url::parse(&response.get_uri().to_string()).ok()?;
                let mut file = tempfile::tempfile().ok()?;
                std::io::copy(&mut response.body_mut().as_reader(), &mut file).ok()?;
                file.rewind().ok()?;
                Some(Asset {
                    url: final_url,
                    bytes: read_whole(file)?,
                })
            }
            "data" => super::image::decode_data_uri(url.as_str()).map(|bytes| Asset {
                url: url.clone(),
                bytes,
            }),
            _ => None,
        }
    }
}

/// The bytes of `file`, when the memory available holds them.
fn read_whole(mut file: std::fs::File) -> Option<Vec<u8>> {
    let size = file.metadata().ok()?.len();
    pdf_host::memory::check(size).ok()?;
    let mut bytes = Vec::with_capacity(usize::try_from(size).ok()?);
    file.read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use goat_fixtures::trickle_server;
    use url::Url;

    use super::Assets;

    #[test]
    fn a_device_a_file_url_names_is_left_out_without_being_read() {
        // /dev/zero has no length and no end: reading it used to fill memory.
        let assets = Assets::new();
        let base = Url::parse("file:///private/var/tmp/page.html").expect("base");
        assert!(assets.fetch(&base, "file:///dev/zero").is_none());
    }

    const HEAD: &str = "HTTP/1.1 200 OK\r\nContent-Length: 200\r\nConnection: close\r\n\r\n";

    fn fetch(assets: &Assets, url: &str) -> Option<usize> {
        let base = Url::parse(url).expect("server URL");
        assets.fetch(&base, url).map(|asset| asset.bytes.len())
    }

    #[test]
    fn an_asset_that_goes_silent_is_left_out_after_the_stall_window() {
        // Ten bytes of two hundred, then silence: the read waits one window and gives up.
        let mut first = HEAD.as_bytes().to_vec();
        first.extend_from_slice(&[7; 10]);
        let url = trickle_server(vec![(Duration::ZERO, first)]);
        let started = Instant::now();
        assert_eq!(
            fetch(&Assets::with_stall(Duration::from_millis(200)), &url),
            None
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn an_asset_that_keeps_arriving_is_fetched_past_the_stall_window() {
        // Ten bytes every 100 ms for two seconds, four times the 500 ms window.
        let mut chunks = vec![(Duration::ZERO, HEAD.as_bytes().to_vec())];
        chunks.extend((0..20).map(|_| (Duration::from_millis(100), vec![7; 10])));
        let url = trickle_server(chunks);
        assert_eq!(
            fetch(&Assets::with_stall(Duration::from_millis(500)), &url),
            Some(200)
        );
    }
}
