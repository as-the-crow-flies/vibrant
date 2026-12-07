use std::{any::type_name, cell::Cell, mem::size_of, ops::Shr};

use glam::UVec3;
use wgpu::*;

use crate::gpu::Gpu;

pub struct GaussianRadianceBuffer {
    vmm: Texture,
    phi: Texture,
    irradiance: Texture,
    // Level 0 as the tracers read it: blurred by [1, 4, 1] / 6 per axis.
    _display: [Texture; 3],
    // Cascade 0's lobe selection weights, 4 lobes per texel in 2×2×2 tiles.
    weights: Texture,
    // `CascadeOpts` (include_volume, include_lines, vmm_size, cascade), one
    // slot per level. Combined = (1, 1); overlay volume cascade = (1, 0);
    // overlay line cascade = (0, 1).
    cascade_opts: Buffer,
    cascade_opts_stride: u64,
    vmm_size: Cell<u32>,
    binding: BindGroup,
    binding_mipmap: Vec<BindGroup>,
    // Level 0 → display, display → level 0.
    binding_blur: [BindGroup; 2],
    probes: Vec<UVec3>,
}

impl GaussianRadianceBuffer {
    pub const FORMAT: TextureFormat = TextureFormat::Rgba16Float;
    pub const WEIGHTS_FORMAT: TextureFormat = TextureFormat::Rgba8Unorm;
    pub const LEVELS: u32 = 6;
    const CASCADE_OPTS_SIZE: u64 = 4 * size_of::<u32>() as u64;

