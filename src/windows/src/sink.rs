//! Windows `SystemMediaTransportControls` (SMTC) sink. The shared
//! [`jfn_playback::sink_core`] harness owns the event queue and consumer
//! thread (MTA-initialised); this module supplies a [`WindowsSink`] whose
//! `deliver` drives SMTC. `ButtonPressed` / `PlaybackPositionChangeRequested`
//! callbacks dispatch via [`sink_core::execute`] / [`sink_core::seek_to_ms`].
//!
//! [`start`] starts the sink; SMTC binds to the app's top-level window via
//! `GetForWindow`.

use std::time::Instant;

use jfn_platform_abi::PlatformError;
use jfn_playback::sink_core::{
    self, MediaCommand, Phase, PositionThrottle, QueuedSink, RunningSink, map_kind_to_phase,
};
use jfn_playback::{
    CoordinatorHandle, MediaMetadata, MediaType as PbMediaType, PlaybackEvent, PlaybackEventKind,
};
use windows::Foundation::TimeSpan;
use windows::Media::{
    MediaPlaybackStatus, MediaPlaybackType, SystemMediaTransportControls,
    SystemMediaTransportControlsButton, SystemMediaTransportControlsButtonPressedEventArgs,
    SystemMediaTransportControlsTimelineProperties,
};
use windows::Storage::Streams::{
    DataWriter, InMemoryRandomAccessStream, RandomAccessStreamReference,
};
use windows::Win32::Foundation::{E_INVALIDARG, E_POINTER, HWND};
use windows::Win32::Security::Cryptography::{CRYPT_STRING_BASE64, CryptStringToBinaryA};
use windows::Win32::System::WinRT::{ISystemMediaTransportControlsInterop, RoGetActivationFactory};
use windows::core::HSTRING;

/// Start the sink. `hwnd_raw` is the HWND of the app's top-level window —
/// required to bind SMTC via `ISystemMediaTransportControlsInterop::GetForWindow`.
pub fn start(hwnd_raw: isize, playback: CoordinatorHandle) -> Result<RunningSink, PlatformError> {
    let events = playback.subscribe_events();
    sink_core::run_sink("windows-sink", events, move || {
        Ok(WindowsSink {
            smtc: init_smtc(hwnd_raw, &playback)
                .map_err(|e| PlatformError::new("SMTC initialization", e))?,
            state: WinState::default(),
        })
    })
}

#[derive(Default)]
struct WinState {
    metadata: MediaMetadata,
    phase: Option<Phase>,
    position_us: i64,
    throttle: PositionThrottle,
}

struct WindowsSink {
    smtc: Smtc,
    state: WinState,
}

impl QueuedSink for WindowsSink {
    fn deliver(&mut self, ev: &PlaybackEvent) -> Result<(), PlatformError> {
        deliver(&mut self.state, &mut self.smtc, ev)
            .map_err(|e| PlatformError::new("SMTC update", e))
    }

    fn teardown(self) -> Result<(), PlatformError> {
        teardown_smtc(&self.smtc).map_err(|e| PlatformError::new("SMTC release", e))
    }
}

struct Smtc {
    controls: SystemMediaTransportControls,
    updater: windows::Media::SystemMediaTransportControlsDisplayUpdater,
    button_token: i64,
    seek_token: i64,
    cached_thumbnail: Option<RandomAccessStreamReference>,
}

