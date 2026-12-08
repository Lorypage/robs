//! GPU scene compositor, offscreen target management, and output scaling for ROBS.
//!
//! [`SceneCompositor`] renders [`StudioEngine`] Preview and Program scenes into
//! offscreen [`RenderTarget`]s with full 2D transforms ([`robs_core::transform::Transform2D`]), UV cropping,
//! all seven OBS [`BlendMode`]s, recursive group children, per-source GPU video filter
//! chains ([`VideoFilterPipeline`]), live scene transitions ([`TransitionPipeline`]),
//! and configurable output resampling scalers (`Point`, `Bilinear`, `Bicubic`,
//! `Lanczos`, and `Area`).

use std::collections::{HashMap, HashSet};
use std::fmt;

use bytemuck::{Pod, Zeroable};
use glam::{Mat4, Vec2, Vec3, Vec4};

/// Builds a 2D orthographic projection matrix mapping `[left..right] x [top..bottom]`
/// into WebGPU NDC `[-1..1] x [1..-1]` with `z` mapped to `0.5`.
#[inline]
fn ortho_2d(left: f32, right: f32, bottom: f32, top: f32) -> Mat4 {
    let rml = right - left;
    let tmb = top - bottom;
    Mat4::from_cols(
        Vec4::new(2.0 / rml, 0.0, 0.0, 0.0),
        Vec4::new(0.0, 2.0 / tmb, 0.0, 0.0),
        Vec4::new(0.0, 0.0, -0.5, 0.0),
        Vec4::new(-(right + left) / rml, -(top + bottom) / tmb, 0.5, 1.0),
    )
}
use robs_core::engine::StudioEngine;
use robs_core::ids::{SceneId, SourceId};
use robs_core::scene::{Scene, SceneItem};
use robs_core::types::{BlendMode, ScaleType, SourceKind};
use wgpu::util::DeviceExt;

use crate::blend::{REPLACE_BLEND, blend_state_for_mode};
use crate::context::GpuContext;
use crate::error::{GpuError, GpuResult};
use crate::filters::{VideoFilterParams, VideoFilterPipeline};
use crate::target::{AsyncReadbackRing, DEFAULT_TARGET_FORMAT, RenderTarget, readback_texture_rgba8};
use crate::transitions::{TransitionParams, TransitionPipeline};

/// Embedded WGSL source for textured and solid-color quad compositing.
const COMPOSITE_SHADER_SRC: &str = include_str!("shaders/composite.wgsl");

/// Embedded WGSL source for all five OBS-compatible output resampling scalers.
const SCALERS_SHADER_SRC: &str = include_str!("shaders/scalers.wgsl");

/// Embedded WGSL source for GPU RGBA8 -> BT.709 limited-range NV12 packing.
const NV12_PACK_SHADER_SRC: &str = include_str!("shaders/nv12_pack.wgsl");

/// Maximum allowed nested scene recursion depth to prevent runaway nesting.
const MAX_SCENE_RECURSION_DEPTH: usize = 8;

/// All seven [`BlendMode`] variants in fixed array-index order.
const ALL_BLEND_MODES: [BlendMode; 7] = [
    BlendMode::Normal,
    BlendMode::Additive,
    BlendMode::Subtract,
    BlendMode::Screen,
    BlendMode::Multiply,
    BlendMode::Lighten,
    BlendMode::Darken,
];

/// Maps a [`BlendMode`] to its slot index in [`ALL_BLEND_MODES`].
#[inline]
const fn blend_mode_index(mode: BlendMode) -> usize {
    match mode {
        BlendMode::Normal => 0,
        BlendMode::Additive => 1,
        BlendMode::Subtract => 2,
        BlendMode::Screen => 3,
        BlendMode::Multiply => 4,
        BlendMode::Lighten => 5,
        BlendMode::Darken => 6,
    }
}

/// GPU uniform layout matching `struct CompositeUniforms` in `shaders/composite.wgsl` (112 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
struct CompositeUniforms {
    mvp: [[f32; 4]; 4],
    uv_rect: [f32; 4],
    color: [f32; 4],
    flags: [f32; 4],
}

/// GPU uniform layout matching `struct ScalerUniforms` in `shaders/scalers.wgsl` (32 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
struct ScalerUniforms {
    base_dim: [f32; 2],
    base_dim_i: [f32; 2],
    out_dim: [f32; 2],
    _pad: [f32; 2],
}

/// GPU uniform layout matching `struct Nv12PackUniforms` in `shaders/nv12_pack.wgsl` (16 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
struct Nv12PackUniforms {
    src_width: u32,
    src_height: u32,
    out_width: u32,
    out_height: u32,
}

/// Precompiled GPU pipeline for packing `output_target` into an `R8Unorm` BT.709 NV12 frame.
struct Nv12PackPipeline {
    bind_group_layout: wgpu::BindGroupLayout,
    pipeline: wgpu::RenderPipeline,
}

/// Lazily allocated GPU `R8Unorm` target, cached bind group, and 4-slot async readback ring
/// for zero-CPU-cost BT.709 NV12 frame readback.
struct Nv12ReadbackState {
    target: RenderTarget,
    ring: AsyncReadbackRing,
    bind_group: wgpu::BindGroup,
    src_size: (u32, u32),
    nv12_size: (u32, u32),
}

/// Uploaded GPU texture and generation stamp for a video source.
pub struct SourceTexture {
    /// Width of the uploaded texture in pixels.
    pub width: u32,
    /// Height of the uploaded texture in pixels.
    pub height: u32,
    /// Underlying GPU texture format (`Rgba8UnormSrgb` or `Bgra8UnormSrgb`).
    pub format: wgpu::TextureFormat,
    /// When `true`, forces alpha to `1.0` in the compositor shader (used for opaque desktop/WGC BGRA captures).
    pub force_opaque: bool,
    /// Owning GPU 2D texture handle.
    pub texture: wgpu::Texture,
    /// Default 2D texture view covering mip level 0.
    pub view: wgpu::TextureView,
    /// Monotonic frame generation used to skip redundant uploads.
    pub generation: u64,
}

impl fmt::Debug for SourceTexture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SourceTexture")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

/// Precompiled GPU pipelines for all five output resampling scalers.
struct ScalerPipelines {
    bind_group_layout: wgpu::BindGroupLayout,
    bilinear: wgpu::RenderPipeline,
    bilinear_lowres: wgpu::RenderPipeline,
    bicubic: wgpu::RenderPipeline,
    lanczos: wgpu::RenderPipeline,
    area: wgpu::RenderPipeline,
}

/// Offscreen GPU scene compositor for ROBS Preview, Program, and scaled Output canvases.
pub struct SceneCompositor {
    ctx: GpuContext,
    base_size: (u32, u32),
    output_size: (u32, u32),
    format: wgpu::TextureFormat,
    composite_bgl: wgpu::BindGroupLayout,
    composite_pipelines: [wgpu::RenderPipeline; 7],
    scalers: ScalerPipelines,
    nv12_pack: Nv12PackPipeline,
    filters: VideoFilterPipeline,
    transitions: TransitionPipeline,
    linear_sampler: wgpu::Sampler,
    nearest_sampler: wgpu::Sampler,
    _fallback_white_tex: wgpu::Texture,
    fallback_white_view: wgpu::TextureView,
    sources: HashMap<SourceId, SourceTexture>,
    preview_target: RenderTarget,
    program_target: RenderTarget,
    transition_a: RenderTarget,
    transition_b: RenderTarget,
    scratch_a: RenderTarget,
    scratch_b: RenderTarget,
    output_target: RenderTarget,
    async_readback: Option<AsyncReadbackRing>,
    async_nv12_readback: Option<Nv12ReadbackState>,
}

impl fmt::Debug for SceneCompositor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SceneCompositor")
            .field("base_size", &self.base_size)
            .field("output_size", &self.output_size)
            .field("format", &self.format)
            .field("uploaded_sources", &self.sources.len())
            .finish_non_exhaustive()
    }
}

