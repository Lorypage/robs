//! GPU-accelerated OBS Studio video filter pipeline, parameter definitions, and frame delay ring.
//!
//! [`VideoFilterPipeline`] compiles all 10 built-in OBS v2 WGSL video filters once for a given
//! render target format:
//! - Chroma Key (`fs_chroma_key`)
//! - Color Key (`fs_color_key`)
//! - Luma Key (`fs_luma_key`)
//! - Color Correction (`fs_color_correction`)
//! - Apply LUT / Color Grade (`fs_color_grade_lut`)
//! - Crop / Pad (`fs_crop_pad`)
//! - Sharpen (`fs_sharpen`)
//! - Scroll (`fs_scroll`)
//! - Image Mask / Blend (`fs_mask_blend`)
//! - HDR Tone Mapping (`fs_hdr_tonemap`)
//!
//! [`RenderDelayRing`] implements OBS's `gpu_delay` filter (0..500 ms) using a GPU ring buffer of
//! offscreen [`RenderTarget`]s.

use std::fmt;

use bytemuck::{Pod, Zeroable};
use glam::{Mat4, Vec3, Vec4};
use robs_core::settings::Settings;
use serde::{Deserialize, Serialize};

use crate::blend::REPLACE_BLEND;
use crate::context::GpuContext;
use crate::error::GpuResult;
use crate::lut::identity_lut;
use crate::target::RenderTarget;

/// Embedded WGSL source containing all 10 built-in video filter fragment shaders.
const FILTERS_WGSL: &str = include_str!("shaders/filters.wgsl");

/// Maximum render delay supported by OBS's `gpu_delay` filter, in milliseconds.
pub const MAX_RENDER_DELAY_MS: u32 = 500;

/// Rec.709 limited-range Cb projection vector matching `CB_V4` in `shaders/filters.wgsl`.
const CB_V4: [f32; 4] = [-0.100_644, -0.338_572, 0.439_216, 0.501_961];

/// Rec.709 limited-range Cr projection vector matching `CR_V4` in `shaders/filters.wgsl`.
const CR_V4: [f32; 4] = [0.439_216, -0.398_942, -0.040_274, 0.501_961];

/// Rec.709 luminance weights used for saturation matrix construction.
const LUMA_709_R: f32 = 0.2126;
const LUMA_709_G: f32 = 0.7152;
const LUMA_709_B: f32 = 0.0722;

/// Blending / masking operation performed by [`VideoFilterParams::MaskBlend`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MaskBlendMode {
    /// Masks source alpha using the Rec.709 luminance of the tinted mask image.
    ColorMask,
    /// Masks source alpha using the alpha channel of the mask image.
    AlphaMask,
    /// Multiplies source color by the tinted blend image.
    Multiply,
    /// Adds the tinted blend image onto the source color.
    Add,
    /// Subtracts the tinted blend image from the source color.
    Subtract,
}

impl MaskBlendMode {
    /// Returns the numeric shader mode selector written into `FilterUniforms.params0.w`.
    #[must_use]
    pub const fn shader_id(&self) -> f32 {
        match self {
            Self::ColorMask => 0.0,
            Self::AlphaMask => 1.0,
            Self::Multiply => 2.0,
            Self::Add => 3.0,
            Self::Subtract => 4.0,
        }
    }
}

/// Tone-mapping operator used by [`VideoFilterParams::HdrTonemap`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HdrTonemapMode {
    /// Luminance-preserving extended Reinhard operator.
    Reinhard,
    /// ITU-R BT.2390 MaxRGB EETF in SMPTE ST 2084 (PQ) perceptual space.
    MaxRgb,
}

impl HdrTonemapMode {
    /// Returns the numeric shader mode selector written into `FilterUniforms.params0.x`.
    #[must_use]
    pub const fn shader_id(&self) -> f32 {
        match self {
            Self::Reinhard => 0.0,
            Self::MaxRgb => 1.0,
        }
    }
}

