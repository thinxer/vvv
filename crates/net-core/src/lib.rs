//! Guest network protocols. Time, packet storage and host I/O are supplied by the caller.
mod ip;
pub mod tcp;

pub use ip::Flow;
use ip::{Fragments, Ip, packet, sum, udp, word};
use smoltcp::wire::{DhcpMessageType, DhcpOption, DhcpPacket, DhcpRepr, TcpPacket, checksum};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

pub const GUEST: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 15);
pub const ROUTER: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
const LINK_LOCAL: Ipv6Addr = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1);
const MAC: [u8; 6] = [2, 0, 0, 0, 0, 2];

#[derive(Clone, Copy)]
pub struct Network {
    pub guest_mac: [u8; 6],
    pub gateway6: Ipv6Addr,
    pub dns4: Option<Ipv4Addr>,
    pub dns6: Option<Ipv6Addr>,
    mtu: usize,
}

pub struct Datagram {
    pub data: Vec<u8>,
    pub quote: Vec<u8>,
    pub fragmentable: bool,
}

pub enum Action {
    Reply(Vec<u8>),
    Tcp {
        flow: Flow,
        syn: bool,
        reset: bool,
        ip: Vec<u8>,
    },
    Udp {
        flow: Flow,
        datagram: Datagram,
    },
}

#[derive(Clone, Copy)]
pub enum Failure {
    Unreachable,
    Refused,
    TooBig(u32),
    Expired,
    Prohibited,
}

pub struct Gateway {
    pub net: Network,
    fragments: Fragments,
}

fn ethernet(dst: [u8; 6], kind: u16, data: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(14 + data.len());
    frame.extend(dst);
    frame.extend(MAC);
    frame.extend(kind.to_be_bytes());
    frame.extend_from_slice(data);
    frame
}

fn icmp(src: IpAddr, dst: IpAddr, mut body: Vec<u8>) -> Vec<u8> {
    body[2..4].fill(0);
    let (proto, check) = if src.is_ipv4() {
        (1, !checksum::data(&body))
    } else {
        (58, sum(src, dst, 58, &body))
    };
    body[2..4].copy_from_slice(&check.to_be_bytes());
    packet(src, dst, proto, 255, &body, None)
}

