use block;
use color;
use gaussian;
use intersect;
use math;
use noise;
use occlusion;
use uniforms;
use vertex;

@group(0) @binding(1) var<storage> LINE_VERTEX: array<vec4<f32>>;
@group(0) @binding(4) var<storage> LINE_MATERIAL: array<u32>;
@group(0) @binding(5) var<storage> LINE_SETTINGS: array<LineSettings>;
@group(0) @binding(6) var<uniform> TRANSFORM: mat4x4<f32>;
@group(0) @binding(7) var<storage> LINE_SCALAR: array<f32>;
@group(0) @binding(8) var COLORMAP: texture_3d<f32>;
@group(0) @binding(9) var DENSITY: texture_3d<f32>;
@group(0) @binding(10) var SAMPLER: sampler;
@group(0) @binding(11) var COUNT: texture_3d<u32>;
// 13..16 intentionally free (removed line occlusion volumes).
@group(0) @binding(17) var<storage> OFFSET: array<u32>;
@group(0) @binding(18) var<storage> INDEX: array<u32>;

@group(1) @binding(0) var<uniform> ENVIRONMENT: Environment;
@group(1) @binding(1) var BLUE_NOISE: texture_3d<f32>;

// The shared octahedral radiance cascade (same probe grid the volume tracer
// samples). No HDRI group: the cascade already integrates the environment.
@group(2) @binding(0) var RADIANCE: texture_3d<f32>;
@group(2) @binding(1) var GAUSSIAN: texture_3d<f32>;
@group(2) @binding(2) var VMM_SAMPLER: sampler;
@group(2) @binding(7) var<uniform> CASCADE_OPTS: CascadeOpts;

@group(3) @binding(0) var<uniform> TRACTOGRAPHY: Tractography;
@group(3) @binding(1) var LAYER_COLOR: texture_storage_2d_array<rgba16float, write>;
@group(3) @binding(2) var LAYER_DEPTH: texture_storage_2d_array<r32float, write>;

// Fibre crossings composited exactly, front to back; one stochastically kept
// crossing past them stands in for the rest.
const LAYERS: u32 = 4u;
// The representative depth is the crossing where the transmittance first drops
// below this, as in the volume tracer.
const DEPTH_TRANSMITTANCE: f32 = 0.7;

var<private> DIM: f32;
var<private> DIM_INV: f32;
var<private> RADIUS: f32;
// The ray's view direction in world space, where the lobes live.
var<private> VIEW: vec3<f32>;
// Per-pixel [0, 1) for the stochastic opacity test, see `is_kept`.
var<private> COIN: f32;
var<private> PIXEL: vec2<u32>;
var<private> RAY_LENGTH: f32;
// The crossings so far: count, transmittance, premultiplied colour and
// representative near→far depth.
var<private> LAYER: u32;
var<private> TRANSMITTANCE: f32;
var<private> COLOR: vec3<f32>;
var<private> DEPTH: f32;
// The last crossing's segment and distance, to merge a fibre's joints.
var<private> PREVIOUS: u32;
var<private> PREVIOUS_T: f32;
// Voxel index entries hold the segment and, in the top bits, its hash class.
const SEGMENT_MASK: u32 = 0x0FFFFFFFu;
// Each crossing's position and segment, shaded after the march.
var<private> HITS: array<vec4<f32>, LAYERS + 1u>;

struct Hit {
    distance: f32,
    index: u32,
    position: vec3<f32>,
}

struct Fragment {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>
}

struct FragmentOut {
    // Premultiplied, un-tone-mapped radiance of the crossings.
    @location(0) color: vec4<f32>,
    // Near→far fraction of the representative crossing; 1.0 on a miss.
    @location(1) depth: f32,
}

@vertex
fn vertex(@builtin(vertex_index) index: u32) -> Fragment {
    let uv = vec2<f32>(
        select(-1.0, 1.0, bool(index & 1)),
        select(-1.0, 1.0, bool(index & 2))
    );

    return Fragment(vec4<f32>(uv, 0.0, 1.0), uv);
}

