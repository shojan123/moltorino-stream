use std::collections::HashMap;
use std::io::Read;
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// Custom DNS resolver that strongly prefers IPv4 over IPv6 (with a 45s cache).
/// Prevents 4-32s CloudFront / Twitch CDN IPv6 SYN blackholes while keeping IPv6 as fallback.
struct Ipv4FirstResolver {
    cache: Mutex<HashMap<String, (Instant, Vec<SocketAddr>)>>,
}

impl Ipv4FirstResolver {
    fn new() -> Self {
        Self {
            cache: Mutex::new(HashMap::new()),
        }
    }
}

impl ureq::Resolver for Ipv4FirstResolver {
    fn resolve(&self, netloc: &str) -> std::io::Result<Vec<SocketAddr>> {
        if let Ok(guard) = self.cache.lock() {
            if let Some((ts, addrs)) = guard.get(netloc) {
                if ts.elapsed() < Duration::from_secs(45) && !addrs.is_empty() {
                    return Ok(addrs.clone());
                }
            }
        }

        let mut v4 = Vec::new();
        let mut v6 = Vec::new();
        for addr in netloc.to_socket_addrs()? {
            if addr.is_ipv4() {
                v4.push(addr);
            } else {
                v6.push(addr);
            }
        }
        v4.extend(v6);

        if !v4.is_empty() {
            if let Ok(mut guard) = self.cache.lock() {
                if guard.len() > 128 {
                    guard.clear();
                }
                guard.insert(netloc.to_string(), (Instant::now(), v4.clone()));
            }
        }
        Ok(v4)
    }
}

pub struct HttpClient {
    agent: ureq::Agent,
}

static SHARED_HTTP: OnceLock<Result<HttpClient, String>> = OnceLock::new();

impl HttpClient {
    pub fn shared() -> Result<&'static Self, String> {
        let res = SHARED_HTTP.get_or_init(Self::new);
        match res {
            Ok(c) => Ok(c),
            Err(e) => Err(e.clone()),
        }
    }

    pub fn new() -> Result<Self, String> {
        let tls = native_tls::TlsConnector::new()
            .map_err(|e| format!("TLS init failed: {e}"))?;
        let agent = ureq::AgentBuilder::new()
            .resolver(Ipv4FirstResolver::new())
            .tls_connector(Arc::new(tls))
            .user_agent(USER_AGENT)
            .timeout_connect(Duration::from_millis(5000))
            .timeout_read(Duration::from_millis(8000))
            .timeout_write(Duration::from_millis(5000))
            .max_idle_connections_per_host(16)
            .build();
        Ok(Self { agent })
    }

    pub fn get_text(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        stop: &AtomicBool,
    ) -> Result<(u32, String), String> {
        if stop.load(Ordering::Relaxed) {
            return Err("stopped".to_string());
        }
        let mut req = self.agent.get(url);
        for (k, v) in headers {
            req = req.set(k, v);
        }
        match req.call() {
            Ok(resp) => {
                let status = resp.status() as u32;
                let text = resp
                    .into_string()
                    .map_err(|e| format!("HTTP read error: {e}"))?;
                Ok((status, text))
            }
            Err(ureq::Error::Status(code, resp)) => {
                let text = resp.into_string().unwrap_or_default();
                Ok((code as u32, text))
            }
            Err(ureq::Error::Transport(t)) => Err(format!("HTTP transport error: {t}")),
        }
    }

    pub fn get_bytes_capped(
        &self,
        url: &str,
        max_bytes: usize,
        stop: &AtomicBool,
    ) -> Result<(u32, Vec<u8>), String> {
        if stop.load(Ordering::Relaxed) {
            return Err("stopped".to_string());
        }
        match self.agent.get(url).call() {
            Ok(resp) => {
                let status = resp.status() as u32;
                let mut buf = Vec::with_capacity(8192);
                let mut reader = std::io::Read::take(resp.into_reader(), max_bytes as u64);
                std::io::Read::read_to_end(&mut reader, &mut buf)
                    .map_err(|e| format!("HTTP bytes read error: {e}"))?;
                Ok((status, buf))
            }
            Err(ureq::Error::Status(code, _)) => Ok((code as u32, Vec::new())),
            Err(ureq::Error::Transport(t)) => Err(format!("HTTP transport error: {t}")),
        }
    }

    pub fn request_json(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&str>,
        stop: &AtomicBool,
    ) -> Result<(u32, String), String> {
        if stop.load(Ordering::Relaxed) {
            return Err("stopped".to_string());
        }
        let mut req = self.agent.request(method, url);
        for (k, v) in headers {
            req = req.set(k, v);
        }
        let res = match body {
            Some(b) => req.send_string(b),
            None => req.call(),
        };
        match res {
            Ok(resp) => {
                let status = resp.status() as u32;
                let text = resp
                    .into_string()
                    .map_err(|e| format!("HTTP read error: {e}"))?;
                Ok((status, text))
            }
            Err(ureq::Error::Status(code, resp)) => {
                let text = resp.into_string().unwrap_or_default();
                Ok((code as u32, text))
            }
            Err(ureq::Error::Transport(t)) => Err(format!("HTTP transport error: {t}")),
        }
    }

    pub fn post_json(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: &str,
        stop: &AtomicBool,
    ) -> Result<(u32, String), String> {
        self.request_json("POST", url, headers, Some(body), stop)
    }

    /// Streams response bytes directly to `on_chunk` ONLY on HTTP 2xx status.
    pub fn stream_get<F>(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        stop: &AtomicBool,
        mut on_chunk: F,
    ) -> Result<u32, String>
    where
        F: FnMut(&[u8]) -> bool,
    {
        if stop.load(Ordering::Relaxed) {
            return Err("stopped".to_string());
        }
        let mut req = self.agent.get(url);
        for (k, v) in headers {
            req = req.set(k, v);
        }
        let resp = match req.call() {
            Ok(r) => r,
            Err(ureq::Error::Status(code, _)) => return Ok(code as u32),
            Err(ureq::Error::Transport(t)) => return Err(format!("HTTP transport error: {t}")),
        };
        let status = resp.status() as u32;
        if !(200..=299).contains(&status) {
            return Ok(status);
        }

        let mut reader = resp.into_reader();
        let mut buf = [0u8; 32 * 1024];
        loop {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if !on_chunk(&buf[..n]) {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("Stream read error: {e}")),
            }
        }
        Ok(status)
    }
}

