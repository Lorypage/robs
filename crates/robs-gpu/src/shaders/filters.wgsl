// Clean-room WGSL video filter shaders for ROBS (`robs-gpu`).
//
// All fragment entrypoints operate on premultiplied-alpha textures,
// unpremultiplying where required for color math and re-premultiplying output.
//
// Shared bind group layout (`@group(0)`):
//   @binding(0) uniform FilterUniforms
//   @binding(1) src_tex: texture_2d<f32>
//   @binding(2) aux_tex: texture_2d<f32>  (mask/blend texture or 1x1 white fallback)
//   @binding(3) lut_tex: texture_3d<f32>  (3D LUT or 2x2x2 identity fallback)
//   @binding(4) src_sampler: sampler

struct FilterUniforms {
    params0: vec4<f32>,
    params1: vec4<f32>,
    params2: vec4<f32>,
    params3: vec4<f32>,
    mat_c0: vec4<f32>,
    mat_c1: vec4<f32>,
    mat_c2: vec4<f32>,
    mat_c3: vec4<f32>,
    tex_size: vec4<f32>,
};

@group(0) @binding(0) var<uniform> u: FilterUniforms;
@group(0) @binding(1) var src_tex: texture_2d<f32>;
@group(0) @binding(2) var aux_tex: texture_2d<f32>;
@group(0) @binding(3) var lut_tex: texture_3d<f32>;
@group(0) @binding(4) var src_sampler: sampler;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

// Rec.709 luma weights (D65).
const LUMA_709: vec3<f32> = vec3<f32>(0.2126, 0.7152, 0.0722);

// Rec.709 limited-range Cb/Cr projection vectors matching OBS v2 chroma key.
const CB_V4: vec4<f32> = vec4<f32>(-0.100644, -0.338572, 0.439216, 0.501961);
const CR_V4: vec4<f32> = vec4<f32>(0.439216, -0.398942, -0.040274, 0.501961);

// SMPTE ST 2084 (PQ) transfer function constants (BT.2100 / BT.2390).
const PQ_M1: f32 = 0.1593017578125;       // 2610 / 16384
const PQ_M2: f32 = 78.84375;              // 2523 / 4096 * 128
const PQ_C1: f32 = 0.8359375;             // 3424 / 4096
const PQ_C2: f32 = 18.8515625;            // 2413 / 4096 * 32
const PQ_C3: f32 = 18.6875;               // 2392 / 4096 * 32

// Fullscreen triangle vertex shader (draw 3 vertices, no vertex buffer needed).
@vertex
fn vs_fullscreen(@builtin(vertex_index) vid: u32) -> VsOut {
    var out: VsOut;
    let x = f32(i32(vid & 1u) * 4 - 1);
    let y = f32(i32(vid & 2u) * 2 - 1);
    out.pos = vec4<f32>(x, y, 0.0, 1.0);
    out.uv = vec2<f32>((x + 1.0) * 0.5, (1.0 - y) * 0.5);
    return out;
}

fn unpremul(c: vec4<f32>) -> vec4<f32> {
    if (c.a > 1e-6) {
        return vec4<f32>(c.rgb / c.a, c.a);
    }
    return vec4<f32>(0.0, 0.0, 0.0, 0.0);
}

fn premul(c: vec4<f32>) -> vec4<f32> {
    let a = clamp(c.a, 0.0, 1.0);
    return vec4<f32>(c.rgb * a, a);
}

fn sample_src_unpremul(uv: vec2<f32>) -> vec4<f32> {
    return unpremul(textureSample(src_tex, src_sampler, uv));
}

fn rgb_to_cbcr(rgb: vec3<f32>) -> vec2<f32> {
    let v = vec4<f32>(rgb, 1.0);
    return vec2<f32>(dot(v, CB_V4), dot(v, CR_V4));
}

fn chroma_dist(rgb: vec3<f32>, key_cbcr: vec2<f32>) -> f32 {
    return distance(key_cbcr, rgb_to_cbcr(rgb));
}