/// Typed parameters for all 10 built-in GPU video filters.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum VideoFilterParams {
    /// OBS v2 5-tap Rec.709 CbCr chroma key with spill suppression and color adjustments.
    ChromaKey {
        /// Key color in normalized sRGB `[0.0, 1.0]` (e.g. `[0.0, 1.0, 0.0]` for green screen).
        key_rgb: [f32; 3],
        /// Chroma distance threshold below which pixels become fully transparent (`0.0..=1.0`).
        similarity: f32,
        /// Feather width over which alpha transitions from 0 to 1 (`0.001..=1.0`).
        smoothness: f32,
        /// Spill suppression range over which key-colored fringes are desaturated (`0.001..=1.0`).
        spill: f32,
        /// Final output alpha multiplier (`0.0..=1.0`).
        opacity: f32,
        /// OBS contrast slider (`-2.0..=2.0`, neutral `0.0`).
        contrast: f32,
        /// OBS brightness offset (`-1.0..=1.0`, neutral `0.0`).
        brightness: f32,
        /// OBS gamma slider (`-3.0..=3.0`, neutral `0.0`).
        gamma: f32,
    },
    /// OBS v2 Euclidean nonlinear sRGB color key with color adjustments.
    ColorKey {
        /// Target key color in normalized sRGB `[0.0, 1.0]`.
        key_rgb: [f32; 3],
        /// RGB Euclidean distance threshold (`0.0..=1.0`).
        similarity: f32,
        /// Feather width over which alpha transitions from 0 to 1 (`0.001..=1.0`).
        smoothness: f32,
        /// Final output alpha multiplier (`0.0..=1.0`).
        opacity: f32,
        /// OBS contrast slider (`-2.0..=2.0`, neutral `0.0`).
        contrast: f32,
        /// OBS brightness offset (`-1.0..=1.0`, neutral `0.0`).
        brightness: f32,
        /// OBS gamma slider (`-3.0..=3.0`, neutral `0.0`).
        gamma: f32,
    },
    /// OBS v2 Rec.709 luminance key with independent lower and upper smooth transitions.
    LumaKey {
        /// Minimum luminance cutoff below which pixels are keyed out (`0.0..=1.0`).
        luma_min: f32,
        /// Smoothstep transition width above `luma_min` (`0.0..=1.0`).
        luma_min_smooth: f32,
        /// Maximum luminance cutoff above which pixels are keyed out (`0.0..=1.0`).
        luma_max: f32,
        /// Smoothstep transition width below `luma_max` (`0.0..=1.0`).
        luma_max_smooth: f32,
    },
    /// OBS v2 gamma + 4×4 affine color correction matrix filter.
    ColorCorrection {
        /// OBS gamma slider (`-3.0..=3.0`, neutral `0.0`).
        gamma: f32,
        /// OBS contrast slider (`-2.0..=2.0`, neutral `0.0`).
        contrast: f32,
        /// OBS brightness offset (`-1.0..=1.0`, neutral `0.0`).
        brightness: f32,
        /// OBS saturation slider (`-1.0..=5.0`, neutral `0.0`, `-1.0` = grayscale).
        saturation: f32,
        /// Hue rotation in degrees around the achromatic `(1, 1, 1)` axis (`-180.0..=180.0`).
        hue_shift_deg: f32,
        /// Output alpha multiplier (`0.0..=1.0`).
        opacity: f32,
        /// Per-channel color tint multiplier (`[1.0, 1.0, 1.0]` = neutral).
        color_multiply: [f32; 3],
        /// Per-channel additive color offset (`[0.0, 0.0, 0.0]` = neutral).
        color_add: [f32; 3],
    },
    /// 3D color lookup table grading filter (`lut_view` bound per pass).
    ColorGradeLut {
        /// Blend strength between original image (`0.0`) and LUT-graded output (`1.0`).
        amount: f32,
    },
    /// Crop (positive margins) or transparent pad (negative margins) in source pixel units.
    CropPad {
        /// Pixels cropped (or padded if negative) on the left edge.
        left: f32,
        /// Pixels cropped (or padded if negative) on the top edge.
        top: f32,
        /// Pixels cropped (or padded if negative) on the right edge.
        right: f32,
        /// Pixels cropped (or padded if negative) on the bottom edge.
        bottom: f32,
        /// Source texture width in pixels.
        src_width: f32,
        /// Source texture height in pixels.
        src_height: f32,
    },
    /// OBS v2 3×3 edge-guarded Laplacian unsharp mask.
    Sharpen {
        /// Sharpening intensity (`0.0..=1.0`, default `0.08`).
        sharpness: f32,
    },
    /// UV scrolling filter with optional wrap-around or edge clamping.
    Scroll {
        /// Horizontal UV scroll offset (positive scrolls content left).
        offset_u: f32,
        /// Vertical UV scroll offset (positive scrolls content up).
        offset_v: f32,
        /// When `true`, UVs wrap seamlessly with `fract()`; when `false`, UVs clamp to `[0, 1]`.
        loop_wrap: bool,
    },
    /// Image mask or blend filter combining `src` with an auxiliary texture and RGBA tint.
    MaskBlend {
        /// Masking or blending mode.
        mode: MaskBlendMode,
        /// RGBA tint color (`[r, g, b, a]` in `0.0..=1.0`).
        color: [f32; 4],
    },
    /// HDR-to-SDR tone mapping using Reinhard or ITU-R BT.2390 MaxRGB EETF.
    HdrTonemap {
        /// Selected tone-mapping operator.
        mode: HdrTonemapMode,
        /// Reference SDR white level in nits (typically `300.0`).
        sdr_white_nits: f32,
        /// Peak luminance of the HDR input signal in nits (e.g. `1000.0`).
        input_max_nits: f32,
        /// Peak luminance of the target display in nits (e.g. `300.0`).
        output_max_nits: f32,
    },
}

