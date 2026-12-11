// The compositor's passes. Every pass draws instanced quads, one per rectangle, in the target's
// pixel space, so the work is proportional to the rectangles, not to the target.
//
// Colour arithmetic is integer arithmetic, reproducing IronRDP's CPU code (`ironrdp-egfx`
// `avc444.rs` and `decode.rs`) exactly: bytes are read with `textureLoad` and recovered with
// `round(v * 255)`, sums are in i32, and results are written as k / 255, which the unorm8 target
// stores as exactly k.

struct Instance {
    // The rectangle to cover, in target pixels: left, top, right, bottom (exclusive).
    @location(0) rect: vec4<u32>,
    // xy: the target's size in pixels. zw: per pass.
    @location(1) info: vec4<u32>,
    // Per pass.
    @location(2) params: vec4<u32>,
};

struct VertexOut {
    @builtin(position) position: vec4<f32>,
    @location(0) @interpolate(flat) rect: vec4<u32>,
    @location(1) @interpolate(flat) info: vec4<u32>,
    @location(2) @interpolate(flat) params: vec4<u32>,
};

@vertex
fn vs_rect(@builtin(vertex_index) index: u32, instance: Instance) -> VertexOut {
    // Two triangles: (top left, top right, bottom right) and (top left, bottom right, bottom left).
    let right = index == 1u || index == 2u || index == 4u;
    let bottom = index == 2u || index == 4u || index == 5u;
    let x = f32(select(instance.rect.x, instance.rect.z, right));
    let y = f32(select(instance.rect.y, instance.rect.w, bottom));
    let size = vec2<f32>(instance.info.xy);
    var out: VertexOut;
    out.position = vec4<f32>(x / size.x * 2.0 - 1.0, 1.0 - y / size.y * 2.0, 0.0, 1.0);
    out.rect = instance.rect;
    out.info = instance.info;
    out.params = instance.params;
    return out;
}

/// The pixel a fragment covers.
fn pixel(position: vec4<f32>) -> vec2<u32> {
    return vec2<u32>(position.xy);
}

fn byte(value: f32) -> i32 {
    return i32(round(value * 255.0));
}

fn to_unorm(value: i32) -> f32 {
    return f32(value) / 255.0;
}

fn clamp_channel(value: i32) -> i32 {
    return clamp(value, 0, 255);
}

/// `yuv_to_rgba` of `ironrdp-egfx` `avc444.rs`: MS-RDPEGFX 3.3.8.3.1, integer coefficients.
fn yuv_to_rgba(y: i32, u: i32, v: i32) -> vec4<f32> {
    let luma = 256 * y;
    let cu = u - 128;
    let cv = v - 128;
    let r = clamp_channel((luma + 403 * cv) >> 8u);
    let g = clamp_channel((luma - 48 * cu - 120 * cv) >> 8u);
    let b = clamp_channel((luma + 475 * cu) >> 8u);
    return vec4<f32>(to_unorm(r), to_unorm(g), to_unorm(b), 1.0);
}

/// `reverse_filter` of `ironrdp-egfx` `avc444.rs`: MS-RDPEGFX 3.3.8.3.2, threshold 30.
fn reverse_filter(average: i32, right: i32, below: i32, diagonal: i32) -> i32 {
    let reversed = clamp_channel(4 * average - right - below - diagonal);
    return select(reversed, average, abs(reversed - average) < 30);
}

// ---------------------------------------------------------------------------------------------
// Pictures: a luma plane and two chroma planes. Planes decoded on the CPU are three R8 textures;
// an NV12 texture binds its RG8 chroma view as both chroma planes, with V in the second channel.
// Which channel holds V is the pass's `info.z`.

@group(0) @binding(0) var picture_y: texture_2d<f32>;
@group(0) @binding(1) var picture_u: texture_2d<f32>;
@group(0) @binding(2) var picture_v: texture_2d<f32>;

fn luma_at(at: vec2<u32>) -> i32 {
    return byte(textureLoad(picture_y, at, 0).r);
}