fn safe_pow(x: f32, e: f32) -> f32 {
    if (x <= 0.0) {
        return 0.0;
    }
    return pow(x, e);
}

fn safe_pow3(v: vec3<f32>, e: f32) -> vec3<f32> {
    let pos = max(v, vec3<f32>(1e-7));
    return select(vec3<f32>(0.0), pow(pos, vec3<f32>(e)), v > vec3<f32>(0.0));
}

fn apply_key_adjust(
    rgba_in: vec4<f32>,
    opacity: f32,
    contrast: f32,
    brightness: f32,
    gamma_exp: f32,
) -> vec4<f32> {
    var rgb = safe_pow3(rgba_in.rgb, gamma_exp);
    rgb = (rgb - vec3<f32>(0.5)) * contrast + vec3<f32>(0.5) + vec3<f32>(brightness);
    rgb = clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0));
    let a = clamp(rgba_in.a * opacity, 0.0, 1.0);
    return vec4<f32>(rgb, a);
}

fn safe_smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let span = edge1 - edge0;
    if (span <= 1e-6) {
        return select(0.0, 1.0, x >= edge0);
    }
    let t = clamp((x - edge0) / span, 0.0, 1.0);
    return t * t * (3.0 - 2.0 * t);
}

fn rec709_to_rec2020(c: vec3<f32>) -> vec3<f32> {
    let m = mat3x3<f32>(
        vec3<f32>(0.6274039, 0.0690973, 0.0163914),
        vec3<f32>(0.3292830, 0.9195404, 0.0880133),
        vec3<f32>(0.0433131, 0.0113623, 0.8955953),
    );
    return m * c;
}

fn rec2020_to_rec709(c: vec3<f32>) -> vec3<f32> {
    let m = mat3x3<f32>(
        vec3<f32>(1.6604910, -0.1245505, -0.0181508),
        vec3<f32>(-0.5876411, 1.1328999, -0.1005789),
        vec3<f32>(-0.0728499, -0.0083494, 1.1187297),
    );
    return m * c;
}

fn linear_to_pq(x: f32) -> f32 {
    let ym = safe_pow(x, PQ_M1);
    let num = PQ_C1 + PQ_C2 * ym;
    let den = 1.0 + PQ_C3 * ym;
    return safe_pow(clamp(num / den, 0.0, 1.0), PQ_M2);
}

fn pq_to_linear(pq: f32) -> f32 {
    let p = safe_pow(clamp(pq, 0.0, 1.0), 1.0 / PQ_M2);
    let num = max(p - PQ_C1, 0.0);
    let den = max(PQ_C2 - PQ_C3 * p, 1e-6);
    return safe_pow(num / den, 1.0 / PQ_M1);
}

// ============================================================================
// 1. Chroma Key (OBS v2: 5-tap Rec.709 CbCr distance + spill suppression)
//    params0 = (key_cb, key_cr, similarity, smoothness)
//    params1 = (spill, opacity, contrast_factor, brightness)
//    params2 = (gamma_exp, 0, 0, 0)
// ============================================================================
@fragment
fn fs_chroma_key(in: VsOut) -> @location(0) vec4<f32> {
    let key_cbcr = u.params0.xy;
    let similarity = u.params0.z;
    let smoothness = u.params0.w;
    let spill = u.params1.x;
    let opacity = u.params1.y;
    let contrast = u.params1.z;
    let brightness = u.params1.w;
    let gamma_exp = u.params2.x;

    let px = u.tex_size.z;
    let py = u.tex_size.w;

    var rgba = sample_src_unpremul(in.uv);
    let s0 = sample_src_unpremul(in.uv + vec2<f32>(-px, -py)).rgb;
    let s1 = sample_src_unpremul(in.uv + vec2<f32>( px, -py)).rgb;
    let s2 = sample_src_unpremul(in.uv + vec2<f32>(-px,  py)).rgb;
    let s3 = sample_src_unpremul(in.uv + vec2<f32>( px,  py)).rgb;

    let dist = (
        chroma_dist(rgba.rgb, key_cbcr) * 2.0 +
        chroma_dist(s0, key_cbcr) +
        chroma_dist(s1, key_cbcr) +
        chroma_dist(s2, key_cbcr) +
        chroma_dist(s3, key_cbcr)
    ) / 6.0;

    let base_mask = dist - similarity;
    let full_mask = safe_pow(clamp(base_mask / max(smoothness, 1e-5), 0.0, 1.0), 1.5);
    rgba.a = rgba.a * full_mask;

    let spill_val = safe_pow(clamp(base_mask / max(spill, 1e-5), 0.0, 1.0), 1.5);
    let desat = dot(rgba.rgb, LUMA_709);
    rgba = vec4<f32>(mix(vec3<f32>(desat), rgba.rgb, spill_val), rgba.a);

    let adjusted = apply_key_adjust(rgba, opacity, contrast, brightness, gamma_exp);
    return premul(adjusted);
}

