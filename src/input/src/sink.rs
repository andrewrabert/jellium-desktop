//! The two consumers the router feeds, and the slots they install into.
//!
//! Each slot is filled once at boot — jellyfin-web's CEF layer fills the web
//! slot, the shell overlay fills the shell slot — and an unfilled slot drops
//! everything routed to it.

use crate::Router;
use crate::route::ShellState;
use jfn_platform_abi::{WebPoint, WindowPoint};
use std::os::raw::c_int;

pub trait WebInput: Send + Sync {
    #[allow(clippy::too_many_arguments)] // mirrors CEF's KeyEvent layout 1:1
    fn send_key_event(
        &self,
        type_: c_int,
        modifiers: u32,
        windows_key_code: c_int,
        native_key_code: c_int,
        is_system_key: bool,
        character: u16,
        unmodified_character: u16,
    );
    fn send_mouse_click(
        &self,
        p: WebPoint,
        modifiers: u32,
        button: c_int,
        mouse_up: bool,
        click_count: c_int,
    );
    fn send_mouse_move(&self, p: WebPoint, modifiers: u32);
    fn send_mouse_leave(&self, p: WebPoint, modifiers: u32);
    fn send_mouse_wheel(&self, p: WebPoint, modifiers: u32, delta_x: c_int, delta_y: c_int);
    fn send_touch_event(
        &self,
        id: c_int,
        p: WebPoint,
        modifiers: u32,
        phase: crate::touch::TouchPhase,
    );
    fn capture_lost(&self);
    fn set_focus(&self, focus: bool);
    fn go_back(&self);
    fn go_forward(&self);
    fn undo(&self);
    fn redo(&self);
    fn cut(&self);
    fn copy(&self);
    fn paste(&self);
    fn select_all(&self);
    fn is_alive(&self) -> bool;
}

pub trait ShellInput: Send + Sync {
    /// A press on [`crate::route::ShellHit::Drag`] or
    /// [`crate::route::ShellHit::Grip`]. The implementation reaches the
    /// window controls through `Platform::titlebar_controls` and calls
    /// `TitlebarControls::start_move` / `start_resize` on the press itself;
    /// a second press on the drag region inside 400 ms calls
    /// `toggle_maximize` instead. Never reaches the widget tree.
    fn window_gesture(&self, hit: crate::route::ShellHit);
    /// A right-press anywhere the shell owns, modal views included. Raises the
    /// app menu through
    /// `Platform::menu_delivery(MenuKind::ContextMenu)`.
    fn context_menu(&self, p: WindowPoint);
    /// A key press or release, never typed text: a character the user typed
    /// arrives through [`ShellInput::send_text`], so the key identity serves
    /// only the shortcut combinations iced resolves from the key itself.
    fn send_key(&self, key: crate::key::ShellKey);
    fn send_text(&self, text: &str);
    /// A middle press the shell overlay owns; pastes the primary selection
    /// into the field under `p`.
    fn primary_paste(&self, p: WindowPoint);
    fn send_mouse_move(&self, p: WindowPoint, modifiers: u32);
    fn send_mouse_leave(&self, p: WindowPoint, modifiers: u32);
    fn send_mouse_click(
        &self,
        p: WindowPoint,
        modifiers: u32,
        button: c_int,
        mouse_up: bool,
        click_count: c_int,
    );
    fn send_mouse_wheel(&self, p: WindowPoint, modifiers: u32, delta_x: c_int, delta_y: c_int);
    fn pointer_cancel(&self);
    fn cancel_press(&self, button: c_int);
    fn set_focus(&self, focus: bool);
    fn edit(&self, command: EditCommand);
}

/// What the focused shell field can do right now.
#[derive(Copy, Clone, PartialEq, Eq, Debug, Default)]
pub struct FieldEdit {
    pub undo: bool,
    pub redo: bool,
    pub text: FieldText,
}

/// The focused field's text as Cut, Copy and Select All see it: a selection
/// is cut or copied, and any text can be selected.
#[derive(Copy, Clone, PartialEq, Eq, Debug, Default)]
pub enum FieldText {
    #[default]
    Empty,
    Unselected,
    Selected,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum EditCommand {
    Undo,
    Redo,
    Cut,
    Copy,
    Paste,
    SelectAll,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsumerInstalled {
    Web,
    Shell,
}

impl std::fmt::Display for ConsumerInstalled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Web => "the router already feeds a web overlay",
            Self::Shell => "the router already feeds a shell overlay",
        })
    }
}

