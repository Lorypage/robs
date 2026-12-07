//! 3D color lookup table (LUT) representation, Adobe `.cube` parser, OBS 512×512
//! Hald/slice PNG unpacker, and CPU trilinear sampler.
//!
//! All [`Lut3D`] payloads store tightly packed 8-bit RGBA texels in
//! `r + g * size + b * size * size` order so they can be uploaded directly into
//! a `wgpu::TextureDimension::D3` (`Rgba8Unorm`) texture without transposing.

use std::path::Path;

use crate::context::GpuContext;
use crate::error::{GpuError, GpuResult};

/// Maximum supported edge length (`N` for an `N×N×N` cube) when parsing `.cube` files.
const MAX_LUT_3D_SIZE: u32 = 256;

/// Expected pixel dimension of OBS Studio's 8×8 tile atlas PNG LUTs (`512×512`).
const OBS_HALD_PNG_DIM: u32 = 512;

/// Number of tiles along each axis of OBS Studio's 512×512 PNG LUT atlas (`8×8 = 64` blue slices).
const OBS_HALD_TILES_PER_AXIS: u32 = 8;

/// Cube edge length unpacked from OBS Studio's 512×512 PNG LUT atlas (`64×64×64`).
const OBS_HALD_CUBE_SIZE: u32 = 64;

/// A cubic 3D color lookup table (`size × size × size`) stored as packed RGBA8 texels.
///
/// Texels are indexed in R-fastest order: `index = r + g * size + b * size * size`,
/// matching both the Adobe `.cube` specification and `wgpu`'s 3D texture memory layout
/// (`X = R`, `Y = G`, `Z = B`).
#[derive(Clone, Debug, PartialEq)]
pub struct Lut3D {
    /// Edge length `N` of the `N×N×N` 3D lookup cube.
    pub size: u32,
    /// Lower input RGB domain bound mapped to LUT coordinate `0.0`.
    pub domain_min: [f32; 3],
    /// Upper input RGB domain bound mapped to LUT coordinate `1.0`.
    pub domain_max: [f32; 3],
    /// Packed RGBA8 texel data of length `size * size * size * 4`.
    pub data_rgba8: Vec<u8>,
}

impl Lut3D {
    /// Evaluates the 3D LUT on the CPU using trilinear interpolation.
    ///
    /// Input `rgb` is normalized from `[self.domain_min, self.domain_max]` into `[0.0, 1.0]`,
    /// clamped to the valid cube bounds, and trilinearly interpolated across the 8 surrounding
    /// texels. Returns `rgb` unchanged if the LUT is empty or malformed.
    #[must_use]
    pub fn sample_cpu(&self, rgb: [f32; 3]) -> [f32; 3] {
        let size = self.size as usize;
        if size == 0 {
            return rgb;
        }
        let expected_len = size.saturating_mul(size).saturating_mul(size).saturating_mul(4);
        if self.data_rgba8.len() < expected_len {
            return rgb;
        }
        if size == 1 {
            return [
                f32::from(self.data_rgba8[0]) / 255.0,
                f32::from(self.data_rgba8[1]) / 255.0,
                f32::from(self.data_rgba8[2]) / 255.0,
            ];
        }

        let max_idx = (size - 1) as f32;
        let mut coords = [0.0_f32; 3];
        for ch in 0..3 {
            let span = (self.domain_max[ch] - self.domain_min[ch]).max(1e-6);
            let norm = ((rgb[ch] - self.domain_min[ch]) / span).clamp(0.0, 1.0);
            coords[ch] = norm * max_idx;
        }

        let r0 = (coords[0].floor() as usize).min(size - 1);
        let g0 = (coords[1].floor() as usize).min(size - 1);
        let b0 = (coords[2].floor() as usize).min(size - 1);
        let r1 = (r0 + 1).min(size - 1);
        let g1 = (g0 + 1).min(size - 1);
        let b1 = (b0 + 1).min(size - 1);

        let tr = coords[0] - r0 as f32;
        let tg = coords[1] - g0 as f32;
        let tb = coords[2] - b0 as f32;

        let fetch = |r: usize, g: usize, b: usize| -> [f32; 3] {
            let base = (r + g * size + b * size * size) * 4;
            [
                f32::from(self.data_rgba8[base]) / 255.0,
                f32::from(self.data_rgba8[base + 1]) / 255.0,
                f32::from(self.data_rgba8[base + 2]) / 255.0,
            ]
        };

        let c000 = fetch(r0, g0, b0);
        let c100 = fetch(r1, g0, b0);
        let c010 = fetch(r0, g1, b0);
        let c110 = fetch(r1, g1, b0);
        let c001 = fetch(r0, g0, b1);
        let c101 = fetch(r1, g0, b1);
        let c011 = fetch(r0, g1, b1);
        let c111 = fetch(r1, g1, b1);

        let c00 = lerp3(c000, c100, tr);
        let c10 = lerp3(c010, c110, tr);
        let c01 = lerp3(c001, c101, tr);
        let c11 = lerp3(c011, c111, tr);

        let c0 = lerp3(c00, c10, tg);
        let c1 = lerp3(c01, c11, tg);

        lerp3(c0, c1, tb)
    }

