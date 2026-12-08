// The spatial half of Iglesias-Guitian et al. 2022 (§5.3): every model in a
// 3×3 window predicts this pixel from its own feature; the predictions are
// blended with bilateral weights, within the centre's line surface. As good
// as the paper's 5×5 at 1–8 samples per pixel, at a third of the reads.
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
@group(0) @binding(8) var LINE_DEPTH: texture_2d<f32>;
// Relative variance of this pixel's samples while still.
@group(0) @binding(9) var VARIANCE: texture_storage_2d<r32float, read_write>;

const RADIUS: i32 = 1;
// Spatial σ in pixels.
const SIGMA: f32 = 1.5;
// Range bandwidth on the relative feature difference, as the wRLS weight.
const BANDWIDTH: f32 = 0.75;
const EPSILON: f32 = 1e-3;
// While still, the output hands over to the mean of n samples by at least
// n / (n + HANDOFF), and sooner where the denoised image is biased, e.g. a
// blurred fibre: further from the mean than the mean's own error σ²/n allows.
const HANDOFF: f32 = 64.0;
// Squared standard errors (3σ) the distance must exceed to count as bias.
const SIGNIFICANCE: f32 = 9.0;
// Samples over which the bias test fades in, so lines sharpen gradually.
const TRUST_START: f32 = 1.0;
const TRUST_END: f32 = 16.0;
// Floor of the brightness that relative differences divide by.
const DARK: f32 = 0.05;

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
    let line = textureLoad(LINE_DEPTH, pixel, 0).r;

    var sum = vec3<f32>(0.0);
    var total = 0.0;

    for (var y = -RADIUS; y <= RADIUS; y++) {
        for (var x = -RADIUS; x <= RADIUS; x++) {
            let texel = clamp(pixel + vec2<i32>(x, y), vec2<i32>(0), last);
            if (!same_line(line, textureLoad(LINE_DEPTH, texel, 0).r)) { continue; }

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
        let mean = textureLoad(MEAN, pixel, 0).rgb;

        // σ²: a running mean, from the second sample on, of the squared
        // deviation from the mean over the window's pixels on this line
        // surface. The mean includes the sample, so σ²/n = variance/(n − 1).
        var variance = textureLoad(VARIANCE, pixel).r;
        variance += (deviation(pixel, line, last) - variance) / (n - 1.0);
        textureStore(VARIANCE, pixel, vec4<f32>(variance));
        let error = variance / (n - 1.0);

        let distance = (brightness(color) - brightness(mean)) / (brightness(mean) + DARK);
        let bias = max(distance * distance - SIGNIFICANCE * error, 0.0);

        var share = n / (n + HANDOFF);
        let trust = smoothstep(TRUST_START, TRUST_END, n);
        share = max(share, trust * bias / (bias + error + 1e-12));
        color = mix(color, mean, share);
    }

    textureStore(OUTPUT, pixel, vec4<f32>(color, textureLoad(SCENE, pixel, 0).a));
}

// This frame's mean squared relative deviation from the accumulated mean
// around `pixel`, within its line surface.
fn deviation(pixel: vec2<i32>, line: f32, last: vec2<i32>) -> f32 {
    var sum = 0.0;
    var count = 0.0;
    for (var y = -RADIUS; y <= RADIUS; y++) {
        for (var x = -RADIUS; x <= RADIUS; x++) {
            let texel = clamp(pixel + vec2<i32>(x, y), vec2<i32>(0), last);
            if (!same_line(line, textureLoad(LINE_DEPTH, texel, 0).r)) { continue; }

            let mean = brightness(textureLoad(MEAN, texel, 0).rgb);
            let d = (brightness(textureLoad(SCENE, texel, 0).rgb) - mean) / (mean + DARK);
            sum += d * d;
            count += 1.0;
        }
    }
    return sum / count;
}
