use crate::http::{percent_encode, resolve_url, HttpClient};
use crate::timeutil::parse_iso8601_utc_ms;
use std::collections::VecDeque;
use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const TWITCH_CLIENT_ID: &str = "kimne78kx3ncx6brgo4mv6wki5h1ko";
const PIPE_CAPACITY: usize = 2 * 1024 * 1024;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum BackendMode {
    NativeRustLlHls,
    StreamlinkLowLatency,
}

#[derive(Debug)]
enum StreamErr {
    Offline,
    Recoverable(String),
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct QualityVariant {
    pub name: String,
    pub group_id: String,
    pub resolution: String,
    pub fps: f32,
    pub bandwidth: u64,
    pub url: String,
}

impl QualityVariant {
    pub fn display_label(&self) -> String {
        if self.group_id == "chunked" {
            if !self.name.is_empty() && self.name.to_lowercase().contains("source") {
                return self.name.clone();
            }
            if !self.name.is_empty() {
                return format!("{} (Source)", self.name);
            }
            return "Source".to_string();
        }
        if !self.name.is_empty() {
            self.name.clone()
        } else if !self.resolution.is_empty() {
            self.resolution.clone()
        } else {
            self.group_id.clone()
        }
    }
}

struct RingBuf {
    data: Vec<u8>,
    head: usize,
    len: usize,
    waiting_reader: bool,
    waiting_writer: bool,
}

impl RingBuf {
    fn new() -> Self {
        Self {
            data: Vec::new(),
            head: 0,
            len: 0,
            waiting_reader: false,
            waiting_writer: false,
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.len
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    fn ensure_cap(&mut self, min_need: usize) {
        if self.data.len() >= min_need {
            return;
        }
        let next_cap = min_need.next_power_of_two().clamp(256 * 1024, PIPE_CAPACITY);
        let mut next = vec![0u8; next_cap];
        if self.len > 0 {
            let cap = self.data.len();
            let first = self.len.min(cap - self.head);
            next[..first].copy_from_slice(&self.data[self.head..self.head + first]);
            if first < self.len {
                next[first..self.len].copy_from_slice(&self.data[..self.len - first]);
            }
        }
        self.data = next;
        self.head = 0;
    }

    #[inline]
    fn push_slice(&mut self, src: &[u8]) {
        self.ensure_cap(self.len + src.len());
        let cap = self.data.len(); // Always a power of 2
        let tail = (self.head + self.len) & (cap - 1);
        let first = src.len().min(cap - tail);
        self.data[tail..tail + first].copy_from_slice(&src[..first]);
        if first < src.len() {
            self.data[..src.len() - first].copy_from_slice(&src[first..]);
        }
        self.len += src.len();
    }

    #[inline]
    fn pop_slice(&mut self, dst: &mut [u8]) -> usize {
        let n = dst.len().min(self.len);
        if n == 0 {
            return 0;
        }
        let cap = self.data.len(); // Always a power of 2
        let first = n.min(cap - self.head);
        dst[..first].copy_from_slice(&self.data[self.head..self.head + first]);
        if first < n {
            dst[first..n].copy_from_slice(&self.data[..n - first]);
        }
        self.head = (self.head + n) & (cap - 1);
        self.len -= n;
        if self.len == 0 {
            self.head = 0;
        }
        n
    }

    fn release_storage(&mut self) {
        self.data = Vec::new();
        self.head = 0;
        self.len = 0;
    }
}

pub struct StreamPipe {
    buf: Mutex<RingBuf>,
    not_empty: Condvar,
    not_full: Condvar,
    close_lock: Mutex<()>,
    close_cv: Condvar,
    closed: AtomicBool,
    pub needs_resync: AtomicBool,
    pub bytes_received: AtomicU64,
    pub estimated_latency_ms: AtomicU64,
    pub status: Mutex<String>,
    pub variants: Mutex<Vec<QualityVariant>>,
    pub active_quality: Mutex<String>,
}

impl StreamPipe {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            buf: Mutex::new(RingBuf::new()),
            not_empty: Condvar::new(),
            not_full: Condvar::new(),
            close_lock: Mutex::new(()),
            close_cv: Condvar::new(),
            closed: AtomicBool::new(false),
            needs_resync: AtomicBool::new(false),
            bytes_received: AtomicU64::new(0),
            estimated_latency_ms: AtomicU64::new(0),
            status: Mutex::new("Connecting...".to_string()),
            variants: Mutex::new(Vec::new()),
            active_quality: Mutex::new("Source".to_string()),
        })
    }

    pub fn set_status(&self, s: impl Into<String>) {
        let next = s.into();
        if let Ok(mut g) = self.status.lock() {
            if *g != next {
                *g = next;
            }
        }
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        // Acquire locks briefly so waiters never miss the notification
        {
            let _g = self.buf.lock().unwrap();
            self.not_empty.notify_all();
            self.not_full.notify_all();
        }
        {
            let _g = self.close_lock.lock().unwrap();
            self.close_cv.notify_all();
        }
    }

