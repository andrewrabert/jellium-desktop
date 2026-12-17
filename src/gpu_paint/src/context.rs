//! The process's one wgpu device, shared across surfaces.

use std::sync::Arc;

use crate::FrameSize;
use crate::error::{DeviceFailure, Kind, SurfaceLost};
use crate::painter::{AlphaSource, Surface};
use crate::refresh::DisplayRefresh;
use crate::shared;
use crate::swapchain::Swapchain;
use crate::types::WindowTarget;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

/// The one swapchain format the process presents in, on every window system.
pub const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8Unorm;

/// The only handle to wgpu in the process. Opened once by [`Surfaces::open`]
/// and shared from there: every [`crate::Surface`] and [`Swapchain`] holds it.
///
/// Everything here is device-wide: the device is shared across every surface
/// and popup on every platform, and so are the pipeline objects, which depend
/// on nothing a surface owns.
pub struct Surfaces {
    pub(crate) instance: wgpu::Instance,
    pub(crate) adapter: wgpu::Adapter,
    pub(crate) device: wgpu::Device,
    pub(crate) queue: wgpu::Queue,
    pub(crate) bind_layout: wgpu::BindGroupLayout,
    pub(crate) sampler: wgpu::Sampler,
    /// `device.limits().max_texture_dimension_2d`, read once — `limits()`
    /// clones the whole limits struct and sits on per-frame paths.
    pub(crate) max_texture_dim: u32,
    /// Sample and write through, for producers that already premultiplied.
    pipeline: wgpu::RenderPipeline,
    /// Premultiply in the shader, for producers that hand over straight alpha.
    pipeline_premultiplied: wgpu::RenderPipeline,
    // wgpu-core's surface.configure drains the whole device queue and errors if
    // another thread submits mid-drain, leaving the surface unconfigured → next
    // acquire fatally panics. Configure takes the write side, submit the read.
    pub(crate) submit_gate: parking_lot::RwLock<()>,
    can_import_shared: bool,
    pub(crate) refresh: DisplayRefresh,
}

/// The display server the process presents on, which decides the adapter
/// [`Surfaces::open`] opens the device on.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayServer {
    X11,
    Wayland,
}

impl Surfaces {
    pub(crate) fn configure_surface(
        &self,
        surface: &wgpu::Surface<'static>,
        config: &wgpu::SurfaceConfiguration,
    ) {
        let _guard = self.submit_gate.write();
        surface.configure(&self.device, config);
    }

    pub(crate) const fn pipeline(&self, alpha: AlphaSource) -> &wgpu::RenderPipeline {
        match alpha {
            AlphaSource::Premultiplied => &self.pipeline,
            AlphaSource::Straight => &self.pipeline_premultiplied,
        }
    }

    /// Opens the process's wgpu device on the adapter that `display` presents
    /// with.
    ///
    /// Opening it creates the process's GPU instance. On X11 that must happen
    /// before anything repoints `DISPLAY` and before mpv init. NVIDIA's Vulkan
    /// ICD does a lazy, one-time global init on the first `vkCreateInstance`,
    /// and that init calls `XOpenDisplay`. Running it here keeps the ICD's
    /// connection on the real server. It also completes before mpv's VO thread
    /// is spawned; otherwise two threads read a half-populated ICD dispatch
    /// table and the NVIDIA proprietary driver crashes.
    ///
    /// The receiver yields every failure of the device that no call returns.
    ///
    /// # Errors
    /// [`SurfaceLost`] when no adapter or device can be opened.
    #[cfg(target_os = "linux")]
    pub async fn open(
        display: DisplayServer,
        refresh: DisplayRefresh,
    ) -> Result<(Self, UnboundedReceiver<DeviceFailure>), SurfaceLost> {
        let instance = build_instance();
        let adapters = usable_adapters(&instance).await;
        let chosen = match display {
            DisplayServer::X11 => on_render_node(
                &adapters,
                crate::egl::x11_render_node().map_err(Kind::RenderNode)?,
            )?,
            DisplayServer::Wayland => best_ranked(&adapters).map(|adapter| (adapter, true)),
        };
        Self::on_adapter(instance, chosen, refresh).await
    }

