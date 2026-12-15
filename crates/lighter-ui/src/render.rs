//! wgpu renderer: one instanced primitive pipeline plus the mosaic compute + instanced draw.
//!
//! A frame is at most one compute dispatch and three draw calls: the `Surface` layer, the
//! mosaic, then every later layer in one range (they are contiguous in the instance buffer). Pipelines for the mosaic compile lazily the first time a mosaic is drawn.
//!
//! Colour handling: the render target is a non-sRGB 8-bit format (or a non-sRGB view of an sRGB
//! surface), so blending happens on sRGB-encoded values, exactly like design tools and
//! browsers: opaque tokens come out as their exact hex values and token alphas match the
//! reference renders. The fragment shader outputs premultiplied alpha.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Instant;

use bytemuck::{Pod, Zeroable};

use crate::cells::CellMirror;
use crate::preview::PreviewUpload;
use crate::scene::{Layer, MosaicBand, Prim, Scene, WindowShape};
use crate::text::{ATLAS_SIZE as GLYPH_ATLAS_SIZE, GlyphUpload};
use crate::theme::color;

#[derive(Debug, thiserror::Error)]
pub enum RenderError {
    #[error("no compatible GPU adapter: {0}")]
    NoAdapter(String),
    #[error("GPU device request failed: {0}")]
    Device(String),
    #[error("surface: {0}")]
    Surface(String),
    #[error("GPU readback failed: {0}")]
    Readback(String),
}

/// Backends tried per platform: DX12 on Windows, Metal on macOS, Vulkan then GL elsewhere.
fn backends() -> wgpu::Backends {
    if cfg!(target_os = "windows") {
        wgpu::Backends::DX12
    } else if cfg!(target_os = "macos") {
        wgpu::Backends::METAL
    } else {
        wgpu::Backends::VULKAN | wgpu::Backends::GL
    }
}

fn backend_stages_for(allowed: wgpu::Backends, split_vulkan_gl: bool) -> Vec<wgpu::Backends> {
    if allowed.is_empty() {
        return Vec::new();
    }
    if !split_vulkan_gl {
        return vec![allowed];
    }
    let mut stages = Vec::with_capacity(2);
    if allowed.contains(wgpu::Backends::VULKAN) {
        stages.push(wgpu::Backends::VULKAN);
    }
    if allowed.contains(wgpu::Backends::GL) {
        stages.push(wgpu::Backends::GL);
    }
    if stages.is_empty() {
        stages.push(allowed);
    }
    stages
}

/// Device, queue and adapter facts shared by the window and headless renderers.
pub struct GpuContext {
    pub instance: wgpu::Instance,
    pub adapter: wgpu::Adapter,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub timestamps: bool,
    pub max_texture: u32,
    /// Set when the device is lost (driver reset); the app rebuilds the context.
    pub lost: Arc<AtomicBool>,
    /// Wake the event loop on failure even when a settled frame needs no polling.
    pub(crate) wake_on_loss: Arc<std::sync::OnceLock<crate::backend::Waker>>,
}

impl GpuContext {
    /// Headless tests may use a software adapter as a reference. The app uses
    /// `renderer_state::initialize` to select and prove a hardware adapter.
    pub fn new() -> Result<GpuContext, RenderError> {
        crate::renderer_state::headless()
    }

    pub(crate) fn allowed_backends() -> wgpu::Backends {
        let base = backends();
        base.with_env() & base
    }

    pub(crate) fn backend_stages(allowed: wgpu::Backends) -> Vec<wgpu::Backends> {
        backend_stages_for(allowed, cfg!(all(unix, not(target_os = "macos"))))
    }

    pub(crate) fn candidates_for(
        display: Option<winit::event_loop::OwnedDisplayHandle>,
        selected: wgpu::Backends,
    ) -> (wgpu::Instance, Vec<wgpu::Adapter>) {
        // Vulkan enumerates without a window display handle; only GL needs it for EGL.
        let mut desc = match display.filter(|_| selected.intersects(wgpu::Backends::GL)) {
            Some(display) => wgpu::InstanceDescriptor::new_with_display_handle(Box::new(display)),
            None => wgpu::InstanceDescriptor::new_without_display_handle(),
        };
        desc.backends = selected;
        desc.flags =
            if cfg!(debug_assertions) { wgpu::InstanceFlags::debugging() } else { wgpu::InstanceFlags::empty() };
        desc.backend_options.dx12.shader_compiler = wgpu::Dx12Compiler::Fxc;
        let instance = wgpu::Instance::new(desc);
        let mut adapters = pollster::block_on(instance.enumerate_adapters(selected));
        adapters.sort_by_key(|adapter| {
            let info = adapter.get_info();
            use wgpu::DeviceType::*;
            let rank = match info.device_type {
                DiscreteGpu => 0,
                IntegratedGpu => 1,
                VirtualGpu => 2,
                Other => 3,
                Cpu => 4,
            };
            (rank, info.backend == wgpu::Backend::Gl)
        });
        (instance, adapters)
    }

