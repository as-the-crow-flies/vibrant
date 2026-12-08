use std::any::type_name;

use wgpu::{
    BindGroupDescriptor, BindGroupEntry, BindGroupLayout, BindGroupLayoutDescriptor,
    BindGroupLayoutEntry, BindingResource, BindingType, BufferBindingType, ColorTargetState,
    CommandEncoder, FragmentState, MultisampleState, PrimitiveState, PrimitiveTopology,
    RenderPassDescriptor, RenderPipeline, RenderPipelineDescriptor, ShaderStages,
    StorageTextureAccess, TextureViewDimension, VertexState,
};

use crate::{
    asset::{environment::Environment, line::LineBuffer, radiance::GaussianRadianceBuffer, Asset},
    controller::{settings::RenderMode, widgets::rendering::SAMPLES_PER_PIXEL, Controller},
    gpu::{Gpu, Lazy},
    surface::{color::ColorBuffer, layers::LineLayers, Frame},
};

/// Tractography ray-marcher. Composites the nearest fibre crossings (one per
/// sample per pixel) shaded with the shared VMM Disney BRDF (`trace.wgsl`), and
/// stores them as [`LineLayers`]. Both modes draw the same premultiplied image:
///
/// * **Combined**: drawn first; the volume tracer redraws it with the layers
///   composited between its own samples.
/// * **Overlay**: composited over the volume.
pub struct LineRenderPipeline {
    /// Per samples per pixel.
    combined: [Lazy<RenderPipeline>; SAMPLES_PER_PIXEL.len()],
    overlay: [Lazy<RenderPipeline>; SAMPLES_PER_PIXEL.len()],
    layers_layout: BindGroupLayout,
}

impl LineRenderPipeline {
    pub fn new(gpu: &Gpu) -> Self {
        let layers_layout = Self::layers_layout(gpu);
        let layout = gpu.pipeline_layout(&[
            &LineBuffer::layout_trace(gpu),
            &Environment::layout(gpu),
            &GaussianRadianceBuffer::layout(gpu),
            &layers_layout,
        ]);

        // Both variants are MRT (colour + R32Float depth) so the single
        // `fragment` entry point works for either; only target-0 blending and
        // the visit/result in `shader` differ. Overlay ignores the depth output.
        let build = |name: &'static str, layers: u32, blend: ColorTargetState| {
            let layout = layout.clone();
            gpu.lazy(format!("{name}::{layers}spp"), move |gpu| {
                let module = gpu.shader_with(
                    "renderer/line/render/trace.wgsl",
                    &[("LAYERS", &format!("{layers}u"))],
                );

                gpu.device()
                    .create_render_pipeline(&RenderPipelineDescriptor {
                        label: Some(type_name::<Self>()),
                        layout: Some(&layout),
                        vertex: VertexState {
                            module: &module,
                            entry_point: Some("vertex"),
                            buffers: &[],
                            compilation_options: Default::default(),
                        },
                        primitive: PrimitiveState {
                            topology: PrimitiveTopology::TriangleStrip,
                            ..Default::default()
                        },
                        fragment: Some(FragmentState {
                            module: &module,
                            entry_point: Some("fragment"),
                            targets: &[Some(blend.clone()), Some(ColorBuffer::depth_target())],
                            compilation_options: Default::default(),
                        }),
                        multisample: MultisampleState::default(),
                        depth_stencil: None,
                        multiview_mask: None,
                        cache: None,
                    })
            })
        };

        Self {
            combined: SAMPLES_PER_PIXEL
                .map(|n| build("LineTrace::Combined", n, ColorBuffer::target())),
            overlay: SAMPLES_PER_PIXEL
                .map(|n| build("LineTrace::Overlay", n, ColorBuffer::target_premultiplied())),
            layers_layout,
        }
    }

    /// Group 3: the tractography settings and the layers written.
    fn layers_layout(gpu: &Gpu) -> BindGroupLayout {
        let storage = |binding, format| BindGroupLayoutEntry {
            binding,
            visibility: ShaderStages::FRAGMENT,
            ty: BindingType::StorageTexture {
                access: StorageTextureAccess::WriteOnly,
                format,
                view_dimension: TextureViewDimension::D2Array,
            },
            count: None,
        };

        gpu.device()
            .create_bind_group_layout(&BindGroupLayoutDescriptor {
                label: Some(type_name::<Self>()),
                entries: &[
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
                    storage(1, LineLayers::COLOR_FORMAT),
                    storage(2, LineLayers::DEPTH_FORMAT),
                ],
            })
    }

    pub fn ready(&self, controller: &Controller) -> bool {
        self.pipeline(controller).ready()
    }

    fn pipeline(&self, controller: &Controller) -> &Lazy<RenderPipeline> {
        let samples = controller.radiance().samples_index();
        match controller.settings().render_mode {
            RenderMode::Combined => &self.combined[samples],
            RenderMode::Overlay => &self.overlay[samples],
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
        // Overlay+both -> the line-only cascade; otherwise the primary one.
        let radiance = asset.radiance_lines.as_ref().or(asset.radiance.as_ref());
        let (Some(line), Some(radiance)) = (&asset.line, radiance) else {
            return;
        };

        let samples = controller.radiance().samples_index();
        let pipeline = self.pipeline(controller);

        frame.prepare_line_layers(gpu, SAMPLES_PER_PIXEL[samples] + 1);
        let layers = frame.line_layers();
        let binding = gpu.device().create_bind_group(&BindGroupDescriptor {
            label: Some(type_name::<Self>()),
            layout: &self.layers_layout,
            entries: &[
                BindGroupEntry {
                    binding: 0,
                    resource: asset.tractography.buffer().as_entire_binding(),
                },
                BindGroupEntry {
                    binding: 1,
                    resource: BindingResource::TextureView(layers.color()),
                },
                BindGroupEntry {
                    binding: 2,
                    resource: BindingResource::TextureView(layers.depth()),
                },
            ],
        });

        let mut pass = cmd.begin_render_pass(&RenderPassDescriptor {
            label: Some("line/trace"),
            color_attachments: &[
                Some(frame.color().attachment()),
                Some(frame.line_depth().attachment()),
            ],
            ..Default::default()
        });

        let viewport = controller.viewport();
        pass.set_viewport(
            viewport.min.x,
            viewport.min.y,
            viewport.width(),
            viewport.height(),
            0.0,
            1.0,
        );

        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, line.binding_trace(), &[]);
        pass.set_bind_group(1, asset.environment.binding(), &[]);
        pass.set_bind_group(2, radiance.binding(), &[]);
        pass.set_bind_group(3, &binding, &[]);
        pass.draw(0..4, 0..1);
    }
}
