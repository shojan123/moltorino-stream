#![allow(dead_code)]

mod fmp4_demux;
mod http;
mod native_player;
mod timeutil;
mod ts_demux;
mod twitch;

use http::CancelToken;
use native_player::NativePlayer;
use std::ffi::{c_char, CStr};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use twitch::{
    spawn_stream_worker, BackendMode, SeekHub, StreamPipe, StreamTarget, StreamWorkerHandle,
};
use windows::Win32::System::Memory::{GetProcessHeap, HeapCompact, HEAP_FLAGS};
#[cfg(test)]
use windows::Win32::System::Threading::GetCurrentProcess;

static NATIVE_AVAILABLE: AtomicBool = AtomicBool::new(false);
static ACTIVE_PLAYERS: AtomicUsize = AtomicUsize::new(0);

fn trim_process_memory() {
    if ACTIVE_PLAYERS.load(Ordering::Acquire) == 0 {
        native_player::trim_gpu_memory();
    }
    unsafe {
        let heap = GetProcessHeap();
        if let Ok(h) = heap {
            let _ = HeapCompact(h, HEAP_FLAGS(0));
        }
    }
}

#[repr(C)]
pub struct MoltoTelemetry {
    pub width: i32,
    pub height: i32,
    pub fps: f32,
    pub latency_ms: u32,
    pub is_live: i32,
    pub quality: [c_char; 32],
    pub status: [c_char; 48],
}

#[repr(C)]
pub struct MoltoTimeline {
    pub start_ms: u64,
    pub position_ms: u64,
    pub end_ms: u64,
    pub is_vod: i32,
    pub is_seekable: i32,
    pub is_behind_live: i32,
}

pub struct MoltoPlayer {
    target: StreamTarget,
    player: NativePlayer,
    pipe: Arc<StreamPipe>,
    hub: Arc<SeekHub>,
    stop: Arc<AtomicBool>,
    seg_cancel: Arc<AtomicBool>,
    paused_flag: Arc<AtomicBool>,
    cancel: Arc<CancelToken>,
    worker: Option<StreamWorkerHandle>,
    desired_quality: String,
    backend: i32,
    paused: bool,
    pause_started_at: Option<Instant>,
    catching_up: bool,
    desync_ticks: u32,
    last_resync_at: Option<Instant>,
    last_soft_resync_at: Option<Instant>,
}

fn cstr_to_str(ptr: *const c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(ptr).to_string_lossy().into_owned() }
}

fn copy_cstr(dst: &mut [c_char], src: &str) {
    if dst.is_empty() {
        return;
    }
    let bytes = src.as_bytes();
    let n = bytes.len().min(dst.len() - 1);
    for i in 0..n {
        dst[i] = bytes[i] as c_char;
    }
    dst[n] = 0;
}

/// Initializes the pure-Rust native Windows D3D11VA + Media Foundation + WASAPI engine.
#[no_mangle]
pub extern "C" fn molto_engine_init(_dll_search_dir: *const c_char) -> i32 {
    if native_player::ensure_native_ready().is_ok() {
        NATIVE_AVAILABLE.store(true, Ordering::Release);
        1
    } else {
        0
    }
}

#[no_mangle]
pub extern "C" fn molto_engine_trim_memory() {
    trim_process_memory();
}

#[no_mangle]
pub extern "C" fn molto_player_create(
    hwnd: i64,
    channel_or_url: *const c_char,
    quality: *const c_char,
    volume: f64,
    muted: i32,
    hwdec: i32,
    backend: i32,
) -> *mut MoltoPlayer {
    let raw = cstr_to_str(channel_or_url);
    let Some(target) = StreamTarget::parse(&raw) else {
        return std::ptr::null_mut();
    };
    let q = {
        let s = cstr_to_str(quality);
        if s.is_empty() {
            "best".to_string()
        } else {
            s
        }
    };

    let pipe = StreamPipe::new();
    let hub = SeekHub::new(pipe.clone(), 0);
    let stop = Arc::new(AtomicBool::new(false));
    let seg_cancel = Arc::new(AtomicBool::new(false));
    let paused_flag = Arc::new(AtomicBool::new(false));
    let cancel = CancelToken::new();
    let mode = if backend == 1 {
        BackendMode::StreamlinkLowLatency
    } else {
        BackendMode::NativeRustLlHls
    };

    let Ok(mut player) = NativePlayer::new(hwnd as isize, volume, muted != 0, hwdec != 0) else {
        return std::ptr::null_mut();
    };
    let worker = spawn_stream_worker(
        target.clone(),
        q.clone(),
        mode,
        pipe.clone(),
        hub.clone(),
        stop.clone(),
        seg_cancel.clone(),
        paused_flag.clone(),
        cancel.clone(),
    );
    player.load_pipe(pipe.clone());

    ACTIVE_PLAYERS.fetch_add(1, Ordering::Relaxed);

    Box::into_raw(Box::new(MoltoPlayer {
        target,
        player,
        pipe,
        hub,
        stop,
        seg_cancel,
        paused_flag,
        cancel,
        worker: Some(worker),
        desired_quality: q,
        backend,
        paused: false,
        pause_started_at: None,
        catching_up: false,
        desync_ticks: 0,
        last_resync_at: None,
        last_soft_resync_at: None,
    }))
}

