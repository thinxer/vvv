//! Shared by all viewers of a preview. Discover the RAM backing off the
//! rendering thread, then sample its allocation and the renderer independently.
use rustix::{
    fs::{self, Mode, OFlags},
    net::{self, AddressFamily, RecvFlags, SocketAddrUnix, SocketFlags, SocketType},
};
use std::{
    os::fd::OwnedFd,
    path::{Path, PathBuf},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use vvv::control::{ControlCommand, parse_kv, send_control};
use vvv_bridge_proto::gmem::{self, Backend, Snapshot};

const PERIOD: Duration = Duration::from_millis(500);
const RETRY: Duration = Duration::from_secs(5);

#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub struct Memory {
    pub ram: Option<String>,
    pub vram: Option<String>,
    pub host_gpu: Option<String>,
    pub accounted: Option<String>,
    pub unified: bool,
}

impl Memory {
    pub fn empty(vmapple: Option<bool>) -> Self {
        Self {
            unified: vmapple == Some(true),
            ..Default::default()
        }
    }
}

// Cache the proc entry, not the memfd itself. Holding a reference to the
// backing file across samples would keep a stopped guest's pages alive.
struct Ram {
    path: PathBuf,
    dev: u64,
    ino: u64,
    total: u64,
}

impl Ram {
    fn discover(dir: &Path) -> Option<Self> {
        let reply = send_control(dir, &ControlCommand::Status, PERIOD).ok()?;
        if !reply.ok {
            return None;
        }
        let field = |key| reply.lines.iter().find_map(|line| parse_kv(line, key));
        let pid = field("vm_pid")?.parse::<u32>().ok()?;
        let total = u64::from(field("mem_mib")?.parse::<u32>().ok()?) << 20;
        if total == 0 {
            return None;
        }
        // Both crosvm variants use one shared object for all RAM regions.
        // Duplicate descriptors refer to the same allocation.
        std::fs::read_dir(format!("/proc/{pid}/fd"))
            .ok()?
            .flatten()
            .find_map(|entry| {
                let path = entry.path();
                if path.read_link().ok()? != Path::new("/memfd:crosvm_guest (deleted)") {
                    return None;
                }
                let stat = Self::stat(&path)?;
                (stat.st_size >= total as i64).then_some(Self {
                    path,
                    dev: stat.st_dev,
                    ino: stat.st_ino,
                    total,
                })
            })
    }

    fn stat(path: &Path) -> Option<fs::Stat> {
        // O_PATH permits metadata queries without access to the guest bytes.
        let fd = fs::open(path, OFlags::PATH | OFlags::CLOEXEC, Mode::empty()).ok()?;
        fs::fstat(fd).ok()
    }

    fn sample(&self) -> Option<u64> {
        let stat = Self::stat(&self.path)?;
        if (stat.st_dev, stat.st_ino) != (self.dev, self.ino) {
            return None;
        }
        // Linux counts allocated 512-byte blocks, including swapped pages.
        // VMApple also places small firmware and config regions in this file.
        let bytes = u64::try_from(stat.st_blocks).ok()?.checked_mul(512)?;
        Some(bytes.min(self.total))
    }
}

#[derive(Default)]
pub struct Sampler {
    next: Option<Instant>,
    ram: Option<Ram>,
    lookup: Option<JoinHandle<Option<Ram>>>,
    retry_at: Option<Instant>,
    vmapple: Option<bool>,
    graphics: Option<Snapshot>,
    query: Option<Query>,
    legacy_until: Option<Instant>,
    ram_bytes: Option<u64>,
    memory: Memory,
}

enum Query {
    Current(OwnedFd),
    Legacy(OwnedFd),
}

impl Sampler {
    pub fn new(vmapple: Option<bool>) -> Self {
        Self {
            vmapple,
            memory: Memory::empty(vmapple),
            ..Default::default()
        }
    }

    fn publish_ram(&mut self) {
        self.memory.ram = self
            .ram
            .as_ref()
            .zip(self.ram_bytes)
            .map(|(ram, n)| usage(n, ram.total));
    }

