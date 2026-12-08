//! High-throughput compute-shader RGBA8 -> BT.709 limited-range tightly-packed NV12 encoder.
//!
//! Each thread processes a `4x2` pixel block in a single pass:
//! - Loads all 8 sRGB texels **once** (3x fewer VRAM reads than the fragment pass).
//! - Packs 4 luma `Y` bytes for row `y` into one `u32` and 4 luma `Y` bytes for row `y + 1`
//!   into one `u32`, written directly into the Y plane with zero row padding.
//! - Box-averages the left and right `2x2` blocks into interleaved `(U0, V0, U1, V1)` packed
//!   into a single `u32`, written directly into the UV plane with zero row padding.
//!
//! Because the output is a tightly packed `storage` buffer (`out_width * out_height * 3 / 2`
//! bytes, `out_width % 4 == 0`), GPU-to-CPU readback uses `copy_buffer_to_buffer` without
//! 256-byte row alignment padding, enabling a single bulk `memcpy` on CPU.

struct Nv12ComputeUniforms {
    src_width: u32,
    src_height: u32,
    out_width: u32,
    out_height: u32,
}

@group(0) @binding(0) var<uniform> u: Nv12ComputeUniforms;
@group(0) @binding(1) var src_tex: texture_2d<f32>;
@group(0) @binding(2) var<storage, read_write> dst: array<u32>;

// Exact ITU-R BT.709 limited-range forward RGB -> YUV coefficients
// (Kr = 0.2126, Kg = 0.7152, Kb = 0.0722; Y in [16..235], U/V in [16..240]).
const Y_COEFFS: vec3<f32> = vec3<f32>(0.18258588, 0.61423059, 0.06200706);
const U_COEFFS: vec3<f32> = vec3<f32>(-0.10064271, -0.33856851, 0.43921569);
const V_COEFFS: vec3<f32> = vec3<f32>(0.43921569, -0.39894216, -0.04027352);

const Y_OFFSET: f32 = 16.0 / 255.0;
const C_OFFSET: f32 = 128.0 / 255.0;

const Y_MIN: f32 = 16.0 / 255.0;
const Y_MAX: f32 = 235.0 / 255.0;
const C_MIN: f32 = 16.0 / 255.0;
const C_MAX: f32 = 240.0 / 255.0;

fn pack_y(rgb: vec3<f32>) -> u32 {
    let y_val = clamp(dot(rgb, Y_COEFFS) + Y_OFFSET, Y_MIN, Y_MAX);
    return u32(round(y_val * 255.0));
}

fn pack_u(rgb: vec3<f32>) -> u32 {
    let u_val = clamp(dot(rgb, U_COEFFS) + C_OFFSET, C_MIN, C_MAX);
    return u32(round(u_val * 255.0));
}

fn pack_v(rgb: vec3<f32>) -> u32 {
    let v_val = clamp(dot(rgb, V_COEFFS) + C_OFFSET, C_MIN, C_MAX);
    return u32(round(v_val * 255.0));
}

@compute @workgroup_size(16, 16, 1)
fn cs_nv12_pack(@builtin(global_invocation_id) gid: vec3<u32>) {
    let x = gid.x * 4u;
    let y = gid.y * 2u;
    if (x >= u.out_width || y >= u.out_height) {
        return;
    }

    let max_x = u.src_width - 1u;
    let max_y = u.src_height - 1u;

    let sx0 = i32(min(x, max_x));
    let sx1 = i32(min(x + 1u, max_x));
    let sx2 = i32(min(x + 2u, max_x));
    let sx3 = i32(min(x + 3u, max_x));
    let sy0 = i32(min(y, max_y));
    let sy1 = i32(min(y + 1u, max_y));

    let c00 = textureLoad(src_tex, vec2<i32>(sx0, sy0), 0).rgb;
    let c10 = textureLoad(src_tex, vec2<i32>(sx1, sy0), 0).rgb;
    let c20 = textureLoad(src_tex, vec2<i32>(sx2, sy0), 0).rgb;
    let c30 = textureLoad(src_tex, vec2<i32>(sx3, sy0), 0).rgb;

    let c01 = textureLoad(src_tex, vec2<i32>(sx0, sy1), 0).rgb;
    let c11 = textureLoad(src_tex, vec2<i32>(sx1, sy1), 0).rgb;
    let c21 = textureLoad(src_tex, vec2<i32>(sx2, sy1), 0).rgb;
    let c31 = textureLoad(src_tex, vec2<i32>(sx3, sy1), 0).rgb;

    let y_row0 = pack_y(c00)
        | (pack_y(c10) << 8u)
        | (pack_y(c20) << 16u)
        | (pack_y(c30) << 24u);
    let y_row1 = pack_y(c01)
        | (pack_y(c11) << 8u)
        | (pack_y(c21) << 16u)
        | (pack_y(c31) << 24u);

    let words_per_row = u.out_width >> 2u;
    let y_idx0 = y * words_per_row + gid.x;
    let y_idx1 = (y + 1u) * words_per_row + gid.x;
    dst[y_idx0] = y_row0;
    dst[y_idx1] = y_row1;

    let left_avg = (c00 + c10 + c01 + c11) * 0.25;
    let right_avg = (c20 + c30 + c21 + c31) * 0.25;
    let uv_word = pack_u(left_avg)
        | (pack_v(left_avg) << 8u)
        | (pack_u(right_avg) << 16u)
        | (pack_v(right_avg) << 24u);

    let y_plane_words = u.out_height * words_per_row;
    let uv_idx = y_plane_words + gid.y * words_per_row + gid.x;
    dst[uv_idx] = uv_word;
}
