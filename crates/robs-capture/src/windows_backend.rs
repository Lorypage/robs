//! Native Windows display, window, and audio capture backend.
//!
//! This module implements [`CaptureBackend`] and [`CaptureEnumerator`] on Windows
//! using Win32 GDI/User32 APIs (`windows` crate) for display and window capture and
//! `cpal` (WASAPI) for microphone input and desktop audio loopback capture:
//!
//! - **Display enumeration & capture** ([`WinGdiDisplaySession`]): enumerates physical
//!   monitors via `EnumDisplayMonitors` + `GetMonitorInfoW` (`MONITORINFOEXW`) and
//!   `EnumDisplayDevicesW` (`EDD_GET_DEVICE_INTERFACE_NAME`) so targets match by GDI
//!   device name (`\\.\DISPLAY1`), OBS PnP `monitor_id` (`\\?\DISPLAY#...`), or 0-based
//!   monitor index (`"0"`, `"1"`), falling back cleanly to the primary display if an old
//!   PnP monitor is disconnected. Captures frames with a top-down 32-bit `CreateDIBSection`
//!   + `BitBlt` (`SRCCOPY | CAPTUREBLT`) plus optional live cursor compositing via
//!   `GetCursorInfo` + `DrawIconEx`.
//! - **Window & game capture** ([`WinWindowSession`]): enumerates visible top-level
//!   windows encoded in OBS `title:class:exe` format, matches targets via
//!   [`crate::window_match::find_best_window`], supports OBS Game Capture `"any_fullscreen"`
//!   mode by automatically hooking the active foreground fullscreen non-desktop window,
//!   re-hooks when a target window closes or reopens, reports
//!   [`CaptureStatus::WaitingForTarget`] while minimized or absent, and captures natively
//!   via **Windows Graphics Capture (WGC)** backed by D3D11 (zero `WM_PRINT` / swapchain
//!   stalls), falling back to `PrintWindow(..., PW_RENDERFULLCONTENT)` / `BitBlt` only when
//!   WGC is unavailable for a given window.
//! - **Audio enumeration & capture** ([`CpalAudioSession`]): enumerates input and
//!   output endpoints via `cpal::default_host()` (marking system defaults), resolves
//!   migrated OBS Windows MMDevice endpoint GUIDs (`{0.0.0.*}` / `{0.0.1.*}`) via Core
//!   Audio `IMMDeviceEnumerator` and Windows Registry lookup with graceful default-device
//!   fallback, supports Windows 10 20348+ per-process WASAPI loopback
//!   (`AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`) with automatic WASAPI loopback
//!   fallback for `process_audio_capture` and `game_capture` audio, and streams planar
//!   `f32` [`CapturedAudioChunk`]s through a bounded queue owned by a dedicated worker
//!   thread so COM/WASAPI lifecycle stays thread-affine and [`AudioCaptureSession`]
//!   remains `Send`.
//!
//! All Win32 GDI and kernel handles are owned by RAII wrappers that release every
//! resource deterministically on [`Drop`].

#![cfg(target_os = "windows")]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::mem::{ManuallyDrop, size_of};
use std::sync::Arc;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream, StreamConfig};
use parking_lot::{Condvar, Mutex};
use robs_core::types::{ColorRange, ColorSpace, SpeakerLayout};
use tracing::{debug, warn};
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, HMODULE, HWND, LPARAM, POINT, RECT, RPC_E_CHANGED_MODE, WAIT_OBJECT_0,
};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_10_0,
    D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter,
    IDXGIDevice, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, ClientToScreen, CreateCompatibleDC,
    CreateDIBSection, DIB_RGB_COLORS, DISPLAY_DEVICE_ACTIVE, DISPLAY_DEVICE_STATE_FLAGS,
    DISPLAY_DEVICEW, DeleteDC, DeleteObject, EnumDisplayDevicesW, EnumDisplayMonitors, GetDC,
    GetMonitorInfoW, HBITMAP, HDC, HGDIOBJ, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MONITORINFOEXW, MonitorFromWindow, ROP_CODE, ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
    AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
    ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
    IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
    WAVEFORMATEX,
};
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0, PropVariantClear,
};
use windows::Win32::System::Com::{
    BLOB, CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
    IAgileObject, IAgileObject_Impl, STGM_READ,
};
use windows::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ, RegGetValueW,
};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentThread, OpenProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW, SetEvent, SetThreadPriority,
    THREAD_PRIORITY_HIGHEST, WaitForSingleObject,
};
use windows::Win32::System::Variant::{VT_BLOB, VT_LPWSTR};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, DI_NORMAL, DrawIconEx, EDD_GET_DEVICE_INTERFACE_NAME, EnumWindows,
    GetClassNameW, GetClientRect, GetCursorInfo, GetForegroundWindow, GetIconInfo, GetWindowRect,
    GetWindowTextW, GetWindowThreadProcessId, HICON, ICONINFO, IsIconic, IsWindow, IsWindowVisible,
    MONITORINFOF_PRIMARY, PW_RENDERFULLCONTENT,
};
use windows::core::{BOOL, HRESULT, IUnknown, Interface, PCWSTR, PWSTR, Ref, factory, implement};

use crate::error::{CaptureError, CaptureResult};
use crate::traits::{
    AudioCaptureConfig, AudioCaptureSession, AudioCaptureTarget, CameraCaptureConfig,
    CaptureBackend, CaptureEnumerator, CaptureKind, CapturePixelFormat, CaptureStatus,
    CaptureTarget, CaptureTargetId, CapturedAudioChunk, CapturedVideoFrame, CursorOverlay,
    DisplayCaptureConfig, TargetMetadata, VideoCaptureSession, WindowCaptureConfig,
    WindowMatchPriority,
};
use crate::window_match::{WindowCandidate, decode_window_id, encode_window_id, find_best_window};

/// `PrintWindow` flag limiting capture to the window's inner client area.
const PW_CLIENTONLY: u32 = 1;

/// Prefix applied to enumerated WASAPI audio input device IDs.
const AUDIO_INPUT_PREFIX: &str = "wasapi:in:";

/// Prefix applied to enumerated WASAPI audio output (loopback) device IDs.
const AUDIO_OUTPUT_PREFIX: &str = "wasapi:out:";

/// Special window target ID used by OBS Game Capture in "Capture any fullscreen application" mode.
const ANY_FULLSCREEN_TARGET_ID: &str = "any_fullscreen";

/// `WAVEFORMATEX::wFormatTag` value for 32-bit IEEE floating-point PCM (`WAVE_FORMAT_IEEE_FLOAT`).
const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 3;

/// Default sample rate (Hz) used when initializing Windows 10 20348+ per-process WASAPI loopback.
const PROCESS_LOOPBACK_SAMPLE_RATE: u32 = 48_000;

/// Default channel count (stereo) used for per-process WASAPI loopback.
const PROCESS_LOOPBACK_CHANNELS: u16 = 2;

/// Maximum number of planar audio chunks retained in a [`CpalAudioSession`] queue
/// before oldest chunks are dropped to bound memory usage.
const MAX_QUEUED_AUDIO_CHUNKS: usize = 64;

/// Epsilon below which planar `f32` audio samples are considered silent.
const SILENCE_THRESHOLD: f32 = 1e-7;

#[link(name = "user32")]
unsafe extern "system" {
    /// Captures a visual window into a target GDI device context.
    ///
    /// Linked directly from `user32.dll` because `windows` exposes `PrintWindow` under
    /// `Win32_Storage_Xps` while ROBS only activates GDI + User32 features.
    fn PrintWindow(hwnd: *mut c_void, hdc_blt: *mut c_void, n_flags: u32) -> i32;
}

#[link(name = "dwmapi")]
unsafe extern "system" {
    /// Queries DWM window attributes such as `DWMWA_EXTENDED_FRAME_BOUNDS` (`9`), which
    /// matches the exact outer bounds captured by Windows Graphics Capture (`WGC`).
    fn DwmGetWindowAttribute(
        hwnd: *mut c_void,
        dw_attribute: u32,
        pv_attribute: *mut c_void,
        cb_attribute: u32,
    ) -> i32;
}

// ---------------------------------------------------------------------------
// RAII Win32 handle guards
// ---------------------------------------------------------------------------

/// RAII guard for a Win32 kernel `HANDLE` (process or event) closed via `CloseHandle`.
struct OwnedKernelHandle(HANDLE);

impl Drop for OwnedKernelHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: Handle was returned by a Win32 handle-creating API and is owned exclusively.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

/// RAII guard for COM apartment initialization on the current thread.
///
/// Calls `CoUninitialize` on [`Drop`] only if this guard's `CoInitializeEx` call succeeded
/// (never when COM was already initialized in another apartment mode via `RPC_E_CHANGED_MODE`).
struct ComInitGuard {
    should_uninit: bool,
}

impl ComInitGuard {
    /// Initializes COM in multithreaded mode (`COINIT_MULTITHREADED`) if not already initialized.
    fn init_mta() -> Result<Self, HRESULT> {
        // SAFETY: `CoInitializeEx` is safe to invoke on any thread.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(hr)
        }
    }
}

impl Drop for ComInitGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: Matches our own successful `CoInitializeEx` call on the same thread.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

/// Ensures COM/WinRT multithreaded apartment initialization on the current thread for the
/// lifetime of the thread, cleanly calling `CoUninitialize` on thread exit only when this
/// thread initiated COM via [`ComInitGuard::init_mta`].
fn ensure_thread_com_mta() {
    thread_local! {
        static THREAD_COM_MTA: Option<ComInitGuard> = ComInitGuard::init_mta().ok();
    }
    THREAD_COM_MTA.with(|_| {});
}

/// RAII guard for a Win32 screen or window `HDC` acquired via `GetDC`.
struct OwnedScreenDc {
    hwnd: Option<HWND>,
    hdc: HDC,
}

impl OwnedScreenDc {
    /// Acquires the desktop screen device context (`GetDC(None)`).
    fn desktop() -> CaptureResult<Self> {
        Self::for_window(None)
    }

    /// Acquires the device context for `hwnd` (or the entire desktop if `None`).
    fn for_window(hwnd: Option<HWND>) -> CaptureResult<Self> {
        // SAFETY: `GetDC` is safe to invoke with `None` or a valid `HWND`.
        let hdc = unsafe { GetDC(hwnd) };
        if hdc.is_invalid() {
            return Err(CaptureError::Platform(
                "GetDC returned a null device context".into(),
            ));
        }
        Ok(Self { hwnd, hdc })
    }
}

impl Drop for OwnedScreenDc {
    fn drop(&mut self) {
        if !self.hdc.is_invalid() {
            // SAFETY: `self.hdc` was returned by `GetDC(self.hwnd)` and has not been released.
            unsafe {
                let _ = ReleaseDC(self.hwnd, self.hdc);
            }
        }
    }
}

// SAFETY: `OwnedScreenDc` exclusively owns a process-wide GDI device context handle
// acquired from `GetDC` and is only accessed via `&mut self` inside a `VideoCaptureSession`.
unsafe impl Send for OwnedScreenDc {}

/// RAII guard for a memory `HDC` created via `CreateCompatibleDC`.
struct OwnedCompatDc(HDC);

impl OwnedCompatDc {
    /// Creates a memory device context compatible with `reference_dc`.
    fn new(reference_dc: HDC) -> CaptureResult<Self> {
        // SAFETY: `reference_dc` is a valid screen/window DC.
        let mem_dc = unsafe { CreateCompatibleDC(Some(reference_dc)) };
        if mem_dc.is_invalid() {
            return Err(CaptureError::Platform(
                "CreateCompatibleDC returned a null device context".into(),
            ));
        }
        Ok(Self(mem_dc))
    }
}

impl Drop for OwnedCompatDc {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` was created by `CreateCompatibleDC` and is owned exclusively.
            unsafe {
                let _ = DeleteDC(self.0);
            }
        }
    }
}

/// RAII guard for `ICONINFO` bitmap handles allocated by `GetIconInfo`.
struct OwnedIconBitmaps(ICONINFO);

impl Drop for OwnedIconBitmaps {
    fn drop(&mut self) {
        // SAFETY: `GetIconInfo` creates copies of `hbmMask` and `hbmColor` that the caller
        // must destroy with `DeleteObject` when non-null.
        unsafe {
            if !self.0.hbmMask.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(self.0.hbmMask.0));
            }
            if !self.0.hbmColor.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(self.0.hbmColor.0));
            }
        }
    }
}

/// RAII owner for a 32-bit top-down BGRA DIB section selected into a memory `HDC`.
///
/// On [`Drop`], the previous GDI object is restored into `mem_dc` before calling
/// `DeleteObject` on the DIB bitmap and `DeleteDC` on `mem_dc`, preventing GDI leaks.
struct OwnedDibSurface {
    mem_dc: OwnedCompatDc,
    bitmap: HBITMAP,
    old_obj: HGDIOBJ,
    bits: *mut u8,
    width: u32,
    height: u32,
}

impl OwnedDibSurface {
    /// Allocates a top-down 32-bit `BI_RGB` (BGRA8) DIB section compatible with `reference_dc`.
    fn new(reference_dc: HDC, width: u32, height: u32) -> CaptureResult<Self> {
        if width == 0 || height == 0 {
            return Err(CaptureError::InvalidConfig(format!(
                "capture surface dimensions must be non-zero, got {width}x{height}"
            )));
        }

        let mem_dc = OwnedCompatDc::new(reference_dc)?;

        let mut bmi = BITMAPINFO::default();
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: i32::try_from(width).map_err(|_| {
                CaptureError::InvalidConfig(format!("capture width exceeds i32::MAX: {width}"))
            })?,
            // Negative height selects a top-down DIB origin at the upper-left corner.
            biHeight: -i32::try_from(height).map_err(|_| {
                CaptureError::InvalidConfig(format!("capture height exceeds i32::MAX: {height}"))
            })?,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        };

        let mut raw_bits: *mut c_void = std::ptr::null_mut();
        // SAFETY: `bmi` is fully initialized and `raw_bits` receives the DIB pixel buffer pointer.
        let bitmap = unsafe {
            CreateDIBSection(
                Some(mem_dc.0),
                &bmi,
                DIB_RGB_COLORS,
                &mut raw_bits,
                None,
                0,
            )
        }
        .map_err(|err| CaptureError::Platform(format!("CreateDIBSection failed: {err}")))?;

        if bitmap.is_invalid() || raw_bits.is_null() {
            if !bitmap.is_invalid() {
                // SAFETY: `bitmap` is valid and not selected into any DC yet.
                unsafe {
                    let _ = DeleteObject(HGDIOBJ(bitmap.0));
                }
            }
            return Err(CaptureError::Platform(
                "CreateDIBSection returned a null bitmap or pixel buffer".into(),
            ));
        }

        // SAFETY: `mem_dc.0` and `bitmap` are both valid GDI handles.
        let old_obj = unsafe { SelectObject(mem_dc.0, HGDIOBJ(bitmap.0)) };
        if old_obj.is_invalid() {
            // SAFETY: Selection failed; `bitmap` is not selected and must be deleted.
            unsafe {
                let _ = DeleteObject(HGDIOBJ(bitmap.0));
            }
            return Err(CaptureError::Platform(
                "SelectObject failed for DIB surface".into(),
            ));
        }

        Ok(Self {
            mem_dc,
            bitmap,
            old_obj,
            bits: raw_bits.cast::<u8>(),
            width,
            height,
        })
    }

    /// Returns the underlying memory device context handle.
    #[inline]
    fn mem_dc(&self) -> HDC {
        self.mem_dc.0
    }

    /// Returns the surface dimensions in pixels.
    #[inline]
    fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Returns a read-only view of the raw 32-bit BGRA pixel buffer (`width * height * 4` bytes).
    fn as_bgra_slice(&self) -> &[u8] {
        let len = (self.width as usize)
            .saturating_mul(self.height as usize)
            .saturating_mul(4);
        // SAFETY: `CreateDIBSection` allocated `width * height * 4` contiguous bytes owned by
        // `self.bitmap`, which remains alive for the full lifetime of `&self`.
        unsafe { std::slice::from_raw_parts(self.bits, len) }
    }
}

impl Drop for OwnedDibSurface {
    fn drop(&mut self) {
        // SAFETY: Restore the original GDI bitmap before deleting `self.bitmap` so GDI does
        // not refuse or leak the bitmap; `self.mem_dc` drops immediately afterward.
        unsafe {
            if !self.mem_dc.0.is_invalid() && !self.old_obj.is_invalid() {
                let _ = SelectObject(self.mem_dc.0, self.old_obj);
            }
            if !self.bitmap.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
            }
        }
    }
}

// SAFETY: `OwnedDibSurface` exclusively owns its memory DC, DIB section bitmap, and backing
// pixel allocation. It is never shared concurrently (`!Sync`) and is only accessed via `&mut self`.
unsafe impl Send for OwnedDibSurface {}

// ---------------------------------------------------------------------------
// Pixel, string, cursor, and audio conversion helpers
// ---------------------------------------------------------------------------

/// Converts a NUL-terminated UTF-16 buffer into a Rust [`String`].
fn wide_z_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// Encodes a Rust string slice as a NUL-terminated UTF-16 vector for Win32 `PCWSTR` APIs.
fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Converts packed 32-bit `BGRA8` pixels into packed opaque `RGBA8` (`alpha = 255`).
#[cfg(test)]
fn bgra_to_opaque_rgba8(bgra: &[u8]) -> Vec<u8> {
    let mut rgba = Vec::with_capacity(bgra.len());
    for px in bgra.chunks_exact(4) {
        rgba.push(px[2]);
        rgba.push(px[1]);
        rgba.push(px[0]);
        rgba.push(255);
    }
    rgba
}

/// Converts row-pitched 32-bit `BGRA8` pixels (for example from a mapped D3D11 staging texture)
/// into tightly packed opaque `RGBA8` (`alpha = 255`).
///
/// Returns an empty vector if `width == 0`, `height == 0`, or `row_pitch < width * 4`.
#[cfg(test)]
fn bgra_pitched_to_opaque_rgba8(
    src: &[u8],
    width: u32,
    height: u32,
    row_pitch: usize,
) -> Vec<u8> {
    bgra_pitched_subrect_to_opaque_rgba8(src, 0, 0, width, height, row_pitch)
}

/// Copies tightly packed 32-bit `BGRA8` rows out of a row-pitched mapped D3D11 staging
/// texture into `dst` (reusing its existing allocation to avoid per-frame `VirtualAlloc`
/// overhead at 240+ FPS, and avoiding CPU BGRA->RGBA channel swizzling because `wgpu`
/// samples `Bgra8UnormSrgb` natively on the GPU).
///
/// Avoids zero-filling `dst` before overwriting by reserving capacity and using
/// `extend_from_slice` when `dst.len() != total_bytes`.
fn copy_pitched_bgra_into(
    src: &[u8],
    width: u32,
    height: u32,
    row_pitch: usize,
    dst: &mut Vec<u8>,
) -> bool {
    let w = width as usize;
    let h = height as usize;
    let row_bytes = w.saturating_mul(4);
    if w == 0 || h == 0 || row_pitch < row_bytes {
        dst.clear();
        return false;
    }
    let total_bytes = row_bytes.saturating_mul(h);

    if row_pitch == row_bytes {
        if src.len() < total_bytes {
            dst.clear();
            return false;
        }
        if dst.len() == total_bytes {
            dst.copy_from_slice(&src[..total_bytes]);
        } else {
            dst.clear();
            dst.reserve(total_bytes);
            dst.extend_from_slice(&src[..total_bytes]);
        }
        return true;
    }

    let required_src = (h - 1).saturating_mul(row_pitch).saturating_add(row_bytes);
    if src.len() < required_src {
        dst.clear();
        return false;
    }

    if dst.len() == total_bytes {
        for y in 0..h {
            let src_start = y * row_pitch;
            let dst_start = y * row_bytes;
            dst[dst_start..dst_start + row_bytes]
                .copy_from_slice(&src[src_start..src_start + row_bytes]);
        }
    } else {
        dst.clear();
        dst.reserve(total_bytes);
        for y in 0..h {
            let src_start = y * row_pitch;
            dst.extend_from_slice(&src[src_start..src_start + row_bytes]);
        }
    }
    true
}

/// Converts a sub-rectangle `(crop_x, crop_y, width, height)` inside a row-pitched BGRA8
/// buffer into tightly packed opaque `RGBA8` (`alpha = 255`), avoiding extra copies when
/// cropping WGC window frames to their client area.
#[cfg(test)]
fn bgra_pitched_subrect_to_opaque_rgba8(
    src: &[u8],
    crop_x: u32,
    crop_y: u32,
    width: u32,
    height: u32,
    row_pitch: usize,
) -> Vec<u8> {
    let cx = crop_x as usize;
    let cy = crop_y as usize;
    let w = width as usize;
    let h = height as usize;
    let x_offset_bytes = cx.saturating_mul(4);
    let row_bytes = w.saturating_mul(4);
    if w == 0 || h == 0 || row_pitch < x_offset_bytes.saturating_add(row_bytes) {
        return Vec::new();
    }

    let total_bytes = row_bytes.saturating_mul(h);
    let mut rgba = vec![0u8; total_bytes];

    for y in 0..h {
        let src_start = cy
            .saturating_add(y)
            .saturating_mul(row_pitch)
            .saturating_add(x_offset_bytes);
        let Some(src_row) = src.get(src_start..src_start + row_bytes) else {
            break;
        };
        let dst_start = y * row_bytes;
        let dst_row = &mut rgba[dst_start..dst_start + row_bytes];
        for (s, d) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = 255;
        }
    }

    rgba
}

/// Computes the client-area crop sub-rectangle `(x, y, w, h)` inside a WGC frame of size
/// `(frame_w, frame_h)` for `hwnd`, removing the Windows title bar and frame border just
/// like OBS's client-area capture.
fn wgc_client_area_subrect(
    hwnd: HWND,
    frame_w: u32,
    frame_h: u32,
) -> Option<(u32, u32, u32, u32)> {
    const DWMWA_EXTENDED_FRAME_BOUNDS: u32 = 9;

    let mut outer = RECT::default();
    // SAFETY: `outer` is valid stack storage for a `RECT`.
    let dwm_hr = unsafe {
        DwmGetWindowAttribute(
            hwnd.0,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut outer as *mut RECT).cast::<c_void>(),
            std::mem::size_of::<RECT>() as u32,
        )
    };
    if dwm_hr != 0 {
        // SAFETY: Fallback to `GetWindowRect` when DWM extended bounds are unavailable.
        if unsafe { GetWindowRect(hwnd, &mut outer) }.is_err() {
            return None;
        }
    }

    let mut client = RECT::default();
    // SAFETY: `client` is valid stack storage.
    if unsafe { GetClientRect(hwnd, &mut client) }.is_err() {
        return None;
    }
    let client_w = client.right.saturating_sub(client.left);
    let client_h = client.bottom.saturating_sub(client.top);
    if client_w <= 0 || client_h <= 0 {
        return None;
    }

    let mut client_origin = POINT { x: 0, y: 0 };
    // SAFETY: `client_origin` is valid stack storage.
    if !unsafe { ClientToScreen(hwnd, &mut client_origin) }.as_bool() {
        return None;
    }

    let left = (client_origin.x - outer.left).max(0) as u32;
    let top = (client_origin.y - outer.top).max(0) as u32;
    if left >= frame_w || top >= frame_h {
        return None;
    }
    let cw = (client_w as u32).min(frame_w - left);
    let ch = (client_h as u32).min(frame_h - top);
    if cw == 0 || ch == 0 {
        return None;
    }
    Some((left, top, cw, ch))
}

/// Queries the global pointer cursor and optionally composites it into `dst_dc`.
///
/// `origin_x` and `origin_y` specify the top-left screen coordinate corresponding to
/// `(0, 0)` of `dst_dc`, and `(width, height)` specify the surface bounds in pixels.
fn composite_cursor_if_visible(
    dst_dc: HDC,
    origin_x: i32,
    origin_y: i32,
    width: u32,
    height: u32,
) -> Option<CursorOverlay> {
    let mut ci = CURSORINFO {
        cbSize: size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };

    // SAFETY: `ci.cbSize` is initialized to `size_of::<CURSORINFO>()`.
    if unsafe { GetCursorInfo(&mut ci) }.is_err() {
        return None;
    }

    let showing = (ci.flags.0 & CURSOR_SHOWING.0) != 0 && !ci.hCursor.is_invalid();
    if !showing {
        return Some(CursorOverlay {
            visible: false,
            x: ci.ptScreenPos.x - origin_x,
            y: ci.ptScreenPos.y - origin_y,
            hotspot_x: 0,
            hotspot_y: 0,
        });
    }

    let hicon = HICON(ci.hCursor.0);
    let mut icon_info = ICONINFO::default();
    let (hotspot_x, hotspot_y) = if unsafe { GetIconInfo(hicon, &mut icon_info) }.is_ok() {
        let guard = OwnedIconBitmaps(icon_info);
        (guard.0.xHotspot as i32, guard.0.yHotspot as i32)
    } else {
        (0, 0)
    };

    let rel_x = ci.ptScreenPos.x - origin_x;
    let rel_y = ci.ptScreenPos.y - origin_y;
    let inside = rel_x >= 0 && rel_y >= 0 && rel_x < width as i32 && rel_y < height as i32;

    if inside {
        let draw_x = rel_x - hotspot_x;
        let draw_y = rel_y - hotspot_y;
        // SAFETY: `dst_dc` and `hicon` are valid handles for the duration of this call.
        let _ = unsafe { DrawIconEx(dst_dc, draw_x, draw_y, hicon, 0, 0, 0, None, DI_NORMAL) };
    }

    Some(CursorOverlay {
        visible: inside,
        x: rel_x,
        y: rel_y,
        hotspot_x,
        hotspot_y,
    })
}

/// Maps a raw device channel count to a [`SpeakerLayout`].
fn channels_to_speaker_layout(channels: usize) -> SpeakerLayout {
    match channels {
        1 => SpeakerLayout::Mono,
        2 => SpeakerLayout::Stereo,
        3 => SpeakerLayout::Surround2_1,
        4 => SpeakerLayout::Surround4_0,
        5 => SpeakerLayout::Surround4_1,
        6 => SpeakerLayout::Surround5_1,
        7.. => SpeakerLayout::Surround7_1,
        0 => SpeakerLayout::Stereo,
    }
}

/// Deinterleaves an audio sample slice into planar `f32` channels matching `layout.channels()`.
fn deinterleave_to_planar<T, F>(
    interleaved: &[T],
    input_channels: usize,
    layout: SpeakerLayout,
    to_f32: F,
) -> (Vec<Vec<f32>>, usize, bool)
where
    T: Copy,
    F: Fn(T) -> f32,
{
    let out_channels = layout.channels();
    if input_channels == 0 || interleaved.is_empty() {
        return (vec![Vec::new(); out_channels], 0, true);
    }

    let frames = interleaved.len() / input_channels;
    let mut planes = vec![vec![0.0_f32; frames]; out_channels];
    let copy_channels = input_channels.min(out_channels);
    let mut silent = true;

    for frame_idx in 0..frames {
        let base = frame_idx * input_channels;
        for (ch, plane) in planes.iter_mut().enumerate().take(copy_channels) {
            let sample = to_f32(interleaved[base + ch]);
            if sample.abs() >= SILENCE_THRESHOLD {
                silent = false;
            }
            plane[frame_idx] = sample;
        }
    }

    (planes, frames, silent)
}

// ---------------------------------------------------------------------------
// Monitor & Window Enumeration
// ---------------------------------------------------------------------------

/// Internal record describing an enumerated physical display monitor.
#[derive(Clone, Debug)]
struct EnumeratedDisplay {
    hmonitor: HMONITOR,
    id: String,
    device_name: String,
    /// Windows PnP device interface paths (e.g. `\\?\DISPLAY#TMX1561#...`) returned by
    /// `EnumDisplayDevicesW(..., EDD_GET_DEVICE_INTERFACE_NAME)`.
    monitor_ids: Vec<String>,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    is_primary: bool,
}

