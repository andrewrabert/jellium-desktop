use std::sync::Weak;

use jfn_config::{CurrentSettings, Settings};
use tokio::sync::watch;

use crate::web_overlay::Overlay;

/// Tells the page each server address the app changes to.
pub struct WebServerAddress {
    overlay: Weak<Overlay>,
    settings: watch::Receiver<Settings>,
}

impl WebServerAddress {
    pub(crate) fn new(overlay: Weak<Overlay>, settings: &CurrentSettings) -> Self {
        Self {
            overlay,
            settings: settings.subscribe(),
        }
    }

    pub(crate) async fn run(mut self) {
        let mut told = self.settings.borrow_and_update().server_url().to_owned();
        while self.settings.changed().await.is_ok() {
            let address = self.settings.borrow_and_update().server_url().to_owned();
            if address == told {
                continue;
            }
            let Some(overlay) = self.overlay.upgrade() else {
                return;
            };
            overlay.with_client(crate::client::Inner::tell_server_address);
            told = address;
        }
    }
}
