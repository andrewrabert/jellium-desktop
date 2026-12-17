//! `NativeV8Handler`: generic IPC relay from page JS to the browser process.

use crate::app::report_failure;
use crate::cef_bool::{CefBool, Handling, Refused};
use crate::cef_object::CefObject;
use cef::*;

#[derive(Clone)]
pub struct NativeHandlerBuilder {
    pub(crate) cef: CefObject<cef::sys::_cef_v8_handler_t, Self>,
}

impl cef::WrapV8Handler for NativeHandlerBuilder {
    fn wrap_rc(&mut self, object: *mut cef::rc::RcImpl<cef::sys::_cef_v8_handler_t, Self>) {
        self.cef = object.into();
    }
}

impl cef::rc::Rc for NativeHandlerBuilder {
    fn as_base(&self) -> &cef::sys::cef_base_ref_counted_t {
        self.cef.as_base()
    }
}

impl cef::ImplV8Handler for NativeHandlerBuilder {
    fn execute(
        &self,
        name: Option<&CefString>,
        _object: Option<&mut V8Value>,
        arguments: Option<&[Option<V8Value>]>,
        _retval: Option<&mut Option<V8Value>>,
        _exception: Option<&mut CefString>,
    ) -> ::std::os::raw::c_int {
        // Use current V8 context's frame so the message is associated
        // with the frame that executed the JS call.
        let Some(frame) = v8_context_get_current_context().and_then(|ctx| ctx.frame()) else {
            // Only a frame can send the browser process a message.
            eprintln!("renderer: CEF called a native function outside every frame");
            std::process::exit(libc::EXIT_FAILURE);
        };
        let Some(msg_name) = name else {
            report_failure(&frame, "CEF called a native function without its name");
            return Handling::Handled.into();
        };
        match relayed(msg_name, arguments.unwrap_or_default()) {
            Ok(mut msg) => frame.send_process_message(
                ProcessId::from(sys::cef_process_id_t::PID_BROWSER),
                Some(&mut msg),
            ),
            Err(e) => report_failure(&frame, &format!("{msg_name}: {e}")),
        }
        Handling::Handled.into()
    }

    fn get_raw(&self) -> *mut cef::sys::_cef_v8_handler_t {
        self.cef.raw()
    }
}

#[derive(Debug, thiserror::Error)]
enum RelayError {
    #[error("CEF could not create the message")]
    Uncreated,
    #[error("argument {0} is neither a boolean, a number, a string nor null")]
    Unsupported(usize),
    #[error("CEF rejected argument {0}")]
    Rejected(usize),
}

fn relayed(name: &CefString, arguments: &[Option<V8Value>]) -> Result<ProcessMessage, RelayError> {
    let msg = process_message_create(Some(name)).ok_or(RelayError::Uncreated)?;
    let list = msg.argument_list().ok_or(RelayError::Uncreated)?;
    for (i, v) in arguments.iter().enumerate() {
        let v = v.as_ref().ok_or(RelayError::Unsupported(i))?;
        let accepted = if CefBool::from(v.is_bool()) == CefBool::True {
            list.set_bool(i, v.bool_value())
        } else if CefBool::from(v.is_int()) == CefBool::True {
            list.set_int(i, v.int_value())
        } else if CefBool::from(v.is_double()) == CefBool::True {
            list.set_double(i, v.double_value())
        } else if CefBool::from(v.is_string()) == CefBool::True {
            list.set_string(i, Some(&CefString::from(&v.string_value())))
        } else if CefBool::from(v.is_null()) == CefBool::True
            || CefBool::from(v.is_undefined()) == CefBool::True
        {
            continue;
        } else {
            return Err(RelayError::Unsupported(i));
        };
        CefBool::from(accepted)
            .accepted()
            .map_err(|Refused| RelayError::Rejected(i))?;
    }
    Ok(msg)
}
