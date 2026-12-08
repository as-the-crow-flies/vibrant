// The temporal half of Iglesias-Guitian et al. 2022: filter the input (§6),
// reproject last frame's feature and per-pixel linear models, update the
// feature (eq. 12), then the models by weighted recursive least squares
// (eqs. 8–14).
use color;
use model;
use params;

@group(0) @binding(0) var<uniform> PARAMS: Params;
@group(0) @binding(1) var SCENE: texture_2d<f32>;
@group(0) @binding(2) var LINE_DEPTH: texture_2d<f32>;
@group(0) @binding(3) var MOTION_DEPTH: texture_2d<f32>;

// Last frame: feature (z, depth fraction), models, inverse covariances.
@group(1) @binding(0) var FEATURE_PREV: texture_2d<f32>;
@group(1) @binding(1) var MODEL_R_PREV: texture_2d<f32>;
@group(1) @binding(2) var MODEL_G_PREV: texture_2d<f32>;
@group(1) @binding(3) var MODEL_B_PREV: texture_2d<f32>;
@group(1) @binding(4) var COVARIANCE_0_PREV: texture_2d<f32>;
@group(1) @binding(5) var COVARIANCE_1_PREV: texture_2d<f32>;
@group(1) @binding(6) var COVARIANCE_2_PREV: texture_2d<f32>;

@group(2) @binding(0) var FEATURE: texture_storage_2d<rgba16float, write>;
@group(2) @binding(1) var MODEL_R: texture_storage_2d<rgba16float, write>;
@group(2) @binding(2) var MODEL_G: texture_storage_2d<rgba16float, write>;
@group(2) @binding(3) var MODEL_B: texture_storage_2d<rgba16float, write>;
@group(2) @binding(4) var COVARIANCE_0: texture_storage_2d<rgba32float, write>;
@group(2) @binding(5) var COVARIANCE_1: texture_storage_2d<rgba32float, write>;
@group(2) @binding(6) var COVARIANCE_2: texture_storage_2d<rgba32float, write>;

// RLS forgetting factor λ.
const FORGETTING: f32 = 0.998;
// wRLS bandwidth h (eq. 13).
const BANDWIDTH: f32 = 0.75;
const EPSILON: f32 = 1e-3;
// Share of the history's brightness the clamp may remove before the model is
// dropped.
const STALE: f32 = 0.5;
// A fresh model's inverse covariance δ·I; its trace also caps P's, against
// wind-up where the feature stops varying.
const PRIOR: f32 = 1.0;
// Reprojection accepts a history tap whose depth would move this pixel's
// reprojection by at most this many pixels: any depth while still.
const TOLERANCE: f32 = 1.0;
// When the scene's shape changed, a tap whose depth moved more than this many
// pixel footprints shows another point: a slice moving through the volume.
const CHANGE_TOLERANCE: f32 = 4.0;

const GROUP: i32 = 8;
// The scene around the workgroup, 2 pixels wide, and the filtered input
// around it, 1 pixel wide, for the neighbourhood clamp.
const SCENE_TILE: i32 = GROUP + 4;
const FILTERED_TILE: i32 = GROUP + 2;
var<workgroup> SCENE_CACHE: array<vec3<f32>, SCENE_TILE * SCENE_TILE>;
var<workgroup> LINE_CACHE: array<f32, SCENE_TILE * SCENE_TILE>;
var<workgroup> FILTERED_CACHE: array<vec3<f32>, FILTERED_TILE * FILTERED_TILE>;

