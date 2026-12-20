//! Test whether the GPU stack can import a GBM-allocated dmabuf as an EGL
//! image and bind it to a GL texture.
//!
//! Run once during platform init to decide
//! whether CEF's shared-texture path will work.
//!
//! On X11 the import is not the whole answer: under `--ozone-platform=x11`
//! CEF's producer paints nothing on NVIDIA's proprietary driver, though the
//! driver imports the test buffer, so an NVIDIA X11 display answers no.
//!
//! libEGL, libX11, and libgbm are all dlopened so the binary keeps no link
//! dependency on them (the X11 case only fires when CEF runs under
//! `--ozone-platform=x11` over `XWayland`).

use crate::egl;
use drm_fourcc::{DrmFourcc, DrmModifier};
use libloading::Library;
use nix::errno::Errno;
use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use std::ffi::{c_int, c_uint, c_void};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::ptr;

// GL is two constants and five entry points reached through
// `eglGetProcAddress`; `glow` needs a loader context to give anything back.
const GL_TEXTURE_2D: c_uint = 0x0DE1;
const GL_NO_ERROR: c_uint = 0;
// gbm.h: `GBM_BO_USE_RENDERING = (1 << 2)`. `1 << 1` is `GBM_BO_USE_CURSOR`,
// which NVIDIA allocates LINEAR, a layout it imports only as an external image.
const GBM_BO_USE_RENDERING: u32 = 1 << 2;

const DMA_BUF_IMPORT: &str = "EGL_EXT_image_dma_buf_import";
const DMA_BUF_IMPORT_MODIFIERS: &str = "EGL_EXT_image_dma_buf_import_modifiers";
const SURFACELESS_CONTEXT: &str = "EGL_KHR_surfaceless_context";

const EGL_LINUX_DMA_BUF_EXT: egl::Enum = 0x3270;
const EGL_LINUX_DRM_FOURCC_EXT: egl::Int = 0x3271;
const EGL_DMA_BUF_PLANE0_FD_EXT: egl::Int = 0x3272;
const EGL_DMA_BUF_PLANE0_OFFSET_EXT: egl::Int = 0x3273;
const EGL_DMA_BUF_PLANE0_PITCH_EXT: egl::Int = 0x3274;
const EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT: egl::Int = 0x3443;
const EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT: egl::Int = 0x3444;

type GbmDevice = c_void;
type GbmBo = c_void;

type FnGbmCreateDevice = unsafe extern "C" fn(c_int) -> *mut GbmDevice;
type FnGbmDeviceDestroy = unsafe extern "C" fn(*mut GbmDevice);
type FnGbmBoCreate = unsafe extern "C" fn(*mut GbmDevice, u32, u32, u32, u32) -> *mut GbmBo;
type FnGbmBoDestroy = unsafe extern "C" fn(*mut GbmBo);
type FnGbmBoGetFd = unsafe extern "C" fn(*mut GbmBo) -> c_int;
type FnGbmBoGetStride = unsafe extern "C" fn(*mut GbmBo) -> u32;
type FnGbmBoGetModifier = unsafe extern "C" fn(*mut GbmBo) -> u64;
type FnGbmBoGetPlaneCount = unsafe extern "C" fn(*mut GbmBo) -> c_int;

type FnGlGenTextures = unsafe extern "C" fn(c_int, *mut c_uint);
type FnGlBindTexture = unsafe extern "C" fn(c_uint, c_uint);
type FnGlDeleteTextures = unsafe extern "C" fn(c_int, *const c_uint);
type FnGlGetError = unsafe extern "C" fn() -> c_uint;
type FnGlEglImageTargetTexture2DOes = unsafe extern "C" fn(c_uint, *mut c_void);

type FnEglCreateImageKhr = unsafe extern "C" fn(
    egl::EGLDisplay,
    *mut c_void,
    egl::Enum,
    *mut c_void,
    *const egl::Int,
) -> *mut c_void;
type FnEglDestroyImageKhr = unsafe extern "C" fn(egl::EGLDisplay, *mut c_void) -> c_uint;

