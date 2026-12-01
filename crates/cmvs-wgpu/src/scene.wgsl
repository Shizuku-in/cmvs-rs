struct Params { v: array<vec4<f32>, 8> }
struct MaskLut { v: array<vec4<f32>, 64> }
@group(0) @binding(0) var<uniform> p: Params;
@group(0) @binding(1) var image: texture_2d<f32>;
@group(0) @binding(2) var mask: texture_2d<f32>;
@group(0) @binding(3) var screen: texture_2d<f32>;
@group(0) @binding(4) var linear_sampler: sampler;
@group(0) @binding(5) var<uniform> mask_lut: MaskLut;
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
    var corners = array<vec2<f32>,4>(inst.corners0.xy,inst.corners0.zw,inst.corners1.xy,inst.corners1.zw);
    let xy = corners[index];
    return Vertex(
        vec4<f32>(xy.x / p.v[0].x * 2.0 - 1.0, 1.0 - xy.y / p.v[0].y * 2.0, 0.0, 1.0),
        inst.src_rect.xy + uv * inst.src_rect.zw,
        inst.src_rect,
        inst.color_flags,
        inst.alpha_filter,
    );
}
fn load(t: texture_2d<f32>, xy: vec2<i32>, wrap: bool) -> vec4<f32> {
    let size=vec2<i32>(textureDimensions(t));
    var at=clamp(xy,vec2<i32>(0),size-1);
    if (wrap) { at=((xy % size)+size) % size; }
    return round(textureLoad(t,at,0)*255.0);
}
fn sample_linear(t: texture_2d<f32>, uv: vec2<f32>, wrap: bool) -> vec4<f32> {
    let q=uv-0.5; let f=fract(q); let xy=vec2<i32>(floor(q));
    return round(mix(mix(load(t,xy,wrap),load(t,xy+vec2<i32>(1,0),wrap),f.x),mix(load(t,xy+vec2<i32>(0,1),wrap),load(t,xy+vec2<i32>(1,1),wrap),f.x),f.y));
}
fn cubic_indices(base: i32, size: i32, lo: i32, hi: i32, wrap: bool) -> vec4<i32> {
    let at = vec4<i32>(base) + vec4<i32>(-1, 0, 1, 2);
    if (wrap) { return ((at % size) + size) % size; }
    return clamp(at, vec4<i32>(lo), vec4<i32>(hi));
}

fn cubic_texel(t: texture_2d<f32>, x: i32, y: i32, opaque: bool) -> vec4<f32> {
    let c = round(textureLoad(t, vec2<i32>(x, y), 0) * 255.0);
    if (opaque) { return vec4<f32>(c.rgb, 255.0); }
    // Both AA (filter_mode == 2.0) and high-res bicubic (3.0) sources are uploaded premultiplied.
    return c;
}

fn cubic_weights(f: f32) -> vec4<f32> {
    let g = 1.0 - f;
    return vec4<f32>(-0.5 * f * g * g, 1.0 + f * f * (1.5 * f - 2.5),
                     1.0 + g * g * (1.5 * g - 2.5), -0.5 * g * f * f);
}

