//! A single TCP endpoint per dispatch key. No wildcard listener or global socket scan.
use smoltcp::{
    iface::{Config, Interface, SocketHandle, SocketSet},
    phy::{self, Device, DeviceCapabilities, Medium},
    socket::tcp,
    time::Instant,
    wire::{HardwareAddress, IpCidr, IpProtocol, TcpPacket, checksum},
};
use std::{
    net::SocketAddr,
    num::{NonZeroU16, NonZeroUsize},
    time::Duration,
};

pub use smoltcp::socket::tcp::State;
pub const WINDOW: usize = 131072;
// Limit each offloaded IP packet to 16 KiB including headers.
const TSO_MAX: usize = 16 * 1024;

/// Packet bytes and, for TCP segmentation offload, the payload MSS.
pub type Packet = (Vec<u8>, Option<NonZeroU16>);

struct Link<'a> {
    mtu: usize,
    tso: bool,
    input: Option<&'a [u8]>,
    output: &'a mut Vec<Packet>,
}

struct Rx<'a>(&'a [u8]);
struct Tx<'a> {
    output: &'a mut Vec<Packet>,
    tso: bool,
    mss: Option<NonZeroU16>,
}

impl phy::RxToken for Rx<'_> {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(self.0)
    }
}

impl phy::TxToken for Tx<'_> {
    fn set_meta(&mut self, meta: phy::PacketMeta) {
        self.mss = meta.segmentation_offload_size;
    }

    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut packet = vec![0; len];
        let result = f(&mut packet);
        // smoltcp delegates all TCP checksums on a segmenting device.
        // Seed GSO packets for the guest and finish ordinary packets here.
        if self.tso {
            let ip = crate::ip::Ip::parse(&packet).expect("smoltcp emitted invalid IP");
            if ip.proto == 6 {
                let len = ip.body.len();
                let start = packet.len() - len;
                let (src, dst) = (ip.src.into(), ip.dst.into());
                let mut tcp = TcpPacket::new_unchecked(&mut packet[start..]);
                if self.mss.is_some() {
                    tcp.set_checksum(checksum::pseudo_header(
                        &src,
                        &dst,
                        IpProtocol::Tcp,
                        len as u32,
                    ));
                } else {
                    tcp.fill_checksum(&src, &dst);
                }
            }
        }
        self.output.push((packet, self.mss));
        result
    }
}

impl Link<'_> {
    fn tx(&mut self) -> Tx<'_> {
        Tx {
            output: self.output,
            tso: self.tso,
            mss: None,
        }
    }
}

impl Device for Link<'_> {
    type RxToken<'a>
        = Rx<'a>
    where
        Self: 'a;
    type TxToken<'a>
        = Tx<'a>
    where
        Self: 'a;
    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ip;
        caps.max_transmission_unit = self.mtu;
        if self.tso {
            caps.segmentation.tcpv4 = NonZeroUsize::new(TSO_MAX);
            caps.segmentation.tcpv6 = NonZeroUsize::new(TSO_MAX);
            caps.checksum.tcp = phy::Checksum::Rx;
        }
        caps
    }
    fn receive(&mut self, _: Instant) -> Option<(Rx<'_>, Tx<'_>)> {
        Some((Rx(self.input.take()?), self.tx()))
    }
    fn transmit(&mut self, _: Instant) -> Option<Tx<'_>> {
        // Keep offloaded bursts within 128 KiB per poll.
        let limit = if self.tso { 8 } else { 128 };
        (self.output.len() < limit).then(|| self.tx())
    }
}

fn interface(local: SocketAddr, mtu: usize, seed: u64, tso: bool) -> Interface {
    let mut cfg = Config::new(HardwareAddress::Ip);
    cfg.random_seed = seed;
    let mut link = Link {
        mtu,
        tso,
        input: None,
        output: &mut vec![],
    };
    let mut iface = Interface::new(cfg, &mut link, Instant::ZERO);
    iface.update_ip_addrs(|addrs| {
        addrs.push(IpCidr::new(local.ip().into(), 0)).unwrap();
    });
    iface
}

