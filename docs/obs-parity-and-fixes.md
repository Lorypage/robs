# OBS Studio 1:1 Parity, Upstream Bug Fixes & Performance Gains

ROBS targets **1:1 behavioral compatibility** with OBS Studio (v31/v32) while eliminating legacy C/Qt bottlenecks and fixing high-impact upstream issues by design.

## Upstream OBS Bug Fixes Addressed by Design

| Upstream Issue / Area | OBS Studio Symptom | ROBS Clean-Room Solution |
| :--- | :--- | :--- |
| **#14217 - Studio Mode State Desync** | Rapid/refused transitions could mutate stored Program scene out of sync with Preview and WebSocket state. | Transactional `ActiveTransition`: `program_scene` is only mutated on explicit commit (completion or T-bar `>= 0.90` release), with atomic swap and ordered `EventBus` emission. |
| **#14268 - Recording / Stream Timer Drift** | Accumulated timer drift over long recordings/pauses. | Monotonic `std::time::Instant` tracking with exact pause-interval subtraction (zero float accumulation drift). |
| **#13446 / #13803 - Start/Stop Recording Leaks** | Repeatedly starting and stopping outputs leaks buffers/handles over time. | Pure Rust RAII ownership of encoder sessions, muxer files, and GPU `ReadbackRing` buffers - verified across repeated start/stop cycles in tests. |
| **Encoder Stall Latency Spikes (v32 fix)** | Temporary encoder stalls caused unbounded queue latency. | Bounded packet queues with OBS NAL drop-priority (`Disposable` → `Low` → `High` → `Highest`) and Dynamic Bitrate (DBR) congestion controller. |
| **Chapter Timestamps on File Split (v32 fix)** | Chapter markers had incorrect timestamps after GOP-aligned file splits. | Per-segment PTS/DTS rebasing in `HybridMp4Muxer` resets chapter offsets cleanly on every split boundary. |
| **Audio Duplication in Studio Mode** | Sources present in both Preview and Program or nested scenes could double-mix. | Deduplicated `SourceId`-keyed `AudioMixer` channels guarantee each source is mixed once per tick regardless of scene references. |

## Upstream OBS 31/32 Enhancements Included
- **OBS 31 Relative Scene Coordinates** with automatic migration from legacy pixel-coordinate OBS collections.
- **OBS 31 Preview Zoom/Scale Percentage Bar & Scrollbars** (`±32` zoom steps up to `8.0×`, Canvas/Output/Window scale modes, Space-drag pan).
- **OBS 32 Rebuilt Audio Mixer** (horizontal/vertical layouts, category badges, volume lock, unassigned-track warning, monitoring icon).
- **OBS 32 Undo/Redo Stack** for scene item transforms, ordering, visibility, and scene edits (`Ctrl+Z` / `Ctrl+Shift+Z` / `Ctrl+Y`).
- **OBS 31/32 Hybrid MP4 & Hybrid MOV** crash-safe fragmented recording with soft-remux `moov` finalization and `creation_time` metadata.
- **OBS 32 Built-In Legacy Auto-Migration (`robs-migrate`) & Native Setup Wizard (`robs-setup.exe`)** importing existing `%APPDATA%/obs-studio` (or `~/.config/obs-studio`) profiles, stream services, hotkeys, and scene collections non-destructively in one click.

## Performance Advantages Over Legacy OBS
1. **Modern GPU Backend (`wgpu` on DX12 / Vulkan / Metal):** Zero-copy texture sharing between compositor targets and the `egui` preview viewport; compiled WGSL shader pipelines cached once per format; generation-tracked texture upload elision (unchanged sources upload 0 bytes/frame).
2. **Lock-Free & Zero-Contention Architecture:** No coarse global `graphics->mutex` blocking UI input while GPU work submits; `wgpu::Device`/`Queue` are natively `Send + Sync`.
3. **High-Throughput Audio DSP:** Planar `f32` SIMD-auto-vectorizable loops, 4-point Catmull-Rom resampler with fast-path zero-copy bypass when sample rate & layout match, and exact 5× Whittaker-Shannon true-peak metering.
4. **Native Lightweight Frontend (`egui`):** Sub-second cold startup, low memory footprint, immediate-mode rendering with no Qt widget tree overhead.
