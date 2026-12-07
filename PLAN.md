# ROBS - Clean-Room Rust Rewrite of OBS Studio

> Living architecture roadmap and milestone tracker. Updated at the end of every turn.

## Vision & Principles
- **100% Clean-Room Rust:** Zero linkage to or wrapping of `libobs`. `./obs-reference` (gitignored) is used strictly for architectural and behavioral reference.
- **Modern GPU-First Architecture:** Built on `wgpu` + WGSL shaders for compositing, scaling, color-space conversion, video filters, and transitions, paired with an idiomatic `egui` + `eframe` + `egui_dock` desktop Studio UI.
- **Modular Cargo Workspace:** Strict crate boundaries with clear ownership, `///` rustdoc on all public APIs, and comprehensive unit + integration tests.
- **Strict Verification Gate:** Every turn must pass `cargo check --workspace`, `cargo test --workspace`, and `cargo doc --workspace --no-deps`.

## Workspace Crate Map

| Crate | Purpose |
| :--- | :--- |
| `robs-core` | Core domain types, scene graph, 2D transforms/bounds/crop/snapping, settings & dynamic property schema, event/signal bus, hotkeys, undo/redo, telemetry, profile & scene collection persistence, central `StudioEngine`. |
| `robs-audio` | Multi-track planar `f32` audio mixer (6 tracks, up to 8ch / 7.1, 1024-frame quantum), resampler, sine-law balance, mono downmix, sync offset, fader curves (Cubic/IEC/Log), sample/true-peak volmeter + ballistics, 9 built-in pure-Rust DSP audio filters. |
| `robs-gpu` | `wgpu` + WGSL compositor, offscreen render targets, all 7 premultiplied-alpha blend modes, color space & YUV/NV12/I420 conversion shaders, scaling filters (bilinear, lowres, bicubic, lanczos, area), all built-in video filters, all scene transitions + T-bar torque interpolation, async GPU→CPU readback ring. |
| `robs-sources` | Built-in sources: Color Source, Image Source (static + animated GIF + file watch), Image Slideshow, Text Source (pure-Rust glyph rasterizer with outline/shadow/gradient/wrap/chatlog), Test Pattern Source, Media Source controller. |
| `robs-capture` | Cross-platform capture trait abstraction (`CaptureBackend`, `CaptureEnumerator`, `VideoCaptureSession`, `AudioCaptureSession`), deterministic `SyntheticCaptureBackend`, and native Windows capture backend (DXGI/BitBlt display & window capture, WASAPI audio input/output loopback). |
| `robs-media` | Encoder/Muxer/Output/Service pipeline: ref-counted `EncoderPacket`, DTS `PacketInterleaver`, pure-Rust Hybrid Fragmented MP4 muxer, FLV muxer, RTMP client with priority frame-drop & Dynamic Bitrate, Replay Buffer (GOP-aligned circular cache), streaming service registry, pure-Rust + FFmpeg CLI encoder backends. |
| `robs-websocket` | OBS WebSocket v5 server (OpCodes 0–9, SHA-256 challenge/salt auth, subscription bitmask filtering, full request/event dispatch wired to `StudioEngine`). |
| `robs-migrate` | Non-destructive 1:1 legacy OBS Studio auto-migrator: detects `%APPDATA%/obs-studio` (`~/.config/obs-studio`, macOS App Support), imports `global.ini`, `user.ini`, `basic/profiles/*/basic.ini` + `service.json` + encoder JSONs, and `basic/scenes/*.json` (v1 pixel & v2 relative coords, sources, filters, transitions, groups, hotkeys) with full migration report. |
| `robs-app` | `eframe` (wgpu) + `egui` + `egui_dock` desktop Studio application (`robs` binary): Yami dark theme, live interactive preview canvas + Studio Mode T-bar, all docks (Scenes, Sources, Audio Mixer, Scene Transitions, Controls, Stats), all dialogs (Settings 9 tabs, dynamic Properties, Filters, Advanced Audio, Edit Transform, WebSocket, OBS Importer), status bar. |
| `robs-setup` | Native `egui` installer, first-run Setup Wizard & 1-click OBS Studio Migration utility (`robs-setup.exe`): installs ROBS binaries, creates Start Menu/Desktop shortcuts, auto-migrates legacy OBS profiles & scene collections, runs hardware Auto-Configuration, and launches `robs`. |

