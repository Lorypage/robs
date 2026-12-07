//! ITU-R / OBS Studio RGB <-> YUV conversion matrices and CPU reference helpers.
//!
//! Computes exact forward (`RGB -> Y, U, V`) and inverse (`YUV -> RGB`) affine
//! transforms for BT.601, BT.709 / sRGB, and BT.2100 (BT.2020 NCL) across both
//! partial (broadcast `16..235` / `16..240`) and full (`0..1`) quantization
//! ranges.

use glam::{Mat4, Vec4};
use robs_core::types::{ColorRange, ColorSpace};

/// Complete forward and inverse RGB <-> YUV transform parameters for a given
/// [`ColorSpace`] and [`ColorRange`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct YuvMatrices {
    /// Column-major 4x4 affine matrix transforming `(Y, U, V, 1.0)` to `(R, G, B, 1.0)`.
    pub yuv_to_rgb: Mat4,
    /// Affine row vector `(r_coeff, g_coeff, b_coeff, offset)` computing `Y = dot(rgb_to_y, vec4(rgb, 1.0))`.
    pub rgb_to_y: Vec4,
    /// Affine row vector `(r_coeff, g_coeff, b_coeff, offset)` computing `U = dot(rgb_to_u, vec4(rgb, 1.0))`.
    pub rgb_to_u: Vec4,
    /// Affine row vector `(r_coeff, g_coeff, b_coeff, offset)` computing `V = dot(rgb_to_v, vec4(rgb, 1.0))`.
    pub rgb_to_v: Vec4,
    /// Minimum normalized YUV component values `[y_min, u_min, v_min]` for clamping prior to YUV -> RGB.
    pub range_min: [f32; 3],
    /// Maximum normalized YUV component values `[y_max, u_max, v_max]` for clamping prior to YUV -> RGB.
    pub range_max: [f32; 3],
}

impl YuvMatrices {
    /// Returns the three RGB row vectors of [`Self::yuv_to_rgb`] suitable for
    /// packing into `ColorConvertUniforms` (`vec0`, `vec1`, `vec2`).
    #[must_use]
    pub fn yuv_to_rgb_rows(&self) -> [Vec4; 3] {
        [
            self.yuv_to_rgb.row(0),
            self.yuv_to_rgb.row(1),
            self.yuv_to_rgb.row(2),
        ]
    }
}

/// Returns `(kr, kb)` luma primary weights for the given [`ColorSpace`].
#[inline]
const fn luma_weights(space: ColorSpace) -> (f64, f64) {
    match space {
        ColorSpace::Bt601 => (0.299, 0.114),
        ColorSpace::Bt709
        | ColorSpace::Srgb
        | ColorSpace::Bt709Extended
        | ColorSpace::ScRgb => (0.2126, 0.0722),
        ColorSpace::Bt2100Pq | ColorSpace::Bt2100Hlg => (0.2627, 0.0593),
    }
}

