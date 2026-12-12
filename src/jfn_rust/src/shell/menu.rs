//! The edit menu, raised through the platform's own menu host.

use std::os::raw::c_int;

use jfn_platform_abi::{
    MenuDelivery, MenuItem, MenuKind, MenuOpenError, MenuRequest, MenuSelection, WindowPoint,
};

use crate::shell::actor::{Target, Work};
use crate::shell::fields::Snapshot;
use crate::shell::lang::Strings;

/// Edit commands are local to this request; zero is reserved for Windows menu cancellation.
const MENU_ID_EDIT_FIRST: c_int = 1;

/// The edit menu's items, in order.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Item {
    Undo,
    Redo,
    Cut,
    Copy,
    Paste,
    SelectAll,
}

impl Item {
    pub const ALL: [Item; 6] = [
        Item::Undo,
        Item::Redo,
        Item::Cut,
        Item::Copy,
        Item::Paste,
        Item::SelectAll,
    ];

    #[must_use]
    pub fn command(self) -> jfn_input::EditCommand {
        use jfn_input::EditCommand as E;
        match self {
            Item::Undo => E::Undo,
            Item::Redo => E::Redo,
            Item::Cut => E::Cut,
            Item::Copy => E::Copy,
            Item::Paste => E::Paste,
            Item::SelectAll => E::SelectAll,
        }
    }

    #[must_use]
    pub fn label(self, strings: &Strings) -> &'static str {
        match self {
            Item::Undo => strings.undo,
            Item::Redo => strings.redo,
            Item::Cut => strings.cut,
            Item::Copy => strings.copy,
            Item::Paste => strings.paste,
            Item::SelectAll => strings.select_all,
        }
    }

    /// Enabled exactly when it would change something; Paste always.
    #[must_use]
    pub fn enabled(self, field: &Snapshot) -> bool {
        let edit = field.edit;
        match self {
            Item::Undo => edit.undo,
            Item::Redo => edit.redo,
            Item::Cut | Item::Copy => edit.text == jfn_input::FieldText::Selected,
            Item::Paste => true,
            Item::SelectAll => edit.text != jfn_input::FieldText::Empty,
        }
    }

    fn id(self) -> c_int {
        MENU_ID_EDIT_FIRST
            + match self {
                Item::Undo => 0,
                Item::Redo => 1,
                Item::Cut => 2,
                Item::Copy => 3,
                Item::Paste => 4,
                Item::SelectAll => 5,
            }
    }

    fn from_id(id: c_int) -> Option<Item> {
        Item::ALL.into_iter().find(|item| item.id() == id)
    }
}

/// Raises the edit menu for `field` at `anchor`, in window coordinates. A
/// selection posts [`crate::shell::actor::Work::EditAt`] naming `field`; a dismissal
/// posts nothing. No accelerator text is drawn.
///
/// # Errors
///
/// Returns a [`MenuOpenError`] when the host menu cannot be opened.
pub fn open_edit(
    field: &Snapshot,
    anchor: WindowPoint,
    basis: jfn_platform_abi::WindowBasis,
    strings: &Strings,
) -> Result<(), MenuOpenError> {
    let Some(lease) = jfn_platform_abi::try_lease() else {
        return Ok(());
    };
    let MenuDelivery::Host(host) = lease.platform().menu_delivery(MenuKind::ContextMenu) else {
        return Ok(());
    };
    let items = Item::ALL
        .into_iter()
        .map(|item| MenuItem {
            id: item.id(),
            label: item.label(strings).to_owned(),
            enabled: item.enabled(field),
            separator: false,
        })
        .collect();
    let id = field.id.clone();
    host.open(MenuRequest {
        items,
        anchor,
        basis,
        width: 0,
        initial: jfn_platform_abi::MENU_DISMISSED,
        on_selected: MenuSelection::new(move |selected| {
            let Some(item) = Item::from_id(selected) else {
                return;
            };
            crate::shell::post(Work::EditAt {
                field: Target::Named(id),
                command: item.command(),
            });
        }),
    })
    .map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn edit_command_ids_round_trip_without_using_native_cancellation_ids() {
        for item in Item::ALL {
            assert!(item.id() > 0, "Windows reserves zero for cancellation");
            assert_eq!(Item::from_id(item.id()), Some(item));
        }
        assert_eq!(Item::from_id(0), None);
        assert_eq!(Item::from_id(jfn_platform_abi::MENU_DISMISSED), None);
    }
}
