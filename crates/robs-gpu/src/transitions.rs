//! Built-in OBS-compatible GPU scene transitions and procedural luma wipe masks.
//!
//! [`TransitionPipeline`] compiles all seven standard OBS transitions (`Cut`, `Fade`,
//! `Swipe`, `Slide`, `Fade to Color`, `Luma Wipe`, and `Stinger`) from
//! `shaders/transitions.wgsl` and pre-generates GPU textures for every
//! [`BuiltinLumaMask`] pattern so Luma Wipe works out of the box without external assets.

use std::collections::HashMap;
use std::f32::consts::TAU;
use std::fmt;

use bytemuck::{Pod, Zeroable};
use robs_core::source::TransitionRecord;
use serde::{Deserialize, Serialize};
use wgpu::util::DeviceExt;

use crate::blend::REPLACE_BLEND;
use crate::context::GpuContext;
use crate::target::RenderTarget;

/// Default resolution (width and height in pixels) for cached procedural luma wipe textures.
const DEFAULT_LUMA_MASK_SIZE: u32 = 256;

/// WGSL source code for all seven built-in scene transitions.
const TRANSITIONS_SHADER_SRC: &str = include_str!("shaders/transitions.wgsl");

/// Cardinal travel direction for [`TransitionParams::Swipe`] and [`TransitionParams::Slide`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WipeDirection {
    /// Motion from right to left (`(-1, 0)`).
    #[default]
    Left,
    /// Motion from left to right (`(+1, 0)`).
    Right,
    /// Motion from bottom to top (`(0, -1)`).
    Up,
    /// Motion from top to bottom (`(0, +1)`).
    Down,
}

impl WipeDirection {
    /// Returns the unit 2D direction vector `[dx, dy]` in UV space (`+X` right, `+Y` down).
    #[must_use]
    pub const fn to_vec2(self) -> [f32; 2] {
        match self {
            Self::Left => [-1.0, 0.0],
            Self::Right => [1.0, 0.0],
            Self::Up => [0.0, -1.0],
            Self::Down => [0.0, 1.0],
        }
    }

    /// Parses an OBS direction string (`"left"`, `"right"`, `"up"`, `"down"`),
    /// defaulting to [`Self::Left`] for unrecognized values.
    #[must_use]
    pub fn from_obs_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "right" => Self::Right,
            "up" => Self::Up,
            "down" => Self::Down,
            _ => Self::Left,
        }
    }
}

/// Built-in procedural grayscale luma mask patterns for [`TransitionParams::LumaWipe`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BuiltinLumaMask {
    /// Left-to-right linear horizontal ramp.
    #[default]
    LinearHorizontal,
    /// Top-to-bottom linear vertical ramp.
    LinearVertical,
    /// Horizontal barn-door opening outward from the vertical center line.
    BarnDoorHorizontal,
    /// Vertical barn-door opening outward from the horizontal center line.
    BarnDoorVertical,
    /// Clockwise radial clock sweep starting at 12 o'clock.
    RadialClock,
    /// Manhattan-distance diamond expanding from the center.
    Diamond,
    /// Staggered 8×8 checkerboard wipe pattern.
    Checkerboard,
}

impl BuiltinLumaMask {
    /// All seven built-in procedural luma wipe mask variants.
    pub const ALL: [Self; 7] = [
        Self::LinearHorizontal,
        Self::LinearVertical,
        Self::BarnDoorHorizontal,
        Self::BarnDoorVertical,
        Self::RadialClock,
        Self::Diamond,
        Self::Checkerboard,
    ];

    /// Parses an OBS luma wipe mask identifier or filename fragment into a [`BuiltinLumaMask`],
    /// defaulting to [`Self::LinearHorizontal`] when unrecognized.
    #[must_use]
    pub fn from_obs_str(s: &str) -> Self {
        let lower = s.trim().to_ascii_lowercase();
        if lower.contains("barndoor_v") || lower.contains("barn_door_v") || lower.contains("barndoorvertical") {
            Self::BarnDoorVertical
        } else if lower.contains("barndoor") || lower.contains("barn_door") {
            Self::BarnDoorHorizontal
        } else if lower.contains("vertical") || lower.contains("linear_v") {
            Self::LinearVertical
        } else if lower.contains("clock") || lower.contains("radial") {
            Self::RadialClock
        } else if lower.contains("diamond") {
            Self::Diamond
        } else if lower.contains("checker") {
            Self::Checkerboard
        } else {
            Self::LinearHorizontal
        }
    }
}

