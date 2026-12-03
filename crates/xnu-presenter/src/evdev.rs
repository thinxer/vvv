//! Forward Linux `/dev/input/event*` records to `/dev/xnu-input` without grabbing.

use std::ffi::{CStr, CString};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(test)]
pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_REL: u16 = 0x02;
pub const EV_ABS: u16 = 0x03;
pub const KEY_POWER: u16 = 116;

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct LinuxInputEvent {
    pub tv_sec: libc::time_t,
    pub tv_usec: libc::suseconds_t,
    pub ev_type: u16,
    pub code: u16,
    pub value: i32,
}

const _: () = assert!(std::mem::size_of::<LinuxInputEvent>() == 24);

/// Pack one 24-byte Linux `input_event` into XNU's 8-byte wire record
/// `{u16 type, u16 code, i32 value}`, dropping `EV_KEY` + `KEY_POWER` so
/// `systemd-logind` continues owning host-triggered graceful shutdowns.
pub fn pack_evdev_record(ev: &LinuxInputEvent) -> Option<[u8; 8]> {
    if ev.ev_type == EV_KEY && ev.code == KEY_POWER {
        return None;
    }
    let mut out = [0u8; 8];
    out[0..2].copy_from_slice(&ev.ev_type.to_le_bytes());
    out[2..4].copy_from_slice(&ev.code.to_le_bytes());
    out[4..8].copy_from_slice(&ev.value.to_le_bytes());
    Some(out)
}

#[cfg(target_env = "gnu")]
type IoctlReq = libc::c_ulong;
#[cfg(not(target_env = "gnu"))]
type IoctlReq = libc::c_int;

const fn ioc_read(ty: u8, nr: u8, size: usize) -> IoctlReq {
    ((2u32 << 30) | ((size as u32) << 16) | ((ty as u32) << 8) | (nr as u32)) as IoctlReq
}

fn eviocgbit(ev: u8, len: usize) -> IoctlReq {
    ioc_read(b'E', 0x20 + ev, len)
}

fn eviocgname(len: usize) -> IoctlReq {
    ioc_read(b'E', 0x06, len)
}

struct InputSource {
    path: PathBuf,
    file: File,
}

fn is_candidate_evdev(file: &File) -> bool {
    let mut evbits = [0u8; 4];
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), eviocgbit(0, evbits.len()), evbits.as_mut_ptr()) };
    if rc < 0 {
        return false;
    }
    let mask = evbits[0];
    let wanted = (1u8 << EV_KEY) | (1u8 << EV_REL) | (1u8 << EV_ABS);
    if (mask & wanted) == 0 {
        return false;
    }

    let mut name_buf = [0u8; 128];
    let nrc = unsafe {
        libc::ioctl(
            file.as_raw_fd(),
            eviocgname(name_buf.len()),
            name_buf.as_mut_ptr(),
        )
    };
    if nrc > 0
        && let Ok(name) = CStr::from_bytes_until_nul(&name_buf)
        && name.to_string_lossy().contains("Power Button")
    {
        return false;
    }
    true
}

fn open_evdev_nonblock(path: &PathBuf) -> Option<File> {
    let cpath = CString::new(path.to_str()?).ok()?;
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
    }
    use std::os::fd::FromRawFd;
    Some(unsafe { File::from_raw_fd(fd) })
}

fn rescan_sources(sources: &mut Vec<InputSource>) {
    let Ok(entries) = fs::read_dir("/dev/input") else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !name.starts_with("event") {
            continue;
        }
        if sources.iter().any(|s| s.path == path) {
            continue;
        }
        if let Some(file) = open_evdev_nonblock(&path)
            && is_candidate_evdev(&file)
        {
            eprintln!("xnu-presenter: watching evdev {}", path.display());
            sources.push(InputSource { path, file });
        }
    }
}

