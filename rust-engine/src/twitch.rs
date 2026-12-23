use crate::http::{percent_encode, resolve_url, CancelToken, HttpClient};
use crate::timeutil::parse_iso8601_utc_ms;
use std::collections::VecDeque;
use std::io::Read;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};

const TWITCH_CLIENT_ID: &str = "kimne78kx3ncx6brgo4mv6wki5h1ko";
const PLAYBACK_ACCESS_TOKEN_HASH: &str =
    "0828119ded1c13477966434e15800ff57ddacf13ba1911c129dc2200705b0712";
const PIPE_CAPACITY: usize = 2 * 1024 * 1024;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
pub const LIVE_DVR_MAX_BYTES: usize = 256 * 1024 * 1024;
pub const LIVE_DVR_MAX_DURATION_MS: u64 = 900_000;

fn twitch_client_id() -> String {
    std::env::var("MOLTO_TWITCH_CLIENT_ID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| TWITCH_CLIENT_ID.to_string())
}

fn twitch_oauth_header() -> Option<String> {
    std::env::var("MOLTO_TWITCH_OAUTH")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|tok| {
            if tok.starts_with("OAuth ") || tok.starts_with("Bearer ") {
                tok
            } else {
                format!("OAuth {tok}")
            }
        })
}

fn build_twitch_gql_headers() -> Vec<(String, String)> {
    let mut hdrs = vec![
        ("Client-ID".to_string(), twitch_client_id()),
        ("Content-Type".to_string(), "application/json".to_string()),
        ("Accept".to_string(), "*/*".to_string()),
    ];
    if let Some(auth) = twitch_oauth_header() {
        hdrs.push(("Authorization".to_string(), auth));
    }
    hdrs
}

fn extract_gql_error_message(v: &serde_json::Value) -> Option<String> {
    let errs = v.get("errors")?.as_array()?;
    let mut msgs = Vec::new();
    for err in errs {
        if let Some(m) = err.get("message").and_then(|x| x.as_str()) {
            let m = m.trim();
            if !m.is_empty() {
                msgs.push(m.to_string());
            }
        }
    }
    if msgs.is_empty() {
        None
    } else {
        Some(msgs.join("; "))
    }
}

/// Owned handle to a running stream ingestion worker thread (`molto-llhls-*`),
/// supporting immediate I/O + child-process cancellation and bounded synchronous join.
pub struct StreamWorkerHandle {
    join_handle: Option<std::thread::JoinHandle<()>>,
    done: Arc<(Mutex<bool>, Condvar)>,
    cancel: Arc<CancelToken>,
}

impl StreamWorkerHandle {
    /// Signals cancellation (terminating any active child process and aborting blocking I/O),
    /// then waits up to `max_wait` for the worker thread to exit and joins it cleanly.
    pub fn stop_and_join(&mut self, max_wait: Duration) -> bool {
        self.cancel.cancel();
        let deadline = Instant::now() + max_wait;
        let (lock, cv) = &*self.done;
        let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !*finished {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let slice = rem.min(Duration::from_millis(25));
            let (g, _) = cv
                .wait_timeout(finished, slice)
                .unwrap_or_else(|e| e.into_inner());
            finished = g;
            if !*finished {
                // Re-pulse I/O & child cancel in case worker entered a syscall just after cancel().
                self.cancel.terminate_child();
                self.cancel.cancel_io();
            }
        }
        let is_done = *finished;
        drop(finished);
        if is_done {
            if let Some(h) = self.join_handle.take() {
                let _ = h.join();
            }
        }
        is_done
    }

    pub fn cancel_io(&self) {
        self.cancel.cancel_io();
    }
}

struct WorkerDoneGuard(Arc<(Mutex<bool>, Condvar)>);

impl Drop for WorkerDoneGuard {
    fn drop(&mut self) {
        let (lock, cv) = &*self.0;
        let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
        *done = true;
        cv.notify_all();
    }
}

/// Windows Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` so spawned `streamlink.exe`
/// children can never leak as orphans if the host process exits abruptly.
struct ChildJobGuard(HANDLE);

impl ChildJobGuard {
    fn assign(child: &Child) -> Option<Self> {
        unsafe {
            let job = CreateJobObjectW(None, None).ok()?;
            if job.is_invalid() || job.0.is_null() {
                return None;
            }
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
            .is_ok();
            if !ok {
                let _ = CloseHandle(job);
                return None;
            }
            let proc_handle = HANDLE(child.as_raw_handle() as *mut _);
            if AssignProcessToJobObject(job, proc_handle).is_err() {
                let _ = CloseHandle(job);
                return None;
            }
            Some(Self(job))
        }
    }
}

impl Drop for ChildJobGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// RAII child reaper that guarantees `child.kill()` + `child.wait()` on every exit/error path.
struct ChildKillOnDrop(Option<Child>);

impl ChildKillOnDrop {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn as_ref(&self) -> Option<&Child> {
        self.0.as_ref()
    }