#[no_mangle]
pub extern "C" fn molto_player_destroy(p: *mut MoltoPlayer) {
    if p.is_null() {
        return;
    }
    let mut mp = unsafe { Box::from_raw(p) };
    mp.stop.store(true, Ordering::SeqCst);
    mp.seg_cancel.store(true, Ordering::SeqCst);
    mp.cancel.cancel();
    mp.hub.shutdown();
    mp.pipe.close();
    if let Some(mut w) = mp.worker.take() {
        let _ = w.stop_and_join(Duration::from_millis(250));
    }
    mp.player.stop();
    drop(mp);
    if ACTIVE_PLAYERS.fetch_sub(1, Ordering::AcqRel) == 1 {
        trim_process_memory();
    }
}

#[no_mangle]
pub extern "C" fn molto_player_set_volume(p: *mut MoltoPlayer, vol: f64) {
    if let Some(mp) = unsafe { p.as_mut() } {
        mp.player.set_volume(vol);
    }
}

#[no_mangle]
pub extern "C" fn molto_player_set_mute(p: *mut MoltoPlayer, muted: i32) {
    if let Some(mp) = unsafe { p.as_mut() } {
        mp.player.set_mute(muted != 0);
    }
}

#[no_mangle]
pub extern "C" fn molto_player_set_paused(p: *mut MoltoPlayer, paused: i32) {
    if let Some(mp) = unsafe { p.as_mut() } {
        let want_pause = paused != 0;
        if want_pause && !mp.paused {
            mp.pause_started_at = Some(Instant::now());
            mp.paused = true;
            mp.paused_flag.store(true, Ordering::SeqCst);
            mp.player.set_paused(true);
        } else if !want_pause && mp.paused {
            let long_pause = mp
                .pause_started_at
                .map(|t| t.elapsed() > Duration::from_secs(4))
                .unwrap_or(false);
            mp.pause_started_at = None;
            mp.paused = false;
            mp.paused_flag.store(false, Ordering::SeqCst);
            let is_vod = mp.pipe.is_vod.load(Ordering::Relaxed) || mp.hub.is_vod();
            let is_behind_live = mp.hub.is_behind_live();
            if long_pause && !is_vod && !is_behind_live {
                // Snap back to live edge in-place without wiping the Live DVR rewind buffer!
                let _ = seek_live_internal(mp);
            } else {
                mp.player.set_paused(false);
            }
        }
    }
}

#[no_mangle]
pub extern "C" fn molto_player_set_hwdec(p: *mut MoltoPlayer, enabled: i32) {
    if let Some(mp) = unsafe { p.as_mut() } {
        mp.player.set_hwdec(enabled != 0);
    }
}

#[no_mangle]
pub extern "C" fn molto_player_set_brightness(p: *mut MoltoPlayer, brightness: f64) {
    if let Some(mp) = unsafe { p.as_mut() } {
        mp.player.set_brightness(brightness);
    }
}

#[no_mangle]
pub extern "C" fn molto_player_get_avsync(p: *mut MoltoPlayer) -> f64 {
    if let Some(mp) = unsafe { p.as_ref() } {
        mp.player.get_avsync()
    } else {
        0.0
    }
}

#[no_mangle]
pub extern "C" fn molto_player_set_hwnd(p: *mut MoltoPlayer, hwnd: i64) {
    if let Some(mp) = unsafe { p.as_mut() } {
        mp.player.set_hwnd(hwnd as isize);
    }
}

