//! Pure-Rust Native Windows Media Foundation + Shared D3D11VA + WASAPI Stream Player.
//! Zero `libmpv-2.dll`, zero FFmpeg, zero ANGLE/libplacebo/shaderc/LuaJIT!
//! Uses a single shared ID3D11Device across all concurrent streams for minimal RAM & CPU.

use super::fmp4_demux::Fmp4Demuxer;
use super::ts_demux::{DemuxPacket, TsDemuxer, VideoCodec};
use super::twitch::StreamPipe;
use std::collections::{HashMap, VecDeque};
use std::mem::ManuallyDrop;
use std::sync::atomic::{
    AtomicBool, AtomicI64, AtomicIsize, AtomicU32, AtomicU64, AtomicUsize, Ordering,
};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

use windows::core::{Interface, GUID, HRESULT};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, RECT, RPC_E_CHANGED_MODE};
#[cfg(not(test))]
use windows::Win32::Foundation::DXGI_STATUS_OCCLUDED;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    ID3D11RenderTargetView, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice,
    ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView, D3D11_CPU_ACCESS_WRITE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_WRITE,
    D3D11_SDK_VERSION, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11_VIDEO_COLOR, D3D11_VIDEO_COLOR_0,
    D3D11_VIDEO_COLOR_RGBA, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_FILTER_BRIGHTNESS,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
    D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_UNKNOWN,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIDevice, IDXGIDevice3, IDXGIFactory2, IDXGISwapChain1, DXGI_PRESENT, DXGI_SCALING_STRETCH,
    DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
#[cfg(not(test))]
use windows::Win32::Graphics::Dxgi::DXGI_PRESENT_TEST;
use windows::Win32::Graphics::Gdi::{
    CreateSolidBrush, DeleteObject, FillRect, GetDC, ReleaseDC, SetStretchBltMode, StretchDIBits,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, COLORONCOLOR, DIB_RGB_COLORS, SRCCOPY,
};
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    WAVEFORMATEX,
};
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMFActivate, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaType,
    IMFSample, IMFTransform, MFCreateDXGIDeviceManager, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFStartup, MFTEnumEx, MFAudioFormat_AAC, MFAudioFormat_Float,
    MFMediaType_Audio, MFMediaType_Video, MFVideoArea, MFVideoFormat_H264, MFVideoFormat_HEVC,
    MFVideoFormat_NV12, MFVideoInterlace_Progressive, MFT_CATEGORY_VIDEO_DECODER,
    MFT_ENUM_FLAG_LOCALMFT, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFSTARTUP_NOSOCKET,
    MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_BITS_PER_SAMPLE,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE,
    MF_MT_USER_DATA, MF_VERSION,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateWaitableTimerExW, SetWaitableTimer, WaitForSingleObject,
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
};
use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, IsWindow};
#[cfg(not(test))]
use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, IsIconic, IsWindowVisible, GA_ROOT};

// Standard built-in Windows Media Foundation decoder CLSIDs (msmpeg2vdec.dll & msmpeg2adec.dll)
const CLSID_CMS_H264_DECODER_MFT: GUID = GUID::from_u128(0x62ce7e72_4c71_4d20_b15d_452831a87d9d);
const CLSID_CMS_AAC_DEC_MFT: GUID = GUID::from_u128(0x32d186a7_218f_4c75_8876_dd77273a8999);

const DXGI_ERR_DEVICE_REMOVED: HRESULT = HRESULT(0x887A_0005u32 as i32);
const DXGI_ERR_DEVICE_HUNG: HRESULT = HRESULT(0x887A_0006u32 as i32);
const DXGI_ERR_DEVICE_RESET: HRESULT = HRESULT(0x887A_0007u32 as i32);
const DXGI_ERR_DRIVER_INTERNAL: HRESULT = HRESULT(0x887A_0020u32 as i32);

#[inline]
fn is_device_removed_hr(hr: HRESULT) -> bool {
    matches!(
        hr,
        DXGI_ERR_DEVICE_REMOVED
            | DXGI_ERR_DEVICE_HUNG
            | DXGI_ERR_DEVICE_RESET
            | DXGI_ERR_DRIVER_INTERNAL
    )
}

#[inline]
unsafe fn is_gpu_device_removed(gpu: &SharedGpu) -> bool {
    gpu.device.GetDeviceRemovedReason().is_err()
}

enum GpuError {
    DeviceRemoved(String),
    Other(String),
}

impl GpuError {
    #[inline]
    fn is_device_removed(&self) -> bool {
        matches!(self, Self::DeviceRemoved(_))
    }
}

unsafe fn map_gpu_err(gpu: &SharedGpu, ctx: &str, err: windows::core::Error) -> GpuError {
    let msg = format!("{ctx}: {err}");
    if is_device_removed_hr(err.code()) || is_gpu_device_removed(gpu) {
        GpuError::DeviceRemoved(msg)
    } else {
        GpuError::Other(msg)
    }
}

unsafe fn map_gpu_hr(gpu: &SharedGpu, ctx: &str, hr: HRESULT) -> GpuError {
    let msg = format!("{ctx}: {hr:?}");
    if is_device_removed_hr(hr) || is_gpu_device_removed(gpu) {
        GpuError::DeviceRemoved(msg)
    } else {
        GpuError::Other(msg)
    }
}

/// Single process-wide shared D3D11 Device + DXGI Device Manager (shared across ALL streams!).
struct SharedGpu {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    dxgi_factory: IDXGIFactory2,
    dxgi_manager: IMFDXGIDeviceManager,
    /// Serializes immediate video_context state + VideoProcessorBlt across concurrent streams.
    blt_lock: Mutex<()>,
}

unsafe impl Send for SharedGpu {}
unsafe impl Sync for SharedGpu {}

/// RAII COM MTA guard for engine-owned worker threads. Calls `CoUninitialize()` on drop ONLY
/// when `CoInitializeEx` succeeded (`S_OK`/`S_FALSE`), and gracefully tolerates `RPC_E_CHANGED_MODE`.
struct ComMtaGuard {
    needs_uninit: bool,
}

impl ComMtaGuard {
    fn enter() -> Result<Self, String> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self { needs_uninit: true })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                needs_uninit: false,
            })
        } else {
            Err(format!("CoInitializeEx(MTA) failed: {hr:?}"))
        }
    }
}

impl Drop for ComMtaGuard {
    fn drop(&mut self) {
        if self.needs_uninit {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

/// Runs a COM/MF/D3D11 initialization closure on a dedicated short-lived MTA thread so
/// calling `molto_engine_init` / `ensure_native_ready` from Qt's STA GUI thread never calls
/// `CoInitializeEx(COINIT_MULTITHREADED)` on the GUI thread.
fn run_on_mta_thread<T, F>(f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    let handle = std::thread::Builder::new()
        .name("molto-mta-init".to_string())
        .spawn(move || {
            let _com = ComMtaGuard::enter()?;
            f()
        })
        .map_err(|e| format!("spawn molto-mta-init: {e}"))?;
    handle
        .join()
        .map_err(|_| "molto-mta-init thread panicked".to_string())?
}

static MF_READY: Mutex<bool> = Mutex::new(false);
static SHARED_GPU: RwLock<Option<Arc<SharedGpu>>> = RwLock::new(None);
static GPU_INIT_LOCK: Mutex<()> = Mutex::new(());
static ACTIVE_NATIVE_SESSIONS: AtomicUsize = AtomicUsize::new(0);

fn ensure_mf_started() -> Result<(), String> {
    let mut ready = MF_READY.lock().unwrap_or_else(|e| e.into_inner());
    if *ready {
        return Ok(());
    }
    run_on_mta_thread(|| unsafe {
        MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).map_err(|e| format!("MFStartup: {e}"))
    })?;
    *ready = true;
    Ok(())
}

fn create_shared_gpu() -> Result<Arc<SharedGpu>, String> {
    run_on_mta_thread(|| unsafe {
        let feature_levels = [
            D3D_FEATURE_LEVEL_11_1,
            D3D_FEATURE_LEVEL_11_0,
            D3D_FEATURE_LEVEL_10_1,
            D3D_FEATURE_LEVEL_10_0,
        ];
        let mut device = None;
        let mut context = None;
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            None,
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&feature_levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .map_err(|e| format!("D3D11CreateDevice: {e}"))?;

        let device = device.ok_or("D3D11 device null")?;
        let context = context.ok_or("D3D11 context null")?;

        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            let _ = mt.SetMultithreadProtected(true);
        }

        let video_device: ID3D11VideoDevice = device
            .cast()
            .map_err(|e| format!("ID3D11VideoDevice: {e}"))?;
        let video_context: ID3D11VideoContext = context
            .cast()
            .map_err(|e| format!("ID3D11VideoContext: {e}"))?;

        let dxgi_dev: IDXGIDevice = device.cast().map_err(|e| format!("IDXGIDevice: {e}"))?;
        let adapter = dxgi_dev
            .GetAdapter()
            .map_err(|e| format!("GetAdapter: {e}"))?;
        let dxgi_factory: IDXGIFactory2 = adapter
            .GetParent()
            .map_err(|e| format!("GetParent IDXGIFactory2: {e}"))?;

        let mut reset_token = 0u32;
        let mut dxgi_manager = None;
        MFCreateDXGIDeviceManager(&mut reset_token, &mut dxgi_manager)
            .map_err(|e| format!("MFCreateDXGIDeviceManager: {e}"))?;
        let dxgi_manager = dxgi_manager.ok_or("IMFDXGIDeviceManager null")?;
        dxgi_manager
            .ResetDevice(&device, reset_token)
            .map_err(|e| format!("ResetDevice: {e}"))?;

        Ok(Arc::new(SharedGpu {
            device,
            context,
            video_device,
            video_context,
            dxgi_factory,
            dxgi_manager,
            blt_lock: Mutex::new(()),
        }))
    })
}

fn shared_gpu() -> Result<Arc<SharedGpu>, String> {
    ensure_mf_started()?;
    {
        let guard = SHARED_GPU.read().unwrap_or_else(|e| e.into_inner());
        if let Some(ref gpu) = *guard {
            return Ok(Arc::clone(gpu));
        }
    }
    let _init_guard = GPU_INIT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    {
        let guard = SHARED_GPU.read().unwrap_or_else(|e| e.into_inner());
        if let Some(ref gpu) = *guard {
            return Ok(Arc::clone(gpu));
        }
    }
    let created = create_shared_gpu()?;
    let mut guard = SHARED_GPU.write().unwrap_or_else(|e| e.into_inner());
    *guard = Some(Arc::clone(&created));
    Ok(created)
}

/// Invalidates the process-wide SharedGpu after a GPU TDR / DXGI_ERROR_DEVICE_REMOVED,
/// clearing the cached Arc ONLY if it still points to `failed` (safe under concurrent recovery).
fn invalidate_shared_gpu(failed: &Arc<SharedGpu>, force: bool) -> bool {
    let removed = force || unsafe { is_gpu_device_removed(failed) };
    if !removed {
        return false;
    }
    let _init_guard = GPU_INIT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut guard = SHARED_GPU.write().unwrap_or_else(|e| e.into_inner());
    if let Some(ref cur) = *guard {
        if Arc::ptr_eq(cur, failed) {
            *guard = None;
        }
    }
    true
}

pub fn ensure_native_ready() -> Result<(), String> {
    // Media Foundation is always required; D3D11VA hardware is opportunistic with automatic CPU+GDI fallback.
    ensure_mf_started()?;
    let _ = shared_gpu();
    Ok(())
}

/// Releases cached NVIDIA/AMD D3D11 driver surfaces & staging buffers back to Windows
/// ONLY when no native playback session is active (so ClearState never disrupts live streams).
pub fn trim_gpu_memory() {
    if ACTIVE_NATIVE_SESSIONS.load(Ordering::Acquire) > 0 {
        return;
    }
    let gpu_opt = SHARED_GPU
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Some(gpu) = gpu_opt {
        let _g = gpu.blt_lock.lock().unwrap_or_else(|e| e.into_inner());
        if ACTIVE_NATIVE_SESSIONS.load(Ordering::Acquire) > 0 {
            return;
        }
        unsafe {
            if is_gpu_device_removed(&gpu) {
                drop(_g);
                invalidate_shared_gpu(&gpu, true);
                return;
            }
            gpu.context.ClearState();
            gpu.context.Flush();
            if let Ok(dxgi3) = gpu.device.cast::<IDXGIDevice3>() {
                dxgi3.Trim();
            }
        }
    }
}

/// Event-driven bounded MPSC queue replacing `sync_channel` + `sleep(4ms)` polling.
/// Wakes producers/consumers immediately on push/pop/close with zero polling wakeups.
struct BoundedQueue<T> {
    inner: Mutex<BoundedQueueState<T>>,
    not_empty: Condvar,
    not_full: Condvar,
    cap: usize,
}

struct BoundedQueueState<T> {
    buf: VecDeque<T>,
    closed: bool,
    waiting_pop: bool,
    waiting_push: bool,
}

impl<T> BoundedQueue<T> {
    fn new(cap: usize) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(BoundedQueueState {
                buf: VecDeque::with_capacity(cap),
                closed: false,
                waiting_pop: false,
                waiting_push: false,
            }),
            not_empty: Condvar::new(),
            not_full: Condvar::new(),
            cap: cap.max(1),
        })
    }

    fn close(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.closed = true;
        self.not_empty.notify_all();
        self.not_full.notify_all();
    }

    fn is_closed(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).closed
    }

    fn pts_span_ms(&self, get_pts_us: impl Fn(&T) -> i64) -> u32 {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.buf.len() < 2 {
            return 0;
        }
        let mut min_pts = i64::MAX;
        let mut max_pts = i64::MIN;
        for item in &g.buf {
            let p = get_pts_us(item);
            if p < min_pts {
                min_pts = p;
            }
            if p > max_pts {
                max_pts = p;
            }
        }
        let span_us = max_pts.saturating_sub(min_pts).clamp(0, 60_000_000);
        (span_us / 1000) as u32
    }

    fn push(&self, item: T, sess_stop: &AtomicBool, sh: &NativeShared) -> bool {
        let wake_pop = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            while g.buf.len() >= self.cap && !g.closed && !should_stop(sess_stop, sh) {
                g.waiting_push = true;
                g = self.not_full.wait(g).unwrap_or_else(|e| e.into_inner());
            }
            g.waiting_push = false;
            if g.closed || should_stop(sess_stop, sh) {
                return false;
            }
            g.buf.push_back(item);
            let w = g.waiting_pop;
            if w {
                g.waiting_pop = false;
            }
            w
        };
        if wake_pop {
            self.not_empty.notify_one();
        }
        true
    }

    fn pop_timeout(&self, timeout: Duration) -> Option<Option<T>> {
        let (res, wake_push) = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.buf.is_empty() && !g.closed {
                g.waiting_pop = true;
                let (ng, _) = self
                    .not_empty
                    .wait_timeout(g, timeout)
                    .unwrap_or_else(|e| e.into_inner());
                g = ng;
                g.waiting_pop = false;
            }
            if let Some(item) = g.buf.pop_front() {
                let w = g.waiting_push;
                if w {
                    g.waiting_push = false;
                }
                (Some(Some(item)), w)
            } else if g.closed {
                (None, false)
            } else {
                (Some(None), false)
            }
        };
        if wake_push {
            self.not_full.notify_one();
        }
        res
    }

    fn try_pop(&self) -> Option<T> {
        let (item, wake_push) = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let item = g.buf.pop_front();
            let w = item.is_some() && g.waiting_push;
            if w {
                g.waiting_push = false;
            }
            (item, w)
        };
        if wake_push {
            self.not_full.notify_one();
        }
        item
    }
}

/// RAII guard ensuring a BoundedQueue is closed on every exit path (including early MFT/COM errors)
/// so producer/demux threads can never deadlock waiting on a dead consumer.
struct QueueCloseGuard<T>(Arc<BoundedQueue<T>>);

impl<T> Drop for QueueCloseGuard<T> {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// Microsecond-interpolated audio clock anchor: eliminates 21.3ms AAC frame-step judder
/// so 60.00 FPS video frames pace with sub-millisecond smoothness!
#[derive(Clone, Copy)]
struct AudioClockAnchor {
    wall: Instant,
    pts_us: i64,
    speed: f64,
}

impl AudioClockAnchor {
    #[inline]
    fn current_pts_us(&self, now: Instant) -> i64 {
        let elapsed_us = now.saturating_duration_since(self.wall).as_micros() as f64;
        self.pts_us + (elapsed_us * self.speed) as i64
    }
}

/// Reusable Media Foundation input/output sample & buffer (zero COM allocations per frame!).
struct ReusableMfSample {
    sample: IMFSample,
    buf: IMFMediaBuffer,
    cap: u32,
}

impl ReusableMfSample {
    unsafe fn new(initial_cap: u32) -> Result<Self, String> {
        let cap = initial_cap.max(4096);
        let sample = MFCreateSample().map_err(|e| format!("MFCreateSample: {e}"))?;
        let buf = MFCreateMemoryBuffer(cap).map_err(|e| format!("MFCreateMemoryBuffer: {e}"))?;
        sample
            .AddBuffer(&buf)
            .map_err(|e| format!("AddBuffer: {e}"))?;
        Ok(Self { sample, buf, cap })
    }