impl VideoFilterParams {
    /// Maps a `StudioEngine` filter record (`type_id` + [`Settings`]) into typed GPU
    /// [`VideoFilterParams`].
    ///
    /// Returns `None` for unrecognized, audio-only, or non-shader filter types (such as
    /// `"gpu_delay"`, which is handled by [`RenderDelayRing`]).
    #[must_use]
    pub fn from_filter_record(
        type_id: &str,
        settings: &Settings,
        src_w: f32,
        src_h: f32,
        elapsed_sec: f32,
    ) -> Option<Self> {
        match type_id {
            "chroma_key_filter" | "chroma_key_filter_v2" => {
                let key_rgb = resolve_key_color(settings, "green");
                let similarity = read_obs_scaled_f32(settings, "similarity", 0.400, 1000.0);
                let smoothness = read_obs_scaled_f32(settings, "smoothness", 0.080, 1000.0);
                let spill = read_obs_scaled_f32(settings, "spill", 0.100, 1000.0);
                let opacity = read_obs_opacity(settings, 1.0);
                let contrast = read_f32_or(settings, "contrast", 0.0);
                let brightness = read_f32_or(settings, "brightness", 0.0);
                let gamma = read_f32_or(settings, "gamma", 0.0);
                Some(Self::ChromaKey {
                    key_rgb,
                    similarity,
                    smoothness,
                    spill,
                    opacity,
                    contrast,
                    brightness,
                    gamma,
                })
            }
            "color_key_filter" | "color_key_filter_v2" => {
                let key_rgb = resolve_key_color(settings, "green");
                let similarity = read_obs_scaled_f32(settings, "similarity", 0.080, 1000.0);
                let smoothness = read_obs_scaled_f32(settings, "smoothness", 0.050, 1000.0);
                let opacity = read_obs_opacity(settings, 1.0);
                let contrast = read_f32_or(settings, "contrast", 0.0);
                let brightness = read_f32_or(settings, "brightness", 0.0);
                let gamma = read_f32_or(settings, "gamma", 0.0);
                Some(Self::ColorKey {
                    key_rgb,
                    similarity,
                    smoothness,
                    opacity,
                    contrast,
                    brightness,
                    gamma,
                })
            }
            "luma_key_filter" | "luma_key_filter_v2" => Some(Self::LumaKey {
                luma_min: read_f32_or(settings, "luma_min", 0.0),
                luma_min_smooth: read_f32_or(settings, "luma_min_smooth", 0.0),
                luma_max: read_f32_or(settings, "luma_max", 1.0),
                luma_max_smooth: read_f32_or(settings, "luma_max_smooth", 0.0),
            }),
            "color_filter" | "color_filter_v2" => {
                let color_multiply = if settings.contains_key("color_multiply") {
                    unpack_obs_abgr_rgb(settings.get_color("color_multiply"))
                } else {
                    [1.0, 1.0, 1.0]
                };
                let color_add = if settings.contains_key("color_add") {
                    unpack_obs_abgr_rgb(settings.get_color("color_add"))
                } else {
                    [0.0, 0.0, 0.0]
                };
                Some(Self::ColorCorrection {
                    gamma: read_f32_or(settings, "gamma", 0.0),
                    contrast: read_f32_or(settings, "contrast", 0.0),
                    brightness: read_f32_or(settings, "brightness", 0.0),
                    saturation: read_f32_or(settings, "saturation", 0.0),
                    hue_shift_deg: read_f32_or(settings, "hue_shift", 0.0),
                    opacity: read_obs_opacity(settings, 1.0),
                    color_multiply,
                    color_add,
                })
            }
            "clut_filter" | "color_grade_filter" => {
                let amount = if settings.contains_key("clut_amount") {
                    settings.get_f64("clut_amount") as f32
                } else {
                    read_f32_or(settings, "amount", 1.0)
                };
                Some(Self::ColorGradeLut {
                    amount: amount.clamp(0.0, 1.0),
                })
            }
            "crop_filter" => Some(Self::CropPad {
                left: read_f32_or(settings, "left", 0.0),
                top: read_f32_or(settings, "top", 0.0),
                right: read_f32_or(settings, "right", 0.0),
                bottom: read_f32_or(settings, "bottom", 0.0),
                src_width: src_w.max(1.0),
                src_height: src_h.max(1.0),
            }),
            "sharpness_filter" | "sharpness_filter_v2" => Some(Self::Sharpen {
                sharpness: read_f32_or(settings, "sharpness", 0.08).clamp(0.0, 1.0),
            }),
            "scroll_filter" => {
                let speed_x = read_f32_or(settings, "speed_x", 0.0);
                let speed_y = read_f32_or(settings, "speed_y", 0.0);
                let loop_wrap = if settings.contains_key("loop") {
                    settings.get_bool("loop")
                } else {
                    true
                };
                let w = src_w.max(1.0);
                let h = src_h.max(1.0);
                Some(Self::Scroll {
                    offset_u: (speed_x * elapsed_sec) / w,
                    offset_v: (speed_y * elapsed_sec) / h,
                    loop_wrap,
                })
            }
            "mask_filter" | "mask_filter_v2" => {
                let mode = match settings.get_str("type") {
                    "mask_alpha_filter.effect" | "alpha_mask" => MaskBlendMode::AlphaMask,
                    "blend_mul_filter.effect" | "multiply" => MaskBlendMode::Multiply,
                    "blend_add_filter.effect" | "add" => MaskBlendMode::Add,
                    "blend_sub_filter.effect" | "subtract" => MaskBlendMode::Subtract,
                    _ => MaskBlendMode::ColorMask,
                };
                let mut color = if settings.contains_key("color") {
                    unpack_obs_abgr_rgba(settings.get_color("color"))
                } else {
                    [1.0, 1.0, 1.0, 1.0]
                };
                color[3] = (color[3] * read_obs_opacity(settings, 1.0)).clamp(0.0, 1.0);
                Some(Self::MaskBlend { mode, color })
            }
            "hdr_tonemap_filter" => {
                let mode = if settings.contains_key("tonemap_method") {
                    match settings.get_i64("tonemap_method") {
                        1 => HdrTonemapMode::MaxRgb,
                        _ => HdrTonemapMode::Reinhard,
                    }
                } else {
                    match settings.get_str("mode") {
                        "maxrgb" | "bt2390" => HdrTonemapMode::MaxRgb,
                        _ => HdrTonemapMode::Reinhard,
                    }
                };
                let sdr_white_nits = read_f32_or(settings, "sdr_white_nits", 300.0);
                let input_max_nits = if settings.contains_key("hdr_input_maximum_nits") {
                    settings.get_f64("hdr_input_maximum_nits") as f32
                } else {
                    read_f32_or(settings, "input_max_nits", 1000.0)
                };
                let output_max_nits = if settings.contains_key("sdr_output_maximum_nits") {
                    settings.get_f64("sdr_output_maximum_nits") as f32
                } else {
                    read_f32_or(settings, "output_max_nits", 300.0)
                };
                Some(Self::HdrTonemap {
                    mode,
                    sdr_white_nits,
                    input_max_nits,
                    output_max_nits,
                })
            }
            _ => None,
        }
    }
}

/// Converts OBS's contrast slider (`-2.0..=2.0`, neutral `0.0`) into a multiplicative contrast
/// factor (`1.0` at `0.0`).
#[must_use]
pub fn obs_contrast_factor(contrast: f32) -> f32 {
    if !contrast.is_finite() {
        return 1.0;
    }
    if contrast < 0.0 {
        1.0 / (-contrast + 1.0)
    } else {
        contrast + 1.0
    }
}

/// Converts OBS's gamma slider (`-3.0..=3.0`, neutral `0.0`) into a power-law exponent
/// (`1.0` at `0.0`).
#[must_use]
pub fn obs_gamma_exponent(gamma: f32) -> f32 {
    if !gamma.is_finite() {
        return 1.0;
    }
    if gamma < 0.0 {
        -gamma + 1.0
    } else {
        (1.0 / (gamma + 1.0)).max(1e-4)
    }
}

/// Projects normalized sRGB `[0.0, 1.0]` into Rec.709 limited-range `(Cb, Cr)` coordinates
/// matching the `rgb_to_cbcr` helper in `shaders/filters.wgsl`.
#[must_use]
pub fn rgb_to_rec709_cbcr(rgb: [f32; 3]) -> [f32; 2] {
    let cb = rgb[0] * CB_V4[0] + rgb[1] * CB_V4[1] + rgb[2] * CB_V4[2] + CB_V4[3];
    let cr = rgb[0] * CR_V4[0] + rgb[1] * CR_V4[1] + rgb[2] * CR_V4[2] + CR_V4[3];
    [cb, cr]
}

