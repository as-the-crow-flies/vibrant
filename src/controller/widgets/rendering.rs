use egui::{ComboBox, Grid, Slider, Ui};
use itertools::Itertools;

use crate::{
    asset::hdri::HdriBuffer,
    controller::{
        camera::Camera,
        components::UIComponents,
        icons,
        settings::{Noise, RenderMode, Settings},
        widgets::util::UiResponseExtensions,
    },
    surface::accumulate::AccumulationStatus,
    util::{ResponseExtentions, Tracked},
};

/// Selectable lightmap (radiance probe grid) resolutions, in probes along the
/// volume's longest axis.
const LIGHTMAP_RESOLUTIONS: [u32; 7] = [64, 96, 128, 160, 192, 224, 256];

/// Selectable lighting lobe counts.
const LOBES: [u32; 3] = [8, 16, 32];

/// Selectable volume samples per pixel.
pub const SAMPLES_PER_PIXEL: [u32; 4] = [1, 2, 4, 8];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Quality {
    Low,
    Medium,
    High,
    Custom,
}

impl Quality {
    const ALL: [Quality; 4] = [
        Quality::Low,
        Quality::Medium,
        Quality::High,
        Quality::Custom,
    ];

    /// `(lightmap resolution, lobes, samples per pixel)` for a preset; `None`
    /// for `Custom`.
    fn preset(self) -> Option<(u32, u32, u32)> {
        match self {
            Quality::Low => Some((64, 8, 2)),
            Quality::Medium => Some((96, 16, 4)),
            Quality::High => Some((128, 32, 8)),
            Quality::Custom => None,
        }
    }
}

const TRACED_STRATEGIES: [&str; 3] = ["MIS", "Environment Only", "Reflection Only"];
const TRACED_FRESNEL: [&str; 2] = ["Per Microfacet", "Mirror"];

/// A combo over `names`, indexed by `value`; true when it changed.
fn combo(ui: &mut Ui, id: &str, value: &mut u32, names: &[&str]) -> bool {
    let mut changed = false;
    ComboBox::from_id_salt(id)
        .selected_text(names[*value as usize])
        .show_ui(ui, |ui| {
            for (index, name) in names.iter().enumerate() {
                changed |= ui.selectable_value(value, index as u32, *name).changed();
            }
        });
    changed
}

#[derive(Debug)]
pub struct RenderingWidget {
    changed: bool,
    /// Only the ray traced image is stale.
    traced_changed: bool,
    quality: Quality,
    lightmap_resolution: u32,
    lobes: u32,
    samples_per_pixel: u32,
    /// While true, HDR strength follows the display's headroom limit. Cleared
    /// when the user drags the slider below the max, re-set if they drag it
    /// back up.
    hdr_headroom_auto: bool,
}

impl Tracked for RenderingWidget {
    fn track(&mut self) {
        self.changed = true;
    }
}

