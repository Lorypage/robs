//! Native Windows display, window, and audio capture backend.
//!
//! This module implements [`CaptureBackend`] and [`CaptureEnumerator`] on Windows
//! using Win32 GDI/User32 APIs (`windows` crate) for display and window capture and
//! `cpal` (WASAPI) for microphone input and desktop audio loopback capture:
//!
//! - **Display enumeration & capture** ([`WinGdiDisplaySession`]): enumerates physical
//!   monitors via `EnumDisplayMonitors` + `GetMonitorInfoW` (`MONITORINFOEXW`) and
//!   captures frames with a top-down 32-bit `CreateDIBSection` + `BitBlt`
//!   (`SRCCOPY | CAPTUREBLT`) plus optional live cursor compositing via
//!   `GetCursorInfo` + `DrawIconEx`.
//! - **Window enumeration & capture** ([`WinWindowSession`]): enumerates visible
//!   top-level windows encoded in OBS `title:class:exe` format, matches targets via
//!   [`crate::window_match::find_best_window`], automatically re-hooks when a target
//!   window closes or reopens, reports [`CaptureStatus::WaitingForTarget`] while
//!   minimized or absent, and captures via `PrintWindow(..., PW_RENDERFULLCONTENT)`
//!   with a `BitBlt` fallback.
//! - **Audio enumeration & capture** ([`CpalAudioSession`]): enumerates input and
//!   output endpoints via `cpal::default_host()` (marking system defaults) and streams
//!   planar `f32` [`CapturedAudioChunk`]s through a bounded queue owned by a dedicated
//!   audio worker thread so COM/WASAPI stream lifecycle stays thread-affine and
//!   [`AudioCaptureSession`] remains `Send`.
//!
//! All Win32 GDI and kernel handles are owned by RAII wrappers that release every
//! resource deterministically on [`Drop`].

#![cfg(target_os = "windows")]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::Arc;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Instant;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream, StreamConfig};
use parking_lot::Mutex;
use robs_core::types::{ColorRange, ColorSpace, SpeakerLayout};
use tracing::{debug, warn};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, ClientToScreen, CreateCompatibleDC,
    CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, EnumDisplayMonitors, GetDC,
    GetMonitorInfoW, HBITMAP, HDC, HGDIOBJ, HMONITOR, MONITORINFO, MONITORINFOEXW, ROP_CODE,
    ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, DI_NORMAL, DrawIconEx, EnumWindows, GetClassNameW, GetClientRect,
    GetCursorInfo, GetIconInfo, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, HICON,
    ICONINFO, IsIconic, IsWindow, IsWindowVisible, MONITORINFOF_PRIMARY, PW_RENDERFULLCONTENT,
};
use windows::core::{BOOL, PWSTR};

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

// ---------------------------------------------------------------------------
// RAII Win32 handle guards
// ---------------------------------------------------------------------------

/// RAII guard for a Win32 kernel `HANDLE` closed via `CloseHandle`.
struct OwnedProcessHandle(HANDLE);

impl Drop for OwnedProcessHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: Handle was opened by `OpenProcess` and is owned exclusively by `self`.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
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

/// Converts packed 32-bit `BGRA8` pixels into packed opaque `RGBA8` (`alpha = 255`).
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
    id: String,
    device_name: String,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    is_primary: bool,
}