/// Computes exact RGB <-> YUV conversion matrices matching ITU-R / OBS Studio
/// `video-matrices.c` coefficients for the requested [`ColorSpace`] and [`ColorRange`].
///
/// Luma weights:
/// - [`ColorSpace::Bt601`]: `Kr = 0.299`, `Kb = 0.114`
/// - [`ColorSpace::Bt709`] / [`ColorSpace::Srgb`] (and extended/scRGB): `Kr = 0.2126`, `Kb = 0.0722`
/// - [`ColorSpace::Bt2100Pq`] / [`ColorSpace::Bt2100Hlg`]: `Kr = 0.2627`, `Kb = 0.0593`
///
/// Quantization ranges:
/// - [`ColorRange::Partial`]: luma `[16/255, 235/255]`, chroma `[16/255, 240/255]` (centered at `128/255`)
/// - [`ColorRange::Full`]: luma `[0, 1]`, chroma `[0, 1]` (centered at `0.5`)
#[must_use]
pub fn yuv_matrices(space: ColorSpace, range: ColorRange) -> YuvMatrices {
    let (kr, kb) = luma_weights(space);
    let kg = 1.0 - kr - kb;

    let (y_scale, y_offset, c_scale, c_offset, range_min, range_max) = match range {
        ColorRange::Partial => (
            219.0_f64 / 255.0_f64,
            16.0_f64 / 255.0_f64,
            224.0_f64 / 255.0_f64,
            128.0_f64 / 255.0_f64,
            [16.0 / 255.0, 16.0 / 255.0, 16.0 / 255.0],
            [235.0 / 255.0, 240.0 / 255.0, 240.0 / 255.0],
        ),
        ColorRange::Full => (
            1.0_f64,
            0.0_f64,
            1.0_f64,
            0.5_f64,
            [0.0, 0.0, 0.0],
            [1.0, 1.0, 1.0],
        ),
    };

    // Forward RGB -> YUV coefficients (computed in f64 for maximum precision).
    let y_r = y_scale * kr;
    let y_g = y_scale * kg;
    let y_b = y_scale * kb;

    let cb_norm = 0.5 * c_scale / (1.0 - kb);
    let u_r = -kr * cb_norm;
    let u_g = -kg * cb_norm;
    let u_b = 0.5 * c_scale;

    let cr_norm = 0.5 * c_scale / (1.0 - kr);
    let v_r = 0.5 * c_scale;
    let v_g = -kg * cr_norm;
    let v_b = -kb * cr_norm;

    // Inverse YUV -> RGB coefficients.
    let inv_y = 1.0 / y_scale;
    let inv_c = 1.0 / c_scale;

    let r_v = 2.0 * (1.0 - kr) * inv_c;
    let g_u = -2.0 * kb * (1.0 - kb) / kg * inv_c;
    let g_v = -2.0 * kr * (1.0 - kr) / kg * inv_c;
    let b_u = 2.0 * (1.0 - kb) * inv_c;

    let r_off = -inv_y * y_offset - r_v * c_offset;
    let g_off = -inv_y * y_offset - (g_u + g_v) * c_offset;
    let b_off = -inv_y * y_offset - b_u * c_offset;

    // Construct column-major Mat4 so `yuv_to_rgb * Vec4(y, u, v, 1.0)` yields `(r, g, b, 1.0)`.
    let yuv_to_rgb = Mat4::from_cols(
        Vec4::new(inv_y as f32, inv_y as f32, inv_y as f32, 0.0),
        Vec4::new(0.0, g_u as f32, b_u as f32, 0.0),
        Vec4::new(r_v as f32, g_v as f32, 0.0, 0.0),
        Vec4::new(r_off as f32, g_off as f32, b_off as f32, 1.0),
    );

    YuvMatrices {
        yuv_to_rgb,
        rgb_to_y: Vec4::new(y_r as f32, y_g as f32, y_b as f32, y_offset as f32),
        rgb_to_u: Vec4::new(u_r as f32, u_g as f32, u_b as f32, c_offset as f32),
        rgb_to_v: Vec4::new(v_r as f32, v_g as f32, v_b as f32, c_offset as f32),
        range_min,
        range_max,
    }
}

/// Converts a normalized RGB color `[r, g, b]` in `[0, 1]` to YUV `[y, u, v]`
/// on the CPU using `m`.
#[must_use]
pub fn rgb_to_yuv_cpu(rgb: [f32; 3], m: &YuvMatrices) -> [f32; 3] {
    let v = Vec4::new(rgb[0], rgb[1], rgb[2], 1.0);
    [m.rgb_to_y.dot(v), m.rgb_to_u.dot(v), m.rgb_to_v.dot(v)]
}