    pub(crate) fn from_adapter(instance: wgpu::Instance, adapter: wgpu::Adapter) -> Result<GpuContext, RenderError> {
        let required = wgpu::DownlevelFlags::VERTEX_STORAGE | wgpu::DownlevelFlags::COMPUTE_SHADERS;
        if !adapter.get_downlevel_capabilities().flags.contains(required) {
            return Err(RenderError::NoAdapter("storage buffers or compute unavailable".into()));
        }
        let features = adapter.features();
        let timestamps = features.contains(wgpu::Features::TIMESTAMP_QUERY);
        let mut required_features = wgpu::Features::empty();
        if timestamps {
            required_features |= wgpu::Features::TIMESTAMP_QUERY;
        }
        let adapter_limits = adapter.limits();
        let limits = wgpu::Limits::downlevel_defaults().using_resolution(adapter_limits.clone());
        let limits = wgpu::Limits {
            max_storage_buffer_binding_size: adapter_limits.max_storage_buffer_binding_size.min(256 << 20),
            max_buffer_size: adapter_limits.max_buffer_size.min(256 << 20),
            max_compute_workgroups_per_dimension: adapter_limits.max_compute_workgroups_per_dimension,
            ..limits
        };
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("lighter"),
            required_features,
            required_limits: limits.clone(),
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            ..Default::default()
        }))
        .map_err(|e| RenderError::Device(e.to_string()))?;
        let lost = Arc::new(AtomicBool::new(false));
        let wake_on_loss = Arc::new(std::sync::OnceLock::<crate::backend::Waker>::new());
        let wake = wake_on_loss.clone();
        let flag = lost.clone();
        device.set_device_lost_callback(move |reason, message| {
            tracing::error!(?reason, %message, "GPU device lost");
            flag.store(true, Ordering::SeqCst);
            if let Some(wake) = wake.get() {
                wake.wake();
            }
        });
        let flag = lost.clone();
        let wake = wake_on_loss.clone();
        device.on_uncaptured_error(Arc::new(move |err| {
            tracing::error!(%err, "wgpu error");
            flag.store(true, Ordering::SeqCst);
            if let Some(wake) = wake.get() {
                wake.wake();
            }
        }));
        Ok(GpuContext {
            instance,
            adapter,
            device,
            queue,
            timestamps,
            max_texture: limits.max_texture_dimension_2d,
            lost,
            wake_on_loss,
        })
    }

    pub fn adapter_name(&self) -> String {
        let info = self.adapter.get_info();
        format!("{} ({:?})", info.name, info.backend)
    }

    pub fn is_software_adapter(&self) -> bool {
        crate::renderer_state::software(&self.adapter.get_info())
    }
}

/// The swapchain extent for a window of `px` device pixels. A side beyond the
/// adapter's texture limit renders at one uniform factor `f = limit / longest side`, and the
/// compositor stretches the result to the window: softer, never cropped or distorted. Returns
/// the extent and `f` (1 within the limit); the interface then lays out at scale `s·f`.
pub fn surface_extent(px: (u32, u32), limit: u32) -> ((u32, u32), f32) {
    let longest = px.0.max(px.1);
    if limit == 0 || longest <= limit {
        return ((px.0.max(1), px.1.max(1)), 1.0);
    }
    let f = f64::from(limit) / f64::from(longest);
    let side = |v: u32| ((f64::from(v) * f).round() as u32).clamp(1, limit);
    ((side(px.0), side(px.1)), f as f32)
}

/// The format the primitive pipeline is compiled for before a surface exists. DX12, Metal and
/// Vulkan swapchains all offer it; the app recompiles if the surface disagrees.
pub const PREFERRED_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8Unorm;

/// Picks a non-sRGB 8-bit render format for `caps`: (surface format, view format).
pub fn choose_surface_format(caps: &wgpu::SurfaceCapabilities) -> Option<(wgpu::TextureFormat, wgpu::TextureFormat)> {
    use wgpu::TextureFormat as F;
    for f in [F::Bgra8Unorm, F::Rgba8Unorm] {
        if caps.formats.contains(&f) {
            return Some((f, f));
        }
    }
    for f in [F::Bgra8UnormSrgb, F::Rgba8UnormSrgb] {
        if caps.formats.contains(&f) {
            return Some((f, f.remove_srgb_suffix()));
        }
    }
    caps.formats.first().map(|&f| (f, f.remove_srgb_suffix()))
}

/// Mailbox when available (lowest latency; the app paces at the display refresh), then
/// FifoRelaxed, then Fifo (always supported).
pub fn choose_present_mode(caps: &wgpu::SurfaceCapabilities) -> wgpu::PresentMode {
    use wgpu::PresentMode as P;
    [P::Mailbox, P::FifoRelaxed].into_iter().find(|m| caps.present_modes.contains(m)).unwrap_or(P::Fifo)
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
struct Globals {
    viewport: [f32; 2],
    scale: f32,
    time: f32,
    shape: [f32; 4],
    atlas: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
struct MosaicParams {
    viewport: [f32; 2],
    scale: f32,
    time: f32,
    band_count: u32,
    total_squares: u32,
    alpha: f32,
    reduced: u32,
    shape: [f32; 4],
}

struct MosaicGpu {
    reduce: wgpu::ComputePipeline,
    draw: wgpu::RenderPipeline,
    compute_layout: wgpu::BindGroupLayout,
    draw_layout: wgpu::BindGroupLayout,
    params: wgpu::Buffer,
    bands: wgpu::Buffer,
    bands_cap: usize,
    cells: wgpu::Buffer,
    cells_cap: usize,
    perm: wgpu::Buffer,
    perm_cap: usize,
    perm_generation: Option<u64>,
    squares: wgpu::Buffer,
    squares_cap: usize,
    bind_compute: Option<wgpu::BindGroup>,
    bind_draw: Option<wgpu::BindGroup>,
}

struct Timestamps {
    set: wgpu::QuerySet,
    resolve: wgpu::Buffer,
    readback: wgpu::Buffer,
    pending: Arc<AtomicBool>,
    ready: Arc<std::sync::Mutex<Option<GpuTimes>>>,
    period: f32,
}

/// GPU time of one frame, from timestamp queries.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GpuTimes {
    /// The mosaic reduce pass (0 when no mosaic was drawn).
    pub compute_ms: f64,
    /// The single render pass (surfaces, mosaic squares, overlay, chrome).
    pub render_ms: f64,
    /// First timestamp to last, including any gap between the passes.
    pub total_ms: f64,
}

/// Frame statistics for probes and the perf test.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FrameStats {
    pub prims: usize,
    pub squares: u32,
    pub draw_calls: u32,
    pub encode_ms: f64,
}