impl SceneCompositor {
    /// Creates a new [`SceneCompositor`] with offscreen render targets sized to
    /// `base_width × base_height` (compositing canvas) and `output_width × output_height`
    /// (scaled encoder output).
    ///
    /// # Errors
    ///
    /// Returns [`GpuError::InvalidDimensions`] if any canvas or output dimension is zero.
    pub fn new(
        ctx: GpuContext,
        base_width: u32,
        base_height: u32,
        output_width: u32,
        output_height: u32,
    ) -> GpuResult<Self> {
        if base_width == 0 || base_height == 0 {
            return Err(GpuError::InvalidDimensions(base_width, base_height));
        }
        if output_width == 0 || output_height == 0 {
            return Err(GpuError::InvalidDimensions(output_width, output_height));
        }

        let format = DEFAULT_TARGET_FORMAT;
        let device = ctx.device();

        let (composite_bgl, composite_pipelines) = Self::build_composite_pipelines(device, format);
        let scalers = Self::build_scaler_pipelines(device, format);
        let nv12_pack = Self::build_nv12_pack_pipeline(device);
        let filters = VideoFilterPipeline::new(&ctx, format);
        let transitions = TransitionPipeline::new(&ctx, format);

        let linear_sampler = ctx.create_linear_sampler(wgpu::AddressMode::ClampToEdge);
        let nearest_sampler = ctx.create_nearest_sampler(wgpu::AddressMode::ClampToEdge);

        let (fallback_white_tex, fallback_white_view) = Self::create_fallback_white(&ctx, format);

        let preview_target = RenderTarget::new(
            device,
            base_width,
            base_height,
            format,
            "robs-gpu-preview",
        )?;
        let program_target = RenderTarget::new(
            device,
            base_width,
            base_height,
            format,
            "robs-gpu-program",
        )?;
        let transition_a = RenderTarget::new(
            device,
            base_width,
            base_height,
            format,
            "robs-gpu-transition-a",
        )?;
        let transition_b = RenderTarget::new(
            device,
            base_width,
            base_height,
            format,
            "robs-gpu-transition-b",
        )?;
        let scratch_a = RenderTarget::new(
            device,
            base_width,
            base_height,
            format,
            "robs-gpu-scratch-a",
        )?;
        let scratch_b = RenderTarget::new(
            device,
            base_width,
            base_height,
            format,
            "robs-gpu-scratch-b",
        )?;
        let output_target = RenderTarget::new(
            device,
            output_width,
            output_height,
            format,
            "robs-gpu-output",
        )?;

        Ok(Self {
            ctx,
            base_size: (base_width, base_height),
            output_size: (output_width, output_height),
            format,
            composite_bgl,
            composite_pipelines,
            scalers,
            nv12_pack,
            filters,
            transitions,
            linear_sampler,
            nearest_sampler,
            _fallback_white_tex: fallback_white_tex,
            fallback_white_view,
            sources: HashMap::new(),
            preview_target,
            program_target,
            transition_a,
            transition_b,
            scratch_a,
            scratch_b,
            output_target,
            async_readback: None,
            async_nv12_readback: None,
        })
    }