fn init_smtc(hwnd_raw: isize, playback: &CoordinatorHandle) -> windows::core::Result<Smtc> {
    unsafe {
        windows::Win32::System::Com::CoInitializeEx(
            None,
            windows::Win32::System::Com::COINIT_MULTITHREADED,
        )
    }
    .ok()?;
    let smtc: SystemMediaTransportControls = unsafe {
        let interop: ISystemMediaTransportControlsInterop =
            RoGetActivationFactory(&HSTRING::from("Windows.Media.SystemMediaTransportControls"))?;
        interop.GetForWindow(HWND(hwnd_raw as *mut _))?
    };

    smtc.SetIsEnabled(true)?;
    smtc.SetIsPlayEnabled(true)?;
    smtc.SetIsPauseEnabled(true)?;
    smtc.SetIsStopEnabled(true)?;
    smtc.SetIsNextEnabled(false)?;
    smtc.SetIsPreviousEnabled(false)?;

    let updater = smtc.DisplayUpdater()?;

    let button_token = {
        let playback = playback.clone();
        let handler =
            windows::Foundation::TypedEventHandler::new(
                move |_sender: windows_core::Ref<SystemMediaTransportControls>,
                      args: windows_core::Ref<
                    SystemMediaTransportControlsButtonPressedEventArgs,
                >| {
                    let served = args
                        .as_ref()
                        .ok_or_else(|| windows::core::Error::from(E_POINTER))
                        .and_then(windows::Media::SystemMediaTransportControlsButtonPressedEventArgs::Button)
                        .map_err(|e| PlatformError::new("SMTC button", e))
                        .and_then(|button| on_button_pressed(button, &playback));
                    if let Err(e) = served {
                        playback.shutdown().fail(e);
                    }
                    Ok(())
                },
            );
        smtc.ButtonPressed(&handler)?
    };

    let seek_token = {
        let playback = playback.clone();
        let handler = windows::Foundation::TypedEventHandler::new(
            move |_sender: windows_core::Ref<SystemMediaTransportControls>,
                  args: windows_core::Ref<
                windows::Media::PlaybackPositionChangeRequestedEventArgs,
            >| {
                let requested = args
                    .as_ref()
                    .ok_or_else(|| windows::core::Error::from(E_POINTER))
                    .and_then(windows::Media::PlaybackPositionChangeRequestedEventArgs::RequestedPlaybackPosition);
                match requested {
                    Ok(span) => {
                        let pos_us = span.duration / 10;
                        sink_core::seek_to_ms(pos_us / 1000, &playback);
                    }
                    Err(e) => playback.shutdown().fail(PlatformError::new("SMTC seek", e)),
                }
                Ok(())
            },
        );
        smtc.PlaybackPositionChangeRequested(&handler)?
    };

    tracing::info!(target: "Media", "[SMTC] Initialized");
    Ok(Smtc {
        controls: smtc,
        updater,
        button_token,
        seek_token,
        cached_thumbnail: None,
    })
}

fn teardown_smtc(s: &Smtc) -> windows::core::Result<()> {
    s.controls.RemoveButtonPressed(s.button_token)?;
    s.controls
        .RemovePlaybackPositionChangeRequested(s.seek_token)?;
    s.updater.ClearAll()?;
    s.updater.Update()?;
    s.controls.SetIsEnabled(false)
}

fn on_button_pressed(
    button: SystemMediaTransportControlsButton,
    playback: &CoordinatorHandle,
) -> Result<(), PlatformError> {
    use SystemMediaTransportControlsButton as B;
    let cmd = match button {
        B::Play => MediaCommand::Play,
        B::Pause => MediaCommand::Pause,
        B::Stop => MediaCommand::Stop,
        B::Next => MediaCommand::Next,
        B::Previous => MediaCommand::Previous,
        _ => return Ok(()),
    };
    sink_core::execute(cmd, playback).map_err(|e| PlatformError::new("SMTC button", e))
}

