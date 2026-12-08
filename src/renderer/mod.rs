pub mod accumulate;
pub mod denoise;
pub mod lighting;
pub mod line;
pub mod present;
pub mod ui;
pub mod util;
pub mod volume;
pub mod wgsl;

use std::sync::Arc;
use std::time::Duration;

use crate::renderer::{
    denoise::{DenoiseInput, Denoiser},
    lighting::LightingRenderer,
    line::LineRenderer,
    util::clear::ClearPipeline,
    volume::VolumeRenderer,
};
use ui::UiRenderer;
use wgpu::RenderPassDescriptor;
use winit::window::Window;

use crate::{
    asset::Asset,
    file::FileStage,
    gpu::{readback::spawn_task, warmup},
};

use super::{controller::Controller, gpu::Gpu, surface::Surface};
use crate::controller::settings::{RenderMode, Settings};

/// What [`Renderer::render`] wants the event loop to do next.
pub struct RenderOutcome {
    /// The image is still progressively refining - schedule another frame as
    /// soon as the GPU goes idle.
    pub accumulating: bool,
    /// A file load or pipeline warm-up is in progress - keep the loop
    /// rendering so it finishes and the result appears without input.
    pub loading: bool,
    /// egui's requested delay until the next repaint (`Duration::MAX` = none).
    pub repaint_after: Duration,
}

pub struct Renderer {
    surface: Surface,

    clear: ClearPipeline,
    volume: VolumeRenderer,
    lighting: LightingRenderer,
    line: LineRenderer,
    denoise: Denoiser,
    /// The lighting mode the denoiser's history belongs to.
    denoise_mode: Option<usize>,
    /// Changes from frames skipped while their pipelines compiled.
    pending: Changes,
    ui: UiRenderer,

    asset: Asset,
}

impl Renderer {
    pub fn new(gpu: &Gpu, window: Arc<Window>) -> Self {
        Self {
            ui: UiRenderer::new(gpu, &window),
            surface: Surface::new(gpu, window),

            clear: ClearPipeline::new(gpu),

            volume: VolumeRenderer::new(gpu),
            lighting: LightingRenderer::new(gpu),
            line: LineRenderer::new(gpu),
            denoise: Denoiser::new(gpu),
            denoise_mode: None,
            pending: Changes::default(),

            asset: Asset::new(gpu),
        }
    }

    pub fn ui(&mut self) -> &mut UiRenderer {
        &mut self.ui
    }