    fn build_composite_pipelines(
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
    ) -> (wgpu::BindGroupLayout, [wgpu::RenderPipeline; 7]) {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("robs-gpu-composite-shader"),
            source: wgpu::ShaderSource::Wgsl(COMPOSITE_SHADER_SRC.into()),
        });

        let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("robs-gpu-composite-bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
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
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("robs-gpu-composite-layout"),
            bind_group_layouts: &[Some(&bgl)],
            immediate_size: 0,
        });

        let pipelines = std::array::from_fn(|idx| {
            let mode = ALL_BLEND_MODES[idx];
            let label = format!("robs-gpu-composite-{mode:?}");
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(&label),
                layout: Some(&layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_quad"),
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
                    entry_point: Some("fs_composite"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: Some(blend_state_for_mode(mode)),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            })
        });

        (bgl, pipelines)
    }

    fn build_scaler_pipelines(
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
    ) -> ScalerPipelines {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("robs-gpu-scalers-shader"),
            source: wgpu::ShaderSource::Wgsl(SCALERS_SHADER_SRC.into()),
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("robs-gpu-scalers-bgl"),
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
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("robs-gpu-scalers-layout"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });

        let make = |entry: &str, label: &str| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(label),
                layout: Some(&layout),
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

        ScalerPipelines {
            bind_group_layout,
            bilinear: make("fs_bilinear", "robs-gpu-scaler-bilinear"),
            bilinear_lowres: make("fs_bilinear_lowres", "robs-gpu-scaler-bilinear-lowres"),
            bicubic: make("fs_bicubic", "robs-gpu-scaler-bicubic"),
            lanczos: make("fs_lanczos", "robs-gpu-scaler-lanczos"),
            area: make("fs_area", "robs-gpu-scaler-area"),
        }
    }

    fn build_nv12_pack_pipeline(device: &wgpu::Device) -> Nv12PackPipeline {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("robs-gpu-nv12-pack-shader"),
            source: wgpu::ShaderSource::Wgsl(NV12_PACK_SHADER_SRC.into()),
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("robs-gpu-nv12-pack-bgl"),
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
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
            ],
        });

        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("robs-gpu-nv12-pack-layout"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("robs-gpu-nv12-pack-pipeline"),
            layout: Some(&layout),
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
                entry_point: Some("fs_nv12_pack"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::R8Unorm,
                    blend: None,
                    write_mask: wgpu::ColorWrites::RED,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });

        Nv12PackPipeline {
            bind_group_layout,
            pipeline,
        }
    }

    fn create_fallback_white(
        ctx: &GpuContext,
        format: wgpu::TextureFormat,
    ) -> (wgpu::Texture, wgpu::TextureView) {
        let texture = ctx.device().create_texture(&wgpu::TextureDescriptor {
            label: Some("robs-gpu-fallback-white"),
            size: wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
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
            &[255u8, 255, 255, 255],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(4),
                rows_per_image: Some(1),
            },
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        (texture, view)
    }

    /// Returns a reference to the shared [`GpuContext`].
    #[must_use]
    pub fn context(&self) -> &GpuContext {
        &self.ctx
    }

    /// Resizes the base compositing targets and scaled output target.
    ///
    /// Targets whose dimensions are unchanged are not reallocated.
    ///
    /// # Errors
    ///
    /// Returns [`GpuError::InvalidDimensions`] if any requested dimension is zero.
    pub fn resize_canvas(
        &mut self,
        base_width: u32,
        base_height: u32,
        output_width: u32,
        output_height: u32,
    ) -> GpuResult<()> {
        if base_width == 0 || base_height == 0 {
            return Err(GpuError::InvalidDimensions(base_width, base_height));
        }
        if output_width == 0 || output_height == 0 {
            return Err(GpuError::InvalidDimensions(output_width, output_height));
        }

        let device = self.ctx.device();
        self.preview_target.resize(device, base_width, base_height)?;
        self.program_target.resize(device, base_width, base_height)?;
        self.transition_a.resize(device, base_width, base_height)?;
        self.transition_b.resize(device, base_width, base_height)?;
        self.scratch_a.resize(device, base_width, base_height)?;
        self.scratch_b.resize(device, base_width, base_height)?;
        self.output_target
            .resize(device, output_width, output_height)?;

        self.base_size = (base_width, base_height);
        self.output_size = (output_width, output_height);
        self.async_readback = None;
        self.async_nv12_readback = None;
        Ok(())
    }

    /// Uploads a tightly packed 8-bit straight-alpha RGBA image for `source_id`.
    ///
    /// If a texture for `source_id` already exists with matching `width`, `height`, and
    /// `generation`, the upload is skipped immediately. When dimensions match but
    /// `generation` changed, the existing GPU texture is updated in place without
    /// reallocation.
    ///
    /// # Errors
    ///
    /// Returns [`GpuError::InvalidDimensions`] if `width == 0`, `height == 0`, or stride
    /// computation overflows, or [`GpuError::Other`] if `rgba.len() != width * height * 4`.
    pub fn upload_source_rgba(
        &mut self,
        source_id: SourceId,
        width: u32,
        height: u32,
        generation: u64,
        rgba: &[u8],
    ) -> GpuResult<()> {
        self.upload_source_pixels(source_id, width, height, generation, rgba, self.format, false)
    }

    /// Uploads a tightly packed 8-bit opaque `BGRA8` image (e.g. from Windows Graphics Capture
    /// or Win32 GDI) directly into a native `Bgra8UnormSrgb` GPU texture without CPU channel
    /// swizzling, forcing alpha to `1.0` in the compositor shader.
    ///
    /// # Errors
    ///
    /// Returns [`GpuError::InvalidDimensions`] if `width == 0`, `height == 0`, or stride
    /// computation overflows, or [`GpuError::Other`] if `bgra.len() != width * height * 4`.
    pub fn upload_source_bgra(
        &mut self,
        source_id: SourceId,
        width: u32,
        height: u32,
        generation: u64,
        bgra: &[u8],
    ) -> GpuResult<()> {
        let bgra_format = if self.format.is_srgb() {
            wgpu::TextureFormat::Bgra8UnormSrgb
        } else {
            wgpu::TextureFormat::Bgra8Unorm
        };
        self.upload_source_pixels(source_id, width, height, generation, bgra, bgra_format, true)
    }

    #[allow(clippy::too_many_arguments)]
    fn upload_source_pixels(
        &mut self,
        source_id: SourceId,
        width: u32,
        height: u32,
        generation: u64,
        pixels: &[u8],
        tex_format: wgpu::TextureFormat,
        force_opaque: bool,
    ) -> GpuResult<()> {
        if width == 0 || height == 0 {
            return Err(GpuError::InvalidDimensions(width, height));
        }
        let bytes_per_row = width
            .checked_mul(4)
            .ok_or(GpuError::InvalidDimensions(width, height))?;
        let expected_len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or(GpuError::InvalidDimensions(width, height))?;

        if pixels.len() != expected_len {
            return Err(GpuError::Other(format!(
                "source pixel upload size mismatch for {width}x{height}: expected {expected_len} bytes, got {}",
                pixels.len()
            )));
        }

        if let Some(existing) = self.sources.get_mut(&source_id) {
            if existing.width == width
                && existing.height == height
                && existing.format == tex_format
            {
                existing.force_opaque = force_opaque;
                if existing.generation == generation {
                    return Ok(());
                }
                self.ctx.queue().write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &existing.texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    pixels,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(bytes_per_row),
                        rows_per_image: Some(height),
                    },
                    wgpu::Extent3d {
                        width,
                        height,
                        depth_or_array_layers: 1,
                    },
                );
                existing.generation = generation;
                return Ok(());
            }
        }

        let texture = self.ctx.device().create_texture(&wgpu::TextureDescriptor {
            label: Some("robs-gpu-source-texture"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: tex_format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });

        self.ctx.queue().write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(bytes_per_row),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );

        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        self.sources.insert(
            source_id,
            SourceTexture {
                width,
                height,
                format: tex_format,
                force_opaque,
                texture,
                view,
                generation,
            },
        );
        Ok(())
    }

    /// Releases the uploaded GPU texture for `source_id`, if present.
    pub fn remove_source_texture(&mut self, source_id: SourceId) {
        self.sources.remove(&source_id);
    }

    /// Renders the current Preview, Program (including any active scene transition), and
    /// optionally scaled Output frame from `engine`.
    ///
    /// - When Studio Mode is disabled and no transition is active, the Program render is
    ///   copied directly into [`Self::preview_target`] without re-rendering the scene.
    /// - When `engine.active_transition` is active, outgoing (`from_scene`) and incoming
    ///   (`to_scene`) scenes are rendered into `transition_a` and `transition_b` and blended
    ///   into [`Self::program_target`] via [`TransitionPipeline`].
    /// - When `scale_output` is `true`, [`Self::program_target`] is resampled into
    ///   [`Self::output_target`] using `engine.profile.video.scale_type`.
    ///
    /// # Errors
    ///
    /// Returns a [`GpuError`] if GPU command encoding or resource access fails.
    pub fn render_frame(
        &mut self,
        engine: &StudioEngine,
        elapsed_sec: f32,
        scale_output: bool,
    ) -> GpuResult<()> {
        let mut encoder =
            self.ctx
                .device()
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("robs-gpu-compositor-frame"),
                });

        let studio_mode = engine.global.ui.studio_mode;

        // 1. Render Program target (or active scene transition into Program target).
        if let Some(active) = &engine.active_transition {
            if let Some(from_scene) = engine.get_scene(active.from_scene) {
                self.render_scene_into(
                    &mut encoder,
                    engine,
                    from_scene,
                    &self.transition_a,
                    elapsed_sec,
                );
            } else {
                self.clear_target(&mut encoder, &self.transition_a);
            }

            if let Some(to_scene) = engine.get_scene(active.to_scene) {
                self.render_scene_into(
                    &mut encoder,
                    engine,
                    to_scene,
                    &self.transition_b,
                    elapsed_sec,
                );
            } else {
                self.clear_target(&mut encoder, &self.transition_b);
            }

            let params = engine
                .collection
                .transitions
                .iter()
                .find(|t| t.id == active.transition_id)
                .map(TransitionParams::from_transition_record)
                .unwrap_or(TransitionParams::Fade);

            self.transitions.render(
                &self.ctx,
                &mut encoder,
                self.transition_a.view(),
                self.transition_b.view(),
                &self.program_target,
                &params,
                active.progress(),
                None,
                None,
            );
        } else if let Some(program_scene) = engine.program_scene() {
            self.render_scene_into(
                &mut encoder,
                engine,
                program_scene,
                &self.program_target,
                elapsed_sec,
            );
        } else {
            self.clear_target(&mut encoder, &self.program_target);
        }

        // 2. Render Preview target (share Program render when Studio Mode is off and no
        //    transition is active).
        let can_share_program = !studio_mode && engine.active_transition.is_none();
        if can_share_program {
            encoder.copy_texture_to_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: self.program_target.texture(),
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyTextureInfo {
                    texture: self.preview_target.texture(),
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::Extent3d {
                    width: self.base_size.0,
                    height: self.base_size.1,
                    depth_or_array_layers: 1,
                },
            );
        } else if let Some(preview_scene) =
            engine.preview_scene().or_else(|| engine.program_scene())
        {
            self.render_scene_into(
                &mut encoder,
                engine,
                preview_scene,
                &self.preview_target,
                elapsed_sec,
            );
        } else {
            self.clear_target(&mut encoder, &self.preview_target);
        }

        // 3. Optionally rescale Program into Output target.
        if scale_output {
            self.scale_program_to_output(&mut encoder, engine.profile.video.scale_type);
        }

        self.ctx.queue().submit(std::iter::once(encoder.finish()));
        Ok(())
    }

    fn clear_target(&self, encoder: &mut wgpu::CommandEncoder, target: &RenderTarget) {
        let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("robs-gpu-clear-target"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target.view(),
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
    }

    fn render_scene_into(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        engine: &StudioEngine,
        scene: &Scene,
        target: &RenderTarget,
        elapsed_sec: f32,
    ) {
        self.clear_target(encoder, target);
        let mut visited_scenes = HashSet::new();
        visited_scenes.insert(scene.id);
        self.render_items_into(
            encoder,
            engine,
            &scene.items,
            Mat4::IDENTITY,
            target,
            elapsed_sec,
            &mut visited_scenes,
            0,
        );
    }

    /// Resolves a nested [`Scene`] referenced by `item` when it points to a scene source.
    fn resolve_nested_scene<'a>(
        engine: &'a StudioEngine,
        item: &SceneItem,
        source_rec: Option<&robs_core::source::SourceRecord>,
    ) -> Option<&'a Scene> {
        let target_scene_id = SceneId::from_uuid(item.source_id.as_uuid());

        if let Some(rec) = source_rec {
            if rec.kind == SourceKind::Scene || rec.type_id == "scene" {
                return engine
                    .collection
                    .scenes
                    .iter()
                    .find(|s| s.id == target_scene_id)
                    .or_else(|| {
                        engine
                            .collection
                            .scenes
                            .iter()
                            .find(|s| s.name == rec.name)
                    })
                    .or_else(|| {
                        engine
                            .collection
                            .scenes
                            .iter()
                            .find(|s| s.name == item.name)
                    });
            }
            return None;
        }

        // Imported OBS nested scenes may reference a scene UUID directly via `item.source_id`
        // without a separate `SourceRecord` entry in `collection.sources`.
        engine
            .collection
            .scenes
            .iter()
            .find(|s| s.id == target_scene_id)
    }

    #[allow(clippy::too_many_arguments)]
    fn render_items_into(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        engine: &StudioEngine,
        items: &[SceneItem],
        parent_matrix: Mat4,
        target: &RenderTarget,
        elapsed_sec: f32,
        visited_scenes: &mut HashSet<SceneId>,
        depth: usize,
    ) {
        let canvas_w = target.width() as f32;
        let canvas_h = target.height() as f32;
        let ortho = ortho_2d(0.0, canvas_w, canvas_h, 0.0);

        for item in items {
            if !item.visible {
                continue;
            }

            if let Some(children) = &item.group_children {
                let group_mat = Mat4::from_translation(item.transform.pos.extend(0.0))
                    * Mat4::from_rotation_z(item.transform.rot_deg.to_radians())
                    * Mat4::from_scale(Vec3::new(
                        item.transform.scale.x,
                        item.transform.scale.y,
                        1.0,
                    ));
                self.render_items_into(
                    encoder,
                    engine,
                    children,
                    parent_matrix * group_mat,
                    target,
                    elapsed_sec,
                    visited_scenes,
                    depth,
                );
                continue;
            }

            let source_rec = engine.get_source(item.source_id);
            if source_rec.is_some_and(|rec| !rec.enabled) {
                continue;
            }

            if let Some(nested_scene) = Self::resolve_nested_scene(engine, item, source_rec) {
                if depth < MAX_SCENE_RECURSION_DEPTH && visited_scenes.insert(nested_scene.id) {
                    let scene_mat = Mat4::from_translation(item.transform.pos.extend(0.0))
                        * Mat4::from_rotation_z(item.transform.rot_deg.to_radians())
                        * Mat4::from_scale(Vec3::new(
                            item.transform.scale.x,
                            item.transform.scale.y,
                            1.0,
                        ));
                    self.render_items_into(
                        encoder,
                        engine,
                        &nested_scene.items,
                        parent_matrix * scene_mat,
                        target,
                        elapsed_sec,
                        visited_scenes,
                        depth + 1,
                    );
                    visited_scenes.remove(&nested_scene.id);
                }
                continue;
            }

            let sampler = if item.scale_filter == ScaleType::Point {
                &self.nearest_sampler
            } else {
                &self.linear_sampler
            };

            if let Some(src_tex) = self.sources.get(&item.source_id) {
                let src_w = src_tex.width as f32;
                let src_h = src_tex.height as f32;
                let (mvp, uv_rect) =
                    Self::compute_item_mvp_and_uv(item, src_w, src_h, parent_matrix, ortho);

                let active_filters = Self::collect_video_filters(
                    source_rec,
                    src_w,
                    src_h,
                    elapsed_sec,
                );

                let opaque_flag = if src_tex.force_opaque { 1.0 } else { 0.0 };
                if active_filters.is_empty() {
                    self.draw_quad(
                        encoder,
                        target,
                        &src_tex.view,
                        sampler,
                        item.blend_mode,
                        wgpu::LoadOp::Load,
                        CompositeUniforms {
                            mvp: mvp.to_cols_array_2d(),
                            uv_rect,
                            color: [1.0, 1.0, 1.0, 1.0],
                            flags: [0.0, 1.0, 1.0, opaque_flag],
                        },
                    );
                } else {
                    let filtered_view = self.run_filter_chain_from_texture(
                        encoder,
                        &src_tex.view,
                        opaque_flag,
                        &active_filters,
                    );
                    self.draw_quad(
                        encoder,
                        target,
                        filtered_view,
                        sampler,
                        item.blend_mode,
                        wgpu::LoadOp::Load,
                        CompositeUniforms {
                            mvp: mvp.to_cols_array_2d(),
                            uv_rect,
                            color: [1.0, 1.0, 1.0, 1.0],
                            flags: [0.0, 1.0, 0.0, 0.0],
                        },
                    );
                }
            } else if let Some(rec) = source_rec {
                if matches!(rec.type_id.as_str(), "color_source" | "color_source_v3") {
                    let src_w = if rec.width > 0 {
                        rec.width as f32
                    } else {
                        let s_w = rec.settings.get_i64("width");
                        if s_w > 0 { s_w as f32 } else { canvas_w }
                    };
                    let src_h = if rec.height > 0 {
                        rec.height as f32
                    } else {
                        let s_h = rec.settings.get_i64("height");
                        if s_h > 0 { s_h as f32 } else { canvas_h }
                    };

                    let color_rgba = if rec.settings.contains_key("color") {
                        unpack_obs_abgr_to_target_space(
                            rec.settings.get_color("color"),
                            self.format.is_srgb(),
                        )
                    } else {
                        [1.0, 1.0, 1.0, 1.0]
                    };

                    let (mvp, uv_rect) =
                        Self::compute_item_mvp_and_uv(item, src_w, src_h, parent_matrix, ortho);

                    let active_filters = Self::collect_video_filters(
                        Some(rec),
                        src_w,
                        src_h,
                        elapsed_sec,
                    );

                    if active_filters.is_empty() {
                        self.draw_quad(
                            encoder,
                            target,
                            &self.fallback_white_view,
                            &self.nearest_sampler,
                            item.blend_mode,
                            wgpu::LoadOp::Load,
                            CompositeUniforms {
                                mvp: mvp.to_cols_array_2d(),
                                uv_rect,
                                color: color_rgba,
                                flags: [1.0, 1.0, 0.0, 0.0],
                            },
                        );
                    } else {
                        let filtered_view = self.run_filter_chain_from_solid(
                            encoder,
                            color_rgba,
                            &active_filters,
                        );
                        self.draw_quad(
                            encoder,
                            target,
                            filtered_view,
                            sampler,
                            item.blend_mode,
                            wgpu::LoadOp::Load,
                            CompositeUniforms {
                                mvp: mvp.to_cols_array_2d(),
                                uv_rect,
                                color: [1.0, 1.0, 1.0, 1.0],
                                flags: [0.0, 1.0, 0.0, 0.0],
                            },
                        );
                    }
                }
            }
        }
    }

    fn compute_item_mvp_and_uv(
        item: &SceneItem,
        src_w: f32,
        src_h: f32,
        parent_matrix: Mat4,
        ortho: Mat4,
    ) -> (Mat4, [f32; 4]) {
        let safe_w = src_w.max(1.0);
        let safe_h = src_h.max(1.0);
        let computed = item.transform.compute(Vec2::new(safe_w, safe_h));

        let crop_l = computed.effective_crop.left.max(0) as f32;
        let crop_t = computed.effective_crop.top.max(0) as f32;
        let crop_r = computed.effective_crop.right.max(0) as f32;
        let crop_b = computed.effective_crop.bottom.max(0) as f32;

        let cropped_w = (safe_w - crop_l - crop_r).max(1.0);
        let cropped_h = (safe_h - crop_t - crop_b).max(1.0);

        let u_min = (crop_l / safe_w).clamp(0.0, 1.0);
        let v_min = (crop_t / safe_h).clamp(0.0, 1.0);
        let u_max = ((safe_w - crop_r) / safe_w).clamp(u_min, 1.0);
        let v_max = ((safe_h - crop_b) / safe_h).clamp(v_min, 1.0);

        let unit_to_cropped = Mat4::from_scale(Vec3::new(cropped_w, cropped_h, 1.0));
        let mvp = ortho * parent_matrix * computed.draw_matrix * unit_to_cropped;
        (mvp, [u_min, v_min, u_max, v_max])
    }

    fn collect_video_filters(
        source_rec: Option<&robs_core::source::SourceRecord>,
        src_w: f32,
        src_h: f32,
        elapsed_sec: f32,
    ) -> Vec<VideoFilterParams> {
        let Some(rec) = source_rec else {
            return Vec::new();
        };
        rec.filters
            .iter()
            .filter(|f| f.enabled && !f.is_audio)
            .filter_map(|f| {
                VideoFilterParams::from_filter_record(
                    &f.type_id,
                    &f.settings,
                    src_w,
                    src_h,
                    elapsed_sec,
                )
            })
            .collect()
    }

    /// Blits a fullscreen unit quad `[0, 1]^2` into `scratch_a` (converting straight alpha
    /// to premultiplied) and ping-pongs all `active_filters` across `scratch_a`/`scratch_b`.
    fn run_filter_chain_from_texture(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        src_view: &wgpu::TextureView,
        opaque_flag: f32,
        active_filters: &[VideoFilterParams],
    ) -> &wgpu::TextureView {
        let fullscreen_mvp = ortho_2d(0.0, 1.0, 1.0, 0.0);
        self.draw_quad(
            encoder,
            &self.scratch_a,
            src_view,
            &self.linear_sampler,
            BlendMode::Normal,
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
            CompositeUniforms {
                mvp: fullscreen_mvp.to_cols_array_2d(),
                uv_rect: [0.0, 0.0, 1.0, 1.0],
                color: [1.0, 1.0, 1.0, 1.0],
                flags: [0.0, 1.0, 1.0, opaque_flag],
            },
        );
        self.ping_pong_filters(encoder, active_filters)
    }

    /// Fills `scratch_a` with a solid color and ping-pongs all `active_filters`.
    fn run_filter_chain_from_solid(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        color_rgba: [f32; 4],
        active_filters: &[VideoFilterParams],
    ) -> &wgpu::TextureView {
        let fullscreen_mvp = ortho_2d(0.0, 1.0, 1.0, 0.0);
        self.draw_quad(
            encoder,
            &self.scratch_a,
            &self.fallback_white_view,
            &self.nearest_sampler,
            BlendMode::Normal,
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
            CompositeUniforms {
                mvp: fullscreen_mvp.to_cols_array_2d(),
                uv_rect: [0.0, 0.0, 1.0, 1.0],
                color: color_rgba,
                flags: [1.0, 1.0, 0.0, 0.0],
            },
        );
        self.ping_pong_filters(encoder, active_filters)
    }

    fn ping_pong_filters(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        active_filters: &[VideoFilterParams],
    ) -> &wgpu::TextureView {
        let mut src_is_a = true;
        for params in active_filters {
            let (src, dst) = if src_is_a {
                (&self.scratch_a, &self.scratch_b)
            } else {
                (&self.scratch_b, &self.scratch_a)
            };
            self.filters
                .apply(&self.ctx, encoder, src, dst, params, None, None);
            src_is_a = !src_is_a;
        }
        if src_is_a {
            self.scratch_a.view()
        } else {
            self.scratch_b.view()
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_quad(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        target: &RenderTarget,
        src_view: &wgpu::TextureView,
        sampler: &wgpu::Sampler,
        blend_mode: BlendMode,
        load_op: wgpu::LoadOp<wgpu::Color>,
        uniforms: CompositeUniforms,
    ) {
        let uniform_buf =
            self.ctx
                .device()
                .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("robs-gpu-composite-uniforms"),
                    contents: bytemuck::bytes_of(&uniforms),
                    usage: wgpu::BufferUsages::UNIFORM,
                });

        let bind_group = self.ctx.device().create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("robs-gpu-composite-bg"),
            layout: &self.composite_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: uniform_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(src_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
            ],
        });

        let pipeline = &self.composite_pipelines[blend_mode_index(blend_mode)];

        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("robs-gpu-composite-pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target.view(),
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: load_op,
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
        pass.draw(0..6, 0..1);
    }

    fn scale_program_to_output(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        scale_type: ScaleType,
    ) {
        // When canvas and output dimensions match 1:1 (e.g. 1920x1080 -> 1920x1080), always
        // perform a bit-exact GPU copy just like OBS Studio instead of running a resampling
        // filter pass (eliminates unnecessary bicubic/lanczos softening and GPU overhead).
        if self.base_size == self.output_size {
            encoder.copy_texture_to_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: self.program_target.texture(),
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyTextureInfo {
                    texture: self.output_target.texture(),
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::Extent3d {
                    width: self.output_size.0,
                    height: self.output_size.1,
                    depth_or_array_layers: 1,
                },
            );
            return;
        }

        let bw = self.base_size.0 as f32;
        let bh = self.base_size.1 as f32;
        let ow = self.output_size.0 as f32;
        let oh = self.output_size.1 as f32;

        let is_lowres_downscale =
            self.output_size.0.saturating_mul(2) <= self.base_size.0
                || self.output_size.1.saturating_mul(2) <= self.base_size.1;

        let (pipeline, sampler) = match scale_type {
            ScaleType::Point => (&self.scalers.bilinear, &self.nearest_sampler),
            ScaleType::Disable => (&self.scalers.bilinear, &self.linear_sampler),
            ScaleType::Bilinear if is_lowres_downscale => {
                (&self.scalers.bilinear_lowres, &self.linear_sampler)
            }
            ScaleType::Bilinear => (&self.scalers.bilinear, &self.linear_sampler),
            ScaleType::Bicubic => (&self.scalers.bicubic, &self.linear_sampler),
            ScaleType::Lanczos => (&self.scalers.lanczos, &self.linear_sampler),
            ScaleType::Area => (&self.scalers.area, &self.linear_sampler),
        };

        let uniforms = ScalerUniforms {
            base_dim: [bw, bh],
            base_dim_i: [1.0 / bw, 1.0 / bh],
            out_dim: [ow, oh],
            _pad: [0.0, 0.0],
        };

        let uniform_buf =
            self.ctx
                .device()
                .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("robs-gpu-scaler-uniforms"),
                    contents: bytemuck::bytes_of(&uniforms),
                    usage: wgpu::BufferUsages::UNIFORM,
                });

        let bind_group = self.ctx.device().create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("robs-gpu-scaler-bg"),
            layout: &self.scalers.bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: uniform_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(self.program_target.view()),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
            ],
        });

        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("robs-gpu-scaler-pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: self.output_target.view(),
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

    /// Returns a reference to the offscreen Preview [`RenderTarget`].
    #[must_use]
    pub fn preview_target(&self) -> &RenderTarget {
        &self.preview_target
    }

    /// Returns a reference to the offscreen Program [`RenderTarget`].
    #[must_use]
    pub fn program_target(&self) -> &RenderTarget {
        &self.program_target
    }

    /// Returns a reference to the offscreen scaled Output [`RenderTarget`].
    #[must_use]
    pub fn output_target(&self) -> &RenderTarget {
        &self.output_target
    }

    /// Synchronously reads back the Program render target as `(width, height, rgba8_bytes)`.
    ///
    /// # Errors
    ///
    /// Returns [`GpuError::ReadbackFailed`] if GPU readback fails.
    pub fn readback_program_rgba(&self) -> GpuResult<(u32, u32, Vec<u8>)> {
        let bytes = readback_texture_rgba8(&self.ctx, &self.program_target)?;
        Ok((
            self.program_target.width(),
            self.program_target.height(),
            bytes,
        ))
    }

    /// Synchronously reads back the Preview render target as `(width, height, rgba8_bytes)`.
    ///
    /// # Errors
    ///
    /// Returns [`GpuError::ReadbackFailed`] if GPU readback fails.
    pub fn readback_preview_rgba(&self) -> GpuResult<(u32, u32, Vec<u8>)> {
        let bytes = readback_texture_rgba8(&self.ctx, &self.preview_target)?;
        Ok((
            self.preview_target.width(),
            self.preview_target.height(),
            bytes,
        ))
    }

    /// Synchronously reads back the scaled Output render target as `(width, height, rgba8_bytes)`.
    ///
    /// # Errors
    ///
    /// Returns [`GpuError::ReadbackFailed`] if GPU readback fails.
    pub fn readback_output_rgba(&self) -> GpuResult<(u32, u32, Vec<u8>)> {
        let bytes = readback_texture_rgba8(&self.ctx, &self.output_target)?;
        Ok((
            self.output_target.width(),
            self.output_target.height(),
            bytes,
        ))
    }

    /// Non-blocking persistent-ring readback of the scaled Output target for high-FPS recording.
    ///
    /// Drains any previously submitted GPU copies that have finished transferring to CPU memory
    /// and optionally enqueues a copy of the current output frame without ever stalling the
    /// render loop.
    pub fn poll_async_output_readback(&mut self, enqueue_current: bool) -> Vec<(u32, u32, Vec<u8>)> {
        let (w, h) = self.output_target.size();
        let needs_init = self
            .async_readback
            .as_ref()
            .is_none_or(|r| r.size() != (w, h));
        if needs_init {
            self.async_readback = AsyncReadbackRing::new(self.ctx.device(), w, h).ok();
        }
        let Some(ring) = self.async_readback.as_mut() else {
            return Vec::new();
        };

        let ready = ring.try_drain_ready(self.ctx.device());
        if enqueue_current {
            let _ = ring.try_enqueue(self.ctx.device(), self.ctx.queue(), self.output_target.texture());
        }
        ready.into_iter().map(|bytes| (w, h, bytes)).collect()
    }

    /// Non-blocking persistent-ring GPU-packed BT.709 NV12 readback of the scaled Output target.
    ///
    /// Lazily allocates an `R8Unorm` target of size `nv12_w × (nv12_h * 3 / 2)` (2.67× smaller
    /// PCIe payload than RGBA8) and a 4-slot persistent [`AsyncReadbackRing`]. When
    /// `enqueue_current` is `true` and a staging slot is free, converts [`Self::output_target`]
    /// directly on the GPU via `nv12_pack.wgsl` (sampling `output_target.unorm_view()` to preserve
    /// exact sRGB gamma values) and schedules an asynchronous GPU-to-CPU copy in a single command
    /// submission with zero `device.poll(Wait)` stalls.
    ///
    /// Returns completed tightly packed NV12 frames as `(nv12_w, nv12_h, nv12_bytes)` where
    /// `nv12_bytes.len() == (nv12_w * nv12_h * 3 / 2) as usize`.
    pub fn poll_async_output_nv12(&mut self, enqueue_current: bool) -> Vec<(u32, u32, Vec<u8>)> {
        let mut empty_pool = Vec::new();
        self.poll_async_output_nv12_with_pool(enqueue_current, &mut empty_pool)
    }

    /// Variant of [`Self::poll_async_output_nv12`] that pops pre-allocated destination `Vec<u8>`
    /// buffers from `pool` to avoid per-frame 3.1 MB OS heap allocations at 240/360 FPS.
    pub fn poll_async_output_nv12_with_pool(
        &mut self,
        enqueue_current: bool,
        pool: &mut Vec<Vec<u8>>,
    ) -> Vec<(u32, u32, Vec<u8>)> {
        let (out_w, out_h) = self.output_target.size();
        let nv12_w = (out_w & !1).max(2);
        let nv12_h = (out_h & !1).max(2);
        let packed_h = nv12_h + nv12_h / 2;

        let needs_init = self
            .async_nv12_readback
            .as_ref()
            .is_none_or(|st| st.src_size != (out_w, out_h) || st.nv12_size != (nv12_w, nv12_h));
        if needs_init {
            let device = self.ctx.device();
            let state = (|| -> GpuResult<Nv12ReadbackState> {
                let target = RenderTarget::new(
                    device,
                    nv12_w,
                    packed_h,
                    wgpu::TextureFormat::R8Unorm,
                    "robs-gpu-output-nv12",
                )?;
                let ring = AsyncReadbackRing::new_with_bpp(device, nv12_w, packed_h, 1)?;
                let uniforms = Nv12PackUniforms {
                    src_width: out_w,
                    src_height: out_h,
                    out_width: nv12_w,
                    out_height: nv12_h,
                };
                let uniform_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("robs-gpu-nv12-pack-uniforms"),
                    contents: bytemuck::bytes_of(&uniforms),
                    usage: wgpu::BufferUsages::UNIFORM,
                });
                let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("robs-gpu-nv12-pack-bg"),
                    layout: &self.nv12_pack.bind_group_layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: uniform_buf.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::TextureView(
                                self.output_target.unorm_view(),
                            ),
                        },
                    ],
                });
                Ok(Nv12ReadbackState {
                    target,
                    ring,
                    bind_group,
                    src_size: (out_w, out_h),
                    nv12_size: (nv12_w, nv12_h),
                })
            })();
            self.async_nv12_readback = state.ok();
        }

        let Some(state) = self.async_nv12_readback.as_mut() else {
            return Vec::new();
        };

        let device = self.ctx.device();
        let queue = self.ctx.queue();
        let pipeline = &self.nv12_pack.pipeline;

        let ready = state.ring.try_drain_ready_with_pool(device, pool);
        if enqueue_current {
            let target_view = state.target.view();
            let bind_group = &state.bind_group;
            let _ = state.ring.try_enqueue_after(
                device,
                queue,
                state.target.texture(),
                |encoder| {
                    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("robs-gpu-nv12-pack-pass"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: target_view,
                            depth_slice: None,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                                store: wgpu::StoreOp::Store,
                            },
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: None,
                        occlusion_query_set: None,
                        multiview_mask: None,
                    });
                    pass.set_pipeline(pipeline);
                    pass.set_bind_group(0, bind_group, &[]);
                    pass.draw(0..3, 0..1);
                },
            );
        }

        ready
            .into_iter()
            .map(|bytes| (nv12_w, nv12_h, bytes))
            .collect()
    }

    /// Releases the persistent async readback staging buffers (both RGBA and NV12) when recording stops.
    pub fn reset_async_readback(&mut self) {
        self.async_readback = None;
        self.async_nv12_readback = None;
    }
}

