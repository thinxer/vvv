//! Each DRIVER_OK hands the PVG worker two fresh endpoints over the boot socket.
//! Dropping them on reset keeps late callbacks out of the next device generation.
//! Only compressed messages, statuses and IOSurface IDs cross these streams.
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};
use std::{
    io::{self, IoSlice, IoSliceMut, Read, Write},
    mem::MaybeUninit,
    net::Shutdown,
    os::{fd::AsFd, unix::net::UnixStream},
};

/// Reims's admission limit and the size of Apple's posted reply buffers.
pub const MAX_REQUEST: usize = 16 << 20;
pub const MAX_REPLY: usize = 0x4000;
pub const INVALID_SESSION: i32 = -12903;
pub const ALLOCATION_FAILED: i32 = -12904;

pub struct VideoChannels {
    /// Queue zero carries a length-prefixed request followed by one little-endian i32 status.
    pub requests: UnixStream,
    /// Queue one carries independent length-prefixed callbacks, including inline replies.
    pub replies: UnixStream,
}

impl VideoChannels {
    pub fn activate(control: &UnixStream) -> io::Result<Self> {
        let (requests, tx) = UnixStream::pair()?;
        let (replies, rx) = UnixStream::pair()?;
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(2))];
        let mut ancillary = SendAncillaryBuffer::new(&mut space);
        let fds = [tx.as_fd(), rx.as_fd()];
        assert!(ancillary.push(SendAncillaryMessage::ScmRights(&fds)));
        // DRIVER_OK runs on a vCPU. Refuse a backed-up control socket
        // instead of blocking that vCPU while a previous decoder drains.
        let n = rustix::io::retry_on_intr(|| {
            sendmsg(
                control,
                &[IoSlice::new(b"V")],
                &mut ancillary,
                SendFlags::NOSIGNAL | SendFlags::DONTWAIT,
            )
        })?;
        if n != 1 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        Ok(Self { requests, replies })
    }

    pub fn accept(control: &UnixStream) -> io::Result<Option<Self>> {
        let mut tag = [0];
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(2))];
        let mut ancillary = RecvAncillaryBuffer::new(&mut space);
        let msg = rustix::io::retry_on_intr(|| {
            recvmsg(
                control,
                &mut [IoSliceMut::new(&mut tag)],
                &mut ancillary,
                RecvFlags::CMSG_CLOEXEC,
            )
        })?;
        if msg.bytes == 0 {
            return Ok(None);
        }
        let mut fds = Vec::new();
        for item in ancillary.drain() {
            if let RecvAncillaryMessage::ScmRights(rights) = item {
                fds.extend(rights);
            }
        }
        if tag != *b"V" || msg.flags.contains(ReturnFlags::CTRUNC) || fds.len() != 2 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid video channels",
            ));
        }
        let mut fds = fds.into_iter();
        Ok(Some(Self {
            requests: UnixStream::from(fds.next().unwrap()),
            replies: UnixStream::from(fds.next().unwrap()),
        }))
    }

    pub fn request(&self, data: &[u8]) -> io::Result<i32> {
        send(&self.requests, data)?;
        let mut status = [0; 4];
        (&self.requests).read_exact(&mut status)?;
        Ok(i32::from_le_bytes(status))
    }

    pub fn shutdown(&self) {
        let _ = self.requests.shutdown(Shutdown::Both);
        let _ = self.replies.shutdown(Shutdown::Both);
    }
}

pub fn send(mut stream: &UnixStream, data: &[u8]) -> io::Result<()> {
    stream.write_all(&(data.len() as u32).to_le_bytes())?;
    stream.write_all(data)
}

pub fn receive(mut stream: &UnixStream, data: &mut Vec<u8>, limit: usize) -> io::Result<()> {
    let mut header = [0; 4];
    stream.read_exact(&mut header)?;
    let len = u32::from_le_bytes(header) as usize;
    if len > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "oversize video message",
        ));
    }
    data.resize(len, 0);
    stream.read_exact(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separate_status_and_callbacks_across_reset() -> io::Result<()> {
        let (a, b) = UnixStream::pair()?;
        let mut data = Vec::new();
        for n in 0..2 {
            let guest = VideoChannels::activate(&a)?;
            let host = VideoChannels::accept(&b)?.unwrap();
            send(&guest.requests, &[n, 42])?;
            receive(&host.requests, &mut data, MAX_REQUEST)?;
            assert_eq!(data, [n, 42]);
            send(&host.replies, &[n; MAX_REPLY])?;
            (&host.requests).write_all(&(-12903i32).to_le_bytes())?;
            let mut status = [0; 4];
            (&guest.requests).read_exact(&mut status)?;
            assert_eq!(i32::from_le_bytes(status), -12903);
            receive(&guest.replies, &mut data, MAX_REPLY)?;
            assert_eq!(data, [n; MAX_REPLY]);
            guest.shutdown();
            assert!(send(&host.replies, b"late").is_err());
        }
        drop(a);
        assert!(VideoChannels::accept(&b)?.is_none());
        Ok(())
    }

    #[test]
    fn bound_before_allocating() -> io::Result<()> {
        let (a, b) = UnixStream::pair()?;
        (&a).write_all(&u32::MAX.to_le_bytes())?;
        let mut data = Vec::new();
        assert_eq!(
            receive(&b, &mut data, MAX_REQUEST).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(data.capacity(), 0);
        Ok(())
    }
}
