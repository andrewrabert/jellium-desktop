//! Root toplevel presentation state machine, configure/scale handling, and
//! window-mode transitions on [`ClientState`].

use std::num::NonZeroI32;
use std::sync::atomic::Ordering;

use parking_lot::Mutex;
use smithay_client_toolkit::reexports::csd_frame::WindowState;
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::xdg::XdgSurface as _;
use smithay_client_toolkit::shell::xdg::window::{
    self as sctk_window, Window, WindowConfigure, WindowHandler,
};
use smithay_client_toolkit::shm::slot::Buffer as SlotBuffer;
use tokio::sync::watch;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
    wp_fractional_scale_v1::{self, WpFractionalScaleV1},
};
use wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport;
#[cfg(feature = "kde-palette")]
use wayland_protocols_plasma::server_decoration_palette::client::org_kde_kwin_server_decoration_palette::OrgKdeKwinServerDecorationPalette;

use jfn_color::Rgb;
use jfn_platform_abi::{EffectiveDecorations, WindowDecorations};
use jfn_playback::lifecycle::LifecycleEvent;

use crate::client::{ClientError, ClientState};
use crate::window_state::{PublishError, WindowMode, WindowSize};

// Background behind the video/overlay, matching kBgColor (0x101010).
const BG: [u8; 3] = [0x10, 0x10, 0x10];
const DEFAULT_W: i32 = 1280;
const DEFAULT_H: i32 = 720;

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum DecorationRequest {
    Auto = 0,
    ClientSide = 1,
    ServerSide = 2,
}

impl DecorationRequest {
    pub(crate) const fn from_configured(configured: Option<WindowDecorations>) -> Self {
        match configured {
            None => Self::Auto,
            Some(WindowDecorations::Csd) => Self::ClientSide,
            Some(_) => Self::ServerSide,
        }
    }

    pub(crate) const fn to_sctk(self) -> sctk_window::WindowDecorations {
        match self {
            Self::Auto => sctk_window::WindowDecorations::ServerDefault,
            Self::ClientSide => sctk_window::WindowDecorations::RequestClient,
            Self::ServerSide => sctk_window::WindowDecorations::RequestServer,
        }
    }
}

#[derive(Copy, Clone)]
pub struct BootGeometry {
    pub(crate) w: i32,
    pub(crate) h: i32,
    pub(crate) maximized: bool,
}

impl Default for BootGeometry {
    fn default() -> Self {
        Self {
            w: DEFAULT_W,
            h: DEFAULT_H,
            maximized: false,
        }
    }
}

pub struct EffectiveState(Mutex<EffectiveDecorations>);

impl EffectiveState {
    pub(crate) const fn client_side() -> Self {
        Self(Mutex::new(EffectiveDecorations::ClientSide))
    }

    pub(crate) fn load(&self) -> EffectiveDecorations {
        *self.0.lock()
    }

    pub(crate) fn store(&self, mode: EffectiveDecorations) -> bool {
        std::mem::replace(&mut *self.0.lock(), mode) != mode
    }
}

#[derive(Copy, Clone)]
pub enum ModeRequest {
    Set(bool),
    Toggle,
}

impl ModeRequest {
    pub(crate) const fn resolve(self, current: bool) -> bool {
        match self {
            Self::Set(on) => on,
            Self::Toggle => !current,
        }
    }
}

mod floating_restore {
    use crate::window_state::{WindowMode, WindowSize};

    #[derive(Clone, Copy)]
    pub(super) struct FloatingRestore(Option<WindowSize>);

    impl FloatingRestore {
        pub(super) const EMPTY: Self = Self(None);

        pub(super) const fn size(self) -> Option<WindowSize> {
            self.0
        }

        pub(super) fn record(&mut self, mode: WindowMode, w: i32, h: i32) {
            if mode.uses_floating_restore() {
                self.0 = WindowSize::new(w, h);
            }
        }
    }
}
use floating_restore::FloatingRestore;

mod present_cap {
    use super::WindowConfigure;

    #[derive(Clone, Copy)]
    pub(super) struct Presented(());

    pub(super) const fn acked(_: &WindowConfigure) -> Presented {
        Presented(())
    }
}
use present_cap::Presented;

enum Presentation {
    Unconfigured,
    Configured(Presented),
    Mapped {
        present: Presented,
        size: WindowSize,
        background: SlotBuffer,
    },
}

impl Presentation {
    const fn size(&self) -> Option<WindowSize> {
        match self {
            Self::Unconfigured | Self::Configured(_) => None,
            Self::Mapped { size, .. } => Some(*size),
        }
    }

    fn configured(&mut self, acked: Presented) {
        match self {
            Self::Unconfigured | Self::Configured(_) => *self = Self::Configured(acked),
            Self::Mapped { present, .. } => *present = acked,
        }
    }
}

