use crate::cef_object::CefObject;
use cef::{ImplBrowserHost, KeyEvent, sys};
use jfn_platform_abi::{
    MenuDelivery, MenuItem, MenuItemId, MenuOpenError, MenuOutcome, MenuRequest, MenuSelection,
    PlatformError, WindowStateError,
};
use std::sync::Arc;

use crate::select_popup::{OptionIndex, SelectPopup, ViewPoint};

use super::{Inner, PopupAt, PopupPhase, PopupState};

// Windows virtual-key codes CEF expects in KeyEvent::windows_key_code.
const VK_RETURN: i32 = 0x0D;
const VK_ESCAPE: i32 = 0x1B;
const VK_UP: i32 = 0x26;
const VK_DOWN: i32 = 0x28;

impl Inner {
    pub(super) fn dropdown(&self) -> MenuDelivery<'_> {
        self.surface()
            .platform()
            .menu_delivery(jfn_platform_abi::MenuKind::Dropdown)
    }
    fn reset_popup_state(p: &mut PopupState) {
        p.labels.clear();
        p.selected = None;
        p.selectable.clear();
        p.rect = None;
        p.anchor = None;
    }

    fn popup_at(&self, at: ViewPoint) -> Result<PopupAt, WindowStateError> {
        match self.dropdown() {
            MenuDelivery::Host(_) => jfn_input::web_to_window_point(
                self.surface().platform().platform(),
                jfn_platform_abi::WebPoint::from_view(f64::from(at.x), f64::from(at.y)),
            )
            .map(|(point, basis)| PopupAt::Window(point, basis)),
            MenuDelivery::Composited | MenuDelivery::Page => Ok(PopupAt::View(at)),
        }
    }

    fn report_popup_at(&self, e: WindowStateError) {
        match e {
            WindowStateError::NoWindow
            | WindowStateError::WebOffsetUnstated
            | WindowStateError::NoPlatform => {}
            e => self
                .surface()
                .platform()
                .failed(PlatformError::new("popup position", e)),
        }
    }

    pub(crate) fn on_popup_show(&self, show: bool) {
        {
            let mut p = self.popup.lock();
            p.phase = if show {
                PopupPhase::Gathering {
                    size: false,
                    options: false,
                }
            } else {
                PopupPhase::Hidden
            };
            Self::reset_popup_state(&mut p);
        }
        if !show {
            self.report_hide(self.hide_dropdown());
            return;
        }
        self.send_process_message_named("getPopupOptions");
    }

    pub(crate) fn on_popup_size(self: &Arc<Self>, corner: ViewPoint, width: i32, height: i32) {
        let at = match self.popup_at(corner) {
            Ok(at) => Some(at),
            Err(e) => {
                self.report_popup_at(e);
                None
            }
        };
        {
            let mut p = self.popup.lock();
            if p.phase == PopupPhase::Requested {
                return;
            }
            p.rect = at;
            p.w = width;
            p.h = height;
            if let PopupPhase::Gathering { size, .. } = &mut p.phase {
                *size = true;
            }
        }
        if let Err(e) = self.try_show_popup() {
            self.report_menu_open(e);
        }
    }

    pub(crate) fn set_popup_options(self: &Arc<Self>, select: SelectPopup) {
        let anchor = select.anchor.map(|at| self.popup_at(at));
        if let Some(Err(e)) = anchor {
            self.report_popup_at(e);
        }
        {
            let mut p = self.popup.lock();
            p.labels = select.labels;
            p.selected = select.selected;
            p.selectable = select.selectable;
            match anchor {
                Some(Err(_)) => p.rect = None,
                Some(Ok(at)) => p.anchor = Some(at),
                None => {}
            }
            if let PopupPhase::Gathering { options, .. } = &mut p.phase {
                *options = true;
            }
        }
        if let Err(e) = self.try_show_popup() {
            self.report_menu_open(e);
        }
    }

    fn report_menu_open(&self, e: MenuOpenError) {
        if e != MenuOpenError::NothingSelectable {
            self.surface()
                .platform()
                .failed(PlatformError::new("dropdown menu", e));
        }
    }

    fn try_show_popup(self: &Arc<Self>) -> Result<(), MenuOpenError> {
        let (at, w, h, labels, selected, selectable) = {
            let mut p = self.popup.lock();
            let gathered = PopupPhase::Gathering {
                size: true,
                options: true,
            };
            if p.phase != gathered {
                return Ok(());
            }
            p.phase = PopupPhase::Requested;
            let rect = p.rect.take();
            let Some(at) = p.anchor.take().or(rect) else {
                return Ok(());
            };
            (
                at,
                p.w,
                p.h,
                p.labels.clone(),
                p.selected,
                p.selectable.clone(),
            )
        };

        let inner = Arc::clone(self);
        let on_selected = MenuSelection::new(move |outcome| {
            let platform = inner.surface().platform().clone();
            let authority = Arc::clone(&inner.session);
            authority.dispatch(|| {
                let mut task = cef::Task::new(DispatchPopupTask {
                    inner,
                    outcome,
                    current: selected,
                    selectable: selectable.clone(),
                    cef: CefObject::default(),
                });
                if let Err(e) = crate::ui_task::post_ui(&mut task) {
                    platform.failed(PlatformError::new("dropdown selection", e));
                }
            });
        });
        match (self.dropdown(), at) {
            (MenuDelivery::Host(host), PopupAt::Window(anchor, basis)) => {
                let opened = host.open(MenuRequest {
                    items: labels
                        .into_iter()
                        .zip(0..)
                        .map(|(label, index)| MenuItem::Command {
                            id: MenuItemId::new(index),
                            label,
                            enabled: true,
                        })
                        .collect(),
                    anchor,
                    basis,
                    width: w,
                    initial: selected.map(|option| MenuItemId::new(option.get())),
                    on_selected,
                });
                match opened {
                    Ok(handle) => self.popup.lock().menu = Some(handle),
                    Err(e) => {
                        self.popup.lock().menu = None;
                        return Err(e);
                    }
                }
            }
            (MenuDelivery::Composited, PopupAt::View(at)) => {
                self.surface().popup_show(at, w, h);
            }
            (MenuDelivery::Page, _) => {}
            (MenuDelivery::Host(_), PopupAt::View(..))
            | (MenuDelivery::Composited, PopupAt::Window(..)) => {
                return Err(MenuOpenError::StaleBasis);
            }
        }
        Ok(())
    }

    fn hide_dropdown(&self) -> Result<(), jfn_platform_abi::MenuHideError> {
        match self.dropdown() {
            MenuDelivery::Host(host) => {
                let handle = self.popup.lock().menu.take();
                handle.map_or(Ok(()), |handle| host.hide(handle))
            }
            MenuDelivery::Composited => {
                self.surface().popup_hide();
                Ok(())
            }
            MenuDelivery::Page => Ok(()),
        }
    }

    pub(crate) fn on_deactivated(&self) {
        let was_visible = {
            let mut p = self.popup.lock();
            let was = p.phase != PopupPhase::Hidden;
            if was {
                p.phase = PopupPhase::Hidden;
                Self::reset_popup_state(&mut p);
            }
            drop(p);
            was
        };
        if !was_visible {
            return;
        }
        self.report_hide(self.hide_dropdown());
    }

    fn report_hide(&self, hidden: Result<(), jfn_platform_abi::MenuHideError>) {
        if let Err(e) = hidden {
            self.surface()
                .platform()
                .failed(PlatformError::new("dropdown menu hide", e));
        }
    }

    pub(super) fn popup_rect(&self) -> (i32, i32) {
        let p = self.popup.lock();
        (p.w, p.h)
    }

    // CEF OSR has no "set selected index" API for <select>: the popup is a real
    // RenderWidget that must be driven by forwarded input so Blink commits and
    // closes it cleanly (which is what lets it reopen). We render the menu
    // ourselves, then replay the user's pick into CEF's still-open popup —
    // arrow-key to the chosen row + Enter to commit, or Escape to cancel.
    fn dispatch_popup_selection(
        &self,
        outcome: MenuOutcome,
        current: Option<OptionIndex>,
        selectable: &[OptionIndex],
    ) {
        // Blink already closed the popup: a replayed Escape or arrow would land
        // on the page instead.
        if self.popup.lock().phase == PopupPhase::Hidden {
            return;
        }
        let Some(host) = self.host() else {
            return;
        };

        let send_key = |code: i32| {
            let down = KeyEvent {
                type_: sys::cef_key_event_type_t::KEYEVENT_RAWKEYDOWN.into(),
                windows_key_code: code,
                native_key_code: code,
                ..KeyEvent::default()
            };
            let up = KeyEvent {
                type_: sys::cef_key_event_type_t::KEYEVENT_KEYUP.into(),
                windows_key_code: code,
                native_key_code: code,
                ..KeyEvent::default()
            };
            host.send_key_event(Some(&down));
            host.send_key_event(Some(&up));
        };

        let MenuOutcome::Chosen(chosen) = outcome else {
            send_key(VK_ESCAPE);
            return;
        };
        let chosen = OptionIndex::new(chosen.get());

        // Arrow stepping is in selectable-option space (Blink skips disabled
        // rows), so map both the popup's current highlight and the target into
        // that space and step by the difference.
        let pos = |opt: OptionIndex| {
            selectable
                .iter()
                .position(|&v| v == opt)
                .and_then(|p| i32::try_from(p).ok())
        };
        let from = current.and_then(pos).unwrap_or(0);
        let Some(to) = pos(chosen) else {
            self.surface().platform().failed(PlatformError::new(
                "dropdown selection",
                format!("option {} is not selectable", chosen.get()),
            ));
            return;
        };
        let delta = to - from;
        let step = if delta >= 0 { VK_DOWN } else { VK_UP };
        for _ in 0..delta.abs() {
            send_key(step);
        }
        send_key(VK_RETURN);
    }
}

#[derive(Clone)]
struct DispatchPopupTask {
    inner: Arc<Inner>,
    outcome: MenuOutcome,
    current: Option<OptionIndex>,
    selectable: Vec<OptionIndex>,
    cef: CefObject<cef::sys::_cef_task_t, Self>,
}

impl cef::WrapTask for DispatchPopupTask {
    fn wrap_rc(&mut self, object: *mut cef::rc::RcImpl<cef::sys::_cef_task_t, Self>) {
        self.cef = object.into();
    }
}

impl cef::rc::Rc for DispatchPopupTask {
    fn as_base(&self) -> &cef::sys::cef_base_ref_counted_t {
        self.cef.as_base()
    }
}

impl cef::ImplTask for DispatchPopupTask {
    fn execute(&self) {
        self.inner.session.dispatch(|| {
            self.inner
                .dispatch_popup_selection(self.outcome, self.current, &self.selectable);
        });
    }

    fn get_raw(&self) -> *mut cef::sys::_cef_task_t {
        self.cef.raw()
    }
}
