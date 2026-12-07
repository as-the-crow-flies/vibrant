//! Real-time denoising of volumetric path tracing after Iglesias-Guitian, Mane
//! & Moon, "Real-Time Denoising of Volumetric Path Tracing for Direct Volume
//! Rendering" (TVCG 2022). G-buffer free: a temporal feature built from the
//! color alone guides per-pixel linear models, fitted by weighted recursive
//! least squares and reprojected with the volume's representative depth.

use std::any::type_name;

use bytemuck::{bytes_of, Pod, Zeroable};
use glam::{Mat3, Mat4};
use wgpu::{
    BindGroupLayout, BindGroupLayoutDescriptor, BindGroupLayoutEntry, BindingResource, BindingType,
    Buffer, BufferBindingType, BufferDescriptor, BufferUsages, CommandEncoder, ComputePipeline,
    Extent3d, ShaderStages, StorageTextureAccess, TextureDescriptor, TextureDimension,
    TextureFormat, TextureSampleType, TextureUsages, TextureView, TextureViewDescriptor,
    TextureViewDimension,
};

use crate::{
    controller::{settings::RenderMode, Controller},
    gpu::{compute_pass, Gpu, Lazy},
    surface::{color::ColorBuffer, Frame},
};

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Params {
    projection_inverse: Mat4,
    transform: Mat4,
    previous_projection: Mat4,
    previous_view: Mat4,
    viewport: [f32; 4],
    reset: u32,
    samples: u32,
    overlay: u32,
    history_cap: f32,
    reshaped: u32,
    _pad: [u32; 3],
}

/// What the renderer knows about this frame's input.
pub struct DenoiseInput<'a> {
    /// This frame's traced image.
    pub scene: &'a ColorBuffer,
    /// The accumulated mean, which the output hands over to while still.
    pub mean: &'a ColorBuffer,
    /// Samples in `mean` while the view is still, else 0.
    pub samples: u32,
    /// The scene changed this frame, by more than the camera.
    pub changed: bool,
    /// Of which its shape, not only its lighting: surfaces may have moved.
    pub reshaped: bool,
    pub reset: bool,
}

pub struct Denoiser {
    prefilter: Lazy<ComputePipeline>,
    temporal: Lazy<ComputePipeline>,
    spatial: Lazy<ComputePipeline>,
    layouts: Layouts,
    params: Buffer,
    state: Option<State>,
    parity: usize,
    /// Last frame's projection and view, unjittered.
    previous: Option<(Mat4, Mat4)>,
}

struct Layouts {
    prefilter: BindGroupLayout,
    inputs: BindGroupLayout,
    history: BindGroupLayout,
    targets: BindGroupLayout,
    spatial: BindGroupLayout,
}

