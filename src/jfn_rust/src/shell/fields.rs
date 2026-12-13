//! Shell fields are whatever the widget tree reports through
//! [`iced_core::widget::Operation::custom`], and no view names them.

use std::any::Any;

use iced_core::widget::operation::Focusable;
use iced_core::widget::{Id, Operation};
use iced_core::{Point, Rectangle};
use iced_runtime::user_interface::UserInterface;
use jfn_platform_abi::DisplayBackend;

use crate::shell::field::{Act, State};
use crate::shell::theme::Theme;

/// One shell field, as the current widget tree reports it. Window coordinates
/// throughout.
#[derive(Clone, PartialEq, Debug)]
pub struct Snapshot {
    pub id: Id,
    pub bounds: Rectangle,
    pub focused: bool,
    /// The selected text; `None` when the selection is empty.
    pub selection: Option<String>,
    /// What the field's edit commands can do right now.
    pub edit: jfn_input::FieldEdit,
    pub caret: Point,
    pub selection_bounds: Vec<Rectangle>,
    /// Bumped by every change that altered the field's selected text.
    pub selection_generation: u64,
}

impl Snapshot {
    pub(crate) fn of(id: Id, bounds: Rectangle, state: &State) -> Self {
        let origin = state.origin();
        let translation = iced_core::Vector::new(bounds.x + origin.x, bounds.y + origin.y);
        let selection = state.selection();
        let edit = jfn_input::FieldEdit {
            undo: state.can_undo(),
            redo: state.can_redo(),
            text: match (&selection, state.is_empty()) {
                (Some(_), _) => jfn_input::FieldText::Selected,
                (None, true) => jfn_input::FieldText::Empty,
                (None, false) => jfn_input::FieldText::Unselected,
            },
        };
        Self {
            id,
            bounds,
            focused: state.is_focused(),
            selection,
            edit,
            caret: state.caret() + translation,
            selection_bounds: state
                .selection_bounds()
                .into_iter()
                .map(|rect| rect + translation)
                .collect(),
            selection_generation: state.selection_generation(),
        }
    }

    #[must_use]
    pub fn is_over_selection(&self, at: Point) -> bool {
        self.selection_bounds.iter().any(|rect| rect.contains(at))
    }
}

/// Every shell field in the widget tree, in traversal order.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct Fields(Vec<Snapshot>);

impl Fields {
    pub fn collect<'a, Message: 'a>(
        ui: &mut UserInterface<'a, Message, Theme, iced_wgpu::Renderer>,
        renderer: &iced_wgpu::Renderer,
    ) -> Self {
        let mut collect = Collect(Vec::new());
        ui.operate(renderer, &mut collect);
        Self(collect.0)
    }

    /// The innermost field containing `at`; fields do not nest, so this is the
    /// last one whose bounds contain it.
    #[must_use]
    pub fn at(&self, at: Point) -> Option<&Snapshot> {
        self.0.iter().rev().find(|field| field.bounds.contains(at))
    }

    #[must_use]
    pub fn focused(&self) -> Option<&Snapshot> {
        self.0.iter().find(|field| field.focused)
    }

    /// The field carrying `id`, focused or not.
    #[must_use]
    pub fn named(&self, id: &Id) -> Option<&Snapshot> {
        self.0.iter().find(|field| &field.id == id)
    }
}

struct Collect(Vec<Snapshot>);

impl Operation for Collect {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }

    fn custom(&mut self, id: Option<&Id>, bounds: Rectangle, state: &mut dyn Any) {
        let (Some(id), Some(state)) = (id, state.downcast_ref::<State>()) else {
            return;
        };
        self.0.push(Snapshot::of(id.clone(), bounds, state));
    }
}

/// Applies one [`Act`] to the field it names, wherever it sits in the tree and
/// whether or not it holds focus, and moves keyboard focus when it was built
/// to.
pub struct Apply {
    id: Id,
    focus: bool,
    act: Option<Act>,
    produced: Option<String>,
}

impl Apply {
    /// Leaves keyboard focus where it is.
    #[must_use]
    pub const fn act(id: Id, act: Act) -> Self {
        Self {
            id,
            focus: false,
            act: Some(act),
            produced: None,
        }
    }

    /// Takes keyboard focus to the named field and off every other focusable
    /// widget, and applies `act` when there is one.
    #[must_use]
    pub const fn focus(id: Id, act: Option<Act>) -> Self {
        Self {
            id,
            focus: true,
            act,
            produced: None,
        }
    }

    /// The text `Cut` and `Copy` produced; `None` for every other act and for
    /// an empty selection.
    #[must_use]
    pub fn produced(&self) -> Option<&str> {
        self.produced.as_deref()
    }
}

impl Operation for Apply {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }

    fn focusable(&mut self, id: Option<&Id>, _bounds: Rectangle, state: &mut dyn Focusable) {
        if !self.focus {
            return;
        }
        if id == Some(&self.id) {
            state.focus();
        } else {
            state.unfocus();
        }
    }

    fn custom(&mut self, id: Option<&Id>, _bounds: Rectangle, state: &mut dyn Any) {
        if id != Some(&self.id) {
            return;
        }
        let Some(state) = state.downcast_mut::<State>() else {
            return;
        };
        let Self { act, produced, .. } = self;
        let Some(act) = act.as_ref() else {
            return;
        };
        *produced = state.act(act);
    }
}

/// Whether a right press inside a shell field takes keyboard focus to it, per
/// ADR 0012.
///
/// Windows and macOS focus the field whether the press landed inside
/// the current selection or outside it; Wayland and X11 leave focus, caret and
/// selection exactly as they were.
#[must_use]
pub const fn press_focuses(backend: DisplayBackend) -> bool {
    matches!(backend, DisplayBackend::Windows | DisplayBackend::MacOS)
}

/// What a right press does to the caret of the field it lands in, per ADR
/// 0012: Windows places the caret and collapses the selection, macOS selects
/// the word, and Wayland and X11 leave both alone.
///
/// A press inside the current
/// selection leaves it alone everywhere.
#[must_use]
pub fn press_caret(backend: DisplayBackend, field: &Snapshot, at: Point) -> Option<Act> {
    if field.is_over_selection(at) {
        return None;
    }
    match backend {
        DisplayBackend::Windows => Some(Act::PlaceCaret(at)),
        DisplayBackend::MacOS => Some(Act::SelectWord(at)),
        DisplayBackend::Wayland | DisplayBackend::X11 => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_windows_and_macos_focus_the_field_a_right_press_lands_in() {
        assert!(press_focuses(DisplayBackend::Windows));
        assert!(press_focuses(DisplayBackend::MacOS));
        assert!(!press_focuses(DisplayBackend::Wayland));
        assert!(!press_focuses(DisplayBackend::X11));
    }
}
