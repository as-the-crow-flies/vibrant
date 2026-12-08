pub mod accumulate;
pub mod color;
pub mod layers;

use accumulate::{AccumulateBuffer, AccumulationPlan, AccumulationStatus, Accumulator};
use color::ColorBuffer;
use layers::{LineLayers, VolumeHits};
use wgpu::{
    CommandEncoder, CompositeAlphaMode, CurrentSurfaceTexture, PresentMode, SurfaceColorSpace,
    SurfaceColorSpaces, SurfaceConfiguration, SurfaceTarget, SurfaceTexture, TextureFormat,
    TextureUsages, TextureViewDescriptor,
};

use crate::{
    controller::settings::Settings,
    renderer::{
        accumulate::AccumulatePipeline,
        present::{PresentPipeline, Presentation},
    },
};

use super::gpu::Gpu;
use std::cell::{Cell, Ref, RefCell};

pub struct Frame {
    color: ColorBuffer,
    line_depth: ColorBuffer,
    motion_depth: ColorBuffer,
    line_layers: RefCell<Option<LineLayers>>,
    volume_hits: RefCell<Option<VolumeHits>>,
    /// Per lighting mode (cascade, ray traced), a ping-pong pair.
    accum: [[ColorBuffer; 2]; 2],
    overlay: ColorBuffer,
    export: ColorBuffer,
}

impl Frame {
    pub fn new(gpu: &Gpu, settings: &Settings) -> Self {
        Self {
            color: ColorBuffer::new(gpu, settings.width, settings.height),
            line_depth: ColorBuffer::depth(gpu, settings.width, settings.height),
            motion_depth: ColorBuffer::depth(gpu, settings.width, settings.height),
            line_layers: RefCell::new(None),
            volume_hits: RefCell::new(None),
            accum: [0, 1]
                .map(|_| [0, 1].map(|_| ColorBuffer::new(gpu, settings.width, settings.height))),
            overlay: ColorBuffer::overlay(gpu, settings.width, settings.height),
            export: ColorBuffer::export(gpu, settings.width, settings.height),
        }
    }

    /// Linear HDR scene buffer - every renderer writes un-tone-mapped radiance here.
    pub fn color(&self) -> &ColorBuffer {
        &self.color
    }

    /// Combined-mode line-depth target: the opaque line pass writes the near→far
    /// fraction `s` of its first hit here, and the volume tracer clamps its far
    /// `t` to it. Cleared to `1.0` when no line is drawn.
    pub fn line_depth(&self) -> &ColorBuffer {
        &self.line_depth
    }

    /// The volume tracer's representative depth, as a near→far fraction like
    /// [`Self::line_depth`]: where its transmittance first drops below 0.7.
    /// Cleared to `1.0` with the line depth; read to reproject the denoiser.
    pub fn motion_depth(&self) -> &ColorBuffer {
        &self.motion_depth
    }

    /// (Re)allocates the line layers to hold `count` crossings per pixel.
    pub fn prepare_line_layers(&self, gpu: &Gpu, count: u32) {
        let mut layers = self.line_layers.borrow_mut();
        if layers.as_ref().is_none_or(|layers| layers.count() != count) {
            let size = self.color.texture().size();
            *layers = Some(LineLayers::new(gpu, size.width, size.height, count));
        }
    }

    pub fn line_layers(&self) -> Ref<'_, LineLayers> {
        Ref::map(self.line_layers.borrow(), |layers| {
            layers.as_ref().expect("line layers prepared")
        })
    }

    /// (Re)allocates the volume hits to hold `count` samples per pixel.
    pub fn prepare_volume_hits(&self, gpu: &Gpu, count: u32) {
        let mut hits = self.volume_hits.borrow_mut();
        if hits.as_ref().is_none_or(|hits| hits.count() != count) {
            let size = self.color.texture().size();
            *hits = Some(VolumeHits::new(gpu, size.width, size.height, count));
        }
    }

    pub fn volume_hits(&self) -> Ref<'_, VolumeHits> {
        Ref::map(self.volume_hits.borrow(), |hits| {
            hits.as_ref().expect("volume hits prepared")
        })
    }

    /// One of the two ping-ponged accumulation buffers of lighting `mode`
    /// (running mean of all samples since the scene last changed). `parity`
    /// selects which; see [`accumulate::Accumulator`].
    pub fn accum(&self, mode: usize, parity: usize) -> &ColorBuffer {
        &self.accum[mode][parity]
    }

    /// egui paints here; the present pass composites it over the tone-mapped scene.
    pub fn overlay(&self) -> &ColorBuffer {
        &self.overlay
    }

    /// SDR copy of the composited image, kept `COPY_SRC` for screenshot readback.
    pub fn export(&self) -> &ColorBuffer {
        &self.export
    }
}