impl Network {
    pub fn new(id: u64, mtu: usize) -> Option<Self> {
        if !(1280..=1500).contains(&mtu) {
            return None;
        }
        let [_, _, _, a, b, c, d, e] = id.to_be_bytes();
        Some(Self {
            guest_mac: [0x06, a, b, c, d, e],
            gateway6: Ipv6Addr::from_octets([0xfd, a, b, c, d, e, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
            dns4: Some(Ipv4Addr::new(1, 1, 1, 1)),
            dns6: Some("2606:4700:4700::1111".parse().unwrap()),
            mtu,
        })
    }
    pub fn mtu(&self) -> usize {
        self.mtu
    }
    pub fn frame(&self, ip: &[u8]) -> Vec<u8> {
        ethernet(
            self.guest_mac,
            if ip[0] >> 4 == 4 { 0x0800 } else { 0x86dd },
            ip,
        )
    }
    pub fn reset(&self, flow: Flow, packet: &[u8]) -> Option<Vec<u8>> {
        tcp::reset(flow.remote, self.mtu, packet).map(|ip| self.frame(&ip))
    }
    pub fn datagram(&self, flow: Flow, data: &[u8], id: u32) -> Vec<Vec<u8>> {
        udp(flow.remote, flow.guest, data, self.mtu, id)
            .iter()
            .map(|p| self.frame(p))
            .collect()
    }
    pub fn is_gateway(&self, addr: IpAddr) -> bool {
        addr == ROUTER || addr == self.gateway6 || addr == LINK_LOCAL
    }
    pub fn error(&self, guest: IpAddr, quote: &[u8], failure: Failure) -> Vec<u8> {
        let v4 = guest.is_ipv4();
        let (kind, code, value) = match (v4, failure) {
            (true, Failure::Refused) => (3, 3, 0),
            (true, Failure::TooBig(mtu)) => (3, 4, mtu),
            (true, Failure::Expired) => (11, 0, 0),
            (true, Failure::Prohibited) => (3, 13, 0),
            (true, Failure::Unreachable) => (3, 1, 0),
            (false, Failure::Refused) => (1, 4, 0),
            (false, Failure::TooBig(mtu)) => (2, 0, mtu.max(1280)),
            (false, Failure::Expired) => (3, 0, 0),
            (false, Failure::Prohibited) => (1, 1, 0),
            (false, Failure::Unreachable) => (1, 0, 0),
        };
        let mut b = vec![kind, code, 0, 0];
        b.extend(value.to_be_bytes());
        b.extend_from_slice(&quote[..quote.len().min(if v4 { 548 } else { 1232 })]);
        self.frame(&icmp(
            if v4 {
                ROUTER.into()
            } else {
                self.gateway6.into()
            },
            guest,
            b,
        ))
    }
    pub fn advertisement(&self) -> Vec<u8> {
        let mut b = vec![134, 0, 0, 0, 64, 0, 7, 8, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1];
        b.extend(MAC);
        b.extend([5, 1, 0, 0]);
        b.extend((self.mtu as u32).to_be_bytes());
        b.extend([3, 4, 64, 0xc0]);
        b.extend(86400u32.to_be_bytes());
        b.extend(14400u32.to_be_bytes());
        b.extend([0; 4]);
        b.extend((self.gateway6.to_bits() & (u128::MAX << 64)).to_be_bytes());
        if let Some(dns) = self.dns6 {
            b.extend([25, 3, 0, 0]); // RDNSS, one address
            b.extend(1800u32.to_be_bytes());
            b.extend(dns.octets());
        }
        ethernet(
            [0x33, 0x33, 0, 0, 0, 1],
            0x86dd,
            &icmp(
                LINK_LOCAL.into(),
                Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1).into(),
                b,
            ),
        )
    }
    fn dhcp(&self, data: &[u8]) -> Option<Vec<u8>> {
        use DhcpMessageType::*;
        let req = DhcpPacket::new_checked(data).ok()?;
        let mut r = DhcpRepr::parse(&req).ok()?;
        if r.server_identifier.is_some_and(|s| s != ROUTER)
            || r.client_hardware_address.0 != self.guest_mac
        {
            return None;
        }
        r.message_type = match r.message_type {
            Discover => Offer,
            Request
                if r.requested_ip.is_some_and(|ip| ip != GUEST)
                    || (!r.client_ip.is_unspecified() && r.client_ip != GUEST) =>
            {
                Nak
            }
            Request => Ack,
            _ => return None,
        };
        r.your_ip = if r.message_type == Nak {
            Ipv4Addr::UNSPECIFIED
        } else {
            GUEST
        };
        r.server_ip = ROUTER;
        r.server_identifier = Some(ROUTER);
        r.router = Some(ROUTER);
        r.subnet_mask = Some(Ipv4Addr::new(255, 255, 255, 0));
        r.lease_duration = Some(86400);
        r.parameter_request_list = None;
        r.requested_ip = None;
        r.max_size = None;
        r.renew_duration = None;
        r.rebind_duration = None;
        r.client_identifier = None;
        r.dns_servers = None;
        let mtu = (self.mtu as u16).to_be_bytes();
        let dns = self.dns4.map(|ip| ip.octets());
        let mut options = vec![DhcpOption {
            kind: 26,
            data: &mtu,
        }];
        if let Some(dns) = &dns {
            options.push(DhcpOption { kind: 6, data: dns });
        }
        if let Some(id) = req.options().find(|o| o.kind == 61) {
            options.push(id);
        }
        r.additional_options = &options;
        let mut bytes = vec![0; r.buffer_len().max(300)];
        r.emit(&mut DhcpPacket::new_unchecked(&mut bytes[..]))
            .ok()?;
        let dst = if r.client_ip == GUEST && r.message_type == Ack {
            GUEST
        } else {
            Ipv4Addr::BROADCAST
        };
        let reply = udp((ROUTER, 67).into(), (dst, 68).into(), &bytes, self.mtu, 0).pop()?;
        Some(ethernet(
            if dst == GUEST {
                self.guest_mac
            } else {
                [255; 6]
            },
            0x800,
            &reply,
        ))
    }
    fn control(&self, p: &Ip<'_>, b: &[u8]) -> Option<Vec<u8>> {
        if b.len() < 8 || b[1] != 0 {
            return None;
        }
        match (p.src, p.proto, b[0]) {
            (IpAddr::V4(GUEST), 1, 8) if p.dst == ROUTER && checksum::data(b) == 65535 => {
                let mut echo = b.to_vec();
                echo[0] = 0;
                Some(self.frame(&icmp(p.dst, p.src, echo)))
            }
            (IpAddr::V6(s), 58, kind) if sum(p.src, p.dst, 58, b) == 0 => match kind {
                128 if self.is_gateway(p.dst) && !s.is_unspecified() => {
                    let mut echo = b.to_vec();
                    echo[0] = 129;
                    Some(self.frame(&icmp(p.dst, p.src, echo)))
                }
                133 if p.ttl == 255 => Some(self.advertisement()),
                135 if p.ttl == 255 => {
                    let target = Ipv6Addr::from_octets(b.get(8..24)?.try_into().ok()?);
                    if !self.is_gateway(target.into()) {
                        return None;
                    }
                    let dad = s.is_unspecified();
                    let mut na = vec![136, 0, 0, 0, if dad { 0xa0 } else { 0xe0 }, 0, 0, 0];
                    na.extend(target.octets());
                    na.extend([2, 1]);
                    na.extend(MAC);
                    let (dst, mac) = if dad {
                        (
                            Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1),
                            [0x33, 0x33, 0, 0, 0, 1],
                        )
                    } else {
                        (s, self.guest_mac)
                    };
                    Some(ethernet(mac, 0x86dd, &icmp(target.into(), dst.into(), na)))
                }
                _ => None,
            },
            _ => None,
        }
    }
}

