//! Modern virtio-net with a single split RX/TX pair and checksum offload.
use std::{io, os::fd::OwnedFd, path::Path};
use tokio::{
    io::unix::AsyncFd,
    net::UnixListener,
    sync::mpsc::{Receiver, Sender},
};
use vhost_core::{
    VHOST_USER_F_PROTOCOL_FEATURES, VIRTIO_F_VERSION_1,
    vhost::{BackendReq, PROTO_CONFIG, PROTO_MQ, PROTO_REPLY_ACK, VhostHandler, VhostState},
    vring::{GuestMemory, SplitVring},
};

const HEADER: usize = 12; // virtio 1.0, including num_buffers
const BATCH: usize = 128;
const CSUM: u64 = 1;
const GUEST_CSUM: u64 = 1 << 1;
const MTU: u64 = 1 << 3;
const MAC: u64 = 1 << 5;
const NEEDS_CSUM: u8 = 1;
const DATA_VALID: u8 = 2;

// The checksum field already holds the non-complemented pseudo-header sum.
fn complete_checksum(frame: &mut [u8], header: &[u8; HEADER]) -> bool {
    let start = u16::from_le_bytes([header[6], header[7]]) as usize;
    let offset = u16::from_le_bytes([header[8], header[9]]) as usize;
    if start < 14 || start + offset + 2 > frame.len() {
        return false;
    }
    let data = &mut frame[start..];
    // Each 32-bit word contributes two 16-bit words after folding. The
    // frame is MTU-bounded, so all carries fit in a single u64 accumulator.
    let (words, tail) = data.as_chunks::<4>();
    let mut sum: u64 = words.iter().map(|&w| u32::from_be_bytes(w) as u64).sum();
    for pair in tail.chunks(2) {
        sum += u16::from_be_bytes([pair[0], pair.get(1).copied().unwrap_or(0)]) as u64;
    }
    while sum > 65535 {
        sum = (sum >> 16) + (sum & 65535);
    }
    let value = !(sum as u16);
    // A zero UDP checksum is encoded as all ones.
    let value = if value == 0 && offset == 6 {
        65535
    } else {
        value
    };
    data[offset..offset + 2].copy_from_slice(&value.to_be_bytes());
    true
}

pub struct Device {
    pub mac: [u8; 6],
    pub mtu: u16,
}

impl VhostHandler for Device {
    fn advertised_features(&self) -> u64 {
        (1 << VIRTIO_F_VERSION_1)
            | (1 << VHOST_USER_F_PROTOCOL_FEATURES)
            | MAC
            | MTU
            | CSUM
            | GUEST_CSUM
    }
    fn protocol_features(&self) -> u64 {
        PROTO_CONFIG | PROTO_MQ | PROTO_REPLY_ACK
    }
    fn queue_num(&self) -> u64 {
        2
    }
    fn reset(&mut self, _: Option<&dyn BackendReq>) {}
    fn read_config(&self, offset: u32, dst: &mut [u8]) {
        let mut cfg = [0; 12];
        cfg[..6].copy_from_slice(&self.mac);
        cfg[10..].copy_from_slice(&self.mtu.to_le_bytes());
        dst.fill(0);
        if let Some(src) = cfg.get(offset as usize..) {
            let n = src.len().min(dst.len());
            dst[..n].copy_from_slice(&src[..n]);
        }
    }
}

fn transmit(
    q: &mut SplitVring,
    mem: &GuestMemory,
    send: &Sender<Vec<u8>>,
    max: usize,
    features: u64,
) -> io::Result<bool> {
    let mut count = 0;
    while count < BATCH && send.capacity() > 0 {
        let Some(chain) = q.pop_avail(mem)? else {
            break;
        };
        let (mut r, _) = chain.split();
        let mut header = [0; HEADER];
        if (HEADER + 14..=HEADER + max).contains(&r.remaining()) {
            r.read_exact(&mut header)?;
            if header[1] == 0 {
                let mut frame = vec![0; r.remaining()];
                r.read_exact(&mut frame)?;
                if header[0] == 0
                    || (header[0] == NEEDS_CSUM
                        && features & CSUM != 0
                        && complete_checksum(&mut frame, &header))
                {
                    send.try_send(frame)
                        .map_err(|_| io::ErrorKind::BrokenPipe)?;
                }
            }
        }
        q.push_used(mem, chain.head, 0);
        count += 1;
    }
    if count > 0 {
        q.signal_used(mem);
    }
    Ok(count == BATCH)
}

fn receive(
    q: &mut SplitVring,
    mem: &GuestMemory,
    recv: &mut Receiver<Vec<u8>>,
    pending: &mut Option<Vec<u8>>,
    features: u64,
) -> io::Result<bool> {
    let mut count = 0;
    while count < BATCH {
        if pending.is_none() {
            *pending = recv.try_recv().ok();
        }
        let Some(frame) = pending.as_ref() else { break };
        let Some(chain) = q.pop_avail(mem)? else {
            break;
        };
        let (_, mut w) = chain.split();
        if w.available() >= HEADER + frame.len() {
            let mut header = [0; HEADER];
            // The engine originates and checksums every IP packet sent to the guest.
            if features & GUEST_CSUM != 0
                && matches!(frame.get(12..14), Some([8, 0] | [0x86, 0xdd]))
            {
                header[0] = DATA_VALID;
            }
            w.write_all(&header)?;
            w.write_all(frame)?;
            *pending = None;
        }
        q.push_used(mem, chain.head, w.written());
        count += 1;
    }
    if count > 0 {
        q.signal_used(mem);
    }
    Ok(count == BATCH)
}

