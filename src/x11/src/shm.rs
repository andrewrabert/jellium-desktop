//! SHM segment lifecycle.
//!
//! Wraps `memfd_create` + `mmap` plus the matching x11rb MIT-SHM
//! attach-fd/detach so a `ShmBuffer` ends up registered with the X server
//! and ready for `shm_put_image`.

use memmap2::{MmapMut, MmapOptions};
use nix::fcntl::{FcntlArg, SealFlag, fcntl};
use nix::sys::memfd::{MFdFlags, memfd_create};
use nix::unistd::ftruncate;
use x11rb::connection::Connection;
use x11rb::errors::{ConnectionError, ReplyOrIdError};
use x11rb::protocol::shm::{self, ConnectionExt as X11rbShmConnection};
use x11rb::rust_connection::RustConnection;

use crate::x11_state::ShmBuffer;

#[derive(Debug, thiserror::Error)]
pub enum ShmError {
    #[error("shared memory size: {0}")]
    Size(#[from] std::num::TryFromIntError),
    #[error("shared memory file: {0}")]
    File(#[from] nix::Error),
    #[error("shared memory mapping: {0}")]
    Map(#[from] std::io::Error),
    #[error("shared memory segment id: {0}")]
    SegmentId(#[from] ReplyOrIdError),
    #[error("shared memory attachment: {0}")]
    Attach(#[from] ConnectionError),
}

/// # Errors
/// Fails when the shared memory cannot be created, mapped or attached, or the
/// previous segment cannot be detached.
pub fn shm_alloc(
    buf: &mut ShmBuffer,
    conn: &RustConnection,
    w: i32,
    h: i32,
) -> Result<(), ShmError> {
    let size: usize = (w as usize) * (h as usize) * 4;
    if buf.is_mapped() && buf.dims() == (w, h) {
        return Ok(());
    }

    shm_free(buf, conn)?;

    let (seg, map) = attach_memfd(conn, size)?;
    buf.set(seg, map, w, h);
    Ok(())
}

/// Detaches the segment before unmapping, so the server never reads a
/// mapping this process has already dropped.
///
/// # Errors
/// Fails when the segment cannot be detached.
pub fn shm_free(buf: &mut ShmBuffer, conn: &RustConnection) -> Result<(), ConnectionError> {
    if buf.is_mapped() {
        let detached = conn.shm_detach(buf.seg()).map(drop);
        buf.clear();
        detached?;
    }
    Ok(())
}

fn attach_memfd(conn: &RustConnection, size: usize) -> Result<(shm::Seg, MmapMut), ShmError> {
    let fd = memfd_create(
        c"jellium-shm",
        MFdFlags::MFD_CLOEXEC | MFdFlags::MFD_ALLOW_SEALING,
    )?;
    ftruncate(&fd, i64::try_from(size)?)?;
    // Sealed against grow/shrink so the server's mapping can never fault.
    fcntl(
        &fd,
        FcntlArg::F_ADD_SEALS(SealFlag::F_SEAL_SHRINK | SealFlag::F_SEAL_GROW),
    )?;
    // SAFETY: the memfd is private to this process until `shm_attach_fd`, and
    // sealing forbids any later resize, so the mapping stays valid.
    let map = unsafe { MmapOptions::new().len(size).map_mut(&fd) }?;
    let seg = conn.generate_id()?;
    conn.shm_attach_fd(seg, fd, false)?;
    Ok((seg, map))
}
