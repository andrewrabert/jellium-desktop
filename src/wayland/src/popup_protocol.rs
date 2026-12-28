//! Popup protocol objects on the unified [`ClientState`] event queue.

use std::sync::Arc;

use smithay_client_toolkit::compositor::Surface;
use smithay_client_toolkit::error::GlobalError;
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::xdg::popup::{Popup, PopupConfigure, PopupHandler};
use smithay_client_toolkit::shell::xdg::{XdgPositioner, XdgShell, XdgSurface as _};
use smithay_client_toolkit::shm::slot::{ActivateSlotError, Buffer as SlotBuffer};
use wayland_client::{Connection, Proxy, QueueHandle};
use wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport;
use wayland_protocols::xdg::shell::client::xdg_positioner::{
    Anchor, ConstraintAdjustment, Gravity,
};

use jfn_platform_abi::{Generation, LogicalSize, MenuPaint, MenuPlacement, WindowPoint};

use crate::client::ClientState;
use crate::overlays::{DrawError, draw_from_pixels};
use crate::protocol::InputTarget;
use crate::window_state::Superseded;

#[derive(Default)]
pub struct Popups {
    current: PopupMapping,
    latest_generation: u64,
}

pub enum PopupCommand {
    Create {
        generation: Generation,
        place: MenuPlacement,
        input: Arc<dyn InputTarget>,
    },
    Paint(MenuPaint),
    Destroy {
        generation: Generation,
    },
}

struct LivePopup {
    generation: Generation,
    popup: Popup,
    viewport: WpViewport,
    input: Arc<dyn InputTarget>,
}

impl LivePopup {
    fn attach(&self, buffer: &SlotBuffer, paint: &MenuPaint) -> Result<(), ActivateSlotError> {
        let surface = self.popup.wl_surface();
        self.viewport.set_source(
            0.0,
            f64::from(paint.scroll),
            f64::from(paint.buffer.w),
            f64::from(paint.view.physical().h),
        );
        self.viewport
            .set_destination(paint.view.logical().w, paint.view.logical().h);
        buffer.attach_to(surface)?;
        surface.damage_buffer(0, 0, paint.buffer.w, paint.buffer.h);
        surface.commit();
        Ok(())
    }
}