@fragment
fn fragment(fragment: Fragment) -> FragmentOut {
    DIM = f32(TRACTOGRAPHY.volume);
    DIM_INV = 1.0 / DIM;
    RADIUS = TRACTOGRAPHY.radius * DIM_INV;
    PIXEL = vec2<u32>(fragment.position.xy);
    COIN = noise(PIXEL, 2u).x;
    LAYER = 0u;
    TRANSMITTANCE = 1.0;
    COLOR = vec3<f32>(0.0);
    DEPTH = 1.0;
    PREVIOUS = U32_MAX;

    // View space: an imprecise `w` only slides a point along its own ray.
    let near = unproject(vec3<f32>(fragment.uv, 0.0));
    let far = unproject(vec3<f32>(fragment.uv, 1.0));

    let camera = TRANSFORM * ENVIRONMENT.camera.transform;
    let origin = (camera * vec4<f32>(near, 1.0)).xyz;
    let segment = (camera * vec4<f32>(far - near, 0.0)).xyz;

    RAY_LENGTH = max(length(segment), 1e-6);
    VIEW = -normalize((ENVIRONMENT.camera.transform * vec4<f32>(far - near, 0.0)).xyz);

    raymarch(origin, segment / RAY_LENGTH);
    composite();

    if (LAYER < LAYERS + 1u) { textureStore(LAYER_DEPTH, PIXEL, LAYER, vec4<f32>(2.0)); }

    return FragmentOut(vec4<f32>(COLOR, 1.0 - TRANSMITTANCE), DEPTH);
}

// Records a crossing; true once nothing behind it shows.
fn add_layer(hit: Hit) -> bool {
    let s = clamp(hit.distance / RAY_LENGTH, 0.0, 1.0);
    textureStore(LAYER_DEPTH, PIXEL, LAYER, vec4<f32>(s));
    HITS[LAYER] = vec4<f32>(hit.position, bitcast<f32>(hit.index));

    if (TRANSMITTANCE >= DEPTH_TRANSMITTANCE) { DEPTH = s; }
    TRANSMITTANCE *= 1.0 - layer_alpha(LAYER);
    LAYER++;

    return TRANSMITTANCE <= 0.0;
}

fn layer_alpha(layer: u32) -> f32 {
    return select(min(TRACTOGRAPHY.alpha, 1.0), 1.0, layer >= LAYERS);
}

// Shaded after the march so neighbouring pixels shade together.
fn composite() {
    var transmittance = 1.0;

    for (var k = 0u; k < LAYER; k++) {
        let hit = HITS[k];
        let color = shade(Hit(0.0, bitcast<u32>(hit.w), hit.xyz));
        let alpha = layer_alpha(k);

        textureStore(LAYER_COLOR, PIXEL, k, vec4<f32>(color, alpha));
        COLOR += transmittance * alpha * color;
        transmittance *= 1.0 - alpha;
    }
}

// Stochastic opacity past the exact layers: a fibre is kept with probability
// `alpha`, so the nearest kept hit averages to sorted front-to-back
// compositing. One coin per fibre (not per segment) avoids double counting
// where capsules overlap; rotating the pixel's noise by the fibre's hash
// (packed in `w`) keeps its dither blue.
fn is_kept(w: f32) -> bool {
    if (TRACTOGRAPHY.alpha >= 1.0) { return true; }

    let offset = (f32(unpack_hash(w)) + 0.5) / 256.0;
    return fract(COIN + offset) < TRACTOGRAPHY.alpha;
}

// The hash classes `is_kept` can keep: a cyclic range of y classes from x.
// Kept hashes h satisfy h + 0.5 in [256 (1 - COIN), 256 (1 - COIN + alpha))
// modulo 256; a hash of slack on either end guards against rounding.
fn kept_classes() -> vec2<u32> {
    let start = 256.0 * (1.0 - COIN) - 1.5;
    let end = start + 256.0 * TRACTOGRAPHY.alpha + 2.0;
    let first = i32(floor(start)) >> 4u;
    let last = i32(floor(end)) >> 4u;
    return vec2<u32>(u32(first) & 15u, u32(min(last - first + 1, 16)));
}

// The first of the voxel's segments whose class is at least `key`, else 0.
fn first_class(offset: u32, count: u32, key: u32) -> u32 {
    var low = 0u;
    var high = count;

    while (low < high) {
        let middle = (low + high) / 2u;
        if (INDEX[offset + middle] >> 28u < key) { low = middle + 1u; } else { high = middle; }
    }

    return select(low, 0u, low == count);
}