/// The primitive shader. Its "core" variant drops the media kinds (`IMAGE`, `DEVELOP`) between
/// `// @media-begin` and `// @media-end`; it compiles several times faster under FXC, so the
/// first frame waits only for it while the full pipeline compiles on a background thread.
const PRIM_WGSL: &str = concat!(include_str!("shaders/activity.wgsl"), "\n", include_str!("shaders/prim.wgsl"));
const MOSAIC_WGSL: &str = concat!(include_str!("shaders/activity.wgsl"), "\n", include_str!("shaders/mosaic.wgsl"));

fn prim_core_source() -> String {
    let mut out = String::with_capacity(PRIM_WGSL.len());
    let mut skipping = false;
    for line in PRIM_WGSL.lines() {
        match line.trim() {
            "// @media-begin" => skipping = true,
            "// @media-end" => skipping = false,
            _ if !skipping => {
                out.push_str(line);
                out.push('\n');
            }
            _ => {}
        }
    }
    out
}

fn prim_pipeline(
    device: &wgpu::Device,
    layout: &wgpu::PipelineLayout,
    source: String,
    label: &str,
    format: wgpu::TextureFormat,
) -> wgpu::RenderPipeline {
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: &module,
            entry_point: Some("vs_main"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        primitive: wgpu::PrimitiveState { topology: wgpu::PrimitiveTopology::TriangleStrip, ..Default::default() },
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: &module,
            entry_point: Some("fs_main"),
            compilation_options: Default::default(),
            targets: &premultiplied_target(format),
        }),
        multiview_mask: None,
        cache: None,
    })
}

/// The full primitive pipeline: compiling in the background, then ready.
enum FullPipeline {
    Compiling(mpsc::Receiver<wgpu::RenderPipeline>),
    Ready(wgpu::RenderPipeline),
}

pub struct Renderer {
    format: wgpu::TextureFormat,
    prim_core: wgpu::RenderPipeline,
    prim_full: FullPipeline,
    prim_pipeline_layout: wgpu::PipelineLayout,
    prim_layout: wgpu::BindGroupLayout,
    globals: wgpu::Buffer,
    prims: wgpu::Buffer,
    prims_cap: usize,
    glyph_atlas: wgpu::Texture,
    preview_atlas: wgpu::Texture,
    preview_size: u32,
    /// Hold a reference to each source so pointer identity survives across frames.
    loupe: [Option<(Arc<[u8]>, wgpu::Texture)>; 2],
    sampler: wgpu::Sampler,
    prim_bind: wgpu::BindGroup,
    mosaic: Option<MosaicGpu>,
    timestamps: Option<Timestamps>,
    profiling: bool,
    software_adapter: bool,
    staging: Vec<Prim>,
}

fn storage_entry(binding: u32, visibility: wgpu::ShaderStages, read_only: bool) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only },
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

fn uniform_entry(binding: u32, visibility: wgpu::ShaderStages) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

fn texture_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

fn premultiplied_target(format: wgpu::TextureFormat) -> [Option<wgpu::ColorTargetState>; 1] {
    [Some(wgpu::ColorTargetState {
        format,
        blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
        write_mask: wgpu::ColorWrites::ALL,
    })]
}

fn r8_texture(device: &wgpu::Device, label: &str, w: u32, h: u32) -> wgpu::Texture {
    sampled_texture(device, label, w, h, wgpu::TextureFormat::R8Unorm)
}

fn sampled_texture(device: &wgpu::Device, label: &str, w: u32, h: u32, format: wgpu::TextureFormat) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
        texture_binding_view_dimension: None,
    })
}

fn storage_buffer(device: &wgpu::Device, label: &str, bytes: u64, extra: wgpu::BufferUsages) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size: bytes.max(16),
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST | extra,
        mapped_at_creation: false,
    })
}

fn write_r8(queue: &wgpu::Queue, texture: &wgpu::Texture, x: u32, y: u32, w: u32, h: u32, data: &[u8]) {
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d { x, y, z: 0 },
            aspect: wgpu::TextureAspect::All,
        },
        data,
        wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(w), rows_per_image: Some(h) },
        wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
    );
}