    fn kill_and_wait(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Drop for ChildKillOnDrop {
    fn drop(&mut self) {
        self.kill_and_wait();
    }
}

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
    pub is_vod: AtomicBool,
    pub needs_resync: AtomicBool,
    pub bytes_received: AtomicU64,
    pub estimated_latency_ms: AtomicU64,
    estimated_bitrate_bps: AtomicU64,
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
            is_vod: AtomicBool::new(false),
            needs_resync: AtomicBool::new(false),
            bytes_received: AtomicU64::new(0),
            estimated_latency_ms: AtomicU64::new(0),
            estimated_bitrate_bps: AtomicU64::new(0),
            status: Mutex::new("Connecting...".to_string()),
            variants: Mutex::new(Vec::new()),
            active_quality: Mutex::new("Source".to_string()),
        })
    }

    pub fn fork_metadata_from(old: &StreamPipe, initial_status: &str) -> Arc<Self> {
        let variants = old
            .variants
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let active_quality = old
            .active_quality
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        Arc::new(Self {
            buf: Mutex::new(RingBuf::new()),
            not_empty: Condvar::new(),
            not_full: Condvar::new(),
            close_lock: Mutex::new(()),
            close_cv: Condvar::new(),
            closed: AtomicBool::new(false),
            is_vod: AtomicBool::new(old.is_vod.load(Ordering::Relaxed)),
            needs_resync: AtomicBool::new(false),
            bytes_received: AtomicU64::new(0),
            estimated_latency_ms: AtomicU64::new(0),
            estimated_bitrate_bps: AtomicU64::new(old.estimated_bitrate_bps()),
            status: Mutex::new(initial_status.to_string()),
            variants: Mutex::new(variants),
            active_quality: Mutex::new(active_quality),
        })
    }

    pub fn buffered_bytes(&self) -> usize {
        self.buf.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn estimated_bitrate_bps(&self) -> u64 {
        self.estimated_bitrate_bps.load(Ordering::Relaxed)
    }

    pub fn set_estimated_bitrate_bps(&self, bps: u64) {
        self.estimated_bitrate_bps.store(bps, Ordering::Relaxed);
    }

    pub fn set_status(&self, s: impl Into<String>) {
        let next = s.into();
        let mut g = self.status.lock().unwrap_or_else(|e| e.into_inner());
        if *g != next {
            *g = next;
        }
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        // Acquire locks briefly so waiters never miss the notification
        {
            let _g = self.buf.lock().unwrap_or_else(|e| e.into_inner());
            self.not_empty.notify_all();
            self.not_full.notify_all();
        }
        {
            let _g = self.close_lock.lock().unwrap_or_else(|e| e.into_inner());
            self.close_cv.notify_all();
        }
    }

    /// Event-driven interruptible wait (zero 25ms polling wakeups; instant 0ms wakeup on close!).
    pub fn wait_interruptible(&self, dur: Duration, stop: &AtomicBool) {
        if dur.is_zero() || stop.load(Ordering::Relaxed) || self.is_closed() {
            return;
        }
        let deadline = Instant::now() + dur;
        let mut g = self.close_lock.lock().unwrap_or_else(|e| e.into_inner());
        while !stop.load(Ordering::Relaxed) && !self.is_closed() {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let (ng, res) = self
                .close_cv
                .wait_timeout(g, rem)
                .unwrap_or_else(|e| e.into_inner());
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
            let mut guard = self.buf.lock().unwrap_or_else(|e| e.into_inner());
            while offset < data.len() {
                while guard.len() >= PIPE_CAPACITY && !self.is_closed() {
                    if wake_reader {
                        wake_reader = false;
                        self.not_empty.notify_one();
                    }
                    guard.waiting_writer = true;
                    guard = self
                        .not_full
                        .wait(guard)
                        .unwrap_or_else(|e| e.into_inner());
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
            let mut guard = self.buf.lock().unwrap_or_else(|e| e.into_inner());
            while guard.is_empty() && !self.is_closed() {
                guard.waiting_reader = true;
                guard = self
                    .not_empty
                    .wait(guard)
                    .unwrap_or_else(|e| e.into_inner());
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

    /// Extracts 188-byte aligned MPEG-TS packets into `out` (starting on 0x47), buffering any remainder.
    fn align_into(&mut self, chunk: &[u8], out: &mut Vec<u8>) {
        if chunk.is_empty() {
            return;
        }
        let data: &[u8] = if !self.synced {
            if let Some(pos) = chunk.iter().position(|&b| b == 0x47) {
                self.synced = true;
                &chunk[pos..]
            } else {
                return;
            }
        } else {
            chunk
        };

        if !self.rem.is_empty() {
            self.rem.extend_from_slice(data);
            let aligned = (self.rem.len() / 188) * 188;
            if aligned > 0 {
                out.extend_from_slice(&self.rem[..aligned]);
                self.rem.drain(..aligned);
            }
            return;
        }

        let aligned = (data.len() / 188) * 188;
        if aligned > 0 {
            out.extend_from_slice(&data[..aligned]);
        }
        if aligned < data.len() {
            self.rem.extend_from_slice(&data[aligned..]);
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TimelineInfo {
    pub start_ms: u64,
    pub position_ms: u64,
    pub end_ms: u64,
    pub is_vod: bool,
    pub is_seekable: bool,
    pub is_behind_live: bool,
}

#[derive(Debug, Clone)]
pub struct VodSegmentEntry {
    pub seq: u64,
    pub start_ms: u64,
    pub duration_ms: u64,
    pub url: String,
}

#[derive(Debug, Clone)]
struct DvrSegment {
    seq: u64,
    start_ms: u64,
    duration_ms: u64,
    data: Vec<u8>,
}

struct VodSeekCmd {
    target_ms: u64,
    target_seq: u64,
    new_pipe: Arc<StreamPipe>,
    seg_cancel: Arc<AtomicBool>,
}

struct SeekHubInner {
    is_vod: bool,
    anchor_ms: u64,
    anchor_seq: u64,
    is_behind_live: bool,

    // VOD state
    vod_segments: Vec<VodSegmentEntry>,
    vod_duration_ms: u64,
    pending_vod_seek: Option<VodSeekCmd>,

    // Live DVR ring buffer
    dvr_init_map: Option<Vec<u8>>,
    dvr_segments: VecDeque<DvrSegment>,
    dvr_total_bytes: usize,
    dvr_next_ms: u64,
    dvr_next_seq: u64,
    dvr_max_bytes: usize,
    dvr_max_duration_ms: u64,

    // Live-edge sink pipe (Some at live edge, None when timeshifted in DVR)
    live_sink: Option<Arc<StreamPipe>>,
    live_sink_needs_init: bool,

    // Active DVR playback feeder handles (when timeshifted in Live DVR)
    dvr_feeder_stop: Option<Arc<AtomicBool>>,
    dvr_feeder_pipe: Option<Arc<StreamPipe>>,
}

pub struct SeekHub {
    inner: Mutex<SeekHubInner>,
    cv: Condvar,
    initial_vod_seek_ms: AtomicU64,
}

fn find_vod_segment_idx(segs: &[VodSegmentEntry], target_ms: u64) -> Option<usize> {
    if segs.is_empty() {
        return None;
    }
    let idx = segs.partition_point(|s| s.start_ms <= target_ms);
    Some(idx.saturating_sub(1).min(segs.len() - 1))
}

fn find_dvr_segment_idx(segs: &VecDeque<DvrSegment>, target_ms: u64) -> Option<usize> {
    if segs.is_empty() {
        return None;
    }
    let mut best = 0usize;
    for (i, seg) in segs.iter().enumerate() {
        if seg.start_ms <= target_ms {
            best = i;
        } else {
            break;
        }
    }
    Some(best)
}

impl SeekHub {
    pub fn new(initial_pipe: Arc<StreamPipe>, initial_vod_seek_ms: u64) -> Arc<Self> {
        Self::with_limits(
            initial_pipe,
            initial_vod_seek_ms,
            LIVE_DVR_MAX_BYTES,
            LIVE_DVR_MAX_DURATION_MS,
        )
    }

    fn with_limits(
        initial_pipe: Arc<StreamPipe>,
        initial_vod_seek_ms: u64,
        dvr_max_bytes: usize,
        dvr_max_duration_ms: u64,
    ) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(SeekHubInner {
                is_vod: false,
                anchor_ms: 0,
                anchor_seq: 0,
                is_behind_live: false,
                vod_segments: Vec::new(),
                vod_duration_ms: 0,
                pending_vod_seek: None,
                dvr_init_map: None,
                dvr_segments: VecDeque::new(),
                dvr_total_bytes: 0,
                dvr_next_ms: 0,
                dvr_next_seq: 1,
                dvr_max_bytes,
                dvr_max_duration_ms,
                live_sink: Some(initial_pipe),
                live_sink_needs_init: false,
                dvr_feeder_stop: None,
                dvr_feeder_pipe: None,
            }),
            cv: Condvar::new(),
            initial_vod_seek_ms: AtomicU64::new(initial_vod_seek_ms),
        })
    }

    pub fn is_behind_live(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_behind_live
    }

    pub fn is_vod(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_vod
    }

    pub fn set_vod_mode(&self, is_vod: bool) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.is_vod = is_vod;
        if is_vod {
            g.is_behind_live = false;
            g.live_sink = None;
        }
    }

    fn take_initial_vod_seek_ms(&self) -> u64 {
        self.initial_vod_seek_ms.swap(0, Ordering::AcqRel)
    }

    fn update_vod_timeline(&self, segments: Vec<VodSegmentEntry>, total_duration_ms: u64) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.is_vod = true;
        g.vod_segments = segments;
        g.vod_duration_ms = total_duration_ms;
    }

    fn set_vod_anchor(&self, start_ms: u64, seq: u64) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.anchor_ms = start_ms;
        g.anchor_seq = seq;
    }

    pub fn timeline(&self, playback_elapsed_ms: u64) -> TimelineInfo {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.is_vod {
            let end_ms = g.vod_duration_ms;
            let is_seekable = !g.vod_segments.is_empty() && end_ms > 0;
            let pos = g
                .anchor_ms
                .saturating_add(playback_elapsed_ms)
                .min(end_ms);
            TimelineInfo {
                start_ms: 0,
                position_ms: pos,
                end_ms,
                is_vod: true,
                is_seekable,
                is_behind_live: false,
            }
        } else {
            let start_ms = g.dvr_segments.front().map(|s| s.start_ms).unwrap_or(0);
            let end_ms = g.dvr_next_ms;
            let is_seekable =
                g.dvr_segments.len() >= 2 && end_ms > start_ms.saturating_add(2000);
            let pos = if g.is_behind_live {
                g.anchor_ms
                    .saturating_add(playback_elapsed_ms)
                    .clamp(start_ms, end_ms)
            } else {
                end_ms
            };
            TimelineInfo {
                start_ms,
                position_ms: pos,
                end_ms,
                is_vod: false,
                is_seekable,
                is_behind_live: g.is_behind_live,
            }
        }
    }

    /// Computes a smart target timestamp for relative skip buttons (`-10s`, `+10s`, etc.),
    /// guaranteeing a step onto an adjacent segment on 10s VOD chunks instead of landing in place.
    /// Returns `Ok(Some(target_ms))` to seek, `Ok(None)` to snap to Live Edge, or `Err(())` if not seekable.
    pub fn resolve_relative_target(
        &self,
        playback_elapsed_ms: u64,
        delta_ms: i64,
    ) -> Result<Option<u64>, ()> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.is_vod {
            if g.vod_segments.is_empty() || g.vod_duration_ms == 0 {
                return Err(());
            }
            let cur_pos = g
                .anchor_ms
                .saturating_add(playback_elapsed_ms)
                .min(g.vod_duration_ms);
            let cur_idx = find_vod_segment_idx(&g.vod_segments, cur_pos).unwrap_or(0);
            let raw_target = (cur_pos as i64)
                .saturating_add(delta_ms)
                .clamp(0, g.vod_duration_ms as i64) as u64;
            let mut cand_idx = find_vod_segment_idx(&g.vod_segments, raw_target).unwrap_or(0);

            if delta_ms < 0 && cand_idx == cur_idx && cur_idx > 0 {
                if cur_pos.saturating_sub(g.vod_segments[cur_idx].start_ms) < 4000 {
                    cand_idx = cur_idx - 1;
                }
            } else if delta_ms > 0
                && cand_idx == cur_idx
                && cur_idx + 1 < g.vod_segments.len()
            {
                cand_idx = cur_idx + 1;
            }
            Ok(Some(g.vod_segments[cand_idx].start_ms))
        } else {
            let start_ms = g.dvr_segments.front().map(|s| s.start_ms).unwrap_or(0);
            let end_ms = g.dvr_next_ms;
            if g.dvr_segments.len() < 2 || end_ms <= start_ms.saturating_add(2000) {
                return Err(());
            }
            let cur_pos = if g.is_behind_live {
                g.anchor_ms
                    .saturating_add(playback_elapsed_ms)
                    .clamp(start_ms, end_ms)
            } else {
                end_ms
            };
            let raw_target = (cur_pos as i64)
                .saturating_add(delta_ms)
                .clamp(start_ms as i64, end_ms as i64) as u64;
            if delta_ms > 0 && raw_target.saturating_add(2500) >= end_ms {
                return Ok(None); // Snap back to live edge
            }
            let cur_idx = find_dvr_segment_idx(&g.dvr_segments, cur_pos).unwrap_or(0);
            let mut cand_idx = find_dvr_segment_idx(&g.dvr_segments, raw_target).unwrap_or(0);
            if delta_ms < 0 && cand_idx == cur_idx && cur_idx > 0 {
                cand_idx = cur_idx - 1;
            } else if delta_ms > 0
                && cand_idx == cur_idx
                && cur_idx + 1 < g.dvr_segments.len()
            {
                cand_idx = cur_idx + 1;
            }
            Ok(Some(g.dvr_segments[cand_idx].start_ms))
        }
    }

    pub fn request_vod_seek(
        &self,
        target_ms: u64,
        new_pipe: Arc<StreamPipe>,
        new_seg_cancel: Arc<AtomicBool>,
        old_pipe: &StreamPipe,
        old_seg_cancel: &AtomicBool,
    ) -> bool {
        let ok = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !g.is_vod || g.vod_segments.is_empty() {
                false
            } else {
                let idx = find_vod_segment_idx(&g.vod_segments, target_ms).unwrap_or(0);
                let seg_seq = g.vod_segments[idx].seq;
                let seg_start = g.vod_segments[idx].start_ms;
                g.anchor_ms = seg_start;
                g.anchor_seq = seg_seq;
                g.pending_vod_seek = Some(VodSeekCmd {
                    target_ms: seg_start,
                    target_seq: seg_seq,
                    new_pipe,
                    seg_cancel: new_seg_cancel,
                });
                true
            }
        };
        if ok {
            self.cv.notify_all();
            old_seg_cancel.store(true, Ordering::SeqCst);
            old_pipe.close();
        }
        ok
    }

    fn has_vod_seek(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending_vod_seek
            .is_some()
    }

    fn take_vod_seek(&self) -> Option<VodSeekCmd> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending_vod_seek
            .take()
    }

    fn set_dvr_init_map(&self, bytes: Vec<u8>) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.dvr_init_map = Some(bytes);
    }

    fn push_dvr_segment(&self, _hls_seq: u64, duration_ms: u64, data: Vec<u8>) {
        if data.is_empty() {
            return;
        }
        {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let dur = duration_ms.clamp(250, 30_000);
            let start_ms = g.dvr_next_ms;
            // Always assign a strictly monotonic internal DVR sequence ID so Twitch edge
            // server MEDIA-SEQUENCE resets (after ~4-5 min playlist rotation / reconnect)
            // never break or stall `run_live_dvr_feeder`'s `s.seq >= next_seq` scan!
            let internal_seq = g.dvr_next_seq;
            g.dvr_next_seq = g.dvr_next_seq.saturating_add(1);
            g.dvr_next_ms = g.dvr_next_ms.saturating_add(dur);
            g.dvr_total_bytes = g.dvr_total_bytes.saturating_add(data.len());
            g.dvr_segments.push_back(DvrSegment {
                seq: internal_seq,
                start_ms,
                duration_ms: dur,
                data,
            });

            while g.dvr_segments.len() > 2 {
                let oldest_ms = g.dvr_segments.front().map(|s| s.start_ms).unwrap_or(0);
                let span_ms = g.dvr_next_ms.saturating_sub(oldest_ms);
                if g.dvr_total_bytes <= g.dvr_max_bytes && span_ms <= g.dvr_max_duration_ms {
                    break;
                }
                if let Some(evicted) = g.dvr_segments.pop_front() {
                    g.dvr_total_bytes = g.dvr_total_bytes.saturating_sub(evicted.data.len());
                }
            }
        }
        self.cv.notify_all();
    }

    /// Returns `(live_pipe, optional_init_map_bytes)` if currently playing at live edge.
    fn acquire_live_sink(&self) -> Option<(Arc<StreamPipe>, Option<Vec<u8>>)> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let pipe = g.live_sink.as_ref()?.clone();
        if pipe.is_closed() {
            g.live_sink = None;
            return None;
        }
        let init = if g.live_sink_needs_init {
            g.live_sink_needs_init = false;
            g.dvr_init_map.clone()
        } else {
            None
        };
        Some((pipe, init))
    }

    fn current_live_sink(&self) -> Option<Arc<StreamPipe>> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.live_sink.as_ref().filter(|p| !p.is_closed()).cloned()
    }

    fn wait_live_poll(&self, dur: Duration, stop: &AtomicBool) {
        if dur.is_zero() || stop.load(Ordering::Relaxed) {
            return;
        }
        let deadline = Instant::now() + dur;
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        while !stop.load(Ordering::Relaxed) {
            if g.live_sink_needs_init {
                break;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let (ng, res) = self
                .cv
                .wait_timeout(g, rem)
                .unwrap_or_else(|e| e.into_inner());
            g = ng;
            if res.timed_out() {
                break;
            }
        }
    }

    /// Starts (or re-seeks) Live DVR playback from `target_ms` without interrupting live ingest.
    pub fn start_live_dvr_seek(
        hub: &Arc<Self>,
        target_ms: u64,
        new_pipe: Arc<StreamPipe>,
        stop: Arc<AtomicBool>,
        paused: Arc<AtomicBool>,
    ) -> bool {
        let (start_seq, init_map, feeder_stop, old_live, old_feeder_pipe) = {
            let mut g = hub.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.is_vod || g.dvr_segments.is_empty() {
                return false;
            }
            let idx = find_dvr_segment_idx(&g.dvr_segments, target_ms).unwrap_or(0);
            let seg = &g.dvr_segments[idx];
            let start_seq = seg.seq;
            let seg_start_ms = seg.start_ms;

            if let Some(prev_stop) = g.dvr_feeder_stop.take() {
                prev_stop.store(true, Ordering::SeqCst);
            }
            let old_feeder_pipe = g.dvr_feeder_pipe.take();
            let old_live = g.live_sink.take();

            let feeder_stop = Arc::new(AtomicBool::new(false));
            g.is_behind_live = true;
            g.anchor_ms = seg_start_ms;
            g.anchor_seq = start_seq;
            g.dvr_feeder_stop = Some(feeder_stop.clone());
            g.dvr_feeder_pipe = Some(new_pipe.clone());
            let init_map = g.dvr_init_map.clone();
            (start_seq, init_map, feeder_stop, old_live, old_feeder_pipe)
        };

        hub.cv.notify_all();
        if let Some(p) = old_feeder_pipe {
            p.close();
        }
        if let Some(p) = old_live {
            p.close();
        }

        let hub_c = hub.clone();
        std::thread::Builder::new()
            .name("molto-dvr-feed".to_string())
            .spawn(move || {
                run_live_dvr_feeder(
                    hub_c,
                    start_seq,
                    init_map,
                    new_pipe,
                    stop,
                    feeder_stop,
                    paused,
                );
            })
            .ok();
        true
    }

    /// Snaps a timeshifted Live stream back to live edge while preserving DVR history.
    pub fn return_to_live(&self, new_live_pipe: Arc<StreamPipe>) -> bool {
        let old_feeder_pipe = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.is_vod {
                return false;
            }
            if let Some(prev_stop) = g.dvr_feeder_stop.take() {
                prev_stop.store(true, Ordering::SeqCst);
            }
            let old_feeder_pipe = g.dvr_feeder_pipe.take();
            g.is_behind_live = false;
            g.anchor_ms = g.dvr_next_ms;
            g.live_sink = Some(new_live_pipe);
            g.live_sink_needs_init = true;
            old_feeder_pipe
        };
        self.cv.notify_all();
        if let Some(p) = old_feeder_pipe {
            p.close();
        }
        true
    }

    pub fn shutdown(&self) {
        let (old_live, old_feeder) = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(prev_stop) = g.dvr_feeder_stop.take() {
                prev_stop.store(true, Ordering::SeqCst);
            }
            let old_feeder = g.dvr_feeder_pipe.take();
            let old_live = g.live_sink.take();
            g.pending_vod_seek = None;
            g.dvr_segments.clear();
            g.dvr_total_bytes = 0;
            g.dvr_init_map = None;
            (old_live, old_feeder)
        };
        self.cv.notify_all();
        if let Some(p) = old_feeder {
            p.close();
        }
        if let Some(p) = old_live {
            p.close();
        }
    }
}

