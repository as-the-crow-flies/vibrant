use block;
use uniforms;
use vertex;
use voxelize;

@group(0) @binding(0) var<storage, read_write> OFFSET: array<atomic<u32>>;
@group(0) @binding(2) var<storage, read_write> INDEX: array<u32>;

@group(1) @binding(0) var<storage> LINE_INDEX: array<u32>;
@group(1) @binding(1) var<storage> LINE_VERTEX: array<vec4<f32>>;
@group(1) @binding(3) var<storage, read_write> LINE_OFFSET: atomic<u32>;

@group(2) @binding(0) var<uniform> TRACTOGRAPHY: Tractography;

// This dispatch's hash class: its range of LINE_INDEX's sorted half.
struct Range {
    start: u32,
    end: u32,
}
@group(3) @binding(0) var<uniform> RANGE: Range;

const WORKGROUP_SIZE: u32 = 256;
const CHUNK_SIZE: u32 = 32;

var<workgroup> WORKGROUP_OFFSET: u32;

@compute
@workgroup_size(WORKGROUP_SIZE)
fn main(@builtin(local_invocation_index) local: u32) {
    let n_indices = RANGE.end - RANGE.start;
    let scale = f32(TRACTOGRAPHY.volume);
    let radius = TRACTOGRAPHY.radius;

    var offset = 0u;

    while (offset < n_indices) {
        if (local == 0) {
            WORKGROUP_OFFSET = atomicAdd(&LINE_OFFSET, CHUNK_SIZE * WORKGROUP_SIZE);
        }

        offset = workgroupUniformLoad(&WORKGROUP_OFFSET);

        for (var i = 0u; i < CHUNK_SIZE; i++) {
            let index_index = offset + i * WORKGROUP_SIZE + local;

            if (index_index >= n_indices) { continue; }

            let index = LINE_INDEX[RANGE.start + index_index];
            let raw = LINE_VERTEX[index];
            let v0 = unpack_vertex_scale(raw, scale);
            let v1 = unpack_vertex_scale(LINE_VERTEX[index + 1], scale);

            // The hash class (top 4 hash bits) rides in the top 4 index bits.
            voxelize(index | ((unpack_hash(raw.w) >> 4u) << 28u), v0, v1, radius);
        }
    }
}

fn visit_voxel(voxel: vec3<i32>, index: u32, v0: Vertex, v1: Vertex) {
    let dim = vec3<u32>(TRACTOGRAPHY.volume);

    if (!in_volume(voxel, dim)) { return; }

    let idx = block_index(vec3<u32>(voxel), dim);
    INDEX[atomicAdd(&OFFSET[idx], 1u)] = index;
}
