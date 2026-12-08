//! GPU RGBA8 -> BT.709 limited-range NV12 packer.
//!
//! Renders an `R8Unorm` texture of size `out_width x (out_height * 3 / 2)`:
//! - Rows `0 .. out_height` contain full-resolution luma `Y` in `[16/255, 235/255]`.
//! - Rows `out_height .. out_height + out_height / 2` contain 4:2:0 box-averaged
//!   interleaved chroma (`U` on even columns, `V` on odd columns) in `[16/255, 240/255]`.
//!
//! The source view MUST be a non-sRGB `*Unorm` view (e.g. `RenderTarget::unorm_view()`)
//! so `textureLoad` reads exact sRGB gamma-encoded channel values without hardware
//! sRGB-to-linear decoding, matching ITU-R BT.709 / OBS Studio coefficients directly.

/// Source and destination dimensions for NV12 packing.
struct Nv12PackUniforms {
    /// Width of the input RGBA texture in pixels.
    src_width: u32,
    /// Height of the input RGBA texture in pixels.
    src_height: u32,
    /// Even output NV12 luma width in pixels.
    out_width: u32,
    /// Even output NV12 luma height in pixels.
    out_height: u32,
}

@group(0) @binding(0) var<uniform> u: Nv12PackUniforms;
@group(0) @binding(1) var src_tex: texture_2d<f32>;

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

/// Fullscreen triangle vertex shader covering NDC `[-1, 1]^2`.
@vertex
fn vs_fullscreen(@builtin(vertex_index) vid: u32) -> @builtin(position) vec4<f32> {
    var positions = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>( 3.0, -1.0),
        vec2<f32>(-1.0,  3.0),
    );
    let idx = vid % 3u;
    return vec4<f32>(positions[idx], 0.0, 1.0);
}

/// Packs one `R8Unorm` byte per fragment: `Y` for rows `< out_height`,
/// interleaved `U` (even `x`) / `V` (odd `x`) for rows `>= out_height`.
@fragment
fn fs_nv12_pack(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let px = u32(pos.x);
    let py = u32(pos.y);
    let max_x = u.src_width - 1u;
    let max_y = u.src_height - 1u;

    if (py < u.out_height) {
        let sx = min(px, max_x);
        let sy = min(py, max_y);
        let rgb = textureLoad(src_tex, vec2<i32>(i32(sx), i32(sy)), 0).rgb;
        let y_val = clamp(dot(rgb, Y_COEFFS) + Y_OFFSET, Y_MIN, Y_MAX);
        return vec4<f32>(y_val, 0.0, 0.0, 1.0);
    }

    let uv_row = py - u.out_height;
    let sy0 = min(uv_row * 2u, max_y);
    let sy1 = min(uv_row * 2u + 1u, max_y);
    let base_x = px & 0xFFFFFFFEu;
    let sx0 = min(base_x, max_x);
    let sx1 = min(base_x + 1u, max_x);

    let c00 = textureLoad(src_tex, vec2<i32>(i32(sx0), i32(sy0)), 0).rgb;
    let c10 = textureLoad(src_tex, vec2<i32>(i32(sx1), i32(sy0)), 0).rgb;
    let c01 = textureLoad(src_tex, vec2<i32>(i32(sx0), i32(sy1)), 0).rgb;
    let c11 = textureLoad(src_tex, vec2<i32>(i32(sx1), i32(sy1)), 0).rgb;
    let rgb = (c00 + c10 + c01 + c11) * 0.25;

    var chroma: f32;
    if ((px & 1u) == 0u) {
        chroma = clamp(dot(rgb, U_COEFFS) + C_OFFSET, C_MIN, C_MAX);
    } else {
        chroma = clamp(dot(rgb, V_COEFFS) + C_OFFSET, C_MIN, C_MAX);
    }
    return vec4<f32>(chroma, 0.0, 0.0, 1.0);
}