/// Converts a single sRGB channel `[0.0, 1.0]` into linear light space.
#[inline]
fn srgb_to_linear(c: f32) -> f32 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// Unpacks an OBS packed 32-bit ABGR color (`0xAA_BB_GG_RR`) into target shader space.
#[inline]
fn unpack_obs_abgr_to_target_space(packed: u32, target_is_srgb: bool) -> [f32; 4] {
    let r = (packed & 0xFF) as f32 / 255.0;
    let g = ((packed >> 8) & 0xFF) as f32 / 255.0;
    let b = ((packed >> 16) & 0xFF) as f32 / 255.0;
    let a = ((packed >> 24) & 0xFF) as f32 / 255.0;
    if target_is_srgb {
        [srgb_to_linear(r), srgb_to_linear(g), srgb_to_linear(b), a]
    } else {
        [r, g, b, a]
    }
}

#[cfg(test)]
mod tests {
    use robs_core::source::{ActiveTransition, FilterRecord};
    use robs_core::types::{SourceCaps, SourceKind};

    use super::*;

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

    #[test]
    fn headless_solid_color_composition_and_generation_skip() {
        let ctx = GpuContext::new_headless().expect("headless GPU context");
        let mut comp = SceneCompositor::new(ctx, 32, 32, 16, 16).expect("create compositor");

        let mut engine = StudioEngine::new_default();
        let scene_id = engine.collection.current_scene.unwrap();
        let src_id = engine
            .create_source("color_source", "Coral", SourceKind::Input, SourceCaps::VIDEO)
            .unwrap();
        engine.add_source_to_scene(scene_id, src_id).unwrap();

        let coral = [200, 100, 50, 255];
        comp.upload_source_rgba(src_id, 32, 32, 1, &solid_rgba(32, 32, coral))
            .unwrap();

        // Uploading again with the same generation is a no-op (even if bytes differed).
        comp.upload_source_rgba(src_id, 32, 32, 1, &solid_rgba(32, 32, [0, 0, 0, 255]))
            .unwrap();

        comp.render_frame(&engine, 0.0, false).unwrap();

        let (pw, ph, prog) = comp.readback_program_rgba().unwrap();
        assert_eq!((pw, ph), (32, 32));
        assert_pixel_near(pixel_at(&prog, pw, 16, 16), coral, 1);

        // Studio Mode is off, so Preview shares the Program frame.
        let (vw, vh, prev) = comp.readback_preview_rgba().unwrap();
        assert_eq!((vw, vh), (32, 32));
        assert_pixel_near(pixel_at(&prev, vw, 16, 16), coral, 1);

        // Bumping generation updates the texture in place.
        let teal = [40, 180, 190, 255];
        comp.upload_source_rgba(src_id, 32, 32, 2, &solid_rgba(32, 32, teal))
            .unwrap();
        comp.render_frame(&engine, 0.0, false).unwrap();
        let (_, _, prog2) = comp.readback_program_rgba().unwrap();
        assert_pixel_near(pixel_at(&prog2, pw, 16, 16), teal, 1);
    }