fn run_live_dvr_feeder(
    hub: Arc<SeekHub>,
    mut next_seq: u64,
    init_map: Option<Vec<u8>>,
    pipe: Arc<StreamPipe>,
    stop: Arc<AtomicBool>,
    feeder_stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
) {
    if let Some(ref init) = init_map {
        if !pipe.push(init) {
            return;
        }
    }

    while !stop.load(Ordering::Relaxed)
        && !feeder_stop.load(Ordering::Relaxed)
        && !pipe.is_closed()
    {
        if paused.load(Ordering::Relaxed) {
            pipe.wait_interruptible(Duration::from_millis(120), &stop);
            continue;
        }

        let maybe_seg: Option<(u64, Vec<u8>)> = {
            let mut g = hub.inner.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if stop.load(Ordering::Relaxed)
                    || feeder_stop.load(Ordering::Relaxed)
                    || pipe.is_closed()
                {
                    break None;
                }
                if let Some(seg) = g.dvr_segments.iter().find(|s| s.seq >= next_seq) {
                    let seq = seg.seq;
                    let start_ms = seg.start_ms;
                    let data = seg.data.clone();
                    if seq > next_seq {
                        // Oldest segment caught up past our paused/slow DVR cursor; keep anchor accurate.
                        g.anchor_ms = start_ms;
                        g.anchor_seq = seq;
                    }
                    break Some((seq, data));
                }
                let (ng, _) = hub
                    .cv
                    .wait_timeout(g, Duration::from_millis(250))
                    .unwrap_or_else(|e| e.into_inner());
                g = ng;
            }
        };

        let Some((seq, data)) = maybe_seg else {
            break;
        };

        pipe.set_status("DVR");
        if !pipe.push(&data) {
            break;
        }
        next_seq = seq + 1;
    }
    pipe.close();
}

#[derive(Debug, Clone)]
pub enum StreamTarget {
    Twitch(String),
    TwitchVod(String),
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
            if let Some(vod_id) = extract_twitch_vod_id_from_url(s) {
                return Some(StreamTarget::TwitchVod(vod_id));
            }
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
            if let Some(vod_rest) = rest.strip_prefix("videos/") {
                let id = vod_rest.split(['/', '?', '#']).next().unwrap_or("").trim();
                if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) {
                    return Some(StreamTarget::TwitchVod(id.to_string()));
                }
            }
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
            StreamTarget::TwitchVod(id) => format!("VOD {id}"),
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
            StreamTarget::TwitchVod(id) => format!("https://www.twitch.tv/videos/{id}"),
            StreamTarget::ExternalUrl(u) => u.clone(),
        }
    }
}

