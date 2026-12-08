use std::any::type_name;

use wgpu::{
    Extent3d, Texture, TextureDescriptor, TextureDimension, TextureFormat, TextureUsages,
    TextureView, TextureViewDescriptor, TextureViewDimension,
};

use crate::gpu::Gpu;

/// The nearest fibre crossings per pixel, front to back: the line tracer writes
/// them and the combined-mode volume tracer composites them between its own
/// samples. Layer `i` holds the shaded colour and opacity, and the near→far
/// fraction of its depth; a depth of 2 ends the list early.
pub struct LineLayers {
    count: u32,
    color: (Texture, TextureView),
    depth: (Texture, TextureView),
}

/// Per pixel, the volume march's collisions for the deferred shading pass:
/// `t` along the ray and the rgb9e5 weight of each sample.
pub struct VolumeHits {
    count: u32,
    hits: (Texture, TextureView),
}

impl VolumeHits {
    pub const FORMAT: TextureFormat = TextureFormat::Rg32Uint;

    pub fn new(gpu: &Gpu, width: u32, height: u32, count: u32) -> Self {
        Self {
            count,
            hits: array(gpu, width, height, count, Self::FORMAT),
        }
    }

    pub fn count(&self) -> u32 {
        self.count
    }

    pub fn view(&self) -> &TextureView {
        &self.hits.1
    }
}

fn array(
    gpu: &Gpu,
    width: u32,
    height: u32,
    count: u32,
    format: TextureFormat,
) -> (Texture, TextureView) {
    let texture = gpu.device().create_texture(&TextureDescriptor {
        label: Some(type_name::<LineLayers>()),
        size: Extent3d {
            width,
            height,
            depth_or_array_layers: count,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: TextureDimension::D2,
        format,
        usage: TextureUsages::STORAGE_BINDING | TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    });
    let view = texture.create_view(&TextureViewDescriptor {
        label: Some(type_name::<LineLayers>()),
        dimension: Some(TextureViewDimension::D2Array),
        ..Default::default()
    });
    (texture, view)
}

impl LineLayers {
    pub const COLOR_FORMAT: TextureFormat = TextureFormat::Rgba16Float;
    pub const DEPTH_FORMAT: TextureFormat = TextureFormat::R32Float;

    pub fn new(gpu: &Gpu, width: u32, height: u32, count: u32) -> Self {
        Self {
            count,
            color: array(gpu, width, height, count, Self::COLOR_FORMAT),
            depth: array(gpu, width, height, count, Self::DEPTH_FORMAT),
        }
    }

    pub fn count(&self) -> u32 {
        self.count
    }

    pub fn color(&self) -> &TextureView {
        &self.color.1
    }

    pub fn depth(&self) -> &TextureView {
        &self.depth.1
    }
}
