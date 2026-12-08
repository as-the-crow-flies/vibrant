pub mod readback;
pub mod warmup;

use std::{
    any::type_name,
    borrow::Cow,
    fmt::Display,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

use bytemuck::Pod;
use egui::Rect;
use futures_channel::oneshot::channel;
use itertools::Itertools;
use wgpu::{
    BindGroup, BindGroupDescriptor, BindGroupEntry, BindGroupLayout, BindingResource, Buffer,
    BufferDescriptor, BufferUsages, ColorTargetState, CommandEncoderDescriptor, ComputePipeline,
    ComputePipelineDescriptor, Extent3d, Features, FragmentState, Limits, MapMode, Origin3d,
    PipelineLayout, PipelineLayoutDescriptor, PollType, PowerPreference, PrimitiveState,
    PrimitiveTopology, RenderPipeline, RenderPipelineDescriptor, RequestAdapterOptions,
    ShaderModule, ShaderModuleDescriptor, ShaderSource, TexelCopyBufferInfo, TexelCopyBufferLayout,
    TexelCopyTextureInfo, Texture, TextureAspect, TextureFormat, VertexState,
};

use crate::renderer::wgsl;

pub use warmup::Lazy;

#[derive(Clone)]
pub struct Gpu {
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
    shader_salt: Arc<AtomicU64>,
}

impl Gpu {
    pub async fn new() -> Result<Self, String> {
        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());

        let adapter = instance
            .request_adapter(&RequestAdapterOptions {
                power_preference: PowerPreference::HighPerformance,
                ..Default::default()
            })
            .await
            .map_err(|error| format!("No GPU adapter found: {error}"))?;

        let info = adapter.get_info();
        log::info!("GPU: {} ({:?})", info.name, info.backend);

        let required_features = Features::FLOAT32_FILTERABLE | Features::SUBGROUP;
        let missing = required_features - adapter.features();

        // wgpu's WebGPU backend never reports SUBGROUP -> patch it
        #[cfg(target_arch = "wasm32")]
        let missing = missing - Features::SUBGROUP;

        if !missing.is_empty() {
            return Err(format!(
                "GPU '{}' ({:?}) lacks required features: {missing:?}\n\
                Try updating your GPU driver. On Windows, build for x86_64 with the MSVC \
                toolchain, which bundles the DXC shader compiler.",
                info.name, info.backend
            ));
        }

        let limits = adapter.limits();

        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some(type_name::<Self>()),
                required_limits: Limits {
                    max_compute_invocations_per_workgroup: 1024,
                    max_compute_workgroup_size_x: 1024,
                    max_buffer_size: limits.max_buffer_size,
                    max_storage_buffer_binding_size: limits.max_storage_buffer_binding_size,
                    max_compute_workgroup_storage_size: 32768,
                    max_storage_buffers_per_shader_stage: 10,
                    max_sampled_textures_per_shader_stage: 48,
                    max_storage_textures_per_shader_stage: 8,
                    ..Default::default()
                },
                required_features,
                ..Default::default()
            })
            .await
            .map_err(|error| {
                format!("Could not create a device on GPU '{}': {error}", info.name)
            })?;

        let gpu = Self {
            instance,
            adapter,
            device,
            queue,
            shader_salt: Arc::default(),
        };

        // `VIBRANT_SHADER_SALT=1` makes this run's shaders miss the driver's
        // shader cache, to test cold startup without clearing it.
        #[cfg(not(target_arch = "wasm32"))]
        if std::env::var("VIBRANT_SHADER_SALT").is_ok_and(|value| !value.is_empty() && value != "0")
        {
            let salt = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(1, |time| time.as_nanos() as u64);
            log::info!("shader salt {salt}: compiling cold");
            gpu.set_shader_salt(salt);
        }

        Ok(gpu)
    }

    pub fn instance(&self) -> &wgpu::Instance {
        &self.instance
    }

    pub fn adapter(&self) -> &wgpu::Adapter {
        &self.adapter
    }

    pub fn device(&self) -> &wgpu::Device {
        &self.device
    }

    pub fn queue(&self) -> &wgpu::Queue {
        &self.queue
    }

    pub fn max_buffer_size(&self) -> u64 {
        self.device()
            .limits()
            .max_storage_buffer_binding_size
            .min(self.device().limits().max_buffer_size)
    }

    /// Makes every following shader distinct from previously compiled ones,
    /// so the driver's shader cache can't serve it. For compile benchmarks;
    /// native only.
    pub fn set_shader_salt(&self, salt: u64) {
        self.shader_salt.store(salt, Ordering::Relaxed);
    }

    /// The root shader at `path` (relative to `src/`).
    pub fn shader(&self, path: &str) -> ShaderModule {
        self.shader_with(path, &[])
    }

    /// The root shader at `path` with the given `const`s overridden.
    pub fn shader_with(&self, path: &str, defines: &[(&str, &dyn Display)]) -> ShaderModule {
        let enable = if cfg!(target_arch = "wasm32") {
            "enable subgroups;\n"
        } else {
            ""
        };

        let source = defines
            .iter()
            .fold(wgsl::source(path).to_string(), |source, (name, value)| {
                wgsl::define(&source, name, *value)
            });

        self.device().create_shader_module(ShaderModuleDescriptor {
            label: Some(path),
            source: self.compact(path, enable.to_string() + &source),
        })
    }

    /// wgpu only strips unused functions from modules with overrides, so
    /// without this every `use`d helper reaches the Metal/DXC compiler.
    #[cfg(not(target_arch = "wasm32"))]
    fn compact(&self, path: &str, source: String) -> ShaderSource<'static> {
        use naga::{compact, Constant, Expression, Literal, Scalar, Span, Type, TypeInner};

        let mut module = naga::front::wgsl::parse_str(&source)
            .unwrap_or_else(|error| panic!("{path}: {}", error.emit_to_string(&source)));
        compact::compact(&mut module, compact::KeepUnused::No);

        // An unused constant survives into the generated source (wgpu doesn't
        // compact without overrides) and so changes the cache key.
        let salt = self.shader_salt.load(Ordering::Relaxed);
        if salt != 0 {
            let ty = module.types.insert(
                Type {
                    name: None,
                    inner: TypeInner::Scalar(Scalar::U32),
                },
                Span::UNDEFINED,
            );
            let init = module
                .global_expressions
                .append(Expression::Literal(Literal::U32(0)), Span::UNDEFINED);
            module.constants.append(
                Constant {
                    name: Some(format!("SALT_{salt}")),
                    ty,
                    init,
                },
                Span::UNDEFINED,
            );
        }

        ShaderSource::Naga(Cow::Owned(module))
    }

    /// Browsers strip unused code themselves.
    #[cfg(target_arch = "wasm32")]
    fn compact(&self, _path: &str, source: String) -> ShaderSource<'static> {
        ShaderSource::Wgsl(Cow::Owned(source))
    }

    /// Defers `build` (typically shader + pipeline creation) to first use or,
    /// once [`Lazy::ready`] queued it, [`warmup::step`].
    pub fn lazy<T: 'static>(
        &self,
        label: impl Display + 'static,
        build: impl FnOnce(&Gpu) -> T + 'static,
    ) -> Lazy<T> {
        let gpu = self.clone();
        Lazy::new(label, move || build(&gpu))
    }

    pub fn compute(
        &self,
        label: &str,
        layout: &PipelineLayout,
        module: &ShaderModule,
    ) -> ComputePipeline {
        self.device()
            .create_compute_pipeline(&ComputePipelineDescriptor {
                label: Some(label),
                layout: Some(layout),
                module,
                entry_point: None,
                // Our compute shaders write workgroup memory before reading it,
                // and the zero fill costs ~5 ms at cascade 0.
                compilation_options: wgpu::PipelineCompilationOptions {
                    zero_initialize_workgroup_memory: false,
                    ..Default::default()
                },
                cache: None,
            })
    }

    pub fn binding(
        &self,
        label: &str,
        layout: &BindGroupLayout,
        entries: Vec<BindingResource>,
    ) -> BindGroup {
        self.device().create_bind_group(&BindGroupDescriptor {
            label: Some(label),
            layout,
            entries: &entries
                .into_iter()
                .enumerate()
                .map(|(binding, resource)| BindGroupEntry {
                    binding: binding as u32,
                    resource,
                })
                .collect_vec(),
        })
    }

    pub fn quad(
        &self,
        label: &str,
        layout: &PipelineLayout,
        target: ColorTargetState,
        module: &ShaderModule,
    ) -> RenderPipeline {
        self.quad_targets(label, layout, &[Some(target)], module)
    }

    pub fn quad_targets(
        &self,
        label: &str,
        layout: &PipelineLayout,
        targets: &[Option<ColorTargetState>],
        module: &ShaderModule,
    ) -> RenderPipeline {
        self.device()
            .create_render_pipeline(&RenderPipelineDescriptor {
                label: Some(label),
                layout: Some(layout),
                vertex: VertexState {
                    module,
                    entry_point: Some("vertex"),
                    buffers: &[],
                    compilation_options: Default::default(),
                },
                primitive: PrimitiveState {
                    topology: PrimitiveTopology::TriangleStrip,
                    ..Default::default()
                },
                fragment: Some(FragmentState {
                    module,
                    entry_point: Some("fragment"),
                    targets,
                    compilation_options: Default::default(),
                }),
                multisample: Default::default(),
                depth_stencil: None,
                multiview_mask: None,
                cache: None,
            })
    }

    pub fn pipeline_layout(&self, layouts: &[&BindGroupLayout]) -> PipelineLayout {
        self.device()
            .create_pipeline_layout(&PipelineLayoutDescriptor {
                label: None,
                bind_group_layouts: &layouts.iter().map(|&layout| Some(layout)).collect_vec(),
                immediate_size: 0,
            })
    }

    pub fn cmd(&self) -> wgpu::CommandEncoder {
        self.device
            .create_command_encoder(&CommandEncoderDescriptor {
                // What GPU captures name work outside a labelled pass (clears).
                label: Some("Unlabelled"),
            })
    }

    pub fn submit(&self, cmd: wgpu::CommandEncoder) {
        self.queue.submit([cmd.finish()]);
    }

    pub fn wait(&self) -> bool {
        self.device
            .poll(PollType::Wait {
                submission_index: None,
                timeout: None,
            })
            .is_ok()
    }

    /// Copies `buffer` to a staging buffer and reads it back. Returns `None`
    /// if the buffer was destroyed before the readback could complete - e.g.
    /// a caller tore down the owning resource while a background readback
    /// (see [`readback::Readback`]) was still in flight. Callers should
    /// treat that as "try again later", not an error.
    pub async fn read_buffer<T: Pod>(&self, buffer: &Buffer) -> Option<Vec<T>> {
        let result = self.device.create_buffer(&BufferDescriptor {
            label: Some("read.result"),
            size: buffer.size(),
            usage: BufferUsages::COPY_DST | BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });

        let mut cmd = self
            .device
            .create_command_encoder(&CommandEncoderDescriptor::default());
        cmd.copy_buffer_to_buffer(buffer, 0, &result, 0, buffer.size());
        self.queue.submit([cmd.finish()]);

        return self.read(&result).await;
    }

    /// See [`Self::read_buffer`] for the meaning of `None`.
    pub async fn read<T: Pod>(&self, buffer: &Buffer) -> Option<Vec<T>> {
        let (sender, receiver) = channel();
        buffer.slice(..).map_async(MapMode::Read, |x| {
            let _ = sender.send(x);
        });

        self.wait();

        receiver.await.ok()?.ok()?;

        let view = buffer.slice(..).get_mapped_range().ok()?;
        Some(bytemuck::cast_slice(&view).to_owned())
    }

    /// Saves `viewport` (in `texture`'s own pixel coordinates, e.g.
    /// `Controller::viewport`) rather than the full texture, so the exported
    /// image matches what's actually shown in the 3D view, excluding UI
    /// panels around it.
    pub async fn save(&self, path: PathBuf, texture: &Texture, viewport: Rect) {
        assert!(texture.format() == TextureFormat::Rgba8Unorm);

        let pixel = 4;

        // `bytes_per_row` must be a multiple of 256, i.e. width a multiple
        // of 64 pixels at 4 bytes/pixel - round down and re-center within
        // the viewport rather than shifting the crop to one edge.
        let raw_width = (viewport.width().round() as u32).min(texture.width());
        let width = (raw_width / 64) * 64;
        let height = (viewport.height().round() as u32).min(texture.height());

        let x = (viewport.min.x.round() as u32 + (raw_width - width) / 2)
            .min(texture.width().saturating_sub(width));
        let y = (viewport.min.y.round() as u32).min(texture.height().saturating_sub(height));

        let result = self.device.create_buffer(&BufferDescriptor {
            label: Some("read.result"),
            size: (width * height * pixel) as u64,
            usage: BufferUsages::COPY_DST | BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });

        let mut cmd = self
            .device
            .create_command_encoder(&CommandEncoderDescriptor::default());
        cmd.copy_texture_to_buffer(
            TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: Origin3d { x, y, z: 0 },
                aspect: TextureAspect::All,
            },
            TexelCopyBufferInfo {
                buffer: &result,
                layout: TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(width * pixel), // Must be multiple of 256
                    rows_per_image: None,
                },
            },
            Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        self.queue.submit([cmd.finish()]);

        let Some(buffer) = self.read::<u8>(&result).await else {
            log::warn!("screenshot: source texture was destroyed before it could be read back");
            return;
        };

        let mut png_bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png_bytes, width, height);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            enc.set_source_chromaticities(png::SourceChromaticities::new(
                (0.31270, 0.32900),
                (0.64000, 0.33000),
                (0.30000, 0.60000),
                (0.15000, 0.06000),
            ));
            let mut writer = enc.write_header().unwrap();
            writer.write_image_data(&buffer).unwrap();
        }

        Self::deliver(path, png_bytes);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn deliver(path: PathBuf, png_bytes: Vec<u8>) {
        std::fs::write(path, png_bytes).expect("failed to write screenshot");
    }

    /// Browsers have no filesystem to write to, so instead we hand the
    /// browser a `Blob` and drive a synthetic `<a download>` click - the
    /// standard way to trigger a file download from script.
    #[cfg(target_arch = "wasm32")]
    fn deliver(path: PathBuf, png_bytes: Vec<u8>) {
        use wasm_bindgen::JsCast;
        use web_sys::{Blob, BlobPropertyBag, Url};

        let filename = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("screenshot.png");

        let array = js_sys::Uint8Array::from(png_bytes.as_slice());
        let parts = js_sys::Array::new();
        parts.push(&array);

        let options = BlobPropertyBag::new();
        options.set_type("image/png");

        let blob = Blob::new_with_u8_array_sequence_and_options(&parts, &options)
            .expect("failed to create screenshot blob");

        let url = Url::create_object_url_with_blob(&blob).expect("failed to create object url");

        let document = web_sys::window()
            .and_then(|window| window.document())
            .expect("no document");
        let anchor = document
            .create_element("a")
            .expect("failed to create anchor")
            .dyn_into::<web_sys::HtmlAnchorElement>()
            .expect("created element was not an anchor");
        anchor.set_href(&url);
        anchor.set_download(filename);

        let body = document.body().expect("no document body");
        body.append_child(&anchor).expect("failed to attach anchor");
        anchor.click();
        body.remove_child(&anchor).expect("failed to detach anchor");

        let _ = Url::revoke_object_url(&url);
    }
}

/// A compute pass labelled by path ("line/occupancy/voxelize"), as GPU captures
/// and `benches/counters.rs` name and group it.
pub fn compute_pass<'a>(cmd: &'a mut wgpu::CommandEncoder, label: &str) -> wgpu::ComputePass<'a> {
    cmd.begin_compute_pass(&wgpu::ComputePassDescriptor {
        label: Some(label),
        ..Default::default()
    })
}