// ============================================================================
// 2. Color Key (OBS v2: Euclidean nonlinear sRGB distance)
//    params0 = (key_r, key_g, key_b, similarity)
//    params1 = (smoothness, opacity, contrast_factor, brightness)
//    params2 = (gamma_exp, 0, 0, 0)
// ============================================================================
@fragment
fn fs_color_key(in: VsOut) -> @location(0) vec4<f32> {
    let key_rgb = u.params0.xyz;
    let similarity = u.params0.w;
    let smoothness = u.params1.x;
    let opacity = u.params1.y;
    let contrast = u.params1.z;
    let brightness = u.params1.w;
    let gamma_exp = u.params2.x;

    var rgba = sample_src_unpremul(in.uv);
    let color_dist = distance(key_rgb, rgba.rgb);
    let base_mask = color_dist - similarity;
    let full_mask = safe_pow(clamp(base_mask / max(smoothness, 1e-5), 0.0, 1.0), 1.5);
    rgba.a = rgba.a * full_mask;

    let adjusted = apply_key_adjust(rgba, opacity, contrast, brightness, gamma_exp);
    return premul(adjusted);
}

// ============================================================================
// 3. Luma Key (OBS v2: Rec.709 luma smoothstep min/max)
//    params0 = (luma_min, luma_min_smooth, luma_max, luma_max_smooth)
// ============================================================================
@fragment
fn fs_luma_key(in: VsOut) -> @location(0) vec4<f32> {
    let luma_min = u.params0.x;
    let luma_min_smooth = u.params0.y;
    let luma_max = u.params0.z;
    let luma_max_smooth = u.params0.w;

    var rgba = sample_src_unpremul(in.uv);
    let luma = dot(rgba.rgb, LUMA_709);

    var min_alpha = 1.0;
    if (luma_min > 0.0 || luma_min_smooth > 0.0) {
        min_alpha = safe_smoothstep(luma_min, luma_min + luma_min_smooth, luma);
    }

    var max_alpha = 1.0;
    if (luma_max < 1.0 || luma_max_smooth > 0.0) {
        if (luma_max_smooth <= 1e-6) {
            max_alpha = select(0.0, 1.0, luma <= luma_max);
        } else {
            let t = clamp((luma - (luma_max - luma_max_smooth)) / luma_max_smooth, 0.0, 1.0);
            max_alpha = 1.0 - (t * t * (3.0 - 2.0 * t));
        }
    }

    rgba.a = rgba.a * min_alpha * max_alpha;
    return premul(rgba);
}