/// Queries Windows PnP monitor interface IDs (`\\?\DISPLAY#...`) attached to `sz_device`.
fn query_display_pnp_ids(sz_device: &[u16]) -> Vec<String> {
    if sz_device.first().copied().unwrap_or(0) == 0 {
        return Vec::new();
    }

    let mut active_ids = Vec::new();
    let mut inactive_ids = Vec::new();
    let mut dev_idx = 0u32;

    loop {
        let mut dd = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // SAFETY: `sz_device` is a NUL-terminated UTF-16 slice from `MONITORINFOEXW::szDevice`
        // and `dd.cb` is initialized to `size_of::<DISPLAY_DEVICEW>()`.
        let ok = unsafe {
            EnumDisplayDevicesW(
                PCWSTR(sz_device.as_ptr()),
                dev_idx,
                &mut dd,
                EDD_GET_DEVICE_INTERFACE_NAME,
            )
        };
        if !ok.as_bool() {
            break;
        }
        dev_idx = dev_idx.saturating_add(1);

        let pnp_id = wide_z_to_string(&dd.DeviceID);
        if pnp_id.is_empty() {
            continue;
        }
        let is_active = (dd.StateFlags & DISPLAY_DEVICE_ACTIVE) != DISPLAY_DEVICE_STATE_FLAGS(0);
        if is_active {
            if !active_ids.iter().any(|s: &String| s.eq_ignore_ascii_case(&pnp_id)) {
                active_ids.push(pnp_id);
            }
        } else if !inactive_ids
            .iter()
            .any(|s: &String| s.eq_ignore_ascii_case(&pnp_id))
        {
            inactive_ids.push(pnp_id);
        }
    }

    for id in inactive_ids {
        if !active_ids.iter().any(|s| s.eq_ignore_ascii_case(&id)) {
            active_ids.push(id);
        }
    }
    active_ids
}

/// Returns `true` if `raw` looks like a Windows PnP monitor device interface path saved by OBS
/// (for example `\\?\DISPLAY#TMX1561#4&25e05db5&0&UID8388688#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}`).
fn is_pnp_monitor_id(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.len() >= 12 && trimmed[..12].eq_ignore_ascii_case(r"\\?\DISPLAY#")
}

/// Extracts the hardware + instance prefix before the trailing `#{interface-guid}` suffix
/// of a Windows PnP monitor path so matching remains resilient across interface GUID variations.
fn pnp_monitor_prefix(raw: &str) -> &str {
    let trimmed = raw.trim();
    trimmed.split("#{").next().unwrap_or(trimmed)
}

/// Selects a display from `displays` matching `requested_id`.
///
/// Supports:
/// - Empty string or `"primary"` (case-insensitive) -> primary display (or first display).
/// - Win32 GDI device name (`\\.\DISPLAY1`, case-insensitive).
/// - OBS Windows PnP `monitor_id` (`\\?\DISPLAY#...`, exact or hardware+instance prefix match),
///   falling back cleanly to the primary display if the saved PnP monitor is disconnected.
/// - Legacy OBS 0-based monitor index (`"0"`, `"1"`, ...), falling back cleanly to the primary
///   display if that secondary monitor index is disconnected.
/// - Any other explicit unrecognized device path (e.g. `\\.\DISPLAY_NONEXISTENT_999`) returns
///   `None` so callers receive [`CaptureError::TargetNotFound`].
fn select_display<'a>(
    displays: &'a [EnumeratedDisplay],
    requested_id: &str,
) -> Option<&'a EnumeratedDisplay> {
    if displays.is_empty() {
        return None;
    }

    let primary = || displays.iter().find(|d| d.is_primary).or_else(|| displays.first());
    let req = requested_id.trim();

    if req.is_empty() || req.eq_ignore_ascii_case("primary") {
        return primary();
    }

    // 1. Exact or case-insensitive match against GDI `szDevice` / enumerated display ID.
    if let Some(found) = displays
        .iter()
        .find(|d| d.id.eq_ignore_ascii_case(req) || d.device_name.eq_ignore_ascii_case(req))
    {
        return Some(found);
    }

    // 2. Exact or case-insensitive match against Windows PnP `monitor_id` paths.
    if let Some(found) = displays
        .iter()
        .find(|d| d.monitor_ids.iter().any(|pnp| pnp.eq_ignore_ascii_case(req)))
    {
        return Some(found);
    }

    // 3. PnP hardware/instance prefix match, with graceful primary fallback if disconnected.
    if is_pnp_monitor_id(req) {
        let req_prefix = pnp_monitor_prefix(req);
        if let Some(found) = displays.iter().find(|d| {
            d.monitor_ids
                .iter()
                .any(|pnp| pnp_monitor_prefix(pnp).eq_ignore_ascii_case(req_prefix))
        }) {
            return Some(found);
        }
        debug!(
            requested = %req,
            "OBS PnP monitor_id is not currently connected; falling back to primary display"
        );
        return primary();
    }

    // 4. Legacy OBS 0-based monitor index ("0", "1", ...), with primary fallback if disconnected.
    if let Ok(index) = req.parse::<usize>() {
        if let Some(found) = displays.get(index) {
            return Some(found);
        }
        debug!(
            requested_index = index,
            available = displays.len(),
            "OBS monitor index out of range; falling back to primary display"
        );
        return primary();
    }

    None
}

/// Enumerates all physical displays via `EnumDisplayMonitors`, `GetMonitorInfoW`, and
/// `EnumDisplayDevicesW(..., EDD_GET_DEVICE_INTERFACE_NAME)`.
fn enumerate_displays() -> Vec<EnumeratedDisplay> {
    unsafe extern "system" fn monitor_enum_proc(
        hmonitor: HMONITOR,
        _hdc: HDC,
        _lprect: *mut RECT,
        dwdata: LPARAM,
    ) -> BOOL {
        let displays = unsafe { &mut *(dwdata.0 as *mut Vec<EnumeratedDisplay>) };

        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;

        // SAFETY: `MONITORINFOEXW` starts with `MONITORINFO` (`#[repr(C)]`) and `cbSize`
        // identifies the extended structure to `GetMonitorInfoW`.
        let ok = unsafe {
            GetMonitorInfoW(hmonitor, (&mut info as *mut MONITORINFOEXW).cast::<MONITORINFO>())
        };
        if !ok.as_bool() {
            return BOOL(1);
        }

        let rc = info.monitorInfo.rcMonitor;
        let width = rc.right.saturating_sub(rc.left).max(0) as u32;
        let height = rc.bottom.saturating_sub(rc.top).max(0) as u32;
        if width == 0 || height == 0 {
            return BOOL(1);
        }

        let is_primary = (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0;
        let device_name = wide_z_to_string(&info.szDevice);
        let monitor_ids = query_display_pnp_ids(&info.szDevice);
        let idx = displays.len();
        let id = if device_name.is_empty() {
            format!("display:{idx}")
        } else {
            device_name.clone()
        };

        displays.push(EnumeratedDisplay {
            hmonitor,
            id,
            device_name: if device_name.is_empty() {
                format!("Display {}", idx + 1)
            } else {
                device_name
            },
            monitor_ids,
            x: rc.left,
            y: rc.top,
            width,
            height,
            is_primary,
        });

        BOOL(1)
    }

    let mut displays = Vec::new();
    let ptr = (&mut displays as *mut Vec<EnumeratedDisplay>) as isize;
    // SAFETY: `ptr` points to `displays` on the stack for the synchronous duration of the call.
    let _ = unsafe { EnumDisplayMonitors(None, None, Some(monitor_enum_proc), LPARAM(ptr)) };
    displays
}

/// Internal record describing an enumerated live top-level desktop window.
#[derive(Clone, Debug)]
struct EnumeratedWindow {
    hwnd: HWND,
    candidate: WindowCandidate,
    is_minimized: bool,
}

/// Queries the executable basename (e.g. `"notepad.exe"`) for `pid`.
fn query_process_exe_name(pid: u32) -> String {
    if pid == 0 {
        return String::new();
    }

    // SAFETY: `OpenProcess` with `PROCESS_QUERY_LIMITED_INFORMATION` is safe for any PID;
    // elevated/protected processes simply fail with access denied.
    let Ok(handle) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
        return String::new();
    };
    let guard = OwnedKernelHandle(handle);

    let mut buf = vec![0u16; 1024];
    let mut len = buf.len() as u32;
    // SAFETY: `buf` is writable for `len` UTF-16 code units.
    if unsafe {
        QueryFullProcessImageNameW(
            guard.0,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    }
    .is_err()
    {
        return String::new();
    }

    let full_path = String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]);
    full_path
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(&full_path)
        .to_owned()
}

/// Enumerates visible top-level windows via `EnumWindows`.
fn enumerate_live_windows() -> Vec<EnumeratedWindow> {
    unsafe extern "system" fn window_enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let windows = unsafe { &mut *(lparam.0 as *mut Vec<EnumeratedWindow>) };

        // SAFETY: `hwnd` is supplied directly by `EnumWindows`.
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
            return BOOL(1);
        }

        // Check owning PID *before* `GetWindowTextW`: calling `GetWindowTextW` on a window
        // owned by the current process from a worker thread sends a synchronous `WM_GETTEXT`
        // message to the UI thread, which deadlocks whenever the UI thread is waiting on the
        // worker (e.g. during startup or thread join). ROBS also never captures its own windows.
        let mut pid: u32 = 0;
        // SAFETY: `pid` is a valid stack pointer.
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        if pid == 0 || pid == std::process::id() {
            return BOOL(1);
        }

        let mut title_buf = [0u16; 512];
        // SAFETY: `title_buf` is a valid mutable UTF-16 slice.
        let title_len = unsafe { GetWindowTextW(hwnd, &mut title_buf) };
        if title_len <= 0 {
            return BOOL(1);
        }
        let title = String::from_utf16_lossy(&title_buf[..(title_len as usize).min(title_buf.len())]);
        if title.trim().is_empty() {
            return BOOL(1);
        }

        let mut class_buf = [0u16; 256];
        // SAFETY: `class_buf` is a valid mutable UTF-16 slice.
        let class_len = unsafe { GetClassNameW(hwnd, &mut class_buf) };
        let class_name = if class_len > 0 {
            String::from_utf16_lossy(&class_buf[..(class_len as usize).min(class_buf.len())])
        } else {
            String::new()
        };

        let executable = query_process_exe_name(pid);
        // SAFETY: `hwnd` is a valid window handle.
        let is_minimized = unsafe { IsIconic(hwnd) }.as_bool();

        windows.push(EnumeratedWindow {
            hwnd,
            candidate: WindowCandidate {
                title,
                class_name,
                executable,
                pid,
            },
            is_minimized,
        });

        BOOL(1)
    }

    let mut windows = Vec::new();
    let ptr = (&mut windows as *mut Vec<EnumeratedWindow>) as isize;
    // SAFETY: `ptr` remains valid for the synchronous duration of `EnumWindows`.
    let _ = unsafe { EnumWindows(Some(window_enum_proc), LPARAM(ptr)) };
    windows
}

/// Resolves the best-matching live window handle using [`find_best_window`].
fn resolve_window_hwnd(
    target_title: &str,
    target_class: &str,
    target_exe: &str,
    priority: WindowMatchPriority,
) -> Option<(HWND, bool)> {
    let live = enumerate_live_windows();
    let candidates: Vec<WindowCandidate> = live.iter().map(|w| w.candidate.clone()).collect();
    let best = find_best_window(
        &candidates,
        target_title,
        target_class,
        target_exe,
        priority,
    )?;
    let idx = candidates.iter().position(|c| std::ptr::eq(c, best))?;
    Some((live[idx].hwnd, live[idx].is_minimized))
}

/// Returns `true` when `target_id` requests OBS Game Capture `"any_fullscreen"` mode.
fn is_any_fullscreen_target(target_id: &str) -> bool {
    target_id.trim().eq_ignore_ascii_case(ANY_FULLSCREEN_TARGET_ID)
}

/// Returns `true` if `class_name` belongs to the Windows desktop shell rather than a real
/// fullscreen application or game window (zero heap allocations).
#[cfg_attr(not(test), allow(dead_code))]
fn is_excluded_fullscreen_class(class_name: &str) -> bool {
    const EXCLUDED: &[&str] = &[
        "progman",
        "workerw",
        "shell_traywnd",
        "shell_secondarytraywnd",
        "dv2controlhost",
        "multitaskingviewframe",
    ];
    EXCLUDED
        .iter()
        .any(|pat| class_name.eq_ignore_ascii_case(pat))
}

/// Zero-allocation UTF-16 case-insensitive match against excluded Windows shell class names.
fn is_excluded_fullscreen_class_utf16(units: &[u16]) -> bool {
    const EXCLUDED: &[&[u8]] = &[
        b"progman",
        b"workerw",
        b"shell_traywnd",
        b"shell_secondarytraywnd",
        b"dv2controlhost",
        b"multitaskingviewframe",
    ];
    EXCLUDED.iter().any(|pat| {
        units.len() == pat.len()
            && units
                .iter()
                .zip(pat.iter())
                .all(|(&u, &b)| u <= 0x7F && (u as u8).to_ascii_lowercase() == b)
    })
}

/// Returns `true` if the window rectangle `(win_left..win_right, win_top..win_bottom)` covers
/// the entire monitor rectangle `(mon_left..mon_right, mon_top..mon_bottom)` within a 2-pixel
/// borderless-window tolerance.
fn rect_covers_monitor(
    win_left: i32,
    win_top: i32,
    win_right: i32,
    win_bottom: i32,
    mon_left: i32,
    mon_top: i32,
    mon_right: i32,
    mon_bottom: i32,
) -> bool {
    if win_right <= win_left || win_bottom <= win_top {
        return false;
    }
    if mon_right <= mon_left || mon_bottom <= mon_top {
        return false;
    }
    const TOLERANCE_PX: i32 = 2;
    win_left <= mon_left.saturating_add(TOLERANCE_PX)
        && win_top <= mon_top.saturating_add(TOLERANCE_PX)
        && win_right >= mon_right.saturating_sub(TOLERANCE_PX)
        && win_bottom >= mon_bottom.saturating_sub(TOLERANCE_PX)
}

/// Checks whether `hwnd` is a valid, visible, non-minimized fullscreen application window
/// covering its monitor and excluding desktop shell windows and ROBS itself.
fn is_window_fullscreen_candidate(hwnd: HWND) -> bool {
    if hwnd.is_invalid() {
        return false;
    }
    // SAFETY: `IsWindow`, `IsWindowVisible`, and `IsIconic` safely inspect any `HWND`.
    let valid_visible = unsafe {
        IsWindow(Some(hwnd)).as_bool()
            && IsWindowVisible(hwnd).as_bool()
            && !IsIconic(hwnd).as_bool()
    };
    if !valid_visible {
        return false;
    }

    let mut pid: u32 = 0;
    // SAFETY: `pid` is a valid stack pointer.
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == 0 || pid == std::process::id() {
        return false;
    }

    let mut class_buf = [0u16; 256];
    // SAFETY: `class_buf` is a valid mutable UTF-16 slice.
    let class_len = unsafe { GetClassNameW(hwnd, &mut class_buf) };
    if class_len > 0 {
        let slice = &class_buf[..(class_len as usize).min(class_buf.len())];
        if is_excluded_fullscreen_class_utf16(slice) {
            return false;
        }
    }

    let mut win_rect = RECT::default();
    // SAFETY: `win_rect` is valid stack storage.
    if unsafe { GetWindowRect(hwnd, &mut win_rect) }.is_err() {
        return false;
    }

    // SAFETY: `MonitorFromWindow` safely resolves the monitor hosting `hwnd`.
    let hmonitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    if hmonitor.is_invalid() {
        return false;
    }

    let mut mon_info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `mon_info.cbSize` is initialized to `size_of::<MONITORINFO>()`.
    if !unsafe { GetMonitorInfoW(hmonitor, &mut mon_info) }.as_bool() {
        return false;
    }

    let rc_mon = mon_info.rcMonitor;
    rect_covers_monitor(
        win_rect.left,
        win_rect.top,
        win_rect.right,
        win_rect.bottom,
        rc_mon.left,
        rc_mon.top,
        rc_mon.right,
        rc_mon.bottom,
    )
}

