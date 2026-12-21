//! Per-session graphics accounting, independent of the frame protocol.
//! See docs/mux-memory.md. The original vram.sock still speaks JSON.
use rustix::net::{self, AddressFamily, SendFlags, SocketAddrUnix, SocketFlags, SocketType};
use std::{
    fs, io,
    os::{
        fd::OwnedFd,
        unix::fs::{FileTypeExt, MetadataExt},
    },
    path::{Path, PathBuf},
};

pub const SOCKET: &str = "gmem.sock";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Backend {
    Venus = 1,
    // Value 2 is retired. Keep the C1 identifier stable.
    C1 = 3,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snapshot {
    pub backend: Backend,
    /// Charged bytes and configured cap. Zero cap means uncapped.
    pub vram: Option<(u64, u64)>,
    /// Renderer backing outside guest RAM and the Venus budget.
    pub host_gpu: Option<u64>,
}

impl Snapshot {
    pub fn encode(self) -> [u8; 32] {
        let mut out = [0; 32];
        out[..4].copy_from_slice(b"VGM1");
        out[4] = self.backend as u8;
        if let Some((used, cap)) = self.vram {
            out[5] |= 1;
            out[8..16].copy_from_slice(&used.to_le_bytes());
            out[16..24].copy_from_slice(&cap.to_le_bytes());
        }
        if let Some(bytes) = self.host_gpu {
            out[5] |= 2;
            out[24..].copy_from_slice(&bytes.to_le_bytes());
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != 32 || &bytes[..4] != b"VGM1" {
            return None;
        }
        let backend = match bytes[4] {
            1 => Backend::Venus,
            3 => Backend::C1,
            _ => return None,
        };
        let flags = bytes[5];
        if (flags & 1 != 0 && backend != Backend::Venus) || flags & !3 != 0 || bytes[6..8] != [0, 0]
        {
            return None;
        }
        let word = |i| u64::from_le_bytes(bytes[i..i + 8].try_into().unwrap());
        let vram = (word(8), word(16));
        let host = word(24);
        if (flags & 1 == 0 && vram != (0, 0)) || (flags & 2 == 0 && host != 0) {
            return None;
        }
        Some(Self {
            backend,
            vram: (flags & 1 != 0).then_some(vram),
            host_gpu: (flags & 2 != 0).then_some(host),
        })
    }

    pub fn accounted(self, ram: u64) -> Option<u64> {
        let extra = match self.backend {
            Backend::Venus => self.vram?.0,
            _ => 0,
        };
        ram.checked_add(extra)?.checked_add(self.host_gpu?)
    }
}

pub struct Listener {
    pub fd: OwnedFd,
    path: PathBuf,
    identity: (u64, u64),
}

impl Listener {
    pub fn bind(dir: &Path) -> io::Result<Self> {
        let path = dir.join(SOCKET);
        let addr = SocketAddrUnix::new(&path)?;
        let socket = || {
            net::socket_with(
                AddressFamily::UNIX,
                SocketType::SEQPACKET,
                SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
                None,
            )
        };
        let fd = socket()?;
        if let Err(err) = net::bind(&fd, &addr) {
            if err != rustix::io::Errno::ADDRINUSE
                || !path.symlink_metadata()?.file_type().is_socket()
                || net::connect(socket()?, &addr) != Err(rustix::io::Errno::CONNREFUSED)
            {
                return Err(err.into());
            }
            fs::remove_file(&path)?;
            net::bind(&fd, &addr)?;
        }
        let m = path.symlink_metadata()?;
        let listener = Self {
            fd,
            path,
            identity: (m.dev(), m.ino()),
        };
        net::listen(&listener.fd, 8)?;
        Ok(listener)
    }

    pub fn reply(&self, snapshot: Snapshot) {
        if let Ok(client) = net::accept_with(&self.fd, SocketFlags::CLOEXEC | SocketFlags::NONBLOCK)
        {
            let _ = net::send(
                client,
                &snapshot.encode(),
                SendFlags::NOSIGNAL | SendFlags::DONTWAIT,
            );
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        if self
            .path
            .symlink_metadata()
            .is_ok_and(|m| (m.dev(), m.ino()) == self.identity)
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovers_dead_listener_and_preserves_replacement() -> io::Result<()> {
        let dir = std::env::temp_dir().join(format!("gmem-{}", std::process::id()));
        fs::create_dir(&dir)?;
        let path = dir.join(SOCKET);
        let stale = net::socket(AddressFamily::UNIX, SocketType::SEQPACKET, None)?;
        net::bind(&stale, &SocketAddrUnix::new(&path)?)?;
        drop(stale);
        let first = Listener::bind(&dir)?;
        assert!(Listener::bind(&dir).is_err());
        fs::remove_file(&path)?;
        let replacement = Listener::bind(&dir)?;
        drop(first);
        assert!(path.exists());
        drop(replacement);
        assert!(!path.exists());
        fs::remove_dir(dir)
    }

    #[test]
    fn examples_and_missing_fields() {
        let mut s = Snapshot {
            backend: Backend::Venus,
            vram: Some((1 << 30, 8 << 30)),
            host_gpu: Some(128 << 20),
        };
        assert_eq!(s.accounted(6 << 30), Some(7296 << 20));
        assert_eq!(
            s.encode(),
            *b"VGM1\x01\x03\0\0\0\0\0\x40\0\0\0\0\0\0\0\0\x02\0\0\0\0\0\0\x08\0\0\0\0"
        );
        assert_eq!(Snapshot::decode(&s.encode()), Some(s));
        s.vram = None;
        assert_eq!(s.accounted(1), None);
        s.backend = Backend::C1;
        s.host_gpu = Some(512 << 20);
        assert_eq!(s.accounted(7680 << 20), Some(8192 << 20));
        assert_eq!(s.accounted(u64::MAX), None);
        for host in [None, Some(0), Some(u64::MAX)] {
            s.host_gpu = host;
            assert_eq!(Snapshot::decode(&s.encode()), Some(s));
        }
        let p = s.encode();
        assert_eq!(Snapshot::decode(&p[..31]), None);
        assert_eq!(Snapshot::decode(&[0; 33]), None);
        for (index, value) in [
            (3, 0),
            (4, 2),
            (4, 7),
            (5, 3),
            (5, 4),
            (5, 0),
            (6, 1),
            (8, 1),
            (16, 1),
        ] {
            let mut bad = p;
            bad[index] = value;
            assert_eq!(Snapshot::decode(&bad), None);
        }
    }
}