    #[test]
    fn headless_additive_and_multiply_blending() {
        let ctx = GpuContext::new_headless().expect("headless GPU context");
        let mut comp = SceneCompositor::new(ctx, 16, 16, 16, 16).expect("create compositor");

        let mut engine = StudioEngine::new_default();
        let scene_id = engine.collection.current_scene.unwrap();
        let s_base = engine
            .create_source("image_source", "Base", SourceKind::Input, SourceCaps::VIDEO)
            .unwrap();
        let s_top = engine
            .create_source("image_source", "Top", SourceKind::Input, SourceCaps::VIDEO)
            .unwrap();

        let _id_base = engine.add_source_to_scene(scene_id, s_base).unwrap();
        let id_top = engine.add_source_to_scene(scene_id, s_top).unwrap();

        // Additive: red (255,0,0) + green (0,255,0) = yellow (255,255,0).
        comp.upload_source_rgba(s_base, 16, 16, 1, &solid_rgba(16, 16, [255, 0, 0, 255]))
            .unwrap();
        comp.upload_source_rgba(s_top, 16, 16, 1, &solid_rgba(16, 16, [0, 255, 0, 255]))
            .unwrap();
        engine
            .get_scene_mut(scene_id)
            .unwrap()
            .get_item_mut(id_top)
            .unwrap()
            .blend_mode = BlendMode::Additive;

        comp.render_frame(&engine, 0.0, false).unwrap();
        let (w, _, add_buf) = comp.readback_program_rgba().unwrap();
        assert_pixel_near(pixel_at(&add_buf, w, 8, 8), [255, 255, 0, 255], 1);

        // Multiply: yellow (255,255,0) * cyan (0,255,255) = green (0,255,0).
        comp.upload_source_rgba(s_base, 16, 16, 2, &solid_rgba(16, 16, [255, 255, 0, 255]))
            .unwrap();
        comp.upload_source_rgba(s_top, 16, 16, 2, &solid_rgba(16, 16, [0, 255, 255, 255]))
            .unwrap();
        engine
            .get_scene_mut(scene_id)
            .unwrap()
            .get_item_mut(id_top)
            .unwrap()
            .blend_mode = BlendMode::Multiply;

        comp.render_frame(&engine, 0.0, false).unwrap();
        let (_, _, mul_buf) = comp.readback_program_rgba().unwrap();
        assert_pixel_near(pixel_at(&mul_buf, w, 8, 8), [0, 255, 0, 255], 1);
    }

