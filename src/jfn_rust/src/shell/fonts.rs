//! The process's one font system.
//!
//! `cosmic_text::FontSystem` enumerates the system's fonts when it is built.
//! Two of them means two scans, and a scan running while Chromium manipulates
//! process file descriptors aborts the process — so there is exactly one, it is
//! iced's global, and every text consumer shapes through it.

/// Construct the process's one font system — the only filesystem font
/// enumeration in the process — and load `bundled` as an in-memory face.
pub fn warm(bundled: &'static [u8]) {
    let mut fonts = match iced_graphics::text::font_system().write() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    fonts.load_font(std::borrow::Cow::Borrowed(bundled));
}
