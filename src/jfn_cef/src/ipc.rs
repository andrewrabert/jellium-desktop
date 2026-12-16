use cef::{ImplListValue, ListValue, sys};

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

pub fn list_string(args: &ListValue, idx: usize) -> String {
    crate::cef_string::userfree_to_string(&args.string(idx))
}

/// JS can send integers as `VTYPE_DOUBLE` (e.g. via `parseFloat`); round to i32 in that case.
pub fn list_int(args: &ListValue, idx: usize) -> i32 {
    let t = args.get_type(idx);
    if t.as_ref() == &sys::cef_value_type_t::VTYPE_DOUBLE {
        args.double(idx).round() as i32
    } else {
        args.int(idx)
    }
}
