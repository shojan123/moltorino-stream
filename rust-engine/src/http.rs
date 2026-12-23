use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::os::windows::io::AsRawHandle;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    CloseHandle, DuplicateHandle, DUPLICATE_SAME_ACCESS, HANDLE,
};
use windows::Win32::System::IO::CancelSynchronousIo;
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, TerminateProcess,
};

const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

thread_local! {
    static CURRENT_CANCEL_TOKEN: RefCell<Option<Arc<CancelToken>>> = const { RefCell::new(None) };
}

fn current_cancel_token() -> Option<Arc<CancelToken>> {
    CURRENT_CANCEL_TOKEN.with(|slot| slot.borrow().clone())
}

fn is_stopped_or_cancelled(stop: &AtomicBool) -> bool {
    stop.load(Ordering::Relaxed)
        || current_cancel_token()
            .map(|t| t.is_cancelled())
            .unwrap_or(false)
}

struct OwnedWinHandle(HANDLE);
unsafe impl Send for OwnedWinHandle {}
unsafe impl Sync for OwnedWinHandle {}

impl Drop for OwnedWinHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Shared cancellation handle that can immediately abort blocking TCP/TLS socket I/O
/// (via `TcpStream::shutdown(Shutdown::Both)`), interrupt synchronous I/O (`CancelSynchronousIo`),
/// and forcefully terminate an entire child process tree (via Windows Job Object
/// `TerminateJobObject` + `TerminateProcess`).
pub struct CancelToken {
    cancelled: AtomicBool,
    worker_thread: Mutex<Option<OwnedWinHandle>>,
    active_socket: Mutex<Option<TcpStream>>,
    active_child: Mutex<Option<OwnedWinHandle>>,
    active_child_job: Mutex<Option<OwnedWinHandle>>,
}