/// Converts a normalized YUV triplet `[y, u, v]` to RGB `[r, g, b]` in `[0, 1]`
/// on the CPU using `m`, clamping YUV inputs by `m.range_min`/`m.range_max` and
/// RGB outputs to `[0, 1]` to match the GPU shaders.
#[must_use]
pub fn yuv_to_rgb_cpu(yuv: [f32; 3], m: &YuvMatrices) -> [f32; 3] {
    let clamped = Vec4::new(
        yuv[0].clamp(m.range_min[0], m.range_max[0]),
        yuv[1].clamp(m.range_min[1], m.range_max[1]),
        yuv[2].clamp(m.range_min[2], m.range_max[2]),
        1.0,
    );
    let rgb = m.yuv_to_rgb * clamped;
    [
        rgb.x.clamp(0.0, 1.0),
        rgb.y.clamp(0.0, 1.0),
        rgb.z.clamp(0.0, 1.0),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    const EPS: f32 = 1e-5;

    fn assert_rgb_close(actual: [f32; 3], expected: [f32; 3], context: &str) {
        for i in 0..3 {
            let diff = (actual[i] - expected[i]).abs();
            assert!(
                diff <= EPS,
                "{context}: channel {i} mismatch: actual={}, expected={}, diff={diff}",
                actual[i],
                expected[i]
            );
        }
    }

    #[test]
    fn rgb_yuv_roundtrip_all_spaces_and_ranges() {
        let spaces = [
            ColorSpace::Bt601,
            ColorSpace::Bt709,
            ColorSpace::Srgb,
            ColorSpace::Bt709Extended,
            ColorSpace::ScRgb,
            ColorSpace::Bt2100Pq,
            ColorSpace::Bt2100Hlg,
        ];
        let ranges = [ColorRange::Partial, ColorRange::Full];

        let swatches: [(&str, [f32; 3]); 8] = [
            ("black", [0.0, 0.0, 0.0]),
            ("white", [1.0, 1.0, 1.0]),
            ("red", [1.0, 0.0, 0.0]),
            ("green", [0.0, 1.0, 0.0]),
            ("blue", [0.0, 0.0, 1.0]),
            ("mid_gray", [0.5, 0.5, 0.5]),
            ("cyan", [0.0, 1.0, 1.0]),
            ("yellow", [1.0, 1.0, 0.0]),
        ];

        for space in spaces {
            for range in ranges {
                let m = yuv_matrices(space, range);
                for (name, rgb) in swatches {
                    let yuv = rgb_to_yuv_cpu(rgb, &m);
                    // Forward output must stay within [range_min, range_max] (within FP epsilon).
                    for c in 0..3 {
                        assert!(
                            yuv[c] >= m.range_min[c] - EPS && yuv[c] <= m.range_max[c] + EPS,
                            "{space:?}/{range:?}/{name}: yuv[{c}]={} out of [{}, {}]",
                            yuv[c],
                            m.range_min[c],
                            m.range_max[c]
                        );
                    }
                    let back = yuv_to_rgb_cpu(yuv, &m);
                    assert_rgb_close(back, rgb, &format!("{space:?}/{range:?}/{name}"));
                }
            }
        }
    }

    #[test]
    fn partial_range_reference_endpoints() {
        let m = yuv_matrices(ColorSpace::Bt709, ColorRange::Partial);

        let black = rgb_to_yuv_cpu([0.0, 0.0, 0.0], &m);
        assert!((black[0] - 16.0 / 255.0).abs() < EPS);
        assert!((black[1] - 128.0 / 255.0).abs() < EPS);
        assert!((black[2] - 128.0 / 255.0).abs() < EPS);

        let white = rgb_to_yuv_cpu([1.0, 1.0, 1.0], &m);
        assert!((white[0] - 235.0 / 255.0).abs() < EPS);
        assert!((white[1] - 128.0 / 255.0).abs() < EPS);
        assert!((white[2] - 128.0 / 255.0).abs() < EPS);

        // Pure blue hits max Cb (240/255); pure red hits max Cr (240/255).
        let blue = rgb_to_yuv_cpu([0.0, 0.0, 1.0], &m);
        assert!((blue[1] - 240.0 / 255.0).abs() < EPS);

        let red = rgb_to_yuv_cpu([1.0, 0.0, 0.0], &m);
        assert!((red[2] - 240.0 / 255.0).abs() < EPS);

        // Pure yellow hits min Cb (16/255); pure cyan hits min Cr (16/255).
        let yellow = rgb_to_yuv_cpu([1.0, 1.0, 0.0], &m);
        assert!((yellow[1] - 16.0 / 255.0).abs() < EPS);

        let cyan = rgb_to_yuv_cpu([0.0, 1.0, 1.0], &m);
        assert!((cyan[2] - 16.0 / 255.0).abs() < EPS);
    }

    #[test]
    fn full_range_reference_endpoints() {
        let m = yuv_matrices(ColorSpace::Bt601, ColorRange::Full);

        let black = rgb_to_yuv_cpu([0.0, 0.0, 0.0], &m);
        assert!((black[0] - 0.0).abs() < EPS);
        assert!((black[1] - 0.5).abs() < EPS);
        assert!((black[2] - 0.5).abs() < EPS);

        let white = rgb_to_yuv_cpu([1.0, 1.0, 1.0], &m);
        assert!((white[0] - 1.0).abs() < EPS);
        assert!((white[1] - 0.5).abs() < EPS);
        assert!((white[2] - 0.5).abs() < EPS);

        let blue = rgb_to_yuv_cpu([0.0, 0.0, 1.0], &m);
        assert!((blue[1] - 1.0).abs() < EPS);

        let red = rgb_to_yuv_cpu([1.0, 0.0, 0.0], &m);
        assert!((red[2] - 1.0).abs() < EPS);
    }

    #[test]
    fn obs_bt709_partial_matrix_coefficients_match_standard() {
        let m = yuv_matrices(ColorSpace::Bt709, ColorRange::Partial);
        let rows = m.yuv_to_rgb_rows();

        // Standard BT.709 partial YUV -> RGB matrix rows:
        // R = 1.164384*Y + 0.000000*U + 1.792741*V - 0.972945
        // G = 1.164384*Y - 0.213249*U - 0.532909*V + 0.301483
        // B = 1.164384*Y + 2.112402*U + 0.000000*V - 1.133402
        assert!((rows[0].x - 1.164_383_5).abs() < 1e-4);
        assert!(rows[0].y.abs() < 1e-6);
        assert!((rows[0].z - 1.792_741_1).abs() < 1e-4);
        assert!((rows[0].w - (-0.972_945_1)).abs() < 1e-4);

        assert!((rows[1].x - 1.164_383_5).abs() < 1e-4);
        assert!((rows[1].y - (-0.213_248_6)).abs() < 1e-4);
        assert!((rows[1].z - (-0.532_909_3)).abs() < 1e-4);
        assert!((rows[1].w - 0.301_482_7).abs() < 1e-4);

        assert!((rows[2].x - 1.164_383_5).abs() < 1e-4);
        assert!((rows[2].y - 2.112_401_7).abs() < 1e-4);
        assert!(rows[2].z.abs() < 1e-6);
        assert!((rows[2].w - (-1.133_402_2)).abs() < 1e-4);
    }

    #[test]
    fn yuv_to_rgb_clamps_out_of_range_inputs() {
        let m = yuv_matrices(ColorSpace::Bt709, ColorRange::Partial);
        // Sub-black Y = 0.0 must clamp to 16/255 -> exact black (0, 0, 0).
        let sub_black = yuv_to_rgb_cpu([0.0, 128.0 / 255.0, 128.0 / 255.0], &m);
        assert_rgb_close(sub_black, [0.0, 0.0, 0.0], "sub-black");

        // Super-white Y = 1.0 must clamp to 235/255 -> exact white (1, 1, 1).
        let super_white = yuv_to_rgb_cpu([1.0, 128.0 / 255.0, 128.0 / 255.0], &m);
        assert_rgb_close(super_white, [1.0, 1.0, 1.0], "super-white");
    }

    #[test]
    fn srgb_matches_bt709_and_bt2100_variants_match() {
        assert_eq!(
            yuv_matrices(ColorSpace::Srgb, ColorRange::Partial),
            yuv_matrices(ColorSpace::Bt709, ColorRange::Partial)
        );
        assert_eq!(
            yuv_matrices(ColorSpace::Bt2100Pq, ColorRange::Full),
            yuv_matrices(ColorSpace::Bt2100Hlg, ColorRange::Full)
        );
        assert_ne!(
            yuv_matrices(ColorSpace::Bt601, ColorRange::Partial),
            yuv_matrices(ColorSpace::Bt709, ColorRange::Partial)
        );
        assert_ne!(
            yuv_matrices(ColorSpace::Bt709, ColorRange::Partial),
            yuv_matrices(ColorSpace::Bt2100Pq, ColorRange::Partial)
        );
    }
}
