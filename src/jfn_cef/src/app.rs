//! `cef::App` implementation. Owns both browser-process and render-process
//! handlers — CEF re-execs the same binary for child processes, so the same
//! App is constructed in every process and CEF dispatches based on the
//! `--type=` switch.

use crate::cef_object::CefObject;
use cef::*;
use jfn_platform_abi::{LivePlatform, PlatformError};
use jfn_playback::Shutdown;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::ffi::c_int;
use std::string::FromUtf16Error;
use std::sync::Arc;

use crate::cef_bool::{CefBool, Handling, Refused};
use crate::cef_string::userfree_to_string;
use crate::embedded_js;
use crate::injection::{ExtraInfo, ExtraInfoError};
use crate::paint_scheduler::PaintScheduler;
use crate::select_popup::{OptionIndex, SelectPopup, ViewPoint};
use crate::state::PendingSwitch;
use crate::v8_handler::NativeHandlerBuilder;

// `app://` scheme options. Match CEF_SCHEME_OPTION_* from
// include/internal/cef_types.h (verified against CEF 151.3.16):
// STANDARD 1<<0, LOCAL 1<<1, DISPLAY_ISOLATED 1<<2, SECURE 1<<3,
// CORS_ENABLED 1<<4, CSP_BYPASSING 1<<5, FETCH_ENABLED 1<<6.
const SCHEME_OPTION_STANDARD: i32 = 1 << 0;
const SCHEME_OPTION_LOCAL: i32 = 1 << 1;
const SCHEME_OPTION_SECURE: i32 = 1 << 3;
const SCHEME_OPTION_CORS_ENABLED: i32 = 1 << 4;
const SCHEME_OPTION_FETCH_ENABLED: i32 = 1 << 6;

// V8 property attribute. Equivalent to V8_PROPERTY_ATTRIBUTE_READONLY.
fn readonly_attr() -> V8Propertyattribute {
    V8Propertyattribute::from(sys::cef_v8_propertyattribute_t::V8_PROPERTY_ATTRIBUTE_READONLY)
}

const DISABLED_FEATURES: &[&str] = &[
    "PushMessaging",
    "BackgroundSync",
    "SafeBrowsing",
    "Translate",
    "OptimizationHints",
    "MediaRouter",
    "DialMediaRouteProvider",
    "AcceptCHFrame",
    "AutofillServerCommunication",
    "CertificateTransparencyComponentUpdater",
    "SyncNotificationServiceWhenSignedIn",
    "SpellCheck",
    "SpellCheckService",
    "PasswordManager",
    "ImmersiveReadAnything",
];

fn split_features(value: &str) -> impl Iterator<Item = String> + '_ {
    value
        .split(',')
        .map(str::trim)
        .filter(|f| !f.is_empty())
        .map(str::to_string)
}

// ----- App ------------------------------------------------------------------

/// What the render process keeps for its whole life. CEF may ask the app for a
/// render-process handler more than once, and every handler shares this state.
struct RendererState {
    profiles: Mutex<HashMap<BrowserId, Arc<Result<ExtraInfo, ExtraInfoError>>>>,
}

/// CEF's identifier of one browser in this process.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct BrowserId(c_int);

impl From<&mut Browser> for BrowserId {
    fn from(browser: &mut Browser) -> Self {
        Self(browser.identifier())
    }
}

/// The process an app object was made in.
#[derive(Clone)]
pub enum HostProcess {
    Browser {
        platform: LivePlatform,
        shutdown: Shutdown,
        switches: Vec<PendingSwitch>,
    },
    /// Chromium started it and runs it to its end. Nothing in it can reach the
    /// browser process's shutdown.
    Subprocess,
}

#[derive(Clone)]
pub struct JfnApp {
    process: HostProcess,
    renderer: Arc<RendererState>,
}

impl JfnApp {
    pub fn new(process: HostProcess) -> Self {
        Self {
            process,
            renderer: Arc::new(RendererState {
                profiles: Mutex::default(),
            }),
        }
    }

