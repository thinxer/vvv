//! Single-owner flow dispatcher with bounded packet mailboxes and per-flow deadlines.
mod forward;
mod relay;

use anyhow::{Context, Result, ensure};
use clap::Parser;
use forward::Incoming;
use relay::{Open, Relay, TxPool};
use std::{
    collections::{HashMap, hash_map::RandomState},
    hash::BuildHasher,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::PathBuf,
    sync::{Arc, atomic::AtomicU64},
    time::Duration,
};
use tokio::{
    sync::{Semaphore, mpsc},
    task::JoinSet,
    time::Instant,
};
use vvv_net_core::{Action, Datagram, Failure, Flow, GUEST, Gateway, Network, ROUTER};
use vvv_net_upstream::Upstream;

#[derive(Parser)]
struct Args {
    /// Linux vhost-user socket, or local frame socket with --peer.
    #[arg(long)]
    socket: PathBuf,
    /// Peer path for a connected Unix Ethernet datagram socket.
    #[arg(long)]
    peer: Option<PathBuf>,
    /// Accept a VMApple Ethernet client under the private session directory.
    #[arg(long, conflicts_with = "peer")]
    ethernet: bool,
    #[arg(long, default_value_t = 1500)]
    mtu: usize,
    #[arg(long)]
    dns4: Option<Ipv4Addr>,
    #[arg(long)]
    dns6: Option<Ipv6Addr>,
    /// Numeric socks5://IP:PORT. Omit for direct connections.
    #[arg(long)]
    proxy: Option<String>,
    /// File containing username:password, never passed on the command line.
    #[arg(long, requires = "proxy")]
    auth_file: Option<PathBuf>,
    /// Map gateway ports directly to host loopback.
    #[arg(long)]
    host_loopback: bool,
    #[arg(long, default_value = "none")]
    tcp_ports: String,
    #[arg(long, default_value = "none")]
    udp_ports: String,
    /// Maximum combined TCP flows and UDP mappings, including forwarded connections.
    #[arg(long, default_value_t = 512, value_parser = clap::value_parser!(u16).range(1..=16384))]
    max_flows: u16,
    /// Stable interface identity. Defaults to the socket path.
    #[arg(long)]
    id: Option<u64>,
}

fn nonce() -> u64 {
    RandomState::new().hash_one(0u64)
}

enum Job {
    Tcp(Vec<u8>, Option<tokio::sync::OwnedSemaphorePermit>),
    Udp(SocketAddr, Datagram),
    Inbound(Vec<u8>),
}
#[derive(Clone, Copy, Hash, PartialEq, Eq)]
enum Key {
    Tcp(Flow),
    LocalUdp(Flow),
    Mapping(SocketAddr),
}
type Peer = (SocketAddr, SocketAddr);

struct Runtime {
    net: Network,
    upstream: Arc<Upstream>,
    loopback: bool,
    frames: relay::Frames,
    #[cfg(target_os = "linux")]
    guest_features: Arc<AtomicU64>,
    tasks: JoinSet<(Key, Option<Peer>)>,
    flows: HashMap<Key, mpsc::Sender<Job>>,
    forwarded: HashMap<Peer, Key>,
    pending: Arc<Semaphore>,
    large_tcp: Arc<Semaphore>,
    tx_pool: TxPool,
    next_port: u16,
    max_flows: usize,
}

// Apply the same address policy in both directions, including sources
// reported inside SOCKS envelopes. The synthetic gateway is never external.
fn external(net: &Network, peer: SocketAddr) -> bool {
    if peer.port() == 0 || peer.ip().is_multicast() || peer.ip().is_unspecified() {
        return false;
    }
    match peer.ip() {
        IpAddr::V4(a) => {
            !a.is_loopback()
                && !a.is_link_local()
                && (1..224).contains(&a.octets()[0])
                && a.octets()[..3] != [10, 0, 2]
        }
        IpAddr::V6(a) => {
            !a.is_loopback()
                && a.to_ipv4().is_none()
                && !a.is_unicast_link_local()
                && a.octets()[..8] != net.gateway6.octets()[..8]
        }
    }
}

