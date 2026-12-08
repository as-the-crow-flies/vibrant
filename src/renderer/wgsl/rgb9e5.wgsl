// Shared-exponent RGB in 32 bits (9-bit mantissas, 5-bit exponent), for
// non-negative HDR values.
const RGB9E5_BIAS: f32 = 15.0;
const RGB9E5_MAX: f32 = 65408.0;

fn pack_rgb9e5(color: vec3<f32>) -> u32 {
    let rgb = clamp(color, vec3<f32>(0.0), vec3<f32>(RGB9E5_MAX));
    let largest = max(rgb.x, max(rgb.y, rgb.z));

    var exponent = max(-RGB9E5_BIAS - 1.0, floor(log2(max(largest, 1e-30)))) + 1.0 + RGB9E5_BIAS;
    var scale = exp2(exponent - RGB9E5_BIAS - 9.0);
    if (floor(largest / scale + 0.5) >= 512.0) {
        scale *= 2.0;
        exponent += 1.0;
    }

    let mantissa = vec3<u32>(floor(rgb / scale + 0.5));
    return mantissa.x | (mantissa.y << 9u) | (mantissa.z << 18u) | (u32(exponent) << 27u);
}

fn unpack_rgb9e5(packed: u32) -> vec3<f32> {
    let scale = exp2(f32(packed >> 27u) - RGB9E5_BIAS - 9.0);
    return vec3<f32>(vec3<u32>(packed, packed >> 9u, packed >> 18u) & vec3<u32>(511u)) * scale;
}