/// Generates a tightly packed grayscale RGBA8 procedural luma wipe mask of size
/// `width × height` (`width * height * 4` bytes).
///
/// Each pixel stores `[luma, luma, luma, 255]` where `luma` is in `0..=255`.
/// Returns an empty vector if either dimension is zero.
#[must_use]
pub fn generate_luma_mask_rgba8(mask: BuiltinLumaMask, width: u32, height: u32) -> Vec<u8> {
    if width == 0 || height == 0 {
        return Vec::new();
    }

    let mut data = Vec::with_capacity((width as usize) * (height as usize) * 4);
    let denom_x = if width > 1 { (width - 1) as f32 } else { 1.0 };
    let denom_y = if height > 1 { (height - 1) as f32 } else { 1.0 };

    for y in 0..height {
        let v = if height > 1 { y as f32 / denom_y } else { 0.5 };
        for x in 0..width {
            let u = if width > 1 { x as f32 / denom_x } else { 0.5 };

            let luma = match mask {
                BuiltinLumaMask::LinearHorizontal => u,
                BuiltinLumaMask::LinearVertical => v,
                BuiltinLumaMask::BarnDoorHorizontal => (2.0 * (u - 0.5).abs()).clamp(0.0, 1.0),
                BuiltinLumaMask::BarnDoorVertical => (2.0 * (v - 0.5).abs()).clamp(0.0, 1.0),
                BuiltinLumaMask::RadialClock => {
                    let dx = u - 0.5;
                    let dy = v - 0.5;
                    if dx.abs() < 1e-6 && dy.abs() < 1e-6 {
                        0.0
                    } else {
                        // Angle clockwise from 12 o'clock (0, -1).
                        let angle = dx.atan2(-dy);
                        let wrapped = if angle < 0.0 { angle + TAU } else { angle };
                        (wrapped / TAU).clamp(0.0, 1.0)
                    }
                }
                BuiltinLumaMask::Diamond => ((u - 0.5).abs() + (v - 0.5).abs()).clamp(0.0, 1.0),
                BuiltinLumaMask::Checkerboard => {
                    let tile_x = ((u * 8.0).floor() as u32).min(7);
                    let tile_y = ((v * 8.0).floor() as u32).min(7);
                    let diag = (tile_x + tile_y) as f32 / 14.0;
                    if (tile_x + tile_y) % 2 == 0 {
                        0.45 * diag
                    } else {
                        0.55 + 0.45 * diag
                    }
                }
            };

            let byte = (luma.clamp(0.0, 1.0) * 255.0).round() as u8;
            data.extend_from_slice(&[byte, byte, byte, 255]);
        }
    }

    data
}

/// Typed parameters driving one of the seven built-in GPU scene transitions.
#[derive(Clone, Debug, PartialEq)]
pub enum TransitionParams {
    /// Instantaneous hard cut switching at `progress >= 0.5`.
    Cut,
    /// Linear crossfade between outgoing scene A and incoming scene B.
    Fade,
    /// Directional swipe using OBS cubic ease-in-out.
    Swipe {
        /// Direction of travel along the canvas.
        direction: WipeDirection,
        /// When `true`, B swipes in over stationary A; when `false`, A swipes away revealing B.
        swipe_in: bool,
    },
    /// Directional slide where both A and B translate simultaneously using cubic ease-in-out.
    Slide {
        /// Direction of travel along the canvas.
        direction: WipeDirection,
    },
    /// Two-stage fade from A to `color` up to `switch_point`, then from `color` to B.
    FadeToColor {
        /// Normalized RGBA solid color `[r, g, b, a]` in `[0.0, 1.0]`.
        color: [f32; 4],
        /// Normalized transition progress in `(0.0, 1.0)` where the solid color peaks (default `0.5`).
        switch_point: f32,
    },
    /// Grayscale luma wipe driven by a [`BuiltinLumaMask`].
    LumaWipe {
        /// Procedural grayscale luma mask pattern.
        mask: BuiltinLumaMask,
        /// Edge feathering softness in `[0.0, 1.0]`.
        softness: f32,
        /// Whether to invert the luma mask (`1.0 - luma`).
        invert: bool,
    },
    /// Stinger overlay transition with optional Rec.709 luma track matte.
    Stinger {
        /// Normalized cut point in `[0.0, 1.0]` when `track_matte` is disabled.
        transition_point: f32,
        /// When `true`, blends A and B by the Rec.709 luminance of the track matte texture.
        track_matte: bool,
        /// When `true`, inverts the track matte luminance (`1.0 - luma`).
        invert_matte: bool,
    },
}