#[no_mangle]
pub extern "C" fn molto_player_is_native(p: *mut MoltoPlayer) -> i32 {
    if p.is_null() { 0 } else { 1 }
}

#[no_mangle]
pub extern "C" fn molto_player_reload(p: *mut MoltoPlayer, quality: *const c_char, backend: i32) {
    let Some(mp) = (unsafe { p.as_mut() }) else {
        return;
    };
    let q = {
        let s = cstr_to_str(quality);
        if s.is_empty() {
            mp.desired_quality.clone()
        } else {
            s
        }
    };
    reload_internal(mp, q, backend, 0);
}

#[no_mangle]
pub extern "C" fn molto_player_get_timeline(p: *mut MoltoPlayer, out: *mut MoltoTimeline) -> i32 {
    let (Some(mp), Some(t)) = (unsafe { p.as_ref() }, unsafe { out.as_mut() }) else {
        return 0;
    };
    let info = mp.hub.timeline(mp.player.get_playback_elapsed_ms());
    t.start_ms = info.start_ms;
    t.position_ms = info.position_ms;
    t.end_ms = info.end_ms;
    t.is_vod = if info.is_vod { 1 } else { 0 };
    t.is_seekable = if info.is_seekable { 1 } else { 0 };
    t.is_behind_live = if info.is_behind_live { 1 } else { 0 };
    1
}

#[no_mangle]
pub extern "C" fn molto_player_seek(p: *mut MoltoPlayer, target_ms: u64) -> i32 {
    let Some(mp) = (unsafe { p.as_mut() }) else {
        return 0;
    };
    if seek_to_ms_internal(mp, target_ms) {
        1
    } else {
        0
    }
}

#[no_mangle]
pub extern "C" fn molto_player_seek_relative(p: *mut MoltoPlayer, delta_ms: i64) -> i32 {
    let Some(mp) = (unsafe { p.as_mut() }) else {
        return 0;
    };
    match mp
        .hub
        .resolve_relative_target(mp.player.get_playback_elapsed_ms(), delta_ms)
    {
        Ok(Some(target_ms)) => {
            if seek_to_ms_internal(mp, target_ms) {
                1
            } else {
                0
            }
        }
        Ok(None) => {
            if seek_live_internal(mp) {
                1
            } else {
                0
            }
        }
        Err(()) => 0,
    }
}

#[no_mangle]
pub extern "C" fn molto_player_seek_live(p: *mut MoltoPlayer) -> i32 {
    let Some(mp) = (unsafe { p.as_mut() }) else {
        return 0;
    };
    if seek_live_internal(mp) {
        1
    } else {
        0
    }
}

fn seek_to_ms_internal(mp: &mut MoltoPlayer, target_ms: u64) -> bool {
    let tl = mp.hub.timeline(mp.player.get_playback_elapsed_ms());
    if !tl.is_seekable {
        return false;
    }

    mp.paused = false;
    mp.pause_started_at = None;
    mp.paused_flag.store(false, Ordering::SeqCst);
    mp.catching_up = false;
    mp.desync_ticks = 0;
    mp.player.set_paused(false);
    mp.player.set_speed(1.0);

    if tl.is_vod {
        let new_pipe = StreamPipe::fork_metadata_from(&mp.pipe, "VOD");
        let new_seg_cancel = Arc::new(AtomicBool::new(false));
        let old_pipe = std::mem::replace(&mut mp.pipe, new_pipe.clone());
        let old_seg_cancel = std::mem::replace(&mut mp.seg_cancel, new_seg_cancel.clone());
        let ok = mp.hub.request_vod_seek(
            target_ms,
            new_pipe.clone(),
            new_seg_cancel,
            &old_pipe,
            &old_seg_cancel,
        );
        if !ok {
            return false;
        }
        mp.cancel.cancel_io();
        mp.player.load_pipe(new_pipe);
        true
    } else {
        if target_ms.saturating_add(2500) >= tl.end_ms {
            if tl.is_behind_live {
                return seek_live_internal(mp);
            }
            return true;
        }
        let new_pipe = StreamPipe::fork_metadata_from(&mp.pipe, "DVR");
        let old_pipe = std::mem::replace(&mut mp.pipe, new_pipe.clone());
        old_pipe.close();
        mp.player.load_pipe(new_pipe.clone());
        SeekHub::start_live_dvr_seek(
            &mp.hub,
            target_ms,
            new_pipe,
            mp.stop.clone(),
            mp.paused_flag.clone(),
        )
    }
}