fn u_at(at: vec2<u32>) -> i32 {
    return byte(textureLoad(picture_u, at, 0).r);
}

fn v_at(at: vec2<u32>, v_channel: u32) -> i32 {
    let texel = textureLoad(picture_v, at, 0);
    return byte(select(texel.r, texel.g, v_channel == 1u));
}

/// A sample of chroma plane `plane` (0: U, 1: V).
fn chroma_at(plane: u32, at: vec2<u32>, v_channel: u32) -> i32 {
    if plane == 0u {
        return u_at(at);
    }
    return v_at(at, v_channel);
}

// One texture read by the other passes, at a binding of its own so the module has no two
// variables at one binding.
@group(0) @binding(3) var source_texture: texture_2d<f32>;

// ---------------------------------------------------------------------------------------------
// Surface passes

// SolidFill: params.xyz is the colour; alpha is opaque as in IronRDP. With the alpha-only write
// mask the same entry point makes a surface opaque before its first alpha update.
@fragment
fn fs_fill(in: VertexOut) -> @location(0) vec4<f32> {
    return vec4<f32>(to_unorm(i32(in.params.x)), to_unorm(i32(in.params.y)), to_unorm(i32(in.params.z)), 1.0);
}

// Alpha codec: the alpha of the rectangle from `source_texture` (R8), whose texel (0, 0) is the
// rectangle's top left corner (info.zw). Drawn with the alpha-only write mask.
@fragment
fn fs_alpha(in: VertexOut) -> @location(0) vec4<f32> {
    let at = pixel(in.position) - in.info.zw;
    return vec4<f32>(0.0, 0.0, 0.0, textureLoad(source_texture, at, 0).r);
}

// AVC420: `Yuv420Frame::region_to_rgba`; picture pixel (x, y) goes to surface pixel
// (x, y) + params.xy. params.xy is zero for updates with region rectangles and the destination's
// top left corner for one without.
@fragment
fn fs_avc420(in: VertexOut) -> @location(0) vec4<f32> {
    let at = pixel(in.position) - in.params.xy;
    let chroma = at / 2u;
    return yuv_to_rgba(luma_at(at), u_at(chroma), v_at(chroma, in.info.z));
}

// ---------------------------------------------------------------------------------------------
// AVC444: a surface's full-resolution picture is one RGBA8 texture, Y in red, U in green, V in
// blue, padded to whole macroblocks (`Yuv444Frame`). The merge passes write into it with write
// masks; `fs_avc444_convert` reads it into the surface.

// Main view, luma (red only), within the luma rectangles the CPU worked out.
@fragment
fn fs_main_luma(in: VertexOut) -> @location(0) vec4<f32> {
    return vec4<f32>(to_unorm(luma_at(pixel(in.position))), 0.0, 0.0, 0.0);
}

// Main view, chroma (green and blue), within the chroma block areas: every 2x2 block takes the
// view's subsampled value, as `apply_main_view` does.
@fragment
fn fs_main_chroma(in: VertexOut) -> @location(0) vec4<f32> {
    let chroma = pixel(in.position) / 2u;
    return vec4<f32>(0.0, to_unorm(u_at(chroma)), to_unorm(v_at(chroma, in.info.z)), 0.0);
}