/// Returns the current foreground window handle if it is a fullscreen non-desktop, non-ROBS window.
fn resolve_foreground_fullscreen_hwnd() -> Option<HWND> {
    // SAFETY: `GetForegroundWindow` is always safe to call.
    let fg = unsafe { GetForegroundWindow() };
    if is_window_fullscreen_candidate(fg) {
        Some(fg)
    } else {
        None
    }
}

/// Resolves the live OS process ID (`pid`) for a per-process audio target.
///
/// Supports `"any_fullscreen"` (resolving the foreground fullscreen game's PID), OBS encoded
/// `title:class:exe` identifiers, and plain executable/title names.
fn resolve_process_audio_pid(target_id: &str, priority: WindowMatchPriority) -> Option<u32> {
    let trimmed = target_id.trim();
    if trimmed.is_empty() {
        return None;
    }

    if is_any_fullscreen_target(trimmed) {
        let hwnd = resolve_foreground_fullscreen_hwnd()?;
        let mut pid: u32 = 0;
        // SAFETY: `pid` is valid stack storage.
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        return (pid != 0).then_some(pid);
    }

    let live = enumerate_live_windows();
    if live.is_empty() {
        return None;
    }
    let candidates: Vec<WindowCandidate> = live.iter().map(|w| w.candidate.clone()).collect();

    if let Some((title, class_name, executable)) = decode_window_id(trimmed) {
        if let Some(best) = find_best_window(&candidates, &title, &class_name, &executable, priority)
            && best.pid != 0
        {
            return Some(best.pid);
        }
        if !executable.is_empty()
            && let Some(found) = candidates
                .iter()
                .find(|c| c.executable.eq_ignore_ascii_case(&executable) && c.pid != 0)
        {
            return Some(found.pid);
        }
        return None;
    }

    // Plain executable name or window title fallback.
    if let Some(found) = candidates.iter().find(|c| {
        c.pid != 0
            && (c.executable.eq_ignore_ascii_case(trimmed) || c.title.eq_ignore_ascii_case(trimmed))
    }) {
        return Some(found.pid);
    }

    find_best_window(&candidates, trimmed, "", trimmed, priority)
        .and_then(|best| (best.pid != 0).then_some(best.pid))
}

// ---------------------------------------------------------------------------
// Audio Enumeration
// ---------------------------------------------------------------------------

/// Enumerates real audio input or output devices via `cpal::default_host()`.
fn enumerate_audio_devices(is_loopback: bool) -> Vec<CaptureTarget> {
    let host = cpal::default_host();
    let default_name = if is_loopback {
        host.default_output_device()
            .and_then(|dev| dev.name().ok())
    } else {
        host.default_input_device().and_then(|dev| dev.name().ok())
    };

    let devices_iter = if is_loopback {
        host.output_devices()
    } else {
        host.input_devices()
    };

    let Ok(devices) = devices_iter else {
        return Vec::new();
    };

    let prefix = if is_loopback {
        AUDIO_OUTPUT_PREFIX
    } else {
        AUDIO_INPUT_PREFIX
    };
    let kind = if is_loopback {
        CaptureKind::AudioOutput
    } else {
        CaptureKind::AudioInput
    };

    let mut targets = Vec::new();
    for dev in devices {
        let Ok(name) = dev.name() else {
            continue;
        };
        let is_default = default_name.as_deref() == Some(name.as_str());
        let (sample_rate, channels) = if is_loopback {
            dev.default_output_config()
                .map(|cfg| (cfg.sample_rate().0, cfg.channels()))
                .unwrap_or((48_000, 2))
        } else {
            dev.default_input_config()
                .map(|cfg| (cfg.sample_rate().0, cfg.channels()))
                .unwrap_or((48_000, 2))
        };

        targets.push(CaptureTarget {
            id: CaptureTargetId::new(format!("{prefix}{name}")),
            display_name: name,
            kind,
            metadata: TargetMetadata::AudioDevice {
                is_default,
                sample_rate,
                channels,
                is_loopback,
            },
        });
    }

    targets
}

// ---------------------------------------------------------------------------
// WindowsCaptureBackend & WindowsEnumerator
// ---------------------------------------------------------------------------

/// Target enumerator backed by native Win32 GDI/User32 and `cpal` (WASAPI) APIs.
#[derive(Clone, Debug, Default)]
pub struct WindowsEnumerator;

impl CaptureEnumerator for WindowsEnumerator {
    fn list_targets(&self, kind: CaptureKind) -> CaptureResult<Vec<CaptureTarget>> {
        let targets = match kind {
            CaptureKind::Display => enumerate_displays()
                .into_iter()
                .map(|disp| {
                    let suffix = if disp.is_primary { ", Primary" } else { "" };
                    CaptureTarget {
                        id: CaptureTargetId::new(disp.id),
                        display_name: format!(
                            "{} ({}x{}{})",
                            disp.device_name, disp.width, disp.height, suffix
                        ),
                        kind: CaptureKind::Display,
                        metadata: TargetMetadata::Display {
                            width: disp.width,
                            height: disp.height,
                            x: disp.x,
                            y: disp.y,
                            is_primary: disp.is_primary,
                            hdr_capable: false,
                        },
                    }
                })
                .collect(),
            CaptureKind::Window | CaptureKind::ProcessAudio => enumerate_live_windows()
                .into_iter()
                .map(|win| {
                    let encoded = encode_window_id(
                        &win.candidate.title,
                        &win.candidate.class_name,
                        &win.candidate.executable,
                    );
                    let display_name = if win.candidate.executable.is_empty() {
                        win.candidate.title.clone()
                    } else {
                        format!("[{}]: {}", win.candidate.executable, win.candidate.title)
                    };
                    CaptureTarget {
                        id: CaptureTargetId::new(encoded),
                        display_name,
                        kind,
                        metadata: TargetMetadata::Window {
                            title: win.candidate.title,
                            class_name: win.candidate.class_name,
                            executable: win.candidate.executable,
                            pid: win.candidate.pid,
                            is_minimized: win.is_minimized,
                        },
                    }
                })
                .collect(),
            CaptureKind::Camera => Vec::new(),
            CaptureKind::AudioInput => enumerate_audio_devices(false),
            CaptureKind::AudioOutput => enumerate_audio_devices(true),
        };

        Ok(targets)
    }
}

/// Native Windows capture backend implementing [`CaptureBackend`].
///
/// Uses Windows Graphics Capture (WGC) via D3D11 for smooth, non-stalling window and game
/// capture (with automatic `PrintWindow` / `BitBlt` fallback), Win32 GDI `BitBlt` for
/// display capture, and `cpal` / native WASAPI for audio input, desktop loopback, and
/// per-process audio capture.
#[derive(Clone, Debug, Default)]
pub struct WindowsCaptureBackend {
    enumerator: WindowsEnumerator,
}

impl WindowsCaptureBackend {
    /// Creates a new [`WindowsCaptureBackend`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl CaptureBackend for WindowsCaptureBackend {
    fn name(&self) -> &'static str {
        "windows"
    }

    fn enumerator(&self) -> &dyn CaptureEnumerator {
        &self.enumerator
    }

    fn open_display(&self, cfg: DisplayCaptureConfig) -> CaptureResult<Box<dyn VideoCaptureSession>> {
        let displays = enumerate_displays();
        let disp = select_display(&displays, cfg.target_id.as_str())
            .cloned()
            .ok_or_else(|| CaptureError::TargetNotFound(cfg.target_id.0))?;
        let session = WinGdiDisplaySession::open(disp, cfg.capture_cursor)?;
        Ok(Box::new(session))
    }

    fn open_window(&self, cfg: WindowCaptureConfig) -> CaptureResult<Box<dyn VideoCaptureSession>> {
        let session = WinWindowSession::open(cfg)?;
        Ok(Box::new(session))
    }

    fn open_camera(&self, cfg: CameraCaptureConfig) -> CaptureResult<Box<dyn VideoCaptureSession>> {
        if cfg.width == 0 || cfg.height == 0 || cfg.fps == 0 {
            return Err(CaptureError::InvalidConfig(format!(
                "camera dimensions and fps must be non-zero, got {}x{}@{}fps",
                cfg.width, cfg.height, cfg.fps
            )));
        }
        Err(CaptureError::Unsupported(format!(
            "DirectShow/MediaFoundation camera capture is not available for '{}'",
            cfg.target_id
        )))
    }

    fn open_audio(&self, cfg: AudioCaptureConfig) -> CaptureResult<Box<dyn AudioCaptureSession>> {
        let session = CpalAudioSession::open(cfg)?;
        Ok(Box::new(session))
    }
}

// ---------------------------------------------------------------------------
// Hardware DXGI Desktop Duplication (Full Monitor Refresh Rate: 144/240/300+ Hz)
// ---------------------------------------------------------------------------

/// RAII guard that guarantees `IDXGIOutputDuplication::ReleaseFrame` is called on exit.
struct DuplFrameGuard<'a> {
    dupl: &'a IDXGIOutputDuplication,
}

impl Drop for DuplFrameGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: Pairs with a preceding successful `AcquireNextFrame`.
        unsafe {
            let _ = self.dupl.ReleaseFrame();
        }
    }
}

/// One non-transparent pixel inside a cached hardware cursor glyph.
#[derive(Clone, Copy, Debug)]
struct CachedCursorPixel {
    x: u16,
    y: u16,
    /// Premultiplied BGRA color channels (for normal alpha pixels).
    b: u8,
    g: u8,
    r: u8,
    a: u8,
    /// `true` for XOR/inverted cursor pixels (such as the Windows text I-beam cursor).
    invert: bool,
}

/// Fast cached cursor compositor for DXGI Desktop Duplication frames.
///
/// DXGI Desktop Duplication captures the desktop framebuffer without the hardware mouse pointer.
/// This blitter queries `GetCursorInfo` (~2 µs), caches the recovered alpha/XOR pixel list keyed
/// by `HCURSOR` handle (re-rendering via `DrawIconEx` only when the cursor shape changes), and
/// alpha-blends only the ~250 non-transparent cursor pixels directly onto the `BGRA8` frame.
struct CursorBlitter {
    cached_hcursor: isize,
    hotspot_x: i32,
    hotspot_y: i32,
    pixels: Vec<CachedCursorPixel>,
    last_pos: Option<(i32, i32, isize, bool)>,
}

impl CursorBlitter {
    const CANVAS_DIM: u32 = 64;

    fn new() -> Self {
        Self {
            cached_hcursor: 0,
            hotspot_x: 0,
            hotspot_y: 0,
            pixels: Vec::new(),
            last_pos: None,
        }
    }

    /// Queries the live OS cursor state without drawing, returning `true` if cursor position,
    /// shape, or visibility changed since the previous call.
    fn cursor_changed(&self) -> bool {
        let mut ci = CURSORINFO {
            cbSize: size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetCursorInfo(&mut ci) }.is_err() {
            return false;
        }
        let showing = (ci.flags.0 & CURSOR_SHOWING.0) != 0 && !ci.hCursor.is_invalid();
        let cur = (ci.ptScreenPos.x, ci.ptScreenPos.y, ci.hCursor.0 as isize, showing);
        self.last_pos != Some(cur)
    }

    /// Composites the live system cursor onto a tightly packed `BGRA8` frame covering
    /// `(origin_x, origin_y, width, height)` in virtual screen coordinates.
    fn composite_into_bgra(
        &mut self,
        bgra: &mut [u8],
        origin_x: i32,
        origin_y: i32,
        width: u32,
        height: u32,
    ) -> Option<CursorOverlay> {
        let mut ci = CURSORINFO {
            cbSize: size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `ci.cbSize` is initialized to `size_of::<CURSORINFO>()`.
        if unsafe { GetCursorInfo(&mut ci) }.is_err() {
            return None;
        }

        let showing = (ci.flags.0 & CURSOR_SHOWING.0) != 0 && !ci.hCursor.is_invalid();
        let hcursor_raw = ci.hCursor.0 as isize;
        self.last_pos = Some((ci.ptScreenPos.x, ci.ptScreenPos.y, hcursor_raw, showing));

        let rel_x = ci.ptScreenPos.x - origin_x;
        let rel_y = ci.ptScreenPos.y - origin_y;
        if !showing {
            return Some(CursorOverlay {
                visible: false,
                x: rel_x,
                y: rel_y,
                hotspot_x: 0,
                hotspot_y: 0,
            });
        }

        if self.cached_hcursor != hcursor_raw {
            self.rebuild_cache(HICON(ci.hCursor.0), hcursor_raw);
        }

        let draw_x = rel_x - self.hotspot_x;
        let draw_y = rel_y - self.hotspot_y;
        let fw = width as i32;
        let fh = height as i32;
        let stride = (width as usize).saturating_mul(4);
        let expected_len = stride.saturating_mul(height as usize);
        if bgra.len() < expected_len {
            return None;
        }

        let mut drew_any = false;
        for px in &self.pixels {
            let x = draw_x + px.x as i32;
            let y = draw_y + px.y as i32;
            if x < 0 || y < 0 || x >= fw || y >= fh {
                continue;
            }
            drew_any = true;
            let off = (y as usize) * stride + (x as usize) * 4;
            if px.invert {
                bgra[off] = 255 - bgra[off];
                bgra[off + 1] = 255 - bgra[off + 1];
                bgra[off + 2] = 255 - bgra[off + 2];
                bgra[off + 3] = 255;
            } else if px.a == 255 {
                bgra[off] = px.b;
                bgra[off + 1] = px.g;
                bgra[off + 2] = px.r;
                bgra[off + 3] = 255;
            } else {
                let inv_a = 255u32 - u32::from(px.a);
                bgra[off] = (u32::from(px.b) + (u32::from(bgra[off]) * inv_a + 127) / 255).min(255) as u8;
                bgra[off + 1] =
                    (u32::from(px.g) + (u32::from(bgra[off + 1]) * inv_a + 127) / 255).min(255) as u8;
                bgra[off + 2] =
                    (u32::from(px.r) + (u32::from(bgra[off + 2]) * inv_a + 127) / 255).min(255) as u8;
                bgra[off + 3] = 255;
            }
        }

        let inside = drew_any
            || (rel_x >= 0 && rel_y >= 0 && rel_x < fw && rel_y < fh);
        Some(CursorOverlay {
            visible: inside,
            x: rel_x,
            y: rel_y,
            hotspot_x: self.hotspot_x,
            hotspot_y: self.hotspot_y,
        })
    }

    fn rebuild_cache(&mut self, hicon: HICON, hcursor_raw: isize) {
        self.cached_hcursor = hcursor_raw;
        self.pixels.clear();

        let mut icon_info = ICONINFO::default();
        if unsafe { GetIconInfo(hicon, &mut icon_info) }.is_ok() {
            let guard = OwnedIconBitmaps(icon_info);
            self.hotspot_x = guard.0.xHotspot as i32;
            self.hotspot_y = guard.0.yHotspot as i32;
        } else {
            self.hotspot_x = 0;
            self.hotspot_y = 0;
        }

        let Ok(screen_dc) = OwnedScreenDc::desktop() else {
            return;
        };
        let dim = Self::CANVAS_DIM;
        let (Ok(black_dib), Ok(white_dib)) = (
            OwnedDibSurface::new(screen_dc.hdc, dim, dim),
            OwnedDibSurface::new(screen_dc.hdc, dim, dim),
        ) else {
            return;
        };

        let byte_len = (dim as usize) * (dim as usize) * 4;
        // SAFETY: Both DIB surfaces own contiguous writable buffers of `byte_len` bytes.
        unsafe {
            std::ptr::write_bytes(black_dib.bits, 0x00, byte_len);
            std::ptr::write_bytes(white_dib.bits, 0xFF, byte_len);
            let _ = DrawIconEx(black_dib.mem_dc(), 0, 0, hicon, 0, 0, 0, None, DI_NORMAL);
            let _ = DrawIconEx(white_dib.mem_dc(), 0, 0, hicon, 0, 0, 0, None, DI_NORMAL);
        }

        let black = black_dib.as_bgra_slice();
        let white = white_dib.as_bgra_slice();
        for y in 0..dim {
            for x in 0..dim {
                let off = ((y * dim + x) * 4) as usize;
                let (b0, g0, r0) = (black[off], black[off + 1], black[off + 2]);
                let (b1, g1, r1) = (white[off], white[off + 1], white[off + 2]);
                if b0 == 0 && g0 == 0 && r0 == 0 && b1 == 255 && g1 == 255 && r1 == 255 {
                    continue;
                }
                // XOR / inverted cursor pixel (e.g. text I-beam): black became bright, white became dark.
                if b0 > b1 || g0 > g1 || r0 > r1 {
                    self.pixels.push(CachedCursorPixel {
                        x: x as u16,
                        y: y as u16,
                        b: 0,
                        g: 0,
                        r: 0,
                        a: 255,
                        invert: true,
                    });
                    continue;
                }
                let diff = (b1 - b0).max(g1 - g0).max(r1 - r0);
                let a = 255u8.saturating_sub(diff);
                if a == 0 {
                    continue;
                }
                self.pixels.push(CachedCursorPixel {
                    x: x as u16,
                    y: y as u16,
                    b: b0,
                    g: g0,
                    r: r0,
                    a,
                    invert: false,
                });
            }
        }
    }
}

/// Outcome of a single [`DxgiOutputDuplicator::try_grab_subrect_bgra`] poll.
enum DxgiGrabResult {
    /// A fresh desktop frame was acquired and copied into caller's `reuse` buffer as `BGRA8`.
    Frame(u32, u32),
    /// Only the hardware mouse pointer moved (caller's `reuse` buffer was untouched).
    MouseOnly,
    /// No new flip arrived within `timeout_ms` (caller's `reuse` buffer was untouched).
    NoChange,
}

/// Number of pipelined D3D11 staging textures in DXGI/WGC readback rings (`3` eliminates
/// synchronous `Map` stalls even when a foreground 3D game queues 2 frames ahead).
const STAGING_RING_SLOTS: usize = 3;

/// Hardware DXGI Desktop Duplication session bound directly to the GPU adapter owning
/// a specific physical monitor (`HMONITOR`).
///
/// Captures display and foreground fullscreen/borderless game flips at the monitor's full
/// native refresh rate (e.g. 240/300 Hz) with zero DWM 60 Hz WGC throttling. Uses
/// triple-buffered pipelined D3D11 staging textures and releases `IDXGIOutputDuplication`
/// immediately after `CopyResource`/`CopySubresourceRegion` + `Flush()` so GPU readback never
/// stalls the 3D game queue or drops intermediate flips.
struct DxgiOutputDuplicator {
    hmonitor: HMONITOR,
    monitor_rect: RECT,
    d3d_device: ID3D11Device,
    d3d_context: ID3D11DeviceContext,
    dupl: IDXGIOutputDuplication,
    staging_tex: [Option<ID3D11Texture2D>; STAGING_RING_SLOTS],
    staging_size: (u32, u32),
    write_slot: usize,
    filled_slots: usize,
    lost: bool,
}

// SAFETY: All held COM/D3D11/DXGI interfaces (`ID3D11Device`, `ID3D11DeviceContext`,
// `IDXGIOutputDuplication`, `ID3D11Texture2D`) are exclusively owned by this struct and
// accessed only via `&mut self` on the capture worker thread.
unsafe impl Send for DxgiOutputDuplicator {}

impl DxgiOutputDuplicator {
    /// Opens a DXGI Desktop Duplication session on the exact GPU adapter driving `hmonitor`.
    fn open_for_monitor(hmonitor: HMONITOR) -> Result<Self, String> {
        if hmonitor.is_invalid() {
            return Err("invalid HMONITOR".into());
        }
        // SAFETY: Standard DXGI factory creation.
        let factory: IDXGIFactory1 =
            unsafe { CreateDXGIFactory1() }.map_err(|e| format!("CreateDXGIFactory1 failed: {e}"))?;

        let feature_levels = [
            D3D_FEATURE_LEVEL_11_1,
            D3D_FEATURE_LEVEL_11_0,
            D3D_FEATURE_LEVEL_10_1,
            D3D_FEATURE_LEVEL_10_0,
        ];

        let mut adapter_idx = 0u32;
        while let Ok(adapter1) = unsafe { factory.EnumAdapters1(adapter_idx) } {
            adapter_idx += 1;
            let mut output_idx = 0u32;
            while let Ok(output) = unsafe { adapter1.EnumOutputs(output_idx) } {
                output_idx += 1;
                let Ok(desc) = (unsafe { output.GetDesc() }) else {
                    continue;
                };
                if desc.Monitor != hmonitor {
                    continue;
                }

                let output1: IDXGIOutput1 = output
                    .cast()
                    .map_err(|e| format!("cast IDXGIOutput1 failed: {e}"))?;
                let adapter: IDXGIAdapter = adapter1
                    .cast()
                    .map_err(|e| format!("cast IDXGIAdapter failed: {e}"))?;

                let mut device: Option<ID3D11Device> = None;
                let mut context: Option<ID3D11DeviceContext> = None;
                // SAFETY: Creating a D3D11 device on an explicit `IDXGIAdapter` requires
                // `D3D_DRIVER_TYPE_UNKNOWN`.
                let hr = unsafe {
                    D3D11CreateDevice(
                        Some(&adapter),
                        D3D_DRIVER_TYPE_UNKNOWN,
                        HMODULE::default(),
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                        Some(&feature_levels),
                        D3D11_SDK_VERSION,
                        Some(&mut device),
                        None,
                        Some(&mut context),
                    )
                };
                if hr.is_err() {
                    device = None;
                    context = None;
                    unsafe {
                        D3D11CreateDevice(
                            Some(&adapter),
                            D3D_DRIVER_TYPE_UNKNOWN,
                            HMODULE::default(),
                            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                            None,
                            D3D11_SDK_VERSION,
                            Some(&mut device),
                            None,
                            Some(&mut context),
                        )
                    }
                    .map_err(|e| format!("D3D11CreateDevice(adapter) failed: {e}"))?;
                }

                let d3d_device =
                    device.ok_or_else(|| "D3D11CreateDevice returned null device".to_owned())?;
                let d3d_context =
                    context.ok_or_else(|| "D3D11CreateDevice returned null context".to_owned())?;

                // SAFETY: `d3d_device` was created on the adapter owning `output1`.
                let dupl = unsafe { output1.DuplicateOutput(&d3d_device) }
                    .map_err(|e| format!("IDXGIOutput1::DuplicateOutput failed: {e}"))?;

                return Ok(Self {
                    hmonitor,
                    monitor_rect: desc.DesktopCoordinates,
                    d3d_device,
                    d3d_context,
                    dupl,
                    staging_tex: [None, None, None],
                    staging_size: (0, 0),
                    write_slot: 0,
                    filled_slots: 0,
                    lost: false,
                });
            }
        }

        Err("no DXGI output matched target HMONITOR".into())
    }

