//! A completed scanout travels as a read-only file description. Every
//! SCM_RIGHTS copy shares its flock. The last close releases the frame,
//! including on disconnect or when the kernel drops an unread message.
use std::{
    fs::{File, Metadata},
    io,
    os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
    os::unix::fs::MetadataExt,
    ptr::{self, NonNull},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

const MAX_SLOTS: usize = 4;
const SEALS: libc::c_int = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_FUTURE_WRITE;

/// The frame header identifies the layout of the read-only lease.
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
    /// Packed 10-bit BT.2020 PQ, as described in [crate::hdr].
    Bt2020Pq10 = 11,
}

impl Format {
    pub fn decode(flags: u8) -> Option<Self> {
        Some(match flags {
            1 => Self::Bgra,
            3 => Self::Yuv444,
            5 => Self::Nv12,
            7 => Self::Nv12Avc,
            // 9 was P3 PQ. Reject it to avoid silently changing primaries.
            11 => Self::Bt2020Pq10,
            _ => return None,
        })
    }

    pub fn len(self, w: u32, h: u32) -> Option<usize> {
        if w == 0 || h == 0 || w > 7680 || h > 4320 {
            return None;
        }
        let pixels = w as usize * h as usize;
        match self {
            Self::Bgra | Self::Bt2020Pq10 => Some(pixels * 4),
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
            pixel[..3].copy_from_slice(&self.bgr(src, w, n, i));
        }
        dst
    }