/// Computes OBS Studio's 4×4 color correction matrix matching the exact product order
/// `con * bright * sat * hue_op * color_matrix`.
///
/// The returned column-major [`Mat4`] transforms straight RGB colors `[r, g, b, 1.0]` after
/// gamma adjustment:
/// - `contrast`: OBS slider (`-2.0..=2.0`, neutral `0.0`)
/// - `brightness`: additive RGB offset (`-1.0..=1.0`, neutral `0.0`)
/// - `saturation`: OBS slider (`-1.0..=5.0`, neutral `0.0`, `-1.0` = Rec.709 grayscale)
/// - `hue_shift_deg`: rotation around `(1, 1, 1) / sqrt(3)` in degrees (`0.0` = identity)
/// - `color_multiply`: per-channel multiplicative tint (`[1.0, 1.0, 1.0]` = identity)
/// - `color_add`: per-channel additive offset (`[0.0, 0.0, 0.0]` = identity)
#[must_use]
pub fn compute_color_correction_matrix(
    contrast: f32,
    brightness: f32,
    saturation: f32,
    hue_shift_deg: f32,
    color_multiply: [f32; 3],
    color_add: [f32; 3],
) -> Mat4 {
    let c = obs_contrast_factor(contrast);
    let con_offset = 0.5 * (1.0 - c);
    let con = Mat4::from_cols(
        Vec4::new(c, 0.0, 0.0, 0.0),
        Vec4::new(0.0, c, 0.0, 0.0),
        Vec4::new(0.0, 0.0, c, 0.0),
        Vec4::new(con_offset, con_offset, con_offset, 1.0),
    );

    let bright = Mat4::from_translation(Vec3::splat(brightness));

    let s = (saturation + 1.0).max(0.0);
    let inv_s = 1.0 - s;
    let sr = inv_s * LUMA_709_R;
    let sg = inv_s * LUMA_709_G;
    let sb = inv_s * LUMA_709_B;
    let sat = Mat4::from_cols(
        Vec4::new(sr + s, sr, sr, 0.0),
        Vec4::new(sg, sg + s, sg, 0.0),
        Vec4::new(sb, sb, sb + s, 0.0),
        Vec4::new(0.0, 0.0, 0.0, 1.0),
    );

    let hue_op = if hue_shift_deg.abs() <= 1e-7 {
        Mat4::IDENTITY
    } else {
        let axis = Vec3::splat(1.0 / 3.0_f32.sqrt());
        Mat4::from_axis_angle(axis, hue_shift_deg.to_radians())
    };

    let color_matrix = Mat4::from_cols(
        Vec4::new(color_multiply[0], 0.0, 0.0, 0.0),
        Vec4::new(0.0, color_multiply[1], 0.0, 0.0),
        Vec4::new(0.0, 0.0, color_multiply[2], 0.0),
        Vec4::new(color_add[0], color_add[1], color_add[2], 1.0),
    );

    con * bright * sat * hue_op * color_matrix
}

/// GPU uniform layout matching `struct FilterUniforms` in `shaders/filters.wgsl` (144 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
struct FilterUniforms {
    params0: [f32; 4],
    params1: [f32; 4],
    params2: [f32; 4],
    params3: [f32; 4],
    mat_c0: [f32; 4],
    mat_c1: [f32; 4],
    mat_c2: [f32; 4],
    mat_c3: [f32; 4],
    tex_size: [f32; 4],
}

impl FilterUniforms {
    fn from_params(
        params: &VideoFilterParams,
        src_width: u32,
        src_height: u32,
        lut_domain_min: [f32; 3],
        lut_domain_max: [f32; 3],
    ) -> Self {
        let w = src_width.max(1) as f32;
        let h = src_height.max(1) as f32;
        let mut out = Self {
            params0: [0.0; 4],
            params1: [0.0; 4],
            params2: [0.0; 4],
            params3: [0.0; 4],
            mat_c0: [1.0, 0.0, 0.0, 0.0],
            mat_c1: [0.0, 1.0, 0.0, 0.0],
            mat_c2: [0.0, 0.0, 1.0, 0.0],
            mat_c3: [0.0, 0.0, 0.0, 1.0],
            tex_size: [w, h, 1.0 / w, 1.0 / h],
        };

        match *params {
            VideoFilterParams::ChromaKey {
                key_rgb,
                similarity,
                smoothness,
                spill,
                opacity,
                contrast,
                brightness,
                gamma,
            } => {
                let [cb, cr] = rgb_to_rec709_cbcr(key_rgb);
                out.params0 = [cb, cr, similarity, smoothness];
                out.params1 = [spill, opacity, obs_contrast_factor(contrast), brightness];
                out.params2 = [obs_gamma_exponent(gamma), 0.0, 0.0, 0.0];
            }
            VideoFilterParams::ColorKey {
                key_rgb,
                similarity,
                smoothness,
                opacity,
                contrast,
                brightness,
                gamma,
            } => {
                out.params0 = [key_rgb[0], key_rgb[1], key_rgb[2], similarity];
                out.params1 = [smoothness, opacity, obs_contrast_factor(contrast), brightness];
                out.params2 = [obs_gamma_exponent(gamma), 0.0, 0.0, 0.0];
            }
            VideoFilterParams::LumaKey {
                luma_min,
                luma_min_smooth,
                luma_max,
                luma_max_smooth,
            } => {
                out.params0 = [luma_min, luma_min_smooth, luma_max, luma_max_smooth];
            }
            VideoFilterParams::ColorCorrection {
                gamma,
                contrast,
                brightness,
                saturation,
                hue_shift_deg,
                opacity,
                color_multiply,
                color_add,
            } => {
                let mat = compute_color_correction_matrix(
                    contrast,
                    brightness,
                    saturation,
                    hue_shift_deg,
                    color_multiply,
                    color_add,
                );
                let cols = mat.to_cols_array_2d();
                out.params0 = [obs_gamma_exponent(gamma), opacity.clamp(0.0, 1.0), 0.0, 0.0];
                out.mat_c0 = cols[0];
                out.mat_c1 = cols[1];
                out.mat_c2 = cols[2];
                out.mat_c3 = cols[3];
            }
            VideoFilterParams::ColorGradeLut { amount } => {
                out.params0 = [
                    lut_domain_min[0],
                    lut_domain_min[1],
                    lut_domain_min[2],
                    amount.clamp(0.0, 1.0),
                ];
                out.params1 = [lut_domain_max[0], lut_domain_max[1], lut_domain_max[2], 0.0];
            }
            VideoFilterParams::CropPad {
                left,
                top,
                right,
                bottom,
                src_width: sw,
                src_height: sh,
            } => {
                let eff_w = if sw > 0.0 { sw } else { w };
                let eff_h = if sh > 0.0 { sh } else { h };
                let out_w = (eff_w - left - right).max(1.0);
                let out_h = (eff_h - top - bottom).max(1.0);
                let offset_u = left / eff_w;
                let offset_v = top / eff_h;
                let scale_u = out_w / eff_w;
                let scale_v = out_h / eff_h;
                out.params0 = [offset_u, offset_v, scale_u, scale_v];
            }
            VideoFilterParams::Sharpen { sharpness } => {
                out.params0 = [sharpness.max(0.0), 0.0, 0.0, 0.0];
            }
            VideoFilterParams::Scroll {
                offset_u,
                offset_v,
                loop_wrap,
            } => {
                out.params0 = [offset_u, offset_v, if loop_wrap { 1.0 } else { 0.0 }, 0.0];
            }
            VideoFilterParams::MaskBlend { ref mode, color } => {
                out.params0 = [color[0], color[1], color[2], mode.shader_id()];
                out.params1 = [color[3], 0.0, 0.0, 0.0];
            }
            VideoFilterParams::HdrTonemap {
                ref mode,
                sdr_white_nits,
                input_max_nits,
                output_max_nits,
            } => {
                out.params0 = [
                    mode.shader_id(),
                    sdr_white_nits.max(1.0),
                    input_max_nits.max(1.0),
                    output_max_nits.max(1.0),
                ];
            }
        }

        out
    }
}