/// Unpacks an OBS packed 32-bit ABGR color (`0xAA_BB_GG_RR`) into normalized `[r, g, b, a]`.
#[must_use]
fn unpack_obs_abgr(packed: u32) -> [f32; 4] {
    let r = (packed & 0xFF) as f32 / 255.0;
    let g = ((packed >> 8) & 0xFF) as f32 / 255.0;
    let b = ((packed >> 16) & 0xFF) as f32 / 255.0;
    let a = ((packed >> 24) & 0xFF) as f32 / 255.0;
    [r, g, b, a]
}

impl TransitionParams {
    /// Extracts typed [`TransitionParams`] from a persistent [`TransitionRecord`].
    ///
    /// Recognizes all standard OBS `type_id` values (`"cut_transition"`,
    /// `"fade_transition"`, `"swipe_transition"`, `"slide_transition"`,
    /// `"fade_to_color_transition"`, `"wipe_transition"`, and
    /// `"obs_stinger_transition"`) as well as concise aliases. Unknown types fall
    /// back to [`Self::Fade`].
    #[must_use]
    pub fn from_transition_record(rec: &TransitionRecord) -> Self {
        let s = &rec.settings;
        match rec.type_id.as_str() {
            "cut_transition" | "cut" => Self::Cut,
            "fade_transition" | "fade" => Self::Fade,
            "swipe_transition" | "swipe" => {
                let direction = WipeDirection::from_obs_str(s.get_str("direction"));
                let swipe_in = s.get_bool("swipe_in");
                Self::Swipe {
                    direction,
                    swipe_in,
                }
            }
            "slide_transition" | "slide" => {
                let direction = WipeDirection::from_obs_str(s.get_str("direction"));
                Self::Slide { direction }
            }
            "fade_to_color_transition" | "fade_to_color" => {
                let color = if s.contains_key("color") {
                    unpack_obs_abgr(s.get_color("color"))
                } else {
                    [0.0, 0.0, 0.0, 1.0]
                };
                let switch_point = if s.contains_key("switch_point") {
                    let raw = s.get_f64("switch_point") as f32;
                    let norm = if raw > 1.0 { raw / 100.0 } else { raw };
                    norm.clamp(0.01, 0.99)
                } else {
                    0.5
                };
                Self::FadeToColor {
                    color,
                    switch_point,
                }
            }
            "wipe_transition" | "luma_wipe_transition" | "luma_wipe" => {
                let mask_str = {
                    let primary = s.get_str("luma_image");
                    if primary.is_empty() {
                        s.get_str("luma_mask")
                    } else {
                        primary
                    }
                };
                let mask = BuiltinLumaMask::from_obs_str(mask_str);
                let softness = if s.contains_key("luma_softness") {
                    (s.get_f64("luma_softness") as f32).clamp(0.0, 1.0)
                } else if s.contains_key("softness") {
                    (s.get_f64("softness") as f32).clamp(0.0, 1.0)
                } else {
                    0.03
                };
                let invert = s.get_bool("luma_invert") || s.get_bool("invert");
                Self::LumaWipe {
                    mask,
                    softness,
                    invert,
                }
            }
            "obs_stinger_transition" | "stinger_transition" | "stinger" => {
                let transition_point = if s.contains_key("transition_point") {
                    let raw = s.get_f64("transition_point") as f32;
                    let norm = if raw > 1.0 { raw / 100.0 } else { raw };
                    norm.clamp(0.0, 1.0)
                } else {
                    0.5
                };
                let track_matte =
                    s.get_bool("track_matte_enabled") || s.get_bool("track_matte");
                let invert_matte = s.get_bool("invert_matte");
                Self::Stinger {
                    transition_point,
                    track_matte,
                    invert_matte,
                }
            }
            _ => Self::Fade,
        }
    }
}