/// Let smoltcp sequence the reset for an unmatched segment without allocating
/// a TCP endpoint, its two rings, or a listener.
pub(super) fn reset(local: SocketAddr, mtu: usize, packet: &[u8]) -> Option<Vec<u8>> {
    let mut iface = interface(local, mtu, 0, false);
    let mut output = Vec::new();
    let mut link = Link {
        mtu,
        tso: false,
        input: Some(packet),
        output: &mut output,
    };
    iface.poll_ingress_single(Instant::ZERO, &mut link, &mut SocketSet::new(vec![]));
    output.pop().map(|(ip, _)| ip)
}

struct Progress {
    state: State,
    sending: usize,
    receiving: usize,
    deadline: Duration,
}

pub struct Tcp {
    mtu: usize,
    tso: bool,
    iface: Interface,
    sockets: SocketSet<'static>,
    handle: SocketHandle,
    progress: Option<Progress>,
}

impl Tcp {
    /// Supply a peer for an active open (host port forward), or None for a guest SYN.
    pub fn new(local: SocketAddr, peer: Option<SocketAddr>, mtu: usize, seed: u64) -> Option<Self> {
        Self::with_tx_capacity(local, peer, mtu, seed, WINDOW)
    }

    /// The transmit ring retains unacknowledged bytes. Its size is independent
    /// of the receive window advertised to the peer and fixed for this socket.
    pub fn with_tx_capacity(
        local: SocketAddr,
        peer: Option<SocketAddr>,
        mtu: usize,
        seed: u64,
        tx_bytes: usize,
    ) -> Option<Self> {
        Self::with_offload(local, peer, mtu, seed, tx_bytes, false)
    }