    /// Event-driven interruptible wait (zero 25ms polling wakeups; instant 0ms wakeup on close!).
    pub fn wait_interruptible(&self, dur: Duration, stop: &AtomicBool) {
        if dur.is_zero() || stop.load(Ordering::Relaxed) || self.is_closed() {
            return;
        }
        let deadline = Instant::now() + dur;
        let mut g = self.close_lock.lock().unwrap();
        while !stop.load(Ordering::Relaxed) && !self.is_closed() {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let (ng, res) = self.close_cv.wait_timeout(g, rem).unwrap();
            g = ng;
            if res.timed_out() {
                break;
            }
        }
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    pub fn push(&self, data: &[u8]) -> bool {
        if data.is_empty() {
            return !self.is_closed();
        }
        let mut offset = 0;
        let mut wake_reader = false;
        {
            let mut guard = self.buf.lock().unwrap();
            while offset < data.len() {
                while guard.len() >= PIPE_CAPACITY && !self.is_closed() {
                    if wake_reader {
                        wake_reader = false;
                        self.not_empty.notify_one();
                    }
                    guard.waiting_writer = true;
                    guard = self.not_full.wait(guard).unwrap();
                }
                guard.waiting_writer = false;
                if self.is_closed() {
                    if offset > 0 {
                        self.bytes_received
                            .fetch_add(offset as u64, Ordering::Relaxed);
                    }
                    if wake_reader {
                        self.not_empty.notify_one();
                    }
                    return false;
                }
                let space = PIPE_CAPACITY - guard.len();
                let take = space.min(data.len() - offset);
                guard.push_slice(&data[offset..offset + take]);
                offset += take;
                if guard.waiting_reader {
                    guard.waiting_reader = false;
                    wake_reader = true;
                }
            }
        }
        if wake_reader {
            self.not_empty.notify_one();
        }
        self.bytes_received
            .fetch_add(offset as u64, Ordering::Relaxed);
        true
    }

    pub fn read_blocking(&self, out: &mut [u8]) -> usize {
        if out.is_empty() {
            return 0;
        }
        let (n, wake_writer) = {
            let mut guard = self.buf.lock().unwrap();
            while guard.is_empty() && !self.is_closed() {
                guard.waiting_reader = true;
                guard = self.not_empty.wait(guard).unwrap();
            }
            guard.waiting_reader = false;
            if guard.is_empty() {
                guard.release_storage();
                return 0;
            }
            let n = guard.pop_slice(out);
            if guard.is_empty() && self.is_closed() {
                guard.release_storage();
            }
            let wake = guard.waiting_writer;
            if wake {
                guard.waiting_writer = false;
            }
            (n, wake)
        };
        if wake_writer {
            self.not_full.notify_one();
        }
        n
    }
}

/// Ensures every MPEG-TS write into `StreamPipe` starts on a valid 0x47 sync byte
/// and is an exact multiple of 188 bytes so mid-stream errors never leave torn packets.
struct TsAligner {
    rem: Vec<u8>,
    synced: bool,
}

impl TsAligner {
    fn new() -> Self {
        Self {
            rem: Vec::with_capacity(376),
            synced: false,
        }
    }

    fn push_chunk(&mut self, chunk: &[u8], pipe: &StreamPipe) -> bool {
        if chunk.is_empty() {
            return true;
        }
        let data: &[u8] = if !self.synced {
            if let Some(pos) = chunk.iter().position(|&b| b == 0x47) {
                self.synced = true;
                &chunk[pos..]
            } else {
                return true;
            }
        } else {
            chunk
        };

        if !self.rem.is_empty() {
            self.rem.extend_from_slice(data);
            let aligned = (self.rem.len() / 188) * 188;
            if aligned > 0 {
                if !pipe.push(&self.rem[..aligned]) {
                    return false;
                }
                self.rem.drain(..aligned);
            }
            return true;
        }

        let aligned = (data.len() / 188) * 188;
        if aligned > 0 && !pipe.push(&data[..aligned]) {
            return false;
        }
        if aligned < data.len() {
            self.rem.extend_from_slice(&data[aligned..]);
        }
        true
    }
}

#[derive(Debug, Clone)]
pub enum StreamTarget {
    Twitch(String),
    ExternalUrl(String),
}

impl StreamTarget {
    pub fn parse(input: &str) -> Option<Self> {
        let s = input.trim();
        if s.is_empty() {
            return None;
        }
        let lower = s.to_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") {
            if let Some(ch) = extract_twitch_channel_from_url(s) {
                return Some(StreamTarget::Twitch(ch));
            }
            return Some(StreamTarget::ExternalUrl(s.to_string()));
        }
        let bare = lower
            .strip_prefix("www.")
            .or_else(|| lower.strip_prefix("m."))
            .unwrap_or(&lower);
        if let Some(rest) = bare.strip_prefix("twitch.tv/") {
            let ch = rest.split(['/', '?', '#']).next().unwrap_or("").trim();
            if is_valid_twitch_login(ch) {
                return Some(StreamTarget::Twitch(ch.to_string()));
            }
        }
        let cleaned = s.trim_start_matches('@').to_lowercase();
        if is_valid_twitch_login(&cleaned) {
            return Some(StreamTarget::Twitch(cleaned));
        }
        None
    }

    pub fn display_name(&self) -> String {
        match self {
            StreamTarget::Twitch(ch) => ch.clone(),
            StreamTarget::ExternalUrl(url) => url
                .trim_start_matches("https://")
                .trim_start_matches("http://")
                .trim_start_matches("www.")
                .chars()
                .take(28)
                .collect(),
        }
    }

    pub fn canonical_url(&self) -> String {
        match self {
            StreamTarget::Twitch(ch) => format!("https://www.twitch.tv/{ch}"),
            StreamTarget::ExternalUrl(u) => u.clone(),
        }
    }
}

