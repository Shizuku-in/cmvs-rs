@group(0) @binding(0) var source: texture_2d<f32>;

@vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let xy = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    return vec4<f32>(xy * 2.0 - 1.0, 0.0, 1.0);
}

// Area average including the last row/column of odd-sized images.
@fragment fn fs(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let size = textureDimensions(source);
    let dst = max(size / 2u, vec2<u32>(1u));
    let cell = vec2<u32>(pos.xy);
    let start = cell * size;
    let end = start + size;
    var sum = vec4<f32>(0.0);
    for (var y = start.y / dst.y; y * dst.y < end.y; y++) {
        let wy = min(end.y, (y + 1u) * dst.y) - max(start.y, y * dst.y);
        for (var x = start.x / dst.x; x * dst.x < end.x; x++) {
            let wx = min(end.x, (x + 1u) * dst.x) - max(start.x, x * dst.x);
            sum += textureLoad(source, vec2<u32>(x, y), 0) * (f32(wx) * f32(wy));
        }
    }
    return sum / (f32(size.x) * f32(size.y));
}
