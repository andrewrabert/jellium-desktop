use std::os::raw::c_int;
use std::sync::Arc;

use super::{Inner, tasks};
use jfn_platform_abi::PlatformError;
use url::Url;

/// CEF's `ERR_ABORTED`, taken from the generated bindings rather than its
/// value.
const ERR_ABORTED: c_int = cef::sys::cef_errorcode_t::ERR_ABORTED as c_int;

impl Inner {
    pub(crate) fn on_console_message(level: c_int, msg: &str, src: &str, line: c_int) {
        const LOGSEVERITY_VERBOSE: c_int = 1;
        const LOGSEVERITY_INFO: c_int = 2;
        const LOGSEVERITY_WARNING: c_int = 3;
        const LOGSEVERITY_ERROR: c_int = 4;
        const LOGSEVERITY_DEFAULT: c_int = 0;
        let formatted = format!("{msg} ({src}:{line})");
        let lvl = if level >= LOGSEVERITY_ERROR {
            jfn_logging::Level::Error
        } else if level == LOGSEVERITY_WARNING {
            jfn_logging::Level::Warn
        } else if level == LOGSEVERITY_INFO || level == LOGSEVERITY_DEFAULT {
            jfn_logging::Level::Info
        } else {
            let _ = LOGSEVERITY_VERBOSE;
            jfn_logging::Level::Debug
        };
        jfn_logging::log(jfn_logging::Category::Js, lvl, &formatted);
    }

    /// Marks which navigation's document is now producing pixels; a frame of
    /// that document still has to be presented before anything retires.
    /// `url` is absent for a frame that holds no document.
    pub(crate) fn on_load_end(&self, is_main: bool, code: c_int, url: Option<&Url>) {
        let formatted = format!(
            "CefLayer::OnLoadEnd name={} main={} code={} url={}",
            self.name_str(),
            i32::from(is_main),
            code,
            url.map_or("", Url::as_str),
        );
        jfn_logging::log(
            jfn_logging::Category::Cef,
            jfn_logging::Level::Info,
            &formatted,
        );
        if is_main && let Some(url) = url {
            self.note_main_frame_loaded(url);
        }
    }

    pub(crate) fn on_load_error(&self, is_main: bool, code: c_int, text: &str, url: Option<&Url>) {
        let formatted = format!(
            "OnLoadError name={} url={} error={} {}",
            self.name_str(),
            url.map_or("", Url::as_str),
            code,
            text,
        );
        jfn_logging::log(
            jfn_logging::Category::Cef,
            jfn_logging::Level::Error,
            &formatted,
        );
        // An aborted main-frame load is another navigation replacing this one,
        // not a failure.
        if is_main
            && code != ERR_ABORTED
            && let Some(navigation) = url.and_then(|url| self.load_navigation(url))
        {
            self.report_web_event(crate::WebEvent::NavigationFailed(navigation));
        }
    }

    pub(crate) fn try_paste(self: &Arc<Self>) -> bool {
        let p = self.surface().platform();
        if !p.web_paste_reads_clipboard() {
            return false;
        }
        match p.clipboard_read_text_async() {
            Ok(rx) => {
                let inner = Arc::clone(self);
                self.session.rt.spawn(async move {
                    let Some(text) = rx.await.ok().flatten().filter(|t| !t.is_empty()) else {
                        return;
                    };
                    if let Err(e) = tasks::post_paste_js(Arc::clone(&inner), text) {
                        inner
                            .surface()
                            .platform()
                            .failed(PlatformError::new("paste", e));
                    }
                });
            }
            Err(error) => p.failed(error),
        }
        true
    }
}