pub fn is_valid_twitch_login(s: &str) -> bool {
    let len = s.len();
    (2..=25).contains(&len) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

pub fn extract_twitch_channel_from_url(url: &str) -> Option<String> {
    let stripped = url
        .trim()
        .strip_prefix("https://")
        .or_else(|| url.trim().strip_prefix("http://"))?;
    let stripped = stripped
        .strip_prefix("www.")
        .or_else(|| stripped.strip_prefix("m."))
        .unwrap_or(stripped);
    let rest = stripped.strip_prefix("twitch.tv/")?;
    let seg = rest.split(['/', '?', '#']).next()?.to_lowercase();
    if matches!(
        seg.as_str(),
        "" | "directory" | "videos" | "downloads" | "settings" | "subscriptions" | "p" | "popout"
    ) {
        if seg == "popout" {
            let next_seg = rest.split('/').nth(1)?.to_lowercase();
            if is_valid_twitch_login(&next_seg) {
                return Some(next_seg);
            }
        }
        return None;
    }
    if is_valid_twitch_login(&seg) {
        Some(seg)
    } else {
        None
    }
}

pub fn spawn_stream_worker(
    target: StreamTarget,
    desired_quality: String,
    backend: BackendMode,
    pipe: Arc<StreamPipe>,
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
) {
    std::thread::Builder::new()
        .name(format!("molto-llhls-{}", target.display_name()))
        .spawn(move || {
            match (&target, backend) {
                (StreamTarget::Twitch(channel), BackendMode::NativeRustLlHls) => {
                    if let Err(StreamErr::Recoverable(err)) =
                        run_twitch_ll_hls(channel, &desired_quality, &pipe, &stop, &paused)
                    {
                        if !stop.load(Ordering::Relaxed) && !pipe.is_closed() {
                            pipe.set_status(format!("Fallback: {err}"));
                            let _ = run_streamlink_fallback(
                                &target.canonical_url(),
                                &desired_quality,
                                &pipe,
                                &stop,
                            );
                        }
                    }
                }
                _ => {
                    let _ = run_streamlink_fallback(
                        &target.canonical_url(),
                        &desired_quality,
                        &pipe,
                        &stop,
                    );
                }
            }
            pipe.close();
        })
        .ok();
}

fn fetch_twitch_token(
    client: &HttpClient,
    channel: &str,
    stop: &AtomicBool,
) -> Result<(String, String), String> {
    let mut last_err = String::new();
    // Prefer "embed" first to minimize Twitch preroll/midroll ads
    for player_type in ["embed", "site"] {
        if stop.load(Ordering::Relaxed) {
            return Err("stopped".to_string());
        }
        let body = serde_json::json!({
            "operationName": "PlaybackAccessToken_Template",
            "query": "query PlaybackAccessToken_Template($login: String!, $isLive: Boolean!, $vodID: ID!, $isVod: Boolean!, $playerType: String!) { streamPlaybackAccessToken(channelName: $login, params: {platform: \"web\", playerBackend: \"mediaplayer\", playerType: $playerType}) @include(if: $isLive) { value signature __typename } videoPlaybackAccessToken(id: $vodID, params: {platform: \"web\", playerBackend: \"mediaplayer\", playerType: $playerType}) @include(if: $isVod) { value signature __typename } }",
            "variables": {
                "isLive": true,
                "login": channel,
                "isVod": false,
                "vodID": "",
                "playerType": player_type
            }
        });
        let body_str = body.to_string();
        let headers = [
            ("Client-ID", TWITCH_CLIENT_ID),
            ("Content-Type", "application/json"),
            ("Accept", "*/*"),
        ];
        match client.post_json("https://gql.twitch.tv/gql", &headers, &body_str, stop) {
            Ok((200, text)) => {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                    let tok = &v["data"]["streamPlaybackAccessToken"];
                    if let (Some(val), Some(sig)) = (tok["value"].as_str(), tok["signature"].as_str()) {
                        return Ok((val.to_string(), sig.to_string()));
                    }
                }
                last_err = "Invalid GQL token response".to_string();
            }
            Ok((code, _)) => last_err = format!("GQL HTTP {code}"),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

fn fetch_usher_variants(
    client: &HttpClient,
    channel: &str,
    token: &str,
    sig: &str,
    stop: &AtomicBool,
) -> Result<Vec<QualityVariant>, StreamErr> {
    let rand_p = (SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(123456)
        % 9_000_000)
        + 1_000_000;
    let url = format!(
        "https://usher.ttvnw.net/api/channel/hls/{channel}.m3u8?acmb=e30%3D&allow_source=true&fast_bread=true&p={rand_p}&player_backend=mediaplayer&playlist_include_framerate=true&reassignments_supported=true&sig={sig}&supported_codecs=h264&token={}&cdm=wv&player_version=1.34.0",
        percent_encode(token)
    );
    let headers = [("Accept", "application/x-mpegURL, application/vnd.apple.mpegurl, */*")];
    let (status, text) = client
        .get_text(&url, &headers, stop)
        .map_err(StreamErr::Recoverable)?;
    if status == 404 {
        return Err(StreamErr::Offline);
    }
    if status != 200 {
        return Err(StreamErr::Recoverable(format!("Usher HTTP {status}")));
    }
    let variants = parse_master_m3u8(&text);
    if variants.is_empty() {
        return Err(StreamErr::Recoverable("No playable variants".to_string()));
    }
    Ok(variants)
}

/// Zero-allocation HLS attribute extractor (returns borrowed slice directly from `line`).
#[inline]
fn parse_attr<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let kb = key.as_bytes();
    let lb = line.as_bytes();
    let klen = kb.len();
    if lb.len() <= klen {
        return None;
    }
    let mut search_from = 0;
    while let Some(rel) = line[search_from..].find(key) {
        let pos = search_from + rel;
        let eq_pos = pos + klen;
        if eq_pos < lb.len() && lb[eq_pos] == b'=' {
            let boundary_ok =
                pos == 0 || matches!(lb[pos - 1], b',' | b':' | b' ' | b'\t');
            if boundary_ok {
                let rest = &line[eq_pos + 1..];
                return if let Some(quoted) = rest.strip_prefix('"') {
                    let end = quoted.find('"')?;
                    Some(&quoted[..end])
                } else {
                    let end = rest.find(',').unwrap_or(rest.len());
                    Some(rest[..end].trim())
                };
            }
        }
        search_from = pos + 1;
    }
    None
}

fn parse_master_m3u8(m3u8: &str) -> Vec<QualityVariant> {
    let mut media_names: Vec<(&str, &str)> = Vec::with_capacity(8);
    let mut variants = Vec::with_capacity(8);

    // Single-pass parse: collect EXT-X-MEDIA group names as we encounter them
    let mut lines = m3u8.lines();
    while let Some(raw) = lines.next() {
        let line = raw.trim();
        if line.starts_with("#EXT-X-MEDIA:") {
            if let (Some(group), Some(name)) =
                (parse_attr(line, "GROUP-ID"), parse_attr(line, "NAME"))
            {
                media_names.push((group, name));
            }
        } else if line.starts_with("#EXT-X-STREAM-INF:") {
            let group_id = parse_attr(line, "VIDEO").unwrap_or("");
            let resolution = parse_attr(line, "RESOLUTION").unwrap_or("");
            let fps = parse_attr(line, "FRAME-RATE")
                .and_then(|s| s.parse::<f32>().ok())
                .unwrap_or(0.0);
            let bandwidth = parse_attr(line, "BANDWIDTH")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            let name = media_names
                .iter()
                .find(|(g, _)| *g == group_id)
                .map(|(_, n)| *n)
                .unwrap_or(group_id);

            for next_raw in lines.by_ref() {
                let nl = next_raw.trim();
                if nl.is_empty() || nl.starts_with('#') {
                    continue;
                }
                if nl.starts_with("http") {
                    variants.push(QualityVariant {
                        name: name.to_string(),
                        group_id: group_id.to_string(),
                        resolution: resolution.to_string(),
                        fps,
                        bandwidth,
                        url: nl.to_string(),
                    });
                }
                break;
            }
        }
    }

    variants.sort_by(|a, b| {
        let a_src = a.group_id == "chunked";
        let b_src = b.group_id == "chunked";
        b_src.cmp(&a_src).then_with(|| b.bandwidth.cmp(&a.bandwidth))
    });
    variants
}

fn pick_variant<'a>(variants: &'a [QualityVariant], desired: &str) -> &'a QualityVariant {
    let want = desired.trim().to_lowercase();
    if want.is_empty() || want == "best" || want == "source" || want == "chunked" {
        return &variants[0];
    }
    if want == "audio_only" || want == "audio" {
        if let Some(v) = variants.iter().find(|v| v.group_id.to_lowercase().contains("audio")) {
            return v;
        }
    }
    if let Some(v) = variants.iter().find(|v| {
        v.group_id.to_lowercase() == want
            || v.name.to_lowercase() == want
            || v.display_label().to_lowercase() == want
    }) {
        return v;
    }
    if let Some(v) = variants.iter().find(|v| {
        v.name.to_lowercase().contains(&want) || v.group_id.to_lowercase().contains(&want)
    }) {
        return v;
    }
    &variants[0]
}

