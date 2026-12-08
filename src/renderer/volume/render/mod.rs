use std::any::type_name;

use wgpu::{
    BindGroup, BindGroupDescriptor, BindGroupEntry, BindGroupLayout, BindGroupLayoutDescriptor,
    BindGroupLayoutEntry, BindingResource, BindingType, BufferBindingType, CommandEncoder,
    RenderPassColorAttachment, RenderPassDescriptor, RenderPipeline, ShaderStages,
    StorageTextureAccess, TextureSampleType, TextureViewDimension,
};

use crate::{
    asset::{
        environment::Environment,
        hdri::HdriBuffer,
        radiance::GaussianRadianceBuffer,
        texture::{MipTexture3D, R32Float},
        volume::PhysicalVolume,
        Asset,
    },
    controller::{widgets::rendering::SAMPLES_PER_PIXEL, Controller},
    gpu::{warmup, Gpu, Lazy},
    surface::{color::ColorBuffer, layers::VolumeHits, Frame},
};

/// The volume tracer in two passes: the march (`trace.wgsl`) picks the
/// collisions and composites the line layers, the shading (`shade.wgsl`) adds
/// their light. In one shader they spilled registers.
pub struct GaussianVolumeRenderer {
    /// Per lighting (cascade, traced, traced with mirror Fresnel), then per
    /// samples per pixel.
    march: [[Lazy<RenderPipeline>; SAMPLES_PER_PIXEL.len()]; 3],
    shade: [[Lazy<RenderPipeline>; SAMPLES_PER_PIXEL.len()]; 3],
    // Group 3, built per dispatch since the frame's textures can resize.
    march_layout: BindGroupLayout,
    shade_layout: BindGroupLayout,
    classified_layout: BindGroupLayout,
}

/// Per lighting: label suffix, TRACED and MIRROR_FRESNEL.
const LIGHTING: [(&str, bool, bool); 3] = [
    ("", false, false),
    ("::Traced", true, false),
    ("::TracedMirror", true, true),
];

impl GaussianVolumeRenderer {
    pub fn new(gpu: &Gpu) -> Self {
        let march_layout = Self::material_layout(gpu, true);
        let shade_layout = Self::material_layout(gpu, false);
        let classified_layout = PhysicalVolume::layout_classified(gpu);

        let pipeline_layout = |material: &BindGroupLayout| {
            gpu.pipeline_layout(&[
                &GaussianRadianceBuffer::layout(gpu),
                &classified_layout,
                &Environment::layout(gpu),
                material,
            ])
        };
        let layouts = [
            pipeline_layout(&march_layout),
            pipeline_layout(&shade_layout),
        ];

        let pipeline = |shade: bool, lighting: usize, samples: u32| {
            let layout = layouts[shade as usize].clone();
            let (suffix, traced, mirror) = LIGHTING[lighting];
            let (name, path) = match shade {
                false => ("GaussianVolumeTrace", "renderer/volume/render/trace.wgsl"),
                true => ("GaussianVolumeShade", "renderer/volume/render/shade.wgsl"),
            };
            let label = format!("{name}{suffix}::{samples}spp");

            gpu.lazy(label.clone(), move |gpu| {
                let targets = match shade {
                    false => vec![
                        Some(ColorBuffer::target()),
                        Some(ColorBuffer::depth_target()),
                    ],
                    true => vec![Some(ColorBuffer::target_additive())],
                };
                gpu.quad_targets(
                    &label,
                    &layout,
                    &targets,
                    &gpu.shader_with(
                        path,
                        &[
                            ("TRACED", &traced),
                            ("MIRROR_FRESNEL", &mirror),
                            ("SLOTS", &format!("{samples}u")),
                        ],
                    ),
                )
            })
        };

        Self {
            march: [0, 1, 2]
                .map(|lighting| SAMPLES_PER_PIXEL.map(|n| pipeline(false, lighting, n))),
            shade: [0, 1, 2].map(|lighting| SAMPLES_PER_PIXEL.map(|n| pipeline(true, lighting, n))),
            march_layout,
            shade_layout,
            classified_layout,
        }
    }

    /// Group 3: the `HdriSettings` uniform, the line depth, the environment
    /// map and line density for the ray traced mode, then the march's line
    /// layers and hits to write, or the shading's hits to read.
    fn material_layout(gpu: &Gpu, march: bool) -> BindGroupLayout {
        let array = |binding, sample_type| BindGroupLayoutEntry {
            binding,
            visibility: ShaderStages::FRAGMENT,
            ty: BindingType::Texture {
                sample_type,
                view_dimension: TextureViewDimension::D2Array,
                multisampled: false,
            },
            count: None,
        };
        let layers = TextureSampleType::Float { filterable: false };
        let frame = match march {
            true => vec![
                array(8, layers),
                array(9, layers),
                BindGroupLayoutEntry {
                    binding: 10,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::StorageTexture {
                        access: StorageTextureAccess::WriteOnly,
                        format: VolumeHits::FORMAT,
                        view_dimension: TextureViewDimension::D2Array,
                    },
                    count: None,
                },
            ],
            false => vec![array(10, TextureSampleType::Uint)],
        };

        gpu.device()
            .create_bind_group_layout(&BindGroupLayoutDescriptor {
                label: Some(type_name::<Self>()),
                entries: &[
                    vec![
                        BindGroupLayoutEntry {
                            binding: 0,
                            visibility: ShaderStages::FRAGMENT,
                            ty: BindingType::Buffer {
                                ty: BufferBindingType::Uniform,
                                has_dynamic_offset: false,
                                min_binding_size: None,
                            },
                            count: None,
                        },
                        BindGroupLayoutEntry {
                            binding: 1,
                            visibility: ShaderStages::FRAGMENT,
                            ty: BindingType::Texture {
                                sample_type: TextureSampleType::Float { filterable: false },
                                view_dimension: TextureViewDimension::D2,
                                multisampled: false,
                            },
                            count: None,
                        },
                        BindGroupLayoutEntry {
                            binding: 2,
                            visibility: ShaderStages::FRAGMENT,
                            ty: BindingType::Texture {
                                sample_type: TextureSampleType::Float { filterable: false },
                                view_dimension: TextureViewDimension::D2,
                                multisampled: false,
                            },
                            count: None,
                        },
                    ],
                    MipTexture3D::<R32Float>::layout_entries(3),
                    frame,
                ]
                .concat(),
            })
    }

