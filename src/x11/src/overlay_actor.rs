//! One content actor per overlay surface: the sole owner of pixel upload.
//!
//! One thread whose body is an async loop on a private current-thread tokio
//! runtime.
//! It holds a [`ContentSurface`] and so CANNOT configure geometry — the
//! geometry thread is the sole structure writer. The resolved paint tier fixes
//! how the actor presents; a frame it cannot present ends the actor.
//!
//! The content surface is attached after the geometry thread creates the
//! window ([`OverlayActor::attach_content`]); a frame that arrives before then
//! stays owed until it has.

use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Instant;

use jfn_gpu_paint::{FrameSize as PhysicalSize, Pixels, PresentFailed, SharedTexture, SurfaceLost};
use jfn_platform_abi::{DetachError, FrameRetry, FrameSource, JfnRect};
use jfn_playback::Shutdown;
use parking_lot::Mutex;
use tokio::sync::Notify;
use x11rb::connection::Connection;
use x11rb::errors::ConnectionError;
use x11rb::protocol::shm::ConnectionExt as _;
use x11rb::protocol::xproto;
use x11rb::rust_connection::RustConnection;

use crate::paint::PaintTier;
use crate::registry::ContentSurface;
use crate::shm::{ShmError, shm_alloc, shm_free};
use crate::x11_state::{PaintServices, ShmBuffer};

