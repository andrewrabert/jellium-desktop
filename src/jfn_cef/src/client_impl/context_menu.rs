use crate::cef_object::CefObject;
use cef::*;
use jfn_platform_abi::{
    MenuDelivery, MenuItem, MenuItemId, MenuKind, MenuOpenError, MenuRequest, PlatformError,
    WindowStateError,
};
use std::os::raw::c_int;
use std::sync::Arc;

use crate::MenuModelRefused;
use crate::cef_bool::{CefBool, Handling};
use crate::cef_string::userfree_to_string;
use crate::client::Inner;

/// What `MenuModel::index_of` answers for a command the menu does not have.
const NOT_IN_MENU: c_int = -1;

#[derive(Clone)]
pub struct JfnContextMenuHandlerBuilder {
    pub(super) inner: Arc<Inner>,
    pub(super) cef: CefObject<cef::sys::_cef_context_menu_handler_t, Self>,
}

impl cef::WrapContextMenuHandler for JfnContextMenuHandlerBuilder {
    fn wrap_rc(
        &mut self,
        object: *mut cef::rc::RcImpl<cef::sys::_cef_context_menu_handler_t, Self>,
    ) {
        self.cef = object.into();
    }
}

impl cef::rc::Rc for JfnContextMenuHandlerBuilder {
    fn as_base(&self) -> &cef::sys::cef_base_ref_counted_t {
        self.cef.as_base()
    }
}

fn offer_commands(inner: &Inner, menu: &MenuModel) -> Result<(), MenuModelRefused> {
    menu.remove(sys::cef_menu_id_t::MENU_ID_PRINT as c_int);
    menu.remove(sys::cef_menu_id_t::MENU_ID_VIEW_SOURCE as c_int);
    let reload_id = sys::cef_menu_id_t::MENU_ID_RELOAD as c_int;
    if menu.index_of(reload_id) == NOT_IN_MENU {
        CefBool::from(menu.add_item(reload_id, Some(&CefString::from("Reload")))).accepted()?;
    }
    while let Some(last) = menu.count().checked_sub(1) {
        let t: sys::cef_menu_item_type_t = menu.type_at(last).into();
        if t != sys::cef_menu_item_type_t::MENUITEMTYPE_SEPARATOR {
            break;
        }
        CefBool::from(menu.remove_at(last)).accepted()?;
    }
    if inner.has_context_menu_builder() {
        CefBool::from(menu.add_separator()).accepted()?;
        inner.invoke_context_menu_builder(menu)?;
    }
    Ok(())
}

impl cef::ImplContextMenuHandler for JfnContextMenuHandlerBuilder {
    fn on_before_context_menu(
        &self,
        _browser: Option<&mut Browser>,
        _frame: Option<&mut Frame>,
        _params: Option<&mut ContextMenuParams>,
        model: Option<&mut MenuModel>,
    ) {
        let Some(menu) = model else { return };
        if let Err(e) = offer_commands(&self.inner, menu) {
            self.inner
                .surface()
                .platform()
                .failed(PlatformError::new("context menu", e));
        }
    }
    fn run_context_menu(
        &self,
        browser: Option<&mut Browser>,
        _frame: Option<&mut Frame>,
        params: Option<&mut ContextMenuParams>,
        model: Option<&mut MenuModel>,
        callback: Option<&mut RunContextMenuCallback>,
    ) -> c_int {
        let (Some(_browser), Some(params), Some(model), Some(callback)) =
            (browser, params, model, callback)
        else {
            return Handling::Default.into();
        };
        if model.count() == 0 {
            callback.cancel();
            return Handling::Handled.into();
        }
        let MenuDelivery::Host(host) = self
            .inner
            .surface()
            .platform()
            .menu_delivery(MenuKind::ContextMenu)
        else {
            callback.cancel();
            return Handling::Handled.into();
        };
        let reported = jfn_platform_abi::WebPoint::from_view(
            f64::from(params.xcoord()),
            f64::from(params.ycoord()),
        );
        let (anchor, basis) = match jfn_input::web_to_window_point(
            self.inner.surface().platform().platform(),
            reported,
        ) {
            Ok(at) => at,
            Err(e) => {
                if !matches!(
                    e,
                    WindowStateError::NoWindow
                        | WindowStateError::WebOffsetUnstated
                        | WindowStateError::NoPlatform
                ) {
                    self.inner
                        .surface()
                        .platform()
                        .failed(PlatformError::new("context menu anchor", e));
                }
                callback.cancel();
                return Handling::Handled.into();
            }
        };
        let Some(session) = self.inner.menu_open() else {
            callback.cancel();
            return Handling::Handled.into();
        };
        self.inner.store_pending_menu_callback(callback.clone());

        let mut items = Vec::with_capacity(model.count());
        for i in 0..model.count() {
            let t: sys::cef_menu_item_type_t = model.type_at(i).into();
            if t == sys::cef_menu_item_type_t::MENUITEMTYPE_SEPARATOR {
                items.push(MenuItem::Separator);
            } else {
                let raw_label = match userfree_to_string(&model.label_at(i)) {
                    Ok(label) => label,
                    Err(e) => {
                        self.inner
                            .surface()
                            .platform()
                            .failed(PlatformError::new("context menu label", e));
                        return Handling::Handled.into();
                    }
                };
                items.push(MenuItem::Command {
                    id: MenuItemId::new(model.command_id_at(i)),
                    label: raw_label.chars().filter(|c| *c != '&').collect(),
                    enabled: CefBool::from(model.is_enabled_at(i)) == CefBool::True,
                });
            }
        }

        let opened = host.open(MenuRequest {
            items,
            anchor,
            basis,
            width: 0,
            initial: None,
            on_selected: self.inner.menu_selection_callback(session),
        });
        match opened {
            Ok(_) | Err(MenuOpenError::NothingSelectable) => {}
            Err(e) => self
                .inner
                .surface()
                .platform()
                .failed(PlatformError::new("context menu", e)),
        }
        Handling::Handled.into()
    }

    fn get_raw(&self) -> *mut cef::sys::_cef_context_menu_handler_t {
        self.cef.raw()
    }
}
