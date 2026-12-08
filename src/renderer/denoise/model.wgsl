// A pixel's linear model (Iglesias-Guitian et al. 2022, eq. 5): per channel c,
// Î_c = dot(p, b_c) with predictor p = (1, z) and z the temporal feature.
struct Model {
    r: vec4<f32>,
    g: vec4<f32>,
    b: vec4<f32>,
}

fn predictor(z: vec3<f32>) -> vec4<f32> {
    return vec4<f32>(1.0, z);
}

fn predict(model: Model, p: vec4<f32>) -> vec3<f32> {
    return vec3<f32>(dot(p, model.r), dot(p, model.g), dot(p, model.b));
}
