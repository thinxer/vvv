//! Guest memory mapping (from `SET_MEM_TABLE`) and VirtIO 1.1 split virtqueues.

use libc::{MAP_FAILED, MAP_SHARED, PROT_READ, PROT_WRITE};
use std::io;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering, fence};

enum MappedBacking {
    Mmap { ptr: *mut u8, len: usize },
    Heap { ptr: *mut u8, len: usize, cap: usize },
}

impl MappedBacking {
    unsafe fn from_mmap(ptr: *mut u8, len: usize) -> Self {
        Self::Mmap { ptr, len }
    }

    fn from_vec(mut buf: Vec<u8>) -> Self {
        let ptr = buf.as_mut_ptr();
        let len = buf.len();
        let cap = buf.capacity();
        std::mem::forget(buf);
        Self::Heap { ptr, len, cap }
    }

    #[inline]
    fn as_mut_ptr(&self) -> *mut u8 {
        match *self {
            Self::Mmap { ptr, .. } | Self::Heap { ptr, .. } => ptr,
        }
    }
}

impl Drop for MappedBacking {
    fn drop(&mut self) {
        match *self {
            Self::Mmap { ptr, len } => {
                if !ptr.is_null() && len > 0 {
                    unsafe { libc::munmap(ptr.cast(), len) };
                }
            }
            Self::Heap { ptr, len, cap } => {
                unsafe { drop(Vec::from_raw_parts(ptr, len, cap)) };
            }
        }
    }
}

pub const VRING_DESC_F_NEXT: u16 = 1;
pub const VRING_DESC_F_WRITE: u16 = 2;
const VRING_DESC_F_INDIRECT: u16 = 4;
const VRING_AVAIL_F_NO_INTERRUPT: u16 = 1;

#[derive(Copy, Clone, Debug)]
#[repr(C)]
pub struct VringDesc {
    pub addr: u64,
    pub len: u32,
    pub flags: u16,
    pub next: u16,
}

#[derive(Copy, Clone, Debug)]
#[repr(C)]
struct VringUsedElem {
    id: u32,
    len: u32,
}

pub struct MemoryRegion {
    pub guest_phys_addr: u64,
    pub memory_size: u64,
    pub user_addr: u64,
    _backing: MappedBacking,
    region_ptr: *mut u8,
}

// SAFETY: Mappings/allocations remain valid for the lifetime of MemoryRegion and are only
// accessed from the vhost-user device thread owning GuestMemory.
unsafe impl Send for MemoryRegion {}

#[derive(Default)]
pub struct GuestMemory {
    // Each table has a unique identity, even if a later mmap reuses its addresses.
    identity: Arc<()>,
    regions: Vec<MemoryRegion>,
}