    pub fn render(
        &mut self,
        gpu: &Gpu,
        window: &Arc<Window>,
        controller: &mut Controller,
    ) -> RenderOutcome {
        self.surface.maybe_reconfigure(gpu, controller.settings());

        let repaint_after = self.ui.run(gpu, window, |ui| {
            controller.ui(
                ui,
                &mut self.asset,
                window.scale_factor() as f32,
                self.surface
                    .hdr_supported()
                    .then(|| self.surface.hdr_headroom_limit(gpu)),
                self.surface.accumulation(),
            )
        });

        self.asset.update(gpu, controller);

        let changes = std::mem::take(&mut self.pending) | Changes::poll(&self.asset, controller);
        let settings = *controller.settings();

        // A frame whose pipelines aren't all built is skipped: they compile
        // one per frame behind the progress bar, and its changes wait.
        let ready = self.ready(controller, &settings);
        if !ready {
            self.pending = changes;
        }

        // Anything the surface can't see for itself that invalidates the
        // accumulated image. Camera movement is polled here (not covered by
        // `lighting_changed`); the view-independent radiance cascades keep their
        // own gate, so a camera-only move just re-traces per sample.
        let scene_changed = changes.asset | changes.lighting;
        let reshaped = changes.asset | changes.volume | changes.line;
        let scene_dirty = scene_changed | changes.camera;

        let plan = ready.then(|| {
            self.surface
                .plan_accumulation(&settings, scene_dirty, changes.traced)
        });
        let render = plan.as_ref().is_some_and(|plan| plan.render);

        if let Some(plan) = &plan {
            self.asset
                .environment
                .update(gpu, controller, plan.jitter, plan.sample);
        }

        if let Some(frame) = self.surface.frame() {
            let mut cmd = gpu.cmd();

            if render {
                self.clear.dispatch(&mut cmd, frame.color());

                // Clear the combined-mode line-depth target to "far". The opaque
                // line pass overwrites hit pixels; the volume tracer's `min`
                // clamp is a no-op wherever it stays 1.0 (no line, or lines off).
                cmd.begin_render_pass(&RenderPassDescriptor {
                    label: Some("line/depth_clear"),
                    color_attachments: &[
                        Some(frame.line_depth().attachment_clear_far()),
                        Some(frame.motion_depth().attachment_clear_far()),
                    ],
                    ..Default::default()
                });

                let combined = settings.render_mode == RenderMode::Combined;

                let volume_changed = changes.asset || changes.volume;
                let line_changed = changes.asset || changes.line;
                let lighting_changed = volume_changed || line_changed || changes.light;

                // Occupancy pyramid first: the line deposit samples it.
                if line_changed {
                    self.line.transfer(&mut cmd, controller, &self.asset);
                }

                if self.asset.physical_volume.is_some() {
                    // Transfer functions -> lookup tables, occupancy, extinction.
                    if volume_changed {
                        self.volume.transfer(gpu, &mut cmd, &self.asset);
                    }
                    // Neutral line density -> `pv.line_extinction` (a
                    // separate texture the cascades and traced shadow rays read).
                    if line_changed {
                        self.line.deposit(&mut cmd, controller, &self.asset);
                    }
                }

                if lighting_changed {
                    if let Some(pv) = &self.asset.physical_volume {
                        // Primary cascade. Combined: volume + lines. Overlay:
                        // volume only. Sources are baked into each radiance
                        // buffer's `cascade_opts` by `Asset::sync_physical_volume`.
                        if let Some(rad) = &self.asset.radiance {
                            self.lighting.dispatch_for(&mut cmd, &self.asset, rad, pv);
                        }
                        // Overlay only: the line-only cascade.
                        if let Some(rad) = &self.asset.radiance_lines {
                            self.lighting.dispatch_for(&mut cmd, &self.asset, rad, pv);
                        }
                    }
                }

                if combined {
                    // Lines first (opaque, writes depth `s`), then the volume
                    // clamped to it and composited over.
                    self.line
                        .render(gpu, &mut cmd, controller, &self.asset, frame);
                    self.volume
                        .render(gpu, &mut cmd, controller, &self.asset, frame);
                } else {
                    // Volume first, then transparent lines composited on top.
                    self.volume
                        .render(gpu, &mut cmd, controller, &self.asset, frame);
                    self.line
                        .render(gpu, &mut cmd, controller, &self.asset, frame);
                }
            }

            // Fold the fresh sample into the running mean (when accumulating)
            // and hand back the buffer the present/export passes tone map.
            let scene = self
                .surface
                .resolve(gpu, &mut cmd, &settings, render)
                .expect("frame present");

            let scene = if !settings.denoise {
                self.denoise_mode = None;
                self.surface.set_denoised(false);
                scene
            } else if render {
                let mode = self.surface.mode();
                let reset = self.denoise_mode != Some(mode);
                self.denoise_mode = Some(mode);
                self.surface.set_denoised(true);

                self.denoise.dispatch(
                    gpu,
                    &mut cmd,
                    controller,
                    frame,
                    DenoiseInput {
                        scene: frame.color(),
                        mean: scene,
                        samples: match self.surface.accumulation().samples {
                            n if settings.accumulate && n > 1 => n,
                            _ => 0,
                        },
                        changed: scene_changed,
                        reshaped,
                        reset,
                    },
                )
            } else {
                self.denoise.output().unwrap_or(scene)
            };

            self.ui.paint(gpu, &mut cmd, frame);

            // A pending screenshot needs the SDR-composited image. Record the
            // export pass into `cmd`, but only kick off the (blocking, on
            // native) readback *after* `present` has submitted `cmd` - otherwise
            // `gpu.save` copies the export texture before it has been written.
            let mut save_path = None;
            FileStage::on_save(|path| save_path = Some(path));

            if save_path.is_some() {
                self.surface.export(gpu, &mut cmd, frame, scene);
            }

            self.surface.present(gpu, cmd, scene);

            if let Some(path) = save_path {
                let gpu = gpu.clone();
                let texture = frame.export().texture().clone();
                let viewport = controller.viewport();
                spawn_task(async move { gpu.save(path, &texture, viewport).await });
            }
        }

        // Fold any finished convergence reading in and, on the interval, kick off
        // the next readback (the `reduce` pass was just submitted by `present`).
        self.surface.read_metric(gpu, &settings);

        // One pipeline per frame, after submit so native compiles overlap GPU work.
        warmup::step();

        RenderOutcome {
            accumulating: self.surface.accumulating(&settings),
            loading: FileStage::loading() || warmup::pending(),
            repaint_after,
        }
    }
}

impl Renderer {
    /// Whether this frame needs no pipeline that isn't built yet; queues the
    /// ones it does.
    fn ready(&self, controller: &Controller, settings: &Settings) -> bool {
        let radiance = [&self.asset.radiance, &self.asset.radiance_lines];
        let lighting = radiance
            .into_iter()
            .flatten()
            .fold(true, |all, radiance| self.lighting.ready(radiance) & all);

        self.clear.ready()
            & self.surface.ready()
            & self.volume.ready(controller, &self.asset)
            & self.line.ready(controller, &self.asset)
            & lighting
            & (!settings.denoise || self.denoise.ready())
    }
}

/// What changed since the last rendered frame.
#[derive(Default, Clone, Copy)]
struct Changes {
    asset: bool,
    lighting: bool,
    volume: bool,
    line: bool,
    light: bool,
    camera: bool,
    traced: bool,
}

impl Changes {
    fn poll(asset: &Asset, controller: &mut Controller) -> Self {
        Self {
            asset: asset.changed(),
            lighting: controller.lighting_changed(),
            volume: controller.volume_changed(),
            line: controller.line_changed(),
            light: controller.light().changed(),
            camera: controller.take_camera_changed(),
            traced: controller.traced_changed(),
        }
    }
}

impl std::ops::BitOr for Changes {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        Self {
            asset: self.asset | other.asset,
            lighting: self.lighting | other.lighting,
            volume: self.volume | other.volume,
            line: self.line | other.line,
            light: self.light | other.light,
            camera: self.camera | other.camera,
            traced: self.traced | other.traced,
        }
    }
}
