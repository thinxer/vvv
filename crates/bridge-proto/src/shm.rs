//! A completed BGRA frame travels as a read-only file description. Every
//! SCM_RIGHTS copy shares its flock. The last close releases the frame,
//! including on disconnect or when the kernel drops an unread message.
use std::{
    fs::File,
    io,
    os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
    ptr::NonNull,
};

const SEALS: libc::c_int = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_FUTURE_WRITE;

fn lock(fd: BorrowedFd<'_>, how: libc::c_int) -> io::Result<()> {
    // SAFETY: flock operates on a live descriptor with no pointer arguments.
    if unsafe { libc::flock(fd.as_raw_fd(), how | libc::LOCK_NB) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Call after establishing the producer's permanent writable mapping.
pub fn seal(file: &File) -> io::Result<()> {
    // SAFETY: F_ADD_SEALS takes an integer mask.
    if unsafe {
        libc::fcntl(
            file.as_raw_fd(),
            libc::F_ADD_SEALS,
            SEALS | libc::F_SEAL_SEAL,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The producer retains its own open file description. Reopening here
/// ensures its lock and the readers' shared lock are independent.
pub fn lend(file: &File) -> io::Result<OwnedFd> {
    let reader = File::open(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
    lock(reader.as_fd(), libc::LOCK_SH)?;
    Ok(reader.into())
}

/// Only the owner may lend the frame, serialized with this check.
pub fn released(file: &File) -> bool {
    lock(file.as_fd(), libc::LOCK_EX).is_ok() && lock(file.as_fd(), libc::LOCK_UN).is_ok()
}

pub fn validate(fd: BorrowedFd<'_>, width: u32, height: u32) -> io::Result<usize> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid SHM lease");
    if width == 0 || height == 0 || width > 7680 || height > 4320 {
        return Err(invalid());
    }
    let len = width as usize * height as usize * 4;
    // SAFETY: both fcntl commands operate on a live borrowed descriptor.
    let seals = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GET_SEALS) };
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    if seals < 0 || seals & SEALS != SEALS || flags < 0 || flags & libc::O_ACCMODE != libc::O_RDONLY
    {
        return Err(invalid());
    }
    let metadata = File::from(fd.try_clone_to_owned()?).metadata()?;
    if !metadata.is_file() || metadata.len() < len as u64 || metadata.len() - len as u64 >= 65536 {
        return Err(invalid());
    }
    Ok(len)
}

#[derive(Debug)]
pub struct Mapping {
    address: NonNull<u8>,
    len: usize,
    _lease: OwnedFd,
}

// SAFETY: the mapping is read-only. The originating producer promises not
// to reuse its writable mapping until the last copy of the lease closes.
unsafe impl Send for Mapping {}
unsafe impl Sync for Mapping {}

impl Mapping {
    /// # Safety
    /// The producer must honor the lease and all receivers must retain their
    /// descriptor without unlocking it for as long as they read this frame.
    pub unsafe fn new(fd: OwnedFd, width: u32, height: u32) -> io::Result<Self> {
        let len = validate(fd.as_fd(), width, height)?;
        // SAFETY: validate checked size and seals, and the fd stays live.
        let addr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if addr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let Some(address) = NonNull::new(addr.cast()) else {
            // SAFETY: mmap succeeded at a null address.
            unsafe { libc::munmap(addr, len) };
            return Err(io::Error::other("null SHM mapping"));
        };
        Ok(Self {
            address,
            len,
            _lease: fd,
        })
    }
}

impl AsRef<[u8]> for Mapping {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: checked length and a live lease protect every byte.
        unsafe { std::slice::from_raw_parts(self.address.as_ptr(), self.len) }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: this owner unmaps exactly once, before closing the lease.
        unsafe { libc::munmap(self.address.as_ptr().cast(), self.len) };
    }
}
