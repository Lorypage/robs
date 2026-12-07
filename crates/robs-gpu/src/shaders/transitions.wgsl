// Built-in OBS-compatible scene transition shaders for ROBS.
//
// All fragment entrypoints share a single bind group layout:
//   @binding(0) uniform TransitionUniforms
//   @binding(1) texture_2d<f32> tex_a        (outgoing scene A)
//   @binding(2) texture_2d<f32> tex_b        (incoming scene B)
//   @binding(3) texture_2d<f32> aux_tex      (luma wipe mask or stinger track matte)
//   @binding(4) texture_2d<f32> stinger_tex  (stinger overlay color + alpha)
//   @binding(5) sampler         src_sampler  (linear clamp-to-edge sampler)

struct TransitionUniforms {
    progress: f32,
    param0: f32,
    param1: f32,
    param2: f32,
    color: vec4<f32>,
    dir: vec4<f32>,
};

@group(0) @binding(0) var<uniform> u: TransitionUniforms;
@group(0) @binding(1) var tex_a: texture_2d<f32>;
@group(0) @binding(2) var tex_b: texture_2d<f32>;
@group(0) @binding(3) var aux_tex: texture_2d<f32>;
@group(0) @binding(4) var stinger_tex: texture_2d<f32>;
@group(0) @binding(5) var src_sampler: sampler;

struct VertexOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

/// Procedural fullscreen triangle (draw 3 vertices, no vertex buffer).
@vertex
fn vs_fullscreen(@builtin(vertex_index) vi: u32) -> VertexOut {
    var positions = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(3.0, -1.0),
        vec2<f32>(-1.0, 3.0),
    );
    var uvs = array<vec2<f32>, 3>(
        vec2<f32>(0.0, 1.0),
        vec2<f32>(2.0, 1.0),
        vec2<f32>(0.0, -1.0),
    );

    var out: VertexOut;
    out.pos = vec4<f32>(positions[vi], 0.0, 1.0);
    out.uv = uvs[vi];
    return out;
}

/// OBS cubic ease-in-out curve:
///   t < 0.5  => 4 * t^3
///   t >= 0.5 => (t - 1) * (2t - 2)^2 + 1
fn cubic_ease_in_out(t_in: f32) -> f32 {
    let t = clamp(t_in, 0.0, 1.0);
    let low = 4.0 * t * t * t;
    let p = 2.0 * t - 2.0;
    let high = (t - 1.0) * p * p + 1.0;
    return select(high, low, t < 0.5);
}

fn uv_in_bounds(uv: vec2<f32>) -> bool {
    return uv.x >= 0.0 && uv.x <= 1.0 && uv.y >= 0.0 && uv.y <= 1.0;
}

/// Straight-alpha source-over composite (`over` on top of `under`).
fn composite_over(over: vec4<f32>, under: vec4<f32>) -> vec4<f32> {
    let sa = clamp(over.a, 0.0, 1.0);
    let da = clamp(under.a, 0.0, 1.0);
    let out_a = sa + da * (1.0 - sa);
    let premul_rgb = over.rgb * sa + under.rgb * da * (1.0 - sa);
    let out_rgb = select(vec3<f32>(0.0), premul_rgb / max(out_a, 1e-5), out_a > 1e-5);
    return vec4<f32>(out_rgb, out_a);
}

/// Hard cut: outputs B once `progress >= 0.5`, otherwise A.
@fragment
fn fs_cut(in: VertexOut) -> @location(0) vec4<f32> {
    let a = textureSample(tex_a, src_sampler, in.uv);
    let b = textureSample(tex_b, src_sampler, in.uv);
    return select(a, b, u.progress >= 0.5);
}

/// Linear crossfade between A and B.
@fragment
fn fs_fade(in: VertexOut) -> @location(0) vec4<f32> {
    let t = clamp(u.progress, 0.0, 1.0);
    let a = textureSample(tex_a, src_sampler, in.uv);
    let b = textureSample(tex_b, src_sampler, in.uv);
    return mix(a, b, t);
}

