//! Owned event types decoded from `mpv_event`.
//!
//! Raw `mpv_event` payloads (returned by `mpv_wait_event`) are only valid
//! until the next `mpv_wait_event` call on the same handle. `Event::from_raw`
//! copies the data out so the caller can drop the loan immediately.

use std::ops::Range;

use crate::log::LogLevel;
use crate::node::{DecodeError, Node, text_from_raw};
use crate::sys;

/// User-assigned ID passed as `reply_userdata` to
/// `mpv_observe_property`. Re-emitted on `Event::PropertyChange` so callers
/// can dispatch without string-comparing property names.
pub type ObserveId = u64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EndFileReason {
    Eof,
    Stop,
    Quit,
    Error(crate::error::Error),
    Redirect,
    Unknown(i64),
}

impl EndFileReason {
    fn from_raw(reason: sys::mpv_end_file_reason::Type, error: i32) -> Self {
        match reason {
            sys::mpv_end_file_reason::MPV_END_FILE_REASON_EOF => Self::Eof,
            sys::mpv_end_file_reason::MPV_END_FILE_REASON_STOP => Self::Stop,
            sys::mpv_end_file_reason::MPV_END_FILE_REASON_QUIT => Self::Quit,
            sys::mpv_end_file_reason::MPV_END_FILE_REASON_ERROR => {
                Self::Error(crate::error::Error::new(error))
            }
            sys::mpv_end_file_reason::MPV_END_FILE_REASON_REDIRECT => Self::Redirect,
            // The bindgen enum type is c_int on MSVC but c_uint on unix
            // targets; both widen losslessly to i64.
            other => Self::Unknown(i64::from(other)),
        }
    }
}

/// Property-change payload, format-typed. Mirrors what
/// `mpv_event_property::data` decodes to under each `mpv_format`.
#[derive(Clone, Debug, PartialEq)]
pub enum PropertyValue {
    None,
    Flag(bool),
    Int(i64),
    Double(f64),
    String(String),
    Node(Node),
}