    /// Sample at the output resolution, tone-mapping PQ for SDR readers.
    pub fn bgr(self, src: &[u8], w: usize, n: usize, i: usize) -> [u8; 3] {
        if self == Self::Bgra {
            return src[i * 4..i * 4 + 3].try_into().unwrap();
        }
        if self == Self::Bt2020Pq10 {
            return crate::hdr::bgr(u32::from_le_bytes(
                src[4 * i..4 * i + 4].try_into().unwrap(),
            ));
        }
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
        bgr.map(|value| ((value + 128) >> 8).clamp(0, 255) as u8)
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

/// Bounded storage for CPU scanouts. All writers run on the producer thread.
/// A full pool is backpressure: retain only the newest pending frame and retry.
#[derive(Default)]
pub struct LeasePool {
    slots: Vec<Slot>,
}

struct Slot {
    file: File,
    address: NonNull<u8>,
    len: usize,
}

// SAFETY: only the owning producer writes, and only after all leases close.
unsafe impl Send for Slot {}

impl Slot {
    fn new(len: usize) -> io::Result<Self> {
        // SAFETY: the name is terminated and a successful call returns an owned fd.
        let raw = unsafe {
            libc::memfd_create(
                c"vvv-scanout".as_ptr(),
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            )
        };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let file = unsafe { File::from_raw_fd(raw) };
        file.set_len(len as u64)?;
        // SAFETY: the private file is sized above. Establish the only writable
        // mapping before sealing, and never expose the writer's descriptor.
        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let Some(address) = NonNull::new(ptr.cast()) else {
            unsafe { libc::munmap(ptr, len) };
            return Err(io::Error::other("null scanout mapping"));
        };
        let slot = Self { file, address, len };
        seal(&slot.file)?;
        Ok(slot)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        // SAFETY: outstanding readers own independent read-only mappings.
        unsafe {
            libc::munmap(self.address.as_ptr().cast(), self.len);
        }
    }
}

impl LeasePool {
    /// One charge per backing, including idle slots. A reader only holds
    /// another descriptor for storage already included here.
    pub fn allocated_bytes(&self) -> usize {
        self.slots.iter().map(|slot| slot.len).sum()
    }

    pub fn publish(&mut self, pixels: &[u8]) -> io::Result<Option<OwnedFd>> {
        self.publish_rows(pixels, pixels.len(), pixels.len())
    }

    /// Copy the visible part of a strided surface straight into the lease.
    /// With no free slot the source is never read.
    pub fn publish_rows(
        &mut self,
        pixels: &[u8],
        stride: usize,
        row_bytes: usize,
    ) -> io::Result<Option<OwnedFd>> {
        if row_bytes == 0
            || stride < row_bytes
            || pixels.is_empty()
            || !pixels.len().is_multiple_of(stride)
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let len = (pixels.len() / stride) * row_bytes;
        let slot = if let Some(slot) = self.slots.iter_mut().find(|s| released(&s.file)) {
            if slot.len != len {
                *slot = Slot::new(len)?;
            }
            slot
        } else {
            if self.slots.len() == MAX_SLOTS {
                return Ok(None);
            }
            self.slots.push(Slot::new(len)?);
            self.slots.last_mut().unwrap()
        };
        // SAFETY: the slot is new or released, the mapping is exactly this long
        // and the producer has exclusive access until lend succeeds.
        let dst = unsafe { std::slice::from_raw_parts_mut(slot.address.as_ptr(), len) };
        if stride == row_bytes {
            dst.copy_from_slice(pixels);
        } else {
            for (to, from) in dst
                .chunks_exact_mut(row_bytes)
                .zip(pixels.chunks_exact(stride))
            {
                to.copy_from_slice(&from[..row_bytes]);
            }
        }
        lend(&slot.file).map(Some)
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
    validate_lease(fd, width, height, format).map(|(len, _)| len)
}

fn validate_lease(
    fd: BorrowedFd<'_>,
    width: u32,
    height: u32,
    format: Format,
) -> io::Result<(usize, Metadata)> {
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
    Ok((len, metadata))
}

// A region can outlive any one frame. Only Mapping, with its live lease,
// can turn the address into a readable slice.
#[derive(Debug)]
struct Region {
    address: NonNull<u8>,
    len: usize,
    staged: AtomicBool,
}

// SAFETY: the address and length never change. Access requires the lease
// protecting the bytes and the last Arc owns the unmap.
unsafe impl Send for Region {}
unsafe impl Sync for Region {}

#[derive(Debug)]
pub struct Mapping {
    region: Arc<Region>,
    _lease: OwnedFd,
}

/// A preview receives successive leases on a small pool of sealed memfds.
/// Reuse the read-only VMAs and their page tables, never a frame's flock.
#[derive(Default)]
pub struct MappingCache {
    regions: Vec<((u64, u64), Arc<Region>)>,
}

impl MappingCache {
    /// # Safety
    /// As for [Mapping::new]. Each publication needs its own live lease.
    pub unsafe fn map(
        &mut self,
        fd: OwnedFd,
        width: u32,
        height: u32,
        format: Format,
    ) -> io::Result<Mapping> {
        let (len, metadata) = validate_lease(fd.as_fd(), width, height, format)?;
        // MAP_SHARED pins the inode, preventing reuse of this identity until
        // the region is gone. Drop other sizes when the guest changes mode.
        let key = (metadata.dev(), metadata.ino());
        self.regions.retain(|(_, region)| region.len == len);
        let region = if let Some(i) = self.regions.iter().position(|(id, _)| *id == key) {
            self.regions.remove(i).1
        } else {
            // mmap holds its own reference to the open file description.
            // A dup of the lease would keep its shared flock indefinitely.
            let Ok(backing) = File::open(format!("/proc/self/fd/{}", fd.as_raw_fd())) else {
                return Mapping::uncached(fd, len);
            };
            let region = Arc::new(Region::map(backing.as_fd(), len)?);
            if self.regions.len() == MAX_SLOTS {
                self.regions.remove(0);
            }
            region
        };
        self.regions.push((key, region.clone()));
        Ok(Mapping { region, _lease: fd })
    }
}

impl Mapping {
    /// Performance hint for consumers that stage a cold mapping once before
    /// reading it directly. This persists across publications of the same
    /// region. It says nothing about the contents or the current lease.
    pub fn was_staged(&self) -> bool {
        self.region.staged.load(Ordering::Relaxed)
    }

    /// Record a successful full transfer. Concurrent first readers may both
    /// stage the region. Neither reader depends on the other's copy.
    pub fn mark_staged(&self) {
        self.region.staged.store(true, Ordering::Relaxed);
    }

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
        Self::uncached(fd, len)
    }

    fn uncached(fd: OwnedFd, len: usize) -> io::Result<Self> {
        let region = Arc::new(Region::map(fd.as_fd(), len)?);
        Ok(Self { region, _lease: fd })
    }
}

impl Region {
    fn map(fd: BorrowedFd<'_>, len: usize) -> io::Result<Self> {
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
            staged: AtomicBool::new(false),
        })
    }
}

