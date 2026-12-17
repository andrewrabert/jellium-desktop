use std::ffi::OsString;
use std::os::raw::c_int;

use xkbcommon::xkb;
use xkbcommon::xkb::compose::{COMPILE_NO_FLAGS, STATE_NO_FLAGS, State, Status, Table};

use crate::keysym;
use jfn_input::key::{KeyReport, PhysicalKey};
use jfn_input::{HistoryDirection, Router};

#[derive(Debug, thiserror::Error)]
#[error("no compose table could be built for the locale {0:?}")]
pub struct ComposeError(OsString);

pub struct Compose(State);

unsafe impl Send for Compose {}

impl Compose {
    /// # Errors
    /// Fails when the locale has no usable compose table.
    pub fn for_locale() -> Result<Self, ComposeError> {
        let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
            .into_iter()
            .filter_map(std::env::var_os)
            .find(|locale| !locale.is_empty())
            .unwrap_or_else(|| "C".into());
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        match Table::new_from_locale(&context, &locale, COMPILE_NO_FLAGS) {
            Ok(table) => Ok(Self(State::new(&table, STATE_NO_FLAGS))),
            Err(()) => Err(ComposeError(locale)),
        }
    }

    /// `Some` is the composed text for a completed sequence; `None` means the
    /// sequence is still composing, or composing is not active for this keysym
    /// and the key's own character applies.
    #[must_use]
    pub fn feed(&mut self, keysym: u32) -> Option<String> {
        self.0.feed(xkb::Keysym::new(keysym));
        match self.0.status() {
            Status::Composed => {
                let text = self.0.utf8();
                self.0.reset();
                text.filter(|t| !t.is_empty())
            }
            Status::Cancelled => {
                self.0.reset();
                None
            }
            Status::Composing | Status::Nothing => None,
        }
    }

    #[must_use]
    pub fn pending(&self) -> bool {
        self.0.status() == Status::Composing
    }
}

pub fn jfn_input_dispatch_key_raw(
    router: &Router,
    keysym: u32,
    native_code: u32,
    mods: u32,
    pressed: c_int,
) {
    // XKB_KEY_XF86Back / XKB_KEY_XF86Forward.
    const XF86_BACK: u32 = 0x1008_FF26;
    const XF86_FORWARD: u32 = 0x1008_FF27;
    if keysym == XF86_BACK || keysym == XF86_FORWARD {
        if pressed != 0 {
            router.history_nav(match keysym {
                XF86_FORWARD => HistoryDirection::Forward,
                _ => HistoryDirection::Back,
            });
        }
        return;
    }
    // CEF on Linux expects an X11 keycode (evdev keycode + 8) for
    // native_key_code, which is also the xkb keycode.
    let xkb_code = native_code + 8;
    router.key(KeyReport {
        pressed: pressed != 0,
        modifiers: mods,
        windows_key_code: keysym::keysym_to_vkey(keysym),
        native_key_code: xkb_code.cast_signed(),
        is_system_key: false,
        character: 0,
        unmodified_character: 0,
        logical: keysym_logical_char(keysym),
        physical: PhysicalKey::Xkb(xkb_code as u16),
    });
}

/// The character `keysym` produces with no modifier applied.
#[must_use]
pub fn keysym_logical_char(keysym: u32) -> Option<char> {
    jfn_input::key::logical_char(xkb::keysym_to_utf32(xkb::Keysym::new(keysym)))
}
