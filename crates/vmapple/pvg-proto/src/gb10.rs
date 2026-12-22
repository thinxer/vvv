//! Per-session CPU placement shared by the VMM and its live PVG worker.
//! Never widen a mask chosen by a launcher or assume that CPU numbering
//! on another machine matches the tested GB10.
use std::{fs, io, path::Path};

const X925: u64 = 0xd85;
const A725: u64 = 0xd87;
const CORES: usize = 20;

#[derive(Clone, Copy, Debug)]
pub enum Pool {
    Vcpu,
    Renderer,
}

fn part(cpu: usize) -> u64 {
    match cpu {
        5..=9 | 15..=19 => X925,
        _ => A725,
    }
}

fn host_part(cpu: usize) -> Option<u64> {
    let raw = fs::read_to_string(format!(
        "/sys/devices/system/cpu/cpu{cpu}/regs/identification/midr_el1"
    ))
    .ok()?;
    let midr = u64::from_str_radix(raw.trim().trim_start_matches("0x"), 16).ok()?;
    Some((midr >> 4) & 0xfff)
}

fn mask(include: impl Fn(usize) -> bool) -> libc::cpu_set_t {
    // SAFETY: zero is an empty cpu_set_t and all indices fit in it.
    unsafe {
        let mut set = std::mem::zeroed();
        for cpu in 0..CORES {
            if include(cpu) {
                libc::CPU_SET(cpu, &mut set);
            }
        }
        set
    }
}

fn current() -> io::Result<libc::cpu_set_t> {
    // SAFETY: pid 0 denotes the calling thread. The set is writable.
    unsafe {
        let mut set = std::mem::zeroed();
        if libc::sched_getaffinity(0, size_of::<libc::cpu_set_t>(), &mut set) != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(set)
    }
}

fn eligible(cpus: u32, allowed: &libc::cpu_set_t, read: impl Fn(usize) -> Option<u64>) -> bool {
    // SAFETY: both operands are initialized CPU sets.
    let unrestricted = unsafe { libc::CPU_EQUAL(allowed, &mask(|_| true)) };
    cpus == 8 && unrestricted && (0..CORES).all(|cpu| read(cpu) == Some(part(cpu)))
}

fn split_requested(dir: &Path) -> bool {
    // Match the helper's definition of a saved preference.
    fs::symlink_metadata(dir.join("gb10-split")).is_ok_and(|m| m.is_file() && m.len() == 0)
}

/// The session preference is set by `tools/vmapple/gb10 --split --save`.
pub fn saved_split(dir: &Path, cpus: u32) -> bool {
    if !split_requested(dir) {
        return false;
    }
    if current().is_ok_and(|set| eligible(cpus, &set, host_part)) {
        return true;
    }
    eprintln!("Ignoring saved GB10 split: expected eight vCPUs and both unrestricted CPU pools");
    false
}

impl Pool {
    fn mask(self) -> libc::cpu_set_t {
        let wanted = match self {
            Self::Vcpu => X925,
            Self::Renderer => A725,
        };
        mask(|cpu| part(cpu) == wanted)
    }

    /// The worker can have a different inherited mask from the VMM.
    /// Recheck locally and keep the existing mask on unsupported hosts.
    pub fn bind_current(self) {
        if !current().is_ok_and(|set| eligible(8, &set, host_part)) {
            eprintln!("Skipping GB10 {self:?} affinity on a restricted or unknown host");
            return;
        }
        let target = self.mask();
        // SAFETY: set only the calling thread's mask from a valid CPU set.
        if unsafe { libc::sched_setaffinity(0, size_of_val(&target), &target) } != 0 {
            eprintln!(
                "GB10 {self:?} placement failed: {}",
                io::Error::last_os_error()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_empty_session_marker_requests_the_split() -> io::Result<()> {
        let dir = std::env::temp_dir().join(format!("gb10-{}", std::process::id()));
        fs::create_dir(&dir)?;
        let marker = dir.join("gb10-split");
        assert!(!split_requested(&dir));
        fs::write(&marker, [])?;
        assert!(split_requested(&dir));
        fs::write(&marker, b"unrelated")?;
        assert!(!split_requested(&dir));
        fs::remove_file(&marker)?;
        fs::write(dir.join("other"), [])?;
        std::os::unix::fs::symlink("other", &marker)?;
        assert!(!split_requested(&dir));
        fs::remove_dir_all(dir)
    }

    #[test]
    fn split_requires_the_unrestricted_eight_vcpu_layout() {
        let all = mask(|_| true);
        let correct = |cpu| Some(part(cpu));
        assert!(eligible(8, &all, correct));
        assert!(!eligible(16, &all, correct));
        assert!(!eligible(8, &mask(|cpu| cpu != 18), correct));
        assert!(!eligible(8, &all, |_| None));
        assert!(!eligible(8, &all, |cpu| Some(part(19 - cpu))));
    }

    #[test]
    fn pools_cover_disjoint_cpu_clusters() {
        let list = |pool: Pool| {
            let set = pool.mask();
            (0..CORES)
                // SAFETY: indices are bounded by the CPU set capacity.
                .filter(|&cpu| unsafe { libc::CPU_ISSET(cpu, &set) })
                .collect::<Vec<_>>()
        };
        assert_eq!(list(Pool::Vcpu), [5, 6, 7, 8, 9, 15, 16, 17, 18, 19]);
        assert_eq!(list(Pool::Renderer), [0, 1, 2, 3, 4, 10, 11, 12, 13, 14]);
    }
}
