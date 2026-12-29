# Project Notes

## Build / Run
All app code is Rust; the cargo workspace lives in `src/` and produces the `jellium-desktop` binary. Everything is driven through `just` — recipes are OS-gated via `[macos]`/`[linux]`/`[windows]` attributes, so the same command works everywhere:
```
just deps      # one-time: CEF download, submodules (macOS and Windows only), macOS brew packages
just build     # build + stage a runnable tree in build/ (+ .app bundle on macOS)
just test      # run the workspace test suite (depends on build)
just run       # run with debug logging → logs to build/run.log
just clean     # remove build/ and dist/, cargo clean
just fmt        # format the workspace (cargo fmt)
just fmt-check  # check formatting without writing
just clippy     # clippy with -D warnings + unwrap/expect/panic denies
just lint       # fmt-check + clippy
just strict-lint # lint + clippy pedantic/nursery
just appimage build # [linux] build AppImage
just flatpak build  # [linux] build Flatpak bundle
just dmg            # [macos] build Apple Disk Image (.dmg)
```
Platform-specific entry points live in `dev/linux/`, `dev/macos/`, `dev/windows/`, imported by the top-level justfile.

## Before Committing
Run `just fmt` and `just lint` before every commit; both must pass clean (lint runs `fmt-check` + `clippy`, and CI rejects unformatted or lint-failing code).

## Constants
Every timing, interval or threshold derives from a value the system reports or
from a value a requirements note records. A plan that is silent on a value the
work needs is a blocker back to planning: stop and ask. Inventing the value and
writing a justification for it is the failure mode, not the mitigation.

## Legacy Patterns
The codebase contains the seven patterns below. Each is debt, not precedent:
its presence in surrounding code does not make another instance acceptable. A
change that adds or extends one is a regression at any scope — a one-line fix
counts the same as a new crate.

1. **Globals in place of ownership.** Callbacks and singletons live in `static` /
   `OnceLock<Mutex<Option<..>>>` slots and `AtomicPtr<()>` function pointers
   (`playback::ffi::COORD`, `exec_js`, `idle_inhibit_sink`,
   `browser_sink`, `lifecycle`). No signature shows who owns or calls them. The
   sound form is a constructed value with one owner, passed through signatures.
2. **The `Platform` god trait.** One leaked `&'static dyn Platform` carries
   dozens of methods and is reached through `unsafe fn get()` under a prose
   safety contract; lease/access types re-create lifetime tracking by hand.
   Every added method or `get()` / `try_get()` call site deepens it. The sound
   form is a narrow trait, injected into the code that needs it.
3. **Side effects and upward dependencies in core crates.** `playback` depends on
   `mpv` and `platform_abi`, calls `jfn_mpv_*` directly, and embeds JS source
   strings; `input` depends on `playback`; `macos` depends on `jfn_cef`. The
   sound form is core logic that takes inputs and returns events/actions, with
   the effect performed by the caller that owns mpv, CEF or the platform. A
   crate dependency pointing from core toward an adapter is this pattern.
4. **Flat structs and bool sets where an enum belongs.** `PlaybackEvent` carries
   `kind` plus fields that are meaningless for most kinds;
   `PlaybackStateMachine` encodes its state as independent bools. Illegal
   combinations compile. The sound form is one enum variant per case with
   exactly its payload. A field valid only for some values of another field is
   this pattern.
5. **C-shaped APIs between Rust crates.** `pub unsafe fn jfn_mpv_*` take
   `*const c_char`; domain types hold `c_int`; free functions carry a C-style
   `jfn_` prefix; modules set `#![allow(non_snake_case)]`. The sound form keeps
   raw pointers and C integer types inside the binding that crosses the C ABI;
   what a Rust caller sees is safe, typed and idiomatically named.
6. **Ceremony over structure.** Concerns each get their own crate, error type or
   lifecycle phase struct; errors nest in generic wrappers; `clippy.toml` bans
   methods one by one where a wrapper type would do; files run to thousands of
   lines. A new crate, error type or wrapper is warranted only when no existing
   one can carry the case, and an oversized file that grows is this pattern.
