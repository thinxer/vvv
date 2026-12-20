//! A completed scanout travels as a read-only file description. Every
//! SCM_RIGHTS copy shares its flock. The last close releases the frame,
//! including on disconnect or when the kernel drops an unread message.
use std::{
    fs::File,
    io,
    os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
    ptr::NonNull,
};

const SEALS: libc::c_int = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_FUTURE_WRITE;

/// SHM flags identify both the lease and its tightly packed SDR layout.
/// Only the converted result can be lent. The RGBA16Float input belongs
/// to the guest and may be reused immediately after the display fence.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum Format {
    #[default]
    Bgra = 1,
    /// Planar Y, U, V. Full range BT.709 for Apple HEVC.
    Yuv444 = 3,
    /// Y followed by interleaved UV. Full range BT.709 for Apple HEVC.
    Nv12 = 5,
    /// Y followed by interleaved UV. Limited range BT.601 for AVC.
    Nv12Avc = 7,
}

impl Format {
    pub fn decode(flags: u8) -> Option<Self> {
        Some(match flags {
            1 => Self::Bgra,
            3 => Self::Yuv444,
            5 => Self::Nv12,
            7 => Self::Nv12Avc,
            _ => return None,
        })
    }

    pub fn len(self, w: u32, h: u32) -> Option<usize> {
        if w == 0 || h == 0 || w > 7680 || h > 4320 {
            return None;
        }
        let pixels = w as usize * h as usize;
        match self {
            Self::Bgra => Some(pixels * 4),
            _ if !w.is_multiple_of(4) || !h.is_multiple_of(2) => None,
            Self::Yuv444 => Some(pixels * 3),
            _ => Some(pixels * 3 / 2),
        }
    }

    /// Convert a previously published video frame for an unexpected bitmap
    /// reader (e.g. a viewer joining an idle desktop). Future presents can
    /// fall back to BGRA without reacquiring an old guest surface.
    pub fn to_bgra(self, src: &[u8], w: u32, h: u32) -> Vec<u8> {
        assert_eq!(Some(src.len()), self.len(w, h));
        if self == Self::Bgra {
            return src.to_vec();
        }
        let w = w as usize;
        let n = w * h as usize;
        let mut dst = vec![255; n * 4];
        for (i, pixel) in dst.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let y = i32::from(src[i]);
            let (u, v) = if self == Self::Yuv444 {
                (src[n + i], src[2 * n + i])
            } else {
                let uv = n + (i / w / 2) * w + ((i % w) & !1);
                (src[uv], src[uv + 1])
            };
            let (u, v) = (i32::from(u) - 128, i32::from(v) - 128);
            let bgr = if self == Self::Nv12Avc {
                let l = 298 * (y - 16);
                [l + 516 * u, l - 100 * u - 208 * v, l + 409 * v]
            } else {
                let l = y * 256;
                [l + 475 * u, l - 48 * u - 120 * v, l + 403 * v]
            };
            for (out, value) in pixel.iter_mut().zip(bgr) {
                *out = ((value + 128) >> 8).clamp(0, 255) as u8;
            }
        }
        dst
    }
}

/// Consumer preference scoped to a single bridge connection. The capture
/// thread serializes changes with other commands, never the renderer.
#[derive(Debug, Default)]
pub struct Preference(std::sync::atomic::AtomicU8);
impl Preference {
    pub fn get(&self) -> Format {
        Format::decode(self.0.load(std::sync::atomic::Ordering::Relaxed)).unwrap_or_default()
    }
    pub fn set(&self, format: Format) {
        self.0
            .store(format as u8, std::sync::atomic::Ordering::Relaxed);
    }
}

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
    validate_format(fd, width, height, Format::Bgra)
}

pub fn validate_format(
    fd: BorrowedFd<'_>,
    width: u32,
    height: u32,
    format: Format,
) -> io::Result<usize> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid SHM lease");
    let len = format.len(width, height).ok_or_else(invalid)?;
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
        // SAFETY: the caller guarantees the same lifetime for BGRA.
        unsafe { Self::with_format(fd, width, height, Format::Bgra) }
    }

    /// # Safety
    /// As for [Self::new], all participants must honor the shared lock.
    pub unsafe fn with_format(
        fd: OwnedFd,
        width: u32,
        height: u32,
        format: Format,
    ) -> io::Result<Self> {
        let len = validate_format(fd.as_fd(), width, height, format)?;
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
