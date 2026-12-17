//! Decoder + demuxer enumeration.
//!
//! Two sources:
//! - **Decoders**: linked libavcodec, iterated via `av_codec_iterate` and
//!   classified by `AVMediaType`. Deduped by `AVCodecID` so wrapper
//!   variants (`h264`, `h264_qsv`, ...) collapse to one entry under the
//!   generic name returned by `avcodec_get_name` — Jellyfin matches
//!   against ffprobe-derived generic names.
//! - **Demuxers**: mpv property `demuxer-lavf-list`, an array of strings.
//!
//! mpv routes all decoding through libavcodec, so the resulting codec set
//! is identical to what mpv's `decoder-list` would report.

use crate::handle::{Handle, ReadError};
use crate::node::{DecodeError, text_from_raw};
use std::collections::HashSet;

#[allow(
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    dead_code
)]
mod avcodec_sys {
    /// libavcodec's `enum AVCodecID`: a C enum, so 4 bytes on every target.
    #[repr(transparent)]
    #[derive(Debug, Copy, Clone, Hash, PartialEq, Eq)]
    pub struct AVCodecID(std::os::raw::c_uint);

    include!(concat!(env!("OUT_DIR"), "/avcodec_bindings.rs"));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Video,
    Audio,
    Subtitle,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Codec {
    pub name: String,
    pub kind: MediaKind,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub decoders: Vec<Codec>,
    pub demuxers: Vec<String>,
}

/// Reads `demuxer-lavf-list` synchronously; must not be called from an mpv
/// event callback.
///
/// # Errors
/// Fails when mpv does not report its demuxers, or when a name is not UTF-8.
pub fn query(handle: &Handle) -> Result<Capabilities, ReadError> {
    const DEMUXERS: &str = "demuxer-lavf-list";
    let demuxers = handle.get_property_node(DEMUXERS)?;
    Ok(Capabilities {
        decoders: enumerate_decoders()?,
        demuxers: demuxers
            .as_array()
            .and_then(|names| {
                names
                    .iter()
                    .map(|name| name.as_str().map(str::to_owned))
                    .collect()
            })
            .ok_or(DecodeError::NotNames(DEMUXERS))?,
    })
}

fn enumerate_decoders() -> Result<Vec<Codec>, DecodeError> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut iter: *mut std::os::raw::c_void = std::ptr::null_mut();
    loop {
        let codec = unsafe { avcodec_sys::av_codec_iterate(&raw mut iter) };
        if codec.is_null() {
            break;
        }
        let codec_ref = unsafe { &*codec };
        if unsafe { avcodec_sys::av_codec_is_decoder(codec) } == 0 {
            continue;
        }
        let kind = match codec_ref.type_ {
            avcodec_sys::AVMediaType::AVMEDIA_TYPE_VIDEO => MediaKind::Video,
            avcodec_sys::AVMediaType::AVMEDIA_TYPE_AUDIO => MediaKind::Audio,
            avcodec_sys::AVMediaType::AVMEDIA_TYPE_SUBTITLE => MediaKind::Subtitle,
            _ => continue,
        };
        if !seen.insert(codec_ref.id) {
            continue;
        }
        let name = unsafe { text_from_raw(avcodec_sys::avcodec_get_name(codec_ref.id)) }?;
        out.push(Codec { name, kind });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_string_list_skips_non_strings() {
        let arr = Node::Array(vec![
            Node::String("mp4".into()),
            Node::Int(7),
            Node::String("mkv".into()),
            Node::None,
            Node::String(String::new()),
        ]);
        assert_eq!(parse_string_list(&arr), vec!["mp4", "mkv"]);
    }

    #[test]
    fn parse_string_list_rejects_non_array() {
        assert_eq!(parse_string_list(&Node::None), Vec::<String>::new());
        assert_eq!(parse_string_list(&Node::Int(0)), Vec::<String>::new());
    }

    #[test]
    fn enumerate_decoders_includes_h264_and_aac() {
        // Linked libavcodec must expose at least these two well-known
        // decoder ids under their generic names.
        let codecs = enumerate_decoders();
        assert!(!codecs.is_empty(), "expected non-empty decoder list");
        let names: HashSet<&str> = codecs.iter().map(|c| c.name.as_str()).collect();
        assert!(names.contains("h264"), "missing h264 decoder");
        assert!(names.contains("aac"), "missing aac decoder");

        // Dedup invariant: every entry has a unique name (one per AVCodecID).
        let mut seen = HashSet::new();
        for c in &codecs {
            assert!(seen.insert(c.name.clone()), "duplicate codec {}", c.name);
        }

        // Kind classification: at least one of each must be present.
        assert!(codecs.iter().any(|c| c.kind == MediaKind::Video));
        assert!(codecs.iter().any(|c| c.kind == MediaKind::Audio));
    }
}
