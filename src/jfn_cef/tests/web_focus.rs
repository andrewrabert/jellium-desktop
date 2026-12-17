use std::os::raw::c_int;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use jfn_input::{Router, ShellState, TouchPhase, WebInput};
use jfn_platform_abi::{LivePlatform, WebPoint, WindowChanges};
use jfn_playback::lifecycle::Lifecycle;
use jfn_playback::{PlaybackCoordinator, Shutdown};
use parking_lot::Mutex;

/// A web sink whose liveness the test drives. Only `set_focus` and
/// `is_alive` are reached: the test dispatches no input event.
#[derive(Clone, Default)]
struct Double {
    /// Whether the double's browser is live; the test owns it.
    alive: Arc<AtomicBool>,
    /// Every focus a live double took, oldest first.
    taken: Arc<Mutex<Vec<bool>>>,
}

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

    fn send_mouse_wheel(&self, _p: WebPoint, _modifiers: u32, _delta_x: c_int, _delta_y: c_int) {}

    fn send_touch_event(&self, _id: c_int, _p: WebPoint, _modifiers: u32, _phase: TouchPhase) {}

    fn capture_lost(&self) {}

    fn set_focus(&self, focus: bool) {
        self.taken.lock().push(focus);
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
        self.alive.load(Ordering::Acquire)
    }
}

fn modal(open: bool) -> ShellState {
    ShellState {
        modal_open: open,
        ..ShellState::default()
    }
}

/// A router holding the focus state of a fresh process, and the double
/// installed behind its web slot.
fn own_web_focus() -> (Router, Double) {
    let shutdown = Shutdown::default();
    let playback = PlaybackCoordinator::new(
        LivePlatform::preparing(),
        Lifecycle::new(tokio::sync::mpsc::unbounded_channel().0, shutdown.clone()),
        shutdown,
        WindowChanges::new(),
    );
    let router = Router::new(LivePlatform::preparing(), playback.handle());
    let web = Double::default();
    assert!(router.install_web(Box::new(web.clone())).is_ok());
    (router, web)
}

/// The pair together: a belief published while no live sink exists reaches
/// the browser that becomes live. Removing either half on its own leaves
/// this test passing, because the surviving half carries the sequence.
#[test]
fn a_focus_no_live_sink_took_is_handed_to_the_next_live_one() {
    let (router, web) = own_web_focus();

    router.publish_shell_state(modal(true));
    assert!(web.taken.lock().is_empty());

    web.alive.store(true, Ordering::Release);
    router.web_became_live();
    assert_eq!(*web.taken.lock(), [false]);

    router.publish_shell_state(modal(true));
    assert_eq!(*web.taken.lock(), [false]);

    router.publish_shell_state(modal(false));
    assert_eq!(*web.taken.lock(), [false, true]);
}

/// The withholding alone: the double's liveness is flipped without the
/// announcement a created browser makes, so the belief reaches it only
/// because nothing recorded that belief as taken while no sink was live.
/// Fails when `published` is written before the liveness check; passes
/// when `web_became_live` stops clearing it.
#[test]
fn a_belief_no_live_sink_took_is_handed_on_at_the_next_report() {
    let (router, web) = own_web_focus();

    router.publish_shell_state(modal(true));
    assert!(web.taken.lock().is_empty());

    web.alive.store(true, Ordering::Release);
    router.publish_shell_state(modal(true));
    assert_eq!(*web.taken.lock(), [false]);
}

/// The clear alone: a browser that becomes live is handed the current focus
/// even when its predecessor took that same belief. Fails when
/// `web_became_live` stops clearing `published`; passes when `published` is
/// written before the liveness check.
#[test]
fn a_recreated_browser_is_handed_the_focus_its_predecessor_took() {
    let (router, web) = own_web_focus();

    web.alive.store(true, Ordering::Release);
    router.web_became_live();
    assert_eq!(*web.taken.lock(), [true]);

    router.publish_shell_state(modal(false));
    assert_eq!(*web.taken.lock(), [true]);

    router.web_became_live();
    assert_eq!(*web.taken.lock(), [true, true]);
}
