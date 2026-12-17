//! macOS external message pump.
//!
//! CEF asks for work to be run now or after a delay. A `CFRunLoopSource`
//! services immediate work; a `CFRunLoopTimer` services delayed work; both
//! are installed in the main run loop's common modes.

use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use objc2_core_foundation::{
    CFAbsoluteTimeGetCurrent, CFRetained, CFRunLoop, CFRunLoopSource, CFRunLoopSourceContext,
    CFRunLoopTimer, CFRunLoopTimerContext, kCFRunLoopCommonModes,
};
use parking_lot::Mutex;

use jfn_platform_abi::{DetachError, PlatformError};

use crate::init::CallbackFailures;

// CEF's MessagePumpExternal::Run caps each Run() at 0.01f (10ms). If DoWork
// is still returning is_immediate at that point, Run breaks with the
// WorkDeduplicator state stuck at kDoWorkPending. In that state,
// WorkDeduplicator::OnWorkRequested silently drops subsequent cross-thread
// ScheduleWork calls, so OnScheduleMessagePumpWork stops firing and the
// pump wedges.
//
// The way out: re-enter cef::do_message_loop_work. ThreadController::OnWorkStarted
// unconditionally transitions state to kInDoWork. We detect the wedge by
// measuring wall-clock time. CEF's break condition is strict inequality on
// 10.0ms — anything > 10.0ms means Run was cut short.
const CEF_MAX_TIME_SLICE_MS: f64 = 10.0;

/// The run-loop objects that wake the pump.
struct Hooks {
    source: CFRetained<CFRunLoopSource>,
    timer: CFRetained<CFRunLoopTimer>,
}

// SAFETY: CoreFoundation allows a source to be signalled, a timer to be
// rescheduled and either to be invalidated from any thread, and `Hooks` does
// nothing else with them.
unsafe impl Send for Hooks {}

enum Phase {
    Uninstalled,
    Installed(Hooks),
    ShutDown,
}

#[derive(Default)]
struct Counts {
    scheduled_now: AtomicU64,
    scheduled_later: AtomicU64,
    source_fired: AtomicU64,
    timer_fired: AtomicU64,
    work_runs: AtomicU64,
}

struct Pump {
    phase: Mutex<Phase>,
    /// Whether the source is signalled and its callback has not run yet.
    /// `CFRunLoop` has no public API to read that.
    signalled: AtomicBool,
    counts: Counts,
    failures: CallbackFailures,
}

impl Pump {
    fn is_shut_down(&self) -> bool {
        matches!(*self.phase.lock(), Phase::ShutDown)
    }

    /// Mark the work source signalled and wake the main run loop.
    fn signal(&self) {
        {
            let phase = self.phase.lock();
            let Phase::Installed(hooks) = &*phase else {
                return;
            };
            self.signalled.store(true, Ordering::Release);
            hooks.source.signal();
        }
        match CFRunLoop::main() {
            Some(main) => main.wake_up(),
            None => self
                .failures
                .fail(DetachError::new("CEF message pump", "no main run loop")),
        }
    }

    fn drain(&self, trigger: &str) {
        if self.is_shut_down() {
            if jfn_logging::log_enabled(jfn_logging::Category::Cef, jfn_logging::Level::Debug) {
                jfn_logging::log(
                    jfn_logging::Category::Cef,
                    jfn_logging::Level::Debug,
                    &format!("[PUMP] drain({trigger}) skipped (shutdown)"),
                );
            }
            return;
        }

        self.signalled.store(false, Ordering::Release);
        self.counts.work_runs.fetch_add(1, Ordering::Relaxed);
        let t0 = Instant::now();
        cef::do_message_loop_work();
        let ms = t0.elapsed().as_secs_f64() * 1e3;
        let pending = self.signalled.load(Ordering::Acquire);

        let wedged = ms > CEF_MAX_TIME_SLICE_MS;
        if wedged && !pending {
            self.signal();
        }
    }
}

/// # Safety
/// `info` is the pointer of an `Arc<Pump>` the run-loop object holds.
unsafe extern "C-unwind" fn work_source_perform(info: *mut c_void) {
    let pump = unsafe { &*info.cast_const().cast::<Pump>() };
    pump.counts.source_fired.fetch_add(1, Ordering::Relaxed);
    pump.drain("source");
}

/// # Safety
/// `info` is the pointer of an `Arc<Pump>` the run-loop object holds.
unsafe extern "C-unwind" fn delayed_timer_fire(_timer: *mut CFRunLoopTimer, info: *mut c_void) {
    let pump = unsafe { &*info.cast_const().cast::<Pump>() };
    pump.counts.timer_fired.fetch_add(1, Ordering::Relaxed);
    pump.drain("timer");
}