    fn sample_ram(&mut self, dir: &Path, now: Instant, due: bool) {
        if let Some(task) = self.lookup.take_if(|task| task.is_finished()) {
            self.ram = task.join().ok().flatten();
        } else if !due || self.lookup.is_some() {
            return;
        }
        self.ram_bytes = self.ram.as_ref().and_then(Ram::sample);
        if self.ram.is_some() && self.ram_bytes.is_none() {
            // A replaced VM may reuse its predecessor's descriptor number.
            self.query = None;
            self.legacy_until = None;
            self.set_graphics(None);
        }
        // Keep the last complete caption together until its replacement
        // arrives or times out. A RAM-only caption can update immediately.
        if self.memory.accounted.is_none() {
            self.publish_ram();
        }
        if self.ram_bytes.is_some() {
            self.retry_at = None;
        } else if self.retry_at.is_none_or(|retry| now >= retry) {
            // Back off if the supervisor or its /proc entries are inaccessible.
            self.ram = None;
            self.retry_at = Some(now + RETRY);
            let dir = dir.to_owned();
            self.lookup = thread::Builder::new()
                .name("mux-ram".into())
                .spawn(move || Ram::discover(&dir))
                .ok();
        }
    }

    fn start_query(&mut self, dir: &Path, now: Instant) -> Option<Query> {
        if self.legacy_until.is_none_or(|until| now >= until) {
            match connect(&dir.join(gmem::SOCKET)) {
                Ok(fd) => {
                    self.legacy_until = None;
                    return Some(Query::Current(fd));
                }
                Err(rustix::io::Errno::NOENT | rustix::io::Errno::CONNREFUSED) => {
                    self.legacy_until = Some(now + RETRY);
                }
                Err(_) => return None,
            }
        }
        // An old PVG response is a driver estimate that can overlap RAM.
        if self.vmapple == Some(false) {
            return connect(&dir.join("vram.sock")).ok().map(Query::Legacy);
        }
        None
    }

    fn set_graphics(&mut self, sample: Option<Snapshot>) {
        self.graphics = sample;
        if let Some(g) = sample {
            self.memory.unified = g.backend != Backend::Venus;
        }
        self.memory.vram = sample.and_then(|g| g.vram).map(|(n, cap)| usage(n, cap));
        self.memory.host_gpu = sample.and_then(|g| g.host_gpu).map(|n| usage(n, 0));
        self.update_sum();
    }

    fn update_sum(&mut self) {
        self.publish_ram();
        self.memory.accounted = self
            .ram_bytes
            .and_then(|ram| self.graphics?.accounted(ram))
            .map(|n| usage(n, 0));
    }

    pub fn sample(&mut self, dir: &Path, now: Instant) -> Memory {
        let due = self.next.is_none_or(|next| now >= next);
        let had_ram = self.ram_bytes.is_some();
        self.sample_ram(dir, now, due);
        if due {
            self.next = Some(now + PERIOD);
            let expired = self.query.is_some();
            self.query = self.start_query(dir, now);
            if expired || self.query.is_none() {
                self.set_graphics(None);
            }
        } else if !had_ram && self.ram_bytes.is_some() && self.query.is_none() {
            self.update_sum();
        }
        if let Some(query) = &self.query {
            let (fd, legacy) = match query {
                Query::Current(fd) => (fd, false),
                Query::Legacy(fd) => (fd, true),
            };
            let mut buf = [0; 64];
            let sample = match net::recv(fd, &mut buf[..], RecvFlags::TRUNC) {
                Ok((_, n)) => buf.get(..n).and_then(|packet| {
                    if legacy {
                        return Some(Snapshot {
                            backend: Backend::Venus,
                            vram: Some(legacy_vram(packet)?),
                            host_gpu: None,
                        });
                    }
                    Snapshot::decode(packet).filter(|g| {
                        self.vmapple
                            .is_none_or(|apple| apple == (g.backend != Backend::Venus))
                    })
                }),
                Err(rustix::io::Errno::AGAIN) => return self.memory.clone(),
                Err(_) => None,
            };
            self.query = None;
            self.set_graphics(sample);
        }
        self.memory.clone()
    }
}