struct PlaylistSegment {
    seq: u64,
    url: String,
    is_ad: bool,
    is_prefetch: bool,
}

struct ParsedMediaPlaylist {
    media_sequence: Option<u64>,
    init_map_url: Option<String>,
    segments: Vec<PlaylistSegment>,
    prefetch_count: u64,
    latest_program_epoch_ms: Option<u64>,
    has_ad: bool,
}

#[inline]
fn resolve_with_precomputed(origin: &str, dir_prefix: &str, rel: &str) -> String {
    let r = rel.trim();
    if r.starts_with("https://") || r.starts_with("http://") {
        return r.to_string();
    }
    if r.starts_with('/') {
        let mut s = String::with_capacity(origin.len() + r.len());
        s.push_str(origin);
        s.push_str(r);
        return s;
    }
    let mut s = String::with_capacity(dir_prefix.len() + 1 + r.len());
    s.push_str(dir_prefix);
    s.push('/');
    s.push_str(r);
    s
}

fn parse_media_playlist(text: &str, base_url: &str) -> ParsedMediaPlaylist {
    // Precompute origin & directory prefix once per playlist instead of re-parsing base_url per segment
    let (origin, dir_prefix) = if let Some(scheme_end) = base_url.find("://") {
        let after = &base_url[scheme_end + 3..];
        let origin_end = after
            .find('/')
            .map(|i| scheme_end + 3 + i)
            .unwrap_or(base_url.len());
        let orig = &base_url[..origin_end];
        let no_q = base_url.split(['?', '#']).next().unwrap_or(base_url);
        let dir = no_q
            .rfind('/')
            .filter(|&slash| slash >= origin_end)
            .map(|slash| &no_q[..slash])
            .unwrap_or(orig);
        (orig, dir)
    } else {
        ("", "")
    };

    let mut media_sequence: Option<u64> = None;
    let mut init_map_url = None;
    let mut segments: Vec<PlaylistSegment> = Vec::with_capacity(12);
    let mut prefetch_count = 0u64;
    let mut latest_program_epoch_ms = None;
    let mut has_ad = false;
    let mut current_seg_is_ad = false;
    let mut next_offset = 0u64;

    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if !line.starts_with('#') {
            let url = if origin.is_empty() {
                resolve_url(base_url, line)
            } else {
                resolve_with_precomputed(origin, dir_prefix, line)
            };
            segments.push(PlaylistSegment {
                seq: next_offset,
                url,
                is_ad: current_seg_is_ad,
                is_prefetch: false,
            });
            next_offset += 1;
            current_seg_is_ad = false;
            continue;
        }
        if let Some(seq_str) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            media_sequence = seq_str.trim().parse::<u64>().ok();
        } else if line.starts_with("#EXTINF:") {
            current_seg_is_ad = line.contains("Amazon") || line.contains("stitched-ad");
            if current_seg_is_ad {
                has_ad = true;
            }
        } else if let Some(pref) = line.strip_prefix("#EXT-X-TWITCH-PREFETCH:") {
            let u = pref.trim();
            if !u.is_empty() {
                let url = if origin.is_empty() {
                    resolve_url(base_url, u)
                } else {
                    resolve_with_precomputed(origin, dir_prefix, u)
                };
                segments.push(PlaylistSegment {
                    seq: next_offset,
                    url,
                    is_ad: false,
                    is_prefetch: true,
                });
                next_offset += 1;
                prefetch_count += 1;
            }
        } else if let Some(ts) = line.strip_prefix("#EXT-X-PROGRAM-DATE-TIME:") {
            if let Some(ms) = parse_iso8601_utc_ms(ts.trim()) {
                latest_program_epoch_ms = Some(ms);
            }
        } else if line.starts_with("#EXT-X-DATERANGE:") {
            if line.contains("twitch-stitched-ad") || line.contains("stitched-ad") {
                has_ad = true;
            }
        } else if line.starts_with("#EXT-X-MAP:") {
            if let Some(uri) = parse_attr(line, "URI") {
                init_map_url = Some(resolve_url(base_url, uri));
            }
        }
    }

    let base_seq = media_sequence.unwrap_or(0);
    if base_seq != 0 {
        for seg in &mut segments {
            seg.seq += base_seq;
        }
    }

    ParsedMediaPlaylist {
        media_sequence,
        init_map_url,
        segments,
        prefetch_count,
        latest_program_epoch_ms,
        has_ad,
    }
}