impl Runtime {
    fn route(&self, mut dest: SocketAddr) -> Option<(Arc<Upstream>, SocketAddr)> {
        if self.net.is_gateway(dest.ip()) {
            if !self.loopback {
                return None;
            }
            dest.set_ip(if dest.is_ipv4() {
                Ipv4Addr::LOCALHOST.into()
            } else {
                Ipv6Addr::LOCALHOST.into()
            });
            return Some((Arc::new(Upstream::Direct), dest));
        }
        external(&self.net, dest).then(|| (self.upstream.clone(), dest))
    }

    fn spawn<F>(&mut self, key: Key, flow: Flow, peer: Option<Peer>, run: impl FnOnce(Relay) -> F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        if self.flows.len() >= self.max_flows || self.flows.contains_key(&key) {
            return;
        }
        let capacity = match key {
            Key::Tcp(_) => 128,
            Key::LocalUdp(_) | Key::Mapping(_) => 4,
        };
        let (tx, input) = mpsc::channel(capacity);
        self.flows.insert(key, tx);
        if let Some(id) = peer {
            self.forwarded.insert(id, key);
        }
        let task = run(Relay {
            net: self.net,
            flow,
            input,
            output: self.frames.clone(),
        });
        self.tasks.spawn(async move {
            task.await;
            (key, peer)
        });
    }

    fn tcp(&mut self, flow: Flow, open: Open) {
        let pool = self.tx_pool.clone();
        #[cfg(target_os = "linux")]
        let tso = vhost_net::guest_tso(
            self.guest_features
                .load(std::sync::atomic::Ordering::Relaxed),
            flow.remote.is_ipv6(),
        );
        #[cfg(not(target_os = "linux"))]
        let tso = false;
        self.spawn(Key::Tcp(flow), flow, None, |relay| {
            relay.tcp(open, pool, tso)
        });
    }

    fn guest(&mut self, action: Action) {
        match action {
            Action::Reply(frame) => {
                let _ = self.frames.try_send((frame, None));
            }
            Action::Tcp {
                flow,
                syn,
                reset,
                ip,
            } => {
                let key = Key::Tcp(flow);
                if let Some(sender) = self.flows.get(&key) {
                    // The mailbox count alone would allow 8 MiB per stalled flow.
                    let permit = if ip.len() > self.net.mtu() {
                        let Ok(permit) = self
                            .large_tcp
                            .clone()
                            .try_acquire_many_owned(ip.len() as u32)
                        else {
                            return;
                        };
                        Some(permit)
                    } else {
                        None
                    };
                    let _ = sender.try_send(Job::Tcp(ip, permit));
                    return;
                }
                if reset {
                    return;
                }
                if syn && let Some((upstream, dest)) = self.route(flow.remote) {
                    if let Ok(permit) = self.pending.clone().try_acquire_owned() {
                        self.tcp(
                            flow,
                            Open::Connect {
                                upstream,
                                dest,
                                permit,
                                syn: ip,
                            },
                        );
                    }
                } else if let Some(rst) = self.net.reset(flow, &ip) {
                    let _ = self.frames.try_send((rst, None));
                }
            }
            Action::Udp { flow, datagram } => {
                // Forward replies and gateway exceptions are exact matches.
                // Validate every other destination before reusing a mapping.
                let key = if self.net.is_gateway(flow.remote.ip()) {
                    Key::LocalUdp(flow)
                } else {
                    Key::Mapping(flow.guest)
                };
                if let Some(sender) = self.flows.get(&key)
                    && (matches!(key, Key::LocalUdp(_)) || external(&self.net, flow.remote))
                {
                    let _ = sender.try_send(Job::Udp(flow.remote, datagram));
                } else if let Some((upstream, dest)) = self.route(flow.remote) {
                    self.spawn(key, flow, None, |relay| relay.udp(upstream, dest, datagram));
                } else {
                    let error =
                        self.net
                            .error(flow.guest.ip(), &datagram.quote, Failure::Prohibited);
                    let _ = self.frames.try_send((error, None));
                }
            }
        }
    }

