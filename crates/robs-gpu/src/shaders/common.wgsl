//! Common WGSL color-space transfer functions, primaries conversion matrices,
//! and HDR tone-mapping helpers for ROBS.
//!
//! This module is standalone-compilable (including pass-through vertex and
//! fragment entrypoints) and serves as the canonical GPU reference for sRGB,
//! Rec.709 / Rec.2020, ST.2084 PQ, ARIB STD-B67 HLG, and Reinhard tone mapping.

const PQ_M1: f32 = 0.1593017578125;   // 2610.0 / 16384.0
const PQ_M2: f32 = 78.84375;          // (2523.0 / 4096.0) * 128.0
const PQ_C1: f32 = 0.8359375;         // 3424.0 / 4096.0
const PQ_C2: f32 = 18.8515625;        // (2413.0 / 4096.0) * 32.0
const PQ_C3: f32 = 18.6875;           // (2392.0 / 4096.0) * 32.0

const HLG_A: f32 = 0.17883277;
const HLG_B: f32 = 0.28466892;        // 1.0 - 4.0 * HLG_A
const HLG_C: f32 = 0.55991073;        // 0.5 - HLG_A * ln(4.0 * HLG_A)

const REC709_LUMA: vec3<f32> = vec3<f32>(0.2126, 0.7152, 0.0722);
const REC2020_LUMA: vec3<f32> = vec3<f32>(0.2627, 0.6780, 0.0593);

/// ITU-R BT.2087 Rec.709 (sRGB) linear RGB to Rec.2020 linear RGB matrix (column-major).
const REC709_TO_REC2020: mat3x3<f32> = mat3x3<f32>(
    vec3<f32>(0.6274040, 0.0690970, 0.0163916),
    vec3<f32>(0.3292820, 0.9195404, 0.0880132),
    vec3<f32>(0.0433136, 0.0113612, 0.8955950),
);

/// ITU-R BT.2087 Rec.2020 linear RGB to Rec.709 (sRGB) linear RGB matrix (column-major).
const REC2020_TO_REC709: mat3x3<f32> = mat3x3<f32>(
    vec3<f32>( 1.6604910, -0.1245505, -0.0181508),
    vec3<f32>(-0.5876411,  1.1328999, -0.1005789),
    vec3<f32>(-0.0728499, -0.0083494,  1.1187297),
);

/// Converts a single non-linear sRGB component to linear light (IEC 61966-2-1).
fn srgb_to_linear_channel(c: f32) -> f32 {
    if (c <= 0.04045) {
        return c / 12.92;
    }
    return pow((c + 0.055) / 1.055, 2.4);
}

/// Converts a non-linear sRGB RGB triplet to linear light.
fn srgb_to_linear(rgb: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        srgb_to_linear_channel(rgb.r),
        srgb_to_linear_channel(rgb.g),
        srgb_to_linear_channel(rgb.b),
    );
}

/// Converts a single linear-light component to non-linear sRGB (IEC 61966-2-1).
fn linear_to_srgb_channel(c: f32) -> f32 {
    let clamped = max(c, 0.0);
    if (clamped <= 0.0031308) {
        return clamped * 12.92;
    }
    return 1.055 * pow(clamped, 1.0 / 2.4) - 0.055;
}

/// Converts a linear-light RGB triplet to non-linear sRGB.
fn linear_to_srgb(rgb: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        linear_to_srgb_channel(rgb.r),
        linear_to_srgb_channel(rgb.g),
        linear_to_srgb_channel(rgb.b),
    );
}

/// Converts linear Rec.709 RGB to linear Rec.2020 RGB.
fn rec709_to_rec2020(rgb: vec3<f32>) -> vec3<f32> {
    return REC709_TO_REC2020 * rgb;
}

/// Converts linear Rec.2020 RGB to linear Rec.709 RGB.
fn rec2020_to_rec709(rgb: vec3<f32>) -> vec3<f32> {
    return REC2020_TO_REC709 * rgb;
}

/// SMPTE ST.2084 PQ EOTF: converts normalized PQ signal `[0, 1]` to normalized
/// linear luminance `[0, 1]` (where `1.0` corresponds to `10,000 cd/m^2`).
fn pq_to_linear(pq: vec3<f32>) -> vec3<f32> {
    let p = pow(clamp(pq, vec3<f32>(0.0), vec3<f32>(1.0)), vec3<f32>(1.0 / PQ_M2));
    let num = max(p - vec3<f32>(PQ_C1), vec3<f32>(0.0));
    let den = max(vec3<f32>(PQ_C2) - vec3<f32>(PQ_C3) * p, vec3<f32>(1e-6));
    return pow(num / den, vec3<f32>(1.0 / PQ_M1));
}