impl std::error::Error for ConsumerInstalled {}

/// The two reports the web overlay's keyboard focus is computed from, and the
/// belief it was last handed.
pub(crate) struct WebFocus {
    /// The window's keyboard focus as the last backend report named it.
    window: bool,
    /// Whether a modal owns input, as the shell overlay last published it.
    modal_open: bool,
    published: Published,
}

/// The focus the live browser was last told.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Published {
    Untold,
    Told { focused: bool },
}

impl WebFocus {
    /// Seeded focused with no modal: the window is activated when it is mapped,
    /// every backend reports each later change, and the shell overlay publishes a
    /// state before it opens a modal.
    pub(crate) const ACTIVATED: Self = Self {
        window: true,
        modal_open: false,
        published: Published::Untold,
    };
}

impl Router {
    /// # Errors
    /// Fails when a web overlay is already installed.
    pub fn install_web(&self, web: Box<dyn WebInput>) -> Result<(), ConsumerInstalled> {
        self.web.set(web).map_err(|_web| ConsumerInstalled::Web)
    }

    /// # Errors
    /// Fails when a shell overlay is already installed.
    pub fn install_shell(&self, shell: Box<dyn ShellInput>) -> Result<(), ConsumerInstalled> {
        self.shell
            .set(shell)
            .map_err(|_shell| ConsumerInstalled::Shell)
    }

    /// Published by the shell overlay after every pass; `None` when no shell field
    /// is focused, which is also the state in which jellyfin-web owns input.
    pub fn publish_field_edit(&self, state: Option<FieldEdit>) {
        *self.field_edit.lock() = state;
    }

    pub fn field_edit(&self) -> Option<FieldEdit> {
        *self.field_edit.lock()
    }

    /// Applies `report`, then tells the live browser its focus if that changed.
    ///
    /// The lock is held while the browser is told, so the last report wins. The
    /// web sink takes its browser lock under this one. No caller may hold a lock
    /// when it calls this.
    fn report_web_focus(&self, report: impl FnOnce(&mut WebFocus)) {
        let mut focus = self.web_focus.lock();
        report(&mut focus);
        let belief = crate::route::web_focus(focus.window, focus.modal_open);
        let told = Published::Told { focused: belief };
        if focus.published == told {
            return;
        }
        let Some(web) = self.web_sink() else {
            return;
        };
        web.set_focus(belief);
        focus.published = told;
    }

    /// The browser behind the web sink became live. A new browser does not know
    /// its focus, so it is told here.
    pub fn web_became_live(&self) {
        self.report_web_focus(|focus| focus.published = Published::Untold);
    }

    /// The window's keyboard focus, as a backend reports it.
    pub(crate) fn set_window_focused(&self, focused: bool) {
        self.report_web_focus(|focus| focus.window = focused);
    }

    /// Publish the shell overlay's routing state. The shell overlay is the only
    /// publisher; a change of `modal_open` moves keyboard focus off or back onto
    /// the web overlay.
    pub fn publish_shell_state(&self, state: ShellState) {
        *self.shell_state.lock() = Some(state);
        self.report_web_focus(|focus| focus.modal_open = state.modal_open);
    }

    /// The shell overlay's routing state, `None` until it has published one.
    pub fn shell_state(&self) -> Option<ShellState> {
        *self.shell_state.lock()
    }

    /// The installed web sink while the browser behind it is live; `None` before
    /// one is installed and whenever its browser does not exist.
    fn web_sink(&self) -> Option<&dyn WebInput> {
        let web = self.web.get()?;
        web.is_alive().then_some(&**web)
    }

    pub(crate) fn with_web<F: FnOnce(&dyn WebInput)>(&self, f: F) {
        if let Some(w) = self.web_sink() {
            f(w);
        }
    }

