use crate::Job;
use std::{
    collections::VecDeque,
    io::{self, ErrorKind},
    net::SocketAddr,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::AsyncWriteExt,
    net::{TcpStream, UdpSocket},
    sync::{
        OwnedSemaphorePermit, Semaphore,
        mpsc::{Receiver, Sender},
    },
    time::{Instant, timeout},
};
use vvv_net_core::{
    Datagram, Failure, Flow, Network,
    tcp::{Packet, State, Tcp},
};
use vvv_net_upstream::{DatagramError, Datagrams, Upstream};

const CONNECT: Duration = Duration::from_secs(15);
const UDP_IDLE: Duration = Duration::from_secs(120);
const FORWARD_IDLE: Duration = Duration::from_secs(60);
pub type Frames = Sender<Packet>;

// Each flow slot already accounts for the receive ring and MIN_TX. Only
// additional transmit space competes for this shared pool, in 64 KiB units.
const MIN_TX: usize = 64 * 1024;
const EXTRA_UNITS: usize = 32 * 1024 * 1024 / MIN_TX;

#[derive(Clone)]
pub struct TxPool(Arc<Semaphore>);

struct TxAllocation(Option<OwnedSemaphorePermit>);

impl TxAllocation {
    fn capacity(&self) -> usize {
        MIN_TX * (1 + self.0.as_ref().map_or(0, OwnedSemaphorePermit::num_permits))
    }
}

impl TxPool {
    pub fn new() -> Self {
        Self(Arc::new(Semaphore::new(EXTRA_UNITS)))
    }

    fn reserve(&self) -> TxAllocation {
        // Choose a power of two up to 1 MiB. Leave room for a burst of
        // 16 sockets at this tier, then hand out the last units singly.
        let free = self.0.available_permits();
        let units = [16, 8, 4]
            .into_iter()
            .find(|&n| free >= 16 * n)
            .unwrap_or(2);
        TxAllocation(
            self.0
                .clone()
                .try_acquire_many_owned((units - 1) as u32)
                .ok(),
        )
    }
}

// Only guest sends contribute quotes. Never allocate state for a new sender.
#[derive(Default)]
struct Quotes(VecDeque<(SocketAddr, Vec<u8>)>);

impl Quotes {
    fn remember(&mut self, dest: SocketAddr, quote: Vec<u8>) {
        if self.0.len() == 4 {
            self.0.pop_front();
        }
        self.0.push_back((dest, quote));
    }

    fn find(&self, dest: SocketAddr) -> Option<&[u8]> {
        self.0
            .iter()
            .rev()
            .find(|(peer, _)| *peer == dest)
            .map(|(_, quote)| quote.as_slice())
    }
}

pub struct Relay {
    pub flow: Flow,
    pub net: Network,
    pub output: Frames,
    pub input: Receiver<Job>,
}

pub enum Open {
    Forward(TcpStream),
    Connect {
        upstream: Arc<Upstream>,
        dest: SocketAddr,
        permit: OwnedSemaphorePermit,
        syn: Vec<u8>,
    },
}