    fn is_lost(&self) -> bool {
        self.lost
    }

    /// Reads the already-staged clean desktop frame from `slot` into `reuse` without issuing a GPU copy.
    fn map_staging_slot(
        &mut self,
        slot: usize,
        width: u32,
        height: u32,
        reuse: &mut Vec<u8>,
    ) -> Option<(u32, u32)> {
        let staging_tex = self.staging_tex[slot].as_ref()?;
        let staging_res: ID3D11Resource = staging_tex.cast().ok()?;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        if unsafe {
            self.d3d_context
                .Map(&staging_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        }
        .is_err()
        {
            self.lost = true;
            return None;
        }
        let _unmap_guard = MappedStagingGuard {
            context: &self.d3d_context,
            resource: &staging_res,
        };

        let row_pitch = mapped.RowPitch as usize;
        let row_bytes = (width as usize).saturating_mul(4);
        if mapped.pData.is_null() || row_pitch < row_bytes {
            return None;
        }
        let slice_len = (height as usize - 1)
            .saturating_mul(row_pitch)
            .saturating_add(row_bytes);
        // SAFETY: `mapped.pData` remains mapped and readable for `slice_len` bytes while
        // `_unmap_guard` is alive.
        let src_bytes = unsafe { std::slice::from_raw_parts(mapped.pData.cast::<u8>(), slice_len) };

        if !copy_pitched_bgra_into(src_bytes, width, height, row_pitch, reuse) {
            return None;
        }

        Some((width, height))
    }

    /// Re-reads the most recently staged clean desktop frame (zero GPU copy) so Display Capture
    /// can smoothly re-composite a moved mouse cursor on a static desktop.
    fn try_reread_last_bgra(&mut self, reuse: &mut Vec<u8>) -> Option<(u32, u32)> {
        if self.filled_slots == 0 || self.staging_size.0 == 0 || self.staging_size.1 == 0 {
            return None;
        }
        let last_written = (self.write_slot + STAGING_RING_SLOTS - 1) % STAGING_RING_SLOTS;
        let (w, h) = self.staging_size;
        self.map_staging_slot(last_written, w, h, reuse)
    }

    /// Acquires the next presented desktop frame (blocking up to `timeout_ms` in the kernel for
    /// an exact VSync/flip wakeup), queues a GPU DMA copy into the active triple-buffered staging
    /// slot, releases DXGI immediately, flushes the D3D11 context, and reads back the oldest
    /// already-completed staging slot with zero GPU pipeline stall.
    fn try_grab_subrect_bgra(
        &mut self,
        crop_x: u32,
        crop_y: u32,
        width: u32,
        height: u32,
        timeout_ms: u32,
        reuse: &mut Vec<u8>,
    ) -> DxgiGrabResult {
        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut desktop_res: Option<IDXGIResource> = None;

        // SAFETY: Valid output pointers for `AcquireNextFrame`.
        let res = unsafe {
            self.dupl
                .AcquireNextFrame(timeout_ms, &mut frame_info, &mut desktop_res)
        };
        if let Err(err) = res {
            if err.code() != DXGI_ERROR_WAIT_TIMEOUT {
                self.lost = true;
            }
            return DxgiGrabResult::NoChange;
        }

        let (final_w, final_h, read_slot) = {
            let _frame_guard = DuplFrameGuard { dupl: &self.dupl };

            // Cursor-only / metadata-only ticks where no desktop pixels changed.
            if frame_info.LastPresentTime == 0 {
                return if frame_info.LastMouseUpdateTime != 0 {
                    DxgiGrabResult::MouseOnly
                } else {
                    DxgiGrabResult::NoChange
                };
            }

            let Some(desktop_res) = desktop_res else {
                return DxgiGrabResult::NoChange;
            };
            let Ok(src_tex) = desktop_res.cast::<ID3D11Texture2D>() else {
                return DxgiGrabResult::NoChange;
            };
            let mut src_desc = D3D11_TEXTURE2D_DESC::default();
            // SAFETY: `src_desc` is valid stack storage.
            unsafe {
                src_tex.GetDesc(&mut src_desc);
            }
            if src_desc.Width == 0
                || src_desc.Height == 0
                || crop_x >= src_desc.Width
                || crop_y >= src_desc.Height
            {
                return DxgiGrabResult::NoChange;
            }
            let final_w = width.min(src_desc.Width - crop_x);
            let final_h = height.min(src_desc.Height - crop_y);
            if final_w == 0 || final_h == 0 {
                return DxgiGrabResult::NoChange;
            }

            if self.staging_tex.iter().any(Option::is_none)
                || self.staging_size != (final_w, final_h)
            {
                let staging_desc = D3D11_TEXTURE2D_DESC {
                    Width: final_w,
                    Height: final_h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: src_desc.Format,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                for slot in &mut self.staging_tex {
                    let mut new_staging: Option<ID3D11Texture2D> = None;
                    if unsafe {
                        self.d3d_device
                            .CreateTexture2D(&staging_desc, None, Some(&mut new_staging))
                    }
                    .is_err()
                    {
                        self.lost = true;
                        return DxgiGrabResult::NoChange;
                    }
                    *slot = new_staging;
                }
                self.staging_size = (final_w, final_h);
                self.write_slot = 0;
                self.filled_slots = 0;
            }

            let cur_write = self.write_slot;
            let Some(staging_tex) = self.staging_tex[cur_write].as_ref() else {
                return DxgiGrabResult::NoChange;
            };
            let Ok(staging_res) = staging_tex.cast::<ID3D11Resource>() else {
                return DxgiGrabResult::NoChange;
            };
            let Ok(src_res) = src_tex.cast::<ID3D11Resource>() else {
                return DxgiGrabResult::NoChange;
            };

            if crop_x == 0
                && crop_y == 0
                && final_w == src_desc.Width
                && final_h == src_desc.Height
            {
                unsafe {
                    self.d3d_context.CopyResource(&staging_res, &src_res);
                }
            } else {
                let src_box = D3D11_BOX {
                    left: crop_x,
                    top: crop_y,
                    front: 0,
                    right: crop_x + final_w,
                    bottom: crop_y + final_h,
                    back: 1,
                };
                unsafe {
                    self.d3d_context.CopySubresourceRegion(
                        &staging_res,
                        0,
                        0,
                        0,
                        0,
                        &src_res,
                        0,
                        Some(&src_box),
                    );
                }
            }

            // Kick off the DMA transfer immediately and release DXGI BEFORE CPU readback so
            // DWM/DXGI can queue the next 300 Hz flip in parallel with zero stall.
            unsafe {
                self.d3d_context.Flush();
            }

            self.filled_slots = (self.filled_slots + 1).min(STAGING_RING_SLOTS);
            let read_slot = if self.filled_slots >= STAGING_RING_SLOTS {
                (cur_write + 1) % STAGING_RING_SLOTS
            } else if self.filled_slots >= 2 {
                (cur_write + STAGING_RING_SLOTS - 1) % STAGING_RING_SLOTS
            } else {
                cur_write
            };
            self.write_slot = (cur_write + 1) % STAGING_RING_SLOTS;
            (final_w, final_h, read_slot)
        };

        match self.map_staging_slot(read_slot, final_w, final_h, reuse) {
            Some((fw, fh)) => DxgiGrabResult::Frame(fw, fh),
            None => DxgiGrabResult::NoChange,
        }
    }
}

// ---------------------------------------------------------------------------
// Live Display Capture Session (300 Hz DXGI Desktop Duplication + GDI fallback)
// ---------------------------------------------------------------------------

/// Minimum interval between cursor-only DXGI staging re-reads (~333 Hz max) so 1000 Hz
/// gaming mice never thrash CPU/memory bandwidth while staying above 144/165/240/300 Hz monitors.
const MOUSE_ONLY_MIN_INTERVAL: Duration = Duration::from_millis(3);

/// Live Windows monitor capture session backed by hardware DXGI Desktop Duplication
/// (`IDXGIOutputDuplication` at full monitor refresh rate up to 240/300+ Hz) with automatic
/// Win32 GDI `BitBlt` fallback and cached hardware cursor compositing.
pub struct WinGdiDisplaySession {
    hmonitor: HMONITOR,
    dxgi: Option<DxgiOutputDuplicator>,
    dxgi_failed: bool,
    emitted_first_frame: bool,
    cursor_blitter: CursorBlitter,
    last_mouse_only_emit: Instant,
    spare_buf: Vec<u8>,
    screen_dc: OwnedScreenDc,
    surface: OwnedDibSurface,
    monitor_x: i32,
    monitor_y: i32,
    capture_cursor: bool,
    start_instant: Instant,
    status: CaptureStatus,
}

// SAFETY: `HMONITOR` is a process-wide handle and `DxgiOutputDuplicator` / `OwnedScreenDc` /
// `OwnedDibSurface` are exclusively owned and `Send`.
unsafe impl Send for WinGdiDisplaySession {}

impl WinGdiDisplaySession {
    /// Opens a display capture session covering `mon`, preferring hardware DXGI Desktop Duplication.
    fn open(mon: EnumeratedDisplay, capture_cursor: bool) -> CaptureResult<Self> {
        let screen_dc = OwnedScreenDc::desktop()?;
        let surface = OwnedDibSurface::new(screen_dc.hdc, mon.width, mon.height)?;
        let (dxgi, dxgi_failed) = match DxgiOutputDuplicator::open_for_monitor(mon.hmonitor) {
            Ok(d) => (Some(d), false),
            Err(err) => {
                debug!(target = %mon.id, error = %err, "DXGI display duplication unavailable; using GDI BitBlt");
                (None, true)
            }
        };
        debug!(
            target = %mon.id,
            x = mon.x,
            y = mon.y,
            width = mon.width,
            height = mon.height,
            dxgi = dxgi.is_some(),
            "opened WinGdiDisplaySession"
        );
        Ok(Self {
            hmonitor: mon.hmonitor,
            dxgi,
            dxgi_failed,
            emitted_first_frame: false,
            cursor_blitter: CursorBlitter::new(),
            last_mouse_only_emit: Instant::now() - MOUSE_ONLY_MIN_INTERVAL,
            spare_buf: Vec::new(),
            screen_dc,
            surface,
            monitor_x: mon.x,
            monitor_y: mon.y,
            capture_cursor,
            start_instant: Instant::now(),
            status: CaptureStatus::Active,
        })
    }
}

impl VideoCaptureSession for WinGdiDisplaySession {
    fn status(&self) -> CaptureStatus {
        self.status.clone()
    }

    fn set_cursor_visible(&mut self, visible: bool) -> CaptureResult<()> {
        self.capture_cursor = visible;
        Ok(())
    }

    fn wait_for_frame(&self, timeout: Duration) -> bool {
        if self.dxgi.is_some() {
            // `AcquireNextFrame(4, ...)` already performed a kernel-level wait on VSync/flip.
            return true;
        }
        std::thread::sleep(timeout);
        false
    }

    fn try_next_frame(&mut self) -> CaptureResult<Option<CapturedVideoFrame>> {
        let mut buf = std::mem::take(&mut self.spare_buf);
        let res = self.try_next_frame_with_buf(&mut buf);
        if buf.capacity() > self.spare_buf.capacity() {
            self.spare_buf = buf;
        }
        res
    }

    fn try_next_frame_with_buf(
        &mut self,
        reuse: &mut Vec<u8>,
    ) -> CaptureResult<Option<CapturedVideoFrame>> {
        if reuse.capacity() < self.spare_buf.capacity() {
            std::mem::swap(reuse, &mut self.spare_buf);
        }
        let (width, height) = self.surface.dimensions();

        if self.dxgi.as_ref().is_some_and(DxgiOutputDuplicator::is_lost) {
            self.dxgi = None;
        }
        if self.dxgi.is_none() && !self.dxgi_failed {
            match DxgiOutputDuplicator::open_for_monitor(self.hmonitor) {
                Ok(d) => self.dxgi = Some(d),
                Err(_) => self.dxgi_failed = true,
            }
        }

        if let Some(dxgi) = self.dxgi.as_mut() {
            let timeout_ms = if self.emitted_first_frame { 4 } else { 12 };
            match dxgi.try_grab_subrect_bgra(0, 0, width, height, timeout_ms, reuse) {
                DxgiGrabResult::Frame(fw, fh) => {
                    let mut data = std::mem::take(reuse);
                    let cursor = if self.capture_cursor {
                        self.cursor_blitter.composite_into_bgra(
                            &mut data,
                            self.monitor_x,
                            self.monitor_y,
                            fw,
                            fh,
                        )
                    } else {
                        None
                    };
                    self.emitted_first_frame = true;
                    self.last_mouse_only_emit = Instant::now();
                    self.status = CaptureStatus::Active;
                    let timestamp_ns = self.start_instant.elapsed().as_nanos() as u64;
                    return Ok(Some(CapturedVideoFrame {
                        timestamp_ns,
                        width: fw,
                        height: fh,
                        format: CapturePixelFormat::Bgra8,
                        color_space: ColorSpace::Srgb,
                        color_range: ColorRange::Full,
                        data,
                        cursor,
                    }));
                }
                DxgiGrabResult::MouseOnly => {
                    if self.capture_cursor {
                        if self.last_mouse_only_emit.elapsed() < MOUSE_ONLY_MIN_INTERVAL
                            && self.emitted_first_frame
                            && !dxgi.is_lost()
                        {
                            return Ok(None);
                        }
                        if let Some((fw, fh)) = dxgi.try_reread_last_bgra(reuse) {
                            let mut data = std::mem::take(reuse);
                            let cursor = self.cursor_blitter.composite_into_bgra(
                                &mut data,
                                self.monitor_x,
                                self.monitor_y,
                                fw,
                                fh,
                            );
                            self.emitted_first_frame = true;
                            self.last_mouse_only_emit = Instant::now();
                            self.status = CaptureStatus::Active;
                            let timestamp_ns = self.start_instant.elapsed().as_nanos() as u64;
                            return Ok(Some(CapturedVideoFrame {
                                timestamp_ns,
                                width: fw,
                                height: fh,
                                format: CapturePixelFormat::Bgra8,
                                color_space: ColorSpace::Srgb,
                                color_range: ColorRange::Full,
                                data,
                                cursor,
                            }));
                        }
                        // Desktop has been static since open (no DXGI staging frame yet); fall
                        // through to GDI BitBlt once so cursor movement is visible immediately.
                    } else if self.emitted_first_frame && !dxgi.is_lost() {
                        return Ok(None);
                    }
                }
                DxgiGrabResult::NoChange => {
                    if self.emitted_first_frame && !dxgi.is_lost() {
                        // Even when desktop pixels are static and DXGI timed out, re-blit cursor
                        // if the user moved the pointer so Display Capture cursor motion is always live.
                        if self.capture_cursor
                            && self.cursor_blitter.cursor_changed()
                            && self.last_mouse_only_emit.elapsed() >= MOUSE_ONLY_MIN_INTERVAL
                        {
                            if let Some((fw, fh)) = dxgi.try_reread_last_bgra(reuse) {
                                let mut data = std::mem::take(reuse);
                                let cursor = self.cursor_blitter.composite_into_bgra(
                                    &mut data,
                                    self.monitor_x,
                                    self.monitor_y,
                                    fw,
                                    fh,
                                );
                                self.last_mouse_only_emit = Instant::now();
                                let timestamp_ns = self.start_instant.elapsed().as_nanos() as u64;
                                return Ok(Some(CapturedVideoFrame {
                                    timestamp_ns,
                                    width: fw,
                                    height: fh,
                                    format: CapturePixelFormat::Bgra8,
                                    color_space: ColorSpace::Srgb,
                                    color_range: ColorRange::Full,
                                    data,
                                    cursor,
                                }));
                            }
                            // Static desktop with no DXGI staging frame yet: fall through to BitBlt.
                        } else {
                            return Ok(None);
                        }
                    }
                }
            }
        }

        // SAFETY: `surface.mem_dc()` and `screen_dc.hdc` are valid, exclusively owned DCs.
        let blit_result = unsafe {
            BitBlt(
                self.surface.mem_dc(),
                0,
                0,
                width as i32,
                height as i32,
                Some(self.screen_dc.hdc),
                self.monitor_x,
                self.monitor_y,
                ROP_CODE(SRCCOPY.0 | CAPTUREBLT.0),
            )
        };

        if let Err(err) = blit_result {
            // E_ACCESSDENIED (0x80070005) occurs during lock screen / UAC / non-interactive desktop.
            if err.code().0 as u32 == 0x8007_0005 {
                self.status = CaptureStatus::PermissionDenied;
                return Ok(None);
            }
            let msg = format!("display BitBlt failed: {err}");
            self.status = CaptureStatus::Failed(msg.clone());
            return Err(CaptureError::Platform(msg));
        }

        let cursor = if self.capture_cursor {
            composite_cursor_if_visible(
                self.surface.mem_dc(),
                self.monitor_x,
                self.monitor_y,
                width,
                height,
            )
        } else {
            None
        };

        let bgra_slice = self.surface.as_bgra_slice();
        reuse.clear();
        reuse.extend_from_slice(bgra_slice);
        let data = std::mem::take(reuse);
        let timestamp_ns = self.start_instant.elapsed().as_nanos() as u64;
        self.emitted_first_frame = true;
        self.status = CaptureStatus::Active;

        Ok(Some(CapturedVideoFrame {
            timestamp_ns,
            width,
            height,
            format: CapturePixelFormat::Bgra8,
            color_space: ColorSpace::Srgb,
            color_range: ColorRange::Full,
            data,
            cursor,
        }))
    }
}

// ---------------------------------------------------------------------------
// Native Windows Graphics Capture (WGC) via D3D11 (Windows 10 1903+)
// ---------------------------------------------------------------------------

/// RAII guard that calls `ID3D11DeviceContext::Unmap` on drop.
struct MappedStagingGuard<'a> {
    context: &'a ID3D11DeviceContext,
    resource: &'a ID3D11Resource,
}

impl Drop for MappedStagingGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: Matches the preceding successful `Map` on subresource 0.
        unsafe {
            self.context.Unmap(self.resource, 0);
        }
    }
}

/// Number of D3D11 capture buffers in WGC's frame pool (`3` prevents DWM backpressure at 240+ Hz).
const WGC_FRAME_POOL_BUFFERS: i32 = 3;

/// Native Windows 10 1903+ Windows Graphics Capture (WGC) session targeting a single `HWND`.
///
/// Captures frames asynchronously from the Desktop Window Manager (DWM) compositor using a
/// free-threaded `Direct3D11CaptureFramePool` with event-driven `FrameArrived` signaling,
/// client-area `CopySubresourceRegion`, and zero-swizzle `BGRA8` readback into recycled
/// frame buffers to sustain 240+ FPS game capture with sub-millisecond CPU overhead.
struct WgcWindowCapture {
    hwnd: HWND,
    d3d_device: ID3D11Device,
    d3d_context: ID3D11DeviceContext,
    winrt_device: IDirect3DDevice,
    _item: GraphicsCaptureItem,
    frame_pool: Direct3D11CaptureFramePool,
    frame_arrived_token: Option<i64>,
    frame_signal: Arc<(Mutex<bool>, Condvar)>,
    session: GraphicsCaptureSession,
    pool_size: SizeInt32,
    staging_tex: [Option<ID3D11Texture2D>; STAGING_RING_SLOTS],
    staging_size: (u32, u32),
    write_slot: usize,
    filled_slots: usize,
    device_lost: bool,
}