/// Whether a GBM-allocated ARGB8888 dmabuf can be imported as an EGL
/// image and bound to a GL texture on the EGL display CEF will use.
///
/// The
/// `ozone_platform` selects which display type to test (`"wayland"` uses the
/// passed `wayland_egl_dpy`; anything else opens an `XWayland` display).
///
/// A display that advertises no dmabuf import, offers no config to test with or
/// names no DRM render node answers no, as does one that refuses the image or
/// binds it to no `GL_TEXTURE_2D`, and an X11 display on NVIDIA.
///
/// `wayland_egl_dpy` may be NULL when `ozone_platform != "wayland"`.
///
/// # Errors
/// The operation that failed before the question could be answered.
///
/// # Safety
/// `wayland_egl_dpy` must be a live `EGLDisplay` when
/// `ozone_platform == "wayland"`.
pub unsafe fn jfn_wl_dmabuf_probe(
    ozone: &str,
    wayland_egl_dpy: *mut c_void,
) -> Result<bool, String> {
    let egl = egl::load()?;

    // The X11 case owns its connection and the EGL display on it; closing
    // this terminates the display and closes the connection.
    let x11;
    let display = if ozone == "wayland" {
        tracing::info!("dmabuf probe: testing on Wayland EGL display");
        x11 = None;
        // SAFETY: the caller guarantees a live EGL display for the Wayland
        // case.
        unsafe { egl::Display::from_ptr(wayland_egl_dpy) }
    } else {
        let opened = egl::X11Display::open(&egl)?;
        let (major, minor) = opened.version();
        tracing::info!(
            "dmabuf probe: testing on X11 EGL display ({}.{})",
            major,
            minor
        );
        let display = opened.display();
        x11 = Some(opened);
        display
    };

    let result = (|| -> Result<bool, String> {
        let extensions = egl
            .query_string(Some(display), khronos_egl::EXTENSIONS)
            .map_err(|e| format!("eglQueryString failed: {e}"))?
            .to_str()
            .map_err(|e| format!("EGL extension list: {e}"))?;
        let advertised = |name: &str| extensions.split_ascii_whitespace().any(|e| e == name);
        if x11.is_some() && is_nvidia(&egl, display)? {
            tracing::info!("dmabuf probe: CEF's X11 producer paints nothing on NVIDIA");
            return Ok(false);
        }
        if !advertised(DMA_BUF_IMPORT) {
            tracing::info!("dmabuf probe: {DMA_BUF_IMPORT} is not advertised");
            return Ok(false);
        }

        egl.bind_api(khronos_egl::OPENGL_ES_API)
            .map_err(|e| format!("eglBindAPI failed: {e}"))?;

        let cfg_attrs = [
            khronos_egl::RENDERABLE_TYPE,
            khronos_egl::OPENGL_ES2_BIT,
            khronos_egl::SURFACE_TYPE,
            khronos_egl::PBUFFER_BIT,
            khronos_egl::NONE,
        ];
        let Some(config) = egl
            .choose_first_config(display, &cfg_attrs)
            .map_err(|e| format!("eglChooseConfig failed: {e}"))?
        else {
            tracing::info!("dmabuf probe: no suitable EGL config");
            return Ok(false);
        };

        let ctx_attrs = [khronos_egl::CONTEXT_CLIENT_VERSION, 2, khronos_egl::NONE];
        let ctx = egl
            .create_context(display, config, None, &ctx_attrs)
            .map_err(|e| format!("can't create GLES context: {e}"))?;

        let pb_attrs = [
            khronos_egl::WIDTH,
            1,
            khronos_egl::HEIGHT,
            1,
            khronos_egl::NONE,
        ];
        let pbuf = if advertised(SURFACELESS_CONTEXT) {
            None
        } else {
            Some(
                egl.create_pbuffer_surface(display, config, &pb_attrs)
                    .map_err(|e| format!("eglCreatePbufferSurface failed: {e}"))?,
            )
        };

        egl.make_current(display, pbuf, pbuf, Some(ctx))
            .map_err(|e| format!("eglMakeCurrent failed: {e}"))?;

        let gl_result = run_gl_test(&egl, display, advertised(DMA_BUF_IMPORT_MODIFIERS));

        let uncurrent = egl
            .make_current(display, None, None, None)
            .map_err(|e| format!("releasing the context failed: {e}"));
        let surface = pbuf.map_or(Ok(()), |pbuf| {
            egl.destroy_surface(display, pbuf)
                .map_err(|e| format!("eglDestroySurface failed: {e}"))
        });
        let context = egl
            .destroy_context(display, ctx)
            .map_err(|e| format!("eglDestroyContext failed: {e}"));

        let importable = gl_result?;
        uncurrent.and(surface).and(context)?;
        Ok(importable)
    })();

    let closed = x11.map_or(Ok(()), egl::X11Display::close);
    let importable = result?;
    closed?;
    if importable {
        tracing::info!("dmabuf probe: GBM -> EGL -> GL import OK");
    } else {
        tracing::info!("dmabuf probe: CEF shared textures are unavailable");
    }
    Ok(importable)
}