    fn forwarded_flow(&mut self, guest_port: u16) -> Flow {
        // Keep host and guest families independent, including IPv6 host binds.
        loop {
            self.next_port = self.next_port.checked_add(1).unwrap_or(32768);
            let flow = Flow {
                remote: (ROUTER, self.next_port).into(),
                guest: (GUEST, guest_port).into(),
            };
            if !self.flows.contains_key(&Key::Tcp(flow))
                && !self.flows.contains_key(&Key::LocalUdp(flow))
            {
                return flow;
            }
        }
    }

    fn incoming(&mut self, event: Incoming) {
        match event {
            Incoming::Tcp(port, stream) => {
                let flow = self.forwarded_flow(port);
                self.tcp(flow, Open::Forward(stream));
            }
            Incoming::Udp(port, socket, peer, data) => {
                let Ok(local) = socket.local_addr() else {
                    return;
                };
                let id = (local, peer);
                if let Some(key) = self.forwarded.get(&id) {
                    let _ = self.flows[key].try_send(Job::Inbound(data));
                    return;
                }
                let flow = self.forwarded_flow(port);
                self.spawn(Key::LocalUdp(flow), flow, Some(id), |relay| {
                    relay.forward_udp(socket, peer, data)
                });
            }
        }
    }

    async fn run(
        mut self,
        mut frames: mpsc::Receiver<Vec<u8>>,
        mut incoming: mpsc::Receiver<Incoming>,
        mut listeners: JoinSet<std::io::Result<()>>,
    ) -> Result<()> {
        let mut gw = Gateway::new(self.net);
        let start = Instant::now();
        let mut ra = tokio::time::interval(Duration::from_secs(200));
        let mut expiry = tokio::time::interval(Duration::from_secs(5));
        loop {
            tokio::select! {
                frame = frames.recv() => {
                    let Some(frame) = frame else { return Ok(()) };
                    let now = start.elapsed();
                    let batch = std::iter::once(frame)
                        .chain(std::iter::from_fn(|| frames.try_recv().ok()).take(63));
                    for frame in batch {
                        if let Some(action) = gw.receive_from_device(now, &frame) {
                            self.guest(action);
                        }
                    }
                }
                Some(event) = incoming.recv() => self.incoming(event),
                Some(done) = self.tasks.join_next() => {
                    let (key, id) = done?;
                    self.flows.remove(&key);
                    if let Some(id) = id {
                        self.forwarded.remove(&id);
                    }
                }
                Some(done) = listeners.join_next() => done??,
                _ = ra.tick() => {
                    let _ = self.frames.try_send((self.net.advertisement(), None));
                }
                _ = expiry.tick() => gw.expire(start.elapsed()),
            }
        }
    }
}