    fn failed(&self, error: PlatformError) {
        match &self.process {
            HostProcess::Browser { shutdown, .. } => shutdown.fail(error),
            // CEF's callback returns nothing, and Chromium may end the process
            // without returning from `CefExecuteProcess`.
            HostProcess::Subprocess => {
                eprintln!("{error}");
                std::process::exit(libc::EXIT_FAILURE);
            }
        }
    }
}

#[derive(Clone)]
pub struct JfnAppBuilder {
    pub(crate) inner: JfnApp,
    pub(crate) cef: CefObject<cef::sys::_cef_app_t, Self>,
}

impl cef::WrapApp for JfnAppBuilder {
    fn wrap_rc(&mut self, object: *mut cef::rc::RcImpl<cef::sys::_cef_app_t, Self>) {
        self.cef = object.into();
    }
}

impl cef::rc::Rc for JfnAppBuilder {
    fn as_base(&self) -> &cef::sys::cef_base_ref_counted_t {
        self.cef.as_base()
    }
}

impl cef::ImplApp for JfnAppBuilder {
    fn on_before_command_line_processing(
        &self,
        process_type: Option<&CefStringUtf16>,
        command_line: Option<&mut CommandLine>,
    ) {
        let Some(cl) = command_line else {
            self.inner.failed(PlatformError::new(
                "Chromium command line",
                "CEF gave none to add to",
            ));
            return;
        };

        // Disable all Google services.
        for sw in [
            "disable-background-networking",
            "disable-client-side-phishing-detection",
            "disable-default-apps",
            "disable-extensions",
            "disable-component-update",
            "disable-sync",
            "disable-translate",
            "disable-domain-reliability",
            "disable-breakpad",
            "disable-notifications",
            "disable-spell-checking",
            "no-pings",
            "bwsi",
        ] {
            cl.append_switch(Some(&CefString::from(sw)));
        }

        for (name, value) in [
            ("google-api-key", ""),
            ("google-default-client-id", ""),
            ("google-default-client-secret", ""),
        ] {
            cl.append_switch_with_value(
                Some(&CefString::from(name)),
                Some(&CefString::from(value)),
            );
        }

        // Chromium keeps only the last `disable-features` occurrence, so
        // every contributor merges into one value appended exactly once:
        // whatever is already on the command line (Chromium forwards the
        // browser's set to subprocesses), the baseline below, and any
        // pending switch.
        let mut disable_features: Vec<String> =
            DISABLED_FEATURES.iter().map(|f| (*f).to_string()).collect();

        let is_browser_process = process_type.and_then(CefString::as_slice).is_none();
        if is_browser_process && let HostProcess::Browser { switches, .. } = &self.inner.process {
            for sw in switches {
                match (sw.name.as_str(), sw.value.as_deref()) {
                    ("disable-features", Some(v)) => {
                        disable_features.extend(split_features(v));
                    }
                    (name, None) => cl.append_switch(Some(&CefString::from(name))),
                    (name, Some(v)) => cl.append_switch_with_value(
                        Some(&CefString::from(name)),
                        Some(&CefString::from(v)),
                    ),
                }
            }
        }

        let key = CefString::from("disable-features");
        if CefBool::from(cl.has_switch(Some(&key))) == CefBool::True {
            match userfree_to_string(&cl.switch_value(Some(&key))) {
                Ok(existing) => disable_features.extend(split_features(&existing)),
                Err(e) => self
                    .inner
                    .failed(PlatformError::new("Chromium command line", e)),
            }
        }
        let mut seen = std::collections::HashSet::new();
        disable_features.retain(|f| seen.insert(f.clone()));
        cl.append_switch_with_value(
            Some(&key),
            Some(&CefString::from(disable_features.join(",").as_str())),
        );
    }

