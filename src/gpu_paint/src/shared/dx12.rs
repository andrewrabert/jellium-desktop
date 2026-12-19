//! D3D12 shared-handle import for shared-texture frames.

use wgpu_hal::dx12;
use windows::Win32::Foundation::{HANDLE, LUID};
use windows::Win32::Graphics::Direct3D12::ID3D12Resource;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM,
};

use crate::SharedTexture;
use crate::error::{Kind, SurfaceLost};
use crate::shared::{ImportFailed, Imported, Opened};

/// The LUID of the adapter this device opened on, packed high:low into one
/// integer. A producer pinned to the same adapter never has to name it in a
/// frame.
///
/// # Errors
/// Fails if the adapter is unavailable or its description cannot be read.
pub fn adapter_luid(adapter: &wgpu::Adapter) -> Result<i64, SurfaceLost> {
    let hal = unsafe { adapter.as_hal::<dx12::Api>() }.ok_or(Kind::NoAdapter)?;
    let desc = unsafe { hal.raw_adapter().GetDesc1() }.map_err(Kind::AdapterDescription)?;
    Ok(pack_luid(desc.AdapterLuid))
}

const fn pack_luid(luid: LUID) -> i64 {
    ((luid.HighPart as i64) << 32) | (luid.LowPart as i64)
}

/// D3D12 can always open a shared handle. Whether a given frame opens is
/// decided per import, and whether this is the producer's adapter is for the
/// caller to decide.
pub async fn open_device(adapter: &wgpu::Adapter) -> Result<Opened, SurfaceLost> {
    let (device, queue) = adapter.request_device(&device_descriptor(adapter)).await?;
    Ok(Opened {
        device,
        queue,
        import_capable: true,
    })
}

fn device_descriptor(adapter: &wgpu::Adapter) -> wgpu::DeviceDescriptor<'static> {
    wgpu::DeviceDescriptor {
        label: Some("jfn_gpu_paint device"),
        required_features: wgpu::Features::empty(),
        // Adapter limits — the swapchain may be larger than the downlevel
        // 2048×2048 cap on modern displays.
        required_limits: adapter.limits(),
        experimental_features: wgpu::ExperimentalFeatures::default(),
        memory_hints: wgpu::MemoryHints::Performance,
        trace: wgpu::Trace::Off,
    }
}

/// Stateless: the handle is the producer's and is only valid inside its paint
/// callback, so nothing survives the frame.
pub struct Importer;

impl Importer {
    pub(crate) const fn new() -> Self {
        Self
    }
}

impl super::Import for Importer {
    fn import(
        &mut self,
        device: &wgpu::Device,
        frame: &SharedTexture,
    ) -> Result<Imported, ImportFailed> {
        let handle = frame.handle();
        if handle.is_null() {
            return Err(ImportFailed("null shared handle"));
        }
        let hal_device =
            unsafe { device.as_hal::<dx12::Api>() }.ok_or(ImportFailed("not a D3D12 device"))?;

        // The producer owns this handle and reclaims it when the paint
        // callback returns — `OpenSharedHandle` does not take it, and closing
        // it here would pull the texture out of the producer's pool.
        let mut resource: Option<ID3D12Resource> = None;
        unsafe {
            hal_device
                .raw_device()
                .OpenSharedHandle(HANDLE(handle), &raw mut resource)
        }
        .map_err(|e| {
            tracing::warn!("gpu_paint: OpenSharedHandle failed: {e:?}");
            ImportFailed("OpenSharedHandle")
        })?;
        let resource = resource.ok_or(ImportFailed("OpenSharedHandle returned null"))?;

        // The resource states its own extent and format; the frame's coded
        // size describes the frame, not necessarily this allocation.
        let desc = unsafe { resource.GetDesc() };
        let format = wgpu_format(desc.Format).ok_or_else(|| {
            tracing::warn!("gpu_paint: shared texture format {:?}", desc.Format);
            ImportFailed("unsupported shared format")
        })?;
        let width = u32::try_from(desc.Width).map_err(|_| ImportFailed("resource too wide"))?;
        let size = wgpu::Extent3d {
            width,
            height: desc.Height,
            depth_or_array_layers: 1,
        };

        let hal_texture = unsafe {
            dx12::Device::texture_from_raw(resource, format, wgpu::TextureDimension::D2, size, 1, 1)
        };
        let texture = unsafe {
            device.create_texture_from_hal::<dx12::Api>(
                hal_texture,
                &wgpu::TextureDescriptor {
                    label: Some("jfn_gpu_paint shared"),
                    size,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                },
                wgpu::TextureUses::UNINITIALIZED,
            )
        };
        Ok(Imported {
            texture,
            acquire: None,
            reused: false,
        })
    }
}

fn wgpu_format(format: DXGI_FORMAT) -> Option<wgpu::TextureFormat> {
    // `DXGI_FORMAT` is a newtype, so these are values rather than patterns.
    if format == DXGI_FORMAT_B8G8R8A8_UNORM {
        Some(wgpu::TextureFormat::Bgra8Unorm)
    } else if format == DXGI_FORMAT_R8G8B8A8_UNORM {
        Some(wgpu::TextureFormat::Rgba8Unorm)
    } else {
        None
    }
}

/// No queue-family transfer on D3D12: the resource crosses devices in the
/// COMMON state and wgpu's own barriers take it from there.
#[expect(
    clippy::unnecessary_wraps,
    reason = "the shared backend API also serves fallible Vulkan barriers"
)]
pub const fn acquire_barrier(
    _device: &wgpu::Device,
    _encoder: &mut wgpu::CommandEncoder,
    _image: u64,
) -> Result<(), ImportFailed> {
    Ok(())
}