async fn device(
    args: &Args,
    net: Network,
    tx: mpsc::Sender<Vec<u8>>,
    mut rx: mpsc::Receiver<vvv_net_core::tcp::Packet>,
    guest_features: Arc<AtomicU64>,
) -> Result<()> {
    if args.ethernet || args.peer.is_some() {
        let socket = tokio::net::UnixDatagram::bind(&args.socket)?;
        let mut buf = [0; 2048];
        let mut link = [0; 8];
        if let Some(peer) = &args.peer {
            socket.connect(peer)?;
        } else {
            // The supervisor waits for our socket before starting the VM.
            // Exchange the link identity before sending any Ethernet frames.
            let peer = args.socket.with_extension("nic");
            loop {
                let (n, from) = socket.recv_from(&mut buf).await?;
                if from.as_pathname() == Some(peer.as_path()) && &buf[..n] == b"VVV-NET1" {
                    break;
                }
            }
            socket.connect(peer)?;
            link[..6].copy_from_slice(&net.guest_mac);
            link[6..].copy_from_slice(&(net.mtu() as u16).to_le_bytes());
            socket.send(&link).await?;
        }
        loop {
            tokio::select! {
                n = socket.recv(&mut buf) => {
                    let n = n?;
                    if args.ethernet && &buf[..n] == b"VVV-NET1" {
                        socket.send(&link).await?;
                    } else if (14..=net.mtu() + 14).contains(&n) {
                        tx.send(buf[..n].to_vec()).await?;
                    }
                }
                Some((frame, _)) = rx.recv() => {
                    match socket.send(&frame).await {
                        // A VMApple reboot closes the peer before replacing the backend.
                        Err(e) if args.ethernet && e.kind() == std::io::ErrorKind::ConnectionRefused => return Ok(()),
                        result => { result?; }
                    }
                }
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        vhost_net::Device {
            mac: net.guest_mac,
            mtu: net.mtu() as u16,
        }
        .run(&args.socket, tx, rx, guest_features)
        .await?;
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = guest_features;
        anyhow::bail!("--peer required without Linux vhost-user")
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let args = Args::parse();
    let mut h = DefaultHasher::new();
    args.socket.hash(&mut h);
    let mut net = Network::new(args.id.unwrap_or_else(|| h.finish()), args.mtu)
        .context("MTU must be 1280..=1500")?;
    // An explicit resolver list replaces both defaults. Otherwise a private
    // IPv4 resolver would still compete with a public resolver via RDNSS.
    if args.dns4.is_some() || args.dns6.is_some() {
        net.dns4 = args.dns4;
        net.dns6 = args.dns6;
    }
    let upstream = if let Some(proxy) = &args.proxy {
        let server = proxy
            .strip_prefix("socks5://")
            .context("expected socks5://IP:PORT")?
            .parse()?;
        let auth = if let Some(path) = &args.auth_file {
            let credentials = std::fs::read_to_string(path)?;
            let (u, p) = credentials
                .trim_end_matches(['\r', '\n'])
                .split_once(':')
                .context("expected username:password")?;
            ensure!(
                (1..=255).contains(&u.len()) && (1..=255).contains(&p.len()),
                "invalid credential length"
            );
            Some((u.to_owned(), p.to_owned()))
        } else {
            None
        };
        Upstream::Socks5 { server, auth }
    } else {
        Upstream::Direct
    };
    eprintln!(
        "guest MAC {:02x?}, router {ROUTER} / {}, MTU {}",
        net.guest_mac,
        net.gateway6,
        net.mtu()
    );
    // The supervisor treats the device socket as readiness. Bind all
    // published ports before the device can create that socket.
    let (events, incoming) = mpsc::channel(32);
    let listeners = forward::bind(&args.tcp_ports, &args.udp_ports, events).await?;
    let (tx, frames) = mpsc::channel(256);
    let (out, rx) = mpsc::channel(256);
    let guest_features = Arc::new(AtomicU64::new(0));
    let runtime = Runtime {
        #[cfg(target_os = "linux")]
        guest_features: guest_features.clone(),
        net,
        upstream: Arc::new(upstream),
        loopback: args.host_loopback,
        frames: out,
        tasks: JoinSet::new(),
        flows: HashMap::new(),
        forwarded: HashMap::new(),
        pending: Arc::new(Semaphore::new(128)),
        large_tcp: Arc::new(Semaphore::new(8 * 1024 * 1024)),
        tx_pool: TxPool::new(),
        next_port: 32767,
        max_flows: args.max_flows as usize,
    };
    tokio::select! {
        result = runtime.run(frames, incoming, listeners) => result,
        result = device(&args, net, tx, rx, guest_features) => result,
    }
}
