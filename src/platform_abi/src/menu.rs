use std::ffi::c_int;
use std::num::NonZeroU64;

/// Identifies one popup across its whole life; a surface drops anything
/// naming a generation it no longer owns.
pub type Generation = NonZeroU64;

/// Names one command of the menu it belongs to.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct MenuItemId(c_int);

impl MenuItemId {
    #[must_use]
    pub const fn new(id: c_int) -> Self {
        Self(id)
    }

    #[must_use]
    pub const fn get(self) -> c_int {
        self.0
    }
}

/// How a menu ended.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum MenuOutcome {
    Chosen(MenuItemId),
    Dismissed,
}

/// Resolves exactly once: through [`MenuSelection::resolve`], or with
/// [`MenuOutcome::Dismissed`] when dropped first.
pub struct MenuSelection {
    resolve: Option<Box<dyn FnOnce(MenuOutcome) + Send>>,
}

impl MenuSelection {
    pub fn new(f: impl FnOnce(MenuOutcome) + Send + 'static) -> Self {
        Self {
            resolve: Some(Box::new(f)),
        }
    }

    /// Runs on the calling thread; never call it while holding a lock the
    /// callback can reach.
    pub fn resolve(mut self, outcome: MenuOutcome) {
        if let Some(f) = self.resolve.take() {
            f(outcome);
        }
    }
}

impl Drop for MenuSelection {
    fn drop(&mut self) {
        if let Some(f) = self.resolve.take() {
            f(MenuOutcome::Dismissed);
        }
    }
}

#[derive(Clone)]
pub enum MenuItem {
    Separator,
    Command {
        id: MenuItemId,
        label: String,
        enabled: bool,
    },
}

/// True when at least one command is enabled.
#[must_use]
pub fn menu_has_selectable(items: &[MenuItem]) -> bool {
    items
        .iter()
        .any(|item| matches!(item, MenuItem::Command { enabled: true, .. }))
}