// SAFETY: All held interfaces (`ID3D11Device`, `ID3D11DeviceContext`, `IDirect3DDevice`,
// `GraphicsCaptureItem`, free-threaded `Direct3D11CaptureFramePool`, `GraphicsCaptureSession`,
// and `ID3D11Texture2D`) are free-threaded/agile Win32/WinRT objects exclusively owned by
// `WgcWindowCapture` and accessed only via `&mut self`.
unsafe impl Send for WgcWindowCapture {}

impl WgcWindowCapture {
    /// Creates a hardware D3D11 device with BGRA support and initializes a free-threaded
    /// Windows Graphics Capture session for `hwnd`.
    fn open(hwnd: HWND, capture_cursor: bool) -> Result<Self, String> {
        ensure_thread_com_mta();

        let supported = GraphicsCaptureSession::IsSupported().unwrap_or(false);
        if !supported {
            return Err("Windows Graphics Capture is not supported on this system".into());
        }

        let (d3d_device, d3d_context) = create_wgc_d3d11_device()?;

        let dxgi_device: IDXGIDevice = d3d_device
            .cast()
            .map_err(|err| format!("ID3D11Device::cast(IDXGIDevice) failed: {err}"))?;
        // SAFETY: `dxgi_device` is a valid D3D11 DXGI device.
        let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }
            .map_err(|err| format!("CreateDirect3D11DeviceFromDXGIDevice failed: {err}"))?;
        let winrt_device: IDirect3DDevice = inspectable
            .cast()
            .map_err(|err| format!("cast to WinRT IDirect3DDevice failed: {err}"))?;

        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .map_err(|err| format!("IGraphicsCaptureItemInterop factory lookup failed: {err}"))?;
        // SAFETY: `hwnd` is a validated top-level window handle.
        let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(hwnd) }
            .map_err(|err| format!("IGraphicsCaptureItemInterop::CreateForWindow failed: {err}"))?;

        let pool_size = item
            .Size()
            .map_err(|err| format!("GraphicsCaptureItem::Size failed: {err}"))?;
        if pool_size.Width <= 0 || pool_size.Height <= 0 {
            return Err(format!(
                "GraphicsCaptureItem reported non-positive dimensions {}x{}",
                pool_size.Width, pool_size.Height
            ));
        }

        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            WGC_FRAME_POOL_BUFFERS,
            pool_size,
        )
        .map_err(|err| format!("Direct3D11CaptureFramePool::CreateFreeThreaded failed: {err}"))?;

        let frame_signal = Arc::new((Mutex::new(false), Condvar::new()));
        let signal_cb = Arc::clone(&frame_signal);
        let handler = TypedEventHandler::<Direct3D11CaptureFramePool, windows::core::IInspectable>::new(
            move |_, _| {
                let mut ready = signal_cb.0.lock();
                *ready = true;
                signal_cb.1.notify_one();
                Ok(())
            },
        );
        let frame_arrived_token = frame_pool.FrameArrived(&handler).ok();

        let session = frame_pool
            .CreateCaptureSession(&item)
            .map_err(|err| format!("CreateCaptureSession failed: {err}"))?;

        // Best-effort optional Win10 2004+ / Win11 24H2 properties (ignore on older builds).
        // `SetMinUpdateInterval(0)` unlocks Windows 11 WGC above the default 60 Hz DWM cap!
        let _ = session.SetIsCursorCaptureEnabled(capture_cursor);
        let _ = session.SetIsBorderRequired(false);
        let _ = session.SetMinUpdateInterval(TimeSpan { Duration: 0 });

        if let Err(err) = session.StartCapture() {
            if let Some(tok) = frame_arrived_token {
                let _ = frame_pool.RemoveFrameArrived(tok);
            }
            let _ = session.Close();
            let _ = frame_pool.Close();
            return Err(format!("GraphicsCaptureSession::StartCapture failed: {err}"));
        }

        Ok(Self {
            hwnd,
            d3d_device,
            d3d_context,
            winrt_device,
            _item: item,
            frame_pool,
            frame_arrived_token,
            frame_signal,
            session,
            pool_size,
            staging_tex: [None, None, None],
            staging_size: (0, 0),
            write_slot: 0,
            filled_slots: 0,
            device_lost: false,
        })
    }

    /// Blocks up to `timeout` waiting for WGC's `FrameArrived` event callback to signal a new frame.
    fn wait_for_frame(&self, timeout: Duration) -> bool {
        let mut ready = self.frame_signal.0.lock();
        if *ready {
            *ready = false;
            return true;
        }
        let res = self.frame_signal.1.wait_for(&mut ready, timeout);
        let got = *ready;
        *ready = false;
        got || !res.timed_out()
    }

    /// Updates whether the live system cursor is captured into WGC frames (best-effort).
    fn set_cursor_visible(&mut self, visible: bool) {
        ensure_thread_com_mta();
        let _ = self.session.SetIsCursorCaptureEnabled(visible);
    }

    /// Returns `true` if the underlying D3D11 device reported a removal/reset error.
    fn is_device_lost(&self) -> bool {
        self.device_lost
    }

    /// Non-blocking poll for the newest captured frame, returning `(width, height, bgra8)`
    /// when a fresh frame has been presented, or `None` immediately if no new frame is ready.
    ///
    /// When `crop_client_area` is `true`, copies ONLY the client-area sub-rectangle via
    /// `CopySubresourceRegion` so Windows title bars and frame borders are excluded with
    /// minimal PCIe bandwidth and zero CPU BGRA->RGBA swizzle.
    fn try_grab_bgra(
        &mut self,
        crop_client_area: bool,
        reuse: &mut Vec<u8>,
    ) -> Option<(u32, u32)> {
        ensure_thread_com_mta();

        let mut latest_frame = self.frame_pool.TryGetNextFrame().ok()?;
        // Drain up to a bounded count so when multiple frames are queued we always present the
        // newest frame for minimal capture latency and return stale buffer slots immediately.
        for _ in 0..4 {
            match self.frame_pool.TryGetNextFrame() {
                Ok(newer) => {
                    let _ = latest_frame.Close();
                    latest_frame = newer;
                }
                Err(_) => break,
            }
        }

        self.readback_frame(latest_frame, crop_client_area, reuse)
    }

    /// Reads back `frame` through triple-buffered client-area-sized CPU-readable D3D11 staging
    /// textures directly into tightly packed `BGRA8` inside `reuse`, closing `frame` and flushing
    /// the GPU copy BEFORE mapping the oldest completed slot to eliminate synchronous GPU stalls.
    fn readback_frame(
        &mut self,
        frame: windows::Graphics::Capture::Direct3D11CaptureFrame,
        crop_client_area: bool,
        reuse: &mut Vec<u8>,
    ) -> Option<(u32, u32)> {
        let (final_w, final_h, read_slot) = {
            let content_size = match frame.ContentSize() {
                Ok(sz) if sz.Width > 0 && sz.Height > 0 => sz,
                _ => {
                    let _ = frame.Close();
                    return None;
                }
            };

            let needs_recreate = content_size.Width != self.pool_size.Width
                || content_size.Height != self.pool_size.Height;

            let Ok(surface) = frame.Surface() else {
                let _ = frame.Close();
                return None;
            };
            let Ok(access) = surface.cast::<IDirect3DDxgiInterfaceAccess>() else {
                let _ = frame.Close();
                return None;
            };
            // SAFETY: WGC frame surfaces are backed by `ID3D11Texture2D`.
            let Ok(src_tex) = (unsafe { access.GetInterface::<ID3D11Texture2D>() }) else {
                let _ = frame.Close();
                return None;
            };

            let mut src_desc = D3D11_TEXTURE2D_DESC::default();
            // SAFETY: `src_desc` is valid stack storage.
            unsafe {
                src_tex.GetDesc(&mut src_desc);
            }

            if needs_recreate {
                if self
                    .frame_pool
                    .Recreate(
                        &self.winrt_device,
                        DirectXPixelFormat::B8G8R8A8UIntNormalized,
                        WGC_FRAME_POOL_BUFFERS,
                        content_size,
                    )
                    .is_ok()
                {
                    self.pool_size = content_size;
                } else if unsafe { self.d3d_device.GetDeviceRemovedReason() }.is_err() {
                    self.device_lost = true;
                    let _ = frame.Close();
                    return None;
                }
            }

            let out_w = (content_size.Width as u32).min(src_desc.Width);
            let out_h = (content_size.Height as u32).min(src_desc.Height);
            if out_w == 0 || out_h == 0 || src_desc.Width == 0 || src_desc.Height == 0 {
                let _ = frame.Close();
                return None;
            }

            let (crop_x, crop_y, final_w, final_h) = if crop_client_area {
                wgc_client_area_subrect(self.hwnd, out_w, out_h).unwrap_or((0, 0, out_w, out_h))
            } else {
                (0, 0, out_w, out_h)
            };
            if final_w == 0 || final_h == 0 {
                let _ = frame.Close();
                return None;
            }

            // Reallocate triple-buffered staging textures only when final cropped dimensions change.
            if self.staging_tex.iter().any(Option::is_none)
                || self.staging_size != (final_w, final_h)
            {
                let staging_desc = D3D11_TEXTURE2D_DESC {
                    Width: final_w,
                    Height: final_h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: src_desc.Format,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                for slot in &mut self.staging_tex {
                    let mut new_staging: Option<ID3D11Texture2D> = None;
                    if unsafe {
                        self.d3d_device
                            .CreateTexture2D(&staging_desc, None, Some(&mut new_staging))
                    }
                    .is_err()
                    {
                        if unsafe { self.d3d_device.GetDeviceRemovedReason() }.is_err() {
                            self.device_lost = true;
                        }
                        let _ = frame.Close();
                        return None;
                    }
                    *slot = new_staging;
                }
                self.staging_size = (final_w, final_h);
                self.write_slot = 0;
                self.filled_slots = 0;
            }

            let cur_write = self.write_slot;
            let Some(staging_tex) = self.staging_tex[cur_write].as_ref() else {
                let _ = frame.Close();
                return None;
            };
            let Ok(staging_res) = staging_tex.cast::<ID3D11Resource>() else {
                let _ = frame.Close();
                return None;
            };
            let Ok(src_res) = src_tex.cast::<ID3D11Resource>() else {
                let _ = frame.Close();
                return None;
            };

            if crop_x == 0
                && crop_y == 0
                && final_w == src_desc.Width
                && final_h == src_desc.Height
            {
                unsafe {
                    self.d3d_context.CopyResource(&staging_res, &src_res);
                }
            } else {
                let src_box = D3D11_BOX {
                    left: crop_x,
                    top: crop_y,
                    front: 0,
                    right: crop_x + final_w,
                    bottom: crop_y + final_h,
                    back: 1,
                };
                unsafe {
                    self.d3d_context.CopySubresourceRegion(
                        &staging_res,
                        0,
                        0,
                        0,
                        0,
                        &src_res,
                        0,
                        Some(&src_box),
                    );
                }
            }

            // Flush DMA copy and immediately return the WGC pool surface to DWM before mapping.
            unsafe {
                self.d3d_context.Flush();
            }
            let _ = frame.Close();

            self.filled_slots = (self.filled_slots + 1).min(STAGING_RING_SLOTS);
            let read_slot = if self.filled_slots >= STAGING_RING_SLOTS {
                (cur_write + 1) % STAGING_RING_SLOTS
            } else if self.filled_slots >= 2 {
                (cur_write + STAGING_RING_SLOTS - 1) % STAGING_RING_SLOTS
            } else {
                cur_write
            };
            self.write_slot = (cur_write + 1) % STAGING_RING_SLOTS;
            (final_w, final_h, read_slot)
        };

        let staging_tex = self.staging_tex[read_slot].as_ref()?;
        let staging_res: ID3D11Resource = staging_tex.cast().ok()?;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: `staging_res` was created with `D3D11_USAGE_STAGING | D3D11_CPU_ACCESS_READ`.
        if unsafe {
            self.d3d_context
                .Map(&staging_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        }
        .is_err()
        {
            if unsafe { self.d3d_device.GetDeviceRemovedReason() }.is_err() {
                self.device_lost = true;
            }
            return None;
        }
        let _unmap_guard = MappedStagingGuard {
            context: &self.d3d_context,
            resource: &staging_res,
        };

        let row_pitch = mapped.RowPitch as usize;
        let row_bytes = (final_w as usize).saturating_mul(4);
        if mapped.pData.is_null() || row_pitch < row_bytes {
            return None;
        }

        let slice_len = (final_h as usize - 1)
            .saturating_mul(row_pitch)
            .saturating_add(row_bytes);
        // SAFETY: `mapped.pData` remains mapped and readable for `slice_len` bytes while
        // `_unmap_guard` is alive.
        let src_bytes = unsafe { std::slice::from_raw_parts(mapped.pData.cast::<u8>(), slice_len) };

        if !copy_pitched_bgra_into(src_bytes, final_w, final_h, row_pitch, reuse) {
            return None;
        }

        Some((final_w, final_h))
    }
}

impl Drop for WgcWindowCapture {
    fn drop(&mut self) {
        ensure_thread_com_mta();
        if let Some(tok) = self.frame_arrived_token.take() {
            let _ = self.frame_pool.RemoveFrameArrived(tok);
        }
        let _ = self.session.Close();
        let _ = self.frame_pool.Close();
    }
}

/// Creates a hardware D3D11 device and immediate context with `D3D11_CREATE_DEVICE_BGRA_SUPPORT`
/// suitable for Windows Graphics Capture.
fn create_wgc_d3d11_device() -> Result<(ID3D11Device, ID3D11DeviceContext), String> {
    let feature_levels = [
        D3D_FEATURE_LEVEL_11_1,
        D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_10_0,
    ];

    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;

    // SAFETY: Standard D3D11 hardware device creation with BGRA support for WinRT interop.
    let hr = unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&feature_levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    };

    if hr.is_err() {
        device = None;
        context = None;
        // Fallback without explicit 11_1 feature level for drivers that reject 11_1.
        // SAFETY: Standard D3D11 hardware device creation using default feature levels.
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }
        .map_err(|err| format!("D3D11CreateDevice failed: {err}"))?;
    }

    let device = device.ok_or_else(|| "D3D11CreateDevice returned null device".to_owned())?;
    let context = context.ok_or_else(|| "D3D11CreateDevice returned null context".to_owned())?;
    Ok((device, context))
}

// ---------------------------------------------------------------------------
// Live Window Capture Session (WGC primary + PrintWindow/BitBlt fallback + auto-rehook)
// ---------------------------------------------------------------------------

/// Live Windows application window capture session with automatic target re-hooking.
///
/// Resolves its target `HWND` via [`decode_window_id`] and [`find_best_window`], or hooks
/// the current foreground fullscreen non-desktop window when configured with target ID
/// `"any_fullscreen"` (OBS Game Capture "Capture any fullscreen application" mode).
/// Prefers native **Windows Graphics Capture (WGC)** backed by D3D11 so hardware-accelerated
/// OpenGL/DirectX/Vulkan games render smoothly without `PrintWindow` stalls, falling back to
/// `PrintWindow` / `BitBlt` only when WGC cannot initialize for a window.
/// If the target window is minimized or closed, the session transitions cleanly to
/// [`CaptureStatus::WaitingForTarget`] and automatically re-acquires the window
/// when it is restored or relaunched.
pub struct WinWindowSession {
    target_title: String,
    target_class: String,
    target_exe: String,
    any_fullscreen: bool,
    priority: WindowMatchPriority,
    capture_cursor: bool,
    client_area: bool,
    hwnd: Option<HWND>,
    last_fg_hwnd: Option<HWND>,
    last_fg_check: Instant,
    dxgi: Option<DxgiOutputDuplicator>,
    dxgi_failed_monitor: Option<HMONITOR>,
    using_dxgi_now: bool,
    cursor_blitter: CursorBlitter,
    last_mouse_only_emit: Instant,
    wgc: Option<WgcWindowCapture>,
    wgc_failed_hwnd: Option<HWND>,
    surface: Option<OwnedDibSurface>,
    start_instant: Instant,
    status: CaptureStatus,
}

// SAFETY: `WinWindowSession` owns its `HWND` value (a process-wide Win32 identifier), its
// [`WgcWindowCapture`] session, and its [`OwnedDibSurface`] exclusively, accessed only via
// `&mut self`.
unsafe impl Send for WinWindowSession {}

impl WinWindowSession {
    /// Opens a window capture session matching `cfg.target_id` under `cfg.priority`.
    fn open(cfg: WindowCaptureConfig) -> CaptureResult<Self> {
        if cfg.target_id.as_str().trim().is_empty() {
            return Err(CaptureError::InvalidConfig(
                "window capture target_id cannot be empty".into(),
            ));
        }

        if is_any_fullscreen_target(cfg.target_id.as_str()) {
            let (hwnd, status) = match resolve_foreground_fullscreen_hwnd() {
                Some(h) => (Some(h), CaptureStatus::Active),
                None => (None, CaptureStatus::WaitingForTarget),
            };
            return Ok(Self {
                target_title: String::new(),
                target_class: String::new(),
                target_exe: String::new(),
                any_fullscreen: true,
                priority: cfg.priority,
                capture_cursor: cfg.capture_cursor,
                client_area: cfg.client_area,
                hwnd,
                last_fg_hwnd: hwnd,
                last_fg_check: Instant::now(),
                dxgi: None,
                dxgi_failed_monitor: None,
                using_dxgi_now: false,
                cursor_blitter: CursorBlitter::new(),
                last_mouse_only_emit: Instant::now() - MOUSE_ONLY_MIN_INTERVAL,
                wgc: None,
                wgc_failed_hwnd: None,
                surface: None,
                start_instant: Instant::now(),
                status,
            });
        }

        let (target_title, target_class, target_exe) =
            match decode_window_id(cfg.target_id.as_str()) {
                Some(parts) => parts,
                None => (cfg.target_id.0.clone(), String::new(), String::new()),
            };

        let (hwnd, status) = match resolve_window_hwnd(
            &target_title,
            &target_class,
            &target_exe,
            cfg.priority,
        ) {
            Some((h, is_minimized)) => (
                Some(h),
                if is_minimized {
                    CaptureStatus::WaitingForTarget
                } else {
                    CaptureStatus::Active
                },
            ),
            None => (None, CaptureStatus::WaitingForTarget),
        };

        Ok(Self {
            target_title,
            target_class,
            target_exe,
            any_fullscreen: false,
            priority: cfg.priority,
            capture_cursor: cfg.capture_cursor,
            client_area: cfg.client_area,
            hwnd,
            last_fg_hwnd: None,
            last_fg_check: Instant::now() - Duration::from_secs(1),
            dxgi: None,
            dxgi_failed_monitor: None,
            using_dxgi_now: false,
            cursor_blitter: CursorBlitter::new(),
            last_mouse_only_emit: Instant::now() - MOUSE_ONLY_MIN_INTERVAL,
            wgc: None,
            wgc_failed_hwnd: None,
            surface: None,
            start_instant: Instant::now(),
            status,
        })
    }

    /// Ensures `self.hwnd` points to a valid visible window, re-hooking if necessary.
    fn ensure_target_hwnd(&mut self) -> Option<HWND> {
        if self.any_fullscreen {
            // Fast path: only re-run fullscreen candidate Win32 queries when the foreground
            // HWND changes or every 150 ms so 240 Hz capture avoids ~14 Win32 syscalls/frame.
            let fg = unsafe { GetForegroundWindow() };
            if self.last_fg_hwnd == Some(fg)
                && self.last_fg_check.elapsed() < Duration::from_millis(150)
            {
                return self.hwnd;
            }
            self.last_fg_hwnd = Some(fg);
            self.last_fg_check = Instant::now();
            if is_window_fullscreen_candidate(fg) {
                self.hwnd = Some(fg);
                return Some(fg);
            }
            if let Some(prev) = self.hwnd
                && is_window_fullscreen_candidate(prev)
            {
                return Some(prev);
            }
            self.hwnd = None;
            return None;
        }

        if let Some(h) = self.hwnd {
            // SAFETY: `IsWindow` and `IsWindowVisible` safely test any `HWND`.
            let still_valid = unsafe { IsWindow(Some(h)).as_bool() && IsWindowVisible(h).as_bool() };
            if still_valid {
                return Some(h);
            }
            self.hwnd = None;
        }

        let (h, _minimized) = resolve_window_hwnd(
            &self.target_title,
            &self.target_class,
            &self.target_exe,
            self.priority,
        )?;
        self.hwnd = Some(h);
        Some(h)
    }

    /// Queries the screen-space origin and `(width, height)` of `hwnd`.
    fn query_window_geometry(&self, hwnd: HWND) -> Option<(i32, i32, u32, u32)> {
        let mut rect = RECT::default();
        if self.client_area {
            // SAFETY: `rect` is valid stack storage.
            if unsafe { GetClientRect(hwnd, &mut rect) }.is_err() {
                return None;
            }
            let width = rect.right.saturating_sub(rect.left).max(0) as u32;
            let height = rect.bottom.saturating_sub(rect.top).max(0) as u32;
            if width == 0 || height == 0 {
                return None;
            }
            let mut origin = POINT { x: 0, y: 0 };
            // SAFETY: `origin` is valid stack storage.
            let _ = unsafe { ClientToScreen(hwnd, &mut origin) };
            Some((origin.x, origin.y, width, height))
        } else {
            // SAFETY: `rect` is valid stack storage.
            if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
                return None;
            }
            let width = rect.right.saturating_sub(rect.left).max(0) as u32;
            let height = rect.bottom.saturating_sub(rect.top).max(0) as u32;
            if width == 0 || height == 0 {
                return None;
            }
            Some((rect.left, rect.top, width, height))
        }
    }
}