impl Relay {
    pub async fn tcp(mut self, open: Open, pool: TxPool, tso: bool) {
        let (mut stream, mut packet) = match open {
            Open::Forward(s) => (s, None),
            Open::Connect {
                upstream,
                dest,
                permit,
                syn,
            } => {
                let result = timeout(CONNECT, upstream.connect(dest)).await;
                drop(permit);
                let Ok(Ok(stream)) = result else {
                    if let Some(rst) = self.net.reset(self.flow, &syn) {
                        let _ = self.output.send((rst, None)).await;
                    }
                    return;
                };
                (stream, Some(syn))
            }
        };
        let allocation = pool.reserve();
        let Some(mut tcp) = Tcp::with_offload(
            self.flow.remote,
            packet.is_none().then_some(self.flow.guest),
            self.net.mtu(),
            crate::nonce(),
            allocation.capacity(),
            tso,
        ) else {
            return;
        };
        let start = Instant::now();
        let mut frames = vec![];
        let _ = stream.set_nodelay(true);
        let mut shutdown = false;
        loop {
            let now = start.elapsed();
            // Process only packets already queued. One egress pass can ACK
            // a whole in-order burst and one host write can consume its data.
            // Flush immediately on a gap, control reply or state transition.
            if let Some(ip) = packet.take() {
                tcp.ingest(now, &ip, &mut frames);
                for _ in 1..32 {
                    if !frames.is_empty() || tcp.socket().state() != State::Established {
                        break;
                    }
                    let Ok(Job::Tcp(ip, _permit)) = self.input.try_recv() else {
                        break;
                    };
                    tcp.ingest(now, &ip, &mut frames);
                }
            }
            let delay = tcp.poll(now, None, &mut frames);
            for (ip, mss) in frames.drain(..) {
                if self.output.send((self.net.frame(&ip), mss)).await.is_err() {
                    return;
                }
            }
            let s = tcp.socket();
            let handshake = matches!(s.state(), State::SynSent | State::SynReceived);
            // abort() retains queued bytes. Once the reset has been flushed,
            // never retry a failed host write, even with unread guest data.
            if matches!(s.state(), State::Listen | State::Closed) {
                return;
            }
            if !handshake && !s.may_recv() && !shutdown {
                let _ = stream.shutdown().await;
                shutdown = true;
            }
            let can_read = s.can_send();
            let can_write = s.can_recv();
            let io_result = tokio::select! {
                input = self.input.recv() => {
                    let Some(Job::Tcp(data, _permit)) = input else { return };
                    packet = Some(data);
                    continue;
                }
                _ = tokio::time::sleep(delay.unwrap_or_default()), if delay.is_some() => continue,
                ready = stream.readable(), if can_read => {
                    ready.and_then(|_| {
                        s.send(|buf| {
                            let result = stream.try_read(buf);
                            (result.as_ref().copied().unwrap_or(0), result)
                        }).expect("send capacity checked before select")
                    }).map(|n| {
                        if n == 0 { s.close(); }
                    })
                }
                ready = stream.writable(), if can_write => {
                    ready.and_then(|_| {
                        s.recv(|buf| {
                            let result = stream.try_write(buf);
                            (result.as_ref().copied().unwrap_or(0), result)
                        }).expect("receive data checked before select")
                    }).map(|_| ())
                }
            };
            if let Err(e) = io_result
                && e.kind() != ErrorKind::WouldBlock
            {
                s.abort();
            }
        }
    }

    async fn error(&self, quote: &[u8], failure: Failure) {
        let _ = self
            .output
            .send((self.net.error(self.flow.guest.ip(), quote, failure), None))
            .await;
    }

    fn delayed_error(&self, quotes: &Quotes, event: DatagramError) {
        if let Some(quote) = quotes.find(event.dest) {
            let reason = match event.mtu {
                Some(mtu) => Failure::TooBig(mtu.clamp(68, self.net.mtu() as u32)),
                None => failure(event.error),
            };
            let _ = self
                .output
                .try_send((self.net.error(self.flow.guest.ip(), quote, reason), None));
        }
    }

    async fn send_udp(
        &self,
        socket: &Datagrams,
        peer: SocketAddr,
        packet: Datagram,
        quotes: &mut Quotes,
    ) -> bool {
        // A pending ICMP error for a previous destination can interrupt
        // sendto. Report it against its own quote, then retry at most once.
        for _ in 0..2 {
            let Err(e) = socket.send_to(&packet.data, peer).await else {
                if self.net.is_gateway(self.flow.remote.ip()) || socket.reports_errors() {
                    quotes.remember(peer, packet.quote);
                }
                return true;
            };
            let reason = match socket.take_error() {
                Some(err) if !err.local => {
                    self.delayed_error(quotes, err);
                    continue;
                }
                Some(DatagramError { mtu: Some(mtu), .. }) => {
                    Failure::TooBig(mtu.clamp(68, self.net.mtu() as u32))
                }
                _ if e.raw_os_error() == Some(libc::EMSGSIZE) => {
                    Failure::TooBig(socket.guest_mtu(peer, self.net.mtu()))
                }
                _ => failure(e),
            };
            self.error(&packet.quote, reason).await;
            break;
        }
        false
    }

