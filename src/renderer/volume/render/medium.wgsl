// The volume tracer's shared state: the march (trace.wgsl) and the deferred
// shading of its collisions (shade.wgsl).
use classify;
use color;
use environment;
use gaussian;
use microfacet;
use noise;
use occlusion;
use pbr;
use tracking;
use uniforms;

// Light each collision with a traced ray to the environment instead of the
// cascade: the cascade's ground truth.
const TRACED: bool = false;

// Traced: one Fresnel factor for the whole lobe, at the mirror direction, as
// the cascade. A const: as a uniform it made the traced shader 2× slower.
const MIRROR_FRESNEL: bool = false;

@group(0) @binding(0) var RADIANCE: texture_3d<f32>;
@group(0) @binding(1) var GAUSSIAN: texture_3d<f32>;
@group(0) @binding(7) var<uniform> CASCADE_OPTS: CascadeOpts;
@group(0) @binding(8) var PHASE: texture_3d<f32>;

@group(2) @binding(0) var<uniform> ENVIRONMENT: Environment;
@group(2) @binding(1) var BLUE_NOISE: texture_3d<f32>;

// Binding 1 is the line tracer's representative depth. 2 to 4 are only read
// when TRACED: the environment and the lines as shadow-ray occluders.
@group(3) @binding(0) var<uniform> HDRI_SETTINGS: HdriSettings;
@group(3) @binding(1) var LINE_DEPTH: texture_2d<f32>;
@group(3) @binding(2) var ENVIRONMENT_MAP: texture_2d<f32>;
@group(3) @binding(3) var LINE_EXTINCTION: texture_3d<f32>;
@group(3) @binding(4) var LINE_SAMPLER: sampler;

struct Fragment {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>
}

// The full-screen quad's corner `index`, as a triangle strip.
fn quad(index: u32) -> Fragment {
    let uv = vec2<f32>(
        select(-1.0, 1.0, bool(index & 1)),
        select(-1.0, 1.0, bool(index & 2))
    );

    return Fragment(vec4<f32>(uv, 0.0, 1.0), uv);
}

// Collisions shaded per ray: the quality's samples per pixel.
const SLOTS: u32 = 4u;

// The pixel's camera ray in volume space; `length` is its near→far span there.
struct Ray {
    pixel: vec2<u32>,
    origin: vec3<f32>,
    direction: vec3<f32>,
    // Lobes live in world space, so shading does too.
    view: vec3<f32>,
    length: f32,
}

fn camera_ray(fragment: Fragment) -> Ray {
    // View space: an imprecise `w` only slides a point along its own ray.
    let near = unproject(vec3<f32>(fragment.uv, 0.0));
    let far = unproject(vec3<f32>(fragment.uv, 1.0));

    let camera = TRANSFORM * ENVIRONMENT.camera.transform;
    let origin = (camera * vec4<f32>(near, 1.0)).xyz;
    let direction = (camera * vec4<f32>(normalize(far - near), 0.0)).xyz;
    let view = -normalize((ENVIRONMENT.camera.transform * vec4<f32>(far - near, 0.0)).xyz);

    return Ray(vec2<u32>(fragment.position.xy), origin, direction, view, length(far - near));
}

// The interface at a real collision. The ior one voxel back along the ray sets
// it; behind a cut (or outside the crop) there's none.
struct Interface {
    eta: f32,
    Fdr: f32,
    albedo: vec3<f32>,
}

fn interface_at(uv: vec3<f32>, direction: vec3<f32>, material: Material) -> Interface {
    let behind = classify(uv - normalize(direction) * voxel_step());
    let eta = select(material.ior / to_material(behind).ior, 1.0, behind.crop <= 0.0);
    let eta_boosted = mix(1.0, (eta - 1.0) * 2.0 + 1.0, HDRI_SETTINGS.specular);
    let albedo = material.scattering / max(material.extinction, vec3<f32>(0.001));

    return Interface(eta_boosted, fresnel_diffuse(eta_boosted), albedo);
}

// Outgoing radiance at a real collision from the cascade.
fn scatter(uv: vec3<f32>, direction: vec3<f32>, classified: Classified, material: Material, view: vec3<f32>, coin: f32) -> vec3<f32> {
    let surface = interface_at(uv, direction, material);

    // Without an interface F is 0 whatever the normal: no gradient, no lobes.
    var normal = view;
    var specular = 0.0;

    if (surface.eta != 1.0) {
        // Fall back to `view` where the gradient is degenerate (a flat plateau).
        // A zero normal makes `half` below `normalize(0)` -> NaN, which poisons
        // the accumulation buffer.
        normal = sample_normal(uv, classified, view);
        let half = normalize(view + reflect(-view, normal));
        let F = fresnel(dot(view, half), surface.eta);

        // Russian roulette: the specular lobes run with probability ~F and are
        // weighted back to F, so weak reflections rarely pay for them.
        let p = min(F / SPECULAR_ROULETTE, 1.0);
        specular = select(0.0, F / p, coin < p);
    }

    return sample_outgoing_radiance(uv, normal, view, surface.albedo, specular, surface.Fdr);
}