impl Denoiser {
    pub fn new(gpu: &Gpu) -> Self {
        let layouts = Layouts {
            prefilter: layout(
                gpu,
                &[Slot::Texture, Slot::Storage(TextureFormat::Rgba16Float)],
            ),
            inputs: layout(
                gpu,
                &[Slot::Uniform, Slot::Texture, Slot::Texture, Slot::Texture],
            ),
            history: layout(gpu, &[Slot::Texture; 7]),
            targets: layout(
                gpu,
                &[
                    Slot::Storage(History::FEATURE),
                    Slot::Storage(History::MODEL),
                    Slot::Storage(History::MODEL),
                    Slot::Storage(History::MODEL),
                    Slot::Storage(History::COVARIANCE[0]),
                    Slot::Storage(History::COVARIANCE[1]),
                    Slot::Storage(History::COVARIANCE[2]),
                ],
            ),
            spatial: layout(
                gpu,
                &[
                    Slot::Texture,
                    Slot::Texture,
                    Slot::Texture,
                    Slot::Texture,
                    Slot::Texture,
                    Slot::Texture,
                    Slot::Uniform,
                    Slot::Storage(ColorBuffer::FORMAT),
                ],
            ),
        };

        let pipeline = |label: &'static str, path: &'static str, groups: Vec<BindGroupLayout>| {
            gpu.lazy(label, move |gpu| {
                gpu.compute(
                    label,
                    &gpu.pipeline_layout(&groups.iter().collect::<Vec<_>>()),
                    &gpu.shader(path),
                )
            })
        };

        let params = gpu.device().create_buffer(&BufferDescriptor {
            label: Some(type_name::<Self>()),
            size: std::mem::size_of::<Params>() as u64,
            usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        Self {
            prefilter: pipeline(
                "Denoise::Prefilter",
                "renderer/denoise/prefilter.wgsl",
                vec![layouts.prefilter.clone()],
            ),
            temporal: pipeline(
                "Denoise::Temporal",
                "renderer/denoise/temporal.wgsl",
                vec![
                    layouts.inputs.clone(),
                    layouts.history.clone(),
                    layouts.targets.clone(),
                ],
            ),
            spatial: pipeline(
                "Denoise::Spatial",
                "renderer/denoise/spatial.wgsl",
                vec![layouts.spatial.clone()],
            ),
            layouts,
            params,
            state: None,
            parity: 0,
            previous: None,
        }
    }

    /// The last denoised image, if any.
    pub fn output(&self) -> Option<&ColorBuffer> {
        self.state.as_ref().map(|state| &state.output)
    }

    /// Denoise `input.scene` into [`Self::output`].
    pub fn dispatch(
        &mut self,
        gpu: &Gpu,
        cmd: &mut CommandEncoder,
        controller: &Controller,
        frame: &Frame,
        input: DenoiseInput,
    ) -> &ColorBuffer {
        let (width, height) = (input.scene.width(), input.scene.height());

        if self
            .state
            .as_ref()
            .is_none_or(|state| state.width != width || state.height != height)
        {
            self.state = Some(State::new(gpu, width, height));
            self.previous = None;
        }

        let camera = controller.camera();
        let projection = camera.projection();
        let transform = camera.transform();
        let view = transform.inverse();

        let reset = input.reset || self.previous.is_none();
        let (previous_projection, previous_view) = self.previous.unwrap_or((projection, view));
        self.previous = Some((projection, view));

        let viewport = controller.viewport();
        let params = Params {
            projection_inverse: projection.inverse(),
            transform,
            previous_projection,
            previous_view,
            viewport: [
                viewport.min.x,
                viewport.min.y,
                viewport.width(),
                viewport.height(),
            ],
            reset: reset as u32,
            samples: input.samples,
            overlay: (controller.settings().render_mode != RenderMode::Combined) as u32,
            history_cap: history_cap(previous_view, view, input.changed),
            reshaped: input.reshaped as u32,
            _pad: [0; 3],
        };
        gpu.queue().write_buffer(&self.params, 0, bytes_of(&params));

        self.parity ^= 1;
        let state = self.state.as_ref().unwrap();
        let (previous, next) = (&state.history[self.parity ^ 1], &state.history[self.parity]);
        let layouts = &self.layouts;
        let groups = (width.div_ceil(8), height.div_ceil(8));

        let prefilter = gpu.binding(
            "denoise/prefilter",
            &layouts.prefilter,
            vec![
                BindingResource::TextureView(input.scene.view()),
                BindingResource::TextureView(&state.filtered.1),
            ],
        );
        let inputs = gpu.binding(
            "denoise/inputs",
            &layouts.inputs,
            vec![
                self.params.as_entire_binding(),
                BindingResource::TextureView(&state.filtered.1),
                BindingResource::TextureView(frame.line_depth().view()),
                BindingResource::TextureView(frame.motion_depth().view()),
            ],
        );
        let history = gpu.binding("denoise/history", &layouts.history, previous.views());
        let targets = gpu.binding("denoise/targets", &layouts.targets, next.views());
        let spatial = gpu.binding(
            "denoise/spatial",
            &layouts.spatial,
            vec![
                BindingResource::TextureView(&next.feature.1),
                BindingResource::TextureView(&next.model[0].1),
                BindingResource::TextureView(&next.model[1].1),
                BindingResource::TextureView(&next.model[2].1),
                BindingResource::TextureView(input.mean.view()),
                BindingResource::TextureView(input.scene.view()),
                self.params.as_entire_binding(),
                BindingResource::TextureView(state.output.view()),
            ],
        );

        let mut pass = compute_pass(cmd, "denoise/prefilter");
        pass.set_pipeline(&self.prefilter);
        pass.set_bind_group(0, &prefilter, &[]);
        pass.dispatch_workgroups(groups.0, groups.1, 1);
        drop(pass);

        let mut pass = compute_pass(cmd, "denoise/temporal");
        pass.set_pipeline(&self.temporal);
        pass.set_bind_group(0, &inputs, &[]);
        pass.set_bind_group(1, &history, &[]);
        pass.set_bind_group(2, &targets, &[]);
        pass.dispatch_workgroups(groups.0, groups.1, 1);
        drop(pass);

        let mut pass = compute_pass(cmd, "denoise/spatial");
        pass.set_pipeline(&self.spatial);
        pass.set_bind_group(0, &spatial, &[]);
        pass.dispatch_workgroups(groups.0, groups.1, 1);
        drop(pass);

        &state.output
    }
}

/// Frames a moving view may average: as many as fit in PARALLAX of turn
/// (ReBLUR's parallax cap), at least the paper's 4 (a = 0.75). A scene that
/// changes under a still view gets the least.
fn history_cap(previous: Mat4, current: Mat4, changed: bool) -> f32 {
    const PARALLAX: f32 = 0.08;
    const MIN: f32 = 4.0;
    const STILL: f32 = 1.0e6;

    let (previous_inverse, current_inverse) = (previous.inverse(), current.inverse());
    // The camera's flip cancels in the relative rotation.
    let relative = Mat3::from_mat4(current) * Mat3::from_mat4(previous).transpose();
    let turn = ((relative.x_axis.x + relative.y_axis.y + relative.z_axis.z - 1.0) / 2.0)
        .clamp(-1.0, 1.0)
        .acos();
    // A move of the eye, as an angle seen from the scene's origin.
    let (eye, previous_eye) = (
        current_inverse.w_axis.truncate(),
        previous_inverse.w_axis.truncate(),
    );
    let shift = (eye - previous_eye).length() / eye.length().max(1e-6);
    let angle = turn + shift;

    if angle < 1e-6 {
        if changed {
            MIN
        } else {
            STILL
        }
    } else {
        (PARALLAX / angle).max(MIN)
    }
}

struct State {
    width: u32,
    height: u32,
    filtered: (wgpu::Texture, TextureView),
    history: [History; 2],
    output: ColorBuffer,
}

impl State {
    fn new(gpu: &Gpu, width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            filtered: texture(gpu, width, height, TextureFormat::Rgba16Float),
            history: [0, 1].map(|_| History::new(gpu, width, height)),
            output: ColorBuffer::storage(gpu, width, height),
        }
    }
}

/// Per pixel: the feature (z, depth fraction), the three channel models and
/// the inverse covariance in 10 floats.
struct History {
    feature: (wgpu::Texture, TextureView),
    model: [(wgpu::Texture, TextureView); 3],
    covariance: [(wgpu::Texture, TextureView); 3],
}

impl History {
    const FEATURE: TextureFormat = TextureFormat::Rgba16Float;
    const MODEL: TextureFormat = TextureFormat::Rgba16Float;
    const COVARIANCE: [TextureFormat; 3] = [
        TextureFormat::Rgba32Float,
        TextureFormat::Rgba32Float,
        TextureFormat::Rgba32Float,
    ];

