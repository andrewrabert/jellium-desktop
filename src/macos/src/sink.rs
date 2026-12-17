//! macOS Now Playing / `MPRemoteCommandCenter` sink. The shared
//! [`jfn_playback::sink_core`] harness owns the event queue and consumer
//! thread; this module supplies a [`MacosSink`] whose `deliver` drives
//! `MPNowPlayingInfoCenter`. Inbound `MPRemoteCommand` callbacks dispatch via
//! [`sink_core::execute`] / [`sink_core::seek_to_ms`].
//!
//! All UI updates run on the consumer thread; `MPNowPlayingInfoCenter`
//! mutations are performed there.

use std::ffi::{CStr, c_int, c_void};
use std::time::Instant;

use libloading::Library;
use libloading::os::unix::Library as ProgramImage;

use jfn_platform_abi::PlatformError;
use jfn_playback::sink_core::{
    self, MediaCommand, Phase, PositionThrottle, QueuedSink, RunningSink, map_kind_to_phase,
};
use jfn_playback::{
    CoordinatorHandle, MediaMetadata, MediaType as PbMediaType, PlaybackEvent, PlaybackEventKind,
};
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{ClassType, DefinedClass, define_class, msg_send};
use objc2_app_kit::NSImage;
use objc2_foundation::{
    NSCopying, NSData, NSDataBase64DecodingOptions, NSDictionary, NSMutableDictionary, NSNumber,
    NSObject, NSSize, NSString,
};
use objc2_media_player::{
    MPChangePlaybackPositionCommandEvent, MPMediaItemArtwork, MPNowPlayingInfoCenter,
    MPNowPlayingInfoMediaType, MPNowPlayingPlaybackState, MPRemoteCommand, MPRemoteCommandCenter,
    MPRemoteCommandEvent, MPRemoteCommandHandlerStatus,
};
use std::ptr::NonNull;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

fn ns_key(s: &NSString) -> &ProtocolObject<dyn NSCopying> {
    ProtocolObject::from_ref(s)
}

// =====================================================================
// Public start entry point.
// =====================================================================

pub(crate) fn start(playback: CoordinatorHandle) -> Result<RunningSink, PlatformError> {
    let events = playback.subscribe_events();
    let shutdown = playback.shutdown().clone();
    sink_core::run_sink("macos-sink", events, shutdown, move || {
        MacosSink::open(playback)
    })
}

// =====================================================================
// Sink state — lives on the consumer thread for the sink's lifetime.
// =====================================================================

struct MacosSink {
    remote: Remote,
    metadata: MediaMetadata,
    position_us: i64,
    rate: f64,
    throttle: PositionThrottle,
}

impl MacosSink {
    fn open(playback: CoordinatorHandle) -> Result<Self, PlatformError> {
        let media_remote =
            MediaRemote::load().map_err(|e| PlatformError::new("MediaRemote.framework", e))?;
        let (refuse, refused) = unbounded_channel();
        let delegate = init_remote_command_center(MediaKeysIvars { playback, refuse });
        media_remote.set_can_be_now_playing(true);
        Ok(Self {
            remote: Remote {
                media_remote,
                delegate,
                refused,
            },
            metadata: MediaMetadata::default(),
            position_us: 0,
            rate: 0.0,
            throttle: PositionThrottle::default(),
        })
    }
}

struct Remote {
    media_remote: MediaRemote,
    delegate: Retained<MediaKeysDelegate>,
    refused: UnboundedReceiver<PlatformError>,
}

impl QueuedSink for MacosSink {
    fn deliver(&mut self, ev: &PlaybackEvent) -> Result<(), PlatformError> {
        deliver(self, ev)
    }

    fn teardown(self) -> Result<(), PlatformError> {
        let mut remote = self.remote;
        teardown_remote_command_center(&remote.delegate);
        remote.refused.try_recv().map_or(Ok(()), Err)
    }
}

// =====================================================================
// MPRemoteCommandCenter delegate (Obj-C class defined via objc2 macro).
// =====================================================================

struct MediaKeysIvars {
    playback: CoordinatorHandle,
    refuse: UnboundedSender<PlatformError>,
}

