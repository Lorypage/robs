# Capture, Media Pipeline, WebSocket v5 & Legacy OBS Migration

## 1. Capture (`robs-capture`)
- **Cross-Platform Abstraction:** `CaptureBackend` + `CaptureEnumerator` + `VideoCaptureSession` + `AudioCaptureSession` with explicit `CaptureStatus` (`Active`, `WaitingForTarget`, `Reconnecting`, `PermissionDenied`, `Failed`).
- **OBS Window Priority Matching (`window_match.rs`):** Exact `title:class:exe` encoding (`#` → `#22`, `:` → `#3A`) and `window_rating` scoring across `Class`, `Title`, and `Executable` priorities with generic framework class fallback.
- **Native Windows Backend (`windows_backend.rs`):** Live monitor enumeration (`EnumDisplayMonitors`), top-level window enumeration (`EnumWindows` + executable basename), RAII-guarded GDI Display Capture (`BitBlt` + `GetCursorInfo`/`DrawIconEx`) with graceful lock-screen/UAC `E_ACCESSDENIED` handling, `PrintWindow` Window Capture with automatic re-hooking, and `cpal` WASAPI audio input + output loopback capture.
- **Deterministic Synthetic Backend (`synthetic.rs`):** Pure-Rust SMPTE color bars + moving cursor + 440/880 Hz audio for headless testing and non-Windows environments.

## 2. Media Pipeline (`robs-media`)
- **`PacketInterleaver`:** Keyframe-gated, DTS-ordered multi-track interleaver with startup sync, premature audio pruning, and zero-based PTS/DTS rebasing preserving priming audio packets (`pts <= 0`).
- **`HybridMp4Muxer`:** Crash-safe ISO/IEC 14496-12 & QTFF writer (`HybridMp4`, `FragmentedMp4`, `HybridMov`) flushing `moof` + `mdat` fragments per keyframe, supporting GOP-aligned splitting and per-split rebased chapter markers (`udta`/`chpl`), and performing OBS-style soft-remux finalization (`ftyp` + 64-bit `mdat` + EOF `moov` with `co64`/`stsz`/`stss`/`ctts`).
- **`FlvMuxer`:** FLV + Enhanced FLV (AVC/HEVC/AV1 + AAC/Opus/PCM) with AMF0 `onMetaData` and in-place `duration`/`fileSize` patching.
- **`ReplayBuffer`:** GOP-aligned circular packet cache bounded by seconds and MB, always starting on a video keyframe and exporting directly to finalized Hybrid MP4.
- **`RtmpClient`:** Pure-Rust RTMP 1.0 TCP streamer (C0/C1/S0/S1/S2/C2 handshake, AMF0 `connect`/`createStream`/`publish`), paired with OBS `FrameDropController` (700 ms B-frames / 900 ms P-frames), `DynamicBitrateController` (200 ms trigger, 4 s recovery ramp), and `ReconnectBackoff` (`1.5×` exponential up to 15 min).
- **`OutputManager` & `MonotonicTimer`:** Drift-free `Instant` pause-compensated timers (fixing OBS #14268) and strict RAII session cleanup (fixing OBS #13446).

## 3. Remote Control (`robs-websocket`)
- Full OBS WebSocket v5 server (OpCodes 0–9), constant-time two-stage SHA-256 + Base64 authentication verified against the official OBS WebSocket v5 specification vector, `EventSubscription` bitmask filtering (standard + high-volume), 54 live `StudioEngine` request handlers, and `RequestBatch` execution with `halt_on_failure`.

## 4. 1:1 Legacy OBS Studio Auto-Migrator (`robs-migrate`)
- Auto-discovers `%APPDATA%/obs-studio` (Windows), `~/.config/obs-studio` (Linux), and `~/Library/Application Support/obs-studio` (macOS).
- Parses BOM-prefixed `global.ini`, `user.ini`, `basic/profiles/*/basic.ini`, `service.json`, `streamEncoder.json`, `recordEncoder.json`, `[Hotkeys]` JSON bindings, and `basic/scenes/*.json` (both v1 pixel and v2 height-normalized relative coordinates, skipping `group_item_backup`, mapping built-in sources/filters/transitions while preserving unknown 3rd-party plugins verbatim).
- **100% Non-Destructive:** Never touches any file in the original OBS Studio directory; writes atomically into ROBS's config directory (`global.toml`, `profiles/*.toml`, `scenes/*.json`).