pub fn is_valid_twitch_login(s: &str) -> bool {
    let len = s.len();
    (2..=25).contains(&len) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

pub fn extract_twitch_vod_id_from_url(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let stripped = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);
    let lower = stripped.to_lowercase();
    let no_sub = lower
        .strip_prefix("www.")
        .or_else(|| lower.strip_prefix("m."))
        .unwrap_or(&lower);
    let rest = no_sub.strip_prefix("twitch.tv/videos/")?;
    let id = rest.split(['/', '?', '#']).next()?.trim();
    if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) {
        Some(id.to_string())
    } else {
        None
    }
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
    hub: Arc<SeekHub>,
    stop: Arc<AtomicBool>,
    seg_cancel: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    cancel: Arc<CancelToken>,
) -> StreamWorkerHandle {
    let done = Arc::new((Mutex::new(false), Condvar::new()));
    let done_c = Arc::clone(&done);
    let cancel_c = Arc::clone(&cancel);

    let join_handle = std::thread::Builder::new()
        .name(format!("molto-llhls-{}", target.display_name()))
        .spawn(move || {
            let _done_guard = WorkerDoneGuard(done_c);
            let _thread_cancel = cancel_c.register_current_thread();
            match (&target, backend) {
                (StreamTarget::Twitch(channel), BackendMode::NativeRustLlHls) => {
                    let mut fallback_url = target.canonical_url();
                    if let Err(StreamErr::Recoverable(err)) = run_twitch_ll_hls(
                        channel,
                        &desired_quality,
                        &pipe,
                        &hub,
                        &stop,
                        &seg_cancel,
                        &paused,
                        &mut fallback_url,
                    ) {
                        let sink = hub.current_live_sink().unwrap_or_else(|| pipe.clone());
                        if !stop.load(Ordering::Relaxed)
                            && !sink.is_closed()
                            && find_streamlink().is_some()
                        {
                            sink.set_status(format!("Fallback: {err}"));
                            let _ = run_streamlink_fallback(
                                &fallback_url,
                                &desired_quality,
                                &sink,
                                &stop,
                                &cancel_c,
                            );
                        }
                    }
                }
                (StreamTarget::TwitchVod(vod_id), BackendMode::NativeRustLlHls) => {
                    match HttpClient::shared() {
                        Ok(client) => {
                            match run_twitch_vod(
                                client,
                                vod_id,
                                &desired_quality,
                                pipe.clone(),
                                &hub,
                                &stop,
                                seg_cancel.clone(),
                                &paused,
                            ) {
                                Ok(()) => {}
                                Err(StreamErr::Offline) => {
                                    pipe.set_status("Offline");
                                }
                                Err(StreamErr::Recoverable(err)) => {
                                    if !stop.load(Ordering::Relaxed)
                                        && !pipe.is_closed()
                                        && find_streamlink().is_some()
                                    {
                                        pipe.set_status(format!("Fallback: {err}"));
                                        let _ = run_streamlink_fallback(
                                            &target.canonical_url(),
                                            &desired_quality,
                                            &pipe,
                                            &stop,
                                            &cancel_c,
                                        );
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            if !stop.load(Ordering::Relaxed)
                                && !pipe.is_closed()
                                && find_streamlink().is_some()
                            {
                                pipe.set_status(format!("Fallback: {err}"));
                                let _ = run_streamlink_fallback(
                                    &target.canonical_url(),
                                    &desired_quality,
                                    &pipe,
                                    &stop,
                                    &cancel_c,
                                );
                            }
                        }
                    }
                }
                (StreamTarget::Twitch(channel), BackendMode::StreamlinkLowLatency) => {
                    let _ = run_streamlink_fallback(
                        &target.canonical_url(),
                        &desired_quality,
                        &pipe,
                        &stop,
                        &cancel_c,
                    );
                    if pipe.bytes_received.load(Ordering::Relaxed) == 0
                        && !stop.load(Ordering::Relaxed)
                        && !pipe.is_closed()
                        && find_streamlink().is_some()
                    {
                        if let Ok(client) = HttpClient::shared() {
                            if let Ok(Some(vod_id)) =
                                fetch_latest_twitch_vod_id(client, channel, &stop)
                            {
                                pipe.is_vod.store(true, Ordering::Relaxed);
                                let vod_url = format!("https://www.twitch.tv/videos/{vod_id}");
                                let _ = run_streamlink_fallback(
                                    &vod_url,
                                    &desired_quality,
                                    &pipe,
                                    &stop,
                                    &cancel_c,
                                );
                            }
                        }
                    }
                }
                _ => {
                    if matches!(target, StreamTarget::TwitchVod(_)) {
                        pipe.is_vod.store(true, Ordering::Relaxed);
                    }
                    let _ = run_streamlink_fallback(
                        &target.canonical_url(),
                        &desired_quality,
                        &pipe,
                        &stop,
                        &cancel_c,
                    );
                }
            }
            pipe.close();
        })
        .ok();

    if join_handle.is_none() {
        let (lock, cv) = &*done;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        *g = true;
        cv.notify_all();
    }

    StreamWorkerHandle {
        join_handle,
        done,
        cancel,
    }
}

const MAX_RESOLVE_FAILURES_FOR_FALLBACK: u32 = 4;
const MAX_ZERO_BYTE_ATTEMPTS_FOR_FALLBACK: u32 = 3;

#[inline]
fn should_fallback_to_streamlink(
    resolve_failures: u32,
    zero_byte_attempts: u32,
    has_streamlink: bool,
) -> bool {
    has_streamlink
        && (resolve_failures >= MAX_RESOLVE_FAILURES_FOR_FALLBACK
            || zero_byte_attempts >= MAX_ZERO_BYTE_ATTEMPTS_FOR_FALLBACK)
}

#[inline]
fn retry_backoff_secs(attempt: u32) -> u64 {
    let shift = attempt.saturating_sub(1).min(4);
    (1u64 << shift).min(10)
}

fn parse_latest_vod_id_from_gql(text: &str) -> Option<String> {
    let v = serde_json::from_str::<serde_json::Value>(text).ok()?;
    let id = v["data"]["user"]["videos"]["edges"][0]["node"]["id"].as_str()?;
    let trimmed = id.trim();
    if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        Some(trimmed.to_string())
    } else {
        None
    }
}

fn fetch_latest_twitch_vod_id(
    client: &HttpClient,
    channel: &str,
    stop: &AtomicBool,
) -> Result<Option<String>, String> {
    let owned_headers = build_twitch_gql_headers();
    let headers: Vec<(&str, &str)> = owned_headers
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let queries = [
        "query LatestVodArchive($login: String!) { user(login: $login) { id videos(first: 1, type: ARCHIVE, sort: TIME) { edges { node { id } } } } }",
        "query LatestVodAny($login: String!) { user(login: $login) { id videos(first: 1, sort: TIME) { edges { node { id } } } } }",
    ];
    for (idx, query) in queries.iter().enumerate() {
        if stop.load(Ordering::Relaxed) {
            return Err("stopped".to_string());
        }
        let body = serde_json::json!({
            "query": query,
            "variables": { "login": channel }
        })
        .to_string();
        match client.post_json("https://gql.twitch.tv/gql", &headers, &body, stop) {
            Ok((200, text)) => {
                if let Some(id) = parse_latest_vod_id_from_gql(&text) {
                    return Ok(Some(id));
                }
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                    if let Some(gql_err) = extract_gql_error_message(&v) {
                        return Err(format!("GQL VOD lookup error: {gql_err}"));
                    }
                    if idx == 0 && !v["data"]["user"].is_object() {
                        return Ok(None);
                    }
                } else if idx == 0 {
                    return Ok(None);
                }
            }
            Ok((code, _)) => return Err(format!("GQL VOD lookup HTTP {code}")),
            Err(e) => return Err(e),
        }
    }
    Ok(None)
}

fn parse_playback_token_response(
    text: &str,
    is_vod: bool,
) -> Result<(String, String), String> {
    let v = serde_json::from_str::<serde_json::Value>(text)
        .map_err(|e| format!("Invalid GQL JSON: {e}"))?;
    let field = if is_vod {
        "videoPlaybackAccessToken"
    } else {
        "streamPlaybackAccessToken"
    };
    let tok = &v["data"][field];
    if let (Some(val), Some(sig)) = (tok["value"].as_str(), tok["signature"].as_str()) {
        if !val.is_empty() && !sig.is_empty() {
            return Ok((val.to_string(), sig.to_string()));
        }
    }
    if let Some(gql_err) = extract_gql_error_message(&v) {
        return Err(format!("GQL error: {gql_err}"));
    }
    Err(if is_vod {
        "Invalid GQL VOD token response".to_string()
    } else {
        "Invalid GQL token response".to_string()
    })
}

fn build_playback_token_gql_body(
    channel: &str,
    vod_id: &str,
    is_vod: bool,
    player_type: &str,
    use_persisted: bool,
) -> String {
    let vars = serde_json::json!({
        "isLive": !is_vod,
        "login": if is_vod { "" } else { channel },
        "isVod": is_vod,
        "vodID": if is_vod { vod_id } else { "" },
        "playerType": player_type,
        "platform": "web"
    });
    if use_persisted {
        serde_json::json!({
            "operationName": "PlaybackAccessToken",
            "variables": vars,
            "extensions": {
                "persistedQuery": {
                    "version": 1,
                    "sha256Hash": PLAYBACK_ACCESS_TOKEN_HASH
                }
            }
        })
        .to_string()
    } else {
        serde_json::json!({
            "operationName": "PlaybackAccessToken_Template",
            "query": "query PlaybackAccessToken_Template($login: String!, $isLive: Boolean!, $vodID: ID!, $isVod: Boolean!, $playerType: String!) { streamPlaybackAccessToken(channelName: $login, params: {platform: \"web\", playerBackend: \"mediaplayer\", playerType: $playerType}) @include(if: $isLive) { value signature __typename } videoPlaybackAccessToken(id: $vodID, params: {platform: \"web\", playerBackend: \"mediaplayer\", playerType: $playerType}) @include(if: $isVod) { value signature __typename } }",
            "variables": vars
        })
        .to_string()
    }
}

fn fetch_playback_access_token(
    client: &HttpClient,
    channel: &str,
    vod_id: &str,
    is_vod: bool,
    stop: &AtomicBool,
) -> Result<(String, String), String> {
    let owned_headers = build_twitch_gql_headers();
    let headers: Vec<(&str, &str)> = owned_headers
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let mut last_err = String::new();
    // Prefer "embed" first to minimize Twitch preroll/midroll ads; try persisted query then inline fallback.
    for player_type in ["embed", "site"] {
        for use_persisted in [true, false] {
            if stop.load(Ordering::Relaxed) {
                return Err("stopped".to_string());
            }
            let body_str =
                build_playback_token_gql_body(channel, vod_id, is_vod, player_type, use_persisted);
            match client.post_json("https://gql.twitch.tv/gql", &headers, &body_str, stop) {
                Ok((200, text)) => match parse_playback_token_response(&text, is_vod) {
                    Ok(pair) => return Ok(pair),
                    Err(e) => {
                        last_err = e;
                    }
                },
                Ok((code, _)) => {
                    last_err = if is_vod {
                        format!("GQL VOD HTTP {code}")
                    } else {
                        format!("GQL HTTP {code}")
                    };
                    break;
                }
                Err(e) => {
                    last_err = e;
                    break;
                }
            }
        }
    }
    Err(last_err)
}

fn fetch_twitch_vod_token(
    client: &HttpClient,
    vod_id: &str,
    stop: &AtomicBool,
) -> Result<(String, String), String> {
    fetch_playback_access_token(client, "", vod_id, true, stop)
}

fn fetch_vod_usher_variants(
    client: &HttpClient,
    vod_id: &str,
    token: &str,
    sig: &str,
    stop: &AtomicBool,
) -> Result<Vec<QualityVariant>, StreamErr> {
    let url = format!(
        "https://usher.ttvnw.net/vod/{vod_id}.m3u8?allow_source=true&nauthsig={sig}&nauth={}&player_backend=mediaplayer&playlist_include_framerate=true&reassignments_supported=true&supported_codecs=h264&cdm=wv&player_version=1.34.0",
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
        return Err(StreamErr::Recoverable(format!("Usher VOD HTTP {status}")));
    }
    let variants = parse_master_m3u8(&text);
    if variants.is_empty() {
        return Err(StreamErr::Recoverable("No playable VOD variants".to_string()));
    }
    Ok(variants)
}

fn fetch_twitch_token(
    client: &HttpClient,
    channel: &str,
    stop: &AtomicBool,
) -> Result<(String, String), String> {
    fetch_playback_access_token(client, channel, "", false, stop)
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
    duration_ms: u64,
    is_ad: bool,
    is_prefetch: bool,
}

fn parse_extinf_ms(line: &str) -> u64 {
    let rest = line.strip_prefix("#EXTINF:").unwrap_or("");
    let num_str = rest.split(',').next().unwrap_or("").trim();
    match num_str.parse::<f64>() {
        Ok(secs) if secs.is_finite() && secs > 0.0 => {
            (secs.clamp(0.1, 60.0) * 1000.0).round() as u64
        }
        _ => 2000,
    }
}

struct ParsedMediaPlaylist {
    media_sequence: Option<u64>,
    init_map_url: Option<String>,
    segments: Vec<PlaylistSegment>,
    prefetch_count: u64,
    latest_program_epoch_ms: Option<u64>,
    has_ad: bool,
    is_endlist: bool,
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

fn extinf_title_is_ad(line: &str) -> bool {
    let Some((_, title)) = line.split_once(',') else {
        return false;
    };
    let lower = title.trim().to_ascii_lowercase();
    if lower.is_empty() || lower == "live" {
        return false;
    }
    lower.contains("amazon") || lower.contains("stitched-ad") || lower.contains("twitch-ad")
}

/// Parses an `#EXT-X-DATERANGE` tag and returns `Some((start_ms, end_ms))` if it marks an ad break.
fn parse_ad_daterange_window(line: &str) -> Option<(u64, u64)> {
    let class = parse_attr(line, "CLASS").unwrap_or("");
    let id = parse_attr(line, "ID").unwrap_or("");
    let has_scte_out = parse_attr(line, "SCTE35-OUT").is_some();
    let has_twitch_ad_attr = line.contains("X-TV-TWITCH-AD-");
    let is_ad_range = class.eq_ignore_ascii_case("twitch-stitched-ad")
        || class.to_ascii_lowercase().contains("stitched-ad")
        || id.to_ascii_lowercase().contains("stitched-ad")
        || id.to_ascii_lowercase().contains("twitch-ad")
        || has_scte_out
        || has_twitch_ad_attr;
    if !is_ad_range {
        return None;
    }
    let start_str = parse_attr(line, "START-DATE")?;
    let start_ms = parse_iso8601_utc_ms(start_str)?;
    let dur_ms = parse_attr(line, "DURATION")
        .or_else(|| parse_attr(line, "PLANNED-DURATION"))
        .and_then(|d| d.parse::<f64>().ok())
        .filter(|&d| d.is_finite() && d > 0.0)
        .map(|d| (d * 1000.0).round() as u64)
        .unwrap_or(30_000);
    Some((start_ms, start_ms.saturating_add(dur_ms)))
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
    let mut seg_pdt_ms: Vec<Option<u64>> = Vec::with_capacity(12);
    let mut ad_windows: Vec<(u64, u64)> = Vec::new();
    let mut prefetch_count = 0u64;
    let mut latest_program_epoch_ms: Option<u64> = None;
    let mut running_pdt_ms: Option<u64> = None;
    let mut has_ad = false;
    let mut is_endlist = false;
    let mut current_seg_is_ad = false;
    let mut last_regular_is_ad = false;
    let mut current_seg_dur_ms = 2000u64;
    let mut last_regular_dur_ms = 2000u64;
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
            let this_pdt = running_pdt_ms;
            if let Some(pdt) = running_pdt_ms {
                running_pdt_ms = Some(pdt.saturating_add(current_seg_dur_ms));
            }
            segments.push(PlaylistSegment {
                seq: next_offset,
                url,
                duration_ms: current_seg_dur_ms,
                is_ad: current_seg_is_ad,
                is_prefetch: false,
            });
            seg_pdt_ms.push(this_pdt);
            last_regular_is_ad = current_seg_is_ad;
            last_regular_dur_ms = current_seg_dur_ms;
            next_offset += 1;
            current_seg_is_ad = false;
            current_seg_dur_ms = 2000;
            continue;
        }
        if let Some(seq_str) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            media_sequence = seq_str.trim().parse::<u64>().ok();
        } else if line.starts_with("#EXTINF:") {
            current_seg_dur_ms = parse_extinf_ms(line);
            current_seg_is_ad = extinf_title_is_ad(line);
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
                let this_pdt = running_pdt_ms;
                if let Some(pdt) = running_pdt_ms {
                    running_pdt_ms = Some(pdt.saturating_add(last_regular_dur_ms));
                }
                segments.push(PlaylistSegment {
                    seq: next_offset,
                    url,
                    duration_ms: last_regular_dur_ms,
                    is_ad: last_regular_is_ad,
                    is_prefetch: true,
                });
                seg_pdt_ms.push(this_pdt);
                next_offset += 1;
                prefetch_count += 1;
            }
        } else if let Some(ts) = line.strip_prefix("#EXT-X-PROGRAM-DATE-TIME:") {
            if let Some(ms) = parse_iso8601_utc_ms(ts.trim()) {
                latest_program_epoch_ms = Some(ms);
                running_pdt_ms = Some(ms);
            }
        } else if line.starts_with("#EXT-X-DATERANGE:") {
            if let Some(win) = parse_ad_daterange_window(line) {
                has_ad = true;
                ad_windows.push(win);
            } else if parse_attr(line, "CLASS")
                .map(|c| c.to_ascii_lowercase().contains("stitched-ad"))
                .unwrap_or(false)
            {
                has_ad = true;
            }
        } else if line.starts_with("#EXT-X-MAP:") {
            if let Some(uri) = parse_attr(line, "URI") {
                init_map_url = Some(resolve_url(base_url, uri));
            }
        } else if line == "#EXT-X-ENDLIST" || line.starts_with("#EXT-X-ENDLIST") {
            is_endlist = true;
        }
    }

    // Correlate parsed #EXT-X-DATERANGE ad windows against per-segment program timestamps
    if !ad_windows.is_empty() {
        let mut last_reg_was_ad = false;
        for (seg, pdt_opt) in segments.iter_mut().zip(seg_pdt_ms.iter()) {
            if let Some(pdt) = *pdt_opt {
                if ad_windows
                    .iter()
                    .any(|&(start, end)| pdt >= start && pdt < end)
                {
                    seg.is_ad = true;
                    has_ad = true;
                }
            } else if seg.is_prefetch && last_reg_was_ad {
                seg.is_ad = true;
            }
            if !seg.is_prefetch {
                last_reg_was_ad = seg.is_ad;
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
        is_endlist,
    }
}

fn segment_looks_fmp4(url: &str) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".mp4")
        || lower.ends_with(".m4s")
        || lower.ends_with(".m4v")
        || lower.ends_with(".cmfv")
}