impl MediaKeysIvars {
    fn fail(&self, error: PlatformError) -> MPRemoteCommandHandlerStatus {
        if let Err(unreceived) = self.refuse.send(error) {
            tracing::error!(target: "Media", "{}", unreceived.0);
            std::process::exit(1);
        }
        self.playback.shutdown().request();
        MPRemoteCommandHandlerStatus::CommandFailed
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "JfnMediaKeysDelegate"]
    #[ivars = MediaKeysIvars]
    struct MediaKeysDelegate;

    impl MediaKeysDelegate {
        #[unsafe(method(handleCommand:))]
        fn handle_command(&self, event: &MPRemoteCommandEvent) -> MPRemoteCommandHandlerStatus {
            let command = unsafe { event.command() };
            let center = unsafe { MPRemoteCommandCenter::sharedCommandCenter() };
            let play = unsafe { center.playCommand() };
            let pause = unsafe { center.pauseCommand() };
            let toggle = unsafe { center.togglePlayPauseCommand() };
            let stop = unsafe { center.stopCommand() };
            let next = unsafe { center.nextTrackCommand() };
            let prev = unsafe { center.previousTrackCommand() };

            // MPRemoteCommand identity comparison: each shared center
            // returns the same retained instance, so pointer equality
            // is sufficient.
            let cp = (&*command as *const MPRemoteCommand) as *const ();
            let eq = |c: &MPRemoteCommand| (c as *const MPRemoteCommand) as *const () == cp;
            let cmd = if eq(&play) {
                MediaCommand::Play
            } else if eq(&pause) {
                MediaCommand::Pause
            } else if eq(&toggle) {
                MediaCommand::PlayPause
            } else if eq(&stop) {
                MediaCommand::Stop
            } else if eq(&next) {
                MediaCommand::Next
            } else if eq(&prev) {
                MediaCommand::Previous
            } else {
                return self.ivars().fail(PlatformError::new(
                    "media key",
                    "the command was never registered",
                ));
            };
            match sink_core::execute(cmd, &self.ivars().playback) {
                Ok(()) => MPRemoteCommandHandlerStatus::Success,
                Err(e) => self.ivars().fail(PlatformError::new("media key", e)),
            }
        }

        #[unsafe(method(handleSeek:))]
        fn handle_seek(
            &self,
            event: &MPChangePlaybackPositionCommandEvent,
        ) -> MPRemoteCommandHandlerStatus {
            let pos = unsafe { event.positionTime() };
            // Update Now Playing position immediately for responsive UI;
            // rate=0 until mpv finishes the seek.
            unsafe {
                let center = MPNowPlayingInfoCenter::defaultCenter();
                if let Some(existing) = center.nowPlayingInfo() {
                    let info = NSMutableDictionary::dictionaryWithDictionary(&existing);
                    let keys = mp_const(c"MPNowPlayingInfoPropertyElapsedPlaybackTime").and_then(
                        |elapsed| {
                            Ok((elapsed, mp_const(c"MPNowPlayingInfoPropertyPlaybackRate")?))
                        },
                    );
                    let (elapsed_key, rate_key) = match keys {
                        Ok(keys) => keys,
                        Err(e) => return self.ivars().fail(e),
                    };
                    info.setObject_forKey(&*NSNumber::new_f64(pos) as &AnyObject, ns_key(&elapsed_key));
                    info.setObject_forKey(&*NSNumber::new_f64(0.0) as &AnyObject, ns_key(&rate_key));
                    center.setNowPlayingInfo(Some(&info));
                }
            }
            sink_core::seek_to_ms((pos * 1000.0) as i64, &self.ivars().playback);
            MPRemoteCommandHandlerStatus::Success
        }
    }
);

fn init_remote_command_center(ivars: MediaKeysIvars) -> Retained<MediaKeysDelegate> {
    unsafe {
        let delegate: Allocated<MediaKeysDelegate> = msg_send![MediaKeysDelegate::class(), alloc];
        let delegate = delegate.set_ivars(ivars);
        let delegate: Retained<MediaKeysDelegate> = msg_send![super(delegate), init];
        let center = MPRemoteCommandCenter::sharedCommandCenter();
        let sel_cmd = objc2::sel!(handleCommand:);
        let sel_seek = objc2::sel!(handleSeek:);
        center.playCommand().addTarget_action(&delegate, sel_cmd);
        center.pauseCommand().addTarget_action(&delegate, sel_cmd);
        center
            .togglePlayPauseCommand()
            .addTarget_action(&delegate, sel_cmd);
        center.stopCommand().addTarget_action(&delegate, sel_cmd);
        center
            .nextTrackCommand()
            .addTarget_action(&delegate, sel_cmd);
        center
            .previousTrackCommand()
            .addTarget_action(&delegate, sel_cmd);
        center
            .changePlaybackPositionCommand()
            .addTarget_action(&delegate, sel_seek);
        delegate
    }
}