// ============================================================================
// 4. Color Correction (OBS v2: gamma + precomputed 4x4 color matrix + opacity)
//    params0 = (gamma_exp, opacity, 0, 0)
//    mat_c0..mat_c3 = column-major 4x4 matrix (con * bright * sat * hue * color)
// ============================================================================
@fragment
fn fs_color_correction(in: VsOut) -> @location(0) vec4<f32> {
    let gamma_exp = u.params0.x;
    let opacity = u.params0.y;

    let rgba = sample_src_unpremul(in.uv);
    let rgb_gamma = safe_pow3(rgba.rgb, gamma_exp);
    let color_mat = mat4x4<f32>(u.mat_c0, u.mat_c1, u.mat_c2, u.mat_c3);
    let transformed = color_mat * vec4<f32>(rgb_gamma, 1.0);

    let out_rgb = clamp(transformed.rgb, vec3<f32>(0.0), vec3<f32>(1.0));
    let out_a = clamp(rgba.a * opacity, 0.0, 1.0);
    return premul(vec4<f32>(out_rgb, out_a));
}

// ============================================================================
// 5. Color Grade / 3D LUT (trilinear lookup with domain mapping + amount lerp)
//    params0 = (domain_min.x, domain_min.y, domain_min.z, amount)
//    params1 = (domain_max.x, domain_max.y, domain_max.z, 0)
// ============================================================================
@fragment
fn fs_color_grade_lut(in: VsOut) -> @location(0) vec4<f32> {
    let domain_min = u.params0.xyz;
    let amount = clamp(u.params0.w, 0.0, 1.0);
    let domain_max = u.params1.xyz;

    let rgba = sample_src_unpremul(in.uv);
    let domain_span = max(domain_max - domain_min, vec3<f32>(1e-6));
    let norm_rgb = clamp((rgba.rgb - domain_min) / domain_span, vec3<f32>(0.0), vec3<f32>(1.0));

    let lut_dims = max(vec3<f32>(textureDimensions(lut_tex)), vec3<f32>(2.0));
    let scale = (lut_dims - vec3<f32>(1.0)) / lut_dims;
    let offset = vec3<f32>(0.5) / lut_dims;
    let lut_uvw = norm_rgb * scale + offset;
    let graded_rgb = textureSample(lut_tex, src_sampler, lut_uvw).rgb;

    let out_rgb = mix(rgba.rgb, graded_rgb, amount);
    return premul(vec4<f32>(clamp(out_rgb, vec3<f32>(0.0), vec3<f32>(1.0)), rgba.a));
}

// ============================================================================
// 6. Crop / Pad (UV offset & scale with transparent outside [0, 1])
//    params0 = (offset_u, offset_v, scale_u, scale_v)
// ============================================================================
@fragment
fn fs_crop_pad(in: VsOut) -> @location(0) vec4<f32> {
    let src_uv = in.uv * u.params0.zw + u.params0.xy;
    let sampled = textureSample(src_tex, src_sampler, clamp(src_uv, vec2<f32>(0.0), vec2<f32>(1.0)));
    if (src_uv.x < 0.0 || src_uv.x > 1.0 || src_uv.y < 0.0 || src_uv.y > 1.0) {
        return vec4<f32>(0.0, 0.0, 0.0, 0.0);
    }
    return sampled;
}