    unsafe fn fill_from_slice(&mut self, data: &[u8], sample_time_100ns: i64) -> Result<&IMFSample, String> {
        let need = data.len() as u32;
        if need > self.cap {
            let new_cap = (need + 16384).next_power_of_two();
            let new_buf =
                MFCreateMemoryBuffer(new_cap).map_err(|e| format!("MFCreateMemoryBuffer: {e}"))?;
            let _ = self.sample.RemoveAllBuffers();
            self.sample
                .AddBuffer(&new_buf)
                .map_err(|e| format!("AddBuffer: {e}"))?;
            self.buf = new_buf;
            self.cap = new_cap;
        }
        let mut dst = std::ptr::null_mut();
        self.buf
            .Lock(&mut dst, None, None)
            .map_err(|e| format!("Lock: {e}"))?;
        std::ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len());
        let _ = self.buf.Unlock();
        let _ = self.buf.SetCurrentLength(need);
        let _ = self.sample.SetSampleTime(sample_time_100ns);
        Ok(&self.sample)
    }

    unsafe fn reset_for_output(&self) {
        let _ = self.buf.SetCurrentLength(0);
    }
}

/// Shared atomic control & telemetry state between UI thread and native decode/render threads.
struct NativeShared {
    stop: AtomicBool,
    paused: AtomicBool,
    muted: AtomicBool,
    hwdec: AtomicBool,
    volume_x100: AtomicU32,     // 0..=15000 (10000 = 100%)
    speed_x1000: AtomicU32,     // 500..=2000 (1000 = 1.0x)
    brightness_x100: AtomicU32, // 20..=200 (100 = 1.0 normal)
    target_hwnd: AtomicIsize,   // Updated live if Qt recreates child HWND during splitter/dock relayout
    hwnd_gen: AtomicU64,        // Monotonic generation bumped on every set_hwnd (including 0 detach)

    // Telemetry
    width: AtomicU32,
    height: AtomicU32,
    fps_x100: AtomicU32,
    frames_presented: AtomicU64,
    avsync_ms: AtomicI64,
    cache_ms: AtomicU32,
    media_pts_ms: AtomicI64,
    audio_anchor: Mutex<Option<AudioClockAnchor>>,
    decoder_status: Mutex<Option<String>>,
}

impl NativeShared {
    fn new(hwnd: isize, volume: f64, muted: bool, hwdec: bool) -> Arc<Self> {
        Arc::new(Self {
            stop: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            muted: AtomicBool::new(muted),
            hwdec: AtomicBool::new(hwdec),
            volume_x100: AtomicU32::new((volume.clamp(0.0, 150.0) * 100.0) as u32),
            speed_x1000: AtomicU32::new(1000),
            brightness_x100: AtomicU32::new(100),
            target_hwnd: AtomicIsize::new(hwnd),
            hwnd_gen: AtomicU64::new(1),
            width: AtomicU32::new(0),
            height: AtomicU32::new(0),
            fps_x100: AtomicU32::new(0),
            frames_presented: AtomicU64::new(0),
            avsync_ms: AtomicI64::new(0),
            cache_ms: AtomicU32::new(0),
            media_pts_ms: AtomicI64::new(0),
            audio_anchor: Mutex::new(None),
            decoder_status: Mutex::new(None),
        })
    }

    fn set_decoder_status(&self, msg: Option<&str>) {
        let mut g = self
            .decoder_status
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *g = msg.map(|s| s.to_string());
    }

    fn get_decoder_status(&self) -> Option<String> {
        self.decoder_status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn load_hwnd_with_gen(&self) -> (HWND, u64) {
        let g1 = self.hwnd_gen.load(Ordering::Acquire);
        let h = self.target_hwnd.load(Ordering::Acquire);
        let g2 = self.hwnd_gen.load(Ordering::Acquire);
        if g1 == g2 {
            (HWND(h as *mut _), g1)
        } else {
            let h2 = self.target_hwnd.load(Ordering::Acquire);
            (HWND(h2 as *mut _), g2)
        }
    }

    fn set_audio_clock(&self, pts_us: i64, speed: f64) {
        self.media_pts_ms
            .store(pts_us.max(0) / 1000, Ordering::Relaxed);
        let mut g = self.audio_anchor.lock().unwrap_or_else(|e| e.into_inner());
        *g = Some(AudioClockAnchor {
            wall: Instant::now(),
            pts_us,
            speed,
        });
    }

    fn clear_audio_clock(&self) {
        let mut g = self.audio_anchor.lock().unwrap_or_else(|e| e.into_inner());
        *g = None;
    }

    fn read_audio_clock_us(&self) -> Option<i64> {
        let g = self.audio_anchor.lock().unwrap_or_else(|e| e.into_inner());
        g.map(|a| a.current_pts_us(Instant::now()))
    }
}

fn compute_total_cache_ms(
    wasapi_buf_ms: u32,
    aud_q_span_ms: u32,
    vid_q_span_ms: u32,
    pipe_buffered_bytes: usize,
    bitrate_bps: u64,
) -> u64 {
    let queue_span_ms = aud_q_span_ms.max(vid_q_span_ms) as u64;
    let eff_bitrate = bitrate_bps.max(500_000);
    let pipe_queued_ms = (pipe_buffered_bytes as u64).saturating_mul(8_000) / eff_bitrate;
    (wasapi_buf_ms as u64)
        .saturating_add(queue_span_ms)
        .saturating_add(pipe_queued_ms)
}

struct SessionHandles {
    stop: Arc<AtomicBool>,
    pipe: Arc<StreamPipe>,
    vid_q: Arc<BoundedQueue<VideoEsPkt>>,
    aud_q: Arc<BoundedQueue<AudioEsPkt>>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl SessionHandles {
    fn stop_and_join(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.pipe.close();
        self.vid_q.close();
        self.aud_q.close();
        for h in self.threads.drain(..) {
            let _ = h.join();
        }
        ACTIVE_NATIVE_SESSIONS.fetch_sub(1, Ordering::AcqRel);
    }
}

pub struct NativePlayer {
    hwnd: isize,
    shared: Arc<NativeShared>,
    session: Option<SessionHandles>,
}

impl NativePlayer {
    pub fn new(hwnd: isize, volume: f64, muted: bool, hwdec: bool) -> Result<Self, String> {
        ensure_native_ready()?;
        Ok(Self {
            hwnd,
            shared: NativeShared::new(hwnd, volume, muted, hwdec),
            session: None,
        })
    }

    pub fn set_hwnd(&mut self, hwnd: isize) {
        if hwnd != self.hwnd || hwnd == 0 {
            self.hwnd = hwnd;
            self.shared.target_hwnd.store(hwnd, Ordering::Release);
            self.shared.hwnd_gen.fetch_add(1, Ordering::AcqRel);
        }
    }

    pub fn load_pipe(&mut self, pipe: Arc<StreamPipe>) {
        self.stop();

        self.shared.stop.store(false, Ordering::SeqCst);
        self.shared.paused.store(false, Ordering::SeqCst);
        self.shared.width.store(0, Ordering::Relaxed);
        self.shared.height.store(0, Ordering::Relaxed);
        self.shared.fps_x100.store(0, Ordering::Relaxed);
        self.shared.frames_presented.store(0, Ordering::Relaxed);
        self.shared.avsync_ms.store(0, Ordering::Relaxed);
        self.shared.cache_ms.store(0, Ordering::Relaxed);
        self.shared.media_pts_ms.store(0, Ordering::Relaxed);
        self.shared.clear_audio_clock();
        self.shared.set_decoder_status(None);

        let sess_stop = Arc::new(AtomicBool::new(false));
        let vid_q = BoundedQueue::<VideoEsPkt>::new(32);
        let aud_q = BoundedQueue::<AudioEsPkt>::new(40);
        ACTIVE_NATIVE_SESSIONS.fetch_add(1, Ordering::AcqRel);

        let mut threads = Vec::with_capacity(3);

        // 1. Demux thread (StreamPipe -> TsDemuxer -> Video & Audio bounded queues)
        {
            let pipe_c = pipe.clone();
            let vq = vid_q.clone();
            let aq = aud_q.clone();
            let stop_c = sess_stop.clone();
            let sh = self.shared.clone();
            if let Ok(h) = std::thread::Builder::new()
                .name("molto-ts-demux".to_string())
                .spawn(move || run_demux_thread(pipe_c, vq, aq, stop_c, sh))
            {
                threads.push(h);
            }
        }

        // 2. Hardware Video Decode + D3D11 VideoProcessor Present thread
        {
            let hwnd = self.hwnd;
            let vq = vid_q.clone();
            let stop_c = sess_stop.clone();
            let sh = self.shared.clone();
            if let Ok(h) = std::thread::Builder::new()
                .name("molto-d3d11-vid".to_string())
                .spawn(move || run_video_thread(hwnd, vq, stop_c, sh))
            {
                threads.push(h);
            }
        }

        // 3. Hardware/Native AAC Decode + WASAPI Audio Clock thread
        {
            let aq = aud_q.clone();
            let stop_c = sess_stop.clone();
            let sh = self.shared.clone();
            if let Ok(h) = std::thread::Builder::new()
                .name("molto-wasapi-aud".to_string())
                .spawn(move || run_audio_thread(aq, stop_c, sh))
            {
                threads.push(h);
            }
        }

        self.session = Some(SessionHandles {
            stop: sess_stop,
            pipe,
            vid_q,
            aud_q,
            threads,
        });
    }

    pub fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(sess) = self.session.take() {
            sess.stop_and_join();
        }
    }

    pub fn set_volume(&self, vol: f64) {
        self.shared
            .volume_x100
            .store((vol.clamp(0.0, 150.0) * 100.0) as u32, Ordering::Relaxed);
    }

    pub fn set_mute(&self, muted: bool) {
        self.shared.muted.store(muted, Ordering::Relaxed);
    }

    pub fn set_paused(&self, paused: bool) {
        self.shared.paused.store(paused, Ordering::Relaxed);
        if paused {
            self.shared.avsync_ms.store(0, Ordering::Relaxed);
        }
    }

    pub fn set_speed(&self, speed: f64) {
        self.shared
            .speed_x1000
            .store((speed.clamp(0.5, 2.0) * 1000.0) as u32, Ordering::Relaxed);
    }

    pub fn set_brightness(&self, brightness: f64) {
        self.shared
            .brightness_x100
            .store((brightness.clamp(0.2, 2.0) * 100.0) as u32, Ordering::Relaxed);
    }

    pub fn set_hwdec(&self, enabled: bool) {
        self.shared.hwdec.store(enabled, Ordering::Release);
    }

    pub fn get_decoder_status(&self) -> Option<String> {
        self.shared.get_decoder_status()
    }

    pub fn get_video_info(&self) -> (i64, i64, f64) {
        (
            self.shared.width.load(Ordering::Relaxed) as i64,
            self.shared.height.load(Ordering::Relaxed) as i64,
            self.shared.fps_x100.load(Ordering::Relaxed) as f64 / 100.0,
        )
    }

    pub fn get_avsync(&self) -> f64 {
        self.shared.avsync_ms.load(Ordering::Relaxed) as f64 / 1000.0
    }

    pub fn get_playback_elapsed_ms(&self) -> u64 {
        if let Some(ac_us) = self.shared.read_audio_clock_us() {
            (ac_us.max(0) / 1000) as u64
        } else {
            self.shared.media_pts_ms.load(Ordering::Relaxed).max(0) as u64
        }
    }

    pub fn get_cache_duration(&self) -> f64 {
        let wasapi_ms = self.shared.cache_ms.load(Ordering::Relaxed);
        if let Some(ref sess) = self.session {
            let vid_span_ms = sess.vid_q.pts_span_ms(|p| p.pts_us);
            let aud_span_ms = sess.aud_q.pts_span_ms(|p| p.pts_us);
            let pipe_bytes = sess.pipe.buffered_bytes();
            let bitrate_bps = sess.pipe.estimated_bitrate_bps();
            compute_total_cache_ms(wasapi_ms, aud_span_ms, vid_span_ms, pipe_bytes, bitrate_bps)
                as f64
                / 1000.0
        } else {
            wasapi_ms as f64 / 1000.0
        }
    }

    pub fn is_buffering(&self) -> bool {
        self.shared.frames_presented.load(Ordering::Relaxed) == 0
    }

