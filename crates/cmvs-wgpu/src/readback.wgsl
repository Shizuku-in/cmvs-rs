@group(0) @binding(0) var source: texture_2d<f32>;
@group(0) @binding(1) var<uniform> dst_size: vec4<u32>;

@vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let xy = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    return vec4<f32>(xy * 2.0 - 1.0, 0.0, 1.0);
}

// Exact premultiplied box-area downsample from `source` to `dst_size.xy`,
// matching CPU `downsample_area_rows` (including fractional scales and transparent texels).
@fragment fn fs(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let src = textureDimensions(source);
    let dst = dst_size.xy;
    let cell = vec2<u32>(pos.xy);
    let start = cell * src;
    let end = start + src;
    var rgb = vec3<f32>(0.0);
    var alpha = 0.0;
    for (var y = start.y / dst.y; y * dst.y < end.y; y++) {
        let wy = min(end.y, (y + 1u) * dst.y) - max(start.y, y * dst.y);
        for (var x = start.x / dst.x; x * dst.x < end.x; x++) {
            let wx = min(end.x, (x + 1u) * dst.x) - max(start.x, x * dst.x);
            let w = f32(wx) * f32(wy);
            let px = textureLoad(source, vec2<u32>(x, y), 0);
            rgb += px.rgb * (px.a * w);
            alpha += px.a * w;
        }
    }
    let total = f32(src.x) * f32(src.y);
    let out_a = clamp(alpha / total, 0.0, 1.0);
    if out_a < 0.5 / 255.0 {
        return vec4<f32>(0.0);
    }
    let out_rgb = clamp(rgb / alpha, vec3<f32>(0.0), vec3<f32>(1.0));
    return vec4<f32>(out_rgb, out_a);
}
