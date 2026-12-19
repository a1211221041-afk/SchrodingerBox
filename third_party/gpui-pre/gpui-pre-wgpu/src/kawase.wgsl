// Five 16-byte uniform slots, mirrored by Params in kawase.rs.
struct Params {
    source_size: vec2f,
    output_size: vec2f,
    copy_origin: vec2f,
    offset: f32,
    opacity: f32,
    bounds: vec4f,
    corners: vec4f, // clockwise from top left
    downsample: u32,
    composite: u32,
    padding: vec2u,
}

@group(0) @binding(0) var source: texture_2d<f32>;
@group(0) @binding(1) var original: texture_2d<f32>;
@group(0) @binding(2) var linear_sampler: sampler;
@group(0) @binding(3) var<uniform> params: Params;

@vertex
fn vs_main(@builtin(vertex_index) id: u32) -> @builtin(position) vec4f {
    let uv = vec2f(f32((id << 1u) & 2u), f32(id & 2u));
    return vec4f(uv * vec2f(2., -2.) + vec2f(-1., 1.), 0., 1.);
}

fn tap(p: vec2f) -> vec4f {
    // Clamp to initialized texel centers, not the larger pooled allocation.
    let pixel = clamp(p, vec2f(0.5), params.source_size - vec2f(0.5));
    return textureSampleLevel(source, linear_sampler, pixel / vec2f(textureDimensions(source)), 0.);
}

fn rounded_distance(p: vec2f) -> f32 {
    let half_size = params.bounds.zw * 0.5;
    let delta = p - params.bounds.xy - half_size;
    let radii = select(params.corners.xy, params.corners.wz, delta.y >= 0.);
    let radius = select(radii.x, radii.y, delta.x >= 0.);
    let q = abs(delta) - half_size + vec2f(radius);
    return length(max(q, vec2f(0.))) + min(max(q.x, q.y), 0.) - radius;
}

@fragment
fn fs_main(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let local = select(position.xy, position.xy - params.copy_origin, params.composite != 0u);
    let p = local * params.source_size / params.output_size;
    let d = vec2f(params.offset);
    let diagonal = vec2f(d.x, -d.y);
    let corners = tap(p - d) + tap(p + d) + tap(p - diagonal) + tap(p + diagonal);
    if params.downsample != 0u {
        return (4. * tap(p) + corners) / 8.;
    }
    let dx = vec2f(2. * d.x, 0.);
    let dy = vec2f(0., 2. * d.y);
    let axes = tap(p - dx) + tap(p + dx) + tap(p - dy) + tap(p + dy);
    let filtered = (2. * corners + axes) / 12.;
    if params.composite == 0u {
        return filtered;
    }

    // The framebuffer already contains premultiplied RGBA. Replace all
    // channels together, without a second source-over blend at the edges.
    let coverage = clamp(0.5 - rounded_distance(position.xy), 0., 1.);
    return mix(textureLoad(original, vec2i(local), 0), filtered, coverage * params.opacity);
}
