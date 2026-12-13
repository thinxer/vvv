//! A single TCP endpoint per dispatch key. No wildcard listener or global socket scan.
use smoltcp::{
    iface::{Config, Interface, SocketHandle, SocketSet},
    phy::{self, Device, DeviceCapabilities, Medium},
    socket::tcp,
    time::Instant,
    wire::{HardwareAddress, IpCidr},
};
use std::{net::SocketAddr, time::Duration};

pub use smoltcp::socket::tcp::State;
pub const WINDOW: usize = 131072;

struct Link<'a> {
    mtu: usize,
    input: Option<&'a [u8]>,
    output: &'a mut Vec<Vec<u8>>,
}

struct Rx<'a>(&'a [u8]);
struct Tx<'a>(&'a mut Vec<Vec<u8>>);

impl phy::RxToken for Rx<'_> {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(self.0)
    }
}

impl phy::TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut packet = vec![0; len];
        let result = f(&mut packet);
        self.0.push(packet);
        result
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
        caps
    }
    fn receive(&mut self, _: Instant) -> Option<(Rx<'_>, Tx<'_>)> {
        Some((Rx(self.input.take()?), Tx(self.output)))
    }
    fn transmit(&mut self, _: Instant) -> Option<Tx<'_>> {
        (self.output.len() < 128).then_some(Tx(self.output))
    }
}

fn interface(local: SocketAddr, mtu: usize, seed: u64) -> Interface {
    let mut cfg = Config::new(HardwareAddress::Ip);
    cfg.random_seed = seed;
    let mut link = Link {
        mtu,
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
    let mut iface = interface(local, mtu, 0);
    let mut output = Vec::new();
    let mut link = Link {
        mtu,
        input: Some(packet),
        output: &mut output,
    };
    iface.poll_ingress_single(Instant::ZERO, &mut link, &mut SocketSet::new(vec![]));
    output.pop()
}

struct Progress {
    state: State,
    sending: usize,
    receiving: usize,
    deadline: Duration,
}

pub struct Tcp {
    mtu: usize,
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
        if tx_bytes == 0 || tx_bytes > 1 << 30 {
            return None;
        }
        let mut iface = interface(local, mtu, seed);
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
    pub fn ingest(&mut self, elapsed: Duration, packet: &[u8], output: &mut Vec<Vec<u8>>) {
        let now = Instant::from_micros(elapsed.as_micros() as i64);
        let mut link = Link {
            mtu: self.mtu,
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
        output: &mut Vec<Vec<u8>>,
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
                for p in upstream.drain(..) {
                    proxy.poll(now, Some(&p), &mut downstream);
                }
                for p in downstream.drain(..) {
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
        assert_ne!(frames[0][33] & 4, 0);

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
            let rst = reset(remote, 1500, &syn[0]).unwrap();
            assert!(reset(guest, 1500, &rst).is_none());
            client.poll(Duration::from_millis(1), Some(&rst), &mut vec![]);
            assert_eq!(client.socket().state(), State::Closed);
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
            for (index, ip) in data.drain(..).enumerate() {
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
            for ack in acks.drain(..) {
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
