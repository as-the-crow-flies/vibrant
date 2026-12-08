use std::{
    any::type_name,
    ops::{Add, Div},
};

use wgpu::{CommandEncoder, ComputePipeline};

use crate::{
    asset::{
        line::{occupancy::OccupancyBuffer, LineBuffer},
        texture::{MipTexture3D, R32Float},
        tractography::Tractography,
        volume::PhysicalVolume,
    },
    gpu::{compute_pass, warmup, Gpu, Lazy},
};

/// Writes neutral line density (from the occupancy pyramid) into the shared
/// `PhysicalVolume`'s `line_extinction` texture (mip 0), then builds its mip
/// chain. `cascade.wgsl` folds that into its occlusion so the radiance
/// cascade(s) light lines and volume together; the ray traced volume's shadow
/// rays march it too.
pub struct LineDepositPipeline {
    deposit: Lazy<ComputePipeline>,
    mipmap: Lazy<ComputePipeline>,
}

impl LineDepositPipeline {
    pub fn new(gpu: &Gpu) -> Self {
        Self {
            deposit: gpu.lazy(type_name::<Self>(), move |gpu| {
                gpu.compute(
                    type_name::<Self>(),
                    &gpu.pipeline_layout(&[
                        &MipTexture3D::<R32Float>::layout_write(gpu),
                        &OccupancyBuffer::layout_read(gpu),
                        &Tractography::layout(gpu),
                    ]),
                    &gpu.shader("renderer/line/deposit/deposit.wgsl"),
                )
            }),
            mipmap: gpu.lazy("LineDeposit::MipMap", move |gpu| {
                gpu.compute(
                    "LineDeposit::MipMap",
                    &gpu.pipeline_layout(&[&MipTexture3D::<R32Float>::layout_mipmap(gpu)]),
                    &gpu.shader("renderer/line/occupancy/mipmap.wgsl"),
                )
            }),
        }
    }

    pub fn ready(&self) -> bool {
        warmup::ready(&[&self.deposit, &self.mipmap])
    }

    pub fn dispatch(
        &self,
        cmd: &mut CommandEncoder,
        volume: &PhysicalVolume,
        line: &LineBuffer,
        tractography: &Tractography,
    ) {
        let n = volume.size().add(3).div(4);

        let mut pass = compute_pass(cmd, "line/deposit/deposit");

        pass.set_pipeline(&self.deposit);
        pass.set_bind_group(0, volume.line_extinction().binding_write(), &[]);
        pass.set_bind_group(1, line.occupancy().binding(), &[]);
        pass.set_bind_group(2, tractography.binding(), &[]);
        pass.dispatch_workgroups(n.x, n.y, n.z);

        drop(pass);

        volume
            .line_extinction()
            .mipmap(cmd, "line/deposit/mipmap", &self.mipmap);
    }
}