fn raymarch(origin: vec3<f32>, direction: vec3<f32>) {
    let delta = select(1.0 / direction, vec3<f32>(1E10), abs(direction) < vec3<f32>(1E-5));
    let boundary = select(vec3<u32>(0), vec3<u32>(1), direction >= vec3<f32>(0.0));

    let tMinBounds = (vec3<f32>(0.0) - origin) * delta;
    let tMaxBounds = (vec3<f32>(1.0) - origin) * delta;

    let t_min = maximum(min(tMinBounds, tMaxBounds)) + 1E-5;
    let t_max = minimum(max(tMinBounds, tMaxBounds)) - 1E-5;

    if (t_min >= t_max || t_max < 0.0) { return; }

    var t = max(t_min, 0.0);
    var mip = textureNumLevels(DENSITY) - 1;
    var position = origin + direction * t;
    var voxel = vec3<u32>(floor(position * DIM));

    while (t < t_max) {
        // Get the current voxel at the current mip level
        let voxel_at_mip = voxel >> vec3<u32>(mip);

        // Traverse down level if mip is occupied
        if (textureLoad(DENSITY, voxel_at_mip, i32(mip)).x > 0.0) {
            if (mip == 0) { break; }
            else { mip--; }

            continue;
        }

        // Get the next voxel boundary, given current mip level
        let next = (voxel_at_mip + boundary) << vec3<u32>(mip);

        // Get minimum distance till next voxel boundaries
        let d = abs((vec3<f32>(next) * DIM_INV - position) * delta);

        // Get axis of smallest distance
        let axis = select(select(2u, 1u, d.y < d.z), 0u, d.x < min(d.y, d.z));

        // Get Increment
        let increment = max(d[axis], 1E-5);

        // Increment Ray Position
        t += increment;
        position += direction * increment;
        voxel = vec3<u32>(floor(position * DIM));
        voxel[axis] = next[axis] + boundary[axis] - 1;
    }

    while (t < t_max) {
        // Get the next voxel boundary
        let next = voxel + boundary;

        // Get minimum distance till next voxel boundaries
        let d = abs((vec3<f32>(next) * DIM_INV - position) * delta);

        // Get axis of smallest distance
        let axis = select(select(2u, 1u, d.y < d.z), 0u, d.x < min(d.y, d.z));

        // Get Increment
        let increment = max(d[axis], 1E-5);

        if (visit(voxel, position - 0.5, direction, increment, t + increment)) { return; }

        // Increment Ray Position
        t += increment;
        position += direction * increment;
        voxel[axis] = next[axis] + boundary[axis] - 1;
    }
}

// The crossings inside `voxel`, nearest first; true once nothing behind shows.
// Intersects from the voxel entry, not the ray origin: the origin can be far
// away (narrow fov, orthographic), which wrecks the capsule quadratic. A
// crossing entered in an earlier voxel lies behind the entry and is skipped.
// Each scan sorts the four nearest crossings past `after` in registers.
fn visit(voxel: vec3<u32>, position: vec3<f32>, direction: vec3<f32>, increment: f32, distance: f32) -> bool {
    let count = textureLoad(COUNT, voxel, 0).x;
    if (count == 0) { return false; }

    let offset = OFFSET[block_index(voxel, textureDimensions(DENSITY))] - count;
    let base = distance - increment;
    var after = -1.0;

    while (after < increment) {
        // Past the exact layers only the nearest kept crossing matters.
        if (LAYER >= LAYERS && TRACTOGRAPHY.alpha < 1.0) {
            let kept = nearest_kept(offset, count, position, direction, increment, after);
            if (kept.x >= increment) { return false; }

            let index = bitcast<u32>(kept.y);
            let t = base + kept.x;
            if (!is_joint(index, t) && add_layer(Hit(t, index, position + direction * kept.x))) { return true; }

            after = kept.x;
            continue;
        }

        var nearest = vec4<f32>(increment);
        var segments = vec4<u32>(U32_MAX);

        for (var i = 0u; i < count; i++) {
            let segment = INDEX[offset + i] & SEGMENT_MASK;
            let v0 = LINE_VERTEX[segment];
            let local = capsule_intersection(position, direction, v0.xyz, LINE_VERTEX[segment + 1].xyz, RADIUS);

            if (local >= 0.0 && local > after && local < nearest.w) {
                let farther = nearest > vec4<f32>(local);
                let shifted = vec4<bool>(false, farther.xyz);
                nearest = select(nearest, select(vec4<f32>(local), vec4<f32>(nearest.x, nearest.xyz), shifted), farther);
                segments = select(segments, select(vec4<u32>(segment), vec4<u32>(segments.x, segments.xyz), shifted), farther);
            }
        }

        for (var k = 0u; k < 4u; k++) {
            let index = segments[k];
            if (index == U32_MAX) { return false; }
            if (LAYER >= LAYERS && !is_kept(LINE_VERTEX[index].w)) { continue; }

            let t = base + nearest[k];
            if (!is_joint(index, t) && add_layer(Hit(t, index, position + direction * nearest[k]))) { return true; }
        }

        after = nearest.w;
    }

    return false;
}

// A fibre's consecutive capsules overlap at the joints: one crossing. Records
// the crossing either way.
fn is_joint(index: u32, t: f32) -> bool {
    let joint = (index + 1u == PREVIOUS || PREVIOUS + 1u == index) && t - PREVIOUS_T < 2.0 * RADIUS;
    PREVIOUS = index;
    PREVIOUS_T = t;
    return joint;
}

