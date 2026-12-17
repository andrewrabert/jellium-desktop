//! Owned Rust mirror of `mpv_node`.
//!
//! libmpv hands out `mpv_node` trees via `mpv_get_property(..., MPV_FORMAT_NODE)`
//! and `mpv_event_property` payloads. Both forms reference memory owned by
//! libmpv that must be freed with `mpv_free_node_contents`. Rather than carry
//! that lifetime, `Node::from_raw` copies the tree into owned Rust values so
//! the caller can drop libmpv's allocation immediately.

use crate::sys;
use std::ffi::CStr;
use std::num::TryFromIntError;
use std::os::raw::c_char;
use std::str::Utf8Error;

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum DecodeError {
    #[error("mpv text: {0}")]
    Text(#[from] Utf8Error),
    #[error("mpv list length: {0}")]
    Length(#[from] TryFromIntError),
    #[error("mpv's {0} is not a list of names")]
    NotNames(&'static str),
    #[error("mpv sent a value of the unsupported format {0}")]
    UnsupportedFormat(i64),
}

/// Copy a C string from libmpv; a null one is empty.
///
/// # Safety
/// `text` must be null or point to a NUL-terminated string.
pub unsafe fn text_from_raw(text: *const c_char) -> Result<String, Utf8Error> {
    if text.is_null() {
        return Ok(String::new());
    }
    Ok(unsafe { CStr::from_ptr(text) }.to_str()?.to_owned())
}

#[derive(Clone, Debug, PartialEq)]
pub enum Node {
    None,
    String(String),
    Flag(bool),
    Int(i64),
    Double(f64),
    Array(NodeArray),
    Map(NodeMap),
    ByteArray(Vec<u8>),
}

pub type NodeArray = Vec<Node>;
pub type NodeMap = Vec<(String, Node)>;

impl Node {
    /// Deep-copy a raw `mpv_node` (from libmpv) into an owned `Node`. The
    /// caller still owns the raw node and must free it via
    /// `mpv_free_node_contents` if libmpv handed it out.
    ///
    /// # Safety
    /// `raw` must point to a valid `mpv_node` as produced by libmpv.
    ///
    /// # Errors
    /// Fails when a string in the tree is not UTF-8 or a list length is
    /// negative, or a value has a format mpv defines no node for.
    pub unsafe fn from_raw(raw: *const sys::mpv_node) -> Result<Self, DecodeError> {
        if raw.is_null() {
            return Ok(Self::None);
        }
        let raw = unsafe { &*raw };
        Ok(match raw.format {
            sys::mpv_format::MPV_FORMAT_STRING => {
                Self::String(unsafe { text_from_raw(raw.u.string) }?)
            }
            sys::mpv_format::MPV_FORMAT_FLAG => Self::Flag(unsafe { raw.u.flag } != 0),
            sys::mpv_format::MPV_FORMAT_INT64 => Self::Int(unsafe { raw.u.int64 }),
            sys::mpv_format::MPV_FORMAT_DOUBLE => Self::Double(unsafe { raw.u.double_ }),
            sys::mpv_format::MPV_FORMAT_NODE_ARRAY => unsafe {
                let list = raw.u.list;
                if list.is_null() {
                    return Ok(Self::Array(Vec::new()));
                }
                let l = &*list;
                let len = usize::try_from(l.num)?;
                let mut out = Vec::with_capacity(len);
                for i in 0..len {
                    let v = l.values.add(i);
                    out.push(Self::from_raw(v)?);
                }
                Self::Array(out)
            },
            sys::mpv_format::MPV_FORMAT_NODE_MAP => unsafe {
                let list = raw.u.list;
                if list.is_null() {
                    return Ok(Self::Map(Vec::new()));
                }
                let l = &*list;
                let len = usize::try_from(l.num)?;
                let mut out = Vec::with_capacity(len);
                for i in 0..len {
                    let key = text_from_raw(*l.keys.add(i))?;
                    let v = l.values.add(i);
                    out.push((key, Self::from_raw(v)?));
                }
                Self::Map(out)
            },
            sys::mpv_format::MPV_FORMAT_BYTE_ARRAY => unsafe {
                let ba = raw.u.ba;
                if ba.is_null() {
                    return Ok(Self::ByteArray(Vec::new()));
                }
                let b = &*ba;
                if b.data.is_null() || b.size == 0 {
                    return Ok(Self::ByteArray(Vec::new()));
                }
                let slice = std::slice::from_raw_parts(b.data as *const u8, b.size);
                Self::ByteArray(slice.to_vec())
            },
            sys::mpv_format::MPV_FORMAT_NONE => Self::None,
            other => return Err(DecodeError::UnsupportedFormat(i64::from(other))),
        })
    }

    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        if let Self::String(s) = self {
            Some(s)
        } else {
            None
        }
    }

    #[must_use]
    pub const fn as_int(&self) -> Option<i64> {
        if let Self::Int(v) = self {
            Some(*v)
        } else {
            None
        }
    }

    #[must_use]
    pub const fn as_double(&self) -> Option<f64> {
        if let Self::Double(v) = self {
            Some(*v)
        } else {
            None
        }
    }

    #[must_use]
    pub const fn as_flag(&self) -> Option<bool> {
        if let Self::Flag(v) = self {
            Some(*v)
        } else {
            None
        }
    }

    #[must_use]
    pub const fn as_array(&self) -> Option<&NodeArray> {
        if let Self::Array(a) = self {
            Some(a)
        } else {
            None
        }
    }

    #[must_use]
    pub const fn as_map(&self) -> Option<&NodeMap> {
        if let Self::Map(m) = self {
            Some(m)
        } else {
            None
        }
    }

    /// Lookup a key in a `Node::Map`. Returns `None` for non-maps or missing keys.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Self> {
        self.as_map()?
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys;
    use std::ffi::CString;

    fn raw_none() -> sys::mpv_node {
        let mut n: sys::mpv_node = unsafe { std::mem::zeroed() };
        n.format = sys::mpv_format::MPV_FORMAT_NONE;
        n
    }

    fn raw_int(v: i64) -> sys::mpv_node {
        let mut n = raw_none();
        n.format = sys::mpv_format::MPV_FORMAT_INT64;
        n.u.int64 = v;
        n
    }

    fn raw_double(v: f64) -> sys::mpv_node {
        let mut n = raw_none();
        n.format = sys::mpv_format::MPV_FORMAT_DOUBLE;
        n.u.double_ = v;
        n
    }

    fn raw_flag(v: bool) -> sys::mpv_node {
        let mut n = raw_none();
        n.format = sys::mpv_format::MPV_FORMAT_FLAG;
        n.u.flag = i32::from(v);
        n
    }

    #[test]
    fn null_pointer_decodes_to_none() {
        let n = unsafe { Node::from_raw(std::ptr::null()) };
        assert_eq!(n, Ok(Node::None));
    }

    #[test]
    fn scalar_formats_round_trip() {
        let n = raw_int(42);
        assert_eq!(unsafe { Node::from_raw(&raw const n) }, Ok(Node::Int(42)));
        let n = raw_double(2.5);
        assert_eq!(
            unsafe { Node::from_raw(&raw const n) },
            Ok(Node::Double(2.5))
        );
        let n = raw_flag(true);
        assert_eq!(
            unsafe { Node::from_raw(&raw const n) },
            Ok(Node::Flag(true))
        );
        let n = raw_flag(false);
        assert_eq!(
            unsafe { Node::from_raw(&raw const n) },
            Ok(Node::Flag(false))
        );
    }

    #[test]
    fn map_decodes_keys_and_values() -> Result<(), Box<dyn std::error::Error>> {
        // { "w": 1920, "h": 1080 }
        let mut values = vec![raw_int(1920), raw_int(1080)];
        let key_w = CString::new("w")?;
        let key_h = CString::new("h")?;
        let mut keys: Vec<*mut std::os::raw::c_char> =
            vec![key_w.as_ptr().cast_mut(), key_h.as_ptr().cast_mut()];
        let list = sys::mpv_node_list {
            num: 2,
            values: values.as_mut_ptr(),
            keys: keys.as_mut_ptr(),
        };
        let mut root = raw_none();
        root.format = sys::mpv_format::MPV_FORMAT_NODE_MAP;
        root.u.list = (&raw const list).cast_mut();

        let n = unsafe { Node::from_raw(&raw const root) }?;
        assert_eq!(n.get("w").and_then(Node::as_int), Some(1920));
        assert_eq!(n.get("h").and_then(Node::as_int), Some(1080));
        assert!(n.get("missing").is_none());
        Ok(())
    }

    #[test]
    fn array_decodes_in_order() -> Result<(), Box<dyn std::error::Error>> {
        let mut values = vec![raw_int(1), raw_int(2), raw_int(3)];
        let list = sys::mpv_node_list {
            num: 3,
            values: values.as_mut_ptr(),
            keys: std::ptr::null_mut(),
        };
        let mut root = raw_none();
        root.format = sys::mpv_format::MPV_FORMAT_NODE_ARRAY;
        root.u.list = (&raw const list).cast_mut();

        let n = unsafe { Node::from_raw(&raw const root) }?;
        let arr = n.as_array().ok_or("expected array")?;
        assert_eq!(arr.len(), 3);
        assert_eq!(arr[0].as_int(), Some(1));
        assert_eq!(arr[2].as_int(), Some(3));
        Ok(())
    }

    #[test]
    fn empty_list_decodes() {
        let list = sys::mpv_node_list {
            num: 0,
            values: std::ptr::null_mut(),
            keys: std::ptr::null_mut(),
        };
        let mut root = raw_none();
        root.format = sys::mpv_format::MPV_FORMAT_NODE_ARRAY;
        root.u.list = (&raw const list).cast_mut();
        let n = unsafe { Node::from_raw(&raw const root) };
        assert_eq!(n, Ok(Node::Array(Vec::new())));
    }
}