@compute
@workgroup_size(8, 8)
fn main(
    @builtin(global_invocation_id) id: vec3<u32>,
    @builtin(workgroup_id) group: vec3<u32>,
    @builtin(local_invocation_index) local: u32,
) {
    let size = textureDimensions(SCENE);
    filter_tile(vec2<i32>(group.xy) * GROUP, size, i32(local));

    if (any(id.xy >= size)) { return; }

    let pixel = vec2<i32>(id.xy);

    let line = textureLoad(LINE_DEPTH, pixel, 0).r;
    let volume = textureLoad(MOTION_DEPTH, pixel, 0).r;
    let s = select(min(line, volume), select(volume, line, line < 1.0), PARAMS.overlay != 0u);

    let ndc = pixel_ndc(pixel);
    let point = view_point(ndc, s);

    var history = History();
    if (PARAMS.reset == 0u) { history = reproject(ndc, s, point, size); }

    // The feature (eq. 12) as a moving average over the pixel's history
    // length (Martschinke et al. 2019): a = 1 − 1/length.
    var length = 1.0;
    if (history.valid) { length = min(history.length + 1.0, PARAMS.history_cap); }

    let input = filtered(pixel - vec2<i32>(group.xy) * GROUP);

    var z = input;
    // A history the clamp has to pull far is stale, and so is its model.
    var stale = false;
    if (history.valid) {
        var previous = history.feature;
        if (PARAMS.samples == 0u) {
            let bounds = neighbourhood(pixel - vec2<i32>(group.xy) * GROUP);
            let clamped = clamp(previous, bounds[0], bounds[1]);
            stale = brightness(abs(previous - clamped)) > STALE * brightness(previous) + EPSILON;
            previous = clamped;
        }
        z = mix(previous, input, 1.0 / length);
    }

    var model = Model(vec4<f32>(0.0, 1.0, 0.0, 0.0), vec4<f32>(0.0, 0.0, 1.0, 0.0), vec4<f32>(0.0, 0.0, 0.0, 1.0));
    var covariance = PRIOR * mat4x4<f32>(
        vec4<f32>(1.0, 0.0, 0.0, 0.0),
        vec4<f32>(0.0, 1.0, 0.0, 0.0),
        vec4<f32>(0.0, 0.0, 1.0, 0.0),
        vec4<f32>(0.0, 0.0, 0.0, 1.0),
    );

    if (history.valid && !stale) {
        model = Model(
            textureLoad(MODEL_R_PREV, history.texel, 0),
            textureLoad(MODEL_G_PREV, history.texel, 0),
            textureLoad(MODEL_B_PREV, history.texel, 0),
        );
        covariance = load_covariance(history.texel);
    }

    // Down-weight samples far from the stable feature (eq. 13).
    let d3 = abs(input - z) / (max(min(input, z), vec3<f32>(0.0)) + EPSILON);
    let d = (d3.x + d3.y + d3.z) / 3.0;
    let weight = max(exp(-d * d / (BANDWIDTH * BANDWIDTH)), 1e-4);

    let p = predictor(z);
    let pP = covariance * p;
    let q = pP / (FORGETTING / weight + dot(p, pP));
    let error = input - predict(model, p);

    // A still view feeds a constant feature, along which the fit drifts.
    if (PARAMS.samples == 0u) {
        model.r += q * error.x;
        model.g += q * error.y;
        model.b += q * error.z;
        covariance = (covariance - mat4x4<f32>(q * pP.x, q * pP.y, q * pP.z, q * pP.w)) * (1.0 / FORGETTING);
    }

    let trace = covariance[0].x + covariance[1].y + covariance[2].z + covariance[3].w;
    if (trace > 4.0 * PRIOR) { covariance *= 4.0 * PRIOR / trace; }

    textureStore(FEATURE, pixel, vec4<f32>(z, s));
    textureStore(MODEL_R, pixel, model.r);
    textureStore(MODEL_G, pixel, model.g);
    textureStore(MODEL_B, pixel, model.b);
    store_covariance(pixel, covariance, length, point.z);
}

struct History {
    valid: bool,
    // Bilinear feature over the taps that pass the depth test.
    feature: vec3<f32>,
    // The tap with the largest weight, whose model is reused.
    texel: vec2<i32>,
    length: f32,
}