// The nearest kept crossing past `after` (distance, segment bits); reads only
// the kept hash classes, from the first.
fn nearest_kept(offset: u32, count: u32, position: vec3<f32>, direction: vec3<f32>, increment: f32, after: f32) -> vec2<f32> {
    let kept = kept_classes();
    let first = first_class(offset, count, kept.x);
    var nearest = increment;
    var index = 0u;

    for (var j = 0u; j < count; j++) {
        let i = select(first + j, first + j - count, first + j >= count);
        let entry = INDEX[offset + i];
        if ((((entry >> 28u) - kept.x) & 15u) >= kept.y) { break; }

        let segment = entry & SEGMENT_MASK;
        let v0 = LINE_VERTEX[segment];
        if (!is_kept(v0.w)) { continue; }

        let local = capsule_intersection(position, direction, v0.xyz, LINE_VERTEX[segment + 1].xyz, RADIUS);
        if (local >= 0.0 && local > after && local < nearest) {
            nearest = local;
            index = segment;
        }
    }

    return vec2<f32>(nearest, bitcast<f32>(index));
}

fn maximum(v: vec3<f32>) -> f32 {
    return max(max(v.x, v.y), v.z);
}

fn minimum(v: vec3<f32>) -> f32 {
    return min(min(v.x, v.y), v.z);
}

fn unproject(v: vec3<f32>) -> vec3<f32> {
    let t = ENVIRONMENT.camera.projection_inverse * vec4<f32>(v, 1.0);
    return t.xyz / t.w;
}

fn shade(hit: Hit) -> vec3<f32> {
    let v0 = unpack_vertex(LINE_VERTEX[hit.index + 0]);
    let v1 = unpack_vertex(LINE_VERTEX[hit.index + 1]);

    let v0s = LINE_SCALAR[hit.index + 0];
    let v1s = LINE_SCALAR[hit.index + 1];

    let settings = LINE_SETTINGS[LINE_MATERIAL[hit.index]];
    let position = hit.position;

    let delta = v1.xyz - v0.xyz;
    let pa = position - v0.xyz;
    let height = saturate(dot(pa, delta) / dot(delta, delta));

    let is_start = all(v0.clip == vec3<f32>());
    let is_end = all(v1.clip == vec3<f32>());

    let delta_norm = normalize(delta);
    let tangent = normalize(mix(
        select(v0.clip, delta_norm, is_start),
        select(v1.clip, delta_norm, is_end),
        height
    ));

    let normal = normalize((pa - height * delta) / RADIUS);

    let use_original_normal = (is_start && height == 0.0) || (is_end && height == 1.0);
    let normal_smooth = select(orthonormalize(normal, tangent), normal, use_original_normal);

    // Albedo: tangent RGB / fixed bundle color / scalar colormap. The old
    // Lambert + occlusion term is gone -- lighting is the shared VMM Disney
    // BRDF below.
    let tangent_color = tangent2rgb(abs(tangent));
    let line_color = unpack4x8unorm(settings.color);

    let scalar_sample = u32(mix(v0s, v1s, height) * 255.0);
    let scalar_color = textureLoad(COLORMAP, vec3<u32>(scalar_sample, settings.colormap, 0u), 0).rgb;

    let has_scalar_color = line_color.a == 1.0;
    let has_line_color = !has_scalar_color && line_color.a > 0.4;
    let has_tangent_color = !has_line_color && !has_scalar_color;

    let albedo =
        f32(has_line_color) * line_color.rgb +
        f32(has_scalar_color) * scalar_color +
        f32(has_tangent_color) * tangent_color;

    // `position` is centered volume space ([-0.5, 0.5]); the probe grid is [0, 1].
    let probe_p = clamp(position + 0.5, vec3<f32>(0.0), vec3<f32>(1.0));
    // The tube normal lives in volume space; normals map to world by the
    // transpose of the world → volume transform.
    let world_normal = normalize(transpose(linear_part(TRANSFORM)) * normal_smooth);

    let roughness = clamp(TRACTOGRAPHY.line_roughness, 0.04, 1.0);
    let f0 = vec3<f32>(0.16 * TRACTOGRAPHY.line_specular * TRACTOGRAPHY.line_specular);

    let radiance = sample_outgoing_radiance_surface(
        RADIANCE, GAUSSIAN, VMM_SAMPLER,
        probe_p, world_normal, VIEW, albedo, roughness, f0,
        TRACTOGRAPHY.ambient_light, TRACTOGRAPHY.direct_light,
        CASCADE_OPTS.vmm_size
    );

    return radiance;
}