impl PropertyValue {
    /// # Safety
    /// `p` must point to a valid `mpv_event_property` whose `data` (if
    /// non-null) matches the declared `format`.
    ///
    /// # Errors
    /// Fails when the payload has no owned Rust form.
    pub unsafe fn from_raw(p: *const sys::mpv_event_property) -> Result<Self, DecodeError> {
        if p.is_null() {
            return Ok(Self::None);
        }
        let p = unsafe { &*p };
        if p.data.is_null() {
            return Ok(Self::None);
        }
        Ok(match p.format {
            sys::mpv_format::MPV_FORMAT_FLAG => Self::Flag(unsafe { *(p.data as *const i32) } != 0),
            sys::mpv_format::MPV_FORMAT_INT64 => Self::Int(unsafe { *(p.data as *const i64) }),
            sys::mpv_format::MPV_FORMAT_DOUBLE => Self::Double(unsafe { *(p.data as *const f64) }),
            sys::mpv_format::MPV_FORMAT_STRING => unsafe {
                let pp = p.data as *const *const std::os::raw::c_char;
                Self::String(text_from_raw(*pp)?)
            },
            sys::mpv_format::MPV_FORMAT_NODE => {
                Self::Node(unsafe { Node::from_raw(p.data as *const sys::mpv_node) }?)
            }
            sys::mpv_format::MPV_FORMAT_NONE => Self::None,
            other => return Err(DecodeError::UnsupportedFormat(i64::from(other))),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogMessage {
    pub prefix: String,
    pub level: LogLevel,
    pub text: String,
}

/// Reply identifier carried by async command/property events.
pub type ReplyUserdata = u64;

pub const FIRE_AND_FORGET_REPLY: ReplyUserdata = 0;

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// `MPV_EVENT_NONE` — emitted on timeout from `wait_event`.
    None,
    Shutdown,
    LogMessage(LogMessage),
    GetPropertyReply {
        reply: ReplyUserdata,
        error: i32,
        value: PropertyValue,
        name: String,
    },
    SetPropertyReply {
        reply: ReplyUserdata,
        error: i32,
    },
    CommandReply {
        reply: ReplyUserdata,
        error: i32,
        result: Node,
    },
    StartFile {
        playlist_entry_id: Option<i64>,
    },
    EndFile {
        reason: EndFileReason,
        playlist_entry_id: Option<i64>,
        inserted_entries: Option<Range<i64>>,
    },
    FileLoaded,
    ClientMessage(Vec<String>),
    VideoReconfig,
    AudioReconfig,
    Seek,
    PlaybackRestart,
    PropertyChange {
        id: ObserveId,
        name: String,
        value: PropertyValue,
    },
    QueueOverflow,
    Hook {
        reply: ReplyUserdata,
        name: String,
    },
    Other(u32),
}

impl Event {
    /// Decode a raw `mpv_event` borrowed from libmpv into an owned `Event`.
    ///
    /// # Safety
    /// `ev` must reference a valid `mpv_event` returned by `mpv_wait_event`.
    /// All borrowed pointers are copied; the caller may invoke
    /// `mpv_wait_event` again immediately after this returns.
    ///
    /// # Errors
    /// Fails when the event's payload has no owned Rust form.
    #[allow(clippy::unnecessary_cast)] // mpv_event_id::Type is i32 on windows, u32 on linux
    pub unsafe fn from_raw(ev: *const sys::mpv_event) -> Result<Self, DecodeError> {
        if ev.is_null() {
            return Ok(Self::None);
        }
        let ev = unsafe { &*ev };
        Ok(match ev.event_id {
            sys::mpv_event_id::MPV_EVENT_NONE => Self::None,
            sys::mpv_event_id::MPV_EVENT_SHUTDOWN => Self::Shutdown,
            sys::mpv_event_id::MPV_EVENT_LOG_MESSAGE => unsafe {
                let m = &*(ev.data as *const sys::mpv_event_log_message);
                Self::LogMessage(LogMessage {
                    prefix: text_from_raw(m.prefix)?,
                    level: LogLevel::from_raw(m.log_level),
                    text: text_from_raw(m.text)?,
                })
            },
            sys::mpv_event_id::MPV_EVENT_GET_PROPERTY_REPLY => unsafe {
                let p = ev.data as *const sys::mpv_event_property;
                Self::GetPropertyReply {
                    reply: ev.reply_userdata,
                    error: ev.error,
                    value: PropertyValue::from_raw(p)?,
                    name: decode_property_name(p)?,
                }
            },
            sys::mpv_event_id::MPV_EVENT_SET_PROPERTY_REPLY => Self::SetPropertyReply {
                reply: ev.reply_userdata,
                error: ev.error,
            },
            sys::mpv_event_id::MPV_EVENT_COMMAND_REPLY => unsafe {
                Self::CommandReply {
                    reply: ev.reply_userdata,
                    error: ev.error,
                    result: decode_command_result(ev.data)?,
                }
            },
            sys::mpv_event_id::MPV_EVENT_START_FILE => unsafe {
                Self::StartFile {
                    playlist_entry_id: decode_start_file_entry(ev.data),
                }
            },
            sys::mpv_event_id::MPV_EVENT_END_FILE => unsafe {
                decode_end_file(&*(ev.data as *const sys::mpv_event_end_file))
            },
            sys::mpv_event_id::MPV_EVENT_FILE_LOADED => Self::FileLoaded,
            sys::mpv_event_id::MPV_EVENT_CLIENT_MESSAGE => unsafe {
                Self::ClientMessage(decode_client_message(
                    &*(ev.data as *const sys::mpv_event_client_message),
                )?)
            },
            sys::mpv_event_id::MPV_EVENT_VIDEO_RECONFIG => Self::VideoReconfig,
            sys::mpv_event_id::MPV_EVENT_AUDIO_RECONFIG => Self::AudioReconfig,
            sys::mpv_event_id::MPV_EVENT_SEEK => Self::Seek,
            sys::mpv_event_id::MPV_EVENT_PLAYBACK_RESTART => Self::PlaybackRestart,
            sys::mpv_event_id::MPV_EVENT_PROPERTY_CHANGE => unsafe {
                let p = ev.data as *const sys::mpv_event_property;
                Self::PropertyChange {
                    id: ev.reply_userdata,
                    name: decode_property_name(p)?,
                    value: PropertyValue::from_raw(p)?,
                }
            },
            sys::mpv_event_id::MPV_EVENT_QUEUE_OVERFLOW => Self::QueueOverflow,
            sys::mpv_event_id::MPV_EVENT_HOOK => unsafe {
                let h = &*(ev.data as *const sys::mpv_event_hook);
                Self::Hook {
                    reply: h.id,
                    name: text_from_raw(h.name)?,
                }
            },
            other => Self::Other(other as u32),
        })
    }
}

unsafe fn decode_property_name(p: *const sys::mpv_event_property) -> Result<String, DecodeError> {
    if p.is_null() {
        return Ok(String::new());
    }
    Ok(unsafe { text_from_raw((*p).name) }?)
}

unsafe fn decode_command_result(data: *mut std::os::raw::c_void) -> Result<Node, DecodeError> {
    if data.is_null() {
        return Ok(Node::None);
    }
    let c = unsafe { &*(data as *const sys::mpv_event_command) };
    unsafe { Node::from_raw(&raw const c.result) }
}

unsafe fn decode_start_file_entry(data: *mut std::os::raw::c_void) -> Option<i64> {
    if data.is_null() {
        return None;
    }
    let id = unsafe { (*(data as *const sys::mpv_event_start_file)).playlist_entry_id };
    (id > 0).then_some(id)
}

fn decode_end_file(d: &sys::mpv_event_end_file) -> Event {
    let playlist_entry_id = (d.playlist_entry_id > 0).then_some(d.playlist_entry_id);
    let inserted_entries =
        (d.playlist_insert_id > 0 && d.playlist_insert_num_entries > 0).then(|| {
            d.playlist_insert_id
                ..d.playlist_insert_id
                    .saturating_add(i64::from(d.playlist_insert_num_entries))
        });
    Event::EndFile {
        reason: EndFileReason::from_raw(d.reason, d.error),
        playlist_entry_id,
        inserted_entries,
    }
}

unsafe fn decode_client_message(
    m: &sys::mpv_event_client_message,
) -> Result<Vec<String>, DecodeError> {
    let len = usize::try_from(m.num_args)?;
    let mut args = Vec::with_capacity(len);
    for i in 0..len {
        let p = unsafe { *m.args.add(i) };
        args.push(unsafe { text_from_raw(p) }?);
    }
    Ok(args)
}