fn drain_source(src: &InputSource, batch: &mut Vec<u8>) -> bool {
    let mut buf = [LinuxInputEvent::default(); 32];
    let elem_size = std::mem::size_of::<LinuxInputEvent>();
    let byte_cap = buf.len() * elem_size;
    loop {
        let n = unsafe {
            libc::read(
                src.file.as_raw_fd(),
                buf.as_mut_ptr().cast::<libc::c_void>(),
                byte_cap,
            )
        };
        if n > 0 {
            let count = (n as usize) / elem_size;
            for ev in &buf[..count] {
                if let Some(rec) = pack_evdev_record(ev) {
                    batch.extend_from_slice(&rec);
                }
            }
            if (n as usize) < byte_cap {
                return true;
            }
        } else if n == 0 {
            return false;
        } else {
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            return err == libc::EAGAIN || err == libc::EINTR;
        }
    }
}

pub fn run_input_loop(input_dev: &str, shutdown: &AtomicBool) {
    let mut sources: Vec<InputSource> = Vec::new();
    let mut sink: Option<File> = None;
    let mut batch: Vec<u8> = Vec::with_capacity(512);
    let mut last_scan = Instant::now() - Duration::from_secs(10);

    while !shutdown.load(Ordering::Relaxed) {
        if last_scan.elapsed() >= Duration::from_secs(2) {
            rescan_sources(&mut sources);
            last_scan = Instant::now();
        }

        if sources.is_empty() {
            thread::sleep(Duration::from_millis(200));
            continue;
        }

        let mut pollfds: Vec<libc::pollfd> = sources
            .iter()
            .map(|s| libc::pollfd {
                fd: s.file.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();

        let rc = unsafe { libc::poll(pollfds.as_mut_ptr(), pollfds.len() as libc::nfds_t, 250) };
        if rc < 0 {
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if err != libc::EINTR {
                thread::sleep(Duration::from_millis(100));
            }
            continue;
        }

        batch.clear();
        let mut drop_indices = Vec::new();
        for (i, pfd) in pollfds.iter().enumerate() {
            if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                if !drain_source(&sources[i], &mut batch) {
                    drop_indices.push(i);
                }
            } else if (pfd.revents & libc::POLLIN) != 0 && !drain_source(&sources[i], &mut batch) {
                drop_indices.push(i);
            }
        }
        for i in drop_indices.into_iter().rev() {
            sources.remove(i);
        }

        if batch.is_empty() {
            continue;
        }

        if sink.is_none() {
            sink = OpenOptions::new().write(true).open(input_dev).ok();
        }
        if let Some(ref mut f) = sink
            && f.write_all(&batch).is_err()
        {
            sink = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_evdev_record_converts_events_and_filters_key_power() {
        let abs_x = LinuxInputEvent {
            tv_sec: 123,
            tv_usec: 456,
            ev_type: EV_ABS,
            code: 0x00,
            value: 16384,
        };
        assert_eq!(
            pack_evdev_record(&abs_x),
            Some([0x03, 0x00, 0x00, 0x00, 0x00, 0x40, 0x00, 0x00])
        );

        let wheel = LinuxInputEvent {
            tv_sec: 1,
            tv_usec: 2,
            ev_type: EV_REL,
            code: 0x08,
            value: -1,
        };
        assert_eq!(
            pack_evdev_record(&wheel),
            Some([0x02, 0x00, 0x08, 0x00, 0xff, 0xff, 0xff, 0xff])
        );

        let syn = LinuxInputEvent {
            tv_sec: 99,
            tv_usec: 100,
            ev_type: EV_SYN,
            code: 0,
            value: 0,
        };
        assert_eq!(pack_evdev_record(&syn), Some([0; 8]));

        let power_press = LinuxInputEvent {
            tv_sec: 50,
            tv_usec: 0,
            ev_type: EV_KEY,
            code: KEY_POWER,
            value: 1,
        };
        assert_eq!(pack_evdev_record(&power_press), None);

        let key_a = LinuxInputEvent {
            tv_sec: 50,
            tv_usec: 0,
            ev_type: EV_KEY,
            code: 30,
            value: 1,
        };
        assert_eq!(
            pack_evdev_record(&key_a),
            Some([0x01, 0x00, 30, 0x00, 0x01, 0x00, 0x00, 0x00])
        );
    }
}
