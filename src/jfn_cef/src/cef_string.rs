//! CEF's UTF-16 strings as the text and URLs they hold.

use cef::{CefString, CefStringUserfreeUtf16, sys};
use std::string::FromUtf16Error;
use url::Url;

#[derive(Debug, thiserror::Error)]
pub enum UrlError {
    #[error(transparent)]
    Text(#[from] FromUtf16Error),
    #[error(transparent)]
    Malformed(#[from] url::ParseError),
}

/// The URL of a document CEF names; an empty one names no document.
pub fn loaded_url(url: Option<&CefString>) -> Result<Option<Url>, UrlError> {
    match url.and_then(CefString::as_slice) {
        None | Some([]) => Ok(None),
        Some(url) => Ok(Some(Url::parse(&String::from_utf16(url)?)?)),
    }
}

/// Empty string for a null or zero-length CEF string.
pub fn userfree_to_string(s: &CefStringUserfreeUtf16) -> Result<String, FromUtf16Error> {
    let raw: Option<&sys::_cef_string_utf16_t> = s.into();
    raw.map_or_else(
        || Ok(String::new()),
        |r| {
            if r.str_.is_null() || r.length == 0 {
                Ok(String::new())
            } else {
                let slice = unsafe { std::slice::from_raw_parts(r.str_, r.length) };
                String::from_utf16(slice)
            }
        },
    )
}