    /// Uploads this 3D LUT to a `wgpu::TextureDimension::D3` (`Rgba8Unorm`) texture and returns
    /// both the owning [`wgpu::Texture`] and its default [`wgpu::TextureView`].
    ///
    /// # Errors
    ///
    /// Returns [`GpuError::LutParse`] if `self.size == 0` or `self.data_rgba8.len()` does not
    /// equal `self.size^3 * 4`.
    pub fn upload_to_gpu(
        &self,
        ctx: &GpuContext,
        label: &str,
    ) -> GpuResult<(wgpu::Texture, wgpu::TextureView)> {
        if self.size == 0 {
            return Err(GpuError::LutParse(
                "cannot upload empty 3D LUT (size == 0)".to_owned(),
            ));
        }
        let expected_len = (self.size as usize)
            .checked_mul(self.size as usize)
            .and_then(|n| n.checked_mul(self.size as usize))
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| GpuError::LutParse("3D LUT byte size overflow".to_owned()))?;

        if self.data_rgba8.len() != expected_len {
            return Err(GpuError::LutParse(format!(
                "3D LUT buffer size mismatch: expected {expected_len} bytes for {}^3 LUT, got {}",
                self.size,
                self.data_rgba8.len()
            )));
        }

        let extent = wgpu::Extent3d {
            width: self.size,
            height: self.size,
            depth_or_array_layers: self.size,
        };

        let texture = ctx.device().create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: extent,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D3,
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
            &self.data_rgba8,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(self.size * 4),
                rows_per_image: Some(self.size),
            },
            extent,
        );

        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        Ok((texture, view))
    }
}