/// Whether `display` is driven by NVIDIA's proprietary EGL, which names its
/// vendor "NVIDIA" (Mesa, nouveau included, names "Mesa Project").
fn is_nvidia(egl: &egl::Egl, display: egl::Display) -> Result<bool, String> {
    let vendor = egl
        .query_string(Some(display), khronos_egl::VENDOR)
        .map_err(|e| format!("eglQueryString(EGL_VENDOR) failed: {e}"))?;
    Ok(vendor.to_bytes() == b"NVIDIA")
}

/// `import_modifiers`: the display takes a modifier with a dmabuf import, so
/// the test buffer is imported with the layout GBM gave it, as CEF imports its
/// own buffers.
fn run_gl_test(
    egl: &egl::Egl,
    display: egl::Display,
    import_modifiers: bool,
) -> Result<bool, String> {
    let gen_tex = get_gl::<FnGlGenTextures>(egl, "glGenTextures")?;
    let bind_tex = get_gl::<FnGlBindTexture>(egl, "glBindTexture")?;
    let del_tex = get_gl::<FnGlDeleteTextures>(egl, "glDeleteTextures")?;
    let get_err = get_gl::<FnGlGetError>(egl, "glGetError")?;
    let img_target = get_gl::<FnGlEglImageTargetTexture2DOes>(egl, "glEGLImageTargetTexture2DOES")?;
    let create_image = get_gl::<FnEglCreateImageKhr>(egl, "eglCreateImageKHR")?;
    let destroy_image = get_gl::<FnEglDestroyImageKhr>(egl, "eglDestroyImageKHR")?;

    let gbm_lib =
        unsafe { Library::new("libgbm.so.1") }.map_err(|e| format!("libgbm not available: {e}"))?;
    let gbm = GbmFns::load(&gbm_lib).map_err(|e| format!("libgbm lacks a symbol: {e}"))?;

    let render_node = match find_drm_node(egl, display)? {
        Some(fd) => Some(fd),
        None => open_legacy_node()?,
    };
    let Some(drm_fd) = render_node else {
        tracing::info!("dmabuf probe: no DRM render node");
        return Ok(false);
    };

    let device = unsafe { (gbm.create_device)(drm_fd.as_raw_fd()) };
    if device.is_null() {
        return Err("gbm_create_device failed".into());
    }

    let bo = unsafe {
        (gbm.bo_create)(
            device,
            64,
            64,
            DrmFourcc::Argb8888 as u32,
            GBM_BO_USE_RENDERING,
        )
    };
    if bo.is_null() {
        unsafe { (gbm.device_destroy)(device) };
        return Err("gbm_bo_create ARGB8888 failed".into());
    }

    let raw_dmabuf_fd = unsafe { (gbm.bo_get_fd)(bo) };
    let dmabuf_fd = (raw_dmabuf_fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(raw_dmabuf_fd) });
    let stride = unsafe { (gbm.bo_get_stride)(bo) };
    // Imported without its modifier, a buffer in a vendor tiled layout is taken
    // as an implicit layout: NVIDIA then admits it only as an external image and
    // GL_TEXTURE_2D refuses it, while the same buffer imported with its modifier
    // binds, as CEF's do. The import names plane 0 alone, so a layout with more
    // planes (Mesa's compressed ones) is imported implicitly, as before.
    let modifier = unsafe { (gbm.bo_get_modifier)(bo) };
    let planes = unsafe { (gbm.bo_get_plane_count)(bo) };
    let explicit_modifier =
        (import_modifiers && planes == 1 && modifier != u64::from(DrmModifier::Invalid))
            .then_some(modifier);

    let result = dmabuf_fd.as_ref().map_or_else(
        || Err("gbm_bo_get_fd failed".to_string()),
        |dmabuf_fd| {
            let img_attrs = import_attrs(dmabuf_fd.as_raw_fd(), stride, explicit_modifier)?;
            let image = unsafe {
                create_image(
                    display.as_ptr(),
                    ptr::null_mut(),
                    EGL_LINUX_DMA_BUF_EXT,
                    ptr::null_mut(),
                    img_attrs.as_ptr(),
                )
            };
            if image.is_null() {
                tracing::info!(
                    "dmabuf probe: eglCreateImageKHR refused the buffer ({:?})",
                    egl.get_error()
                );
                Ok(false)
            } else {
                let mut tex: c_uint = 0;
                unsafe {
                    gen_tex(1, &raw mut tex);
                    bind_tex(GL_TEXTURE_2D, tex);
                    img_target(GL_TEXTURE_2D, image);
                    let err = get_err();
                    del_tex(1, &raw const tex);
                    let destroyed = destroy_image(display.as_ptr(), image);
                    if destroyed == 0 {
                        Err(format!("eglDestroyImageKHR failed ({:?})", egl.get_error()))
                    } else if err == GL_NO_ERROR {
                        Ok(true)
                    } else {
                        // GL refusing to bind the imported image is the
                        // display refusing it (NVIDIA answers
                        // GL_INVALID_OPERATION for an external-only image),
                        // so the answer is no.
                        tracing::info!(
                            "dmabuf probe: glEGLImageTargetTexture2DOES refused the image (0x{err:x})"
                        );
                        Ok(false)
                    }
                }
            }
        },
    );

    drop(dmabuf_fd);
    unsafe {
        (gbm.bo_destroy)(bo);
        (gbm.device_destroy)(device);
    }
    result
}