/// Directional swipe using cubic ease-in-out.
/// `dir.xy` specifies swipe direction; `param0 > 0.5` selects swipe-in (B slides over stationary A),
/// otherwise swipe-out (A slides away revealing stationary B).
@fragment
fn fs_swipe(in: VertexOut) -> @location(0) vec4<f32> {
    let t = clamp(u.progress, 0.0, 1.0);
    let e = cubic_ease_in_out(t);
    let d = u.dir.xy;
    let swipe_in = u.param0 > 0.5;

    let uv_a = select(in.uv - d * e, in.uv, swipe_in);
    let uv_b = select(in.uv, in.uv + d * (1.0 - e), swipe_in);

    let col_a = textureSample(tex_a, src_sampler, clamp(uv_a, vec2<f32>(0.0), vec2<f32>(1.0)));
    let col_b = textureSample(tex_b, src_sampler, clamp(uv_b, vec2<f32>(0.0), vec2<f32>(1.0)));

    let in_a = uv_in_bounds(uv_a);
    let in_b = uv_in_bounds(uv_b);
    let show_b_mid = select(!in_a, in_b, swipe_in);
    let show_b = select(select(show_b_mid, true, t >= 1.0), false, t <= 0.0);

    return select(col_a, col_b, show_b);
}

/// Directional slide using cubic ease-in-out.
/// Both A and B translate simultaneously along `dir.xy`.
@fragment
fn fs_slide(in: VertexOut) -> @location(0) vec4<f32> {
    let t = clamp(u.progress, 0.0, 1.0);
    let e = cubic_ease_in_out(t);
    let d = u.dir.xy;

    let uv_a = in.uv - d * e;
    let uv_b = in.uv + d * (1.0 - e);

    let col_a = textureSample(tex_a, src_sampler, clamp(uv_a, vec2<f32>(0.0), vec2<f32>(1.0)));
    let col_b = textureSample(tex_b, src_sampler, clamp(uv_b, vec2<f32>(0.0), vec2<f32>(1.0)));

    let in_b = uv_in_bounds(uv_b);
    let show_b = select(select(in_b, true, t >= 1.0), false, t <= 0.0);

    return select(col_a, col_b, show_b);
}

/// Fade-to-color transition: fades A -> `color` up to `param0` (switch point, default 0.5),
/// then fades `color` -> B from `param0` to 1.0.
@fragment
fn fs_fade_to_color(in: VertexOut) -> @location(0) vec4<f32> {
    let t = clamp(u.progress, 0.0, 1.0);
    let raw_sp = select(u.param0, 0.5, u.param0 <= 0.0);
    let sp = clamp(raw_sp, 0.001, 0.999);

    let a = textureSample(tex_a, src_sampler, in.uv);
    let b = textureSample(tex_b, src_sampler, in.uv);

    let f1 = clamp(t / sp, 0.0, 1.0);
    let f2 = clamp((t - sp) / (1.0 - sp), 0.0, 1.0);

    let first_half = mix(a, u.color, f1);
    let second_half = mix(u.color, b, f2);

    return select(first_half, second_half, t >= sp);
}

/// Grayscale luma wipe using `aux_tex.r`, `param0 = softness`, `param1 > 0.5 = invert`.
@fragment
fn fs_luma_wipe(in: VertexOut) -> @location(0) vec4<f32> {
    let t = clamp(u.progress, 0.0, 1.0);
    let softness = max(u.param0, 0.0);

    let a = textureSample(tex_a, src_sampler, in.uv);
    let b = textureSample(tex_b, src_sampler, in.uv);
    let luma_raw = textureSample(aux_tex, src_sampler, in.uv).r;
    let luma = select(luma_raw, 1.0 - luma_raw, u.param1 > 0.5);

    let hard_alpha = select(0.0, 1.0, t >= luma);
    let soft_alpha = clamp((t * (1.0 + softness) - luma) / max(softness, 1e-5), 0.0, 1.0);
    var alpha = select(soft_alpha, hard_alpha, softness < 1e-5);
    alpha = select(alpha, 0.0, t <= 0.0);
    alpha = select(alpha, 1.0, t >= 1.0);

    return mix(a, b, alpha);
}

/// Stinger transition with optional Rec.709 luma track matte.
/// `param0 = transition_point`, `param1 > 0.5 = track_matte_enabled`, `param2 > 0.5 = invert_matte`.
@fragment
fn fs_stinger(in: VertexOut) -> @location(0) vec4<f32> {
    let t = clamp(u.progress, 0.0, 1.0);
    let track_matte = u.param1 > 0.5;
    let invert_matte = u.param2 > 0.5;

    let a = textureSample(tex_a, src_sampler, in.uv);
    let b = textureSample(tex_b, src_sampler, in.uv);
    let matte = textureSample(aux_tex, src_sampler, in.uv);
    let stinger = textureSample(stinger_tex, src_sampler, in.uv);

    let cut_base = select(a, b, t >= u.param0);

    let luma_raw = dot(matte.rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
    let mask = clamp(select(luma_raw, 1.0 - luma_raw, invert_matte), 0.0, 1.0);
    let matte_base = mix(a, b, mask);

    let base = select(cut_base, matte_base, track_matte);
    return composite_over(stinger, base);
}