    fn new(gpu: &Gpu, width: u32, height: u32) -> Self {
        Self {
            feature: texture(gpu, width, height, Self::FEATURE),
            model: [0, 1, 2].map(|_| texture(gpu, width, height, Self::MODEL)),
            covariance: Self::COVARIANCE.map(|format| texture(gpu, width, height, format)),
        }
    }

    fn views(&self) -> Vec<BindingResource<'_>> {
        [&self.feature]
            .into_iter()
            .chain(&self.model)
            .chain(&self.covariance)
            .map(|(_, view)| BindingResource::TextureView(view))
            .collect()
    }
}

fn texture(
    gpu: &Gpu,
    width: u32,
    height: u32,
    format: TextureFormat,
) -> (wgpu::Texture, TextureView) {
    let texture = gpu.device().create_texture(&TextureDescriptor {
        label: Some(type_name::<Denoiser>()),
        size: Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: TextureDimension::D2,
        format,
        usage: TextureUsages::TEXTURE_BINDING | TextureUsages::STORAGE_BINDING,
        view_formats: &[],
    });
    let view = texture.create_view(&TextureViewDescriptor::default());
    (texture, view)
}

#[derive(Clone, Copy)]
enum Slot {
    Uniform,
    Texture,
    Storage(TextureFormat),
}

fn layout(gpu: &Gpu, slots: &[Slot]) -> BindGroupLayout {
    let entries: Vec<_> = slots
        .iter()
        .enumerate()
        .map(|(binding, slot)| BindGroupLayoutEntry {
            binding: binding as u32,
            visibility: ShaderStages::COMPUTE,
            ty: match *slot {
                Slot::Uniform => BindingType::Buffer {
                    ty: BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                Slot::Texture => BindingType::Texture {
                    sample_type: TextureSampleType::Float { filterable: false },
                    view_dimension: TextureViewDimension::D2,
                    multisampled: false,
                },
                Slot::Storage(format) => BindingType::StorageTexture {
                    access: StorageTextureAccess::WriteOnly,
                    format,
                    view_dimension: TextureViewDimension::D2,
                },
            },
            count: None,
        })
        .collect();

    gpu.device()
        .create_bind_group_layout(&BindGroupLayoutDescriptor {
            label: Some(type_name::<Denoiser>()),
            entries: &entries,
        })
}