/// GPU texture ring buffer implementing OBS's `gpu_delay` (Render Delay) filter (0..500 ms).
///
/// Internally allocates `delay_frames + 1` offscreen [`RenderTarget`]s so copying the incoming
/// frame into the ring never overwrites the delayed frame being read back on the same tick.
pub struct RenderDelayRing {
    frames: Vec<RenderTarget>,
    write_index: usize,
    filled_count: usize,
    delay_frames: usize,
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
}

impl fmt::Debug for RenderDelayRing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RenderDelayRing")
            .field("delay_frames", &self.delay_frames)
            .field("capacity", &self.frames.len())
            .field("filled_count", &self.filled_count)
            .field("write_index", &self.write_index)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("format", &self.format)
            .finish()
    }
}

impl RenderDelayRing {
    /// Allocates a new [`RenderDelayRing`] capable of delaying video frames by `delay_frames`.
    ///
    /// A `delay_frames` of `0` allocates a single pass-through slot that returns the frame just
    /// pushed.
    ///
    /// # Errors
    ///
    /// Returns [`crate::error::GpuError::InvalidDimensions`] if `width == 0` or `height == 0`.
    pub fn new(
        device: &wgpu::Device,
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
        delay_frames: usize,
    ) -> GpuResult<Self> {
        let capacity = delay_frames.saturating_add(1);
        let mut frames = Vec::with_capacity(capacity);
        for slot in 0..capacity {
            let label = format!("robs-gpu-delay-ring-{slot}");
            frames.push(RenderTarget::new(device, width, height, format, &label)?);
        }
        Ok(Self {
            frames,
            write_index: 0,
            filled_count: 0,
            delay_frames,
            width,
            height,
            format,
        })
    }

    /// Allocates a [`RenderDelayRing`] sized for `delay_ms` milliseconds (clamped to `0..=500` ms)
    /// at the given video frame rate `fps`.
    ///
    /// # Errors
    ///
    /// Returns [`crate::error::GpuError::InvalidDimensions`] if `width == 0` or `height == 0`.
    pub fn from_delay_ms(
        device: &wgpu::Device,
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
        delay_ms: u32,
        fps: f32,
    ) -> GpuResult<Self> {
        let clamped_ms = delay_ms.min(MAX_RENDER_DELAY_MS);
        let safe_fps = if fps.is_finite() && fps > 0.0 {
            fps
        } else {
            60.0
        };
        let delay_frames = ((clamped_ms as f32 / 1000.0) * safe_fps).round() as usize;
        Self::new(device, width, height, format, delay_frames)
    }

    /// Returns the configured frame delay count.
    #[must_use]
    pub fn delay_frames(&self) -> usize {
        self.delay_frames
    }

    /// Returns the total number of [`RenderTarget`] slots allocated in the ring (`delay_frames + 1`).
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.frames.len()
    }

    /// Returns the number of frames pushed since creation or the last [`Self::reset`].
    #[must_use]
    pub fn filled_count(&self) -> usize {
        self.filled_count
    }

    /// Returns the `(width, height)` dimensions of each buffered frame.
    #[must_use]
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Returns the [`wgpu::TextureFormat`] of the buffered frames.
    #[must_use]
    pub fn format(&self) -> wgpu::TextureFormat {
        self.format
    }

    /// Clears ring occupancy without reallocating GPU textures.
    pub fn reset(&mut self) {
        self.write_index = 0;
        self.filled_count = 0;
    }

    /// Copies `src` into the current ring slot and returns a reference to the delayed
    /// [`RenderTarget`].
    ///
    /// While the ring is warming up (`filled_count <= delay_frames`), the earliest buffered frame
    /// (slot `0`) is returned until `delay_frames` frames have accumulated.
    pub fn push_and_get_delayed<'a>(
        &'a mut self,
        encoder: &mut wgpu::CommandEncoder,
        src: &RenderTarget,
    ) -> &'a RenderTarget {
        let copy_w = src.width().min(self.width);
        let copy_h = src.height().min(self.height);
        let dst_slot = self.write_index;

        encoder.copy_texture_to_texture(
            wgpu::TexelCopyTextureInfo {
                texture: src.texture(),
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyTextureInfo {
                texture: self.frames[dst_slot].texture(),
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::Extent3d {
                width: copy_w,
                height: copy_h,
                depth_or_array_layers: 1,
            },
        );

        let capacity = self.frames.len();
        self.filled_count = (self.filled_count + 1).min(capacity);

        let read_index = if self.delay_frames == 0 {
            dst_slot
        } else if self.filled_count <= self.delay_frames {
            0
        } else {
            (dst_slot + 1) % capacity
        };

        self.write_index = (dst_slot + 1) % capacity;
        &self.frames[read_index]
    }
}

/// Precompiled GPU render pipelines for all 10 built-in OBS Studio video filters.
///
/// Owns a shared bind group layout, linear clamp sampler, 1×1 opaque white fallback auxiliary
/// texture, and 2×2×2 identity 3D LUT texture so callers can execute any filter in a single call
/// via [`VideoFilterPipeline::apply`].
pub struct VideoFilterPipeline {
    target_format: wgpu::TextureFormat,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    _fallback_aux_texture: wgpu::Texture,
    fallback_aux_view: wgpu::TextureView,
    _fallback_lut_texture: wgpu::Texture,
    fallback_lut_view: wgpu::TextureView,
    chroma_key: wgpu::RenderPipeline,
    color_key: wgpu::RenderPipeline,
    luma_key: wgpu::RenderPipeline,
    color_correction: wgpu::RenderPipeline,
    color_grade_lut: wgpu::RenderPipeline,
    crop_pad: wgpu::RenderPipeline,
    sharpen: wgpu::RenderPipeline,
    scroll: wgpu::RenderPipeline,
    mask_blend: wgpu::RenderPipeline,
    hdr_tonemap: wgpu::RenderPipeline,
}

impl fmt::Debug for VideoFilterPipeline {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VideoFilterPipeline")
            .field("target_format", &self.target_format)
            .finish_non_exhaustive()
    }
}

