//! jellyfin-web's business logic.
//!
//! Routes the ~20 jellyfin-web IPC names to mpv, settings, theme color, and the
//! playback coordinator. The state it keeps across those names is owned by the
//! web overlay whose handlers it installs.

use cef::{ImplListValue, ListValue};
use parking_lot::Mutex;
use serde::Deserialize;
use std::sync::Arc;
use tokio::sync::watch;

use crate::business_common::{SettingValueError, apply_setting_value};
use crate::client::Inner;
use crate::ipc::{
    ArgumentError, BrowserMessage, list_bool, list_double, list_int, list_string, list_u64,
};
use crate::web_playback::PageLoads;
use jfn_color::{MalformedColor, Rgb};
use jfn_config::CurrentSettings;
use jfn_mpv::api::{AudioSelection, TRACK_DISABLE, TrackSelection};
use jfn_paths::Directories;
use jfn_platform_abi::{PlatformError, PlatformLease};
use jfn_playback::{CoordinatorHandle, Input, MediaMetadata, MediaType};

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct JellyfinItem {
    id: Option<String>,
    name: Option<String>,
    series_name: Option<String>,
    artists: Option<Vec<String>>,
    season_name: Option<String>,
    album: Option<String>,
    index_number: Option<i32>,
    run_time_ticks: Option<f64>,
    r#type: Option<String>,
}

