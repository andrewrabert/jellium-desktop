//! Cursor arbitration.
//!
//! Both producers keep a current shape at all times; the router's last pointer
//! decision picks which of the two the platform sees, and a change of owner
//! replays the incoming producer's shape so the pointer is right from the
//! switch onwards.

use crate::Router;
use crate::route::Target;
use jfn_platform_abi::cursor::CursorShape;

pub(crate) struct Pointer {
    web_shape: Option<CursorShape>,
    shell_shape: Option<CursorShape>,
    owner: Target,
}

impl Pointer {
    pub(crate) const fn new() -> Self {
        Self {
            web_shape: None,
            shell_shape: None,
            owner: Target::None,
        }
    }
}

impl Router {
    /// The shape jellyfin-web last asked for. Applied only while the router says
    /// the web layer owns the pointer.
    pub fn cursor_from_web(&self, shape: CursorShape) {
        let owner = {
            let mut pointer = self.pointer.lock();
            pointer.web_shape = Some(shape);
            pointer.owner
        };
        if owner == Target::Web {
            self.apply_cursor(shape);
        }
    }

    /// The shape iced's `mouse_interaction` last resolved to. Applied only while
    /// the router says the shell overlay owns the pointer.
    pub fn cursor_from_shell(&self, shape: CursorShape) {
        let owner = {
            let mut pointer = self.pointer.lock();
            pointer.shell_shape = Some(shape);
            pointer.owner
        };
        if owner == Target::Shell {
            self.apply_cursor(shape);
        }
    }

    /// Hand the pointer to `owner`. A change of owner replays that owner's shape.
    pub(crate) fn set_owner(&self, owner: Target) {
        let shape = {
            let mut pointer = self.pointer.lock();
            if pointer.owner == owner {
                return;
            }
            pointer.owner = owner;
            match owner {
                Target::Shell => pointer.shell_shape,
                Target::Web => pointer.web_shape,
                Target::None => None,
            }
        };
        if let Some(shape) = shape {
            self.apply_cursor(shape);
        }
    }

    fn apply_cursor(&self, shape: CursorShape) {
        if let Some(lease) = self.platform.lease()
            && let Err(error) = lease.platform().set_cursor(shape)
        {
            tracing::error!("cursor: {error}");
        }
    }
}