impl Renderer {
    /// Compiles the core primitive pipeline for `format` and starts compiling the full one on a
    /// background thread (the mosaic compiles on first use).
    pub fn new(gpu: &GpuContext, format: wgpu::TextureFormat) -> Renderer {
        let device = &gpu.device;
        let vf = wgpu::ShaderStages::VERTEX_FRAGMENT;
        let prim_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("prim"),
            entries: &[
                uniform_entry(0, vf),
                storage_entry(1, vf, true),
                texture_entry(2),
                texture_entry(3),
                texture_entry(5),
                texture_entry(6),
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("prim"),
            bind_group_layouts: &[Some(&prim_layout)],
            immediate_size: 0,
        });
        let (tx, rx) = mpsc::channel();
        let (full_device, full_layout) = (device.clone(), layout.clone());
        let spawned = std::thread::Builder::new().name("lighter-shader-compile".into()).spawn(move || {
            let _ = tx.send(prim_pipeline(&full_device, &full_layout, PRIM_WGSL.to_owned(), "prim (full)", format));
        });
        let prim_full = match spawned {
            Ok(_) => FullPipeline::Compiling(rx),
            Err(_) => FullPipeline::Ready(prim_pipeline(device, &layout, PRIM_WGSL.to_owned(), "prim (full)", format)),
        };
        let prim_core = prim_pipeline(device, &layout, prim_core_source(), "prim (core)", format);
        let globals = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("globals"),
            size: std::mem::size_of::<Globals>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let prims_cap = 1024;
        let prims = storage_buffer(
            device,
            "prims",
            (prims_cap * std::mem::size_of::<Prim>()) as u64,
            wgpu::BufferUsages::empty(),
        );
        let glyph_atlas = r8_texture(device, "glyph atlas", GLYPH_ATLAS_SIZE, GLYPH_ATLAS_SIZE);
        // The preview atlas is allocated when the first preview arrives (idle memory budget).
        let preview_atlas = r8_texture(device, "preview atlas", 1, 1);
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("linear"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let prim_bind = Self::make_prim_bind(
            device,
            &prim_layout,
            &globals,
            &prims,
            [&glyph_atlas, &preview_atlas, &preview_atlas, &preview_atlas],
            &sampler,
        );
        let timestamps = gpu.timestamps.then(|| Timestamps {
            set: device.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("frame"),
                ty: wgpu::QueryType::Timestamp,
                count: 4,
            }),
            // Compute pair at offset 0, render pair at 256 (QUERY_RESOLVE_BUFFER_ALIGNMENT).
            resolve: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("timestamps"),
                size: 512,
                usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            }),
            readback: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("timestamps readback"),
                size: 512,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }),
            pending: Arc::new(AtomicBool::new(false)),
            ready: Arc::new(std::sync::Mutex::new(None)),
            period: gpu.queue.get_timestamp_period(),
        });
        Renderer {
            format,
            prim_core,
            prim_full,
            prim_pipeline_layout: layout,
            prim_layout,
            globals,
            prims,
            prims_cap,
            glyph_atlas,
            preview_atlas,
            preview_size: 1,
            loupe: [None, None],
            sampler,
            prim_bind,
            mosaic: None,
            timestamps,
            profiling: false,
            software_adapter: gpu.is_software_adapter(),
            staging: Vec::new(),
        }
    }

    fn make_prim_bind(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        globals: &wgpu::Buffer,
        prims: &wgpu::Buffer,
        textures: [&wgpu::Texture; 4],
        sampler: &wgpu::Sampler,
    ) -> wgpu::BindGroup {
        let [gv, pv, left, right] = textures.map(|texture| texture.create_view(&Default::default()));
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("prim"),
            layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: globals.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: prims.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(&gv) },
                wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(&pv) },
                wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::Sampler(sampler) },
                wgpu::BindGroupEntry { binding: 5, resource: wgpu::BindingResource::TextureView(&left) },
                wgpu::BindGroupEntry { binding: 6, resource: wgpu::BindingResource::TextureView(&right) },
            ],
        })
    }

    fn rebind_prims(&mut self, device: &wgpu::Device) {
        self.prim_bind = Self::make_prim_bind(
            device,
            &self.prim_layout,
            &self.globals,
            &self.prims,
            [
                &self.glyph_atlas,
                &self.preview_atlas,
                self.loupe[0].as_ref().map_or(&self.preview_atlas, |(_, t)| t),
                self.loupe[1].as_ref().map_or(&self.preview_atlas, |(_, t)| t),
            ],
            &self.sampler,
        );
    }

    /// Upload once when a comparison opens. Closing it drops the textures even if the
    /// session stays open. Moving the divider or zooming changes only the two quads.
    fn sync_loupe(&mut self, gpu: &GpuContext, scene: &Scene) {
        let mut changed = false;
        for (slot, image) in self.loupe.iter_mut().zip(&scene.images) {
            let Some(image) = image else {
                changed |= slot.take().is_some();
                continue;
            };
            if slot.as_ref().is_some_and(|(data, _)| Arc::ptr_eq(data, &image.rgba)) {
                continue;
            }
            let (w, h) = (image.width, image.height);
            let texture = sampled_texture(&gpu.device, "loupe", w, h, wgpu::TextureFormat::Rgba8Unorm);
            gpu.queue.write_texture(
                texture.as_image_copy(),
                &image.rgba,
                wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(w * 4), rows_per_image: Some(h) },
                texture.size(),
            );
            *slot = Some((image.rgba.clone(), texture));
            changed = true;
        }
        if changed {
            self.rebind_prims(&gpu.device);
        }
    }

    pub fn format(&self) -> wgpu::TextureFormat {
        self.format
    }

    /// The full primitive pipeline, waiting for its background compile if a frame needs it
    /// before it finished (only possible within the first few hundred ms after launch).
    fn full_pipeline(&mut self, device: &wgpu::Device) -> &wgpu::RenderPipeline {
        if let FullPipeline::Compiling(rx) = &self.prim_full {
            let pipeline = rx.recv().unwrap_or_else(|_| {
                prim_pipeline(device, &self.prim_pipeline_layout, PRIM_WGSL.to_owned(), "prim (full)", self.format)
            });
            self.prim_full = FullPipeline::Ready(pipeline);
        }
        match &self.prim_full {
            FullPipeline::Ready(p) => p,
            FullPipeline::Compiling(_) => &self.prim_core,
        }
    }

    /// Measures GPU time per frame with timestamp queries (when the adapter supports them).
    pub fn set_profiling(&mut self, on: bool) {
        self.profiling = on && self.timestamps.is_some();
    }

    pub fn profiling_supported(&self) -> bool {
        self.timestamps.is_some()
    }

    pub fn is_software_adapter(&self) -> bool {
        self.software_adapter
    }

    /// GPU milliseconds of the most recently read-back frame.
    pub fn take_gpu_time_ms(&mut self) -> Option<f64> {
        self.take_gpu_times().map(|t| t.total_ms)
    }

    /// Per-pass GPU times of the most recently read-back frame.
    pub fn take_gpu_times(&mut self) -> Option<GpuTimes> {
        let ts = self.timestamps.as_ref()?;
        ts.ready.lock().ok()?.take()
    }

    pub fn upload_glyphs(&mut self, gpu: &GpuContext, uploads: Vec<GlyphUpload>) {
        for u in uploads {
            write_r8(&gpu.queue, &self.glyph_atlas, u.x, u.y, u.w, u.h, &u.data);
        }
    }

    /// Copies previews into the atlas, allocating it at `atlas_size` on first use.
    pub fn upload_previews(&mut self, gpu: &GpuContext, atlas_size: u32, uploads: Vec<PreviewUpload>) {
        if uploads.is_empty() {
            return;
        }
        if self.preview_size != atlas_size {
            self.preview_atlas = r8_texture(&gpu.device, "preview atlas", atlas_size, atlas_size);
            self.preview_size = atlas_size;
            self.rebind_prims(&gpu.device);
        }
        for u in uploads {
            write_r8(&gpu.queue, &self.preview_atlas, u.x, u.y, u.w, u.h, &u.data);
        }
    }

    /// Releases the preview atlas (session cleared).
    pub fn release_previews(&mut self, gpu: &GpuContext) {
        if self.preview_size != 1 {
            self.preview_atlas = r8_texture(&gpu.device, "preview atlas", 1, 1);
            self.preview_size = 1;
            self.rebind_prims(&gpu.device);
        }
    }

    fn mosaic_gpu(&mut self, gpu: &GpuContext) -> &mut MosaicGpu {
        let format = self.format;
        self.mosaic.get_or_insert_with(|| {
            let device = &gpu.device;
            let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("mosaic.wgsl"),
                source: wgpu::ShaderSource::Wgsl(MOSAIC_WGSL.into()),
            });
            let cs = wgpu::ShaderStages::COMPUTE;
            let vs = wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT;
            let compute_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("mosaic reduce"),
                entries: &[
                    uniform_entry(0, cs),
                    storage_entry(1, cs, true),
                    storage_entry(2, cs, true),
                    storage_entry(3, cs, true),
                    storage_entry(4, cs, false),
                ],
            });
            let draw_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("mosaic draw"),
                entries: &[uniform_entry(0, vs), storage_entry(1, vs, true), storage_entry(5, vs, true)],
            });
            let reduce = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("mosaic reduce"),
                layout: Some(&device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("mosaic reduce"),
                    bind_group_layouts: &[Some(&compute_layout)],
                    immediate_size: 0,
                })),
                module: &module,
                entry_point: Some("reduce"),
                compilation_options: Default::default(),
                cache: None,
            });
            let draw = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("mosaic draw"),
                layout: Some(&device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("mosaic draw"),
                    bind_group_layouts: &[Some(&draw_layout)],
                    immediate_size: 0,
                })),
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some("vs_square"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleStrip,
                    ..Default::default()
                },
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some("fs_square"),
                    compilation_options: Default::default(),
                    targets: &premultiplied_target(format),
                }),
                multiview_mask: None,
                cache: None,
            });
            MosaicGpu {
                reduce,
                draw,
                compute_layout,
                draw_layout,
                params: device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("mosaic params"),
                    size: std::mem::size_of::<MosaicParams>() as u64,
                    usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                }),
                bands: storage_buffer(device, "bands", 64 * 80, wgpu::BufferUsages::empty()),
                bands_cap: 64,
                cells: storage_buffer(device, "cells", 4096 * 4, wgpu::BufferUsages::empty()),
                cells_cap: 4096,
                perm: storage_buffer(device, "permutation", 16, wgpu::BufferUsages::empty()),
                perm_cap: 4,
                perm_generation: None,
                squares: storage_buffer(device, "squares", 4096 * 4, wgpu::BufferUsages::empty()),
                squares_cap: 4096,
                bind_compute: None,
                bind_draw: None,
            }
        })
    }

    /// Uploads the cell pages changed since the last frame (whole buffer after growth).
    pub fn sync_cells(&mut self, gpu: &GpuContext, mirror: &mut CellMirror) {
        let len = mirror.len();
        let m = self.mosaic_gpu(gpu);
        if len > m.cells_cap {
            m.cells_cap = len.next_power_of_two().max(4096);
            m.cells = storage_buffer(&gpu.device, "cells", (m.cells_cap * 4) as u64, wgpu::BufferUsages::empty());
            m.bind_compute = None;
            mirror.take_dirty_ranges();
            gpu.queue.write_buffer(&m.cells, 0, bytemuck::cast_slice(mirror.cells()));
            return;
        }
        for range in mirror.take_dirty_ranges() {
            let end = range.end.min(len);
            if range.start < end {
                gpu.queue.write_buffer(
                    &m.cells,
                    (range.start * 4) as u64,
                    bytemuck::cast_slice(&mirror.cells()[range.start..end]),
                );
            }
        }
    }

    /// Uploads the file permutation (files ordered by band) when its generation changes.
    pub fn sync_permutation(&mut self, gpu: &GpuContext, generation: u64, perm: &[u32]) {
        let m = self.mosaic_gpu(gpu);
        if m.perm_generation == Some(generation) {
            return;
        }
        m.perm_generation = Some(generation);
        if perm.is_empty() {
            return;
        }
        if perm.len() > m.perm_cap {
            m.perm_cap = perm.len().next_power_of_two();
            m.perm = storage_buffer(&gpu.device, "permutation", (m.perm_cap * 4) as u64, wgpu::BufferUsages::empty());
            m.bind_compute = None;
        }
        gpu.queue.write_buffer(&m.perm, 0, bytemuck::cast_slice(perm));
    }

    /// Encodes and submits one frame into `view` (`size_px` must match the view).
    pub fn draw(
        &mut self,
        gpu: &GpuContext,
        view: &wgpu::TextureView,
        scene: &Scene,
        reduced_motion: bool,
    ) -> FrameStats {
        let started = Instant::now();
        let device = &gpu.device;
        self.sync_loupe(gpu, scene);
        let (w, h) = scene.size_px;
        let shape = match scene.shape {
            WindowShape::Os => [0.0, w as f32, h as f32, 0.0],
            WindowShape::Shader { radius } => [radius * scene.scale, w as f32, h as f32, 0.0],
        };
        let time = (f64::from(scene.time) % 3600.0) as f32;
        let globals = Globals {
            viewport: [w as f32, h as f32],
            scale: scene.scale,
            time,
            shape,
            atlas: [
                GLYPH_ATLAS_SIZE as f32,
                GLYPH_ATLAS_SIZE as f32,
                self.preview_size as f32,
                self.preview_size as f32,
            ],
        };
        gpu.queue.write_buffer(&self.globals, 0, bytemuck::bytes_of(&globals));

        self.staging.clear();
        let surface_len = scene.layer(Layer::Surface).len();
        for layer in Layer::ORDER {
            self.staging.extend_from_slice(scene.layer(layer));
        }
        let total = self.staging.len();
        if total > self.prims_cap {
            self.prims_cap = total.next_power_of_two();
            self.prims = storage_buffer(
                device,
                "prims",
                (self.prims_cap * std::mem::size_of::<Prim>()) as u64,
                wgpu::BufferUsages::empty(),
            );
            self.rebind_prims(device);
        }
        if total > 0 {
            gpu.queue.write_buffer(&self.prims, 0, bytemuck::cast_slice(&self.staging));
        }

        let profiling = self.profiling && self.timestamps.as_ref().is_some_and(|t| !t.pending.load(Ordering::Acquire));
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("frame") });
        let mut draw_calls = 0;
        let mut squares = 0;

        let mosaic = scene.mosaic.as_ref().filter(|m| m.total_squares > 0 && !m.bands.is_empty() && m.alpha > 0.0);
        if let Some(md) = mosaic {
            squares = md.total_squares;
            let ts = self.timestamps.as_ref().filter(|_| profiling).map(|t| t.set.clone());
            let m = self.mosaic_gpu(gpu);
            if md.bands.len() > m.bands_cap {
                m.bands_cap = md.bands.len().next_power_of_two();
                m.bands = storage_buffer(
                    device,
                    "bands",
                    (m.bands_cap * std::mem::size_of::<MosaicBand>()) as u64,
                    wgpu::BufferUsages::empty(),
                );
                m.bind_compute = None;
                m.bind_draw = None;
            }
            if md.total_squares as usize > m.squares_cap {
                m.squares_cap = (md.total_squares as usize).next_power_of_two();
                m.squares = storage_buffer(device, "squares", (m.squares_cap * 4) as u64, wgpu::BufferUsages::empty());
                m.bind_compute = None;
                m.bind_draw = None;
            }
            let params = MosaicParams {
                viewport: [w as f32, h as f32],
                scale: scene.scale,
                time: md.time,
                band_count: md.bands.len() as u32,
                total_squares: md.total_squares,
                alpha: md.alpha,
                reduced: u32::from(reduced_motion),
                shape,
            };
            gpu.queue.write_buffer(&m.params, 0, bytemuck::bytes_of(&params));
            gpu.queue.write_buffer(&m.bands, 0, bytemuck::cast_slice(&md.bands));
            let bind_compute = m.bind_compute.get_or_insert_with(|| {
                device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("mosaic reduce"),
                    layout: &m.compute_layout,
                    entries: &[
                        wgpu::BindGroupEntry { binding: 0, resource: m.params.as_entire_binding() },
                        wgpu::BindGroupEntry { binding: 1, resource: m.bands.as_entire_binding() },
                        wgpu::BindGroupEntry { binding: 2, resource: m.cells.as_entire_binding() },
                        wgpu::BindGroupEntry { binding: 3, resource: m.perm.as_entire_binding() },
                        wgpu::BindGroupEntry { binding: 4, resource: m.squares.as_entire_binding() },
                    ],
                })
            });
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("mosaic reduce"),
                timestamp_writes: ts.as_ref().map(|set| wgpu::ComputePassTimestampWrites {
                    query_set: set,
                    beginning_of_pass_write_index: Some(0),
                    end_of_pass_write_index: Some(1),
                }),
            });
            pass.set_pipeline(&m.reduce);
            pass.set_bind_group(0, &*bind_compute, &[]);
            pass.dispatch_workgroups(md.total_squares.div_ceil(64), 1, 1);
            drop(pass);
            if m.bind_draw.is_none() {
                m.bind_draw = Some(device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("mosaic draw"),
                    layout: &m.draw_layout,
                    entries: &[
                        wgpu::BindGroupEntry { binding: 0, resource: m.params.as_entire_binding() },
                        wgpu::BindGroupEntry { binding: 1, resource: m.bands.as_entire_binding() },
                        wgpu::BindGroupEntry { binding: 5, resource: m.squares.as_entire_binding() },
                    ],
                }));
            }
        }

        let clear = match scene.shape {
            WindowShape::Os => {
                let c = color::CANVAS_BASE;
                wgpu::Color { r: f64::from(c.r), g: f64::from(c.g), b: f64::from(c.b), a: 1.0 }
            }
            WindowShape::Shader { .. } => wgpu::Color::TRANSPARENT,
        };
        let surface_media = scene.has_media(Layer::Surface);
        let rest_media = scene.has_media_outside(Layer::Surface);
        if surface_media || rest_media {
            self.full_pipeline(device);
        }
        let full = match &self.prim_full {
            FullPipeline::Ready(p) => p,
            FullPipeline::Compiling(_) => &self.prim_core,
        };
        let surface_pipeline = if surface_media { full } else { &self.prim_core };
        let rest_pipeline = if rest_media { full } else { &self.prim_core };
        {
            let ts = self.timestamps.as_ref().filter(|_| profiling);
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("slab"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(clear), store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: ts.map(|t| wgpu::RenderPassTimestampWrites {
                    query_set: &t.set,
                    beginning_of_pass_write_index: Some(2),
                    end_of_pass_write_index: Some(3),
                }),
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_bind_group(0, &self.prim_bind, &[]);
            if surface_len > 0 {
                pass.set_pipeline(surface_pipeline);
                pass.draw(0..4, 0..surface_len as u32);
                draw_calls += 1;
            }
            if let (Some(md), Some(m)) = (mosaic, self.mosaic.as_ref())
                && let Some(bind) = m.bind_draw.as_ref()
            {
                pass.set_pipeline(&m.draw);
                pass.set_bind_group(0, bind, &[]);
                pass.draw(0..4, 0..md.total_squares);
                draw_calls += 1;
                pass.set_bind_group(0, &self.prim_bind, &[]);
            }
            if total > surface_len {
                pass.set_pipeline(rest_pipeline);
                pass.draw(0..4, surface_len as u32..total as u32);
                draw_calls += 1;
            }
        }
        if profiling && let Some(t) = self.timestamps.as_ref() {
            if mosaic.is_some() {
                encoder.resolve_query_set(&t.set, 0..2, &t.resolve, 0);
            }
            encoder.resolve_query_set(&t.set, 2..4, &t.resolve, 256);
            encoder.copy_buffer_to_buffer(&t.resolve, 0, &t.readback, 0, 512);
        }
        gpu.queue.submit([encoder.finish()]);
        if profiling && let Some(t) = self.timestamps.as_ref() {
            t.pending.store(true, Ordering::Release);
            let pending = t.pending.clone();
            let ready = t.ready.clone();
            let readback = t.readback.clone();
            let period = f64::from(t.period);
            let has_compute = mosaic.is_some();
            t.readback.map_async(wgpu::MapMode::Read, .., move |result| {
                if result.is_ok() {
                    if let Ok(view) = readback.get_mapped_range(..) {
                        let ts: &[u64] = bytemuck::cast_slice(&view);
                        let ms = |a: u64, b: u64| b.saturating_sub(a) as f64 * period / 1e6;
                        let (render_start, render_end) = (ts[32], ts[33]);
                        let times = GpuTimes {
                            compute_ms: if has_compute { ms(ts[0], ts[1]) } else { 0.0 },
                            render_ms: ms(render_start, render_end),
                            total_ms: ms(if has_compute { ts[0] } else { render_start }, render_end),
                        };
                        if let Ok(mut slot) = ready.lock() {
                            *slot = Some(times);
                        }
                    }
                    readback.unmap();
                }
                pending.store(false, Ordering::Release);
            });
        }
        FrameStats { prims: total, squares, draw_calls, encode_ms: started.elapsed().as_secs_f64() * 1e3 }
    }
}