impl GuestMemory {
    pub fn from_mmap_regions(
        specs: &[(u64, u64, u64, u64, BorrowedFd<'_>)],
    ) -> io::Result<Self> {
        use std::os::fd::AsRawFd;
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if page_size <= 0 {
            return Err(io::Error::other("invalid page size"));
        }
        let page_size = page_size as u64;

        let mut regions = Vec::with_capacity(specs.len());
        for &(gpa, size, user_addr, mmap_offset, fd) in specs {
            if size == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "zero-sized guest memory region",
                ));
            }
            let delta = mmap_offset % page_size;
            let aligned_off = mmap_offset - delta;
            let map_len = usize::try_from(
                size.checked_add(delta)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "size overflow"))?,
            )
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "map_len overflow"))?;
            let off = libc::off_t::try_from(aligned_off)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "mmap_offset overflow"))?;

            let ptr = unsafe {
                libc::mmap(
                    ptr::null_mut(),
                    map_len,
                    PROT_READ | PROT_WRITE,
                    MAP_SHARED,
                    fd.as_raw_fd(),
                    off,
                )
            };
            if ptr == MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            if ptr.is_null() {
                return Err(io::Error::other("mmap returned null pointer"));
            }
            let backing = unsafe { MappedBacking::from_mmap(ptr.cast::<u8>(), map_len) };
            let region_ptr = unsafe { backing.as_mut_ptr().add(delta as usize) };
            regions.push(MemoryRegion {
                guest_phys_addr: gpa,
                memory_size: size,
                user_addr,
                _backing: backing,
                region_ptr,
            });
        }
        Ok(Self {
            identity: Arc::new(()),
            regions,
        })
    }

    pub fn from_in_memory_regions(specs: &[(u64, usize, u64)]) -> io::Result<Self> {
        let mut regions = Vec::with_capacity(specs.len());
        for &(gpa, size, user_addr) in specs {
            if size == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "zero-sized guest memory region",
                ));
            }
            let backing = MappedBacking::from_vec(vec![0u8; size]);
            let region_ptr = backing.as_mut_ptr();
            regions.push(MemoryRegion {
                guest_phys_addr: gpa,
                memory_size: size as u64,
                user_addr,
                _backing: backing,
                region_ptr,
            });
        }
        Ok(Self {
            identity: Arc::new(()),
            regions,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.regions.is_empty()
    }

    /// Translate a frontend host virtual address (`user_addr` from `SET_VRING_ADDR`)
    /// into a backend process pointer valid for `len` bytes.
    pub fn hva_to_ptr_mut(&self, hva: u64, len: usize) -> Option<*mut u8> {
        let len_u64 = u64::try_from(len).ok()?;
        let end = hva.checked_add(len_u64)?;
        for r in &self.regions {
            let r_end = r.user_addr.checked_add(r.memory_size)?;
            if hva >= r.user_addr && end <= r_end {
                let off = usize::try_from(hva - r.user_addr).ok()?;
                return Some(unsafe { r.region_ptr.add(off) });
            }
        }
        None
    }

    /// Translate a guest physical address range inside a single memory region.
    pub fn gpa_to_ptr_mut(&self, gpa: u64, len: usize) -> Option<*mut u8> {
        let len_u64 = u64::try_from(len).ok()?;
        let end = gpa.checked_add(len_u64)?;
        for r in &self.regions {
            let r_end = r.guest_phys_addr.checked_add(r.memory_size)?;
            if gpa >= r.guest_phys_addr && end <= r_end {
                let off = usize::try_from(gpa - r.guest_phys_addr).ok()?;
                return Some(unsafe { r.region_ptr.add(off) });
            }
        }
        None
    }

    /// Read bytes from guest physical memory (handles multi-region boundaries).
    pub fn read_gpa(&self, mut gpa: u64, mut dst: &mut [u8]) -> Option<()> {
        while !dst.is_empty() {
            let mut progressed = false;
            for r in &self.regions {
                let r_end = r.guest_phys_addr.checked_add(r.memory_size)?;
                if gpa >= r.guest_phys_addr && gpa < r_end {
                    let off = (gpa - r.guest_phys_addr) as usize;
                    let avail = usize::try_from(r_end - gpa).unwrap_or(usize::MAX);
                    let chunk = dst.len().min(avail);
                    unsafe {
                        ptr::copy_nonoverlapping(r.region_ptr.add(off), dst.as_mut_ptr(), chunk);
                    }
                    gpa = gpa.checked_add(chunk as u64)?;
                    dst = &mut dst[chunk..];
                    progressed = true;
                    break;
                }
            }
            if !progressed {
                return None;
            }
        }
        Some(())
    }
}

struct ResolvedRing {
    memory: Arc<()>,
    desc: *mut u8,
    avail: *mut u8,
    used: *mut u8,
}

// SAFETY: Dereferencing requires a borrow of the original, non-Sync GuestMemory.
// Moving these cached addresses alone grants no access to the mapping.
unsafe impl Send for ResolvedRing {}

#[derive(Default)]
pub struct SplitVring {
    size: u16,
    pub desc_addr: u64,
    pub avail_addr: u64,
    pub used_addr: u64,
    resolved: Option<ResolvedRing>,
    pub next_avail: u16,
    last_used: u16,
    pub enabled: bool,
    pub kick_fd: Option<OwnedFd>,
    pub call_fd: Option<OwnedFd>,
}

impl SplitVring {
    pub fn size(&self) -> u16 {
        self.size
    }