    #[cfg(test)]
    pub fn frames_presented(&self) -> u64 {
        self.shared.frames_presented.load(Ordering::Relaxed)
    }
}

impl Drop for NativePlayer {
    fn drop(&mut self) {
        self.stop();
    }
}

struct VideoEsPkt {
    codec: VideoCodec,
    pts_us: i64,
    dts_us: i64,
    data: Vec<u8>,
}

struct AudioEsPkt {
    pts_us: i64,
    sample_rate: u32,
    channels: u16,
    data: Vec<u8>,
}

fn should_stop(sess_stop: &AtomicBool, sh: &NativeShared) -> bool {
    sess_stop.load(Ordering::Relaxed) || sh.stop.load(Ordering::Relaxed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamContainer {
    MpegTs,
    Fmp4,
}

fn sniff_container_format(header: &[u8]) -> Option<StreamContainer> {
    if header.is_empty() {
        return None;
    }
    if header[0] == 0x47 {
        return Some(StreamContainer::MpegTs);
    }
    if header.len() >= 8 {
        if matches!(&header[4..8], b"ftyp" | b"styp" | b"moov" | b"sidx" | b"moof") {
            return Some(StreamContainer::Fmp4);
        }
        return Some(StreamContainer::MpegTs);
    }
    None
}

enum ActiveDemuxer {
    Ts(TsDemuxer),
    Fmp4(Fmp4Demuxer),
}

impl ActiveDemuxer {
    fn from_container(kind: StreamContainer) -> Self {
        match kind {
            StreamContainer::MpegTs => Self::Ts(TsDemuxer::new()),
            StreamContainer::Fmp4 => Self::Fmp4(Fmp4Demuxer::new()),
        }
    }

    fn push_bytes(&mut self, data: &[u8], out: &mut Vec<DemuxPacket>) {
        match self {
            Self::Ts(d) => d.push_bytes(data, out),
            Self::Fmp4(d) => d.push_bytes(data, out),
        }
    }
}

/// Dispatches demuxed packets to live queues. Drops packets for a single closed track without
/// blocking the remaining live track; returns `false` once both queues are closed or stop is set.
fn dispatch_demux_packets(
    pkts: &mut Vec<DemuxPacket>,
    vid_q: &BoundedQueue<VideoEsPkt>,
    aud_q: &BoundedQueue<AudioEsPkt>,
    sess_stop: &AtomicBool,
    sh: &NativeShared,
) -> bool {
    for pkt in pkts.drain(..) {
        if should_stop(sess_stop, sh) || (vid_q.is_closed() && aud_q.is_closed()) {
            return false;
        }
        match pkt {
            DemuxPacket::Video {
                codec,
                pts_us,
                dts_us,
                data,
            } => {
                if !vid_q.is_closed() {
                    if !vid_q.push(
                        VideoEsPkt {
                            codec,
                            pts_us,
                            dts_us,
                            data,
                        },
                        sess_stop,
                        sh,
                    ) && (should_stop(sess_stop, sh) || aud_q.is_closed())
                    {
                        return false;
                    }
                }
            }
            DemuxPacket::Audio {
                pts_us,
                sample_rate,
                channels,
                data,
            } => {
                if !aud_q.is_closed() {
                    if !aud_q.push(
                        AudioEsPkt {
                            pts_us,
                            sample_rate,
                            channels,
                            data,
                        },
                        sess_stop,
                        sh,
                    ) && (should_stop(sess_stop, sh) || vid_q.is_closed())
                    {
                        return false;
                    }
                }
            }
        }
    }
    true
}

fn run_demux_thread(
    pipe: Arc<StreamPipe>,
    vid_q: Arc<BoundedQueue<VideoEsPkt>>,
    aud_q: Arc<BoundedQueue<AudioEsPkt>>,
    sess_stop: Arc<AtomicBool>,
    sh: Arc<NativeShared>,
) {
    let _vid_close_guard = QueueCloseGuard(vid_q.clone());
    let _aud_close_guard = QueueCloseGuard(aud_q.clone());

    let mut demux: Option<ActiveDemuxer> = None;
    let mut sniff_buf: Vec<u8> = Vec::with_capacity(64);
    let mut buf = vec![0u8; 32 * 1024];
    let mut pkts = Vec::with_capacity(32);

    while !should_stop(&sess_stop, &sh)
        && !pipe.is_closed()
        && !(vid_q.is_closed() && aud_q.is_closed())
    {
        let n = pipe.read_blocking(&mut buf);
        if n == 0 {
            break;
        }
        if should_stop(&sess_stop, &sh) || (vid_q.is_closed() && aud_q.is_closed()) {
            break;
        }

        pkts.clear();
        if let Some(ref mut d) = demux {
            d.push_bytes(&buf[..n], &mut pkts);
        } else {
            sniff_buf.extend_from_slice(&buf[..n]);
            if let Some(kind) = sniff_container_format(&sniff_buf) {
                let mut d = ActiveDemuxer::from_container(kind);
                d.push_bytes(&sniff_buf, &mut pkts);
                sniff_buf.clear();
                sniff_buf.shrink_to_fit();
                demux = Some(d);
            } else {
                continue;
            }
        }

        if !dispatch_demux_packets(&mut pkts, &vid_q, &aud_q, &sess_stop, &sh) {
            break;
        }
    }
}

// ================================================================================================
// VIDEO DECODE (D3D11VA H.264 MFT) + HARDWARE BLIT (ID3D11VideoProcessorBlt -> IDXGISwapChain1)
// ================================================================================================

fn unpack_u64_pair(v: u64) -> (u32, u32) {
    ((v >> 32) as u32, (v & 0xFFFF_FFFF) as u32)
}

unsafe fn configure_h264_output(
    mft: &IMFTransform,
    sh: &NativeShared,
) -> Result<(u32, u32, u32, u32, bool), String> {
    let mut chosen: Option<IMFMediaType> = None;
    for i in 0..32u32 {
        let Ok(mt) = mft.GetOutputAvailableType(0, i) else {
            break;
        };
        if let Ok(sub) = mt.GetGUID(&MF_MT_SUBTYPE) {
            if sub == MFVideoFormat_NV12 {
                chosen = Some(mt);
                break;
            }
        }
    }
    let out_mt = chosen.ok_or("H264 MFT: no NV12 output type")?;
    mft.SetOutputType(0, &out_mt, 0)
        .map_err(|e| format!("H264 SetOutputType: {e}"))?;

    let (surf_w, surf_h) = out_mt
        .GetUINT64(&MF_MT_FRAME_SIZE)
        .map(unpack_u64_pair)
        .unwrap_or((1920, 1080));

    // Read clean display aperture (e.g. 1920x1080 instead of 1920x1088 macroblock padding)
    let mut disp_w = surf_w;
    let mut disp_h = surf_h;
    let mut area_bytes = [0u8; std::mem::size_of::<MFVideoArea>()];
    if out_mt
        .GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut area_bytes, None)
        .is_ok()
    {
        let area: MFVideoArea = std::ptr::read_unaligned(area_bytes.as_ptr() as *const MFVideoArea);
        if area.Area.cx > 0 && area.Area.cy > 0 {
            disp_w = area.Area.cx as u32;
            disp_h = area.Area.cy as u32;
        }
    }

    if let Ok(fr) = out_mt.GetUINT64(&MF_MT_FRAME_RATE) {
        let (num, den) = unpack_u64_pair(fr);
        if den > 0 && num > 0 {
            let fps_x100 = ((num as u64 * 100) / den as u64).min(24000) as u32;
            sh.fps_x100.store(fps_x100, Ordering::Relaxed);
        }
    }

    if disp_w > 0 && disp_h > 0 {
        sh.width.store(disp_w, Ordering::Relaxed);
        sh.height.store(disp_h, Ordering::Relaxed);
    }

    let info = mft
        .GetOutputStreamInfo(0)
        .map_err(|e| format!("GetOutputStreamInfo: {e}"))?;
    let provides_samples = (info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)) != 0;
    Ok((surf_w, surf_h, disp_w, disp_h, provides_samples))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BlitOutcome {
    Presented,
    SkippedOccluded,
}

struct VideoBlitter {
    hwnd: HWND,
    swapchain: IDXGISwapChain1,
    dst_w: u32,
    dst_h: u32,
    vp_enum: Option<ID3D11VideoProcessorEnumerator>,
    vp: Option<ID3D11VideoProcessor>,
    cached_ov: Option<ID3D11VideoProcessorOutputView>,
    cached_ivs: HashMap<(usize, u32), ID3D11VideoProcessorInputView>,
    vp_src_w: u32,
    vp_src_h: u32,
    vp_dst_w: u32,
    vp_dst_h: u32,
    last_brightness: u32,
    last_rects_key: (u32, u32, u32, u32),
    pending_resize: Option<(u32, u32, Instant)>,
    occluded_since: Option<Instant>,
    needs_surface_refresh: bool,
}

impl VideoBlitter {
    unsafe fn new(gpu: &SharedGpu, hwnd: HWND) -> Result<Self, GpuError> {
        if hwnd.0.is_null() || !IsWindow(hwnd).as_bool() {
            return Err(GpuError::Other("Invalid HWND".to_string()));
        }
        let mut r = RECT::default();
        if GetClientRect(hwnd, &mut r).is_err() {
            return Err(GpuError::Other("GetClientRect failed on HWND".to_string()));
        }
        let w = (r.right - r.left).max(16) as u32;
        let h = (r.bottom - r.top).max(16) as u32;

        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: w,
            Height: h,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: 0,
        };

        let swapchain = gpu
            .dxgi_factory
            .CreateSwapChainForHwnd(&gpu.device, hwnd, &desc, None, None)
            .map_err(|e| map_gpu_err(gpu, "CreateSwapChainForHwnd", e))?;

        // Immediately paint dark Moltorino backdrop (#080707) so Qt HWND never flashes gray/white before frame 0!
        if let Ok(backbuf) = swapchain.GetBuffer::<ID3D11Texture2D>(0) {
            let mut rtv: Option<ID3D11RenderTargetView> = None;
            if gpu.device.CreateRenderTargetView(&backbuf, None, Some(&mut rtv)).is_ok() {
                if let Some(rtv) = rtv {
                    let _g = gpu.blt_lock.lock().unwrap_or_else(|e| e.into_inner());
                    let dark = [8.0f32 / 255.0, 7.0f32 / 255.0, 7.0f32 / 255.0, 1.0f32];
                    gpu.context.ClearRenderTargetView(&rtv, &dark);
                    let _ = swapchain.Present(0, DXGI_PRESENT(0));
                }
            }
        }

        Ok(Self {
            hwnd,
            swapchain,
            dst_w: w,
            dst_h: h,
            vp_enum: None,
            vp: None,
            cached_ov: None,
            cached_ivs: HashMap::with_capacity(24),
            vp_src_w: 0,
            vp_src_h: 0,
            vp_dst_w: 0,
            vp_dst_h: 0,
            last_brightness: 100,
            last_rects_key: (0, 0, 0, 0),
            pending_resize: None,
            occluded_since: None,
            needs_surface_refresh: false,
        })
    }

    fn clear_input_views(&mut self) {
        self.cached_ivs.clear();
    }

    /// Marks the Flip-Model swapchain surface stale (after minimize/hide/occlusion)
    /// so the very next visible frame re-binds backbuffer + rects cleanly onto DWM.
    fn mark_surface_stale(&mut self) {
        self.needs_surface_refresh = true;
    }

    unsafe fn ensure_size_and_vp(
        &mut self,
        gpu: &SharedGpu,
        src_w: u32,
        src_h: u32,
    ) -> Result<(), GpuError> {
        if !IsWindow(self.hwnd).as_bool() {
            return Err(GpuError::Other("HWND destroyed".to_string()));
        }
        let mut r = RECT::default();
        if GetClientRect(self.hwnd, &mut r).is_err() {
            return Err(GpuError::Other("GetClientRect failed".to_string()));
        }
        let cw = (r.right - r.left).max(0) as u32;
        let ch = (r.bottom - r.top).max(0) as u32;
        if self.needs_surface_refresh && cw >= 16 && ch >= 16 {
            self.needs_surface_refresh = false;
            self.pending_resize = None;
            self.cached_ov = None;
            gpu.context.Flush();
            self.swapchain
                .ResizeBuffers(0, cw, ch, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))
                .map_err(|e| map_gpu_err(gpu, "ResizeBuffers(refresh)", e))?;
            self.dst_w = cw;
            self.dst_h = ch;
            self.last_rects_key = (0, 0, 0, 0);
            self.last_brightness = u32::MAX;
        } else if cw >= 16 && ch >= 16 && (cw != self.dst_w || ch != self.dst_h) {
            let now = Instant::now();
            let ready = match self.pending_resize {
                Some((pw, ph, since)) if pw == cw && ph == ch => {
                    now.duration_since(since) >= Duration::from_millis(45)
                }
                _ => {
                    self.pending_resize = Some((cw, ch, now));
                    false
                }
            };
            if ready {
                self.pending_resize = None;
                self.cached_ov = None;
                gpu.context.Flush();
                self.swapchain
                    .ResizeBuffers(0, cw, ch, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))
                    .map_err(|e| map_gpu_err(gpu, "ResizeBuffers", e))?;
                self.dst_w = cw;
                self.dst_h = ch;
            }
        } else {
            self.pending_resize = None;
        }

        if self.vp.is_none()
            || self.vp_src_w != src_w
            || self.vp_src_h != src_h
            || self.dst_w > self.vp_dst_w
            || self.dst_h > self.vp_dst_h
        {
            self.cached_ov = None;
            self.cached_ivs.clear();
            let need_w = self.dst_w.max(src_w);
            let need_h = self.dst_h.max(src_h);
            let (cap_w, cap_h) = if need_w <= 1280 && need_h <= 720 {
                (1280, 720)
            } else if need_w <= 1920 && need_h <= 1080 {
                (1920, 1080)
            } else {
                ((need_w + 255) & !255, (need_h + 255) & !255)
            };
            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputWidth: src_w.max(16),
                InputHeight: src_h.max(16),
                OutputWidth: cap_w,
                OutputHeight: cap_h,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                ..Default::default()
            };
            let vp_enum = gpu
                .video_device
                .CreateVideoProcessorEnumerator(&desc)
                .map_err(|e| map_gpu_err(gpu, "CreateVideoProcessorEnumerator", e))?;
            let vp = gpu
                .video_device
                .CreateVideoProcessor(&vp_enum, 0)
                .map_err(|e| map_gpu_err(gpu, "CreateVideoProcessor", e))?;

            let bg = D3D11_VIDEO_COLOR {
                Anonymous: D3D11_VIDEO_COLOR_0 {
                    RGBA: D3D11_VIDEO_COLOR_RGBA {
                        R: 8.0 / 255.0,
                        G: 7.0 / 255.0,
                        B: 7.0 / 255.0,
                        A: 1.0,
                    },
                },
            };
            gpu.video_context
                .VideoProcessorSetOutputBackgroundColor(&vp, false, &bg);

            self.vp_enum = Some(vp_enum);
            self.vp = Some(vp);
            self.vp_src_w = src_w;
            self.vp_src_h = src_h;
            self.vp_dst_w = cap_w;
            self.vp_dst_h = cap_h;
            self.last_brightness = u32::MAX;
            self.last_rects_key = (0, 0, 0, 0);
        }

        if self.cached_ov.is_none() {
            if let Some(ref vp_enum) = self.vp_enum {
                let backbuf: ID3D11Texture2D = self
                    .swapchain
                    .GetBuffer(0)
                    .map_err(|e| map_gpu_err(gpu, "SwapChain GetBuffer", e))?;
                let ov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                    },
                };
                let mut ov = None;
                gpu.video_device
                    .CreateVideoProcessorOutputView(&backbuf, vp_enum, &ov_desc, Some(&mut ov))
                    .map_err(|e| map_gpu_err(gpu, "CreateVideoProcessorOutputView", e))?;
                self.cached_ov = ov;
            }
        }
        Ok(())
    }

    unsafe fn blit_and_present(
        &mut self,
        gpu: &SharedGpu,
        tex: &ID3D11Texture2D,
        subresource: u32,
        disp_w: u32,
        disp_h: u32,
        brightness_x100: u32,
        sh: &NativeShared,
        expected_gen: u64,
    ) -> Result<BlitOutcome, GpuError> {
        if sh.hwnd_gen.load(Ordering::Acquire) != expected_gen || !IsWindow(self.hwnd).as_bool() {
            return Err(GpuError::Other("HWND changed or destroyed".to_string()));
        }

        // While occluded behind a fullscreen app / locked screen, skip GPU blits completely
        // and probe DXGI_PRESENT_TEST every 250ms; auto-refresh surface the instant we're visible.
        #[cfg(not(test))]
        if let Some(last_probe) = self.occluded_since {
            if last_probe.elapsed() < Duration::from_millis(250) {
                return Ok(BlitOutcome::SkippedOccluded);
            }
            let test = self.swapchain.Present(0, DXGI_PRESENT_TEST);
            if test == DXGI_STATUS_OCCLUDED {
                self.occluded_since = Some(Instant::now());
                return Ok(BlitOutcome::SkippedOccluded);
            }
            if test.is_err() {
                self.cached_ov = None;
                self.cached_ivs.clear();
                return Err(map_gpu_hr(gpu, "SwapChain Present(TEST)", test));
            }
            self.occluded_since = None;
            self.needs_surface_refresh = true;
        }

        // Serialize shared ID3D11VideoContext state + Blt across concurrent multi-stream tiles
        let _gpu_guard = gpu.blt_lock.lock().unwrap_or_else(|e| e.into_inner());

        let mut tex_desc = Default::default();
        tex.GetDesc(&mut tex_desc);
        let src_w = tex_desc.Width.max(disp_w);
        let src_h = tex_desc.Height.max(disp_h);

        self.ensure_size_and_vp(gpu, src_w, src_h)?;
        let (Some(ref vp_enum), Some(ref vp), Some(ref ov)) =
            (&self.vp_enum, &self.vp, &self.cached_ov)
        else {
            return Ok(BlitOutcome::SkippedOccluded);
        };

        let rects_key = (disp_w, disp_h, self.dst_w, self.dst_h);
        if rects_key != self.last_rects_key {
            self.last_rects_key = rects_key;
            let dw = self.dst_w as f64;
            let dh = self.dst_h as f64;
            let sw = disp_w.max(1) as f64;
            let sh_f = disp_h.max(1) as f64;
            let scale = (dw / sw).min(dh / sh_f);
            let out_w = (sw * scale).round() as i32;
            let out_h = (sh_f * scale).round() as i32;
            let ox = ((self.dst_w as i32 - out_w) / 2).max(0);
            let oy = ((self.dst_h as i32 - out_h) / 2).max(0);

            let src_rect = RECT {
                left: 0,
                top: 0,
                right: disp_w as i32,
                bottom: disp_h as i32,
            };
            let dst_rect = RECT {
                left: ox,
                top: oy,
                right: ox + out_w,
                bottom: oy + out_h,
            };
            let target_rect = RECT {
                left: 0,
                top: 0,
                right: self.dst_w as i32,
                bottom: self.dst_h as i32,
            };

            gpu.video_context
                .VideoProcessorSetStreamSourceRect(vp, 0, true, Some(&src_rect));
            gpu.video_context
                .VideoProcessorSetStreamDestRect(vp, 0, true, Some(&dst_rect));
            gpu.video_context
                .VideoProcessorSetOutputTargetRect(vp, true, Some(&target_rect));
        }

        if brightness_x100 != self.last_brightness {
            self.last_brightness = brightness_x100;
            if let Ok(range) = vp_enum
                .GetVideoProcessorFilterRange(D3D11_VIDEO_PROCESSOR_FILTER_BRIGHTNESS)
            {
                let norm = ((brightness_x100 as f64 / 100.0) - 1.0).clamp(-1.0, 1.0);
                let val = if norm >= 0.0 {
                    range.Default + ((range.Maximum - range.Default) as f64 * norm) as i32
                } else {
                    range.Default + ((range.Default - range.Minimum) as f64 * norm) as i32
                };
                let enable = brightness_x100 != 100;
                gpu.video_context.VideoProcessorSetStreamFilter(
                    vp,
                    0,
                    D3D11_VIDEO_PROCESSOR_FILTER_BRIGHTNESS,
                    enable,
                    val,
                );
            }
        }

        // Cache ID3D11VideoProcessorInputView per (texture raw ptr, subresource index) so we avoid
        // allocating a driver COM view object 60+ times/sec under the global gpu.blt_lock.
        let iv_key = (tex.as_raw() as usize, subresource);
        let iv = if let Some(cached) = self.cached_ivs.get(&iv_key) {
            cached.clone()
        } else {
            if self.cached_ivs.len() >= 64 {
                self.cached_ivs.clear();
            }
            let iv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: subresource,
                    },
                },
            };
            let mut created = None;
            gpu.video_device
                .CreateVideoProcessorInputView(tex, vp_enum, &iv_desc, Some(&mut created))
                .map_err(|e| map_gpu_err(gpu, "CreateVideoProcessorInputView", e))?;
            let view = created
                .ok_or_else(|| GpuError::Other("VideoProcessorInputView null".to_string()))?;
            self.cached_ivs.insert(iv_key, view.clone());
            view
        };

        let streams = [D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(Some(iv)),
            ..Default::default()
        }];
        let blt_res = gpu.video_context.VideoProcessorBlt(vp, ov, 0, &streams);
        let [s0] = streams;
        let _ = ManuallyDrop::into_inner(s0.pInputSurface);
        drop(_gpu_guard);
        if let Err(e) = blt_res {
            self.cached_ov = None;
            self.cached_ivs.clear();
            return Err(map_gpu_err(gpu, "VideoProcessorBlt", e));
        }

        if sh.hwnd_gen.load(Ordering::Acquire) != expected_gen || !IsWindow(self.hwnd).as_bool() {
            return Err(GpuError::Other("HWND changed before Present".to_string()));
        }

        let pres = self.swapchain.Present(0, DXGI_PRESENT(0));
        #[cfg(not(test))]
        if pres == DXGI_STATUS_OCCLUDED {
            self.occluded_since = Some(Instant::now());
            return Ok(BlitOutcome::SkippedOccluded);
        }
        if pres.is_err() {
            self.cached_ov = None;
            self.cached_ivs.clear();
            return Err(map_gpu_hr(gpu, "SwapChain Present", pres));
        }
        Ok(BlitOutcome::Presented)
    }
}