// Fresnel factor at and above which the specular lobes always run.
const SPECULAR_ROULETTE: f32 = 0.05;

// Outgoing radiance at a real collision from one traced ray to the
// environment: one-sample MIS (balance heuristic) over bounded VNDF sampling of
// the GGX lobe and hierarchical warping of the environment, with a uniform
// share against blocked bright light. The phase is isotropic.
fn traced_scatter(uv: vec3<f32>, direction: vec3<f32>, classified: Classified, material: Material, view: vec3<f32>, pixel: vec2<u32>, slot: u32) -> vec3<f32> {
    let surface = interface_at(uv, direction, material);
    let diffuse = HDRI_SETTINGS.phase * surface.albedo * (1.0 - surface.Fdr) / (4.0 * PI);

    var frame = orthonormal_frame(view);
    var reflects = false;

    if (surface.eta != 1.0) {
        frame = orthonormal_frame(sample_normal(uv, classified, view));
        reflects = dot(frame[2], view) > 0.0;
    }

    let wi = view * frame;
    let alpha = max(HDRI_SETTINGS.roughness * HDRI_SETTINGS.roughness, 1e-3);

    // VNDF takes the specular lobe's share of the energy, by its mirror Fresnel.
    let mirror = select(0.0, fresnel(wi.z, surface.eta), reflects);
    var specular = mirror / max(mirror + 4.0 * PI * brightness(diffuse), EPSILON);

    let strategy = HDRI_SETTINGS.traced_strategy;
    if (strategy == STRATEGY_ENVIRONMENT) { specular = 0.0; }
    if (strategy == STRATEGY_REFLECTION && reflects) { specular = 1.0; }

    let mean = environment_mean();
    let share = select(1.0, HDRI_SETTINGS.traced_uniform_share, mean > 0.0);

    let xi = noise(pixel, 3u + 3u * slot);
    var omega = vec3<f32>(0.0);

    if (xi.x < specular) {
        omega = frame * sample_bounded_vndf(wi, alpha, xi.yz);
    } else if (xi.w < share) {
        omega = uniform_sphere(xi.yz);
    } else {
        omega = sample_environment(xi.yz);
    }

    let wo = omega * frame;

    var pdf = (1.0 - specular) * (share / (4.0 * PI) + select(0.0, (1.0 - share) * environment_pdf(omega), mean > 0.0));
    if (reflects) { pdf += specular * bounded_vndf_pdf(wi, wo, alpha); }

    var f = diffuse;

    if (reflects && wo.z > 0.0) {
        let h = normalize(wi + wo);
        let alpha2 = alpha * alpha;
        let F = select(fresnel(dot(wi, h), surface.eta), mirror, MIRROR_FRESNEL);
        f += F * D_GGX(h.z, alpha) * GGX_V1(wi.z, alpha2) * GGX_V1(wo.z, alpha2) * wo.z;
    }

    let radiance = f * environment_radiance(omega);
    if (pdf <= 0.0 || all(radiance <= vec3<f32>(0.0))) { return vec3<f32>(0.0); }

    // To the crop box, through the volume and (as the cascade sees them) lines.
    let step = linear_part(TRANSFORM) * omega;
    let crop = CLASSIFY.crop;
    let exit = intersectAABB(uv, step, max(0.5 + crop.min.xyz, vec3<f32>(0.0)), min(0.5 + crop.max.xyz, vec3<f32>(1.0))).y;
    let lines = CASCADE_OPTS.include_lines != 0u;

    return radiance * ratio_tracking(uv, step, 0.0, exit, lines, pixel, 4u + 3u * slot) / pdf;
}

// HdriSettings.traced_strategy; 0 is MIS.
const STRATEGY_ENVIRONMENT: u32 = 1u;
const STRATEGY_REFLECTION: u32 = 2u;

fn average(v: vec3<f32>) -> f32 {
    return (v.x + v.y + v.z) / 3.0;
}

// Matches `to_material`'s reduced scattering.
fn scattering_scale() -> f32 {
    return 1.0 / (1.0 - HDRI_SETTINGS.anisotropy);
}

struct Material {
    absorption: vec3<f32>,
    scattering: vec3<f32>,
    extinction: vec3<f32>,
    ior: f32
};

