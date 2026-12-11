// Client Logs sky: three parallax star layers, an optional domain-warped
// nebula, an optional planet limb, and expanding event pulses. Colours are
// authored for egui's non-sRGB target (values are display values).
struct Sky {
    rect: vec4<f32>,   // left, top, width, height (physical px)
    a: vec4<f32>,      // time, pixels per point, star density, star brightness
    b: vec4<f32>,      // nebula amount, drift, horizon strength, horizon y (px in rect)
    c: vec4<f32>,      // nebula tint rgb, star factor outside the band
    d: vec4<f32>,      // band top, band bottom, band falloff (px in rect), vignette
    base: vec4<f32>,   // background rgb, horizon radius factor
    pulses: array<vec4<f32>, 8>, // x, y (points in rect), age seconds, kind (0 off, 1 error, 2 warning)
};

@group(0) @binding(0) var<uniform> sky: Sky;

@vertex
fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    var corners = array<vec2<f32>, 3>(vec2<f32>(-1.0, -1.0), vec2<f32>(3.0, -1.0), vec2<f32>(-1.0, 3.0));
    return vec4<f32>(corners[i], 0.0, 1.0);
}

fn hash12(p: vec2<f32>) -> f32 {
    var p3 = fract(vec3<f32>(p.x, p.y, p.x) * 0.1031);
    p3 = p3 + dot(p3, p3.yzx + 33.33);
    return fract((p3.x + p3.y) * p3.z);
}

fn hash22(p: vec2<f32>) -> vec2<f32> {
    var p3 = fract(vec3<f32>(p.x, p.y, p.x) * vec3<f32>(0.1031, 0.1030, 0.0973));
    p3 = p3 + dot(p3, p3.yzx + 33.33);
    return fract((p3.xx + p3.yz) * p3.zy);
}

fn noise(p: vec2<f32>) -> f32 {
    let i = floor(p);
    let f = fract(p);
    let u = f * f * (3.0 - 2.0 * f);
    let a = mix(hash12(i), hash12(i + vec2<f32>(1.0, 0.0)), u.x);
    let b = mix(hash12(i + vec2<f32>(0.0, 1.0)), hash12(i + vec2<f32>(1.0, 1.0)), u.x);
    return mix(a, b, u.y);
}

fn fbm(start: vec2<f32>) -> f32 {
    var p = start;
    var value = 0.0;
    var amplitude = 0.5;
    let rotate = mat2x2<f32>(1.6, 1.2, -1.2, 1.6);
    for (var k = 0; k < 5; k = k + 1) {
        value = value + amplitude * noise(p);
        p = rotate * p;
        amplitude = amplitude * 0.5;
    }
    return value;
}

fn stars(pts: vec2<f32>, cell: f32, density: f32, size: f32, t: f32, seed: f32) -> vec3<f32> {
    let g = pts / cell;
    let id = floor(g);
    let f = fract(g);
    if (hash12(id + seed) > density) {
        return vec3<f32>(0.0);
    }
    let pos = 0.2 + 0.6 * hash22(id + seed * 3.7);
    let d = length((f - pos) * cell);
    let s = size * (0.5 + hash12(id + seed + 11.0));
    let speed = 0.25 + 1.2 * hash12(id + seed + 17.0);
    let phase = 6.2831 * hash12(id + seed + 23.0);
    let twinkle = 0.35 + 0.65 * (0.5 + 0.5 * sin(t * speed + phase));
    let core = exp(-(d * d) / (s * s));
    let halo = exp(-d / (s * 2.4)) * 0.10;
    let warm = hash12(id + seed + 31.0);
    let tone = mix(vec3<f32>(0.70, 0.79, 1.0), vec3<f32>(1.0, 0.89, 0.74), warm);
    return tone * (core + halo) * twinkle;
}