    fn on_register_custom_schemes(&self, registrar: Option<&mut SchemeRegistrar>) {
        let name = CefString::from("app");
        let registered = registrar.ok_or(Refused).and_then(|registrar| {
            CefBool::from(registrar.add_custom_scheme(
                Some(&name),
                SCHEME_OPTION_STANDARD
                    | SCHEME_OPTION_SECURE
                    | SCHEME_OPTION_LOCAL
                    | SCHEME_OPTION_CORS_ENABLED
                    | SCHEME_OPTION_FETCH_ENABLED,
            ))
            .accepted()
        });
        if let Err(e) = registered {
            self.inner.failed(PlatformError::new("app:// scheme", e));
        }
    }

    fn browser_process_handler(&self) -> Option<BrowserProcessHandler> {
        Some(cef::BrowserProcessHandler::new(BphBuilder {
            app: self.inner.clone(),
            cef: CefObject::default(),
        }))
    }

    fn render_process_handler(&self) -> Option<RenderProcessHandler> {
        Some(cef::RenderProcessHandler::new(RphBuilder {
            renderer: Arc::clone(&self.inner.renderer),
            cef: CefObject::default(),
        }))
    }

    fn get_raw(&self) -> *mut cef::sys::_cef_app_t {
        self.cef.raw()
    }
}

// ----- BrowserProcessHandler ------------------------------------------------

#[derive(Clone)]
struct BphBuilder {
    app: JfnApp,
    cef: CefObject<cef::sys::_cef_browser_process_handler_t, Self>,
}

impl cef::WrapBrowserProcessHandler for BphBuilder {
    fn wrap_rc(
        &mut self,
        object: *mut cef::rc::RcImpl<cef::sys::_cef_browser_process_handler_t, Self>,
    ) {
        self.cef = object.into();
    }
}

impl cef::rc::Rc for BphBuilder {
    fn as_base(&self) -> &cef::sys::cef_base_ref_counted_t {
        self.cef.as_base()
    }
}

impl cef::ImplBrowserProcessHandler for BphBuilder {
    fn on_context_initialized(&self) {
        jfn_logging::log(
            jfn_logging::Category::Cef,
            jfn_logging::Level::Info,
            "CEF context initialized",
        );
        if let HostProcess::Browser { shutdown, .. } = &self.app.process
            && let Err(e) = crate::resource::register(shutdown.clone())
        {
            shutdown.fail(PlatformError::new("embedded resources", e));
        }
    }

    fn on_schedule_message_pump_work(&self, delay_ms: i64) {
        if let HostProcess::Browser { platform, .. } = &self.app.process
            && let Some(platform) = platform.lease()
            && let Some(host) = platform.cef_host()
        {
            host.pump_schedule(delay_ms);
        }
    }

    fn get_raw(&self) -> *mut cef::sys::_cef_browser_process_handler_t {
        self.cef.raw()
    }
}

// ----- RenderProcessHandler -------------------------------------------------

#[derive(Clone)]
struct RphBuilder {
    renderer: Arc<RendererState>,
    cef: CefObject<cef::sys::_cef_render_process_handler_t, Self>,
}

impl cef::WrapRenderProcessHandler for RphBuilder {
    fn wrap_rc(
        &mut self,
        object: *mut cef::rc::RcImpl<cef::sys::_cef_render_process_handler_t, Self>,
    ) {
        self.cef = object.into();
    }
}

impl cef::rc::Rc for RphBuilder {
    fn as_base(&self) -> &cef::sys::cef_base_ref_counted_t {
        self.cef.as_base()
    }
}

impl cef::ImplRenderProcessHandler for RphBuilder {
    fn on_browser_created(
        &self,
        browser: Option<&mut Browser>,
        extra_info: Option<&mut DictionaryValue>,
    ) {
        let (Some(browser), Some(extra)) = (browser, extra_info) else {
            return;
        };
        self.renderer
            .profiles
            .lock()
            .insert(browser.into(), Arc::new(ExtraInfo::from_dictionary(extra)));
    }

    fn on_browser_destroyed(&self, browser: Option<&mut Browser>) {
        let Some(browser) = browser else { return };
        self.renderer.profiles.lock().remove(&browser.into());
    }

