use jfn_color::Rgb;
use tokio::sync::watch;

use crate::shell::state::ChromeInputs;

const STARTUP: Rgb = Rgb::from_packed(0x0010_1010);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectScreen {
    Showing,
    Dismissed,
}

pub struct ThemeColor {
    published: watch::Sender<Rgb>,
    connect_screen: watch::Sender<ConnectScreen>,
}

impl ThemeColor {
    pub fn new() -> Self {
        Self {
            published: watch::Sender::new(STARTUP),
            connect_screen: watch::Sender::new(ConnectScreen::Showing),
        }
    }

    pub fn subscribe(&self) -> watch::Receiver<Rgb> {
        self.published.subscribe()
    }

    pub fn connect_screen(&self) -> watch::Sender<ConnectScreen> {
        self.connect_screen.clone()
    }

    pub async fn publish(
        self,
        mut page_color: watch::Receiver<Rgb>,
        video_color: Rgb,
        mut chrome: watch::Receiver<ChromeInputs>,
    ) {
        let mut connect_screen = self.connect_screen.subscribe();
        loop {
            let screen = *connect_screen.borrow_and_update();
            let video_active = chrome.borrow_and_update().video_active;
            let page = *page_color.borrow_and_update();
            let color = match screen {
                ConnectScreen::Showing => STARTUP,
                ConnectScreen::Dismissed if video_active => video_color,
                ConnectScreen::Dismissed => page,
            };
            self.published.send_if_modified(|published| {
                let changed = *published != color;
                *published = color;
                changed
            });
            tokio::select! {
                reported = page_color.changed() => {
                    if reported.is_err() {
                        return;
                    }
                }
                Ok(()) = connect_screen.changed() => {}
                Ok(()) = chrome.changed() => {}
            }
        }
    }
}