impl CancelToken {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            cancelled: AtomicBool::new(false),
            worker_thread: Mutex::new(None),
            active_socket: Mutex::new(None),
            active_child: Mutex::new(None),
            active_child_job: Mutex::new(None),
        })
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// Registers the current thread so `cancel()` / `cancel_io()` can abort pending I/O
    /// (both tracked TCP/TLS sockets and synchronous I/O on this thread).
    pub fn register_current_thread(self: &Arc<Self>) -> ThreadCancelGuard {
        let dup = unsafe {
            let proc = GetCurrentProcess();
            let cur = GetCurrentThread();
            let mut out = HANDLE::default();
            if DuplicateHandle(proc, cur, proc, &mut out, 0, false, DUPLICATE_SAME_ACCESS).is_ok()
                && !out.is_invalid()
                && !out.0.is_null()
            {
                Some(OwnedWinHandle(out))
            } else {
                None
            }
        };
        {
            let mut g = self.worker_thread.lock().unwrap_or_else(|e| e.into_inner());
            *g = dup;
        }
        let prev = CURRENT_CANCEL_TOKEN.with(|slot| slot.borrow_mut().replace(Arc::clone(self)));
        if self.is_cancelled() {
            self.cancel_io();
        }
        ThreadCancelGuard {
            token: Arc::clone(self),
            prev,
        }
    }

    fn register_socket(self: &Arc<Self>, sock: &TcpStream) -> Option<SocketCancelGuard> {
        let cloned = sock.try_clone().ok()?;
        {
            let mut g = self.active_socket.lock().unwrap_or_else(|e| e.into_inner());
            *g = Some(cloned);
        }
        if self.is_cancelled() {
            self.shutdown_socket();
        }
        Some(SocketCancelGuard {
            token: Arc::clone(self),
        })
    }

    fn shutdown_socket(&self) {
        let g = self.active_socket.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref s) = *g {
            let _ = s.shutdown(Shutdown::Both);
        }
    }

    /// Registers a spawned child process (and attaches a kill-on-close Job Object) so `cancel()`
    /// terminates the ENTIRE process tree immediately (closing inherited stdout pipe handles
    /// held by grandchildren such as `streamlink -> python` or `cmd -> ping`).
    pub fn register_child_process(
        self: &Arc<Self>,
        child: &std::process::Child,
    ) -> ChildCancelGuard {
        let (dup, job) = unsafe {
            let proc = GetCurrentProcess();
            let raw = HANDLE(child.as_raw_handle() as *mut _);
            let mut out = HANDLE::default();
            let dup = if DuplicateHandle(proc, raw, proc, &mut out, 0, false, DUPLICATE_SAME_ACCESS)
                .is_ok()
                && !out.is_invalid()
                && !out.0.is_null()
            {
                Some(OwnedWinHandle(out))
            } else {
                None
            };

            let mut job_handle = None;
            if let Ok(j) = CreateJobObjectW(None, None) {
                if !j.is_invalid() && !j.0.is_null() {
                    let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
                    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                    if SetInformationJobObject(
                        j,
                        JobObjectExtendedLimitInformation,
                        &info as *const _ as *const _,
                        std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                    )
                    .is_ok()
                        && AssignProcessToJobObject(j, raw).is_ok()
                    {
                        job_handle = Some(OwnedWinHandle(j));
                    } else {
                        let _ = CloseHandle(j);
                    }
                }
            }
            (dup, job_handle)
        };
        {
            let mut g = self.active_child.lock().unwrap_or_else(|e| e.into_inner());
            *g = dup;
        }
        {
            let mut g = self
                .active_child_job
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *g = job;
        }
        if self.is_cancelled() {
            self.terminate_child();
        }
        ChildCancelGuard {
            token: Arc::clone(self),
        }
    }

    /// Aborts any pending socket / synchronous I/O on the registered worker thread without
    /// permanently setting `cancelled` (useful for interrupting an in-flight VOD segment on seek).
    pub fn cancel_io(&self) {
        self.shutdown_socket();
        let g = self.worker_thread.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref h) = *g {
            unsafe {
                let _ = CancelSynchronousIo(h.0);
            }
        }
    }

    /// Terminates any registered child process tree immediately.
    pub fn terminate_child(&self) {
        {
            let g = self
                .active_child_job
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(ref j) = *g {
                unsafe {
                    let _ = TerminateJobObject(j.0, 1);
                }
            }
        }
        {
            let g = self.active_child.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref h) = *g {
                unsafe {
                    let _ = TerminateProcess(h.0, 1);
                }
            }
        }
    }

    /// Permanently cancels this token, terminates any active child process tree, and aborts any
    /// blocking socket / synchronous I/O on the registered worker thread.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.terminate_child();
        self.cancel_io();
    }
}

pub struct ThreadCancelGuard {
    token: Arc<CancelToken>,
    prev: Option<Arc<CancelToken>>,
}

impl Drop for ThreadCancelGuard {
    fn drop(&mut self) {
        let prev = self.prev.take();
        CURRENT_CANCEL_TOKEN.with(|slot| {
            *slot.borrow_mut() = prev;
        });
        let mut g = self
            .token
            .worker_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *g = None;
        let mut sg = self
            .token
            .active_socket
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *sg = None;
    }
}

struct SocketCancelGuard {
    token: Arc<CancelToken>,
}

impl Drop for SocketCancelGuard {
    fn drop(&mut self) {
        let mut g = self
            .token
            .active_socket
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *g = None;
    }
}

pub struct ChildCancelGuard {
    token: Arc<CancelToken>,
}

impl Drop for ChildCancelGuard {
    fn drop(&mut self) {
        let mut g = self
            .token
            .active_child
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *g = None;
        let mut jg = self
            .token
            .active_child_job
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *jg = None;
    }
}

struct TrackedTlsStream(native_tls::TlsStream<Box<dyn ureq::ReadWrite>>);

impl std::fmt::Debug for TrackedTlsStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TrackedTlsStream")
    }
}

