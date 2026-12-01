// Fast specialized fragment shaders for unmasked, non-wrapped high-res and AA draws.
// Compiled with either `enable f16; alias F = f16;` (when SHADER_F16 is supported)
// or `alias F = f32;` prepended by `Renderer::new_async`.
// All texture coordinates stay in f32/i32; only normalized [0, 1] color math uses `F`.

struct Params { v: array<vec4<f32>, 8> }
@group(0) @binding(0) var<uniform> p: Params;
@group(0) @binding(1) var image: texture_2d<f32>;
@group(0) @binding(4) var linear_sampler: sampler;

struct Instance {
    @location(0) src_rect: vec4<f32>,
    @location(1) corners0: vec4<f32>,
    @location(2) corners1: vec4<f32>,
    @location(3) color_flags: vec4<f32>,
    @location(4) alpha_filter: vec2<f32>,
}

struct Vertex {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) @interpolate(flat) src_rect: vec4<f32>,
    @location(2) @interpolate(flat) color_flags: vec4<f32>,
    @location(3) @interpolate(flat) alpha_filter: vec2<f32>,
}

@vertex fn vs(@builtin(vertex_index) index: u32, inst: Instance) -> Vertex {
    let uv = vec2<f32>(f32(index & 1u), f32(index >> 1u));
    var corners = array<vec2<f32>, 4>(
        inst.corners0.xy,
        inst.corners0.zw,
        inst.corners1.xy,
        inst.corners1.zw,
    );
    let xy = corners[index];
    return Vertex(
        vec4<f32>(xy.x / p.v[0].x * 2.0 - 1.0, 1.0 - xy.y / p.v[0].y * 2.0, 0.0, 1.0),
        inst.src_rect.xy + uv * inst.src_rect.zw,
        inst.src_rect,
        inst.color_flags,
        inst.alpha_filter,
    );
}

fn sample_clamped(uv: vec2<f32>, lo_uv: vec2<f32>, hi_uv: vec2<f32>, inv_dim: vec2<f32>) -> vec4<F> {
    return vec4<F>(textureSampleLevel(image, linear_sampler, clamp(uv, lo_uv, hi_uv) * inv_dim, 0.0));
}

// Exact 12-tap hardware-bilinear Catmull-Rom with 2x2 anti-ringing bounds:
// - 4 center `textureLoad`s give exact `nmin`/`nmax` and an exact zero-cost early-out
//   on uniform regions (`all(nmin == nmax)`).
// - 4 hardware bilinear `textureSampleLevel`s fold the 8 adjacent side texels (`wx1,wx2 >= 0`).
// - 4 outer corner `textureLoad`s keep the exact 4x4 Catmull-Rom footprint so output matches
//   the 16-tap `f32` reference within <= 1 LSB even at worst-case half-texel 1.5x offsets.
fn sample_bicubic_ar_fast(
    uv: vec2<f32>,
    lo: vec2<i32>,
    hi: vec2<i32>,
    lo_uv: vec2<f32>,
    hi_uv: vec2<f32>,
    inv_dim: vec2<f32>,
) -> vec4<F> {
    let q = uv - 0.5;
    let base = vec2<i32>(floor(q));
    let x0 = clamp(base.x, lo.x, hi.x);
    let x1 = clamp(base.x + 1, lo.x, hi.x);
    let y0 = clamp(base.y, lo.y, hi.y);
    let y1 = clamp(base.y + 1, lo.y, hi.y);
    let c00 = vec4<F>(textureLoad(image, vec2<i32>(x0, y0), 0));
    let c10 = vec4<F>(textureLoad(image, vec2<i32>(x1, y0), 0));
    let c01 = vec4<F>(textureLoad(image, vec2<i32>(x0, y1), 0));
    let c11 = vec4<F>(textureLoad(image, vec2<i32>(x1, y1), 0));
    let nmin = min(min(c00, c10), min(c01, c11));
    let nmax = max(max(c00, c10), max(c01, c11));
    if (all(nmin == nmax)) {
        return nmin;
    }

    let f = fract(q);
    let f2 = f * f;
    let f3 = f2 * f;
    let w0 = -0.5 * f3 + f2 - 0.5 * f;
    let w1 = 1.5 * f3 - 2.5 * f2 + 1.0;
    let w2 = -1.5 * f3 + 2.0 * f2 + 0.5 * f;
    let w3 = 0.5 * f3 - 0.5 * f2;

    let sw = w1 + w2;
    let off = w2 / sw;
    let base_f = vec2<f32>(base);

    let xm = clamp(base.x - 1, lo.x, hi.x);
    let xp = clamp(base.x + 2, lo.x, hi.x);
    let ym = clamp(base.y - 1, lo.y, hi.y);
    let yp = clamp(base.y + 2, lo.y, hi.y);

    let top = sample_clamped(vec2<f32>(base_f.x + 0.5 + off.x, base_f.y - 0.5), lo_uv, hi_uv, inv_dim);
    let bot = sample_clamped(vec2<f32>(base_f.x + 0.5 + off.x, base_f.y + 2.5), lo_uv, hi_uv, inv_dim);
    let left = sample_clamped(vec2<f32>(base_f.x - 0.5, base_f.y + 0.5 + off.y), lo_uv, hi_uv, inv_dim);
    let right = sample_clamped(vec2<f32>(base_f.x + 2.5, base_f.y + 0.5 + off.y), lo_uv, hi_uv, inv_dim);

    let tl = vec4<F>(textureLoad(image, vec2<i32>(xm, ym), 0));
    let tr = vec4<F>(textureLoad(image, vec2<i32>(xp, ym), 0));
    let bl = vec4<F>(textureLoad(image, vec2<i32>(xm, yp), 0));
    let br = vec4<F>(textureLoad(image, vec2<i32>(xp, yp), 0));

    let wx0 = F(w0.x);
    let wx1 = F(w1.x);
    let wx2 = F(w2.x);
    let wx3 = F(w3.x);
    let wy0 = F(w0.y);
    let wy1 = F(w1.y);
    let wy2 = F(w2.y);
    let wy3 = F(w3.y);
    let swx = F(sw.x);
    let swy = F(sw.y);

    let row_top = tl * wx0 + top * swx + tr * wx3;
    let row_bot = bl * wx0 + bot * swx + br * wx3;
    let center = (c00 * wx1 + c10 * wx2) * wy1 + (c01 * wx1 + c11 * wx2) * wy2;
    let sum = row_top * wy0 + center + (left * wx0 + right * wx3) * swy + row_bot * wy3;
    return clamp(sum, nmin, nmax);
}