    pub fn set_size(&mut self, size: u16) -> io::Result<()> {
        if !size.is_power_of_two() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid vring size",
            ));
        }
        if self.size != size {
            self.resolved = None;
            self.size = size;
        }
        Ok(())
    }

    pub fn reset(&mut self) {
        self.resolved = None;
        self.desc_addr = 0;
        self.avail_addr = 0;
        self.used_addr = 0;
        self.next_avail = 0;
        self.last_used = 0;
        self.enabled = false;
        self.kick_fd = None;
        self.call_fd = None;
    }

    pub fn set_addrs(
        &mut self,
        mem: &GuestMemory,
        desc_hva: u64,
        used_hva: u64,
        avail_hva: u64,
    ) -> io::Result<()> {
        if self.size == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid vring size {}", self.size),
            ));
        }
        self.desc_addr = desc_hva;
        self.used_addr = used_hva;
        self.avail_addr = avail_hva;
        self.resolve_ptrs(mem)
    }

    pub fn resolve_ptrs(&mut self, mem: &GuestMemory) -> io::Result<()> {
        self.resolved = None;
        if self.size == 0 || self.desc_addr == 0 {
            return Ok(());
        }
        let n = usize::from(self.size);
        let desc_bytes = n * std::mem::size_of::<VringDesc>();
        let avail_bytes = 4 + n * 2;
        let used_bytes = 4 + n * std::mem::size_of::<VringUsedElem>();

        let desc_ptr = mem
            .hva_to_ptr_mut(self.desc_addr, desc_bytes)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bad vring desc addr"))?;
        let avail_ptr = mem
            .hva_to_ptr_mut(self.avail_addr, avail_bytes)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bad vring avail addr"))?;
        let used_ptr = mem
            .hva_to_ptr_mut(self.used_addr, used_bytes)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bad vring used addr"))?;

        // Check backend addresses because the mapping offset can change alignment.
        if !desc_ptr.cast::<VringDesc>().is_aligned()
            || !avail_ptr.cast::<AtomicU16>().is_aligned()
            || !used_ptr.cast::<VringUsedElem>().is_aligned()
            || !used_ptr.cast::<AtomicU16>().is_aligned()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "misaligned vring",
            ));
        }

        self.resolved = Some(ResolvedRing {
            memory: Arc::clone(&mem.identity),
            desc: desc_ptr,
            avail: avail_ptr,
            used: used_ptr,
        });
        // Sync last_used with guest's used->idx when reconnecting or restoring base.
        let used_idx_ptr = unsafe { used_ptr.add(2).cast::<AtomicU16>() };
        self.last_used = unsafe { (&*used_idx_ptr).load(Ordering::Acquire) };
        Ok(())
    }

    pub fn is_ready(&self) -> bool {
        self.enabled && self.resolved.is_some()
    }

    fn ring_for(&self, mem: &GuestMemory) -> Option<&ResolvedRing> {
        self.resolved
            .as_ref()
            .filter(|ring| Arc::ptr_eq(&ring.memory, &mem.identity))
    }

    pub fn drain_kick(&self) {
        use std::os::fd::AsRawFd;
        let Some(fd) = &self.kick_fd else {
            return;
        };
        let mut pfd = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let mut val = 0u64;
        loop {
            let ready = unsafe { libc::poll(&mut pfd, 1, 0) };
            if ready < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if ready == 0 || (pfd.revents & libc::POLLIN) == 0 {
                break;
            }
            let n = unsafe { libc::read(fd.as_raw_fd(), (&mut val as *mut u64).cast(), 8) };
            if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
    }

    pub fn pop_avail<'m>(&mut self, mem: &'m GuestMemory) -> io::Result<Option<DescChain<'m>>> {
        if !self.is_ready() {
            return Ok(None);
        }
        let ring = self.ring_for(mem).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "vring memory table changed")
        })?;
        let avail_ptr = ring.avail;
        let desc_table = ring.desc.cast::<VringDesc>();
        let avail_idx_atomic = unsafe { &*(avail_ptr.add(2).cast::<AtomicU16>()) };
        let avail_idx = avail_idx_atomic.load(Ordering::Acquire);
        if self.next_avail == avail_idx {
            return Ok(None);
        }

        let mask = self.size - 1;
        let ring_slot = usize::from(self.next_avail & mask);
        let head = unsafe {
            let entry_ptr = avail_ptr.add(4 + ring_slot * 2).cast::<u16>();
            ptr::read_volatile(entry_ptr)
        };
        self.next_avail = self.next_avail.wrapping_add(1);

        if head >= self.size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("out-of-range descriptor head {head} >= {}", self.size),
            ));
        }

        let mut readable = Vec::new();
        let mut writable = Vec::new();

        let mut idx = head;
        let mut steps = 0usize;
        loop {
            steps += 1;
            if steps > usize::from(self.size) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "descriptor loop in virtqueue",
                ));
            }
            if idx >= self.size {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "descriptor next index out of range",
                ));
            }
            let desc = unsafe { ptr::read_volatile(desc_table.add(usize::from(idx))) };
            if desc.flags & VRING_DESC_F_INDIRECT != 0 {
                let count = desc.len as usize / std::mem::size_of::<VringDesc>();
                if count == 0 || (desc.len as usize) % std::mem::size_of::<VringDesc>() != 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "bad indirect descriptor table size",
                    ));
                }
                let mut ind_idx = 0u16;
                let mut ind_steps = 0usize;
                loop {
                    ind_steps += 1;
                    if ind_steps > count || usize::from(ind_idx) >= count {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "bad indirect descriptor chain",
                        ));
                    }
                    let mut buf = [0u8; std::mem::size_of::<VringDesc>()];
                    let off = u64::from(ind_idx) * std::mem::size_of::<VringDesc>() as u64;
                    let gpa = desc.addr.checked_add(off).ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidData, "indirect addr overflow")
                    })?;
                    mem.read_gpa(gpa, &mut buf).ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidData, "indirect desc unmapped")
                    })?;
                    let idesc = unsafe { ptr::read_unaligned(buf.as_ptr().cast::<VringDesc>()) };
                    if idesc.flags & VRING_DESC_F_INDIRECT != 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "nested indirect descriptor",
                        ));
                    }
                    push_segment(mem, &idesc, &mut readable, &mut writable)?;
                    if idesc.flags & VRING_DESC_F_NEXT == 0 {
                        break;
                    }
                    ind_idx = idesc.next;
                }
            } else {
                push_segment(mem, &desc, &mut readable, &mut writable)?;
            }

            if desc.flags & VRING_DESC_F_NEXT == 0 {
                break;
            }
            idx = desc.next;
        }

        Ok(Some(DescChain {
            _memory: mem,
            head,
            readable,
            writable,
        }))
    }

    pub fn push_used(&mut self, mem: &GuestMemory, head: u16, len: u32) {
        let Some(used_ptr) = self.ring_for(mem).map(|ring| ring.used) else {
            return;
        };
        let mask = self.size - 1;
        let slot = usize::from(self.last_used & mask);
        unsafe {
            let elem_ptr = used_ptr
                .add(4 + slot * std::mem::size_of::<VringUsedElem>())
                .cast::<VringUsedElem>();
            ptr::write_volatile(
                elem_ptr,
                VringUsedElem {
                    id: u32::from(head),
                    len,
                },
            );
            let next_used = self.last_used.wrapping_add(1);
            let used_idx_atomic = &*(used_ptr.add(2).cast::<AtomicU16>());
            used_idx_atomic.store(next_used, Ordering::Release);
            self.last_used = next_used;
        }
    }

    pub fn signal_used(&self, mem: &GuestMemory) {
        use std::os::fd::AsRawFd;
        let Some(avail_ptr) = self.ring_for(mem).map(|ring| ring.avail) else {
            return;
        };
        let Some(call_fd) = &self.call_fd else {
            return;
        };
        fence(Ordering::SeqCst);
        let flags = unsafe { (&*avail_ptr.cast::<AtomicU16>()).load(Ordering::Acquire) };
        if flags & VRING_AVAIL_F_NO_INTERRUPT == 0 {
            let val: u64 = 1;
            unsafe {
                libc::write(call_fd.as_raw_fd(), (&val as *const u64).cast(), 8);
            }
        }
    }
}