    #[test]
    fn headless_output_scaling_all_scalers() {
        let ctx = GpuContext::new_headless().expect("headless GPU context");
        let mut comp = SceneCompositor::new(ctx, 32, 32, 16, 16).expect("create compositor");

        let mut engine = StudioEngine::new_default();
        let scene_id = engine.collection.current_scene.unwrap();
        let src_id = engine
            .create_source("color_source", "SolidBlue", SourceKind::Input, SourceCaps::VIDEO)
            .unwrap();
        engine.add_source_to_scene(scene_id, src_id).unwrap();

        let blue = [30, 90, 220, 255];
        comp.upload_source_rgba(src_id, 32, 32, 1, &solid_rgba(32, 32, blue))
            .unwrap();

        for scale_type in [
            ScaleType::Disable,
            ScaleType::Point,
            ScaleType::Bilinear,
            ScaleType::Bicubic,
            ScaleType::Lanczos,
            ScaleType::Area,
        ] {
            engine.profile.video.scale_type = scale_type;
            comp.render_frame(&engine, 0.0, true).unwrap();
            let (ow, oh, out) = comp.readback_output_rgba().unwrap();
            assert_eq!((ow, oh), (16, 16));
            assert_pixel_near(pixel_at(&out, ow, 8, 8), blue, 2);
        }
    }