/// Per-thread high-resolution waitable timer (Windows 10 1803+) for sub-millisecond
/// frame pacing without raising global system timer resolution or wasting power.
struct HighResTimer {
    handle: Option<HANDLE>,
}

impl HighResTimer {
    fn new() -> Self {
        const TIMER_ALL_ACCESS: u32 = 0x001F_0003;
        let handle = unsafe {
            CreateWaitableTimerExW(
                None,
                None,
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS,
            )
            .ok()
        };
        Self { handle }
    }

    fn sleep_duration(&self, dur: Duration) {
        if let Some(h) = self.handle {
            let ticks_100ns = -((dur.as_nanos() / 100).max(1) as i64);
            unsafe {
                if SetWaitableTimer(h, &ticks_100ns, 0, None, None, false).is_ok() {
                    let _ = WaitForSingleObject(h, 50);
                    return;
                }
            }
        }
        std::thread::sleep(dur);
    }
}

impl Drop for HighResTimer {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take() {
            unsafe {
                let _ = CloseHandle(h);
            }
        }
    }
}

unsafe fn is_hwnd_renderable(hwnd: HWND) -> bool {
    if hwnd.0.is_null() || !IsWindow(hwnd).as_bool() {
        return false;
    }
    let mut r = RECT::default();
    if GetClientRect(hwnd, &mut r).is_err() {
        return false;
    }
    #[cfg(not(test))]
    {
        if !IsWindowVisible(hwnd).as_bool() {
            return false;
        }
        let root = GetAncestor(hwnd, GA_ROOT);
        if !root.0.is_null() && IsIconic(root).as_bool() {
            return false;
        }
        if (r.right - r.left) < 16 || (r.bottom - r.top) < 16 {
            return false;
        }
    }
    true
}

/// Reusable CPU-to-GPU NV12 uploader for when hardware D3D11VA H.264 decode is unavailable
/// (or fails) on an older GPU, while D3D11 VideoProcessor scaling/display still works.
struct Nv12GpuUploader {
    staging: ID3D11Texture2D,
    gpu_tex: ID3D11Texture2D,
    w: u32,
    h: u32,
}

impl Nv12GpuUploader {
    unsafe fn upload<'a>(
        slot: &'a mut Option<Self>,
        gpu: &SharedGpu,
        surf_w: u32,
        surf_h: u32,
        src_ptr: *const u8,
        src_stride: usize,
        src_len: usize,
    ) -> Result<&'a ID3D11Texture2D, GpuError> {
        let w = (surf_w.max(2)) & !1;
        let h = (surf_h.max(2)) & !1;
        let need_bytes = src_stride.saturating_mul(h as usize + (h as usize) / 2);
        if src_ptr.is_null() || src_stride < w as usize || src_len < need_bytes {
            return Err(GpuError::Other("NV12 CPU buffer too small".into()));
        }

        let need_recreate = slot
            .as_ref()
            .map(|u| u.w != w || u.h != h)
            .unwrap_or(true);
        if need_recreate {
            *slot = None;
            let base = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: 0,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut gpu_tex = None;
            gpu.device
                .CreateTexture2D(&base, None, Some(&mut gpu_tex))
                .map_err(|e| map_gpu_err(gpu, "CreateTexture2D(NV12 default)", e))?;
            let gpu_tex = gpu_tex
                .ok_or_else(|| GpuError::Other("NV12 default tex null".into()))?;

            let stg_desc = D3D11_TEXTURE2D_DESC {
                Usage: D3D11_USAGE_STAGING,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..base
            };
            let mut staging = None;
            gpu.device
                .CreateTexture2D(&stg_desc, None, Some(&mut staging))
                .map_err(|e| map_gpu_err(gpu, "CreateTexture2D(NV12 staging)", e))?;
            let staging = staging
                .ok_or_else(|| GpuError::Other("NV12 staging tex null".into()))?;

            *slot = Some(Self {
                staging,
                gpu_tex,
                w,
                h,
            });
        }

        let Some(up) = slot.as_ref() else {
            return Err(GpuError::Other("NV12 uploader uninitialized".into()));
        };
        let _g = gpu.blt_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        gpu.context
            .Map(&up.staging, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))
            .map_err(|e| map_gpu_err(gpu, "Map(NV12 staging)", e))?;

        let dst_stride = mapped.RowPitch as usize;
        let dst_ptr = mapped.pData as *mut u8;
        let total_rows = (h as usize) + (h as usize) / 2;
        if dst_stride == src_stride {
            std::ptr::copy_nonoverlapping(src_ptr, dst_ptr, dst_stride * total_rows);
        } else {
            let row_w = w as usize;
            for r in 0..total_rows {
                std::ptr::copy_nonoverlapping(
                    src_ptr.add(r * src_stride),
                    dst_ptr.add(r * dst_stride),
                    row_w,
                );
            }
        }
        gpu.context.Unmap(&up.staging, 0);
        gpu.context.CopyResource(&up.gpu_tex, &up.staging);
        Ok(&up.gpu_tex)
    }
}

/// Pure Win32 GDI fallback blitter (BT.709 NV12 -> BGRA32 + StretchDIBits) for ultra-old PCs,
/// missing GPU drivers, or software/RDP adapters where D3D11 VideoProcessor is unavailable.
struct GdiBlitter {
    bgra: Vec<u8>,
    last_w: u32,
    last_h: u32,
}

impl GdiBlitter {
    fn new() -> Self {
        Self {
            bgra: Vec::new(),
            last_w: 0,
            last_h: 0,
        }
    }

    unsafe fn present_nv12(
        &mut self,
        hwnd: HWND,
        src_ptr: *const u8,
        src_stride: usize,
        src_len: usize,
        surf_h: u32,
        disp_w: u32,
        disp_h: u32,
        brightness_x100: u32,
    ) -> bool {
        let w = disp_w as usize;
        let h = disp_h as usize;
        let sh = surf_h.max(disp_h) as usize;
        if w < 2 || h < 2 || src_ptr.is_null() || src_stride < w {
            return false;
        }
        let need_bytes = src_stride.saturating_mul(sh + (h + 1) / 2);
        if src_len < need_bytes {
            return false;
        }

        if hwnd.0.is_null() || !IsWindow(hwnd).as_bool() {
            return false;
        }
        let mut rc = RECT::default();
        if GetClientRect(hwnd, &mut rc).is_err() {
            return false;
        }
        let cw = rc.right - rc.left;
        let ch = rc.bottom - rc.top;
        if cw < 16 || ch < 16 {
            return false;
        }

        let needed_bgra = w * h * 4;
        if self.bgra.len() != needed_bgra {
            self.bgra.resize(needed_bgra, 0);
        }

        let br_scale = ((brightness_x100.clamp(20, 200) as i32) * 256) / 100;
        let uv_base = src_ptr.add(src_stride * sh);
        let dst = self.bgra.as_mut_ptr();

        // Fast integer BT.709 NV12 -> BGRA32 (top-down DIB via negative biHeight)
        for y in 0..h {
            let y_row = src_ptr.add(y * src_stride);
            let uv_row = uv_base.add((y >> 1) * src_stride);
            let out_row = dst.add(y * w * 4);
            let mut x = 0usize;
            while x + 1 < w {
                let u = *uv_row.add(x) as i32 - 128;
                let v = *uv_row.add(x + 1) as i32 - 128;
                let rv = 459 * v;
                let guv = -55 * u - 136 * v;
                let bu = 541 * u;

                for k in 0..2usize {
                    let yy = (*y_row.add(x + k) as i32 - 16).max(0) * 298;
                    let mut r = (yy + rv + 128) >> 8;
                    let mut g = (yy + guv + 128) >> 8;
                    let mut b = (yy + bu + 128) >> 8;
                    if br_scale != 256 {
                        r = (r * br_scale) >> 8;
                        g = (g * br_scale) >> 8;
                        b = (b * br_scale) >> 8;
                    }
                    let p = out_row.add((x + k) * 4);
                    *p = b.clamp(0, 255) as u8;
                    *p.add(1) = g.clamp(0, 255) as u8;
                    *p.add(2) = r.clamp(0, 255) as u8;
                    *p.add(3) = 255;
                }
                x += 2;
            }
            // Handle trailing odd rightmost column (`w = 2n + 1`) cleanly.
            if x < w {
                let uv_x = if x + 1 < src_stride { x } else { x - 2 };
                let u = *uv_row.add(uv_x) as i32 - 128;
                let v = *uv_row.add(uv_x + 1) as i32 - 128;
                let yy = (*y_row.add(x) as i32 - 16).max(0) * 298;
                let mut r = (yy + 459 * v + 128) >> 8;
                let mut g = (yy - 55 * u - 136 * v + 128) >> 8;
                let mut b = (yy + 541 * u + 128) >> 8;
                if br_scale != 256 {
                    r = (r * br_scale) >> 8;
                    g = (g * br_scale) >> 8;
                    b = (b * br_scale) >> 8;
                }
                let p = out_row.add(x * 4);
                *p = b.clamp(0, 255) as u8;
                *p.add(1) = g.clamp(0, 255) as u8;
                *p.add(2) = r.clamp(0, 255) as u8;
                *p.add(3) = 255;
            }
        }

        // Preserve aspect ratio inside client rect
        let src_ar = disp_w as f64 / disp_h as f64;
        let dst_ar = cw as f64 / ch as f64;
        let (out_w, out_h) = if dst_ar > src_ar {
            (((ch as f64 * src_ar).round() as i32).max(1), ch)
        } else {
            (cw, ((cw as f64 / src_ar).round() as i32).max(1))
        };
        let ox = (cw - out_w) / 2;
        let oy = (ch - out_h) / 2;

        let hdc = GetDC(hwnd);
        if hdc.is_invalid() {
            return false;
        }

        // Paint dark letterbox bars (#080707) when resizing or when bars exist
        if (cw as u32 != self.last_w || ch as u32 != self.last_h) && (ox > 0 || oy > 0) {
            let brush = CreateSolidBrush(windows::Win32::Foundation::COLORREF(0x0007_0708));
            if ox > 0 {
                let left_bar = RECT { left: 0, top: 0, right: ox, bottom: ch };
                let right_bar = RECT { left: ox + out_w, top: 0, right: cw, bottom: ch };
                let _ = FillRect(hdc, &left_bar, brush);
                let _ = FillRect(hdc, &right_bar, brush);
            }
            if oy > 0 {
                let top_bar = RECT { left: 0, top: 0, right: cw, bottom: oy };
                let bot_bar = RECT { left: 0, top: oy + out_h, right: cw, bottom: ch };
                let _ = FillRect(hdc, &top_bar, brush);
                let _ = FillRect(hdc, &bot_bar, brush);
            }
            let _ = DeleteObject(brush);
        }
        self.last_w = cw as u32;
        self.last_h = ch as u32;

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: disp_w as i32,
                biHeight: -(disp_h as i32), // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let _ = SetStretchBltMode(hdc, COLORONCOLOR);
        let drawn = StretchDIBits(
            hdc,
            ox,
            oy,
            out_w,
            out_h,
            0,
            0,
            disp_w as i32,
            disp_h as i32,
            Some(self.bgra.as_ptr() as *const _),
            &bmi,
            DIB_RGB_COLORS,
            SRCCOPY,
        );
        let _ = ReleaseDC(hwnd, hdc);
        drawn > 0
    }
}

unsafe fn create_configured_video_mft(
    codec: VideoCodec,
    gpu: Option<&SharedGpu>,
    allow_hw: bool,
    sh: &NativeShared,
) -> Result<(IMFTransform, bool, u32, u32, u32, u32, bool), String> {
    match codec {
        VideoCodec::H264 => create_configured_h264_mft(gpu, allow_hw, sh),
        VideoCodec::Hevc => create_configured_hevc_mft(gpu, allow_hw, sh),
    }
}

unsafe fn create_configured_hevc_mft(
    gpu: Option<&SharedGpu>,
    allow_hw: bool,
    sh: &NativeShared,
) -> Result<(IMFTransform, bool, u32, u32, u32, u32, bool), String> {
    let in_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_HEVC,
    };
    let out_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let mut raw_activates: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count: u32 = 0;
    MFTEnumEx(
        MFT_CATEGORY_VIDEO_DECODER,
        MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
        Some(&in_info),
        Some(&out_info),
        &mut raw_activates,
        &mut count,
    )
    .map_err(|e| format!("MFTEnumEx(HEVC): {e}"))?;

    if raw_activates.is_null() || count == 0 {
        if !raw_activates.is_null() {
            CoTaskMemFree(Some(raw_activates as *const _));
        }
        return Err("No Windows HEVC decoder MFT installed".to_string());
    }

    let mut activates: Vec<IMFActivate> = Vec::with_capacity(count as usize);
    for i in 0..count as usize {
        if let Some(act) = std::ptr::read(raw_activates.add(i)) {
            activates.push(act);
        }
    }
    CoTaskMemFree(Some(raw_activates as *const _));

    let try_activate = |try_hw: bool| -> Result<(IMFTransform, u32, u32, u32, u32, bool), String> {
        let mut last_err = "HEVC MFT activation failed".to_string();
        for act in &activates {
            let Ok(mft) = act.ActivateObject::<IMFTransform>() else {
                continue;
            };
            if try_hw {
                let Some(g) = gpu else {
                    continue;
                };
                if mft
                    .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, g.dxgi_manager.as_raw() as usize)
                    .is_err()
                {
                    continue;
                }
            }
            let Ok(in_mt) = MFCreateMediaType() else {
                continue;
            };
            let _ = in_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video);
            let _ = in_mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_HEVC);
            let _ = in_mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32);
            if let Err(e) = mft.SetInputType(0, &in_mt, 0) {
                last_err = format!("HEVC SetInputType: {e}");
                continue;
            }
            match configure_h264_output(&mft, sh) {
                Ok((sw, sh_h, dw, dh, ps)) => {
                    let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
                    let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
                    return Ok((mft, sw, sh_h, dw, dh, ps));
                }
                Err(e) => {
                    last_err = e;
                }
            }
        }
        Err(last_err)
    };

    if allow_hw && gpu.is_some() {
        if let Ok((mft, sw, sh_h, dw, dh, ps)) = try_activate(true) {
            return Ok((mft, true, sw, sh_h, dw, dh, ps));
        }
    }
    let (mft, sw, sh_h, dw, dh, ps) = try_activate(false)?;
    Ok((mft, false, sw, sh_h, dw, dh, ps))
}

unsafe fn create_configured_h264_mft(
    gpu: Option<&SharedGpu>,
    allow_hw: bool,
    sh: &NativeShared,
) -> Result<(IMFTransform, bool, u32, u32, u32, u32, bool), String> {
    let setup_once = |try_hw: bool| -> Result<(IMFTransform, u32, u32, u32, u32, bool), String> {
        let mft: IMFTransform =
            CoCreateInstance(&CLSID_CMS_H264_DECODER_MFT, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| format!("H264 MFT CoCreateInstance: {e}"))?;

        if try_hw {
            let g = gpu.ok_or("No D3D11 GPU")?;
            mft.ProcessMessage(
                MFT_MESSAGE_SET_D3D_MANAGER,
                g.dxgi_manager.as_raw() as usize,
            )
            .map_err(|e| format!("MFT_MESSAGE_SET_D3D_MANAGER: {e}"))?;
        }

        let in_mt = MFCreateMediaType().map_err(|e| format!("MFCreateMediaType: {e}"))?;
        let _ = in_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video);
        let _ = in_mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264);
        let _ = in_mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32);
        mft.SetInputType(0, &in_mt, 0)
            .map_err(|e| format!("H264 SetInputType: {e}"))?;

        let (sw, sh_h, dw, dh, ps) = configure_h264_output(&mft, sh)?;
        let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
        let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        Ok((mft, sw, sh_h, dw, dh, ps))
    };

    if allow_hw && gpu.is_some() {
        if let Ok((mft, sw, sh_h, dw, dh, ps)) = setup_once(true) {
            return Ok((mft, true, sw, sh_h, dw, dh, ps));
        }
    }

    // Automatic CPU H.264 decode fallback whenever D3D11VA is unavailable or refused by driver
    let (mft, sw, sh_h, dw, dh, ps) = setup_once(false)?;
    Ok((mft, false, sw, sh_h, dw, dh, ps))
}

unsafe fn destroy_blitter(blitter: &mut Option<VideoBlitter>, gpu: Option<&SharedGpu>) {
    if let Some(mut old) = blitter.take() {
        if let Some(g) = gpu {
            let _g = g.blt_lock.lock().unwrap_or_else(|e| e.into_inner());
            old.cached_ivs.clear();
            old.cached_ov = None;
            old.vp = None;
            old.vp_enum = None;
            drop(old);
            g.context.Flush();
        } else {
            old.cached_ivs.clear();
        }
    }
}

fn record_presented_frame(frame_ts_window: &mut VecDeque<Instant>, sh: &NativeShared) {
    sh.frames_presented.fetch_add(1, Ordering::Relaxed);
    let now = Instant::now();
    frame_ts_window.push_back(now);
    while frame_ts_window
        .front()
        .map(|t| now.duration_since(*t) > Duration::from_secs(1))
        .unwrap_or(false)
    {
        frame_ts_window.pop_front();
    }
    if let Some(oldest) = frame_ts_window.front() {
        let span_ms = now.duration_since(*oldest).as_millis();
        if span_ms >= 900 && frame_ts_window.len() >= 10 {
            let measured = ((frame_ts_window.len() as u64 * 100_000) / span_ms as u64)
                .min(24_000) as u32;
            sh.fps_x100.store(measured, Ordering::Relaxed);
        }
    }
}

