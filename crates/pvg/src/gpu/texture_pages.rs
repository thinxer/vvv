//! C1's GB10 fallback for private texture allocations on fragmented hosts.
//! The runtime checks Vulkan compatibility before importing any pages.
use super::rt;
use std::{
    ffi::OsStr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
};

pub(super) fn from_env() -> Option<Arc<dyn rt::TexturePages>> {
    for_mode(std::env::var_os("VVV_C1_TEXTURE_MEMORY").as_deref())
}

fn for_mode(mode: Option<&OsStr>) -> Option<Arc<dyn rt::TexturePages>> {
    if mode == Some(OsStr::new("driver")) {
        return None;
    }
    Some(Arc::new(Pages {
        forced: mode == Some(OsStr::new("system")),
        active: AtomicBool::new(false),
        next: AtomicU64::new(0),
        imports: AtomicU64::new(0),
    }))
}

struct Pages {
    forced: bool,
    active: AtomicBool,
    next: AtomicU64,
    imports: AtomicU64,
}

impl rt::TexturePages for Pages {
    fn requested(&self) -> bool {
        if self.forced {
            return true;
        }
        let now = rt::host_time();
        let next = self.next.load(Relaxed);
        if now >= next
            && self
                .next
                .compare_exchange(next, now.saturating_add(100_000_000), Relaxed, Relaxed)
                .is_ok()
        {
            // SAFETY: sysconf reads one process constant.
            let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
            let prior = self.active.load(Relaxed);
            let use_system = std::fs::read_to_string("/proc/buddyinfo")
                .ok()
                .and_then(|s| scarce(&s, size.try_into().ok()?, prior))
                .unwrap_or(false);
            if self.active.swap(use_system, Relaxed) != use_system {
                eprintln!("C1 GB10 texture storage: system pages={use_system}");
            }
        }
        self.active.load(Relaxed)
    }

    fn imported(&self, len: u64) {
        let n = self.imports.fetch_add(1, Relaxed) + 1;
        if n.is_power_of_two() {
            eprintln!("C1 GB10 private DMA-BUF blocks={n} last_bytes={len}");
        }
    }
}

// The largest block handled here is 64 MiB. Switch as the reserve
// falls below four such allocations, with a higher threshold for switching back.
// Unknown accounting or global exhaustion leaves the native path in charge.
fn scarce(text: &str, page: u64, active: bool) -> Option<bool> {
    if !page.is_power_of_two() || page > 2 << 20 {
        return None;
    }
    let mut free = 0u64;
    let mut large = 0u64;
    for line in text.lines() {
        let mut parts = line.split_ascii_whitespace().skip(2);
        if parts.next() != Some("zone") || parts.next() != Some("Normal") {
            continue;
        }
        let mut size = page;
        for column in parts {
            let bytes = column.parse::<u64>().ok()?.checked_mul(size)?;
            free = free.checked_add(bytes)?;
            if size >= 2 << 20 {
                large = large.checked_add(bytes)?;
            }
            size = size.checked_mul(2)?;
        }
        if size <= 2 << 20 {
            return None;
        }
    }
    Some(free >= 2 << 30 && large < if active { 512 << 20 } else { 256 << 20 })
}

#[cfg(test)]
mod tests {
    use super::{OsStr, for_mode, scarce};

    #[test]
    fn driver_disables_the_hook_and_system_always_requests_pages() {
        assert!(for_mode(None).is_some());
        assert!(for_mode(Some(OsStr::new("driver"))).is_none());
        let forced = for_mode(Some(OsStr::new("system"))).unwrap();
        assert!(forced.requested());
    }

    #[test]
    fn detects_fragmentation_at_the_host_page_size() {
        let low = "Node 0, zone Normal 1048576 0 0 0 0 0 0 0 0 0 0";
        assert_eq!(scarce(low, 4096, false), Some(true));
        let reserve = |count| format!("Node 0, zone Normal 1048576 0 0 0 0 0 0 0 0 {count} 0");
        for (count, enter, stay) in [
            (127, true, true),
            (128, false, true),
            (255, false, true),
            (256, false, false),
        ] {
            assert_eq!(scarce(&reserve(count), 4096, false), Some(enter));
            assert_eq!(scarce(&reserve(count), 4096, true), Some(stay));
        }
        assert_ne!(scarce(low, 0, false), Some(true));
        assert_ne!(
            scarce("Node 0, zone Normal 1024000 0 0 -1 0 0", 65536, true),
            Some(true)
        );
        let mid = "Node 0, zone Normal 65536 0 0 0 0 160";
        assert_eq!(scarce(mid, 65536, false), Some(false));
        assert_eq!(scarce(mid, 65536, true), Some(true));
        let high = format!("{mid}\n{mid}");
        assert_eq!(scarce(&high, 65536, true), Some(false));
        assert_ne!(scarce("Node 0, zone Normal 0 1 1", 4096, false), Some(true));
        assert_ne!(
            scarce("Node 0, zone DMA 1234567 0 0 0 0 0", 65536, false),
            Some(true)
        );
        assert_ne!(
            scarce("Node 0, zone Normal 2048 1 0 0 0 0", 65536, false),
            Some(true)
        );
    }
}