impl Read for TrackedTlsStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let _guard = current_cancel_token()
            .and_then(|tok| self.0.get_ref().socket().and_then(|s| tok.register_socket(s)));
        if let Some(sock) = self.0.get_ref().socket() {
            let _ = sock.set_read_timeout(Some(Duration::from_millis(150)));
        }
        let idle_start = Instant::now();
        loop {
            if current_cancel_token()
                .map(|t| t.is_cancelled())
                .unwrap_or(false)
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionAborted,
                    "cancelled",
                ));
            }
            match self.0.read(buf) {
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    if current_cancel_token()
                        .map(|t| t.is_cancelled())
                        .unwrap_or(false)
                    {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::ConnectionAborted,
                            "cancelled",
                        ));
                    }
                    if idle_start.elapsed() >= Duration::from_millis(8000) {
                        return Err(e);
                    }
                }
                other => return other,
            }
        }
    }
}

impl Write for TrackedTlsStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let _guard = current_cancel_token()
            .and_then(|tok| self.0.get_ref().socket().and_then(|s| tok.register_socket(s)));
        if current_cancel_token()
            .map(|t| t.is_cancelled())
            .unwrap_or(false)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "cancelled",
            ));
        }
        self.0.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

impl ureq::ReadWrite for TrackedTlsStream {
    fn socket(&self) -> Option<&TcpStream> {
        self.0.get_ref().socket()
    }
}

struct CancelableTlsConnector {
    inner: native_tls::TlsConnector,
}

impl ureq::TlsConnector for CancelableTlsConnector {
    fn connect(
        &self,
        dns_name: &str,
        io: Box<dyn ureq::ReadWrite>,
    ) -> Result<Box<dyn ureq::ReadWrite>, ureq::Error> {
        let _guard = current_cancel_token()
            .and_then(|tok| io.socket().and_then(|s| tok.register_socket(s)));
        if current_cancel_token()
            .map(|t| t.is_cancelled())
            .unwrap_or(false)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "cancelled",
            )
            .into());
        }
        let tls = self.inner.connect(dns_name, io).map_err(|e| {
            std::io::Error::new(std::io::ErrorKind::Other, format!("TLS handshake failed: {e}"))
        })?;
        Ok(Box::new(TrackedTlsStream(tls)))
    }
}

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

fn parse_plain_http_url(url: &str) -> Option<(String, u16, String, String)> {
    let rest = url.strip_prefix("http://")?;
    let (authority, path_q) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let (host, port) = if let Some(bracket_end) = authority.strip_prefix('[').and_then(|s| s.find(']')) {
        let h = &authority[1..1 + bracket_end];
        let after = &authority[2 + bracket_end..];
        let p = after
            .strip_prefix(':')
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(80);
        (h.to_string(), p)
    } else if let Some((h, p_str)) = authority.rsplit_once(':') {
        let p = p_str.parse::<u16>().ok()?;
        (h.to_string(), p)
    } else {
        (authority.to_string(), 80)
    };
    Some((host, port, authority.to_string(), path_q.to_string()))
}

struct CancelableTcpReader<'a> {
    sock: TcpStream,
    stop: &'a AtomicBool,
    max_idle: Duration,
}

impl<'a> Read for CancelableTcpReader<'a> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let idle_start = Instant::now();
        loop {
            if is_stopped_or_cancelled(self.stop) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionAborted,
                    "cancelled",
                ));
            }
            match self.sock.read(buf) {
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    if is_stopped_or_cancelled(self.stop) {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::ConnectionAborted,
                            "cancelled",
                        ));
                    }
                    if idle_start.elapsed() >= self.max_idle {
                        return Err(e);
                    }
                }
                other => return other,
            }
        }
    }
}

