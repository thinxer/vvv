//! Venus command stream encoder, decoder, temporary pool, and wire helpers.

use libc::c_char;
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
fn align4(n: usize) -> usize {
    (n + 3) & !3
}

#[inline]
fn align8(n: usize) -> usize {
    (n + 7) & !7
}

struct TempPool {
    buffers: Vec<Box<[u64]>>,
    total_size: usize,
    cur_buf_idx: usize,
    cur_byte: *mut u8,
    end_byte: *mut u8,
    reset_byte: *mut u8,
    reset_buf_idx: usize,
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
        }
    }

    fn grow(&mut self, needed: usize) -> bool {
        let cur_buf_size = if let Some(b) = self.buffers.last() {
            b.len() * 8
        } else {
            0
        };
        let mut next = if cur_buf_size == 0 {
            TEMP_POOL_MIN_BUF_SIZE
        } else {
            match cur_buf_size.checked_mul(2) {
                Some(v) => v,
                None => return false,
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
        let words = next / 8;
        let mut buf = vec![0u64; words].into_boxed_slice();
        let base = buf.as_mut_ptr().cast::<u8>();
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
        if let Some(b) = self.buffers.get_mut(self.cur_buf_idx) {
            let base = b.as_mut_ptr().cast::<u8>();
            self.cur_byte = self.reset_byte;
            self.end_byte = unsafe { base.add(b.len() * 8) };
        } else {
            self.cur_byte = ptr::null_mut();
            self.end_byte = ptr::null_mut();
        }
    }

    fn gc(&mut self) {
        if self.buffers.is_empty() {
            return;
        }
        if self.buffers.len() > 1 {
            let last = self.buffers.pop().unwrap();
            self.buffers.clear();
            self.buffers.push(last);
        }
        let b = &mut self.buffers[0];
        let base = b.as_mut_ptr().cast::<u8>();
        let len_bytes = b.len() * 8;
        self.cur_buf_idx = 0;
        self.reset_buf_idx = 0;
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

    /// Sets the active input stream.
    ///
    /// # Safety
    /// Caller guarantees `ptr..ptr+size` stays readable until `reset()` or `restore_state()`.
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
            self.set_fatal();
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
            self.set_fatal();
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

    #[inline]
    pub fn peek_bytes(&self, wire_size: usize, dst: *mut u8, val_size: usize) -> bool {
        debug_assert!(val_size <= wire_size);
        if wire_size > self.remaining() {
            self.set_fatal();
            unsafe { ptr::write_bytes(dst, 0, val_size) };
            return false;
        }
        if self.cur != dst.cast_const() && val_size > 0 {
            unsafe { ptr::copy_nonoverlapping(self.cur, dst, val_size) };
        }
        true
    }

    #[inline]
    pub fn read_bytes(&mut self, wire_size: usize, dst: *mut u8, val_size: usize) -> bool {
        if self.peek_bytes(wire_size, dst, val_size) {
            self.cur = unsafe { self.cur.add(wire_size) };
            true
        } else {
            false
        }
    }

    #[inline]
    pub fn get_blob_storage(&self, byte_size: usize) -> *const u8 {
        if byte_size > self.remaining() {
            self.set_fatal();
            return ptr::null();
        }
        self.cur
    }

    #[inline]
    pub fn read_u8(&mut self) -> u8 {
        let mut b = [0u8; 1];
        self.read_bytes(4, b.as_mut_ptr(), 1);
        b[0]
    }

    #[inline]
    pub fn read_u16(&mut self) -> u16 {
        let mut b = [0u8; 2];
        self.read_bytes(4, b.as_mut_ptr(), 2);
        u16::from_le_bytes(b)
    }

    #[inline]
    pub fn read_u32(&mut self) -> u32 {
        let mut b = [0u8; 4];
        self.read_bytes(4, b.as_mut_ptr(), 4);
        u32::from_le_bytes(b)
    }

    #[inline]
    pub fn read_i32(&mut self) -> i32 {
        let mut b = [0u8; 4];
        self.read_bytes(4, b.as_mut_ptr(), 4);
        i32::from_le_bytes(b)
    }

    #[inline]
    pub fn read_f32(&mut self) -> f32 {
        f32::from_bits(self.read_u32())
    }

    #[inline]
    pub fn read_u64(&mut self) -> u64 {
        let mut b = [0u8; 8];
        self.read_bytes(8, b.as_mut_ptr(), 8);
        u64::from_le_bytes(b)
    }

    #[inline]
    pub fn read_i64(&mut self) -> i64 {
        let mut b = [0u8; 8];
        self.read_bytes(8, b.as_mut_ptr(), 8);
        i64::from_le_bytes(b)
    }

    #[inline]
    pub fn read_f64(&mut self) -> f64 {
        f64::from_bits(self.read_u64())
    }

    #[inline]
    pub fn peek_array_size(&self) -> u64 {
        let mut b = [0u8; 8];
        self.peek_bytes(8, b.as_mut_ptr(), 8);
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
            self.set_fatal();
            0
        } else {
            sz
        }
    }

    #[inline]
    pub fn read_simple_pointer(&mut self) -> bool {
        self.read_u64() != 0
    }

    pub fn read_u8_array(&mut self, dst: *mut u8, count: usize) {
        let wire = align4(count);
        self.read_bytes(wire, dst, count);
    }

    pub fn read_u16_array(&mut self, dst: *mut u16, count: usize) {
        let Some(bytes) = count.checked_mul(2) else {
            self.set_fatal();
            return;
        };
        let wire = align4(bytes);
        self.read_bytes(wire, dst.cast::<u8>(), bytes);
    }

    pub fn read_u32_array(&mut self, dst: *mut u32, count: usize) {
        let Some(bytes) = count.checked_mul(4) else {
            self.set_fatal();
            return;
        };
        self.read_bytes(bytes, dst.cast::<u8>(), bytes);
    }

    pub fn read_i32_array(&mut self, dst: *mut i32, count: usize) {
        let Some(bytes) = count.checked_mul(4) else {
            self.set_fatal();
            return;
        };
        self.read_bytes(bytes, dst.cast::<u8>(), bytes);
    }

    pub fn read_f32_array(&mut self, dst: *mut f32, count: usize) {
        let Some(bytes) = count.checked_mul(4) else {
            self.set_fatal();
            return;
        };
        self.read_bytes(bytes, dst.cast::<u8>(), bytes);
    }

    pub fn read_u64_array(&mut self, dst: *mut u64, count: usize) {
        let Some(bytes) = count.checked_mul(8) else {
            self.set_fatal();
            return;
        };
        self.read_bytes(bytes, dst.cast::<u8>(), bytes);
    }

    pub fn read_i64_array(&mut self, dst: *mut i64, count: usize) {
        let Some(bytes) = count.checked_mul(8) else {
            self.set_fatal();
            return;
        };
        self.read_bytes(bytes, dst.cast::<u8>(), bytes);
    }

    pub fn read_f64_array(&mut self, dst: *mut f64, count: usize) {
        let Some(bytes) = count.checked_mul(8) else {
            self.set_fatal();
            return;
        };
        self.read_bytes(bytes, dst.cast::<u8>(), bytes);
    }

    pub fn read_blob_array(&mut self, dst: *mut u8, bytes: usize) {
        let wire = align4(bytes);
        self.read_bytes(wire, dst, bytes);
    }

    pub fn read_char_array_into(&mut self, dst: *mut c_char, size: usize) {
        if size == 0 {
            self.set_fatal();
            return;
        }
        let wire = align4(size);
        if self.read_bytes(wire, dst.cast::<u8>(), size) {
            unsafe { *dst.add(size - 1) = 0 };
        }
    }

    pub fn read_cstr_temp(&mut self) -> *const c_char {
        let size = self.read_array_size_unchecked() as usize;
        if size == 0 {
            self.set_fatal();
            return ptr::null();
        }
        let wire = align4(size);
        if wire > self.remaining() {
            self.set_fatal();
            return ptr::null();
        }
        let buf = self.alloc_raw(size);
        if buf.is_null() {
            return ptr::null();
        }
        self.read_bytes(wire, buf, size);
        unsafe { *buf.add(size - 1) = 0 };
        buf.cast::<c_char>()
    }

    #[inline]
    pub fn read_handle_lookup(&mut self, lookup: &dyn HandleLookup, obj_type: i32) -> u64 {
        let id = self.read_u64();
        if !lookup.validate_handle(id, obj_type) {
            self.set_fatal();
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

    #[inline]
    pub fn write_bytes(&mut self, wire_size: usize, src: *const u8, val_size: usize) {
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
    pub fn write_u8(&mut self, v: u8) {
        self.write_bytes(4, &v, 1);
    }

    #[inline]
    pub fn write_u16(&mut self, v: u16) {
        let b = v.to_le_bytes();
        self.write_bytes(4, b.as_ptr(), 2);
    }

    #[inline]
    pub fn write_u32(&mut self, v: u32) {
        let b = v.to_le_bytes();
        self.write_bytes(4, b.as_ptr(), 4);
    }

    #[inline]
    pub fn write_i32(&mut self, v: i32) {
        let b = v.to_le_bytes();
        self.write_bytes(4, b.as_ptr(), 4);
    }

    #[inline]
    pub fn write_f32(&mut self, v: f32) {
        self.write_u32(v.to_bits());
    }

    #[inline]
    pub fn write_u64(&mut self, v: u64) {
        let b = v.to_le_bytes();
        self.write_bytes(8, b.as_ptr(), 8);
    }

    #[inline]
    pub fn write_i64(&mut self, v: i64) {
        let b = v.to_le_bytes();
        self.write_bytes(8, b.as_ptr(), 8);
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

    pub fn write_u8_array(&mut self, src: *const u8, count: usize) {
        self.write_bytes(align4(count), src, count);
    }

    pub fn write_u16_array(&mut self, src: *const u16, count: usize) {
        let bytes = count * 2;
        self.write_bytes(align4(bytes), src.cast::<u8>(), bytes);
    }

    pub fn write_u32_array(&mut self, src: *const u32, count: usize) {
        let bytes = count * 4;
        self.write_bytes(bytes, src.cast::<u8>(), bytes);
    }

    pub fn write_i32_array(&mut self, src: *const i32, count: usize) {
        let bytes = count * 4;
        self.write_bytes(bytes, src.cast::<u8>(), bytes);
    }

    pub fn write_f32_array(&mut self, src: *const f32, count: usize) {
        let bytes = count * 4;
        self.write_bytes(bytes, src.cast::<u8>(), bytes);
    }

    pub fn write_u64_array(&mut self, src: *const u64, count: usize) {
        let bytes = count * 8;
        self.write_bytes(bytes, src.cast::<u8>(), bytes);
    }

    pub fn write_i64_array(&mut self, src: *const i64, count: usize) {
        let bytes = count * 8;
        self.write_bytes(bytes, src.cast::<u8>(), bytes);
    }

    pub fn write_f64_array(&mut self, src: *const f64, count: usize) {
        let bytes = count * 8;
        self.write_bytes(bytes, src.cast::<u8>(), bytes);
    }

    pub fn write_blob_array(&mut self, src: *const u8, bytes: usize) {
        self.write_bytes(align4(bytes), src, bytes);
    }

    pub fn write_char_array(&mut self, src: *const c_char, size: usize) {
        self.write_bytes(align4(size), src.cast::<u8>(), size);
    }
}
