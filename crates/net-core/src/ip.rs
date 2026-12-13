//! IP datagrams at the guest link. Only UDP is reassembled.
use smoltcp::wire::{Ipv4Packet, Ipv6Packet, checksum};
use std::{
    collections::{BTreeMap, HashMap},
    net::{IpAddr, SocketAddr},
    time::Duration,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Flow {
    pub guest: SocketAddr,
    pub remote: SocketAddr,
}

pub(super) fn word(b: &[u8]) -> u16 {
    u16::from_be_bytes([b[0], b[1]])
}

pub(super) fn sum(src: IpAddr, dst: IpAddr, proto: u8, body: &[u8]) -> u16 {
    let pseudo = checksum::pseudo_header(&src.into(), &dst.into(), proto.into(), body.len() as u32);
    !checksum::combine(&[pseudo, checksum::data(body)])
}

pub(super) fn packet(
    src: IpAddr,
    dst: IpAddr,
    proto: u8,
    ttl: u8,
    body: &[u8],
    fragment: Option<(u32, u16)>,
) -> Vec<u8> {
    let mut ip = match (src, dst) {
        (IpAddr::V4(s), IpAddr::V4(d)) => {
            let mut p = vec![0; 20];
            p[0] = 0x45;
            p[2..4].copy_from_slice(&((20 + body.len()) as u16).to_be_bytes());
            if let Some((id, flags)) = fragment {
                p[4..6].copy_from_slice(&(id as u16).to_be_bytes());
                p[6..8].copy_from_slice(&flags.to_be_bytes());
            }
            p[8] = ttl;
            p[9] = proto;
            p[12..16].copy_from_slice(&s.octets());
            p[16..].copy_from_slice(&d.octets());
            let check = !checksum::data(&p);
            p[10..12].copy_from_slice(&check.to_be_bytes());
            p
        }
        (IpAddr::V6(s), IpAddr::V6(d)) => {
            let mut p = vec![0; 40];
            p[0] = 0x60;
            p[6] = proto;
            p[7] = ttl;
            p[8..24].copy_from_slice(&s.octets());
            p[24..40].copy_from_slice(&d.octets());
            if let Some((id, flags)) = fragment {
                p[6] = 44;
                p.extend([proto, 0]);
                p.extend(flags.to_be_bytes());
                p.extend(id.to_be_bytes());
            }
            let length = (p.len() - 40 + body.len()) as u16;
            p[4..6].copy_from_slice(&length.to_be_bytes());
            p
        }
        _ => unreachable!("mixed IP families"),
    };
    ip.extend_from_slice(body);
    ip
}

pub(super) fn udp(
    src: SocketAddr,
    dst: SocketAddr,
    data: &[u8],
    mtu: usize,
    id: u32,
) -> Vec<Vec<u8>> {
    let v4 = src.is_ipv4();
    let header = if v4 { 20 } else { 40 };
    if data.len() > if v4 { 65507 } else { 65527 } || v4 != dst.is_ipv4() {
        return vec![];
    }
    let mut body = Vec::with_capacity(8 + data.len());
    body.extend(src.port().to_be_bytes());
    body.extend(dst.port().to_be_bytes());
    body.extend(((8 + data.len()) as u16).to_be_bytes());
    body.extend([0, 0]);
    body.extend_from_slice(data);
    let check = sum(src.ip(), dst.ip(), 17, &body);
    body[6..8].copy_from_slice(&(if check == 0 { 65535 } else { check }).to_be_bytes());
    if header + body.len() <= mtu {
        return vec![packet(src.ip(), dst.ip(), 17, 64, &body, None)];
    }
    let size = (mtu - header - if v4 { 0 } else { 8 }) & !7;
    body.chunks(size)
        .enumerate()
        .map(|(n, chunk)| {
            let offset = n * size;
            let more = offset + chunk.len() < body.len();
            let flags = if v4 {
                (offset / 8) as u16 | ((more as u16) << 13)
            } else {
                offset as u16 | more as u16
            };
            packet(src.ip(), dst.ip(), 17, 64, chunk, Some((id, flags)))
        })
        .collect()
}

pub(super) struct Ip<'a> {
    pub src: IpAddr,
    pub dst: IpAddr,
    pub proto: u8,
    pub ttl: u8,
    pub fragmentable: bool,
    pub body: &'a [u8],
    // identification, byte offset, more fragments
    fragment: Option<(u32, usize, bool)>,
}

