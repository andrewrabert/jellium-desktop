//! Application menu policy, composed into the shell and CEF adapters at startup.

use std::sync::Arc;

use crate::shell::ShellHandle;
use jfn_platform_abi::{
    LivePlatform, MenuDelivery, MenuItem, MenuItemId, MenuKind, MenuOpenError, MenuOutcome,
    MenuRequest, MenuSelection, PlatformError, WindowPoint,
};
use jfn_playback::Shutdown;

// CEF's custom command range. Shell edit menus use their own request-local IDs.
const TOGGLE_FULLSCREEN: MenuItemId = MenuItemId::new(26_500);
const CLIENT_SETTINGS: MenuItemId = MenuItemId::new(TOGGLE_FULLSCREEN.get() + 1);
const EXIT: MenuItemId = MenuItemId::new(TOGGLE_FULLSCREEN.get() + 2);

fn items(restricted: bool) -> Vec<MenuItem> {
    [
        (TOGGLE_FULLSCREEN, "Toggle Fullscreen"),
        (CLIENT_SETTINGS, "Settings"),
        (EXIT, "Exit"),
    ]
    .into_iter()
    .filter(|(id, _)| !restricted || *id != CLIENT_SETTINGS)
    .map(|(id, label)| MenuItem::Command {
        id,
        label: label.to_owned(),
        enabled: true,
    })
    .collect()
}

#[derive(Clone)]
pub struct AppMenu {
    platform: LivePlatform,
    shell: ShellHandle,
    shutdown: Shutdown,
}

impl AppMenu {
    #[must_use]
    pub const fn new(platform: LivePlatform, shell: ShellHandle, shutdown: Shutdown) -> Self {
        Self {
            platform,
            shell,
            shutdown,
        }
    }

    fn dispatch(&self, id: MenuItemId) {
        match id {
            TOGGLE_FULLSCREEN => {
                if let Some(lease) = self.platform.lease()
                    && let Err(error) = lease.platform().toggle_fullscreen()
                {
                    lease.failed(error);
                }
            }
            CLIENT_SETTINGS => self.shell.open_client_settings(),
            EXIT => self.shutdown.request(),
            _ => self.shutdown.fail(PlatformError::new(
                "application menu",
                format!("no command {}", id.get()),
            )),
        }
    }

    fn open_host(
        &self,
        anchor: WindowPoint,
        basis: jfn_platform_abi::WindowBasis,
        restricted: bool,
    ) -> Result<(), MenuOpenError> {
        let Some(lease) = self.platform.lease() else {
            return Ok(());
        };
        let MenuDelivery::Host(host) = lease.platform().menu_delivery(MenuKind::ContextMenu) else {
            return Ok(());
        };
        let menu = self.clone();
        host.open(MenuRequest {
            items: items(restricted),
            anchor,
            basis,
            width: 0,
            initial: None,
            on_selected: MenuSelection::new(move |outcome| {
                if let MenuOutcome::Chosen(id) = outcome {
                    menu.dispatch(id);
                }
            }),
        })
        .map(drop)
    }

    #[must_use]
    pub fn shell_actions(&self) -> crate::shell::ApplicationActions {
        let menu = self.clone();
        crate::shell::ApplicationActions {
            open_menu: Arc::new(move |anchor, basis, restricted| {
                menu.open_host(anchor, basis, restricted)
            }),
        }
    }

    #[must_use]
    pub fn cef_menu(&self) -> jfn_cef::ApplicationMenu {
        let menu = self.clone();
        jfn_cef::ApplicationMenu {
            items: items(false),
            on_selected: Arc::new(move |id| menu.dispatch(id)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jfn_playback::shutdown::Failure;
    #[test]
    fn restricted_menu_keeps_fullscreen_and_exit_but_omits_settings() {
        assert_eq!(
            items(false)
                .iter()
                .filter_map(|item| match item {
                    MenuItem::Command { id, .. } => Some(*id),
                    MenuItem::Separator => None,
                })
                .collect::<Vec<_>>(),
            [TOGGLE_FULLSCREEN, CLIENT_SETTINGS, EXIT]
        );
        assert_eq!(
            items(true)
                .iter()
                .filter_map(|item| match item {
                    MenuItem::Command { id, .. } => Some(*id),
                    MenuItem::Separator => None,
                })
                .collect::<Vec<_>>(),
            [TOGGLE_FULLSCREEN, EXIT]
        );
        let platform = LivePlatform::preparing();
        let (shutdown, mut failures) = Shutdown::new();
        let channel = crate::shell::actor::Channel::new(shutdown.clone());
        AppMenu::new(platform, channel.handle(), shutdown.clone()).dispatch(MenuItemId::new(-1));
        assert!(shutdown.is_requested());
        assert!(matches!(
            failures.try_recv(),
            Ok(Failure::Platform(error)) if error.to_string() == "application menu: no command -1"
        ));
    }
}
