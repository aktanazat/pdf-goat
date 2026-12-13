//! The network boundary of `security sign --tsa`/`--ltv` and `security verify --online`:
//! one HTTP(S) agent whose timeout bounds every request. Each request is announced on stderr
//! as it starts, so a chain that keeps fetching shows its progress. An answer is streamed to
//! a temporary file, so only the disk bounds it, and read into memory when the memory
//! available holds it.

use std::io::{Read, Seek};
use std::time::Duration;

pub struct Http {
    agent: ureq::Agent,
}

impl Http {
    pub fn new(timeout: Duration) -> Http {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(timeout))
            .build()
            .into();
        Http { agent }
    }

    /// The body of the answer to `body` POSTed as `content_type`.
    pub fn post(&self, url: &str, content_type: &str, body: &[u8]) -> Result<Vec<u8>, String> {
        eprintln!("pdf-goat: asking {url}");
        let mut response = self
            .agent
            .post(url)
            .header("Content-Type", content_type)
            .send(body)
            .map_err(|e| format!("{url}: {e}"))?;
        read_body(url, response.body_mut().as_reader())
    }

    /// The body of the answer to a GET of `url`.
    pub fn get(&self, url: &str) -> Result<Vec<u8>, String> {
        eprintln!("pdf-goat: fetching {url}");
        let mut response = self
            .agent
            .get(url)
            .call()
            .map_err(|e| format!("{url}: {e}"))?;
        read_body(url, response.body_mut().as_reader())
    }
}

/// The whole of `body`, through a temporary file: a full disk or an answer bigger than the
/// memory available fails, saying so.
fn read_body(url: &str, mut body: impl Read) -> Result<Vec<u8>, String> {
    let mut file = tempfile::tempfile()
        .map_err(|e| format!("{url}: no temporary file for the answer: {e}"))?;
    let size = std::io::copy(&mut body, &mut file).map_err(|e| format!("{url}: {e}"))?;
    pdf_host::memory::check(size).map_err(|shortfall| format!("{url}: the answer {shortfall}"))?;
    file.rewind().map_err(|e| format!("{url}: {e}"))?;
    let mut bytes = Vec::with_capacity(usize::try_from(size).unwrap_or(usize::MAX));
    file.read_to_end(&mut bytes)
        .map_err(|e| format!("{url}: {e}"))?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::Duration;

    use super::Http;

    #[test]
    fn an_answer_bigger_than_thirty_two_mebibytes_is_read_whole() {
        // Forty mebibytes: more than an answer used to be cut at.
        let listener = TcpListener::bind("127.0.0.1:0").expect("listen");
        let address = listener.local_addr().expect("address");
        let size = 40 << 20;
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut request = [0u8; 4096];
            let _ = stream.read(&mut request);
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n"
            )
            .expect("head");
            let chunk = vec![7u8; 1 << 20];
            for _ in 0..40 {
                stream.write_all(&chunk).expect("body");
            }
        });
        let body = Http::new(Duration::from_secs(120))
            .get(&format!("http://{address}/"))
            .expect("answer");
        server.join().expect("server");
        assert_eq!(body.len(), size);
        assert!(body.iter().all(|&byte| byte == 7));
    }
}