fn stream_segment_with_status(
    client: &HttpClient,
    url: &str,
    is_mpegts: bool,
    active_status: &str,
    pipe: &StreamPipe,
    stop: &AtomicBool,
) -> (Result<u32, String>, bool) {
    let mut got_bytes = false;
    let mut aligner = TsAligner::new();
    let res = client.stream_get(url, &[], stop, |chunk| {
        if !got_bytes {
            got_bytes = true;
            pipe.set_status(active_status);
        }
        if is_mpegts {
            aligner.push_chunk(chunk, pipe)
        } else {
            pipe.push(chunk)
        }
    });
    (res, got_bytes)
}

/// Streams a live segment directly into the live-edge `StreamPipe` (if attached) for zero added latency
/// while simultaneously capturing clean 188-byte aligned TS (or raw fMP4) bytes for the Live DVR buffer.
/// Even if the user seeks back mid-segment (closing the live-edge pipe), the segment finishes downloading
/// into `seg_buf` so the DVR timeline remains gap-free!
fn stream_live_segment_with_dvr(
    client: &HttpClient,
    url: &str,
    is_mpegts: bool,
    hub: &SeekHub,
    stop: &AtomicBool,
) -> (Result<u32, String>, bool, Vec<u8>) {
    let mut sink = hub.acquire_live_sink();
    if let Some((ref lp, ref maybe_init)) = sink {
        if let Some(init_bytes) = maybe_init {
            if !lp.push(init_bytes) {
                sink = None;
            }
        }
    }

    let mut got_bytes = false;
    let mut aligner = TsAligner::new();
    let mut seg_buf: Vec<u8> = Vec::with_capacity(256 * 1024);
    let mut aligned_chunk: Vec<u8> = Vec::with_capacity(32 * 1024);

    let res = client.stream_get(url, &[], stop, |chunk| {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        if !got_bytes {
            got_bytes = true;
            if let Some((ref lp, _)) = sink {
                lp.set_status("LIVE");
            }
        }
        if is_mpegts {
            aligned_chunk.clear();
            aligner.align_into(chunk, &mut aligned_chunk);
            if !aligned_chunk.is_empty() {
                seg_buf.extend_from_slice(&aligned_chunk);
                if let Some((ref lp, _)) = sink {
                    if !lp.push(&aligned_chunk) {
                        sink = None;
                    }
                }
            }
        } else {
            seg_buf.extend_from_slice(chunk);
            if let Some((ref lp, _)) = sink {
                if !lp.push(chunk) {
                    sink = None;
                }
            }
        }
        !stop.load(Ordering::Relaxed)
    });
    (res, got_bytes, seg_buf)
}

fn build_vod_timeline_entries(parsed: &ParsedMediaPlaylist) -> (Vec<VodSegmentEntry>, u64) {
    let mut entries = Vec::with_capacity(parsed.segments.len());
    let mut cursor_ms = 0u64;
    for seg in &parsed.segments {
        if seg.is_ad || seg.is_prefetch {
            continue;
        }
        let dur = seg.duration_ms.max(100);
        entries.push(VodSegmentEntry {
            seq: seg.seq,
            start_ms: cursor_ms,
            duration_ms: dur,
            url: seg.url.clone(),
        });
        cursor_ms = cursor_ms.saturating_add(dur);
    }
    (entries, cursor_ms)
}

