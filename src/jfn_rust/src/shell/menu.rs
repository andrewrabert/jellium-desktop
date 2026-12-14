//! The edit menu, raised through the platform's own menu host.

use std::os::raw::c_int;

use jfn_platform_abi::{
    MenuDelivery, MenuItem, MenuKind, MenuOpenError, MenuRequest, MenuSelection, WindowPoint,
};

use crate::shell::actor::{Input, Target};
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
    pub const ALL: [Self; 6] = [
        Self::Undo,
        Self::Redo,
        Self::Cut,
        Self::Copy,
        Self::Paste,
        Self::SelectAll,
    ];

    #[must_use]
    pub const fn command(self) -> jfn_input::EditCommand {
        use jfn_input::EditCommand as E;
        match self {
            Self::Undo => E::Undo,
            Self::Redo => E::Redo,
            Self::Cut => E::Cut,
            Self::Copy => E::Copy,
            Self::Paste => E::Paste,
            Self::SelectAll => E::SelectAll,
        }
    }

    #[must_use]
    pub const fn label(self, strings: &Strings) -> &'static str {
        match self {
            Self::Undo => strings.undo,
            Self::Redo => strings.redo,
            Self::Cut => strings.cut,
            Self::Copy => strings.copy,
            Self::Paste => strings.paste,
            Self::SelectAll => strings.select_all,
        }
    }

    /// Enabled exactly when it would change something; Paste always.
    #[must_use]
    pub fn enabled(self, field: &Snapshot) -> bool {
        let edit = field.edit;
        match self {
            Self::Undo => edit.undo,
            Self::Redo => edit.redo,
            Self::Cut | Self::Copy => edit.text == jfn_input::FieldText::Selected,
            Self::Paste => true,
            Self::SelectAll => edit.text != jfn_input::FieldText::Empty,
        }
    }

    const fn id(self) -> c_int {
        MENU_ID_EDIT_FIRST
            + match self {
                Self::Undo => 0,
                Self::Redo => 1,
                Self::Cut => 2,
                Self::Copy => 3,
                Self::Paste => 4,
                Self::SelectAll => 5,
            }
    }
}

/// Raises the edit menu for `field` at `anchor`, in window coordinates. A
/// selection posts [`crate::shell::actor::Input::EditAt`] naming `field`; a dismissal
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
            let Some(item) = Item::ALL.into_iter().find(|item| item.id() == selected) else {
                return;
            };
            crate::shell::post(Input::EditAt {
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
            assert_ne!(item.id(), jfn_platform_abi::MENU_DISMISSED);
            assert_eq!(
                Item::ALL
                    .into_iter()
                    .filter(|other| other.id() == item.id())
                    .count(),
                1,
                "ids select exactly one command"
            );
        }
    }
}
