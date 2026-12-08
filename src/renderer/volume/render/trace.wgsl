// The volume march: spectral tracking picks SLOTS collisions per ray for
// shade.wgsl and composites the line tracer's layers between them.
use medium;
use rgb9e5;

@group(3) @binding(8) var LAYER_COLOR: texture_2d_array<f32>;
@group(3) @binding(9) var LAYER_DEPTH: texture_2d_array<f32>;
// Per slot: the collision's `t` and its rgb9e5 weight.
@group(3) @binding(10) var HITS: texture_storage_2d_array<rg32uint, write>;

@vertex
fn vertex(@builtin(vertex_index) index: u32) -> Fragment {
    return quad(index);
}

// `depth` is the near→far fraction of the pixel's representative point, for
// reprojection: where the transmittance first drops below DEPTH_TRANSMITTANCE
// (Martschinke et al. 2019), else the most opaque tentative collision.
struct Traced {
    @location(0) color: vec4<f32>,
    @location(1) depth: f32,
}

// Deeper thresholds lag the history behind soft surfaces.
const DEPTH_TRANSMITTANCE: f32 = 0.7;

@fragment
fn fragment(fragment: Fragment) -> Traced {
    let ray = camera_ray(fragment);
    let origin = ray.origin;
    let direction = ray.direction;
    let pixel = ray.pixel;

    // Clipping to the crop box keeps the empty-space skip from marching it.
    let crop = CLASSIFY.crop;
    let hit = intersectAABB(origin, direction, max(0.5 + crop.min.xyz, vec3<f32>(0.0)), min(0.5 + crop.max.xyz, vec3<f32>(1.0)));

    let line_s = textureLoad(LINE_DEPTH, pixel, 0).r;

    // The line crossings, composited between this trace's samples. Both
    // tracers share the camera ray and volume TRANSFORM, so a crossing at
    // near→far fraction `s` lies at `t = s * length(far - near)` here.
    var lines = Lines(pixel, ray.length, 0u, INFINITY, 1.0, vec3<f32>(0.0));
    if (line_s < 1.0) { lines.t = layer_t(lines); }

    if (hit.x > hit.y) {
        for (var k = 0u; k < SLOTS; k++) { textureStore(HITS, pixel, k, vec4<u32>(0u)); }
        pass_lines(&lines, INFINITY, vec3<f32>(1.0));
        return Traced(vec4<f32>(lines.color, 1.0 - lines.transmittance), line_s);
    }

    let entry = max(hit.x, 0.0);
    let exit = hit.y;

    // Both estimators share the tentative collisions: a collision estimator
    // weighs each by the transmittance before it, and weighted reservoirs pick
    // SLOTS of them to shade; ratio tracking estimates the transmittance behind
    // alpha.
    var transmittance = vec3<f32>(1.0);
    var total = 0.0;
    var picked: array<f32, SLOTS>;
    var picked_weight: array<vec3<f32>, SLOTS>;

    var tracker = begin_tracking(origin, direction, entry, exit);

    var depth = exit;
    var found = false;
    var largest_drop = 0.0;

    // One draw per tentative collision: the optical depth to it carries across
    // block boundaries, so the first collision takes the pixel's blue noise.
    var i = 0u;
    var u = flight_noise(pixel, 2u, i);
    tracker.depth = -log(1.0 - u.x);

    // Measured fastest: flat for the cascade, nested when traced.
    while (tracking(tracker)) {
        if (TRACED) {
            if (!next_collision(&tracker)) { break; }
        } else if (!advance(&tracker)) {
            continue;
        }

        pass_lines(&lines, tracker.t, transmittance);
        if (lines.transmittance <= 0.0) { break; }

        let majorant = tracker.majorant;
        let uv = origin + direction * tracker.t;
        let classified = classify(uv);
        let material = to_material(classified);
        let fictitious = max(majorant - material.extinction, vec3<f32>(0.0));

        let weight = transmittance * lines.transmittance * material.extinction / majorant;
        let w = average(weight);

        if (w > 0.0) {
            total += w;
            for (var k = 0u; k < SLOTS; k++) {
                if (fract(u.y + f32(k) / f32(SLOTS)) * total < w) {
                    picked[k] = tracker.t;
                    picked_weight[k] = weight / w;
                }
            }
        }

        let before = max(transmittance.x, max(transmittance.y, transmittance.z));
        transmittance *= fictitious / majorant;
        let largest = max(transmittance.x, max(transmittance.y, transmittance.z));

        if (!found) {
            if (largest < DEPTH_TRANSMITTANCE) {
                depth = tracker.t;
                found = true;
            } else if (before - largest > largest_drop) {
                depth = tracker.t;
                largest_drop = before - largest;
            }
        }

        // Russian roulette ends ratio tracking once little light gets through.
        if (largest < ROULETTE) {
            let survival = largest / ROULETTE;
            transmittance = select(vec3<f32>(0.0), transmittance / survival, u.z < survival);
        }

        if (all(transmittance == vec3<f32>(0.0))) { break; }

        i++;
        u = flight_noise(pixel, 2u, i);
        tracker.depth = -log(1.0 - u.x);
    }

    // Shaded by shade.wgsl, apart from the march: together they spilled.
    for (var k = 0u; k < SLOTS; k++) {
        let weight = select(vec3<f32>(0.0), picked_weight[k] * total / f32(SLOTS), total > 0.0);
        textureStore(HITS, pixel, k, vec4<u32>(bitcast<u32>(picked[k]), pack_rgb9e5(weight), 0u, 0u));
    }

    pass_lines(&lines, INFINITY, transmittance);

    // The lines' linear HDR radiance; shade.wgsl adds the volume's.
    let alpha = 1.0 - brightness(transmittance) * lines.transmittance;
    let s = select(line_s, depth / ray.length, found || largest_drop > 0.0);
    return Traced(vec4<f32>(lines.color, alpha), s);
}

const INFINITY: f32 = 1e30;

// The line crossings not yet composited: the next one's index and `t`, the
// transmittance through the ones passed and their composited colour.
struct Lines {
    pixel: vec2<u32>,
    scale: f32,
    next: u32,
    t: f32,
    transmittance: f32,
    color: vec3<f32>,
}

fn layer_t(lines: Lines) -> f32 {
    if (lines.next >= textureNumLayers(LAYER_DEPTH)) { return INFINITY; }

    let s = textureLoad(LAYER_DEPTH, lines.pixel, lines.next, 0).r;
    return select(s * lines.scale, INFINITY, s > 1.0);
}

// Composites the crossings in front of `t` behind the volume's transmittance.
fn pass_lines(lines: ptr<function, Lines>, t: f32, transmittance: vec3<f32>) {
    while ((*lines).t < t) {
        let layer = textureLoad(LAYER_COLOR, (*lines).pixel, (*lines).next, 0);
        (*lines).color += transmittance * (*lines).transmittance * layer.a * layer.rgb;
        (*lines).transmittance *= 1.0 - layer.a;
        (*lines).next++;
        (*lines).t = layer_t(*lines);
    }
}
