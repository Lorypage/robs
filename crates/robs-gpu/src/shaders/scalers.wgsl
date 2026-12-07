//! Self-contained GPU resampling scalers matching OBS Studio's 5 scaling algorithms:
//! - `fs_bilinear`: hardware bilinear filtering
//! - `fs_bilinear_lowres`: 8-tap jittered bilinear pattern using screen-space derivatives
//! - `fs_bicubic`: 4x4 Catmull-Rom cubic (`B = 0, C = 0.75`) kernel
//! - `fs_lanczos`: 6x6 3-lobe windowed-sinc Lanczos kernel (separably normalized)
//! - `fs_area`: exact box-area integration for downscaling with crisp edge AA for upscaling

const PI: f32 = 3.14159265358979323846;

/// Uniform parameters describing source and destination dimensions.
struct ScalerUniforms {
    /// Source texture dimensions `(width, height)` in pixels.
    base_dim: vec2<f32>,
    /// Inverse source texture dimensions `(1.0 / width, 1.0 / height)`.
    base_dim_i: vec2<f32>,
    /// Destination output dimensions `(width, height)` in pixels.
    out_dim: vec2<f32>,
    /// Padding for 16-byte uniform buffer alignment.
    _pad: vec2<f32>,
}

@group(0) @binding(0) var<uniform> u: ScalerUniforms;
@group(0) @binding(1) var src_tex: texture_2d<f32>;
@group(0) @binding(2) var src_sampler: sampler;