fn teardown_remote_command_center(delegate: &MediaKeysDelegate) {
    unsafe {
        MPNowPlayingInfoCenter::defaultCenter().setNowPlayingInfo(None);
        let center = MPRemoteCommandCenter::sharedCommandCenter();
        center.playCommand().removeTarget(Some(delegate));
        center.pauseCommand().removeTarget(Some(delegate));
        center.togglePlayPauseCommand().removeTarget(Some(delegate));
        center.stopCommand().removeTarget(Some(delegate));
        center.nextTrackCommand().removeTarget(Some(delegate));
        center.previousTrackCommand().removeTarget(Some(delegate));
        center
            .changePlaybackPositionCommand()
            .removeTarget(Some(delegate));
    }
}

/// One of MediaPlayer's `extern NSString* const` keys, resolved out of the
/// program image and everything loaded with it.
fn mp_const(name: &CStr) -> Result<Retained<NSString>, PlatformError> {
    let image = ProgramImage::this();
    // SAFETY: the symbol is read, not called.
    let sym = unsafe { image.get::<*const *const NSString>(name) }
        .map_err(|e| PlatformError::new("MediaPlayer key", e))?;
    // SAFETY: the symbol is `NSString * const`, i.e. a pointer to a pointer.
    unsafe { Retained::retain((**sym).cast_mut()) }
        .ok_or_else(|| PlatformError::new("MediaPlayer key", "the framework holds no string"))
}

// =====================================================================
// Private MediaRemote framework (NowPlaying visibility / origin).
// =====================================================================

struct MediaRemote {
    set_visibility: unsafe extern "C" fn(*mut c_void, c_int),
    get_local_origin: unsafe extern "C" fn() -> *mut c_void,
    set_can_be_now_playing: unsafe extern "C" fn(c_int),
    _lib: Library,
}

const VISIBILITY_NEVER: c_int = 3;
const VISIBILITY_ALWAYS: c_int = 1;

impl MediaRemote {
    fn load() -> Result<Self, libloading::Error> {
        let path = "/System/Library/PrivateFrameworks/MediaRemote.framework/MediaRemote";
        unsafe {
            let lib = Library::new(path)?;
            let set_visibility = *lib.get::<unsafe extern "C" fn(*mut c_void, c_int)>(
                c"MRMediaRemoteSetNowPlayingVisibility",
            )?;
            let get_local_origin =
                *lib.get::<unsafe extern "C" fn() -> *mut c_void>(c"MRMediaRemoteGetLocalOrigin")?;
            let set_can_be_now_playing = *lib.get::<unsafe extern "C" fn(c_int)>(
                c"MRMediaRemoteSetCanBeNowPlayingApplication",
            )?;
            Ok(Self {
                set_visibility,
                get_local_origin,
                set_can_be_now_playing,
                _lib: lib,
            })
        }
    }

    fn set_can_be_now_playing(&self, yes: bool) {
        unsafe { (self.set_can_be_now_playing)(c_int::from(yes)) };
    }

    fn set_visibility_for_phase(&self, phase: Phase) {
        let visibility = if phase == Phase::Stopped {
            VISIBILITY_NEVER
        } else {
            VISIBILITY_ALWAYS
        };
        unsafe { (self.set_visibility)((self.get_local_origin)(), visibility) };
    }
}

// =====================================================================
// Event delivery.
// =====================================================================

fn convert_state(phase: Phase) -> MPNowPlayingPlaybackState {
    match phase {
        Phase::Playing => MPNowPlayingPlaybackState::Playing,
        Phase::Paused => MPNowPlayingPlaybackState::Paused,
        Phase::Stopped => MPNowPlayingPlaybackState::Stopped,
    }
}