fn run_twitch_vod(
    client: &HttpClient,
    vod_id: &str,
    desired_quality: &str,
    mut pipe: Arc<StreamPipe>,
    hub: &Arc<SeekHub>,
    stop: &Arc<AtomicBool>,
    mut seg_cancel: Arc<AtomicBool>,
    paused: &Arc<AtomicBool>,
) -> Result<(), StreamErr> {
    pipe.is_vod.store(true, Ordering::Relaxed);
    pipe.estimated_latency_ms.store(0, Ordering::Relaxed);
    hub.set_vod_mode(true);

    let mut next_seq: u64 = 0;
    let mut sent_init = false;
    let mut init_map_bytes: Option<Vec<u8>> = None;
    let mut applied_initial_seek = false;
    let mut resolve_failures: u32 = 0;
    let mut zero_byte_attempts: u32 = 0;

    while !stop.load(Ordering::Relaxed) {
        if let Some(cmd) = hub.take_vod_seek() {
            pipe = cmd.new_pipe;
            seg_cancel = cmd.seg_cancel;
            pipe.is_vod.store(true, Ordering::Relaxed);
            next_seq = cmd.target_seq;
            sent_init = false;
        } else if pipe.is_closed() {
            break;
        }

        while paused.load(Ordering::Relaxed) && !stop.load(Ordering::Relaxed) {
            if hub.has_vod_seek() || pipe.is_closed() {
                break;
            }
            sleep_interruptible(Duration::from_millis(120), stop, &pipe);
        }
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if hub.has_vod_seek() {
            continue;
        }
        if pipe.is_closed() {
            break;
        }

        if pipe.bytes_received.load(Ordering::Relaxed) == 0 {
            pipe.set_status("VOD");
        }

        let (token, sig) = match fetch_twitch_vod_token(client, vod_id, stop) {
            Ok(pair) => pair,
            Err(err) => {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                resolve_failures += 1;
                if should_fallback_to_streamlink(
                    resolve_failures,
                    zero_byte_attempts,
                    find_streamlink().is_some(),
                ) {
                    return Err(StreamErr::Recoverable(err));
                }
                pipe.set_status("Reconnecting...");
                sleep_interruptible(
                    Duration::from_secs(retry_backoff_secs(resolve_failures)),
                    stop,
                    &pipe,
                );
                continue;
            }
        };

        let variants = match fetch_vod_usher_variants(client, vod_id, &token, &sig, stop) {
            Ok(v) => {
                resolve_failures = 0;
                v
            }
            Err(StreamErr::Offline) => return Err(StreamErr::Offline),
            Err(StreamErr::Recoverable(err)) => {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                resolve_failures += 1;
                if should_fallback_to_streamlink(
                    resolve_failures,
                    zero_byte_attempts,
                    find_streamlink().is_some(),
                ) {
                    return Err(StreamErr::Recoverable(err));
                }
                pipe.set_status("Reconnecting...");
                sleep_interruptible(
                    Duration::from_secs(retry_backoff_secs(resolve_failures)),
                    stop,
                    &pipe,
                );
                continue;
            }
        };

        let chosen = pick_variant(&variants, desired_quality).clone();
        *pipe.variants.lock().unwrap_or_else(|e| e.into_inner()) = variants;
        *pipe
            .active_quality
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = chosen.display_label();
        pipe.set_estimated_bitrate_bps(chosen.bandwidth.max(500_000));
        pipe.set_status("VOD");

        let mut consecutive_errors = 0u32;
        let mut init_failures = 0u32;

        while !stop.load(Ordering::Relaxed) {
            if let Some(cmd) = hub.take_vod_seek() {
                pipe = cmd.new_pipe;
                seg_cancel = cmd.seg_cancel;
                pipe.is_vod.store(true, Ordering::Relaxed);
                next_seq = cmd.target_seq;
                sent_init = false;
            } else if pipe.is_closed() {
                return Ok(());
            }

            while paused.load(Ordering::Relaxed) && !stop.load(Ordering::Relaxed) {
                if hub.has_vod_seek() || pipe.is_closed() {
                    break;
                }
                sleep_interruptible(Duration::from_millis(120), stop, &pipe);
            }
            if stop.load(Ordering::Relaxed) {
                break;
            }
            if hub.has_vod_seek() {
                continue;
            }
            if pipe.is_closed() {
                return Ok(());
            }

            let bytes_before_session = pipe.bytes_received.load(Ordering::Relaxed);
            match client.get_text(&chosen.url, &[], stop) {
                Ok((200, m3u8)) => {
                    consecutive_errors = 0;
                    let parsed = parse_media_playlist(&m3u8, &chosen.url);
                    let (entries, total_ms) = build_vod_timeline_entries(&parsed);
                    if !applied_initial_seek {
                        applied_initial_seek = true;
                        let init_seek = hub.take_initial_vod_seek_ms();
                        if init_seek > 0 {
                            if let Some(idx) = find_vod_segment_idx(&entries, init_seek) {
                                next_seq = entries[idx].seq;
                                hub.set_vod_anchor(entries[idx].start_ms, entries[idx].seq);
                            }
                        } else if let Some(first) = entries.first() {
                            next_seq = next_seq.max(first.seq);
                            hub.set_vod_anchor(first.start_ms, first.seq);
                        }
                    }
                    hub.update_vod_timeline(entries, total_ms);

                    // Fetch #EXT-X-MAP init segment once into memory so seeks never re-download it
                    if init_map_bytes.is_none() {
                        if let Some(ref init_url) = parsed.init_map_url {
                            let mut init_buf = Vec::with_capacity(8192);
                            match client.stream_get(init_url, &[], stop, |chunk| {
                                init_buf.extend_from_slice(chunk);
                                !stop.load(Ordering::Relaxed)
                            }) {
                                Ok(status) if (200..=299).contains(&status) && !init_buf.is_empty() => {
                                    init_map_bytes = Some(init_buf);
                                    init_failures = 0;
                                }
                                Ok(403 | 410) => break,
                                _ => {
                                    if stop.load(Ordering::Relaxed) {
                                        break;
                                    }
                                    init_failures += 1;
                                    if init_failures >= 3 {
                                        break;
                                    }
                                    sleep_interruptible(Duration::from_millis(500), stop, &pipe);
                                    continue;
                                }
                            }
                        }
                    }

                    // Cached-playlist playback loop: seeks jump directly to `next_seq` with ZERO playlist re-fetch!
                    let mut token_expired = false;
                    let mut need_playlist_refresh = false;

                    'playlist_loop: loop {
                        if stop.load(Ordering::Relaxed) {
                            return Ok(());
                        }
                        if let Some(cmd) = hub.take_vod_seek() {
                            pipe = cmd.new_pipe;
                            seg_cancel = cmd.seg_cancel;
                            pipe.is_vod.store(true, Ordering::Relaxed);
                            next_seq = cmd.target_seq;
                            sent_init = false;
                        } else if pipe.is_closed() {
                            return Ok(());
                        }

                        if !sent_init {
                            if let Some(ref init_bytes) = init_map_bytes {
                                if !pipe.push(init_bytes) {
                                    if hub.has_vod_seek() {
                                        continue 'playlist_loop;
                                    }
                                    return Ok(());
                                }
                            }
                            sent_init = true;
                        }

                        let mut jumped_on_seek = false;

                        for seg in &parsed.segments {
                            if seg.is_ad || seg.is_prefetch || seg.seq < next_seq {
                                continue;
                            }
                            if hub.has_vod_seek() {
                                jumped_on_seek = true;
                                break;
                            }
                            while paused.load(Ordering::Relaxed) && !stop.load(Ordering::Relaxed) {
                                if hub.has_vod_seek() || pipe.is_closed() {
                                    break;
                                }
                                sleep_interruptible(Duration::from_millis(120), stop, &pipe);
                            }
                            if stop.load(Ordering::Relaxed) {
                                return Ok(());
                            }
                            if hub.has_vod_seek() {
                                jumped_on_seek = true;
                                break;
                            }
                            if pipe.is_closed() {
                                return Ok(());
                            }

                            let is_mpegts =
                                parsed.init_map_url.is_none() && !segment_looks_fmp4(&seg.url);
                            let mut seg_done = false;

                            for attempt in 1..=3u32 {
                                if stop.load(Ordering::Relaxed) {
                                    return Ok(());
                                }
                                if hub.has_vod_seek() {
                                    jumped_on_seek = true;
                                    break;
                                }
                                if pipe.is_closed() {
                                    return Ok(());
                                }
                                let (res, got_bytes) = stream_segment_with_status(
                                    client,
                                    &seg.url,
                                    is_mpegts,
                                    "VOD",
                                    &pipe,
                                    &seg_cancel,
                                );
                                if hub.has_vod_seek() {
                                    jumped_on_seek = true;
                                    break;
                                }
                                match res {
                                    Ok(status) if (200..=299).contains(&status) && got_bytes => {
                                        next_seq = seg.seq + 1;
                                        zero_byte_attempts = 0;
                                        pipe.set_status("VOD");
                                        seg_done = true;
                                        break;
                                    }
                                    Ok(403 | 410) => {
                                        token_expired = true;
                                        break;
                                    }
                                    Ok(404) => {
                                        // Muted or pruned VOD chunk: skip cleanly to next segment
                                        next_seq = seg.seq + 1;
                                        seg_done = true;
                                        break;
                                    }
                                    Ok(_) | Err(_) => {
                                        if stop.load(Ordering::Relaxed) {
                                            return Ok(());
                                        }
                                        if hub.has_vod_seek() {
                                            jumped_on_seek = true;
                                            break;
                                        }
                                        if pipe.is_closed() {
                                            return Ok(());
                                        }
                                        if got_bytes {
                                            // Partial segment already entered pipe; advance to avoid replaying torn data
                                            next_seq = seg.seq + 1;
                                            seg_done = true;
                                            break;
                                        }
                                        if attempt < 3 {
                                            sleep_interruptible(
                                                Duration::from_millis(500 * (1u64 << (attempt - 1))),
                                                stop,
                                                &pipe,
                                            );
                                        }
                                    }
                                }
                            }

                            if jumped_on_seek || token_expired {
                                break;
                            }
                            if !seg_done {
                                need_playlist_refresh = true;
                                break;
                            }
                        }

                        if jumped_on_seek {
                            continue 'playlist_loop;
                        }
                        if token_expired || need_playlist_refresh {
                            break 'playlist_loop;
                        }

                        if parsed.is_endlist {
                            // All VOD segments pushed: wait cleanly for user seek or stop/close
                            while !stop.load(Ordering::Relaxed) {
                                if hub.has_vod_seek() {
                                    continue 'playlist_loop;
                                }
                                if pipe.is_closed() {
                                    return Ok(());
                                }
                                sleep_interruptible(Duration::from_secs(1), stop, &pipe);
                            }
                            return Ok(());
                        }

                        // Archiving EVENT playlist without EXT-X-ENDLIST: poll for new segments
                        sleep_interruptible(Duration::from_secs(2), stop, &pipe);
                        break 'playlist_loop;
                    }

                    if token_expired || need_playlist_refresh {
                        break;
                    }
                }
                Ok((403 | 404 | 410, _)) => break,
                _ => {
                    consecutive_errors += 1;
                    if consecutive_errors >= 4 {
                        break;
                    }
                    sleep_interruptible(Duration::from_millis(500), stop, &pipe);
                }
            }

            if pipe.bytes_received.load(Ordering::Relaxed) == bytes_before_session
                && !hub.has_vod_seek()
            {
                zero_byte_attempts += 1;
                if should_fallback_to_streamlink(
                    resolve_failures,
                    zero_byte_attempts,
                    find_streamlink().is_some(),
                ) {
                    return Err(StreamErr::Recoverable("No VOD data received".to_string()));
                }
            } else {
                zero_byte_attempts = 0;
            }
        }

        if !stop.load(Ordering::Relaxed) && (!pipe.is_closed() || hub.has_vod_seek()) {
            sleep_interruptible(
                Duration::from_secs(retry_backoff_secs(zero_byte_attempts.max(1))),
                stop,
                &pipe,
            );
        }
    }

    Ok(())
}

