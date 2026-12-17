//! Native CEF adapter for application menu data supplied by the composition root.

use cef::{ImplMenuModel, MenuModel};
use jfn_platform_abi::{MenuItem, MenuItemId};
use std::sync::Arc;

use crate::cef_bool::{CefBool, Refused};

/// Application-owned context menu policy injected into the browser session.
#[derive(Clone)]
pub struct ApplicationMenu {
    pub items: Vec<MenuItem>,
    pub on_selected: Arc<dyn Fn(MenuItemId) + Send + Sync>,
}

#[derive(Debug, thiserror::Error)]
#[error("CEF refused a change to the context menu")]
pub struct MenuModelRefused;

impl From<Refused> for MenuModelRefused {
    fn from(Refused: Refused) -> Self {
        Self
    }
}

pub fn build_closure(items: Vec<MenuItem>) -> Box<crate::client::ContextBuilderFn> {
    Box::new(move |model: &MenuModel| {
        for item in &items {
            match item {
                MenuItem::Separator => CefBool::from(model.add_separator()).accepted()?,
                MenuItem::Command { id, label, enabled } => {
                    let label = cef::CefString::from(label.as_str());
                    CefBool::from(model.add_item(id.get(), Some(&label))).accepted()?;
                    CefBool::from(model.set_enabled(id.get(), CefBool::from(*enabled).into()))
                        .accepted()?;
                }
            }
        }
        Ok(())
    })
}
