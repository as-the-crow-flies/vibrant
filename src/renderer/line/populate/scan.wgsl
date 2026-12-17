use block;

@group(0) @binding(0) var<storage, read_write> OFFSET: array<u32>;
@group(0) @binding(1) var<storage, read_write> OFFSET_TOTAL: atomic<u32>;

@group(1) @binding(0) var COUNT: texture_3d<u32>;

var<workgroup> SUM: atomic<u32>;
var<workgroup> BASE: u32;

// Reserves each voxel's range, one global atomic per workgroup.
@compute
@workgroup_size(8, 8, 4)
fn main(
    @builtin(global_invocation_id) voxel: vec3<u32>,
    @builtin(local_invocation_index) local_index: u32,
) {
    let dim = textureDimensions(COUNT, 0);
    let inside = all(voxel < dim);

    var count = 0u;
    if (inside) { count = textureLoad(COUNT, voxel, 0).x; }

    if (local_index == 0u) { atomicStore(&SUM, 0u); }
    workgroupBarrier();

    let local = atomicAdd(&SUM, count);
    workgroupBarrier();

    if (local_index == 0u) {
        BASE = atomicAdd(&OFFSET_TOTAL, atomicLoad(&SUM));
    }
    let base = workgroupUniformLoad(&BASE);

    if (inside && count > 0u) {
        OFFSET[block_index(voxel, dim)] = base + local;
    }
}
