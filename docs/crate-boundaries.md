# Crate Boundaries & Dependency Rules

To keep compile times fast, prevent circular dependencies, and allow parallel development across subsystems, ROBS enforces a strict directed acyclic dependency graph (DAG):

```mermaid
flowchart TD
    app["robs-app (GUI Binary)"]
    ws["robs-websocket"]
    media["robs-media"]
    sources["robs-sources"]
    capture["robs-capture"]
    gpu["robs-gpu"]
    audio["robs-audio"]
    core["robs-core"]

    app --> core
    app --> audio
    app --> gpu
    app --> sources
    app --> capture
    app --> media
    app --> ws

    ws --> core
    media --> core
    sources --> core
    capture --> core
    gpu --> core
    audio --> core
```

## Invariants

1. **`robs-core` has zero GPU, audio-hardware, or GUI dependencies.** It is pure Rust data structures, math, serialization, and state transitions, making it trivially testable and fast to compile.
2. **`robs-audio` depends only on `robs-core`** (plus optional audio I/O drivers). All DSP math, metering, faders, and mixer routing are deterministic and unit-tested without audio hardware.
3. **`robs-gpu` depends only on `robs-core` and `wgpu`**. It supports headless offscreen rendering so shader and compositor tests execute without opening an OS window.
4. **`robs-sources` and `robs-capture` depend only on `robs-core`** (and codec/OS crates where required). They produce generic pixel/audio frames and source descriptors without knowing about `egui`.
5. **`robs-media` depends only on `robs-core`**. Muxers, interleavers, replay buffers, and streaming protocols operate on generic `EncoderPacket` streams and are fully unit-tested with synthetic packet streams.
6. **`robs-websocket` depends only on `robs-core`**. It translates between OBS WebSocket v5 JSON frames and `robs-core` engine operations.
7. **`robs-app` is the sole composition root** that wires `robs-core`, `robs-audio`, `robs-gpu`, `robs-sources`, `robs-capture`, `robs-media`, and `robs-websocket` into the `eframe`/`egui` application.