impl Gateway {
    pub fn new(net: Network) -> Self {
        Self {
            net,
            fragments: Fragments::default(),
        }
    }
    pub fn expire(&mut self, now: Duration) {
        self.fragments.expire(now);
    }
    pub fn receive(&mut self, now: Duration, frame: &[u8]) -> Option<Action> {
        if frame.len() > 14 + self.net.mtu {
            return None;
        }
        self.receive_from_device(now, frame)
    }

    /// Like receive, but also accepts TCP superpackets validated by the device.
    pub fn receive_from_device(&mut self, now: Duration, frame: &[u8]) -> Option<Action> {
        let data = frame.get(14..)?;
        let kind = word(&frame[12..]);
        // Only IPv6 excludes the fixed header from its 16-bit length.
        let max_ip = u16::MAX as usize + if kind == 0x86dd { 40 } else { 0 };
        if frame[6..12] != self.net.guest_mac || data.len() > max_ip {
            return None;
        }
        if kind == 0x806 && data.len() <= self.net.mtu {
            let mut arp = data.get(..28)?.to_vec();
            if arp[..8] != [0, 1, 8, 0, 6, 4, 0, 1] || arp[24..] != ROUTER.octets() {
                return None;
            }
            arp[7] = 2;
            arp.copy_within(8..18, 18);
            arp[8..14].copy_from_slice(&MAC);
            arp[14..18].copy_from_slice(&ROUTER.octets());
            return Some(Action::Reply(ethernet(self.net.guest_mac, kind, &arp)));
        }
        let p = Ip::parse(data)?;
        if data.len() > self.net.mtu && p.proto != 6 {
            return None;
        }
        if kind != if p.src.is_ipv4() { 0x800 } else { 0x86dd } {
            return None;
        }
        let (body, first) = self.fragments.accept(now, &p, data)?;
        if p.proto == 1 || p.proto == 58 {
            return self.net.control(&p, &body).map(Action::Reply);
        }
        if body.len() < 8 || !matches!(p.proto, 6 | 17) {
            return None;
        }
        let flow = Flow {
            guest: SocketAddr::new(p.src, word(&body)),
            remote: SocketAddr::new(p.dst, word(&body[2..])),
        };
        if flow.guest.port() == 0 || flow.remote.port() == 0 {
            return None;
        }
        if p.proto == 17 {
            if word(&body[4..]) as usize != body.len() {
                return None;
            }
            if word(&body[6..]) == 0 {
                if p.src.is_ipv6() {
                    return None;
                }
            } else if sum(p.src, p.dst, 17, &body) != 0 {
                return None;
            }
            if p.src.is_ipv4() && flow.guest.port() == 68 && flow.remote.port() == 67 {
                return self.net.dhcp(&body[8..]).map(Action::Reply);
            }
        }
        match p.src {
            IpAddr::V4(GUEST) => {}
            IpAddr::V6(s)
                if s.octets()[..8] == self.net.gateway6.octets()[..8] && s != self.net.gateway6 => {
            }
            _ => return None,
        }
        if p.dst.is_multicast() || p.dst.is_unspecified() || p.dst == Ipv4Addr::BROADCAST {
            return None;
        }
        if p.ttl <= 1 && !self.net.is_gateway(p.dst) {
            return Some(Action::Reply(self.net.error(p.src, data, Failure::Expired)));
        }
        if p.proto == 6 {
            let tcp = TcpPacket::new_checked(&body).ok()?;
            if !tcp.verify_checksum(&p.src.into(), &p.dst.into()) {
                return None;
            }
            Some(Action::Tcp {
                flow,
                syn: tcp.syn() && !tcp.ack() && !tcp.rst() && !tcp.fin(),
                reset: tcp.rst(),
                ip: data.to_vec(),
            })
        } else {
            Some(Action::Udp {
                flow,
                datagram: Datagram {
                    fragmentable: p.fragmentable,
                    data: body[8..].to_vec(),
                    quote: if first.is_empty() {
                        data[..data.len().min(128)].to_vec()
                    } else {
                        first
                    },
                },
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lease_and_router_advertise_real_resolvers() {
        let n = Network::new(42, 1400).unwrap();
        let mut discover = vec![0; 240];
        discover[..3].copy_from_slice(&[1, 1, 6]);
        discover[28..34].copy_from_slice(&n.guest_mac);
        discover[236..].copy_from_slice(&[99, 130, 83, 99]);
        discover.extend([53, 1, 1, 255]);
        let response = n.dhcp(&discover).unwrap();
        let wire = DhcpPacket::new_checked(&response[42..]).unwrap();
        let offer = DhcpRepr::parse(&wire).unwrap();
        assert_eq!(offer.message_type, DhcpMessageType::Offer);
        assert_eq!(offer.your_ip, GUEST);
        assert_eq!(offer.router, Some(ROUTER));
        assert_eq!(offer.dns_servers.unwrap()[0], n.dns4.unwrap());
        assert!(wire.options().any(|o| o.kind == 26 && word(o.data) == 1400));
        let ra = n.advertisement();
        let ip = Ip::parse(&ra[14..]).unwrap();
        assert_eq!(ip.ttl, 255);
        assert_eq!(sum(ip.src, ip.dst, 58, ip.body), 0);
        assert_eq!(ip.body[0], 134);
        assert!(ip.body.ends_with(&n.dns6.unwrap().octets()));
    }

    #[test]
    fn packet_too_big_includes_original_header_and_valid_checksum() {
        let n = Network::new(17, 1500).unwrap();
        let q = [0x40; 128];
        let v4 = n.error(GUEST.into(), &q, Failure::TooBig(1320));
        let p = Ip::parse(&v4[14..]).unwrap();
        assert_eq!(&p.body[..2], &[3, 4]);
        assert_eq!(word(&p.body[6..]), 1320);
        assert_eq!(checksum::data(p.body), 65535);
        assert_eq!(&p.body[8..], &q);
        let v6 = n.error("fd00::f".parse().unwrap(), &q, Failure::TooBig(1200));
        let p = Ip::parse(&v6[14..]).unwrap();
        assert_eq!(&p.body[..2], &[2, 0]);
        assert_eq!(word(&p.body[6..]), 1280);
        assert_eq!(sum(p.src, p.dst, 58, p.body), 0);
        assert_eq!(&p.body[8..], &q);
    }

    #[test]
    fn dns_is_ordinary_udp_and_corruption_is_dropped() {
        let net = Network::new(7, 1500).unwrap();
        let mut gw = Gateway::new(net);
        let packet = udp(
            (GUEST, 2222).into(),
            (net.dns4.unwrap(), 53).into(),
            b"ordinary",
            1500,
            1,
        )
        .pop()
        .unwrap();
        let mut frame = net.frame(&packet);
        frame[6..12].copy_from_slice(&net.guest_mac);
        let Some(Action::Udp { datagram, .. }) = gw.receive(Duration::ZERO, &frame) else {
            panic!("missing DNS datagram");
        };
        assert_eq!(datagram.data, b"ordinary");
        assert!(datagram.fragmentable);
        *frame.last_mut().unwrap() ^= 1;
        assert!(gw.receive(Duration::ZERO, &frame).is_none());
    }
}
