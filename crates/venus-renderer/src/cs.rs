//! Venus command stream encoder, decoder, temporary pool, and wire helpers.

use libc::c_char;
use std::alloc::{self, Layout};
use std::any::Any;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// 1 GiB cap matching `VKR_CS_DECODER_TEMP_POOL_MAX_SIZE`.
const TEMP_POOL_MAX_SIZE: usize = 1024 * 1024 * 1024;
const TEMP_POOL_MIN_BUF_SIZE: usize = 4096;

/// Handle validation & resolution interface backed by the context's `ObjectTable`.
pub trait HandleLookup {
    /// Returns `true` if `id == 0` or `id` exists in the table with matching `VkObjectType`.
    fn validate_handle(&self, id: u64, obj_type: i32) -> bool;

    /// Resolves a previously validated `id` to its host Vulkan handle (`0` when `id == 0`).
    fn resolve_handle(&self, id: u64, obj_type: i32) -> u64;

    /// Produces a human-readable reason why `validate_handle(id, obj_type)` failed.
    #[cold]
    fn describe_invalid_handle(&self, id: u64, obj_type: i32) -> String {
        format!("id={id} expected_type={obj_type}")
    }
}

/// Null lookup used in unit tests and places where object table isn't involved.
pub struct NoopHandleLookup;

impl HandleLookup for NoopHandleLookup {
    fn validate_handle(&self, _id: u64, _obj_type: i32) -> bool {
        true
    }

    fn resolve_handle(&self, id: u64, _obj_type: i32) -> u64 {
        id
    }
}

#[inline]
fn align8(n: usize) -> usize {
    (n + 7) & !7
}

/// Heap-allocated 8-byte-aligned bump slab backing [`CsDecoder`]'s temporary pool.
///
/// Wrapped in `Arc` so command-buffer recording workarounds (e.g., NVIDIA drivers
/// retaining raw pointers into `vkCmdDecodeVideoKHR`'s `pDecodeInfo->pNext` chain
/// until `vkQueueSubmit2`) can pin the exact addresses until command-buffer reset.
pub struct TempSlab {
    ptr: *mut u8,
    len: usize,
}

unsafe impl Send for TempSlab {}
unsafe impl Sync for TempSlab {}

impl TempSlab {
    fn new(len: usize) -> Option<Arc<Self>> {
        let layout = Layout::from_size_align(len, 8).ok()?;
        // SAFETY: `len` is non-zero and 8-byte aligned.
        let ptr = unsafe { alloc::alloc_zeroed(layout) };
        if ptr.is_null() {
            return None;
        }
        Some(Arc::new(Self { ptr, len }))
    }
}

