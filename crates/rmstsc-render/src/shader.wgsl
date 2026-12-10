// Draws the desktop texture over the whole viewport with one full-screen triangle.

struct VertexOut {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> VertexOut {
    // Vertices (0,0), (2,0), (0,2) in uv space cover the unit square; the rest is clipped.
    let uv = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    var out: VertexOut;
    out.position = vec4<f32>(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
    out.uv = uv;
    return out;
}

@group(0) @binding(0) var desktop: texture_2d<f32>;
@group(0) @binding(1) var desktop_sampler: sampler;
struct Params {
    // The part of the desktop to show, in texture coordinates: xy = origin, zw = size.
    source: vec4<f32>,
    // x: how much to darken the picture (0 = not at all), behind the reconnect card.
    dim: vec4<f32>,
};
@group(0) @binding(2) var<uniform> params: Params;

@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    let uv = params.source.xy + in.uv * params.source.zw;
    // The desktop's fourth byte is padding (IronRDP's 0x00RRGGBB), not alpha.
    let rgb = textureSample(desktop, desktop_sampler, uv).rgb * (1.0 - params.dim.x);
    return vec4<f32>(rgb, 1.0);
}
