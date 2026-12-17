use cef::{ImplListValue, ListValue, sys};

use crate::cef_bool::CefBool;

pub const RENDERER_FAILED: &str = "rendererFailed";

pub struct BrowserMessage {
    name: String,
    args: Option<ListValue>,
}

impl BrowserMessage {
    pub(crate) const fn new(name: String, args: Option<ListValue>) -> Self {
        Self { name, args }
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) const fn args(&self) -> Option<&ListValue> {
        self.args.as_ref()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ArgumentError {
    #[error("argument {index} is not a {expected}")]
    Type {
        index: usize,
        expected: &'static str,
    },
    #[error("argument {index} is {value}, which is out of range")]
    Range { index: usize, value: f64 },
    #[error("argument {index}: {source}")]
    Text {
        index: usize,
        source: std::string::FromUtf16Error,
    },
}

pub fn list_string(args: &ListValue, index: usize) -> Result<String, ArgumentError> {
    if args.get_type(index).as_ref() != &sys::cef_value_type_t::VTYPE_STRING {
        return Err(ArgumentError::Type {
            index,
            expected: "string",
        });
    }
    crate::cef_string::userfree_to_string(&args.string(index))
        .map_err(|source| ArgumentError::Text { index, source })
}

/// JS can send integers as `VTYPE_DOUBLE` (e.g. via `parseFloat`); round to i32 in that case.
pub fn list_int(args: &ListValue, index: usize) -> Result<i32, ArgumentError> {
    let rounded = list_double(args, index)?.round();
    if !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&rounded) {
        return Err(ArgumentError::Range {
            index,
            value: rounded,
        });
    }
    Ok(rounded as i32)
}

pub fn list_double(args: &ListValue, index: usize) -> Result<f64, ArgumentError> {
    match args.get_type(index).as_ref() {
        sys::cef_value_type_t::VTYPE_DOUBLE => Ok(args.double(index)),
        sys::cef_value_type_t::VTYPE_INT => Ok(f64::from(args.int(index))),
        _ => Err(ArgumentError::Type {
            index,
            expected: "number",
        }),
    }
}

pub fn list_bool(args: &ListValue, index: usize) -> Result<bool, ArgumentError> {
    if args.get_type(index).as_ref() != &sys::cef_value_type_t::VTYPE_BOOL {
        return Err(ArgumentError::Type {
            index,
            expected: "boolean",
        });
    }
    Ok(CefBool::from(args.bool(index)) == CefBool::True)
}