impl VideoCaptureSession for WinWindowSession {
    fn status(&self) -> CaptureStatus {
        self.status.clone()
    }

    fn set_cursor_visible(&mut self, visible: bool) -> CaptureResult<()> {
        self.capture_cursor = visible;
        if let Some(wgc) = self.wgc.as_mut() {
            wgc.set_cursor_visible(visible);
        }
        Ok(())
    }

    fn try_next_frame(&mut self) -> CaptureResult<Option<CapturedVideoFrame>> {
        let mut buf = Vec::new();
        self.try_next_frame_with_buf(&mut buf)
    }

    fn wait_for_frame(&self, timeout: Duration) -> bool {
        if self.using_dxgi_now {
            // DXGI `AcquireNextFrame(4, ...)` already waited in the kernel for the next flip.
            return true;
        }
        if let Some(wgc) = &self.wgc {
            wgc.wait_for_frame(timeout)
        } else {
            std::thread::sleep(timeout);
            false
        }
    }

    fn try_next_frame_with_buf(
        &mut self,
        reuse: &mut Vec<u8>,
    ) -> CaptureResult<Option<CapturedVideoFrame>> {
        let Some(hwnd) = self.ensure_target_hwnd() else {
            self.dxgi = None;
            self.using_dxgi_now = false;
            self.wgc = None;
            self.wgc_failed_hwnd = None;
            self.status = CaptureStatus::WaitingForTarget;
            return Ok(None);
        };

        // SAFETY: `hwnd` was validated by `IsWindow`.
        if unsafe { IsIconic(hwnd) }.as_bool() {
            self.using_dxgi_now = false;
            self.status = CaptureStatus::WaitingForTarget;
            return Ok(None);
        }

        // Ultra-fast 240/300+ Hz path: when the target game/app window is in the foreground
        // (unoccluded on its monitor), capture directly from the monitor's hardware DXGI
        // Desktop Duplication flip chain cropped to the exact client area. This bypasses
        // Windows 11's 60 Hz DWM WGC window-thumbnail throttle on OpenGL/Vulkan/DX games,
        // and seamlessly falls back to WGC whenever the user switches to another window.
        let is_foreground = unsafe { GetForegroundWindow() } == hwnd;
        if is_foreground {
            let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
            if !hmon.is_invalid()
                && self.dxgi_failed_monitor != Some(hmon)
                && let Some((origin_x, origin_y, win_w, win_h)) = self.query_window_geometry(hwnd)
            {
                if self
                    .dxgi
                    .as_ref()
                    .is_some_and(|d| d.hmonitor != hmon || d.is_lost())
                {
                    self.dxgi = None;
                }
                if self.dxgi.is_none() {
                    match DxgiOutputDuplicator::open_for_monitor(hmon) {
                        Ok(d) => {
                            debug!(hwnd = ?hwnd, "engaged 240/300Hz DXGI fast-path for foreground window");
                            self.dxgi = Some(d);
                        }
                        Err(err) => {
                            debug!(error = %err, "DXGI foreground fast-path unavailable; using WGC");
                            self.dxgi_failed_monitor = Some(hmon);
                        }
                    }
                }
                if let Some(dxgi) = self.dxgi.as_mut() {
                    let mon = dxgi.monitor_rect;
                    let mon_w = (mon.right - mon.left).max(0) as u32;
                    let mon_h = (mon.bottom - mon.top).max(0) as u32;
                    let rel_x = origin_x - mon.left;
                    let rel_y = origin_y - mon.top;
                    if rel_x >= -8 && rel_y >= -8 && mon_w > 0 && mon_h > 0 {
                        let crop_x = rel_x.max(0) as u32;
                        let crop_y = rel_y.max(0) as u32;
                        let avail_w = mon_w.saturating_sub(crop_x);
                        let avail_h = mon_h.saturating_sub(crop_y);
                        let cw = win_w.min(avail_w);
                        let ch = win_h.min(avail_h);
                        if cw > 0 && ch > 0 {
                            self.using_dxgi_now = true;
                            // Release any idle WGC session immediately so DWM stops duplicating
                            // 3 full-res VRAM surfaces and firing FrameArrived callbacks behind DXGI.
                            if self.wgc.is_some() {
                                self.wgc = None;
                            }
                            self.status = CaptureStatus::Active;
                            let frame_origin_x = mon.left + crop_x as i32;
                            let frame_origin_y = mon.top + crop_y as i32;
                            match dxgi.try_grab_subrect_bgra(crop_x, crop_y, cw, ch, 4, reuse) {
                                DxgiGrabResult::Frame(fw, fh) => {
                                    let mut data = std::mem::take(reuse);
                                    let cursor = if self.capture_cursor {
                                        self.cursor_blitter.composite_into_bgra(
                                            &mut data,
                                            frame_origin_x,
                                            frame_origin_y,
                                            fw,
                                            fh,
                                        )
                                    } else {
                                        None
                                    };
                                    let timestamp_ns = self.start_instant.elapsed().as_nanos() as u64;
                                    return Ok(Some(CapturedVideoFrame {
                                        timestamp_ns,
                                        width: fw,
                                        height: fh,
                                        format: CapturePixelFormat::Bgra8,
                                        color_space: ColorSpace::Srgb,
                                        color_range: ColorRange::Full,
                                        data,
                                        cursor,
                                    }));
                                }
                                DxgiGrabResult::MouseOnly => {
                                    if self.capture_cursor
                                        && self.last_mouse_only_emit.elapsed() >= MOUSE_ONLY_MIN_INTERVAL
                                        && let Some((fw, fh)) = dxgi.try_reread_last_bgra(reuse)
                                    {
                                        let mut data = std::mem::take(reuse);
                                        let cursor = self.cursor_blitter.composite_into_bgra(
                                            &mut data,
                                            frame_origin_x,
                                            frame_origin_y,
                                            fw,
                                            fh,
                                        );
                                        self.last_mouse_only_emit = Instant::now();
                                        let timestamp_ns =
                                            self.start_instant.elapsed().as_nanos() as u64;
                                        return Ok(Some(CapturedVideoFrame {
                                            timestamp_ns,
                                            width: fw,
                                            height: fh,
                                            format: CapturePixelFormat::Bgra8,
                                            color_space: ColorSpace::Srgb,
                                            color_range: ColorRange::Full,
                                            data,
                                            cursor,
                                        }));
                                    }
                                    if !dxgi.is_lost() {
                                        return Ok(None);
                                    }
                                    self.dxgi = None;
                                    self.using_dxgi_now = false;
                                }
                                DxgiGrabResult::NoChange => {
                                    if !dxgi.is_lost() {
                                        return Ok(None);
                                    }
                                    self.dxgi = None;
                                    self.using_dxgi_now = false;
                                }
                            }
                        }
                    }
                }
            }
        } else {
            self.using_dxgi_now = false;
        }

        // Re-initialize WGC whenever the hooked window handle changes or the D3D11 device resets.
        if self
            .wgc
            .as_ref()
            .is_some_and(|w| w.hwnd != hwnd || w.is_device_lost())
        {
            self.wgc = None;
        }
        if self.wgc_failed_hwnd.is_some_and(|failed| failed != hwnd) {
            self.wgc_failed_hwnd = None;
        }

        // Primary capture path: native Windows Graphics Capture (WGC) via D3D11.
        if self.wgc.is_none() && self.wgc_failed_hwnd != Some(hwnd) {
            match WgcWindowCapture::open(hwnd, self.capture_cursor) {
                Ok(cap) => {
                    debug!(
                        hwnd = ?hwnd,
                        "initialized native Windows Graphics Capture (WGC) for window"
                    );
                    self.wgc = Some(cap);
                    self.surface = None;
                }
                Err(err) => {
                    debug!(
                        hwnd = ?hwnd,
                        error = %err,
                        "WGC unavailable for window; falling back to PrintWindow/BitBlt"
                    );
                    self.wgc_failed_hwnd = Some(hwnd);
                }
            }
        }

        if let Some(wgc) = self.wgc.as_mut() {
            self.status = CaptureStatus::Active;
            if let Some((width, height)) = wgc.try_grab_bgra(self.client_area, reuse) {
                let data = std::mem::take(reuse);
                let timestamp_ns = self.start_instant.elapsed().as_nanos() as u64;
                return Ok(Some(CapturedVideoFrame {
                    timestamp_ns,
                    width,
                    height,
                    format: CapturePixelFormat::Bgra8,
                    color_space: ColorSpace::Srgb,
                    color_range: ColorRange::Full,
                    data,
                    cursor: None,
                }));
            }
            if wgc.is_device_lost() {
                warn!("WGC D3D11 device lost; will re-initialize on next poll");
                self.wgc = None;
            }
            // No new frame presented yet — return immediately without falling back to PrintWindow.
            return Ok(None);
        }

        // Fallback capture path (only when WGC initialization failed for this `hwnd`):
        // `PrintWindow(..., PW_RENDERFULLCONTENT)` with `BitBlt` fallback.
        let Some((origin_x, origin_y, width, height)) = self.query_window_geometry(hwnd) else {
            self.status = CaptureStatus::WaitingForTarget;
            return Ok(None);
        };

        // Allocate or resize the backing DIB surface to match the live window geometry.
        let needs_alloc = self
            .surface
            .as_ref()
            .is_none_or(|s| s.dimensions() != (width, height));
        if needs_alloc {
            let desktop_dc = OwnedScreenDc::desktop()?;
            self.surface = Some(OwnedDibSurface::new(desktop_dc.hdc, width, height)?);
        }

        let surface = self
            .surface
            .as_ref()
            .expect("surface allocated above");

        let mut flags = PW_RENDERFULLCONTENT;
        if self.client_area {
            flags |= PW_CLIENTONLY;
        }

        // SAFETY: `hwnd` and `surface.mem_dc()` are valid handles.
        let printed = unsafe { PrintWindow(hwnd.0, surface.mem_dc().0, flags) } != 0;

        if !printed {
            // Fallback path: `BitBlt` from the window DC (client area) or desktop DC (full window).
            let fallback_ok = if self.client_area {
                OwnedScreenDc::for_window(Some(hwnd)).and_then(|win_dc| {
                    // SAFETY: Both DCs are valid for the duration of the blit.
                    unsafe {
                        BitBlt(
                            surface.mem_dc(),
                            0,
                            0,
                            width as i32,
                            height as i32,
                            Some(win_dc.hdc),
                            0,
                            0,
                            SRCCOPY,
                        )
                    }
                    .map_err(|err| CaptureError::Platform(format!("window BitBlt failed: {err}")))
                })
            } else {
                OwnedScreenDc::desktop().and_then(|desk_dc| {
                    // SAFETY: Both DCs are valid for the duration of the blit.
                    unsafe {
                        BitBlt(
                            surface.mem_dc(),
                            0,
                            0,
                            width as i32,
                            height as i32,
                            Some(desk_dc.hdc),
                            origin_x,
                            origin_y,
                            ROP_CODE(SRCCOPY.0 | CAPTUREBLT.0),
                        )
                    }
                    .map_err(|err| CaptureError::Platform(format!("desktop BitBlt failed: {err}")))
                })
            };

            if let Err(err) = fallback_ok {
                // Window may have just closed between `IsWindow` and capture.
                // SAFETY: Safe handle check.
                if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
                    self.hwnd = None;
                    self.wgc_failed_hwnd = None;
                    self.status = CaptureStatus::WaitingForTarget;
                    return Ok(None);
                }
                self.status = CaptureStatus::Failed(err.to_string());
                return Err(err);
            }
        }

        let cursor = if self.capture_cursor {
            composite_cursor_if_visible(surface.mem_dc(), origin_x, origin_y, width, height)
        } else {
            None
        };

        let bgra_slice = surface.as_bgra_slice();
        reuse.clear();
        reuse.extend_from_slice(bgra_slice);
        let data = std::mem::take(reuse);
        let timestamp_ns = self.start_instant.elapsed().as_nanos() as u64;
        self.status = CaptureStatus::Active;

        Ok(Some(CapturedVideoFrame {
            timestamp_ns,
            width,
            height,
            format: CapturePixelFormat::Bgra8,
            color_space: ColorSpace::Srgb,
            color_range: ColorRange::Full,
            data,
            cursor,
        }))
    }
}

// ---------------------------------------------------------------------------
// Live Audio Capture Session (cpal / WASAPI input + loopback)
// ---------------------------------------------------------------------------

/// Shared audio callback state pushed from `cpal` callbacks and drained by [`CpalAudioSession`].
struct SharedAudioQueue {
    chunks: Mutex<VecDeque<CapturedAudioChunk>>,
    status: Mutex<CaptureStatus>,
}

impl SharedAudioQueue {
    fn new() -> Self {
        Self {
            chunks: Mutex::new(VecDeque::with_capacity(16)),
            status: Mutex::new(CaptureStatus::Active),
        }
    }

    /// Pushes a chunk into the bounded queue, evicting the oldest chunk if full.
    fn push(&self, chunk: CapturedAudioChunk) {
        let mut guard = self.chunks.lock();
        if guard.len() >= MAX_QUEUED_AUDIO_CHUNKS {
            guard.pop_front();
        }
        guard.push_back(chunk);
    }

    /// Updates the session lifecycle status.
    fn set_status(&self, status: CaptureStatus) {
        *self.status.lock() = status;
    }
}

/// Initialization payload returned from the dedicated `cpal` audio worker thread.
struct AudioWorkerInit {
    sample_rate: u32,
    layout: SpeakerLayout,
}

/// Live `cpal` (WASAPI) audio input or desktop loopback capture session.
///
/// A dedicated worker thread creates, plays, and drops the thread-affine `cpal::Stream`,
/// ensuring WASAPI COM apartment rules are respected while [`CpalAudioSession`] stays `Send`.
/// Dropping [`CpalAudioSession`] stops the stream and joins the worker thread cleanly.
pub struct CpalAudioSession {
    shared: Arc<SharedAudioQueue>,
    sample_rate: u32,
    layout: SpeakerLayout,
    stop_tx: Option<mpsc::Sender<()>>,
    worker: Option<JoinHandle<()>>,
}

impl CpalAudioSession {
    /// Opens a `cpal` or WASAPI per-process loopback audio capture stream for `cfg`.
    ///
    /// Returns [`CaptureError::TargetNotFound`] cleanly when no matching or default audio
    /// device is present (for example on headless CI environments).
    fn open(cfg: AudioCaptureConfig) -> CaptureResult<Self> {
        let shared = Arc::new(SharedAudioQueue::new());
        let shared_worker = Arc::clone(&shared);
        let (init_tx, init_rx) = mpsc::sync_channel::<CaptureResult<AudioWorkerInit>>(1);
        let (stop_tx, stop_rx) = mpsc::channel::<()>();

        let worker = thread::Builder::new()
            .name("robs-cpal-capture".into())
            .spawn(move || {
                audio_worker_main(cfg, shared_worker, init_tx, stop_rx);
            })
            .map_err(|err| {
                CaptureError::Platform(format!("failed to spawn audio capture thread: {err}"))
            })?;

        let init = match init_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(info)) => info,
            Ok(Err(err)) => {
                drop(stop_tx);
                let _ = worker.join();
                return Err(err);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                drop(stop_tx);
                warn!("audio capture worker initialization timed out after 3s");
                return Err(CaptureError::Platform(
                    "audio capture initialization timed out".into(),
                ));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                drop(stop_tx);
                let _ = worker.join();
                return Err(CaptureError::Platform(
                    "audio capture worker exited unexpectedly during initialization".into(),
                ));
            }
        };

        Ok(Self {
            shared,
            sample_rate: init.sample_rate,
            layout: init.layout,
            stop_tx: Some(stop_tx),
            worker: Some(worker),
        })
    }
}

impl AudioCaptureSession for CpalAudioSession {
    fn status(&self) -> CaptureStatus {
        self.shared.status.lock().clone()
    }

    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn layout(&self) -> SpeakerLayout {
        self.layout
    }

    fn drain_chunks(&mut self, out: &mut Vec<CapturedAudioChunk>) -> CaptureResult<()> {
        let mut guard = self.shared.chunks.lock();
        out.extend(guard.drain(..));
        Ok(())
    }
}

impl Drop for CpalAudioSession {
    fn drop(&mut self) {
        // Closing `stop_tx` wakes `stop_rx.recv()` on the worker thread so the stream
        // pauses and drops on its creating thread before we join.
        drop(self.stop_tx.take());
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

/// Parsed Windows Core Audio MMDevice endpoint identifier.
///
/// Windows represents audio endpoints as `"{0.0.<flow>.00000000}.{<guid>}"`, where `<flow>` is
/// `0` for render (output/loopback) endpoints and `1` for capture (microphone/input) endpoints.
#[derive(Clone, Debug, PartialEq, Eq)]
struct MmDeviceId {
    /// `true` for render/loopback (`{0.0.0.*}`), `false` for capture/input (`{0.0.1.*}`).
    is_loopback: bool,
    /// Brace-enclosed endpoint GUID (for example `"{2eda8f47-303d-43af-b7cd-63f79ab3191c}"`).
    guid: String,
}

/// Parses a Windows Core Audio MMDevice endpoint ID string saved by OBS Studio.
fn parse_mmdevice_id(raw: &str) -> Option<MmDeviceId> {
    let trimmed = raw.trim();
    let (prefix, guid_tail) = trimmed.split_once("}.{")?;
    let flow_rest = prefix.strip_prefix("{0.0.")?;
    let is_loopback = if flow_rest.starts_with("0.") {
        true
    } else if flow_rest.starts_with("1.") {
        false
    } else {
        return None;
    };

    let guid_inner = guid_tail.strip_suffix('}')?;
    if guid_inner.is_empty()
        || !guid_inner
            .chars()
            .all(|c| c.is_ascii_hexdigit() || c == '-')
    {
        return None;
    }

    Some(MmDeviceId {
        is_loopback,
        guid: format!("{{{guid_inner}}}"),
    })
}

/// Reads a `REG_SZ` / `REG_EXPAND_SZ` string value from `HKEY_LOCAL_MACHINE\<subkey>\<value>`.
fn read_hklm_string(subkey: &str, value_name: &str) -> Option<String> {
    let subkey_w = to_wide_null(subkey);
    let value_w = to_wide_null(value_name);
    let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ;

    let mut byte_len: u32 = 0;
    // SAFETY: Querying required byte length with `pvdata = None` is safe.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey_w.as_ptr()),
            PCWSTR(value_w.as_ptr()),
            flags,
            None,
            None,
            Some(&mut byte_len),
        )
    };
    if status.is_err() || byte_len < 2 {
        return None;
    }

    let u16_len = (byte_len as usize).div_ceil(2);
    let mut buf = vec![0u16; u16_len];
    let mut actual_bytes = (buf.len() * 2) as u32;
    // SAFETY: `buf` is writable for `actual_bytes` bytes.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey_w.as_ptr()),
            PCWSTR(value_w.as_ptr()),
            flags,
            None,
            Some(buf.as_mut_ptr().cast::<c_void>()),
            Some(&mut actual_bytes),
        )
    };
    if status.is_err() {
        return None;
    }

    let s = wide_z_to_string(&buf);
    (!s.trim().is_empty()).then_some(s)
}

/// Looks up an MMDevice endpoint's friendly name via Core Audio `IMMDeviceEnumerator`.
fn lookup_mmdevice_friendly_name_com(endpoint_id: &str) -> Option<String> {
    let _com = ComInitGuard::init_mta().ok()?;
    // SAFETY: COM is initialized on this thread; `MMDeviceEnumerator` is a standard system CLSID.
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.ok()?;
    let id_w = to_wide_null(endpoint_id);
    // SAFETY: `id_w` is a valid NUL-terminated UTF-16 string.
    let device = unsafe { enumerator.GetDevice(PCWSTR(id_w.as_ptr())) }.ok()?;
    // SAFETY: Opening a read-only property store on a valid `IMMDevice`.
    let store = unsafe { device.OpenPropertyStore(STGM_READ) }.ok()?;
    // SAFETY: `PKEY_Device_FriendlyName` is a valid constant property key.
    let mut prop = unsafe { store.GetValue(&PKEY_Device_FriendlyName) }.ok()?;

    let result = unsafe {
        if prop.Anonymous.Anonymous.vt == VT_LPWSTR {
            let pwstr = prop.Anonymous.Anonymous.Anonymous.pwszVal;
            if !pwstr.is_null() {
                pwstr.to_string().ok().filter(|s| !s.trim().is_empty())
            } else {
                None
            }
        } else {
            None
        }
    };

    // SAFETY: `prop` was initialized by `IPropertyStore::GetValue`.
    let _ = unsafe { PropVariantClear(&mut prop) };
    result
}

/// Looks up an MMDevice endpoint's friendly name from the Windows Registry (`MMDevices\Audio`).
fn lookup_mmdevice_friendly_name_registry(parsed: &MmDeviceId) -> Option<String> {
    let flow_dir = if parsed.is_loopback {
        "Render"
    } else {
        "Capture"
    };
    let subkey = format!(
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\{flow_dir}\{}\Properties",
        parsed.guid
    );

    // Direct `PKEY_Device_FriendlyName` if persisted in the registry.
    if let Some(friendly) = read_hklm_string(&subkey, "{a45c254e-df1c-4efd-8020-67d146a850e0},14") {
        return Some(friendly);
    }

    // Standard Windows synthesis: "<DeviceDesc> (<InterfaceFriendlyName>)".
    let desc = read_hklm_string(&subkey, "{a45c254e-df1c-4efd-8020-67d146a850e0},2");
    let iface = read_hklm_string(&subkey, "{b3f8fa53-0004-438e-9003-51a46e139bfc},6");
    match (desc, iface) {
        (Some(d), Some(i)) => Some(format!("{d} ({i})")),
        (Some(d), None) => Some(d),
        (None, Some(i)) => Some(i),
        (None, None) => None,
    }
}