fn connect(path: &Path) -> rustix::io::Result<OwnedFd> {
    let fd = net::socket_with(
        AddressFamily::UNIX,
        SocketType::SEQPACKET,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )?;
    net::connect(&fd, &SocketAddrUnix::new(path)?)?;
    Ok(fd)
}

fn legacy_vram(packet: &[u8]) -> Option<(u64, u64)> {
    // Both renderers send exactly "[used_bytes,limit_bytes]".
    let [b'[', fields @ .., b']'] = packet else {
        return None;
    };
    let (used, limit) = str::from_utf8(fields).ok()?.split_once(',')?;
    Some((used.parse().ok()?, limit.parse().ok()?))
}

// Round before comparing samples so small changes don't republish a still grid.
fn usage(used: u64, total: u64) -> String {
    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;
    let amount = |bytes: u64| {
        if bytes < GIB {
            (bytes.div_ceil(MIB).to_string(), "MiB")
        } else if bytes.is_multiple_of(GIB) {
            ((bytes / GIB).to_string(), "GiB")
        } else {
            (format!("{:.1}", bytes as f64 / GIB as f64), "GiB")
        }
    };
    let (used, unit) = amount(used);
    if total == 0 {
        return format!("{used} {unit}");
    }
    let (total, total_unit) = amount(total);
    if unit == total_unit {
        format!("{used} / {total} {unit}")
    } else {
        format!("{used} {unit} / {total} {total_unit}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::net::SendFlags;
    use std::{
        fs::File,
        io::{Read, Write},
        os::unix::{fs::FileExt, net::UnixListener},
    };

    #[test]
    fn formats_capped_and_uncapped_vram() {
        let vram_usage = |p: &[u8]| legacy_vram(p).map(|(used, limit)| usage(used, limit));
        assert_eq!(
            vram_usage(b"[536870912,2147483648]").as_deref(),
            Some("512 MiB / 2 GiB")
        );
        assert_eq!(vram_usage(b"[536870912,0]").as_deref(), Some("512 MiB"));
        assert_eq!(vram_usage(b"[0,0]").as_deref(), Some("0 MiB"));
        assert_eq!(vram_usage(b"[]"), None);
        assert_eq!(vram_usage(b"[1,2,3]"), None);
        assert_eq!(vram_usage(b"[1,2"), None);
    }

    #[test]
    fn three_fields_across_upgrade_timeout_and_restart() -> anyhow::Result<()> {
        let dir = Path::new("target").join(format!("gmem-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let now = Instant::now();
        let listener = gmem::Listener::bind(&dir)?;
        let mut sampler = Sampler::new(Some(false));
        // Supply the RAM reading directly, without racing a control lookup.
        sampler.retry_at = Some(now + RETRY);
        let mut packet = Snapshot {
            backend: Backend::Venus,
            vram: Some((1 << 30, 8 << 30)),
            host_gpu: Some(128 << 20),
        };
        sampler.sample(&dir, now);
        sampler.ram_bytes = Some(6 << 30);
        listener.reply(packet);
        let sample = sampler.sample(&dir, now);
        assert_eq!(sample.vram.as_deref(), Some("1 / 8 GiB"));
        assert_eq!(sample.host_gpu.as_deref(), Some("128 MiB"));
        assert_eq!(sample.accounted.as_deref(), Some("7.1 GiB"));
        sampler.sample(&dir, now + PERIOD);
        let expired = sampler.sample(&dir, now + PERIOD * 2);
        assert_eq!(expired.host_gpu, None);
        assert_eq!(expired.accounted, None);
        drop(listener);
        let listener = gmem::Listener::bind(&dir)?;
        let mut apple = Sampler::new(Some(true));
        apple.retry_at = Some(now + RETRY);
        apple.sample(&dir, now);
        listener.reply(packet);
        assert!(apple.sample(&dir, now).vram.is_none());
        packet.backend = Backend::C1;
        packet.vram = None;
        packet.host_gpu = Some(1);
        apple.sample(&dir, now + PERIOD);
        apple.ram_bytes = Some(1);
        listener.reply(packet);
        let sample = apple.sample(&dir, now + PERIOD);
        assert!(sample.unified);
        assert_eq!(sample.host_gpu.as_deref(), Some("1 MiB"));
        // Two one-byte allocations round to 1 MiB together.
        assert_eq!(sample.accounted.as_deref(), Some("1 MiB"));
        packet.host_gpu = Some(0);
        apple.sample(&dir, now + PERIOD * 2);
        listener.reply(packet);
        let zero = apple.sample(&dir, now + PERIOD * 2);
        assert_eq!(zero.host_gpu.as_deref(), Some("0 MiB"));
        assert!(zero.unified && zero.vram.is_none());
        drop(listener);
        assert!(!dir.join(gmem::SOCKET).exists());
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn preview_tracks_allocated_blocks_and_rediscovers_after_restart() -> anyhow::Result<()> {
        let pid = std::process::id();
        let dir = Path::new("target").join(format!("memory-{pid}"));
        std::fs::create_dir_all(&dir)?;
        let control = UnixListener::bind(dir.join("control.sock"))?;
        control.set_nonblocking(true)?;
        let reply = |sampler: &mut Sampler, now: Instant| -> anyhow::Result<Memory> {
            let deadline = Instant::now() + Duration::from_secs(2);
            let (mut stream, _) = loop {
                match control.accept() {
                    Ok(pair) => break pair,
                    Err(e)
                        if e.kind() == std::io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(e) => return Err(e.into()),
                }
            };
            stream.set_read_timeout(Some(PERIOD))?;
            let mut command = [0; 7];
            stream.read_exact(&mut command)?;
            assert_eq!(&command, b"STATUS\n");
            write!(stream, "OK 2\nsession=demo mem_mib=4\nvm_pid={pid}\n")?;
            loop {
                let sample = sampler.sample(&dir, now);
                if sampler.lookup.is_none() {
                    return Ok(sample);
                }
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(1));
            }
        };
        let vram = net::socket_with(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
            None,
        )?;
        net::bind(&vram, &SocketAddrUnix::new(dir.join("vram.sock"))?)?;
        net::listen(&vram, 2)?;
        let ram = File::from(fs::memfd_create("crosvm_guest", fs::MemfdFlags::CLOEXEC)?);
        ram.set_len(4 << 20)?;
        let mut sampler = Sampler::new(Some(false));
        let now = Instant::now();
        assert_eq!(sampler.sample(&dir, now), Memory::default());
        // A slow supervisor must not block the renderer reading.
        net::send(net::accept(&vram)?, b"[1048576,0]", SendFlags::NOSIGNAL)?;
        assert_eq!(sampler.sample(&dir, now).vram.as_deref(), Some("1 MiB"));
        let empty = reply(&mut sampler, now)?;
        assert_eq!(empty.ram.as_deref(), Some("0 / 4 MiB"));
        ram.write_all_at(&vec![1; 1 << 20], 0)?;
        assert_eq!(
            sampler.sample(&dir, now + Duration::from_millis(499)),
            empty
        );
        assert_eq!(net::accept(&vram).unwrap_err(), rustix::io::Errno::AGAIN);
        let used = sampler.sample(&dir, now + PERIOD);
        assert_eq!(used.ram.as_deref(), Some("1 / 4 MiB"));
        assert_eq!(
            control.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        fs::fallocate(
            &ram,
            fs::FallocateFlags::PUNCH_HOLE | fs::FallocateFlags::KEEP_SIZE,
            0,
            1 << 20,
        )?;
        assert_eq!(sampler.sample(&dir, now + 2 * PERIOD).ram, empty.ram);

        // A new VM can reuse the old fd number. VMApple includes extra firmware RAM.
        drop(ram);
        let apple = File::from(fs::memfd_create("crosvm_guest", fs::MemfdFlags::CLOEXEC)?);
        apple.write_all_at(&vec![1; 5 << 20], 0)?;
        let reboot = now + 3 * PERIOD;
        assert_eq!(sampler.sample(&dir, reboot).ram, None);
        assert_eq!(
            reply(&mut sampler, reboot)?.ram.as_deref(),
            Some("4 / 4 MiB")
        );
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