fn sample_aa_fast(
    uv: vec2<f32>,
    du: vec2<f32>,
    dv: vec2<f32>,
    lo: vec2<i32>,
    hi: vec2<i32>,
    lo_uv: vec2<f32>,
    hi_uv: vec2<f32>,
    inv_dim: vec2<f32>,
    probe_alpha: bool,
) -> vec4<F> {
    let step = max(length(du), length(dv));
    if (step < 0.95) {
        if (probe_alpha) {
            let a = textureGather(3u, image, linear_sampler, clamp(uv, lo_uv, hi_uv) * inv_dim);
            if (all(a == vec4<f32>(0.0))) {
                discard;
            }
        }
        return sample_bicubic_ar_fast(uv, lo, hi, lo_uv, hi_uv, inv_dim);
    }
    if (step <= 1.05) {
        return sample_clamped(uv, lo_uv, hi_uv, inv_dim);
    }
    if (step <= 2.5) {
        let s0 = sample_clamped(uv + du * -0.375 + dv * -0.125, lo_uv, hi_uv, inv_dim);
        let s1 = sample_clamped(uv + du * 0.125 + dv * -0.375, lo_uv, hi_uv, inv_dim);
        let s2 = sample_clamped(uv + du * 0.375 + dv * 0.125, lo_uv, hi_uv, inv_dim);
        let s3 = sample_clamped(uv + du * -0.125 + dv * 0.375, lo_uv, hi_uv, inv_dim);
        return (s0 + s1 + s2 + s3) * F(0.25);
    }
    let area = abs(du.x * dv.y - du.y * dv.x);
    if (textureNumLevels(image) > 1u && area >= 0.5 * step * step) {
        return vec4<F>(textureSampleGrad(image, linear_sampler, uv * inv_dim, du * inv_dim, dv * inv_dim));
    }
    var sum = vec4<F>(F(0.0));
    for (var yi = 0; yi < 4; yi += 1) {
        let oy = (f32(yi) - 1.5) * 0.25;
        for (var xi = 0; xi < 4; xi += 1) {
            let ox = (f32(xi) - 1.5) * 0.25;
            sum += sample_clamped(uv + du * ox + dv * oy, lo_uv, hi_uv, inv_dim);
        }
    }
    return sum * F(0.0625);
}

@fragment fn fs_bicubic_opaque(in: Vertex) -> @location(0) vec4<f32> {
    let size = vec2<i32>(textureDimensions(image));
    let r0 = in.src_rect.xy;
    let r1 = in.src_rect.xy + in.src_rect.zw;
    let lo = clamp(vec2<i32>(floor(min(r0, r1))), vec2<i32>(0), size - 1);
    let hi = clamp(vec2<i32>(ceil(max(r0, r1))) - 1, lo, size - 1);
    let lo_uv = vec2<f32>(lo) + 0.5;
    let hi_uv = vec2<f32>(hi) + 0.5;
    let inv_dim = 1.0 / vec2<f32>(size);
    let pm = sample_bicubic_ar_fast(in.uv, lo, hi, lo_uv, hi_uv, inv_dim);
    let black = (u32(in.color_flags.w) & 2u) != 0u;
    let rgb = select(clamp(pm.rgb, vec3<F>(F(0.0)), vec3<F>(F(1.0))), vec3<F>(F(0.0)), black);
    return vec4<f32>(vec3<f32>(rgb), 1.0);
}

