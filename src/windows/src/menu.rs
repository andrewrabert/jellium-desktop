//! Windows menus: native Win32 popups tracked on the host window's thread.
//!
//! `TrackPopupMenuEx` blocks its caller for the whole life of the menu, so a
//! request travels to the window thread on the window's command channel; the
//! CEF UI thread that opened it returns immediately. Tracking state lives on
//! the window thread, in [`MenuState`].

use std::cell::{Cell, RefCell};
use std::ffi::{OsStr, c_int};
use std::os::windows::ffi::OsStrExt;

use jfn_platform_abi::{
    MenuHandle, MenuHideError, MenuHost, MenuItem, MenuItemId, MenuOpenError, MenuOutcome,
    MenuRequest, MenuSelection, MenuShutdownError, Unrepresentable, WindowStateError,
    menu_has_selectable,
};
use windows::Win32::Foundation::{
    ERROR_SUCCESS, GetLastError, HWND, LPARAM, POINT, SetLastError, WPARAM,
};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, EndMenu, HMENU, MF_GRAYED, MF_SEPARATOR, MF_STRING,
    PostMessageW, SetForegroundWindow, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    TPM_TOPALIGN, TrackPopupMenuEx, WM_NULL,
};
use windows::core::PCWSTR;

use crate::host_window::{Command, HostWindow, WindowThreadState};

/// What `TrackPopupMenuEx` returns under `TPM_RETURNCMD` when no item was
/// chosen, and when it failed; only the thread's last error tells them apart.
const NO_COMMAND: c_int = 0;

/// Which menu requests an end applies to.
#[derive(Copy, Clone, PartialEq, Eq)]
pub(crate) enum EndedMenu {
    Request(MenuHandle),
    Every,
}

/// A menu request on its way to, or parked on, the window thread.
pub(crate) struct Pending {
    items: Vec<MenuItem>,
    /// Anchor in logical (view) coordinates.
    x: c_int,
    y: c_int,
    on_selected: MenuSelection,
}

/// The window thread's menu state. A menu's tracking loop re-enters the
/// WndProc, so each field is touched only briefly.
pub(crate) struct MenuState {
    current: Cell<Option<MenuHandle>>,
    pending: RefCell<Option<Pending>>,
    tracking: Cell<bool>,
    cancelled: Cell<bool>,
}

impl MenuState {
    pub(crate) fn new() -> MenuState {
        MenuState {
            current: Cell::new(None),
            pending: RefCell::new(None),
            tracking: Cell::new(false),
            cancelled: Cell::new(false),
        }
    }
}

impl MenuHost for HostWindow {
    fn open(&self, req: MenuRequest) -> Result<MenuHandle, MenuOpenError> {
        if !menu_has_selectable(&req.items) {
            req.on_selected.resolve(MenuOutcome::Dismissed);
            return Err(MenuOpenError::NothingSelectable);
        }
        if self.hwnd().is_err() {
            req.on_selected.resolve(MenuOutcome::Dismissed);
            return Err(MenuOpenError::NoWindow);
        }
        let handle = self.next_menu_handle();
        let (x, y) = req.anchor.floor();
        let pending = Pending {
            items: req.items,
            x,
            y,
            on_selected: req.on_selected,
        };
        match self.post(Command::OpenMenu { handle, pending }) {
            Ok(()) => Ok(handle),
            Err(_) => Err(MenuOpenError::Undeliverable),
        }
    }

    fn hide(&self, handle: MenuHandle) -> Result<(), MenuHideError> {
        if self.hwnd().is_err() {
            return Ok(());
        }
        self.post(Command::EndMenu(EndedMenu::Request(handle)))
            .map_err(|_| MenuHideError::Undeliverable)
    }

    fn shutdown(&self) -> Result<(), MenuShutdownError> {
        if self.hwnd().is_err() {
            return Ok(());
        }
        self.post(Command::EndMenu(EndedMenu::Every))
            .map_err(|_| MenuShutdownError::Undeliverable)
    }
}

/// Window thread: makes `pending` the current request. While a menu is
/// tracking, the request is parked and the tracked menu ended; the frame that
/// is tracking picks the parked request up once its menu returns.
pub(crate) fn open(
    window: &WindowThreadState,
    hwnd: HWND,
    handle: MenuHandle,
    pending: Pending,
) -> Result<(), MenuTrackError> {
    let menu = &window.menu;
    menu.current.set(Some(handle));
    let displaced = menu.pending.borrow_mut().replace(pending);
    if let Some(prev) = displaced {
        prev.on_selected.resolve(MenuOutcome::Dismissed);
    }
    if menu.tracking.get() {
        return Ok(unsafe { EndMenu() }?);
    }
    loop {
        let next = menu.pending.borrow_mut().take();
        let Some(pending) = next else {
            return Ok(());
        };
        track_pending(window, hwnd, pending)?;
    }
}