fn stream_segment(
    client: &HttpClient,
    url: &str,
    is_mpegts: bool,
    pipe: &StreamPipe,
    stop: &AtomicBool,
) -> (Result<u32, String>, bool) {
    let mut got_bytes = false;
    let mut aligner = TsAligner::new();
    let res = client.stream_get(url, &[], stop, |chunk| {
        if !got_bytes {
            got_bytes = true;
            pipe.set_status("LIVE");
        }
        if is_mpegts {
            aligner.push_chunk(chunk, pipe)
        } else {
            pipe.push(chunk)
        }
    });
    (res, got_bytes)
}

fn run_twitch_ll_hls(
    channel: &str,
    desired_quality: &str,
    pipe: &Arc<StreamPipe>,
    stop: &Arc<AtomicBool>,
    paused: &Arc<AtomicBool>,
) -> Result<(), StreamErr> {
    let client = HttpClient::shared().map_err(StreamErr::Recoverable)?;
    let mut reconnects = 0u32;
    let mut zero_byte_attempts = 0u32;

    while !stop.load(Ordering::Relaxed) && !pipe.is_closed() {
        while paused.load(Ordering::Relaxed) && !stop.load(Ordering::Relaxed) && !pipe.is_closed() {
            sleep_interruptible(Duration::from_millis(120), stop, pipe);
        }
        if stop.load(Ordering::Relaxed) || pipe.is_closed() {
            break;
        }

        pipe.set_status("Resolving...");
        let (token, sig) = fetch_twitch_token(client, channel, stop)
            .map_err(StreamErr::Recoverable)?;
        let variants = match fetch_usher_variants(client, channel, &token, &sig, stop) {
            Ok(v) => v,
            Err(StreamErr::Offline) => {
                pipe.set_status("Offline");
                sleep_interruptible(Duration::from_secs(10), stop, pipe);
                continue;
            }
            Err(e) => return Err(e),
        };
        let chosen = pick_variant(&variants, desired_quality).clone();
        *pipe.variants.lock().unwrap() = variants;
        *pipe.active_quality.lock().unwrap() = chosen.display_label();
        pipe.set_status("Buffering...");

        let mut last_seq: Option<u64> = None;
        let mut seen_urls: VecDeque<String> = VecDeque::with_capacity(64);
        let mut sent_init = false;
        let mut saw_ad_gap = false;
        let mut consecutive_errors = 0u32;
        let mut last_data_at = Instant::now();
        let bytes_before_session = pipe.bytes_received.load(Ordering::Relaxed);

        while !stop.load(Ordering::Relaxed) && !pipe.is_closed() {
            if paused.load(Ordering::Relaxed) {
                last_data_at = Instant::now();
                sleep_interruptible(Duration::from_millis(120), stop, pipe);
                continue;
            }

            let poll_start = Instant::now();
            match client.get_text(&chosen.url, &[], stop) {
                Ok((200, m3u8)) => {
                    consecutive_errors = 0;
                    let parsed = parse_media_playlist(&m3u8, &chosen.url);

                    if let Some(prog_ms) = parsed.latest_program_epoch_ms {
                        if let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH) {
                            let now_ms = now.as_millis() as u64;
                            // Regular PROGRAM-DATE-TIME marks the start of the last regular 2s segment;
                            // live prefetch chunks sit ahead of it, so clamp edge offset >= 500ms.
                            let pref_advance = parsed.prefetch_count.min(2) * 1500;
                            let raw_ms = now_ms.saturating_sub(prog_ms);
                            let edge_ms = raw_ms.saturating_sub(pref_advance).max(500);
                            pipe.estimated_latency_ms
                                .store(edge_ms, Ordering::Relaxed);
                        }
                    }

                    if !sent_init {
                        if let Some(ref init_url) = parsed.init_map_url {
                            let mut init_ok = false;
                            if let Ok(status) =
                                client.stream_get(init_url, &[], stop, |chunk| {
                                    init_ok = true;
                                    pipe.push(chunk)
                                })
                            {
                                if (200..=299).contains(&status) && init_ok {
                                    sent_init = true;
                                    last_data_at = Instant::now();
                                } else if status == 403 || status == 410 {
                                    break;
                                }
                            }
                        }
                    }

                    let use_seq = parsed.media_sequence.is_some();

                    // Reset sequence cursor if Twitch restarted the media sequence backwards
                    if let (Some(prev), Some(max_seg)) = (last_seq, parsed.segments.last()) {
                        if max_seg.seq + 12 < prev {
                            last_seq = None;
                        }
                    }

                    // Select live-edge segments without duplicating prefetch -> regular transitions
                    let mut to_fetch: Vec<&PlaylistSegment> = Vec::new();
                    let mut skipped_gap = saw_ad_gap;
                    if last_seq.is_none() && seen_urls.is_empty() {
                        // First fetch: prefer live prefetch segments directly (lowest latency & zero burst).
                        let prefetches: Vec<&PlaylistSegment> = parsed
                            .segments
                            .iter()
                            .filter(|s| s.is_prefetch && !s.is_ad)
                            .collect();
                        if !prefetches.is_empty() {
                            for pref in prefetches {
                                to_fetch.push(pref);
                            }
                        } else {
                            let non_ad_reg: Vec<&PlaylistSegment> = parsed
                                .segments
                                .iter()
                                .filter(|s| !s.is_prefetch && !s.is_ad)
                                .collect();
                            if let Some(last_reg) = non_ad_reg.last() {
                                to_fetch.push(last_reg);
                            }
                        }
                    } else if use_seq {
                        let cursor = last_seq.unwrap_or(0);
                        let mut expected_next = cursor + 1;
                        for seg in &parsed.segments {
                            if seg.seq > cursor {
                                if seg.is_ad {
                                    last_seq = Some(seg.seq);
                                    skipped_gap = true;
                                    saw_ad_gap = true;
                                } else {
                                    if seg.seq > expected_next
                                        && pipe.bytes_received.load(Ordering::Relaxed) > 0
                                    {
                                        skipped_gap = true;
                                    }
                                    expected_next = seg.seq + 1;
                                    to_fetch.push(seg);
                                }
                            }
                        }
                    } else {
                        for seg in &parsed.segments {
                            if !seg.is_ad && !seen_urls.contains(&seg.url) {
                                to_fetch.push(seg);
                            }
                        }
                    }

                    // If we skipped an ad break or dropped a segment while playing,
                    // trigger a clean live-edge resync so mpv resets A/V clocks cleanly.
                    if skipped_gap
                        && !to_fetch.is_empty()
                        && pipe.bytes_received.load(Ordering::Relaxed) > 0
                    {
                        pipe.needs_resync.store(true, Ordering::SeqCst);
                        return Ok(());
                    }

                    let all_ads = parsed.has_ad
                        && parsed
                            .segments
                            .iter()
                            .all(|s| s.is_ad || s.is_prefetch);
                    if all_ads && to_fetch.is_empty() {
                        pipe.set_status("Ad break...");
                        last_data_at = Instant::now();
                    }

                    let is_mpegts = parsed.init_map_url.is_none();
                    let mut token_expired = false;
                    let mut need_fallback_reg = false;
                    for seg in to_fetch {
                        if stop.load(Ordering::Relaxed)
                            || pipe.is_closed()
                            || paused.load(Ordering::Relaxed)
                        {
                            break;
                        }
                        let (res, got_bytes) =
                            stream_segment(client, &seg.url, is_mpegts, pipe, stop);
                        match res {
                            Ok(status) if (200..=299).contains(&status) && got_bytes => {
                                if use_seq {
                                    last_seq = Some(seg.seq);
                                } else {
                                    remember_seen(&mut seen_urls, &seg.url);
                                }
                                last_data_at = Instant::now();
                                reconnects = 0;
                                zero_byte_attempts = 0;
                                pipe.set_status("LIVE");
                            }
                            Ok(403 | 410) => {
                                token_expired = true;
                                break;
                            }
                            Ok(404) if seg.is_prefetch => {
                                if last_seq.is_none() {
                                    need_fallback_reg = true;
                                }
                                break;
                            }
                            Ok(_) | Err(_) => {
                                if stop.load(Ordering::Relaxed) || pipe.is_closed() {
                                    break;
                                }
                                if got_bytes {
                                    pipe.needs_resync.store(true, Ordering::SeqCst);
                                    return Ok(());
                                }
                                break;
                            }
                        }
                    }

                    if need_fallback_reg && last_seq.is_none() {
                        if let Some(last_reg) = parsed
                            .segments
                            .iter()
                            .rev()
                            .find(|s| !s.is_prefetch && !s.is_ad)
                        {
                            let (res, got_bytes) =
                                stream_segment(client, &last_reg.url, is_mpegts, pipe, stop);
                            if let Ok(status) = res {
                                if (200..=299).contains(&status) && got_bytes {
                                    if use_seq {
                                        last_seq = Some(last_reg.seq);
                                    } else {
                                        remember_seen(&mut seen_urls, &last_reg.url);
                                    }
                                    last_data_at = Instant::now();
                                    reconnects = 0;
                                    zero_byte_attempts = 0;
                                    pipe.set_status("LIVE");
                                }
                            }
                        }
                    }

                    if token_expired {
                        break;
                    }

                    // Watchdog: if no live data arrives for 7s, refresh token / playlist
                    if last_data_at.elapsed() > Duration::from_secs(7) {
                        break;
                    }

                    let elapsed = poll_start.elapsed();
                    if elapsed < Duration::from_millis(300) {
                        sleep_interruptible(Duration::from_millis(300) - elapsed, stop, pipe);
                    }
                }
                Ok((403 | 404 | 410, _)) => break,
                _ => {
                    consecutive_errors += 1;
                    if consecutive_errors >= 4 {
                        break;
                    }
                    sleep_interruptible(Duration::from_millis(400), stop, pipe);
                }
            }
        }

        if pipe.bytes_received.load(Ordering::Relaxed) == bytes_before_session {
            zero_byte_attempts += 1;
            if zero_byte_attempts >= 2 {
                return Err(StreamErr::Recoverable("No stream data received".to_string()));
            }
        } else {
            zero_byte_attempts = 0;
        }

        reconnects += 1;
        pipe.set_status("Reconnecting...");
        let backoff_ms = (reconnects.min(6) as u64) * 1000;
        sleep_interruptible(Duration::from_millis(backoff_ms), stop, pipe);
    }

    Ok(())
}

