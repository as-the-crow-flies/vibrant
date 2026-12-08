use wgpu::{
    BindGroup, BindGroupDescriptor, BindGroupEntry, BindGroupLayout, BindGroupLayoutDescriptor,
    BindGroupLayoutEntry, BindingResource, BindingType, Buffer, BufferBinding, BufferBindingType,
    BufferDescriptor, BufferUsages, CommandEncoder, ComputePipeline, ShaderStages,
};

use crate::{
    asset::{
        line::{voxel_index::VoxelIndexBuffer, LineBuffer},
        texture::{MipTexture3D, R32Uint},
        tractography::Tractography,
        Asset,
    },
    controller::Controller,
    gpu::{compute_pass, warmup, Gpu, Lazy},
};

/// Segments are voxelized one hash class at a time, so each voxel's list is
/// grouped by class: the line tracer's stochastic tail reads only the classes
/// a pixel can keep.
const CLASSES: u32 = 16;
/// Bytes between classes in the ranges buffer, a valid dynamic uniform offset
/// on every device.
const STRIDE: u32 = 256;

pub struct LinePopulatePipeline {
    count: Lazy<ComputePipeline>,
    scatter: Lazy<ComputePipeline>,
    scan: Lazy<ComputePipeline>,
    populate: Lazy<ComputePipeline>,
    ranges: Buffer,
    ranges_storage: BindGroup,
    ranges_uniform: BindGroup,
}

impl LinePopulatePipeline {
    pub fn new(gpu: &Gpu) -> Self {
        let ranges = gpu.device().create_buffer(&BufferDescriptor {
            label: Some("line/populate/ranges"),
            size: (CLASSES * STRIDE) as u64,
            usage: BufferUsages::STORAGE | BufferUsages::UNIFORM | BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let storage_layout =
            Self::ranges_layout(gpu, BufferBindingType::Storage { read_only: false }, false);
        let uniform_layout = Self::ranges_layout(gpu, BufferBindingType::Uniform, true);
        let ranges_binding = |layout: &BindGroupLayout, size| {
            gpu.device().create_bind_group(&BindGroupDescriptor {
                label: Some("line/populate/ranges"),
                layout,
                entries: &[BindGroupEntry {
                    binding: 0,
                    resource: BindingResource::Buffer(BufferBinding {
                        buffer: &ranges,
                        offset: 0,
                        size,
                    }),
                }],
            })
        };
        let ranges_storage = ranges_binding(&storage_layout, None);
        let ranges_uniform = ranges_binding(&uniform_layout, Some(8.try_into().unwrap()));

        let classify = |name: &'static str, scatter: bool| {
            let layout = storage_layout.clone();
            gpu.lazy(name, move |gpu| {
                gpu.compute(
                    name,
                    &gpu.pipeline_layout(&[&LineBuffer::layout_prepare(gpu), &layout]),
                    &gpu.shader_with(
                        "renderer/line/populate/classify.wgsl",
                        &[("SCATTER", &scatter)],
                    ),
                )
            })
        };

        Self {
            count: classify("Populate::Count", false),
            scatter: classify("Populate::Scatter", true),
            scan: gpu.lazy("Populate::Scan", move |gpu| {
                gpu.compute(
                    "Populate::Scan",
                    &gpu.pipeline_layout(&[
                        &VoxelIndexBuffer::layout_write(gpu),
                        &MipTexture3D::<R32Uint>::layout(gpu),
                    ]),
                    &gpu.shader("renderer/line/populate/scan.wgsl"),
                )
            }),
            populate: gpu.lazy("Populate::Populate", move |gpu| {
                gpu.compute(
                    "Populate::Populate",
                    &gpu.pipeline_layout(&[
                        &VoxelIndexBuffer::layout_write(gpu),
                        &LineBuffer::layout_render(gpu),
                        &Tractography::layout(gpu),
                        &uniform_layout,
                    ]),
                    &gpu.shader("renderer/line/populate/populate.wgsl"),
                )
            }),
            ranges,
            ranges_storage,
            ranges_uniform,
        }
    }

    pub fn ready(&self) -> bool {
        warmup::ready(&[&self.count, &self.scatter, &self.scan, &self.populate])
    }

    fn ranges_layout(
        gpu: &Gpu,
        ty: BufferBindingType,
        has_dynamic_offset: bool,
    ) -> BindGroupLayout {
        gpu.device()
            .create_bind_group_layout(&BindGroupLayoutDescriptor {
                label: Some("line/populate/ranges"),
                entries: &[BindGroupLayoutEntry {
                    binding: 0,
                    visibility: ShaderStages::COMPUTE,
                    ty: BindingType::Buffer {
                        ty,
                        has_dynamic_offset,
                        min_binding_size: None,
                    },
                    count: None,
                }],
            })
    }

    pub fn dispatch(
        &self,
        cmd: &mut CommandEncoder,
        asset: &Asset,
        controller: &Controller,
        line: &LineBuffer,
    ) {
        let settings = controller.settings();
        let resolution = line.occupancy().resolution();

        // Sort the segments by class into LINE_INDEX's second half.
        cmd.clear_buffer(&self.ranges, 0, None);
        let workgroups = line.n_vertices().div_ceil(256).clamp(1, 65535);
        for (label, pipeline) in [
            ("line/populate/count", &self.count),
            ("line/populate/scatter", &self.scatter),
        ] {
            let mut pass = compute_pass(cmd, label);
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, line.binding_prepare(), &[]);
            pass.set_bind_group(1, &self.ranges_storage, &[]);
            pass.dispatch_workgroups(workgroups, 1, 1);
        }

        line.voxel_index().clear(cmd);

        let mut pass = compute_pass(cmd, "line/populate/scan");
        pass.set_pipeline(&self.scan);
        pass.set_bind_group(0, line.voxel_index().binding_write(), &[]);
        pass.set_bind_group(1, line.occupancy().count().binding(), &[]);
        pass.dispatch_workgroups(
            resolution.div_ceil(8),
            resolution.div_ceil(8),
            resolution.div_ceil(4),
        );
        drop(pass);

        for class in 0..CLASSES {
            line.clear_offset(cmd);

            let mut pass = compute_pass(cmd, "line/populate/populate");
            pass.set_pipeline(&self.populate);
            pass.set_bind_group(0, line.voxel_index().binding_write(), &[]);
            pass.set_bind_group(1, line.binding_render(), &[]);
            pass.set_bind_group(2, asset.tractography.binding(), &[]);
            pass.set_bind_group(3, &self.ranges_uniform, &[class * STRIDE]);
            pass.dispatch_workgroups(settings.workgroups, 1, 1);
        }
    }
}
