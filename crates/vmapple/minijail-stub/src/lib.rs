//! Pure-Rust stub for `minijail` so `crosvm-vmapple` links `crosvm/devices` without requiring
//! host C headers (`sys/capability.h`) or `libminijail`. `crosvm-vmapple` runs rootless and
//! never forks `ProxyDevice` jails.
use libc::pid_t;
use std::{
    fmt,
    os::unix::io::RawFd,
    path::Path,
};

#[derive(Debug)]
pub struct Error;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("minijail sandboxing is disabled in crosvm-vmapple")
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

pub struct Minijail {
    _opaque: usize,
}

impl Minijail {
    pub fn new() -> Result<Self> {
        Err(Error)
    }

    /// # Safety
    /// Stub never forks and always returns `Err(Error)`.
    pub unsafe fn fork(&self, _inheritable_fds: Option<&[RawFd]>) -> Result<pid_t> {
        Err(Error)
    }

    pub fn kill(&mut self) -> Result<()> {
        Err(Error)
    }

    pub fn wait(&self) -> Result<()> {
        Err(Error)
    }

    pub fn namespace_pids(&mut self) {}
    pub fn namespace_user(&mut self) {}
    pub fn namespace_user_disable_setgroups(&mut self) {}
    pub fn namespace_vfs(&mut self) {}
    pub fn namespace_net(&mut self) {}
    pub fn no_new_privs(&mut self) {}
    pub fn use_caps(&mut self, _caps: u64) {}
    pub fn change_uid(&mut self, _uid: libc::uid_t) {}
    pub fn change_gid(&mut self, _gid: libc::gid_t) {}
    pub fn set_seccomp_filter_tsync(&mut self) {}
    pub fn log_seccomp_filter_failures(&mut self) {}
    pub fn use_seccomp_filter(&mut self) {}
    pub fn run_as_init(&mut self) {}
    pub fn set_remount_mode(&mut self, _mode: libc::c_ulong) {}
    pub fn log_to_fd(&mut self, _fd: RawFd, _min_priority: libc::c_int) -> Result<()> {
        Err(Error)
    }

    pub fn enter_chroot<P: AsRef<Path>>(&mut self, _dir: P) -> Result<()> {
        Err(Error)
    }

    pub fn enter_pivot_root<P: AsRef<Path>>(&mut self, _dir: P) -> Result<()> {
        Err(Error)
    }

    pub fn set_rlimit(&mut self, _kind: libc::c_int, _cur: u64, _max: u64) -> Result<()> {
        Err(Error)
    }

    pub fn uidmap(&mut self, _uid_map: &str) -> Result<()> {
        Err(Error)
    }

    pub fn gidmap(&mut self, _gid_map: &str) -> Result<()> {
        Err(Error)
    }

    pub fn mount<P1: AsRef<Path>, P2: AsRef<Path>>(
        &mut self,
        _src: P1,
        _dest: P2,
        _fstype: &str,
        _flags: usize,
    ) -> Result<()> {
        Err(Error)
    }

    pub fn mount_with_data<P1: AsRef<Path>, P2: AsRef<Path>>(
        &mut self,
        _src: P1,
        _dest: P2,
        _fstype: &str,
        _flags: usize,
        _data: &str,
    ) -> Result<()> {
        Err(Error)
    }

    pub fn mount_bind<P1: AsRef<Path>, P2: AsRef<Path>>(
        &mut self,
        _src: P1,
        _dest: P2,
        _writable: bool,
    ) -> Result<()> {
        Err(Error)
    }

    pub fn parse_seccomp_bytes(&mut self, _buffer: &[u8]) -> Result<()> {
        Err(Error)
    }

    pub fn parse_seccomp_program<P: AsRef<Path>>(&mut self, _path: P) -> Result<()> {
        Err(Error)
    }

    pub fn parse_seccomp_filters<P: AsRef<Path>>(&mut self, _path: P) -> Result<()> {
        Err(Error)
    }
}