fn remember_seen(seen: &mut VecDeque<String>, url: &str) {
    if seen.len() >= 64 {
        seen.pop_front();
    }
    seen.push_back(url.to_string());
}

fn sleep_interruptible(dur: Duration, stop: &AtomicBool, pipe: &StreamPipe) {
    pipe.wait_interruptible(dur, stop);
}

fn find_streamlink() -> Option<PathBuf> {
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join("streamlink.exe");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    let mut candidates = vec![
        PathBuf::from(r"C:\Program Files\Streamlink\bin\streamlink.exe"),
        PathBuf::from(r"C:\Program Files (x86)\Streamlink\bin\streamlink.exe"),
    ];
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let py_root = PathBuf::from(local).join("Programs").join("Python");
        if let Ok(entries) = std::fs::read_dir(py_root) {
            for e in entries.flatten() {
                candidates.push(e.path().join("Scripts").join("streamlink.exe"));
            }
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

fn run_streamlink_fallback(
    url: &str,
    quality: &str,
    pipe: &Arc<StreamPipe>,
    stop: &Arc<AtomicBool>,
) -> Result<(), String> {
    let exe = find_streamlink().ok_or_else(|| {
        pipe.set_status("Streamlink not found");
        "streamlink.exe not found".to_string()
    })?;

    pipe.set_status("Streamlink...");
    let q = if quality.trim().is_empty() || quality.eq_ignore_ascii_case("source") {
        "best"
    } else {
        quality
    };
    *pipe.active_quality.lock().unwrap() = q.to_string();

    let mut child = Command::new(exe)
        .args([
            "--twitch-low-latency",
            "--twitch-disable-ads",
            "--hls-live-edge",
            "2",
            "--stream-segment-threads",
            "2",
            "--stdout",
            url,
            q,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("Failed to launch streamlink: {e}"))?;

    let mut stdout = child.stdout.take().ok_or("No stdout")?;
    let mut buf = [0u8; 32 * 1024];
    let mut live_marked = false;

    loop {
        if stop.load(Ordering::Relaxed) || pipe.is_closed() {
            let _ = child.kill();
            break;
        }
        match stdout.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if !live_marked {
                    pipe.set_status("LIVE");
                    live_marked = true;
                }
                if !pipe.push(&buf[..n]) {
                    let _ = child.kill();
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let _ = child.wait();
    Ok(())
}

#[cfg(test)]
pub fn bench_parse_playlists(master: &str, media: &str) -> usize {
    let vars = parse_master_m3u8(master);
    let mp = parse_media_playlist(media, "https://edge.ttvnw.net/live/index.m3u8");
    vars.len() + mp.segments.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ts_aligner_skips_garbage_and_aligns_188() {
        let pipe = StreamPipe::new();
        let mut aligner = TsAligner::new();

        // 5 bytes of garbage + 2 full TS packets (376 bytes) + 50 leftover bytes
        let mut pkt = vec![0x00, 0x01, 0x02, 0x03, 0x04];
        for i in 0..2 {
            pkt.push(0x47);
            pkt.extend(std::iter::repeat(i as u8 + 1).take(187));
        }
        pkt.push(0x47);
        pkt.extend(std::iter::repeat(0xAA).take(49));

        assert!(aligner.push_chunk(&pkt, &pipe));
        assert_eq!(pipe.bytes_received.load(Ordering::Relaxed), 376);

        // Complete the 3rd packet with remaining 138 bytes
        let rest = vec![0xBB; 138];
        assert!(aligner.push_chunk(&rest, &pipe));
        assert_eq!(pipe.bytes_received.load(Ordering::Relaxed), 564);

        let mut out = vec![0u8; 564];
        let n = pipe.read_blocking(&mut out);
        assert_eq!(n, 564);
        assert_eq!(out[0], 0x47);
        assert_eq!(out[188], 0x47);
        assert_eq!(out[376], 0x47);
    }

    #[test]
    fn parse_attr_respects_key_boundaries() {
        let line = r#"#EXT-X-MEDIA:TYPE=VIDEO,SUBNAME="wrong",NAME="1080p60",GROUP-ID="chunked""#;
        assert_eq!(parse_attr(line, "NAME").as_deref(), Some("1080p60"));
        assert_eq!(parse_attr(line, "GROUP-ID").as_deref(), Some("chunked"));
        assert_eq!(parse_attr(line, "MISSING"), None);
    }

    #[test]
    fn parse_master_and_pick_variant() {
        let m3u8 = "\
#EXTM3U
#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID=\"chunked\",NAME=\"1080p60 (source)\"
#EXT-X-STREAM-INF:BANDWIDTH=6500000,RESOLUTION=1920x1080,FRAME-RATE=60.000,VIDEO=\"chunked\"
https://edge.ttvnw.net/src.m3u8
#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID=\"720p60\",NAME=\"720p60\"
#EXT-X-STREAM-INF:BANDWIDTH=3200000,RESOLUTION=1280x720,FRAME-RATE=60.000,VIDEO=\"720p60\"
https://edge.ttvnw.net/720.m3u8
";
        let vars = parse_master_m3u8(m3u8);
        assert_eq!(vars.len(), 2);
        assert_eq!(vars[0].group_id, "chunked");
        assert_eq!(pick_variant(&vars, "best").group_id, "chunked");
        assert_eq!(pick_variant(&vars, "720p60").group_id, "720p60");
    }

    #[test]
    fn parse_media_playlist_seq_prefetch_and_ads() {
        let m3u8 = "\
#EXTM3U
#EXT-X-MEDIA-SEQUENCE:100
#EXT-X-PROGRAM-DATE-TIME:2026-12-08T22:00:00.500Z
#EXTINF:2.000,live
seg100.ts
#EXTINF:2.000,Amazon|stitched-ad
ad101.ts
#EXT-X-TWITCH-PREFETCH:https://edge.ttvnw.net/pref102.ts
";
        let p = parse_media_playlist(m3u8, "https://edge.ttvnw.net/live/index.m3u8");
        assert_eq!(p.media_sequence, Some(100));
        assert!(p.has_ad);
        assert_eq!(p.prefetch_count, 1);
        assert_eq!(p.segments.len(), 3);
        assert_eq!(p.segments[0].seq, 100);
        assert!(!p.segments[0].is_ad);
        assert_eq!(p.segments[0].url, "https://edge.ttvnw.net/live/seg100.ts");
        assert_eq!(p.segments[1].seq, 101);
        assert!(p.segments[1].is_ad);
        assert_eq!(p.segments[2].seq, 102);
        assert!(p.segments[2].is_prefetch);
        assert!(p.latest_program_epoch_ms.is_some());
    }

    #[test]
    fn stream_target_parsing() {
        match StreamTarget::parse("https://www.twitch.tv/popout/feinberg/chat") {
            Some(StreamTarget::Twitch(c)) => assert_eq!(c, "feinberg"),
            other => panic!("unexpected {other:?}"),
        }
        match StreamTarget::parse("@Pirate_OW_") {
            Some(StreamTarget::Twitch(c)) => assert_eq!(c, "pirate_ow_"),
            other => panic!("unexpected {other:?}"),
        }
        match StreamTarget::parse("https://kick.com/xqc") {
            Some(StreamTarget::ExternalUrl(u)) => assert_eq!(u, "https://kick.com/xqc"),
            other => panic!("unexpected {other:?}"),
        }
        assert!(StreamTarget::parse("https://twitch.tv/directory").is_some()); // ExternalUrl fallback
        assert!(StreamTarget::parse("a").is_none());
    }

    #[test]
    fn stream_pipe_wait_interruptible_wakes_instantly_on_close() {
        let pipe = StreamPipe::new();
        let stop = Arc::new(AtomicBool::new(false));
        let p2 = pipe.clone();
        let s2 = stop.clone();
        let t0 = Instant::now();
        let h = std::thread::spawn(move || {
            p2.wait_interruptible(Duration::from_secs(10), &s2);
        });
        std::thread::sleep(Duration::from_millis(15));
        pipe.close();
        h.join().unwrap();
        assert!(t0.elapsed() < Duration::from_millis(250));
    }

    #[test]
    fn stream_pipe_threaded_roundtrip_and_close() {
        let pipe = StreamPipe::new();
        let p2 = pipe.clone();
        let t = std::thread::spawn(move || {
            assert!(p2.push(b"hello-world"));
            p2.close();
        });
        let mut buf = [0u8; 32];
        let n = pipe.read_blocking(&mut buf);
        assert_eq!(&buf[..n], b"hello-world");
        assert_eq!(pipe.read_blocking(&mut buf), 0); // closed -> EOF
        t.join().unwrap();
    }
}