    #[test]
    fn headless_fade_and_swipe_scene_transitions() {
        let ctx = GpuContext::new_headless().expect("headless GPU context");
        let mut comp = SceneCompositor::new(ctx, 32, 16, 32, 16).expect("create compositor");

        let mut engine = StudioEngine::new_default();
        let scene_a = engine.collection.current_scene.unwrap();
        let scene_b = engine.create_scene("Scene B").unwrap();

        let src_red = engine
            .create_source("image_source", "Red", SourceKind::Input, SourceCaps::VIDEO)
            .unwrap();
        let src_blue = engine
            .create_source("image_source", "Blue", SourceKind::Input, SourceCaps::VIDEO)
            .unwrap();
        engine.add_source_to_scene(scene_a, src_red).unwrap();
        engine.add_source_to_scene(scene_b, src_blue).unwrap();

        comp.upload_source_rgba(src_red, 32, 16, 1, &solid_rgba(32, 16, [255, 0, 0, 255]))
            .unwrap();
        comp.upload_source_rgba(src_blue, 32, 16, 1, &solid_rgba(32, 16, [0, 0, 255, 255]))
            .unwrap();

        // 1. Fade transition at progress = 0.5 in sRGB target:
        //    linear mix(1.0, 0.0, 0.5) = 0.5 -> sRGB byte 188.
        let fade_id = engine
            .collection
            .transitions
            .iter()
            .find(|t| t.type_id == "fade_transition")
            .unwrap()
            .id;
        let mut tr_fade = ActiveTransition::new_auto(fade_id, scene_a, scene_b, 1000);
        tr_fade.elapsed_ms = 500.0;
        engine.active_transition = Some(tr_fade);

        comp.render_frame(&engine, 0.0, false).unwrap();
        let (w, _, fade_buf) = comp.readback_program_rgba().unwrap();
        assert_pixel_near(pixel_at(&fade_buf, w, 16, 8), [188, 0, 188, 255], 3);

        // 2. Swipe Right (swipe_in = true) at progress = 0.5:
        //    left half is incoming Scene B (blue), right half is outgoing Scene A (red).
        let swipe_rec = engine
            .collection
            .transitions
            .iter_mut()
            .find(|t| t.type_id == "swipe_transition")
            .unwrap();
        swipe_rec.settings.set_str("direction", "right");
        swipe_rec.settings.set_bool("swipe_in", true);
        let swipe_id = swipe_rec.id;

        let mut tr_swipe = ActiveTransition::new_auto(swipe_id, scene_a, scene_b, 1000);
        tr_swipe.elapsed_ms = 500.0;
        engine.active_transition = Some(tr_swipe);

        comp.render_frame(&engine, 0.0, false).unwrap();
        let (_, _, swipe_buf) = comp.readback_program_rgba().unwrap();
        assert_pixel_near(pixel_at(&swipe_buf, w, 4, 8), [0, 0, 255, 255], 1);
        assert_pixel_near(pixel_at(&swipe_buf, w, 28, 8), [255, 0, 0, 255], 1);
    }

    #[test]
    fn headless_video_filter_and_resize_canvas() {
        let ctx = GpuContext::new_headless().expect("headless GPU context");
        let mut comp = SceneCompositor::new(ctx, 16, 16, 16, 16).expect("create compositor");

        let mut engine = StudioEngine::new_default();
        let scene_id = engine.collection.current_scene.unwrap();
        let src_id = engine
            .create_source("image_source", "RedSrc", SourceKind::Input, SourceCaps::VIDEO)
            .unwrap();
        engine.add_source_to_scene(scene_id, src_id).unwrap();

        // Attach a Color Correction filter with saturation = -1.0 (Rec.709 grayscale).
        let mut filter = FilterRecord::new("color_filter_v2", "Desaturate", false);
        filter.settings.set_f64("saturation", -1.0);
        engine.add_filter(src_id, filter).unwrap();

        comp.upload_source_rgba(src_id, 16, 16, 1, &solid_rgba(16, 16, [255, 0, 0, 255]))
            .unwrap();
        comp.render_frame(&engine, 0.0, false).unwrap();

        let (w, _, buf) = comp.readback_program_rgba().unwrap();
        let px = pixel_at(&buf, w, 8, 8);
        // Desaturated red must have equal R == G == B and non-zero luminance.
        assert!(px[0].abs_diff(px[1]) <= 2);
        assert!(px[1].abs_diff(px[2]) <= 2);
        assert!(px[0] > 30 && px[0] < 200);
        assert_eq!(px[3], 255);

        // Resize canvas and validate dimensions.
        comp.resize_canvas(64, 32, 32, 16).unwrap();
        assert_eq!(comp.program_target().size(), (64, 32));
        assert_eq!(comp.preview_target().size(), (64, 32));
        assert_eq!(comp.output_target().size(), (32, 16));
        assert!(matches!(
            comp.resize_canvas(0, 32, 32, 16),
            Err(GpuError::InvalidDimensions(0, 32))
        ));
    }