fn run_video_thread(
    _hwnd_raw: isize,
    vid_q: Arc<BoundedQueue<VideoEsPkt>>,
    sess_stop: Arc<AtomicBool>,
    sh: Arc<NativeShared>,
) {
    // Always close vid_q on exit (including early MF/COM/MFT errors) so run_demux_thread never deadlocks.
    let _vid_close_guard = QueueCloseGuard(vid_q.clone());

    unsafe {
        let Ok(_com_guard) = ComMtaGuard::enter() else {
            return;
        };
        if ensure_mf_started().is_err() {
            return;
        }
        let mut gpu: Option<Arc<SharedGpu>> = shared_gpu().ok();
        let mut requested_hw = sh.hwdec.load(Ordering::Acquire);
        let mut active_codec = VideoCodec::H264;
        let mut mft_opt: Option<IMFTransform> = None;
        let mut using_hw = false;
        let mut surf_w = 0u32;
        let mut surf_h = 0u32;
        let mut disp_w = 0u32;
        let mut disp_h = 0u32;
        let mut provides_samples = false;

        let (initial_hwnd, _) = sh.load_hwnd_with_gen();
        let mut blitter: Option<VideoBlitter> = if let Some(ref g) = gpu {
            if is_hwnd_renderable(initial_hwnd) {
                match VideoBlitter::new(g, initial_hwnd) {
                    Ok(b) => Some(b),
                    Err(err) => {
                        if err.is_device_removed() {
                            if let Some(old_gpu) = gpu.take() {
                                invalidate_shared_gpu(&old_gpu, true);
                            }
                            gpu = shared_gpu().ok();
                            gpu.as_deref().and_then(|ng| VideoBlitter::new(ng, initial_hwnd).ok())
                        } else {
                            None
                        }
                    }
                }
            } else {
                None
            }
        } else {
            None
        };
        let mut nv12_uploader: Option<Nv12GpuUploader> = None;
        let mut gdi_blitter: Option<GdiBlitter> = None;
        let mut last_blitter_fail: Option<(Instant, u64)> = None;
        let mut was_hidden = false;
        let pace_timer = HighResTimer::new();

        let mut fallback_wall_start: Option<(Instant, i64)> = None;
        let mut frame_ts_window: VecDeque<Instant> = VecDeque::with_capacity(80);
        let mut got_sps = false;
        let mut hw_consec_errors: u32 = 0;

        while !should_stop(&sess_stop, &sh) {
            if sh.paused.load(Ordering::Relaxed) {
                fallback_wall_start = None;
                frame_ts_window.clear();
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }

            // Runtime hwdec toggle: recreate MFT cleanly when requested_hw changes (without spin-looping
            // if hardware decode is unavailable on this machine and falls back to CPU).
            let want_hw = sh.hwdec.load(Ordering::Acquire);
            if want_hw != requested_hw {
                requested_hw = want_hw;
                if let Some(old_mft) = mft_opt.as_ref() {
                    if want_hw != using_hw {
                        let _ = old_mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                        if using_hw {
                            let _ = old_mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
                        }
                        if let Some(b) = blitter.as_mut() {
                            b.clear_input_views();
                        }
                        if want_hw {
                            nv12_uploader = None;
                            if gpu.is_none() {
                                gpu = shared_gpu().ok();
                            }
                        }
                        mft_opt = None;
                        if let Ok((new_mft, new_hw, sw, sh_h, dw, dh, ps)) =
                            create_configured_video_mft(active_codec, gpu.as_deref(), want_hw, &sh)
                        {
                            mft_opt = Some(new_mft);
                            using_hw = new_hw;
                            surf_w = sw;
                            surf_h = sh_h;
                            disp_w = dw;
                            disp_h = dh;
                            provides_samples = ps;
                            got_sps = false;
                            hw_consec_errors = 0;
                        }
                    }
                }
            }

            // Promptly release swapchain if Qt detached (hwnd=0) or destroyed the child HWND.
            let (cur_hwnd, _) = sh.load_hwnd_with_gen();
            if cur_hwnd.0.is_null() || !IsWindow(cur_hwnd).as_bool() {
                destroy_blitter(&mut blitter, gpu.as_deref());
            }

            let pkt = match vid_q.pop_timeout(Duration::from_millis(30)) {
                Some(Some(p)) => p,
                Some(None) => continue,
                None => break,
            };

            // Lazily create (or recreate on codec switch) the video decoder MFT for H.264 / HEVC.
            if mft_opt.is_none() || pkt.codec != active_codec {
                if let Some(old_mft) = mft_opt.take() {
                    let _ = old_mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                    if using_hw {
                        let _ = old_mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
                    }
                    if let Some(b) = blitter.as_mut() {
                        b.clear_input_views();
                    }
                }
                active_codec = pkt.codec;
                let cur_want_hw = sh.hwdec.load(Ordering::Acquire);
                requested_hw = cur_want_hw;
                match create_configured_video_mft(active_codec, gpu.as_deref(), cur_want_hw, &sh) {
                    Ok((new_mft, new_hw, sw, sh_h, dw, dh, ps)) => {
                        mft_opt = Some(new_mft);
                        using_hw = new_hw;
                        surf_w = sw;
                        surf_h = sh_h;
                        disp_w = dw;
                        disp_h = dh;
                        provides_samples = ps;
                        got_sps = false;
                        hw_consec_errors = 0;
                        sh.set_decoder_status(None);
                    }
                    Err(_) => {
                        if active_codec == VideoCodec::Hevc {
                            sh.set_decoder_status(Some("HEVC codec missing"));
                        } else {
                            sh.set_decoder_status(Some("Video decoder failed"));
                        }
                        break;
                    }
                }
            }

            if !got_sps {
                if !contains_video_sps(active_codec, &pkt.data) {
                    continue;
                }
                got_sps = true;
            }

            let Some(ref mft) = mft_opt else {
                break;
            };

            // Fresh immutable IMFSample for H.264/HEVC ProcessInput (MFT holds input refs asynchronously!)
            let Ok(sample) = MFCreateSample() else {
                continue;
            };
            let Ok(buf) = MFCreateMemoryBuffer(pkt.data.len() as u32) else {
                continue;
            };
            let mut dst_ptr = std::ptr::null_mut();
            if buf.Lock(&mut dst_ptr, None, None).is_ok() {
                std::ptr::copy_nonoverlapping(pkt.data.as_ptr(), dst_ptr, pkt.data.len());
                let _ = buf.Unlock();
                let _ = buf.SetCurrentLength(pkt.data.len() as u32);
            }
            let _ = sample.AddBuffer(&buf);
            let _ = sample.SetSampleTime(pkt.pts_us * 10);
            let _ = pkt.dts_us;

            let mut gpu_device_lost = false;
            let in_res = mft.ProcessInput(0, &sample, 0);
            let mut fatal_hw_err = false;
            if let Err(ref e) = in_res {
                if is_device_removed_hr(e.code())
                    || gpu.as_deref().map(|g| is_gpu_device_removed(g)).unwrap_or(false)
                {
                    gpu_device_lost = true;
                } else if e.code() == MF_E_NOTACCEPTING {
                    let out_err = drain_video_outputs(
                        gpu.as_deref(),
                        mft,
                        &mut blitter,
                        &mut nv12_uploader,
                        &mut gdi_blitter,
                        &mut last_blitter_fail,
                        &mut gpu_device_lost,
                        &mut was_hidden,
                        &pace_timer,
                        &mut surf_w,
                        &mut surf_h,
                        &mut disp_w,
                        &mut disp_h,
                        &mut provides_samples,
                        &mut fallback_wall_start,
                        &mut frame_ts_window,
                        &sess_stop,
                        &sh,
                    );
                    if out_err {
                        fatal_hw_err = true;
                    } else if !gpu_device_lost {
                        if let Err(e2) = mft.ProcessInput(0, &sample, 0) {
                            if is_device_removed_hr(e2.code())
                                || gpu.as_deref().map(|g| is_gpu_device_removed(g)).unwrap_or(false)
                            {
                                gpu_device_lost = true;
                            } else if e2.code() != MF_E_NOTACCEPTING {
                                fatal_hw_err = true;
                            }
                        }
                    }
                } else {
                    fatal_hw_err = true;
                }
            }

            if !gpu_device_lost
                && drain_video_outputs(
                    gpu.as_deref(),
                    mft,
                    &mut blitter,
                    &mut nv12_uploader,
                    &mut gdi_blitter,
                    &mut last_blitter_fail,
                    &mut gpu_device_lost,
                    &mut was_hidden,
                    &pace_timer,
                    &mut surf_w,
                    &mut surf_h,
                    &mut disp_w,
                    &mut disp_h,
                    &mut provides_samples,
                    &mut fallback_wall_start,
                    &mut frame_ts_window,
                    &sess_stop,
                    &sh,
                )
            {
                fatal_hw_err = true;
            }

            // Full GPU TDR recovery: invalidate dead SharedGpu, drop GPU blitter/uploader/MFT,
            // recreate SharedGpu + MFT (or degrade cleanly to CPU + GDI if GPU stays down).
            if gpu_device_lost {
                if let Some(old_mft) = mft_opt.take() {
                    let _ = old_mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                    if using_hw {
                        let _ = old_mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
                    }
                }
                nv12_uploader = None;
                destroy_blitter(&mut blitter, gpu.as_deref());
                if let Some(old_gpu) = gpu.take() {
                    invalidate_shared_gpu(&old_gpu, true);
                }
                gpu = shared_gpu().ok().or_else(|| {
                    std::thread::sleep(Duration::from_millis(120));
                    shared_gpu().ok()
                });
                let cur_want_hw = sh.hwdec.load(Ordering::Acquire);
                requested_hw = cur_want_hw;
                match create_configured_video_mft(active_codec, gpu.as_deref(), cur_want_hw, &sh) {
                    Ok((new_mft, new_hw, sw, sh_h, dw, dh, ps)) => {
                        mft_opt = Some(new_mft);
                        using_hw = new_hw;
                        surf_w = sw;
                        surf_h = sh_h;
                        disp_w = dw;
                        disp_h = dh;
                        provides_samples = ps;
                        got_sps = false;
                        hw_consec_errors = 0;
                        last_blitter_fail = None;
                    }
                    Err(_) => break,
                }
                continue;
            }

            // Seamless runtime fallback: if D3D11VA hardware decoder errors repeatedly, switch to CPU MFT.
            if using_hw {
                if fatal_hw_err {
                    hw_consec_errors += 1;
                    if hw_consec_errors >= 5 {
                        if let Some(old_mft) = mft_opt.take() {
                            let _ = old_mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                            let _ = old_mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
                        }
                        if let Some(b) = blitter.as_mut() {
                            b.clear_input_views();
                        }
                        if let Ok((sw_mft, _, sw, sh_h, dw, dh, ps)) =
                            create_configured_video_mft(active_codec, gpu.as_deref(), false, &sh)
                        {
                            mft_opt = Some(sw_mft);
                            using_hw = false;
                            surf_w = sw;
                            surf_h = sh_h;
                            disp_w = dw;
                            disp_h = dh;
                            provides_samples = ps;
                            got_sps = false;
                            hw_consec_errors = 0;
                        } else {
                            break;
                        }
                    }
                } else {
                    hw_consec_errors = 0;
                }
            }
        }

        if let Some(mft) = mft_opt.take() {
            let _ = mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            if using_hw {
                let _ = mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
            }
            drop(mft);
        }
        drop(nv12_uploader);
        drop(gdi_blitter);
        destroy_blitter(&mut blitter, gpu.as_deref());
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn present_gpu_texture(
    gpu: &SharedGpu,
    wanted: HWND,
    wanted_gen: u64,
    tex: &ID3D11Texture2D,
    sub: u32,
    disp_w: u32,
    disp_h: u32,
    blitter: &mut Option<VideoBlitter>,
    last_blitter_fail: &mut Option<(Instant, u64)>,
    gpu_device_lost: &mut bool,
    sh: &NativeShared,
) -> Option<BlitOutcome> {
    if sh.hwnd_gen.load(Ordering::Acquire) != wanted_gen || !IsWindow(wanted).as_bool() {
        destroy_blitter(blitter, Some(gpu));
        return None;
    }
    let need_rebind = blitter.as_ref().map(|b| b.hwnd != wanted).unwrap_or(true);
    if need_rebind {
        // Bypass the 250ms backoff immediately when hwnd_gen has advanced (freshly reparented HWND).
        let backoff_ok = last_blitter_fail
            .map(|(t, fail_gen)| fail_gen != wanted_gen || t.elapsed() >= Duration::from_millis(250))
            .unwrap_or(true);
        if backoff_ok {
            destroy_blitter(blitter, Some(gpu));
            match VideoBlitter::new(gpu, wanted) {
                Ok(b) => {
                    *blitter = Some(b);
                    *last_blitter_fail = None;
                }
                Err(err) => {
                    if err.is_device_removed() {
                        *gpu_device_lost = true;
                        return None;
                    }
                    *last_blitter_fail = Some((Instant::now(), wanted_gen));
                }
            }
        }
    }
    let br = sh.brightness_x100.load(Ordering::Relaxed);
    if let Some(b) = blitter.as_mut() {
        match b.blit_and_present(gpu, tex, sub, disp_w, disp_h, br, sh, wanted_gen) {
            Ok(outcome) => {
                *last_blitter_fail = None;
                Some(outcome)
            }
            Err(err) => {
                destroy_blitter(blitter, Some(gpu));
                if err.is_device_removed() {
                    *gpu_device_lost = true;
                } else {
                    *last_blitter_fail = Some((Instant::now(), wanted_gen));
                }
                None
            }
        }
    } else {
        None
    }
}

/// Drains decoded frames from the video MFT. Returns `true` if a non-recoverable MFT error occurred.
#[allow(clippy::too_many_arguments)]
unsafe fn drain_video_outputs(
    gpu: Option<&SharedGpu>,
    mft: &IMFTransform,
    blitter: &mut Option<VideoBlitter>,
    nv12_uploader: &mut Option<Nv12GpuUploader>,
    gdi_blitter: &mut Option<GdiBlitter>,
    last_blitter_fail: &mut Option<(Instant, u64)>,
    gpu_device_lost: &mut bool,
    was_hidden: &mut bool,
    pace_timer: &HighResTimer,
    surf_w: &mut u32,
    surf_h: &mut u32,
    disp_w: &mut u32,
    disp_h: &mut u32,
    provides_samples: &mut bool,
    fallback_wall_start: &mut Option<(Instant, i64)>,
    frame_ts_window: &mut VecDeque<Instant>,
    sess_stop: &AtomicBool,
    sh: &NativeShared,
) -> bool {
    loop {
        if should_stop(sess_stop, sh) || *gpu_device_lost {
            return false;
        }
        let alloc_sample = if !*provides_samples {
            if let Ok(info) = mft.GetOutputStreamInfo(0) {
                if let (Ok(s), Ok(b)) = (
                    MFCreateSample(),
                    MFCreateMemoryBuffer(info.cbSize.max(4 * 1024 * 1024)),
                ) {
                    let _ = s.AddBuffer(&b);
                    Some(s)
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(alloc_sample),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];
        let mut status = 0u32;
        let res = mft.ProcessOutput(0, &mut out_buf, &mut status);
        let [ob0] = out_buf;
        let sample_opt = ManuallyDrop::into_inner(ob0.pSample);
        let _events = ManuallyDrop::into_inner(ob0.pEvents);

        match res {
            Ok(()) => {
                if let Some(out_sample) = sample_opt {
                    let pts_us = out_sample.GetSampleTime().unwrap_or(0) / 10;
                    if sh.read_audio_clock_us().is_none() {
                        sh.media_pts_ms
                            .store(pts_us.max(0) / 1000, Ordering::Relaxed);
                    }

                    // Pace video frame strictly to the WASAPI hardware audio clock!
                    let drop_late =
                        pace_to_clock(pts_us, fallback_wall_start, pace_timer, sess_stop, sh);
                    if !drop_late {
                        let (wanted, wanted_gen) = sh.load_hwnd_with_gen();
                        if wanted.0.is_null() || !IsWindow(wanted).as_bool() {
                            destroy_blitter(blitter, gpu);
                            *was_hidden = true;
                        } else if !is_hwnd_renderable(wanted) {
                            *was_hidden = true;
                        } else {
                            if *was_hidden {
                                *was_hidden = false;
                                if let Some(b) = blitter.as_mut() {
                                    b.mark_surface_stale();
                                }
                            }
                            if let Ok(buf) = out_sample.GetBufferByIndex(0) {
                                // Fast path: zero-copy D3D11VA GPU texture directly from NVDEC/QuickSync/VCN
                                if let (Some(g), Ok(dxgi_buf)) = (gpu, buf.cast::<IMFDXGIBuffer>())
                                {
                                    let mut raw_tex = std::ptr::null_mut();
                                    if dxgi_buf
                                        .GetResource(&ID3D11Texture2D::IID, &mut raw_tex)
                                        .is_ok()
                                        && !raw_tex.is_null()
                                    {
                                        let tex = ID3D11Texture2D::from_raw(raw_tex);
                                        if let Ok(sub) = dxgi_buf.GetSubresourceIndex() {
                                            if present_gpu_texture(
                                                g,
                                                wanted,
                                                wanted_gen,
                                                &tex,
                                                sub,
                                                *disp_w,
                                                *disp_h,
                                                blitter,
                                                last_blitter_fail,
                                                gpu_device_lost,
                                                sh,
                                            ) == Some(BlitOutcome::Presented)
                                            {
                                                record_presented_frame(frame_ts_window, sh);
                                            }
                                        }
                                    }
                                } else {
                                    // Fallback path: CPU-decoded NV12 frame -> GPU VideoProcessor (if available) or GDI
                                    let mut presented = false;
                                    let br = sh.brightness_x100.load(Ordering::Relaxed);
                                    if let Ok(buf2d) = buf.cast::<IMF2DBuffer>() {
                                        let mut scan0 = std::ptr::null_mut();
                                        let mut pitch = 0i32;
                                        if buf2d.Lock2D(&mut scan0, &mut pitch).is_ok() {
                                            let stride = pitch.unsigned_abs() as usize;
                                            let cur_len = buf
                                                .GetCurrentLength()
                                                .map(|v| v as usize)
                                                .unwrap_or_else(|_| {
                                                    stride * (*surf_h as usize * 3 / 2)
                                                });
                                            if let Some(g) = gpu {
                                                let prev_ptr = nv12_uploader
                                                    .as_ref()
                                                    .map(|u| u.gpu_tex.as_raw() as usize);
                                                match Nv12GpuUploader::upload(
                                                    nv12_uploader,
                                                    g,
                                                    *surf_w,
                                                    *surf_h,
                                                    scan0,
                                                    stride,
                                                    cur_len,
                                                ) {
                                                    Ok(tex) => {
                                                        if prev_ptr != Some(tex.as_raw() as usize) {
                                                            if let Some(b) = blitter.as_mut() {
                                                                b.clear_input_views();
                                                            }
                                                        }
                                                        match present_gpu_texture(
                                                            g,
                                                            wanted,
                                                            wanted_gen,
                                                            tex,
                                                            0,
                                                            *disp_w,
                                                            *disp_h,
                                                            blitter,
                                                            last_blitter_fail,
                                                            gpu_device_lost,
                                                            sh,
                                                        ) {
                                                            Some(BlitOutcome::Presented) => {
                                                                presented = true;
                                                            }
                                                            Some(BlitOutcome::SkippedOccluded) => {
                                                                presented = false;
                                                            }
                                                            None => {
                                                                if sh.hwnd_gen.load(Ordering::Acquire)
                                                                    == wanted_gen
                                                                {
                                                                    let gb = gdi_blitter
                                                                        .get_or_insert_with(
                                                                            GdiBlitter::new,
                                                                        );
                                                                    presented = gb.present_nv12(
                                                                        wanted, scan0, stride,
                                                                        cur_len, *surf_h, *disp_w,
                                                                        *disp_h, br,
                                                                    );
                                                                }
                                                            }
                                                        }
                                                    }
                                                    Err(err) => {
                                                        if err.is_device_removed() {
                                                            *gpu_device_lost = true;
                                                        }
                                                        if sh.hwnd_gen.load(Ordering::Acquire)
                                                            == wanted_gen
                                                        {
                                                            let gb = gdi_blitter
                                                                .get_or_insert_with(GdiBlitter::new);
                                                            presented = gb.present_nv12(
                                                                wanted, scan0, stride, cur_len,
                                                                *surf_h, *disp_w, *disp_h, br,
                                                            );
                                                        }
                                                    }
                                                }
                                            } else if sh.hwnd_gen.load(Ordering::Acquire)
                                                == wanted_gen
                                            {
                                                let gb = gdi_blitter
                                                    .get_or_insert_with(GdiBlitter::new);
                                                presented = gb.present_nv12(
                                                    wanted, scan0, stride, cur_len, *surf_h,
                                                    *disp_w, *disp_h, br,
                                                );
                                            }
                                            let _ = buf2d.Unlock2D();
                                        }
                                    } else {
                                        let mut ptr = std::ptr::null_mut();
                                        let mut cur_len = 0u32;
                                        if buf.Lock(&mut ptr, None, Some(&mut cur_len)).is_ok() {
                                            let stride = (*surf_w).max(*disp_w) as usize;
                                            let len = cur_len as usize;
                                            if let Some(g) = gpu {
                                                let prev_ptr = nv12_uploader
                                                    .as_ref()
                                                    .map(|u| u.gpu_tex.as_raw() as usize);
                                                match Nv12GpuUploader::upload(
                                                    nv12_uploader,
                                                    g,
                                                    *surf_w,
                                                    *surf_h,
                                                    ptr,
                                                    stride,
                                                    len,
                                                ) {
                                                    Ok(tex) => {
                                                        if prev_ptr != Some(tex.as_raw() as usize) {
                                                            if let Some(b) = blitter.as_mut() {
                                                                b.clear_input_views();
                                                            }
                                                        }
                                                        match present_gpu_texture(
                                                            g,
                                                            wanted,
                                                            wanted_gen,
                                                            tex,
                                                            0,
                                                            *disp_w,
                                                            *disp_h,
                                                            blitter,
                                                            last_blitter_fail,
                                                            gpu_device_lost,
                                                            sh,
                                                        ) {
                                                            Some(BlitOutcome::Presented) => {
                                                                presented = true;
                                                            }
                                                            Some(BlitOutcome::SkippedOccluded) => {
                                                                presented = false;
                                                            }
                                                            None => {
                                                                if sh.hwnd_gen.load(Ordering::Acquire)
                                                                    == wanted_gen
                                                                {
                                                                    let gb = gdi_blitter
                                                                        .get_or_insert_with(
                                                                            GdiBlitter::new,
                                                                        );
                                                                    presented = gb.present_nv12(
                                                                        wanted, ptr, stride, len,
                                                                        *surf_h, *disp_w, *disp_h,
                                                                        br,
                                                                    );
                                                                }
                                                            }
                                                        }
                                                    }
                                                    Err(err) => {
                                                        if err.is_device_removed() {
                                                            *gpu_device_lost = true;
                                                        }
                                                        if sh.hwnd_gen.load(Ordering::Acquire)
                                                            == wanted_gen
                                                        {
                                                            let gb = gdi_blitter
                                                                .get_or_insert_with(GdiBlitter::new);
                                                            presented = gb.present_nv12(
                                                                wanted, ptr, stride, len, *surf_h,
                                                                *disp_w, *disp_h, br,
                                                            );
                                                        }
                                                    }
                                                }
                                            } else if sh.hwnd_gen.load(Ordering::Acquire)
                                                == wanted_gen
                                            {
                                                let gb = gdi_blitter
                                                    .get_or_insert_with(GdiBlitter::new);
                                                presented = gb.present_nv12(
                                                    wanted, ptr, stride, len, *surf_h, *disp_w,
                                                    *disp_h, br,
                                                );
                                            }
                                            let _ = buf.Unlock();
                                        }
                                    }
                                    if presented {
                                        record_presented_frame(frame_ts_window, sh);
                                    }
                                }
                            }
                        }
                    }
                    // out_sample drops right here -> returns NV12 surface immediately to pool!
                }
            }
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                if let Some(b) = blitter.as_mut() {
                    b.clear_input_views();
                }
                if let Ok((sw, sh_h, dw, dh, ps)) = configure_h264_output(mft, sh) {
                    *surf_w = sw;
                    *surf_h = sh_h;
                    *disp_w = dw;
                    *disp_h = dh;
                    *provides_samples = ps;
                }
            }
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return false,
            Err(e) => {
                if is_device_removed_hr(e.code())
                    || gpu.map(|g| is_gpu_device_removed(g)).unwrap_or(false)
                {
                    *gpu_device_lost = true;
                }
                return true;
            }
        }
    }
}

/// Paces a video frame's PTS against the interpolated WASAPI audio clock (or wall clock before audio starts).
/// Returns `true` if frame is >160ms late and should be dropped to stay locked to live audio.
fn pace_to_clock(
    pts_us: i64,
    fallback_wall: &mut Option<(Instant, i64)>,
    pace_timer: &HighResTimer,
    sess_stop: &AtomicBool,
    sh: &NativeShared,
) -> bool {
    let clock_us = if let Some(ac) = sh.read_audio_clock_us() {
        ac
    } else {
        let (t0, p0) = *fallback_wall.get_or_insert_with(|| (Instant::now(), pts_us));
        p0 + t0.elapsed().as_micros() as i64
    };

    let diff_us = pts_us - clock_us;

    if diff_us < -160_000 {
        sh.avsync_ms.store(diff_us / 1000, Ordering::Relaxed);
        return true; // drop late frame
    }
    if diff_us > 500_000 {
        sh.avsync_ms.store(diff_us / 1000, Ordering::Relaxed);
        *fallback_wall = Some((Instant::now(), pts_us));
        return false;
    }
    if diff_us > 1_000 {
        let target = Instant::now() + Duration::from_micros(diff_us as u64);
        while Instant::now() < target {
            if should_stop(sess_stop, sh) || sh.paused.load(Ordering::Relaxed) {
                break;
            }
            let rem = target.saturating_duration_since(Instant::now());
            if rem <= Duration::from_micros(500) {
                break;
            }
            pace_timer.sleep_duration(rem.min(Duration::from_millis(8)));
        }
    }
    // Measure final A/V sync right before present (after pacing sleep) so normal early frames report ~0ms.
    let final_clock_us = sh.read_audio_clock_us().unwrap_or_else(|| {
        let (t0, p0) = *fallback_wall.get_or_insert_with(|| (Instant::now(), pts_us));
        p0 + t0.elapsed().as_micros() as i64
    });
    sh.avsync_ms
        .store((pts_us - final_clock_us) / 1000, Ordering::Relaxed);
    false
}

/// Quick Annex-B scan for SPS (H.264 NAL type 7, HEVC NAL type 33) so decode starts with full sequence parameters.
fn contains_video_sps(codec: VideoCodec, data: &[u8]) -> bool {
    let mut i = 0;
    while i + 4 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            let nal_pos = if data[i + 2] == 1 {
                Some(i + 3)
            } else if data[i + 2] == 0 && data[i + 3] == 1 && i + 4 < data.len() {
                Some(i + 4)
            } else {
                None
            };
            if let Some(p) = nal_pos {
                let is_sps = match codec {
                    VideoCodec::H264 => (data[p] & 0x1F) == 7,
                    VideoCodec::Hevc => ((data[p] >> 1) & 0x3F) == 33,
                };
                if is_sps {
                    return true;
                }
                i = p + 1;
                continue;
            }
        }
        i += 1;
    }
    false
}

fn contains_h264_sps(data: &[u8]) -> bool {
    contains_video_sps(VideoCodec::H264, data)
}

// ================================================================================================
// AUDIO DECODE (AAC ADTS MFT) + WASAPI SHARED-MODE OUTPUT + EXACT AUDIO CLOCK
// ================================================================================================

struct WasapiOut {
    client: IAudioClient,
    render: IAudioRenderClient,
    event: Option<HANDLE>,
    mix_rate: u32,
    mix_channels: u16,
    buf_frames: u32,
    started: bool,
    resample_phase: f64,
}

impl WasapiOut {
    unsafe fn new() -> Result<Self, String> {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| format!("MMDeviceEnumerator: {e}"))?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .map_err(|e| format!("GetDefaultAudioEndpoint: {e}"))?;
        let client: IAudioClient = device
            .Activate(CLSCTX_INPROC_SERVER, None)
            .map_err(|e| format!("Activate IAudioClient: {e}"))?;

        let mix_ptr = client
            .GetMixFormat()
            .map_err(|e| format!("GetMixFormat: {e}"))?;
        let mix_rate = (*mix_ptr).nSamplesPerSec;
        let mix_channels = (*mix_ptr).nChannels;

        // Prefer event-driven WASAPI (zero polling sleeps); fall back cleanly to timer-driven if refused.
        let mut event: Option<HANDLE> = None;
        let mut init_res = client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            1_600_000,
            0,
            mix_ptr as *const WAVEFORMATEX,
            None,
        );
        if init_res.is_ok() {
            if let Ok(ev) = CreateEventW(None, false, false, None) {
                if client.SetEventHandle(ev).is_ok() {
                    event = Some(ev);
                } else {
                    let _ = CloseHandle(ev);
                }
            }
        } else {
            init_res = client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                0,
                1_600_000,
                0,
                mix_ptr as *const WAVEFORMATEX,
                None,
            );
        }
        CoTaskMemFree(Some(mix_ptr as *const _));
        init_res.map_err(|e| format!("IAudioClient::Initialize: {e}"))?;

        let buf_frames = client
            .GetBufferSize()
            .map_err(|e| format!("GetBufferSize: {e}"))?;
        let render: IAudioRenderClient = client
            .GetService()
            .map_err(|e| format!("GetService IAudioRenderClient: {e}"))?;

        Ok(Self {
            client,
            render,
            event,
            mix_rate,
            mix_channels,
            buf_frames,
            started: false,
            resample_phase: 0.0,
        })
    }

    #[inline]
    unsafe fn wait_for_space(&self) {
        if let Some(ev) = self.event {
            let _ = WaitForSingleObject(ev, 25);
        } else {
            std::thread::sleep(Duration::from_millis(4));
        }
    }

    unsafe fn start(&mut self) {
        if !self.started && self.client.Start().is_ok() {
            self.started = true;
        }
    }

    unsafe fn stop(&mut self) {
        if self.started {
            let _ = self.client.Stop();
            self.started = false;
        }
    }

    unsafe fn buffered_us(&self) -> Result<i64, ()> {
        let pad = self.client.GetCurrentPadding().map_err(|_| ())? as i64;
        Ok((pad * 1_000_000) / self.mix_rate.max(1) as i64)
    }

    /// Writes stereo float32 PCM (at `src_rate` * `speed`) into WASAPI shared buffer with volume/mute.
    /// Uses zero-write AUDCLNT_BUFFERFLAGS_SILENT when muted, zero-interpolation fast path for 1:1 48kHz,
    /// event-driven buffer waits, and returns Err(()) if the audio endpoint was invalidated/disconnected.
    unsafe fn write_stereo_f32(
        &mut self,
        src_stereo: &[f32],
        src_rate: u32,
        speed: f64,
        gain: f32,
        sess_stop: &AtomicBool,
        sh: &NativeShared,
    ) -> Result<(), ()> {
        let src_frames = src_stereo.len() / 2;
        if src_frames == 0 {
            return Ok(());
        }
        let ratio = (src_rate as f64 * speed) / self.mix_rate.max(1) as f64;
        let fast_1to1 = (ratio - 1.0).abs() < 1e-4 && self.mix_channels == 2;
        let ch_out = self.mix_channels as usize;

        if fast_1to1 {
            self.resample_phase = 0.0;
            let mut written = 0usize;
            while written < src_frames
                && !should_stop(sess_stop, sh)
                && !sh.paused.load(Ordering::Relaxed)
            {
                let pad = self.client.GetCurrentPadding().map_err(|_| ())?;
                let avail = self.buf_frames.saturating_sub(pad) as usize;
                if avail < 64 {
                    if !self.started {
                        self.start();
                    }
                    self.wait_for_space();
                    continue;
                }
                let take = avail.min(src_frames - written);
                let ptr = self.render.GetBuffer(take as u32).map_err(|_| ())?;
                if gain == 0.0 {
                    // Zero-write hardware silence flag: no buffer fill needed when muted!
                    let _ = self
                        .render
                        .ReleaseBuffer(take as u32, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32);
                } else {
                    let dst = std::slice::from_raw_parts_mut(ptr as *mut f32, take * 2);
                    let src = &src_stereo[written * 2..(written + take) * 2];
                    for (d, &s) in dst.iter_mut().zip(src.iter()) {
                        *d = s * gain;
                    }
                    let _ = self.render.ReleaseBuffer(take as u32, 0);
                }
                if !self.started {
                    self.start();
                }
                written += take;
            }
            return Ok(());
        }

        let mut phase = self.resample_phase;
        let limit = src_frames as f64;
        while phase < limit
            && !should_stop(sess_stop, sh)
            && !sh.paused.load(Ordering::Relaxed)
        {
            let rem_out = ((limit - phase) / ratio).ceil().max(1.0) as usize;
            let pad = self.client.GetCurrentPadding().map_err(|_| ())?;
            let avail = self.buf_frames.saturating_sub(pad) as usize;
            if avail < 64 {
                if !self.started {
                    self.start();
                }
                self.wait_for_space();
                continue;
            }
            let take = avail.min(rem_out);
            let ptr = self.render.GetBuffer(take as u32).map_err(|_| ())?;
            if gain == 0.0 {
                let mut produced = 0usize;
                while produced < take && phase < limit {
                    phase += ratio;
                    produced += 1;
                }
                let _ = self
                    .render
                    .ReleaseBuffer(produced as u32, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32);
            } else {
                let dst = std::slice::from_raw_parts_mut(ptr as *mut f32, take * ch_out);
                let mut produced = 0usize;
                for i in 0..take {
                    if phase >= limit {
                        break;
                    }
                    let idx = (phase as usize).min(src_frames - 1);
                    let idx1 = (idx + 1).min(src_frames - 1);
                    let frac = (phase - idx as f64) as f32;
                    let l =
                        (src_stereo[idx * 2] * (1.0 - frac) + src_stereo[idx1 * 2] * frac) * gain;
                    let r = (src_stereo[idx * 2 + 1] * (1.0 - frac)
                        + src_stereo[idx1 * 2 + 1] * frac)
                        * gain;
                    let base = i * ch_out;
                    if ch_out >= 2 {
                        dst[base] = l;
                        dst[base + 1] = r;
                        for c in 2..ch_out {
                            dst[base + c] = 0.0;
                        }
                    } else if ch_out == 1 {
                        dst[base] = (l + r) * 0.5;
                    }
                    phase += ratio;
                    produced += 1;
                }
                let _ = self.render.ReleaseBuffer(produced as u32, 0);
            }
            if !self.started {
                self.start();
            }
        }
        self.resample_phase = (phase - limit).max(0.0);
        Ok(())
    }
}