/// The row of the enabled command `initial` names.
#[must_use]
pub fn menu_initial_row(items: &[MenuItem], initial: Option<MenuItemId>) -> Option<usize> {
    let initial = initial?;
    items.iter().position(
        |item| matches!(item, MenuItem::Command { id, enabled: true, .. } if *id == initial),
    )
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct MenuHandle(NonZeroU64);

impl MenuHandle {
    #[must_use]
    pub const fn new(id: NonZeroU64) -> Self {
        Self(id)
    }
}

pub struct MenuRequest {
    pub items: Vec<MenuItem>,
    pub anchor: crate::geometry::WindowPoint,
    pub basis: crate::geometry::WindowBasis,
    /// Desired logical width; `<= 0` is content-sized.
    pub width: c_int,
    /// The command highlighted at open.
    pub initial: Option<MenuItemId>,
    pub on_selected: MenuSelection,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum MenuKind {
    ContextMenu,
    Dropdown,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum MenuScript {
    SelectMenu,
}

#[must_use]
pub fn menu_scripts(platform: &dyn crate::Platform, kind: MenuKind) -> &'static [MenuScript] {
    match (platform.menu_delivery(kind), kind) {
        (MenuDelivery::Page, MenuKind::Dropdown) => &[MenuScript::SelectMenu],
        _ => &[],
    }
}

/// Native menu access is borrowed from the platform lease.
///
/// ```compile_fail
/// fn escape(lease: &jfn_platform_abi::PlatformLease) -> jfn_platform_abi::MenuDelivery<'static> {
///     lease.menu_delivery(jfn_platform_abi::MenuKind::ContextMenu)
/// }
/// ```
#[derive(Copy, Clone)]
pub enum MenuDelivery<'a> {
    Host(&'a dyn MenuHost),
    Composited,
    Page,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum MenuOpenError {
    #[error("the menu has no selectable item")]
    NothingSelectable,
    #[error("the menu engine is not running")]
    EngineUnavailable,
    #[error("no window to raise the menu from")]
    NoWindow,
    #[error("the window state the menu was requested under has been replaced")]
    StaleBasis,
    #[error("the menu request could not be delivered to the thread that shows it")]
    Undeliverable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum MenuHideError {
    #[error("the end request could not be delivered to the menu thread")]
    Undeliverable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum MenuShutdownError {
    #[error("menu thread panicked")]
    ThreadPanicked,
    #[error("the end request could not be delivered to the menu thread")]
    Undeliverable,
    #[error("menu extent: {0}")]
    Extent(#[from] crate::geometry::ExtentError),
    #[error("the menu's pixels could not be allocated")]
    Paint,
}

pub trait MenuHost: Send + Sync {
    fn warm(&self) {}

    /// # Errors
    /// Fails when the menu has nothing selectable, the menu engine is not
    /// running, no window can raise it, or the window state it was requested
    /// under has been replaced.
    fn open(&self, req: MenuRequest) -> Result<MenuHandle, MenuOpenError>;

    /// # Errors
    /// Fails when the end request cannot be delivered to the menu thread.
    fn hide(&self, _handle: MenuHandle) -> Result<(), MenuHideError> {
        Ok(())
    }

    /// Resolves any pending selection with [`MenuOutcome::Dismissed`].
    ///
    /// # Errors
    /// Fails when the menu thread panicked, the end request cannot be
    /// delivered to it, or a menu was closed because it could not be laid out
    /// or painted.
    fn shutdown(&self) -> Result<(), MenuShutdownError> {
        Ok(())
    }
}

#[derive(Copy, Clone, PartialEq, Debug)]
pub struct MenuPlacement {
    pub anchor: crate::geometry::WindowPoint,
    /// The visible menu's own size in both spaces.
    pub view: crate::geometry::WindowExtent,
    pub serial: u32,
    pub basis: crate::geometry::WindowBasis,
}

pub struct MenuPaint {
    pub generation: Generation,
    /// Premultiplied BGRA, `buffer.w` x `buffer.h`.
    pub pixels: Vec<u8>,
    /// Physical (buffer) size of the whole menu.
    pub buffer: crate::geometry::PhysicalSize,
    /// Scroll offset into the buffer, physical px.
    pub scroll: c_int,
    /// The visible crop's own size in both spaces.
    pub view: crate::geometry::WindowExtent,
    pub basis: crate::geometry::WindowBasis,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct MenuMetrics {
    /// Physical pixels per logical pixel.
    pub scale: crate::geometry::Scale,
    /// Window height, physical px, that a width-constrained menu is clamped to;
    /// `None` leaves every menu full height.
    pub clamp_ph: Option<c_int>,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum MenuClose {
    Finished,
    External,
}

/// The platform surface a software-rendered menu drives. Every method is called
/// from the menu's own thread and must not block it.
pub trait PopupSurface: Send + Sync {
    fn metrics(&self) -> MenuMetrics;

    fn window_basis(&self) -> crate::geometry::WindowBasis;

    /// Creates the native popup for `generation`. Resolving or dropping `done`
    /// notifies the menu that this popup has ended.
    fn create(
        &self,
        generation: Generation,
        place: MenuPlacement,
        done: tokio::sync::oneshot::Sender<()>,
    );

    fn present(&self, paint: MenuPaint);

    fn destroy(&self, generation: Generation, reason: MenuClose);
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    fn item(id: c_int, enabled: bool) -> MenuItem {
        MenuItem::Command {
            id: MenuItemId::new(id),
            label: String::new(),
            enabled,
        }
    }

    fn recorder() -> (Arc<Mutex<Vec<MenuOutcome>>>, MenuSelection) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let selection = MenuSelection::new(move |outcome| {
            if let Ok(mut v) = sink.lock() {
                v.push(outcome);
            }
        });
        (seen, selection)
    }

    #[test]
    fn a_dropped_selection_resolves_as_dismissed() {
        let (seen, sel) = recorder();
        drop(sel);
        assert_eq!(
            seen.lock().ok().map(|v| v.clone()),
            Some(vec![MenuOutcome::Dismissed])
        );
    }

    #[test]
    fn a_resolved_selection_fires_once_with_its_id() {
        let (seen, sel) = recorder();
        let chosen = MenuOutcome::Chosen(MenuItemId::new(7));
        sel.resolve(chosen);
        assert_eq!(seen.lock().ok().map(|v| v.clone()), Some(vec![chosen]));
    }

    #[test]
    fn separators_and_disabled_items_are_not_selectable() {
        assert!(!menu_has_selectable(&[]));
        assert!(!menu_has_selectable(&[MenuItem::Separator, item(1, false)]));
        assert!(!menu_has_selectable(&[MenuItem::Separator]));
        assert!(menu_has_selectable(&[MenuItem::Separator, item(1, true)]));
    }

    #[test]
    fn an_initial_row_survives_only_when_it_is_selectable() {
        let items = [item(10, true), MenuItem::Separator, item(20, false)];
        let initial_row = |id| menu_initial_row(&items, Some(MenuItemId::new(id)));
        assert_eq!(initial_row(10), Some(0));
        assert_eq!(initial_row(20), None);
        assert_eq!(initial_row(30), None);
        assert_eq!(menu_initial_row(&items, None), None);
    }
}