7. **Many concurrency mechanisms.** `std::mpsc`, crossbeam, the condvar
   `mailbox`, calloop and raw wake fds coexist with tokio. The sound form is
   tokio alone (see Concurrency); a further use of any of the others, or a new
   mechanism, is this pattern.

## Concurrency
tokio is the concurrency mechanism: its runtimes, tasks, channels and timers
carry all same-thread and cross-thread work, asynchronously and without
blocking.

Publish/subscribe is built from two tokio channels. State — a value where only
the latest matters, such as the playback snapshot — travels on `watch`.
Discrete events, each of which must arrive exactly once, travel on one
unbounded `mpsc` per subscriber. `broadcast` is not used: it drops events for
a slow subscriber and its capacity is a constant no requirements note records.

A queued request that owes a reply carries a `tokio::sync::oneshot::Sender`, so
a failed send, early rejection, or dropped queue resolves the waiter
automatically instead of hanging.

Where work runs follows three rules:

1. **Shared by default.** One multi-thread runtime runs every task that has no
   reason to run elsewhere.
2. **An own thread only for a reason.** A component has a private
   current-thread runtime only when it is thread-affine — its objects cannot
   move between threads — or when it blocks.
3. **Blocking never reaches the shared runtime.** A thread that blocks (a GPU
   present, a synchronous FFI call) owns that one resource and nothing else, and
   exchanges messages with the rest of the program over tokio channels.

Components talk through channels in every case, so which runtime a component
runs on is a local property of its spawn site.

A function that waits is `async`, and its callers await it, up to the task
that runs them. `block_on`, `blocking_recv` and `blocking_send` appear in two
places only:

1. The entry of a thread that runs its work on a runtime — one call, for the
   life of the thread. The process's main thread is one such thread.
2. The interop edge of a message loop the project does not choose, where that
   loop's own thread hands a message to tokio or takes one from it.

A blocking wait anywhere else is the legacy form. It holds a thread in order to
wait, and it panics when reached from inside a task, so the code that calls it
cannot itself become a task.

Message loops the project does not choose — CEF, Win32, AppKit, mpv's event
queue — keep running as they are. Each has an interop layer that carries
messages between that loop and tokio; code on either side of the layer sees
only its own mechanism. A blocking thread under rule 3 is the same shape.

tokio is the only crate for this in code the project owns. The Wayland and X11
loops are the project's own: each keeps its own thread and runs there as tokio
tasks on a private current-thread runtime, and calloop is legacy. Other
executors, such as `pollster`, are legacy likewise.

## Architecture
- **CEF** (Chromium Embedded Framework) — hosts jellyfin-web as an embedded browser; handles JS-to-Rust IPC for player control commands and renders the UI as an overlay texture above the video layer. Multi-process: browser process (main app, owns CefBrowser), renderer process (V8/Blink), GPU process. IPC via `CefProcessMessage`. Bindings via `cef-dll-sys`; project glue lives in `src/jfn_cef`.
- **mpv** (fork in `third_party/mpv`, macOS and Windows only) — video playback; the desktop client injects native shims to override browser media playback. mpv owns its own window + GPU; libmpv is used only for the control plane (properties/commands/events).
- Wayland subsurface for video layer (Linux). Platform crates: `src/macos`, `src/windows`, plus Wayland/X11 paths under `src/`.

## mpv Integration
- **Never call sync mpv API (`mpv_get_property`, etc.) from event callbacks** - causes deadlock during video init. Use property observation or async variants instead.

## mpv Event Flow
mpv is the authoritative source of playback state. All state (position, speed, pause, seeking, etc.) flows from mpv property observations outward to the JS UI and OS media sessions. The JS UI and MPRIS/macOS media sessions are consumers — they never determine playback state, they only reflect what mpv reports. This means things like rate changes, seek completion, and position updates come from mpv, not from JS round-trips or manual bookkeeping.