#[derive(Debug, thiserror::Error)]
enum WebMessageError {
    #[error("not a message this app takes")]
    Unknown,
    #[error("sent without arguments")]
    NoArguments,
    #[error(transparent)]
    Argument(#[from] ArgumentError),
    #[error("media metadata: {0}")]
    Metadata(#[from] serde_json::Error),
    #[error("theme color: {0}")]
    ThemeColor(#[from] MalformedColor),
    #[error(transparent)]
    Setting(#[from] SettingValueError),
    #[error(transparent)]
    Save(#[from] jfn_config::SettingsError),
    #[error("mpv: {0}")]
    Mpv(#[from] jfn_mpv::Error),
    #[error(transparent)]
    Platform(#[from] PlatformError),
}

#[derive(Debug, thiserror::Error)]
#[error("{name}: {source}")]
struct FailedWebMessage {
    name: String,
    source: WebMessageError,
}

struct WebMessages {
    platform: PlatformLease,
    open_client_settings: Arc<dyn Fn() + Send + Sync>,
    page_color: watch::Sender<Rgb>,
    playback: CoordinatorHandle,
    settings: CurrentSettings,
    directories: Directories,
    page_loads: Arc<Mutex<PageLoads>>,
    fullscreen_before_osd: Mutex<bool>,
}

pub(crate) fn install(
    client: &Arc<Inner>,
    application_menu: crate::ApplicationMenu,
    open_client_settings: Arc<dyn Fn() + Send + Sync>,
    page_color: watch::Sender<Rgb>,
    playback: CoordinatorHandle,
    settings: CurrentSettings,
    directories: Directories,
) {
    let input = Arc::clone(client.input());
    client.set_created_callback(Some(Arc::new(move || {
        // The router owns this browser's CEF focus: it is live here, and a
        // focus published before it existed reached nothing.
        input.web_became_live();
    })));

    let messages = WebMessages {
        platform: client.surface().platform().clone(),
        open_client_settings,
        page_color,
        playback,
        settings,
        directories,
        page_loads: Arc::clone(client.page_loads()),
        fullscreen_before_osd: Mutex::new(false),
    };
    client.set_message_handler(Some(Box::new(move |message| {
        if let Err(source) = messages.handle(&message) {
            messages.platform.failed(PlatformError::new(
                "jellyfin-web message",
                FailedWebMessage {
                    name: message.name().to_owned(),
                    source,
                },
            ));
        }
    })));

    client.set_context_menu_builder(Some(crate::app_menu::build_closure(application_menu.items)));
    let on_selected = application_menu.on_selected;
    client.set_context_menu_dispatcher(Some(Box::new(move |id| on_selected(id))));
}

fn parse_metadata_json(json: &str) -> Result<MediaMetadata, serde_json::Error> {
    let item: JellyfinItem = serde_json::from_str(json)?;
    Ok(MediaMetadata {
        id: item.id.unwrap_or_default(),
        title: item.name.unwrap_or_default(),
        artist: item
            .series_name
            .filter(|series| !series.is_empty())
            .or_else(|| item.artists.into_iter().flatten().next())
            .unwrap_or_default(),
        album: item
            .season_name
            .filter(|season| !season.is_empty())
            .or(item.album)
            .unwrap_or_default(),
        track_number: item.index_number.unwrap_or_default(),
        duration_us: item.run_time_ticks.unwrap_or_default() as i64 / 10,
        art_url: String::new(),
        art_data_uri: String::new(),
        media_type: match item.r#type.as_deref() {
            Some("Audio") => MediaType::Audio,
            Some("Movie" | "Episode" | "Video" | "MusicVideo") => MediaType::Video,
            _ => MediaType::Unknown,
        },
    })
}

fn report_metadata(playback: &CoordinatorHandle, metadata: MediaMetadata) {
    playback
        .chrome()
        .set_video_active(metadata.media_type == MediaType::Video);
    playback.enqueue(Input::Metadata(metadata));
}

fn handle_player_load(
    args: &ListValue,
    playback: &CoordinatorHandle,
    page_loads: &Mutex<PageLoads>,
) -> Result<(), WebMessageError> {
    let url = list_string(args, 0)?;
    let start_ms = list_int(args, 1)?;
    let video = i64::from(list_int(args, 2)?);
    let audio_track = i64::from(list_int(args, 3)?);
    let subtitle = i64::from(list_int(args, 4)?);
    let metadata = parse_metadata_json(&list_string(args, 5)?)?;
    let external_audio_url = Some(list_string(args, 6)?).filter(|url| !url.is_empty());
    let external_sub_url = Some(list_string(args, 7)?).filter(|url| !url.is_empty());
    let is_infinite_stream = list_bool(args, 8)?;
    let page_load_id = list_u64(args, 9)?;
    let load_id = page_loads.lock().register(page_load_id);
    jfn_logging::log(
        jfn_logging::Category::Cef,
        jfn_logging::Level::Info,
        &format!(
            "playerLoad: load={load_id} page_load={page_load_id} video={video} audio={audio_track} sub={subtitle} \
             start={start_ms}ms infinite={is_infinite_stream} \
             extAudio={} extSub={} url={url}",
            external_audio_url.as_deref().unwrap_or_default(),
            external_sub_url.as_deref().unwrap_or_default(),
        ),
    );

    let audio =
        if is_infinite_stream && audio_track == TRACK_DISABLE && external_audio_url.is_none() {
            AudioSelection::Demuxer
        } else {
            AudioSelection::Track(audio_track)
        };

    let mpv = playback.player().mpv()?;

    // Atomic pre-load posts so MPRIS/JS see start position before
    // mpv has opened the file.
    playback.enqueue(Input::LoadStarting {
        load_id: Some(load_id),
        item_id: metadata.id.clone(),
        tracks: TrackSelection {
            video,
            audio,
            subtitle,
            external_audio_url,
            external_sub_url,
        },
    });
    playback.enqueue(Input::Position(i64::from(start_ms) * 1000));
    report_metadata(playback, metadata);

    Ok(mpv.load_file(&url, f64::from(start_ms) / 1000.0, audio, load_id)?)
}

fn with_args(
    args: Option<&ListValue>,
    f: impl FnOnce(&ListValue) -> Result<(), WebMessageError>,
) -> Result<(), WebMessageError> {
    f(args.ok_or(WebMessageError::NoArguments)?)
}

impl WebMessages {
    fn handle(&self, message: &BrowserMessage) -> Result<(), WebMessageError> {
        let playback = &self.playback;
        let args = message.args();

        if message.name() == "openClientSettings" {
            (self.open_client_settings)();
            return Ok(());
        }

        match message.name() {
            "toggleFullscreen" => {
                self.platform.toggle_fullscreen()?;
                Ok(())
            }
            "saveServerUrl" => with_args(args, |a| {
                let server_url = list_string(a, 0)?;
                Ok(self
                    .settings
                    .change(|settings| settings.set_server_url(&server_url))?)
            }),
            "setSettingValue" => with_args(args, |a| {
                let section = list_string(a, 0)?;
                let key = list_string(a, 1)?;
                let value = match a.get_type(2).as_ref() {
                    cef::sys::cef_value_type_t::VTYPE_NULL
                    | cef::sys::cef_value_type_t::VTYPE_INVALID => None,
                    _ => Some(list_string(a, 2)?),
                };
                Ok(apply_setting_value(
                    &section,
                    &key,
                    value.as_deref(),
                    &self.settings,
                )?)
            }),
            "themeColor" => with_args(args, |a| {
                let color = list_string(a, 0)?;
                jfn_logging::log(
                    jfn_logging::Category::Cef,
                    jfn_logging::Level::Debug,
                    &format!("themeColor IPC: {color}"),
                );
                self.page_color.send_replace(Rgb::from_css(&color)?);
                Ok(())
            }),
            "setOsdVisible" => with_args(args, |a| {
                playback.chrome().set_osd_visible(list_bool(a, 0)?);
                Ok(())
            }),
            "notifyMetadata" => with_args(args, |a| {
                report_metadata(playback, parse_metadata_json(&list_string(a, 0)?)?);
                Ok(())
            }),
            "notifyArtwork" => with_args(args, |a| {
                playback.enqueue(Input::Artwork(list_string(a, 0)?));
                Ok(())
            }),
            "notifyQueueChange" => with_args(args, |a| {
                playback.enqueue(Input::QueueCaps {
                    can_go_next: list_bool(a, 0)?,
                    can_go_prev: list_bool(a, 1)?,
                });
                Ok(())
            }),
            "notifyPlaybackState" | "notifyPosition" | "notifyRateChange" => {
                // mpv is the authoritative source via coordinator; ignore JS hint.
                Ok(())
            }
            "notifySeek" => with_args(args, |a| {
                playback.enqueue(Input::Seeked(i64::from(list_int(a, 0)?) * 1000));
                Ok(())
            }),
            "appExit" => {
                playback.shutdown().request();
                Ok(())
            }
            "openConfigDir" => {
                jfn_logging::log(
                    jfn_logging::Category::Cef,
                    jfn_logging::Level::Info,
                    "Opening mpv home directory",
                );
                let mpv_home = self
                    .directories
                    .mpv_home()
                    .map_err(|e| PlatformError::new("mpv config directory", e))?;
                self.platform.open_path(&mpv_home)?;
                Ok(())
            }
            name => self.handle_player_command(name, args),
        }
    }

    fn handle_player_command(
        &self,
        name: &str,
        args: Option<&ListValue>,
    ) -> Result<(), WebMessageError> {
        let playback = &self.playback;
        let player = playback.player();
        match name {
            "playerLoad" => with_args(args, |a| handle_player_load(a, playback, &self.page_loads)),
            "playerStop" => Ok(player.mpv()?.stop()?),
            "playerPause" => Ok(player.mpv()?.pause()?),
            "playerPlay" => Ok(player.mpv()?.play()?),
            "playerSeek" => with_args(args, |a| {
                Ok(player
                    .mpv()?
                    .seek_absolute(f64::from(list_int(a, 0)?) / 1000.0)?)
            }),
            "playerSetVolume" => with_args(args, |a| {
                Ok(player.mpv()?.set_volume(f64::from(list_int(a, 0)?))?)
            }),
            "playerSetMuted" => {
                with_args(args, |a| Ok(player.mpv()?.set_muted(list_bool(a, 0)?)?))
            }
            "playerSetSpeed" => with_args(args, |a| {
                Ok(player
                    .mpv()?
                    .set_speed(f64::from(list_int(a, 0)?) / 1000.0)?)
            }),
            "playerSetSubtitle" => with_args(args, |a| {
                let id = i64::from(list_int(a, 0)?);
                jfn_logging::log(
                    jfn_logging::Category::Cef,
                    jfn_logging::Level::Info,
                    &format!("playerSetSubtitle: {id}"),
                );
                Ok(player.mpv()?.set_subtitle_track(id)?)
            }),
            "playerAddSubtitle" => with_args(args, |a| {
                let url = list_string(a, 0)?;
                jfn_logging::log(
                    jfn_logging::Category::Cef,
                    jfn_logging::Level::Info,
                    &format!("playerAddSubtitle: {url}"),
                );
                Ok(player.mpv()?.sub_add(&url)?)
            }),
            "playerSetAudio" => with_args(args, |a| {
                Ok(player.mpv()?.set_audio_track(i64::from(list_int(a, 0)?))?)
            }),
            "playerAddAudio" => with_args(args, |a| {
                let url = list_string(a, 0)?;
                jfn_logging::log(
                    jfn_logging::Category::Cef,
                    jfn_logging::Level::Info,
                    &format!("playerAddAudio: {url}"),
                );
                Ok(player.mpv()?.audio_add(&url)?)
            }),
            "playerSetAudioDelay" => with_args(args, |a| {
                Ok(player.mpv()?.set_audio_delay(list_double(a, 0)?)?)
            }),
            "playerSetSubtitleDelay" => with_args(args, |a| {
                Ok(player.mpv()?.set_subtitle_delay(list_double(a, 0)?)?)
            }),
            "playerSetAspectMode" => with_args(args, |a| {
                Ok(player.mpv()?.set_aspect_mode(&list_string(a, 0)?)?)
            }),
            "playerOsdActive" => with_args(args, |a| {
                let active = list_bool(a, 0)?;
                if active {
                    *self.fullscreen_before_osd.lock() = playback.fullscreen();
                    return Ok(());
                }
                let was_fullscreen = *self.fullscreen_before_osd.lock();
                if !was_fullscreen {
                    self.platform.set_fullscreen(false)?;
                }
                Ok(())
            }),
            _ => Err(WebMessageError::Unknown),
        }
    }
}