fn run_twitch_ll_hls(
    channel: &str,
    desired_quality: &str,
    initial_pipe: &Arc<StreamPipe>,
    hub: &Arc<SeekHub>,
    stop: &Arc<AtomicBool>,
    seg_cancel: &Arc<AtomicBool>,
    paused: &Arc<AtomicBool>,
    fallback_url: &mut String,
) -> Result<(), StreamErr> {
    initial_pipe.is_vod.store(false, Ordering::Relaxed);
    let client = HttpClient::shared().map_err(StreamErr::Recoverable)?;
    let mut reconnects = 0u32;
    let mut resolve_failures = 0u32;
    let mut zero_byte_attempts = 0u32;
    let mut any_dvr_bytes = false;

    while !stop.load(Ordering::Relaxed) {
        while paused.load(Ordering::Relaxed) && !stop.load(Ordering::Relaxed) {
            hub.wait_live_poll(Duration::from_millis(120), stop);
        }
        if stop.load(Ordering::Relaxed) {
            break;
        }

        if let Some(lp) = hub.current_live_sink() {
            lp.set_status("Resolving...");
        }
        let (token, sig) = match fetch_twitch_token(client, channel, stop) {
            Ok(pair) => pair,
            Err(err) => {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                resolve_failures += 1;
                if should_fallback_to_streamlink(
                    resolve_failures,
                    zero_byte_attempts,
                    find_streamlink().is_some(),
                ) {
                    return Err(StreamErr::Recoverable(err));
                }
                if let Some(lp) = hub.current_live_sink() {
                    lp.set_status("Reconnecting...");
                }
                hub.wait_live_poll(Duration::from_secs(retry_backoff_secs(resolve_failures)), stop);
                continue;
            }
        };

        let variants = match fetch_usher_variants(client, channel, &token, &sig, stop) {
            Ok(v) => {
                resolve_failures = 0;
                v
            }
            Err(StreamErr::Offline) => {
                if !any_dvr_bytes
                    && initial_pipe.bytes_received.load(Ordering::Relaxed) == 0
                    && !stop.load(Ordering::Relaxed)
                    && !initial_pipe.is_closed()
                {
                    if let Ok(Some(vod_id)) = fetch_latest_twitch_vod_id(client, channel, stop) {
                        *fallback_url = format!("https://www.twitch.tv/videos/{vod_id}");
                        match run_twitch_vod(
                            client,
                            &vod_id,
                            desired_quality,
                            initial_pipe.clone(),
                            hub,
                            stop,
                            seg_cancel.clone(),
                            paused,
                        ) {
                            Ok(()) => return Ok(()),
                            Err(StreamErr::Offline) => {
                                // VOD unavailable/deleted; fall through silently to Offline
                                initial_pipe.is_vod.store(false, Ordering::Relaxed);
                                hub.set_vod_mode(false);
                            }
                            Err(e) => return Err(e),
                        }
                    }
                }
                if let Some(lp) = hub.current_live_sink() {
                    lp.set_status("Offline");
                }
                hub.wait_live_poll(Duration::from_secs(10), stop);
                continue;
            }
            Err(StreamErr::Recoverable(err)) => {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                resolve_failures += 1;
                if should_fallback_to_streamlink(
                    resolve_failures,
                    zero_byte_attempts,
                    find_streamlink().is_some(),
                ) {
                    return Err(StreamErr::Recoverable(err));
                }
                if let Some(lp) = hub.current_live_sink() {
                    lp.set_status("Reconnecting...");
                }
                hub.wait_live_poll(Duration::from_secs(retry_backoff_secs(resolve_failures)), stop);
                continue;
            }
        };
        let chosen = pick_variant(&variants, desired_quality).clone();
        if let Some(lp) = hub.current_live_sink() {
            *lp.variants.lock().unwrap_or_else(|e| e.into_inner()) = variants;
            *lp.active_quality.lock().unwrap_or_else(|e| e.into_inner()) = chosen.display_label();
            lp.set_estimated_bitrate_bps(chosen.bandwidth.max(500_000));
            lp.set_status("Buffering...");
        }

        let mut last_seq: Option<u64> = None;
        let mut seen_urls: VecDeque<String> = VecDeque::with_capacity(64);
        let mut sent_init = false;
        let mut saw_ad_gap = any_dvr_bytes; // Trigger clean in-place live-pipe resync after playlist rotation/reconnect!
        let mut consecutive_errors = 0u32;
        let mut last_data_at = Instant::now();
        let mut got_session_bytes = false;

        while !stop.load(Ordering::Relaxed) {
            if paused.load(Ordering::Relaxed) {
                last_data_at = Instant::now();
                hub.wait_live_poll(Duration::from_millis(120), stop);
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
                            let pref_advance = parsed.prefetch_count.min(2) * 1500;
                            let raw_ms = now_ms.saturating_sub(prog_ms);
                            let edge_ms = raw_ms.saturating_sub(pref_advance).max(500);
                            if let Some(lp) = hub.current_live_sink() {
                                lp.estimated_latency_ms.store(edge_ms, Ordering::Relaxed);
                            }
                        }
                    }

                    if !sent_init {
                        if let Some(ref init_url) = parsed.init_map_url {
                            let mut init_buf = Vec::with_capacity(8192);
                            if let Ok(status) = client.stream_get(init_url, &[], stop, |chunk| {
                                init_buf.extend_from_slice(chunk);
                                !stop.load(Ordering::Relaxed)
                            }) {
                                if (200..=299).contains(&status) && !init_buf.is_empty() {
                                    hub.set_dvr_init_map(init_buf.clone());
                                    if let Some((lp, _)) = hub.acquire_live_sink() {
                                        let _ = lp.push(&init_buf);
                                    }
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
                                    if seg.seq > expected_next && any_dvr_bytes {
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

                    // If we skipped an ad break or dropped a segment while at live edge,
                    // trigger an in-place live-pipe reset (preserving this HLS session,
                    // GQL/Usher auth, and the Live DVR ring buffer) instead of a full reconnect.
                    if skipped_gap && !to_fetch.is_empty() && any_dvr_bytes {
                        if !hub.is_behind_live() {
                            if let Some(lp) = hub.current_live_sink() {
                                lp.needs_resync.store(true, Ordering::SeqCst);
                            }
                        }
                        saw_ad_gap = false;
                    }

                    let all_ads = parsed.has_ad
                        && parsed
                            .segments
                            .iter()
                            .all(|s| s.is_ad || s.is_prefetch);
                    if all_ads && to_fetch.is_empty() {
                        if let Some(lp) = hub.current_live_sink() {
                            lp.set_status("Ad break...");
                        }
                        last_data_at = Instant::now();
                    }

                    let is_mpegts = parsed.init_map_url.is_none();
                    let mut token_expired = false;
                    let mut need_fallback_reg = false;
                    for seg in to_fetch {
                        if stop.load(Ordering::Relaxed) || paused.load(Ordering::Relaxed) {
                            break;
                        }
                        let (res, got_bytes, seg_buf) =
                            stream_live_segment_with_dvr(client, &seg.url, is_mpegts, hub, stop);
                        match res {
                            Ok(status) if (200..=299).contains(&status) && got_bytes => {
                                if use_seq {
                                    last_seq = Some(seg.seq);
                                } else {
                                    remember_seen(&mut seen_urls, &seg.url);
                                }
                                if !seg_buf.is_empty() {
                                    let dvr_seq = if use_seq {
                                        seg.seq
                                    } else {
                                        last_seq.map(|s| s + 1).unwrap_or(1)
                                    };
                                    if !use_seq {
                                        last_seq = Some(dvr_seq);
                                    }
                                    hub.push_dvr_segment(dvr_seq, seg.duration_ms, seg_buf);
                                }
                                last_data_at = Instant::now();
                                reconnects = 0;
                                zero_byte_attempts = 0;
                                got_session_bytes = true;
                                any_dvr_bytes = true;
                                if let Some(lp) = hub.current_live_sink() {
                                    lp.set_status("LIVE");
                                }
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
                                if stop.load(Ordering::Relaxed) {
                                    break;
                                }
                                if got_bytes && !hub.is_behind_live() {
                                    if let Some(lp) = hub.current_live_sink() {
                                        lp.needs_resync.store(true, Ordering::SeqCst);
                                    }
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
                            let (res, got_bytes, seg_buf) = stream_live_segment_with_dvr(
                                client,
                                &last_reg.url,
                                is_mpegts,
                                hub,
                                stop,
                            );
                            if let Ok(status) = res {
                                if (200..=299).contains(&status) && got_bytes {
                                    if use_seq {
                                        last_seq = Some(last_reg.seq);
                                    } else {
                                        remember_seen(&mut seen_urls, &last_reg.url);
                                    }
                                    if !seg_buf.is_empty() {
                                        let dvr_seq = if use_seq { last_reg.seq } else { 1 };
                                        if !use_seq {
                                            last_seq = Some(dvr_seq);
                                        }
                                        hub.push_dvr_segment(dvr_seq, last_reg.duration_ms, seg_buf);
                                    }
                                    last_data_at = Instant::now();
                                    reconnects = 0;
                                    zero_byte_attempts = 0;
                                    got_session_bytes = true;
                                    any_dvr_bytes = true;
                                    if let Some(lp) = hub.current_live_sink() {
                                        lp.set_status("LIVE");
                                    }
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
                        hub.wait_live_poll(Duration::from_millis(300) - elapsed, stop);
                    }
                }
                Ok((403 | 404 | 410, _)) => break,
                _ => {
                    consecutive_errors += 1;
                    if consecutive_errors >= 4 {
                        break;
                    }
                    hub.wait_live_poll(Duration::from_millis(400), stop);
                }
            }
        }

        if !got_session_bytes {
            zero_byte_attempts += 1;
            if should_fallback_to_streamlink(
                resolve_failures,
                zero_byte_attempts,
                find_streamlink().is_some(),
            ) {
                return Err(StreamErr::Recoverable("No stream data received".to_string()));
            }
        } else {
            zero_byte_attempts = 0;
        }

        reconnects += 1;
        if let Some(lp) = hub.current_live_sink() {
            lp.set_status("Reconnecting...");
        }
        let backoff_secs = retry_backoff_secs(reconnects);
        hub.wait_live_poll(Duration::from_secs(backoff_secs), stop);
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
    cancel: &Arc<CancelToken>,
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
    *pipe
        .active_quality
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = q.to_string();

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
    let _job_guard = ChildJobGuard::assign(&child);
    let _child_cancel = cancel.register_child_process(&child);
    let mut child_guard = ChildKillOnDrop::new(child);
    let mut buf = [0u8; 32 * 1024];
    let mut live_marked = false;
    let active_status = if pipe.is_vod.load(Ordering::Relaxed) {
        "VOD"
    } else {
        "LIVE"
    };

    loop {
        if stop.load(Ordering::Relaxed) || cancel.is_cancelled() || pipe.is_closed() {
            child_guard.kill_and_wait();
            break;
        }
        match stdout.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if !live_marked {
                    pipe.set_status(active_status);
                    live_marked = true;
                }
                if !pipe.push(&buf[..n]) {
                    child_guard.kill_and_wait();
                    break;
                }
            }
            Err(_) => {
                child_guard.kill_and_wait();
                break;
            }
        }
    }
    child_guard.kill_and_wait();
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
        match StreamTarget::parse("https://www.twitch.tv/videos/2345678901?t=1m30s") {
            Some(StreamTarget::TwitchVod(id)) => {
                assert_eq!(id, "2345678901");
                let t = StreamTarget::TwitchVod(id);
                assert_eq!(t.canonical_url(), "https://www.twitch.tv/videos/2345678901");
                assert_eq!(t.display_name(), "VOD 2345678901");
            }
            other => panic!("unexpected {other:?}"),
        }
        match StreamTarget::parse("twitch.tv/videos/987654321") {
            Some(StreamTarget::TwitchVod(id)) => assert_eq!(id, "987654321"),
            other => panic!("unexpected {other:?}"),
        }
        assert!(StreamTarget::parse("https://twitch.tv/directory").is_some()); // ExternalUrl fallback
        assert!(StreamTarget::parse("a").is_none());
    }

    #[test]
    fn parse_media_playlist_vod_init_map_and_endlist() {
        let m3u8 = "\
#EXTM3U
#EXT-X-VERSION:7
#EXT-X-TARGETDURATION:10
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-MEDIA-SEQUENCE:0
#EXT-X-MAP:URI=\"init-0.mp4\"
#EXTINF:10.000,
0.mp4
#EXTINF:10.000,
1.mp4
#EXT-X-ENDLIST
";
        let p = parse_media_playlist(m3u8, "https://d1m7jfoe9zdc1j.cloudfront.net/vod/chunked/index-dvr.m3u8");
        assert_eq!(p.media_sequence, Some(0));
        assert!(p.is_endlist);
        assert_eq!(
            p.init_map_url.as_deref(),
            Some("https://d1m7jfoe9zdc1j.cloudfront.net/vod/chunked/init-0.mp4")
        );
        assert_eq!(p.segments.len(), 2);
        assert_eq!(p.segments[0].seq, 0);
        assert_eq!(
            p.segments[0].url,
            "https://d1m7jfoe9zdc1j.cloudfront.net/vod/chunked/0.mp4"
        );
        assert!(segment_looks_fmp4(&p.segments[0].url));
        assert_eq!(p.segments[1].seq, 1);
    }

    #[test]
    fn parse_latest_vod_id_from_gql_handles_present_and_empty() {
        let ok_json = r#"{"data":{"user":{"id":"123","videos":{"edges":[{"node":{"id":"2468135790"}}]}}}}"#;
        assert_eq!(
            parse_latest_vod_id_from_gql(ok_json).as_deref(),
            Some("2468135790")
        );
        let empty_json = r#"{"data":{"user":{"id":"123","videos":{"edges":[]}}}}"#;
        assert_eq!(parse_latest_vod_id_from_gql(empty_json), None);
        let null_user = r#"{"data":{"user":null}}"#;
        assert_eq!(parse_latest_vod_id_from_gql(null_user), None);
    }

    #[test]
    fn retry_policy_and_streamlink_gating() {
        assert_eq!(retry_backoff_secs(1), 1);
        assert_eq!(retry_backoff_secs(2), 2);
        assert_eq!(retry_backoff_secs(3), 4);
        assert_eq!(retry_backoff_secs(4), 8);
        assert_eq!(retry_backoff_secs(5), 10);
        assert_eq!(retry_backoff_secs(9), 10);

        // Without streamlink.exe, never give up to fallback regardless of retry counts
        assert!(!should_fallback_to_streamlink(10, 10, false));
        // With streamlink.exe, only fall back after threshold
        assert!(!should_fallback_to_streamlink(3, 2, true));
        assert!(should_fallback_to_streamlink(4, 0, true));
        assert!(should_fallback_to_streamlink(0, 3, true));
    }

    #[test]
    fn stream_pipe_buffered_bytes_bitrate_is_vod_and_poison_safe() {
        let pipe = StreamPipe::new();
        assert!(!pipe.is_vod.load(Ordering::Relaxed));
        assert_eq!(pipe.buffered_bytes(), 0);
        assert_eq!(pipe.estimated_bitrate_bps(), 0);

        pipe.is_vod.store(true, Ordering::Relaxed);
        pipe.set_estimated_bitrate_bps(6_000_000);
        assert!(pipe.is_vod.load(Ordering::Relaxed));
        assert_eq!(pipe.estimated_bitrate_bps(), 6_000_000);

        assert!(pipe.push(&[0x42u8; 4096]));
        assert_eq!(pipe.buffered_bytes(), 4096);

        let mut out = [0u8; 1024];
        assert_eq!(pipe.read_blocking(&mut out), 1024);
        assert_eq!(pipe.buffered_bytes(), 3072);

        // Poison status mutex intentionally and verify set_status does not panic
        let p_clone = pipe.clone();
        let _ = std::thread::spawn(move || {
            let _g = p_clone.status.lock().unwrap();
            panic!("intentional poison");
        })
        .join();
        pipe.set_status("Recovered");
        assert_eq!(
            *pipe.status.lock().unwrap_or_else(|e| e.into_inner()),
            "Recovered"
        );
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

    #[test]
    fn parse_extinf_and_vod_timeline_seeking() {
        let m3u8 = "\
#EXTM3U
#EXT-X-VERSION:7
#EXT-X-TARGETDURATION:10
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-MEDIA-SEQUENCE:0
#EXT-X-MAP:URI=\"init-0.mp4\"
#EXTINF:10.000,
0.mp4
#EXTINF:10.000,
1.mp4
#EXTINF:10.000,
2.mp4
#EXTINF:5.500,
3.mp4
#EXT-X-ENDLIST
";
        let parsed = parse_media_playlist(m3u8, "https://cdn.example/vod/index-dvr.m3u8");
        assert_eq!(parsed.segments[0].duration_ms, 10_000);
        assert_eq!(parsed.segments[3].duration_ms, 5_500);

        let (entries, total_ms) = build_vod_timeline_entries(&parsed);
        assert_eq!(entries.len(), 4);
        assert_eq!(total_ms, 35_500);
        assert_eq!(entries[2].start_ms, 20_000);

        let old_pipe = StreamPipe::new();
        old_pipe.is_vod.store(true, Ordering::Relaxed);
        let old_cancel = Arc::new(AtomicBool::new(false));
        let hub = SeekHub::new(old_pipe.clone(), 0);
        hub.update_vod_timeline(entries, total_ms);

        let tl0 = hub.timeline(2_500);
        assert!(tl0.is_vod);
        assert!(tl0.is_seekable);
        assert_eq!(tl0.start_ms, 0);
        assert_eq!(tl0.position_ms, 2_500);
        assert_eq!(tl0.end_ms, 35_500);

        // Absolute seek to 24s lands on segment 2 (start_ms = 20_000) and cancels old pipe/seg_cancel
        let new_pipe = StreamPipe::fork_metadata_from(&old_pipe, "VOD");
        let new_cancel = Arc::new(AtomicBool::new(false));
        assert!(hub.request_vod_seek(
            24_000,
            new_pipe.clone(),
            new_cancel.clone(),
            &old_pipe,
            &old_cancel,
        ));
        assert!(old_pipe.is_closed());
        assert!(old_cancel.load(Ordering::Relaxed));
        let cmd = hub.take_vod_seek().expect("pending VOD seek");
        assert_eq!(cmd.target_seq, 2);
        assert_eq!(cmd.target_ms, 20_000);

        // Smart relative seek backward from 22s (within 4s of seg 2 start) steps cleanly to seg 1 (10_000)
        assert_eq!(hub.resolve_relative_target(2_000, -10_000), Ok(Some(10_000)));
        // Smart relative seek forward from 22s steps cleanly to seg 3 (30_000)
        assert_eq!(hub.resolve_relative_target(2_000, 10_000), Ok(Some(30_000)));
    }

    #[test]
    fn live_dvr_ring_buffer_eviction_seek_and_return_to_live() {
        let initial_pipe = StreamPipe::new();
        // Tight byte limit (600 bytes) to exercise eviction
        let hub = SeekHub::with_limits(initial_pipe.clone(), 0, 600, 60_000);
        hub.set_dvr_init_map(b"INIT".to_vec());

        // Push 4 segments of 200 bytes each (2s each): oldest segment gets evicted to stay <= 600 bytes
        for seq in 10u64..14 {
            let mut seg = vec![0x47u8; 200];
            seg[1] = seq as u8;
            hub.push_dvr_segment(seq, 2_000, seg);
        }

        let tl = hub.timeline(0);
        assert!(!tl.is_vod);
        assert!(tl.is_seekable);
        assert!(!tl.is_behind_live);
        assert_eq!(tl.start_ms, 2_000); // seq 10 evicted; seq 11..=13 remain (2000..8000)
        assert_eq!(tl.end_ms, 8_000);
        assert_eq!(tl.position_ms, 8_000);

        // Seek back to 4_000 (seq 12) and verify DVR feeder streams INIT + seq 12 + seq 13
        let dvr_pipe = StreamPipe::fork_metadata_from(&initial_pipe, "DVR");
        let stop = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        assert!(SeekHub::start_live_dvr_seek(
            &hub,
            4_000,
            dvr_pipe.clone(),
            stop.clone(),
            paused.clone(),
        ));
        assert!(initial_pipe.is_closed());
        assert!(hub.is_behind_live());

        let mut received = Vec::new();
        let mut buf = [0u8; 256];
        while received.len() < 4 + 200 + 200 {
            let n = dvr_pipe.read_blocking(&mut buf);
            assert!(n > 0);
            received.extend_from_slice(&buf[..n]);
        }
        assert_eq!(&received[..4], b"INIT");
        assert_eq!(received[4], 0x47);
        assert_eq!(received[5], 12);
        assert_eq!(received[204], 0x47);
        assert_eq!(received[205], 13);

        // Return to live edge preserves DVR segments and re-attaches live sink with init flag
        let live_pipe2 = StreamPipe::fork_metadata_from(&dvr_pipe, "LIVE");
        assert!(hub.return_to_live(live_pipe2.clone()));
        assert!(!hub.is_behind_live());
        assert!(dvr_pipe.is_closed());
        let (sink, init) = hub.acquire_live_sink().expect("live sink attached");
        assert!(Arc::ptr_eq(&sink, &live_pipe2));
        assert_eq!(init.as_deref(), Some(&b"INIT"[..]));
        // DVR history still intact!
        let tl_after = hub.timeline(0);
        assert!(tl_after.is_seekable);
        assert_eq!(tl_after.end_ms, 8_000);

        stop.store(true, Ordering::SeqCst);
        hub.shutdown();
        assert!(!hub.timeline(0).is_seekable);
    }

}