/// GPU uniform payload matching `TransitionUniforms` in `shaders/transitions.wgsl` (48 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
struct TransitionUniforms {
    progress: f32,
    param0: f32,
    param1: f32,
    param2: f32,
    color: [f32; 4],
    dir: [f32; 4],
}

/// Cached GPU texture and default view for a procedural luma mask or fallback texture.
struct CachedTexture {
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
}

/// Compiled GPU pipeline collection for all seven built-in OBS scene transitions.
pub struct TransitionPipeline {
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    pipe_cut: wgpu::RenderPipeline,
    pipe_fade: wgpu::RenderPipeline,
    pipe_swipe: wgpu::RenderPipeline,
    pipe_slide: wgpu::RenderPipeline,
    pipe_fade_to_color: wgpu::RenderPipeline,
    pipe_luma_wipe: wgpu::RenderPipeline,
    pipe_stinger: wgpu::RenderPipeline,
    luma_masks: HashMap<BuiltinLumaMask, CachedTexture>,
    fallback_white: CachedTexture,
    fallback_transparent: CachedTexture,
}

impl fmt::Debug for TransitionPipeline {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TransitionPipeline")
            .field("cached_luma_masks", &self.luma_masks.len())
            .finish_non_exhaustive()
    }
}

impl TransitionPipeline {
    /// Compiles all seven built-in transition pipelines for render targets of `format`
    /// and uploads all procedural [`BuiltinLumaMask`] textures to the GPU.
    #[must_use]
    pub fn new(ctx: &GpuContext, format: wgpu::TextureFormat) -> Self {
        let device = ctx.device();

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("robs-gpu-transitions-shader"),
            source: wgpu::ShaderSource::Wgsl(TRANSITIONS_SHADER_SRC.into()),
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("robs-gpu-transitions-bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 5,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("robs-gpu-transitions-layout"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });

        let build_pipe = |entry: &str, label: &str| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(label),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_fullscreen"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    buffers: &[],
                },
                primitive: wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleList,
                    strip_index_format: None,
                    front_face: wgpu::FrontFace::Ccw,
                    cull_mode: None,
                    unclipped_depth: false,
                    polygon_mode: wgpu::PolygonMode::Fill,
                    conservative: false,
                },
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some(entry),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: Some(REPLACE_BLEND),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            })
        };

        let pipe_cut = build_pipe("fs_cut", "robs-gpu-transition-cut");
        let pipe_fade = build_pipe("fs_fade", "robs-gpu-transition-fade");
        let pipe_swipe = build_pipe("fs_swipe", "robs-gpu-transition-swipe");
        let pipe_slide = build_pipe("fs_slide", "robs-gpu-transition-slide");
        let pipe_fade_to_color =
            build_pipe("fs_fade_to_color", "robs-gpu-transition-fade-to-color");
        let pipe_luma_wipe = build_pipe("fs_luma_wipe", "robs-gpu-transition-luma-wipe");
        let pipe_stinger = build_pipe("fs_stinger", "robs-gpu-transition-stinger");

        let sampler = ctx.create_linear_sampler(wgpu::AddressMode::ClampToEdge);

        let mut luma_masks = HashMap::with_capacity(BuiltinLumaMask::ALL.len());
        for mask in BuiltinLumaMask::ALL {
            let pixels =
                generate_luma_mask_rgba8(mask, DEFAULT_LUMA_MASK_SIZE, DEFAULT_LUMA_MASK_SIZE);
            let tex = Self::upload_linear_rgba8(
                ctx,
                DEFAULT_LUMA_MASK_SIZE,
                DEFAULT_LUMA_MASK_SIZE,
                &pixels,
                &format!("robs-gpu-luma-mask-{mask:?}"),
            );
            luma_masks.insert(mask, tex);
        }

        let fallback_white =
            Self::upload_linear_rgba8(ctx, 1, 1, &[255, 255, 255, 255], "robs-gpu-tr-white");
        let fallback_transparent =
            Self::upload_linear_rgba8(ctx, 1, 1, &[0, 0, 0, 0], "robs-gpu-tr-transparent");

        Self {
            bind_group_layout,
            sampler,
            pipe_cut,
            pipe_fade,
            pipe_swipe,
            pipe_slide,
            pipe_fade_to_color,
            pipe_luma_wipe,
            pipe_stinger,
            luma_masks,
            fallback_white,
            fallback_transparent,
        }
    }

    fn upload_linear_rgba8(
        ctx: &GpuContext,
        width: u32,
        height: u32,
        rgba: &[u8],
        label: &str,
    ) -> CachedTexture {
        let texture = ctx.device().create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        ctx.queue().write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width * 4),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        CachedTexture {
            _texture: texture,
            view,
        }
    }

    /// Encodes a transition pass blending `tex_a` (outgoing scene A) and `tex_b`
    /// (incoming scene B) into `dst` at normalized `progress` (`0.0..=1.0`).
    ///
    /// For [`TransitionParams::Stinger`], callers may provide optional `stinger_overlay`
    /// and `stinger_matte` texture views; when omitted, transparent black and opaque white
    /// fallback textures are bound respectively.
    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &self,
        ctx: &GpuContext,
        encoder: &mut wgpu::CommandEncoder,
        tex_a: &wgpu::TextureView,
        tex_b: &wgpu::TextureView,
        dst: &RenderTarget,
        params: &TransitionParams,
        progress: f32,
        stinger_overlay: Option<&wgpu::TextureView>,
        stinger_matte: Option<&wgpu::TextureView>,
    ) {
        let t = progress.clamp(0.0, 1.0);

        let (pipeline, uniforms, aux_view, stinger_view) = match *params {
            TransitionParams::Cut => (
                &self.pipe_cut,
                TransitionUniforms {
                    progress: t,
                    param0: 0.0,
                    param1: 0.0,
                    param2: 0.0,
                    color: [0.0; 4],
                    dir: [0.0; 4],
                },
                &self.fallback_white.view,
                &self.fallback_transparent.view,
            ),
            TransitionParams::Fade => (
                &self.pipe_fade,
                TransitionUniforms {
                    progress: t,
                    param0: 0.0,
                    param1: 0.0,
                    param2: 0.0,
                    color: [0.0; 4],
                    dir: [0.0; 4],
                },
                &self.fallback_white.view,
                &self.fallback_transparent.view,
            ),
            TransitionParams::Swipe {
                direction,
                swipe_in,
            } => {
                let d = direction.to_vec2();
                (
                    &self.pipe_swipe,
                    TransitionUniforms {
                        progress: t,
                        param0: if swipe_in { 1.0 } else { 0.0 },
                        param1: 0.0,
                        param2: 0.0,
                        color: [0.0; 4],
                        dir: [d[0], d[1], 0.0, 0.0],
                    },
                    &self.fallback_white.view,
                    &self.fallback_transparent.view,
                )
            }
            TransitionParams::Slide { direction } => {
                let d = direction.to_vec2();
                (
                    &self.pipe_slide,
                    TransitionUniforms {
                        progress: t,
                        param0: 0.0,
                        param1: 0.0,
                        param2: 0.0,
                        color: [0.0; 4],
                        dir: [d[0], d[1], 0.0, 0.0],
                    },
                    &self.fallback_white.view,
                    &self.fallback_transparent.view,
                )
            }
            TransitionParams::FadeToColor {
                color,
                switch_point,
            } => (
                &self.pipe_fade_to_color,
                TransitionUniforms {
                    progress: t,
                    param0: switch_point.clamp(0.001, 0.999),
                    param1: 0.0,
                    param2: 0.0,
                    color,
                    dir: [0.0; 4],
                },
                &self.fallback_white.view,
                &self.fallback_transparent.view,
            ),
            TransitionParams::LumaWipe {
                mask,
                softness,
                invert,
            } => {
                let mask_view = self
                    .luma_masks
                    .get(&mask)
                    .map_or(&self.fallback_white.view, |m| &m.view);
                (
                    &self.pipe_luma_wipe,
                    TransitionUniforms {
                        progress: t,
                        param0: softness.max(0.0),
                        param1: if invert { 1.0 } else { 0.0 },
                        param2: 0.0,
                        color: [0.0; 4],
                        dir: [0.0; 4],
                    },
                    mask_view,
                    &self.fallback_transparent.view,
                )
            }
            TransitionParams::Stinger {
                transition_point,
                track_matte,
                invert_matte,
            } => (
                &self.pipe_stinger,
                TransitionUniforms {
                    progress: t,
                    param0: transition_point.clamp(0.0, 1.0),
                    param1: if track_matte { 1.0 } else { 0.0 },
                    param2: if invert_matte { 1.0 } else { 0.0 },
                    color: [0.0; 4],
                    dir: [0.0; 4],
                },
                stinger_matte.unwrap_or(&self.fallback_white.view),
                stinger_overlay.unwrap_or(&self.fallback_transparent.view),
            ),
        };

        let uniform_buf = ctx
            .device()
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("robs-gpu-transition-uniforms"),
                contents: bytemuck::bytes_of(&uniforms),
                usage: wgpu::BufferUsages::UNIFORM,
            });

        let bind_group = ctx.device().create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("robs-gpu-transition-bg"),
            layout: &self.bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: uniform_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(tex_a),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(tex_b),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(aux_view),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::TextureView(stinger_view),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
            ],
        });

        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("robs-gpu-transition-pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: dst.view(),
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &bind_group, &[]);
        pass.draw(0..3, 0..1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::target::readback_texture_rgba8;

    fn solid_rgba(w: u32, h: u32, px: [u8; 4]) -> Vec<u8> {
        let mut out = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            out.extend_from_slice(&px);
        }
        out
    }

    fn pixel_at(buf: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
        let idx = ((y * width + x) * 4) as usize;
        [buf[idx], buf[idx + 1], buf[idx + 2], buf[idx + 3]]
    }

    fn assert_pixel_near(actual: [u8; 4], expected: [u8; 4], tol: u8) {
        for c in 0..4 {
            assert!(
                actual[c].abs_diff(expected[c]) <= tol,
                "channel {c} mismatch: actual={actual:?}, expected={expected:?} (tol={tol})"
            );
        }
    }

    fn run_transition(
        ctx: &GpuContext,
        pipe: &TransitionPipeline,
        a: &RenderTarget,
        b: &RenderTarget,
        dst: &RenderTarget,
        params: &TransitionParams,
        progress: f32,
        overlay: Option<&wgpu::TextureView>,
        matte: Option<&wgpu::TextureView>,
    ) -> Vec<u8> {
        let mut enc = ctx
            .device()
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("transition-test-enc"),
            });
        pipe.render(ctx, &mut enc, a.view(), b.view(), dst, params, progress, overlay, matte);
        ctx.queue().submit(std::iter::once(enc.finish()));
        readback_texture_rgba8(ctx, dst).expect("readback transition output")
    }

    #[test]
    fn procedural_luma_masks_dimensions_and_invariants() {
        assert!(generate_luma_mask_rgba8(BuiltinLumaMask::LinearHorizontal, 0, 16).is_empty());
        assert!(generate_luma_mask_rgba8(BuiltinLumaMask::LinearHorizontal, 16, 0).is_empty());

        for mask in BuiltinLumaMask::ALL {
            let data = generate_luma_mask_rgba8(mask, 32, 32);
            assert_eq!(data.len(), 32 * 32 * 4);
            // Every pixel is grayscale with alpha = 255.
            for chunk in data.chunks_exact(4) {
                assert_eq!(chunk[0], chunk[1]);
                assert_eq!(chunk[1], chunk[2]);
                assert_eq!(chunk[3], 255);
            }
        }

        // LinearHorizontal: left edge = 0, right edge = 255.
        let lh = generate_luma_mask_rgba8(BuiltinLumaMask::LinearHorizontal, 16, 8);
        assert_eq!(pixel_at(&lh, 16, 0, 4)[0], 0);
        assert_eq!(pixel_at(&lh, 16, 15, 4)[0], 255);

        // LinearVertical: top edge = 0, bottom edge = 255.
        let lv = generate_luma_mask_rgba8(BuiltinLumaMask::LinearVertical, 8, 16);
        assert_eq!(pixel_at(&lv, 8, 4, 0)[0], 0);
        assert_eq!(pixel_at(&lv, 8, 4, 15)[0], 255);

        // Diamond: center near 0, corners = 255.
        let dm = generate_luma_mask_rgba8(BuiltinLumaMask::Diamond, 17, 17);
        assert_eq!(pixel_at(&dm, 17, 8, 8)[0], 0);
        assert_eq!(pixel_at(&dm, 17, 0, 0)[0], 255);
        assert_eq!(pixel_at(&dm, 17, 16, 16)[0], 255);

        // BarnDoorHorizontal: center column = 0, left & right edges = 255.
        let bd = generate_luma_mask_rgba8(BuiltinLumaMask::BarnDoorHorizontal, 17, 9);
        assert_eq!(pixel_at(&bd, 17, 8, 4)[0], 0);
        assert_eq!(pixel_at(&bd, 17, 0, 4)[0], 255);
        assert_eq!(pixel_at(&bd, 17, 16, 4)[0], 255);
    }

    #[test]
    fn from_transition_record_parses_all_builtin_types() {
        let cut = TransitionRecord::new("cut_transition", "Cut", Some(0));
        assert_eq!(TransitionParams::from_transition_record(&cut), TransitionParams::Cut);

        let fade = TransitionRecord::new("fade_transition", "Fade", None);
        assert_eq!(TransitionParams::from_transition_record(&fade), TransitionParams::Fade);

        let mut swipe = TransitionRecord::new("swipe_transition", "Swipe", None);
        swipe.settings.set_str("direction", "right");
        swipe.settings.set_bool("swipe_in", true);
        assert_eq!(
            TransitionParams::from_transition_record(&swipe),
            TransitionParams::Swipe {
                direction: WipeDirection::Right,
                swipe_in: true,
            }
        );

        let mut slide = TransitionRecord::new("slide_transition", "Slide", None);
        slide.settings.set_str("direction", "up");
        assert_eq!(
            TransitionParams::from_transition_record(&slide),
            TransitionParams::Slide {
                direction: WipeDirection::Up,
            }
        );

        let mut ftc = TransitionRecord::new("fade_to_color_transition", "FadeColor", None);
        ftc.settings.set_color("color", 0xFF00_00FF); // ABGR: R=255, G=0, B=0, A=255
        ftc.settings.set_i64("switch_point", 50);
        assert_eq!(
            TransitionParams::from_transition_record(&ftc),
            TransitionParams::FadeToColor {
                color: [1.0, 0.0, 0.0, 1.0],
                switch_point: 0.5,
            }
        );

        let mut luma = TransitionRecord::new("wipe_transition", "Luma Wipe", None);
        luma.settings.set_str("luma_image", "diamond.png");
        luma.settings.set_f64("luma_softness", 0.2);
        luma.settings.set_bool("luma_invert", true);
        assert_eq!(
            TransitionParams::from_transition_record(&luma),
            TransitionParams::LumaWipe {
                mask: BuiltinLumaMask::Diamond,
                softness: 0.2,
                invert: true,
            }
        );

        let mut stinger = TransitionRecord::new("obs_stinger_transition", "Stinger", None);
        stinger.settings.set_f64("transition_point", 0.4);
        stinger.settings.set_bool("track_matte_enabled", true);
        stinger.settings.set_bool("invert_matte", true);
        assert_eq!(
            TransitionParams::from_transition_record(&stinger),
            TransitionParams::Stinger {
                transition_point: 0.4,
                track_matte: true,
                invert_matte: true,
            }
        );
    }

    #[test]
    fn headless_gpu_transitions_exact_pixels() {
        let ctx = GpuContext::new_headless().expect("headless GPU context");
        let fmt = wgpu::TextureFormat::Rgba8Unorm;
        let w = 32u32;
        let h = 16u32;

        let tex_a = RenderTarget::new(ctx.device(), w, h, fmt, "tr-a").unwrap();
        let tex_b = RenderTarget::new(ctx.device(), w, h, fmt, "tr-b").unwrap();
        let dst = RenderTarget::new(ctx.device(), w, h, fmt, "tr-dst").unwrap();

        let red = [255, 0, 0, 255];
        let blue = [0, 0, 255, 255];
        tex_a.upload_rgba8(ctx.queue(), &solid_rgba(w, h, red)).unwrap();
        tex_b.upload_rgba8(ctx.queue(), &solid_rgba(w, h, blue)).unwrap();

        let pipe = TransitionPipeline::new(&ctx, fmt);

        // 1. Cut: < 0.5 -> A (red), >= 0.5 -> B (blue).
        let cut_early = run_transition(&ctx, &pipe, &tex_a, &tex_b, &dst, &TransitionParams::Cut, 0.25, None, None);
        assert_pixel_near(pixel_at(&cut_early, w, 16, 8), red, 1);
        let cut_late = run_transition(&ctx, &pipe, &tex_a, &tex_b, &dst, &TransitionParams::Cut, 0.5, None, None);
        assert_pixel_near(pixel_at(&cut_late, w, 16, 8), blue, 1);

        // 2. Fade at 0.5 -> exact 50/50 blend (128, 0, 128, 255).
        let fade_mid = run_transition(&ctx, &pipe, &tex_a, &tex_b, &dst, &TransitionParams::Fade, 0.5, None, None);
        assert_pixel_near(pixel_at(&fade_mid, w, 16, 8), [128, 0, 128, 255], 2);

        // 3. Swipe Right (swipe_in = true) at progress = 0.5:
        //    left half (x = 4) is B (blue), right half (x = 28) is A (red).
        let swipe = TransitionParams::Swipe {
            direction: WipeDirection::Right,
            swipe_in: true,
        };
        let swipe_mid = run_transition(&ctx, &pipe, &tex_a, &tex_b, &dst, &swipe, 0.5, None, None);
        assert_pixel_near(pixel_at(&swipe_mid, w, 4, 8), blue, 1);
        assert_pixel_near(pixel_at(&swipe_mid, w, 28, 8), red, 1);

        // 4. Slide Left at progress = 0.5:
        //    left half (x = 4) is A (red), right half (x = 28) is B (blue).
        let slide = TransitionParams::Slide {
            direction: WipeDirection::Left,
        };
        let slide_mid = run_transition(&ctx, &pipe, &tex_a, &tex_b, &dst, &slide, 0.5, None, None);
        assert_pixel_near(pixel_at(&slide_mid, w, 4, 8), red, 1);
        assert_pixel_near(pixel_at(&slide_mid, w, 28, 8), blue, 1);

        // 5. Fade to Color (green) at switch_point = 0.5 -> pure green.
        let ftc = TransitionParams::FadeToColor {
            color: [0.0, 1.0, 0.0, 1.0],
            switch_point: 0.5,
        };
        let ftc_mid = run_transition(&ctx, &pipe, &tex_a, &tex_b, &dst, &ftc, 0.5, None, None);
        assert_pixel_near(pixel_at(&ftc_mid, w, 16, 8), [0, 255, 0, 255], 1);

        // 6. Luma Wipe (LinearHorizontal, hard edge) at progress = 0.5:
        //    left side (luma < 0.5) is B (blue), right side (luma > 0.5) is A (red).
        let luma = TransitionParams::LumaWipe {
            mask: BuiltinLumaMask::LinearHorizontal,
            softness: 0.0,
            invert: false,
        };
        let luma_mid = run_transition(&ctx, &pipe, &tex_a, &tex_b, &dst, &luma, 0.5, None, None);
        assert_pixel_near(pixel_at(&luma_mid, w, 4, 8), blue, 1);
        assert_pixel_near(pixel_at(&luma_mid, w, 28, 8), red, 1);

        // 7. Stinger with track matte: white matte -> B (blue), inverted matte -> A (red).
        let matte_tex = RenderTarget::new(ctx.device(), w, h, fmt, "tr-matte").unwrap();
        matte_tex
            .upload_rgba8(ctx.queue(), &solid_rgba(w, h, [255, 255, 255, 255]))
            .unwrap();
        let stinger = TransitionParams::Stinger {
            transition_point: 0.5,
            track_matte: true,
            invert_matte: false,
        };
        let st_out = run_transition(
            &ctx,
            &pipe,
            &tex_a,
            &tex_b,
            &dst,
            &stinger,
            0.2,
            None,
            Some(matte_tex.view()),
        );
        assert_pixel_near(pixel_at(&st_out, w, 16, 8), blue, 1);

        let stinger_inv = TransitionParams::Stinger {
            transition_point: 0.5,
            track_matte: true,
            invert_matte: true,
        };
        let st_inv_out = run_transition(
            &ctx,
            &pipe,
            &tex_a,
            &tex_b,
            &dst,
            &stinger_inv,
            0.2,
            None,
            Some(matte_tex.view()),
        );
        assert_pixel_near(pixel_at(&st_inv_out, w, 16, 8), red, 1);
    }
}