// ============================================================================
// 7. Sharpen (OBS v2 3x3 edge-guarded Laplacian unsharp mask)
//    params0 = (sharpness, 0, 0, 0)
// ============================================================================
@fragment
fn fs_sharpen(in: VsOut) -> @location(0) vec4<f32> {
    let sharpness = max(u.params0.x, 0.0);
    let px = u.tex_size.z;
    let py = u.tex_size.w;

    let e = sample_src_unpremul(in.uv);
    let a = sample_src_unpremul(in.uv + vec2<f32>(-px, -py)).rgb;
    let b = sample_src_unpremul(in.uv + vec2<f32>(0.0, -py)).rgb;
    let c = sample_src_unpremul(in.uv + vec2<f32>( px, -py)).rgb;
    let d = sample_src_unpremul(in.uv + vec2<f32>(-px, 0.0)).rgb;
    let f = sample_src_unpremul(in.uv + vec2<f32>( px, 0.0)).rgb;
    let g = sample_src_unpremul(in.uv + vec2<f32>(-px,  py)).rgb;
    let h = sample_src_unpremul(in.uv + vec2<f32>(0.0,  py)).rgb;
    let i = sample_src_unpremul(in.uv + vec2<f32>( px,  py)).rgb;

    let min_cross = min(min(min(b, d), min(f, h)), e.rgb);
    let max_cross = max(max(max(b, d), max(f, h)), e.rgb);
    let min_all = min(min_cross, min(min(a, c), min(g, i)));
    let max_all = max(max_cross, max(max(a, c), max(g, i)));

    // Adaptive edge guard prevents ringing and clipping along high-contrast edges.
    let amp = clamp(
        min(min_all, vec3<f32>(1.0) - max_all) / max(max_all, vec3<f32>(1e-5)),
        vec3<f32>(0.0),
        vec3<f32>(1.0),
    );
    let edge_weight = 0.5 + 0.5 * sqrt(amp);

    let blur = (a + c + g + i) * 0.0625 + (b + d + f + h) * 0.125 + e.rgb * 0.25;
    let laplacian = e.rgb - blur;
    let out_rgb = clamp(e.rgb + laplacian * (sharpness * 4.0) * edge_weight, vec3<f32>(0.0), vec3<f32>(1.0));
    return premul(vec4<f32>(out_rgb, e.a));
}

// ============================================================================
// 8. Scroll (UV offset with optional fract() wrap or border clamp)
//    params0 = (offset_u, offset_v, loop_wrap_flag, 0)
// ============================================================================
@fragment
fn fs_scroll(in: VsOut) -> @location(0) vec4<f32> {
    let raw_uv = in.uv + u.params0.xy;
    let wrapped_uv = fract(raw_uv);
    let clamped_uv = clamp(raw_uv, vec2<f32>(0.0), vec2<f32>(1.0));
    let sample_uv = select(clamped_uv, wrapped_uv, u.params0.z > 0.5);
    return textureSample(src_tex, src_sampler, sample_uv);
}

// ============================================================================
// 9. Image Mask / Blend
//    params0 = (tint_r, tint_g, tint_b, mode)
//      mode: 0 = ColorMask, 1 = AlphaMask, 2 = Multiply, 3 = Add, 4 = Subtract
//    params1 = (tint_a, 0, 0, 0)
// ============================================================================
@fragment
fn fs_mask_blend(in: VsOut) -> @location(0) vec4<f32> {
    let tint_rgb = u.params0.xyz;
    let mode = i32(round(u.params0.w));
    let tint_a = clamp(u.params1.x, 0.0, 1.0);

    let src = sample_src_unpremul(in.uv);
    let aux_raw = textureSample(aux_tex, src_sampler, in.uv);
    let aux = unpremul(aux_raw);

    var out = src;
    if (mode == 0) {
        // ColorMask: scale source alpha by Rec.709 luma of tinted mask image.
        let mask_luma = dot(aux_raw.rgb * tint_rgb, LUMA_709) * tint_a;
        out.a = src.a * clamp(mask_luma, 0.0, 1.0);
    } else if (mode == 1) {
        // AlphaMask: scale source alpha by mask alpha and tint opacity.
        let mask_a = aux.a * tint_a;
        out.a = src.a * clamp(mask_a, 0.0, 1.0);
    } else if (mode == 2) {
        // Multiply: modulate source RGB by tinted aux RGB weighted by aux alpha.
        let factor = aux.a * tint_a;
        let mul_rgb = src.rgb * (aux.rgb * tint_rgb);
        out = vec4<f32>(mix(src.rgb, mul_rgb, factor), src.a);
    } else if (mode == 3) {
        // Add: add tinted aux RGB weighted by aux alpha.
        let factor = aux.a * tint_a;
        let add_rgb = clamp(src.rgb + (aux.rgb * tint_rgb) * factor, vec3<f32>(0.0), vec3<f32>(1.0));
        out = vec4<f32>(add_rgb, src.a);
    } else if (mode == 4) {
        // Subtract: subtract tinted aux RGB weighted by aux alpha.
        let factor = aux.a * tint_a;
        let sub_rgb = clamp(src.rgb - (aux.rgb * tint_rgb) * factor, vec3<f32>(0.0), vec3<f32>(1.0));
        out = vec4<f32>(sub_rgb, src.a);
    }

    return premul(vec4<f32>(clamp(out.rgb, vec3<f32>(0.0), vec3<f32>(1.0)), clamp(out.a, 0.0, 1.0)));
}

