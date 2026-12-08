// Shared setup for the GPU benchmarks. Builds one real scene (volume + lines)
// the same way `Renderer` does, exposes every per-frame pass's pipeline, and a
// `time_pass` primitive that submits one command buffer and blocks on the GPU.
//
// Used by `benches/cascade.rs` (radiance cascade only) and `benches/pipeline.rs`
// (every stage). Kept out of the `[[bench]]` list -- it's a module, not a target.

#![allow(dead_code)] // Each bench binary uses a different subset.

use std::{cell::RefCell, path::PathBuf};

use pollster::FutureExt;
use vibrant::{
    asset::{
        line::LineBuffer,
        material::{MaterialNode, MaterialPreset},
        radiance::GaussianRadianceBuffer,
        volume::PhysicalVolume,
        Asset,
    },
    controller::Controller,
    file::FileStage,
    gpu::Gpu,
    renderer::{
        accumulate::AccumulatePipeline,
        denoise::{DenoiseInput, Denoiser},
        lighting::LightingRenderer,
        line::{
            deposit::LineDepositPipeline, occupancy::LineOccupancyPipeline,
            populate::LinePopulatePipeline, prepare::LinePreparePipeline,
            render::LineRenderPipeline, LineRenderer,
        },
        present::{PresentPipeline, Presentation},
        util::clear::ClearPipeline,
        volume::{render::GaussianVolumeRenderer, transfer::VolumeTransferPipeline},
    },
    surface::{accumulate::AccumulateBuffer, Frame},
    Vec2,
};
use wgpu::{
    CommandEncoder, Extent3d, RenderPassDescriptor, TextureDescriptor, TextureDimension,
    TextureFormat, TextureUsages, TextureView, TextureViewDescriptor,
};

/// Scene + render settings shared by every bench.
pub const SETTINGS: Settings = Settings {
    volume_path: "/Users/bkraaijeveld/Data/HCP-100307/100307_t1w.nii.gz",
    line_path: "/Users/bkraaijeveld/Data/HCP-100307/whole_brain200k.tck",
    lightmap_resolution: 128,
    lobes: 32,
    width: 1920,
    height: 1080,
    hdri_index: 3, // Ferndale
    hdri_rotation: 0.0,
    hdri_strength: 1.0,
};

pub struct Settings {
    pub volume_path: &'static str,
    pub line_path: &'static str,
    /// Radiance lightmap resolution (probes along the volume's longest axis).
    pub lightmap_resolution: u32,
    /// VMM lobe count -- one of `VMM_SIZE_OPTIONS`; `LOBES` env var overrides.
    pub lobes: u32,
    /// Render viewport the raster passes (volume trace, line trace, present) cover.
    pub width: u32,
    pub height: u32,
    pub hdri_index: usize,
    pub hdri_rotation: f32,
    pub hdri_strength: f32,
}

/// `SETTINGS.lobes`, unless overridden by the `LOBES` env var.
pub fn lobes() -> u32 {
    std::env::var("LOBES")
        .ok()
        .and_then(|lobes| lobes.parse().ok())
        .unwrap_or(SETTINGS.lobes)
}

/// Line opacity, from the `ALPHA` env var (default 1).
pub fn alpha() -> f32 {
    std::env::var("ALPHA")
        .ok()
        .and_then(|alpha| alpha.parse().ok())
        .unwrap_or(1.0)
}

pub struct Bench {
    pub gpu: Gpu,
    pub controller: Controller,
    pub asset: Asset,
    pub frame: Frame,

    pub clear: ClearPipeline,
    pub line_prepare: LinePreparePipeline,
    pub line_occupancy: LineOccupancyPipeline,
    pub line_populate: LinePopulatePipeline,
    pub line_deposit: LineDepositPipeline,
    pub line_render: LineRenderPipeline,
    pub volume_transfer: VolumeTransferPipeline,
    pub volume_render: GaussianVolumeRenderer,
    pub lighting: LightingRenderer,
    pub accumulate: AccumulatePipeline,
    pub accumulate_buffer: AccumulateBuffer,
    pub present: PresentPipeline,
    pub denoise: RefCell<Denoiser>,

    present_target: TextureView,
}

/// The skull-stripped brain's materials: air below 0.31, then grey and white
/// matter (positions on the histogram, 0..1).
const SHARP_MATERIALS: [(f32, MaterialPreset); 3] = [
    (0.31, MaterialPreset::Air),
    (0.52, MaterialPreset::GreyMatter),
    (0.785, MaterialPreset::WhiteMatter),
];

