//! Self-contained RGB <-> YUV (NV12 and I420) color conversion shaders for ROBS.
//!
//! Uniform conventions:
//! - RGB -> YUV passes (`fs_rgb_to_y`, `fs_rgb_to_uv`, `fs_rgb_to_u`, `fs_rgb_to_v`):
//!   `vec0 = rgb_to_y`, `vec1 = rgb_to_u`, `vec2 = rgb_to_v`, `tex_a = source RGBA`,
//!   `tex_size.xy = source RGBA dimensions` (falls back to `textureDimensions(tex_a, 0)` if zero).
//! - YUV -> RGBA passes (`fs_nv12_to_rgba`, `fs_i420_to_rgba`):
//!   `vec0`, `vec1`, `vec2` are the three RGB rows of `yuv_to_rgb`, and
//!   `range_min.xyz` / `range_max.xyz` clamp the sampled YUV triplet prior to matrix conversion.

/// Uniform parameters shared across all RGB <-> YUV conversion passes.
struct ColorConvertUniforms {
    /// Row 0 transform vector (`rgb_to_y` for RGB->YUV, or `yuv_to_rgb` R row for YUV->RGBA).
    vec0: vec4<f32>,
    /// Row 1 transform vector (`rgb_to_u` for RGB->YUV, or `yuv_to_rgb` G row for YUV->RGBA).
    vec1: vec4<f32>,
    /// Row 2 transform vector (`rgb_to_v` for RGB->YUV, or `yuv_to_rgb` B row for YUV->RGBA).
    vec2: vec4<f32>,
    /// Minimum valid YUV component values `(y_min, u_min, v_min, 0.0)`.
    range_min: vec4<f32>,
    /// Maximum valid YUV component values `(y_max, u_max, v_max, 1.0)`.
    range_max: vec4<f32>,
    /// Source texture dimensions `(width, height, 1.0 / width, 1.0 / height)`.
    tex_size: vec4<f32>,
}

@group(0) @binding(0) var<uniform> u: ColorConvertUniforms;
@group(0) @binding(1) var tex_a: texture_2d<f32>;
@group(0) @binding(2) var tex_b: texture_2d<f32>;
@group(0) @binding(3) var tex_c: texture_2d<f32>;
@group(0) @binding(4) var src_sampler: sampler;

/// Interpolated vertex-to-fragment payload.
struct VsOut {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

/// Fullscreen triangle vertex shader covering NDC `[-1, 1]^2` with UV `[0, 1]^2`.
@vertex
fn vs_fullscreen(@builtin(vertex_index) vid: u32) -> VsOut {
    var positions = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>( 3.0, -1.0),
        vec2<f32>(-1.0,  3.0),
    );
    var uvs = array<vec2<f32>, 3>(
        vec2<f32>(0.0,  1.0),
        vec2<f32>(2.0,  1.0),
        vec2<f32>(0.0, -1.0),
    );
    let idx = vid % 3u;
    var out: VsOut;
    out.position = vec4<f32>(positions[idx], 0.0, 1.0);
    out.uv = uvs[idx];
    return out;
}

/// Returns the reciprocal texel size of `tex_a` for 4:2:0 2x2 chroma averaging.
fn source_texel_step() -> vec2<f32> {
    if (u.tex_size.x > 0.0 && u.tex_size.y > 0.0) {
        return vec2<f32>(1.0 / u.tex_size.x, 1.0 / u.tex_size.y);
    }
    let dim = vec2<f32>(textureDimensions(tex_a, 0));
    return vec2<f32>(1.0) / max(dim, vec2<f32>(1.0));
}

/// Averages the 2x2 block of source RGB texels centered at `uv` for 4:2:0 chroma subsampling.
fn sample_rgb_2x2(uv: vec2<f32>) -> vec3<f32> {
    let half_step = 0.5 * source_texel_step();
    let c00 = textureSampleLevel(tex_a, src_sampler, uv + vec2<f32>(-half_step.x, -half_step.y), 0.0).rgb;
    let c10 = textureSampleLevel(tex_a, src_sampler, uv + vec2<f32>( half_step.x, -half_step.y), 0.0).rgb;
    let c01 = textureSampleLevel(tex_a, src_sampler, uv + vec2<f32>(-half_step.x,  half_step.y), 0.0).rgb;
    let c11 = textureSampleLevel(tex_a, src_sampler, uv + vec2<f32>( half_step.x,  half_step.y), 0.0).rgb;
    return 0.25 * (c00 + c10 + c01 + c11);
}