impl AsRef<[u8]> for Mapping {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: checked length and a live lease protect every byte.
        unsafe { std::slice::from_raw_parts(self.region.address.as_ptr(), self.region.len) }
    }
}

impl Drop for Region {
    fn drop(&mut self) {
        // SAFETY: the last owner unmaps exactly once.
        unsafe { libc::munmap(self.address.as_ptr().cast(), self.len) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strided_lease_omits_surface_padding() -> io::Result<()> {
        let mut pool = LeasePool::default();
        let fd = pool.publish_rows(b"abcd....efgh....", 8, 4)?.unwrap();
        let map = unsafe { Mapping::new(fd, 1, 2)? };
        assert_eq!(map.as_ref(), b"abcdefgh");
        assert!(pool.publish_rows(b"abc", 2, 1).is_err());
        assert!(pool.publish_rows(b"abc", 1, 2).is_err());
        Ok(())
    }

    #[test]
    fn cached_mapping_releases_the_lock_and_reads_the_next_publication() -> io::Result<()> {
        let mut pool = LeasePool::default();
        let mut cache = MappingCache::default();
        let mut region = std::sync::Weak::new();
        for i in 0..8 {
            let fd = pool.publish(&[i; 16])?.unwrap();
            let format = if i % 2 == 0 {
                Format::Bgra
            } else {
                Format::Bt2020Pq10
            };
            // SAFETY: the pool waits for every copy of the lease to close.
            let frame = unsafe { cache.map(fd, 2, 2, format)? };
            assert_eq!(pool.slots.len(), 1);
            assert!(!released(&pool.slots[0].file));
            if i != 0 {
                assert!(Arc::ptr_eq(&region.upgrade().unwrap(), &frame.region));
            }
            // A cache hit alone does not imply that a renderer used it.
            assert_eq!(frame.was_staged(), i > 1);
            if i == 1 {
                frame.mark_staged();
            }
            assert_eq!(frame.as_ref(), &[i; 16]);
            region = Arc::downgrade(&frame.region);
            drop(frame);
            assert!(released(&pool.slots[0].file));
        }
        drop(cache);
        assert!(region.upgrade().is_none());
        Ok(())
    }

    #[test]
    fn cached_mappings_revalidate_leases_and_survive_eviction() -> io::Result<()> {
        let mut cache = MappingCache::default();
        let mut held = Vec::new();
        for n in 0..=MAX_SLOTS {
            let fd = LeasePool::default().publish(&[n as u8; 16])?.unwrap();
            // SAFETY: these producers are dropped, so the bytes are immutable.
            let frame = unsafe { cache.map(fd.try_clone()?, 2, 2, Format::Bgra)? };
            assert!(unsafe { cache.map(fd, 3, 2, Format::Bgra) }.is_err());
            assert!(!frame.was_staged());
            frame.mark_staged();
            held.push(frame);
        }
        assert_eq!(cache.regions.len(), MAX_SLOTS);
        assert_eq!(Arc::strong_count(&held[0].region), 1);
        let fd = LeasePool::default().publish(&[42; 32])?.unwrap();
        let resized = unsafe { cache.map(fd, 4, 2, Format::Bgra)? };
        assert_eq!(cache.regions.len(), 1);
        assert!(!resized.was_staged());
        assert_eq!(resized.as_ref(), &[42; 32]);
        drop(cache);
        for (n, frame) in held.iter().enumerate() {
            assert_eq!(frame.as_ref(), &[n as u8; 16]);
        }
        Ok(())
    }

    #[test]
    fn held_readers_bound_storage_and_survive_resize() -> io::Result<()> {
        let mut pool = LeasePool::default();
        let mut held = Vec::new();
        for n in 0..4 {
            let fd = pool.publish(&[n; 16])?.unwrap();
            held.push(unsafe { Mapping::new(fd, 2, 2)? });
        }
        assert!(pool.publish(&[9; 32])?.is_none());
        held.pop();
        let next = pool.publish(&[9; 32])?.unwrap();
        drop(pool);
        assert_eq!(unsafe { Mapping::new(next, 4, 2)? }.as_ref(), &[9; 32]);
        for (i, map) in held.iter().enumerate() {
            assert_eq!(map.as_ref(), &[i as u8; 16]);
        }
        Ok(())
    }
}
