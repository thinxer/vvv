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

const PERIOD: Duration = Duration::from_millis(500);
const RETRY: Duration = Duration::from_secs(5);

#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub struct Memory {
    pub ram: Option<String>,
    pub vram: Option<String>,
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

    fn sample(&self) -> Option<String> {
        let stat = Self::stat(&self.path)?;
        if (stat.st_dev, stat.st_ino) != (self.dev, self.ino) {
            return None;
        }
        // Linux counts allocated 512-byte blocks, including swapped pages.
        // VMApple also places small firmware and config regions in this file.
        let bytes = u64::try_from(stat.st_blocks).ok()?.checked_mul(512)?;
        Some(usage(bytes.min(self.total), self.total))
    }
}

#[derive(Default)]
pub struct Sampler {
    next: Option<Instant>,
    ram: Option<Ram>,
    lookup: Option<JoinHandle<Option<Ram>>>,
    retry_at: Option<Instant>,
    vram: Option<OwnedFd>,
    memory: Memory,
}

impl Sampler {
    fn sample_ram(&mut self, dir: &Path, now: Instant, due: bool) {
        if let Some(task) = self.lookup.take_if(|task| task.is_finished()) {
            self.ram = task.join().ok().flatten();
        } else if !due || self.lookup.is_some() {
            return;
        }
        self.memory.ram = self.ram.as_ref().and_then(Ram::sample);
        if self.memory.ram.is_some() {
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

    pub fn sample(&mut self, dir: &Path, now: Instant) -> Memory {
        let due = self.next.is_none_or(|next| now >= next);
        self.sample_ram(dir, now, due);
        if due {
            self.next = Some(now + PERIOD);
            // Retire a stalled query after one interval.
            let expired = self.vram.is_some();
            self.vram = connect(&dir.join("vram.sock")).ok();
            if expired || self.vram.is_none() {
                self.memory.vram = None;
            }
        }
        if let Some(fd) = &self.vram {
            let mut buf = [0; 64];
            self.memory.vram = match net::recv(fd, &mut buf[..], RecvFlags::TRUNC) {
                Ok((_, n)) => buf.get(..n).and_then(vram_usage),
                Err(rustix::io::Errno::AGAIN) => return self.memory.clone(),
                Err(_) => None,
            };
            self.vram = None;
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

fn vram_usage(packet: &[u8]) -> Option<String> {
    // Both renderers send exactly "[used_bytes,limit_bytes]".
    let [b'[', fields @ .., b']'] = packet else {
        return None;
    };
    let (used, limit) = str::from_utf8(fields).ok()?.split_once(',')?;
    Some(usage(used.parse().ok()?, limit.parse().ok()?))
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
        let mut sampler = Sampler::default();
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
