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
}

impl Assets {
    pub fn new() -> Self {
        let config = ureq::Agent::config_builder()
            .timeout_resolve(Some(STALL))
            .timeout_connect(Some(STALL))
            .timeout_per_read(Some(STALL))
            .timeout_per_write(Some(STALL))
            .build();
        Self {
            agent: config.into(),
            cache: Mutex::new(HashMap::new()),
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
        match url.scheme() {
            "file" => Some(Asset {
                url: url.clone(),
                bytes: read_whole(std::fs::File::open(url.to_file_path().ok()?).ok()?)?,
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