/// `eglCreateImageKHR` attributes importing the 64x64 ARGB8888 test buffer,
/// with its modifier when one is given.
fn import_attrs(fd: c_int, stride: u32, modifier: Option<u64>) -> Result<Vec<egl::Int>, String> {
    let mut attrs: Vec<egl::Int> = vec![
        khronos_egl::WIDTH,
        64,
        khronos_egl::HEIGHT,
        64,
        EGL_LINUX_DRM_FOURCC_EXT,
        DrmFourcc::Argb8888 as egl::Int,
        EGL_DMA_BUF_PLANE0_FD_EXT,
        fd,
        EGL_DMA_BUF_PLANE0_OFFSET_EXT,
        0,
        EGL_DMA_BUF_PLANE0_PITCH_EXT,
        stride.cast_signed(),
    ];
    if let Some(modifier) = modifier {
        tracing::info!("dmabuf probe: importing with modifier 0x{modifier:x}");
        let lo =
            u32::try_from(modifier & 0xffff_ffff).map_err(|e| format!("modifier low half: {e}"))?;
        let hi = u32::try_from(modifier >> 32).map_err(|e| format!("modifier high half: {e}"))?;
        attrs.extend([
            EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT,
            lo.cast_signed(),
            EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT,
            hi.cast_signed(),
        ]);
    }
    attrs.push(khronos_egl::NONE);
    Ok(attrs)
}

struct GbmFns {
    create_device: FnGbmCreateDevice,
    device_destroy: FnGbmDeviceDestroy,
    bo_create: FnGbmBoCreate,
    bo_destroy: FnGbmBoDestroy,
    bo_get_fd: FnGbmBoGetFd,
    bo_get_stride: FnGbmBoGetStride,
    bo_get_modifier: FnGbmBoGetModifier,
    bo_get_plane_count: FnGbmBoGetPlaneCount,
}

impl GbmFns {
    fn load(lib: &Library) -> Result<Self, libloading::Error> {
        unsafe {
            Ok(Self {
                create_device: *lib.get::<FnGbmCreateDevice>(b"gbm_create_device\0")?,
                device_destroy: *lib.get::<FnGbmDeviceDestroy>(b"gbm_device_destroy\0")?,
                bo_create: *lib.get::<FnGbmBoCreate>(b"gbm_bo_create\0")?,
                bo_destroy: *lib.get::<FnGbmBoDestroy>(b"gbm_bo_destroy\0")?,
                bo_get_fd: *lib.get::<FnGbmBoGetFd>(b"gbm_bo_get_fd\0")?,
                bo_get_stride: *lib.get::<FnGbmBoGetStride>(b"gbm_bo_get_stride\0")?,
                bo_get_modifier: *lib.get::<FnGbmBoGetModifier>(b"gbm_bo_get_modifier\0")?,
                bo_get_plane_count: *lib
                    .get::<FnGbmBoGetPlaneCount>(b"gbm_bo_get_plane_count\0")?,
            })
        }
    }
}

fn find_drm_node(egl: &egl::Egl, display: egl::Display) -> Result<Option<OwnedFd>, String> {
    let Some(node) = egl::render_node_path(egl, display) else {
        return Ok(None);
    };
    let fd = open(
        node.as_c_str(),
        OFlag::O_RDWR | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| format!("opening render node {}: {e}", node.to_string_lossy()))?;
    tracing::info!("dmabuf probe using render node: {}", node.to_string_lossy());
    Ok(Some(fd))
}

fn open_legacy_node() -> Result<Option<OwnedFd>, String> {
    for i in 128..136 {
        let path = format!("/dev/dri/renderD{i}");
        match open(
            path.as_str(),
            OFlag::O_RDWR | OFlag::O_CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => return Ok(Some(fd)),
            Err(Errno::ENOENT) => {}
            Err(e) => return Err(format!("opening render node {path}: {e}")),
        }
    }
    Ok(None)
}

fn get_gl<T>(egl: &egl::Egl, name: &str) -> Result<T, String> {
    egl.get_proc_address(name)
        .map(|p| unsafe { std::mem::transmute_copy::<extern "system" fn(), T>(&p) })
        .ok_or_else(|| format!("missing {name}"))
}