pub struct Surface {
    surface: wgpu::Surface<'static>,
    frame: Option<Frame>,
    present: PresentPipeline,
    /// Accumulate/reduce pipelines + their resolution-independent buffers, and
    /// the sample counter / convergence state they drive.
    accumulate: AccumulatePipeline,
    accumulate_buffer: AccumulateBuffer,
    /// Per lighting mode, so switching between them keeps both images.
    accumulators: [Accumulator; 2],
    /// The lighting mode of the last plan.
    mode: Cell<usize>,
    /// Whether the scene presented is denoised: then without the low-sample blur.
    denoised: Cell<bool>,
    changed: bool,
    /// The HDR presentation to use when the toggle is on, or `None` when the
    /// surface can't present HDR at all. `ExtendedSrgbLinear` (native) is
    /// preferred over `ExtendedSrgb` (the only one the browser exposes).
    hdr: Option<Presentation>,
    presentation: Presentation,
    /// User-requested HDR peak (`Settings::hdr_headroom`), stashed each frame in
    /// `maybe_reconfigure`; clamped to the live display limit in `present`.
    hdr_headroom: f32,
}

impl Surface {
    const SDR_FORMAT: TextureFormat = TextureFormat::Bgra8Unorm;
    const HDR_FORMAT: TextureFormat = TextureFormat::Rgba16Float;

    pub fn new(gpu: &Gpu, window: impl Into<SurfaceTarget<'static>>) -> Self {
        let surface = gpu
            .instance()
            .create_surface(window)
            .expect("Could not create surface");

        let spaces = surface
            .get_capabilities(gpu.adapter())
            .color_spaces(Self::HDR_FORMAT);

        let hdr = if spaces.contains(SurfaceColorSpaces::EXTENDED_SRGB_LINEAR) {
            Some(Presentation::HdrLinear)
        } else if spaces.contains(SurfaceColorSpaces::EXTENDED_SRGB) {
            Some(Presentation::HdrEncoded)
        } else {
            None
        };

        surface.configure(gpu.device(), &Self::config(1, 1, Presentation::Sdr));

        Self {
            surface,
            frame: None,
            changed: true,
            present: PresentPipeline::new(gpu, Self::SDR_FORMAT, Self::HDR_FORMAT),
            accumulate: AccumulatePipeline::new(gpu),
            accumulate_buffer: AccumulateBuffer::new(gpu),
            accumulators: [Accumulator::new(), Accumulator::new()],
            mode: Cell::new(0),
            denoised: Cell::new(false),
            hdr,
            presentation: Presentation::Sdr,
            hdr_headroom: 2.0,
        }
    }

    pub fn maybe_reconfigure(&mut self, gpu: &Gpu, settings: &Settings) {
        self.hdr_headroom = settings.hdr_headroom;

        let presentation = match (settings.hdr, self.hdr) {
            (true, Some(hdr)) => hdr,
            _ => Presentation::Sdr,
        };

        if let Some(frame) = &self.frame {
            if settings.width == frame.color().width()
                && settings.height == frame.color().height()
                && presentation == self.presentation
            {
                self.changed = false;
                return;
            }
        }

        self.frame.take();
        self.frame = Some(Frame::new(gpu, settings));
        self.presentation = presentation;

        self.surface.configure(
            gpu.device(),
            &Self::config(settings.width, settings.height, presentation),
        );

        self.changed = true;
    }

    fn get_current_texture(&self) -> Option<SurfaceTexture> {
        match self.surface.get_current_texture() {
            CurrentSurfaceTexture::Success(texture) => Some(texture),
            CurrentSurfaceTexture::Suboptimal(texture) => Some(texture),
            _ => None,
        }
    }

    /// Records the SDR present into `frame.export()` so a screenshot captures
    /// exactly the on-screen SDR look, UI included. `scene` is the tone-map
    /// input (the accumulated mean, or the raw sample buffer).
    pub fn export(&self, gpu: &Gpu, cmd: &mut CommandEncoder, frame: &Frame, scene: &ColorBuffer) {
        self.present.set_uniform(gpu, 1.0, self.blur_samples());
        self.present
            .export(cmd, scene, frame, frame.export().view());
    }

    pub fn present(&self, gpu: &Gpu, mut cmd: CommandEncoder, scene: &ColorBuffer) {
        if let (Some(frame), Some(surface)) = (&self.frame, self.get_current_texture()) {
            let view = surface
                .texture
                .create_view(&TextureViewDescriptor::default());

            let headroom = if self.presentation == Presentation::Sdr {
                1.0
            } else {
                self.hdr_headroom.clamp(1.0, self.hdr_headroom_limit(gpu))
            };

            self.present.set_uniform(gpu, headroom, self.blur_samples());
            self.present
                .dispatch(&mut cmd, scene, frame, &view, self.presentation);

            gpu.submit(cmd);
            gpu.queue().present(surface);
        }
    }

    pub fn set_denoised(&self, denoised: bool) {
        self.denoised.set(denoised);
    }

    fn blur_samples(&self) -> u32 {
        if self.denoised.get() {
            u32::MAX
        } else {
            self.accumulator().samples()
        }
    }

    /// The lighting mode of the last plan.
    pub fn mode(&self) -> usize {
        self.mode.get()
    }

    fn accumulator(&self) -> &Accumulator {
        &self.accumulators[self.mode.get()]
    }