/// An offscreen RGBA8 target for headless captures and tests.
pub struct Offscreen {
    pub texture: wgpu::Texture,
    pub view: wgpu::TextureView,
    pub width: u32,
    pub height: u32,
}

pub const OFFSCREEN_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

impl Offscreen {
    pub fn new(gpu: &GpuContext, width: u32, height: u32) -> Offscreen {
        let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("offscreen"),
            size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: OFFSCREEN_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let view = texture.create_view(&Default::default());
        Offscreen { texture, view, width, height }
    }

    /// Reads the target back as straight-alpha RGBA8 rows.
    pub fn read_rgba(&self, gpu: &GpuContext) -> Result<Vec<u8>, RenderError> {
        let mut px = self.read_premultiplied(gpu)?;
        for p in px.chunks_exact_mut(4) {
            let a = p[3];
            if a != 0 && a != 255 {
                let un = |c: u8| ((u32::from(c) * 255 + u32::from(a) / 2) / u32::from(a)).min(255) as u8;
                (p[0], p[1], p[2]) = (un(p[0]), un(p[1]), un(p[2]));
            }
        }
        Ok(px)
    }

    /// The target's bytes as stored: premultiplied RGBA8 (what the CPU frame is compared with).
    pub fn read_premultiplied(&self, gpu: &GpuContext) -> Result<Vec<u8>, RenderError> {
        let row = self.width * 4;
        let padded = row.div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let buffer = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("readback"),
            size: u64::from(padded) * u64::from(self.height),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &self.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded),
                    rows_per_image: Some(self.height),
                },
            },
            wgpu::Extent3d { width: self.width, height: self.height, depth_or_array_layers: 1 },
        );
        gpu.queue.submit([encoder.finish()]);
        let (tx, rx) = mpsc::channel();
        buffer.map_async(wgpu::MapMode::Read, .., move |r| {
            let _ = tx.send(r);
        });
        gpu.device.poll(wgpu::PollType::wait_indefinitely()).map_err(|e| RenderError::Readback(e.to_string()))?;
        rx.recv()
            .map_err(|e| RenderError::Readback(e.to_string()))?
            .map_err(|e| RenderError::Readback(e.to_string()))?;
        let view = buffer.get_mapped_range(..).map_err(|e| RenderError::Readback(e.to_string()))?;
        let mut out = Vec::with_capacity((row * self.height) as usize);
        for y in 0..self.height {
            let start = (y * padded) as usize;
            out.extend_from_slice(&view[start..start + row as usize]);
        }
        drop(view);
        buffer.unmap();
        Ok(out)
    }
}

