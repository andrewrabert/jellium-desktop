//! A page's open `<select>`, read by the renderer and shown by the browser
//! process.

/// An option's position in its `<select>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OptionIndex(i32);

impl OptionIndex {
    pub const fn new(index: i32) -> Self {
        Self(index)
    }

    pub const fn get(self) -> i32 {
        self.0
    }
}

/// A point in the browser's view, in logical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ViewPoint {
    pub x: i32,
    pub y: i32,
}

#[derive(Default)]
pub struct SelectPopup {
    pub labels: Vec<String>,
    pub selected: Option<OptionIndex>,
    /// The options an arrow key can land on: neither they nor their
    /// `<optgroup>` are disabled.
    pub selectable: Vec<OptionIndex>,
    /// The bottom-left corner of the `<select>`'s box.
    pub anchor: Option<ViewPoint>,
}