    /// Enable segmentation only when negotiated for the connection's IP family.
    pub fn with_offload(
        local: SocketAddr,
        peer: Option<SocketAddr>,
        mtu: usize,
        seed: u64,
        tx_bytes: usize,
        tso: bool,
    ) -> Option<Self> {
        if tx_bytes == 0 || tx_bytes > 1 << 30 {
            return None;
        }
        let mut iface = interface(local, mtu, seed, tso);
        let mut socket = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; WINDOW]),
            tcp::SocketBuffer::new(vec![0; tx_bytes]),
        );
        socket.set_nagle_enabled(false);
        socket.set_ack_delay(None);
        if let Some(peer) = peer {
            socket.connect(iface.context(), peer, local).ok()?;
        } else {
            socket.listen(local).ok()?;
        }
        let mut sockets = SocketSet::new(vec![]);
        let handle = sockets.add(socket);
        Some(Self {
            mtu,
            tso,
            iface,
            sockets,
            handle,
            progress: None,
        })
    }

    pub fn socket(&mut self) -> &mut tcp::Socket<'static> {
        self.sockets.get_mut(self.handle)
    }

    /// Feed one packet from a burst, retaining immediate replies such as
    /// duplicate ACKs. Call poll with no input at the end of the burst to
    /// emit cumulative ACKs and data and obtain the next deadline.
    pub fn ingest(&mut self, elapsed: Duration, packet: &[u8], output: &mut Vec<Packet>) {
        let now = Instant::from_micros(elapsed.as_micros() as i64);
        let mut link = Link {
            mtu: self.mtu,
            tso: self.tso,
            input: Some(packet),
            output,
        };
        self.iface
            .poll_ingress_single(now, &mut link, &mut self.sockets);
    }

    // Bound handshakes, shutdown and stalled transfers. An established
    // connection with empty rings can remain quiet indefinitely.
    fn stall_delay(&mut self, now: Duration) -> Option<Duration> {
        let s = self.socket();
        let (state, sending, receiving) = (s.state(), s.send_queue(), s.recv_queue());
        if matches!(state, State::Listen | State::Closed | State::TimeWait)
            || (state == State::Established && sending == 0 && receiving == 0)
        {
            self.progress = None;
            return None;
        }
        if let Some(p) = &self.progress
            && (p.state, p.sending, p.receiving) == (state, sending, receiving)
        {
            return Some(p.deadline.saturating_sub(now));
        }
        let limit = Duration::from_secs(120);
        self.progress = Some(Progress {
            state,
            sending,
            receiving,
            deadline: now + limit,
        });
        Some(limit)
    }

    /// Drive once per input, buffer change or deadline. Drain output before polling again.
    pub fn poll(
        &mut self,
        elapsed: Duration,
        input: Option<&[u8]>,
        output: &mut Vec<Packet>,
    ) -> Option<Duration> {
        if let Some(packet) = input {
            self.ingest(elapsed, packet, output);
        }
        let stall = self.stall_delay(elapsed);
        if stall == Some(Duration::ZERO) {
            self.socket().abort();
        }
        let now = Instant::from_micros(elapsed.as_micros() as i64);
        let mut link = Link {
            mtu: self.mtu,
            tso: self.tso,
            input: None,
            output,
        };
        self.iface.poll(now, &mut link, &mut self.sockets);
        let delay = self.iface.poll_delay(now, &self.sockets).map(Into::into);
        delay.into_iter().chain(stall).min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link() -> impl FnMut(&mut Tcp, &mut Tcp, u64) {
        let mut downstream = vec![];
        let mut upstream = vec![];
        move |guest: &mut Tcp, proxy: &mut Tcp, ms| {
            let now = Duration::from_millis(ms);
            guest.poll(now, None, &mut upstream);
            proxy.poll(now, None, &mut downstream);
            for _ in 0..8 {
                for (p, _) in upstream.drain(..) {
                    proxy.poll(now, Some(&p), &mut downstream);
                }
                for (p, _) in downstream.drain(..) {
                    guest.poll(now, Some(&p), &mut upstream);
                }
            }
        }
    }

    #[test]
    fn idle_connections_survive_but_stalled_sends_and_handshakes_expire() {
        let remote = "203.0.113.4:443".parse().unwrap();
        let client = || Tcp::new("10.0.2.15:1111".parse().unwrap(), Some(remote), 1500, 1).unwrap();
        let mut guest = client();
        let mut proxy = Tcp::new(remote, None, 1500, 2).unwrap();
        let mut pump = link();
        pump(&mut guest, &mut proxy, 0);
        pump(&mut guest, &mut proxy, 600_000);
        assert_eq!(proxy.socket().state(), State::Established);
        proxy.socket().send_slice(b"hello").unwrap();
        pump(&mut guest, &mut proxy, 600_001);
        assert_eq!(guest.socket().recv_queue(), 5);
        let mut frames = vec![];
        proxy.socket().send_slice(b"unacked").unwrap();
        proxy.poll(Duration::from_secs(601), None, &mut frames);
        frames.clear();
        proxy.poll(Duration::from_secs(721), None, &mut frames);
        assert_eq!(proxy.socket().state(), State::Closed);
        assert_eq!(frames.len(), 1);
        assert_ne!(frames[0].0[33] & 4, 0);

        let mut pending = client();
        pending.poll(Duration::ZERO, None, &mut vec![]);
        pending.poll(Duration::from_secs(120), None, &mut vec![]);
        assert_eq!(pending.socket().state(), State::Closed);
    }

    #[test]
    fn unmatched_syn_is_reset_without_a_socket() {
        for (guest, remote) in [
            ("10.0.2.15:1111", "203.0.113.4:443"),
            ("[fd00::15]:1111", "[2001:db8::7]:443"),
        ] {
            let guest = guest.parse().unwrap();
            let remote = remote.parse().unwrap();
            let mut client = Tcp::new(guest, Some(remote), 1500, 1).unwrap();
            let mut syn = vec![];
            client.poll(Duration::ZERO, None, &mut syn);
            let rst = reset(remote, 1500, &syn[0].0).unwrap();
            assert!(reset(guest, 1500, &rst).is_none());
            client.poll(Duration::from_millis(1), Some(&rst), &mut vec![]);
            assert_eq!(client.socket().state(), State::Closed);
        }
    }

    #[test]
    fn negotiated_offload_respects_peer_mss_for_both_families() {
        for (local, remote, enable) in [
            ("10.0.2.15:1111", "203.0.113.4:443", true),
            ("10.0.2.15:1111", "203.0.113.4:443", false),
            ("[fd00::15]:1111", "[2001:db8::7]:443", true),
            ("[fd00::15]:1111", "[2001:db8::7]:443", false),
        ] {
            let remote: SocketAddr = remote.parse().unwrap();
            let mut guest = Tcp::new(local.parse().unwrap(), Some(remote), 1400, 1).unwrap();
            let mut proxy = Tcp::with_offload(remote, None, 1500, 2, WINDOW, enable).unwrap();
            link()(&mut guest, &mut proxy, 0);
            assert_eq!(guest.socket().state(), State::Established);
            let now = Duration::from_millis(1);
            let mut packets = vec![];
            let mut replies = vec![];
            let data = vec![42; 32001];
            proxy.socket().send_slice(&data).unwrap();
            proxy.poll(now, None, &mut packets);
            if enable {
                assert_eq!(packets.len(), 2);
                assert!(
                    packets
                        .iter()
                        .all(|(ip, mss)| ip.len() <= TSO_MAX && mss.is_some())
                );
            } else {
                assert!(packets.len() > 20);
            }
            for (mut bytes, mss) in packets {
                let ip = crate::ip::Ip::parse(&bytes).unwrap();
                let start = bytes.len() - ip.body.len();
                let (src, dst) = (ip.src.into(), ip.dst.into());
                if let Some(mss) = mss {
                    assert!(enable);
                    assert_eq!(mss.get(), if remote.is_ipv4() { 1360 } else { 1340 });
                    let tcp = TcpPacket::new_checked(ip.body).unwrap();
                    assert_eq!(
                        tcp.checksum(),
                        checksum::pseudo_header(&src, &dst, IpProtocol::Tcp, ip.body.len() as u32)
                    );
                    TcpPacket::new_unchecked(&mut bytes[start..]).fill_checksum(&src, &dst);
                } else {
                    assert!(bytes.len() <= 1400);
                }
                guest.ingest(now, &bytes, &mut replies);
            }
            let mut received = vec![0; data.len()];
            assert_eq!(
                guest.socket().recv_slice(&mut received).unwrap(),
                data.len()
            );
            assert_eq!(received, data);
        }
    }

    #[test]
    fn device_tcp_superpacket_is_accepted_once_and_delivers_fin() {
        use crate::{Action, Gateway, Network, ip};
        let net = Network::new(17, 1500).unwrap();
        for (local, remote) in [
            ("10.0.2.15:1111", "203.0.113.4:443"),
            ("[fd00:0:11::15]:1111", "[2001:db8::7]:443"),
        ] {
            let (local, remote): (SocketAddr, SocketAddr) =
                (local.parse().unwrap(), remote.parse().unwrap());
            let mut guest = Tcp::new(local, Some(remote), 1500, 1).unwrap();
            let mut proxy = Tcp::new(remote, None, 1500, 2).unwrap();
            link()(&mut guest, &mut proxy, 0);
            let mut frames = vec![];
            let now = Duration::from_millis(1);
            guest.socket().send_slice(&[1]).unwrap();
            guest.poll(now, None, &mut frames);
            let (ip, _) = frames.pop().unwrap();
            let mut segment = ip::Ip::parse(&ip).unwrap().body.to_vec();
            let header_len = segment.len() - 1;
            let max_tcp_len = if local.is_ipv4() { 65535 - 20 } else { 65535 };
            segment.resize(max_tcp_len, 1);
            segment[13] |= 1;
            segment[16..18].fill(0);
            let check = ip::sum(local.ip(), remote.ip(), 6, &segment);
            segment[16..18].copy_from_slice(&check.to_be_bytes());
            let mut frame = net.frame(&ip::packet(local.ip(), remote.ip(), 6, 64, &segment, None));
            frame[6..12].copy_from_slice(&net.guest_mac);
            let mut gw = Gateway::new(net);
            assert!(gw.receive(now, &frame).is_none());
            let Some(Action::Tcp { ip, .. }) = gw.receive_from_device(now, &frame) else {
                panic!("missing TCP segment");
            };
            proxy.ingest(now, &ip, &mut frames);
            proxy.ingest(now, &ip, &mut frames);
            assert_eq!(proxy.socket().recv_queue(), max_tcp_len - header_len);
            assert_eq!(proxy.socket().state(), State::CloseWait);
            frame.push(0);
            assert!(gw.receive_from_device(now, &frame).is_none());
            frame.pop();
            *frame.last_mut().unwrap() ^= 1;
            assert!(gw.receive_from_device(now, &frame).is_none());
        }
    }

    #[test]
    fn burst_acknowledges_in_order_data_and_reports_gaps_immediately() {
        let remote = "203.0.113.4:443".parse().unwrap();
        let mut guest = Tcp::new("10.0.2.15:1111".parse().unwrap(), Some(remote), 1500, 1).unwrap();
        let mut proxy = Tcp::new(remote, None, 1500, 2).unwrap();
        link()(&mut guest, &mut proxy, 0);
        let mut data = vec![];
        let mut acks = vec![];
        for ms in 1..=2 {
            let now = Duration::from_millis(ms);
            let payload: [u8; 4096] = std::array::from_fn(|i| (i % 251) as u8 ^ ms as u8);
            assert_eq!(guest.socket().send_slice(&payload).unwrap(), payload.len());
            guest.poll(now, None, &mut data);
            assert!(data.len() > 1);
            if ms == 2 {
                data.swap(0, 1);
            }
            for (index, (ip, _)) in data.drain(..).enumerate() {
                proxy.ingest(now, &ip, &mut acks);
                if ms == 2 && index == 0 {
                    assert_eq!(acks.len(), 1);
                }
            }
            if ms == 1 {
                assert!(acks.is_empty());
            }
            proxy.poll(now, None, &mut acks);
            if ms == 1 {
                assert_eq!(acks.len(), 1);
            }
            for (ack, _) in acks.drain(..) {
                guest.poll(now, Some(&ack), &mut data);
            }
            assert_eq!(guest.socket().send_queue(), 0);
            let mut received = [0; 4096];
            assert_eq!(
                proxy.socket().recv_slice(&mut received).unwrap(),
                payload.len()
            );
            assert_eq!(received, payload);
        }
    }

    #[test]
    fn transmit_capacity_and_backpressure_are_independent_of_receive_window() {
        let remote = "203.0.113.4:443".parse().unwrap();
        for capacity in [64 * 1024, 1024 * 1024] {
            let mut guest =
                Tcp::new("10.0.2.15:1111".parse().unwrap(), Some(remote), 1500, 1).unwrap();
            let mut proxy = Tcp::with_tx_capacity(remote, None, 1500, 2, capacity).unwrap();
            let mut pump = link();
            pump(&mut guest, &mut proxy, 0);
            assert_eq!(proxy.socket().recv_capacity(), WINDOW);
            assert_eq!(
                proxy.socket().send_slice(&vec![3; capacity + 1]).unwrap(),
                capacity
            );
            assert!(!proxy.socket().can_send());
            pump(&mut guest, &mut proxy, 1);
            assert!(proxy.socket().can_send());
            assert_eq!(
                proxy.socket().send_queue() + guest.socket().recv_queue(),
                capacity
            );
        }
    }

    #[test]
    fn full_window_then_one_byte_and_fin() {
        for (guest, remote) in [
            ("10.0.2.15:1111", "203.0.113.4:443"),
            ("[fd00::15]:1111", "[2001:db8::7]:443"),
        ] {
            let remote = remote.parse().unwrap();
            let mut guest = Tcp::new(guest.parse().unwrap(), Some(remote), 1500, 1).unwrap();
            let mut proxy = Tcp::new(remote, None, 1500, 2).unwrap();
            let mut pump = link();
            pump(&mut guest, &mut proxy, 0);
            assert_eq!(proxy.socket().send_slice(&[7; WINDOW]).unwrap(), WINDOW);
            pump(&mut guest, &mut proxy, 1);
            assert_eq!(guest.socket().recv_queue(), WINDOW);
            proxy.socket().send_slice(&[9]).unwrap();
            proxy.socket().close();
            pump(&mut guest, &mut proxy, 2);
            assert!(guest.socket().may_recv());
            assert_eq!(guest.socket().recv_slice(&mut [0]).unwrap(), 1);
            pump(&mut guest, &mut proxy, 1000);
            let mut data = vec![0; WINDOW + 1];
            let mut read = 0;
            for ms in [1100, 2000, 4000] {
                pump(&mut guest, &mut proxy, ms);
                if guest.socket().can_recv() {
                    read += guest.socket().recv_slice(&mut data[read..]).unwrap();
                }
            }
            assert_eq!(read, WINDOW);
            assert_eq!(data[WINDOW - 1], 9);
            assert!(!guest.socket().may_recv());
            assert!(guest.socket().may_send());
        }
    }
}
