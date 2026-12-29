use jfn_linux_util::menu::MenuInputEvent;
use jfn_platform_abi::{
    Generation, LogicalSize, MenuClose, MenuHandle, MenuHost, MenuMetrics, MenuOpenError,
    MenuOutcome, MenuPaint, MenuPlacement, MenuShutdownError, PopupSurface, WindowBasis,
};
use tokio::sync::oneshot;
use wayland_client::protocol::wl_surface::WlSurface;

use crate::popup_protocol::PopupCommand;
use crate::protocol::SurfacePoint;
use crate::runtime::WlRuntime;

pub struct WlPopupSurface {
    pub(crate) rt: &'static WlRuntime,
}

impl PopupSurface for WlPopupSurface {
    fn metrics(&self) -> MenuMetrics {
        let extent = self.rt.window().window_extent();
        MenuMetrics {
            scale: extent.map_or_else(|| self.rt.window().scale(), |e| e.scale()),
            clamp_ph: extent.map(|e| e.physical().h()),
        }
    }

    fn window_basis(&self) -> WindowBasis {
        self.rt.window().basis()
    }

    fn create(&self, generation: Generation, place: MenuPlacement, done: oneshot::Sender<()>) {
        let rt = self.rt;
        if !rt.client().is_running() {
            return;
        }
        rt.client().popup(PopupCommand::Create {
            generation,
            place,
            input: std::sync::Arc::new(MenuInput {
                rt,
                generation,
                popup: std::sync::OnceLock::new(),
            }),
            done,
        });
    }

    fn present(&self, paint: MenuPaint) {
        self.rt.client().popup(PopupCommand::Paint(paint));
    }

    fn destroy(&self, generation: Generation, _reason: MenuClose) {
        self.rt.client().popup(PopupCommand::Destroy { generation });
    }
}

pub struct WlMenuHost {
    pub(crate) rt: &'static WlRuntime,
}

impl MenuHost for WlMenuHost {
    fn open(&self, request: jfn_platform_abi::MenuRequest) -> Result<MenuHandle, MenuOpenError> {
        let Some(menu) = self.rt.menu() else {
            request.on_selected.resolve(MenuOutcome::Dismissed);
            return Err(MenuOpenError::EngineUnavailable);
        };
        menu.open_triggered(request, self.rt.client().last_input_serial())
    }
    fn hide(&self, handle: MenuHandle) -> Result<(), jfn_platform_abi::MenuHideError> {
        self.rt.menu().map_or(Ok(()), |menu| menu.hide(handle))
    }
    fn shutdown(&self) -> Result<(), MenuShutdownError> {
        self.rt.menu().map_or(Ok(()), MenuHost::shutdown)
    }
}

pub struct MenuInput {
    rt: &'static WlRuntime,
    generation: Generation,
    popup: std::sync::OnceLock<WlSurface>,
}

impl crate::protocol::InputTarget for MenuInput {
    fn registered(&self, surface: &WlSurface) {
        let _ = self.popup.set(surface.clone());
    }
    fn configured(&self, size: LogicalSize) {
        if let Some(menu) = self.rt.menu() {
            menu.on_ready(self.generation, size);
        }
    }
    fn motion(&self, at: &SurfacePoint, _: u32) {
        self.pointer(at, false);
    }
    fn button(&self, _: u32, pressed: bool, at: &SurfacePoint, _: u32) {
        if pressed {
            self.pointer(at, true);
        }
    }
    fn scroll(&self, _: &SurfacePoint, _: i32, dy: i32, _: u32) {
        self.deliver(MenuInputEvent::Scroll(dy));
    }
    fn key(&self, event: &smithay_client_toolkit::seat::keyboard::KeyEvent, pressed: bool, _: u32) {
        if pressed {
            self.deliver(MenuInputEvent::Key(event.keysym.raw()));
        }
    }
}

impl MenuInput {
    fn pointer(&self, at: &SurfacePoint, press: bool) {
        let Some(at) = self.popup.get().and_then(|popup| at.menu_point(popup)) else {
            return;
        };
        self.deliver(MenuInputEvent::Pointer { at, press });
    }

    fn deliver(&self, event: MenuInputEvent) {
        if let Some(menu) = self.rt.menu() {
            menu.input(self.generation, event);
        }
    }
}