    fn on_context_created(
        &self,
        browser: Option<&mut Browser>,
        frame: Option<&mut Frame>,
        context: Option<&mut V8Context>,
    ) {
        let (Some(browser), Some(frame), Some(ctx)) = (browser, frame, context) else {
            return;
        };
        // Top-frame only. jmpNative + player shim must not pollute iframes.
        if CefBool::from(frame.is_main()) == CefBool::False {
            return;
        }

        let profile = self.renderer.profiles.lock().get(&browser.into()).cloned();
        let profile = match profile.as_deref() {
            Some(Ok(profile)) => profile,
            Some(Err(e)) => {
                report_failure(frame, &e.to_string());
                return;
            }
            None => {
                report_failure(frame, &ExtraInfoError::Absent.to_string());
                return;
            }
        };

        if let Err(e) = install_native_functions(profile, ctx) {
            report_failure(frame, &e.to_string());
            return;
        }
        PaintScheduler::on_context_created(profile.shared_textures_enabled(), frame);
        if let Err(e) = run_user_scripts(profile, frame) {
            report_failure(frame, &e.to_string());
        }
    }

    fn on_process_message_received(
        &self,
        _browser: Option<&mut Browser>,
        frame: Option<&mut Frame>,
        _source_process: ProcessId,
        message: Option<&mut ProcessMessage>,
    ) -> ::std::os::raw::c_int {
        let (Some(frame), Some(msg)) = (frame, message) else {
            return Handling::Default.into();
        };
        match userfree_to_string(&msg.name()).as_deref() {
            Ok(crate::ipc::PAGE_CALL) => {
                if let Err(e) = call_page(frame, msg) {
                    report_failure(frame, &format!("page call: {e}"));
                }
            }
            Ok("getPopupOptions") => match popup_options_message(frame) {
                Ok(mut message) => frame.send_process_message(
                    ProcessId::from(sys::cef_process_id_t::PID_BROWSER),
                    Some(&mut message),
                ),
                Err(e) => report_failure(frame, &format!("select popup: {e}")),
            },
            Ok(name) => report_failure(frame, &format!("unknown renderer message {name}")),
            Err(e) => report_failure(frame, &format!("renderer message name: {e}")),
        }
        Handling::Handled.into()
    }

    fn get_raw(&self) -> *mut cef::sys::_cef_render_process_handler_t {
        self.cef.raw()
    }
}