fn push_segment(
    mem: &GuestMemory,
    desc: &VringDesc,
    readable: &mut Vec<(*mut u8, usize)>,
    writable: &mut Vec<(*mut u8, usize)>,
) -> io::Result<()> {
    let len = desc.len as usize;
    if len == 0 {
        return Ok(());
    }
    let ptr = mem.gpa_to_ptr_mut(desc.addr, len).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unmapped descriptor GPA {:#x} len {}", desc.addr, len),
        )
    })?;
    if desc.flags & VRING_DESC_F_WRITE != 0 {
        writable.push((ptr, len));
    } else {
        readable.push((ptr, len));
    }
    Ok(())
}

pub struct DescChain<'m> {
    _memory: &'m GuestMemory,
    pub head: u16,
    readable: Vec<(*mut u8, usize)>,
    writable: Vec<(*mut u8, usize)>,
}

impl DescChain<'_> {
    pub fn split(&self) -> (Reader<'_>, Writer<'_>) {
        (
            Reader {
                segs: &self.readable,
                seg_idx: 0,
                seg_off: 0,
            },
            Writer {
                segs: &self.writable,
                seg_idx: 0,
                seg_off: 0,
                written: 0,
            },
        )
    }
}

pub struct Reader<'a> {
    segs: &'a [(*mut u8, usize)],
    seg_idx: usize,
    seg_off: usize,
}

