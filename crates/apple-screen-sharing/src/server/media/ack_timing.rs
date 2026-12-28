// SPDX-License-Identifier: MIT
// Linux kernel receive timestamps keep capture-loop scheduling out of the ACK measurement.
#[cfg(test)]
use std::io;
#[cfg(test)]
use std::net::UdpSocket;
#[cfg(test)]
use std::os::fd::AsRawFd;
use std::time::{Duration, SystemTime};
#[cfg(test)]
use std::time::UNIX_EPOCH;

#[cfg(test)]
pub(super) fn enable(sock: &UdpSocket) -> io::Result<()> {
    let on: libc::c_int = 1;
    let ret = unsafe {
        libc::setsockopt(
            sock.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_TIMESTAMPNS,
            (&on as *const libc::c_int).cast(),
            size_of_val(&on) as _,
        )
    };
    if ret == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn receive(sock: &UdpSocket, buf: &mut [u8]) -> io::Result<(usize, Option<SystemTime>)> {
    let mut control = [0usize; 16];
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    // These buffers outlive recvmsg and the aligned ancillary-data traversal below.
    unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = size_of_val(&control);
        let n = libc::recvmsg(sock.as_raw_fd(), &mut msg, 0);
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut c = libc::CMSG_FIRSTHDR(&msg);
        while !c.is_null() {
            if (*c).cmsg_level == libc::SOL_SOCKET
                && (*c).cmsg_type == libc::SCM_TIMESTAMPNS
                && (*c).cmsg_len >= libc::CMSG_LEN(size_of::<libc::timespec>() as _) as usize
            {
                let t = libc::CMSG_DATA(c).cast::<libc::timespec>().read_unaligned();
                if t.tv_sec >= 0 && (0..1_000_000_000).contains(&t.tv_nsec) {
                    return Ok((
                        n as usize,
                        Some(UNIX_EPOCH + Duration::new(t.tv_sec as u64, t.tv_nsec as u32)),
                    ));
                }
            }
            c = libc::CMSG_NXTHDR(&msg, c);
        }
        Ok((n as usize, None))
    }
}

struct CachedRtp {
    sequence: u16,
    bytes: Vec<u8>,
    last_retry: Option<std::time::Instant>,
}

#[derive(Clone, Copy)]
struct SentMeta {
    key: u32,
    sent: SystemTime,
    ltr_slot: Option<u8>,
    refresh: bool,
    submitted_wire_bytes: u64,
}

pub(super) struct SentTiles {
    // Only server-generated SSRCs enter this map. Keep a bounded ring per strip.
    packets: std::collections::HashMap<u32, Vec<Option<CachedRtp>>>,
    reports: std::collections::VecDeque<(u32, u32, SystemTime)>,
    slots: Vec<Option<SentMeta>>,
    // Slot for the latest successful primary packet, if it ended a tile.
    latest_marker: Option<usize>,
}

impl SentTiles {
    pub(super) fn new() -> Self {
        Self {
            packets: Default::default(),
            slots: vec![None; 4096],
            latest_marker: None,
            reports: Default::default(),
        }
    }
    pub(super) fn latest_packet_acked(&self) -> bool {
        // Only a matching DON_ACK clears a slot. Older ACKs cannot hide
        // an outstanding marker or a new picture still being packetized.
        self.latest_marker.is_some_and(|i| self.slots[i].is_none())
    }
    pub(super) fn remember_rtp(&mut self, bytes: Vec<u8>) {
        if bytes[1] & 0x80 == 0 {
            self.latest_marker = None;
        }
        let sequence = u16::from_be_bytes([bytes[2], bytes[3]]);
        let ssrc = u32::from_be_bytes(bytes[8..12].try_into().unwrap());
        let slots = self
            .packets
            .entry(ssrc)
            .or_insert_with(|| std::iter::repeat_with(|| None).take(2048).collect());
        let index = usize::from(sequence) % slots.len();
        slots[index] = Some(CachedRtp {
            sequence,
            bytes,
            last_retry: None,
        });
    }

