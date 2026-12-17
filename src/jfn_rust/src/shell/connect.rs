//! The connect screen's view.
//!
//! It renders [`crate::connection::Screen`] and holds nothing else: no URL, no probe,
//! no navigation, and no clock that retires it.

use std::time::Instant;

use iced_core::widget::Id;
use iced_core::{Alignment, Color, Element, Length, Padding};
use iced_widget::{Widget as _, button, column, container, image, text};
use jfn_gpu_paint::DisplayRefresh;
use jfn_platform_abi::DisplayBackend;

use crate::connection::{FADE, Screen};

use crate::shell::actor::Deadline;
use crate::shell::lang::Strings;
use crate::shell::theme::{self, Theme};

pub const URL_FIELD: Id = Id::new("shell-connect-url");

#[derive(Clone, Debug)]
pub enum Message {
    UrlEdited(String),
    Submit,
    DismissFailure,
}

pub struct Connect {
    backend: DisplayBackend,
    strings: Strings,
    display: DisplayRefresh,
    /// Owned here so a widget-cache rebuild does not restart the turn.
    spinner_started: Instant,
}

impl Connect {
    #[must_use]
    pub fn new(backend: DisplayBackend, strings: Strings, display: DisplayRefresh) -> Self {
        Self {
            backend,
            strings,
            display,
            spinner_started: Instant::now(),
        }
    }

    #[must_use]
    pub fn view<'a>(
        &'a self,
        screen: &'a Screen,
    ) -> Element<'a, Message, Theme, iced_wgpu::Renderer> {
        let body: Element<'a, Message, Theme, iced_wgpu::Renderer> = match screen {
            Screen::Failed => self.failure_view(),
            Screen::Working { .. } | Screen::Retiring { .. } => self.spinner_view(screen),
            Screen::Form { address } => self.form_view(address),
            Screen::Gone => iced_widget::space::horizontal().boxed(),
        };
        container(body)
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(16)
            .align_x(Alignment::Center)
            .align_y(Alignment::Center)
            .class(theme::ContainerClass::Backdrop)
            .boxed()
    }

    fn form_view<'a>(&self, url: &'a str) -> Element<'a, Message, Theme, iced_wgpu::Renderer> {
        let submit = (!url.trim().is_empty()).then_some(Message::Submit);
        column![
            image(crate::shell::logo::handle())
                .width(Length::Fixed(crate::shell::logo::CONNECT_WIDTH)),
            text(self.strings.server_host).size(24),
            crate::shell::field::field(self.backend, URL_FIELD, self.strings.server_host_help, url)
                .on_input(Message::UrlEdited)
                .on_submit(Message::Submit)
                .padding(Padding::from([10, 13]))
                .size(16),
            button(text(self.strings.connect).center())
                .on_press_maybe(submit)
                .width(Length::Fill)
                .padding(Padding::from([12, 24])),
        ]
        .spacing(16)
        .width(Length::Fixed(450.0))
        .align_x(Alignment::Center)
        .boxed()
    }

    fn spinner_view(&self, screen: &Screen) -> Element<'_, Message, Theme, iced_wgpu::Renderer> {
        let o = opacity(screen);
        column![
            image(crate::shell::logo::handle())
                .width(Length::Fixed(crate::shell::logo::CONNECT_WIDTH))
                .opacity(o),
            crate::shell::spinner::Spinner::new(
                fade(theme::ACCENT, o),
                fade(theme::FIELD, o),
                self.spinner_started,
            )
            .view(),
        ]
        .spacing(32)
        .align_x(Alignment::Center)
        .boxed()
    }

    fn failure_view(&self) -> Element<'_, Message, Theme, iced_wgpu::Renderer> {
        column![
            text(self.strings.connection_failure).size(24),
            container(text(self.strings.unable_to_connect).center())
                .width(Length::Fixed(350.0))
                .padding(Padding::from([0, 24])),
            button(text(self.strings.got_it).center()).on_press(Message::DismissFailure),
        ]
        .spacing(32)
        .align_x(Alignment::Center)
        .boxed()
    }

    /// [`theme::BACKGROUND`] opaque while the screen is up, faded to zero alpha
    /// across the retirement, so the page appears through it rather than after it.
    pub fn backdrop(&self, screen: &Screen) -> Color {
        Color {
            a: opacity(screen),
            ..theme::BACKGROUND
        }
    }

    /// The spinner's next frame, when a refresh interval is available.
    #[must_use]
    pub fn deadline(&self, screen: &Screen) -> Deadline {
        let spinning = matches!(screen, Screen::Working { .. } | Screen::Retiring { .. });
        match (spinning, self.display.interval()) {
            (true, Some(interval)) => Deadline::at(Instant::now() + interval),
            _ => Deadline::none(),
        }
    }

    /// The URL field, for the caller to focus after every widget-tree rebuild.
    /// `None` once the field is gone.
    #[must_use]
    pub fn focus_target(&self, screen: &Screen) -> Option<Id> {
        matches!(screen, Screen::Form { .. }).then_some(URL_FIELD)
    }
}

/// 1.0 except across the retirement, where it runs to zero over [`FADE`].
fn opacity(screen: &Screen) -> f32 {
    match screen {
        Screen::Retiring { fade_from } => {
            1.0 - (fade_from.elapsed().as_secs_f32() / FADE.as_secs_f32()).clamp(0.0, 1.0)
        }
        _ => 1.0,
    }
}

fn fade(color: Color, opacity: f32) -> Color {
    Color {
        a: color.a * opacity,
        ..color
    }
}