impl Drop for TempSlab {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` was allocated by `TempSlab::new` with the same layout.
        unsafe {
            let layout = Layout::from_size_align_unchecked(self.len, 8);
            alloc::dealloc(self.ptr, layout);
        }
    }
}

struct TempPool {
    buffers: Vec<Arc<TempSlab>>,
    total_size: usize,
    cur_buf_idx: usize,
    cur_byte: *mut u8,
    end_byte: *mut u8,
    reset_byte: *mut u8,
    reset_buf_idx: usize,
    retain_start_idx: usize,
    sealed: bool,
}

unsafe impl Send for TempPool {}

impl TempPool {
    fn new() -> Self {
        Self {
            buffers: Vec::new(),
            total_size: 0,
            cur_buf_idx: 0,
            cur_byte: ptr::null_mut(),
            end_byte: ptr::null_mut(),
            reset_byte: ptr::null_mut(),
            reset_buf_idx: 0,
            retain_start_idx: 0,
            sealed: false,
        }
    }

    fn grow(&mut self, needed: usize) -> bool {
        let mut next = if self.sealed {
            self.sealed = false;
            needed.max(TEMP_POOL_MIN_BUF_SIZE)
        } else {
            let cur_buf_size = if let Some(b) = self.buffers.last() {
                b.len
            } else {
                0
            };
            if cur_buf_size == 0 {
                TEMP_POOL_MIN_BUF_SIZE
            } else {
                match cur_buf_size.checked_mul(2) {
                    Some(v) => v,
                    None => return false,
                }
            }
        };
        while next < needed {
            next = match next.checked_mul(2) {
                Some(v) => v,
                None => return false,
            };
        }
        let next = align8(next);
        if next > TEMP_POOL_MAX_SIZE.saturating_sub(self.total_size) {
            return false;
        }
        let Some(buf) = TempSlab::new(next) else {
            return false;
        };
        let base = buf.ptr;
        self.buffers.push(buf);
        self.cur_buf_idx = self.buffers.len() - 1;
        self.total_size += next;
        self.reset_buf_idx = self.cur_buf_idx;
        self.reset_byte = base;
        self.cur_byte = base;
        self.end_byte = unsafe { base.add(next) };
        true
    }

    #[inline]
    fn alloc_raw(&mut self, size: usize) -> *mut u8 {
        if size > TEMP_POOL_MAX_SIZE {
            return ptr::null_mut();
        }
        let aligned = align8(size.max(1));
        let avail = if self.cur_byte.is_null() {
            0
        } else {
            self.end_byte as usize - self.cur_byte as usize
        };
        if aligned > avail && !self.grow(aligned) {
            return ptr::null_mut();
        }
        let p = self.cur_byte;
        self.cur_byte = unsafe { p.add(aligned) };
        unsafe { ptr::write_bytes(p, 0, aligned) };
        p
    }

    #[inline]
    fn reset(&mut self) {
        self.cur_buf_idx = self.reset_buf_idx;
        if let Some(b) = self.buffers.get(self.cur_buf_idx) {
            let base = b.ptr;
            self.cur_byte = self.reset_byte;
            self.end_byte = unsafe { base.add(b.len) };
        } else {
            self.cur_byte = ptr::null_mut();
            self.end_byte = ptr::null_mut();
        }
    }

    fn clear_all(&mut self) {
        self.buffers.clear();
        self.total_size = 0;
        self.cur_buf_idx = 0;
        self.reset_buf_idx = 0;
        self.retain_start_idx = 0;
        self.reset_byte = ptr::null_mut();
        self.cur_byte = ptr::null_mut();
        self.end_byte = ptr::null_mut();
        self.sealed = false;
    }

    fn gc(&mut self) {
        if self.buffers.is_empty() {
            return;
        }
        if self.sealed {
            self.clear_all();
            return;
        }
        if self.buffers.len() > 1 {
            let last = self.buffers.pop().unwrap();
            self.buffers.clear();
            self.buffers.push(last);
        }
        if Arc::strong_count(&self.buffers[0]) > 1 {
            self.clear_all();
            return;
        }
        let b = &self.buffers[0];
        let base = b.ptr;
        let len_bytes = b.len;
        self.cur_buf_idx = 0;
        self.reset_buf_idx = 0;
        self.retain_start_idx = 0;
        self.reset_byte = base;
        self.cur_byte = base;
        self.end_byte = unsafe { base.add(len_bytes) };
        self.total_size = len_bytes;
    }
}

struct SavedDecoderState {
    cur: *const u8,
    end: *const u8,
    buf_count: usize,
    reset_buf_idx: usize,
    reset_byte: *mut u8,
}

unsafe impl Send for SavedDecoderState {}

pub struct CsDecoder {
    fatal: Arc<AtomicBool>,
    pool: TempPool,
    saved: Option<SavedDecoderState>,
    cur: *const u8,
    end: *const u8,
}

unsafe impl Send for CsDecoder {}

impl CsDecoder {
    pub fn new(fatal: Arc<AtomicBool>) -> Self {
        Self {
            fatal,
            pool: TempPool::new(),
            saved: None,
            cur: ptr::null(),
            end: ptr::null(),
        }
    }

    #[inline]
    pub fn set_fatal(&self) {
        self.fatal.store(true, Ordering::Relaxed);
    }

    #[inline]
    pub fn get_fatal(&self) -> bool {
        self.fatal.load(Ordering::Relaxed)
    }

    #[cold]
    #[inline(never)]
    fn fail_handle(&self, lookup: &dyn HandleLookup, id: u64, obj_type: i32) {
        if !self.get_fatal() {
            eprintln!(
                "venus: CS fatal: invalid handle ({}) remaining={}",
                lookup.describe_invalid_handle(id, obj_type),
                self.remaining()
            );
            self.set_fatal();
        }
    }

    #[cold]
    #[inline(never)]
    pub fn fail_stype(&self, expected: i32, got: i32) {
        if !self.get_fatal() {
            eprintln!(
                "venus: CS fatal: unexpected sType got={got} expected={expected} remaining={}",
                self.remaining()
            );
            self.set_fatal();
        }
    }

    #[cold]
    #[inline(never)]
    pub fn fail_pnext(&self, parent: &str, stype: i32) {
        if !self.get_fatal() {
            eprintln!(
                "venus: CS fatal: unsupported/unexpected pNext on {parent} stype={stype} remaining={}",
                self.remaining()
            );
            self.set_fatal();
        }
    }

    #[cold]
    #[inline(never)]
    pub fn fail_reason(&self, reason: &str) {
        if !self.get_fatal() {
            eprintln!(
                "venus: CS fatal: {reason} remaining={}",
                self.remaining()
            );
            self.set_fatal();
        }
    }

    #[cold]
    #[inline(never)]
    fn fail_array_size(&self, got: u64, expected: u64) {
        if !self.get_fatal() {
            eprintln!(
                "venus: CS fatal: array size mismatch got={got} expected={expected} remaining={}",
                self.remaining()
            );
            self.set_fatal();
        }
    }

    #[cold]
    #[inline(never)]
    fn fail_underrun(&self, need: usize, remaining: usize) {
        if !self.get_fatal() {
            eprintln!("venus: CS fatal: stream underrun need={need} remaining={remaining}");
            self.set_fatal();
        }
    }

    /// Sets the active input stream.
    ///
    /// # Safety
    /// The range must be readable and valid for pointer arithmetic, and must remain
    /// valid while active or saved. The caller must prevent concurrent writes while
    /// the decoder reads it, including if the decoder moves to another thread.
    /// The range must be disjoint from the decoder's temporary pool.
    #[inline]
    pub unsafe fn set_stream(&mut self, ptr: *const u8, size: usize) {
        self.cur = ptr;
        self.end = unsafe { ptr.add(size) };
    }

    #[inline]
    pub fn has_command(&self) -> bool {
        !self.get_fatal() && (self.cur as usize) < (self.end as usize)
    }

    #[inline]
    pub fn remaining(&self) -> usize {
        if (self.end as usize) >= (self.cur as usize) {
            self.end as usize - self.cur as usize
        } else {
            0
        }
    }

    #[inline]
    pub fn cur_ptr(&self) -> *const u8 {
        self.cur
    }

    #[inline]
    pub fn peek_cmd_type(&self) -> Option<i32> {
        if self.remaining() < 4 {
            return None;
        }
        let mut bytes = [0u8; 4];
        unsafe { ptr::copy_nonoverlapping(self.cur, bytes.as_mut_ptr(), 4) };
        Some(i32::from_le_bytes(bytes))
    }

    #[inline]
    pub fn has_saved_state(&self) -> bool {
        self.saved.is_some()
    }

    pub fn save_state(&mut self) {
        assert!(self.saved.is_none());
        self.saved = Some(SavedDecoderState {
            cur: self.cur,
            end: self.end,
            buf_count: self.pool.buffers.len(),
            reset_buf_idx: self.pool.reset_buf_idx,
            reset_byte: self.pool.reset_byte,
        });
        self.pool.reset_buf_idx = self.pool.cur_buf_idx;
        self.pool.reset_byte = self.pool.cur_byte;
    }

    pub fn restore_state(&mut self) {
        let saved = self.saved.take().expect("no saved decoder state");
        self.cur = saved.cur;
        self.end = saved.end;
        if self.pool.buffers.len() == saved.buf_count {
            self.pool.reset_buf_idx = saved.reset_buf_idx;
            self.pool.reset_byte = saved.reset_byte;
        }
    }

    #[inline]
    pub fn reset_temp_pool(&mut self) {
        self.pool.reset();
    }

    /// Pins all slabs touched by the current decoded command so pointers into
    /// them remain valid until the caller drops the returned handles, and seals
    /// the current slab so subsequent commands cannot overwrite those bytes.
    pub fn retain_active_slabs(&mut self) -> Vec<Arc<TempSlab>> {
        if self.pool.buffers.is_empty() {
            return Vec::new();
        }
        let start = self.pool.retain_start_idx.min(self.pool.buffers.len());
        let retained = self.pool.buffers[start..].to_vec();
        if self.saved.is_none() {
            self.pool.clear_all();
        } else {
            self.pool.cur_byte = self.pool.end_byte;
            self.pool.reset_buf_idx = self.pool.cur_buf_idx;
            self.pool.reset_byte = self.pool.end_byte;
            self.pool.retain_start_idx = self.pool.buffers.len();
            self.pool.sealed = true;
            if let Some(saved) = &mut self.saved {
                saved.buf_count = usize::MAX;
            }
        }
        retained
    }

    pub fn reset(&mut self) {
        self.pool.gc();
        self.saved = None;
        self.cur = ptr::null();
        self.end = ptr::null();
    }

    #[inline]
    pub fn alloc_raw(&mut self, size: usize) -> *mut u8 {
        let p = self.pool.alloc_raw(size);
        if p.is_null() {
            self.fail_reason("temp pool allocation failed");
        }
        p
    }

    #[inline]
    pub fn alloc<T>(&mut self) -> *mut T {
        self.alloc_raw(std::mem::size_of::<T>()).cast::<T>()
    }

    #[inline]
    pub fn alloc_array<T>(&mut self, count: usize) -> *mut T {
        let Some(bytes) = std::mem::size_of::<T>().checked_mul(count) else {
            self.fail_reason("alloc_array size overflow");
            return ptr::null_mut();
        };
        if bytes == 0 {
            // Valid non-null sentinel pointer for 0-element arrays.
            return self.alloc_raw(8).cast::<T>();
        }
        self.alloc_raw(bytes).cast::<T>()
    }

    #[inline]
    pub fn alloc_blob(&mut self, bytes: usize) -> *mut u8 {
        if bytes == 0 {
            return self.alloc_raw(8);
        }
        self.alloc_raw(bytes)
    }

    /// # Safety
    /// For nonzero `val_size`, `dst` must be writable for `val_size` bytes.
    /// It may start at the stream cursor or must be disjoint from the bytes read.
    #[inline]
    unsafe fn peek_bytes(&self, wire_size: usize, dst: *mut u8, val_size: usize) -> bool {
        debug_assert!(val_size <= wire_size);
        let remaining = self.remaining();
        if wire_size > remaining {
            self.fail_underrun(wire_size, remaining);
            if val_size != 0 {
                unsafe { ptr::write_bytes(dst, 0, val_size) };
            }
            return false;
        }
        if self.cur != dst.cast_const() && val_size != 0 {
            unsafe { ptr::copy_nonoverlapping(self.cur, dst, val_size) };
        }
        true
    }

    /// # Safety
    /// The destination must satisfy the requirements of `peek_bytes`.
    #[inline]
    unsafe fn read_bytes(&mut self, wire_size: usize, dst: *mut u8, val_size: usize) -> bool {
        if !unsafe { self.peek_bytes(wire_size, dst, val_size) } {
            return false;
        }
        if wire_size != 0 {
            self.cur = unsafe { self.cur.add(wire_size) };
        }
        true
    }

    #[inline]
    fn read_value<const N: usize>(&mut self, wire_size: usize) -> [u8; N] {
        let mut bytes = [0; N];
        // SAFETY: This stack array is writable and disjoint from the stream.
        unsafe { self.read_bytes(wire_size, bytes.as_mut_ptr(), N) };
        bytes
    }

    #[inline]
    pub fn get_blob_storage(&self, byte_size: usize) -> *const u8 {
        let remaining = self.remaining();
        if byte_size > remaining {
            self.fail_underrun(byte_size, remaining);
            return ptr::null();
        }
        self.cur
    }

    #[inline]
    pub fn read_u8(&mut self) -> u8 {
        self.read_value::<1>(4)[0]
    }

    #[inline]
    pub fn read_i8(&mut self) -> i8 {
        self.read_value::<1>(4)[0] as i8
    }

    #[inline]
    pub fn read_u16(&mut self) -> u16 {
        u16::from_le_bytes(self.read_value(4))
    }

    #[inline]
    pub fn read_i16(&mut self) -> i16 {
        i16::from_le_bytes(self.read_value(4))
    }

    #[inline]
    pub fn read_u32(&mut self) -> u32 {
        u32::from_le_bytes(self.read_value(4))
    }

    #[inline]
    pub fn read_i32(&mut self) -> i32 {
        i32::from_le_bytes(self.read_value(4))
    }

    #[inline]
    pub fn read_f32(&mut self) -> f32 {
        f32::from_bits(self.read_u32())
    }

    #[inline]
    pub fn read_u64(&mut self) -> u64 {
        u64::from_le_bytes(self.read_value(8))
    }

    #[inline]
    pub fn read_i64(&mut self) -> i64 {
        i64::from_le_bytes(self.read_value(8))
    }

    #[inline]
    pub fn read_f64(&mut self) -> f64 {
        f64::from_bits(self.read_u64())
    }

    #[inline]
    pub fn peek_array_size(&self) -> u64 {
        let mut b = [0u8; 8];
        // SAFETY: This stack array is writable and disjoint from the stream.
        unsafe { self.peek_bytes(8, b.as_mut_ptr(), 8) };
        u64::from_le_bytes(b)
    }

    #[inline]
    pub fn read_array_size_unchecked(&mut self) -> u64 {
        self.read_u64()
    }

    #[inline]
    pub fn read_array_size(&mut self, expected: u64) -> u64 {
        let sz = self.read_u64();
        if sz != expected {
            self.fail_array_size(sz, expected);
            0
        } else {
            sz
        }
    }

    #[inline]
    pub fn read_simple_pointer(&mut self) -> bool {
        self.read_u64() != 0
    }

    /// # Safety
    /// The destination must be writable for `count` elements when nonzero.
    /// It must start at the stream cursor or be disjoint from the bytes read.
    unsafe fn read_array<T>(&mut self, dst: *mut T, count: usize) -> bool {
        let Some(bytes) = std::mem::size_of::<T>().checked_mul(count) else {
            self.fail_reason("read_array byte count overflow");
            return false;
        };
        let Some(wire_size) = bytes.checked_next_multiple_of(4) else {
            self.fail_reason("read_array alignment overflow");
            return false;
        };
        unsafe { self.read_bytes(wire_size, dst.cast(), bytes) }
    }

    /// Copies a packed byte array with four-byte wire alignment.
    ///
    /// ```compile_fail
    /// use venus_renderer::cs::CsDecoder;
    ///
    /// fn copy_bytes(decoder: &mut CsDecoder) {
    ///     let mut output = [0u8; 4];
    ///     decoder.read_u8_array(output.as_mut_ptr(), output.len());
    /// }
    /// ```
    ///
    /// # Safety
    /// The destination must be writable for `count` elements when nonzero.
    /// It must start at the stream cursor or be disjoint from the bytes read.
    pub unsafe fn read_u8_array(&mut self, dst: *mut u8, count: usize) {
        unsafe { self.read_array(dst, count) };
    }