/// Linearly interpolates two 3-channel RGB triplets by `t`.
#[inline]
fn lerp3(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

/// Converts a normalized `[0.0, 1.0]` floating-point channel value into an 8-bit unsigned byte.
#[inline]
fn f32_to_u8(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// Constructs an identity `size × size × size` 3D LUT over the `[0.0, 1.0]` RGB domain.
///
/// Each grid node `(r, g, b)` maps to `(r / (size - 1), g / (size - 1), b / (size - 1))`.
/// When `size == 0`, an empty [`Lut3D`] is returned; when `size == 1`, a single black texel is
/// generated.
#[must_use]
pub fn identity_lut(size: u32) -> Lut3D {
    let total_texels = (size as usize)
        .saturating_mul(size as usize)
        .saturating_mul(size as usize);
    let mut data_rgba8 = Vec::with_capacity(total_texels.saturating_mul(4));

    if size == 1 {
        data_rgba8.extend_from_slice(&[0, 0, 0, 255]);
    } else if size > 1 {
        let denom = (size - 1) as f32;
        for b in 0..size {
            let bv = f32_to_u8(b as f32 / denom);
            for g in 0..size {
                let gv = f32_to_u8(g as f32 / denom);
                for r in 0..size {
                    let rv = f32_to_u8(r as f32 / denom);
                    data_rgba8.extend_from_slice(&[rv, gv, bv, 255]);
                }
            }
        }
    }

    Lut3D {
        size,
        domain_min: [0.0, 0.0, 0.0],
        domain_max: [1.0, 1.0, 1.0],
        data_rgba8,
    }
}

/// Parses an Adobe `.cube` 3D LUT text payload into a [`Lut3D`].
///
/// Supported directives:
/// - `TITLE "..."` (metadata, ignored)
/// - `LUT_3D_SIZE <N>` (`2 <= N <= 256`)
/// - `DOMAIN_MIN <r> <g> <b>`
/// - `DOMAIN_MAX <r> <g> <b>`
/// - `#` full-line or trailing comments
/// - `N^3` RGB floating-point triplets in R-fastest order (`r + g * N + b * N^2`)
///
/// # Errors
///
/// Returns [`GpuError::LutParse`] if `LUT_3D_SIZE` is missing or out of range, if a 1D LUT
/// (`LUT_1D_SIZE`) is encountered, if domain bounds are invalid, if any line cannot be parsed,
/// or if the number of RGB triplets does not equal `size^3`.
pub fn parse_cube_str(contents: &str) -> GpuResult<Lut3D> {
    let mut size: Option<u32> = None;
    let mut domain_min = [0.0_f32, 0.0, 0.0];
    let mut domain_max = [1.0_f32, 1.0, 1.0];
    let mut data_rgba8: Vec<u8> = Vec::new();

    for (line_idx, raw_line) in contents.lines().enumerate() {
        let line_no = line_idx + 1;
        // Strip `#` comments and surrounding whitespace (handles BOM on line 1 too).
        let stripped = raw_line
            .trim_start_matches('\u{feff}')
            .split('#')
            .next()
            .unwrap_or("")
            .trim();

        if stripped.is_empty() {
            continue;
        }

        let mut tokens = stripped.split_whitespace();
        let Some(first) = tokens.next() else {
            continue;
        };

        match first {
            "TITLE" => {
                // Metadata string; ignore remainder of line.
                continue;
            }
            "LUT_1D_SIZE" => {
                return Err(GpuError::LutParse(format!(
                    "line {line_no}: 1D LUTs (LUT_1D_SIZE) are not supported; expected LUT_3D_SIZE"
                )));
            }
            "LUT_3D_SIZE" => {
                let size_tok = tokens.next().ok_or_else(|| {
                    GpuError::LutParse(format!("line {line_no}: missing value for LUT_3D_SIZE"))
                })?;
                if tokens.next().is_some() {
                    return Err(GpuError::LutParse(format!(
                        "line {line_no}: unexpected trailing tokens after LUT_3D_SIZE"
                    )));
                }
                let parsed: u32 = size_tok.parse().map_err(|_| {
                    GpuError::LutParse(format!(
                        "line {line_no}: invalid LUT_3D_SIZE integer '{size_tok}'"
                    ))
                })?;
                if !(2..=MAX_LUT_3D_SIZE).contains(&parsed) {
                    return Err(GpuError::LutParse(format!(
                        "line {line_no}: LUT_3D_SIZE {parsed} out of supported range 2..={MAX_LUT_3D_SIZE}"
                    )));
                }
                if size.replace(parsed).is_some() {
                    return Err(GpuError::LutParse(format!(
                        "line {line_no}: duplicate LUT_3D_SIZE directive"
                    )));
                }
                let reserve = (parsed as usize) * (parsed as usize) * (parsed as usize) * 4;
                data_rgba8.reserve(reserve);
            }
            "DOMAIN_MIN" => {
                domain_min = parse_vec3_tokens(tokens, line_no, "DOMAIN_MIN")?;
            }
            "DOMAIN_MAX" => {
                domain_max = parse_vec3_tokens(tokens, line_no, "DOMAIN_MAX")?;
            }
            _ => {
                // Parse an RGB triplet data line.
                let r = parse_finite_f32(first, line_no, "R")?;
                let g_tok = tokens.next().ok_or_else(|| {
                    GpuError::LutParse(format!("line {line_no}: expected 3 floats, found 1"))
                })?;
                let b_tok = tokens.next().ok_or_else(|| {
                    GpuError::LutParse(format!("line {line_no}: expected 3 floats, found 2"))
                })?;
                if tokens.next().is_some() {
                    return Err(GpuError::LutParse(format!(
                        "line {line_no}: unexpected extra tokens in RGB triplet"
                    )));
                }
                let g = parse_finite_f32(g_tok, line_no, "G")?;
                let b = parse_finite_f32(b_tok, line_no, "B")?;

                data_rgba8.extend_from_slice(&[f32_to_u8(r), f32_to_u8(g), f32_to_u8(b), 255]);
            }
        }
    }

    let size = size.ok_or_else(|| {
        GpuError::LutParse("missing required LUT_3D_SIZE directive in .cube file".to_owned())
    })?;

    for ch in 0..3 {
        if domain_max[ch] <= domain_min[ch] {
            return Err(GpuError::LutParse(format!(
                "invalid LUT domain on channel {ch}: DOMAIN_MAX ({}) <= DOMAIN_MIN ({})",
                domain_max[ch], domain_min[ch]
            )));
        }
    }

    let expected_triplets = (size as usize) * (size as usize) * (size as usize);
    let actual_triplets = data_rgba8.len() / 4;
    if actual_triplets != expected_triplets {
        return Err(GpuError::LutParse(format!(
            "LUT entry count mismatch for size {size}: expected {expected_triplets} triplets, found {actual_triplets}"
        )));
    }

    Ok(Lut3D {
        size,
        domain_min,
        domain_max,
        data_rgba8,
    })
}

/// Parses 3 finite floating-point tokens for a `DOMAIN_MIN` or `DOMAIN_MAX` directive.
fn parse_vec3_tokens<'a>(
    mut tokens: impl Iterator<Item = &'a str>,
    line_no: usize,
    directive: &str,
) -> GpuResult<[f32; 3]> {
    let x = tokens.next().ok_or_else(|| {
        GpuError::LutParse(format!("line {line_no}: missing R value for {directive}"))
    })?;
    let y = tokens.next().ok_or_else(|| {
        GpuError::LutParse(format!("line {line_no}: missing G value for {directive}"))
    })?;
    let z = tokens.next().ok_or_else(|| {
        GpuError::LutParse(format!("line {line_no}: missing B value for {directive}"))
    })?;
    if tokens.next().is_some() {
        return Err(GpuError::LutParse(format!(
            "line {line_no}: unexpected trailing tokens for {directive}"
        )));
    }
    Ok([
        parse_finite_f32(x, line_no, directive)?,
        parse_finite_f32(y, line_no, directive)?,
        parse_finite_f32(z, line_no, directive)?,
    ])
}

/// Parses a single finite `f32` token for `.cube` files.
fn parse_finite_f32(token: &str, line_no: usize, label: &str) -> GpuResult<f32> {
    let val: f32 = token.parse().map_err(|_| {
        GpuError::LutParse(format!(
            "line {line_no}: invalid float '{token}' for {label}"
        ))
    })?;
    if !val.is_finite() {
        return Err(GpuError::LutParse(format!(
            "line {line_no}: non-finite float '{token}' for {label}"
        )));
    }
    Ok(val)
}

/// Loads and parses an Adobe `.cube` 3D LUT file from disk.
///
/// # Errors
///
/// Returns [`GpuError::Io`] if reading the file fails, or [`GpuError::LutParse`] if the file
/// contents are not a valid 3D `.cube` LUT.
pub fn load_cube_file(path: &Path) -> GpuResult<Lut3D> {
    let contents = std::fs::read_to_string(path)?;
    parse_cube_str(&contents)
}

/// Unpacks an OBS Studio 512×512 PNG LUT image (8×8 atlas of 64×64 slices) into a 64×64×64
/// [`Lut3D`].
///
/// In OBS's 512×512 PNG LUT format, the 64 blue slices `b ∈ [0, 63]` are arranged in an 8×8 grid
/// of 64×64 tiles (`tile_x = b % 8`, `tile_y = b / 8`), with red increasing along X (`0..63`)
/// and green increasing along Y (`0..63`) within each tile.
///
/// # Errors
///
/// Returns [`GpuError::LutParse`] if `width != 512`, `height != 512`, or `rgba.len() != 512 * 512 * 4`.
pub fn unpack_hald_png_512(rgba: &[u8], width: u32, height: u32) -> GpuResult<Lut3D> {
    if width != OBS_HALD_PNG_DIM || height != OBS_HALD_PNG_DIM {
        return Err(GpuError::LutParse(format!(
            "OBS 512x512 Hald PNG LUT requires dimensions 512x512, got {width}x{height}"
        )));
    }

    let expected_bytes = (OBS_HALD_PNG_DIM as usize) * (OBS_HALD_PNG_DIM as usize) * 4;
    if rgba.len() != expected_bytes {
        return Err(GpuError::LutParse(format!(
            "OBS 512x512 Hald PNG LUT buffer size mismatch: expected {expected_bytes} bytes, got {}",
            rgba.len()
        )));
    }

    let cube = OBS_HALD_CUBE_SIZE as usize;
    let mut data_rgba8 = Vec::with_capacity(cube * cube * cube * 4);

    for b in 0..OBS_HALD_CUBE_SIZE {
        let tile_x = (b % OBS_HALD_TILES_PER_AXIS) * OBS_HALD_CUBE_SIZE;
        let tile_y = (b / OBS_HALD_TILES_PER_AXIS) * OBS_HALD_CUBE_SIZE;
        for g in 0..OBS_HALD_CUBE_SIZE {
            let py = (tile_y + g) as usize;
            let row_base = py * (OBS_HALD_PNG_DIM as usize);
            for r in 0..OBS_HALD_CUBE_SIZE {
                let px = (tile_x + r) as usize;
                let src = (row_base + px) * 4;
                data_rgba8.extend_from_slice(&[rgba[src], rgba[src + 1], rgba[src + 2], 255]);
            }
        }
    }

    Ok(Lut3D {
        size: OBS_HALD_CUBE_SIZE,
        domain_min: [0.0, 0.0, 0.0],
        domain_max: [1.0, 1.0, 1.0],
        data_rgba8,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_lut_layout_and_trilinear_lookup() {
        let lut = identity_lut(17);
        assert_eq!(lut.size, 17);
        assert_eq!(lut.domain_min, [0.0, 0.0, 0.0]);
        assert_eq!(lut.domain_max, [1.0, 1.0, 1.0]);
        assert_eq!(lut.data_rgba8.len(), 17 * 17 * 17 * 4);

        // Verify corners directly in packed buffer.
        assert_eq!(&lut.data_rgba8[0..4], &[0, 0, 0, 255]);
        let r_max = 16 * 4;
        assert_eq!(&lut.data_rgba8[r_max..r_max + 4], &[255, 0, 0, 255]);
        let g_max = (16 * 17) * 4;
        assert_eq!(&lut.data_rgba8[g_max..g_max + 4], &[0, 255, 0, 255]);
        let b_max = (16 * 17 * 17) * 4;
        assert_eq!(&lut.data_rgba8[b_max..b_max + 4], &[0, 0, 255, 255]);
        let white = (17 * 17 * 17 - 1) * 4;
        assert_eq!(&lut.data_rgba8[white..white + 4], &[255, 255, 255, 255]);

        // Verify CPU trilinear sampling reproduces arbitrary RGB inputs accurately.
        let samples = [
            [0.0, 0.0, 0.0],
            [1.0, 1.0, 1.0],
            [0.25, 0.5, 0.75],
            [0.13, 0.87, 0.42],
            [0.99, 0.01, 0.50],
        ];
        for rgb in samples {
            let out = lut.sample_cpu(rgb);
            for ch in 0..3 {
                assert!(
                    (out[ch] - rgb[ch]).abs() < 0.01,
                    "identity LUT mismatch at {rgb:?} ch {ch}: got {}",
                    out[ch]
                );
            }
        }
    }

    #[test]
    fn parse_cube_str_with_headers_comments_and_domain() {
        // 2x2x2 cube that swaps Red and Blue channels, with custom domain [0.1, 0.9].
        let cube_text = "\
# Sample Adobe .cube 3D LUT
TITLE \"Swap Red and Blue\"
DOMAIN_MIN 0.1 0.1 0.1
DOMAIN_MAX 0.9 0.9 0.9
LUT_3D_SIZE 2

# b=0, g=0, r=0..1
0.0 0.0 0.0
0.0 0.0 1.0   # inline comment
# b=0, g=1, r=0..1
0.0 1.0 0.0
0.0 1.0 1.0
# b=1, g=0, r=0..1
1.0 0.0 0.0
1.0 0.0 1.0
# b=1, g=1, r=0..1
1.0 1.0 0.0
1.0 1.0 1.0
";
        let lut = parse_cube_str(cube_text).expect("valid .cube should parse");
        assert_eq!(lut.size, 2);
        assert_eq!(lut.domain_min, [0.1, 0.1, 0.1]);
        assert_eq!(lut.domain_max, [0.9, 0.9, 0.9]);
        assert_eq!(lut.data_rgba8.len(), 2 * 2 * 2 * 4);

        // Input at domain_max on R, domain_min on G & B -> maps to (1, 0, 0) in LUT -> outputs (0, 0, 1).
        let out_r = lut.sample_cpu([0.9, 0.1, 0.1]);
        assert!((out_r[0] - 0.0).abs() < 1e-4);
        assert!((out_r[1] - 0.0).abs() < 1e-4);
        assert!((out_r[2] - 1.0).abs() < 1e-4);

        // Midpoint of domain [0.1, 0.9] is 0.5 -> maps to (0.5, 0.5, 0.5).
        let out_mid = lut.sample_cpu([0.5, 0.5, 0.5]);
        assert!((out_mid[0] - 0.5).abs() < 0.01);
        assert!((out_mid[1] - 0.5).abs() < 0.01);
        assert!((out_mid[2] - 0.5).abs() < 0.01);

        // Input (0.7, 0.3, 0.1) -> normalized (0.75, 0.25, 0.0) -> swapped (0.0, 0.25, 0.75).
        let out_mix = lut.sample_cpu([0.7, 0.3, 0.1]);
        assert!((out_mix[0] - 0.0).abs() < 0.01);
        assert!((out_mix[1] - 0.25).abs() < 0.01);
        assert!((out_mix[2] - 0.75).abs() < 0.01);
    }

    #[test]
    fn parse_cube_str_rejects_malformed_inputs() {
        // Missing LUT_3D_SIZE.
        assert!(matches!(
            parse_cube_str("0.0 0.0 0.0\n"),
            Err(GpuError::LutParse(_))
        ));

        // 1D LUT rejected.
        assert!(matches!(
            parse_cube_str("LUT_1D_SIZE 16\n"),
            Err(GpuError::LutParse(_))
        ));

        // Size too small.
        assert!(matches!(
            parse_cube_str("LUT_3D_SIZE 1\n0 0 0\n"),
            Err(GpuError::LutParse(_))
        ));

        // Wrong triplet count (only 7 entries for 2x2x2).
        let short = "LUT_3D_SIZE 2\n0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n";
        assert!(matches!(parse_cube_str(short), Err(GpuError::LutParse(_))));

        // Inverted domain bounds.
        let bad_domain = "\
LUT_3D_SIZE 2
DOMAIN_MIN 1.0 0.0 0.0
DOMAIN_MAX 0.5 1.0 1.0
0 0 0
1 0 0
0 1 0
1 1 0
0 0 1
1 0 1
0 1 1
1 1 1
";
        assert!(matches!(
            parse_cube_str(bad_domain),
            Err(GpuError::LutParse(_))
        ));
    }

    #[test]
    fn load_cube_file_roundtrip_via_temp_file() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("robs_gpu_test_lut_{}.cube", std::process::id()));
        let content = "\
TITLE \"Invert\"
LUT_3D_SIZE 2
1 1 1
0 1 1
1 0 1
0 0 1
1 1 0
0 1 0
1 0 0
0 0 0
";
        std::fs::write(&path, content).expect("write temp .cube");
        let lut = load_cube_file(&path).expect("load temp .cube");
        let _ = std::fs::remove_file(&path);

        assert_eq!(lut.size, 2);
        let inverted = lut.sample_cpu([0.2, 0.4, 0.8]);
        assert!((inverted[0] - 0.8).abs() < 0.01);
        assert!((inverted[1] - 0.6).abs() < 0.01);
        assert!((inverted[2] - 0.2).abs() < 0.01);
    }

    #[test]
    fn unpack_hald_png_512_identity_and_validation() {
        // Synthesize an exact OBS 512x512 identity LUT PNG buffer (8x8 tiles of 64x64).
        let mut rgba = vec![0u8; 512 * 512 * 4];
        for b in 0u32..64 {
            let tile_x = (b % 8) * 64;
            let tile_y = (b / 8) * 64;
            let bv = ((b as f32 / 63.0) * 255.0).round() as u8;
            for g in 0u32..64 {
                let gv = ((g as f32 / 63.0) * 255.0).round() as u8;
                let py = tile_y + g;
                for r in 0u32..64 {
                    let rv = ((r as f32 / 63.0) * 255.0).round() as u8;
                    let px = tile_x + r;
                    let idx = ((py * 512 + px) * 4) as usize;
                    rgba[idx] = rv;
                    rgba[idx + 1] = gv;
                    rgba[idx + 2] = bv;
                    rgba[idx + 3] = 255;
                }
            }
        }

        let lut = unpack_hald_png_512(&rgba, 512, 512).expect("unpack 512x512 Hald PNG");
        assert_eq!(lut.size, 64);
        assert_eq!(lut.data_rgba8.len(), 64 * 64 * 64 * 4);
        assert_eq!(lut, identity_lut(64));

        // Sample arbitrary color and verify identity preservation.
        let sample = lut.sample_cpu([0.37, 0.62, 0.91]);
        assert!((sample[0] - 0.37).abs() < 0.01);
        assert!((sample[1] - 0.62).abs() < 0.01);
        assert!((sample[2] - 0.91).abs() < 0.01);

        // Wrong dimensions and wrong buffer length are rejected.
        assert!(matches!(
            unpack_hald_png_512(&rgba, 256, 256),
            Err(GpuError::LutParse(_))
        ));
        assert!(matches!(
            unpack_hald_png_512(&rgba[..16], 512, 512),
            Err(GpuError::LutParse(_))
        ));
    }
}