// Auxiliary view, `Avc444Layout::V1` (`apply_auxiliary_v1`), green and blue. info.z: V channel;
// params.xy: the view's width and height. Samples the layout does not carry keep their value.
@fragment
fn fs_aux_v1(in: VertexOut) -> @location(0) vec4<f32> {
    let at = pixel(in.position);
    let row = at.y;
    let col = at.x;
    let view_width = in.params.x;
    let view_height = in.params.y;
    var u: i32;
    var v: i32;
    if row % 2u == 1u {
        // B4 and B5: U from the auxiliary luma row in the first half of the macroblock row, V
        // from the one eight rows below.
        let u_row = row - row % 16u + (row % 16u) / 2u;
        if u_row + 8u >= view_height || col >= view_width {
            discard;
        }
        u = luma_at(vec2<u32>(col, u_row));
        v = luma_at(vec2<u32>(col, u_row + 8u));
    } else {
        // B6 and B7: odd columns of even rows.
        let chroma_width = (view_width + 1u) / 2u;
        let chroma_height = (view_height + 1u) / 2u;
        if col % 2u == 0u || row / 2u >= chroma_height || col / 2u >= chroma_width {
            discard;
        }
        let chroma = vec2<u32>(col / 2u, row / 2u);
        u = u_at(chroma);
        v = v_at(chroma, in.info.z);
    }
    return vec4<f32>(0.0, to_unorm(u), to_unorm(v), 0.0);
}

// Auxiliary view, `Avc444Layout::V2` (`apply_auxiliary_v2`), green and blue. info.z: V channel;
// params.xy: the view's width and height; params.z: half the view width rounded up to a whole
// macroblock, where V starts in an auxiliary luma row.
@fragment
fn fs_aux_v2(in: VertexOut) -> @location(0) vec4<f32> {
    let at = pixel(in.position);
    let row = at.y;
    let col = at.x;
    let view_width = in.params.x;
    let view_height = in.params.y;
    let half_width = in.params.z;
    let quarter_width = half_width / 2u;
    var u: i32;
    var v: i32;
    if col % 2u == 1u {
        // B4 and B5: odd columns, U on the left half of the auxiliary luma row, V on the right.
        if row >= view_height || half_width + col / 2u >= view_width {
            discard;
        }
        u = luma_at(vec2<u32>(col / 2u, row));
        v = luma_at(vec2<u32>(half_width + col / 2u, row));
    } else {
        // B6 to B9: even columns of odd rows; multiples of four from the auxiliary U plane, the
        // others from the V plane, each with U on the left and V on the right.
        let chroma_width = (view_width + 1u) / 2u;
        let chroma_height = (view_height + 1u) / 2u;
        if row % 2u == 0u || row / 2u >= chroma_height || quarter_width + col / 4u >= chroma_width {
            discard;
        }
        let plane = select(1u, 0u, col % 4u == 0u);
        u = chroma_at(plane, vec2<u32>(col / 4u, row / 2u), in.info.z);
        v = chroma_at(plane, vec2<u32>(quarter_width + col / 4u, row / 2u), in.info.z);
    }
    return vec4<f32>(0.0, to_unorm(u), to_unorm(v), 0.0);
}

// The picture in `source_texture` to RGBA (`Yuv444Frame::to_rgba`): the even-row, even-column chroma
// sample goes through the reverse filter with its block's other three samples.
@fragment
fn fs_avc444_convert(in: VertexOut) -> @location(0) vec4<f32> {
    let at = pixel(in.position);
    let here = textureLoad(source_texture, at, 0);
    var u = byte(here.g);
    var v = byte(here.b);
    if at.x % 2u == 0u && at.y % 2u == 0u {
        // Inside the padded picture: its width and height are even.
        let right = textureLoad(source_texture, at + vec2<u32>(1u, 0u), 0);
        let below = textureLoad(source_texture, at + vec2<u32>(0u, 1u), 0);
        let diagonal = textureLoad(source_texture, at + vec2<u32>(1u, 1u), 0);
        u = reverse_filter(u, byte(right.g), byte(below.g), byte(diagonal.g));
        v = reverse_filter(v, byte(right.b), byte(below.b), byte(diagonal.b));
    }
    return yuv_to_rgba(byte(here.r), u, v);
}

// ---------------------------------------------------------------------------------------------
// Output

// A mapped surface (`source_texture`) into the output, nearest neighbour as IronRDP's
// `copy_scaled_region`: params.xy is the mapping's origin, params.zw its target size, info.zw the
// surface's size. Unscaled, the formula reduces to a plain copy.
@fragment
fn fs_present(in: VertexOut) -> @location(0) vec4<f32> {
    let at = pixel(in.position) - in.params.xy;
    let source_at = at * in.info.zw / in.params.zw;
    return textureLoad(source_texture, source_at, 0);
}