    pub(super) fn retry_rtp(
        &mut self,
        ssrc: u32,
        sequence: u16,
        now: std::time::Instant,
    ) -> Option<Vec<u8>> {
        let slots = self.packets.get_mut(&ssrc)?;
        let index = usize::from(sequence) % slots.len();
        let packet = slots[index].as_mut()?;
        if packet.sequence != sequence
            || packet
                .last_retry
                .is_some_and(|t| now.saturating_duration_since(t) < Duration::from_millis(20))
        {
            return None;
        }
        packet.last_retry = Some(now);
        Some(packet.bytes.clone())
    }

    pub(super) fn remember_report(&mut self, ssrc: u32, lsr: u32, at: SystemTime) {
        if self.reports.len() == 32 {
            self.reports.pop_front();
        }
        self.reports.push_back((ssrc, lsr, at));
    }
    pub(super) fn report_rtt(&self, ssrc: u32, lsr: u32, dlsr: u32, at: SystemTime) -> Option<f64> {
        if lsr == 0 {
            return None;
        }
        let (_, _, sent) = self
            .reports
            .iter()
            .rev()
            .find(|(s, l, _)| (*s, *l) == (ssrc, lsr))?;
        let elapsed = at.duration_since(*sent).ok()?;
        let peer_delay = Duration::from_secs_f64(f64::from(dlsr) / 65536.0);
        Some(elapsed.checked_sub(peer_delay)?.as_secs_f64() * 1000.0)
    }
    #[cfg(test)]
    pub(super) fn sent(&mut self, key: u32, time: SystemTime) {
        self.sent_with_meta(key, time, None, false);
    }
    #[cfg(test)]
    pub(super) fn sent_with_meta(
        &mut self,
        key: u32,
        time: SystemTime,
        ltr_mark_slot: Option<u8>,
        refresh: bool,
    ) {
        self.sent_with_meta_bytes(key, time, ltr_mark_slot, refresh, 0);
    }
    pub(super) fn sent_with_meta_bytes(
        &mut self,
        key: u32,
        time: SystemTime,
        ltr_mark_slot: Option<u8>,
        refresh: bool,
        submitted_wire_bytes: u64,
    ) {
        let index = key as usize % self.slots.len();
        self.latest_marker = Some(index);
        self.slots[index] = Some(SentMeta {
            key,
            sent: time,
            ltr_slot: ltr_mark_slot,
            refresh,
            submitted_wire_bytes,
        });
    }
    #[cfg(test)]
    pub(super) fn ack(&mut self, key: u32, arrival: SystemTime) -> Option<f64> {
        self.ack_with_meta(key, arrival).map(|(ms, _, _)| ms)
    }
    #[cfg(test)]
    pub(super) fn ack_with_meta(
        &mut self,
        key: u32,
        arrival: SystemTime,
    ) -> Option<(f64, Option<u8>, bool)> {
        self.ack_with_meta_bytes(key, arrival)
            .map(|(ms, ltr, refresh, _)| (ms, ltr, refresh))
    }
    pub(super) fn ack_with_meta_bytes(
        &mut self,
        key: u32,
        arrival: SystemTime,
    ) -> Option<(f64, Option<u8>, bool, u64)> {
        let index = key as usize % self.slots.len();
        let entry = self.slots[index]?;
        if entry.key != key {
            return None;
        }
        let delay = arrival.duration_since(entry.sent).ok()?;
        self.slots[index] = None;
        Some((
            delay.as_secs_f64() * 1000.0,
            entry.ltr_slot,
            entry.refresh,
            entry.submitted_wire_bytes,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measures_arrival_even_if_read_late_and_ignores_duplicate_acks() {
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        enable(&sock).unwrap();
        let mut tiles = SentTiles::new();
        tiles.sent(u32::MAX, SystemTime::now());
        sock.send_to(&[7], sock.local_addr().unwrap()).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let (len, arrival) = receive(&sock, &mut [0; 4]).unwrap();
        let arrival = arrival.unwrap();
        assert_eq!(len, 1);
        assert!(arrival.elapsed().unwrap() >= Duration::from_millis(40));
        assert!(tiles.ack(u32::MAX, arrival).is_some());
        assert!(tiles.ack(u32::MAX, arrival).is_none());
        tiles.sent(0x1234_5678, arrival);
        assert!(tiles.ack(0x5678, arrival).is_none());
        assert_eq!(tiles.ack(0x1234_5678, arrival), Some(0.0));
        tiles.sent(0, arrival);
        tiles.sent(4096, arrival);
        assert!(tiles.ack(0, arrival).is_none());
        assert_eq!(tiles.ack(4096, arrival), Some(0.0));
    }

    #[test]
    fn only_the_latest_marker_ack_confirms_idle() {
        let mut sent = SentTiles::new();
        let t = UNIX_EPOCH + Duration::from_secs(1);
        sent.sent(1, t);
        sent.sent(2, t);
        assert!(sent.ack(1, t).is_some());
        assert!(!sent.latest_packet_acked());
        assert!(sent.ack(2, t).is_some());
        assert!(sent.latest_packet_acked());

        // A new marker reuses the same slot. A late duplicate cannot clear it.
        sent.sent(4098, t);
        assert!(sent.ack(2, t).is_none());
        assert!(!sent.latest_packet_acked());
    }
}

#[cfg(test)]
mod report_tests {
    use super::*;
    #[test]
    fn matches_sent_report_and_subtracts_peer_delay() {
        let mut tiles = SentTiles::new();
        tiles.remember_report(2, 7, UNIX_EPOCH);
        let at = UNIX_EPOCH + Duration::from_millis(505);
        assert_eq!(tiles.report_rtt(2, 7, 32768, at), Some(5.0));
        assert_eq!(tiles.report_rtt(1, 7, 32768, at), None);
        assert_eq!(tiles.report_rtt(2, 8, 32768, at), None);
        assert_eq!(tiles.report_rtt(2, 7, 65536, at), None);
    }
}

#[cfg(test)]
mod retry_tests {
    use super::*;

    fn fake_rtp(ssrc: u32, seq: u16, payload: u8) -> Vec<u8> {
        let mut pkt = vec![0x80, 96, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, payload];
        pkt[2..4].copy_from_slice(&seq.to_be_bytes());
        pkt[8..12].copy_from_slice(&ssrc.to_be_bytes());
        pkt
    }

    #[test]
    fn caches_rtp_by_ring_slot_and_enforces_20ms_cooldown() {
        let mut tiles = SentTiles::new();
        let ssrc = 0x1122_3344;
        let t0 = std::time::Instant::now();

        let p1 = fake_rtp(ssrc, 42, 0xaa);
        tiles.remember_rtp(p1.clone());
        assert_eq!(tiles.retry_rtp(ssrc, 42, t0), Some(p1.clone()));
        assert_eq!(tiles.retry_rtp(999, 42, t0), None);
        assert_eq!(tiles.retry_rtp(ssrc, 43, t0), None);

        // Suppressed before 20 ms, allowed at 20 ms.
        assert_eq!(
            tiles.retry_rtp(ssrc, 42, t0 + Duration::from_millis(19)),
            None
        );
        assert_eq!(
            tiles.retry_rtp(ssrc, 42, t0 + Duration::from_millis(20)),
            Some(p1)
        );

        // Ring slot wraparound (2048 slots) replaces old sequence cleanly.
        let p2 = fake_rtp(ssrc, 42 + 2048, 0xbb);
        tiles.remember_rtp(p2.clone());
        assert_eq!(
            tiles.retry_rtp(ssrc, 42, t0 + Duration::from_millis(50)),
            None
        );
        assert_eq!(
            tiles.retry_rtp(ssrc, 42 + 2048, t0 + Duration::from_millis(50)),
            Some(p2)
        );
    }
}

#[cfg(test)]
#[test]
fn ack_associates_original_bytes_once_not_retransmissions() {
    let mut sent = SentTiles::new();
    let t = UNIX_EPOCH + Duration::from_secs(1);
    sent.sent_with_meta_bytes(42, t, Some(1), true, 3000);
    assert!(sent.ack_with_meta_bytes(42, UNIX_EPOCH).is_none());
    assert!(sent.ack_with_meta_bytes(43, t).is_none());
    assert_eq!(
        sent.ack_with_meta_bytes(42, t + Duration::from_millis(20)),
        Some((20.0, Some(1), true, 3000))
    );
    assert!(sent.ack_with_meta_bytes(42, t + Duration::from_millis(21)).is_none());
}
