use crate::cef_object::CefObject;
use cef::rc::Rc;
use cef::*;
use jfn_platform_abi::{MenuOpenError, WindowStateError};
use std::os::raw::{c_int, c_void};
use std::sync::Arc;

use crate::cef_string::userfree_to_string;
use crate::client::Inner;
use crate::platform_ops::{MENU_DISMISSED, MenuDelivery, MenuItem, MenuKind, MenuRequest};

const STRIP_ACCEL_KEEP: u8 = b'&';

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

impl cef::ImplContextMenuHandler for JfnContextMenuHandlerBuilder {
    fn on_before_context_menu(
        &self,
        _browser: Option<&mut Browser>,
        _frame: Option<&mut Frame>,
        _params: Option<&mut ContextMenuParams>,
        model: Option<&mut MenuModel>,
    ) {
        let Some(m) = model else { return };
        m.remove(sys::cef_menu_id_t::MENU_ID_PRINT as c_int);
        m.remove(sys::cef_menu_id_t::MENU_ID_VIEW_SOURCE as c_int);
        let reload_id = sys::cef_menu_id_t::MENU_ID_RELOAD as c_int;
        if m.index_of(reload_id) < 0 {
            m.add_item(reload_id, Some(&CefString::from("Reload")));
        }
        loop {
            let n = m.count();
            if n == 0 {
                break;
            }
            let t: sys::cef_menu_item_type_t = m.type_at(n - 1).into();
            if t == sys::cef_menu_item_type_t::MENUITEMTYPE_SEPARATOR {
                m.remove_at(n - 1);
            } else {
                break;
            }
        }
        if self.inner.has_context_menu_builder() {
            m.add_separator();
            // C++ thunk uses CefMenuModelCToCpp::Wrap which adopts one ref.
            unsafe { Rc::add_ref(m) };
            let raw = ImplMenuModel::get_raw(m).cast::<c_void>();
            self.inner.invoke_context_menu_builder(raw);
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
            return 0;
        };
        if model.count() == 0 {
            callback.cancel();
            return 1;
        }
        let MenuDelivery::Host(host) = self
            .inner
            .surface()
            .platform()
            .menu_delivery(MenuKind::ContextMenu)
        else {
            callback.cancel();
            return 1;
        };
        let reported = jfn_platform_abi::WebPoint::from_view(
            f64::from(params.xcoord()),
            f64::from(params.ycoord()),
        );
        let (anchor, basis) = match jfn_input::web_to_window_point(reported) {
            Ok(at) => at,
            Err(e) => {
                if !matches!(
                    e,
                    WindowStateError::NoWindow
                        | WindowStateError::WebOffsetUnstated
                        | WindowStateError::NoPlatform
                ) {
                    jfn_logging::log(
                        jfn_logging::Category::Cef,
                        jfn_logging::Level::Error,
                        &format!("context menu anchor: window state: {e}"),
                    );
                }
                callback.cancel();
                return 1;
            }
        };
        let Some(session) = self.inner.menu_open() else {
            callback.cancel();
            return 1;
        };
        self.inner.store_pending_menu_callback(callback.clone());

        let mut items = Vec::with_capacity(model.count());
        for i in 0..model.count() {
            let t: sys::cef_menu_item_type_t = model.type_at(i).into();
            if t == sys::cef_menu_item_type_t::MENUITEMTYPE_SEPARATOR {
                items.push(MenuItem {
                    id: 0,
                    label: String::new(),
                    enabled: false,
                    separator: true,
                });
            } else {
                let raw_label = userfree_to_string(&model.label_at(i));
                let mut label = String::with_capacity(raw_label.len());
                for b in raw_label.bytes() {
                    if b != STRIP_ACCEL_KEEP {
                        label.push(b as char);
                    }
                }
                if !raw_label.is_ascii() {
                    label = raw_label.chars().filter(|c| *c != '&').collect();
                }
                items.push(MenuItem {
                    id: model.command_id_at(i),
                    label,
                    enabled: model.is_enabled_at(i) != 0,
                    separator: false,
                });
            }
        }

        let opened = host.open(MenuRequest {
            items,
            anchor,
            basis,
            width: 0,
            initial: MENU_DISMISSED,
            on_selected: self.inner.menu_selection_callback(session),
        });
        match opened {
            Ok(_) | Err(MenuOpenError::NothingSelectable) => {}
            Err(e) => jfn_logging::log(
                jfn_logging::Category::Cef,
                jfn_logging::Level::Error,
                &format!("context menu: {e}"),
            ),
        }
        1
    }

    fn get_raw(&self) -> *mut cef::sys::_cef_context_menu_handler_t {
        self.cef.raw()
    }
}