fn deliver(state: &mut MacosSink, ev: &PlaybackEvent) -> Result<(), PlatformError> {
    match ev.kind {
        PlaybackEventKind::MetadataChanged => {
            if !ev.metadata.id.is_empty() && ev.metadata.id == state.metadata.id {
                return Ok(());
            }
            state.metadata = ev.metadata.clone();
            update_now_playing_info(state)?;
        }
        PlaybackEventKind::ArtworkChanged => {
            state.metadata.art_data_uri = ev.artwork_uri.clone();
            if ev.artwork_uri.is_empty() {
                return Ok(());
            }
            let (_, base64) = ev.artwork_uri.split_once(',').ok_or_else(|| {
                PlatformError::new("media artwork", "the artwork URI carries no data")
            })?;
            unsafe {
                let ns_b64 = NSString::from_str(base64);
                let data: Allocated<NSData> = msg_send![NSData::class(), alloc];
                let data: Option<Retained<NSData>> = msg_send![
                    data, initWithBase64EncodedString: &*ns_b64,
                    options: NSDataBase64DecodingOptions(0)
                ];
                let data = data.ok_or_else(|| {
                    PlatformError::new("media artwork", "the artwork is not base64")
                })?;
                let image: Allocated<NSImage> = msg_send![NSImage::class(), alloc];
                let image: Option<Retained<NSImage>> = msg_send![image, initWithData: &*data];
                let image = image.ok_or_else(|| {
                    PlatformError::new("media artwork", "the artwork is not an image")
                })?;
                let size = image.size();
                let image_clone = image.clone();
                let handler = block2::RcBlock::new(move |_size: NSSize| -> NonNull<NSImage> {
                    let img: Retained<NSImage> = image_clone.clone();
                    NonNull::new_unchecked(Retained::autorelease_return(img))
                });
                let artwork: Allocated<MPMediaItemArtwork> =
                    msg_send![MPMediaItemArtwork::class(), alloc];
                let artwork: Retained<MPMediaItemArtwork> = msg_send![
                    artwork,
                    initWithBoundsSize: size,
                    requestHandler: &*handler
                ];
                let center = MPNowPlayingInfoCenter::defaultCenter();
                if let Some(existing) = center.nowPlayingInfo() {
                    let info = NSMutableDictionary::dictionaryWithDictionary(&existing);
                    let key = mp_const(c"MPMediaItemPropertyArtwork")?;
                    info.setObject_forKey(&*artwork as &AnyObject, ns_key(&key));
                    center.setNowPlayingInfo(Some(&info));
                }
            }
        }
        PlaybackEventKind::QueueCapsChanged => unsafe {
            let center = MPRemoteCommandCenter::sharedCommandCenter();
            center.nextTrackCommand().setEnabled(ev.can_go_next);
            center.previousTrackCommand().setEnabled(ev.can_go_prev);
        },
        PlaybackEventKind::Started
        | PlaybackEventKind::Paused
        | PlaybackEventKind::TrackLoaded
        | PlaybackEventKind::Finished
        | PlaybackEventKind::Canceled
        | PlaybackEventKind::Error => {
            let p = map_kind_to_phase(ev.kind);
            if p == Phase::Stopped {
                state.metadata = MediaMetadata::default();
                state.position_us = 0;
                unsafe {
                    let center = MPNowPlayingInfoCenter::defaultCenter();
                    center.setNowPlayingInfo(None);
                    let rcc = MPRemoteCommandCenter::sharedCommandCenter();
                    rcc.changePlaybackPositionCommand().setEnabled(false);
                }
            } else {
                unsafe {
                    let rcc = MPRemoteCommandCenter::sharedCommandCenter();
                    rcc.changePlaybackPositionCommand().setEnabled(true);
                }
            }
            unsafe {
                let center = MPNowPlayingInfoCenter::defaultCenter();
                center.setPlaybackState(convert_state(p));
            }
            state.remote.media_remote.set_visibility_for_phase(p);
            if p != Phase::Stopped {
                update_timeline_throttled(state, ev.snapshot.position_us, true)?;
            }
        }
        PlaybackEventKind::PositionChanged => {
            update_timeline_throttled(state, ev.snapshot.position_us, false)?;
        }
        PlaybackEventKind::RateChanged => unsafe {
            state.rate = ev.snapshot.rate;
            let center = MPNowPlayingInfoCenter::defaultCenter();
            if let Some(existing) = center.nowPlayingInfo() {
                let info = NSMutableDictionary::dictionaryWithDictionary(&existing);
                let key = mp_const(c"MPNowPlayingInfoPropertyPlaybackRate")?;
                info.setObject_forKey(&*NSNumber::new_f64(state.rate) as &AnyObject, ns_key(&key));
                center.setNowPlayingInfo(Some(&info));
            }
        },
        PlaybackEventKind::Seeked => {
            update_timeline_throttled(state, ev.snapshot.position_us, true)?;
        }
        _ => {}
    }
    Ok(())
}