@fragment fn fs_bicubic_alpha(in: Vertex) -> @location(0) vec4<f32> {
    let draw_alpha = F(in.alpha_filter.x * (1.0 / 255.0));
    if (draw_alpha <= F(0.0)) {
        discard;
    }
    let size = vec2<i32>(textureDimensions(image));
    let r0 = in.src_rect.xy;
    let r1 = in.src_rect.xy + in.src_rect.zw;
    let lo = clamp(vec2<i32>(floor(min(r0, r1))), vec2<i32>(0), size - 1);
    let hi = clamp(vec2<i32>(ceil(max(r0, r1))) - 1, lo, size - 1);
    let lo_uv = vec2<f32>(lo) + 0.5;
    let hi_uv = vec2<f32>(hi) + 0.5;
    let inv_dim = 1.0 / vec2<f32>(size);
    let flags = u32(in.color_flags.w);
    if ((flags & 256u) == 0u) {
        let a = textureGather(3u, image, linear_sampler, clamp(in.uv, lo_uv, hi_uv) * inv_dim);
        if (all(a == vec4<f32>(0.0))) {
            discard;
        }
    }
    let pm = sample_bicubic_ar_fast(in.uv, lo, hi, lo_uv, hi_uv, inv_dim);
    if (pm.a <= F(0.0005)) {
        discard;
    }
    let black = (flags & 2u) != 0u;
    let rgb = select(
        clamp(pm.rgb * (F(1.0) / pm.a), vec3<F>(F(0.0)), vec3<F>(F(1.0))),
        vec3<F>(F(0.0)),
        black,
    );
    return vec4<f32>(vec3<f32>(rgb), f32(pm.a * draw_alpha));
}

@fragment fn fs_aa_opaque(in: Vertex) -> @location(0) vec4<f32> {
    let du = dpdx(in.uv);
    let dv = dpdy(in.uv);
    let size = vec2<i32>(textureDimensions(image));
    let r0 = in.src_rect.xy;
    let r1 = in.src_rect.xy + in.src_rect.zw;
    let lo = clamp(vec2<i32>(floor(min(r0, r1))), vec2<i32>(0), size - 1);
    let hi = clamp(vec2<i32>(ceil(max(r0, r1))) - 1, lo, size - 1);
    let lo_uv = vec2<f32>(lo) + 0.5;
    let hi_uv = vec2<f32>(hi) + 0.5;
    let inv_dim = 1.0 / vec2<f32>(size);
    let pm = sample_aa_fast(in.uv, du, dv, lo, hi, lo_uv, hi_uv, inv_dim, false);
    let black = (u32(in.color_flags.w) & 2u) != 0u;
    let rgb = select(clamp(pm.rgb, vec3<F>(F(0.0)), vec3<F>(F(1.0))), vec3<F>(F(0.0)), black);
    return vec4<f32>(vec3<f32>(rgb), 1.0);
}

@fragment fn fs_aa_alpha(in: Vertex) -> @location(0) vec4<f32> {
    // Compute derivatives in uniform control flow before any conditional discard.
    let du = dpdx(in.uv);
    let dv = dpdy(in.uv);
    let draw_alpha = F(in.alpha_filter.x * (1.0 / 255.0));
    if (draw_alpha <= F(0.0)) {
        discard;
    }
    let size = vec2<i32>(textureDimensions(image));
    let r0 = in.src_rect.xy;
    let r1 = in.src_rect.xy + in.src_rect.zw;
    let lo = clamp(vec2<i32>(floor(min(r0, r1))), vec2<i32>(0), size - 1);
    let hi = clamp(vec2<i32>(ceil(max(r0, r1))) - 1, lo, size - 1);
    let lo_uv = vec2<f32>(lo) + 0.5;
    let hi_uv = vec2<f32>(hi) + 0.5;
    let inv_dim = 1.0 / vec2<f32>(size);
    let flags = u32(in.color_flags.w);
    let pm = sample_aa_fast(in.uv, du, dv, lo, hi, lo_uv, hi_uv, inv_dim, (flags & 256u) == 0u);
    if (pm.a <= F(0.0005)) {
        discard;
    }
    let black = (flags & 2u) != 0u;
    let rgb = select(
        clamp(pm.rgb * (F(1.0) / pm.a), vec3<F>(F(0.0)), vec3<F>(F(1.0))),
        vec3<F>(F(0.0)),
        black,
    );
    return vec4<f32>(vec3<f32>(rgb), f32(pm.a * draw_alpha));
}