fn reproject(ndc: vec2<f32>, s: f32, point: vec3<f32>, size: vec2<u32>) -> History {
    let viewport = PARAMS.viewport;
    let previous_point = (PARAMS.previous_view * PARAMS.transform * vec4<f32>(point, 1.0)).xyz;
    let previous = previous_pixel(point);
    if (previous.x < -1e29) { return History(); }

    // Pixels the reprojection moves per unit of view depth: the parallax.
    let ray = normalize(view_point(ndc, 1.0) - view_point(ndc, 0.0));
    let parallax = distance(previous_pixel(point + ray), previous) / abs(ray.z);
    var tolerance = TOLERANCE / max(parallax, 1e-6);
    if (PARAMS.reshaped != 0u) {
        let footprint = distance(view_point(ndc + vec2<f32>(2.0 / viewport.z, 0.0), s), point);
        tolerance = min(tolerance, CHANGE_TOLERANCE * footprint);
    }

    let base = vec2<i32>(floor(previous - 0.5));
    let f = previous - 0.5 - floor(previous - 0.5);
    let lo = vec2<i32>(viewport.xy);
    let hi = min(vec2<i32>(viewport.xy + viewport.zw), vec2<i32>(size)) - 1;

    var result = History();
    var total = 0.0;
    var best = 0.0;
    var passed = 0u;
    var low = vec3<f32>(1e30);
    var high = vec3<f32>(-1e30);

    for (var k = 0; k < 4; k++) {
        let offset = vec2<i32>(k & 1, k >> 1u);
        let texel = base + offset;
        if (any(texel < lo) || any(texel > hi)) { continue; }

        let w = select(1.0 - f.x, f.x, offset.x == 1) * select(1.0 - f.y, f.y, offset.y == 1);
        let depth = textureLoad(COVARIANCE_2_PREV, texel, 0).w;
        if (abs(depth - previous_point.z) > tolerance) { continue; }

        let feature = textureLoad(FEATURE_PREV, texel, 0).rgb;
        result.feature += w * feature;
        total += w;
        passed += 1u;
        low = min(low, feature);
        high = max(high, feature);

        if (w > best) {
            best = w;
            result.texel = texel;
        }
    }

    if (total < 1e-3) { return History(); }

    result.feature /= total;
    // Bilinear softens the history a little every frame; on one surface,
    // Catmull-Rom keeps it sharp, clamped to the 2×2 taps against ringing.
    if (passed == 4u) {
        result.feature = clamp(catmull_rom(base, f, lo, hi), low, high);
    }
    result.valid = true;
    result.length = textureLoad(COVARIANCE_2_PREV, result.texel, 0).z;
    return result;
}

// The history feature at `base + f` through a 4×4 Catmull-Rom filter without
// its corners (Karis 2014).
fn catmull_rom(base: vec2<i32>, f: vec2<f32>, lo: vec2<i32>, hi: vec2<i32>) -> vec3<f32> {
    let wx = catmull_rom_weights(f.x);
    let wy = catmull_rom_weights(f.y);
    var sum = vec3<f32>(0.0);
    var total = 0.0;

    for (var y = 0; y < 4; y++) {
        for (var x = 0; x < 4; x++) {
            if ((x == 0 || x == 3) && (y == 0 || y == 3)) { continue; }
            let w = wx[x] * wy[y];
            let texel = clamp(base + vec2<i32>(x - 1, y - 1), lo, hi);
            sum += w * textureLoad(FEATURE_PREV, texel, 0).rgb;
            total += w;
        }
    }

    return sum / total;
}

fn catmull_rom_weights(t: f32) -> vec4<f32> {
    return vec4<f32>(
        t * (-0.5 + t * (1.0 - 0.5 * t)),
        1.0 + t * t * (-2.5 + 1.5 * t),
        t * (0.5 + t * (2.0 - 1.5 * t)),
        t * t * (-0.5 + 0.5 * t),
    );
}

// Loads the scene around the workgroup at `corner`, then filters it with a
// 3×3 binomial, close to a Gaussian of σ ≈ 0.7 px: the pixel reconstruction
// filter in front of the denoiser (§6), kept to the centre's line surface.
// Clamped to the edges like the reads.
fn filter_tile(corner: vec2<i32>, size: vec2<u32>, local: i32) {
    let last = vec2<i32>(size) - 1;
    let scene = corner - 2;

    for (var i = local; i < SCENE_TILE * SCENE_TILE; i += GROUP * GROUP) {
        let texel = clamp(scene + vec2<i32>(i % SCENE_TILE, i / SCENE_TILE), vec2<i32>(0), last);
        SCENE_CACHE[i] = textureLoad(SCENE, texel, 0).rgb;
        LINE_CACHE[i] = textureLoad(LINE_DEPTH, texel, 0).r;
    }

    workgroupBarrier();

    for (var i = local; i < FILTERED_TILE * FILTERED_TILE; i += GROUP * GROUP) {
        let center = clamp(corner - 1 + vec2<i32>(i % FILTERED_TILE, i / FILTERED_TILE), vec2<i32>(0), last);
        let line = LINE_CACHE[(center.y - scene.y) * SCENE_TILE + center.x - scene.x];
        var sum = vec3<f32>(0.0);
        var total = 0.0;

        for (var y = -1; y <= 1; y++) {
            for (var x = -1; x <= 1; x++) {
                let tap = clamp(center + vec2<i32>(x, y), vec2<i32>(0), last) - scene;
                let k = tap.y * SCENE_TILE + tap.x;
                if (!same_line(line, LINE_CACHE[k])) { continue; }

                let weight = (0.5 - 0.25 * f32(abs(x))) * (0.5 - 0.25 * f32(abs(y)));
                sum += weight * SCENE_CACHE[k];
                total += weight;
            }
        }

        FILTERED_CACHE[i] = sum / total;
    }

    workgroupBarrier();
}