fn plain_http_execute<F>(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
    stop: &AtomicBool,
    only_on_2xx: bool,
    mut on_chunk: F,
) -> Result<u32, String>
where
    F: FnMut(&[u8]) -> bool,
{
    if is_stopped_or_cancelled(stop) {
        return Err("stopped".to_string());
    }
    let (host, port, authority, path_q) =
        parse_plain_http_url(url).ok_or_else(|| format!("Invalid HTTP URL: {url}"))?;
    let addrs = resolve_ipv4_first(&host, port).map_err(|e| format!("DNS error: {e}"))?;
    let mut connected = None;
    let mut last_err = None;
    for addr in addrs {
        if is_stopped_or_cancelled(stop) {
            return Err("stopped".to_string());
        }
        match TcpStream::connect_timeout(&addr, Duration::from_millis(5000)) {
            Ok(s) => {
                connected = Some(s);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let mut sock = connected.ok_or_else(|| {
        format!(
            "HTTP connect error: {}",
            last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "no addresses".to_string())
        )
    })?;
    let _ = sock.set_read_timeout(Some(Duration::from_millis(150)));
    let _ = sock.set_write_timeout(Some(Duration::from_millis(5000)));
    let _sock_guard = current_cancel_token().and_then(|tok| tok.register_socket(&sock));

    if is_stopped_or_cancelled(stop) {
        return Err("stopped".to_string());
    }

    let mut req = format!(
        "{method} {path_q} HTTP/1.1\r\nHost: {authority}\r\nUser-Agent: {USER_AGENT}\r\nConnection: close\r\n"
    );
    let mut has_content_len = false;
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("content-length") {
            has_content_len = true;
        }
        req.push_str(k);
        req.push_str(": ");
        req.push_str(v);
        req.push_str("\r\n");
    }
    if let Some(b) = body {
        if !has_content_len {
            req.push_str(&format!("Content-Length: {}\r\n", b.len()));
        }
    }
    req.push_str("\r\n");
    sock.write_all(req.as_bytes())
        .map_err(|e| format!("HTTP write error: {e}"))?;
    if let Some(b) = body {
        sock.write_all(b.as_bytes())
            .map_err(|e| format!("HTTP body write error: {e}"))?;
    }
    sock.flush().map_err(|e| format!("HTTP flush error: {e}"))?;

    let mut reader = BufReader::new(CancelableTcpReader {
        sock,
        stop,
        max_idle: Duration::from_millis(8000),
    });
    let mut status_line = String::new();
    let n = reader
        .read_line(&mut status_line)
        .map_err(|e| format!("HTTP status read error: {e}"))?;
    if is_stopped_or_cancelled(stop) {
        return Err("stopped".to_string());
    }
    if n == 0 {
        return Err("HTTP connection closed before status line".to_string());
    }
    let status: u32 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("Invalid HTTP status line: {}", status_line.trim()))?;

    let mut content_length: Option<u64> = None;
    let mut is_chunked = false;
    loop {
        let mut line = String::new();
        let m = reader
            .read_line(&mut line)
            .map_err(|e| format!("HTTP header read error: {e}"))?;
        if is_stopped_or_cancelled(stop) {
            return Err("stopped".to_string());
        }
        if m == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let kt = k.trim();
            let vt = v.trim();
            if kt.eq_ignore_ascii_case("content-length") {
                content_length = vt.parse::<u64>().ok();
            } else if kt.eq_ignore_ascii_case("transfer-encoding")
                && vt.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            }
        }
    }

    if only_on_2xx && !(200..=299).contains(&status) {
        return Ok(status);
    }

    let mut buf = [0u8; 32 * 1024];
    if is_chunked {
        loop {
            if is_stopped_or_cancelled(stop) {
                return Err("stopped".to_string());
            }
            let mut size_line = String::new();
            let m = reader
                .read_line(&mut size_line)
                .map_err(|e| format!("Chunk size read error: {e}"))?;
            if m == 0 {
                break;
            }
            let hex = size_line.split(';').next().unwrap_or("").trim();
            let mut rem = usize::from_str_radix(hex, 16)
                .map_err(|e| format!("Invalid chunk size '{hex}': {e}"))?;
            if rem == 0 {
                break;
            }
            while rem > 0 {
                if is_stopped_or_cancelled(stop) {
                    return Err("stopped".to_string());
                }
                let want = rem.min(buf.len());
                let got = reader
                    .read(&mut buf[..want])
                    .map_err(|e| format!("Chunk body read error: {e}"))?;
                if got == 0 {
                    return Err("Unexpected EOF in chunked body".to_string());
                }
                rem -= got;
                if !on_chunk(&buf[..got]) {
                    return Ok(status);
                }
            }
            let mut crlf = String::new();
            let _ = reader.read_line(&mut crlf);
        }
    } else if let Some(mut rem) = content_length {
        while rem > 0 {
            if is_stopped_or_cancelled(stop) {
                return Err("stopped".to_string());
            }
            let want = (rem as usize).min(buf.len());
            match reader.read(&mut buf[..want]) {
                Ok(0) => {
                    if is_stopped_or_cancelled(stop) {
                        return Err("stopped".to_string());
                    }
                    return Err("Unexpected EOF before Content-Length".to_string());
                }
                Ok(got) => {
                    rem -= got as u64;
                    if !on_chunk(&buf[..got]) {
                        return Ok(status);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                    if is_stopped_or_cancelled(stop) {
                        return Err("stopped".to_string());
                    }
                }
                Err(e) => {
                    if is_stopped_or_cancelled(stop) {
                        return Err("stopped".to_string());
                    }
                    return Err(format!("Stream read error: {e}"));
                }
            }
        }
    } else {
        loop {
            if is_stopped_or_cancelled(stop) {
                return Err("stopped".to_string());
            }
            match reader.read(&mut buf) {
                Ok(0) => {
                    if is_stopped_or_cancelled(stop) {
                        return Err("stopped".to_string());
                    }
                    break;
                }
                Ok(got) => {
                    if !on_chunk(&buf[..got]) {
                        return Ok(status);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                    if is_stopped_or_cancelled(stop) {
                        return Err("stopped".to_string());
                    }
                }
                Err(e) => {
                    if is_stopped_or_cancelled(stop) {
                        return Err("stopped".to_string());
                    }
                    return Err(format!("Stream read error: {e}"));
                }
            }
        }
    }

    Ok(status)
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
            .tls_connector(Arc::new(CancelableTlsConnector { inner: tls }))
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
        if is_stopped_or_cancelled(stop) {
            return Err("stopped".to_string());
        }
        if url.starts_with("http://") {
            let mut body = Vec::new();
            let status = plain_http_execute("GET", url, headers, None, stop, false, |chunk| {
                body.extend_from_slice(chunk);
                true
            })?;
            let text = String::from_utf8_lossy(&body).into_owned();
            return Ok((status, text));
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
        if is_stopped_or_cancelled(stop) {
            return Err("stopped".to_string());
        }
        if url.starts_with("http://") {
            let mut buf = Vec::with_capacity(8192.min(max_bytes));
            let status = plain_http_execute("GET", url, &[], None, stop, false, |chunk| {
                let rem = max_bytes.saturating_sub(buf.len());
                let take = rem.min(chunk.len());
                buf.extend_from_slice(&chunk[..take]);
                buf.len() < max_bytes
            })?;
            return Ok((status, buf));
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
        if is_stopped_or_cancelled(stop) {
            return Err("stopped".to_string());
        }
        if url.starts_with("http://") {
            let mut out = Vec::new();
            let status = plain_http_execute(method, url, headers, body, stop, false, |chunk| {
                out.extend_from_slice(chunk);
                true
            })?;
            return Ok((status, String::from_utf8_lossy(&out).into_owned()));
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
        if is_stopped_or_cancelled(stop) {
            return Err("stopped".to_string());
        }
        if url.starts_with("http://") {
            return plain_http_execute("GET", url, headers, None, stop, true, on_chunk);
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
            if is_stopped_or_cancelled(stop) {
                return Err("stopped".to_string());
            }
            match reader.read(&mut buf) {
                Ok(0) => {
                    if is_stopped_or_cancelled(stop) {
                        return Err("stopped".to_string());
                    }
                    break;
                }
                Ok(n) => {
                    if !on_chunk(&buf[..n]) {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                    if is_stopped_or_cancelled(stop) {
                        return Err("stopped".to_string());
                    }
                    continue;
                }
                Err(e) => {
                    if is_stopped_or_cancelled(stop) {
                        return Err("stopped".to_string());
                    }
                    return Err(format!("Stream read error: {e}"));
                }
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
