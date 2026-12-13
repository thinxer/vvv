//! Modern virtio-net with one split RX/TX pair, checksums and TCP segmentation offload.
use std::{
    io,
    num::NonZeroU16,
    os::fd::OwnedFd,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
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
const GUEST_TSO4: u64 = 1 << 7;
const GUEST_TSO6: u64 = 1 << 8;
const HOST_TSO4: u64 = 1 << 11;
const HOST_TSO6: u64 = 1 << 12;
const TCPV4: u8 = 1;
const TCPV6: u8 = 4;
// IPv6 counts the payload only. IPv4's total length includes its header.
const MAX_FRAME: usize = 14 + 40 + u16::MAX as usize;
const NEEDS_CSUM: u8 = 1;
const DATA_VALID: u8 = 2;
const RSC_INFO: u8 = 4;

// The checksum field already holds the non-complemented pseudo-header sum.
fn complete_checksum(frame: &mut [u8], header: &[u8; HEADER]) -> bool {
    let start = u16::from_le_bytes([header[6], header[7]]) as usize;
    let offset = u16::from_le_bytes([header[8], header[9]]) as usize;
    if start < 14 || start + offset + 2 > frame.len() {
        return false;
    }
    let data = &mut frame[start..];
    // Each 32-bit word contributes two 16-bit words after folding. The
    // frame is bounded by MAX_FRAME, so all carries fit in a u64 accumulator.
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

// The TCP endpoint consumes the whole logical segment. Check that the
// requested segmentation would produce ordinary packets within the link MTU.
// hdr_len is a hint on older virtio drivers, so parse the actual headers.
fn valid_tso(frame: &[u8], h: &[u8; HEADER], max: usize, features: u64) -> bool {
    if h[8..10] != 16u16.to_le_bytes() {
        return false;
    }
    let word = |i| u16::from_be_bytes([frame[i], frame[i + 1]]) as usize;
    let start = match h[1] {
        TCPV4
            if features & HOST_TSO4 != 0
                && frame.len() >= 34
                && word(12) == 0x0800
                && frame[14] >> 4 == 4
                && frame[23] == 6
                && word(16) == frame.len() - 14
                && word(20) & 0x3fff == 0 =>
        {
            let ihl = usize::from(frame[14] & 15) * 4;
            if ihl < 20 {
                return false;
            }
            14 + ihl
        }
        TCPV6
            if features & HOST_TSO6 != 0
                && frame.len() >= 54
                && word(12) == 0x86dd
                && frame[14] >> 4 == 6
                && frame[20] == 6
                && word(18) == frame.len() - 54 =>
        {
            54
        }
        _ => return false,
    };
    if frame.len() < start + 20 || start != u16::from_le_bytes([h[6], h[7]]) as usize {
        return false;
    }
    let tcp_len = usize::from(frame[start + 12] >> 4) * 4;
    let mss = u16::from_le_bytes([h[4], h[5]]) as usize;
    let flags = frame[start + 13];
    tcp_len >= 20
        && start + tcp_len < frame.len()
        && mss != 0
        && start + tcp_len + mss <= max
        && flags & 0xa6 == 0 // no CWR, URG, RST or SYN
}

fn prepare_tx(frame: &mut [u8], h: &[u8; HEADER], max: usize, features: u64) -> bool {
    // Reject receive-only flags, ignoring unknown bits (virtio 5.1.6.2.2).
    if h[0] & (DATA_VALID | RSC_INFO) != 0 {
        return false;
    }
    if h[0] & NEEDS_CSUM == 0 {
        return h[1] == 0 && frame.len() <= max;
    }
    let valid = if h[1] == 0 {
        frame.len() <= max
    } else {
        valid_tso(frame, h, max, features)
    };
    features & CSUM != 0 && valid && complete_checksum(frame, h)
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
            | GUEST_TSO4
            | GUEST_TSO6
            | HOST_TSO4
            | HOST_TSO6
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
        if (HEADER + 14..=HEADER + MAX_FRAME).contains(&r.remaining()) {
            r.read_exact(&mut header)?;
            if header[1] != 0 || r.remaining() <= max {
                let mut frame = vec![0; r.remaining()];
                r.read_exact(&mut frame)?;
                if prepare_tx(&mut frame, &header, max, features) {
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

type RxFrame = (Vec<u8>, Option<NonZeroU16>);

pub fn guest_tso(features: u64, ipv6: bool) -> bool {
    let required = GUEST_CSUM | if ipv6 { GUEST_TSO6 } else { GUEST_TSO4 };
    features & required == required
}

fn rx_header(frame: &[u8], mss: Option<NonZeroU16>, features: u64) -> Option<[u8; HEADER]> {
    let mut h = [0; HEADER];
    // Exactly one buffer chain, which may contain many writable descriptors.
    h[10..12].copy_from_slice(&1u16.to_le_bytes());
    if let Some(mss) = mss {
        // smoltcp generates TCP directly after the base IP header.
        let (ty, start) = match frame.get(12..14)? {
            [8, 0] if frame.get(14) == Some(&0x45) && frame.get(23) == Some(&6) => (TCPV4, 34),
            [0x86, 0xdd] if frame.get(14)? >> 4 == 6 && frame.get(20) == Some(&6) => (TCPV6, 54),
            _ => return None,
        };
        if !guest_tso(features, ty == TCPV6) || frame.len() > MAX_FRAME {
            return None;
        }
        let tcp_len = usize::from(frame.get(start + 12)? >> 4) * 4;
        if tcp_len < 20 || start + tcp_len >= frame.len() {
            return None;
        }
        h[0] = NEEDS_CSUM;
        h[1] = ty;
        h[2..4].copy_from_slice(&((start + tcp_len) as u16).to_le_bytes());
        h[4..6].copy_from_slice(&mss.get().to_le_bytes());
        h[6..8].copy_from_slice(&(start as u16).to_le_bytes());
        h[8..10].copy_from_slice(&16u16.to_le_bytes());
    } else if features & GUEST_CSUM != 0 && matches!(frame.get(12..14), Some([8, 0] | [0x86, 0xdd]))
    {
        h[0] = DATA_VALID;
    }
    Some(h)
}

fn receive(
    q: &mut SplitVring,
    mem: &GuestMemory,
    recv: &mut Receiver<RxFrame>,
    pending: &mut Option<RxFrame>,
    features: u64,
) -> io::Result<bool> {
    let mut count = 0;
    while count < BATCH {
        if pending.is_none() {
            *pending = recv.try_recv().ok();
        }
        let Some((frame, mss)) = pending.as_ref() else {
            break;
        };
        let Some(header) = rx_header(frame, *mss, features) else {
            // A reset may have invalidated a queued offload.
            *pending = None;
            count += 1;
            continue;
        };
        let Some(chain) = q.pop_avail(mem)? else {
            break;
        };
        let (_, mut w) = chain.split();
        if w.available() >= HEADER + frame.len() {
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
    /// Run on the owner thread. Publish negotiated guest TSO for new TCP connections.
    /// Never keep a descriptor or guest pointer across an await.
    pub async fn run(
        mut self,
        path: &Path,
        send: Sender<Vec<u8>>,
        mut recv: Receiver<RxFrame>,
        guest_features: Arc<AtomicU64>,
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
                    guest_features.store(vu.acked_features, Ordering::Relaxed);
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
    fn tcp_offload_requires_negotiated_family_and_consistent_headers() {
        for (ty, feature, start) in [(TCPV4, HOST_TSO4, 34usize), (TCPV6, HOST_TSO6, 54)] {
            let ip_len = if ty == TCPV4 { 65535 } else { 40 + 65535 };
            let mut frame = vec![0; 14 + ip_len];
            assert!(frame.len() <= MAX_FRAME);
            let n = frame.len();
            if ty == TCPV4 {
                frame[12..15].copy_from_slice(&[8, 0, 0x45]);
                frame[16..18].copy_from_slice(&((n - 14) as u16).to_be_bytes());
                frame[23] = 6;
            } else {
                frame[12..15].copy_from_slice(&[0x86, 0xdd, 0x60]);
                frame[18..20].copy_from_slice(&((n - 54) as u16).to_be_bytes());
                frame[20] = 6;
            }
            frame[start + 12] = 8 << 4;
            frame[start + 13] = 0x19; // ACK, PSH, FIN
            let mut h = [0; HEADER];
            h[0] = NEEDS_CSUM;
            h[1] = ty;
            h[4..6].copy_from_slice(&((1514 - start - 32) as u16).to_le_bytes());
            h[6] = start as u8;
            h[8] = 16;
            let features = feature | CSUM;
            let mut extra = h;
            extra[0] |= 0x80;
            assert!(prepare_tx(&mut frame.clone(), &extra, 1514, features));
            extra[0] |= DATA_VALID;
            assert!(!prepare_tx(&mut frame, &extra, 1514, features));
            assert!(prepare_tx(&mut frame, &h, 1514, features));
            assert!(!prepare_tx(&mut frame, &h, 1514, CSUM));
            assert!(!prepare_tx(&mut frame, &h, 1514, feature));
            assert!(!prepare_tx(&mut frame, &h, 1513, features));
            assert!(!prepare_tx(&mut frame[..n - 1], &h, 1514, features));
            for (field, value) in [(0, 0), (1, 0), (1, 3), (1, ty | 0x80), (6, 0), (8, 17)] {
                let mut bad = h;
                bad[field] = value;
                assert!(!prepare_tx(&mut frame, &bad, 1514, features));
            }
            let mut zero = h;
            zero[4..6].fill(0);
            assert!(!prepare_tx(&mut frame, &zero, 1514, features));
            frame[start + 13] |= 2;
            assert!(!prepare_tx(&mut frame, &h, 1514, features));
            frame[start + 13] = 0x10;
            frame[20] = if ty == TCPV4 { 0x20 } else { 17 };
            assert!(!prepare_tx(&mut frame, &h, 1514, features));
        }
    }

    #[test]
    fn transmit_ignores_unknown_flags_but_rejects_receive_only_flags() {
        let mut frame = [0; 60];
        let mut h = [0; HEADER];
        h[0] = 0x80;
        assert!(prepare_tx(&mut frame, &h, 1514, 0));
        h[0] |= NEEDS_CSUM;
        h[6] = 34;
        h[8] = 16;
        assert!(!prepare_tx(&mut frame, &h, 1514, 0));
        assert!(prepare_tx(&mut frame, &h, 1514, CSUM));
        assert_eq!(frame[50..52], [255, 255]);
        for flag in [DATA_VALID, RSC_INFO] {
            h[0] = 0x80 | flag;
            assert!(!prepare_tx(&mut frame, &h, 1514, CSUM));
        }
    }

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
    fn receive_tso6_requires_guest_support_and_ipv6_tcp_offsets() {
        let mut frame = vec![0; 16384];
        frame[12..15].copy_from_slice(&[0x86, 0xdd, 0x60]);
        frame[20] = 6;
        frame[66] = 8 << 4;
        let mss = NonZeroU16::new(1440);
        let features = GUEST_CSUM | GUEST_TSO6;
        assert!(rx_header(&frame, mss, GUEST_CSUM | GUEST_TSO4).is_none());
        assert!(rx_header(&frame, mss, GUEST_TSO6).is_none());
        assert_eq!(
            rx_header(&frame, mss, features).unwrap(),
            [NEEDS_CSUM, TCPV6, 86, 0, 160, 5, 54, 0, 16, 0, 1, 0]
        );
        assert!(rx_header(&frame[..86], mss, features).is_none());
        frame[20] = 17;
        assert!(rx_header(&frame, mss, features).is_none());
    }

    #[test]
    fn receive_tso_uses_one_chain_with_multiple_descriptors() {
        use vhost_core::vring::VRING_DESC_F_NEXT;
        let features = GUEST_CSUM | GUEST_TSO4;
        let mss = NonZeroU16::new(1448);
        let mut frame = vec![0x55; 16384];
        frame[12..15].copy_from_slice(&[8, 0, 0x45]);
        frame[23] = 6;
        frame[46] = 8 << 4;
        assert!(rx_header(&frame, mss, GUEST_CSUM).is_none());
        assert!(rx_header(&frame, mss, GUEST_TSO4).is_none());
        assert_eq!(rx_header(&frame, None, GUEST_CSUM).unwrap()[0], DATA_VALID);
        let mem = GuestMemory::from_in_memory_regions(&[(0x1000, 0x10000, 0x1000)]).unwrap();
        let mut q = SplitVring::default();
        q.set_size(8).unwrap();
        q.set_addrs(&mem, 0x1000, 0x3000, 0x2000).unwrap();
        q.enabled = true;
        // SAFETY: the mapping is private, aligned and large enough for both descriptors.
        unsafe {
            let table = mem.gpa_to_ptr_mut(0x1000, 32).unwrap().cast::<VringDesc>();
            table.write(VringDesc {
                addr: 0x4000,
                len: 80,
                flags: VRING_DESC_F_WRITE | VRING_DESC_F_NEXT,
                next: 1,
            });
            table.add(1).write(VringDesc {
                addr: 0x6000,
                len: 16384,
                flags: VRING_DESC_F_WRITE,
                next: 0,
            });
            mem.gpa_to_ptr_mut(0x2002, 2)
                .unwrap()
                .cast::<u16>()
                .write(1);
        }
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        tx.try_send((frame.clone(), mss)).unwrap();
        let mut pending = None;
        receive(&mut q, &mem, &mut rx, &mut pending, features).unwrap();
        assert!(pending.is_none());
        let mut data = vec![0; HEADER + frame.len()];
        mem.read_gpa(0x4000, &mut data[..80]).unwrap();
        mem.read_gpa(0x6000, &mut data[80..]).unwrap();
        assert_eq!(
            &data[..HEADER],
            &[NEEDS_CSUM, TCPV4, 66, 0, 168, 5, 34, 0, 16, 0, 1, 0]
        );
        assert_eq!(&data[HEADER..], frame);
        let mut used = [0; 12];
        mem.read_gpa(0x3000, &mut used).unwrap();
        assert_eq!(u16::from_le_bytes([used[2], used[3]]), 1);
        assert_eq!(
            u32::from_le_bytes(used[8..].try_into().unwrap()) as usize,
            data.len()
        );
    }

    #[test]
    fn rx_waits_for_a_guest_buffer() {
        let mem = GuestMemory::from_in_memory_regions(&[(0x1000, 0x5000, 0x1000)]).unwrap();
        let mut q = SplitVring::default();
        q.set_size(8).unwrap();
        q.set_addrs(&mem, 0x1000, 0x3000, 0x2000).unwrap();
        q.enabled = true;
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        tx.try_send((vec![9; 60], None)).unwrap();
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
        assert_eq!(&buf[..10], &[0; 10]);
        assert_eq!(&buf[10..12], &[1, 0]);
        assert_eq!(&buf[HEADER..], &[9; 60]);
    }
}