#[derive(Debug, thiserror::Error)]
#[error("CEF could not give the page {0}")]
struct NativeFunctionRefused(&'static str);

fn install_native_functions(
    profile: &ExtraInfo,
    context: &V8Context,
) -> Result<(), NativeFunctionRefused> {
    let global = context.global().ok_or(NativeFunctionRefused("jmpNative"))?;
    let mut jmp_native =
        v8_value_create_object(None, None).ok_or(NativeFunctionRefused("jmpNative"))?;
    for function in profile.functions() {
        let cef_name = CefString::from(function.name());
        let mut handler = cef::V8Handler::new(NativeHandlerBuilder {
            cef: CefObject::default(),
        });
        let mut fn_val = v8_value_create_function(Some(&cef_name), Some(&mut handler))
            .ok_or_else(|| NativeFunctionRefused(function.name()))?;
        CefBool::from(jmp_native.set_value_bykey(
            Some(&cef_name),
            Some(&mut fn_val),
            readonly_attr(),
        ))
        .accepted()
        .map_err(|Refused| NativeFunctionRefused(function.name()))?;
    }
    let key = CefString::from("jmpNative");
    CefBool::from(global.set_value_bykey(Some(&key), Some(&mut jmp_native), readonly_attr()))
        .accepted()
        .map_err(|Refused| NativeFunctionRefused("jmpNative"))
}

fn call_page(frame: &Frame, message: &ProcessMessage) -> Result<(), crate::ipc::ArgumentError> {
    let Some(args) = message.argument_list() else {
        return Err(crate::ipc::ArgumentError::Type {
            index: 0,
            expected: "string",
        });
    };
    if args.get_type(0).as_ref() != &sys::cef_value_type_t::VTYPE_STRING {
        return Err(crate::ipc::ArgumentError::Type {
            index: 0,
            expected: "string",
        });
    }
    let Some(context) = frame.v8_context() else {
        return Ok(());
    };
    if CefBool::from(context.enter()) == CefBool::False {
        return Ok(());
    }
    let _exit = ContextExit(&context);
    let name_uf = args.string(0);
    let name = CefString::from(&name_uf);
    let Some(function) = context
        .global()
        .and_then(|global| global.value_bykey(Some(&name)))
        .filter(|function| CefBool::from(function.is_function()) == CefBool::True)
    else {
        return Ok(());
    };
    let count = args.size().saturating_sub(1);
    let mut v8_args = Vec::with_capacity(count);
    for i in 1..=count {
        let Some(val) = args.value(i).and_then(|v| cef_value_to_v8(&v)) else {
            return Err(crate::ipc::ArgumentError::Type {
                index: i,
                expected: "supported page value",
            });
        };
        v8_args.push(Some(val));
    }
    function.execute_function(None, Some(&v8_args));
    Ok(())
}

fn cef_value_to_v8(value: &Value) -> Option<V8Value> {
    match value.get_type().as_ref() {
        sys::cef_value_type_t::VTYPE_BOOL => v8_value_create_bool(value.bool()),
        sys::cef_value_type_t::VTYPE_INT => v8_value_create_int(value.int()),
        sys::cef_value_type_t::VTYPE_DOUBLE => v8_value_create_double(value.double()),
        sys::cef_value_type_t::VTYPE_STRING => {
            v8_value_create_string(Some(&CefString::from(&value.string())))
        }
        sys::cef_value_type_t::VTYPE_NULL => v8_value_create_null(),
        sys::cef_value_type_t::VTYPE_LIST => {
            let list = value.list()?;
            let array = v8_value_create_array(c_int::try_from(list.size()).ok()?)?;
            for i in 0..list.size() {
                let mut item = cef_value_to_v8(&list.value(i)?)?;
                array.set_value_byindex(c_int::try_from(i).ok()?, Some(&mut item));
            }
            Some(array)
        }
        sys::cef_value_type_t::VTYPE_DICTIONARY => {
            let dict = value.dictionary()?;
            let obj = v8_value_create_object(None, None)?;
            let mut keys = CefStringList::new();
            dict.keys(Some(&mut keys));
            let attr = V8Propertyattribute::from(
                sys::cef_v8_propertyattribute_t::V8_PROPERTY_ATTRIBUTE_NONE,
            );
            for key in keys {
                let cef_key = CefString::from(key.as_str());
                let mut item = cef_value_to_v8(&dict.value(Some(&cef_key))?)?;
                obj.set_value_bykey(Some(&cef_key), Some(&mut item), attr);
            }
            Some(obj)
        }
        _ => None,
    }
}

struct ContextExit<'a>(&'a V8Context);

impl Drop for ContextExit<'_> {
    fn drop(&mut self) {
        self.0.exit();
    }
}

/// `HTMLSelectElement.selectedIndex` while no option is selected.
const NO_OPTION_SELECTED: c_int = -1;