impl Drop for WasapiOut {
    fn drop(&mut self) {
        unsafe {
            self.stop();
            if let Some(ev) = self.event.take() {
                let _ = CloseHandle(ev);
            }
        }
    }
}

unsafe fn select_aac_float_output(
    mft: &IMFTransform,
    fallback_sr: u32,
    fallback_ch: u16,
) -> Result<(u32, u16, u32), String> {
    let mut chosen = None;
    for i in 0..16u32 {
        let Ok(mt) = mft.GetOutputAvailableType(0, i) else {
            break;
        };
        if let Ok(sub) = mt.GetGUID(&MF_MT_SUBTYPE) {
            if sub == MFAudioFormat_Float {
                chosen = Some(mt);
                break;
            }
        }
    }
    let out_mt = chosen.ok_or("AAC MFT: no Float output")?;
    mft.SetOutputType(0, &out_mt, 0)
        .map_err(|e| format!("AAC SetOutputType: {e}"))?;

    let out_sr = out_mt
        .GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)
        .unwrap_or(fallback_sr);
    let out_ch = out_mt
        .GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)
        .unwrap_or(fallback_ch as u32) as u16;
    let info = mft
        .GetOutputStreamInfo(0)
        .map_err(|e| format!("AAC GetOutputStreamInfo: {e}"))?;
    Ok((out_sr, out_ch, info.cbSize.max(65536)))
}