/// Resolves a Windows MMDevice endpoint ID to the friendly name reported by `cpal`.
fn lookup_mmdevice_friendly_name(raw_id: &str, parsed: &MmDeviceId) -> Option<String> {
    lookup_mmdevice_friendly_name_com(raw_id)
        .or_else(|| lookup_mmdevice_friendly_name_registry(parsed))
}

/// Resolves a `cpal::Device` and whether it should be opened as WASAPI loopback.
fn resolve_cpal_device(target: &AudioCaptureTarget) -> CaptureResult<(cpal::Device, bool)> {
    let host = cpal::default_host();

    match target {
        AudioCaptureTarget::DefaultInput => {
            let dev = host.default_input_device().ok_or_else(|| {
                CaptureError::TargetNotFound("no default audio input device available".into())
            })?;
            Ok((dev, false))
        }
        AudioCaptureTarget::DefaultOutput => {
            let dev = host.default_output_device().ok_or_else(|| {
                CaptureError::TargetNotFound("no default audio output device available".into())
            })?;
            Ok((dev, true))
        }
        AudioCaptureTarget::Device(id) => {
            let raw = id.as_str().trim();
            if raw.is_empty() || raw.eq_ignore_ascii_case("default") {
                if let Some(dev) = host.default_input_device() {
                    return Ok((dev, false));
                }
                if let Some(dev) = host.default_output_device() {
                    return Ok((dev, true));
                }
                return Err(CaptureError::TargetNotFound(
                    "no default audio device available".into(),
                ));
            }
            if let Some(name) = raw.strip_prefix(AUDIO_INPUT_PREFIX) {
                let name = name.trim();
                if name.is_empty() || name.eq_ignore_ascii_case("default") {
                    let dev = host.default_input_device().ok_or_else(|| {
                        CaptureError::TargetNotFound(
                            "no default audio input device available".into(),
                        )
                    })?;
                    return Ok((dev, false));
                }
                return find_device_by_name(host.input_devices(), name, false, raw);
            }
            if let Some(name) = raw.strip_prefix(AUDIO_OUTPUT_PREFIX) {
                let name = name.trim();
                if name.is_empty() || name.eq_ignore_ascii_case("default") {
                    let dev = host.default_output_device().ok_or_else(|| {
                        CaptureError::TargetNotFound(
                            "no default audio output device available".into(),
                        )
                    })?;
                    return Ok((dev, true));
                }
                return find_device_by_name(host.output_devices(), name, true, raw);
            }
            if let Some(mm) = parse_mmdevice_id(raw) {
                if let Some(friendly) = lookup_mmdevice_friendly_name(raw, &mm) {
                    let found = if mm.is_loopback {
                        find_device_by_name(host.output_devices(), &friendly, true, raw)
                    } else {
                        find_device_by_name(host.input_devices(), &friendly, false, raw)
                    };
                    if let Ok(resolved) = found {
                        return Ok(resolved);
                    }
                    debug!(
                        endpoint_id = %raw,
                        friendly_name = %friendly,
                        is_loopback = mm.is_loopback,
                        "MMDevice endpoint is not currently active; falling back to system default"
                    );
                } else {
                    debug!(
                        endpoint_id = %raw,
                        is_loopback = mm.is_loopback,
                        "MMDevice endpoint GUID not found on this system; falling back to system default"
                    );
                }

                return if mm.is_loopback {
                    host.default_output_device()
                        .map(|dev| (dev, true))
                        .ok_or_else(|| {
                            CaptureError::TargetNotFound(format!(
                                "MMDevice '{raw}' unavailable and no default audio output device"
                            ))
                        })
                } else {
                    host.default_input_device()
                        .map(|dev| (dev, false))
                        .ok_or_else(|| {
                            CaptureError::TargetNotFound(format!(
                                "MMDevice '{raw}' unavailable and no default audio input device"
                            ))
                        })
                };
            }

            // Unprefixed device name: try input endpoints first, then output loopback endpoints.
            if let Ok(found) = find_device_by_name(host.input_devices(), raw, false, raw) {
                return Ok(found);
            }
            find_device_by_name(host.output_devices(), raw, true, raw)
        }
        AudioCaptureTarget::ProcessWindow { .. } => {
            let dev = host.default_output_device().ok_or_else(|| {
                CaptureError::TargetNotFound(
                    "no default audio output device available for process loopback fallback".into(),
                )
            })?;
            Ok((dev, true))
        }
    }
}

/// Searches a `cpal` device iterator for an endpoint matching `expected_name`
/// (preferring exact matches, then case-insensitive matches).
fn find_device_by_name<I>(
    iter_res: Result<I, cpal::DevicesError>,
    expected_name: &str,
    is_loopback: bool,
    original_id: &str,
) -> CaptureResult<(cpal::Device, bool)>
where
    I: Iterator<Item = cpal::Device>,
{
    let iter = iter_res.map_err(|_| CaptureError::TargetNotFound(original_id.to_owned()))?;
    let mut ci_match: Option<cpal::Device> = None;
    for dev in iter {
        if let Ok(name) = dev.name() {
            if name == expected_name {
                return Ok((dev, is_loopback));
            }
            if ci_match.is_none() && name.eq_ignore_ascii_case(expected_name) {
                ci_match = Some(dev);
            }
        }
    }
    if let Some(dev) = ci_match {
        return Ok((dev, is_loopback));
    }
    Err(CaptureError::TargetNotFound(original_id.to_owned()))
}

// ---------------------------------------------------------------------------
// Windows 10 20348+ Per-Process WASAPI Loopback
// ---------------------------------------------------------------------------

/// Agile COM completion handler signaling a Win32 event when `ActivateAudioInterfaceAsync` completes.
#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct ProcessLoopbackActivationHandler {
    done_event: HANDLE,
}

impl IAgileObject_Impl for ProcessLoopbackActivationHandler_Impl {}

impl IActivateAudioInterfaceCompletionHandler_Impl for ProcessLoopbackActivationHandler_Impl {
    fn ActivateCompleted(
        &self,
        _activateoperation: Ref<'_, IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        // SAFETY: `done_event` remains alive until the caller finishes waiting on it.
        unsafe { SetEvent(self.done_event) }
    }
}

/// Active Windows 10 20348+ per-process WASAPI loopback client bound to a target PID.
struct ProcessLoopbackClient {
    audio_client: IAudioClient,
    capture_client: IAudioCaptureClient,
    sample_event: OwnedKernelHandle,
    sample_rate: u32,
    channels: usize,
    layout: SpeakerLayout,
}

/// Attempts to activate and start a Windows 10 20348+ per-process WASAPI loopback capture client
/// targeting `pid` and its child process tree.
fn try_open_process_loopback(pid: u32) -> Result<ProcessLoopbackClient, String> {
    // SAFETY: Creating an unnamed manual-reset Win32 event.
    let done_event = OwnedKernelHandle(
        unsafe { CreateEventW(None, true, false, None) }
            .map_err(|err| format!("CreateEventW failed: {err}"))?,
    );

    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };

    // Wrap in `ManuallyDrop` because `blob.pBlobData` borrows `params` on the stack;
    // running `PropVariantClear` would erroneously try to `CoTaskMemFree` stack memory.
    let propvar = ManuallyDrop::new(PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_BLOB,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 {
                    blob: BLOB {
                        cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                        pBlobData: (&mut params as *mut AUDIOCLIENT_ACTIVATION_PARAMS).cast::<u8>(),
                    },
                },
            }),
        },
    });

    let handler: IActivateAudioInterfaceCompletionHandler = ProcessLoopbackActivationHandler {
        done_event: done_event.0,
    }
    .into();

    // SAFETY: `propvar` and `params` remain alive across the synchronous wait below.
    let operation = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*propvar as *const PROPVARIANT),
            &handler,
        )
    }
    .map_err(|err| format!("ActivateAudioInterfaceAsync failed: {err}"))?;

    // SAFETY: `done_event.0` is a valid event handle; bounded 2s wait avoids hangs.
    let wait_res = unsafe { WaitForSingleObject(done_event.0, 2_000) };
    if wait_res != WAIT_OBJECT_0 {
        return Err("timed out waiting for WASAPI process loopback activation".into());
    }

    let mut activate_hr = HRESULT(0);
    let mut activated_unk: Option<IUnknown> = None;
    // SAFETY: `operation` has signaled completion.
    unsafe { operation.GetActivateResult(&mut activate_hr, &mut activated_unk) }
        .map_err(|err| format!("GetActivateResult failed: {err}"))?;
    activate_hr
        .ok()
        .map_err(|err| format!("process loopback activation HRESULT failed: {err}"))?;

    let audio_client: IAudioClient = activated_unk
        .ok_or_else(|| "ActivateAudioInterfaceAsync returned null interface".to_owned())?
        .cast()
        .map_err(|err| format!("QI for IAudioClient failed: {err}"))?;

    let sample_rate = PROCESS_LOOPBACK_SAMPLE_RATE;
    let channels = PROCESS_LOOPBACK_CHANNELS;
    let bits_per_sample: u16 = 32;
    let block_align = channels * (bits_per_sample / 8);
    let format = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT_TAG,
        nChannels: channels,
        nSamplesPerSec: sample_rate,
        nAvgBytesPerSec: sample_rate * u32::from(block_align),
        nBlockAlign: block_align,
        wBitsPerSample: bits_per_sample,
        cbSize: 0,
    };

    // 20 ms shared-mode loopback buffer (in 100-nanosecond units).
    let buffer_duration_hns: i64 = 200_000;
    // SAFETY: `format` is a valid `WAVEFORMATEX` matching 32-bit IEEE float stereo PCM.
    unsafe {
        audio_client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            buffer_duration_hns,
            0,
            &format,
            None,
        )
    }
    .map_err(|err| format!("IAudioClient::Initialize failed: {err}"))?;

    // SAFETY: Creating an auto-reset Win32 event for WASAPI sample notifications.
    let sample_event = OwnedKernelHandle(
        unsafe { CreateEventW(None, false, false, None) }
            .map_err(|err| format!("CreateEventW for sample callback failed: {err}"))?,
    );
    // SAFETY: `sample_event.0` stays alive for the lifetime of `ProcessLoopbackClient`.
    unsafe { audio_client.SetEventHandle(sample_event.0) }
        .map_err(|err| format!("IAudioClient::SetEventHandle failed: {err}"))?;

    // SAFETY: Acquiring capture service from initialized `IAudioClient`.
    let capture_client: IAudioCaptureClient = unsafe { audio_client.GetService() }
        .map_err(|err| format!("IAudioClient::GetService(IAudioCaptureClient) failed: {err}"))?;

    // SAFETY: Starting the initialized WASAPI capture stream.
    unsafe { audio_client.Start() }.map_err(|err| format!("IAudioClient::Start failed: {err}"))?;

    Ok(ProcessLoopbackClient {
        audio_client,
        capture_client,
        sample_event,
        sample_rate,
        channels: usize::from(channels),
        layout: channels_to_speaker_layout(usize::from(channels)),
    })
}