    pub async fn udp(mut self, upstream: Arc<Upstream>, dest: SocketAddr, first: Datagram) {
        let guest = self.flow.guest;
        let local = self.net.is_gateway(self.flow.remote.ip());
        let open = async {
            if local {
                Datagrams::loopback(dest).await
            } else {
                upstream.associate(guest).await
            }
        };
        let Ok(Ok(socket)) = timeout(CONNECT, open).await else {
            return self.error(&first.quote, Failure::Unreachable).await;
        };
        let mut buf = vec![0; 65536];
        let mut next = Some((dest, first));
        let mut fragmentable = None;
        let mut deadline = Instant::now();
        let mut quotes = Quotes::default();
        loop {
            if let Some((peer, datagram)) = next.take() {
                if fragmentable != Some(datagram.fragmentable) {
                    if let Err(e) = socket.set_fragmentable(datagram.fragmentable) {
                        return self.error(&datagram.quote, failure(e)).await;
                    }
                    fragmentable = Some(datagram.fragmentable);
                }
                if self.send_udp(&socket, peer, datagram, &mut quotes).await {
                    deadline = Instant::now() + UDP_IDLE;
                }
            }
            // Inbound traffic must never extend the lifetime of a mapping.
            if Instant::now() >= deadline {
                return;
            }
            tokio::select! {
                input = self.input.recv() => {
                    let Some(Job::Udp(peer, datagram)) = input else { return };
                    next = Some((if local { dest } else { peer }, datagram));
                }
                result = socket.recv_from(&mut buf) => {
                    match result {
                        Ok((peer, data)) => {
                            let remote = if local {
                                self.flow.remote
                            } else if guest.is_ipv4() == peer.is_ipv4() && crate::external(&self.net, peer) {
                                peer
                            } else {
                                continue;
                            };
                            if tokio::time::timeout_at(deadline, self.deliver(remote, data)).await.is_err() {
                                return;
                            }
                        }
                        Err(e) => {
                            if let Some(event) = socket.take_error() {
                                self.delayed_error(&quotes, event);
                                continue;
                            }
                            if local && let Some(quote) = quotes.find(dest) {
                                self.error(quote, failure(e)).await;
                            }
                            return;
                        }
                    }
                }
                result = socket.recv_error(), if socket.reports_errors() => {
                    match result {
                        Ok(event) => self.delayed_error(&quotes, event),
                        Err(_) => return,
                    }
                }
                _ = tokio::time::sleep_until(deadline) => return,
            }
        }
    }

    async fn deliver(&self, remote: SocketAddr, data: &[u8]) {
        let flow = Flow {
            remote,
            ..self.flow
        };
        for frame in self.net.datagram(flow, data, crate::nonce() as u32) {
            if self.output.send((frame, None)).await.is_err() {
                return;
            }
        }
    }

    pub async fn forward_udp(mut self, socket: Arc<UdpSocket>, peer: SocketAddr, first: Vec<u8>) {
        self.deliver(self.flow.remote, &first).await;
        while let Ok(Some(job)) = timeout(FORWARD_IDLE, self.input.recv()).await {
            match job {
                Job::Inbound(data) => self.deliver(self.flow.remote, &data).await,
                Job::Udp(_, datagram) => {
                    if socket.send_to(&datagram.data, peer).await.is_err() {
                        return;
                    }
                }
                _ => return,
            }
        }
    }
}