// The filtered input at `local` in the workgroup.
fn filtered(local: vec2<i32>) -> vec3<f32> {
    let tile = local + 1;
    return FILTERED_CACHE[tile.y * FILTERED_TILE + tile.x];
}

// The min and max of the filtered input around `local` in the workgroup, to
// clamp stale history to (Karis 2014).
fn neighbourhood(local: vec2<i32>) -> array<vec3<f32>, 2> {
    var lo = vec3<f32>(1e30);
    var hi = vec3<f32>(-1e30);

    for (var y = -1; y <= 1; y++) {
        for (var x = -1; x <= 1; x++) {
            let c = filtered(local + vec2<i32>(x, y));
            lo = min(lo, c);
            hi = max(hi, c);
        }
    }

    return array<vec3<f32>, 2>(lo, hi);
}

// Where a current view-space point was in last frame's pixels.
fn previous_pixel(point: vec3<f32>) -> vec2<f32> {
    let clip = PARAMS.previous_projection * (PARAMS.previous_view * (PARAMS.transform * vec4<f32>(point, 1.0)));
    if (clip.w <= 0.0) { return vec2<f32>(-1e30); }
    let ndc = clip.xy / clip.w;
    return PARAMS.viewport.xy + vec2<f32>(ndc.x + 1.0, 1.0 - ndc.y) * 0.5 * PARAMS.viewport.zw;
}

fn pixel_ndc(pixel: vec2<i32>) -> vec2<f32> {
    let uv = (vec2<f32>(pixel) + 0.5 - PARAMS.viewport.xy) / PARAMS.viewport.zw;
    return vec2<f32>(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0);
}

// The view-space point at depth fraction `s` along the pixel's ray.
fn view_point(ndc: vec2<f32>, s: f32) -> vec3<f32> {
    return mix(unproject(vec3<f32>(ndc, 0.0)), unproject(vec3<f32>(ndc, 1.0)), s);
}

fn unproject(v: vec3<f32>) -> vec3<f32> {
    let t = PARAMS.projection_inverse * vec4<f32>(v, 1.0);
    return t.xyz / t.w;
}

// The symmetric P in 10 values: (00 01 02 03), (11 12 13 22), (23 33), with
// the feature's history length after them.
fn load_covariance(texel: vec2<i32>) -> mat4x4<f32> {
    let a = textureLoad(COVARIANCE_0_PREV, texel, 0);
    let b = textureLoad(COVARIANCE_1_PREV, texel, 0);
    let c = textureLoad(COVARIANCE_2_PREV, texel, 0);

    return mat4x4<f32>(
        vec4<f32>(a.x, a.y, a.z, a.w),
        vec4<f32>(a.y, b.x, b.y, b.z),
        vec4<f32>(a.z, b.y, b.w, c.x),
        vec4<f32>(a.w, b.z, c.x, c.y),
    );
}

// The spare slot holds the view depth, in f32 for the reprojection test.
fn store_covariance(pixel: vec2<i32>, m: mat4x4<f32>, length: f32, depth: f32) {
    textureStore(COVARIANCE_0, pixel, m[0]);
    textureStore(COVARIANCE_1, pixel, vec4<f32>(m[1].y, m[1].z, m[1].w, m[2].z));
    textureStore(COVARIANCE_2, pixel, vec4<f32>(m[2].w, m[3].w, length, depth));
}