## Phased Roadmap

### Phase 0: Reference Audit & Workspace Foundation
- [x] Clone `obs-studio` (`--depth 1`) into gitignored `./obs-reference`
- [x] Parallel audit of all 8 OBS Studio subsystems (Core, Graphics, Audio, Filters/Transitions, Capture, Encoding/Streaming, Frontend UI, WebSocket/Persistence)
- [x] Author `PLAN.md`, `README.md`, `docs/architecture.md`, and `docs/crate-boundaries.md`
- [x] Initialize Cargo workspace root (`Cargo.toml`) and verify dependency resolution

### Phase 1: Core Engine & Audio DSP (`v0.1.0`)
- [x] **Milestone 1.1 - `robs-core`:** Domain types, scene graph, full OBS transform/bounds/crop/snap math, settings & property schema, event bus, hotkeys, undo/redo, telemetry, atomic JSON/TOML persistence, `StudioEngine` + 105 unit tests.
- [x] **Milestone 1.2 - `robs-audio`:** 6-track planar `f32` audio mixer, Catmull-Rom resampler, fader curves (Cubic/IEC/Log), sample & 5x true-peak `Volmeter` with ballistics, all 9 built-in audio filters (Gain, Invert Polarity, Compressor w/ sidechain, Limiter, Noise Gate, Expander, Upward Compressor, 3-Band EQ, Spectral Noise Suppression) + 54 unit tests.

### Phase 2: `wgpu` Compositor, Shaders & Built-In Sources (`v0.2.0`)
- [x] **Milestone 2.1 - `robs-gpu` (Core Compositor & Shaders):** `wgpu` 30.0 context (headless & shared device/queue), render targets, premultiplied alpha + 7 blend modes, color space & YUV shaders (`YuvMatrices`), 5 scaling shaders (bilinear/lowres/bicubic/lanczos/area), async readback ring, headless pixel verification tests.
- [x] **Milestone 2.2 - `robs-gpu` (Filters & Transitions):** All 10 WGSL video filters (Chroma Key, Color Key, Luma Key, Color Correction, Color Grade 3D LUT + `.cube`/Hald PNG loader, Crop/Pad, Sharpen, Scroll, Image Mask/Blend, HDR Tone Mapping) + GPU `RenderDelayRing` + all 7 transitions (Cut, Fade, Swipe, Slide, Fade to Color, Luma Wipe w/ 7 procedural masks, Stinger/Track Matte) + 37 headless GPU tests.
- [x] **Milestone 2.3 - `robs-sources`:** Color, Image (PNG/JPG/BMP/TGA/WebP + animated GIF + 1s mtime hot-reload), Slideshow, Text (pure-Rust `ab_glyph`/`fontdb` + bitmap fallback w/ outline/shadow/gradient/wrap/chatlog/file-watch), Test Pattern (SMPTE + tone), Media controller, `SourceRegistry` + 44 tests.

### Phase 3: Capture, Media Pipeline, Legacy Migration & Remote Control (`v0.3.0`)
- [x] **Milestone 3.1 - `robs-capture`:** Cross-platform capture traits, OBS `title:class:exe` priority window matching, deterministic `SyntheticCaptureBackend`, native Windows GDI/PrintWindow + `cpal` WASAPI capture backend w/ RAII guards & UAC/lockscreen resilience + 31 tests.
- [x] **Milestone 3.2 - `robs-media`:** `EncoderPacket` w/ Annex-B/AVCC H.264/HEVC NAL priority parser, OBS `PacketInterleaver`, Hybrid Fragmented MP4/MOV muxer (crash-safe `moof`+`mdat`, soft-remux `moov`+64-bit `mdat`, `creation_time`, split-rebased chapters, GOP splitting), FLV/Enhanced FLV muxer, GOP `ReplayBuffer`, AMF0 + pure-Rust `RtmpClient` (priority frame drop, DBR, exponential reconnect), `ServiceRegistry`, pure-Rust + FFmpeg CLI encoders, drift-free RAII `OutputManager` + 53 tests.
- [x] **Milestone 3.3 - `robs-websocket`:** Full OBS WebSocket v5 server (OpCodes 0–9, SHA-256 auth verified against official spec vector, event subscription bitmask, 54 requests, serial batches, async Tokio integration tests) + 12 tests.
- [x] **Milestone 3.4 - `robs-migrate`:** Full non-destructive 1:1 legacy OBS Studio auto-detection & migration engine (`global.ini`, `user.ini`, `basic.ini`, `service.json`, `streamEncoder.json`, `recordEncoder.json`, `scenes/*.json` v1 pixel & v2 relative coords, source/filter/transition mapping, hotkeys, full `MigrationReport`) + 25 tests.