    #[test]
    fn headless_nested_scene_compositing_and_dag_reuse() {
        let ctx = GpuContext::new_headless().expect("headless GPU context");
        let mut comp = SceneCompositor::new(ctx, 32, 16, 32, 16).expect("create compositor");

        let mut engine = StudioEngine::new_default();
        let parent_scene = engine.collection.current_scene.unwrap();
        let child_scene = engine.create_scene("Overlay Scene").unwrap();

        // Populate child scene with an 8x8 cyan source at (0, 0).
        let cyan_src = engine
            .create_source("image_source", "CyanBadge", SourceKind::Input, SourceCaps::VIDEO)
            .unwrap();
        engine.add_source_to_scene(child_scene, cyan_src).unwrap();
        comp.upload_source_rgba(cyan_src, 8, 8, 1, &solid_rgba(8, 8, [0, 220, 240, 255]))
            .unwrap();

        // Create a scene-typed source matching child_scene by name and place two instances
        // at different transforms in parent_scene (verifying both transform propagation and
        // non-cyclic DAG reuse).
        let nested_src = engine
            .create_source(
                "scene",
                "Overlay Scene",
                SourceKind::Scene,
                SourceCaps::VIDEO | SourceCaps::COMPOSITE,
            )
            .unwrap();
        let item_a = engine.add_source_to_scene(parent_scene, nested_src).unwrap();
        let item_b = engine.add_source_to_scene(parent_scene, nested_src).unwrap();

        {
            let scene = engine.get_scene_mut(parent_scene).unwrap();
            let a = scene.get_item_mut(item_a).unwrap();
            a.transform.pos = Vec2::new(2.0, 2.0);
            let b = scene.get_item_mut(item_b).unwrap();
            b.transform.pos = Vec2::new(16.0, 0.0);
            b.transform.scale = Vec2::new(2.0, 2.0);
        }

        comp.render_frame(&engine, 0.0, false).unwrap();
        let (w, h, buf) = comp.readback_program_rgba().unwrap();
        assert_eq!((w, h), (32, 16));

        // Outside both nested instances -> transparent background.
        assert_pixel_near(pixel_at(&buf, w, 0, 0), [0, 0, 0, 0], 1);
        // Inside first nested instance (2..10, 2..10) -> cyan.
        assert_pixel_near(pixel_at(&buf, w, 5, 5), [0, 220, 240, 255], 1);
        // Inside second scaled nested instance (16..32, 0..16) -> cyan.
        assert_pixel_near(pixel_at(&buf, w, 24, 12), [0, 220, 240, 255], 1);
    }

    #[test]
    fn headless_nested_scene_cycle_guard_handles_self_and_mutual_cycles() {
        let ctx = GpuContext::new_headless().expect("headless GPU context");
        let mut comp = SceneCompositor::new(ctx, 16, 16, 16, 16).expect("create compositor");

        let mut engine = StudioEngine::new_default();
        let scene_a = engine.collection.current_scene.unwrap();
        let scene_a_name = engine.get_scene(scene_a).unwrap().name.clone();
        let scene_b = engine.create_scene("Scene B").unwrap();

        // Add a real green source in Scene B so we verify Scene B renders before the cycle terminates.
        let green_src = engine
            .create_source("image_source", "Green", SourceKind::Input, SourceCaps::VIDEO)
            .unwrap();
        engine.add_source_to_scene(scene_b, green_src).unwrap();
        comp.upload_source_rgba(green_src, 16, 16, 1, &solid_rgba(16, 16, [0, 200, 40, 255]))
            .unwrap();

        // Self-reference: Scene A -> Scene A.
        let self_ref_src = engine
            .create_source(
                "scene",
                &scene_a_name,
                SourceKind::Scene,
                SourceCaps::VIDEO | SourceCaps::COMPOSITE,
            )
            .unwrap();
        engine.add_source_to_scene(scene_a, self_ref_src).unwrap();

        // Mutual cycle: Scene A -> Scene B -> Scene A.
        let b_ref_src = engine
            .create_source(
                "scene",
                "Scene B",
                SourceKind::Scene,
                SourceCaps::VIDEO | SourceCaps::COMPOSITE,
            )
            .unwrap();
        engine.add_source_to_scene(scene_a, b_ref_src).unwrap();
        engine.add_source_to_scene(scene_b, self_ref_src).unwrap();

        // Must terminate cleanly without infinite recursion and render Scene B's green quad.
        comp.render_frame(&engine, 0.0, false).unwrap();
        let (w, _, buf) = comp.readback_program_rgba().unwrap();
        assert_pixel_near(pixel_at(&buf, w, 8, 8), [0, 200, 40, 255], 1);
    }

    #[test]
    fn headless_async_output_nv12_bt709_accuracy() {
        use crate::color_matrix::{rgb_to_yuv_cpu, yuv_matrices};
        use robs_core::types::{ColorRange, ColorSpace};

        let ctx = GpuContext::new_headless().expect("headless GPU context");
        let w = 32u32;
        let h = 16u32;
        let mut comp = SceneCompositor::new(ctx, w, h, w, h).expect("create compositor");

        let mut engine = StudioEngine::new_default();
        engine.profile.video.scale_type = ScaleType::Disable;
        let scene_id = engine.collection.current_scene.unwrap();
        let src_id = engine
            .create_source("image_source", "Swatch", SourceKind::Input, SourceCaps::VIDEO)
            .unwrap();
        engine.add_source_to_scene(scene_id, src_id).unwrap();

        let m = yuv_matrices(ColorSpace::Bt709, ColorRange::Partial);
        let swatches: [(&str, [u8; 4]); 6] = [
            ("red", [255, 0, 0, 255]),
            ("green", [0, 255, 0, 255]),
            ("blue", [0, 0, 255, 255]),
            ("white", [255, 255, 255, 255]),
            ("black", [0, 0, 0, 255]),
            ("midtone_gamma_check", [128, 64, 192, 255]),
        ];

        for (gen_idx, (name, rgba_px)) in swatches.iter().enumerate() {
            comp.upload_source_rgba(src_id, w, h, (gen_idx + 1) as u64, &solid_rgba(w, h, *rgba_px))
                .unwrap();
            comp.render_frame(&engine, 0.0, true).unwrap();

            // Enqueue one NV12 GPU conversion + async readback, then poll non-blocking until ready.
            let mut frames = comp.poll_async_output_nv12(true);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while frames.is_empty() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(1));
                frames = comp.poll_async_output_nv12(false);
            }
            assert_eq!(frames.len(), 1, "{name}: expected 1 async NV12 frame");

            let (fw, fh, nv12) = &frames[0];
            assert_eq!((*fw, *fh), (w, h));
            assert_eq!(nv12.len(), (w * h * 3 / 2) as usize);

            let ref_yuv = rgb_to_yuv_cpu(
                [
                    rgba_px[0] as f32 / 255.0,
                    rgba_px[1] as f32 / 255.0,
                    rgba_px[2] as f32 / 255.0,
                ],
                &m,
            );
            let exp_y = (ref_yuv[0] * 255.0).round().clamp(16.0, 235.0) as u8;
            let exp_u = (ref_yuv[1] * 255.0).round().clamp(16.0, 240.0) as u8;
            let exp_v = (ref_yuv[2] * 255.0).round().clamp(16.0, 240.0) as u8;

            let y_len = (w * h) as usize;
            let sample_y = nv12[(8 * w + 16) as usize];
            let sample_u = nv12[y_len + (4 * w + 16) as usize];
            let sample_v = nv12[y_len + (4 * w + 17) as usize];

            assert!(
                sample_y.abs_diff(exp_y) <= 2,
                "{name}: Y mismatch actual={sample_y}, expected={exp_y}"
            );
            assert!(
                sample_u.abs_diff(exp_u) <= 2,
                "{name}: U mismatch actual={sample_u}, expected={exp_u}"
            );
            assert!(
                sample_v.abs_diff(exp_v) <= 2,
                "{name}: V mismatch actual={sample_v}, expected={exp_v}"
            );
        }

        // Resetting async readback frees NV12 resources cleanly and allows re-initialization.
        comp.reset_async_readback();
        let _ = comp.poll_async_output_nv12(true);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut frames = Vec::new();
        while frames.is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(1));
            frames = comp.poll_async_output_nv12(false);
        }
        assert_eq!(frames.len(), 1);
    }
}