// ---------------------------------------------------------------------------------------------
// Smoothing of coarse areas (`Compositor::set_smoothing`), applied on the way into the output; the
// surfaces keep their pixels. Two passes: horizontal from the surface into the surface's
// `filtered` texture, then vertical from that into the output through the mapping. Both bind the
// pass's input as `source_texture` and the surface's coarse mask (R8, 1 where the latest picture
// was coarse) as `mask_texture`.
//
// A pixel is filtered in a pass when the mask is set at it and at the four pixels on either side
// along the pass, all inside the surface: so its eight taps (-4 to +3) never leave the masked area,
// and a masked area keeps a four-pixel border unfiltered in each direction. Each colour channel of
// a filtered pixel becomes the mean of the eight taps, rounded ((sum + 4) >> 3), when their range
// (largest minus smallest) is below SMOOTH_THRESHOLD, and keeps its value otherwise; alpha keeps
// its value. All in integers on the 8-bit values, so every GPU gives the same bytes.

override SMOOTH_THRESHOLD: i32 = 36;
override SMOOTH_DEBUG: bool = false;

@group(0) @binding(4) var mask_texture: texture_2d<f32>;

fn masked(at: vec2<i32>) -> bool {
    return textureLoad(mask_texture, at, 0).r > 0.5;
}

/// The pass along `step` at `at`, reading `source_texture` and `mask_texture` within `size`.
fn smoothed(at: vec2<i32>, step: vec2<i32>, size: vec2<i32>) -> vec4<f32> {
    let centre = textureLoad(source_texture, at, 0);
    let first = at - 4 * step;
    let last = at + 4 * step;
    if any(first < vec2<i32>(0)) || any(last >= size) {
        return centre;
    }
    for (var k = -4; k <= 4; k++) {
        if !masked(at + k * step) {
            return centre;
        }
    }
    var low = vec3<i32>(255);
    var high = vec3<i32>(0);
    var sum = vec3<i32>(0);
    for (var i = -4; i <= 3; i++) {
        let tap = textureLoad(source_texture, at + i * step, 0);
        let value = vec3<i32>(byte(tap.r), byte(tap.g), byte(tap.b));
        low = min(low, value);
        high = max(high, value);
        sum += value;
    }
    let mean = (sum + vec3<i32>(4)) >> vec3<u32>(3u);
    let kept = vec3<i32>(byte(centre.r), byte(centre.g), byte(centre.b));
    let out = select(kept, mean, high - low < vec3<i32>(SMOOTH_THRESHOLD));
    return vec4<f32>(to_unorm(out.x), to_unorm(out.y), to_unorm(out.z), centre.a);
}

// Horizontal pass, in surface pixels: info.zw is the surface's size.
@fragment
fn fs_smooth_first(in: VertexOut) -> @location(0) vec4<f32> {
    return smoothed(vec2<i32>(pixel(in.position)), vec2<i32>(1, 0), vec2<i32>(in.info.zw));
}

// Vertical pass into the output, with the mapping of `fs_present`. With SMOOTH_DEBUG masked
// pixels are tinted: red halfway to full, green and blue halved.
@fragment
fn fs_smooth_second(in: VertexOut) -> @location(0) vec4<f32> {
    let at = pixel(in.position) - in.params.xy;
    let source_at = vec2<i32>(at * in.info.zw / in.params.zw);
    let colour = smoothed(source_at, vec2<i32>(0, 1), vec2<i32>(in.info.zw));
    if SMOOTH_DEBUG && masked(source_at) {
        let r = (byte(colour.r) + 256) >> 1u;
        let g = byte(colour.g) >> 1u;
        let b = byte(colour.b) >> 1u;
        return vec4<f32>(to_unorm(r), to_unorm(g), to_unorm(b), colour.a);
    }
    return colour;
}