### Phase 4: Full `egui` + `wgpu` Desktop Studio Frontend & Native Installer (`v0.4.0` → `v1.0.0`)
- [x] **Milestone 4.1 - `robs-app` Shell & Live Preview:** Yami dark theme (`theme.rs`), 8-menu bar & global shortcuts (`menubar.rs`), `egui_dock` workspace (`docks/mod.rs`), live zero-copy `wgpu`-rendered Preview & Studio Mode Program canvas with interactive selection/resize/rotate/crop/snap/marquee/zoom/safe-areas & T-bar (`preview.rs`).
- [x] **Milestone 4.2 - All Docks & Context Bar:** Scenes (list/grid), Sources (groups/eye/lock/color/hover), Audio Mixer (OBS 32 H/V layout, log faders, 3-zone dB meters w/ peak hold & RMS, category pills, volume lock, monitoring), Scene Transitions, Controls, Stats, Source Context Bar, Status Bar.
- [x] **Milestone 4.3 - All Dialogs & Wiring:** Settings (9 tabs), Dynamic Source Properties (all 13 `PropertyKind`s + live capture enumeration), Source Filters (all 9 audio + 10 video filters), Advanced Audio Properties, Edit Transform (3×3 alignment grids), Legacy OBS Import Dialog, WebSocket v5 toggle, End-to-End recording/streaming/replay integration + 66 unit & 2 full-stack E2E tests.
- [x] **Milestone 4.4 - `robs-setup` (`robs-setup.exe`), CI & Release `v1.0.0`:** Native 5-step `egui` installer & 1-click OBS migration wizard, hardware Auto-Config, Windows Start Menu/Desktop shortcuts & HKCU uninstaller (`--silent`/`--dry-run`/`--uninstall` CLI support, 9 tests), GitHub Actions CI + automated Release workflow building `robs.exe` & `robs-setup.exe`, release tag `v1.0.0`.

## Turn Log
- **Turn 1 (`v0.1.0`):** Completed 8 parallel OBS subsystem audits, authored architecture/boundary/DSP docs, implemented `robs-core` (105 tests) and `robs-audio` (54 tests), passed strict check/test/doc verification (159/159 tests, 0 warnings), committed & pushed `v0.1.0`.
- **Turn 2 (`v0.2.0`):** Audited OBS 31/32 PRs & bug reports (`docs/obs-parity-and-fixes.md`), migrated remote to `robs-foundation/robs`, implemented `robs-gpu` (37 headless GPU tests) and `robs-sources` (44 tests), passed strict check/test/doc verification (240/240 tests, 0 warnings), committed & pushed `v0.2.0`.
- **Turn 3 (`v0.3.0`):** Implemented Phase 3 in parallel across 8 subagents - `robs-capture` (31 tests), `robs-media` (53 tests), `robs-websocket` (12 tests), and `robs-migrate` (25 tests); passed strict check/test/doc verification (361/361 tests, 0 warnings), committed & pushed `v0.3.0`.
- **Turn 4 (`v1.0.0`):** Implemented Phase 4 in parallel across 8 subagents - full `robs-app` desktop Studio (`robs.exe`, 66 unit + 2 full-stack E2E tests), native `robs-setup` installer & 1-click OBS migrator (`robs-setup.exe`, 9 tests), and GitHub Actions CI + automated Release workflows; passed strict 10-crate check/test/doc verification (438/438 tests, 0 warnings) and release build, committed & pushed `v1.0.0`.