/// Blocks until submitted GPU work finished (tests and probes).
pub fn wait_idle(gpu: &GpuContext) {
    if let Err(err) = gpu.device.poll(wgpu::PollType::wait_indefinitely()) {
        tracing::warn!(%err, "GPU poll failed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn validate(name: &str, source: &str) {
        let module =
            naga::front::wgsl::parse_str(source).unwrap_or_else(|e| panic!("{name}: {}", e.emit_to_string(source)));
        let mut validator =
            naga::valid::Validator::new(naga::valid::ValidationFlags::all(), naga::valid::Capabilities::empty());
        if let Err(e) = validator.validate(&module) {
            panic!("{name}: {}", e.emit_to_string(source));
        }
    }

    #[test]
    fn core_shader_drops_only_the_media_kinds() {
        let core = prim_core_source();
        assert!(!core.contains("case K_IMAGE") && !core.contains("case K_DEVELOP"));
        assert!(!core.contains("fn develop_color"));
        assert!(core.contains("case K_FIELD") && core.contains("fn field_color") && core.contains("case K_GLYPH"));
        validate("prim core", &core);
        validate("prim full", PRIM_WGSL);
        validate("mosaic", MOSAIC_WGSL);
    }

    #[test]
    fn oversized_windows_render_at_one_uniform_factor() {
        assert_eq!(surface_extent((1840, 672), 16384), ((1840, 672), 1.0));
        assert_eq!(surface_extent((16384, 16384), 16384), ((16384, 16384), 1.0));
        assert_eq!(surface_extent((0, 0), 16384), ((1, 1), 1.0));
        // 7680 × 4320 at 300 %: both sides shrink by the same factor, the longest to the limit.
        let ((w, h), f) = surface_extent((23040, 12960), 16384);
        assert_eq!((w, h), (16384, 9216));
        assert!((f - 16384.0 / 23040.0).abs() < 1e-6);
        let ((w, h), _) = surface_extent((40, 30000), 8192);
        assert_eq!((w, h), (11, 8192));
        assert_eq!(surface_extent((20000, 1), 8192).0, (8192, 1));
    }

    #[test]
    fn linux_backend_stages_try_vulkan_before_gl() {
        let both = wgpu::Backends::VULKAN | wgpu::Backends::GL;
        assert_eq!(backend_stages_for(both, true), vec![wgpu::Backends::VULKAN, wgpu::Backends::GL]);
        assert_eq!(backend_stages_for(wgpu::Backends::VULKAN, true), vec![wgpu::Backends::VULKAN]);
        assert_eq!(backend_stages_for(wgpu::Backends::GL, true), vec![wgpu::Backends::GL]);
        assert_eq!(backend_stages_for(wgpu::Backends::empty(), true), Vec::<wgpu::Backends>::new());
        assert_eq!(backend_stages_for(both, false), vec![both]);
    }
}