fn deliver(state: &mut WinState, smtc: &mut Smtc, ev: &PlaybackEvent) -> windows::core::Result<()> {
    match &ev.kind {
        PlaybackEventKind::MetadataChanged(metadata) => {
            if !metadata.id.is_empty() && metadata.id == state.metadata.id {
                return Ok(());
            }
            state.metadata = metadata.clone();
        }
        PlaybackEventKind::ArtworkChanged(artwork_uri) => {
            if artwork_uri.is_empty() {
                return Ok(());
            }
            let (_, b64) = artwork_uri.split_once(',').ok_or_else(|| {
                windows::core::Error::new(E_INVALIDARG, "the artwork URI carries no data")
            })?;
            let ref_stream = make_thumbnail_stream(&decode_base64(b64)?)?;
            smtc.updater.SetThumbnail(&ref_stream)?;
            smtc.updater.Update()?;
            smtc.cached_thumbnail = Some(ref_stream);
        }
        PlaybackEventKind::QueueCapsChanged {
            can_go_next,
            can_go_prev,
        } => {
            smtc.controls.SetIsNextEnabled(*can_go_next)?;
            smtc.controls.SetIsPreviousEnabled(*can_go_prev)?;
        }
        PlaybackEventKind::Started { .. }
        | PlaybackEventKind::Paused { .. }
        | PlaybackEventKind::TrackLoaded { .. }
        | PlaybackEventKind::Finished { .. }
        | PlaybackEventKind::Canceled { .. }
        | PlaybackEventKind::Error { .. } => {
            let p = map_kind_to_phase(&ev.kind);
            state.phase = Some(p);
            match p {
                Phase::Playing => {
                    smtc.controls
                        .SetPlaybackStatus(MediaPlaybackStatus::Playing)?;
                    update_display_properties(state, smtc)?;
                }
                Phase::Paused => {
                    smtc.controls
                        .SetPlaybackStatus(MediaPlaybackStatus::Paused)?;
                    update_timeline(state, smtc)?;
                }
                Phase::Stopped => {
                    state.metadata = MediaMetadata::default();
                    state.position_us = 0;
                    smtc.cached_thumbnail = None;
                    smtc.updater.ClearAll()?;
                    smtc.updater.Update()?;
                    smtc.controls
                        .SetPlaybackStatus(MediaPlaybackStatus::Stopped)?;
                    return Ok(());
                }
            }
            state.throttle.force_next();
        }
        PlaybackEventKind::PositionChanged => {
            state.position_us = ev.snapshot.position_us;
            if state.throttle.due(Instant::now(), false) {
                update_timeline(state, smtc)?;
            }
        }
        PlaybackEventKind::Seeked => {
            state.position_us = ev.snapshot.position_us;
            if state.throttle.due(Instant::now(), true) {
                update_timeline(state, smtc)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn update_display_properties(state: &WinState, s: &Smtc) -> windows::core::Result<()> {
    if state.phase == Some(Phase::Stopped) {
        return Ok(());
    }
    s.updater.ClearAll()?;
    if state.metadata.media_type == PbMediaType::Audio {
        s.updater.SetType(MediaPlaybackType::Music)?;
        let music = s.updater.MusicProperties()?;
        music.SetTitle(&HSTRING::from(&state.metadata.title))?;
        music.SetArtist(&HSTRING::from(&state.metadata.artist))?;
        music.SetAlbumTitle(&HSTRING::from(&state.metadata.album))?;
        if state.metadata.track_number > 0 {
            music.SetTrackNumber(state.metadata.track_number as u32)?;
        }
    } else {
        s.updater.SetType(MediaPlaybackType::Video)?;
        let video = s.updater.VideoProperties()?;
        video.SetTitle(&HSTRING::from(&state.metadata.title))?;
        if !state.metadata.artist.is_empty() {
            video.SetSubtitle(&HSTRING::from(&state.metadata.artist))?;
        }
    }
    if let Some(thumb) = &s.cached_thumbnail {
        s.updater.SetThumbnail(thumb)?;
    }
    s.updater.Update()?;
    update_timeline(state, s)
}

fn update_timeline(state: &WinState, s: &Smtc) -> windows::core::Result<()> {
    if state.metadata.duration_us <= 0 {
        return Ok(());
    }
    let tl = SystemMediaTransportControlsTimelineProperties::new()?;
    let to_ticks = |us: i64| TimeSpan { duration: us * 10 };
    tl.SetStartTime(TimeSpan { duration: 0 })?;
    tl.SetEndTime(to_ticks(state.metadata.duration_us))?;
    tl.SetPosition(to_ticks(state.position_us))?;
    tl.SetMinSeekTime(TimeSpan { duration: 0 })?;
    tl.SetMaxSeekTime(to_ticks(state.metadata.duration_us))?;
    s.controls.UpdateTimelineProperties(&tl)
}

fn decode_base64(s: &str) -> windows::core::Result<Vec<u8>> {
    let bytes = s.as_bytes();
    let mut needed: u32 = 0;
    unsafe {
        CryptStringToBinaryA(
            bytes,
            CRYPT_STRING_BASE64,
            None,
            &raw mut needed,
            None,
            None,
        )?;
        let mut buf = vec![0u8; needed as usize];
        let mut got = needed;
        CryptStringToBinaryA(
            bytes,
            CRYPT_STRING_BASE64,
            Some(buf.as_mut_ptr()),
            &raw mut got,
            None,
            None,
        )?;
        buf.truncate(got as usize);
        Ok(buf)
    }
}

fn make_thumbnail_stream(bytes: &[u8]) -> windows::core::Result<RandomAccessStreamReference> {
    let stream = InMemoryRandomAccessStream::new()?;
    let writer = DataWriter::CreateDataWriter(&stream)?;
    writer.WriteBytes(bytes)?;
    writer.StoreAsync()?.join()?;
    writer.DetachStream()?;
    stream.Seek(0)?;
    RandomAccessStreamReference::CreateFromStream(&stream)
}