/// Converts a clamped YUV triplet to RGBA using `u.vec0`, `u.vec1`, and `u.vec2`.
fn yuv_to_rgba_core(raw_yuv: vec3<f32>) -> vec4<f32> {
    let yuv = clamp(raw_yuv, u.range_min.xyz, u.range_max.xyz);
    let yuv1 = vec4<f32>(yuv, 1.0);
    let rgb = vec3<f32>(
        dot(u.vec0, yuv1),
        dot(u.vec1, yuv1),
        dot(u.vec2, yuv1),
    );
    return vec4<f32>(clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
}

/// Converts source RGBA (`tex_a`) to the full-resolution luma (Y) plane in `.r`.
@fragment
fn fs_rgb_to_y(in: VsOut) -> @location(0) vec4<f32> {
    let rgb = textureSample(tex_a, src_sampler, in.uv).rgb;
    let y = clamp(dot(u.vec0.xyz, rgb) + u.vec0.w, 0.0, 1.0);
    return vec4<f32>(y, 0.0, 0.0, 1.0);
}

/// Converts a 2x2-averaged block of source RGBA (`tex_a`) to interleaved NV12
/// chroma (U, V) in `.rg`.
@fragment
fn fs_rgb_to_uv(in: VsOut) -> @location(0) vec4<f32> {
    let rgb = sample_rgb_2x2(in.uv);
    let u_val = clamp(dot(u.vec1.xyz, rgb) + u.vec1.w, 0.0, 1.0);
    let v_val = clamp(dot(u.vec2.xyz, rgb) + u.vec2.w, 0.0, 1.0);
    return vec4<f32>(u_val, v_val, 0.0, 1.0);
}

/// Converts a 2x2-averaged block of source RGBA (`tex_a`) to the planar I420 U plane in `.r`.
@fragment
fn fs_rgb_to_u(in: VsOut) -> @location(0) vec4<f32> {
    let rgb = sample_rgb_2x2(in.uv);
    let u_val = clamp(dot(u.vec1.xyz, rgb) + u.vec1.w, 0.0, 1.0);
    return vec4<f32>(u_val, 0.0, 0.0, 1.0);
}

/// Converts a 2x2-averaged block of source RGBA (`tex_a`) to the planar I420 V plane in `.r`.
@fragment
fn fs_rgb_to_v(in: VsOut) -> @location(0) vec4<f32> {
    let rgb = sample_rgb_2x2(in.uv);
    let v_val = clamp(dot(u.vec2.xyz, rgb) + u.vec2.w, 0.0, 1.0);
    return vec4<f32>(v_val, 0.0, 0.0, 1.0);
}

/// Converts semi-planar NV12 (`tex_a.r` = Y, `tex_b.rg` = UV) to opaque RGBA.
@fragment
fn fs_nv12_to_rgba(in: VsOut) -> @location(0) vec4<f32> {
    let y = textureSample(tex_a, src_sampler, in.uv).r;
    let uv = textureSample(tex_b, src_sampler, in.uv).rg;
    return yuv_to_rgba_core(vec3<f32>(y, uv.x, uv.y));
}

/// Converts planar I420 (`tex_a.r` = Y, `tex_b.r` = U, `tex_c.r` = V) to opaque RGBA.
@fragment
fn fs_i420_to_rgba(in: VsOut) -> @location(0) vec4<f32> {
    let y = textureSample(tex_a, src_sampler, in.uv).r;
    let u_ch = textureSample(tex_b, src_sampler, in.uv).r;
    let v_ch = textureSample(tex_c, src_sampler, in.uv).r;
    return yuv_to_rgba_core(vec3<f32>(y, u_ch, v_ch));
}
