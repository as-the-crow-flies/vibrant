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