impl VideoFilterPipeline {
    /// Compiles all 10 built-in video filter pipelines for `target_format` and creates default
    /// fallback auxiliary and 3D LUT textures.
    #[must_use]
    pub fn new(ctx: &GpuContext, target_format: wgpu::TextureFormat) -> Self {
        let device = ctx.device();

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("robs-gpu-filters-wgsl"),
            source: wgpu::ShaderSource::Wgsl(FILTERS_WGSL.into()),
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("robs-gpu-filter-bgl"),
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
                        view_dimension: wgpu::TextureViewDimension::D3,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("robs-gpu-filter-pipeline-layout"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });

        let make_pipeline = |entry_point: &str| {
            let label = format!("robs-gpu-filter-{entry_point}");
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(&label),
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
                    entry_point: Some(entry_point),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: target_format,
                        blend: Some(REPLACE_BLEND),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            })
        };

        let sampler = ctx.create_linear_sampler(wgpu::AddressMode::ClampToEdge);

        // 1x1 opaque white fallback auxiliary texture.
        let fallback_aux_texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("robs-gpu-filter-fallback-aux"),
            size: wgpu::Extent3d {
                width: 1,
                height: 1,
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
                texture: &fallback_aux_texture,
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
        let fallback_aux_view =
            fallback_aux_texture.create_view(&wgpu::TextureViewDescriptor::default());

        // 2x2x2 identity fallback 3D LUT texture.
        let fallback_lut = identity_lut(2);
        let (fallback_lut_texture, fallback_lut_view) = fallback_lut
            .upload_to_gpu(ctx, "robs-gpu-filter-fallback-lut")
            .expect("2x2x2 identity LUT is always valid");

        Self {
            target_format,
            bind_group_layout,
            sampler,
            _fallback_aux_texture: fallback_aux_texture,
            fallback_aux_view,
            _fallback_lut_texture: fallback_lut_texture,
            fallback_lut_view,
            chroma_key: make_pipeline("fs_chroma_key"),
            color_key: make_pipeline("fs_color_key"),
            luma_key: make_pipeline("fs_luma_key"),
            color_correction: make_pipeline("fs_color_correction"),
            color_grade_lut: make_pipeline("fs_color_grade_lut"),
            crop_pad: make_pipeline("fs_crop_pad"),
            sharpen: make_pipeline("fs_sharpen"),
            scroll: make_pipeline("fs_scroll"),
            mask_blend: make_pipeline("fs_mask_blend"),
            hdr_tonemap: make_pipeline("fs_hdr_tonemap"),
        }
    }

    /// Returns the render target [`wgpu::TextureFormat`] this pipeline set was compiled for.
    #[must_use]
    pub fn target_format(&self) -> wgpu::TextureFormat {
        self.target_format
    }

    /// Encodes a single fullscreen video filter pass from `src` into `dst`.
    ///
    /// Optional `aux_view` (for [`VideoFilterParams::MaskBlend`]) and `lut_view` (for
    /// [`VideoFilterParams::ColorGradeLut`]) fall back to the built-in 1×1 opaque white texture
    /// and 2×2×2 identity 3D LUT respectively when `None`.
    pub fn apply(
        &self,
        ctx: &GpuContext,
        encoder: &mut wgpu::CommandEncoder,
        src: &RenderTarget,
        dst: &RenderTarget,
        params: &VideoFilterParams,
        aux_view: Option<&wgpu::TextureView>,
        lut_view: Option<&wgpu::TextureView>,
    ) {
        self.apply_with_lut_domain(
            ctx,
            encoder,
            src,
            dst,
            params,
            aux_view,
            lut_view,
            [0.0, 0.0, 0.0],
            [1.0, 1.0, 1.0],
        );
    }

    /// Same as [`Self::apply`], additionally supplying explicit `domain_min` and `domain_max`
    /// bounds for custom-domain `.cube` 3D LUTs.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_with_lut_domain(
        &self,
        ctx: &GpuContext,
        encoder: &mut wgpu::CommandEncoder,
        src: &RenderTarget,
        dst: &RenderTarget,
        params: &VideoFilterParams,
        aux_view: Option<&wgpu::TextureView>,
        lut_view: Option<&wgpu::TextureView>,
        lut_domain_min: [f32; 3],
        lut_domain_max: [f32; 3],
    ) {
        let uniforms = FilterUniforms::from_params(
            params,
            src.width(),
            src.height(),
            lut_domain_min,
            lut_domain_max,
        );

        let uniform_buf = ctx.device().create_buffer(&wgpu::BufferDescriptor {
            label: Some("robs-gpu-filter-uniforms"),
            size: std::mem::size_of::<FilterUniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM,
            mapped_at_creation: true,
        });
        uniform_buf
            .slice(..)
            .get_mapped_range_mut()
            .expect("mapped_at_creation buffer view is always valid")
            .copy_from_slice(bytemuck::bytes_of(&uniforms));
        uniform_buf.unmap();

        let bind_group = ctx.device().create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("robs-gpu-filter-bg"),
            layout: &self.bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: uniform_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(src.view()),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(
                        aux_view.unwrap_or(&self.fallback_aux_view),
                    ),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(
                        lut_view.unwrap_or(&self.fallback_lut_view),
                    ),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
            ],
        });

        let pipeline = match params {
            VideoFilterParams::ChromaKey { .. } => &self.chroma_key,
            VideoFilterParams::ColorKey { .. } => &self.color_key,
            VideoFilterParams::LumaKey { .. } => &self.luma_key,
            VideoFilterParams::ColorCorrection { .. } => &self.color_correction,
            VideoFilterParams::ColorGradeLut { .. } => &self.color_grade_lut,
            VideoFilterParams::CropPad { .. } => &self.crop_pad,
            VideoFilterParams::Sharpen { .. } => &self.sharpen,
            VideoFilterParams::Scroll { .. } => &self.scroll,
            VideoFilterParams::MaskBlend { .. } => &self.mask_blend,
            VideoFilterParams::HdrTonemap { .. } => &self.hdr_tonemap,
        };

        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("robs-gpu-filter-pass"),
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

/// Unpacks an OBS packed 32-bit `0xAABBGGRR` color into normalized `[r, g, b]` in `[0.0, 1.0]`.
fn unpack_obs_abgr_rgb(packed: u32) -> [f32; 3] {
    let r = (packed & 0xFF) as f32 / 255.0;
    let g = ((packed >> 8) & 0xFF) as f32 / 255.0;
    let b = ((packed >> 16) & 0xFF) as f32 / 255.0;
    [r, g, b]
}

