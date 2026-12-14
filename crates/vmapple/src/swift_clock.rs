//! Opt-in timebase compatibility for the Swift runtime shipped with Darwin 27.2.
//! Only this exact executable page is supported. Never modify the disk image.
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use vm_memory::{GuestAddress, GuestMemory};

const PAGE: usize = 16384;
const AT: usize = 0x2c40;
const ORIGINAL: u64 = 0xeb09011f_b200f3e9;
const REPLACEMENT: u64 = 0x17ffffc2_aa0803f5;
const SHA256: &str = "0eb133066214f61917814434221f8048ff3fe4c788bb825d581be726b370be35";
pub fn start(mem: GuestMemory) -> std::io::Result<()> {
    let mut hz: u64;
    // SAFETY: CNTFRQ_EL0 is readable from userspace on this ARM64 KVM host.
    unsafe { std::arch::asm!("mrs {}, cntfrq_el0", out(reg) hz) };
    if hz != 1_000_000_000 {
        return Err(std::io::Error::other(format!(
            "GB10 clock requires 1 GHz, found {hz} Hz"
        )));
    }
    std::thread::Builder::new()
        .name("swift-clock".into())
        .spawn(move || {
            let mut found = false;
            for secs in [18, 12, 30, 60] {
                std::thread::sleep(Duration::from_secs(secs));
                found |= correct(&mem);
            }
            if !found {
                eprintln!("Swift clock: no supported runtime found");
            }
        })?;
    Ok(())
}

fn correct(mem: &GuestMemory) -> bool {
    let Some(ram) = mem.regions().find(|r| r.guest_addr.0 == crate::kvm::RAM) else {
        return false;
    };
    // Avoid faulting in untouched RAM. Inspect just the known instruction
    // offset in each resident Darwin page before checking the page digest.
    let host_page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    if !PAGE.is_multiple_of(host_page) {
        return false;
    }
    let mut resident = vec![0u8; ram.size.div_ceil(host_page)];
    // SAFETY: mem owns this entire live region, with one output byte per host page.
    if unsafe { libc::mincore(ram.host_addr as *mut _, ram.size, resident.as_mut_ptr()) } != 0 {
        return false;
    }
    let mut corrected = 0;
    for off in (0..ram.size).step_by(PAGE) {
        if resident[(off + AT) / host_page] & 1 == 0 {
            continue;
        }
        let addr = off as u64 + crate::kvm::RAM;
        let code = mem
            .read_obj_from_addr_volatile::<u64>(GuestAddress(addr + AT as u64))
            .ok();
        if code != Some(ORIGINAL) {
            continue;
        }
        let mut page = [0u8; PAGE];
        if mem
            .read_exact_at_addr(&mut page, GuestAddress(addr))
            .is_err()
            || format!("{:x}", Sha256::digest(page)) != SHA256
        {
            continue;
        }
        let Ok(ptr) = mem.get_host_address_range(GuestAddress(addr + AT as u64), 8) else {
            continue;
        };
        // Swift's platform_time assumes 24 MHz. For a 1 GHz timer the
        // checked nanosecond deadline already is the Mach tick deadline.
        // mov x21, x8; b clock_selection. Preserve clock tags and leeway.
        // SAFETY: aligned word in the live shared RAM mapping held by mem.
        // Replace only the verified comparison pair in one atomic store.
        unsafe {
            let word = AtomicU64::from_ptr(ptr.cast_mut().cast());
            if word
                .compare_exchange(ORIGINAL, REPLACEMENT, Ordering::SeqCst, Ordering::Relaxed)
                .is_ok()
            {
                unsafe extern "C" {
                    fn __clear_cache(start: *const u8, end: *const u8);
                }
                __clear_cache(ptr, ptr.add(8));
                eprintln!("Swift clock: using 1 GHz task deadlines");
                corrected += 1;
            }
        }
    }
    corrected > 0
}
