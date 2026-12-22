//! A replay RAM file and an ordered, writable view of its Apple guest pages.
//! The mapping owns its address range until the GPU import is released.
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeSet,
    fs::File,
    io,
    os::fd::{AsRawFd, FromRawFd},
    ptr::NonNull,
    sync::Arc,
};

pub const PAGE: usize = 16 * 1024;

/// A named buffer within one ordered view of guest pages.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BufferRange {
    pub id: u32,
    pub offset: u64,
    pub size: u64,
}

/// Layout of a guest 2D image in an imported buffer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ImageLayout {
    pub buffer: u32,
    pub offset: u64,
    pub row_bytes: u64,
}

pub fn ram(bytes: usize) -> Result<File> {
    // SAFETY: the name is terminated. The returned descriptor is new and owned.
    let fd = unsafe {
        libc::memfd_create(
            c"pvg-replay".as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    let file = unsafe { File::from_raw_fd(fd) };
    file.set_len(bytes as u64)?;
    // SAFETY: this seal prevents truncation while a driver holds the pages.
    if unsafe { libc::fcntl(fd, libc::F_ADD_SEALS, libc::F_SEAL_SHRINK) } < 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(file)
}

pub struct View {
    base: NonNull<u8>,
    len: usize,
}

// SAFETY: only the owner can unmap the region. Unmapping on a GPU
// completion thread has the same effect as unmapping on the caller.
unsafe impl Send for View {}

impl Drop for View {
    fn drop(&mut self) {
        // SAFETY: this is the entire reservation, including any unfilled tail.
        unsafe {
            libc::munmap(self.base.as_ptr().cast(), self.len);
        }
    }
}

/// Immutable page translation retained by a private texture until it
/// needs to exchange bytes with the guest. No virtual aliases or pins.
pub(crate) struct Pages {
    file: Arc<File>,
    file_pages: Vec<usize>,
    guest: Vec<u64>,
}

impl Pages {
    pub fn new(file: Arc<File>, file_pages: Vec<usize>, guest: Vec<u64>) -> Result<Self> {
        View::validate_pages(&file, &file_pages)?;
        ensure!(file_pages.len() == guest.len(), "guest page count mismatch");
        Ok(Self {
            file,
            file_pages,
            guest,
        })
    }

    pub fn guest(&self) -> &[u64] {
        &self.guest
    }

    pub fn map(&self) -> Result<View> {
        View::map(&self.file, &self.file_pages)
    }

    /// Copy only the requested bytes through the existing RAM window. A
    /// logical row may cross any number of non-adjacent physical pages.
    pub fn read(
        &self,
        mut offset: usize,
        mut dst: &mut [u8],
        read: &impl Fn(u64, &mut [u8]) -> Result<()>,
    ) -> Result<()> {
        while !dst.is_empty() {
            let page = self.guest.get(offset / PAGE).context("short backing")?;
            let start = offset % PAGE;
            let len = dst.len().min(PAGE - start);
            let (part, rest) = dst.split_at_mut(len);
            read(
                page.checked_add(start as u64)
                    .context("guest address overflow")?,
                part,
            )?;
            dst = rest;
            offset += len;
        }
        Ok(())
    }
}

impl View {
    fn check_file(file: &File) -> Result<()> {
        // SAFETY: sysconf reads a constant and fcntl queries the borrowed fd.
        let host_page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        ensure!(
            host_page > 0 && PAGE.is_multiple_of(host_page as usize),
            "incompatible host page size {host_page}"
        );
        let seals = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GET_SEALS) };
        ensure!(
            seals >= 0 && seals & libc::F_SEAL_SHRINK != 0,
            "RAM must be sealed against shrinking"
        );
        Ok(())
    }

    pub fn window(file: &File, offset: u64, len: usize) -> Result<Self> {
        Self::check_file(file)?;
        let end = file.metadata()?.len();
        ensure!(
            len > 0
                && len <= isize::MAX as usize
                && offset.checked_add(len as u64).is_some_and(|n| n <= end),
            "invalid control mapping"
        );
        // SAFETY: this checked file range is sealed against shrinking.
        let addr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                offset.try_into()?,
            )
        };
        if addr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error()).context("map control RAM");
        }
        let Some(base) = NonNull::new(addr.cast()) else {
            // SAFETY: mmap succeeded and we have not exposed the range.
            unsafe { libc::munmap(addr, len) };
            anyhow::bail!("null control mapping");
        };
        Ok(Self { base, len })
    }

    fn validate_pages(file: &File, pages: &[usize]) -> Result<usize> {
        ensure!(!pages.is_empty(), "empty page list");
        Self::check_file(file)?;
        let file_pages = file.metadata()?.len() / PAGE as u64;
        ensure!(
            pages.iter().all(|&p| (p as u64) < file_pages),
            "page outside RAM"
        );
        // A repeated file page could alias two disjoint logical ranges.
        // This replay owns one import per RAM file.
        if !pages.windows(2).all(|w| w[0] < w[1]) {
            let mut seen = BTreeSet::new();
            ensure!(pages.iter().all(|&p| seen.insert(p)), "aliased guest page");
        }
        let len = pages
            .len()
            .checked_mul(PAGE)
            .context("view length overflow")?;
        ensure!(len <= isize::MAX as usize, "view too long");
        Ok(len)
    }

    pub fn map(file: &File, pages: &[usize]) -> Result<Self> {
        let len = Self::validate_pages(file, pages)?;
        // SAFETY: reserve a fresh address range. MAP_FIXED below only replaces
        // subranges of this reservation, never an address supplied by a guest.
        let addr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if addr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error()).context("reserve guest view");
        }
        let Some(base) = NonNull::new(addr.cast()) else {
            // SAFETY: this reservation succeeded, but cannot be imported.
            unsafe { libc::munmap(addr, len) };
            anyhow::bail!("null mapping");
        };
        let view = Self { base, len };
        let mut start = 0;
        while start < pages.len() {
            let mut end = start + 1;
            while end < pages.len() && pages[end] == pages[end - 1] + 1 {
                end += 1;
            }
            let offset = i64::try_from(pages[start] as u64 * PAGE as u64)?;
            // SAFETY: start..end lies within the reservation. Each run was
            // bounds checked against the RAM file before mapping.
            let ptr = unsafe {
                libc::mmap(
                    addr.wrapping_byte_add(start * PAGE),
                    (end - start) * PAGE,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED | libc::MAP_FIXED,
                    file.as_raw_fd(),
                    offset,
                )
            };
            if ptr == libc::MAP_FAILED {
                return Err(io::Error::last_os_error()).context("map guest page run");
            }
            start = end;
        }
        Ok(view)
    }

    /// Replay currently supports disjoint ranges ordered by byte offset.
    /// Real aliasing needs a shared lifetime and hazard tracking.
    pub fn validate(&self, ranges: &[BufferRange]) -> Result<()> {
        ensure!(!ranges.is_empty(), "import without buffers");
        let mut end = 0;
        let mut ids = BTreeSet::new();
        for &BufferRange { id, offset, size } in ranges {
            ensure!(ids.insert(id), "duplicate buffer {id}");
            ensure!(
                offset >= end && size > 0,
                "expected disjoint, ordered ranges"
            );
            end = offset.checked_add(size).context("buffer range overflow")?;
            ensure!(end <= self.len as u64, "buffer {id} exceeds guest view");
        }
        Ok(())
    }

    pub fn base(&self) -> NonNull<u8> {
        self.base
    }
    pub fn len(&self) -> usize {
        self.len
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::FileExt;

    #[test]
    fn rejects_ambiguous_or_out_of_bounds_placements() -> Result<()> {
        let file = ram(PAGE)?;
        let view = View::map(&file, &[0])?;
        let first = BufferRange {
            id: 1,
            offset: 0,
            size: 256,
        };
        let second = BufferRange {
            id: 2,
            offset: 256,
            size: PAGE as u64 - 256,
        };
        view.validate(&[first, second])?;
        assert!(view.validate(&[]).is_err());
        for other in [
            BufferRange { id: 1, ..second },
            BufferRange {
                offset: 128,
                ..second
            },
            BufferRange { size: 0, ..second },
            BufferRange {
                size: PAGE as u64,
                ..second
            },
            BufferRange {
                size: u64::MAX,
                ..second
            },
        ] {
            assert!(view.validate(&[first, other]).is_err(), "{other:?}");
        }
        Ok(())
    }

    #[test]
    fn runs_are_shared_and_in_guest_order() -> Result<()> {
        let file = ram(5 * PAGE)?;
        let view = View::map(&file, &[3, 4, 0, 2])?;
        assert!(file.set_len(0).is_err());
        for (i, p) in [3, 4, 0, 2].into_iter().enumerate() {
            // SAFETY: exclusive test access to each mapped page.
            unsafe {
                view.base().as_ptr().add(i * PAGE).write(10 + i as u8);
            }
            let mut v = [0];
            file.read_exact_at(&mut v, p * PAGE as u64)?;
            assert_eq!(v[0], 10 + i as u8);
        }
        assert!(View::map(&file, &[]).is_err());
        assert!(View::map(&file, &[0, 5]).is_err());
        assert!(View::map(&file, &[3, 0, 3]).is_err());
        assert!(View::map(&file, &[usize::MAX]).is_err());
        Ok(())
    }
}