    /// # Safety
    /// The destination must be writable for `count` elements when nonzero.
    /// It must start at the stream cursor or be disjoint from the bytes read.
    pub unsafe fn read_i8_array(&mut self, dst: *mut i8, count: usize) {
        unsafe { self.read_array(dst, count) };
    }

    /// # Safety
    /// The destination must be writable for `count` elements when nonzero.
    /// It must start at the stream cursor or be disjoint from the bytes read.
    pub unsafe fn read_u16_array(&mut self, dst: *mut u16, count: usize) {
        unsafe { self.read_array(dst, count) };
    }

    /// # Safety
    /// The destination must be writable for `count` elements when nonzero.
    /// It must start at the stream cursor or be disjoint from the bytes read.
    pub unsafe fn read_i16_array(&mut self, dst: *mut i16, count: usize) {
        unsafe { self.read_array(dst, count) };
    }

    /// # Safety
    /// The destination must be writable for `count` elements when nonzero.
    /// It must start at the stream cursor or be disjoint from the bytes read.
    pub unsafe fn read_u32_array(&mut self, dst: *mut u32, count: usize) {
        unsafe { self.read_array(dst, count) };
    }

    /// # Safety
    /// The destination must be writable for `count` elements when nonzero.
    /// It must start at the stream cursor or be disjoint from the bytes read.
    pub unsafe fn read_i32_array(&mut self, dst: *mut i32, count: usize) {
        unsafe { self.read_array(dst, count) };
    }

