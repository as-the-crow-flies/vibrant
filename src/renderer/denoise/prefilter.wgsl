// The pixel reconstruction filter in front of the denoiser (Iglesias-Guitian
// et al. 2022, §6): a 3×3 binomial, close to a Gaussian of σ ≈ 0.7 px.

@group(0) @binding(0) var SCENE: texture_2d<f32>;
@group(0) @binding(1) var FILTERED: texture_storage_2d<rgba16float, write>;

@compute
@workgroup_size(8, 8)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(SCENE);
    if (any(id.xy >= size)) { return; }

    let center = vec2<i32>(id.xy);
    let last = vec2<i32>(size) - 1;

    var sum = vec4<f32>(0.0);
    for (var y = -1; y <= 1; y++) {
        for (var x = -1; x <= 1; x++) {
            let weight = (0.5 - 0.25 * f32(abs(x))) * (0.5 - 0.25 * f32(abs(y)));
            sum += weight * textureLoad(SCENE, clamp(center + vec2<i32>(x, y), vec2<i32>(0), last), 0);
        }
    }

    textureStore(FILTERED, id.xy, sum);
}