/// Runs the event-driven capture loop for an active [`ProcessLoopbackClient`] until `stop_rx` signals.
fn run_process_loopback_loop(
    client: ProcessLoopbackClient,
    use_device_timing: bool,
    shared: Arc<SharedAudioQueue>,
    stop_rx: mpsc::Receiver<()>,
) {
    // Elevate real-time WASAPI loopback thread priority so heavy 3D game CPU load never
    // starves the 20 ms capture buffer and causes audible dropouts.
    // SAFETY: `GetCurrentThread` + `SetThreadPriority` is safe on the current worker thread.
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
    let start_instant = Instant::now();
    let mut total_frames: u64 = 0;

    loop {
        match stop_rx.try_recv() {
            Ok(()) | Err(mpsc::TryRecvError::Disconnected) => break,
            Err(mpsc::TryRecvError::Empty) => {}
        }

        // Wait up to 20 ms for WASAPI to deliver the next audio packet.
        // SAFETY: `sample_event.0` is a valid event handle owned by `client`.
        let _ = unsafe { WaitForSingleObject(client.sample_event.0, 20) };

        loop {
            // SAFETY: `capture_client` is active and valid on this worker thread.
            let packet_frames = match unsafe { client.capture_client.GetNextPacketSize() } {
                Ok(n) => n,
                Err(err) => {
                    warn!(error = %err, "process loopback GetNextPacketSize failed");
                    shared.set_status(CaptureStatus::Failed(err.to_string()));
                    // SAFETY: Stopping client before exiting loop.
                    let _ = unsafe { client.audio_client.Stop() };
                    return;
                }
            };
            if packet_frames == 0 {
                break;
            }

            let mut data_ptr: *mut u8 = std::ptr::null_mut();
            let mut num_frames: u32 = 0;
            let mut flags: u32 = 0;
            // SAFETY: Output pointers are valid stack storage.
            if let Err(err) = unsafe {
                client
                    .capture_client
                    .GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
            } {
                warn!(error = %err, "process loopback GetBuffer failed");
                shared.set_status(CaptureStatus::Failed(err.to_string()));
                let _ = unsafe { client.audio_client.Stop() };
                return;
            }

            let frames = num_frames as usize;
            if frames > 0 {
                let is_silent_flag = (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0;
                let (planes, captured_frames, is_silent) =
                    if is_silent_flag || data_ptr.is_null() {
                        (vec![vec![0.0_f32; frames]; client.layout.channels()], frames, true)
                    } else {
                        let sample_count = frames.saturating_mul(client.channels);
                        // SAFETY: WASAPI guarantees `data_ptr` points to `frames * channels`
                        // contiguous IEEE `f32` samples until `ReleaseBuffer` is called.
                        let samples = unsafe {
                            std::slice::from_raw_parts(data_ptr.cast::<f32>(), sample_count)
                        };
                        deinterleave_to_planar(samples, client.channels, client.layout, |s| s)
                    };

                if captured_frames > 0 {
                    let timestamp_ns = if use_device_timing {
                        let ts = ((u128::from(total_frames) * 1_000_000_000u128)
                            / u128::from(client.sample_rate.max(1)))
                            as u64;
                        total_frames = total_frames.saturating_add(captured_frames as u64);
                        ts
                    } else {
                        start_instant.elapsed().as_nanos() as u64
                    };

                    shared.push(CapturedAudioChunk {
                        timestamp_ns,
                        sample_rate: client.sample_rate,
                        layout: client.layout,
                        frames: captured_frames,
                        planes,
                        is_silent,
                    });
                }
            }

            // SAFETY: Matches the preceding successful `GetBuffer` call.
            if let Err(err) = unsafe { client.capture_client.ReleaseBuffer(num_frames) } {
                warn!(error = %err, "process loopback ReleaseBuffer failed");
                break;
            }
        }
    }

    // SAFETY: Stopping the WASAPI stream cleanly before dropping `client`.
    let _ = unsafe { client.audio_client.Stop() };
}

/// Builds a `cpal` input stream (or WASAPI loopback stream when `device` is an output endpoint).
fn build_cpal_capture_stream(
    device: &cpal::Device,
    stream_config: &StreamConfig,
    sample_format: SampleFormat,
    sample_rate: u32,
    layout: SpeakerLayout,
    use_device_timing: bool,
    shared: Arc<SharedAudioQueue>,
) -> CaptureResult<Stream> {
    let input_channels = stream_config.channels as usize;
    let start_instant = Instant::now();

    let err_shared = Arc::clone(&shared);
    let err_fn = move |err: cpal::StreamError| {
        warn!(error = %err, "cpal capture stream error");
        err_shared.set_status(CaptureStatus::Failed(err.to_string()));
    };

    macro_rules! build_for_format {
        ($ty:ty, $conv:expr) => {{
            let q = Arc::clone(&shared);
            let mut emitted_frames: u64 = 0;
            device
                .build_input_stream(
                    stream_config,
                    move |data: &[$ty], _: &cpal::InputCallbackInfo| {
                        let (planes, frames, is_silent) =
                            deinterleave_to_planar(data, input_channels, layout, $conv);
                        if frames == 0 {
                            return;
                        }
                        let timestamp_ns = if use_device_timing {
                            let ts = ((u128::from(emitted_frames) * 1_000_000_000u128)
                                / u128::from(sample_rate.max(1)))
                                as u64;
                            emitted_frames = emitted_frames.saturating_add(frames as u64);
                            ts
                        } else {
                            start_instant.elapsed().as_nanos() as u64
                        };
                        q.push(CapturedAudioChunk {
                            timestamp_ns,
                            sample_rate,
                            layout,
                            frames,
                            planes,
                            is_silent,
                        });
                    },
                    err_fn,
                    None,
                )
                .map_err(|err| {
                    CaptureError::TargetNotFound(format!("failed to build audio stream: {err}"))
                })
        }};
    }

    match sample_format {
        SampleFormat::F32 => build_for_format!(f32, |s: f32| s),
        SampleFormat::F64 => build_for_format!(f64, |s: f64| s as f32),
        SampleFormat::I16 => build_for_format!(i16, |s: i16| f32::from(s) / 32_768.0),
        SampleFormat::U16 => {
            build_for_format!(u16, |s: u16| (f32::from(s) - 32_768.0) / 32_768.0)
        }
        SampleFormat::I32 => build_for_format!(i32, |s: i32| (s as f32) / 2_147_483_648.0),
        SampleFormat::U32 => {
            build_for_format!(u32, |s: u32| ((s as f64) - 2_147_483_648.0) as f32
                / 2_147_483_648.0)
        }
        SampleFormat::I8 => build_for_format!(i8, |s: i8| f32::from(s) / 128.0),
        SampleFormat::U8 => build_for_format!(u8, |s: u8| (f32::from(s) - 128.0) / 128.0),
        other => Err(CaptureError::Unsupported(format!(
            "unsupported cpal sample format: {other:?}"
        ))),
    }
}

/// Worker thread owning the thread-affine WASAPI / `cpal::Stream` until `stop_rx` disconnects.
fn audio_worker_main(
    cfg: AudioCaptureConfig,
    shared: Arc<SharedAudioQueue>,
    init_tx: mpsc::SyncSender<CaptureResult<AudioWorkerInit>>,
    stop_rx: mpsc::Receiver<()>,
) {
    // Native Windows 10 20348+ per-process WASAPI loopback for `ProcessWindow` targets.
    // Matches OBS Studio `wasapi_process_output_capture` behavior: never mixes full system
    // desktop audio when the target app is closed; waits silently in `WaitingForTarget` and
    // automatically hooks the process as soon as it launches.
    if let AudioCaptureTarget::ProcessWindow {
        ref target_id,
        priority,
    } = cfg.target
    {
        let info = AudioWorkerInit {
            sample_rate: PROCESS_LOOPBACK_SAMPLE_RATE,
            layout: channels_to_speaker_layout(usize::from(PROCESS_LOOPBACK_CHANNELS)),
        };

        if let Some(pid) = resolve_process_audio_pid(target_id.as_str(), priority)
            && let Ok(_com) = ComInitGuard::init_mta()
        {
            match try_open_process_loopback(pid) {
                Ok(client) => {
                    debug!(
                        target = %target_id,
                        pid,
                        sample_rate = client.sample_rate,
                        "opened native per-process WASAPI loopback capture"
                    );
                    shared.set_status(CaptureStatus::Active);
                    let _ = init_tx.send(Ok(AudioWorkerInit {
                        sample_rate: client.sample_rate,
                        layout: client.layout,
                    }));
                    run_process_loopback_loop(client, cfg.use_device_timing, shared, stop_rx);
                    return;
                }
                Err(err) => {
                    debug!(
                        target = %target_id,
                        pid,
                        error = %err,
                        "per-process WASAPI loopback activation failed; entering waiting state"
                    );
                }
            }
        } else {
            debug!(
                target = %target_id,
                "process audio target not currently running; waiting silently for target"
            );
        }

        shared.set_status(CaptureStatus::WaitingForTarget);
        let _ = init_tx.send(Ok(info));

        let _com = ComInitGuard::init_mta().ok();
        loop {
            match stop_rx.recv_timeout(Duration::from_millis(750)) {
                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }

            if let Some(pid) = resolve_process_audio_pid(target_id.as_str(), priority) {
                match try_open_process_loopback(pid) {
                    Ok(client) => {
                        debug!(
                            target = %target_id,
                            pid,
                            sample_rate = client.sample_rate,
                            "hooked native per-process WASAPI loopback capture after target launch"
                        );
                        shared.set_status(CaptureStatus::Active);
                        run_process_loopback_loop(
                            client,
                            cfg.use_device_timing,
                            Arc::clone(&shared),
                            stop_rx,
                        );
                        return;
                    }
                    Err(err) => {
                        debug!(
                            target = %target_id,
                            pid,
                            error = %err,
                            "per-process WASAPI loopback retry failed"
                        );
                    }
                }
            }
        }
    }

    let result = (|| -> CaptureResult<(Stream, AudioWorkerInit)> {
        let (device, is_loopback) = resolve_cpal_device(&cfg.target)?;

        // For WASAPI loopback on an output device, cpal requires `default_output_config()`.
        let supported = if is_loopback {
            device.default_output_config().map_err(|err| {
                CaptureError::TargetNotFound(format!("default output config unavailable: {err}"))
            })?
        } else {
            device.default_input_config().map_err(|err| {
                CaptureError::TargetNotFound(format!("default input config unavailable: {err}"))
            })?
        };

        let sample_rate = supported.sample_rate().0;
        let sample_format = supported.sample_format();
        let channels = supported.channels() as usize;
        let layout = channels_to_speaker_layout(channels);
        let stream_config: StreamConfig = supported.into();

        let stream = build_cpal_capture_stream(
            &device,
            &stream_config,
            sample_format,
            sample_rate,
            layout,
            cfg.use_device_timing,
            Arc::clone(&shared),
        )?;

        stream.play().map_err(|err| {
            CaptureError::TargetNotFound(format!("failed to start audio capture stream: {err}"))
        })?;

        Ok((
            stream,
            AudioWorkerInit {
                sample_rate,
                layout,
            },
        ))
    })();

    match result {
        Ok((stream, info)) => {
            let _ = init_tx.send(Ok(info));
            // Park until the session owner drops `stop_tx`.
            let _ = stop_rx.recv();
            let _ = stream.pause();
            drop(stream);
        }
        Err(err) => {
            shared.set_status(CaptureStatus::Failed(err.to_string()));
            let _ = init_tx.send(Err(err));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgra_to_opaque_rgba8_swaps_channels_and_sets_alpha_255() {
        let bgra = vec![10, 20, 30, 0, 255, 128, 64, 17];
        let rgba = bgra_to_opaque_rgba8(&bgra);
        assert_eq!(rgba, vec![30, 20, 10, 255, 64, 128, 255, 255]);
    }

    #[test]
    fn bgra_pitched_to_opaque_rgba8_handles_row_pitch_padding_and_edge_cases() {
        // 2x2 image with 12-byte row pitch (4 bytes of padding per row), and no trailing
        // padding after the final scanline (total slice length = 12 + 8 = 20 bytes).
        #[rustfmt::skip]
        let src = vec![
            // Row 0: (B=1, G=2, R=3, A=0), (B=4, G=5, R=6, A=12), 4 padding bytes
            1, 2, 3, 0,  4, 5, 6, 12,  0xDE, 0xAD, 0xBE, 0xEF,
            // Row 1: (B=7, G=8, R=9, A=99), (B=10, G=11, R=12, A=255)
            7, 8, 9, 99, 10, 11, 12, 255,
        ];
        let rgba = bgra_pitched_to_opaque_rgba8(&src, 2, 2, 12);
        assert_eq!(
            rgba,
            vec![
                3, 2, 1, 255, 6, 5, 4, 255,
                9, 8, 7, 255, 12, 11, 10, 255,
            ]
        );

        // Tightly packed rows (row_pitch == width * 4).
        let tight = vec![10, 20, 30, 0, 40, 50, 60, 0];
        assert_eq!(
            bgra_pitched_to_opaque_rgba8(&tight, 2, 1, 8),
            vec![30, 20, 10, 255, 60, 50, 40, 255]
        );

        // Degenerate dimensions or insufficient row pitch return empty cleanly.
        assert!(bgra_pitched_to_opaque_rgba8(&src, 0, 2, 12).is_empty());
        assert!(bgra_pitched_to_opaque_rgba8(&src, 2, 0, 12).is_empty());
        assert!(bgra_pitched_to_opaque_rgba8(&src, 2, 2, 4).is_empty());
    }

    #[test]
    fn wgc_window_capture_opens_and_polls_live_window_cleanly_when_available() {
        let live = enumerate_live_windows();
        let Some(target) = live.iter().find(|w| !w.is_minimized) else {
            return;
        };

        // On headless CI or restricted windows WGC may return Err, which is handled cleanly.
        let Ok(mut wgc) = WgcWindowCapture::open(target.hwnd, true) else {
            return;
        };

        wgc.set_cursor_visible(false);
        wgc.set_cursor_visible(true);

        // Poll a few times without blocking; if a frame arrives validate BGRA8 invariants.
        let mut bgra = Vec::new();
        for _ in 0..5 {
            if let Some((w, h)) = wgc.try_grab_bgra(true, &mut bgra) {
                assert!(w > 0 && h > 0);
                assert_eq!(bgra.len(), (w as usize) * (h as usize) * 4);
                break;
            }
            let _ = wgc.wait_for_frame(Duration::from_millis(10));
        }
    }

    #[test]
    fn channels_to_speaker_layout_maps_all_counts() {
        assert_eq!(channels_to_speaker_layout(1), SpeakerLayout::Mono);
        assert_eq!(channels_to_speaker_layout(2), SpeakerLayout::Stereo);
        assert_eq!(channels_to_speaker_layout(3), SpeakerLayout::Surround2_1);
        assert_eq!(channels_to_speaker_layout(4), SpeakerLayout::Surround4_0);
        assert_eq!(channels_to_speaker_layout(5), SpeakerLayout::Surround4_1);
        assert_eq!(channels_to_speaker_layout(6), SpeakerLayout::Surround5_1);
        assert_eq!(channels_to_speaker_layout(8), SpeakerLayout::Surround7_1);
        assert_eq!(channels_to_speaker_layout(0), SpeakerLayout::Stereo);
    }

    #[test]
    fn deinterleave_to_planar_separates_channels_and_detects_silence() {
        let stereo = [0.25_f32, -0.5, 0.75, -1.0];
        let (planes, frames, silent) =
            deinterleave_to_planar(&stereo, 2, SpeakerLayout::Stereo, |s| s);
        assert_eq!(frames, 2);
        assert!(!silent);
        assert_eq!(planes.len(), 2);
        assert_eq!(planes[0], vec![0.25, 0.75]);
        assert_eq!(planes[1], vec![-0.5, -1.0]);

        let quiet = [0.0_f32, 0.0, 0.0, 0.0];
        let (_, quiet_frames, is_silent) =
            deinterleave_to_planar(&quiet, 2, SpeakerLayout::Stereo, |s| s);
        assert_eq!(quiet_frames, 2);
        assert!(is_silent);
    }

    #[test]
    fn shared_audio_queue_bounds_capacity_by_dropping_oldest() {
        let queue = SharedAudioQueue::new();
        for i in 0..(MAX_QUEUED_AUDIO_CHUNKS + 5) {
            queue.push(CapturedAudioChunk {
                timestamp_ns: i as u64,
                sample_rate: 48_000,
                layout: SpeakerLayout::Stereo,
                frames: 0,
                planes: vec![Vec::new(), Vec::new()],
                is_silent: true,
            });
        }
        let guard = queue.chunks.lock();
        assert_eq!(guard.len(), MAX_QUEUED_AUDIO_CHUNKS);
        assert_eq!(guard.front().unwrap().timestamp_ns, 5);
        assert_eq!(
            guard.back().unwrap().timestamp_ns,
            (MAX_QUEUED_AUDIO_CHUNKS + 4) as u64
        );
    }

    #[test]
    fn windows_backend_enumerates_displays_windows_and_audio_safely() {
        let backend = WindowsCaptureBackend::new();
        assert_eq!(backend.name(), "windows");

        // Display enumeration must succeed (even on headless environments with 0 displays).
        let displays = backend
            .enumerator()
            .list_targets(CaptureKind::Display)
            .expect("display enumeration should not fail");
        for disp in &displays {
            assert_eq!(disp.kind, CaptureKind::Display);
            assert!(!disp.id.as_str().is_empty());
            if let TargetMetadata::Display { width, height, .. } = disp.metadata {
                assert!(width > 0 && height > 0);
            } else {
                panic!("expected Display metadata");
            }
        }

        // Window enumeration must produce valid OBS `title:class:exe` IDs.
        let windows = backend
            .enumerator()
            .list_targets(CaptureKind::Window)
            .expect("window enumeration should not fail");
        for win in &windows {
            assert_eq!(win.kind, CaptureKind::Window);
            let decoded = decode_window_id(win.id.as_str())
                .expect("every enumerated window ID must decode as title:class:exe");
            if let TargetMetadata::Window {
                ref title,
                ref class_name,
                ref executable,
                ..
            } = win.metadata
            {
                assert_eq!(&decoded.0, title);
                assert_eq!(&decoded.1, class_name);
                assert_eq!(&decoded.2, executable);
            } else {
                panic!("expected Window metadata");
            }
        }

        // Audio enumeration must succeed cleanly even when headless with zero audio hardware.
        let _inputs = backend
            .enumerator()
            .list_targets(CaptureKind::AudioInput)
            .expect("audio input enumeration should not fail");
        let _outputs = backend
            .enumerator()
            .list_targets(CaptureKind::AudioOutput)
            .expect("audio output enumeration should not fail");
    }

    #[test]
    fn windows_backend_handles_missing_targets_and_waiting_window_cleanly() {
        let backend = WindowsCaptureBackend::new();

        // Missing display returns TargetNotFound.
        let missing_disp = backend.open_display(DisplayCaptureConfig {
            target_id: CaptureTargetId::new(r"\\.\DISPLAY_NONEXISTENT_999"),
            capture_cursor: false,
            force_sdr: false,
        });
        assert!(matches!(missing_disp, Err(CaptureError::TargetNotFound(_))));

        // Non-existent window opens in WaitingForTarget and yields Ok(None) without crashing.
        let mut waiting_win = backend
            .open_window(WindowCaptureConfig {
                target_id: CaptureTargetId::new(
                    "ROBS_Nonexistent_Window_Title_9999:ROBS_NoClass_9999:robs_no_exe_9999.exe",
                ),
                priority: WindowMatchPriority::Class,
                capture_cursor: false,
                client_area: true,
            })
            .expect("missing window should open in WaitingForTarget");
        assert_eq!(waiting_win.status(), CaptureStatus::WaitingForTarget);
        assert!(waiting_win.try_next_frame().expect("poll").is_none());

        // Empty window target ID returns InvalidConfig.
        let empty_win = backend.open_window(WindowCaptureConfig {
            target_id: CaptureTargetId::new(""),
            priority: WindowMatchPriority::Class,
            capture_cursor: false,
            client_area: false,
        });
        assert!(matches!(empty_win, Err(CaptureError::InvalidConfig(_))));

        // Camera returns Unsupported for valid dimensions and InvalidConfig for zero dimensions.
        let bad_cam = backend.open_camera(CameraCaptureConfig {
            target_id: CaptureTargetId::new("cam:0"),
            width: 0,
            height: 480,
            fps: 30,
        });
        assert!(matches!(bad_cam, Err(CaptureError::InvalidConfig(_))));

        let unsup_cam = backend.open_camera(CameraCaptureConfig {
            target_id: CaptureTargetId::new("cam:0"),
            width: 640,
            height: 480,
            fps: 30,
        });
        assert!(matches!(unsup_cam, Err(CaptureError::Unsupported(_))));

        // Missing audio device returns TargetNotFound cleanly.
        let missing_audio = backend.open_audio(AudioCaptureConfig {
            target: AudioCaptureTarget::Device(CaptureTargetId::new(
                "wasapi:in:ROBS_NONEXISTENT_MIC_9999",
            )),
            use_device_timing: false,
        });
        assert!(matches!(
            missing_audio,
            Err(CaptureError::TargetNotFound(_))
        ));
    }

    #[test]
    fn windows_live_display_capture_produces_valid_rgba_frame_when_display_exists() {
        let backend = WindowsCaptureBackend::new();
        let displays = backend
            .enumerator()
            .list_targets(CaptureKind::Display)
            .expect("list displays");

        let Some(first) = displays.first() else {
            // Headless CI box with no display adapters attached — verify clean handling.
            return;
        };

        let mut session = backend
            .open_display(DisplayCaptureConfig {
                target_id: first.id.clone(),
                capture_cursor: true,
                force_sdr: false,
            })
            .expect("open primary display");

        assert_eq!(session.status(), CaptureStatus::Active);
        let Some(frame) = session.try_next_frame().expect("capture frame") else {
            // Locked/UAC/non-interactive desktop returns Ok(None) with PermissionDenied.
            assert_eq!(session.status(), CaptureStatus::PermissionDenied);
            return;
        };

        assert!(matches!(
            frame.format,
            CapturePixelFormat::Rgba8 | CapturePixelFormat::Bgra8
        ));
        assert!(frame.width > 0 && frame.height > 0);
        assert_eq!(
            frame.data.len(),
            (frame.width as usize) * (frame.height as usize) * 4
        );
        // Converted RGBA8 alpha channel is forced opaque (255) for all pixels.
        let rgba = frame.to_premultiplied_rgba8();
        assert_eq!(rgba[3], 255);

        session.set_cursor_visible(false).expect("disable cursor");
        let frame2 = session
            .try_next_frame()
            .expect("capture frame 2")
            .expect("second frame");
        assert!(frame2.cursor.is_none());
        assert!(frame2.timestamp_ns >= frame.timestamp_ns);
    }

    #[test]
    fn parse_mmdevice_id_handles_render_capture_and_rejects_invalid_strings() {
        let cap = parse_mmdevice_id("{0.0.1.00000000}.{2eda8f47-303d-43af-b7cd-63f79ab3191c}")
            .expect("capture MMDevice GUID should parse");
        assert!(!cap.is_loopback);
        assert_eq!(cap.guid, "{2eda8f47-303d-43af-b7cd-63f79ab3191c}");

        let render = parse_mmdevice_id("  {0.0.0.00000000}.{1696ab0d-62ed-415e-b25f-5b125709bbeb} ")
            .expect("render MMDevice GUID should parse");
        assert!(render.is_loopback);
        assert_eq!(render.guid, "{1696ab0d-62ed-415e-b25f-5b125709bbeb}");

        assert!(parse_mmdevice_id("default").is_none());
        assert!(parse_mmdevice_id("wasapi:in:Microphone").is_none());
        assert!(parse_mmdevice_id("{0.0.2.00000000}.{1696ab0d-62ed-415e-b25f-5b125709bbeb}").is_none());
        assert!(parse_mmdevice_id("{0.0.0.00000000}.{}").is_none());
        assert!(parse_mmdevice_id("{0.0.1.00000000}.{not-a-valid-guid!}").is_none());
    }

    #[test]
    fn select_display_matches_pnp_monitor_id_index_gdi_name_and_falls_back_cleanly() {
        let displays = vec![
            EnumeratedDisplay {
                hmonitor: HMONITOR::default(),
                id: r"\\.\DISPLAY1".to_owned(),
                device_name: r"\\.\DISPLAY1".to_owned(),
                monitor_ids: vec![
                    r"\\?\DISPLAY#TMX1561#4&25e05db5&0&UID8388688#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}"
                        .to_owned(),
                ],
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                is_primary: true,
            },
            EnumeratedDisplay {
                hmonitor: HMONITOR::default(),
                id: r"\\.\DISPLAY2".to_owned(),
                device_name: r"\\.\DISPLAY2".to_owned(),
                monitor_ids: vec![
                    r"\\?\DISPLAY#DELA100#5&11223344&0&UID256#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}"
                        .to_owned(),
                ],
                x: 1920,
                y: 0,
                width: 2560,
                height: 1440,
                is_primary: false,
            },
        ];

        // Primary & empty defaults.
        assert_eq!(select_display(&displays, "").unwrap().id, r"\\.\DISPLAY1");
        assert_eq!(
            select_display(&displays, "PRIMARY").unwrap().id,
            r"\\.\DISPLAY1"
        );

        // Exact & case-insensitive GDI szDevice match.
        assert_eq!(
            select_display(&displays, r"\\.\display2").unwrap().id,
            r"\\.\DISPLAY2"
        );

        // Exact & case-insensitive OBS PnP monitor_id match.
        assert_eq!(
            select_display(
                &displays,
                r"\\?\DISPLAY#DELA100#5&11223344&0&UID256#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}"
            )
            .unwrap()
            .id,
            r"\\.\DISPLAY2"
        );
        assert_eq!(
            select_display(
                &displays,
                r"\\?\display#tmx1561#4&25e05db5&0&uid8388688#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}"
            )
            .unwrap()
            .id,
            r"\\.\DISPLAY1"
        );

        // PnP hardware+instance prefix match when interface GUID differs.
        assert_eq!(
            select_display(
                &displays,
                r"\\?\DISPLAY#DELA100#5&11223344&0&UID256#{00000000-0000-0000-0000-000000000000}"
            )
            .unwrap()
            .id,
            r"\\.\DISPLAY2"
        );

        // Disconnected OBS PnP monitor_id falls back cleanly to primary monitor.
        assert_eq!(
            select_display(
                &displays,
                r"\\?\DISPLAY#OLD9999#9&deadbeef&0&UID42#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}"
            )
            .unwrap()
            .id,
            r"\\.\DISPLAY1"
        );

        // 0-based legacy OBS monitor indices & out-of-range fallback.
        assert_eq!(select_display(&displays, "0").unwrap().id, r"\\.\DISPLAY1");
        assert_eq!(select_display(&displays, "1").unwrap().id, r"\\.\DISPLAY2");
        assert_eq!(select_display(&displays, "5").unwrap().id, r"\\.\DISPLAY1");

        // Explicit invalid non-PnP display path still returns None (TargetNotFound).
        assert!(select_display(&displays, r"\\.\DISPLAY_NONEXISTENT_999").is_none());
        assert!(select_display(&[], "0").is_none());
    }

    #[test]
    fn any_fullscreen_helpers_classify_targets_shell_classes_and_monitor_coverage() {
        assert!(is_any_fullscreen_target("any_fullscreen"));
        assert!(is_any_fullscreen_target("  ANY_FULLSCREEN "));
        assert!(!is_any_fullscreen_target("Game:Class:game.exe"));

        assert!(is_excluded_fullscreen_class("Progman"));
        assert!(is_excluded_fullscreen_class("WorkerW"));
        assert!(is_excluded_fullscreen_class("Shell_TrayWnd"));
        assert!(!is_excluded_fullscreen_class("UnrealWindow"));
        assert!(!is_excluded_fullscreen_class("UnityWndClass"));

        // Exact fullscreen coverage on primary 1920x1080 monitor.
        assert!(rect_covers_monitor(0, 0, 1920, 1080, 0, 0, 1920, 1080));
        // Borderless fullscreen on negative-coordinate left monitor.
        assert!(rect_covers_monitor(-2560, 0, 0, 1440, -2560, 0, 0, 1440));
        // Maximized window excluding a 48px taskbar does NOT cover the full monitor.
        assert!(!rect_covers_monitor(0, 0, 1920, 1032, 0, 0, 1920, 1080));
        // Regular floating window does NOT cover the monitor.
        assert!(!rect_covers_monitor(100, 100, 1380, 820, 0, 0, 1920, 1080));
        // Zero-sized rect never matches.
        assert!(!rect_covers_monitor(0, 0, 0, 0, 0, 0, 1920, 1080));
    }

    #[test]
    fn windows_backend_opens_any_fullscreen_and_process_audio_without_unsupported_error() {
        let backend = WindowsCaptureBackend::new();

        // Game capture `"any_fullscreen"` opens cleanly (Active if a fullscreen app is focused,
        // otherwise WaitingForTarget) and polls without error.
        let mut game_session = backend
            .open_window(WindowCaptureConfig {
                target_id: CaptureTargetId::new("any_fullscreen"),
                priority: WindowMatchPriority::Class,
                capture_cursor: true,
                client_area: false,
            })
            .expect("any_fullscreen window capture should open cleanly");
        assert!(matches!(
            game_session.status(),
            CaptureStatus::Active | CaptureStatus::WaitingForTarget
        ));
        let _ = game_session.try_next_frame().expect("poll any_fullscreen");

        // Process audio capture must never return Unsupported (opens live loopback/process
        // loopback when an output device exists, or TargetNotFound on headless CI).
        let proc_audio = backend.open_audio(AudioCaptureConfig {
            target: AudioCaptureTarget::ProcessWindow {
                target_id: CaptureTargetId::new("any_fullscreen"),
                priority: WindowMatchPriority::Executable,
            },
            use_device_timing: false,
        });
        assert!(
            !matches!(proc_audio, Err(CaptureError::Unsupported(_))),
            "process audio capture must not return Unsupported"
        );

        // Unplugged OBS MMDevice GUID must fall back cleanly to system default (or TargetNotFound
        // only when the machine has no default device at all — never Unsupported).
        let guid_audio = backend.open_audio(AudioCaptureConfig {
            target: AudioCaptureTarget::Device(CaptureTargetId::new(
                "{0.0.0.00000000}.{00000000-0000-0000-0000-000000000000}",
            )),
            use_device_timing: false,
        });
        assert!(
            !matches!(guid_audio, Err(CaptureError::Unsupported(_))),
            "MMDevice GUID resolution must not return Unsupported"
        );
    }

    #[test]
    fn cursor_blitter_composites_live_cursor_onto_bgra_frame() {
        let mut ci = CURSORINFO {
            cbSize: size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetCursorInfo(&mut ci) }.is_err()
            || (ci.flags.0 & CURSOR_SHOWING.0) == 0
            || ci.hCursor.is_invalid()
        {
            // Headless CI session without a visible pointer: nothing to assert.
            return;
        }

        let width = 128u32;
        let height = 128u32;
        let origin_x = ci.ptScreenPos.x - 64;
        let origin_y = ci.ptScreenPos.y - 64;
        // Mid-gray opaque BGRA canvas so both white/black and XOR cursors alter pixels visibly.
        let mut frame = vec![0x80u8; (width * height * 4) as usize];
        let mut blitter = CursorBlitter::new();
        let overlay = blitter.composite_into_bgra(&mut frame, origin_x, origin_y, width, height);
        assert!(overlay.is_some_and(|o| o.visible), "cursor should be visible inside frame");
        let modified_pixels = frame
            .chunks_exact(4)
            .filter(|px| px[0] != 0x80 || px[1] != 0x80 || px[2] != 0x80)
            .count();
        assert!(
            modified_pixels > 0,
            "CursorBlitter must composite visible cursor pixels onto DXGI BGRA frame"
        );
    }
}