fn to_material(sum: Classified) -> Material {
    let scattering = sum.scattering / (1.0 - HDRI_SETTINGS.anisotropy);

    return Material(sum.absorption, scattering, sum.absorption + scattering, average_ior(sum.properties));
}

// A gradient maps to world by the transpose of the world → uv transform.
fn sample_normal(uv: vec3<f32>, classified: Classified, fallback: vec3<f32>) -> vec3<f32> {
    let normal = -(transpose(linear_part(TRANSFORM)) * sample_gradient(uv, classified));
    if (length(normal) <= 1E-6) { return fallback; }

    return normalize(normal);
}

fn sample_outgoing_radiance(
    uv: vec3<f32>,
    normal: vec3<f32>,
    view: vec3<f32>,
    albedo: vec3<f32>,
    specular: f32,
    Fdr: f32) -> vec3<f32>
{
    let anisotropy = HDRI_SETTINGS.anisotropy;

    let shading = Shading(
        specular_kernel(normal, view, HDRI_SETTINGS.roughness),
        phase_kernel(view, anisotropy),
        abs(anisotropy) < 1e-3,
        specular > 0.0,
    );

    let radiance = all_lobes(probe_grid_at(GAUSSIAN, uv), shading);

    return radiance.specular * specular + HDRI_SETTINGS.phase * radiance.phase * albedo * (1.0 - Fdr);
}

// The kernels the light lobes are integrated against. Isotropic phase is
// precomputed per probe by cascade 0.
struct Shading {
    specular: Kernel,
    phase: Kernel,
    isotropic: bool,
    // Whether the specular sum is weighted in at all.
    reflects: bool,
}

struct Radiance {
    specular: vec3<f32>,
    phase: vec3<f32>,
}

fn all_lobes(grid: ProbeGrid, shading: Shading) -> Radiance {
    let lobes = CASCADE_OPTS.vmm_size;

    var specular = vec3<f32>(0.0);
    var phase = vec3<f32>(0.0);

    if (shading.isotropic) {
        phase = textureSampleLevel(PHASE, SAMPLER, grid.base / grid.stride, 0.0).rgb;

        for (var k = 0u; k < select(0u, lobes, shading.reflects); k += 4u) {
            let l0 = grid_lobe(grid, k);
            let l1 = grid_lobe(grid, k + 1u);
            let l2 = grid_lobe(grid, k + 2u);
            let l3 = grid_lobe(grid, k + 3u);
            specular += l0.phi * sg_inner_weight(l0, shading.specular) + l1.phi * sg_inner_weight(l1, shading.specular)
                + l2.phi * sg_inner_weight(l2, shading.specular) + l3.phi * sg_inner_weight(l3, shading.specular);
        }
    } else {
        for (var k = 0u; k < lobes; k += 4u) {
            let l0 = grid_lobe(grid, k);
            let l1 = grid_lobe(grid, k + 1u);
            let l2 = grid_lobe(grid, k + 2u);
            let l3 = grid_lobe(grid, k + 3u);
            specular += l0.phi * sg_inner_weight(l0, shading.specular) + l1.phi * sg_inner_weight(l1, shading.specular)
                + l2.phi * sg_inner_weight(l2, shading.specular) + l3.phi * sg_inner_weight(l3, shading.specular);
            phase += l0.phi * sg_inner_weight(l0, shading.phase) + l1.phi * sg_inner_weight(l1, shading.phase)
                + l2.phi * sg_inner_weight(l2, shading.phase) + l3.phi * sg_inner_weight(l3, shading.phase);
        }
    }

    return Radiance(specular, phase);
}

fn unproject(v: vec3<f32>) -> vec3<f32> {
    let t = ENVIRONMENT.camera.projection_inverse * vec4<f32>(v, 1.0);
    return t.xyz / t.w;
}

fn intersectAABB(origin: vec3<f32>, direction: vec3<f32>, boxMin: vec3<f32>, boxMax: vec3<f32>) -> vec2<f32> {
    let invDir = 1.0 / direction;

    let t1 = (boxMin - origin) * invDir;
    let t2 = (boxMax - origin) * invDir;

    let tMinVec = min(t1, t2);
    let tMaxVec = max(t1, t2);

    let tMin = max(max(tMinVec.x, tMinVec.y), tMinVec.z);
    let tMax = min(min(tMaxVec.x, tMaxVec.y), tMaxVec.z);

    return vec2<f32>(tMin, tMax);
}

fn minimum(v: vec3<f32>) -> f32 {
    return min(min(v.x, v.y), v.z);
}

fn grid_lobe(grid: ProbeGrid, k: u32) -> Lobe {
    return sg_lobe(probe_grid_sg(RADIANCE, GAUSSIAN, SAMPLER, grid, k));
}