/// Interpolated vertex-to-fragment payload.
struct VsOut {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

/// Fullscreen triangle vertex shader covering NDC `[-1, 1]^2` with UV `[0, 1]^2`
/// (`(0, 0)` at top-left, `(1, 1)` at bottom-right).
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

/// Standard single-tap hardware bilinear scaler.
@fragment
fn fs_bilinear(in: VsOut) -> @location(0) vec4<f32> {
    return textureSample(src_tex, src_sampler, in.uv);
}

/// 8-tap jittered bilinear scaler for strong downscaling ratios.
///
/// Uses an N-rooks stratified offset pattern (`±0.0625 .. ±0.4375`) scaled by
/// `dpdx`/`dpdy` and averaged equally (`* 0.125`).
@fragment
fn fs_bilinear_lowres(in: VsOut) -> @location(0) vec4<f32> {
    let uv = in.uv;
    let step_x = dpdx(uv);
    let step_y = dpdy(uv);

    var acc = vec4<f32>(0.0);
    acc += textureSample(src_tex, src_sampler, uv + step_x * -0.4375 + step_y * -0.1875);
    acc += textureSample(src_tex, src_sampler, uv + step_x * -0.3125 + step_y *  0.3125);
    acc += textureSample(src_tex, src_sampler, uv + step_x * -0.1875 + step_y * -0.4375);
    acc += textureSample(src_tex, src_sampler, uv + step_x * -0.0625 + step_y *  0.0625);
    acc += textureSample(src_tex, src_sampler, uv + step_x *  0.0625 + step_y * -0.0625);
    acc += textureSample(src_tex, src_sampler, uv + step_x *  0.1875 + step_y *  0.4375);
    acc += textureSample(src_tex, src_sampler, uv + step_x *  0.3125 + step_y * -0.3125);
    acc += textureSample(src_tex, src_sampler, uv + step_x *  0.4375 + step_y *  0.1875);

    return acc * 0.125;
}

/// Evaluates the 4-tap Catmull-Rom / Keys bicubic weights (`B = 0, C = 0.75`)
/// for fractional texel offset `f` in `[0, 1)`.
fn bicubic_weights(f: f32) -> vec4<f32> {
    let f2 = f * f;
    let f3 = f2 * f;
    let w0 = -0.75 * f + 1.5 * f2 - 0.75 * f3;
    let w1 =  1.0      - 2.25 * f2 + 1.25 * f3;
    let w2 =  0.75 * f + 1.5 * f2 - 1.25 * f3;
    let w3 =           - 0.75 * f2 + 0.75 * f3;
    return vec4<f32>(w0, w1, w2, w3);
}

/// 4x4 Catmull-Rom (`B = 0, C = 0.75`) bicubic resampling scaler.
@fragment
fn fs_bicubic(in: VsOut) -> @location(0) vec4<f32> {
    let texel_pos = in.uv * u.base_dim - vec2<f32>(0.5);
    let base_pos = floor(texel_pos);
    let frac = texel_pos - base_pos;

    let wx_v = bicubic_weights(frac.x);
    let wy_v = bicubic_weights(frac.y);
    var wx = array<f32, 4>(wx_v.x, wx_v.y, wx_v.z, wx_v.w);
    var wy = array<f32, 4>(wy_v.x, wy_v.y, wy_v.z, wy_v.w);

    var acc = vec4<f32>(0.0);
    for (var y: i32 = 0; y < 4; y = y + 1) {
        var row = vec4<f32>(0.0);
        let sample_y = (base_pos.y + f32(y - 1) + 0.5) * u.base_dim_i.y;
        for (var x: i32 = 0; x < 4; x = x + 1) {
            let sample_x = (base_pos.x + f32(x - 1) + 0.5) * u.base_dim_i.x;
            let tap = textureSampleLevel(src_tex, src_sampler, vec2<f32>(sample_x, sample_y), 0.0);
            row += tap * wx[x];
        }
        acc += row * wy[y];
    }

    return acc;
}

/// Evaluates the 3-lobe Lanczos windowed-sinc kernel `3 * sin(pi*x) * sin(pi*x/3) / (pi*x)^2`.
fn lanczos3_weight(x: f32) -> f32 {
    let ax = abs(x);
    if (ax < 1e-5) {
        return 1.0;
    }
    if (ax >= 3.0) {
        return 0.0;
    }
    let pi_x = PI * ax;
    return (3.0 * sin(pi_x) * sin(pi_x / 3.0)) / (pi_x * pi_x);
}

/// 6x6 3-lobe Lanczos resampling scaler with separable weight normalization.
@fragment
fn fs_lanczos(in: VsOut) -> @location(0) vec4<f32> {
    let texel_pos = in.uv * u.base_dim - vec2<f32>(0.5);
    let base_pos = floor(texel_pos);
    let frac = texel_pos - base_pos;

    var wx: array<f32, 6>;
    var wy: array<f32, 6>;
    var sum_x: f32 = 0.0;
    var sum_y: f32 = 0.0;

    for (var i: i32 = 0; i < 6; i = i + 1) {
        let offset = f32(i - 2);
        let w_x = lanczos3_weight(offset - frac.x);
        let w_y = lanczos3_weight(offset - frac.y);
        wx[i] = w_x;
        wy[i] = w_y;
        sum_x += w_x;
        sum_y += w_y;
    }

    let inv_sum_x = 1.0 / max(sum_x, 1e-6);
    let inv_sum_y = 1.0 / max(sum_y, 1e-6);
    for (var i: i32 = 0; i < 6; i = i + 1) {
        wx[i] *= inv_sum_x;
        wy[i] *= inv_sum_y;
    }

    var acc = vec4<f32>(0.0);
    for (var y: i32 = 0; y < 6; y = y + 1) {
        var row = vec4<f32>(0.0);
        let sample_y = (base_pos.y + f32(y - 2) + 0.5) * u.base_dim_i.y;
        for (var x: i32 = 0; x < 6; x = x + 1) {
            let sample_x = (base_pos.x + f32(x - 2) + 0.5) * u.base_dim_i.x;
            let tap = textureSampleLevel(src_tex, src_sampler, vec2<f32>(sample_x, sample_y), 0.0);
            row += tap * wx[x];
        }
        acc += row * wy[y];
    }

    return acc;
}

/// Box-area integration scaler: integrates exact source-texel coverage over the
/// screen-space pixel footprint (`dpdx`/`dpdy`) when downscaling, and naturally
/// produces crisp texel interiors with coverage-weighted edge anti-aliasing when
/// upscaling.
@fragment
fn fs_area(in: VsOut) -> @location(0) vec4<f32> {
    let tex_coord = in.uv * u.base_dim;
    let dtx = abs(dpdx(tex_coord));
    let dty = abs(dpdy(tex_coord));
    let footprint = max(vec2<f32>(dtx.x + dty.x, dtx.y + dty.y), vec2<f32>(1e-5));

    let lo = clamp(tex_coord - 0.5 * footprint, vec2<f32>(0.0), u.base_dim);
    let hi = clamp(tex_coord + 0.5 * footprint, vec2<f32>(0.0), u.base_dim);

    let span = max(hi - lo, vec2<f32>(1e-5));
    let max_taps: f32 = 16.0;

    // For extreme downscaling (> 16 source texels per output pixel along an axis),
    // step evenly across the footprint so iteration count stays strictly bounded.
    if (span.x > max_taps || span.y > max_taps) {
        let count_x = i32(clamp(ceil(span.x), 1.0, max_taps));
        let count_y = i32(clamp(ceil(span.y), 1.0, max_taps));
        let step_x = span.x / f32(count_x);
        let step_y = span.y / f32(count_y);

        var acc = vec4<f32>(0.0);
        for (var iy: i32 = 0; iy < count_y; iy = iy + 1) {
            let py = (lo.y + (f32(iy) + 0.5) * step_y) * u.base_dim_i.y;
            for (var ix: i32 = 0; ix < count_x; ix = ix + 1) {
                let px = (lo.x + (f32(ix) + 0.5) * step_x) * u.base_dim_i.x;
                acc += textureSampleLevel(src_tex, src_sampler, vec2<f32>(px, py), 0.0);
            }
        }
        return acc / f32(count_x * count_y);
    }

    let x0 = i32(floor(lo.x));
    let x1 = max(x0, i32(ceil(hi.x)) - 1);
    let y0 = i32(floor(lo.y));
    let y1 = max(y0, i32(ceil(hi.y)) - 1);

    var acc = vec4<f32>(0.0);
    var total_weight: f32 = 0.0;

    for (var iy: i32 = y0; iy <= y1; iy = iy + 1) {
        let fy = f32(iy);
        let wy = clamp(min(hi.y, fy + 1.0) - max(lo.y, fy), 0.0, 1.0);
        let sample_y = (fy + 0.5) * u.base_dim_i.y;

        var row_acc = vec4<f32>(0.0);
        var row_weight: f32 = 0.0;
        for (var ix: i32 = x0; ix <= x1; ix = ix + 1) {
            let fx = f32(ix);
            let wx = clamp(min(hi.x, fx + 1.0) - max(lo.x, fx), 0.0, 1.0);
            let sample_x = (fx + 0.5) * u.base_dim_i.x;
            let tap = textureSampleLevel(src_tex, src_sampler, vec2<f32>(sample_x, sample_y), 0.0);
            row_acc += tap * wx;
            row_weight += wx;
        }
        acc += row_acc * wy;
        total_weight += row_weight * wy;
    }

    if (total_weight <= 1e-6) {
        return textureSampleLevel(src_tex, src_sampler, in.uv, 0.0);
    }
    return acc / total_weight;
}