fn seek_live_internal(mp: &mut MoltoPlayer) -> bool {
    if mp.hub.is_vod() {
        return false;
    }
    mp.paused = false;
    mp.pause_started_at = None;
    mp.paused_flag.store(false, Ordering::SeqCst);
    mp.catching_up = false;
    mp.desync_ticks = 0;
    mp.player.set_paused(false);
    mp.player.set_speed(1.0);

    let new_pipe = StreamPipe::fork_metadata_from(&mp.pipe, "LIVE");
    let old_pipe = std::mem::replace(&mut mp.pipe, new_pipe.clone());
    old_pipe.close();
    mp.player.load_pipe(new_pipe.clone());
    mp.hub.return_to_live(new_pipe)
}

#[no_mangle]
pub extern "C" fn molto_player_cycle_quality(
    p: *mut MoltoPlayer,
    backend: i32,
    out_buf: *mut c_char,
    out_len: usize,
) -> i32 {
    let Some(mp) = (unsafe { p.as_mut() }) else {
        return 0;
    };
    let variants = mp
        .pipe
        .variants
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let cur = mp.desired_quality.to_lowercase();
    let next_q = if !variants.is_empty() {
        if variants.len() <= 1 {
            return 0;
        }
        let cur_pos = variants
            .iter()
            .position(|v| {
                v.group_id.to_lowercase() == cur
                    || v.name.to_lowercase() == cur
                    || (cur == "best" && v.group_id == "chunked")
            })
            .unwrap_or(0);
        let next_v = &variants[(cur_pos + 1) % variants.len()];
        if next_v.group_id == "chunked" {
            "best".to_string()
        } else {
            next_v.group_id.clone()
        }
    } else {
        match cur.as_str() {
            "best" | "source" => "720p60".to_string(),
            "720p60" => "480p".to_string(),
            "480p" => "audio_only".to_string(),
            _ => "best".to_string(),
        }
    };

    let resume_vod_ms = if mp.hub.is_vod() {
        mp.hub
            .timeline(mp.player.get_playback_elapsed_ms())
            .position_ms
    } else {
        0
    };
    reload_internal(mp, next_q.clone(), backend, resume_vod_ms);
    if !out_buf.is_null() && out_len > 0 {
        let slice = unsafe { std::slice::from_raw_parts_mut(out_buf, out_len) };
        copy_cstr(slice, &next_q);
    }
    1
}

fn reload_internal(
    mp: &mut MoltoPlayer,
    new_quality: String,
    backend: i32,
    initial_vod_seek_ms: u64,
) {
    mp.stop.store(true, Ordering::SeqCst);
    mp.seg_cancel.store(true, Ordering::SeqCst);
    mp.cancel.cancel();
    mp.hub.shutdown();
    mp.pipe.close();
    if let Some(mut old_worker) = mp.worker.take() {
        let _ = old_worker.stop_and_join(Duration::from_millis(250));
    }

    let new_pipe = StreamPipe::new();
    let new_hub = SeekHub::new(new_pipe.clone(), initial_vod_seek_ms);
    let new_stop = Arc::new(AtomicBool::new(false));
    let new_seg_cancel = Arc::new(AtomicBool::new(false));
    let new_paused = Arc::new(AtomicBool::new(false));
    let new_cancel = CancelToken::new();
    let mode = if backend == 1 {
        BackendMode::StreamlinkLowLatency
    } else {
        BackendMode::NativeRustLlHls
    };

    mp.desired_quality = new_quality.clone();
    mp.backend = backend;
    mp.pipe = new_pipe.clone();
    mp.hub = new_hub.clone();
    mp.stop = new_stop.clone();
    mp.seg_cancel = new_seg_cancel.clone();
    mp.paused_flag = new_paused.clone();
    mp.cancel = new_cancel.clone();
    mp.paused = false;
    mp.pause_started_at = None;
    mp.catching_up = false;
    mp.desync_ticks = 0;

    let worker = spawn_stream_worker(
        mp.target.clone(),
        new_quality,
        mode,
        new_pipe.clone(),
        new_hub,
        new_stop,
        new_seg_cancel,
        new_paused,
        new_cancel,
    );
    mp.worker = Some(worker);
    mp.player.set_paused(false);
    mp.player.set_speed(1.0);
    mp.player.load_pipe(new_pipe);
}