pub fn setup() -> Bench {
    let settings = &SETTINGS;

    let gpu = Gpu::new()
        .block_on()
        .unwrap_or_else(|error| panic!("{error}"));

    // Push the scene files onto the global FileStage queue, then let `Asset`
    // drain + build them exactly as the app does on load.
    // SHARP=1: the skull-stripped brain with hard material boundaries, as on
    // feature/cascade-redesign, seen orthographically.
    let sharp = std::env::var("SHARP").is_ok_and(|sharp| sharp == "1");
    let volume_path = match sharp {
        true => "/Users/bkraaijeveld/Data/HCP-100307/100307_t1w_hd_bet.nii.gz",
        false => settings.volume_path,
    };
    FileStage::load_path_blocking(&PathBuf::from(volume_path));
    FileStage::load_path_blocking(&PathBuf::from(settings.line_path));

    // WIDTH, HEIGHT, LINE_GRID, LIGHTMAP, VOLUME_SPP and HDRI override the
    // frame size, line grid, probe resolution, samples per pixel and HDRI.
    let var = |name: &str, default: u32| {
        std::env::var(name)
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(default)
    };
    let (width, height) = (var("WIDTH", settings.width), var("HEIGHT", settings.height));

    let mut controller = Controller::new();
    controller.settings_mut().width = width;
    controller.settings_mut().height = height;
    controller.settings_mut().volume = var("LINE_GRID", controller.settings().volume);
    controller.set_viewport(width as f32, height as f32);
    if sharp {
        controller.camera_mut().set_fov(0.0);
    }
    controller
        .rendering_mut()
        .set_lightmap_resolution(var("LIGHTMAP", settings.lightmap_resolution));
    let lobes = lobes();
    controller.rendering_mut().set_lobes(lobes);
    let samples = var("VOLUME_SPP", controller.rendering().samples_per_pixel());
    controller.rendering_mut().set_samples_per_pixel(samples);
    controller.settings_mut().alpha = alpha();

    let mut asset = Asset::new(&gpu);
    asset.update(&gpu, &mut controller); // builds line/volume/physical_volume/radiance

    if sharp {
        for volume in &mut asset.volumes {
            volume.settings_mut().nodes = SHARP_MATERIALS
                .iter()
                .enumerate()
                .map(|(id, &(position, preset))| MaterialNode {
                    id: id as u64,
                    selected: false,
                    position,
                    preset,
                    material: preset.material().expect("preset"),
                })
                .collect();
            volume.update_settings(&gpu);
        }
    }

    // Grow the index buffer like the app does over its first frames: build the
    // acceleration structure, read back the size it needed, resize, repeat.
    // Without this the lists overflow the default buffer on large tractograms.
    let line = LineRenderer::new(&gpu);
    loop {
        let mut cmd = gpu.cmd();
        line.transfer(&mut cmd, &controller, &asset);
        gpu.submit(cmd);
        gpu.wait();

        let size = controller.settings().index_buffer_size;
        asset.update(&gpu, &mut controller); // reads back the required size
        asset.update(&gpu, &mut controller); // grows + resizes if it overflowed

        if controller.settings().index_buffer_size == size {
            break;
        }
    }
    eprintln!(
        "index buffer: {} MB (required {} MB)",
        controller.settings().index_buffer_size,
        asset
            .line
            .as_ref()
            .map_or(0, |line| line.voxel_index().required_index_size()),
    );
    asset.hdri.index = var("HDRI", settings.hdri_index as u32) as usize;
    asset.hdri.settings_mut().rotation = settings.hdri_rotation;
    asset.hdri.settings_mut().strength = settings.hdri_strength;
    asset.hdri.update_settings(&gpu);
    asset.environment.update(&gpu, &controller, Vec2::ZERO, 0);

    let frame = Frame::new(&gpu, controller.settings());

    let present_target = gpu
        .device()
        .create_texture(&TextureDescriptor {
            label: Some("bench.present_target"),
            size: Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format: TextureFormat::Bgra8Unorm,
            usage: TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        })
        .create_view(&TextureViewDescriptor::default());

    let lighting = LightingRenderer::new(&gpu);

    let bench = Bench {
        clear: ClearPipeline::new(&gpu),
        line_prepare: LinePreparePipeline::new(&gpu),
        line_occupancy: LineOccupancyPipeline::new(&gpu),
        line_populate: LinePopulatePipeline::new(&gpu),
        line_deposit: LineDepositPipeline::new(&gpu),
        line_render: LineRenderPipeline::new(&gpu),
        volume_transfer: VolumeTransferPipeline::new(&gpu),
        volume_render: GaussianVolumeRenderer::new(&gpu),
        lighting,
        accumulate: AccumulatePipeline::new(&gpu),
        accumulate_buffer: AccumulateBuffer::new(&gpu),
        present: PresentPipeline::new(&gpu, TextureFormat::Bgra8Unorm, TextureFormat::Rgba16Float),
        denoise: RefCell::new(Denoiser::new(&gpu)),

        gpu,
        controller,
        asset,
        frame,
        present_target,
    };

    // Populate every 3D texture the passes read from -- the volume
    // transfer bake, the tractography occupancy pyramid, the deposited line density,
    // and one full radiance-cascade solve -- so benchmarked passes measure
    // steady-state cost, not work against zeroed buffers (an unpopulated
    // extinction volume makes `is_culled()` reject every probe). `pipeline.rs`
    // additionally calls `prime_frame` to exercise the raster + resolve passes.
    bench.time_pass(|cmd| bench.prime_static(cmd));

    bench
}