fn sample_bicubic_ar(
    t: texture_2d<f32>,
    uv: vec2<f32>,
    size: vec2<i32>,
    lo: vec2<i32>,
    hi: vec2<i32>,
    wrap: bool,
    opaque: bool,
) -> vec4<f32> {
    let q = uv - 0.5;
    let f = fract(q);
    let base = vec2<i32>(floor(q));
    let x = cubic_indices(base.x, size.x, lo.x, hi.x, wrap);
    let y = cubic_indices(base.y, size.y, lo.y, hi.y, wrap);
    let a = cubic_texel(t, x.y, y.y, opaque);
    let b = cubic_texel(t, x.z, y.y, opaque);
    let c = cubic_texel(t, x.y, y.z, opaque);
    let d = cubic_texel(t, x.z, y.z, opaque);
    let nmin = min(min(a, b), min(c, d));
    let nmax = max(max(a, b), max(c, d));
    // The anti-ringing clamp fixes the result in flat regions, including transparent padding.
    if (all(nmin == nmax)) { return nmin; }

    let wx = cubic_weights(f.x);
    let wy = cubic_weights(f.y);
    let row0 = cubic_texel(t, x.x, y.x, opaque) * wx.x
             + cubic_texel(t, x.y, y.x, opaque) * wx.y
             + cubic_texel(t, x.z, y.x, opaque) * wx.z
             + cubic_texel(t, x.w, y.x, opaque) * wx.w;
    let row1 = cubic_texel(t, x.x, y.y, opaque) * wx.x + a * wx.y + b * wx.z
             + cubic_texel(t, x.w, y.y, opaque) * wx.w;
    let row2 = cubic_texel(t, x.x, y.z, opaque) * wx.x + c * wx.y + d * wx.z
             + cubic_texel(t, x.w, y.z, opaque) * wx.w;
    let row3 = cubic_texel(t, x.x, y.w, opaque) * wx.x
             + cubic_texel(t, x.y, y.w, opaque) * wx.y
             + cubic_texel(t, x.z, y.w, opaque) * wx.z
             + cubic_texel(t, x.w, y.w, opaque) * wx.w;
    return clamp(row0 * wy.x + row1 * wy.y + row2 * wy.z + row3 * wy.w, nmin, nmax);
}
fn sample_linear_filtered(
    t: texture_2d<f32>,
    uv: vec2<f32>,
    size: vec2<i32>,
    lo: vec2<i32>,
    hi: vec2<i32>,
    wrap: bool,
    opaque: bool,
) -> vec4<f32> {
    let at = select(clamp(uv, vec2<f32>(lo) + 0.5, vec2<f32>(hi) + 0.5), uv, wrap);
    let c = textureSampleLevel(t, linear_sampler, at / vec2<f32>(size), 0.0) * 255.0;
    return select(c, vec4<f32>(c.rgb, 255.0), opaque);
}
fn sample_aa(
    t: texture_2d<f32>,
    uv: vec2<f32>,
    du: vec2<f32>,
    dv: vec2<f32>,
    size: vec2<i32>,
    lo: vec2<i32>,
    hi: vec2<i32>,
    wrap: bool,
    opaque: bool,
) -> vec4<f32> {
    let step = max(length(du), length(dv));
    if (step < 0.95) {
        return sample_bicubic_ar(t, uv, size, lo, hi, wrap, opaque);
    }
    if (step <= 1.05) {
        return sample_linear_filtered(t, uv, size, lo, hi, wrap, opaque);
    }
    if (step <= 2.5) {
        let s0 = sample_linear_filtered(t, uv + du * -0.375 + dv * -0.125, size, lo, hi, wrap, opaque);
        let s1 = sample_linear_filtered(t, uv + du * 0.125 + dv * -0.375, size, lo, hi, wrap, opaque);
        let s2 = sample_linear_filtered(t, uv + du * 0.375 + dv * 0.125, size, lo, hi, wrap, opaque);
        let s3 = sample_linear_filtered(t, uv + du * -0.125 + dv * 0.375, size, lo, hi, wrap, opaque);
        return (s0 + s1 + s2 + s3) * 0.25;
    }
    // Mip chains are only bound for whole static images. Keep directional taps
    // for narrow footprints so thin edges retain their detail.
    let area = abs(du.x * dv.y - du.y * dv.x);
    if (textureNumLevels(t) > 1u && area >= 0.5 * step * step) {
        let dim = vec2<f32>(size);
        let c = textureSampleGrad(t, linear_sampler, uv / dim, du / dim, dv / dim) * 255.0;
        return select(c, vec4<f32>(c.rgb, 255.0), opaque);
    }
    var sum = vec4<f32>(0.0);
    for (var yi = 0; yi < 4; yi += 1) {
        let oy = (f32(yi) - 1.5) * 0.25;
        for (var xi = 0; xi < 4; xi += 1) {
            let ox = (f32(xi) - 1.5) * 0.25;
            sum += sample_linear_filtered(t, uv + du * ox + dv * oy, size, lo, hi, wrap, opaque);
        }
    }
    return sum * 0.0625;
}
fn div255(x: f32) -> f32 {
    return floor(x / 255.0 + 0.001);
}
@fragment fn fs(in: Vertex) -> @location(0) vec4<f32> {
    // Compute derivatives in uniform control flow before any conditional discard.
    let du = dpdx(in.uv);
    let dv = dpdy(in.uv);
    let flags=u32(in.color_flags.w);
    let wrap = (flags & 16u) != 0u;
    var texel=vec4<f32>(in.color_flags.xyz,255.0);
    if ((flags & 32u)!=0u) {
        if ((flags & 64u)!=0u) {
            let at=vec2<i32>(floor(in.position.xy)-p.v[2].xy);
            let uv=vec2<i32>(p.v[6].xy)+at.x*vec2<i32>(p.v[6].zw)+at.y*vec2<i32>(p.v[7].xy);
            let xy=vec2<i32>(p.v[1].xy)+(uv >> vec2<u32>(10u));
            if (any(xy < max(vec2<i32>(p.v[1].xy),vec2<i32>(0))) ||
                any(xy >= min(vec2<i32>(p.v[1].zw),vec2<i32>(textureDimensions(image))))) {
                discard;
            }
            texel=load(image,xy,false);
        } else if ((flags & 1u)==0u) {
            texel=load(image,vec2<i32>(floor(in.uv)),false);
        }
        let weight=p.v[5].x;
        var rgb=floor((weight*texel.rgb+(256.0-weight)*p.v[4].xyz)/256.0);
        var alpha=p.v[0].z;
        if (p.v[5].y!=0.0 && texel.a<255.0) {
            alpha=floor(alpha*texel.a/256.0);
        }
        if (p.v[5].z!=0.0) {
            rgb=floor(rgb*alpha/256.0);
            alpha=256.0;
        }
        return vec4<f32>(rgb/255.0,alpha/256.0);
    }
    let filter_mode = in.alpha_filter.y;
    let draw_alpha = in.alpha_filter.x;
    let aa = (flags & 1u) == 0u && filter_mode > 1.5;
    if ((flags & 1u)==0u) {
        if (aa) {
            let size = vec2<i32>(textureDimensions(image));
            let opaque = (flags & 128u) != 0u;
            let r0 = in.src_rect.xy;
            let r1 = in.src_rect.xy + in.src_rect.zw;
            let lo = clamp(vec2<i32>(floor(min(r0, r1))), vec2<i32>(0), size - 1);
            let hi = clamp(vec2<i32>(ceil(max(r0, r1))) - 1, lo, size - 1);
            var pm: vec4<f32>;
            if (filter_mode > 2.5) {
                pm = sample_bicubic_ar(image, in.uv, size, lo, hi, wrap, opaque);
            } else {
                pm = sample_aa(image, in.uv, du, dv, size, lo, hi, wrap, opaque);
            }
            if (opaque) {
                texel = vec4<f32>(clamp(pm.rgb, vec3<f32>(0.0), vec3<f32>(255.0)), 255.0);
            } else if (pm.a > 0.0001) {
                texel = vec4<f32>(clamp(pm.rgb * (255.0 / pm.a), vec3<f32>(0.0), vec3<f32>(255.0)), pm.a);
            } else {
                texel = vec4<f32>(0.0);
            }
        } else if (filter_mode > 0.0) {
            texel = sample_linear(image, in.uv, wrap);
        } else {
            texel = load(image, vec2<i32>(floor(in.uv)), wrap);
        }
    }
    var alpha = select(div255(texel.a * draw_alpha + 127.0), texel.a * draw_alpha / 255.0, aa);
    if ((flags & 4u)!=0u) {
        let scale = vec2<f32>(textureDimensions(mask)) / vec2<f32>(textureDimensions(image));
        let green = u32(load(mask, vec2<i32>(floor(in.uv * scale)), false).g);
        let cov = mask_lut.v[green/4u][green%4u];
        alpha = select(round(alpha * cov), alpha * cov, aa);
    }
    if ((flags & 8u)!=0u) {
        let target_size = select(p.v[0].xy, p.v[5].xy, p.v[5].x > 0.0 && p.v[5].y > 0.0);
        let logical_pos = in.position.xy * (p.v[0].xy / target_size);
        let uv=(logical_pos-0.5)*vec2<f32>(textureDimensions(screen))/p.v[0].xy;
        let sg = sample_linear(screen, uv, false).g;
        alpha = select(div255(alpha * sg + 127.0), alpha * sg / 255.0, aa);
    }
    if ((flags & 2u)!=0u) { texel=vec4<f32>(0.0,0.0,0.0,texel.a); }
    return vec4<f32>(texel.rgb/255.0,alpha/255.0);
}