unsafe fn configure_aac_mft(
    mft: &IMFTransform,
    sample_rate: u32,
    channels: u16,
) -> Result<(u32, u16, u32), String> {
    let in_mt = MFCreateMediaType().map_err(|e| format!("MFCreateMediaType: {e}"))?;
    in_mt
        .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
        .map_err(|e| e.to_string())?;
    in_mt
        .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)
        .map_err(|e| e.to_string())?;
    in_mt
        .SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 1) // 1 = ADTS
        .map_err(|e| e.to_string())?;
    in_mt
        .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate)
        .map_err(|e| e.to_string())?;
    in_mt
        .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels as u32)
        .map_err(|e| e.to_string())?;
    in_mt
        .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
        .map_err(|e| e.to_string())?;
    let _ = in_mt.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0xFE);
    // Required 12-byte HEAACWAVEINFO blob for CLSID_CMSAACDecMFT in ADTS mode (wPayloadType = 1, profile = 0xFE)
    let heaac_user_data: [u8; 12] = [1, 0, 0xFE, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    in_mt
        .SetBlob(&MF_MT_USER_DATA, &heaac_user_data)
        .map_err(|e| format!("AAC SetBlob USER_DATA: {e}"))?;

    mft.SetInputType(0, &in_mt, 0)
        .map_err(|e| format!("AAC SetInputType: {e}"))?;

    let (out_sr, out_ch, bsz) = select_aac_float_output(mft, sample_rate, channels)?;
    let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
    let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
    Ok((out_sr, out_ch, bsz))
}

fn run_audio_thread(
    aud_q: Arc<BoundedQueue<AudioEsPkt>>,
    sess_stop: Arc<AtomicBool>,
    sh: Arc<NativeShared>,
) {
    // Always close aud_q on exit (including early COM/MFT init errors) so run_demux_thread never deadlocks.
    let _aud_close_guard = QueueCloseGuard(aud_q.clone());

    unsafe {
        let Ok(_com_guard) = ComMtaGuard::enter() else {
            return;
        };
        let Ok(mft): Result<IMFTransform, _> =
            CoCreateInstance(&CLSID_CMS_AAC_DEC_MFT, None, CLSCTX_INPROC_SERVER)
        else {
            return;
        };

        let mut wasapi = WasapiOut::new().ok();
        let mut last_wasapi_retry = Instant::now();
        let mut configured = false;
        let mut out_sr = 48_000u32;
        let mut out_ch = 2u16;
        let mut stereo_scratch: Vec<f32> = Vec::with_capacity(4096);
        let mut batch: Vec<AudioEsPkt> = Vec::with_capacity(4);
        let mut was_paused = false;
        let Ok(mut in_sample) = ReusableMfSample::new(8192) else {
            return;
        };
        let mut out_sample_holder: Option<ReusableMfSample> = None;
        let mut no_device_wall: Option<(Instant, i64)> = None;

        while !should_stop(&sess_stop, &sh) {
            let paused = sh.paused.load(Ordering::Relaxed);
            if paused {
                if !was_paused {
                    if let Some(ref mut w) = wasapi {
                        w.stop();
                    }
                    sh.clear_audio_clock();
                    no_device_wall = None;
                    was_paused = true;
                }
                std::thread::sleep(Duration::from_millis(20));
                continue;
            } else if was_paused {
                if let Some(ref mut w) = wasapi {
                    w.start();
                }
                was_paused = false;
            }

            let pkt = match aud_q.pop_timeout(Duration::from_millis(30)) {
                Some(Some(p)) => p,
                Some(None) => continue,
                None => break,
            };

            if !configured {
                match configure_aac_mft(&mft, pkt.sample_rate, pkt.channels) {
                    Ok((sr, ch, bsz)) => {
                        out_sr = sr;
                        out_ch = ch;
                        out_sample_holder = ReusableMfSample::new(bsz).ok();
                        configured = true;
                    }
                    Err(_) => continue,
                }
            }

            batch.clear();
            batch.push(pkt);
            while batch.len() < 4 {
                match aud_q.try_pop() {
                    Some(p) => batch.push(p),
                    None => break,
                }
            }

            for ap in batch.drain(..) {
                let Ok(in_ref) = in_sample.fill_from_slice(&ap.data, ap.pts_us * 10) else {
                    continue;
                };
                if mft.ProcessInput(0, in_ref, 0).is_err() {
                    continue;
                }

                loop {
                    let Some(ref out_holder) = out_sample_holder else {
                        break;
                    };
                    out_holder.reset_for_output();
                    let mut ob = [MFT_OUTPUT_DATA_BUFFER {
                        dwStreamID: 0,
                        pSample: ManuallyDrop::new(Some(out_holder.sample.clone())),
                        dwStatus: 0,
                        pEvents: ManuallyDrop::new(None),
                    }];
                    let mut status = 0u32;
                    let res = mft.ProcessOutput(0, &mut ob, &mut status);
                    let [ob0] = ob;
                    let got_sample = ManuallyDrop::into_inner(ob0.pSample);
                    let _ev = ManuallyDrop::into_inner(ob0.pEvents);

                    match res {
                        Ok(()) => {
                            if let Some(s) = got_sample {
                                let pts_us = s.GetSampleTime().unwrap_or(ap.pts_us * 10) / 10;
                                if let Ok(mb) = s.ConvertToContiguousBuffer() {
                                    let mut p = std::ptr::null_mut();
                                    let mut cur_len = 0u32;
                                    if mb.Lock(&mut p, None, Some(&mut cur_len)).is_ok() {
                                        let floats = std::slice::from_raw_parts(
                                            p as *const f32,
                                            (cur_len as usize) / 4,
                                        );
                                        stereo_scratch.clear();
                                        if out_ch == 2 {
                                            stereo_scratch.extend_from_slice(floats);
                                        } else if out_ch == 1 {
                                            for &v in floats {
                                                stereo_scratch.push(v);
                                                stereo_scratch.push(v);
                                            }
                                        } else if out_ch > 2 {
                                            let c = out_ch as usize;
                                            for frame in floats.chunks_exact(c) {
                                                stereo_scratch.push(frame[0]);
                                                stereo_scratch.push(frame[1]);
                                            }
                                        }
                                        let _ = mb.Unlock();

                                        let gain = if sh.muted.load(Ordering::Relaxed) {
                                            0.0
                                        } else {
                                            (sh.volume_x100.load(Ordering::Relaxed) as f32)
                                                / 10_000.0
                                        };
                                        let speed =
                                            (sh.speed_x1000.load(Ordering::Relaxed) as f64)
                                                / 1000.0;

                                        if wasapi.is_none()
                                            && last_wasapi_retry.elapsed()
                                                >= Duration::from_secs(1)
                                        {
                                            last_wasapi_retry = Instant::now();
                                            wasapi = WasapiOut::new().ok();
                                            if wasapi.is_some() {
                                                no_device_wall = None;
                                            }
                                        }

                                        let mut device_lost = false;
                                        if let Some(ref mut w) = wasapi {
                                            if let Ok(buf_us) = w.buffered_us() {
                                                let played_us = pts_us.saturating_sub(buf_us);
                                                sh.set_audio_clock(played_us, speed);
                                                sh.cache_ms.store(
                                                    (buf_us.max(0) / 1000) as u32,
                                                    Ordering::Relaxed,
                                                );
                                                if w.write_stereo_f32(
                                                    &stereo_scratch,
                                                    out_sr,
                                                    speed,
                                                    gain,
                                                    &sess_stop,
                                                    &sh,
                                                )
                                                .is_err()
                                                {
                                                    device_lost = true;
                                                }
                                            } else {
                                                device_lost = true;
                                            }
                                        }
                                        if device_lost {
                                            wasapi = None;
                                            last_wasapi_retry = Instant::now();
                                            no_device_wall = None;
                                        }
                                        if wasapi.is_none() {
                                            let (t0, p0) = *no_device_wall
                                                .get_or_insert_with(|| (Instant::now(), pts_us));
                                            let target_elapsed =
                                                pts_us.saturating_sub(p0).max(0) as u64;
                                            let cur_elapsed = t0.elapsed().as_micros() as u64;
                                            if target_elapsed > cur_elapsed + 2000 {
                                                std::thread::sleep(Duration::from_micros(
                                                    (target_elapsed - cur_elapsed).min(25_000),
                                                ));
                                            }
                                            sh.set_audio_clock(pts_us, speed);
                                        }
                                    }
                                }
                            }
                        }
                        Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                            if let Ok((sr, ch, bsz)) = select_aac_float_output(&mft, out_sr, out_ch) {
                                out_sr = sr;
                                out_ch = ch;
                                out_sample_holder = ReusableMfSample::new(bsz).ok();
                            } else {
                                break;
                            }
                        }
                        Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                        Err(_) => break,
                    }
                }
            }
        }

        let _ = mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
    }
}

#[cfg(test)]
fn load_test_ts() -> Option<Vec<u8>> {
    std::env::var("MOLTO_TEST_TS")
        .ok()
        .and_then(|p| std::fs::read(p).ok())
}

