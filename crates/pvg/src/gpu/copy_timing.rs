//! Diagnostic worker only. Classify complete timestamped batches without
//! splitting GPU time between textures that share one pair of barriers.
use super::{Gpu, rt};
use anyhow::Result;
use rt::copy_probe::{Transfer, Transfers};
use std::{fmt::Write, sync::OnceLock};

#[derive(Default)]
struct Traffic {
    batches: usize,
    copies: usize,
    bytes: u64,
    ns: u64,
    full_bytes: u64,
    full_ns: u64,
    mixed_ns: u64,
    repeat_bytes: u64,
    shared_bytes: u64,
}

impl Traffic {
    fn add(&mut self, copies: &[Transfer], ns: u64, width: u64, height: u64) {
        self.batches += 1;
        self.copies += copies.len();
        let mut full = 0;
        for copy in copies {
            self.bytes += copy.bytes;
            if copy.repeated {
                self.repeat_bytes += copy.bytes;
            }
            if copy.shared {
                self.shared_bytes += copy.bytes;
            }
            let k = copy.kind;
            if k.pixel_format == rt::PixelFormat::RGBA16Float
                && u64::from(k.width) == width
                && u64::from(k.height) == height
            {
                self.full_bytes += copy.bytes;
                full += 1;
            }
        }
        self.ns += ns;
        if full == copies.len() {
            self.full_ns += ns;
        } else if full != 0 {
            self.mixed_ns += ns;
        }
    }

    fn append(&self, line: &mut String, side: &str) {
        let Self {
            batches,
            copies,
            bytes,
            ns,
            full_bytes,
            full_ns,
            mixed_ns,
            repeat_bytes,
            shared_bytes,
        } = self;
        write!(line, " {side}_batches={batches} {side}_copies={copies} {side}_bytes={bytes} {side}_ns={ns} \
                      {side}_full_bytes={full_bytes} {side}_full_ns={full_ns} {side}_mixed_ns={mixed_ns} \
                      {side}_repeat_bytes={repeat_bytes} {side}_shared_bytes={shared_bytes}").unwrap();
    }
}

impl Gpu {
    /// Only called on the MMIO thread after a completed display swap.
    pub(crate) fn report_copy_times(&self, sequence: u64, width: u64, height: u64) -> Result<()> {
        static CONFIG: OnceLock<(u64, u64)> = OnceLock::new();
        let &(skip, block) = CONFIG.get_or_init(|| {
            let value = |key, fallback| {
                std::env::var(key)
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(fallback)
            };
            (
                value("VVV_C1_COPY_SKIP", 800),
                value("VVV_C1_COPY_BLOCK", 32),
            )
        });
        // At each swap read the previous interval and arm the next one.
        let enable =
            sequence >= skip && (block == 0 || ((sequence - skip) / block).is_multiple_of(2));
        // SAFETY: the FIFO scheduler drains all previous jobs before display.
        // The scanout fence has signalled and this is the sole recording thread.
        let samples = unsafe { self.device.copy_times(enable)? };
        let timed = u8::from(samples.is_some());
        let mut restore = Traffic::default();
        let mut write = Traffic::default();
        let (mut fetch_copies, mut fetch_bytes, mut fetch_ns) = (0, 0, 0);
        let mut missing = 0;
        for batch in samples.into_iter().flatten() {
            missing += usize::from(batch.ns.is_none());
            let ns = batch.ns.unwrap_or_default();
            match batch.transfers {
                Transfers::Restore(copies) => restore.add(&copies, ns, width, height),
                Transfers::Write(copies) => write.add(&copies, ns, width, height),
                Transfers::Fetch(count, bytes) => {
                    fetch_copies += count;
                    fetch_bytes += bytes;
                    fetch_ns += ns;
                }
            }
        }
        let mut line = format!(
            "copy_frame frame={sequence} timed={timed} missing={missing} fetch_copies={fetch_copies} fetch_bytes={fetch_bytes} fetch_ns={fetch_ns}"
        );
        restore.append(&mut line, "restore");
        write.append(&mut line, "write");
        let m = self.device.counters().metrics();
        eprintln!(
            "{line} total_batches={} total_copies={} total_bytes={} total_submits={} stash_copies={} stash_bytes={} total_fetch_copies={} total_fetch_bytes={}",
            m.over_copy_batches,
            m.over_copies,
            m.over_copy_bytes,
            m.submissions,
            m.over(rt::OverCause::HostMemoryRestore).copies,
            m.over(rt::OverCause::HostMemoryRestore).bytes,
            m.attachment_read_copies,
            m.attachment_read_copy_bytes
        );
        Ok(())
    }
}