    /// # Safety
    /// The destination must be writable for `count` elements when nonzero.
    /// It must start at the stream cursor or be disjoint from the bytes read.
    pub unsafe fn read_f32_array(&mut self, dst: *mut f32, count: usize) {
        unsafe { self.read_array(dst, count) };
    }

    /// # Safety
    /// The destination must be writable for `count` elements when nonzero.
    /// It must start at the stream cursor or be disjoint from the bytes read.
    pub unsafe fn read_u64_array(&mut self, dst: *mut u64, count: usize) {
        unsafe { self.read_array(dst, count) };
    }

    /// # Safety
    /// The destination must be writable for `count` elements when nonzero.
    /// It must start at the stream cursor or be disjoint from the bytes read.
    pub unsafe fn read_i64_array(&mut self, dst: *mut i64, count: usize) {
        unsafe { self.read_array(dst, count) };
    }

    /// # Safety
    /// The destination must be writable for `count` elements when nonzero.
    /// It must start at the stream cursor or be disjoint from the bytes read.
    pub unsafe fn read_f64_array(&mut self, dst: *mut f64, count: usize) {
        unsafe { self.read_array(dst, count) };
    }

    /// # Safety
    /// The destination must be writable for `bytes` bytes when nonzero.
    /// It must start at the stream cursor or be disjoint from the bytes read.
    pub unsafe fn read_blob_array(&mut self, dst: *mut u8, bytes: usize) {
        unsafe { self.read_array(dst, bytes) };
    }