impl Default for RenderingWidget {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderingWidget {
    pub fn new() -> Self {
        Self {
            changed: false,
            traced_changed: false,
            quality: Quality::Medium,
            lightmap_resolution: 96,
            lobes: 16,
            samples_per_pixel: 4,
            hdr_headroom_auto: true,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        ui: &mut Ui,
        hdri: &mut HdriBuffer,
        camera: &mut Camera,
        settings: &mut Settings,
        // `Some(limit)` = HDR available + the max peak the display can drive now.
        hdr_headroom_limit: Option<f32>,
    ) {
        let name = hdri.name().to_owned();
        let names = hdri.names().map(str::to_owned).collect_vec();

        let camera_open = ui.is_new("Rendering.Camera");
        ui.collapse(
            format!("{} Camera", icons::regular::VIDEO_CAMERA),
            camera_open,
            |ui| {
                Grid::new("CameraSettings").num_columns(2).show(ui, |ui| {
                    ui.label("Field of View").on_hover_text(
                        "Camera field of view. Low values flatten perspective; \
                         zero is orthographic. High values exaggerate depth.",
                    );
                    let mut fov = camera.fov();
                    ui.slider(&mut fov, 0.0..=1.0, false).track(self);
                    camera.set_fov(fov);
                    ui.end_row();

                    ui.label("HDR Display").on_hover_text(
                        "Send the image to an HDR display for brighter \
                         highlights, instead of tone-mapping for a standard \
                         display. Unavailable if the display or GPU can't show \
                         HDR.",
                    );
                    ui.horizontal(|ui| {
                        ui.add_enabled(
                            hdr_headroom_limit.is_some(),
                            egui::Checkbox::new(&mut settings.hdr, ""),
                        )
                        .track(self);

                        if let Some(limit) = hdr_headroom_limit {
                            // Default to the display's max; keep following it
                            // until the user drags the slider down.
                            if self.hdr_headroom_auto {
                                settings.hdr_headroom = limit;
                            }
                            settings.hdr_headroom = settings.hdr_headroom.clamp(1.0, limit);

                            let changed = ui
                                .add_enabled_ui(settings.hdr, |ui| {
                                    ui.slider(&mut settings.hdr_headroom, 1.0..=limit, false)
                                        .on_hover_text(
                                            "Peak brightness of the HDR image, as a \
                                             multiple of standard-display white. \
                                             Limited by what the display reports it \
                                             can produce.",
                                        )
                                        .track(self)
                                        .changed()
                                })
                                .inner;
                            if changed {
                                self.hdr_headroom_auto = settings.hdr_headroom >= limit;
                            }
                        }
                    });
                    ui.end_row();
                });
            },
        );

        let environment_open = ui.is_new("Rendering.Environment");
        ui.collapse(
            format!("{} Environment", icons::regular::PANORAMA),
            environment_open,
            |ui| {
                Grid::new("EnvironmentMapGrid")
                    .num_columns(2)
                    .show(ui, |ui| {
                        ui.label("Map")
                            .on_hover_text("360° environment image used to light the scene.");
                        ComboBox::from_id_salt("EnvironmentMapSelect")
                            .selected_text(name)
                            .width(ui.available_width())
                            .show_ui(ui, |ui| {
                                for (index, name) in names.iter().enumerate() {
                                    ui.selectable_value(&mut hdri.index, index, name)
                                        .track(self);
                                }
                            });
                        ui.end_row();

                        ui.label("Strength").on_hover_text(
                            "Brightness of the environment lighting. Raise it \
                             for a brighter scene and stronger highlights.",
                        );
                        ui.slider(&mut hdri.settings_mut().strength, 0.0..=8.0, false)
                            .track(self);
                        ui.end_row();
                    });
            },
        )
        .help(
            "Environment lighting",
            "The scene is lit by a 360° environment image. Pick a built-in map, \
             or use Open to load your own .exr (e.g. from polyhaven.com). \
             Shift + drag in the view to rotate the lighting.",
        );

        let volumes_open = ui.is_new("Rendering.Volumes");
        ui.collapse(
            format!("{} Volumes", icons::regular::BRAIN),
            volumes_open,
            |ui| {
                Grid::new("VolumeRenderSettings")
                    .num_columns(2)
                    .show(ui, |ui| {
                        ui.label("Specular").on_hover_text(
                            "Strength of mirror-like highlights on dense structures \
                         under environment lighting. 0 = matte, 1 = glossy.",
                        );
                        ui.slider(&mut hdri.settings_mut().specular, 0.0..=1.0, false)
                            .track(self);
                        ui.end_row();

                        ui.label("Phase").on_hover_text(
                            "Strength of the light scattered inside the volume \
                         under environment lighting. 0 = surfaces only, 1 = full \
                         translucent glow.",
                        );
                        ui.slider(&mut hdri.settings_mut().phase, 0.0..=1.0, false)
                            .track(self);
                        ui.end_row();

                        ui.label("Roughness").on_hover_text(
                            "How spread-out the specular highlights are. Low = tight, \
                         wet-looking reflections; high = a soft, broad sheen.",
                        );
                        ui.slider(&mut hdri.settings_mut().roughness, 0.0..=1.0, false)
                            .track(self);
                        ui.end_row();
                    });
            },
        );

        let tractography_open = ui.is_new("Rendering.Tractography");
        ui.collapse(
            format!("{} Tractography", icons::regular::PATH),
            tractography_open,
            |ui| {
                Grid::new("TractographyRenderSettings")
                    .num_columns(2)
                    .show(ui, |ui| {
                        ui.label("Render Mode").help(
                            "Render Mode",
                            "How bundles are combined with the volumes.\n\n\
                             Combined — bundles and volume share one lighting pass \
                             and occlude each other, so tracts pass convincingly \
                             behind anatomy.\n\
                             Overlay — bundles are drawn on top of the volume and \
                             stay fully visible, like a see-through schematic.",
                        );
                        ComboBox::from_id_salt("TractographyRenderMode")
                            .selected_text(format!("{}", settings.render_mode))
                            .width(ui.available_width())
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut settings.render_mode,
                                    RenderMode::Combined,
                                    format!("{}", RenderMode::Combined),
                                )
                                .track(self);
                                ui.selectable_value(
                                    &mut settings.render_mode,
                                    RenderMode::Overlay,
                                    format!("{}", RenderMode::Overlay),
                                )
                                .track(self);
                            });
                        ui.end_row();

                        ui.label("Tract Radius")
                            .on_hover_text("Rendered radius of each streamline, in millimetres.");
                        ui.slider(&mut settings.radius, 0.0..=1.0, false)
                            .track(self);
                        ui.end_row();

                        ui.label("Opacity").on_hover_text(
                            "How see-through the bundles are. Below 1 they are \
                             dithered and become smooth as the image accumulates.",
                        );
                        ui.add(Slider::new(&mut settings.alpha, 0.01..=1.0).logarithmic(true))
                            .track(self);
                        ui.end_row();

                        ui.label("Translucency").on_hover_text(
                            "How much light passes through the bundles, lightening \
                             their shadows. 0 = opaque, 1 = no shadows.",
                        );
                        ui.slider(&mut settings.line_translucency, 0.0..=1.0, false)
                            .track(self);
                        ui.end_row();

                        ui.label("Specular").on_hover_text(
                            "Strength of mirror-like highlights on the bundles. \
                             0 = matte, 1 = glossy.",
                        );
                        ui.slider(&mut settings.line_specular, 0.0..=1.0, false)
                            .track(self);
                        ui.end_row();
                    });
            },
        );

