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
// Linear, for the one filtered read `fs_sharp_one` makes at a texel edge.
@group(1) @binding(2) var lin: sampler;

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

// The read through the sampler, for comparing costs. Same pixels as `fs_main`
// for every quad it draws: the quads drawn at a middle scale go through
// `fs_sharp` whichever of these two is chosen.
@fragment
fn fs_sampled(in: VsOut) -> @location(0) vec4<f32> {
    let c = textureSample(tex, samp, in.uv) * in.color;
    if (c.a <= 0.0) {
        discard;
    }
    return c;
}

// Quads drawn at a middle scale: a sprite stretched to a number of screen
// pixels that is not a whole multiple of its texels, such as a 16-pixel tile
// drawn 24 pixels wide at scale 1.5.
//
// Nearest sampling gives such a texel either one screen pixel or two, so a
// stripe one texel wide comes out alternately thin and thick and text looks
// ragged. Here each screen pixel is the average of the texels it covers,
// weighted by how much of it each covers: a texel is then always exactly 1.5
// pixels of light wide, and the only pixel that blends is the one a texel edge
// passes through. A pixel wholly inside one texel is that texel.
//
// There are two ways to read it, `fs_sharp` and `fs_sharp_one`, which give the
// same picture to within one step of eight-bit colour; `sharp_fs` in `mod.rs`
// says which runs where.
//
// The quad's own rectangle and texture region come through unchanged to every
// pixel, so the scale is that quad's own, and no read ever strays outside its
// region into a neighbour in the atlas.

struct VsSharpOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) color: vec4<f32>,
    @location(1) @interpolate(flat, either) rect: vec4<f32>,
    @location(2) @interpolate(flat, either) uv: vec4<f32>,
};

@vertex
fn vs_sharp(v: VsIn) -> VsSharpOut {
    var out: VsSharpOut;
    let right = v.corner == 1u || v.corner == 3u || v.corner == 4u;
    let bottom = v.corner == 2u || v.corner == 4u || v.corner == 5u;
    let pos = vec2<f32>(select(v.rect.x, v.rect.z, right), select(v.rect.y, v.rect.w, bottom));
    let ndc = pos / globals.screen * 2.0 - vec2<f32>(1.0, 1.0);
    out.clip = vec4<f32>(ndc.x, -ndc.y, 0.0, 1.0);
    out.color = v.color;
    out.rect = v.rect;
    out.uv = v.uv;
    return out;
}

fn premul(c: vec4<f32>) -> vec4<f32> {
    return vec4<f32>(c.rgb * c.a, c.a);
}

// Where one pixel of a middle-scale quad sits against its texels.
struct Sharp {
    // The texel the pixel's centre is in, clamped to the region.
    a: vec2<i32>,
    // The share of the pixel that lies in the next texel over, signed
    // towards it: 0 for a pixel wholly inside its texel.
    e: vec2<f32>,
    // The region's first and last texels.
    first: vec2<i32>,
    last: vec2<i32>,
    size: vec2<f32>,
};

fn sharp_at(in: VsSharpOut) -> Sharp {
    let size = vec2<f32>(textureDimensions(tex, 0));
    // The region in whole texels: its first, and one past its last.
    let lo = round(in.uv.xy * size);
    let hi = round(in.uv.zw * size);
    let texels = hi - lo;
    let span = in.rect.zw - in.rect.xy;
    // Screen pixels to a texel along each axis.
    let k = abs(span / texels);
    // This pixel's centre in texels, and where it sits in its texel: -0.5 at
    // the texel's left (or top) edge, 0 at its middle, 0.5 at its right.
    let p = lo + (in.clip.xy - in.rect.xy) / span * texels;
    let cell = floor(p);
    let d = p - cell - 0.5;
    // A pixel whose centre is within `r` of its texel's middle lies wholly
    // inside the texel. Beyond that, `e` is the share of the pixel that lies
    // in the next texel over. Along an axis drawn at one pixel to the texel or
    // fewer, `r` is the whole texel, so nothing blends there: a quad that is
    // only being shrunk keeps the nearest read.
    let r = select(0.5 - 0.5 / k, vec2<f32>(0.5), k <= vec2<f32>(1.0));
    var out: Sharp;
    out.e = (d - clamp(d, -r, r)) * k;
    out.first = vec2<i32>(lo);
    out.last = vec2<i32>(hi) - vec2<i32>(1);
    out.a = clamp(vec2<i32>(cell), out.first, out.last);
    out.size = size;
    return out;
}

fn finish(c: vec4<f32>, color: vec4<f32>) -> vec4<f32> {
    let t = c * color;
    if (t.a <= 0.0) {
        discard;
    }
    return t;
}

// A direct read inside a texel and four at an edge, mixed here: the cheaper
// form on a software adapter (see `sharp_fs` in `mod.rs`).
@fragment
fn fs_sharp(in: VsSharpOut) -> @location(0) vec4<f32> {
    let s = sharp_at(in);
    var c: vec4<f32>;
    if (s.e.x == 0.0 && s.e.y == 0.0) {
        c = textureLoad(tex, s.a, 0);
    } else {
        let b = clamp(s.a + vec2<i32>(sign(s.e)), s.first, s.last);
        let w = abs(s.e);
        // Mixed with their colours weighted by their opacity, so a clear
        // texel, whatever colour it holds, adds no colour at an edge, only
        // clearness: no dark fringe round a sprite.
        let m = premul(textureLoad(tex, s.a, 0)) * (1.0 - w.x) * (1.0 - w.y)
            + premul(textureLoad(tex, vec2<i32>(b.x, s.a.y), 0)) * w.x * (1.0 - w.y)
            + premul(textureLoad(tex, vec2<i32>(s.a.x, b.y), 0)) * (1.0 - w.x) * w.y
            + premul(textureLoad(tex, b, 0)) * w.x * w.y;
        c = vec4<f32>(m.rgb / max(m.a, 1e-6), m.a);
    }
    return finish(c, in.color);
}

// The same mix from one filtered read: the sample point is moved to `e` past
// the texel's middle, so the card's linear filter weighs the two texels on
// each axis exactly as above, and it is held half a texel inside the region
// so nothing outside it is weighed at all. Every clear texel is stored black
// (see `clear_is_black`), so the filtered colour is already the colours
// weighted by opacity for every texel that is either clear or opaque, which
// is all keyed art; dividing by the filtered opacity gives the same colour
// as `fs_sharp`, with no dark fringe. It would not for a texel only partly
// clear, whose colour this division would brighten by its own clearness,
// inside it as well as at its edges: an image with its own transparency can
// hold such texels, and the renderer sends every quad of such a texture to
// `fs_sharp` instead (`GpuTexture::partly_clear`).
fn one_read(s: Sharp) -> vec4<f32> {
    let q = clamp(
        vec2<f32>(s.a) + 0.5 + s.e,
        vec2<f32>(s.first) + 0.5,
        vec2<f32>(s.last) + 0.5,
    );
    let f = textureSampleLevel(tex, lin, q / s.size, 0.0);
    return vec4<f32>(f.rgb / max(f.a, 1e-6), f.a);
}

@fragment
fn fs_sharp_one(in: VsSharpOut) -> @location(0) vec4<f32> {
    return finish(one_read(sharp_at(in)), in.color);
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