    /// # Safety
    /// For nonzero `size`, the destination must be writable for `size` bytes.
    /// It must start at the stream cursor or be disjoint from the bytes read.
    pub unsafe fn read_char_array_into(&mut self, dst: *mut c_char, size: usize) {
        if size == 0 {
            self.fail_reason("read_char_array_into zero size");
            return;
        }
        if unsafe { self.read_array(dst, size) } {
            unsafe { *dst.add(size - 1) = 0 };
        }
    }

    pub fn read_cstr_temp(&mut self) -> *const c_char {
        let Ok(size) = usize::try_from(self.read_array_size_unchecked()) else {
            self.fail_reason("cstr length exceeds usize");
            return ptr::null();
        };
        if size == 0 {
            self.fail_reason("cstr length is zero");
            return ptr::null();
        }
        let Some(wire) = size.checked_next_multiple_of(4) else {
            self.fail_reason("cstr alignment overflow");
            return ptr::null();
        };
        let remaining = self.remaining();
        if wire > remaining {
            self.fail_underrun(wire, remaining);
            return ptr::null();
        }
        let buf = self.alloc_raw(size);
        if buf.is_null() {
            return ptr::null();
        }
        // SAFETY: The pool reserved size bytes disjoint from the input stream.
        unsafe {
            self.read_bytes(wire, buf, size);
            *buf.add(size - 1) = 0;
        }
        buf.cast::<c_char>()
    }

    #[inline]
    pub fn read_handle_lookup(&mut self, lookup: &dyn HandleLookup, obj_type: i32) -> u64 {
        let id = self.read_u64();
        if !lookup.validate_handle(id, obj_type) {
            self.fail_handle(lookup, id, obj_type);
        }
        id
    }
}

struct EncoderStream {
    res_id: u32,
    owner: Option<Arc<dyn Any + Send + Sync>>,
    base: *mut u8,
    res_size: usize,
    offset: usize,
    size: usize,
    busy: bool,
    cur: *mut u8,
    end: *mut u8,
}

unsafe impl Send for EncoderStream {}

pub struct CsEncoder {
    fatal: Arc<AtomicBool>,
    stream: Mutex<EncoderStream>,
}

unsafe impl Send for CsEncoder {}

impl CsEncoder {
    pub fn new(fatal: Arc<AtomicBool>) -> Self {
        Self {
            fatal,
            stream: Mutex::new(EncoderStream {
                res_id: 0,
                owner: None,
                base: ptr::null_mut(),
                res_size: 0,
                offset: 0,
                size: 0,
                busy: false,
                cur: ptr::null_mut(),
                end: ptr::null_mut(),
            }),
        }
    }

    #[inline]
    pub fn set_fatal(&self) {
        self.fatal.store(true, Ordering::Relaxed);
    }

