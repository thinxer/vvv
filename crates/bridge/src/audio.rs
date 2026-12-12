//! Bounded eventfd-backed PCM audio queue from the `vhost-snd` worker thread to the bridge loop.
use rustix::{
    event::{EventfdFlags, eventfd},
    io::{Errno, read, write},
};
use std::{
    collections::VecDeque,
    io,
    os::fd::OwnedFd,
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
        let wake_fd = eventfd(0, EventfdFlags::NONBLOCK | EventfdFlags::CLOEXEC)
            .map_err(io::Error::from)?;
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
            match write(&self.wake_fd, &val) {
                Ok(_) => break,
                Err(Errno::INTR) => continue,
                Err(_) => break,
            }
        }
    }

    pub(crate) fn drain(&self, out: &mut Vec<QueuedAudio>) {
        let mut buf = [0u8; 8];
        loop {
            match read(&self.wake_fd, &mut buf) {
                Ok(n) if n > 0 => continue,
                Err(Errno::INTR) => continue,
                _ => break,
            }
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