    pub fn ready(&self, controller: &Controller) -> bool {
        let (lighting, samples) = (
            Self::lighting(controller),
            controller.radiance().samples_index(),
        );
        warmup::ready(&[
            &self.march[lighting][samples],
            &self.shade[lighting][samples],
        ])
    }

    /// The pipeline row: cascade-lit, ray traced, or ray traced with mirror Fresnel.
    fn lighting(controller: &Controller) -> usize {
        let settings = controller.settings();
        match (settings.ray_traced, settings.mirror_fresnel) {
            (false, _) => 0,
            (true, false) => 1,
            (true, true) => 2,
        }
    }

    pub fn dispatch(
        &self,
        gpu: &Gpu,
        cmd: &mut CommandEncoder,
        asset: &Asset,
        controller: &Controller,
        frame: &Frame,
    ) {
        let (Some(volume), Some(radiance)) = (&asset.physical_volume, &asset.radiance) else {
            return;
        };

        let classified = volume.binding_classified(
            gpu,
            &self.classified_layout,
            &asset.visible_volumes(),
            &asset.masks,
        );

        let samples = controller.radiance().samples_index();
        frame.prepare_line_layers(gpu, SAMPLES_PER_PIXEL[samples] + 1);
        frame.prepare_volume_hits(gpu, SAMPLES_PER_PIXEL[samples]);

        let lighting = Self::lighting(controller);

        let viewport = controller.viewport();
        let mut quad = |label, march: bool, attachments: &[Option<RenderPassColorAttachment>]| {
            let material = self.material_binding(gpu, &asset.hdri, volume, frame, march);
            let mut pass = cmd.begin_render_pass(&RenderPassDescriptor {
                label: Some(label),
                color_attachments: attachments,
                ..Default::default()
            });
            pass.set_viewport(
                viewport.min.x,
                viewport.min.y,
                viewport.width(),
                viewport.height(),
                0.0,
                1.0,
            );
            let pipelines = if march { &self.march } else { &self.shade };
            pass.set_pipeline(&pipelines[lighting][samples]);
            pass.set_bind_group(0, radiance.binding(), &[]);
            pass.set_bind_group(1, &classified, &[]);
            pass.set_bind_group(2, asset.environment.binding(), &[]);
            pass.set_bind_group(3, &material, &[]);
            pass.draw(0..4, 0..1);
        };

        quad(
            "volume/trace",
            true,
            &[
                Some(frame.color().attachment()),
                Some(frame.motion_depth().attachment()),
            ],
        );
        quad("volume/shade", false, &[Some(frame.color().attachment())]);
    }

    fn material_binding(
        &self,
        gpu: &Gpu,
        hdri: &HdriBuffer,
        volume: &PhysicalVolume,
        frame: &Frame,
        march: bool,
    ) -> BindGroup {
        let layers = frame.line_layers();
        let hits = frame.volume_hits();
        let frame_entries = match march {
            true => vec![
                BindGroupEntry {
                    binding: 8,
                    resource: BindingResource::TextureView(layers.color()),
                },
                BindGroupEntry {
                    binding: 9,
                    resource: BindingResource::TextureView(layers.depth()),
                },
                BindGroupEntry {
                    binding: 10,
                    resource: BindingResource::TextureView(hits.view()),
                },
            ],
            false => vec![BindGroupEntry {
                binding: 10,
                resource: BindingResource::TextureView(hits.view()),
            }],
        };
        gpu.device().create_bind_group(&BindGroupDescriptor {
            label: Some(type_name::<Self>()),
            layout: if march {
                &self.march_layout
            } else {
                &self.shade_layout
            },
            entries: &[
                vec![
                    BindGroupEntry {
                        binding: 0,
                        resource: hdri.settings_buffer().as_entire_binding(),
                    },
                    BindGroupEntry {
                        binding: 1,
                        resource: BindingResource::TextureView(frame.line_depth().view()),
                    },
                    BindGroupEntry {
                        binding: 2,
                        resource: BindingResource::TextureView(hdri.map()),
                    },
                ],
                volume.line_extinction().binding_entries(3),
                frame_entries,
            ]
            .concat(),
        })
    }
}