impl<'a> Reader<'a> {
    pub fn remaining(&self) -> usize {
        if self.seg_idx >= self.segs.len() {
            return 0;
        }
        let first = self.segs[self.seg_idx].1 - self.seg_off;
        let rest: usize = self.segs[self.seg_idx + 1..].iter().map(|s| s.1).sum();
        first + rest
    }

    pub fn read_exact(&mut self, mut dst: &mut [u8]) -> io::Result<()> {
        while !dst.is_empty() {
            if self.seg_idx >= self.segs.len() {
                return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
            }
            let (base, len) = self.segs[self.seg_idx];
            let avail = len - self.seg_off;
            if avail == 0 {
                self.seg_idx += 1;
                self.seg_off = 0;
                continue;
            }
            let n = avail.min(dst.len());
            unsafe {
                ptr::copy_nonoverlapping(base.add(self.seg_off), dst.as_mut_ptr(), n);
            }
            dst = &mut dst[n..];
            self.seg_off += n;
            if self.seg_off == len {
                self.seg_idx += 1;
                self.seg_off = 0;
            }
        }
        Ok(())
    }

    pub fn read_pod<T: crate::pod::Pod>(&mut self) -> io::Result<T> {
        self.read_pod_with_prefix(&[])
    }

    /// Reconstruct a `Pod` struct whose leading bytes were already read into `prefix`.
    pub fn read_pod_with_prefix<T: crate::pod::Pod>(&mut self, prefix: &[u8]) -> io::Result<T> {
        let total = std::mem::size_of::<T>();
        if prefix.len() > total {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "prefix exceeds Pod struct size",
            ));
        }
        crate::pod::fill_pod(|bytes| {
            let (head, tail) = bytes.split_at_mut(prefix.len());
            head.copy_from_slice(prefix);
            self.read_exact(tail)
        })
    }
}

pub struct Writer<'a> {
    segs: &'a [(*mut u8, usize)],
    seg_idx: usize,
    seg_off: usize,
    written: usize,
}

impl<'a> Writer<'a> {
    pub fn written(&self) -> u32 {
        self.written as u32
    }

    pub fn available(&self) -> usize {
        if self.seg_idx >= self.segs.len() {
            return 0;
        }
        let first = self.segs[self.seg_idx].1 - self.seg_off;
        let rest: usize = self.segs[self.seg_idx + 1..].iter().map(|s| s.1).sum();
        first + rest
    }