    /// Open the process's wgpu device, on the best-ranked adapter: this
    /// platform has one backend and no window system to ask.
    ///
    /// wgpu's adapter and device requests are futures; the caller awaits
    /// them. The receiver yields every failure of the device that no call
    /// returns.
    #[cfg(not(target_os = "linux"))]
    pub async fn open(
        refresh: DisplayRefresh,
    ) -> Result<(Self, UnboundedReceiver<DeviceFailure>), SurfaceLost> {
        let instance = build_instance();
        let adapters = usable_adapters(&instance).await;
        let chosen = best_ranked(&adapters).map(|adapter| (adapter, true));
        Self::on_adapter(instance, chosen, refresh).await
    }

    /// Open the device on the adapter `chosen` names, with whether that adapter
    /// is the one shared buffers are allocated on.
    async fn on_adapter(
        instance: wgpu::Instance,
        chosen: Option<(wgpu::Adapter, bool)>,
        refresh: DisplayRefresh,
    ) -> Result<(Self, UnboundedReceiver<DeviceFailure>), SurfaceLost> {
        let (adapter, device_matched) = chosen.ok_or(Kind::NoAdapter)?;
        let info = adapter.get_info();

        let opened = shared::open_device(&adapter).await?;
        let shared::Opened {
            device,
            queue,
            import_capable,
        } = opened;

        let (failures, failed) = unbounded_channel();
        device.set_device_lost_callback({
            let failures = failures.clone();
            move |reason, message| {
                if reason == wgpu::DeviceLostReason::Destroyed {
                    return;
                }
                if let Err(unowned) = failures.send(DeviceFailure::Lost { reason, message }) {
                    tracing::error!("gpu_paint: {}", unowned.0);
                    std::process::exit(1);
                }
            }
        });
        device.on_uncaptured_error(Arc::new(move |error: wgpu::Error| {
            if let Err(unowned) = failures.send(DeviceFailure::Uncaptured(error)) {
                tracing::error!("gpu_paint: {}", unowned.0);
                std::process::exit(1);
            }
        }));

        // Importing needs both halves: this device's import path must be live,
        // and it must be the device the shared buffers are allocated on — an
        // import from a different GPU fails at bind time.
        let can_import_shared = import_capable && device_matched;

        tracing::info!(
            "gpu_paint: device created on {} ({:?}), can_import_shared={can_import_shared} (device_matched={device_matched})",
            info.name,
            info.backend,
        );

        let Pipelines {
            bind_layout,
            sampler,
            pipeline,
            pipeline_premultiplied,
        } = build_pipelines(&device);

        let max_texture_dim = device.limits().max_texture_dimension_2d;

        let surfaces = Self {
            instance,
            adapter,
            device,
            queue,
            bind_layout,
            sampler,
            max_texture_dim,
            pipeline,
            pipeline_premultiplied,
            submit_gate: parking_lot::RwLock::new(()),
            can_import_shared,
            refresh,
        };
        Ok((surfaces, failed))
    }

    /// Whether this device can import shared buffers. Whether the producer can
    /// make them is not answered here.
    pub const fn can_import_shared(&self) -> bool {
        self.can_import_shared
    }

    /// Bind a swapchain to one window. `size` seeds the swapchain extent; the
    /// surface takes its frame kind from the first frame presented to it.
    ///
    /// # Errors
    /// [`SurfaceLost`] when the window's surface cannot be created.
    pub fn new_surface(
        self: &Arc<Self>,
        target: WindowTarget,
        size: FrameSize,
    ) -> Result<Surface, SurfaceLost> {
        Surface::new(Arc::clone(self), target, size)
    }

    /// Bind a swapchain to one window that the caller draws into itself.
    ///
    /// Format, present mode and composite-alpha mode come from the same
    /// per-target policy [`Surface`] uses.
    ///
    /// # Errors
    /// [`SurfaceLost`] when the window's surface cannot be created.
    pub fn new_swapchain(
        self: &Arc<Self>,
        target: WindowTarget,
        size: FrameSize,
    ) -> Result<Swapchain, SurfaceLost> {
        Swapchain::new(Arc::clone(self), target, size)
    }

    /// The display the surfaces present on.
    pub const fn refresh(&self) -> &DisplayRefresh {
        &self.refresh
    }

    pub const fn adapter(&self) -> &wgpu::Adapter {
        &self.adapter
    }

    pub const fn device(&self) -> &wgpu::Device {
        &self.device
    }

    pub const fn queue(&self) -> &wgpu::Queue {
        &self.queue
    }
}

/// The device-wide draw state every surface shares.
struct Pipelines {
    bind_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    pipeline: wgpu::RenderPipeline,
    pipeline_premultiplied: wgpu::RenderPipeline,
}

