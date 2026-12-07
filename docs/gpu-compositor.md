# GPU Compositor & Shader Pipeline (`robs-gpu`)

`robs-gpu` is a clean-room `wgpu` 30 + WGSL compositor matching OBS Studio's rendering semantics while supporting zero-copy device sharing with `egui-wgpu` and headless offscreen execution for CI/unit testing.

## Pipeline Architecture

```mermaid
flowchart LR
    Src["Source RGBA Textures (Generation-Tracked Cache)"] --> Filters["VideoFilterPipeline (10 WGSL Filters + RenderDelayRing)"]
    Filters --> Scene["Scene Pass (7 Premultiplied Blend Modes + Transform2D + Groups)"]
    Scene --> Trans["TransitionPipeline (7 WGSL Transitions + T-Bar)"]
    Trans --> Preview["Preview & Program RenderTargets (Shared w/ egui)"]
    Trans --> Scale["Output Scalers (Bilinear / Lowres / Bicubic / Lanczos / Area)"]
    Scale --> Yuv["Color Conversion (NV12 / I420 + YuvMatrices)"]
    Scale --> Readback["ReadbackRing (Double-Buffered 256B-Aligned MAP_READ)"]
```

## Shader Inventory (`crates/robs-gpu/src/shaders/`)
- `common.wgsl`: IEC sRGB linear↔nonlinear, Rec.709↔Rec.2020 matrices, ST.2084 PQ & HLG transfer functions, Reinhard tonemappers.
- `composite.wgsl`: Unit-quad MVP transform, UV crop rect, solid/textured mode, straight-to-premultiplied conversion.
- `scalers.wgsl`: Hardware Bilinear, 8-tap N-rooks Lowres Bilinear, 4×4 Catmull-Rom Bicubic (`B=0, C=0.75`), 6×6 Lanczos-3, and Box-Area downscale/upscale.
- `color_convert.wgsl`: RGB → Y / UV / U / V (NV12 & I420) and NV12 / I420 → RGBA with exact Rec.601 / Rec.709 / Rec.2100 full & partial range matrices (`color_matrix.rs`).
- `filters.wgsl`: Chroma Key (5-tap Rec.709 CbCr + spill suppression), Color Key, Luma Key, Color Correction (gamma + 4×4 matrix), 3D LUT Color Grade (`.cube` & 512×512 PNG Hald atlas), Crop/Pad, Edge-Guarded Sharpen, Scroll, Image Mask/Blend, and HDR Tone Mapping (Reinhard & BT.2390 MaxRGB).
- `transitions.wgsl`: Cut, Fade, Swipe, Slide, Fade to Color, Luma Wipe (with 7 procedural masks), and Stinger / Track Matte.
