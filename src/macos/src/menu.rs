//! CEF's Alloy OSR popup renders `<select>` hover/selection highlights as
//! opaque black on macOS, so its popup runs invisibly and a native NSMenu is
//! presented in its place.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use jfn_platform_abi::{
    MenuHandle, MenuHost, MenuItem, MenuOpenError, MenuOutcome, MenuRequest, menu_has_selectable,
};

use crate::init::PlayerWindow;
use crate::ns_menu::{MenuEntry, MenuSpec, present_on_main};

pub(crate) struct NsMenuHost {
    window: Arc<PlayerWindow>,
    /// How many menus were opened; a menu's handle is its count.
    opened: AtomicU64,
}

impl NsMenuHost {
    pub(crate) const fn new(window: Arc<PlayerWindow>) -> Self {
        Self {
            window,
            opened: AtomicU64::new(0),
        }
    }
}

impl MenuHost for NsMenuHost {
    fn open(&self, req: MenuRequest) -> Result<MenuHandle, MenuOpenError> {
        if !menu_has_selectable(&req.items) {
            req.on_selected.resolve(MenuOutcome::Dismissed);
            return Err(MenuOpenError::NothingSelectable);
        }
        let (x, y) = req.anchor.floor();
        let entries = req
            .items
            .into_iter()
            .map(|item| match item {
                MenuItem::Separator => MenuEntry::Separator,
                MenuItem::Command { id, label, enabled } => MenuEntry::Command {
                    id,
                    title: label,
                    enabled,
                    checked: Some(id) == req.initial,
                },
            })
            .collect();
        let spec = MenuSpec {
            entries,
            x,
            y,
            positioned_on: req.initial,
            min_width: (req.width > 0).then_some(req.width),
        };
        present_on_main(Arc::clone(&self.window), spec, Some(req.on_selected));
        let id = self.opened.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        Ok(MenuHandle::new(
            std::num::NonZeroU64::new(id).unwrap_or(std::num::NonZeroU64::MIN),
        ))
    }
}
