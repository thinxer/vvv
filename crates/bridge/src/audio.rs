//! Bounded eventfd-backed PCM audio queue from the `vhost-snd` worker thread to the bridge loop.
use std::{
    collections::VecDeque,
    io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    sync::{Arc, Mutex},
};

pub(crate) const MAX_AUDIO_QUEUE: usize = 16;

pub(crate) struct QueuedAudio {
    pub(crate) sample_rate: u32,
    pub(crate) channels: u16,
    pub(crate) pcm: Vec<u8>,
}

pub(crate) struct AudioChannel {
    queue: Mutex<VecDeque<QueuedAudio>>,
    wake_fd: OwnedFd,
}

impl AudioChannel {
    pub(crate) fn new() -> io::Result<Arc<Self>> {
        let raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let wake_fd = unsafe { OwnedFd::from_raw_fd(raw) };
        Ok(Arc::new(Self {
            queue: Mutex::new(VecDeque::with_capacity(MAX_AUDIO_QUEUE)),
            wake_fd,
        }))
    }

    pub(crate) fn wake_fd(&self) -> &OwnedFd {
        &self.wake_fd
    }

    pub(crate) fn push(&self, sample_rate: u32, channels: u16, pcm: &[u8]) {
        {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            if q.len() >= MAX_AUDIO_QUEUE {
                q.pop_front();
            }
            q.push_back(QueuedAudio {
                sample_rate,
                channels,
                pcm: pcm.to_vec(),
            });
        }
        let val = 1u64.to_ne_bytes();
        loop {
            let n = unsafe {
                libc::write(self.wake_fd.as_raw_fd(), val.as_ptr().cast(), val.len())
            };
            if n >= 0 {
                break;
            }
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
    }

    pub(crate) fn drain(&self, out: &mut Vec<QueuedAudio>) {
        let mut buf = [0u8; 8];
        loop {
            let n = unsafe {
                libc::read(self.wake_fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len())
            };
            if n > 0 {
                continue;
            }
            if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        out.extend(q.drain(..));
    }
}

pub(crate) struct ThreadedAudioSink(pub(crate) Arc<AudioChannel>);

impl vhost_snd::AudioSink for ThreadedAudioSink {
    fn audio_pcm(&mut self, sample_rate: u32, channels: u16, pcm: &[u8]) {
        self.0.push(sample_rate, channels, pcm);
    }
}