impl<'a> Ip<'a> {
    pub fn parse(data: &'a [u8]) -> Option<Self> {
        match data.first()? >> 4 {
            4 => {
                let p = Ipv4Packet::new_checked(data).ok()?;
                if !p.verify_checksum() {
                    return None;
                }
                let fragment = (p.more_frags() || p.frag_offset() != 0).then_some((
                    p.ident() as u32,
                    p.frag_offset() as usize,
                    p.more_frags(),
                ));
                Some(Self {
                    src: p.src_addr().into(),
                    dst: p.dst_addr().into(),
                    proto: p.next_header().into(),
                    ttl: p.hop_limit(),
                    fragmentable: !p.dont_frag(),
                    body: p.payload(),
                    fragment,
                })
            }
            6 => {
                let p = Ipv6Packet::new_checked(data).ok()?;
                let mut body = p.payload();
                let mut proto = p.next_header().into();
                let mut fragment = None;
                if proto == 44 {
                    let h = body.get(..8)?;
                    proto = h[0];
                    let off = word(&h[2..]);
                    fragment = Some((
                        u32::from_be_bytes(h[4..].try_into().ok()?),
                        (off & !7) as usize,
                        off & 1 != 0,
                    ));
                    body = &body[8..];
                }
                Some(Self {
                    src: p.src_addr().into(),
                    dst: p.dst_addr().into(),
                    proto,
                    ttl: p.hop_limit(),
                    fragmentable: fragment.is_some(),
                    body,
                    fragment,
                })
            }
            _ => None,
        }
    }
}

#[derive(Default)]
struct Assembly {
    started: Duration,
    chunks: BTreeMap<usize, Vec<u8>>,
    length: Option<usize>,
    received: usize,
    first: Vec<u8>,
}

#[derive(Default)]
pub(super) struct Fragments(HashMap<(IpAddr, IpAddr, u32), Assembly>);

impl Fragments {
    pub fn expire(&mut self, now: Duration) {
        self.0
            .retain(|_, a| now.saturating_sub(a.started) < Duration::from_secs(30));
    }
    pub fn accept<'a>(
        &mut self,
        now: Duration,
        ip: &Ip<'a>,
        raw: &[u8],
    ) -> Option<(std::borrow::Cow<'a, [u8]>, Vec<u8>)> {
        let Some((id, start, more)) = ip.fragment else {
            return Some((std::borrow::Cow::Borrowed(ip.body), vec![]));
        };
        if ip.proto != 17 {
            return None;
        }
        self.expire(now);
        let key = (ip.src, ip.dst, id);
        // Remove on overlap, inconsistent final length, or excessive fragments.
        let mut a = self.0.remove(&key).unwrap_or_else(|| Assembly {
            started: now,
            ..Default::default()
        });
        let end = start + ip.body.len();
        if self.0.len() >= 64
            || a.chunks.len() >= 128
            || ip.body.is_empty()
            || end > if ip.src.is_ipv4() { 65515 } else { 65535 }
            || (more && !ip.body.len().is_multiple_of(8))
            || a.length.is_some_and(|l| !more || end >= l)
            || (!more
                && a.chunks
                    .last_key_value()
                    .is_some_and(|(&s, b)| s + b.len() > end))
            || a.chunks
                .range(..end)
                .next_back()
                .is_some_and(|(&s, b)| s + b.len() > start)
        {
            return None;
        }
        if !more {
            a.length = Some(end);
        }
        if start == 0 {
            a.first = raw[..raw.len().min(128)].to_vec();
        }
        a.chunks.insert(start, ip.body.to_vec());
        a.received += ip.body.len();
        if a.length == Some(a.received) {
            return Some((
                std::borrow::Cow::Owned(a.chunks.into_values().flatten().collect()),
                a.first,
            ));
        }
        self.0.insert(key, a);
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fragmentation_policy_tracks_df_and_ipv6_fragment_headers() {
        let v4 = "10.0.2.15".parse().unwrap();
        let v6 = "fd00::2".parse().unwrap();
        for (ip, flags, allowed) in [
            (v4, None, true),
            (v4, Some((0, 0x4000)), false),
            (v6, None, false),
            (v6, Some((1, 1)), true),
        ] {
            let bytes = packet(ip, ip, 17, 64, &[0; 8], flags);
            assert_eq!(Ip::parse(&bytes).unwrap().fragmentable, allowed);
        }
    }

    #[test]
    fn reordered_udp_with_overlap_and_timeout() {
        for (a, b) in [
            ("10.0.2.15:1", "1.1.1.1:53"),
            ("[fd00::f]:2", "[2001:db8::1]:53"),
        ] {
            let data = vec![17; 65507];
            let packets = udp(a.parse().unwrap(), b.parse().unwrap(), &data, 1280, 42);
            let mut f = Fragments::default();
            let first = Ip::parse(&packets[0]).unwrap();
            f.accept(Duration::ZERO, &first, &packets[0]);
            f.accept(Duration::ZERO, &first, &packets[0]);
            assert!(f.0.is_empty());
            f.accept(Duration::ZERO, &first, &packets[0]);
            f.expire(Duration::from_secs(31));
            assert!(f.0.is_empty());
            let mut complete = None;
            for packet in packets.iter().rev() {
                assert!(packet.len() <= 1280);
                let p = Ip::parse(packet).unwrap();
                complete = f.accept(Duration::ZERO, &p, packet);
            }
            let (full, first_quote) = complete.unwrap();
            assert_eq!(first_quote, packets[0][..128]);
            assert_eq!(&full[8..], data);
            assert_eq!(sum(first.src, first.dst, 17, &full), 0);
        }
    }
}
