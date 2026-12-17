#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum X11PaintOverride {
    Dmabuf,
    Gpu,
    Shm,
}