mod presentation {
    use std::num::NonZeroI32;

    use crate::window_state::{WindowMode, WindowSize};

    #[derive(Clone, Copy)]
    pub(super) struct Inputs {
        pub(super) mapped: bool,
        pub(super) pending_configure: bool,
        pub(super) size: Option<WindowSize>,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum Step {
        Wait,
        Present,
    }

    pub(super) const fn plan(i: Inputs) -> Step {
        if !i.pending_configure && !i.mapped {
            return Step::Wait;
        }
        if i.size.is_none() {
            return Step::Wait;
        }
        Step::Present
    }

    pub(super) fn resolve_logical_size(
        pending: (Option<NonZeroI32>, Option<NonZeroI32>),
        cur: Option<WindowSize>,
        floating: Option<WindowSize>,
        mode: WindowMode,
    ) -> Option<WindowSize> {
        let pick =
            |pending: Option<NonZeroI32>, cur: Option<i32>, floating: Option<i32>| -> Option<i32> {
                pending.map_or_else(
                    || {
                        if mode.uses_floating_restore() {
                            floating
                        } else {
                            cur.or(floating)
                        }
                    },
                    |p| Some(p.get()),
                )
            };
        let w = pick(
            pending.0,
            cur.map(WindowSize::w),
            floating.map(WindowSize::w),
        )?;
        let h = pick(
            pending.1,
            cur.map(WindowSize::h),
            floating.map(WindowSize::h),
        )?;
        WindowSize::new(w, h)
    }
}
use presentation::resolve_logical_size;

pub struct ToplevelState {
    decorations_negotiated: bool,
    #[cfg(feature = "kde-palette")]
    palette: Option<OrgKdeKwinServerDecorationPalette>,
    viewport: WpViewport,
    bg: [u8; 3],
    pub(crate) theme_color: watch::Receiver<Rgb>,
    #[allow(dead_code)]
    frac_mgr: Option<WpFractionalScaleManagerV1>,
    #[allow(dead_code)]
    frac_scale: Option<WpFractionalScaleV1>,
    pending_w: Option<NonZeroI32>,
    pending_h: Option<NonZeroI32>,
    mode: WindowMode,
    suspended: bool,
    floating: FloatingRestore,
    presentation: Presentation,
    pre_fs_maximized: bool,
}

impl ToplevelState {
    pub(crate) fn new(
        decorations_negotiated: bool,
        #[cfg(feature = "kde-palette")] palette: Option<OrgKdeKwinServerDecorationPalette>,
        viewport: WpViewport,
        frac_mgr: Option<WpFractionalScaleManagerV1>,
        frac_scale: Option<WpFractionalScaleV1>,
        boot: BootGeometry,
    ) -> Self {
        let mut floating = FloatingRestore::EMPTY;
        floating.record(WindowMode::Floating, boot.w, boot.h);
        Self {
            decorations_negotiated,
            #[cfg(feature = "kde-palette")]
            palette,
            viewport,
            bg: BG,
            theme_color: watch::channel(Rgb::from_packed(0)).1,
            frac_mgr,
            frac_scale,
            pending_w: None,
            pending_h: None,
            mode: WindowMode::Floating,
            suspended: false,
            floating,
            presentation: Presentation::Unconfigured,
            pre_fs_maximized: false,
        }
    }

    pub(crate) fn clear_presentation(&mut self) {
        self.presentation = Presentation::Unconfigured;
    }

    const fn mapped_present(&self) -> Option<Presented> {
        match self.presentation {
            Presentation::Mapped { present, .. } => Some(present),
            Presentation::Unconfigured | Presentation::Configured(_) => None,
        }
    }
}

impl ClientState {
    fn surface(&self) -> &WlSurface {
        self.window.wl_surface()
    }

    pub(crate) fn present_if_pending(&self) -> bool {
        if let Some(_present) = self.toplevel.mapped_present()
            && self
                .rt
                .client()
                .pending_present
                .swap(false, Ordering::Acquire)
        {
            self.surface().commit();
            true
        } else {
            false
        }
    }

    pub(crate) fn apply_fullscreen_request(&mut self, request: ModeRequest) {
        let on = request.resolve(matches!(self.toplevel.mode, WindowMode::Fullscreen));
        if on {
            if !matches!(self.toplevel.mode, WindowMode::Fullscreen) {
                self.toplevel.pre_fs_maximized =
                    matches!(self.toplevel.mode, WindowMode::Maximized);
            }
            self.window.set_fullscreen(None);
        } else {
            self.window.unset_fullscreen();
            if self.toplevel.pre_fs_maximized {
                self.window.set_maximized();
                self.toplevel.pre_fs_maximized = false;
            }
        }
    }