fn update_timeline_throttled(
    state: &mut MacosSink,
    position_us: i64,
    force: bool,
) -> Result<(), PlatformError> {
    state.position_us = position_us;
    if !state.throttle.due(Instant::now(), force) {
        return Ok(());
    }
    unsafe {
        let center = MPNowPlayingInfoCenter::defaultCenter();
        let Some(existing) = center.nowPlayingInfo() else {
            return Ok(());
        };
        let info = NSMutableDictionary::dictionaryWithDictionary(&existing);
        let key = mp_const(c"MPNowPlayingInfoPropertyElapsedPlaybackTime")?;
        info.setObject_forKey(
            &*NSNumber::new_f64(position_us as f64 / 1_000_000.0) as &AnyObject,
            ns_key(&key),
        );
        center.setNowPlayingInfo(Some(&info));
    }
    Ok(())
}

fn update_now_playing_info(state: &mut MacosSink) -> Result<(), PlatformError> {
    unsafe {
        let info = NSMutableDictionary::<NSString, AnyObject>::dictionary();
        if !state.metadata.title.is_empty() {
            let k = mp_const(c"MPMediaItemPropertyTitle")?;
            let v = NSString::from_str(&state.metadata.title);
            info.setObject_forKey(&*v as &AnyObject, ns_key(&k));
        }
        if !state.metadata.artist.is_empty() {
            let k = mp_const(c"MPMediaItemPropertyArtist")?;
            let v = NSString::from_str(&state.metadata.artist);
            info.setObject_forKey(&*v as &AnyObject, ns_key(&k));
        }
        if !state.metadata.album.is_empty() {
            let k = mp_const(c"MPMediaItemPropertyAlbumTitle")?;
            let v = NSString::from_str(&state.metadata.album);
            info.setObject_forKey(&*v as &AnyObject, ns_key(&k));
        }
        if state.metadata.duration_us > 0 {
            let k = mp_const(c"MPMediaItemPropertyPlaybackDuration")?;
            let v = NSNumber::new_f64(state.metadata.duration_us as f64 / 1_000_000.0);
            info.setObject_forKey(&*v as &AnyObject, ns_key(&k));
        }
        if state.metadata.track_number > 0 {
            let k = mp_const(c"MPMediaItemPropertyAlbumTrackNumber")?;
            let v = NSNumber::new_i32(state.metadata.track_number);
            info.setObject_forKey(&*v as &AnyObject, ns_key(&k));
        }
        let elapsed_key = mp_const(c"MPNowPlayingInfoPropertyElapsedPlaybackTime")?;
        let elapsed_v = NSNumber::new_f64(state.position_us as f64 / 1_000_000.0);
        info.setObject_forKey(&*elapsed_v as &AnyObject, ns_key(&elapsed_key));
        let rate_key = mp_const(c"MPNowPlayingInfoPropertyPlaybackRate")?;
        let rate_v = NSNumber::new_f64(state.rate);
        info.setObject_forKey(&*rate_v as &AnyObject, ns_key(&rate_key));
        let media_type_key = mp_const(c"MPNowPlayingInfoPropertyMediaType")?;
        let media_type_v: MPNowPlayingInfoMediaType =
            if state.metadata.media_type == PbMediaType::Audio {
                MPNowPlayingInfoMediaType::Audio
            } else {
                MPNowPlayingInfoMediaType::Video
            };
        let media_type_num = NSNumber::new_u64(media_type_v.0 as u64);
        info.setObject_forKey(&*media_type_num as &AnyObject, ns_key(&media_type_key));

        let center = MPNowPlayingInfoCenter::defaultCenter();
        let cast: &NSDictionary<NSString, AnyObject> = &info;
        center.setNowPlayingInfo(Some(cast));
    }
    Ok(())
}
