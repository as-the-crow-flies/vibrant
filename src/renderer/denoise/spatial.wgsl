// The spatial half of Iglesias-Guitian et al. 2022 (§5.3): every model in a
// 3×3 window predicts this pixel from its own feature; the predictions are
// blended with bilateral weights. As good as the paper's 5×5 at 1–8 samples
// per pixel, at a third of the reads.
use color;
use model;
use params;

@group(0) @binding(0) var FEATURE: texture_2d<f32>;
@group(0) @binding(1) var MODEL_R: texture_2d<f32>;
@group(0) @binding(2) var MODEL_G: texture_2d<f32>;
@group(0) @binding(3) var MODEL_B: texture_2d<f32>;
@group(0) @binding(4) var MEAN: texture_2d<f32>;
@group(0) @binding(5) var SCENE: texture_2d<f32>;
@group(0) @binding(6) var<uniform> PARAMS: Params;
@group(0) @binding(7) var OUTPUT: texture_storage_2d<rgba16float, write>;

const RADIUS: i32 = 1;
// Spatial σ in pixels.
const SIGMA: f32 = 1.5;
// Range bandwidth on the relative feature difference, as the wRLS weight.
const BANDWIDTH: f32 = 0.75;
const EPSILON: f32 = 1e-3;
// While still, the output hands over to the accumulated mean of n samples by
// n / (n + HANDOFF): the denoised image is worth about this many.
const HANDOFF: f32 = 64.0;

@compute
@workgroup_size(8, 8)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(FEATURE);
    if (any(id.xy >= size)) { return; }

    let pixel = vec2<i32>(id.xy);
    let last = vec2<i32>(size) - 1;

    let z = textureLoad(FEATURE, pixel, 0).rgb;
    let p = predictor(z);
    let luma = brightness(z);

    var sum = vec3<f32>(0.0);
    var total = 0.0;

    for (var y = -RADIUS; y <= RADIUS; y++) {
        for (var x = -RADIUS; x <= RADIUS; x++) {
            let texel = clamp(pixel + vec2<i32>(x, y), vec2<i32>(0), last);
            let other = brightness(textureLoad(FEATURE, texel, 0).rgb);

            let d = abs(luma - other) / (max(min(luma, other), 0.0) + EPSILON);
            let w = exp(-f32(x * x + y * y) / (2.0 * SIGMA * SIGMA) - d * d / (BANDWIDTH * BANDWIDTH));

            let model = Model(
                textureLoad(MODEL_R, texel, 0),
                textureLoad(MODEL_G, texel, 0),
                textureLoad(MODEL_B, texel, 0),
            );

            sum += w * predict(model, p);
            total += w;
        }
    }

    var color = max(sum / total, vec3<f32>(0.0));
    if (PARAMS.samples > 0u) {
        let n = f32(PARAMS.samples);
        color = mix(color, textureLoad(MEAN, pixel, 0).rgb, n / (n + HANDOFF));
    }

    textureStore(OUTPUT, pixel, vec4<f32>(color, textureLoad(SCENE, pixel, 0).a));
}