async fn kick(fd: &Option<AsyncFd<OwnedFd>>) -> io::Result<()> {
    if let Some(fd) = fd {
        fd.readable().await?.clear_ready();
    } else {
        std::future::pending::<()>().await;
    }
    Ok(())
}

impl Device {
    /// Run on the owner thread. Never keep a descriptor or guest pointer across an await.
    pub async fn run(
        mut self,
        path: &Path,
        send: Sender<Vec<u8>>,
        mut recv: Receiver<Vec<u8>>,
    ) -> io::Result<()> {
        let listener = UnixListener::bind(path)?;
        let (stream, _) = listener.accept().await?;
        let mut vu = VhostState::new(stream.into_std()?, 2)?;
        let control = AsyncFd::new(vu.stream.try_clone()?)?;
        let mut pending = None;
        let mut kicks = [None, None];
        loop {
            let tx_more = transmit(
                &mut vu.queues[1],
                &vu.mem,
                &send,
                14 + self.mtu as usize,
                vu.acked_features,
            )?;
            let rx_more = receive(
                &mut vu.queues[0],
                &vu.mem,
                &mut recv,
                &mut pending,
                vu.acked_features,
            )?;
            tokio::select! {
                guard = control.readable() => {
                    let mut guard = guard?;
                    if !vu.handle_readable(&mut self)? {
                        return Ok(());
                    }
                    guard.clear_ready();
                    for (kick, q) in kicks.iter_mut().zip(&vu.queues) {
                        *kick = q.kick_fd.as_ref()
                            .map(|fd| AsyncFd::new(fd.try_clone()?)).transpose()?;
                    }
                }
                ready = kick(&kicks[0]) => {
                    ready?;
                    vu.queues[0].drain_kick();
                }
                ready = kick(&kicks[1]) => {
                    ready?;
                    vu.queues[1].drain_kick();
                }
                frame = recv.recv(), if pending.is_none() => {
                    pending = Some(frame.ok_or(io::ErrorKind::BrokenPipe)?);
                }
                permit = send.reserve(), if send.capacity() == 0 => {
                    drop(permit.map_err(|_| io::ErrorKind::BrokenPipe)?);
                }
                _ = tokio::task::yield_now(), if tx_more || rx_more => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vhost_core::vring::{VRING_DESC_F_WRITE, VringDesc};
    #[test]
    fn partial_checksum_validates_offsets_and_odd_payloads() {
        let mut h = [0; HEADER];
        h[6] = 14;
        h[8] = 2;
        let mut frame = [0; 19];
        frame[14..].copy_from_slice(&[0x12, 0x34, 0, 1, 0x10]);
        assert!(complete_checksum(&mut frame, &h));
        assert_eq!(&frame[16..18], &0xddcau16.to_be_bytes());
        h[8] = 4;
        assert!(!complete_checksum(&mut frame, &h));
    }
    #[test]
    fn partial_checksum_matches_word_sum_for_all_frame_lengths() {
        let mut header = [0; HEADER];
        header[6] = 34;
        header[8] = 6;
        for len in 42..=1514 {
            let mut frame: Vec<u8> = (0..len).map(|i| (i * 73 + len) as u8).collect();
            let mut sum = 0u32;
            for pair in frame[34..].chunks(2) {
                sum += u16::from_be_bytes([pair[0], pair.get(1).copied().unwrap_or(0)]) as u32;
                sum = (sum & 0xffff) + (sum >> 16);
            }
            let expected = if sum == 65535 { 65535 } else { !(sum as u16) };
            assert!(complete_checksum(&mut frame, &header));
            assert_eq!(frame[40..42], expected.to_be_bytes(), "length {len}");
        }
        let mut frame = [0xff; 1514];
        assert!(complete_checksum(&mut frame, &header));
        assert_eq!(frame[40..42], [255, 255]);
    }

    #[test]
    fn rx_waits_for_a_guest_buffer() {
        let mem = GuestMemory::from_in_memory_regions(&[(0x1000, 0x5000, 0x1000)]).unwrap();
        let mut q = SplitVring::default();
        q.set_size(8).unwrap();
        q.set_addrs(&mem, 0x1000, 0x3000, 0x2000).unwrap();
        q.enabled = true;
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        tx.try_send(vec![9; 60]).unwrap();
        let mut pending = None;
        receive(&mut q, &mem, &mut rx, &mut pending, 0).unwrap();
        assert!(pending.is_some());
        // SAFETY: aligned, checked ranges in a private, zeroed test mapping.
        unsafe {
            mem.gpa_to_ptr_mut(0x1000, 16)
                .unwrap()
                .cast::<VringDesc>()
                .write(VringDesc {
                    addr: 0x4000,
                    len: 128,
                    flags: VRING_DESC_F_WRITE,
                    next: 0,
                });
            mem.gpa_to_ptr_mut(0x2002, 2)
                .unwrap()
                .cast::<u16>()
                .write(1);
        }
        receive(&mut q, &mem, &mut rx, &mut pending, 0).unwrap();
        assert!(pending.is_none());
        let mut buf = [0; 72];
        mem.read_gpa(0x4000, &mut buf).unwrap();
        assert_eq!(&buf[..HEADER], &[0; HEADER]);
        assert_eq!(&buf[HEADER..], &[9; 60]);
    }
}
