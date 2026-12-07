// Level 0 as the tracers read it: every probe blurred with its neighbours by
// [1, 4, 1] / 6 per axis, the cubic B-spline at the probe centres, so a
// trilinear lookup blends smoothly instead of blockily. One pass per AXIS,
// level 0 → display → level 0 → display. Lobes are tiled one probe grid per
// lobe; the blur stays within a tile.

@group(0) @binding(0) var PHI: texture_3d<f32>;
@group(0) @binding(1) var VMM: texture_3d<f32>;
@group(0) @binding(2) var IRRADIANCE: texture_3d<f32>;
@group(0) @binding(3) var PHI_OUT: texture_storage_3d<rgba16float, write>;
@group(0) @binding(4) var VMM_OUT: texture_storage_3d<rgba16float, write>;
@group(0) @binding(5) var IRRADIANCE_OUT: texture_storage_3d<rgba16float, write>;

const AXIS: u32 = 0u;
const WEIGHTS: vec3<f32> = vec3<f32>(1.0, 4.0, 1.0) / 6.0;

@compute
@workgroup_size(4, 4, 4)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    if (any(id >= textureDimensions(PHI))) { return; }

    let probes = vec3<i32>(textureDimensions(IRRADIANCE));
    let texel = vec3<i32>(id);
    let probe = texel % probes;
    let tile = texel - probe;
    let irradiance = all(texel < probes);

    var step = vec3<i32>(0);
    step[AXIS] = 1;

    var phi = vec4<f32>(0.0);
    var vmm = vec4<f32>(0.0);
    var light = vec4<f32>(0.0);

    for (var i = 0; i < 3; i++) {
        let neighbour = clamp(probe + (i - 1) * step, vec3<i32>(0), probes - 1);
        phi += WEIGHTS[i] * textureLoad(PHI, tile + neighbour, 0);
        vmm += WEIGHTS[i] * textureLoad(VMM, tile + neighbour, 0);
        if (irradiance) { light += WEIGHTS[i] * textureLoad(IRRADIANCE, neighbour, 0); }
    }

    textureStore(PHI_OUT, texel, phi);
    textureStore(VMM_OUT, texel, vmm);
    if (irradiance) { textureStore(IRRADIANCE_OUT, texel, light); }
}
