use std::any::type_name;

use wgpu::{
    Color, CommandEncoder, ComputePipeline, LoadOp, Operations, RenderPassColorAttachment,
    RenderPassDescriptor, RenderPipeline, StoreOp,
};

use crate::{
    gpu::{compute_pass, warmup, Gpu, Lazy},
    surface::{accumulate::AccumulateBuffer, color::ColorBuffer, Frame},
};

/// The `accumulate` and `reduce` render/compute pipelines.
pub struct AccumulatePipeline {
    accumulate: Lazy<RenderPipeline>,
    reduce: Lazy<ComputePipeline>,
}

impl AccumulatePipeline {
    pub fn new(gpu: &Gpu) -> Self {
        let accumulate = gpu.lazy("Accumulate", |gpu| {
            gpu.quad(
                type_name::<Self>(),
                &gpu.pipeline_layout(&[
                    &ColorBuffer::layout(gpu),
                    &ColorBuffer::layout(gpu),
                    &AccumulateBuffer::uniform_layout(gpu),
                ]),
                ColorBuffer::target(),
                &gpu.shader("renderer/accumulate/accumulate.wgsl"),
            )
        });

        let reduce = gpu.lazy("Accumulate::Reduce", |gpu| {
            gpu.compute(
                type_name::<Self>(),
                &gpu.pipeline_layout(&[
                    &ColorBuffer::layout(gpu),
                    &ColorBuffer::layout(gpu),
                    &AccumulateBuffer::metric_layout(gpu),
                ]),
                &gpu.shader("renderer/accumulate/reduce.wgsl"),
            )
        });

        Self { accumulate, reduce }
    }

    /// Fold `frame.color()` (this frame's raw sample) into the running mean:
    /// `prev` holds the mean of the earlier samples, the result is written to
    /// `next`. The caller primes the sample count via
    /// [`AccumulateBuffer::set_sample`] first.
    pub fn ready(&self) -> bool {
        warmup::ready(&[&self.accumulate, &self.reduce])
    }

    pub fn accumulate(
        &self,
        cmd: &mut CommandEncoder,
        buffer: &AccumulateBuffer,
        frame: &Frame,
        prev: &ColorBuffer,
        next: &ColorBuffer,
    ) {
        let mut pass = cmd.begin_render_pass(&RenderPassDescriptor {
            label: Some("accumulate/accumulate"),
            color_attachments: &[Some(RenderPassColorAttachment {
                view: next.view(),
                depth_slice: None,
                resolve_target: None,
                ops: Operations {
                    load: LoadOp::Clear(Color::TRANSPARENT),
                    store: StoreOp::Store,
                },
            })],
            ..Default::default()
        });

        pass.set_pipeline(&self.accumulate);
        pass.set_bind_group(0, frame.color().binding(), &[]);
        pass.set_bind_group(1, prev.binding(), &[]);
        pass.set_bind_group(2, buffer.uniform_binding(), &[]);
        pass.draw(0..4, 0..1);
    }

    /// Sum the per-pixel luminance residual between `prev` and `next` into the
    /// metric buffer for readback via
    /// [`crate::surface::accumulate::Accumulator::read_metric`].
    pub fn reduce(
        &self,
        cmd: &mut CommandEncoder,
        buffer: &AccumulateBuffer,
        prev: &ColorBuffer,
        next: &ColorBuffer,
    ) {
        let mut pass = compute_pass(cmd, "accumulate/reduce");

        pass.set_pipeline(&self.reduce);
        pass.set_bind_group(0, prev.binding(), &[]);
        pass.set_bind_group(1, next.binding(), &[]);
        pass.set_bind_group(2, buffer.metric_binding(), &[]);
        pass.dispatch_workgroups(1, 1, 1);
    }
}