    /// Binds a mapped reply resource stream.
    ///
    /// # Safety
    /// Caller guarantees `base..base+res_size` remains writable until `check_stream` or `unset_stream`.
    pub unsafe fn set_stream(&self, res_id: u32, base: *mut u8, res_size: usize, offset: usize, size: usize) {
        let mut s = self.stream.lock().unwrap();
        Self::set_stream_locked(&self.fatal, &mut s, res_id, None, base, res_size, offset, size);
    }

    /// Binds a mapped reply resource stream while retaining `owner` until rebound or cleared.
    ///
    /// # Safety
    /// `base..base+res_size` must remain valid and writable for as long as `owner` is alive.
    pub unsafe fn set_stream_owned(
        &self,
        res_id: u32,
        owner: Arc<dyn Any + Send + Sync>,
        base: *mut u8,
        res_size: usize,
        offset: usize,
        size: usize,
    ) {
        let mut s = self.stream.lock().unwrap();
        Self::set_stream_locked(&self.fatal, &mut s, res_id, Some(owner), base, res_size, offset, size);
    }

    fn set_stream_locked(
        fatal: &AtomicBool,
        s: &mut EncoderStream,
        res_id: u32,
        owner: Option<Arc<dyn Any + Send + Sync>>,
        base: *mut u8,
        res_size: usize,
        offset: usize,
        size: usize,
    ) {
        if base.is_null() {
            s.res_id = 0;
            s.owner = None;
            s.base = ptr::null_mut();
            s.res_size = 0;
            s.offset = 0;
            s.size = 0;
            s.cur = ptr::null_mut();
            s.end = ptr::null_mut();
            return;
        }
        if size > res_size || offset > res_size - size {
            fatal.store(true, Ordering::Relaxed);
            return;
        }
        s.res_id = res_id;
        s.owner = owner;
        s.base = base;
        s.res_size = res_size;
        s.offset = offset;
        s.size = size;
        s.end = unsafe { base.add(res_size) };
        Self::seek_locked(fatal, s, 0);
    }

    fn seek_locked(fatal: &AtomicBool, s: &mut EncoderStream, pos: usize) {
        if s.base.is_null() || pos > s.size {
            fatal.store(true, Ordering::Relaxed);
            return;
        }
        s.cur = unsafe { s.base.add(s.offset + pos) };
    }

    pub fn seek_stream(&self, pos: usize) {
        let mut s = self.stream.lock().unwrap();
        Self::seek_locked(&self.fatal, &mut s, pos);
    }

    #[cfg(test)]
    pub(crate) fn position(&self) -> usize {
        let s = self.stream.lock().unwrap();
        unsafe { s.cur.offset_from(s.base.add(s.offset)) as usize }
    }

    pub fn check_stream(&self, res_id: u32) -> bool {
        let mut s = self.stream.lock().unwrap();
        if !s.base.is_null() && s.res_id == res_id {
            if s.busy {
                return false;
            }
            Self::set_stream_locked(&self.fatal, &mut s, 0, None, ptr::null_mut(), 0, 0, 0);
        }
        true
    }

    pub fn acquire(&self) -> Option<CsEncoderGuard<'_>> {
        let mut s = self.stream.lock().unwrap();
        if s.base.is_null() {
            self.set_fatal();
            return None;
        }
        s.busy = true;
        Some(CsEncoderGuard {
            fatal: &self.fatal,
            s,
        })
    }
}

pub struct CsEncoderGuard<'a> {
    fatal: &'a AtomicBool,
    s: MutexGuard<'a, EncoderStream>,
}

impl Drop for CsEncoderGuard<'_> {
    fn drop(&mut self) {
        if !self.s.base.is_null() {
            self.s.busy = false;
        }
    }
}