    pub(crate) fn apply_maximized_request(&self, request: ModeRequest) {
        if request.resolve(matches!(self.toplevel.mode, WindowMode::Maximized)) {
            self.window.set_maximized();
        } else {
            self.window.unset_maximized();
        }
    }

    pub(crate) fn set_theme_color(&mut self, color: Rgb) -> Result<(), ClientError> {
        let [_, r, g, b] = color.packed().to_be_bytes();
        let bg = [r, g, b];
        if bg != self.toplevel.bg {
            self.toplevel.bg = bg;
            if matches!(self.toplevel.presentation, Presentation::Mapped { .. }) {
                let repainted = self.attach_background()?;
                if let Presentation::Mapped { background, .. } = &mut self.toplevel.presentation {
                    *background = repainted;
                }
                crate::overlays::damage_all(self.surface());
                self.rt.client().request_present();
            }
        }
        Ok(())
    }

    #[cfg(feature = "kde-palette")]
    pub(crate) fn set_titlebar_palette(&self, path: String) {
        if let Some(titlebar) = &self.toplevel.palette {
            titlebar.set_palette(path);
        }
    }

    fn resolve_logical(&self) -> Option<WindowSize> {
        resolve_logical_size(
            (self.toplevel.pending_w, self.toplevel.pending_h),
            self.toplevel.presentation.size(),
            self.toplevel.floating.size(),
            self.toplevel.mode,
        )
    }

    fn try_present(&mut self) -> Result<(), ClientError> {
        let size = self.resolve_logical();
        let step = presentation::plan(presentation::Inputs {
            mapped: matches!(self.toplevel.presentation, Presentation::Mapped { .. }),
            pending_configure: matches!(self.toplevel.presentation, Presentation::Configured(_)),
            size,
        });
        match (step, size) {
            (presentation::Step::Present, Some(size)) => self.execute_present(size),
            (presentation::Step::Present, None) | (presentation::Step::Wait, _) => Ok(()),
        }
    }

    fn execute_present(&mut self, size: WindowSize) -> Result<(), ClientError> {
        let (w, h) = (size.w(), size.h());
        self.rt
            .window()
            .representable(size)
            .map_err(|source| PublishError::Extent { w, h, source })?;

        match &mut self.toplevel.presentation {
            Presentation::Unconfigured => return Ok(()),
            Presentation::Configured(present) => {
                let present = *present;
                let background = self.attach_background()?;
                self.toplevel.presentation = Presentation::Mapped {
                    present,
                    size,
                    background,
                };
                tracing::info!(target: "Main", "root window: first configure {w}x{h} (app toplevel is live)");
            }
            Presentation::Mapped { size: shown, .. } => *shown = size,
        }
        self.window.xdg_surface().set_window_geometry(0, 0, w, h);
        self.toplevel.viewport.set_destination(w, h);
        crate::overlays::damage_all(self.surface());
        self.toplevel.floating.record(self.toplevel.mode, w, h);

        self.rt.proxy().set_window_size(size);
        self.rt
            .window()
            .publish(self.rt, size, self.toplevel.mode)?;

        self.rt
            .client()
            .pending_present
            .store(true, Ordering::Release);
        Ok(())
    }

    fn attach_background(&mut self) -> Result<SlotBuffer, ClientError> {
        let [r, g, b] = self.toplevel.bg;
        let background = crate::overlays::draw_argb8888(&mut self.shm_pool, 1, 1, |dst| {
            dst.copy_from_slice(&[b, g, r, 0xFF]);
            Ok(())
        })?;
        background.attach_to(self.surface())?;
        Ok(background)
    }
}

impl WindowHandler for ClientState {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window) {
        self.rt.playback().shutdown().request();
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &Window,
        configure: WindowConfigure,
        _: u32,
    ) {
        if self.handled.is_err() {
            return;
        }
        let (w, h) = configure.new_size;
        let extents = w
            .map(NonZeroI32::try_from)
            .transpose()
            .and_then(|w| Ok((w, h.map(NonZeroI32::try_from).transpose()?)));
        (self.toplevel.pending_w, self.toplevel.pending_h) = match extents {
            Ok(extents) => extents,
            Err(e) => {
                self.handled = Err(ClientError::ConfiguredExtent(e));
                return;
            }
        };

        self.toplevel.mode = if configure.is_fullscreen() {
            WindowMode::Fullscreen
        } else if configure.is_maximized() {
            WindowMode::Maximized
        } else if configure.state.intersects(WindowState::TILED) {
            WindowMode::Tiled
        } else {
            WindowMode::Floating
        };

        let suspended = configure.state.contains(WindowState::SUSPENDED);
        if suspended != self.toplevel.suspended {
            self.toplevel.suspended = suspended;
            self.rt
                .playback()
                .lifecycle()
                .report(LifecycleEvent::Visible(!suspended));
        }

        if self.toplevel.decorations_negotiated {
            let effective = match configure.decoration_mode {
                sctk_window::DecorationMode::Client => EffectiveDecorations::ClientSide,
                sctk_window::DecorationMode::Server => EffectiveDecorations::ServerSide,
            };
            if self.rt.client().set_effective_decorations(effective) {
                tracing::info!(target: "Main", "decorations: compositor set {effective:?}");
            }
        }

        self.toplevel
            .presentation
            .configured(present_cap::acked(&configure));
        self.handled = self.try_present();
    }
}