/// Window thread: dismisses the requests `ended` names.
pub(crate) fn end(window: &WindowThreadState, ended: EndedMenu) -> Result<(), MenuTrackError> {
    let menu = &window.menu;
    if let EndedMenu::Request(handle) = ended {
        if menu.current.get() != Some(handle) {
            return Ok(());
        }
        menu.cancelled.set(true);
    }
    let parked = menu.pending.borrow_mut().take();
    if let Some(parked) = parked {
        parked.on_selected.resolve(MenuOutcome::Dismissed);
    }
    if menu.tracking.get() {
        unsafe { EndMenu() }?;
    }
    Ok(())
}

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum MenuTrackError {
    #[error(transparent)]
    Anchor(#[from] Unrepresentable),
    #[error(transparent)]
    Win32(#[from] windows::core::Error),
    #[error("scale: {0}")]
    Scale(#[from] WindowStateError),
    #[error("the window could not come to the foreground")]
    Foreground,
    #[error("{tracked}; DestroyMenu: {destroy}")]
    Unwound {
        tracked: Box<MenuTrackError>,
        destroy: windows::core::Error,
    },
}

fn track_pending(
    window: &WindowThreadState,
    hwnd: HWND,
    pending: Pending,
) -> Result<(), MenuTrackError> {
    let menu = match unsafe { CreatePopupMenu() } {
        Ok(menu) => menu,
        Err(source) => {
            pending.on_selected.resolve(MenuOutcome::Dismissed);
            return Err(source.into());
        }
    };

    let tracked = track(window, hwnd, menu, &pending);
    let destroyed = unsafe { DestroyMenu(menu) };
    let cancelled = window.menu.cancelled.replace(false);
    let picked = match tracked.as_ref() {
        Ok(picked) if !cancelled => *picked,
        _ => MenuOutcome::Dismissed,
    };
    pending.on_selected.resolve(picked);
    match (tracked, destroyed) {
        (Ok(_), Ok(())) => Ok(()),
        (Ok(_), Err(source)) => Err(source.into()),
        (Err(e), Ok(())) => Err(e),
        (Err(e), Err(destroy)) => Err(MenuTrackError::Unwound {
            tracked: Box::new(e),
            destroy,
        }),
    }
}

fn track(
    window: &WindowThreadState,
    hwnd: HWND,
    menu: HMENU,
    pending: &Pending,
) -> Result<MenuOutcome, MenuTrackError> {
    for item in &pending.items {
        let MenuItem::Command { id, label, enabled } = item else {
            unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null()) }?;
            continue;
        };
        if id.get() <= NO_COMMAND {
            continue;
        }
        let flags = if *enabled {
            MF_STRING
        } else {
            MF_STRING | MF_GRAYED
        };
        let label = wide(label);
        unsafe {
            AppendMenuW(
                menu,
                flags,
                id.get() as usize,
                PCWSTR::from_raw(label.as_ptr()),
            )
        }?;
    }

    let scale = window.scale()?;
    let mut pt = POINT {
        x: scale.to_physical(pending.x)?,
        y: scale.to_physical(pending.y)?,
    };
    unsafe { ClientToScreen(hwnd, &mut pt) }.ok()?;

    if !unsafe { SetForegroundWindow(hwnd) }.as_bool() {
        return Err(MenuTrackError::Foreground);
    }

    window.menu.cancelled.set(false);
    window.menu.tracking.set(true);
    let flags = TPM_RETURNCMD | TPM_NONOTIFY | TPM_LEFTALIGN | TPM_TOPALIGN | TPM_RIGHTBUTTON;
    let (picked, refused) = unsafe {
        SetLastError(ERROR_SUCCESS);
        let picked = TrackPopupMenuEx(menu, flags.0, pt.x, pt.y, hwnd, None);
        (picked, GetLastError())
    };
    window.menu.tracking.set(false);
    if picked.0 == NO_COMMAND {
        refused.ok()?;
    }
    unsafe { PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0)) }?;
    Ok(match picked.0 {
        NO_COMMAND => MenuOutcome::Dismissed,
        id => MenuOutcome::Chosen(MenuItemId::new(id)),
    })
}