#[cfg(test)]
pub fn bench_d3d11va_decode_1080p60() -> (f64, f64) {
    let Some(bytes) = load_test_ts() else {
        return (0.0, 0.0);
    };
    let mut demux = TsDemuxer::new();
    let mut pkts = Vec::new();
    demux.push_bytes(&bytes, &mut pkts);
    demux.flush(&mut pkts);
    let vid_pkts: Vec<Vec<u8>> = pkts
        .into_iter()
        .filter_map(|p| match p {
            DemuxPacket::Video { data, .. } => Some(data),
            _ => None,
        })
        .collect();
    if vid_pkts.is_empty() {
        return (0.0, 0.0);
    }
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let gpu = shared_gpu().expect("shared_gpu");
        let mft: IMFTransform =
            CoCreateInstance(&CLSID_CMS_H264_DECODER_MFT, None, CLSCTX_INPROC_SERVER).unwrap();
        let _ = mft.ProcessMessage(
            MFT_MESSAGE_SET_D3D_MANAGER,
            gpu.dxgi_manager.as_raw() as usize,
        );
        let in_mt = MFCreateMediaType().unwrap();
        let _ = in_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video);
        let _ = in_mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264);
        let _ = in_mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32);
        mft.SetInputType(0, &in_mt, 0).unwrap();
        let sh = NativeShared::new(0, 0.0, true, true);
        let _ = configure_h264_output(&mft, &sh).unwrap();
        let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
        let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);

        let t0 = Instant::now();
        let mut decoded = 0u32;
        let mut got_sps = false;
        for rep in 0..3 {
            for (idx, data) in vid_pkts.iter().enumerate() {
                if !got_sps {
                    if !contains_h264_sps(data) {
                        continue;
                    }
                    got_sps = true;
                }
                let sample = MFCreateSample().unwrap();
                let buf = MFCreateMemoryBuffer(data.len() as u32).unwrap();
                let mut dst = std::ptr::null_mut();
                buf.Lock(&mut dst, None, None).unwrap();
                std::ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len());
                let _ = buf.Unlock();
                let _ = buf.SetCurrentLength(data.len() as u32);
                let _ = sample.AddBuffer(&buf);
                let _ = sample.SetSampleTime(((rep * vid_pkts.len() + idx) as i64) * 166_667);
                let _ = mft.ProcessInput(0, &sample, 0);
                loop {
                    let mut ob = [MFT_OUTPUT_DATA_BUFFER {
                        dwStreamID: 0,
                        pSample: ManuallyDrop::new(None),
                        dwStatus: 0,
                        pEvents: ManuallyDrop::new(None),
                    }];
                    let mut st = 0u32;
                    let r = mft.ProcessOutput(0, &mut ob, &mut st);
                    let [ob0] = ob;
                    let s = ManuallyDrop::into_inner(ob0.pSample);
                    let _ev = ManuallyDrop::into_inner(ob0.pEvents);
                    match r {
                        Ok(()) => {
                            if s.is_some() {
                                decoded += 1;
                            }
                        }
                        Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                            let _ = configure_h264_output(&mft, &sh);
                        }
                        _ => break,
                    }
                }
            }
        }
        let dt = t0.elapsed().as_secs_f64();
        let _ = mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        let _ = mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
        drop(mft);
        trim_gpu_memory();
        if decoded == 0 || dt <= 0.0 {
            (0.0, 0.0)
        } else {
            (decoded as f64 / dt, (dt * 1000.0) / decoded as f64)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::w;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
    };

    #[test]
    fn bounded_queue_wakes_immediately_on_close() {
        let q = BoundedQueue::<u32>::new(2);
        let q_c = q.clone();
        let t0 = Instant::now();
        let h = std::thread::spawn(move || {
            let res = q_c.pop_timeout(Duration::from_secs(5));
            assert!(res.is_none());
        });
        std::thread::sleep(Duration::from_millis(15));
        q.close();
        h.join().unwrap();
        assert!(t0.elapsed() < Duration::from_millis(250));
    }

    #[test]
    fn h264_sps_detector() {
        assert!(!contains_h264_sps(&[0, 0, 0, 1, 0x41, 0x9A]));
        assert!(!contains_h264_sps(&[0, 0, 1, 0x65, 0x88]));
        assert!(contains_h264_sps(&[0, 0, 0, 1, 0x67, 0x64]));
    }

    #[test]
    fn audio_clock_anchor_interpolates_smoothly() {
        let base = Instant::now();
        let a = AudioClockAnchor {
            wall: base,
            pts_us: 1_000_000,
            speed: 1.04,
        };
        let later = base + Duration::from_millis(10);
        assert_eq!(a.current_pts_us(later), 1_010_400);
    }

    #[test]
    fn queue_close_guard_and_demux_do_not_deadlock_on_early_consumer_exit() {
        let vid_q = BoundedQueue::<VideoEsPkt>::new(1);
        let aud_q = BoundedQueue::<AudioEsPkt>::new(4);
        let sess_stop = Arc::new(AtomicBool::new(false));
        let sh = NativeShared::new(0, 0.0, true, false);

        // Dropping QueueCloseGuard closes the queue immediately
        {
            let _guard = QueueCloseGuard(vid_q.clone());
            assert!(!vid_q.is_closed());
        }
        assert!(vid_q.is_closed());

        // Dispatching mixed video + audio packets when video queue is already closed must NOT block
        // and must continue delivering audio packets to the live audio queue.
        let mut pkts = vec![
            DemuxPacket::Video {
                codec: VideoCodec::H264,
                pts_us: 100_000,
                dts_us: 100_000,
                data: vec![0, 0, 0, 1, 0x67],
            },
            DemuxPacket::Video {
                codec: VideoCodec::H264,
                pts_us: 133_333,
                dts_us: 133_333,
                data: vec![0, 0, 0, 1, 0x65],
            },
            DemuxPacket::Audio {
                pts_us: 100_000,
                sample_rate: 48_000,
                channels: 2,
                data: vec![0xFF, 0xF1, 0x50, 0x80],
            },
        ];
        assert!(dispatch_demux_packets(&mut pkts, &vid_q, &aud_q, &sess_stop, &sh));
        assert!(aud_q.try_pop().is_some());

        // Once both queues are closed, dispatch_demux_packets returns false immediately (clean exit)
        aud_q.close();
        let mut more = vec![DemuxPacket::Audio {
            pts_us: 121_333,
            sample_rate: 48_000,
            channels: 2,
            data: vec![0xFF, 0xF1],
        }];
        assert!(!dispatch_demux_packets(&mut more, &vid_q, &aud_q, &sess_stop, &sh));

        // Blocking push on a full queue unblocks cleanly when consumer drops QueueCloseGuard
        let q2 = BoundedQueue::<u32>::new(1);
        assert!(q2.push(1, &sess_stop, &sh));
        let q2_prod = q2.clone();
        let stop_c = sess_stop.clone();
        let sh_c = sh.clone();
        let t0 = Instant::now();
        let prod = std::thread::spawn(move || {
            assert!(!q2_prod.push(2, &stop_c, &sh_c));
        });
        std::thread::sleep(Duration::from_millis(15));
        drop(QueueCloseGuard(q2.clone()));
        prod.join().unwrap();
        assert!(t0.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn total_cache_duration_reflects_pipe_and_queues_for_live_catchup() {
        let sess_stop = Arc::new(AtomicBool::new(false));
        let sh = NativeShared::new(0, 0.0, true, false);
        let vid_q = BoundedQueue::<VideoEsPkt>::new(8);
        let aud_q = BoundedQueue::<AudioEsPkt>::new(8);

        // Simulate out-of-order video PTS (B-frames) spanning 800ms
        assert!(vid_q.push(
            VideoEsPkt { codec: VideoCodec::H264, pts_us: 1_200_000, dts_us: 1_000_000, data: vec![] },
            &sess_stop,
            &sh
        ));
        assert!(vid_q.push(
            VideoEsPkt { codec: VideoCodec::H264, pts_us: 1_000_000, dts_us: 1_033_333, data: vec![] },
            &sess_stop,
            &sh
        ));
        assert!(vid_q.push(
            VideoEsPkt { codec: VideoCodec::H264, pts_us: 1_800_000, dts_us: 1_500_000, data: vec![] },
            &sess_stop,
            &sh
        ));
        assert_eq!(vid_q.pts_span_ms(|p| p.pts_us), 800);
        assert_eq!(aud_q.pts_span_ms(|p| p.pts_us), 0);

        // 1.5 MiB buffered in StreamPipe at 3 Mbps = ~4,194 ms + 800 ms queue + 120 ms WASAPI = ~5.11s (> 2.5s!)
        let total_ms = compute_total_cache_ms(
            120,
            aud_q.pts_span_ms(|p| p.pts_us),
            vid_q.pts_span_ms(|p| p.pts_us),
            1_572_864,
            3_000_000,
        );
        assert!(total_ms > 2_500, "expected >2500ms for live catchup, got {total_ms}ms");
        assert!(total_ms >= 5_000 && total_ms <= 5_200, "unexpected total_ms={total_ms}");

        // Verify StreamPipe buffered_bytes + bitrate_bps contribute to get_cache_duration()
        let pipe = StreamPipe::new();
        pipe.set_estimated_bitrate_bps(2_000_000);
        let chunk = vec![0u8; 750_000]; // 750 KB at 2 Mbps = 3.0s
        assert!(pipe.push(&chunk));
        let cache_ms = compute_total_cache_ms(
            100,
            0,
            0,
            pipe.buffered_bytes(),
            pipe.estimated_bitrate_bps(),
        );
        assert!(cache_ms >= 3_000, "expected >=3000ms from StreamPipe, got {cache_ms}ms");
    }

    #[test]
    fn container_sniffer_distinguishes_mpeg_ts_and_fmp4() {
        assert_eq!(sniff_container_format(&[]), None);
        assert_eq!(sniff_container_format(&[0x47]), Some(StreamContainer::MpegTs));
        assert_eq!(sniff_container_format(&[0x47, 0x40, 0x00, 0x10]), Some(StreamContainer::MpegTs));
        // Partial ISOBMFF header (< 8 bytes, non-0x47) waits for more bytes
        assert_eq!(sniff_container_format(&[0x00, 0x00, 0x00, 0x18]), None);
        for box_type in [b"ftyp", b"styp", b"moov", b"sidx", b"moof"] {
            let mut hdr = vec![0x00, 0x00, 0x00, 0x18];
            hdr.extend_from_slice(box_type);
            assert_eq!(
                sniff_container_format(&hdr),
                Some(StreamContainer::Fmp4),
                "box {box_type:?} should sniff as Fmp4"
            );
        }
    }

    #[test]
    fn bounded_queue_recovers_from_poisoned_mutex_without_panicking() {
        let q = BoundedQueue::<u32>::new(4);
        let q_poison = q.clone();
        let _ = std::thread::spawn(move || {
            let _g = q_poison.inner.lock().unwrap();
            panic!("intentional poison test");
        })
        .join();
        assert!(q.inner.is_poisoned());
        let sess_stop = AtomicBool::new(false);
        let sh = NativeShared::new(0, 0.0, true, false);
        assert!(q.push(42, &sess_stop, &sh));
        assert_eq!(q.try_pop(), Some(42));
        q.close();
        assert!(q.is_closed());
    }

    #[test]
    #[ignore = "requires MOLTO_TEST_TS capture file"]
    fn two_concurrent_native_players_share_one_d3d11_device() {
        let bytes = load_test_ts().expect("set MOLTO_TEST_TS to a 1080p60 .ts capture file");
        let bytes = Arc::new(bytes);
        let mk_hwnd = || unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                -32000,
                -32000,
                640,
                360,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        };
        let h1 = mk_hwnd();
        let h2 = mk_hwnd();
        let mut p1 = NativePlayer::new(h1.0 as isize, 0.0, true, true).unwrap();
        let mut p2 = NativePlayer::new(h2.0 as isize, 0.0, true, true).unwrap();
        let pipe1 = StreamPipe::new();
        let pipe2 = StreamPipe::new();
        p1.load_pipe(pipe1.clone());
        p2.load_pipe(pipe2.clone());

        let spawn_feed = |pipe: Arc<StreamPipe>, data: Arc<Vec<u8>>| {
            std::thread::spawn(move || {
                for ch in data.chunks(32 * 1024) {
                    if !pipe.push(ch) {
                        break;
                    }
                }
                pipe.close();
            })
        };
        let f1 = spawn_feed(pipe1.clone(), bytes.clone());
        let f2 = spawn_feed(pipe2.clone(), bytes.clone());

        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(4) {
            if p1.frames_presented() >= 10 && p2.frames_presented() >= 10 {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        let (w1, ht1, _) = p1.get_video_info();
        let (w2, ht2, _) = p2.get_video_info();
        let c1 = p1.frames_presented();
        let c2 = p2.frames_presented();

        p1.stop();
        p2.stop();
        pipe1.close();
        pipe2.close();
        let _ = f1.join();
        let _ = f2.join();
        unsafe {
            let _ = DestroyWindow(h1);
            let _ = DestroyWindow(h2);
        }

        assert_eq!((w1, ht1), (1920, 1080));
        assert_eq!((w2, ht2), (1920, 1080));
        assert!(c1 >= 10 && c2 >= 10, "c1={c1} c2={c2}");
    }

    #[test]
    #[ignore = "requires MOLTO_TEST_TS capture file"]
    fn native_d3d11va_decodes_real_1080p60_ts_offscreen() {
        let bytes = load_test_ts().expect("set MOLTO_TEST_TS to a 1080p60 .ts capture file");

        // Create invisible offscreen HWND (never visible on desktop!)
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                -32000,
                -32000,
                640,
                360,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        };

        let mut player = NativePlayer::new(hwnd.0 as isize, 0.0, true, true).unwrap();
        let pipe = StreamPipe::new();
        player.load_pipe(pipe.clone());

        let feed_pipe = pipe.clone();
        let feeder = std::thread::spawn(move || {
            for chunk in bytes.chunks(32 * 1024) {
                if !feed_pipe.push(chunk) {
                    break;
                }
            }
            feed_pipe.close();
        });

        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(3) {
            if player.frames_presented() >= 15 {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        let (w, h, fps) = player.get_video_info();
        let frames = player.frames_presented();
        player.stop();
        pipe.close();
        let _ = feeder.join();
        unsafe {
            let _ = DestroyWindow(hwnd);
        }

        assert_eq!(w, 1920, "expected 1920px width, got {w}");
        assert_eq!(h, 1080, "expected 1080px height, got {h}");
        assert!(frames >= 10, "expected >=10 decoded+blitted GPU frames, got {frames}");
        let _ = fps;
    }

    #[test]
    #[ignore = "requires MOLTO_TEST_TS capture file"]
    fn native_software_fallback_decodes_real_1080p60_ts_offscreen() {
        let bytes = load_test_ts().expect("set MOLTO_TEST_TS to a 1080p60 .ts capture file");

        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                -32000,
                -32000,
                640,
                360,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        };

        // hwdec = false exercises the automatic CPU H.264 MFT fallback path
        let mut player = NativePlayer::new(hwnd.0 as isize, 0.0, true, false).unwrap();
        let pipe = StreamPipe::new();
        player.load_pipe(pipe.clone());

        let feed_pipe = pipe.clone();
        let feeder = std::thread::spawn(move || {
            for chunk in bytes.chunks(32 * 1024) {
                if !feed_pipe.push(chunk) {
                    break;
                }
            }
            feed_pipe.close();
        });

        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(4) {
            if player.frames_presented() >= 12 {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        let (w, h, _) = player.get_video_info();
        let frames = player.frames_presented();
        player.stop();
        pipe.close();
        let _ = feeder.join();
        unsafe {
            let _ = DestroyWindow(hwnd);
        }

        assert_eq!(w, 1920, "SW fallback expected 1920px width, got {w}");
        assert_eq!(h, 1080, "SW fallback expected 1080px height, got {h}");
        assert!(
            frames >= 10,
            "SW fallback expected >=10 decoded+presented frames, got {frames}"
        );
    }

    #[test]
    fn gdi_blitter_presents_synthetic_nv12_offscreen() {
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                -32000,
                -32000,
                320,
                180,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        };
        let w = 64u32;
        let h = 36u32;
        let mut nv12 = vec![128u8; (w * h * 3 / 2) as usize];
        // Bright neutral gray Y plane
        for b in &mut nv12[..(w * h) as usize] {
            *b = 180;
        }
        let mut gb = GdiBlitter::new();
        let ok = unsafe {
            gb.present_nv12(
                hwnd,
                nv12.as_ptr(),
                w as usize,
                nv12.len(),
                h,
                w,
                h,
                100,
            )
        };
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        assert!(ok, "GdiBlitter::present_nv12 should succeed on offscreen HWND");
        assert_eq!(gb.bgra.len(), (w * h * 4) as usize);
    }

    #[test]
    #[ignore]
    fn bench_realtime_1080p60_load() {
        use std::io::Write;
        let bytes = Arc::new(
            load_test_ts().expect("set MOLTO_TEST_TS to a 1080p60 .ts capture file"),
        );
        let mk_hwnd = || unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                -32000,
                -32000,
                1280,
                720,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        };
        let run_case = |count: usize, label: &str| {
            let mut hwnds = Vec::new();
            let mut players = Vec::new();
            let mut pipes = Vec::new();
            let mut feeders = Vec::new();
            for _ in 0..count {
                let h = mk_hwnd();
                let mut p = NativePlayer::new(h.0 as isize, 0.0, true, true).unwrap();
                let pipe = StreamPipe::new();
                p.load_pipe(pipe.clone());
                let fp = pipe.clone();
                let data = bytes.clone();
                // Feed at realistic live Twitch 1080p60 cadence (~1.17 MB/s, matching 10.57 MB / 9.0s)
                let f = std::thread::spawn(move || {
                    let t0 = Instant::now();
                    let mut sent: usize = 0;
                    for chunk in data.chunks(32 * 1024) {
                        if !fp.push(chunk) {
                            return;
                        }
                        sent += chunk.len();
                        let target = Duration::from_secs_f64(sent as f64 / 1_200_000.0);
                        if let Some(rem) = target.checked_sub(t0.elapsed()) {
                            std::thread::sleep(rem);
                        }
                    }
                    fp.close();
                });
                hwnds.push(h);
                players.push(p);
                pipes.push(pipe);
                feeders.push(f);
            }
            // Wait 1.5s warmup for decoder + swapchain steady state, then sample for 5.0s
            std::thread::sleep(Duration::from_millis(1500));
            let f0: Vec<u64> = players.iter().map(|p| p.frames_presented()).collect();
            println!("LIVE_CASE_START:{label}:pid={}", std::process::id());
            let _ = std::io::stdout().flush();
            std::thread::sleep(Duration::from_secs(5));
            let f1: Vec<u64> = players.iter().map(|p| p.frames_presented()).collect();
            let fps: Vec<f64> = f0
                .iter()
                .zip(f1.iter())
                .map(|(a, b)| (b.saturating_sub(*a)) as f64 / 5.0)
                .collect();
            println!("LIVE_CASE_END:{label}:frames={f1:?}:fps={fps:.1?}");
            let _ = std::io::stdout().flush();
            for p in &mut players {
                p.stop();
            }
            for pipe in &pipes {
                pipe.close();
            }
            for f in feeders {
                let _ = f.join();
            }
            for h in hwnds {
                unsafe {
                    let _ = DestroyWindow(h);
                }
            }
        };
        run_case(1, "1x1080p60");
        std::thread::sleep(Duration::from_secs(1));
        run_case(2, "2x1080p60");
    }

    #[test]
    #[ignore = "requires MOLTO_TEST_TS capture file"]
    fn native_aac_and_wasapi_decodes_real_twitch_audio() {
        let bytes = load_test_ts().expect("set MOLTO_TEST_TS to a 1080p60 .ts capture file");
        let mut demux = TsDemuxer::new();
        let mut all_pkts = Vec::new();
        demux.push_bytes(&bytes, &mut all_pkts);
        let aud_pkts: Vec<AudioEsPkt> = all_pkts
            .into_iter()
            .filter_map(|p| match p {
                DemuxPacket::Audio {
                    pts_us,
                    sample_rate,
                    channels,
                    data,
                } => Some(AudioEsPkt {
                    pts_us,
                    sample_rate,
                    channels,
                    data,
                }),
                _ => None,
            })
            .collect();
        assert!(!aud_pkts.is_empty(), "no audio packets demuxed");

        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            ensure_native_ready().unwrap();
            let _ = WasapiOut::new();
            let mft: IMFTransform =
                CoCreateInstance(&CLSID_CMS_AAC_DEC_MFT, None, CLSCTX_INPROC_SERVER).unwrap();
            let first = &aud_pkts[0];
            let (out_sr, out_ch, bsz) =
                configure_aac_mft(&mft, first.sample_rate, first.channels).unwrap();
            assert_eq!((out_sr, out_ch), (48_000, 2));
            let mut in_s = ReusableMfSample::new(8192).unwrap();
            let out_s = ReusableMfSample::new(bsz).unwrap();
            let mut decoded_frames = 0usize;
            let mut nonzero_samples = 0usize;
            let mut last_err = String::new();
            for ap in aud_pkts.iter().take(40) {
                let in_ref = in_s.fill_from_slice(&ap.data, ap.pts_us * 10).unwrap();
                if let Err(e) = mft.ProcessInput(0, in_ref, 0) {
                    last_err = format!("ProcessInput: {e:?}");
                    continue;
                }
                loop {
                    out_s.reset_for_output();
                    let mut ob = [MFT_OUTPUT_DATA_BUFFER {
                        dwStreamID: 0,
                        pSample: ManuallyDrop::new(Some(out_s.sample.clone())),
                        dwStatus: 0,
                        pEvents: ManuallyDrop::new(None),
                    }];
                    let mut st = 0u32;
                    let res = mft.ProcessOutput(0, &mut ob, &mut st);
                    let [ob0] = ob;
                    let got = ManuallyDrop::into_inner(ob0.pSample);
                    let _ev = ManuallyDrop::into_inner(ob0.pEvents);
                    match res {
                        Ok(()) => {
                            if let Some(s) = got {
                                if let Ok(mb) = s.ConvertToContiguousBuffer() {
                                    let mut p = std::ptr::null_mut();
                                    let mut len = 0u32;
                                    if mb.Lock(&mut p, None, Some(&mut len)).is_ok() {
                                        let fl = std::slice::from_raw_parts(
                                            p as *const f32,
                                            (len as usize) / 4,
                                        );
                                        nonzero_samples +=
                                            fl.iter().filter(|&&v| v.abs() > 1e-6).count();
                                        decoded_frames += 1;
                                        let _ = mb.Unlock();
                                    }
                                }
                            }
                        }
                        Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                            if let Ok((sr, ch, _)) = select_aac_float_output(&mft, out_sr, out_ch) {
                                let _ = (sr, ch);
                            } else {
                                break;
                            }
                        }
                        Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                        Err(e) => {
                            last_err = format!("ProcessOutput: {e:?}");
                            break;
                        }
                    }
                }
            }
            assert!(decoded_frames >= 20, "expected >=20 decoded AAC frames, got {decoded_frames}, last_err={last_err}");
            assert!(nonzero_samples >= 1000, "expected audible nonzero PCM samples, got {nonzero_samples}");
        }
    }
}