    pub fn new(gpu: &Gpu, size: UVec3) -> Self {
        let label = Some(type_name::<Self>());

        let size = size.max(UVec3::splat(2u32.pow(Self::LEVELS)));

        let probes = (0..Self::LEVELS)
            .map(|cascade| size.shr(UVec3::splat(cascade)).max(UVec3::ONE))
            .collect();

        let descriptor = TextureDescriptor {
            label,
            size: Extent3d {
                width: size.x * 4,
                height: size.y * 4,
                depth_or_array_layers: size.z * 2,
            },
            mip_level_count: Self::LEVELS,
            sample_count: 1,
            dimension: TextureDimension::D3,
            format: Self::FORMAT,
            usage: TextureUsages::TEXTURE_BINDING | TextureUsages::STORAGE_BINDING,
            view_formats: &[],
        };

        let phi = gpu.device().create_texture(&descriptor);
        let vmm = gpu.device().create_texture(&descriptor);

        let irradiance = gpu.device().create_texture(&TextureDescriptor {
            label,
            size: Extent3d {
                width: size.x,
                height: size.y,
                depth_or_array_layers: size.z,
            },
            mip_level_count: Self::LEVELS,
            sample_count: 1,
            dimension: TextureDimension::D3,
            format: Self::FORMAT,
            usage: TextureUsages::TEXTURE_BINDING | TextureUsages::STORAGE_BINDING,
            view_formats: &[],
        });

        let level_0 = |texture: &Texture| TextureDescriptor {
            label,
            size: texture.size(),
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D3,
            format: Self::FORMAT,
            usage: TextureUsages::TEXTURE_BINDING | TextureUsages::STORAGE_BINDING,
            view_formats: &[],
        };
        let display =
            [&phi, &vmm, &irradiance].map(|texture| gpu.device().create_texture(&level_0(texture)));
        let view = |texture: &Texture| {
            texture.create_view(&TextureViewDescriptor {
                label,
                base_mip_level: 0,
                mip_level_count: Some(1),
                ..Default::default()
            })
        };

        let weights = gpu.device().create_texture(&TextureDescriptor {
            label,
            size: Extent3d {
                width: size.x * 2,
                height: size.y * 2,
                depth_or_array_layers: size.z * 2,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D3,
            format: Self::WEIGHTS_FORMAT,
            usage: TextureUsages::TEXTURE_BINDING | TextureUsages::STORAGE_BINDING,
            view_formats: &[],
        });
        let weights_view = weights.create_view(&TextureViewDescriptor {
            label,
            ..Default::default()
        });

        let cascade_opts_stride = gpu.device().limits().min_uniform_buffer_offset_alignment as u64;
        let cascade_opts = gpu.device().create_buffer(&BufferDescriptor {
            label,
            size: Self::LEVELS as u64 * cascade_opts_stride,
            usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let cascade_opts_slot = |level: u32| {
            BindingResource::Buffer(BufferBinding {
                buffer: &cascade_opts,
                offset: level as u64 * cascade_opts_stride,
                size: BufferSize::new(Self::CASCADE_OPTS_SIZE),
            })
        };

        let sampler = gpu.device().create_sampler(&SamplerDescriptor {
            label,
            address_mode_u: AddressMode::ClampToEdge,
            address_mode_v: AddressMode::ClampToEdge,
            address_mode_w: AddressMode::ClampToEdge,
            mag_filter: FilterMode::Linear,
            min_filter: FilterMode::Linear,
            mipmap_filter: MipmapFilterMode::Nearest,
            lod_min_clamp: 0.0,
            lod_max_clamp: f32::MAX,
            compare: None,
            anisotropy_clamp: 1,
            border_color: None,
        });

        let binding = gpu.device().create_bind_group(&BindGroupDescriptor {
            label,
            layout: &Self::layout(gpu),
            entries: &[
                BindGroupEntry {
                    binding: 0,
                    resource: BindingResource::TextureView(&view(&display[0])),
                },
                BindGroupEntry {
                    binding: 1,
                    resource: BindingResource::TextureView(&view(&display[1])),
                },
                BindGroupEntry {
                    binding: 2,
                    resource: BindingResource::Sampler(&sampler),
                },
                BindGroupEntry {
                    binding: 3,
                    resource: BindingResource::TextureView(&weights_view),
                },
                BindGroupEntry {
                    binding: 7,
                    resource: cascade_opts_slot(0),
                },
                BindGroupEntry {
                    binding: 8,
                    resource: BindingResource::TextureView(&view(&display[2])),
                },
            ],
        });

        // Level 0 → display and back: the blur's ping-pong.
        let level_0_views: Vec<_> = [&phi, &vmm, &irradiance].into_iter().map(view).collect();
        let display_views: Vec<_> = display.iter().map(view).collect();
        let binding_blur = [
            (&level_0_views, &display_views),
            (&display_views, &level_0_views),
        ]
        .map(|(source, target)| {
            gpu.device().create_bind_group(&BindGroupDescriptor {
                label,
                layout: &Self::layout_blur(gpu),
                entries: &source
                    .iter()
                    .chain(target.iter())
                    .enumerate()
                    .map(|(binding, view)| BindGroupEntry {
                        binding: binding as u32,
                        resource: BindingResource::TextureView(view),
                    })
                    .collect::<Vec<_>>(),
            })
        });

        let binding_mipmap = (0..Self::LEVELS)
            .into_iter()
            .map(|level| {
                let parent = (level + 1) % Self::LEVELS;

                gpu.device().create_bind_group(&BindGroupDescriptor {
                    label,
                    layout: &Self::layout_mipmap(gpu),
                    entries: &[
                        BindGroupEntry {
                            binding: 0,
                            resource: BindingResource::TextureView(&phi.create_view(
                                &TextureViewDescriptor {
                                    label,
                                    base_mip_level: level,
                                    mip_level_count: Some(1),
                                    ..Default::default()
                                },
                            )),
                        },
                        BindGroupEntry {
                            binding: 1,
                            resource: BindingResource::TextureView(&vmm.create_view(
                                &TextureViewDescriptor {
                                    label,
                                    base_mip_level: level,
                                    mip_level_count: Some(1),
                                    ..Default::default()
                                },
                            )),
                        },
                        BindGroupEntry {
                            binding: 2,
                            resource: BindingResource::Sampler(&sampler),
                        },
                        BindGroupEntry {
                            binding: 3,
                            resource: BindingResource::TextureView(&phi.create_view(
                                &TextureViewDescriptor {
                                    label,
                                    base_mip_level: parent,
                                    mip_level_count: Some(1),
                                    ..Default::default()
                                },
                            )),
                        },
                        BindGroupEntry {
                            binding: 4,
                            resource: BindingResource::TextureView(&vmm.create_view(
                                &TextureViewDescriptor {
                                    label,
                                    base_mip_level: parent,
                                    mip_level_count: Some(1),
                                    ..Default::default()
                                },
                            )),
                        },
                        BindGroupEntry {
                            binding: 5,
                            resource: BindingResource::TextureView(&irradiance.create_view(
                                &TextureViewDescriptor {
                                    label,
                                    base_mip_level: level,
                                    mip_level_count: Some(1),
                                    ..Default::default()
                                },
                            )),
                        },
                        BindGroupEntry {
                            binding: 6,
                            resource: BindingResource::TextureView(&irradiance.create_view(
                                &TextureViewDescriptor {
                                    label,
                                    base_mip_level: parent,
                                    mip_level_count: Some(1),
                                    ..Default::default()
                                },
                            )),
                        },
                        BindGroupEntry {
                            binding: 8,
                            resource: cascade_opts_slot(level),
                        },
                        BindGroupEntry {
                            binding: 9,
                            resource: BindingResource::TextureView(&weights_view),
                        },
                    ],
                })
            })
            .collect();

        Self {
            phi,
            vmm,
            irradiance,
            _display: display,
            weights,
            cascade_opts,
            cascade_opts_stride,
            vmm_size: Cell::new(0),
            binding,
            binding_mipmap,
            binding_blur,
            probes,
        }
    }

    pub fn set_cascade_opts(
        &self,
        gpu: &Gpu,
        include_volume: bool,
        include_lines: bool,
        vmm_size: u32,
    ) {
        self.vmm_size.set(vmm_size);

        for level in 0..Self::LEVELS {
            gpu.queue().write_buffer(
                &self.cascade_opts,
                level as u64 * self.cascade_opts_stride,
                bytemuck::cast_slice(&[
                    include_volume as u32,
                    include_lines as u32,
                    vmm_size,
                    level,
                ]),
            );
        }
    }

    pub fn vmm_size(&self) -> u32 {
        self.vmm_size.get()
    }

    pub fn size(&self) -> UVec3 {
        let s = self.gaussian().size();
        UVec3::new(s.width, s.height, s.depth_or_array_layers)
    }

    pub fn binding(&self) -> &BindGroup {
        &self.binding
    }

    /// The blur pass's sources and targets: level 0 → display when `forward`.
    pub fn binding_blur(&self, forward: bool) -> &BindGroup {
        &self.binding_blur[!forward as usize]
    }

    /// Texels of level 0 holding the lobes in use, which the blur runs over:
    /// lobe k sits in tile (k % 4, k / 4 % 4, k / 16).
    pub fn blur_size(&self) -> UVec3 {
        let lobes = self.vmm_size().max(1);
        let tiles = UVec3::new(4.min(lobes), 4.min(lobes.div_ceil(4)), lobes.div_ceil(16));
        self.probes[0] * tiles
    }

    pub fn binding_mipmap(&self, cascade: usize) -> &BindGroup {
        &self.binding_mipmap[cascade]
    }

    pub fn gaussian(&self) -> &Texture {
        &self.vmm
    }

    pub fn radiance(&self) -> &Texture {
        &self.phi
    }

    pub fn irradiance(&self) -> &Texture {
        &self.irradiance
    }

    pub fn probes(&self, cascade: usize) -> UVec3 {
        self.probes[cascade]
    }

    pub fn layout(gpu: &Gpu) -> BindGroupLayout {
        let visibility = ShaderStages::FRAGMENT;

        gpu.device()
            .create_bind_group_layout(&BindGroupLayoutDescriptor {
                label: Some(type_name::<Self>()),
                entries: &[
                    BindGroupLayoutEntry {
                        binding: 0,
                        visibility,
                        ty: BindingType::Texture {
                            sample_type: TextureSampleType::Float { filterable: true },
                            view_dimension: TextureViewDimension::D3,
                            multisampled: false,
                        },
                        count: None,
                    },
                    BindGroupLayoutEntry {
                        binding: 1,
                        visibility,
                        ty: BindingType::Texture {
                            sample_type: TextureSampleType::Float { filterable: true },
                            view_dimension: TextureViewDimension::D3,
                            multisampled: false,
                        },
                        count: None,
                    },
                    BindGroupLayoutEntry {
                        binding: 2,
                        visibility,
                        ty: BindingType::Sampler(SamplerBindingType::Filtering),
                        count: None,
                    },
                    // Lobe selection weights.
                    BindGroupLayoutEntry {
                        binding: 3,
                        visibility,
                        ty: BindingType::Texture {
                            sample_type: TextureSampleType::Float { filterable: true },
                            view_dimension: TextureViewDimension::D3,
                            multisampled: false,
                        },
                        count: None,
                    },
                    BindGroupLayoutEntry {
                        binding: 7,
                        visibility,
                        ty: BindingType::Buffer {
                            ty: BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    },
                    BindGroupLayoutEntry {
                        binding: 8,
                        visibility,
                        ty: BindingType::Texture {
                            sample_type: TextureSampleType::Float { filterable: true },
                            view_dimension: TextureViewDimension::D3,
                            multisampled: false,
                        },
                        count: None,
                    },
                ],
            })
    }

    /// Level 0's lobes and irradiance, then their display copies.
    pub fn layout_blur(gpu: &Gpu) -> BindGroupLayout {
        let texture = BindingType::Texture {
            sample_type: TextureSampleType::Float { filterable: false },
            view_dimension: TextureViewDimension::D3,
            multisampled: false,
        };
        let storage = BindingType::StorageTexture {
            access: StorageTextureAccess::WriteOnly,
            format: Self::FORMAT,
            view_dimension: TextureViewDimension::D3,
        };

        gpu.device()
            .create_bind_group_layout(&BindGroupLayoutDescriptor {
                label: Some(type_name::<Self>()),
                entries: &[texture, texture, texture, storage, storage, storage]
                    .into_iter()
                    .enumerate()
                    .map(|(binding, ty)| BindGroupLayoutEntry {
                        binding: binding as u32,
                        visibility: ShaderStages::COMPUTE,
                        ty,
                        count: None,
                    })
                    .collect::<Vec<_>>(),
            })
    }

    pub fn layout_mipmap(gpu: &Gpu) -> BindGroupLayout {
        gpu.device()
            .create_bind_group_layout(&BindGroupLayoutDescriptor {
                label: Some(type_name::<Self>()),
                entries: &[
                    BindGroupLayoutEntry {
                        binding: 0,
                        visibility: ShaderStages::COMPUTE,
                        ty: BindingType::StorageTexture {
                            access: StorageTextureAccess::WriteOnly,
                            format: Self::FORMAT,
                            view_dimension: TextureViewDimension::D3,
                        },
                        count: None,
                    },
                    BindGroupLayoutEntry {
                        binding: 1,
                        visibility: ShaderStages::COMPUTE,
                        ty: BindingType::StorageTexture {
                            access: StorageTextureAccess::WriteOnly,
                            format: Self::FORMAT,
                            view_dimension: TextureViewDimension::D3,
                        },
                        count: None,
                    },
                    BindGroupLayoutEntry {
                        binding: 2,
                        visibility: ShaderStages::COMPUTE,
                        ty: BindingType::Sampler(SamplerBindingType::Filtering),
                        count: None,
                    },
                    BindGroupLayoutEntry {
                        binding: 3,
                        visibility: ShaderStages::COMPUTE,
                        ty: BindingType::Texture {
                            sample_type: TextureSampleType::Float { filterable: true },
                            view_dimension: TextureViewDimension::D3,
                            multisampled: false,
                        },
                        count: None,
                    },
                    BindGroupLayoutEntry {
                        binding: 4,
                        visibility: ShaderStages::COMPUTE,
                        ty: BindingType::Texture {
                            sample_type: TextureSampleType::Float { filterable: true },
                            view_dimension: TextureViewDimension::D3,
                            multisampled: false,
                        },
                        count: None,
                    },
                    BindGroupLayoutEntry {
                        binding: 5,
                        visibility: ShaderStages::COMPUTE,
                        ty: BindingType::StorageTexture {
                            access: StorageTextureAccess::WriteOnly,
                            format: Self::FORMAT,
                            view_dimension: TextureViewDimension::D3,
                        },
                        count: None,
                    },
                    BindGroupLayoutEntry {
                        binding: 6,
                        visibility: ShaderStages::COMPUTE,
                        ty: BindingType::Texture {
                            sample_type: TextureSampleType::Float { filterable: true },
                            view_dimension: TextureViewDimension::D3,
                            multisampled: false,
                        },
                        count: None,
                    },
                    // CASCADE_OPTS
                    BindGroupLayoutEntry {
                        binding: 8,
                        visibility: ShaderStages::COMPUTE,
                        ty: BindingType::Buffer {
                            ty: BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    },
                    // Lobe selection weights, written by cascade 0.
                    BindGroupLayoutEntry {
                        binding: 9,
                        visibility: ShaderStages::COMPUTE,
                        ty: BindingType::StorageTexture {
                            access: StorageTextureAccess::WriteOnly,
                            format: Self::WEIGHTS_FORMAT,
                            view_dimension: TextureViewDimension::D3,
                        },
                        count: None,
                    },
                ],
            })
    }
}

impl Drop for GaussianRadianceBuffer {
    fn drop(&mut self) {
        self.phi.destroy();
        self.vmm.destroy();
        self.irradiance.destroy();
        self.weights.destroy();
        self.cascade_opts.destroy();
    }
}
