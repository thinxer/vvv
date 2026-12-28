//! org.vvv.display.0 carries one-byte viewer requests and newline-delimited
//! nominal SDR whites. The console backend outlives the desktop login, so a
//! periodic report doubles as a hello and expires after a helper exits.
use rustix::event::{PollFd, PollFlags};
use std::{
    io::{self, Read, Write},
    os::unix::net::{UnixListener, UnixStream},
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(12);

fn retry_later(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

#[derive(Default)]
struct Reports {
    digits: [u8; 5],
    len: usize,
    last: Option<(Instant, u16)>,
}

impl Reports {
    // Consume fragmented or concatenated messages without a growable input buffer.
    fn feed(&mut self, bytes: &[u8], now: Instant) -> bool {
        let mut reported = false;
        for &b in bytes {
            if b == b'\n' {
                if let Some(text) = self.digits.get(..self.len)
                    && let Ok(text) = std::str::from_utf8(text)
                    && let Ok(nits @ 0..=10_000) = text.parse::<u16>()
                {
                    self.last = Some((now, nits));
                    reported = true;
                }
                self.len = 0;
            } else if b.is_ascii_digit() && self.len < self.digits.len() {
                self.digits[self.len] = b;
                self.len += 1;
            } else {
                self.len = self.digits.len() + 1; // Discard until newline.
            }
        }
        reported
    }
}

struct Connection {
    stream: UnixStream,
    reports: Reports,
    sent: Option<u8>,
}

impl Connection {
    fn update(&mut self, hdr: Option<bool>, now: Instant) -> io::Result<u16> {
        let mut buf = [0; 1024];
        // Bound work per poll even if a guest floods its port.
        match self.stream.read(&mut buf) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                if self.reports.feed(&buf[..n], now) {
                    self.sent = None;
                }
            }
            Err(e) if retry_later(&e) => {}
            Err(e) => return Err(e),
        }
        let Some((time, white)) = self.reports.last else {
            return Ok(0);
        };
        if now.duration_since(time) >= TIMEOUT {
            self.reports = Reports::default();
            return Ok(0);
        }
        let request = match hdr {
            None => b'0',
            Some(false) => b'1',
            Some(true) => b'2',
        };
        if self.sent != Some(request) {
            match self.stream.write(&[request]) {
                Ok(1) => self.sent = Some(request),
                Ok(_) => return Err(io::ErrorKind::WriteZero.into()),
                Err(e) if retry_later(&e) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(white)
    }
}

pub(crate) struct DisplayControl {
    listener: UnixListener,
    conn: Option<Connection>,
}

impl DisplayControl {
    pub(crate) fn new(listener: UnixListener) -> Self {
        Self {
            listener,
            conn: None,
        }
    }

    pub(crate) fn push_poll_fds<'a>(&'a self, fds: &mut Vec<PollFd<'a>>) {
        fds.push(PollFd::new(&self.listener, PollFlags::IN));
        if let Some(conn) = &self.conn {
            fds.push(PollFd::new(&conn.stream, PollFlags::IN));
        }
    }

    pub(crate) fn poll_once(&mut self, hdr: Option<bool>) -> io::Result<u16> {
        match self.listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(true)?;
                self.conn = Some(Connection {
                    stream,
                    reports: Reports::default(),
                    sent: None,
                });
            }
            Err(e) if retry_later(&e) => {}
            Err(e) => return Err(e),
        }
        let Some(conn) = &mut self.conn else {
            return Ok(0);
        };
        match conn.update(hdr, Instant::now()) {
            Ok(nits) => Ok(nits),
            Err(_) => {
                self.conn = None;
                Ok(0)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_are_framed_bounded_and_resynchronize() {
        let mut reports = Reports::default();
        let now = Instant::now();
        assert!(!reports.feed(b"20", now));
        assert!(reports.feed(b"3\n1", now));
        assert_eq!(reports.last, Some((now, 203)));
        assert!(reports.feed(b"86\n10000\n", now));
        assert_eq!(reports.last, Some((now, 10000)));
        assert!(!reports.feed(b"\n+10\n-4\n2a1\n10001\n000001\n\xff\n", now));
        assert_eq!(reports.last, Some((now, 10000)));
        assert!(reports.feed(b"0\n", now));
        assert_eq!(reports.last, Some((now, 0)));
    }

    #[test]
    fn range_is_replayed_on_hello_and_stale_white_expires() -> io::Result<()> {
        let (stream, mut guest) = UnixStream::pair()?;
        stream.set_nonblocking(true)?;
        guest.set_nonblocking(true)?;
        let mut conn = Connection {
            stream,
            reports: Reports::default(),
            sent: None,
        };
        let now = Instant::now();
        let mut byte = [0];
        assert_eq!(conn.update(Some(true), now)?, 0);
        assert_eq!(
            guest.read(&mut byte).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        guest.write_all(b"203\n")?;
        for (request, expected) in [(Some(true), b'2'), (Some(false), b'1'), (None, b'0')] {
            assert_eq!(conn.update(request, now)?, 203);
            guest.read_exact(&mut byte)?;
            assert_eq!(byte, [expected]);
        }
        assert_eq!(conn.update(None, now + TIMEOUT)?, 0);
        guest.write_all(b"100\n")?;
        assert_eq!(conn.update(None, now + TIMEOUT)?, 100);
        guest.read_exact(&mut byte)?;
        assert_eq!(byte, [b'0']);
        drop(guest);
        assert!(conn.update(None, now + TIMEOUT).is_err());
        Ok(())
    }
}