#[derive(Debug, thiserror::Error)]
enum PopupOptionsError {
    #[error("the frame has no script context to read")]
    NoContext,
    #[error("the page does not state {0}")]
    Unstated(&'static str),
    #[error(transparent)]
    Text(#[from] FromUtf16Error),
    #[error("CEF could not create the message")]
    Uncreated,
    #[error("the popup options message: {0}")]
    Refused(#[from] Refused),
}

fn property(object: &V8Value, name: &'static str) -> Result<V8Value, PopupOptionsError> {
    object
        .value_bykey(Some(&CefString::from(name)))
        .ok_or(PopupOptionsError::Unstated(name))
}

/// The bottom-left corner of the `<select>`'s box.
fn select_anchor(el: &mut V8Value) -> Result<ViewPoint, PopupOptionsError> {
    let get_rect = property(el, "getBoundingClientRect")?;
    let rect = get_rect
        .execute_function(Some(el), Some(&[]))
        .filter(|rect| CefBool::from(rect.is_object()) == CefBool::True)
        .ok_or(PopupOptionsError::Unstated("the select's box"))?;
    let read = |name: &'static str| {
        let side = property(&rect, name)?;
        if CefBool::from(side.is_double()) == CefBool::False
            && CefBool::from(side.is_int()) == CefBool::False
        {
            return Err(PopupOptionsError::Unstated(name));
        }
        Ok(side.double_value())
    };
    Ok(ViewPoint {
        x: read("left")?.round() as i32,
        y: read("bottom")?.round() as i32,
    })
}

fn read_select_popup(frame: &Frame) -> Result<SelectPopup, PopupOptionsError> {
    let mut out = SelectPopup::default();
    let ctx = frame.v8_context().ok_or(PopupOptionsError::NoContext)?;
    CefBool::from(ctx.enter())
        .accepted()
        .map_err(|Refused| PopupOptionsError::NoContext)?;
    let _drop = ContextExit(&ctx);
    let global = ctx.global().ok_or(PopupOptionsError::NoContext)?;
    let mut el = property(&property(&global, "document")?, "activeElement")?;
    if CefBool::from(el.is_object()) == CefBool::False {
        return Ok(out);
    }
    let tag = property(&el, "tagName")?;
    if CefBool::from(tag.is_string()) == CefBool::False
        || userfree_to_string(&tag.string_value())? != "SELECT"
    {
        return Ok(out);
    }
    out.anchor = Some(select_anchor(&mut el)?);
    let opts = property(&el, "options")?;
    let len = property(&opts, "length")?;
    if CefBool::from(len.is_int()) == CefBool::False {
        return Err(PopupOptionsError::Unstated("length"));
    }
    let read_disabled = |o: &V8Value| {
        let disabled = property(o, "disabled")?;
        Ok::<_, PopupOptionsError>(
            CefBool::from(disabled.is_bool()) == CefBool::True
                && CefBool::from(disabled.bool_value()) == CefBool::True,
        )
    };
    for i in 0..len.int_value() {
        let opt = opts
            .value_byindex(i)
            .filter(|opt| CefBool::from(opt.is_object()) == CefBool::True)
            .ok_or(PopupOptionsError::Unstated("an option"))?;
        let text = property(&opt, "text")?;
        if CefBool::from(text.is_string()) == CefBool::False {
            return Err(PopupOptionsError::Unstated("text"));
        }
        let mut disabled = read_disabled(&opt)?;
        if !disabled {
            let parent = property(&opt, "parentNode")?;
            if CefBool::from(parent.is_object()) == CefBool::True {
                let tag = property(&parent, "tagName")?;
                if CefBool::from(tag.is_string()) == CefBool::True
                    && userfree_to_string(&tag.string_value())? == "OPTGROUP"
                {
                    disabled = read_disabled(&parent)?;
                }
            }
        }
        if !disabled {
            out.selectable.push(OptionIndex::new(i));
        }
        out.labels.push(userfree_to_string(&text.string_value())?);
    }
    let selected = property(&el, "selectedIndex")?;
    if CefBool::from(selected.is_int()) == CefBool::False {
        return Err(PopupOptionsError::Unstated("selectedIndex"));
    }
    out.selected = match selected.int_value() {
        NO_OPTION_SELECTED => None,
        index => Some(OptionIndex::new(index)),
    };
    Ok(out)
}

fn popup_options_message(frame: &Frame) -> Result<ProcessMessage, PopupOptionsError> {
    let popup = read_select_popup(frame)?;
    let message = process_message_create(Some(&CefString::from("popupOptions")))
        .ok_or(PopupOptionsError::Uncreated)?;
    let args = message
        .argument_list()
        .ok_or(PopupOptionsError::Uncreated)?;
    let mut labels = list_value_create().ok_or(PopupOptionsError::Uncreated)?;
    for (i, label) in popup.labels.iter().enumerate() {
        CefBool::from(labels.set_string(i, Some(&CefString::from(label.as_str())))).accepted()?;
    }
    let mut selectable = list_value_create().ok_or(PopupOptionsError::Uncreated)?;
    for (i, index) in popup.selectable.iter().enumerate() {
        CefBool::from(selectable.set_int(i, index.get())).accepted()?;
    }
    CefBool::from(args.set_list(0, Some(&mut labels))).accepted()?;
    CefBool::from(popup.selected.map_or_else(
        || args.set_null(1),
        |selected| args.set_int(1, selected.get()),
    ))
    .accepted()?;
    CefBool::from(args.set_list(2, Some(&mut selectable))).accepted()?;
    CefBool::from(args.set_bool(3, CefBool::from(popup.anchor.is_some()).into())).accepted()?;
    if let Some(ViewPoint { x, y }) = popup.anchor {
        CefBool::from(args.set_int(4, x)).accepted()?;
        CefBool::from(args.set_int(5, y)).accepted()?;
    }
    Ok(message)
}

pub fn report_failure(frame: &Frame, failure: &str) {
    let message = process_message_create(Some(&CefString::from(crate::ipc::RENDERER_FAILED)))
        .filter(|message| {
            message.argument_list().is_some_and(|args| {
                CefBool::from(args.set_string(0, Some(&CefString::from(failure)))) == CefBool::True
            })
        });
    // The message is the renderer's only way to the browser process.
    let Some(mut message) = message else {
        eprintln!("renderer: {failure}; CEF could not create the message that reports it");
        std::process::exit(libc::EXIT_FAILURE);
    };
    frame.send_process_message(
        ProcessId::from(sys::cef_process_id_t::PID_BROWSER),
        Some(&mut message),
    );
}

#[derive(Debug, thiserror::Error)]
#[error("the page scripts have no place for {0}")]
struct NoPlaceholder(&'static str);

fn run_user_scripts(profile: &ExtraInfo, frame: &Frame) -> Result<(), NoPlaceholder> {
    let scripts = profile.scripts();
    if scripts.is_empty() {
        return Ok(());
    }

    let mut code = String::new();
    for (i, script) in scripts.iter().enumerate() {
        if i > 0 {
            code.push('\n');
        }
        code.push_str(embedded_js::get(*script));
    }

    let replace_first = |code: &mut String, ph: &'static str, value: &str| {
        let pos = code.find(ph).ok_or(NoPlaceholder(ph))?;
        code.replace_range(pos..pos + ph.len(), value);
        Ok(())
    };
    replace_first(&mut code, "__SERVER_URL__", profile.server_url())?;
    replace_first(&mut code, "__SETTINGS_JSON__", profile.settings_json())?;
    replace_first(&mut code, "__APP_VERSION__", crate::APP_VERSION)?;
    let decoration_options = profile
        .window_decoration_options()
        .iter()
        .map(|wd| format!("'{}'", wd.as_str()))
        .collect::<Vec<_>>()
        .join(", ");
    replace_first(
        &mut code,
        "__WINDOW_DECORATION_OPTIONS__",
        &format!("[{decoration_options}]"),
    )?;

    replace_first(
        &mut code,
        "__DEVICE_PROFILE_JSON__",
        profile.device_profile_json(),
    )?;

    let window_decorations = profile
        .window_decorations()
        .map_or_else(|| "null".to_string(), |wd| format!("'{wd}'"));
    replace_first(&mut code, "__WINDOW_DECORATIONS__", &window_decorations)?;

    let url_uf = frame.url();
    let url = CefString::from(&url_uf);
    let code_cef = CefString::from(code.as_str());
    frame.execute_java_script(Some(&code_cef), Some(&url), 0);
    Ok(())
}