impl CsEncoderGuard<'_> {
    #[inline]
    pub fn set_fatal(&self) {
        self.fatal.store(true, Ordering::Relaxed);
    }

    #[inline]
    fn remaining(&self) -> usize {
        if (self.s.end as usize) >= (self.s.cur as usize) {
            self.s.end as usize - self.s.cur as usize
        } else {
            0
        }
    }

    #[inline]
    pub fn get_blob_storage(&self, offset: usize, size: usize) -> *mut u8 {
        let Some(end_off) = offset.checked_add(size) else {
            self.set_fatal();
            return ptr::null_mut();
        };
        if end_off > self.remaining() {
            self.set_fatal();
            return ptr::null_mut();
        }
        unsafe { self.s.cur.add(offset) }
    }

    /// # Safety
    /// For nonzero `val_size`, `src` must be readable for `val_size` bytes.
    /// It may start at the stream cursor or must be disjoint from the copy destination.
    #[inline]
    unsafe fn write_bytes(&mut self, wire_size: usize, src: *const u8, val_size: usize) {
        debug_assert!(val_size <= wire_size);
        if wire_size > self.remaining() {
            self.set_fatal();
            return;
        }
        if self.s.cur.cast_const() != src && val_size > 0 {
            unsafe { ptr::copy_nonoverlapping(src, self.s.cur, val_size) };
        }
        if wire_size > val_size {
            unsafe { ptr::write_bytes(self.s.cur.add(val_size), 0, wire_size - val_size) };
        }
        self.s.cur = unsafe { self.s.cur.add(wire_size) };
    }

    #[inline]
    fn write_value(&mut self, wire_size: usize, bytes: &[u8]) {
        // SAFETY: Scalar callers supply a stack slice disjoint from the stream.
        unsafe { self.write_bytes(wire_size, bytes.as_ptr(), bytes.len()) };
    }

    #[inline]
    pub fn write_u8(&mut self, v: u8) {
        self.write_value(4, &[v]);
    }

    #[inline]
    pub fn write_i8(&mut self, v: i8) {
        self.write_value(4, &[v as u8]);
    }

    #[inline]
    pub fn write_u16(&mut self, v: u16) {
        self.write_value(4, &v.to_le_bytes());
    }

    #[inline]
    pub fn write_i16(&mut self, v: i16) {
        self.write_value(4, &v.to_le_bytes());
    }

    #[inline]
    pub fn write_u32(&mut self, v: u32) {
        self.write_value(4, &v.to_le_bytes());
    }

    #[inline]
    pub fn write_i32(&mut self, v: i32) {
        self.write_value(4, &v.to_le_bytes());
    }

    #[inline]
    pub fn write_f32(&mut self, v: f32) {
        self.write_u32(v.to_bits());
    }

    #[inline]
    pub fn write_u64(&mut self, v: u64) {
        self.write_value(8, &v.to_le_bytes());
    }

    #[inline]
    pub fn write_i64(&mut self, v: i64) {
        self.write_value(8, &v.to_le_bytes());
    }

    #[inline]
    pub fn write_f64(&mut self, v: f64) {
        self.write_u64(v.to_bits());
    }

    #[inline]
    pub fn write_array_size(&mut self, size: u64) {
        self.write_u64(size);
    }

    #[inline]
    pub fn write_simple_pointer(&mut self, non_null: bool) -> bool {
        self.write_u64(if non_null { 1 } else { 0 });
        non_null
    }

    /// # Safety
    /// The source must be readable for `count` elements when nonzero.
    /// It must start at the stream cursor or be disjoint from the copy destination.
    unsafe fn write_array<T>(&mut self, src: *const T, count: usize) {
        let Some(bytes) = std::mem::size_of::<T>().checked_mul(count) else {
            self.set_fatal();
            return;
        };
        let Some(wire_size) = bytes.checked_next_multiple_of(4) else {
            self.set_fatal();
            return;
        };
        unsafe { self.write_bytes(wire_size, src.cast(), bytes) };
    }

    /// Copies a packed byte array with four-byte wire alignment.
    ///
    /// ```compile_fail
    /// use venus_renderer::cs::CsEncoderGuard;
    ///
    /// fn copy_bytes(encoder: &mut CsEncoderGuard<'_>) {
    ///     let input = [0u8; 4];
    ///     encoder.write_u8_array(input.as_ptr(), input.len());
    /// }
    /// ```
    ///
    /// # Safety
    /// The source must be readable for `count` elements when nonzero.
    /// It must start at the stream cursor or be disjoint from the copy destination.
    pub unsafe fn write_u8_array(&mut self, src: *const u8, count: usize) {
        unsafe { self.write_array(src, count) };
    }

    /// # Safety
    /// The source must be readable for `count` elements when nonzero.
    /// It must start at the stream cursor or be disjoint from the copy destination.
    pub unsafe fn write_i8_array(&mut self, src: *const i8, count: usize) {
        unsafe { self.write_array(src, count) };
    }

    /// # Safety
    /// The source must be readable for `count` elements when nonzero.
    /// It must start at the stream cursor or be disjoint from the copy destination.
    pub unsafe fn write_u16_array(&mut self, src: *const u16, count: usize) {
        unsafe { self.write_array(src, count) };
    }

    /// # Safety
    /// The source must be readable for `count` elements when nonzero.
    /// It must start at the stream cursor or be disjoint from the copy destination.
    pub unsafe fn write_i16_array(&mut self, src: *const i16, count: usize) {
        unsafe { self.write_array(src, count) };
    }

    /// # Safety
    /// The source must be readable for `count` elements when nonzero.
    /// It must start at the stream cursor or be disjoint from the copy destination.
    pub unsafe fn write_u32_array(&mut self, src: *const u32, count: usize) {
        unsafe { self.write_array(src, count) };
    }

    /// # Safety
    /// The source must be readable for `count` elements when nonzero.
    /// It must start at the stream cursor or be disjoint from the copy destination.
    pub unsafe fn write_i32_array(&mut self, src: *const i32, count: usize) {
        unsafe { self.write_array(src, count) };
    }

    /// # Safety
    /// The source must be readable for `count` elements when nonzero.
    /// It must start at the stream cursor or be disjoint from the copy destination.
    pub unsafe fn write_f32_array(&mut self, src: *const f32, count: usize) {
        unsafe { self.write_array(src, count) };
    }

    /// # Safety
    /// The source must be readable for `count` elements when nonzero.
    /// It must start at the stream cursor or be disjoint from the copy destination.
    pub unsafe fn write_u64_array(&mut self, src: *const u64, count: usize) {
        unsafe { self.write_array(src, count) };
    }

    /// # Safety
    /// The source must be readable for `count` elements when nonzero.
    /// It must start at the stream cursor or be disjoint from the copy destination.
    pub unsafe fn write_i64_array(&mut self, src: *const i64, count: usize) {
        unsafe { self.write_array(src, count) };
    }

    /// # Safety
    /// The source must be readable for `count` elements when nonzero.
    /// It must start at the stream cursor or be disjoint from the copy destination.
    pub unsafe fn write_f64_array(&mut self, src: *const f64, count: usize) {
        unsafe { self.write_array(src, count) };
    }

    /// # Safety
    /// The source must be readable for `bytes` bytes when nonzero.
    /// It must start at the stream cursor or be disjoint from the copy destination.
    pub unsafe fn write_blob_array(&mut self, src: *const u8, bytes: usize) {
        unsafe { self.write_array(src, bytes) };
    }

    /// # Safety
    /// The source must be readable for `size` bytes when nonzero.
    /// It must start at the stream cursor or be disjoint from the copy destination.
    pub unsafe fn write_char_array(&mut self, src: *const c_char, size: usize) {
        unsafe { self.write_array(src, size) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retain_active_slabs_preserves_data_across_reset_nested_and_grow() {
        let fatal = Arc::new(AtomicBool::new(false));
        let mut dec = CsDecoder::new(fatal);

        // 1. Standalone retention (saved.is_none()): retained bytes survive reset/gc & reuse.
        let p0 = dec.alloc::<u64>();
        assert!(!p0.is_null());
        unsafe { *p0 = 0x1122_3344_5566_7788 };
        let retained_standalone = dec.retain_active_slabs();
        assert_eq!(retained_standalone.len(), 1);
        dec.reset_temp_pool();
        dec.reset();

        let p_next = dec.alloc::<u64>();
        assert!(!p_next.is_null());
        assert_ne!(p_next, p0);
        unsafe { *p_next = 0xdead_beef_cafe_babe };
        assert_eq!(unsafe { *p0 }, 0x1122_3344_5566_7788);

        // 2. Nested save_state() / restore_state() with mid-command grow() across multiple slabs.
        dec.reset();
        let outer = dec.alloc::<u64>();
        unsafe { *outer = 0xaaaa_bbbb_cccc_dddd };
        dec.save_state();

        // First inner command allocates part in slab 0 and triggers grow() into slab 1.
        let inner_a = dec.alloc::<u64>();
        unsafe { *inner_a = 0x1234_5678_9abc_def0 };
        let inner_big = dec.alloc_raw(TEMP_POOL_MIN_BUF_SIZE);
        assert!(!inner_big.is_null());
        unsafe { *inner_big.cast::<u64>() = 0xfeed_face_0102_0304 };
        let retained_nested = dec.retain_active_slabs();
        assert!(retained_nested.len() >= 2);
        dec.reset_temp_pool();

        // Subsequent inner command must not overwrite retained slabs or outer args.
        let inner_b = dec.alloc::<u64>();
        assert_ne!(inner_b, inner_a);
        unsafe { *inner_b = 0x9999_8888_7777_6666 };
        dec.reset_temp_pool();

        dec.restore_state();
        dec.reset_temp_pool();
        dec.reset();

        // Overwrite fresh temp pool after gc() and verify retained allocations are intact.
        let fresh = dec.alloc::<u64>();
        unsafe { *fresh = 0x5555_5555_5555_5555 };
        assert_eq!(unsafe { *inner_a }, 0x1234_5678_9abc_def0);
        assert_eq!(unsafe { *inner_big.cast::<u64>() }, 0xfeed_face_0102_0304);
        drop(retained_standalone);
        drop(retained_nested);
    }

    #[test]
    fn decoder_diagnostics_set_fatal_cleanly() {
        struct RejectLookup;
        impl HandleLookup for RejectLookup {
            fn validate_handle(&self, id: u64, _obj_type: i32) -> bool {
                id == 0
            }
            fn resolve_handle(&self, id: u64, _obj_type: i32) -> u64 {
                id
            }
        }

        // 1. read_handle_lookup failure
        let buf = 42u64.to_le_bytes();
        let fatal = Arc::new(AtomicBool::new(false));
        let mut dec = CsDecoder::new(fatal);
        unsafe { dec.set_stream(buf.as_ptr(), buf.len()) };
        assert_eq!(dec.read_handle_lookup(&RejectLookup, 14), 42);
        assert!(dec.get_fatal());

        // 2. read_array_size mismatch
        let buf = 5u64.to_le_bytes();
        let fatal = Arc::new(AtomicBool::new(false));
        let mut dec = CsDecoder::new(fatal);
        unsafe { dec.set_stream(buf.as_ptr(), buf.len()) };
        assert_eq!(dec.read_array_size(3), 0);
        assert!(dec.get_fatal());

        // 3. peek_bytes / stream underrun
        let buf = [1u8; 4];
        let fatal = Arc::new(AtomicBool::new(false));
        let mut dec = CsDecoder::new(fatal);
        unsafe { dec.set_stream(buf.as_ptr(), buf.len()) };
        assert_eq!(dec.read_u64(), 0);
        assert!(dec.get_fatal());
    }
}