// ============================================================================
// 10. HDR Tone Mapping (Reinhard & ITU-R BT.2390 MaxRGB EETF, Rec.709 <-> Rec.2020)
//     params0 = (mode, sdr_white_nits, input_max_nits, output_max_nits)
//       mode: 0 = Reinhard, 1 = MaxRgb (BT.2390 EETF)
// ============================================================================
@fragment
fn fs_hdr_tonemap(in: VsOut) -> @location(0) vec4<f32> {
    let mode = i32(round(u.params0.x));
    let sdr_white = max(u.params0.y, 1.0);
    let in_max = max(u.params0.z, 1.0);
    let out_max = max(u.params0.w, 1.0);

    let rgba = sample_src_unpremul(in.uv);
    let rgb_in = max(rgba.rgb, vec3<f32>(0.0));
    var out_rgb = rgb_in;

    if (mode == 0) {
        // Extended luminance-preserving Reinhard tone mapping.
        let rgb_709 = max(rec2020_to_rec709(rec709_to_rec2020(rgb_in)), vec3<f32>(0.0));
        let luma = dot(rgb_709, LUMA_709);
        let lw = max(in_max / out_max, 1.0);
        if (luma > 1e-6) {
            let l_mapped = (luma * (1.0 + luma / (lw * lw))) / (1.0 + luma);
            out_rgb = rgb_709 * (l_mapped / luma);
        } else {
            out_rgb = vec3<f32>(0.0);
        }
    } else {
        // ITU-R BT.2390 MaxRGB EETF in SMPTE ST 2084 (PQ) perceptual space.
        let c2020 = max(rec709_to_rec2020(rgb_in), vec3<f32>(0.0));
        let max_comp = max(max(c2020.r, c2020.g), c2020.b);
        let max_nits = max_comp * sdr_white;

        if (max_nits > 1e-6) {
            let e_max_in = max(linear_to_pq(in_max / 10000.0), 1e-6);
            let e_max_out = linear_to_pq(out_max / 10000.0);
            let e1 = linear_to_pq(max_nits / 10000.0) / e_max_in;
            let max_lum = e_max_out / e_max_in;
            let ks = 1.5 * max_lum - 0.5;

            var e2 = e1;
            if (max_lum < 1.0 && e1 > ks) {
                let t = clamp((e1 - ks) / max(1.0 - ks, 1e-6), 0.0, 1.0);
                let t2 = t * t;
                let t3 = t2 * t;
                let h00 = 2.0 * t3 - 3.0 * t2 + 1.0;
                let h10 = t3 - 2.0 * t2 + t;
                let h01 = -2.0 * t3 + 3.0 * t2;
                e2 = h00 * ks + h10 * (1.0 - ks) + h01 * max_lum;
            }

            let out_nits = pq_to_linear(e2 * e_max_in) * 10000.0;
            let gain = out_nits / max_nits;
            let mapped_2020 = c2020 * gain * (sdr_white / out_max);
            out_rgb = rec2020_to_rec709(mapped_2020);
        } else {
            out_rgb = vec3<f32>(0.0);
        }
    }

    return premul(vec4<f32>(clamp(out_rgb, vec3<f32>(0.0), vec3<f32>(1.0)), rgba.a));
}