    pub fn write_all(&mut self, mut src: &[u8]) -> io::Result<()> {
        while !src.is_empty() {
            if self.seg_idx >= self.segs.len() {
                return Err(io::Error::from(io::ErrorKind::WriteZero));
            }
            let (base, len) = self.segs[self.seg_idx];
            let avail = len - self.seg_off;
            if avail == 0 {
                self.seg_idx += 1;
                self.seg_off = 0;
                continue;
            }
            let n = avail.min(src.len());
            unsafe {
                ptr::copy_nonoverlapping(src.as_ptr(), base.add(self.seg_off), n);
            }
            src = &src[n..];
            self.seg_off += n;
            self.written += n;
            if self.seg_off == len {
                self.seg_idx += 1;
                self.seg_off = 0;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;
    use std::os::fd::{AsFd, FromRawFd};

    fn make_memfd(size: usize) -> OwnedFd {
        let raw = unsafe { libc::memfd_create(c"vring-test".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(raw >= 0);
        let mut f = unsafe { File::from_raw_fd(raw) };
        f.write_all(&vec![0u8; size]).unwrap();
        f.into()
    }

    #[test]
    fn ring_requires_current_memory_and_validated_size() {
        let memory = || GuestMemory::from_in_memory_regions(&[(0, 4096, 0x1000)]).unwrap();
        let original = memory();
        let replacement = memory();
        let mut queue = SplitVring::default();
        queue.set_size(8).unwrap();
        queue.set_addrs(&original, 0x1000, 0x1100, 0x1200).unwrap();
        queue.enabled = true;
        assert!(queue.pop_avail(&replacement).is_err());
        queue.push_used(&replacement, 0, 1);
        let mut idx = [0; 2];
        original.read_gpa(0x102, &mut idx).unwrap();
        assert_eq!(idx, [0; 2]);

        drop(original);
        queue.resolve_ptrs(&replacement).unwrap();
        assert!(queue.is_ready());
        assert!(queue.set_size(0).is_err());
        assert!(queue.set_size(3).is_err());
        assert_eq!(queue.size(), 8);
        queue.set_size(512).unwrap();
        assert!(!queue.is_ready());
        queue.push_used(&replacement, 0, 1);
        replacement.read_gpa(0x102, &mut idx).unwrap();
        assert_eq!(idx, [0; 2]);
        assert!(queue.resolve_ptrs(&replacement).is_err());
        assert!(!queue.is_ready());

        queue.set_size(8).unwrap();
        queue.resolve_ptrs(&replacement).unwrap();
        assert!(queue.is_ready());
        assert!(
            queue
                .set_addrs(&replacement, 0x1001, 0x1100, 0x1200)
                .is_err()
        );
        assert!(!queue.is_ready());
        queue
            .set_addrs(&replacement, 0x1000, 0x1100, 0x1200)
            .unwrap();
        queue.set_addrs(&replacement, 0, 0, 0).unwrap();
        assert!(!queue.is_ready());
    }

    #[test]
    fn rejects_misaligned_translated_ring_addresses() {
        let fd = make_memfd(8192);
        let mem = GuestMemory::from_mmap_regions(&[(0, 4096, 0x1000, 1, fd.as_fd())]).unwrap();
        let mut queue = SplitVring::default();
        queue.set_size(8).unwrap();
        queue.enabled = true;
        // A one-byte mmap offset makes the translated addresses one byte higher.
        for (desc, used, avail) in [
            (0x1100, 0x11ff, 0x12ff),
            (0x10ff, 0x1201, 0x12ff),
            (0x10ff, 0x11ff, 0x1300),
        ] {
            let error = queue.set_addrs(&mem, desc, used, avail).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert!(!queue.is_ready());
        }
        queue.set_addrs(&mem, 0x10ff, 0x11ff, 0x12ff).unwrap();
        assert!(queue.is_ready());
    }

    #[test]
    fn pod_reads_handle_prefixes_and_short_segments() {
        let mut data = [3u8, 4, 5, 6];
        let segments = [(data.as_mut_ptr(), 1), (data[1..].as_mut_ptr(), 3)];
        let mut reader = Reader {
            segs: &segments,
            seg_idx: 0,
            seg_off: 0,
        };
        assert_eq!(
            reader
                .read_pod_with_prefix::<u16>(&[0; 3])
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            reader
                .read_pod_with_prefix::<u16>(&[1, 2])
                .unwrap()
                .to_ne_bytes(),
            [1, 2]
        );
        assert_eq!(
            reader
                .read_pod_with_prefix::<u32>(&[1, 2])
                .unwrap()
                .to_ne_bytes(),
            [1, 2, 3, 4]
        );
        assert_eq!(reader.read_pod::<u16>().unwrap().to_ne_bytes(), [5, 6]);
        assert_eq!(
            reader.read_pod::<u8>().unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn split_vring_direct_and_indirect_chains() {
        let fd = make_memfd(65536);
        let mem = GuestMemory::from_mmap_regions(&[(0x1000_0000, 65536, 0x7f00_0000_0000, 0, fd.as_fd())])
            .unwrap();

        let mut vq = SplitVring::default();
        vq.set_size(16).unwrap();
        // Set desc=0x0, avail=0x1000, used=0x2000 via frontend HVA!
        vq.set_addrs(&mem, 0x7f00_0000_0000, 0x7f00_0000_2000, 0x7f00_0000_1000)
            .unwrap();
        vq.enabled = true;

        // Place payload at GPA 0x1000_4000, response buffer at GPA 0x1000_5000.
        let req_ptr = mem.gpa_to_ptr_mut(0x1000_4000, 16).unwrap();
        unsafe {
            ptr::copy_nonoverlapping(b"hello_virtio_gpu".as_ptr(), req_ptr, 16);
        }

        // Write descriptor 0 (read) -> descriptor 1 (write).
        let desc_base = mem.hva_to_ptr_mut(0x7f00_0000_0000, 256).unwrap().cast::<VringDesc>();
        unsafe {
            ptr::write(
                desc_base.add(0),
                VringDesc {
                    addr: 0x1000_4000,
                    len: 16,
                    flags: VRING_DESC_F_NEXT,
                    next: 1,
                },
            );
            ptr::write(
                desc_base.add(1),
                VringDesc {
                    addr: 0x1000_5000,
                    len: 32,
                    flags: VRING_DESC_F_WRITE,
                    next: 0,
                },
            );
        }

        // Indirect chain at GPA 0x1000_6000 referenced by desc 2.
        let ind_ptr = mem.gpa_to_ptr_mut(0x1000_6000, 32).unwrap().cast::<VringDesc>();
        unsafe {
            ptr::write(
                ind_ptr.add(0),
                VringDesc {
                    addr: 0x1000_4000,
                    len: 5,
                    flags: VRING_DESC_F_NEXT,
                    next: 1,
                },
            );
            ptr::write(
                ind_ptr.add(1),
                VringDesc {
                    addr: 0x1000_5020,
                    len: 8,
                    flags: VRING_DESC_F_WRITE,
                    next: 0,
                },
            );
            ptr::write(
                desc_base.add(2),
                VringDesc {
                    addr: 0x1000_6000,
                    len: 32,
                    flags: VRING_DESC_F_INDIRECT,
                    next: 0,
                },
            );
        }

        // Publish heads 0 and 2 in avail ring.
        let avail_ptr = mem.hva_to_ptr_mut(0x7f00_0000_1000, 64).unwrap();
        unsafe {
            ptr::write(avail_ptr.add(4).cast::<u16>(), 0u16);
            ptr::write(avail_ptr.add(6).cast::<u16>(), 2u16);
            (&*avail_ptr.add(2).cast::<AtomicU16>()).store(2, Ordering::Release);
        }

        let c0 = vq.pop_avail(&mem).unwrap().unwrap();
        assert_eq!(c0.head, 0);
        {
            let (mut r, mut w) = c0.split();
            let mut got = [0u8; 16];
            r.read_exact(&mut got).unwrap();
            assert_eq!(&got, b"hello_virtio_gpu");
            w.write_all(b"OK!").unwrap();
            assert_eq!(w.written(), 3);
        }
        vq.push_used(&mem, c0.head, 3);

        let c1 = vq.pop_avail(&mem).unwrap().unwrap();
        assert_eq!(c1.head, 2);
        {
            let (mut r, mut w) = c1.split();
            let mut got = [0u8; 5];
            r.read_exact(&mut got).unwrap();
            assert_eq!(&got, b"hello");
            w.write_all(b"DONE").unwrap();
        }
        vq.push_used(&mem, c1.head, 4);
        assert!(vq.pop_avail(&mem).unwrap().is_none());

        let used_ptr = mem.hva_to_ptr_mut(0x7f00_0000_2000, 64).unwrap();
        let used_idx = unsafe { (&*used_ptr.add(2).cast::<AtomicU16>()).load(Ordering::Acquire) };
        assert_eq!(used_idx, 2);
        let resp = mem.gpa_to_ptr_mut(0x1000_5000, 64).unwrap();
        assert_eq!(unsafe { std::slice::from_raw_parts(resp, 3) }, b"OK!");
        assert_eq!(unsafe { std::slice::from_raw_parts(resp.add(0x20), 4) }, b"DONE");
    }

    #[test]
    fn in_memory_regions_translation_and_vring_roundtrip() {
        assert!(GuestMemory::from_in_memory_regions(&[(0x1000, 0, 0x2000)]).is_err());

        // Two adjacent GPA regions (16 KiB + 16 KiB) mapped at distinct HVAs.
        let mem = GuestMemory::from_in_memory_regions(&[
            (0x1000_0000, 16384, 0x7f00_0000_0000),
            (0x1000_4000, 16384, 0x7f00_1000_0000),
        ])
        .unwrap();
        assert!(!mem.is_empty());

        // Cross-region single-region gpa_to_ptr_mut fails, while read_gpa bridges across boundary.
        assert!(mem.gpa_to_ptr_mut(0x1000_3ff8, 16).is_none());
        let p0 = mem.gpa_to_ptr_mut(0x1000_3ff8, 8).unwrap();
        let p1 = mem.gpa_to_ptr_mut(0x1000_4000, 8).unwrap();
        unsafe {
            ptr::copy_nonoverlapping(b"ABCDEFGH".as_ptr(), p0, 8);
            ptr::copy_nonoverlapping(b"IJKLMNOP".as_ptr(), p1, 8);
        }
        let mut bridged = [0u8; 16];
        mem.read_gpa(0x1000_3ff8, &mut bridged).unwrap();
        assert_eq!(&bridged, b"ABCDEFGHIJKLMNOP");

        // In-memory SplitVring roundtrip using HVA/GPA inside region 0 & region 1.
        let mut vq = SplitVring::default();
        vq.set_size(8).unwrap();
        vq.set_addrs(
            &mem,
            0x7f00_0000_0000,
            0x7f00_0000_2000,
            0x7f00_0000_1000,
        )
        .unwrap();
        vq.enabled = true;

        let req_ptr = mem.gpa_to_ptr_mut(0x1000_4100, 12).unwrap();
        unsafe { ptr::copy_nonoverlapping(b"in_mem_vring".as_ptr(), req_ptr, 12) };
        let desc_base = mem.hva_to_ptr_mut(0x7f00_0000_0000, 128).unwrap().cast::<VringDesc>();
        unsafe {
            ptr::write(
                desc_base.add(0),
                VringDesc {
                    addr: 0x1000_4100,
                    len: 12,
                    flags: VRING_DESC_F_NEXT,
                    next: 1,
                },
            );
            ptr::write(
                desc_base.add(1),
                VringDesc {
                    addr: 0x1000_4200,
                    len: 16,
                    flags: VRING_DESC_F_WRITE,
                    next: 0,
                },
            );
            let avail_ptr = mem.hva_to_ptr_mut(0x7f00_0000_1000, 32).unwrap();
            ptr::write(avail_ptr.add(4).cast::<u16>(), 0u16);
            (&*avail_ptr.add(2).cast::<AtomicU16>()).store(1, Ordering::Release);
        }

        let chain = vq.pop_avail(&mem).unwrap().unwrap();
        let (mut r, mut w) = chain.split();
        let mut got = [0u8; 12];
        r.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"in_mem_vring");
        w.write_all(b"OK").unwrap();
        vq.push_used(&mem, chain.head, w.written());

        let used_ptr = mem.hva_to_ptr_mut(0x7f00_0000_2000, 32).unwrap();
        let used_idx = unsafe { (&*used_ptr.add(2).cast::<AtomicU16>()).load(Ordering::Acquire) };
        assert_eq!(used_idx, 1);
    }
}
