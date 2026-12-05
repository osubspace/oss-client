// Batched sprite renderer: textured, tinted quads in physical pixel coordinates.

struct Globals {
    screen: vec2<f32>,
    camera: vec2<f32>,
    scale: f32,
    time: f32,
    _pad: vec2<f32>,
};

@group(0) @binding(0) var<uniform> globals: Globals;
@group(1) @binding(0) var tex: texture_2d<f32>;
@group(1) @binding(1) var samp: sampler;

// One sprite, drawn as an instance of two triangles: `rect` and `uv` are its
// left, top, right and bottom edges, on the screen and in the texture.
struct VsIn {
    @builtin(vertex_index) corner: u32,
    @location(0) rect: vec4<f32>,
    @location(1) uv: vec4<f32>,
    @location(2) color: vec4<f32>,
};

struct VsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
};

@vertex
fn vs_main(v: VsIn) -> VsOut {
    var out: VsOut;
    // The six corners in the order the two triangles take them: top left, top
    // right, bottom left; top right, bottom right, bottom left.
    let right = v.corner == 1u || v.corner == 3u || v.corner == 4u;
    let bottom = v.corner == 2u || v.corner == 4u || v.corner == 5u;
    let pos = vec2<f32>(select(v.rect.x, v.rect.z, right), select(v.rect.y, v.rect.w, bottom));
    let ndc = pos / globals.screen * 2.0 - vec2<f32>(1.0, 1.0);
    out.clip = vec4<f32>(ndc.x, -ndc.y, 0.0, 1.0);
    out.uv = vec2<f32>(select(v.uv.x, v.uv.z, right), select(v.uv.y, v.uv.w, bottom));
    out.color = v.color;
    return out;
}

// Every sprite here is nearest-neighbour pixel art, so what the fragment wants
// is one texel, not a filtered sample. `textureSample` asks the rasteriser for
// a filtered read whatever the sampler's filter modes say, and on a software
// adapter that read costs about forty times a direct fetch: measured on WARP at
// 43 ns a textured pixel against 2.6 ns, which was three quarters of the frame.
// `fs_sampled` below is the same shader through the sampler, kept so the two can
// be compared on any machine (`OSS_GFX_SAMPLE=sample`); on a real GPU they cost
// the same and produce the same pixels.
@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let size = vec2<f32>(textureDimensions(tex, 0));
    let texel = vec2<i32>(clamp(in.uv * size, vec2<f32>(0.0), size - 1.0));
    let c = textureLoad(tex, texel, 0) * in.color;
    if (c.a <= 0.0) {
        discard;
    }
    return c;
}

@fragment
fn fs_sampled(in: VsOut) -> @location(0) vec4<f32> {
    let c = textureSample(tex, samp, in.uv) * in.color;
    if (c.a <= 0.0) {
        discard;
    }
    return c;
}

// Starfield: two parallax layers of single-pixel stars, generated from a hash of the
// layer-space pixel so it is stable, infinite and costs no textures.

@vertex
fn vs_fullscreen(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let x = f32((i << 1u) & 2u) * 2.0 - 1.0;
    let y = f32(i & 2u) * 2.0 - 1.0;
    return vec4<f32>(x, y, 0.0, 1.0);
}

fn hash(x: i32, y: i32, layer: u32) -> u32 {
    var h = bitcast<u32>(x) * 0x8da6b343u ^ bitcast<u32>(y) * 0xd8163841u ^ layer * 0xcb1ab31fu;
    h = h ^ (h >> 16u);
    h = h * 0x7feb352du;
    h = h ^ (h >> 15u);
    h = h * 0x846ca68bu;
    h = h ^ (h >> 16u);
    return h;
}

// `screen_px` is this pixel counted from the centre pixel, the same centre the
// map is drawn around. The layer moves under it in whole screen pixels, as the
// map does, rather than a whole game pixel (two screen pixels at scale 2) at a
// time; at scale 1 that is the same thing.
//
// A star is one of the layer's game pixels, drawn as a square of `floor(scale)`
// screen pixels at the first whole screen pixel of that game pixel. At a whole
// scale that is the game pixel exactly. At a middle one such as 1.5, game
// pixels alternate one and two screen pixels wide, and a star drawn as its game
// pixel would change size as it scrolled -- a twinkle; the fixed square
// cannot, and it always fits inside its own game pixel.
fn star(screen_px: vec2<f32>, speed: f32, layer: u32) -> bool {
    let s = globals.scale;
    let l = screen_px + floor(globals.camera * speed * s);
    let p = floor(l / s);
    // About 100 stars per 1024x1024 pixels per layer.
    if (hash(i32(p.x), i32(p.y), layer) % 10486u != 0u) {
        return false;
    }
    let d = l - ceil(p * s);
    let size = max(floor(s), 1.0);
    return d.x < size && d.y < size;
}

@fragment
fn fs_stars(@builtin(position) frag: vec4<f32>) -> @location(0) vec4<f32> {
    let screen_px = floor(frag.xy) - floor(globals.screen * 0.5);
    if (star(screen_px, 0.5, 0u)) {
        let v = 184.0 / 255.0;
        return vec4<f32>(v, v, v, 1.0);
    }
    if (star(screen_px, 0.25, 1u)) {
        let v = 96.0 / 255.0;
        return vec4<f32>(v, v, v, 1.0);
    }
    return vec4<f32>(0.0, 0.0, 0.0, 1.0);
}
