// Per-frame parameters shared by the temporal and spatial passes.
struct Params {
    // Current camera, unjittered: clip → view and view → world.
    projection_inverse: mat4x4<f32>,
    transform: mat4x4<f32>,
    // Last frame's camera: world → clip and world → view.
    previous_projection: mat4x4<f32>,
    previous_view: mat4x4<f32>,
    // The 3D view in pixels: min, size.
    viewport: vec4<f32>,
    reset: u32,
    // Samples accumulated while the view is still, else 0.
    samples: u32,
    overlay: u32,
    // Most frames the feature may average: from the camera's turn per frame
    // while it moves, unbounded while still.
    history_cap: f32,
    // The scene's shape changed this frame: surfaces may have moved.
    reshaped: u32,
}

// Line depth (1 where no line) differing by more than this fraction shows
// another fibre, or a fibre against the background.
const LINE_TOLERANCE: f32 = 0.02;

// Whether two pixels show the same line surface, or both none: filters keep
// to it, so opaque fibres stay sharp.
fn same_line(a: f32, b: f32) -> bool {
    if (a >= 1.0 || b >= 1.0) { return a >= 1.0 && b >= 1.0; }
    return abs(a - b) <= LINE_TOLERANCE * a;
}