#[derive(Debug, thiserror::Error)]
pub enum OverlayError {
    #[error("overlay runtime: {0}")]
    Runtime(#[from] std::io::Error),
    #[error("the input connection has no native handle")]
    ConnectionMissing,
    #[error("overlay surface: {0}")]
    Surface(#[from] SurfaceLost),
    #[error("overlay frame: {0}")]
    Present(#[from] PresentFailed),
    #[error("a shared texture reached an overlay painted from shared memory")]
    SharedFrameOnShm,
    #[error("frame pixels do not cover {width}x{height}")]
    ShortFrame { width: i32, height: i32 },
    #[error("overlay request: {0}")]
    Request(#[from] ConnectionError),
    #[error(transparent)]
    Shm(#[from] ShmError),
}

enum PendingFrame {
    Pixels {
        pixels: Vec<u8>,
        dirty: Vec<JfnRect>,
        width: i32,
        height: i32,
        stride: usize,
    },
    Shared(Box<SharedTexture>),
}

struct OverlayState {
    pending: Option<PendingFrame>,
    /// The producer that owes the pending frame's successor, held so a frame
    /// the swapchain could not take can ask for the one that replaces it.
    source: Option<Arc<dyn FrameSource>>,
    /// Handed over once the geometry thread has created the window.
    content: Option<ContentSurface>,
    /// Desired swapchain target extent (parent-derived); the geometry thread is
    /// the authority for it.
    target_size: (u32, u32),
    shutdown: bool,
}

/// The actor's single coalescing slot: producers mutate the state in place
/// and wake the worker, which is the only waiter.
struct Shared {
    state: Mutex<OverlayState>,
    /// `notify_one` keeps a permit when the worker is not waiting, so a wake
    /// that lands between its predicate check and its wait is not lost.
    wake: Notify,
}

impl Shared {
    /// Run `f` under the lock, then wake the worker.
    fn update(&self, f: impl FnOnce(&mut OverlayState)) {
        f(&mut self.state.lock());
        self.wake.notify_one();
    }

    /// Wait until `ready` holds of the state, then run `take` under the same
    /// lock without releasing it in between.
    async fn wait<R>(
        &self,
        ready: impl Fn(&OverlayState) -> bool,
        take: impl FnOnce(&mut OverlayState) -> R,
    ) -> R {
        loop {
            // Created before the predicate is asked, and a wake with no waiter
            // leaves a permit: an update can land at any point of this loop.
            let woken = self.wake.notified();
            {
                let mut state = self.state.lock();
                if ready(&state) {
                    return take(&mut state);
                }
            }
            woken.await;
        }
    }
}

/// X11 content presenter for one overlay. See the module docs.
pub struct OverlayActor {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<Result<(), OverlayError>>>,
}

impl OverlayActor {
    /// `gpu` is the process's GPU device; the worker builds this overlay's
    /// painter on it.
    pub(crate) fn new(
        gpu: Arc<jfn_gpu_paint::Surfaces>,
        paint: Arc<PaintServices>,
        shutdown: Shutdown,
    ) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            state: Mutex::new(OverlayState {
                pending: None,
                source: None,
                content: None,
                target_size: (1, 1),
                shutdown: false,
            }),
            wake: Notify::new(),
        });
        let worker_shared = Arc::clone(&shared);
        // The runtime is built and dropped on the worker, so no caller's context
        // ever drops it.
        let thread = thread::Builder::new()
            .name("jfn-x11-overlay".into())
            .spawn(move || {
                overlay_thread_body(&worker_shared, &gpu, &paint)
                    .inspect_err(|_| shutdown.request())
            })?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    /// Hand the freshly-created window's content capability to the actor.
    pub(crate) fn attach_content(&self, content: ContentSurface) {
        self.shared.update(|s| s.content = Some(content));
    }

    /// Desired swapchain target extent, set by the geometry thread in lockstep
    /// with the overlay window size.
    pub(crate) fn resize(&self, w: i32, h: i32) {
        if w <= 0 || h <= 0 {
            return;
        }
        self.shared
            .update(|s| s.target_size = (w.cast_unsigned(), h.cast_unsigned()));
    }

    /// `pixels` must cover `width * height` BGRA (the caller checked it).
    pub(crate) fn present_software(
        &self,
        dirty: &[JfnRect],
        pixels: &[u8],
        width: i32,
        height: i32,
        source: Arc<dyn FrameSource>,
    ) {
        let stride = (width as usize).saturating_mul(4);
        self.shared.update(|s| {
            s.pending = Some(PendingFrame::Pixels {
                pixels: pixels.to_vec(),
                dirty: dirty.to_vec(),
                width,
                height,
                stride,
            });
            s.source = Some(source);
        });
    }

    pub(crate) fn present_shared(&self, frame: SharedTexture, source: Arc<dyn FrameSource>) {
        self.shared.update(|s| {
            s.pending = Some(PendingFrame::Shared(Box::new(frame)));
            s.source = Some(source);
        });
    }

    /// Deterministic teardown: signal shutdown and join the worker, which frees
    /// the content GC + SHM segments + GPU resources on its own thread. An
    /// error is the worker's failure or panic.
    pub(crate) fn shutdown(mut self) -> Result<(), DetachError> {
        self.signal_shutdown();
        self.thread.take().map_or(Ok(()), |thread| {
            DetachError::finished("X11 overlay worker", thread.join())
        })
    }

    fn signal_shutdown(&self) {
        self.shared.update(|s| {
            s.shutdown = true;
            s.pending = None;
        });
    }
}

impl Drop for OverlayActor {
    fn drop(&mut self) {
        // Safety net for a dropped-without-shutdown actor.
        self.signal_shutdown();
    }
}

// ===================================================================
// Worker
// ===================================================================

#[derive(Default)]
struct ShmState {
    bufs: [ShmBuffer; 2],
    idx: usize,
}

enum Backend {
    Gpu(Option<Box<jfn_gpu_paint::Surface>>),
    Shm(ShmState),
}

/// What one iteration did with the frame it took.
enum Outcome {
    /// The frame reached the surface's commit stream.
    Committed,
    Deferred(PendingFrame, Option<Instant>),
}

fn overlay_thread_body(
    shared: &Shared,
    gpu: &Arc<jfn_gpu_paint::Surfaces>,
    paint: &PaintServices,
) -> Result<(), OverlayError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;
    let mut backend = match paint.tier {
        PaintTier::Dmabuf | PaintTier::Gpu => Backend::Gpu(None),
        PaintTier::Shm => Backend::Shm(ShmState::default()),
    };
    let presented = runtime.block_on(present_until_shutdown(shared, gpu, paint, &mut backend));
    let released = teardown(backend, &paint.control, shared);
    presented?;
    Ok(released?)
}

async fn present_until_shutdown(
    shared: &Shared,
    gpu: &Arc<jfn_gpu_paint::Surfaces>,
    paint: &PaintServices,
    backend: &mut Backend,
) -> Result<(), OverlayError> {
    let mut retry = FrameRetry::default();

    loop {
        let ready = |s: &OverlayState| s.pending.is_some() || s.shutdown;
        let take = |s: &mut OverlayState| {
            let (win, gc) = s
                .content
                .as_ref()
                .map_or((None, None), |c| (Some(c.window()), Some(c.gc())));
            (
                s.pending.take().zip(s.source.take()),
                win,
                gc,
                s.target_size,
                s.shutdown,
            )
        };
        // The deadline is decisive only once the wait has been polled again:
        // `timeout_at` polls the wait before the timer, so a wake and the
        // deadline landing together still take the state.
        let due = retry.due();
        let taken = match due {
            Some(at) => tokio::time::timeout_at(at.into(), shared.wait(ready, take))
                .await
                .ok(),
            None => Some(shared.wait(ready, take).await),
        };
        // Nothing arrived before the held frame came due: present it against
        // the window the state still names.
        let (frame, content_window, content_gc, target_size, shutdown) =
            taken.unwrap_or_else(|| {
                let s = shared.state.lock();
                let (win, gc) = s
                    .content
                    .as_ref()
                    .map_or((None, None), |c| (Some(c.window()), Some(c.gc())));
                (None, win, gc, s.target_size, s.shutdown)
            });

        if shutdown {
            return Ok(());
        }
        let frame = retry.take(frame);
        let (Some(window), Some(gc)) = (content_window, content_gc) else {
            // The geometry thread has not created the window yet; the frame
            // stays owed until it has.
            if let Some((frame, source)) = frame {
                retry.defer(
                    frame,
                    source,
                    jfn_gpu_paint::Deferred::new(gpu.refresh()).retry_at(),
                );
            }
            continue;
        };
        let Some((frame, source)) = frame else {
            continue;
        };

        match present_frame(backend, gpu, paint, window, gc, target_size, frame)? {
            Outcome::Committed => {}
            Outcome::Deferred(frame, at) => retry.defer(frame, source, at),
        }
    }
}

fn present_frame(
    backend: &mut Backend,
    gpu: &Arc<jfn_gpu_paint::Surfaces>,
    paint: &PaintServices,
    window: xproto::Window,
    gc: xproto::Gcontext,
    target_size: (u32, u32),
    frame: PendingFrame,
) -> Result<Outcome, OverlayError> {
    Ok(match backend {
        Backend::Gpu(painter) => {
            match present_gpu(painter, gpu, paint, window, target_size, &frame)? {
                Gpu::Committed => Outcome::Committed,
                Gpu::Deferred(at) => Outcome::Deferred(frame, at),
            }
        }
        Backend::Shm(state) => {
            present_shm(state, paint, window, gc, frame)?;
            Outcome::Committed
        }
    })
}

/// What the GPU path did with the frame it was shown.
enum Gpu {
    Committed,
    Deferred(Option<Instant>),
}

fn present_gpu(
    painter: &mut Option<Box<jfn_gpu_paint::Surface>>,
    gpu: &Arc<jfn_gpu_paint::Surfaces>,
    paint: &PaintServices,
    window: xproto::Window,
    target_size: (u32, u32),
    frame: &PendingFrame,
) -> Result<Gpu, OverlayError> {
    let painter = if let Some(painter) = painter {
        painter
    } else {
        let target = paint
            .window_target(window)
            .ok_or(OverlayError::ConnectionMissing)?;
        // Seed with the parent-derived target extent so the first configure
        // already matches the window the geometry thread sized.
        let init = PhysicalSize {
            w: target_size.0.max(1).cast_signed(),
            h: target_size.1.max(1).cast_signed(),
        };
        painter.insert(Box::new(gpu.new_surface(target, init)?))
    };
    painter.resize(PhysicalSize {
        w: target_size.0.cast_signed(),
        h: target_size.1.cast_signed(),
    });

    let outcome = match frame {
        PendingFrame::Pixels {
            pixels,
            dirty,
            width,
            height,
            stride,
        } => painter.present_pixels(
            &Pixels {
                size: PhysicalSize {
                    w: *width,
                    h: *height,
                },
                stride: *stride as u32,
                bgra: pixels,
                dirty,
            },
            || {},
        ),
        PendingFrame::Shared(tex) => painter.present_shared(tex, || {}),
    };

    match outcome {
        Ok(_presented) => Ok(Gpu::Committed),
        Err(PresentFailed::Deferred(deferred)) => Ok(Gpu::Deferred(deferred.retry_at())),
        Err(e) => Err(e.into()),
    }
}

fn present_shm(
    state: &mut ShmState,
    paint: &PaintServices,
    window: xproto::Window,
    gc: xproto::Gcontext,
    frame: PendingFrame,
) -> Result<(), OverlayError> {
    let PendingFrame::Pixels {
        pixels,
        dirty,
        width,
        height,
        stride,
    } = frame
    else {
        return Err(OverlayError::SharedFrameOnShm);
    };
    let conn = &*paint.control;
    let buf = &mut state.bufs[state.idx];
    shm_alloc(buf, conn, width, height)?;
    let seg = buf.seg();
    let dst_stride = (width as usize) * 4;
    let dst = buf.pixels_mut();
    for rect in &dirty {
        let Some(JfnRect {
            x: rx,
            y: ry,
            w: rw,
            h: rh,
        }) = rect.clamped(width, height)
        else {
            continue;
        };
        for row in 0..rh {
            let src_off = ((ry + row) as usize) * stride + (rx as usize) * 4;
            let dst_off = ((ry + row) as usize) * dst_stride + (rx as usize) * 4;
            let row_bytes = (rw as usize) * 4;
            let (Some(src), Some(dst_row)) = (
                pixels.get(src_off..src_off + row_bytes),
                dst.get_mut(dst_off..dst_off + row_bytes),
            ) else {
                return Err(OverlayError::ShortFrame { width, height });
            };
            dst_row.copy_from_slice(src);
        }
        conn.shm_put_image(
            window,
            gc,
            width as u16,
            height as u16,
            rx as u16,
            ry as u16,
            rw as u16,
            rh as u16,
            rx as i16,
            ry as i16,
            paint.argb_depth,
            u8::from(xproto::ImageFormat::Z_PIXMAP),
            false,
            seg,
            0,
        )?;
    }
    state.idx ^= 1;
    conn.flush()?;
    Ok(())
}

fn teardown(
    backend: Backend,
    conn: &RustConnection,
    shared: &Shared,
) -> Result<(), ConnectionError> {
    match backend {
        Backend::Gpu(painter) => drop(painter),
        Backend::Shm(mut state) => {
            for buf in &mut state.bufs {
                shm_free(buf, conn)?;
            }
        }
    }
    // Free the content GC on the content connection.
    if let Some(content) = shared.state.lock().content.as_ref() {
        content.free_gc(conn)?;
    }
    conn.flush()
}
