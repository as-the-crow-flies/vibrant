use std::any::type_name;

use wgpu::{
    AddressMode, BindGroup, BindGroupDescriptor, BindGroupEntry, BindGroupLayout,
    BindGroupLayoutDescriptor, BindGroupLayoutEntry, BindingResource, BindingType, BlendComponent,
    BlendFactor, BlendOperation, BlendState, Color, ColorTargetState, ColorWrites, Extent3d,
    FilterMode, LoadOp, MipmapFilterMode, Operations, RenderPassColorAttachment,
    SamplerBindingType, SamplerDescriptor, ShaderStages, StoreOp, Texture, TextureDescriptor,
    TextureDimension, TextureFormat, TextureSampleType, TextureUsages, TextureView,
    TextureViewDescriptor, TextureViewDimension,
};

use crate::gpu::Gpu;

/// A sampled color target. Three flavors are used per [`crate::surface::Frame`]:
///
/// * the scene buffer ([`Self::new`]) is linear HDR ([`Self::FORMAT`],
///   `rgba16float`) - every renderer writes un-tone-mapped radiance here,
/// * the UI overlay ([`Self::overlay`]) is [`Self::LDR_FORMAT`] and receives
///   the egui paint,
/// * the export buffer ([`Self::export`]) is [`Self::LDR_FORMAT`] plus
///   `COPY_SRC` for screenshot readback.
///
/// All three share [`Self::layout`] so the present pass can sample them the
/// same way.
pub struct ColorBuffer {
    texture: Texture,
    view: TextureView,
    binding: BindGroup,
}

impl ColorBuffer {
    /// Scene buffer format: linear, high dynamic range.
    pub const FORMAT: TextureFormat = TextureFormat::Rgba16Float;
    /// Overlay / export format: 8-bit, sRGB-encoded values (non-sRGB texture).
    pub const LDR_FORMAT: TextureFormat = TextureFormat::Rgba8Unorm;
    /// Combined-mode line-depth format: the near→far lerp fraction of the first
    /// line hit, `textureLoad`-ed by the volume tracer to clamp its far `t`.
    pub const DEPTH_FORMAT: TextureFormat = TextureFormat::R32Float;

    pub fn new(gpu: &Gpu, width: u32, height: u32) -> Self {
        Self::create(
            gpu,
            width,
            height,
            Self::FORMAT,
            TextureUsages::RENDER_ATTACHMENT | TextureUsages::TEXTURE_BINDING,
        )
    }

    /// A scene-format buffer compute passes write, as the denoiser's output.
    pub fn storage(gpu: &Gpu, width: u32, height: u32) -> Self {
        Self::create(
            gpu,
            width,
            height,
            Self::FORMAT,
            TextureUsages::STORAGE_BINDING | TextureUsages::TEXTURE_BINDING,
        )
    }

    pub fn overlay(gpu: &Gpu, width: u32, height: u32) -> Self {
        Self::create(
            gpu,
            width,
            height,
            Self::LDR_FORMAT,
            TextureUsages::RENDER_ATTACHMENT | TextureUsages::TEXTURE_BINDING,
        )
    }

    pub fn export(gpu: &Gpu, width: u32, height: u32) -> Self {
        Self::create(
            gpu,
            width,
            height,
            Self::LDR_FORMAT,
            TextureUsages::RENDER_ATTACHMENT
                | TextureUsages::TEXTURE_BINDING
                | TextureUsages::COPY_SRC,
        )
    }

    /// Single-channel `R32Float` render target sampled via `textureLoad` (no
    /// sampler): the combined-mode line-depth buffer.
    pub fn depth(gpu: &Gpu, width: u32, height: u32) -> Self {
        let label = Some(type_name::<Self>());

        let texture = gpu.device().create_texture(&TextureDescriptor {
            label,
            size: Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format: Self::DEPTH_FORMAT,
            usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });

        let view = texture.create_view(&TextureViewDescriptor {
            label,
            format: Some(Self::DEPTH_FORMAT),
            ..Default::default()
        });

        let binding = gpu.device().create_bind_group(&BindGroupDescriptor {
            label,
            layout: &Self::depth_layout(gpu),
            entries: &[BindGroupEntry {
                binding: 0,
                resource: BindingResource::TextureView(&view),
            }],
        });

        Self {
            texture,
            view,
            binding,
        }
    }

    fn create(
        gpu: &Gpu,
        width: u32,
        height: u32,
        format: TextureFormat,
        usage: TextureUsages,
    ) -> Self {
        let label = Some(type_name::<Self>());

        let texture = gpu.device().create_texture(&TextureDescriptor {
            label,
            size: Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format,
            usage,
            view_formats: &[],
        });

        let view = texture.create_view(&TextureViewDescriptor {
            label,
            format: Some(format),
            ..Default::default()
        });

        let sampler = gpu.device().create_sampler(&SamplerDescriptor {
            label,
            address_mode_u: AddressMode::ClampToEdge,
            address_mode_v: AddressMode::ClampToEdge,
            address_mode_w: AddressMode::ClampToEdge,
            mag_filter: FilterMode::Linear,
            min_filter: FilterMode::Linear,
            mipmap_filter: MipmapFilterMode::Linear,
            ..Default::default()
        });

        let binding = gpu.device().create_bind_group(&BindGroupDescriptor {
            label,
            layout: &Self::layout(gpu),
            entries: &[
                BindGroupEntry {
                    binding: 0,
                    resource: BindingResource::TextureView(&view),
                },
                BindGroupEntry {
                    binding: 1,
                    resource: BindingResource::Sampler(&sampler),
                },
            ],
        });

        Self {
            texture,
            view,
            binding,
        }
    }

