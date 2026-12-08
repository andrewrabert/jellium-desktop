//! The DirectComposition objects and the process's wgpu device.

use std::sync::Arc;

use jfn_gpu_paint::Surfaces;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;

/// The DComp device, the composition target for the app's top-level HWND
/// (topmost, so it composes above mpv's embedded child window), the root
/// visual every surface parents into, and the process's wgpu device.
///
/// Uses the tier-1 `DCompositionCreateDevice`: the target hardware returns
/// `E_NOINTERFACE` from `DCompositionCreateDevice3`, so
/// `IDCompositionVisual3::SetVisible` is unreachable and `Layer::set_visible`
/// clips instead.
pub(crate) struct Devices {
    device: IDCompositionDevice,
    // Keep-alive, never read: dropping the target unbinds the visual tree from
    // the HWND.
    _target: IDCompositionTarget,
    root: IDCompositionVisual,
    gpu: Arc<Surfaces>,
}

impl Devices {
    pub(crate) fn create(hwnd: HWND, gpu: Arc<Surfaces>) -> windows_core::Result<Devices> {
        unsafe {
            let device: IDCompositionDevice = DCompositionCreateDevice(None::<&IDXGIDevice>)?;
            let target = device.CreateTargetForHwnd(hwnd, true)?;
            let root = device.CreateVisual()?;
            target.SetRoot(&root)?;
            device.Commit()?;
            Ok(Devices {
                device,
                _target: target,
                root,
                gpu,
            })
        }
    }

    pub(crate) fn root(&self) -> &IDCompositionVisual {
        &self.root
    }

    /// The process's wgpu device. Chromium's GPU process is pinned to its
    /// adapter on the command line, so no frame ever has to name it.
    pub(crate) fn paint_device(&self) -> &Arc<Surfaces> {
        &self.gpu
    }

    pub(crate) fn new_visual(&self) -> windows_core::Result<IDCompositionVisual> {
        unsafe { self.device.CreateVisual() }
    }

    /// Publishes every tree change since the last call, including the
    /// `SetContent` wgpu issues from inside `configure`.
    ///
    /// A failed commit is loud even though it cannot be handled here: it
    /// usually means the composition device was lost, after which no tree
    /// change ever reaches the screen again.
    pub(crate) fn commit(&self) {
        if let Err(e) = unsafe { self.device.Commit() } {
            tracing::error!(target: "platform", "DirectComposition Commit failed: {e:?}");
        }
    }

    /// Commits and blocks until the composition engine has processed it, so
    /// the change is on screen before the caller returns.
    pub(crate) fn commit_and_wait(&self) {
        self.commit();
        if let Err(e) = unsafe { self.device.WaitForCommitCompletion() } {
            tracing::error!(target: "platform", "DirectComposition WaitForCommitCompletion failed: {e:?}");
        }
    }
}