fn failure(e: io::Error) -> Failure {
    match e.kind() {
        ErrorKind::ConnectionRefused => Failure::Refused,
        ErrorKind::PermissionDenied => Failure::Prohibited,
        _ => Failure::Unreachable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vvv_net_core::tcp::WINDOW;

    #[test]
    fn udp_error_quotes_are_bounded_and_destination_specific() {
        let addr = |port| SocketAddr::from(([192, 0, 2, 1], port));
        let mut quotes = Quotes::default();
        for i in 1..=5 {
            quotes.remember(addr(i), vec![i as u8]);
        }
        assert_eq!(quotes.find(addr(1)), None);
        assert_eq!(quotes.find(addr(3)), Some(&[3][..]));
        quotes.remember(addr(3), vec![6]);
        assert_eq!(quotes.find(addr(3)), Some(&[6][..]));
    }

    #[tokio::test]
    async fn only_guest_sends_refresh_the_udp_deadline() {
        use tokio::sync::mpsc;
        use vvv_net_core::{GUEST, ROUTER};

        // Keep the clock running while awaiting real kernel I/O.
        async fn skip(seconds: u64) {
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(seconds)).await;
            tokio::time::resume();
        }
        const WAIT: Duration = Duration::from_secs(2);
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let dest = server.local_addr().unwrap();
        let flow = Flow {
            guest: (GUEST, 5555).into(),
            remote: (ROUTER, dest.port()).into(),
        };
        let (tx, input) = mpsc::channel(4);
        let (output, mut rx) = mpsc::channel(4);
        let relay = Relay {
            flow,
            input,
            output,
            net: Network::new(17, 1500).unwrap(),
        };
        let packet = || Datagram {
            data: vec![1],
            quote: vec![],
            fragmentable: false,
        };
        let task = tokio::spawn(relay.udp(Arc::new(Upstream::Direct), dest, packet()));
        let mut buf = [0; 1];
        let (_, peer) = timeout(WAIT, server.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        skip(90).await;
        tx.send(Job::Udp(flow.remote, packet())).await.unwrap();
        assert_eq!(
            timeout(WAIT, server.recv_from(&mut buf))
                .await
                .unwrap()
                .unwrap()
                .1,
            peer
        );
        skip(90).await;
        server.send_to(b"reply", peer).await.unwrap();
        assert_eq!(
            &timeout(WAIT, rx.recv()).await.unwrap().unwrap().0[42..],
            b"reply"
        );
        skip(31).await;
        timeout(WAIT, task).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn failed_host_write_flushes_reset_and_releases_flow() {
        use tokio::{net::TcpListener, sync::mpsc};
        use vvv_net_core::{GUEST, ROUTER};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut stream = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let _peer = listener.accept().await.unwrap();
        // Force the next host write to fail while keeping the read side open.
        stream.shutdown().await.unwrap();

        let flow = Flow {
            guest: (GUEST, 22).into(),
            remote: (ROUTER, 40000).into(),
        };
        let (tx, input) = mpsc::channel(8);
        let (output, mut rx) = mpsc::channel(8);
        let relay = Relay {
            net: Network::new(1, 1500).unwrap(),
            flow,
            input,
            output,
        };
        let pool = TxPool::new();
        let task = tokio::spawn(relay.tcp(Open::Forward(stream), pool.clone(), false));
        let mut guest = Tcp::new(flow.guest, None, 1500, 1).unwrap();
        timeout(Duration::from_secs(3), async {
            let mut sent = false;
            let mut resets = 0;
            while let Some((frame, _)) = rx.recv().await {
                if frame[47] & 4 != 0 {
                    resets += 1;
                    continue;
                }
                let mut packets = vec![];
                guest.poll(Duration::ZERO, Some(&frame[14..]), &mut packets);
                if !sent && guest.socket().can_send() {
                    guest.socket().send_slice(b"hello").unwrap();
                    guest.poll(Duration::ZERO, None, &mut packets);
                    sent = true;
                }
                for (ip, _) in packets {
                    tx.send(Job::Tcp(ip, None)).await.unwrap();
                }
            }
            task.await.unwrap();
            assert!(sent);
            assert_eq!(resets, 1);
        })
        .await
        .unwrap();
        assert_eq!(pool.0.available_permits(), EXTRA_UNITS);
    }

    #[test]
    fn shared_transmit_space_is_bounded_and_reusable() {
        let pool = TxPool::new();
        let mut leases: Vec<_> = (0..512).map(|_| pool.clone().reserve()).collect();
        let sizes: Vec<_> = leases.iter().map(TxAllocation::capacity).collect();
        assert_eq!(sizes[0], 1024 * 1024);
        assert!(sizes.windows(2).all(|w| w[0] >= w[1]));
        assert_eq!(sizes[511], MIN_TX);
        assert_eq!(
            sizes.iter().sum::<usize>() + WINDOW * 512,
            128 * 1024 * 1024
        );
        assert_eq!(pool.reserve().capacity(), MIN_TX);
        drop(leases.swap_remove(0));
        assert!(pool.reserve().capacity() > MIN_TX);
        drop(leases);
        assert_eq!(pool.0.available_permits(), EXTRA_UNITS);
        assert_eq!(pool.reserve().capacity(), sizes[0]);
    }
}
