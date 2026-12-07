# ROBS — Rust OBS Studio

A clean-room rewrite of OBS Studio in Rust, powered by **`wgpu`** for GPU compositing/filtering/transitions and **`egui`** (`eframe` + `egui_dock`) for the desktop Studio interface.

> **Clean-Room Notice:** ROBS does not link against or wrap `libobs`. Every subsystem—scene graph, audio DSP mixer, GPU shader compositor, capture abstraction, muxing/streaming pipeline, WebSocket v5 server, and Studio UI—is written from scratch in Rust.

## Architecture Overview

See [`docs/architecture.md`](docs/architecture.md) and [`docs/crate-boundaries.md`](docs/crate-boundaries.md) for detailed subsystem design, dataflow diagrams, and crate invariants, and [`PLAN.md`](PLAN.md) for the live milestone roadmap.

```
crates/
├── robs-core       # Scene graph, transforms, properties, events, hotkeys, undo/redo, persistence
├── robs-audio      # 6-track planar f32 mixer, faders, true-peak volmeter, 9 DSP audio filters
├── robs-gpu        # wgpu + WGSL compositor, blend modes, scalers, video filters, transitions
├── robs-sources    # Built-in sources (Color, Image, Slideshow, Text, Test Pattern, Media)
├── robs-capture    # Cross-platform capture traits, synthetic backend, Windows DXGI/GDI/WASAPI
├── robs-media      # Packet interleaver, Hybrid fMP4 & FLV muxers, RTMP client, Replay Buffer
├── robs-websocket  # OBS WebSocket v5 remote control server (OpCodes 0-9, SHA-256 auth)
└── robs-app        # Desktop Studio UI (eframe + egui + egui_dock, Yami theme)
```

## Building & Verification

```bash
cargo check --workspace
cargo test --workspace
cargo doc --workspace --no-deps
cargo run -p robs-app
```