/// SMPTE ST.2084 PQ inverse EOTF: converts normalized linear luminance `[0, 1]`
/// (where `1.0` corresponds to `10,000 cd/m^2`) to PQ signal `[0, 1]`.
fn linear_to_pq(linear: vec3<f32>) -> vec3<f32> {
    let y = pow(max(linear, vec3<f32>(0.0)), vec3<f32>(PQ_M1));
    let num = vec3<f32>(PQ_C1) + vec3<f32>(PQ_C2) * y;
    let den = vec3<f32>(1.0) + vec3<f32>(PQ_C3) * y;
    return pow(num / den, vec3<f32>(PQ_M2));
}

/// ARIB STD-B67 / BT.2100 HLG inverse OETF for a single channel (`[0, 1]` -> `[0, 1]`).
fn hlg_to_linear_channel(e: f32) -> f32 {
    let x = max(e, 0.0);
    if (x <= 0.5) {
        return (x * x) / 3.0;
    }
    return (exp((x - HLG_C) / HLG_A) + HLG_B) / 12.0;
}

/// ARIB STD-B67 / BT.2100 HLG inverse OETF for an RGB triplet.
fn hlg_to_linear(hlg: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        hlg_to_linear_channel(hlg.r),
        hlg_to_linear_channel(hlg.g),
        hlg_to_linear_channel(hlg.b),
    );
}

/// ARIB STD-B67 / BT.2100 HLG OETF for a single linear channel (`[0, 1]` -> `[0, 1]`).
fn linear_to_hlg_channel(e: f32) -> f32 {
    let x = max(e, 0.0);
    if (x <= (1.0 / 12.0)) {
        return sqrt(3.0 * x);
    }
    return HLG_A * log(12.0 * x - HLG_B) + HLG_C;
}

/// ARIB STD-B67 / BT.2100 HLG OETF for a linear RGB triplet.
fn linear_to_hlg(linear: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        linear_to_hlg_channel(linear.r),
        linear_to_hlg_channel(linear.g),
        linear_to_hlg_channel(linear.b),
    );
}

/// Simple per-channel Reinhard tone mapping (`c / (1 + c)`).
fn tonemap_reinhard(color: vec3<f32>) -> vec3<f32> {
    let c = max(color, vec3<f32>(0.0));
    return c / (vec3<f32>(1.0) + c);
}

/// Extended Reinhard tone mapping with configurable white point `max_white`.
fn tonemap_reinhard_extended(color: vec3<f32>, max_white: f32) -> vec3<f32> {
    let c = max(color, vec3<f32>(0.0));
    let white_sq = max(max_white * max_white, 1e-6);
    return (c * (vec3<f32>(1.0) + c / vec3<f32>(white_sq))) / (vec3<f32>(1.0) + c);
}

/// Luminance-preserving Reinhard tone mapping using Rec.709 luminance weights.
fn tonemap_reinhard_luma(color: vec3<f32>, max_white: f32) -> vec3<f32> {
    let c = max(color, vec3<f32>(0.0));
    let luma = dot(c, REC709_LUMA);
    if (luma <= 1e-6) {
        return vec3<f32>(0.0);
    }
    let white_sq = max(max_white * max_white, 1e-6);
    let mapped_luma = (luma * (1.0 + luma / white_sq)) / (1.0 + luma);
    return c * (mapped_luma / luma);
}

/// Vertex output for the standalone pass-through pipeline.
struct VsOut {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

/// Minimal fullscreen-triangle pass-through vertex shader for standalone compilation.
@vertex
fn vs_passthrough(@builtin(vertex_index) vid: u32) -> VsOut {
    var pos = array<vec2<f32>, 3>(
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
    out.position = vec4<f32>(pos[idx], 0.0, 1.0);
    out.uv = uvs[idx];
    return out;
}

/// Minimal pass-through fragment shader exercising core color helpers so this
/// module compiles and validates cleanly on its own.
@fragment
fn fs_passthrough(in: VsOut) -> @location(0) vec4<f32> {
    let srgb = vec3<f32>(clamp(in.uv.x, 0.0, 1.0), clamp(in.uv.y, 0.0, 1.0), 0.0);
    let lin = srgb_to_linear(srgb);
    let mapped = tonemap_reinhard(rec2020_to_rec709(rec709_to_rec2020(lin)));
    return vec4<f32>(linear_to_srgb(mapped), 1.0);
}
