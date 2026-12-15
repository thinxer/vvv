//! Each DMA-BUF present carries the write end of a pipe via SCM_RIGHTS.
//! POLLHUP requires all queued, cached and in-use copies to be released.
use std::io::{self, PipeReader};
use std::os::fd::AsRawFd;

pub const BRIDGE_LEASES: usize = 4;
#[cfg(vvv_pvg)]
pub const SLOTS: usize = 8;

pub fn released(lease: &PipeReader) -> io::Result<bool> {
    let mut fd = libc::pollfd {
        fd: lease.as_raw_fd(),
        events: 0,
        revents: 0,
    };
    // SAFETY: `lease` remains borrowed for the non-blocking poll syscall.
    if unsafe { libc::poll(&mut fd, 1, 0) } < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
        return Ok(false);
    }
    Ok(fd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0)
}

#[cfg(vvv_pvg)]
pub fn wait_any(readers: &[PipeReader], timeout_ms: libc::c_int) -> io::Result<()> {
    if readers.is_empty() {
        return Ok(());
    }
    let mut fds: Vec<libc::pollfd> = readers
        .iter()
        .map(|r| libc::pollfd {
            fd: r.as_raw_fd(),
            events: 0,
            revents: 0,
        })
        .collect();
    // SAFETY: `readers` owns all polled descriptors for the duration of `poll`.
    if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout_ms) } < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok(())
}

#[cfg(test)]
pub fn available(leases: [Option<&PipeReader>; BRIDGE_LEASES]) -> io::Result<Option<usize>> {
    if let Some(i) = leases.iter().position(Option::is_none) {
        return Ok(Some(i));
    }
    let mut fds = leases.map(|lease| libc::pollfd {
        fd: lease.unwrap().as_raw_fd(),
        events: 0,
        revents: 0,
    });
    // Only the sender waits. Bound the wait so it can notice a disconnect,
    // a new mode or a newer frame even if a consumer hangs.
    // SAFETY: all readers remain borrowed and fds has one entry per slot.
    if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, 50) } < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok(fds.iter().position(|fd| fd.revents & libc::POLLHUP != 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_ring_waits_for_every_copy_of_one_lease() -> io::Result<()> {
        assert_eq!(available([None; BRIDGE_LEASES])?, Some(0));
        let mut pipes = Vec::new();
        for _ in 0..BRIDGE_LEASES {
            pipes.push(io::pipe()?);
        }
        let (readers, mut writers): (Vec<_>, Vec<_>) = pipes.into_iter().unzip();
        let leases = std::array::from_fn(|i| Some(&readers[i]));
        let last_copy = writers[2].try_clone()?;
        drop(writers.remove(2));
        assert_eq!(available(leases)?, None);
        assert!(!released(&readers[2])?);
        drop(last_copy);
        assert!(released(&readers[2])?);
        assert_eq!(available(leases)?, Some(2));
        Ok(())
    }
}