// The viewport names the `wl_surface` that dropping the popup destroys, so it
// goes first.
impl Drop for LivePopup {
    fn drop(&mut self) {
        self.viewport.destroy();
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PopupPaintError {
    #[error(transparent)]
    Draw(#[from] DrawError),
    #[error("menu buffer attach: {0}")]
    Attach(#[from] ActivateSlotError),
}

#[derive(Default)]
enum PopupMapping {
    #[default]
    None,
    Created {
        live: LivePopup,
    },
    Mapped {
        live: LivePopup,
        buffer: SlotBuffer,
    },
}

impl PopupMapping {
    fn generation(&self) -> Option<Generation> {
        Some(self.live()?.generation)
    }

    const fn live(&self) -> Option<&LivePopup> {
        match self {
            Self::None => None,
            Self::Created { live } | Self::Mapped { live, .. } => Some(live),
        }
    }

    fn paint(&mut self, buffer: SlotBuffer, paint: &MenuPaint) -> Result<(), ActivateSlotError> {
        let (live, retired) = match std::mem::take(self) {
            Self::None => return Ok(()),
            Self::Created { live } => (live, None),
            Self::Mapped { live, buffer } => (live, Some(buffer)),
        };
        let attached = live.attach(&buffer, paint);
        // Retired only once the replacement is committed, so the surface is
        // never left naming a destroyed buffer.
        drop(retired);
        *self = Self::Mapped { live, buffer };
        attached
    }
}

fn positioner(
    xdg_shell: &XdgShell,
    anchor: WindowPoint,
    size: LogicalSize,
) -> Result<XdgPositioner, GlobalError> {
    let p = XdgPositioner::new(xdg_shell)?;
    let (x, y) = anchor.floor();
    p.set_size(size.w, size.h);
    p.set_anchor_rect(x, y, 1, 1);
    p.set_anchor(Anchor::TopLeft);
    p.set_gravity(Gravity::BottomRight);
    p.set_constraint_adjustment(
        ConstraintAdjustment::FlipX
            | ConstraintAdjustment::FlipY
            | ConstraintAdjustment::SlideX
            | ConstraintAdjustment::SlideY,
    );
    Ok(p)
}

impl ClientState {
    pub(crate) fn apply_popup_command(&mut self, command: PopupCommand) {
        match command {
            PopupCommand::Create {
                generation,
                place,
                input,
            } => self.create_popup(generation, place, &input),
            PopupCommand::Paint(paint) => self.paint_popup(&paint),
            PopupCommand::Destroy { generation } => self.destroy_popup(generation),
        }
    }

    fn create_popup(
        &mut self,
        generation: Generation,
        place: MenuPlacement,
        input: &Arc<dyn InputTarget>,
    ) {
        if generation.get() <= self.popups.latest_generation || place.serial == 0 {
            input.dismissed();
            return;
        }
        let Some(seat) = self.input.seat.clone() else {
            input.dismissed();
            return;
        };
        self.popups.latest_generation = generation.get();
        if let Some(live) = self.popups.current.live() {
            self.input.protocol.retire(&live.popup.wl_surface().id());
        }
        self.popups.current = PopupMapping::None;
        let rt = self.rt;
        let created = rt.window().with_basis(place.basis, || {
            self.open_popup(generation, place, input.clone(), &seat)
        });
        match created {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                self.failed(e);
                input.dismissed();
            }
            Err(Superseded) => input.dismissed(),
        }
    }

    fn open_popup(
        &mut self,
        generation: Generation,
        place: MenuPlacement,
        input: Arc<dyn InputTarget>,
        seat: &wayland_client::protocol::wl_seat::WlSeat,
    ) -> Result<(), GlobalError> {
        let positioner = positioner(&self.xdg_shell, place.anchor, place.view.logical())?;
        let surface = Surface::new(&self.compositor, &self.qh)?;
        let viewport = self
            .viewporter
            .get_viewport(surface.wl_surface(), &self.qh, ());
        // xdg_popup.grab is only honored before the popup's first commit, so
        // the grab and the commit below must stay in that order.
        let popup = match Popup::from_surface(
            Some(self.window.xdg_surface()),
            &positioner,
            &self.qh,
            surface,
            &self.xdg_shell,
        ) {
            Ok(p) => p,
            Err(e) => {
                viewport.destroy();
                return Err(e);
            }
        };
        popup.xdg_popup().grab(seat, place.serial);
        popup.wl_surface().commit();
        self.input.protocol.register_popup(
            popup.wl_surface().clone(),
            self.window.wl_surface().id(),
            generation,
            input.clone(),
        );
        self.popups.current = PopupMapping::Created {
            live: LivePopup {
                generation,
                popup,
                viewport,
                input,
            },
        };
        Ok(())
    }

    fn paint_popup(&mut self, paint: &MenuPaint) {
        let generation = paint.generation;
        if self.popups.current.generation() != Some(generation) {
            return;
        }
        let rt = self.rt;
        let attached = rt
            .window()
            .with_basis(paint.basis, || self.attach_popup(paint));
        match attached {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                self.failed(e);
                self.dismiss_popup(generation);
            }
            Err(Superseded) => self.dismiss_popup(generation),
        }
    }

    fn attach_popup(&mut self, paint: &MenuPaint) -> Result<(), PopupPaintError> {
        let (w, h) = (paint.buffer.w, paint.buffer.h);
        let buffer = draw_from_pixels(&mut self.shm_pool, &paint.pixels, w, h)?;
        self.popups.current.paint(buffer, paint)?;
        Ok(())
    }

    fn destroy_popup(&mut self, generation: Generation) {
        if self.popups.current.generation() != Some(generation) {
            return;
        }
        if let Some(live) = self.popups.current.live() {
            self.input.protocol.retire(&live.popup.wl_surface().id());
        }
        self.popups.current = PopupMapping::None;
    }

    pub(crate) fn dismiss_popup(&mut self, generation: Generation) {
        let input = self
            .popups
            .current
            .live()
            .filter(|live| live.generation == generation)
            .map(|live| live.input.clone());
        self.destroy_popup(generation);
        if let Some(input) = input {
            input.dismissed();
        }
    }

    fn popup_generation(&self, popup: &Popup) -> Option<Generation> {
        let live = self.popups.current.live()?;
        (&live.popup == popup).then_some(live.generation)
    }
}

impl PopupHandler for ClientState {
    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        popup: &Popup,
        configure: PopupConfigure,
    ) {
        if let Some(live) = self
            .popups
            .current
            .live()
            .filter(|live| &live.popup == popup)
        {
            live.input.configured(LogicalSize {
                w: configure.width,
                h: configure.height,
            });
        }
    }

    fn done(&mut self, _: &Connection, _: &QueueHandle<Self>, popup: &Popup) {
        let Some(generation) = self.popup_generation(popup) else {
            return;
        };
        self.dismiss_popup(generation);
    }
}