fn build_pipelines(device: &wgpu::Device) -> Pipelines {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("jfn_gpu_paint overlay"),
        source: wgpu::ShaderSource::Wgsl(include_str!("shaders/overlay.wgsl").into()),
    });

    let bind_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("jfn_gpu_paint bgl"),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::NonFiltering),
                count: None,
            },
        ],
    });

    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("jfn_gpu_paint pl"),
        bind_group_layouts: &[Some(&bind_layout)],
        immediate_size: 0,
    });

    let pipeline = build_pipeline(device, &pipeline_layout, &shader, "fs_main");
    let pipeline_premultiplied =
        build_pipeline(device, &pipeline_layout, &shader, "fs_main_premultiplied");

    // Nearest, no anisotropy — 1:1 sampling, never stretch.
    let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("jfn_gpu_paint sampler"),
        address_mode_u: wgpu::AddressMode::ClampToEdge,
        address_mode_v: wgpu::AddressMode::ClampToEdge,
        address_mode_w: wgpu::AddressMode::ClampToEdge,
        mag_filter: wgpu::FilterMode::Nearest,
        min_filter: wgpu::FilterMode::Nearest,
        mipmap_filter: wgpu::MipmapFilterMode::Nearest,
        ..Default::default()
    });

    Pipelines {
        bind_layout,
        sampler,
        pipeline,
        pipeline_premultiplied,
    }
}

fn build_pipeline(
    device: &wgpu::Device,
    layout: &wgpu::PipelineLayout,
    shader: &wgpu::ShaderModule,
    fragment_entry: &str,
) -> wgpu::RenderPipeline {
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("jfn_gpu_paint pipeline"),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("vs_main"),
            buffers: &[],
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some(fragment_entry),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: FORMAT,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            ..Default::default()
        },
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    })
}

fn build_instance() -> wgpu::Instance {
    wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: native_backends(),
        flags: wgpu::InstanceFlags::empty(),
        backend_options: instance_options(),
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    })
}

/// The one backend that can present on this platform. Kept to a single choice
/// so the adapter we probe is always the adapter we open.
const fn native_backends() -> wgpu::Backends {
    #[cfg(target_os = "linux")]
    {
        wgpu::Backends::VULKAN
    }
    #[cfg(windows)]
    {
        wgpu::Backends::DX12
    }
    #[cfg(target_os = "macos")]
    {
        wgpu::Backends::METAL
    }
}

/// On dx12, stop wgpu fetching and waiting on a frame-latency waitable object:
/// the present path runs on a thread that must not block.
fn instance_options() -> wgpu::BackendOptions {
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut options = wgpu::BackendOptions::default();
    #[cfg(windows)]
    {
        options.dx12.latency_waitable_object = wgpu::Dx12UseFrameLatencyWaitableObject::None;
    }
    options
}

/// The adapters worth opening a device on.
///
/// Enumeration is not cheap — dx12 opens and closes a device per adapter to
/// read its capabilities, about a second per GPU — so [`Surfaces::open`] pays
/// for it once, at startup, before any thread paints.
async fn usable_adapters(instance: &wgpu::Instance) -> Vec<wgpu::Adapter> {
    instance
        .enumerate_adapters(native_backends())
        .await
        .into_iter()
        .filter(|a| {
            !matches!(
                a.get_info().device_type,
                wgpu::DeviceType::Cpu | wgpu::DeviceType::Other
            )
        })
        .collect()
}

fn best_ranked(adapters: &[wgpu::Adapter]) -> Option<wgpu::Adapter> {
    adapters
        .iter()
        .max_by_key(|a| match a.get_info().device_type {
            wgpu::DeviceType::DiscreteGpu => 3,
            wgpu::DeviceType::IntegratedGpu => 2,
            wgpu::DeviceType::VirtualGpu => 1,
            _ => 0,
        })
        .cloned()
}

#[cfg(target_os = "linux")]
fn on_render_node(
    adapters: &[wgpu::Adapter],
    node: Option<shared::RenderNode>,
) -> Result<Option<(wgpu::Adapter, bool)>, SurfaceLost> {
    if let Some(want) = node {
        for adapter in adapters {
            if shared::adapter_matches(adapter, want)? {
                return Ok(Some((adapter.clone(), true)));
            }
        }
    }
    // With no node to match against, the best adapter is as good as it gets
    // and counts as matched; a node we asked for and missed does not.
    Ok(best_ranked(adapters).map(|adapter| (adapter, node.is_none())))
}
