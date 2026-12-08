use vertex;

@group(0) @binding(0) var<storage, read_write> LINE_INDEX: array<u32>;
@group(0) @binding(1) var<storage, read_write> LINE_VERTEX: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read_write> LINE_LENGTH: atomic<u32>;

// Per class, 256 bytes apart for dynamic uniform offsets: the start and end
// of its sorted range, its count and the scatter cursor.
@group(1) @binding(0) var<storage, read_write> RANGES: array<atomic<u32>>;

// Count each class, or scatter into the sorted copy.
const SCATTER: bool = false;

const WORKGROUP_SIZE: u32 = 256u;
const CLASSES: u32 = 16u;
const STRIDE: u32 = 64u;
const START: u32 = 0u;
const END: u32 = 1u;
const COUNT: u32 = 2u;
const CURSOR: u32 = 3u;

var<workgroup> LENGTH: u32;
var<workgroup> LOCAL: array<atomic<u32>, CLASSES>;
var<workgroup> BASE: array<u32, CLASSES>;

// Sorts LINE_INDEX's segments by hash class into the buffer's second half,
// for populate to append to the voxel lists one class at a time.
@compute
@workgroup_size(WORKGROUP_SIZE)
fn main(
    @builtin(workgroup_id) workgroup_id: vec3<u32>,
    @builtin(num_workgroups) num_workgroups: vec3<u32>,
    @builtin(local_invocation_index) local: u32,
) {
    if (local == 0u) { LENGTH = atomicLoad(&LINE_LENGTH); }
    let length = workgroupUniformLoad(&LENGTH);
    let sorted = arrayLength(&LINE_INDEX) / 2u;

    var start = 0u;
    if (SCATTER && local < CLASSES) {
        for (var c = 0u; c < local; c++) { start += atomicLoad(&RANGES[c * STRIDE + COUNT]); }
        if (workgroup_id.x == 0u) {
            atomicStore(&RANGES[local * STRIDE + START], sorted + start);
            atomicStore(&RANGES[local * STRIDE + END], sorted + start + atomicLoad(&RANGES[local * STRIDE + COUNT]));
        }
    }

    for (var base = workgroup_id.x * WORKGROUP_SIZE; base < length; base += num_workgroups.x * WORKGROUP_SIZE) {
        let i = base + local;

        if (local < CLASSES) { atomicStore(&LOCAL[local], 0u); }
        workgroupBarrier();

        var index = 0u;
        var key = 0u;
        var slot = 0u;
        if (i < length) {
            index = LINE_INDEX[i];
            key = unpack_hash(LINE_VERTEX[index].w) >> 4u;
            slot = atomicAdd(&LOCAL[key], 1u);
        }
        workgroupBarrier();

        if (local < CLASSES) {
            let count = atomicLoad(&LOCAL[local]);
            if (SCATTER) {
                BASE[local] = sorted + start + atomicAdd(&RANGES[local * STRIDE + CURSOR], count);
            } else {
                atomicAdd(&RANGES[local * STRIDE + COUNT], count);
            }
        }
        workgroupBarrier();

        if (SCATTER && i < length) { LINE_INDEX[BASE[key] + slot] = index; }
    }
}
