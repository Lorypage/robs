# ROBS Architecture

This document describes the clean-room architecture of **ROBS** (Rust OBS Studio).

## 1. High-Level Dataflow

```mermaid
flowchart LR
    subgraph Ingest["Sources & Capture"]
        S["robs-sources (Color, Image, Text, Slideshow)"]
        C["robs-capture (Display, Window, Camera, Audio)"]
    end

    subgraph Core["State & Orchestration (robs-core)"]
        E["StudioEngine (Scenes, Items, Filters, Transitions)"]
        B["EventBus + CommandDispatcher + UndoStack"]
        P["Persistence (Profile / SceneCollection)"]
    end

    subgraph Realtime["Real-Time Processing"]
        G["robs-gpu (wgpu Compositor, Filters, Transitions, Scalers)"]
        A["robs-audio (6-Track f32 Mixer, Volmeters, 9 DSP Filters)"]
    end

    subgraph Outputs["Outputs & Remote Control"]
        M["robs-media (Interleaver, fMP4/FLV, RTMP, Replay Buffer)"]
        W["robs-websocket (OBS WebSocket v5)"]
        UI["robs-app (eframe + egui + egui_dock)"]
    end

    S --> G
    C --> G
    C --> A
    E --> G
    E --> A
    G --> UI
    G --> M
    A --> M
    A --> UI
    B <--> UI
    B <--> W
    E <--> B
    E <--> P
```

## 2. Core Subsystem Designs

### 2.1 Core Engine & Scene Graph (`robs-core`)
- **Identities:** Strongly-typed UUID identifiers (`SourceId`, `SceneId`, `SceneItemId`, `FilterId`, `TransitionId`) replace raw C pointers and reference-counted weak handles.
- **Coordinate System & Transforms:** Supports both pixel coordinates and OBS v2 relative coordinates (normalized to canvas height) with full transform composition:
  - Crop (`left`, `top`, `right`, `bottom`) and `bounds_crop`
  - Bounding box modes (`None`, `Stretch`, `ScaleInner`, `ScaleOuter`, `ScaleToWidth`, `ScaleToHeight`, `MaxOnly`) with 9-point alignment
  - Local `draw_transform = Translate(pos) * RotateZ(rot) * Translate(-origin) * Scale(sx, sy)`
  - Screen-space hit-testing, 8 resize handles + rotation handle geometry, AABB calculation, and canvas/center/source snapping
- **Settings & Dynamic Properties:** Layered `Settings` (user overrides over defaults) paired with a declarative `PropertySchema` (`Bool`, `Int`, `Float`, `Text`, `Path`, `List`, `Color`, `ColorAlpha`, `Font`, `Button`, `EditableList`, `FrameRate`, `Group`) driving UI forms, validation, and WebSocket inspection from a single source of truth.
- **Groups:** Nested group scenes auto-fit their bounding box to children while preserving world-space transforms during group/ungroup operations.
- **Command & Event Bus:** Mutations flow through typed `Command`s with an `UndoStack`, broadcasting categorized `EngineEvent`s aligned with OBS WebSocket v5 `EventSubscription` bitmasks.

### 2.2 Audio Engine (`robs-audio`)
- **Mixing Quantum:** 6 independent output tracks (`0..6`), up to 8 channels (`Mono` through `7.1`), internal non-interleaved planar `f32` buffers processed in `1024`-sample ticks (at 44.1 kHz or 48 kHz).
- **Per-Source Chain:** Resample/remix → Sine-law stereo balance → Force Mono → Filter chain → Sync offset & timestamp drift smoothing → Post-filter tap (volmeter, monitoring, sidechain) → Track bitmask → Volume/Mute/PTM/PTT gain.
- **Faders & Metering:** Exact Cubic, IEC 60-268-18, and Logarithmic fader curves (`[0, 1] <-> dB`), paired with Sample Peak and 5× Whittaker-Shannon oversampled True Peak + RMS metering with Fast/Medium/Slow decay ballistics and 20s peak hold.
- **Built-In DSP Filters:** Gain, Invert Polarity, Compressor (with sidechain), Limiter, Noise Gate (hysteresis), Expander (RMS/Peak), Upward Compressor (soft knee), 3-Band EQ (4-pole 800 Hz / 5 kHz crossover), and Spectral Noise Suppression.

### 2.3 GPU Compositor (`robs-gpu`)
- **Render Passes per Frame:**
  1. Render active scene/group items into the base canvas `RenderTarget` (`Rgba8UnormSrgb` or `Rgba16Float` for HDR/16-bit), applying per-item offscreen passes whenever crop, scale filtering, `SrgbOff`, non-normal blending, or effect filters are active.
  2. In Studio Mode or during active transitions, evaluate outgoing (`A`) and incoming (`B`) scene targets through the active WGSL transition shader (auto duration or manual T-bar torque interpolation).
  3. Share the composited Preview/Program textures directly with `egui` via `egui_wgpu::Renderer` (zero-copy texture registration!).
  4. When recording/streaming is active, run the Output Scaler pass (`Bilinear`, `Lowres 8-tap`, `Bicubic`, `Lanczos-3`, `Area`), GPU RGB→YUV (`NV12`/`I420`) conversion pass, and double-buffered async `MAP_READ` staging readback to feed `robs-media`.
- **Blend Modes:** All 7 OBS premultiplied-alpha blend modes (`Normal`, `Additive`, `Subtract`, `Screen`, `Multiply`, `Lighten`, `Darken`) map natively to `wgpu::BlendState`.

### 2.4 Capture & Platform I/O (`robs-capture`)
- Separates discovery (`CaptureEnumerator`) from live streams (`VideoCaptureSession`, `AudioCaptureSession`) with explicit reconnection states (`Active`, `WaitingForTarget`, `Reconnecting`, `PermissionDenied`, `Failed`).
- Ships both a deterministic `SyntheticCaptureBackend` (SMPTE bars, bouncing cursor, phase-continuous audio) for CI/testing and native Windows capture implementations (DXGI/GDI monitor & window capture with OBS `title:class:exe` priority matching, WASAPI input & loopback audio).

### 2.5 Encoding, Muxing & Streaming (`robs-media`)
- Ref-counted `EncoderPacket` (`Arc<[u8]>`) with PTS/DTS, timebase, keyframe flag, and NAL drop priority (`Disposable`, `Low`, `High`, `Highest`).
- `PacketInterleaver` implements OBS's exact keyframe-gated, DTS-ordered multi-track interleaving with offset rebasing.
- Native pure-Rust **Hybrid Fragmented MP4** muxer (crash-safe `moof`+`mdat` fragments with soft-remux `moov` finalization), **FLV** muxer, **RTMP** client (handshake, AMF0, chunking, priority frame drop, Dynamic Bitrate, exponential reconnect), and GOP-aligned **Replay Buffer**.

### 2.6 Remote Control (`robs-websocket`)
- Implements OBS WebSocket v5 (OpCodes 0–9, SHA-256 challenge/salt auth, subscription bitmask, serial/parallel request batches) as a clean adapter over `robs-core`'s command and event bus.

### 2.7 Desktop Studio UI (`robs-app`)
- Built on `eframe` (wgpu backend) + `egui` + `egui_dock` styled after OBS Studio's **Yami** dark palette.
- Zero-copy GPU preview & Studio Mode dual viewport with vector overlay painting for selection boxes, 8 resize handles, rotation stem, dashed green crop indicators, cyan snap guides, safe areas, and spacing helpers.