    /// Progress snapshot for the UI.
    pub fn accumulation(&self) -> AccumulationStatus {
        self.accumulator().status()
    }

    /// Decide whether the renderer should trace the scene this frame and with
    /// what sub-pixel jitter. `scene_dirty` = something the surface can't see
    /// changed (assets, camera, lighting) and resets both modes; `traced_dirty`
    /// only the ray traced one. The surface folds in its own
    /// resize/reconfigure `changed` flag.
    pub fn plan_accumulation(
        &self,
        settings: &Settings,
        scene_dirty: bool,
        traced_dirty: bool,
    ) -> AccumulationPlan {
        let dirty = scene_dirty || self.changed;
        let mode = settings.ray_traced as usize;
        self.mode.set(mode);

        if dirty {
            self.accumulators[mode ^ 1].reset();
        }
        if traced_dirty && mode == 0 {
            self.accumulators[1].reset();
        }

        self.accumulators[mode].plan(settings, dirty || (traced_dirty && mode == 1))
    }

    /// Whether accumulating needs no pipeline that isn't built yet.
    pub fn ready(&self) -> bool {
        self.accumulate.ready()
    }

    /// After the renderer has traced into `frame.color()` (when `rendered`),
    /// fold that sample into the running mean and return the buffer the
    /// present/export passes should tone map: the accumulated mean, the raw
    /// sample (accumulation off), or the last mean (converged, `!rendered`).
    pub fn resolve(
        &self,
        gpu: &Gpu,
        cmd: &mut CommandEncoder,
        settings: &Settings,
        rendered: bool,
    ) -> Option<&ColorBuffer> {
        let frame = self.frame.as_ref()?;

        let mode = self.mode.get();
        let accumulator = self.accumulator();

        if !rendered {
            return Some(frame.accum(mode, accumulator.parity()));
        }

        if !settings.accumulate {
            return Some(frame.color());
        }

        let prev = frame.accum(mode, accumulator.parity());
        let next = frame.accum(mode, accumulator.parity() ^ 1);

        self.accumulate_buffer
            .set_sample(gpu, accumulator.samples());
        self.accumulate
            .accumulate(cmd, &self.accumulate_buffer, frame, prev, next);

        // Only run the whole-image reduction on frames whose result is read back.
        if accumulator.wants_metric() {
            self.accumulate
                .reduce(cmd, &self.accumulate_buffer, prev, next);
        }

        accumulator.advance(settings);

        Some(next)
    }

    /// Fold any finished convergence reading in and, on the interval, kick off
    /// the next readback. Call after `present` has submitted the `reduce` pass.
    pub fn read_metric(&self, gpu: &Gpu, settings: &Settings) {
        self.accumulator()
            .read_metric(gpu, &self.accumulate_buffer, settings);
    }

    /// Whether the render loop should schedule another frame immediately
    /// (still refining, or legacy continuous mode).
    pub fn accumulating(&self, settings: &Settings) -> bool {
        self.accumulator().accumulating(settings)
    }

    fn config(width: u32, height: u32, presentation: Presentation) -> SurfaceConfiguration {
        let (format, color_space) = match presentation {
            Presentation::Sdr => (Self::SDR_FORMAT, SurfaceColorSpace::Auto),
            Presentation::HdrLinear => (Self::HDR_FORMAT, SurfaceColorSpace::ExtendedSrgbLinear),
            Presentation::HdrEncoded => (Self::HDR_FORMAT, SurfaceColorSpace::ExtendedSrgb),
        };

        SurfaceConfiguration {
            usage: TextureUsages::RENDER_ATTACHMENT,
            format,
            width,
            height,
            present_mode: PresentMode::Fifo,
            desired_maximum_frame_latency: 2,
            alpha_mode: CompositeAlphaMode::Auto,
            view_formats: vec![format],
            color_space,
        }
    }

    pub fn frame(&self) -> &Option<Frame> {
        &self.frame
    }

    pub fn changed(&self) -> bool {
        self.changed
    }

    /// Whether the current surface/adapter can present an HDR swapchain.
    pub fn hdr_supported(&self) -> bool {
        self.hdr.is_some()
    }

    /// The largest HDR peak (multiple of SDR white) the display can drive.
    /// Prefers the ideal-conditions ceiling (Apple's `potential` EDR headroom)
    /// so the slider doesn't jitter with the OS brightness slider the way the
    /// live `current` figure does; falls back to `current`, then the
    /// nits-derived ratio, then 2.0 when the platform reports nothing (e.g. the
    /// web). Capped at 8.0. This is the upper bound the HDR strength slider and
    /// `present` clamp `Settings::hdr_headroom` to.
    pub fn hdr_headroom_limit(&self, gpu: &Gpu) -> f32 {
        let info = self.surface.display_hdr_info(gpu.adapter());

        info.headroom
            .and_then(|h| h.potential.or(h.current))
            .or_else(|| info.tone_map_headroom())
            .filter(|h| h.is_finite() && *h > 1.0)
            .unwrap_or(2.0)
            .clamp(1.0, 8.0)
    }
}