/// Enumerates all physical displays via `EnumDisplayMonitors` + `GetMonitorInfoW`.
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
        let idx = displays.len();
        let id = if device_name.is_empty() {
            format!("display:{idx}")
        } else {
            device_name.clone()
        };

        displays.push(EnumeratedDisplay {
            id,
            device_name: if device_name.is_empty() {
                format!("Display {}", idx + 1)
            } else {
                device_name
            },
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
    let guard = OwnedProcessHandle(handle);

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

        let mut pid: u32 = 0;
        // SAFETY: `pid` is a valid stack pointer.
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }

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
/// Uses Win32 GDI (`BitBlt` / `PrintWindow`) for display and window capture and
/// `cpal` WASAPI for audio input and desktop loopback capture.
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
        let req = cfg.target_id.as_str();
        let selected = if req.is_empty() || req.eq_ignore_ascii_case("primary") {
            displays
                .iter()
                .find(|d| d.is_primary)
                .or_else(|| displays.first())
                .cloned()
        } else {
            displays
                .iter()
                .find(|d| d.id == req || d.device_name == req)
                .cloned()
        };

        let disp = selected.ok_or_else(|| CaptureError::TargetNotFound(cfg.target_id.0))?;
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
// Live Display Capture Session (Win32 GDI BitBlt)
// ---------------------------------------------------------------------------

/// Live Windows monitor capture session backed by Win32 GDI `BitBlt`.
///
/// Captures the configured monitor rectangle into a 32-bit top-down DIB section,
/// optionally composites the live system cursor via `GetCursorInfo` + `DrawIconEx`,
/// and converts the resulting pixels to opaque `RGBA8`.
pub struct WinGdiDisplaySession {
    screen_dc: OwnedScreenDc,
    surface: OwnedDibSurface,
    monitor_x: i32,
    monitor_y: i32,
    capture_cursor: bool,
    start_instant: Instant,
    status: CaptureStatus,
}

impl WinGdiDisplaySession {
    /// Opens a GDI capture session covering `mon`.
    fn open(mon: EnumeratedDisplay, capture_cursor: bool) -> CaptureResult<Self> {
        let screen_dc = OwnedScreenDc::desktop()?;
        let surface = OwnedDibSurface::new(screen_dc.hdc, mon.width, mon.height)?;
        debug!(
            target = %mon.id,
            x = mon.x,
            y = mon.y,
            width = mon.width,
            height = mon.height,
            "opened WinGdiDisplaySession"
        );
        Ok(Self {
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

    fn try_next_frame(&mut self) -> CaptureResult<Option<CapturedVideoFrame>> {
        let (width, height) = self.surface.dimensions();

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

        let data = bgra_to_opaque_rgba8(self.surface.as_bgra_slice());
        let timestamp_ns = self.start_instant.elapsed().as_nanos() as u64;
        self.status = CaptureStatus::Active;

        Ok(Some(CapturedVideoFrame {
            timestamp_ns,
            width,
            height,
            format: CapturePixelFormat::Rgba8,
            color_space: ColorSpace::Srgb,
            color_range: ColorRange::Full,
            data,
            cursor,
        }))
    }
}

// ---------------------------------------------------------------------------
// Live Window Capture Session (PrintWindow + BitBlt fallback + auto-rehook)
// ---------------------------------------------------------------------------

/// Live Windows application window capture session with automatic target re-hooking.
///
/// Resolves its target `HWND` via [`decode_window_id`] and [`find_best_window`].
/// If the target window is minimized or closed, the session transitions cleanly to
/// [`CaptureStatus::WaitingForTarget`] and automatically re-acquires the window
/// when it is restored or relaunched.
pub struct WinWindowSession {
    target_title: String,
    target_class: String,
    target_exe: String,
    priority: WindowMatchPriority,
    capture_cursor: bool,
    client_area: bool,
    hwnd: Option<HWND>,
    surface: Option<OwnedDibSurface>,
    start_instant: Instant,
    status: CaptureStatus,
}

// SAFETY: `WinWindowSession` owns its `HWND` value (a process-wide Win32 identifier) and its
// `OwnedDibSurface` exclusively, accessed only via `&mut self`.
unsafe impl Send for WinWindowSession {}

impl WinWindowSession {
    /// Opens a window capture session matching `cfg.target_id` under `cfg.priority`.
    fn open(cfg: WindowCaptureConfig) -> CaptureResult<Self> {
        if cfg.target_id.as_str().is_empty() {
            return Err(CaptureError::InvalidConfig(
                "window capture target_id cannot be empty".into(),
            ));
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
            priority: cfg.priority,
            capture_cursor: cfg.capture_cursor,
            client_area: cfg.client_area,
            hwnd,
            surface: None,
            start_instant: Instant::now(),
            status,
        })
    }

    /// Ensures `self.hwnd` points to a valid visible window, re-hooking if necessary.
    fn ensure_target_hwnd(&mut self) -> Option<HWND> {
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
        Ok(())
    }

    fn try_next_frame(&mut self) -> CaptureResult<Option<CapturedVideoFrame>> {
        let Some(hwnd) = self.ensure_target_hwnd() else {
            self.status = CaptureStatus::WaitingForTarget;
            return Ok(None);
        };

        // SAFETY: `hwnd` was validated by `IsWindow`.
        if unsafe { IsIconic(hwnd) }.as_bool() {
            self.status = CaptureStatus::WaitingForTarget;
            return Ok(None);
        }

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

        // Primary capture path: `PrintWindow(..., PW_RENDERFULLCONTENT)`.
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

        let data = bgra_to_opaque_rgba8(surface.as_bgra_slice());
        let timestamp_ns = self.start_instant.elapsed().as_nanos() as u64;
        self.status = CaptureStatus::Active;

        Ok(Some(CapturedVideoFrame {
            timestamp_ns,
            width,
            height,
            format: CapturePixelFormat::Rgba8,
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
    /// Opens a `cpal` audio capture stream for `cfg`.
    ///
    /// Returns [`CaptureError::TargetNotFound`] cleanly when no matching or default audio
    /// device is present (for example on headless CI environments).
    fn open(cfg: AudioCaptureConfig) -> CaptureResult<Self> {
        if let AudioCaptureTarget::ProcessWindow { target_id, .. } = &cfg.target {
            return Err(CaptureError::Unsupported(format!(
                "per-process WASAPI loopback capture is not yet implemented for '{target_id}'"
            )));
        }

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

        let init = match init_rx.recv() {
            Ok(Ok(info)) => info,
            Ok(Err(err)) => {
                drop(stop_tx);
                let _ = worker.join();
                return Err(err);
            }
            Err(_) => {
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
            let raw = id.as_str();
            if let Some(name) = raw.strip_prefix(AUDIO_INPUT_PREFIX) {
                return find_device_by_name(host.input_devices(), name, false, raw);
            }
            if let Some(name) = raw.strip_prefix(AUDIO_OUTPUT_PREFIX) {
                return find_device_by_name(host.output_devices(), name, true, raw);
            }
            // Unprefixed device name: try input endpoints first, then output loopback endpoints.
            if let Ok(found) = find_device_by_name(host.input_devices(), raw, false, raw) {
                return Ok(found);
            }
            find_device_by_name(host.output_devices(), raw, true, raw)
        }
        AudioCaptureTarget::ProcessWindow { target_id, .. } => Err(CaptureError::Unsupported(
            format!("per-process audio capture is not supported for '{target_id}'"),
        )),
    }
}

/// Searches a `cpal` device iterator for an endpoint matching `expected_name`.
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
    for dev in iter {
        if let Ok(name) = dev.name()
            && name == expected_name
        {
            return Ok((dev, is_loopback));
        }
    }
    Err(CaptureError::TargetNotFound(original_id.to_owned()))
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
    let total_frames = Arc::new(Mutex::new(0u64));

    let err_shared = Arc::clone(&shared);
    let err_fn = move |err: cpal::StreamError| {
        warn!(error = %err, "cpal capture stream error");
        err_shared.set_status(CaptureStatus::Failed(err.to_string()));
    };

    macro_rules! build_for_format {
        ($ty:ty, $conv:expr) => {{
            let q = Arc::clone(&shared);
            let frame_counter = Arc::clone(&total_frames);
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
                            let mut emitted = frame_counter.lock();
                            let ts = ((u128::from(*emitted) * 1_000_000_000u128)
                                / u128::from(sample_rate.max(1)))
                                as u64;
                            *emitted = emitted.saturating_add(frames as u64);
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

/// Worker thread owning the thread-affine `cpal::Stream` until `stop_rx` disconnects.
fn audio_worker_main(
    cfg: AudioCaptureConfig,
    shared: Arc<SharedAudioQueue>,
    init_tx: mpsc::SyncSender<CaptureResult<AudioWorkerInit>>,
    stop_rx: mpsc::Receiver<()>,
) {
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

        assert_eq!(frame.format, CapturePixelFormat::Rgba8);
        assert!(frame.width > 0 && frame.height > 0);
        assert_eq!(
            frame.data.len(),
            (frame.width as usize) * (frame.height as usize) * 4
        );
        // Alpha channel is forced opaque (255) for all pixels.
        assert_eq!(frame.data[3], 255);

        session.set_cursor_visible(false).expect("disable cursor");
        let frame2 = session
            .try_next_frame()
            .expect("capture frame 2")
            .expect("second frame");
        assert!(frame2.cursor.is_none());
        assert!(frame2.timestamp_ns >= frame.timestamp_ns);
    }
}