impl Dispatch<WpFractionalScaleV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            if state.handled.is_err() {
                return;
            }
            let Some(scale) = crate::scale::Scale120::from_wire(scale) else {
                state.handled = Err(ClientError::PreferredScale(scale));
                return;
            };
            state.rt.window().report_scale(scale);
            state.handled = state.try_present();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ModeRequest;
    use super::presentation::{Inputs, Step, plan};
    use super::resolve_logical_size;
    use crate::window_state::{WindowMode, WindowSize};
    use std::num::NonZeroI32;

    #[test]
    fn set_ignores_the_current_mode_and_toggle_negates_it() {
        for current in [false, true] {
            assert!(ModeRequest::Set(true).resolve(current));
            assert!(!ModeRequest::Set(false).resolve(current));
            assert_eq!(ModeRequest::Toggle.resolve(current), !current);
        }
    }

    fn inputs(mapped: bool, pending_configure: bool, size: bool) -> Inputs {
        Inputs {
            mapped,
            pending_configure,
            size: size.then(|| WindowSize::new(1280, 720)).flatten(),
        }
    }

    #[test]
    fn no_configure_and_unmapped_waits() {
        for size in [false, true] {
            assert_eq!(plan(inputs(false, false, size)), Step::Wait);
        }
    }

    #[test]
    fn unresolvable_size_waits() {
        assert_eq!(plan(inputs(false, true, false)), Step::Wait);
        assert_eq!(plan(inputs(true, false, false)), Step::Wait);
    }

    #[test]
    fn presents_once_configured_and_sized() {
        assert_eq!(plan(inputs(false, true, true)), Step::Present);
        assert_eq!(plan(inputs(true, true, true)), Step::Present);
        assert_eq!(plan(inputs(true, false, true)), Step::Present);
    }

    const NONE: (Option<NonZeroI32>, Option<NonZeroI32>) = (None, None);

    fn pending(w: i32, h: i32) -> (Option<NonZeroI32>, Option<NonZeroI32>) {
        (NonZeroI32::new(w), NonZeroI32::new(h))
    }

    fn size(w: i32, h: i32) -> Option<WindowSize> {
        WindowSize::new(w, h)
    }

    #[test]
    fn maximized_without_any_size_uses_floating() {
        assert_eq!(
            resolve_logical_size(NONE, None, size(1280, 720), WindowMode::Maximized),
            size(1280, 720)
        );
        assert_eq!(
            resolve_logical_size(NONE, None, size(1280, 720), WindowMode::Fullscreen),
            size(1280, 720)
        );
    }

    #[test]
    fn tiled_without_any_size_uses_floating() {
        assert_eq!(
            resolve_logical_size(NONE, None, size(1280, 720), WindowMode::Tiled),
            size(1280, 720)
        );
        assert!(!WindowMode::Tiled.uses_floating_restore());
    }

    #[test]
    fn floating_without_compositor_size_uses_floating() {
        assert_eq!(
            resolve_logical_size(NONE, None, size(1280, 720), WindowMode::Floating),
            size(1280, 720)
        );
    }

    #[test]
    fn unmaximize_uses_floating_not_stale_cur() {
        assert_eq!(
            resolve_logical_size(NONE, size(1920, 1080), size(800, 600), WindowMode::Floating),
            size(800, 600)
        );
    }

    #[test]
    fn compositor_size_wins_for_every_mode() {
        for mode in [
            WindowMode::Floating,
            WindowMode::Tiled,
            WindowMode::Maximized,
            WindowMode::Fullscreen,
        ] {
            assert_eq!(
                resolve_logical_size(pending(2560, 1440), size(800, 600), size(1280, 720), mode),
                size(2560, 1440)
            );
        }
    }

    #[test]
    fn last_completed_size_bridges_a_bare_configure() {
        assert_eq!(
            resolve_logical_size(
                NONE,
                size(2560, 1440),
                size(1280, 720),
                WindowMode::Maximized
            ),
            size(2560, 1440)
        );
    }
}
