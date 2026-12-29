use cef::{
    CefString, ImplDictionaryValue, ImplListValue, ImplProcessMessage, ListValue, ProcessMessage,
    dictionary_value_create, list_value_create, process_message_create, sys,
};
use jfn_playback::PlaybackBufferedRange;

use crate::cef_bool::CefBool;

pub const RENDERER_FAILED: &str = "rendererFailed";
pub const PAGE_CALL: &str = "pageCall";

#[derive(Clone, Copy)]
pub enum PageArg<'a> {
    Bool(bool),
    Number(f64),
    Text(&'a str),
    Strings(&'a [&'a str]),
    Ranges(&'a [PlaybackBufferedRange]),
}

pub fn page_call_message(function: &str, arguments: &[PageArg<'_>]) -> Option<ProcessMessage> {
    let message = process_message_create(Some(&CefString::from(PAGE_CALL)))?;
    let args = message.argument_list()?;
    CefBool::from(args.set_string(0, Some(&CefString::from(function))))
        .accepted()
        .ok()?;
    for (i, arg) in arguments.iter().enumerate() {
        let index = i + 1;
        let ok = match arg {
            PageArg::Bool(v) => args.set_bool(index, CefBool::from(*v).into()),
            PageArg::Number(v) => args.set_double(index, *v),
            PageArg::Text(s) => args.set_string(index, Some(&CefString::from(*s))),
            PageArg::Strings(items) => {
                let mut list = list_value_create()?;
                for (j, item) in items.iter().enumerate() {
                    CefBool::from(list.set_string(j, Some(&CefString::from(*item))))
                        .accepted()
                        .ok()?;
                }
                args.set_list(index, Some(&mut list))
            }
            PageArg::Ranges(ranges) => {
                let mut list = list_value_create()?;
                let start = CefString::from("start");
                let end = CefString::from("end");
                for (j, range) in ranges.iter().enumerate() {
                    let mut dict = dictionary_value_create()?;
                    CefBool::from(dict.set_double(Some(&start), range.start_ticks as f64))
                        .accepted()
                        .ok()?;
                    CefBool::from(dict.set_double(Some(&end), range.end_ticks as f64))
                        .accepted()
                        .ok()?;
                    CefBool::from(list.set_dictionary(j, Some(&mut dict)))
                        .accepted()
                        .ok()?;
                }
                args.set_list(index, Some(&mut list))
            }
        };
        CefBool::from(ok).accepted().ok()?;
    }
    Some(message)
}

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

/// Exact non-negative JS safe integer (`0..=2^53 - 1`).
pub fn list_u64(args: &ListValue, index: usize) -> Result<u64, ArgumentError> {
    const MAX_SAFE_INTEGER: f64 = ((1u64 << 53) - 1) as f64;
    let value = list_double(args, index)?;
    if !value.is_finite() || value.fract() != 0.0 || !(0.0..=MAX_SAFE_INTEGER).contains(&value) {
        return Err(ArgumentError::Range { index, value });
    }
    Ok(value as u64)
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