/// Unpacks an OBS packed 32-bit `0xAABBGGRR` color into normalized `[r, g, b, a]` in `[0.0, 1.0]`.
fn unpack_obs_abgr_rgba(packed: u32) -> [f32; 4] {
    let [r, g, b] = unpack_obs_abgr_rgb(packed);
    let a = ((packed >> 24) & 0xFF) as f32 / 255.0;
    [r, g, b, a]
}

/// Resolves OBS's `key_color_type` + `key_color` settings into normalized sRGB `[r, g, b]`.
fn resolve_key_color(settings: &Settings, default_preset: &str) -> [f32; 3] {
    let preset = if settings.contains_key("key_color_type") {
        settings.get_str("key_color_type")
    } else {
        default_preset
    };
    match preset {
        "green" => [0.0, 1.0, 0.0],
        "blue" => [0.0, 0.0, 1.0],
        "red" => [1.0, 0.0, 0.0],
        "magenta" => [1.0, 0.0, 1.0],
        "custom" => unpack_obs_abgr_rgb(settings.get_color("key_color")),
        _ => [0.0, 1.0, 0.0],
    }
}

/// Reads a float setting from [`Settings`], returning `default` if the key is absent.
fn read_f32_or(settings: &Settings, key: &str, default: f32) -> f32 {
    if settings.contains_key(key) {
        settings.get_f64(key) as f32
    } else {
        default
    }
}

/// Reads an OBS integer-scaled threshold (`1..=1000` or already normalized `0.0..=1.0`).
fn read_obs_scaled_f32(settings: &Settings, key: &str, default: f32, obs_scale: f32) -> f32 {
    if !settings.contains_key(key) {
        return default;
    }
    let raw = settings.get_f64(key) as f32;
    if raw > 1.0 {
        (raw / obs_scale).clamp(0.0, 1.0)
    } else {
        raw.clamp(0.0, 1.0)
    }
}

