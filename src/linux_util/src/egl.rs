//! libEGL.so.1, loaded at runtime. The loader lives beside the code that opens
//! the GPU device, which needs it first.

pub use jfn_gpu_paint::egl::{
    Display, EGLDisplay, Egl, Enum, Int, NativeDisplayType, X11Display, load, render_node_path,
};