    pub(crate) fn with_shell<F: FnOnce(&dyn ShellInput)>(&self, f: F) {
        if let Some(s) = self.shell.get() {
            f(&**s);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route::ShellState;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Whether the double's browser is live; the test owns it.
    static ALIVE: AtomicBool = AtomicBool::new(false);
    /// Every focus a live double took, oldest first.
    static TAKEN: Mutex<Vec<bool>> = Mutex::new(Vec::new());

    /// A web sink whose liveness the test drives. Only `set_focus` and
    /// `is_alive` are reached: the test dispatches no input event.
    struct Double;

    impl WebInput for Double {
        fn send_key_event(
            &self,
            _type_: c_int,
            _modifiers: u32,
            _windows_key_code: c_int,
            _native_key_code: c_int,
            _is_system_key: bool,
            _character: u16,
            _unmodified_character: u16,
        ) {
        }

        fn send_mouse_click(
            &self,
            _p: WebPoint,
            _modifiers: u32,
            _button: c_int,
            _mouse_up: bool,
            _click_count: c_int,
        ) {
        }

        fn send_mouse_move(&self, _p: WebPoint, _modifiers: u32) {}

        fn send_mouse_leave(&self, _p: WebPoint, _modifiers: u32) {}

        fn send_mouse_wheel(
            &self,
            _p: WebPoint,
            _modifiers: u32,
            _delta_x: c_int,
            _delta_y: c_int,
        ) {
        }

        fn send_touch_event(
            &self,
            _id: c_int,
            _p: WebPoint,
            _modifiers: u32,
            _phase: crate::touch::TouchPhase,
        ) {
        }

        fn capture_lost(&self) {}

        fn set_focus(&self, focus: bool) {
            TAKEN.lock().push(focus);
        }

        fn go_back(&self) {}

        fn go_forward(&self) {}

        fn undo(&self) {}

        fn redo(&self) {}

        fn cut(&self) {}

        fn copy(&self) {}

        fn paste(&self) {}

        fn select_all(&self) {}

        fn is_alive(&self) -> bool {
            ALIVE.load(Ordering::Acquire)
        }
    }

    fn modal(open: bool) -> ShellState {
        ShellState {
            modal_open: open,
            ..ShellState::default()
        }
    }

    /// The web slot, the focus state and the record of what a live double took
    /// are one resource; a test owns all three for its whole body.
    static OWNED: Mutex<()> = Mutex::new(());

    /// Takes the process's web focus for the caller and hands back the state a
    /// fresh process holds.
    fn own_web_focus() -> parking_lot::MutexGuard<'static, ()> {
        let owned = OWNED.lock();
        install_web(Box::new(Double));
        ALIVE.store(false, Ordering::Release);
        TAKEN.lock().clear();
        *WEB_FOCUS.lock() = WebFocus {
            window: true,
            modal_open: false,
            published: Published::Untold,
        };
        owned
    }

    /// The pair together: a belief published while no live sink exists reaches
    /// the browser that becomes live. Removing either half on its own leaves
    /// this test passing, because the surviving half carries the sequence.
    #[test]
    fn a_focus_no_live_sink_took_is_handed_to_the_next_live_one() {
        let _owned = own_web_focus();

        publish_shell_state(modal(true));
        assert!(TAKEN.lock().is_empty());

        ALIVE.store(true, Ordering::Release);
        web_became_live();
        assert_eq!(*TAKEN.lock(), [false]);

        publish_shell_state(modal(true));
        assert_eq!(*TAKEN.lock(), [false]);

        publish_shell_state(modal(false));
        assert_eq!(*TAKEN.lock(), [false, true]);
    }

    /// The withholding alone: the double's liveness is flipped without the
    /// announcement a created browser makes, so the belief reaches it only
    /// because nothing recorded that belief as taken while no sink was live.
    /// Fails when `published` is written before the liveness check; passes
    /// when `web_became_live` stops clearing it.
    #[test]
    fn a_belief_no_live_sink_took_is_handed_on_at_the_next_report() {
        let _owned = own_web_focus();

        publish_shell_state(modal(true));
        assert!(TAKEN.lock().is_empty());

        ALIVE.store(true, Ordering::Release);
        publish_shell_state(modal(true));
        assert_eq!(*TAKEN.lock(), [false]);
    }

    /// The clear alone: a browser that becomes live is handed the current focus
    /// even when its predecessor took that same belief. Fails when
    /// `web_became_live` stops clearing `published`; passes when `published` is
    /// written before the liveness check.
    #[test]
    fn a_recreated_browser_is_handed_the_focus_its_predecessor_took() {
        let _owned = own_web_focus();

        ALIVE.store(true, Ordering::Release);
        web_became_live();
        assert_eq!(*TAKEN.lock(), [true]);

        publish_shell_state(modal(false));
        assert_eq!(*TAKEN.lock(), [true]);

        web_became_live();
        assert_eq!(*TAKEN.lock(), [true, true]);
    }
}