    pub fn width(&self) -> u32 {
        self.texture.width()
    }

    pub fn height(&self) -> u32 {
        self.texture.height()
    }

    pub fn texture(&self) -> &Texture {
        &self.texture
    }

    pub fn view(&self) -> &TextureView {
        &self.view
    }

    pub fn binding(&self) -> &BindGroup {
        &self.binding
    }

    pub fn target() -> ColorTargetState {
        ColorTargetState {
            format: Self::FORMAT,
            blend: None,
            write_mask: ColorWrites::all(),
        }
    }

    /// Premultiplied-alpha "over" blending: `dst = src.rgb + dst.rgb·(1−src.a)`.
    /// The volume tracer returns radiance already weighted by coverage, so this
    /// composites it over whatever the (earlier, opaque) line pass wrote.
    pub fn target_premultiplied() -> ColorTargetState {
        ColorTargetState {
            format: Self::FORMAT,
            blend: Some(BlendState::PREMULTIPLIED_ALPHA_BLENDING),
            write_mask: ColorWrites::all(),
        }
    }

    /// Adds the colour and keeps the alpha.
    pub fn target_additive() -> ColorTargetState {
        let add = |src_factor, dst_factor| BlendComponent {
            src_factor,
            dst_factor,
            operation: BlendOperation::Add,
        };
        ColorTargetState {
            format: Self::FORMAT,
            blend: Some(BlendState {
                color: add(BlendFactor::One, BlendFactor::One),
                alpha: add(BlendFactor::Zero, BlendFactor::One),
            }),
            write_mask: ColorWrites::all(),
        }
    }

    /// Render-target state for the [`Self::depth`] line-depth attachment.
    pub fn depth_target() -> ColorTargetState {
        ColorTargetState {
            format: Self::DEPTH_FORMAT,
            blend: None,
            write_mask: ColorWrites::all(),
        }
    }

    /// Clears the line-depth attachment to `1.0` (nothing in front): the volume
    /// tracer's `t1 = min(t1, s)` clamp then becomes a no-op where no line was hit.
    pub fn attachment_clear_far<'a>(&'a self) -> RenderPassColorAttachment<'a> {
        RenderPassColorAttachment {
            view: &self.view,
            depth_slice: None,
            resolve_target: None,
            ops: Operations {
                load: LoadOp::Clear(Color::WHITE),
                store: StoreOp::Store,
            },
        }
    }

    pub fn attachment<'a>(&'a self) -> RenderPassColorAttachment<'a> {
        RenderPassColorAttachment {
            view: &self.view,
            depth_slice: None,
            resolve_target: None,
            ops: Operations {
                load: LoadOp::Load,
                store: StoreOp::Store,
            },
        }
    }

    pub fn attachment_clear<'a>(&'a self) -> RenderPassColorAttachment<'a> {
        RenderPassColorAttachment {
            view: &self.view,
            depth_slice: None,
            resolve_target: None,
            ops: Operations {
                load: LoadOp::Clear(Color::TRANSPARENT),
                store: StoreOp::Store,
            },
        }
    }

    pub fn layout(gpu: &Gpu) -> BindGroupLayout {
        gpu.device()
            .create_bind_group_layout(&BindGroupLayoutDescriptor {
                label: Some(type_name::<Self>()),
                entries: &[
                    BindGroupLayoutEntry {
                        binding: 0,
                        visibility: ShaderStages::COMPUTE | ShaderStages::FRAGMENT,
                        ty: BindingType::Texture {
                            sample_type: TextureSampleType::Float { filterable: true },
                            view_dimension: TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    BindGroupLayoutEntry {
                        binding: 1,
                        visibility: ShaderStages::COMPUTE | ShaderStages::FRAGMENT,
                        ty: BindingType::Sampler(SamplerBindingType::Filtering),
                        count: None,
                    },
                ],
            })
    }

    /// Texture-only (no sampler) layout for the [`Self::depth`] buffer, read
    /// with `textureLoad` since `R32Float` is not filterable.
    pub fn depth_layout(gpu: &Gpu) -> BindGroupLayout {
        gpu.device()
            .create_bind_group_layout(&BindGroupLayoutDescriptor {
                label: Some(type_name::<Self>()),
                entries: &[BindGroupLayoutEntry {
                    binding: 0,
                    visibility: ShaderStages::COMPUTE | ShaderStages::FRAGMENT,
                    ty: BindingType::Texture {
                        sample_type: TextureSampleType::Float { filterable: false },
                        view_dimension: TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                }],
            })
    }
}

impl Drop for ColorBuffer {
    fn drop(&mut self) {
        self.texture.destroy();
    }
}
