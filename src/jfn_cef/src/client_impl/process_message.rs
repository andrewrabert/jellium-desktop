use cef::{ImplListValue, ImplProcessMessage, ListValue, ProcessMessage, sys};
use std::os::raw::c_int;
use std::sync::Arc;

use crate::cef_bool::Handling;
use crate::cef_string::userfree_to_string;
use crate::client::Inner;
use crate::ipc::{ArgumentError, BrowserMessage, list_bool, list_int, list_string};
use crate::select_popup::{OptionIndex, SelectPopup, ViewPoint};
use jfn_platform_abi::PlatformError;

#[derive(Debug, thiserror::Error)]
enum RendererMessageError {
    #[error("sent without arguments")]
    NoArguments,
    #[error("argument {0} is not a list")]
    NotAList(usize),
    #[error(transparent)]
    Argument(#[from] ArgumentError),
}

pub(super) fn on_process_message_received(
    inner: &Arc<Inner>,
    message: Option<&mut ProcessMessage>,
) -> c_int {
    let Some(msg) = message else {
        return Handling::Default.into();
    };
    let name = match userfree_to_string(&msg.name()) {
        Ok(name) => name,
        Err(e) => {
            inner
                .surface()
                .platform()
                .failed(PlatformError::new("renderer message name", e));
            return Handling::Handled.into();
        }
    };
    let args = msg.argument_list();
    if name.as_str() == "popupOptions" {
        if let Err(e) = offer_popup_options(inner, args.as_ref()) {
            inner
                .surface()
                .platform()
                .failed(PlatformError::new("popup options message", e));
        }
    } else if name.as_str() == crate::ipc::RENDERER_FAILED {
        let failure = args.map_or(Err(RendererMessageError::NoArguments), |args| {
            list_string(&args, 0).map_err(RendererMessageError::from)
        });
        let failure = failure.unwrap_or_else(|unreadable| format!("a failure report {unreadable}"));
        inner
            .surface()
            .platform()
            .failed(PlatformError::new("CEF renderer", failure));
    } else {
        inner.invoke_message_handler(BrowserMessage::new(name, args));
    }
    Handling::Handled.into()
}

fn offer_popup_options(
    inner: &Arc<Inner>,
    args: Option<&ListValue>,
) -> Result<(), RendererMessageError> {
    let args = args.ok_or(RendererMessageError::NoArguments)?;
    let labels = args.list(0).ok_or(RendererMessageError::NotAList(0))?;
    let labels = (0..labels.size())
        .map(|i| list_string(&labels, i))
        .collect::<Result<_, _>>()?;
    let selected = match args.get_type(1).as_ref() {
        sys::cef_value_type_t::VTYPE_NULL => None,
        _ => Some(OptionIndex::new(list_int(args, 1)?)),
    };
    let selectable = args.list(2).ok_or(RendererMessageError::NotAList(2))?;
    let selectable = (0..selectable.size())
        .map(|i| list_int(&selectable, i).map(OptionIndex::new))
        .collect::<Result<_, _>>()?;
    let anchor = if list_bool(args, 3)? {
        Some(ViewPoint {
            x: list_int(args, 4)?,
            y: list_int(args, 5)?,
        })
    } else {
        None
    };
    inner.set_popup_options(SelectPopup {
        labels,
        selected,
        selectable,
        anchor,
    });
    Ok(())
}