pub fn resolve_url(base: &str, rel: &str) -> String {
    let r = rel.trim();
    if r.starts_with("http://") || r.starts_with("https://") {
        return r.to_string();
    }
    if let Some(scheme_end) = base.find("://") {
        let after_scheme = &base[scheme_end + 3..];
        let origin_end = after_scheme
            .find('/')
            .map(|i| scheme_end + 3 + i)
            .unwrap_or(base.len());
        let origin = &base[..origin_end];
        if r.starts_with('/') {
            return format!("{origin}{r}");
        }
        let base_no_q = base.split(['?', '#']).next().unwrap_or(base);
        if let Some(slash) = base_no_q.rfind('/') {
            if slash >= origin_end {
                return format!("{}/{r}", &base_no_q[..slash]);
            }
        }
        return format!("{origin}/{r}");
    }
    r.to_string()
}

pub fn percent_encode(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len() + input.len() / 2);
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                out.push('%');
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0F) as usize] as char);
            }
        }
    }
    out
}

/// Resolves `host:port` preferring IPv4 first (used by IRC TLS & WebSockets).
pub fn resolve_ipv4_first(host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
    let mut v4 = Vec::new();
    let mut v6 = Vec::new();
    for addr in (host, port).to_socket_addrs()? {
        if addr.is_ipv4() {
            v4.push(addr);
        } else {
            v6.push(addr);
        }
    }
    v4.extend(v6);
    Ok(v4)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_url_variants() {
        let base = "https://cdn.example.com/hls/live/index.m3u8?sig=abc";
        assert_eq!(
            resolve_url(base, "https://other.com/x.ts"),
            "https://other.com/x.ts"
        );
        assert_eq!(
            resolve_url(base, "/root/seg.ts"),
            "https://cdn.example.com/root/seg.ts"
        );
        assert_eq!(
            resolve_url(base, "seg1.ts"),
            "https://cdn.example.com/hls/live/seg1.ts"
        );
    }

    #[test]
    fn percent_encode_preserves_unreserved() {
        assert_eq!(percent_encode("abc_123-ok.v~"), "abc_123-ok.v~");
        assert_eq!(percent_encode("a b+c&d=1"), "a%20b%2Bc%26d%3D1");
    }
}