/// Reads an OBS opacity setting (`0.0..=1.0` in v2, or `0..=100` in v1).
fn read_obs_opacity(settings: &Settings, default: f32) -> f32 {
    if !settings.contains_key("opacity") {
        return default;
    }
    let raw = settings.get_f64("opacity") as f32;
    if raw > 1.0 {
        (raw / 100.0).clamp(0.0, 1.0)
    } else {
        raw.clamp(0.0, 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::target::readback_texture_rgba8;

    #[test]
    fn color_correction_matrix_identity_saturation_and_hue() {
        // 1. Neutral parameters produce exact identity matrix.
        let id = compute_color_correction_matrix(0.0, 0.0, 0.0, 0.0, [1.0, 1.0, 1.0], [0.0, 0.0, 0.0]);
        for col in 0..4 {
            let diff = (id.col(col) - Mat4::IDENTITY.col(col)).length();
            assert!(diff < 1e-6, "identity col {col} drifted by {diff}");
        }

        // 2. Full desaturation (saturation = -1.0) collapses arbitrary RGB to Rec.709 luma.
        let desat =
            compute_color_correction_matrix(0.0, 0.0, -1.0, 0.0, [1.0, 1.0, 1.0], [0.0, 0.0, 0.0]);
        let rgb = Vec4::new(0.8, 0.3, 0.1, 1.0);
        let gray = desat * rgb;
        let expected_luma = 0.8 * LUMA_709_R + 0.3 * LUMA_709_G + 0.1 * LUMA_709_B;
        assert!((gray.x - expected_luma).abs() < 1e-5);
        assert!((gray.y - expected_luma).abs() < 1e-5);
        assert!((gray.z - expected_luma).abs() < 1e-5);
        assert!((gray.w - 1.0).abs() < 1e-5);

        // 3. Hue rotation by +120 degrees maps pure red -> pure green, and +360 returns to identity.
        let hue_120 =
            compute_color_correction_matrix(0.0, 0.0, 0.0, 120.0, [1.0, 1.0, 1.0], [0.0, 0.0, 0.0]);
        let red_rot = hue_120 * Vec4::new(1.0, 0.0, 0.0, 1.0);
        assert!(red_rot.x.abs() < 1e-5, "expected R≈0, got {}", red_rot.x);
        assert!((red_rot.y - 1.0).abs() < 1e-5, "expected G≈1, got {}", red_rot.y);
        assert!(red_rot.z.abs() < 1e-5, "expected B≈0, got {}", red_rot.z);

        // Neutral gray stays invariant under any hue shift.
        let gray_rot = hue_120 * Vec4::new(0.4, 0.4, 0.4, 1.0);
        assert!((gray_rot.x - 0.4).abs() < 1e-5);
        assert!((gray_rot.y - 0.4).abs() < 1e-5);
        assert!((gray_rot.z - 0.4).abs() < 1e-5);

        let hue_360 =
            compute_color_correction_matrix(0.0, 0.0, 0.0, 360.0, [1.0, 1.0, 1.0], [0.0, 0.0, 0.0]);
        for col in 0..4 {
            let diff = (hue_360.col(col) - Mat4::IDENTITY.col(col)).length();
            assert!(diff < 1e-5, "360-deg hue col {col} drifted by {diff}");
        }
    }

    #[test]
    fn from_filter_record_maps_obs_settings() {
        let mut chroma_settings = Settings::new();
        chroma_settings.set_str("key_color_type", "blue");
        chroma_settings.set_i64("similarity", 350);
        chroma_settings.set_i64("smoothness", 90);
        chroma_settings.set_i64("spill", 120);
        chroma_settings.set_f64("opacity", 0.75);
        let parsed = VideoFilterParams::from_filter_record(
            "chroma_key_filter_v2",
            &chroma_settings,
            1920.0,
            1080.0,
            0.0,
        )
        .expect("chroma key should map");
        assert!(matches!(
            parsed,
            VideoFilterParams::ChromaKey {
                key_rgb: [0.0, 0.0, 1.0],
                similarity,
                smoothness,
                spill,
                opacity,
                ..
            } if (similarity - 0.35).abs() < 1e-5
                && (smoothness - 0.09).abs() < 1e-5
                && (spill - 0.12).abs() < 1e-5
                && (opacity - 0.75).abs() < 1e-5
        ));

        let mut scroll_settings = Settings::new();
        scroll_settings.set_f64("speed_x", 100.0);
        scroll_settings.set_f64("speed_y", -50.0);
        scroll_settings.set_bool("loop", true);
        let scroll = VideoFilterParams::from_filter_record(
            "scroll_filter",
            &scroll_settings,
            200.0,
            100.0,
            0.5,
        )
        .expect("scroll should map");
        assert_eq!(
            scroll,
            VideoFilterParams::Scroll {
                offset_u: 0.25,
                offset_v: -0.25,
                loop_wrap: true,
            }
        );

        assert!(
            VideoFilterParams::from_filter_record(
                "gain_filter",
                &Settings::new(),
                1920.0,
                1080.0,
                0.0
            )
            .is_none()
        );
    }

    #[test]
    fn headless_gpu_chroma_key_removes_green_and_preserves_red() {
        let ctx = GpuContext::new_headless().expect("headless GPU context");
        let format = wgpu::TextureFormat::Rgba8Unorm;
        let pipeline = VideoFilterPipeline::new(&ctx, format);

        // 16x16 test image: left half pure green (0,255,0,255), right half pure red (255,0,0,255).
        let (w, h) = (16u32, 16u32);
        let src = RenderTarget::new(ctx.device(), w, h, format, "chroma-src").unwrap();
        let dst = RenderTarget::new(ctx.device(), w, h, format, "chroma-dst").unwrap();

        let mut pixels = Vec::with_capacity((w * h * 4) as usize);
        for _y in 0..h {
            for x in 0..w {
                if x < w / 2 {
                    pixels.extend_from_slice(&[0, 255, 0, 255]);
                } else {
                    pixels.extend_from_slice(&[255, 0, 0, 255]);
                }
            }
        }
        src.upload_rgba8(ctx.queue(), &pixels).unwrap();

        let params = VideoFilterParams::ChromaKey {
            key_rgb: [0.0, 1.0, 0.0],
            similarity: 0.35,
            smoothness: 0.08,
            spill: 0.10,
            opacity: 1.0,
            contrast: 0.0,
            brightness: 0.0,
            gamma: 0.0,
        };

        let mut encoder = ctx
            .device()
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        pipeline.apply(&ctx, &mut encoder, &src, &dst, &params, None, None);
        ctx.queue().submit(std::iter::once(encoder.finish()));

        let out = readback_texture_rgba8(&ctx, &dst).expect("readback chroma key");

        // Interior of green half (x = 2, y = 8) should be completely transparent.
        let green_idx = ((8 * w + 2) * 4) as usize;
        assert_eq!(
            out[green_idx + 3],
            0,
            "green pixel should be keyed out, got {:?}",
            &out[green_idx..green_idx + 4]
        );

        // Interior of red half (x = 13, y = 8) should remain opaque red.
        let red_idx = ((8 * w + 13) * 4) as usize;
        assert!(
            out[red_idx] >= 245 && out[red_idx + 1] <= 10 && out[red_idx + 2] <= 10 && out[red_idx + 3] >= 250,
            "red pixel should be preserved, got {:?}",
            &out[red_idx..red_idx + 4]
        );
    }

    #[test]
    fn headless_gpu_color_correction_desaturates_to_luma() {
        let ctx = GpuContext::new_headless().expect("headless GPU context");
        let format = wgpu::TextureFormat::Rgba8Unorm;
        let pipeline = VideoFilterPipeline::new(&ctx, format);

        let (w, h) = (8u32, 8u32);
        let src = RenderTarget::new(ctx.device(), w, h, format, "cc-src").unwrap();
        let dst = RenderTarget::new(ctx.device(), w, h, format, "cc-dst").unwrap();

        // Solid vibrant color (200, 80, 40, 255).
        let mut pixels = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            pixels.extend_from_slice(&[200, 80, 40, 255]);
        }
        src.upload_rgba8(ctx.queue(), &pixels).unwrap();

        let params = VideoFilterParams::ColorCorrection {
            gamma: 0.0,
            contrast: 0.0,
            brightness: 0.0,
            saturation: -1.0,
            hue_shift_deg: 0.0,
            opacity: 1.0,
            color_multiply: [1.0, 1.0, 1.0],
            color_add: [0.0, 0.0, 0.0],
        };

        let mut encoder = ctx
            .device()
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        pipeline.apply(&ctx, &mut encoder, &src, &dst, &params, None, None);
        ctx.queue().submit(std::iter::once(encoder.finish()));

        let out = readback_texture_rgba8(&ctx, &dst).expect("readback color correction");
        let expected =
            (200.0 * LUMA_709_R + 80.0 * LUMA_709_G + 40.0 * LUMA_709_B).round() as i32;

        let px = &out[0..4];
        assert!(
            (i32::from(px[0]) - expected).abs() <= 2
                && (i32::from(px[1]) - expected).abs() <= 2
                && (i32::from(px[2]) - expected).abs() <= 2
                && px[3] == 255,
            "expected grayscale around {expected}, got {px:?}"
        );
    }

    #[test]
    fn headless_gpu_render_delay_ring_delays_by_exact_frame_count() {
        let ctx = GpuContext::new_headless().expect("headless GPU context");
        let format = wgpu::TextureFormat::Rgba8Unorm;
        let (w, h) = (4u32, 4u32);

        let src = RenderTarget::new(ctx.device(), w, h, format, "delay-src").unwrap();
        let mut ring = RenderDelayRing::new(ctx.device(), w, h, format, 2).unwrap();
        assert_eq!(ring.delay_frames(), 2);
        assert_eq!(ring.capacity(), 3);

        // Push frames labeled with R = 10, 20, 30, 40.
        // Expected delayed outputs with delay_frames = 2:
        //   push 10 -> warmup returns 10
        //   push 20 -> warmup returns 10
        //   push 30 -> full ring returns 10
        //   push 40 -> full ring returns 20
        let inputs = [10u8, 20, 30, 40];
        let expected_outputs = [10u8, 10, 10, 20];

        for (&in_r, &exp_r) in inputs.iter().zip(expected_outputs.iter()) {
            let frame_bytes: Vec<u8> = (0..(w * h)).flat_map(|_| [in_r, 0, 0, 255]).collect();
            src.upload_rgba8(ctx.queue(), &frame_bytes).unwrap();

            let mut encoder = ctx
                .device()
                .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
            let delayed_tex = ring.push_and_get_delayed(&mut encoder, &src);
            ctx.queue().submit(std::iter::once(encoder.finish()));

            let read = readback_texture_rgba8(&ctx, delayed_tex).expect("readback delayed frame");
            assert_eq!(
                read[0], exp_r,
                "after pushing {in_r}, expected delayed frame {exp_r}, got {}",
                read[0]
            );
        }
    }
}