/// # Safety
/// `info` came from `Arc::into_raw`, and CoreFoundation calls this once for
/// the run-loop object that was given it.
unsafe extern "C-unwind" fn release_pump(info: *const c_void) {
    drop(unsafe { Arc::from_raw(info.cast::<Pump>()) });
}

pub(crate) struct MessagePump(Arc<Pump>);

impl MessagePump {
    pub(crate) fn new(failures: CallbackFailures) -> Self {
        Self(Arc::new(Pump {
            phase: Mutex::new(Phase::Uninstalled),
            signalled: AtomicBool::new(false),
            counts: Counts::default(),
            failures,
        }))
    }

    pub(crate) fn install(&self) -> Result<(), PlatformError> {
        jfn_logging::log(
            jfn_logging::Category::Cef,
            jfn_logging::Level::Info,
            "[PUMP] init: installing CFRunLoopSource + CFRunLoopTimer",
        );

        let main = CFRunLoop::main()
            .ok_or_else(|| PlatformError::new("CEF message pump", "no main run loop"))?;

        let mut source_context = CFRunLoopSourceContext {
            version: 0,
            info: Arc::into_raw(Arc::clone(&self.0))
                .cast_mut()
                .cast::<c_void>(),
            retain: None,
            release: Some(release_pump),
            copyDescription: None,
            equal: None,
            hash: None,
            schedule: None,
            cancel: None,
            perform: Some(work_source_perform),
        };
        // SAFETY: the context is a valid pointer for the duration of the call,
        // and CoreFoundation copies it.
        let source = unsafe { CFRunLoopSource::new(None, 1, &mut source_context) }
            .ok_or_else(|| PlatformError::new("CEF message pump", "no run-loop source"))?;

        let mut timer_context = CFRunLoopTimerContext {
            version: 0,
            info: Arc::into_raw(Arc::clone(&self.0))
                .cast_mut()
                .cast::<c_void>(),
            retain: None,
            release: Some(release_pump),
            copyDescription: None,
        };
        // SAFETY: the callout matches the timer signature, and the context is a
        // valid pointer for the duration of the call, which copies it.
        let timer = unsafe {
            CFRunLoopTimer::new(
                None,
                CFAbsoluteTimeGetCurrent() + 1e10,
                0.0,
                0,
                0,
                Some(delayed_timer_fire),
                &mut timer_context,
            )
        }
        .ok_or_else(|| PlatformError::new("CEF message pump", "no run-loop timer"))?;

        main.add_source(Some(&source), unsafe { kCFRunLoopCommonModes });
        main.add_timer(Some(&timer), unsafe { kCFRunLoopCommonModes });
        *self.0.phase.lock() = Phase::Installed(Hooks { source, timer });
        Ok(())
    }

    pub(crate) fn schedule(&self, delay_ms: i64) {
        let pump = &self.0;
        if pump.is_shut_down() {
            if jfn_logging::log_enabled(jfn_logging::Category::Cef, jfn_logging::Level::Debug) {
                jfn_logging::log(
                    jfn_logging::Category::Cef,
                    jfn_logging::Level::Debug,
                    &format!("[PUMP] on_schedule({delay_ms}) SKIP(shutdown)"),
                );
            }
            return;
        }
        if delay_ms <= 0 {
            pump.counts.scheduled_now.fetch_add(1, Ordering::Relaxed);
            pump.signal();
        } else {
            pump.counts.scheduled_later.fetch_add(1, Ordering::Relaxed);
            if let Phase::Installed(hooks) = &*pump.phase.lock() {
                hooks
                    .timer
                    .set_next_fire_date(CFAbsoluteTimeGetCurrent() + delay_ms as f64 / 1000.0);
            }
        }
    }

    pub(crate) fn shut_down(&self) {
        let counts = &self.0.counts;
        jfn_logging::log(
            jfn_logging::Category::Cef,
            jfn_logging::Level::Info,
            &format!(
                "[PUMP] shutdown: sched_imm={} sched_delayed={} source_fired={} timer_fired={} dmlw_calls={}",
                counts.scheduled_now.load(Ordering::Relaxed),
                counts.scheduled_later.load(Ordering::Relaxed),
                counts.source_fired.load(Ordering::Relaxed),
                counts.timer_fired.load(Ordering::Relaxed),
                counts.work_runs.load(Ordering::Relaxed),
            ),
        );
        let previous = std::mem::replace(&mut *self.0.phase.lock(), Phase::ShutDown);
        if let Phase::Installed(hooks) = previous {
            hooks.timer.invalidate();
            hooks.source.invalidate();
        }
    }
}