impl Bench {
    /// Every GPU pass `Renderer::render` dispatches per frame, in render order,
    /// by name. `benches/pipeline.rs` times them, `benches/counters.rs` reads
    /// their GPU counters.
    pub fn passes(&self) -> Vec<Pass<'_>> {
        let b = self;
        vec![
            Pass::new("clear", move |cmd| b.clear.dispatch(cmd, b.frame.color())),
            Pass::new("line/depth_clear", move |cmd| {
                cmd.begin_render_pass(&RenderPassDescriptor {
                    label: Some("line/depth_clear"),
                    color_attachments: &[
                        Some(b.frame.line_depth().attachment_clear_far()),
                        Some(b.frame.motion_depth().attachment_clear_far()),
                    ],
                    ..Default::default()
                });
            }),
            // Tractography acceleration structure (LineRenderer::transfer).
            Pass::new("line/prepare", move |cmd| {
                b.line_prepare.dispatch(cmd, &b.asset, b.line())
            }),
            Pass::new("line/occupancy", move |cmd| {
                b.line_occupancy
                    .dispatch(cmd, &b.asset, &b.controller, b.line())
            }),
            Pass::new("line/populate", move |cmd| {
                b.line_populate
                    .dispatch(cmd, &b.asset, &b.controller, b.line())
            }),
            // Shared medium.
            Pass::new("volume/transfer", move |cmd| {
                b.volume_transfer.dispatch(&b.gpu, cmd, &b.asset)
            }),
            Pass::new("line/deposit", move |cmd| {
                b.line_deposit
                    .dispatch(cmd, b.pv(), b.line(), &b.asset.tractography)
            }),
            // Radiance cascade (benches/cascade.rs breaks it down per level).
            Pass::new("cascade", move |cmd| {
                b.lighting.radiance(
                    cmd,
                    &b.asset.environment,
                    &b.asset.hdri,
                    b.radiance(),
                    b.pv(),
                )
            }),
            // Raster traces.
            Pass::new("line/trace", move |cmd| {
                b.line_render
                    .dispatch(&b.gpu, cmd, &b.asset, &b.controller, &b.frame)
            }),
            Pass::new("volume/trace", move |cmd| {
                b.volume_render
                    .dispatch(&b.gpu, cmd, &b.asset, &b.controller, &b.frame)
            }),
            // Resolve + present.
            Pass::new("accumulate/accumulate", move |cmd| {
                b.accumulate_buffer.set_sample(&b.gpu, 1);
                b.accumulate.accumulate(
                    cmd,
                    &b.accumulate_buffer,
                    &b.frame,
                    b.frame.accum(0, 0),
                    b.frame.accum(0, 1),
                )
            }),
            Pass::new("accumulate/reduce", move |cmd| {
                b.accumulate.reduce(
                    cmd,
                    &b.accumulate_buffer,
                    b.frame.accum(0, 0),
                    b.frame.accum(0, 1),
                )
            }),
            Pass::new("denoise", move |cmd| {
                b.denoise.borrow_mut().dispatch(
                    &b.gpu,
                    cmd,
                    &b.controller,
                    &b.frame,
                    DenoiseInput {
                        scene: b.frame.color(),
                        mean: b.frame.color(),
                        samples: 0,
                        changed: false,
                        reshaped: false,
                        reset: false,
                    },
                );
            }),
            Pass::new("present", move |cmd| b.present_frame(cmd)),
        ]
    }

    /// Each radiance cascade level on its own, as `cascade/<n>`.
    pub fn cascade_levels(&self) -> Vec<Pass<'_>> {
        let b = self;
        (0..GaussianRadianceBuffer::LEVELS as usize)
            .map(|level| {
                let name: &'static str = Box::leak(format!("cascade/{level}").into_boxed_str());
                Pass::new(name, move |cmd| {
                    b.lighting.cascade(
                        cmd,
                        &b.asset.environment,
                        &b.asset.hdri,
                        b.radiance(),
                        b.pv(),
                        level,
                    )
                })
            })
            .collect()
    }

    /// Record one command buffer, submit it, block until the GPU is idle. The
    /// unit every `b.iter` body wraps.
    pub fn time_pass<F: FnMut(&mut CommandEncoder)>(&self, mut record: F) {
        let mut cmd = self.gpu.cmd();
        record(&mut cmd);
        self.gpu.submit(cmd);
        self.gpu.wait();
    }

    pub fn pv(&self) -> &PhysicalVolume {
        self.asset.physical_volume.as_ref().expect("volume loaded")
    }

    pub fn line(&self) -> &LineBuffer {
        self.asset.line.as_ref().expect("lines loaded")
    }

    pub fn radiance(&self) -> &GaussianRadianceBuffer {
        self.asset.radiance.as_ref().expect("radiance built")
    }

    pub fn present_target(&self) -> &TextureView {
        &self.present_target
    }

    /// Line accel structure + shared medium (volume transfer bake,
    /// deposited line density). Shared by both prime paths.
    fn record_scene_build(&self, cmd: &mut CommandEncoder) {
        let (asset, pv, line) = (&self.asset, self.pv(), self.line());

        self.line_prepare.dispatch(cmd, asset, line);
        self.line_occupancy
            .dispatch(cmd, asset, &self.controller, line);
        self.line_populate
            .dispatch(cmd, asset, &self.controller, line);

        self.volume_transfer.dispatch(&self.gpu, cmd, asset);
        self.line_deposit
            .dispatch(cmd, pv, line, &asset.tractography);
    }

    /// Re-solve the cascade after a scene change, as the app does once.
    pub fn relight(&self) {
        self.time_pass(|cmd| self.prime_static(cmd));
    }

    /// One-time population run from `setup`: scene build + a full radiance solve
    /// via the direct calls `cascade.rs` benchmarks.
    fn prime_static(&self, cmd: &mut CommandEncoder) {
        self.record_scene_build(cmd);

        let (asset, pv) = (&self.asset, self.pv());
        self.lighting
            .radiance(cmd, &asset.environment, &asset.hdri, self.radiance(), pv);
    }

    /// Replay the whole `Renderer::render` pass block once. `pipeline.rs` runs
    /// this a couple of times before timing so every texture / cascade / accel
    /// buffer holds steady-state data.
    pub fn prime_frame(&self) {
        for _ in 0..2 {
            self.time_pass(|cmd| self.record_frame(cmd));
        }
    }

    fn record_frame(&self, cmd: &mut CommandEncoder) {
        let (asset, frame) = (&self.asset, &self.frame);
        let pv = self.pv();

        self.clear.dispatch(cmd, frame.color());
        cmd.begin_render_pass(&RenderPassDescriptor {
            label: Some("line/depth_clear"),
            color_attachments: &[
                Some(frame.line_depth().attachment_clear_far()),
                Some(frame.motion_depth().attachment_clear_far()),
            ],
            ..Default::default()
        });

        self.record_scene_build(cmd);

        self.lighting.dispatch_for(cmd, asset, self.radiance(), pv);

        // Combined mode: opaque lines first, then the volume clamped to them.
        self.line_render
            .dispatch(&self.gpu, cmd, asset, &self.controller, frame);
        self.volume_render
            .dispatch(&self.gpu, cmd, asset, &self.controller, frame);

        // Fold into the running mean.
        self.accumulate_buffer.set_sample(&self.gpu, 1);
        self.accumulate.accumulate(
            cmd,
            &self.accumulate_buffer,
            frame,
            frame.accum(0, 0),
            frame.accum(0, 1),
        );
    }

    /// The on-screen present: tone map `frame.color()` + overlay into an
    /// off-screen `Bgra8Unorm` target (stands in for the swapchain image).
    pub fn present_frame(&self, cmd: &mut CommandEncoder) {
        self.present.set_uniform(&self.gpu, 1.0, 1);
        self.present.dispatch(
            cmd,
            self.frame.color(),
            &self.frame,
            &self.present_target,
            Presentation::Sdr,
        );
    }
}

/// One named GPU pass: records its commands into an encoder.
pub struct Pass<'a> {
    pub name: &'static str,
    pub record: Box<dyn Fn(&mut CommandEncoder) + 'a>,
}

impl<'a> Pass<'a> {
    fn new(name: &'static str, record: impl Fn(&mut CommandEncoder) + 'a) -> Self {
        Self {
            name,
            record: Box::new(record),
        }
    }
}
