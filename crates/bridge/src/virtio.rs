//! Non-blocking 8-byte-aligned `virtio-input` Unix socket stream writer.
use std::{
    collections::VecDeque,
    io::{self, Write},
    os::unix::net::{UnixListener, UnixStream},
};
use vvv_bridge_proto::{
    VirtioInputEvent,
    input::{KEY_POWER, encode_report},
};

const MAX_VIRTIO_PENDING_BYTES: usize = 64 * 1024;

pub(crate) fn build_power_button_packet() -> Vec<u8> {
    let mut out = encode_report(&[VirtioInputEvent::key(KEY_POWER, true)]);
    out.extend_from_slice(&encode_report(&[VirtioInputEvent::key(KEY_POWER, false)]));
    out
}

pub(crate) struct VirtioStream {
    pub(crate) stream: UnixStream,
    pending: VecDeque<u8>,
}

impl VirtioStream {
    pub(crate) fn new(stream: UnixStream) -> Self {
        Self {
            stream,
            pending: VecDeque::new(),
        }
    }

    pub(crate) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Flush queued bytes without blocking. Returns `false` if the stream errored/closed.
    pub(crate) fn flush(&mut self) -> bool {
        while !self.pending.is_empty() {
            let slice = self.pending.as_slices().0;
            match self.stream.write(slice) {
                Ok(0) => return false,
                Ok(n) => {
                    self.pending.drain(..n);
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return true,
                Err(_) => return false,
            }
        }
        true
    }

    /// Write an entire packet aligned to 8-byte `virtio_input_event` boundaries.
    /// Any partial write remainder is buffered in `pending` so framing never desynchronizes;
    /// if the queue is already full before starting a new packet, the whole new packet is dropped.
    pub(crate) fn write_packet(&mut self, bytes: &[u8]) -> bool {
        if !self.flush() {
            return false;
        }
        if !self.pending.is_empty() {
            if self.pending.len() + bytes.len() <= MAX_VIRTIO_PENDING_BYTES {
                self.pending.extend(bytes);
            }
            return true;
        }
        let mut offset = 0;
        while offset < bytes.len() {
            match self.stream.write(&bytes[offset..]) {
                Ok(0) => return false,
                Ok(n) => offset += n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    // Always preserve the unwritten tail (even if partial) so 8-byte alignment holds.
                    self.pending.extend(&bytes[offset..]);
                    return true;
                }
                Err(_) => return false,
            }
        }
        true
    }
}

pub(crate) fn write_virtio(slot: &mut Option<VirtioStream>, bytes: &[u8]) {
    let Some(conn) = slot.as_mut() else {
        return;
    };
    if !conn.write_packet(bytes) {
        *slot = None;
    }
}

pub(crate) fn accept_latest(
    listener: &UnixListener,
    slot: &mut Option<VirtioStream>,
) -> io::Result<bool> {
    let mut changed = false;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(true)?;
                *slot = Some(VirtioStream::new(stream));
                changed = true;
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(changed),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}