#[no_mangle]
pub extern "C" fn molto_player_tick(
    p: *mut MoltoPlayer,
    auto_catchup: i32,
    out: *mut MoltoTelemetry,
) {
    let Some(mp) = (unsafe { p.as_mut() }) else {
        return;
    };

    let (w, h, fps) = mp.player.get_video_info();
    let cache_s = mp.player.get_cache_duration();
    let is_buffering = mp.player.is_buffering();

    let is_vod = mp.pipe.is_vod.load(Ordering::Relaxed) || mp.hub.is_vod();
    let is_behind_live = mp.hub.is_behind_live();
    let skip_live_resync = is_vod || is_behind_live;

    // Auto-resync on PTS discontinuity (ad break / dropped chunk / playlist rotation) or sustained A/V drift (>0.85s for 3s).
    // Preserves the Live DVR ring buffer by preferring in-place live-pipe swap or in-place DVR re-seek.
    if !mp.paused && !is_vod {
        let avsync = mp.player.get_avsync().abs();
        if h > 0 && !is_buffering && avsync > 0.85 {
            mp.desync_ticks += 1;
        } else {
            mp.desync_ticks = 0;
        }
        let cooldown_ok = mp
            .last_resync_at
            .map(|t| t.elapsed() >= Duration::from_secs(15))
            .unwrap_or(true);
        let soft_cooldown_ok = mp
            .last_soft_resync_at
            .map(|t| t.elapsed() >= Duration::from_secs(4))
            .unwrap_or(true);

        if !is_behind_live {
            let needs_gap_resync = mp.pipe.needs_resync.swap(false, Ordering::SeqCst);
            if needs_gap_resync && soft_cooldown_ok {
                // In-place live-pipe swap: resets demuxer/decoders without re-running GQL/Usher
                // or wiping the Live DVR ring buffer.
                mp.last_soft_resync_at = Some(Instant::now());
                let _ = seek_live_internal(mp);
            } else if mp.desync_ticks >= 6 && cooldown_ok {
                mp.last_resync_at = Some(Instant::now());
                if soft_cooldown_ok {
                    mp.last_soft_resync_at = Some(Instant::now());
                    let _ = seek_live_internal(mp);
                } else {
                    let q = mp.desired_quality.clone();
                    let b = mp.backend;
                    reload_internal(mp, q, b, 0);
                }
            }
        } else {
            mp.pipe.needs_resync.store(false, Ordering::SeqCst);
            if mp.desync_ticks >= 6 && cooldown_ok {
                // DVR playback crossed a PTS discontinuity (e.g. Twitch ad or edge rotation):
                // re-seek DVR in place at current position to reset demuxer/decoders cleanly!
                mp.last_resync_at = Some(Instant::now());
                let cur_pos = mp
                    .hub
                    .timeline(mp.player.get_playback_elapsed_ms())
                    .position_ms;
                let _ = seek_to_ms_internal(mp, cur_pos);
            }
        }
    } else if is_vod {
        mp.desync_ticks = 0;
        mp.pipe.needs_resync.store(false, Ordering::SeqCst);
    }

    if auto_catchup != 0 && !mp.paused && !skip_live_resync {
        if cache_s > 2.5 && !mp.catching_up {
            mp.player.set_speed(1.04);
            mp.catching_up = true;
        } else if cache_s < 1.0 && mp.catching_up {
            mp.player.set_speed(1.0);
            mp.catching_up = false;
        }
    } else if mp.catching_up {
        mp.player.set_speed(1.0);
        mp.catching_up = false;
    }

    if let Some(t) = unsafe { out.as_mut() } {
        let pipe_status = mp
            .pipe
            .status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let status = mp.player.get_decoder_status().unwrap_or(pipe_status);
        let quality = mp
            .pipe
            .active_quality
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let edge_ms = if is_behind_live {
            0
        } else {
            mp.pipe.estimated_latency_ms.load(Ordering::Relaxed)
        };
        let cache_ms = (cache_s.max(0.0) * 1000.0) as u64;
        t.width = w as i32;
        t.height = h as i32;
        t.fps = fps as f32;
        t.latency_ms = if edge_ms > 0 {
            (edge_ms + cache_ms) as u32
        } else {
            0
        };
        t.is_live = if !is_behind_live && status == "LIVE" {
            1
        } else {
            0
        };
        copy_cstr(&mut t.quality, &quality);
        copy_cstr(&mut t.status, &status);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;
    use windows::core::w;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;

    #[test]
    fn engine_init_uses_native_d3d11va_without_loading_libmpv() {
        let dir = CString::new(std::env::temp_dir().to_string_lossy().as_ref()).unwrap();
        assert_eq!(molto_engine_init(dir.as_ptr()), 1);
        assert!(NATIVE_AVAILABLE.load(Ordering::Acquire));
        // Prove libmpv-2.dll was NEVER loaded into the process!
        let mpv_mod = unsafe { GetModuleHandleW(w!("libmpv-2.dll")) };
        assert!(mpv_mod.is_err(), "libmpv-2.dll must NOT be loaded during native init");

        // Full offline C-ABI lifecycle with 2 concurrent native players (offscreen hwnd=0,
        // local loopback URLs so this test NEVER hits live gql.twitch.tv over the internet):
        let ch1 = CString::new("http://127.0.0.1:1/offline_test_1.m3u8").unwrap();
        let ch2 = CString::new("http://127.0.0.1:1/offline_test_2.m3u8").unwrap();
        let q = CString::new("best").unwrap();
        let p1 = molto_player_create(0, ch1.as_ptr(), q.as_ptr(), 35.0, 0, 1, 0);
        let p2 = molto_player_create(0, ch2.as_ptr(), q.as_ptr(), 35.0, 1, 1, 0);
        assert!(!p1.is_null() && !p2.is_null());
        assert_eq!(molto_player_is_native(p1), 1);
        assert_eq!(molto_player_is_native(p2), 1);

        molto_player_set_volume(p1, 50.0);
        molto_player_set_mute(p2, 0);
        molto_player_set_hwdec(p1, 0);
        molto_player_set_hwdec(p1, 1);
        molto_player_set_brightness(p1, 1.1);
        molto_player_set_hwnd(p1, 0);
        assert_eq!(molto_player_get_avsync(p1), 0.0);
        let mut tel = MoltoTelemetry {
            width: 0,
            height: 0,
            fps: 0.0,
            latency_ms: 0,
            is_live: 0,
            quality: [0; 32],
            status: [0; 48],
        };
        molto_player_tick(p1, 1, &mut tel);
        molto_player_tick(p2, 1, &mut tel);

        molto_player_destroy(p1);
        molto_player_destroy(p2);
        molto_engine_trim_memory();

        // Still ZERO libmpv-2.dll loaded!
        let mpv_mod_after = unsafe { GetModuleHandleW(w!("libmpv-2.dll")) };
        assert!(
            mpv_mod_after.is_err(),
            "libmpv-2.dll must remain unloaded after native playback"
        );
    }

    fn current_ram_mb() -> (f64, f64) {
        use windows::Win32::System::ProcessStatus::{
            K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX,
        };
        unsafe {
            let mut pmc = PROCESS_MEMORY_COUNTERS_EX::default();
            pmc.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
            let _ = K32GetProcessMemoryInfo(
                GetCurrentProcess(),
                &mut pmc as *mut PROCESS_MEMORY_COUNTERS_EX as *mut _,
                pmc.cb,
            );
            (
                pmc.WorkingSetSize as f64 / (1024.0 * 1024.0),
                pmc.PrivateUsage as f64 / (1024.0 * 1024.0),
            )
        }
    }

    #[test]
    #[ignore]
    fn bench_full_engine_suite() {
        // 1. MPEG-TS Demuxer Throughput (64 MB real Twitch 1080p60 H.264 + AAC TS stream)
        let sample_ts: Vec<u8> = std::env::var("MOLTO_TEST_TS")
            .ok()
            .and_then(|p| std::fs::read(p).ok())
            .filter(|b| b.len() >= 188 * 100)
            .unwrap_or_else(|| {
                // Build realistic 1 MB synthetic MPEG-TS with PAT + PMT + H.264 video PES + ADTS audio PES
                let mut ts = Vec::with_capacity(188 * 6000);
                // PAT (PID 0) -> PMT on PID 0x1000
                let mut pat = [0xFFu8; 188];
                pat[0] = 0x47; pat[1] = 0x40; pat[2] = 0x00; pat[3] = 0x10;
                pat[4] = 0x00; pat[5] = 0x00; pat[6] = 0xB0; pat[7] = 0x0D;
                pat[8] = 0x00; pat[9] = 0x01; pat[10] = 0xC1; pat[11] = 0x00; pat[12] = 0x00;
                pat[13] = 0x00; pat[14] = 0x01; pat[15] = 0xF0; pat[16] = 0x00;
                ts.extend_from_slice(&pat);
                // PMT (PID 0x1000) -> Video 0x100 (H.264 0x1B), Audio 0x101 (AAC 0x0F)
                let mut pmt = [0xFFu8; 188];
                pmt[0] = 0x47; pmt[1] = 0x50; pmt[2] = 0x00; pmt[3] = 0x10;
                pmt[4] = 0x00; pmt[5] = 0x02; pmt[6] = 0xB0; pmt[7] = 0x17;
                pmt[8] = 0x00; pmt[9] = 0x01; pmt[10] = 0xC1; pmt[11] = 0x00; pmt[12] = 0x00;
                pmt[13] = 0xE1; pmt[14] = 0x00; pmt[15] = 0xF0; pmt[16] = 0x00;
                pmt[17] = 0x1B; pmt[18] = 0xE1; pmt[19] = 0x00; pmt[20] = 0xF0; pmt[21] = 0x00;
                pmt[22] = 0x0F; pmt[23] = 0xE1; pmt[24] = 0x01; pmt[25] = 0xF0; pmt[26] = 0x00;
                ts.extend_from_slice(&pmt);
                // 300 frames of 18 TS packets video + 2 TS packets audio
                for f in 0u64..300 {
                    let pts = f * 1500; // 60fps
                    let mut v0 = [0xAAu8; 188];
                    v0[0] = 0x47; v0[1] = 0x41; v0[2] = 0x00; v0[3] = 0x10;
                    v0[4] = 0x00; v0[5] = 0x00; v0[6] = 0x01; v0[7] = 0xE0;
                    v0[8] = 0x00; v0[9] = 0x00; v0[10] = 0x80; v0[11] = 0x80; v0[12] = 0x05;
                    v0[13] = 0x21 | (((pts >> 30) as u8 & 0x07) << 1);
                    v0[14] = (pts >> 22) as u8;
                    v0[15] = 0x01 | (((pts >> 15) as u8 & 0x7F) << 1);
                    v0[16] = (pts >> 7) as u8;
                    v0[17] = 0x01 | (((pts as u8) & 0x7F) << 1);
                    ts.extend_from_slice(&v0);
                    for _ in 0..17 {
                        let mut vc = [0xBBu8; 188];
                        vc[0] = 0x47; vc[1] = 0x01; vc[2] = 0x00; vc[3] = 0x10;
                        ts.extend_from_slice(&vc);
                    }
                    let mut a0 = [0x00u8; 188];
                    a0[0] = 0x47; a0[1] = 0x41; a0[2] = 0x01; a0[3] = 0x10;
                    a0[4] = 0x00; a0[5] = 0x00; a0[6] = 0x01; a0[7] = 0xC0;
                    a0[8] = 0x00; a0[9] = 0x00; a0[10] = 0x80; a0[11] = 0x80; a0[12] = 0x05;
                    a0[13..18].copy_from_slice(&v0[13..18]);
                    a0[18] = 0xFF; a0[19] = 0xF1; a0[20] = 0x4C; a0[21] = 0x80;
                    ts.extend_from_slice(&a0);
                }
                ts
            });

        let target_bytes = 64 * 1024 * 1024usize;
        let reps = (target_bytes / sample_ts.len()).max(1);
        let mut demux = ts_demux::TsDemuxer::new();
        let mut out = Vec::with_capacity(128);
        let mut total_pkts = 0usize;
        let t0 = Instant::now();
        for _ in 0..reps {
            for chunk in sample_ts.chunks(16 * 1024) {
                demux.push_bytes(chunk, &mut out);
                total_pkts += out.len();
                out.clear();
            }
        }
        let dt_demux = t0.elapsed().as_secs_f64();
        let mb_demux = (sample_ts.len() * reps) as f64 / (1024.0 * 1024.0);
        println!(
            "BENCH_TS_DEMUX: {:.1} MB in {:.1} ms => {:.1} MB/s ({} ES pkts)",
            mb_demux,
            dt_demux * 1000.0,
            mb_demux / dt_demux,
            total_pkts
        );

        // 2. StreamPipe threaded 64 MB throughput (16 KB chunks)
        let pipe = StreamPipe::new();
        let pipe_r = pipe.clone();
        let reader = std::thread::spawn(move || {
            let mut buf = vec![0u8; 32 * 1024];
            let mut got = 0usize;
            loop {
                let n = pipe_r.read_blocking(&mut buf);
                if n == 0 {
                    break;
                }
                got += n;
            }
            got
        });
        let chunk16 = vec![0x47u8; 16 * 1024];
        let t1 = Instant::now();
        for _ in 0..(64 * 1024 / 16) {
            pipe.push(&chunk16);
        }
        pipe.close();
        let got = reader.join().unwrap();
        let dt_pipe = t1.elapsed().as_secs_f64();
        let mb_pipe = got as f64 / (1024.0 * 1024.0);
        println!(
            "BENCH_STREAM_PIPE: {:.1} MB in {:.1} ms => {:.1} MB/s",
            mb_pipe,
            dt_pipe * 1000.0,
            mb_pipe / dt_pipe
        );

        // 3. HLS Master + Media Playlist Parser throughput
        let master = "#EXTM3U\n\
            #EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID=\"chunked\",NAME=\"1080p60 (source)\",AUTOSELECT=YES,DEFAULT=YES\n\
            #EXT-X-STREAM-INF:BANDWIDTH=6500000,RESOLUTION=1920x1080,FRAME-RATE=60.000,VIDEO=\"chunked\"\n\
            https://video-weaver.jfk02.hls.ttvnw.net/v1/playlist/source.m3u8\n\
            #EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID=\"720p60\",NAME=\"720p60\",AUTOSELECT=YES\n\
            #EXT-X-STREAM-INF:BANDWIDTH=3200000,RESOLUTION=1280x720,FRAME-RATE=60.000,VIDEO=\"720p60\"\n\
            https://video-weaver.jfk02.hls.ttvnw.net/v1/playlist/720p60.m3u8\n";
        let media = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:9001\n\
            #EXT-X-PROGRAM-DATE-TIME:2026-12-10T18:00:00.000Z\n\
            #EXTINF:2.000,live\nseg1.ts\n#EXTINF:2.000,live\nseg2.ts\n\
            #EXTINF:2.000,live\nseg3.ts\n#EXT-X-TWITCH-PREFETCH:https://edge.ttvnw.net/pf1.ts\n\
            #EXT-X-TWITCH-PREFETCH:https://edge.ttvnw.net/pf2.ts\n";
        let t2 = Instant::now();
        let mut acc_cnt = 0usize;
        for _ in 0..5000 {
            let v = twitch::bench_parse_playlists(master, media);
            acc_cnt += v;
        }
        let dt_hls = t2.elapsed().as_secs_f64();
        println!(
            "BENCH_HLS_PARSE: 5000x in {:.2} ms => {:.2} us/parse (acc={})",
            dt_hls * 1000.0,
            (dt_hls * 1_000_000.0) / 5000.0,
            acc_cnt
        );

        // 4. Native D3D11VA RAM & Decode Benchmark
        let (ws0, priv0) = current_ram_mb();
        let dir = CString::new(std::env::temp_dir().to_string_lossy().as_ref()).unwrap();
        assert_eq!(molto_engine_init(dir.as_ptr()), 1);
        let (ws1, priv1) = current_ram_mb();
        println!(
            "BENCH_RAM_IDLE -> NATIVE_INIT: WS {:.1}->{:.1} MB (+{:.1} MB) | Private {:.1}->{:.1} MB (+{:.1} MB)",
            ws0, ws1, ws1 - ws0, priv0, priv1, priv1 - priv0
        );

        let (dec_fps, dec_ms) = native_player::bench_d3d11va_decode_1080p60();
        let (ws2, priv2) = current_ram_mb();
        println!(
            "BENCH_NATIVE_D3D11VA_1080P60: {:.1} fps ({:.2} ms/frame) | WS {:.1} MB | Private {:.1} MB",
            dec_fps, dec_ms, ws2, priv2
        );

        molto_engine_trim_memory();
        let (ws_trim, priv_trim) = current_ram_mb();
        println!(
            "BENCH_RAM_AFTER_TRIM: WS {:.1} MB | Private {:.1} MB",
            ws_trim, priv_trim
        );
    }
}