@fragment
fn fs(@builtin(position) frag: vec4<f32>) -> @location(0) vec4<f32> {
    let t = sky.a.x;
    let ppp = sky.a.y;
    let local = frag.xy - sky.rect.xy;
    let size = sky.rect.zw;
    let uv = local / size;
    let pts = local / ppp;

    var col = sky.base.xyz * (1.0 - 0.35 * uv.y);

    let nebula = sky.b.x;
    if (nebula > 0.0) {
        let q = pts * 0.0015 + vec2<f32>(t * 0.0035, t * 0.0015);
        let w = vec2<f32>(fbm(q + vec2<f32>(1.7, 9.2)), fbm(q + vec2<f32>(8.3, 2.8)));
        let n = fbm(q * 1.3 + 2.4 * w);
        let dust = smoothstep(0.38, 0.98, n);
        col = col + sky.c.xyz * dust * dust * nebula;
        col = col + vec3<f32>(0.09, 0.05, 0.04) * smoothstep(0.62, 1.0, n) * nebula * w.y;
    }

    let drift = sky.b.y;
    var s = vec3<f32>(0.0);
    s = s + stars(pts + vec2<f32>(t * drift * 0.5, t * drift * 0.12), 17.0, sky.a.z * 0.5, 0.5, t, 1.0) * 0.5;
    s = s + stars(pts + vec2<f32>(t * drift * 1.1, t * drift * 0.25), 41.0, sky.a.z * 0.55, 0.8, t, 7.0) * 0.85;
    s = s + stars(pts + vec2<f32>(t * drift * 2.0, t * drift * 0.45), 113.0, sky.a.z * 0.45, 1.2, t, 13.0) * 1.35;
    var band = 1.0;
    if (sky.d.y > sky.d.x) {
        let fall = max(sky.d.z, 1.0);
        let inside = smoothstep(sky.d.x - fall, sky.d.x, local.y) * (1.0 - smoothstep(sky.d.y, sky.d.y + fall, local.y));
        band = mix(sky.c.w, 1.0, inside);
    }

    let horizon = sky.b.z;
    var occluded = 0.0;
    if (horizon > 0.0) {
        let radius = size.x * sky.base.w;
        let center = vec2<f32>(size.x * 0.5, sky.b.w + radius);
        let dist = length(local - center) - radius;
        let planet = smoothstep(1.5 * ppp, -1.5 * ppp, dist) * horizon;
        occluded = planet;
        let lateral = max(1.0 - pow(abs(uv.x - 0.5) * 1.9, 2.0), 0.0);
        let body = vec3<f32>(0.006, 0.009, 0.016) + vec3<f32>(0.020, 0.040, 0.075) * exp(dist / (60.0 * ppp)) * lateral;
        col = mix(col, body, planet);
        let above = max(dist, 0.0);
        let rim = exp(-above / (7.0 * ppp)) * (1.0 - planet);
        let haze = exp(-above / (70.0 * ppp)) * (1.0 - planet);
        col = col + (vec3<f32>(0.42, 0.62, 1.0) * rim * 0.75 + vec3<f32>(0.16, 0.27, 0.52) * haze * 0.32) * horizon * lateral;
        col = col + vec3<f32>(0.86, 0.93, 1.0) * exp(-abs(dist) / (1.1 * ppp)) * 0.6 * horizon * lateral;
    }
    col = col + s * sky.a.w * band * (1.0 - occluded);

    for (var k = 0; k < 8; k = k + 1) {
        let p = sky.pulses[k];
        if (p.w <= 0.0) {
            continue;
        }
        let d = length(pts - p.xy);
        let radius = p.z * 170.0;
        let ring = exp(-abs(d - radius) / 14.0) * exp(-p.z * 1.9);
        let inner = exp(-d / 34.0) * exp(-p.z * 4.5);
        var tone = vec3<f32>(1.0, 0.36, 0.30);
        if (p.w > 1.5) {
            tone = vec3<f32>(1.0, 0.74, 0.34);
        }
        col = col + tone * (ring * 0.10 + inner * 0.09) * band;
    }

    let vignette = sky.d.w;
    let e = uv * (vec2<f32>(1.0) - uv);
    col = col * mix(1.0, pow(clamp(e.x * e.y * 16.0, 0.0, 1.0), 0.22), vignette);
    return vec4<f32>(col, 1.0);
}