        let quality_open = ui.is_new("Rendering.Quality");
        ui.collapse(
            format!("{} Quality", icons::regular::GAUGE),
            quality_open,
            |ui| {
                Grid::new("RadianceSettings").num_columns(2).show(ui, |ui| {
                    ui.label("Preset").on_hover_text(
                        "Overall lighting quality. Higher settings give smoother, \
                     more accurate light and shadows but render more slowly. \
                     Pick \"Custom\" to set the values below yourself.",
                    );
                    ComboBox::from_id_salt("QualityPreset")
                        .selected_text(format!("{:?}", self.quality))
                        .width(ui.available_width())
                        .show_ui(ui, |ui| {
                            for preset in Quality::ALL {
                                if ui
                                    .selectable_value(
                                        &mut self.quality,
                                        preset,
                                        format!("{preset:?}"),
                                    )
                                    .changed()
                                {
                                    if let Some((resolution, lobes, samples)) = preset.preset() {
                                        self.lightmap_resolution = resolution;
                                        self.lobes = lobes;
                                        self.samples_per_pixel = samples;
                                    }
                                    self.track();
                                }
                            }
                        });
                    ui.end_row();

                    let custom = self.quality == Quality::Custom;

                    ui.label("Lightmap Resolution").on_hover_text(
                        "Detail of the lighting grid across the scene. Higher values \
                     resolve finer shadow and lighting detail, at the cost of \
                     speed.",
                    );
                    ui.add_enabled_ui(custom, |ui| {
                        ComboBox::from_id_salt("Resolution")
                            .selected_text(format!("{}", self.lightmap_resolution))
                            .width(ui.available_width())
                            .show_ui(ui, |ui| {
                                for setting in LIGHTMAP_RESOLUTIONS {
                                    ui.selectable_value(
                                        &mut self.lightmap_resolution,
                                        setting,
                                        format!("{setting}"),
                                    )
                                    .track(self);
                                }
                            });
                    });
                    ui.end_row();

                    ui.label("Lighting Lobes").on_hover_text(
                        "How many directions each point uses to gather light. More \
                     lobes give smoother, less noisy lighting but render more \
                     slowly.",
                    );
                    ui.add_enabled_ui(custom, |ui| {
                        ComboBox::from_id_salt("Lobes")
                            .selected_text(format!("{}", self.lobes))
                            .width(ui.available_width())
                            .show_ui(ui, |ui| {
                                for setting in LOBES {
                                    ui.selectable_value(
                                        &mut self.lobes,
                                        setting,
                                        format!("{setting}"),
                                    )
                                    .track(self);
                                }
                            });
                    });
                    ui.end_row();

                    ui.label("Samples per Pixel").on_hover_text(
                        "How many points along each ray through the volume are \
                     lit per frame. More samples give a less noisy image but \
                     render more slowly.",
                    );
                    ui.add_enabled_ui(custom, |ui| {
                        ComboBox::from_id_salt("SamplesPerPixel")
                            .selected_text(format!("{}", self.samples_per_pixel))
                            .width(ui.available_width())
                            .show_ui(ui, |ui| {
                                for setting in SAMPLES_PER_PIXEL {
                                    ui.selectable_value(
                                        &mut self.samples_per_pixel,
                                        setting,
                                        format!("{setting}"),
                                    )
                                    .track(self);
                                }
                            });
                    });
                    ui.end_row();

                    ui.label("Denoise").on_hover_text(
                        "Smooth away the noise while the view moves, by learning \
                     from previous frames how each pixel relates to its \
                     surroundings.",
                    );
                    ui.checkbox(&mut settings.denoise, "").track(self);
                    ui.end_row();
                });
            },
        );
    }

    /// Experimental lighting and accumulation settings, shown in debug builds.
    pub fn show_debug(
        &mut self,
        ui: &mut Ui,
        hdri: &mut HdriBuffer,
        settings: &mut Settings,
        // Live accumulation progress from the renderer.
        accumulation: AccumulationStatus,
    ) {
        let accumulation_open = ui.is_new("Debug.Accumulation");
        ui.collapse(
            format!("{} Accumulation", icons::regular::STACK),
            accumulation_open,
            |ui| {
                let AccumulationStatus {
                    samples,
                    converged,
                    elapsed,
                } = accumulation;

                Grid::new("AccumulationSettings")
                    .num_columns(2)
                    .show(ui, |ui| {
                        ui.label("Enabled").on_hover_text(
                            "While the view is still, blend successive frames to \
                             reduce noise and smooth edges. Rendering pauses \
                             automatically once the image stops changing.",
                        );
                        ui.horizontal(|ui| {
                            ui.checkbox(&mut settings.accumulate, "").track(self);
                            ui.label(if !settings.accumulate {
                                "off".to_owned()
                            } else if let (true, Some(elapsed)) = (converged, elapsed) {
                                format!(
                                    "converged ({samples} samples, {:.2} s)",
                                    elapsed.as_secs_f32()
                                )
                            } else if converged {
                                format!("converged ({samples} samples)")
                            } else {
                                format!("{samples} / {}", settings.max_samples.max(1))
                            });
                        });
                        ui.end_row();

                        ui.label("Max Samples").on_hover_text(
                            "Stop accumulating after this many samples, even if \
                             the image is still noisy.",
                        );
                        ui.add(Slider::new(&mut settings.max_samples, 1..=4096).logarithmic(true))
                            .track(self);
                        ui.end_row();

                        ui.label("Threshold").on_hover_text(
                            "Stop once a new sample changes the image by less than \
                             this fraction on average. Higher = stop sooner.",
                        );
                        ui.add(
                            Slider::new(&mut settings.noise_threshold, 1.0e-4..=1.0e-1)
                                .logarithmic(true)
                                .custom_formatter(|v, _| format!("{v:.1e}")),
                        )
                        .track(self);
                        ui.end_row();

                        ui.label("Noise").on_hover_text(
                            "Random numbers behind each sample. Blue spreads the \
                             error evenly over the screen and over time, so the \
                             image looks cleaner at low sample counts.",
                        );
                        ComboBox::from_id_salt("NoiseSelect")
                            .selected_text(format!("{}", settings.noise))
                            .show_ui(ui, |ui| {
                                for noise in [Noise::White, Noise::Blue] {
                                    ui.selectable_value(
                                        &mut settings.noise,
                                        noise,
                                        format!("{noise}"),
                                    )
                                    .track(self);
                                }
                            });
                        ui.end_row();
                    });
            },
        );

        let lighting_open = ui.is_new("Debug.Lighting");
        ui.collapse(
            format!("{} Lighting", icons::regular::WRENCH),
            lighting_open,
            |ui| {
                Grid::new("AdvancedSettings").num_columns(2).show(ui, |ui| {
                    ui.label("Environment Importance").on_hover_text(
                        "Trace each lighting probe's samples through the \
                     environment's cells, small where it is bright, instead of \
                     spreading them evenly.",
                    );
                    ui.checkbox(&mut hdri.importance_sampling, "").track(self);
                    ui.end_row();

                    ui.label("Prefilter Parent Light").on_hover_text(
                        "Let each lighting probe sample see the coarser probe's \
                     light blurred over the patch of sky it stands for, so small \
                     lights no longer fall between samples and flicker.",
                    );
                    ui.checkbox(&mut hdri.prefilter, "").track(self);
                    ui.end_row();

                    ui.label("Uniform Share").on_hover_text(
                        "Share of the environment's cells spread evenly over all \
                     directions, so probes whose bright directions are blocked \
                     still see the rest of the sky. Shapes the environment fit \
                     and importance sampling.",
                    );
                    ui.slider(&mut hdri.uniform_share, 0.0..=1.0, false)
                        .track(self);
                    ui.end_row();

                    ui.label("Sample Weighting").on_hover_text(
                        "How the environment is cut into cells for the \
                     environment fit and importance sampling. Linear makes cells \
                     smallest at the brightest sources; log spreads them more \
                     evenly.",
                    );
                    if weighting(ui, "SampleWeighting", &mut hdri.log_sample_weights) {
                        self.track();
                    }
                    ui.end_row();

                    ui.label("EM Weighting").on_hover_text(
                        "How the lighting fits and their starting lobes weigh \
                     brightness. Log keeps bright sources from claiming every \
                     lobe; linear follows the radiance itself.",
                    );
                    if weighting(ui, "EmWeighting", &mut hdri.log_weights) {
                        self.track();
                    }
                    ui.end_row();
                });
            },
        );

        let ray_tracing_open = ui.is_new("Debug.RayTracing");
        ui.collapse(
            format!("{} Ray Tracing", icons::regular::LIGHTNING),
            ray_tracing_open,
            |ui| {
                Grid::new("RayTracingSettings")
                    .num_columns(2)
                    .show(ui, |ui| self.show_ray_tracing(ui, hdri, settings));
            },
        );
    }

    fn show_ray_tracing(&mut self, ui: &mut Ui, hdri: &mut HdriBuffer, settings: &mut Settings) {
        // Not tracked: each mode keeps its own accumulated image.
        ui.label("Enabled").on_hover_text(
            "Light the volume by tracing rays to the environment instead of the \
             precomputed lighting: slow to converge, but exact. Both images keep \
             accumulating separately, so you can flip between them to compare.",
        );
        ui.checkbox(&mut settings.ray_traced, "");
        ui.end_row();

        let traced = hdri.settings_mut();

        ui.label("Uniform Share").on_hover_text(
            "Share of the environment rays spread evenly over all directions, so \
             light blocked from the brightest directions still finds the rest of \
             the sky.",
        );
        if ui
            .slider(&mut traced.traced_uniform_share, 0.0..=1.0, false)
            .changed()
        {
            self.traced_changed = true;
        }
        ui.end_row();

        ui.label("Strategy").on_hover_text(
            "How ray directions are picked. MIS combines the reflection lobe and \
             the environment; the others isolate one. Reflection only misses the \
             light scattered inside the volume.",
        );
        if combo(
            ui,
            "TracedStrategy",
            &mut traced.traced_strategy,
            &TRACED_STRATEGIES,
        ) {
            self.traced_changed = true;
        }
        ui.end_row();

        ui.label("Fresnel").on_hover_text(
            "Per microfacet evaluates the reflectance for every reflected ray, as \
             the microfacet model does. Mirror uses the single value at the mirror \
             direction everywhere, as the precomputed lighting does.",
        );
        let mut mirror = settings.mirror_fresnel as u32;
        if combo(ui, "TracedFresnel", &mut mirror, &TRACED_FRESNEL) {
            settings.mirror_fresnel = mirror != 0;
            self.traced_changed = true;
        }
        ui.end_row();
    }

    pub fn changed(&self) -> bool {
        self.changed
    }

    pub fn reset_changed(&mut self) {
        self.changed = false;
        self.traced_changed = false;
    }

    pub fn traced_changed(&self) -> bool {
        self.traced_changed
    }

    /// Target probe count along the volume's longest axis for the radiance
    /// lightmap; the other axes scale to preserve aspect ratio.
    pub fn lightmap_resolution(&self) -> u32 {
        self.lightmap_resolution
    }

    /// Override the lightmap resolution. For headless callers (benches) that
    /// never open the widget.
    pub fn set_lightmap_resolution(&mut self, resolution: u32) {
        self.quality = Quality::Custom;
        self.lightmap_resolution = resolution.max(1);
    }

    pub fn lobes(&self) -> u32 {
        self.lobes
    }

    pub fn samples_per_pixel(&self) -> u32 {
        self.samples_per_pixel
    }

    /// Override the samples per pixel. For headless callers (benches) that
    /// never open the widget.
    pub fn set_samples_per_pixel(&mut self, samples: u32) {
        self.quality = Quality::Custom;
        self.samples_per_pixel = samples;
    }

    /// Override the lobe count. For headless callers (benches) that never open
    /// the widget.
    pub fn set_lobes(&mut self, lobes: u32) {
        self.quality = Quality::Custom;
        self.lobes = lobes;
    }
}

/// A Linear / Log dropdown; true when the choice changed.
fn weighting(ui: &mut Ui, id: &str, log: &mut bool) -> bool {
    let before = *log;

    ComboBox::from_id_salt(id)
        .selected_text(if *log { "Log" } else { "Linear" })
        .width(ui.available_width())
        .show_ui(ui, |ui| {
            ui.selectable_value(log, false, "Linear");
            ui.selectable_value(log, true, "Log");
        });

    *log != before
}
