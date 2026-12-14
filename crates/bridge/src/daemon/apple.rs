//! Apple scanout. Keep the seat, input routing and streamer
//! connections alive when a VM restarts and publishes a new socket.
use super::BridgeState;
use rustix::event::{PollFd, PollFlags};
use rustix::net::{SendFlags, send};
use std::{
    collections::BTreeSet,
    io,
    os::{fd::AsFd, unix::net::UnixStream},
    path::PathBuf,
    time::Duration,
};
use vvv_bridge_client::{BridgeClient, BridgeEvent};
use vvv_bridge_proto::protocol as wire;

pub(super) struct Source {
    path: PathBuf,
    conn: Option<(BridgeClient, UnixStream)>,
    buffers: BTreeSet<u64>,
    requested: Option<(u32, u32, u32, u32)>,
    pending: Option<wire::OutMsg>,
}

impl Source {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            conn: None,
            buffers: BTreeSet::new(),
            requested: None,
            pending: None,
        }
    }

    // Keep the last dimensions on disconnect. Joining with the same layout may
    // produce no resize command, so watch seat transitions independently.
    pub fn update(&mut self, resize: Option<(u32, u32, u32, u32)>, primary_hz: Option<u32>) {
        let (w, h, dpi, _) = resize.or(self.requested).unwrap_or((3840, 2160, 192, 30));
        let mode = (w, h, dpi, primary_hz.unwrap_or(30));
        if self.requested != Some(mode) {
            self.resize(mode);
        }
    }

    // The primary viewer can resize before the VM attaches or during reboot.
    // Retain the latest mode and never block the bridge polling other clients.
    fn resize(&mut self, mode: (u32, u32, u32, u32)) {
        self.requested = Some(mode);
        if self.pending.as_ref().is_none_or(|m| m.offset == 0) {
            self.pending = Some(wire::encode_resize(mode.0, mode.1, mode.2, mode.3));
        }
    }

    pub fn poll_fd<'a>(&'a mut self, fds: &mut Vec<PollFd<'a>>) -> io::Result<()> {
        if self.conn.is_none() {
            match BridgeClient::connect(&self.path) {
                Ok(client) => {
                    let stream = client.try_clone_stream()?;
                    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
                    self.conn = Some((client, stream));
                    if let Some(mode) = self.requested {
                        self.resize(mode);
                    }
                    eprintln!("vvv-bridge: attached VMApple display");
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    return Ok(());
                }
                Err(e) => return Err(e),
            }
        }
        if let Some((_, stream)) = &self.conn {
            let mut flags = PollFlags::IN;
            if self.pending.is_some() {
                flags |= PollFlags::OUT;
            }
            fds.push(PollFd::new(stream, flags));
        }
        Ok(())
    }

    pub fn receive(&mut self, st: &mut BridgeState) -> io::Result<()> {
        let Some((client, stream)) = &mut self.conn else {
            return Ok(());
        };
        let result = (|| {
            if let Some(msg) = &mut self.pending {
                match send(
                    &*stream,
                    &msg.bytes[msg.offset..],
                    SendFlags::DONTWAIT | SendFlags::NOSIGNAL,
                ) {
                    Ok(n) => msg.offset += n,
                    Err(rustix::io::Errno::AGAIN | rustix::io::Errno::INTR) => (),
                    Err(e) => return Err(e.into()),
                }
                if msg.offset == msg.bytes.len() {
                    self.pending = self.requested.and_then(|(w, h, dpi, hz)| {
                        let latest = wire::encode_resize(w, h, dpi, hz);
                        (msg.bytes != latest.bytes).then_some(latest)
                    });
                }
            }
            client.recv_timeout(0)
        })();
        let event = match result {
            Ok(Some(event)) => event,
            Ok(None) => return Ok(()),
            Err(e) => {
                eprintln!("vvv-bridge: detached VMApple display: {e}");
                self.conn = None;
                self.pending = None;
                st.scanout_removed(0);
                for id in std::mem::take(&mut self.buffers) {
                    st.destroy_dmabuf(id);
                }
                st.core.clear_held_inputs();
                return Ok(());
            }
        };
        match event {
            BridgeEvent::DisplayConfig {
                width,
                height,
                dpi,
                refresh_hz,
            } => st.set_display_config(width, height, dpi, refresh_hz),
            BridgeEvent::ImportDmabuf { buf_id, dmabuf, fd } => {
                self.buffers.insert(buf_id);
                st.import_dmabuf(buf_id, &dmabuf, fd.as_fd())?;
            }
            BridgeEvent::DestroyDmabuf { buf_id } => {
                self.buffers.remove(&buf_id);
                st.destroy_dmabuf(buf_id);
            }
            BridgeEvent::Present {
                scanout_id: 0,
                buf_id,
                lease,
                ..
            } => {
                let lease = lease.map(|fd| super::SharedFd(std::sync::Arc::new(fd)));
                let writes = st
                    .core
                    .present_with_lease(0, buf_id, super::monotonic_ns(), lease)?;
                st.sync_closed_streams();
                st.apply_writes(writes);
                st.flush_all_streamers();
            }
            BridgeEvent::ShmFrame {
                scanout_id: 0,
                width,
                height,
                pixels,
                ..
            } => st.frame_shm(0, width, height, pixels),
            BridgeEvent::CursorShm {
                width,
                height,
                pixels,
                x,
                y,
                hotspot,
                ..
            } => {
                let (hx, hy) = hotspot.unwrap_or_default();
                st.cursor_shm(width, height, &pixels, x, y, hx, hy);
            }
            BridgeEvent::CursorHide => st.cursor_shm(0, 0, &[], 0, 0, 0, 0),
            _ => return Err(io::Error::other("unexpected VMApple display message")),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Read, os::unix::net::UnixListener};

    #[test]
    fn idle_and_same_size_reconnect_preserve_dimensions() {
        let mut source = Source::new("scanout.sock".into());
        source.update(None, None);
        assert_eq!(source.requested, Some((3840, 2160, 192, 30)));
        source.update(Some((1952, 1664, 192, 120)), Some(120));
        for (primary, hz) in [(None, 30), (Some(60), 60), (Some(120), 120), (None, 30)] {
            source.update(None, primary);
            assert_eq!(source.requested, Some((1952, 1664, 192, hz)));
            source.pending = None;
            source.update(None, primary);
            assert!(source.pending.is_none());
        }
    }

    #[test]
    fn resize_coalesces_and_survives_vm_reconnection() -> io::Result<()> {
        let dir = std::env::temp_dir().join(format!("vvv-apple-resize-{}", std::process::id()));
        std::fs::create_dir(&dir)?;
        let path = dir.join("scanout.sock");
        let listener = UnixListener::bind(&path)?;
        let mut source = Source::new(path.clone());
        let mut state = BridgeState::new();
        source.resize((1920, 1080, 96, 60));
        source.resize((2752, 2048, 192, 60));
        let expected = wire::encode_resize(2752, 2048, 192, 60).bytes;
        for _ in 0..2 {
            source.poll_fd(&mut Vec::new())?;
            let (mut peer, _) = listener.accept()?;
            peer.set_read_timeout(Some(Duration::from_secs(1)))?;
            source.receive(&mut state)?;
            let mut received = vec![0; expected.len()];
            peer.read_exact(&mut received)?;
            assert_eq!(received, expected);
            assert!(source.pending.is_none());
            drop(peer);
            source.receive(&mut state)?;
            assert!(source.conn.is_none());
        }
        std::fs::remove_file(path)?;
        std::fs::remove_dir(dir)
    }
}
