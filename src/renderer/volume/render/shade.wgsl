// Shades the march's collisions (trace.wgsl), added onto its image.
use medium;
use rgb9e5;

@group(3) @binding(10) var HITS: texture_2d_array<u32>;

@vertex
fn vertex(@builtin(vertex_index) index: u32) -> Fragment {
    return quad(index);
}

@fragment
fn fragment(fragment: Fragment) -> @location(0) vec4<f32> {
    let ray = camera_ray(fragment);
    var color = vec3<f32>(0.0);

    for (var k = 0u; k < SLOTS; k++) {
        let hit = textureLoad(HITS, ray.pixel, k, 0).xy;
        let weight = unpack_rgb9e5(hit.y);
        if (all(weight == vec3<f32>(0.0))) { continue; }

        let collision = ray.origin + ray.direction * bitcast<f32>(hit.x);
        let classified = classify(collision);
        let material = to_material(classified);

        if (TRACED) {
            color += weight * traced_scatter(collision, ray.direction, classified, material, ray.view, ray.pixel, k);
        } else {
            let coin = noise(ray.pixel, select(1u, 16u + k, k > 0u)).w;
            color += weight * scatter(collision, ray.direction, classified, material, ray.view, coin);
        }
    }

    // Linear HDR radiance; tone mapping happens once in the present pass.
    return vec4<f32>(color, 0.0);
}
