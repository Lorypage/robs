//! Self-contained quad compositor shader for ROBS.
//!
//! Renders either a textured quad (with optional straight-to-premultiplied alpha
//! conversion and UV sub-rect cropping) or a solid-color quad, outputting
//! premultiplied RGBA suitable for GPU alpha compositing.

/// Per-draw uniforms for quad compositing.
struct CompositeUniforms {
    /// Model-View-Projection matrix mapping unit quad `[0, 1]^2` into clip space.
    mvp: mat4x4<f32>,
    /// Source UV sub-rectangle `(u_min, v_min, u_max, v_max)`.
    uv_rect: vec4<f32>,
    /// Multiplicative RGBA tint (or solid fill color when `flags.x == 1.0`).
    color: vec4<f32>,
    /// Control flags:
    /// - `flags.x`: `0.0` = textured quad, `1.0` = solid color quad
    /// - `flags.y`: opacity scalar (typically `1.0`)
    /// - `flags.z`: `1.0` = premultiply straight alpha on sample, `0.0` = already premultiplied
    /// - `flags.w`: `1.0` = force opaque alpha (`1.0`, for desktop/window BGRA captures), `0.0` = preserve source alpha
    flags: vec4<f32>,
}

@group(0) @binding(0) var<uniform> u: CompositeUniforms;
@group(0) @binding(1) var src_tex: texture_2d<f32>;
@group(0) @binding(2) var src_sampler: sampler;

/// Interpolated vertex-to-fragment payload.
struct VsOut {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

/// Generates a 6-vertex (two-triangle) unit quad `[0, 1]^2` transformed by
/// `u.mvp` with interpolated UV coordinates inside `u.uv_rect`.
@vertex
fn vs_quad(@builtin(vertex_index) vid: u32) -> VsOut {
    var positions = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
    );
    let unit_pos = positions[vid % 6u];

    var out: VsOut;
    out.position = u.mvp * vec4<f32>(unit_pos, 0.0, 1.0);
    out.uv = mix(u.uv_rect.xy, u.uv_rect.zw, unit_pos);
    return out;
}

/// Composites a textured or solid-color quad, applying tint, opacity, and
/// optional straight-to-premultiplied conversion, outputting premultiplied RGBA.
@fragment
fn fs_composite(in: VsOut) -> @location(0) vec4<f32> {
    let raw_sampled = textureSample(src_tex, src_sampler, in.uv);
    let sampled = select(
        raw_sampled,
        vec4<f32>(raw_sampled.rgb, 1.0),
        u.flags.w > 0.5,
    );
    let premul_sample = select(
        sampled,
        vec4<f32>(sampled.rgb * sampled.a, sampled.a),
        u.flags.z > 0.5,
    );
    let base = select(
        premul_sample,
        vec4<f32>(1.0, 1.0, 1.0, 1.0),
        u.flags.x > 0.5,
    );
    let alpha_scale = u.color.a * u.flags.y;
    return vec4<f32>(base.rgb * u.color.rgb * alpha_scale, base.a * alpha_scale);
}
