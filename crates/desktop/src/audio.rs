//! Shared lock-bounded PCM audio ring buffer fanning out live guest audio to viewers.

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u16 = 2;

// 200 ms of 48 kHz stereo i16 samples.
const RING_CAP: usize = 19_200;

#[derive(Debug)]
struct RingState {
    buf: Vec<i16>,
    total_written: u64,
}

#[derive(Debug)]
struct Inner {
    state: Mutex<RingState>,
    notify: Condvar,
}

/// Multi-subscriber hub holding the latest guest 48 kHz stereo S16LE audio stream.
#[derive(Clone, Debug)]
pub struct AudioHub {
    inner: Arc<Inner>,
}

impl Default for AudioHub {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioHub {
    /// Silence unconsumed samples without invalidating existing subscriptions.
    pub fn silence(&self) {
        self.inner.state.lock().unwrap().buf.fill(0);
    }

    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                state: Mutex::new(RingState {
                    buf: vec![0; RING_CAP],
                    total_written: 0,
                }),
                notify: Condvar::new(),
            }),
        }
    }

    pub fn push_s16le(&self, sample_rate: u32, channels: u16, pcm_bytes: &[u8]) {
        if sample_rate != AUDIO_SAMPLE_RATE || channels != AUDIO_CHANNELS || pcm_bytes.len() < 2 {
            return;
        }
        let sample_count = (pcm_bytes.len() / 2) & !1;
        if sample_count == 0 {
            return;
        }
        let aligned_bytes = &pcm_bytes[..sample_count * 2];
        {
            let mut state = self.inner.state.lock().unwrap();
            for pair in aligned_bytes.chunks_exact(2) {
                let sample = i16::from_le_bytes([pair[0], pair[1]]);
                let idx = (state.total_written as usize) % RING_CAP;
                state.buf[idx] = sample;
                state.total_written += 1;
            }
        }
        self.inner.notify.notify_all();
    }

    pub fn subscribe(&self) -> AudioSubscriber {
        let total_written = self.inner.state.lock().unwrap().total_written;
        AudioSubscriber {
            inner: self.inner.clone(),
            cursor: total_written,
        }
    }
}

/// Independent reader joining at the live edge of an [`AudioHub`].
pub struct AudioSubscriber {
    inner: Arc<Inner>,
    cursor: u64,
}

impl AudioSubscriber {
    /// Block up to `timeout` for `dst.len()` samples. Returns `true` if live audio filled `dst`,
    /// or `false` if timed out (filling `dst` with silence).
    pub fn read_frame(&mut self, dst: &mut [i16], timeout: Duration) -> bool {
        if dst.is_empty() {
            return true;
        }
        let want = dst.len() as u64;
        let deadline = Instant::now() + timeout;
        let mut state = self.inner.state.lock().unwrap();
        loop {
            if state.total_written.saturating_sub(self.cursor) > RING_CAP as u64 {
                self.cursor = state
                    .total_written
                    .saturating_sub(want.min(RING_CAP as u64));
            }
            if state.total_written.saturating_sub(self.cursor) >= want {
                for slot in dst.iter_mut() {
                    let idx = (self.cursor as usize) % RING_CAP;
                    *slot = state.buf[idx];
                    self.cursor += 1;
                }
                return true;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                dst.fill(0);
                return false;
            }
            let (next, res) = self.inner.notify.wait_timeout(state, rem).unwrap();
            state = next;
            if res.timed_out() {
                if state.total_written.saturating_sub(self.cursor) > RING_CAP as u64 {
                    self.cursor = state
                        .total_written
                        .saturating_sub(want.min(RING_CAP as u64));
                }
                if state.total_written.saturating_sub(self.cursor) >= want {
                    for slot in dst.iter_mut() {
                        let idx = (self.cursor as usize) % RING_CAP;
                        *slot = state.buf[idx];
                        self.cursor += 1;
                    }
                    return true;
                }
                dst.fill(0);
                return false;
            }
        }
    }

    /// Non-blocking drain of up to `max_samples` stereo-aligned `i16` samples into `out_le`.
    pub fn try_read_bytes(&mut self, max_samples: usize, out_le: &mut Vec<u8>) -> usize {
        let mut state = self.inner.state.lock().unwrap();
        if state.total_written.saturating_sub(self.cursor) > RING_CAP as u64 {
            self.cursor = state.total_written - RING_CAP as u64;
        }
        let avail = state.total_written.saturating_sub(self.cursor) as usize;
        let align = usize::from(AUDIO_CHANNELS);
        let take = (avail.min(max_samples) / align) * align;
        out_le.reserve(take * 2);
        for _ in 0..take {
            let idx = (self.cursor as usize) % RING_CAP;
            out_le.extend_from_slice(&state.buf[idx].to_le_bytes());
            self.cursor += 1;
        }
        // Keep `state` immutable lint quiet if future checks adjust it.
        let _ = &mut state;
        take
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_around_multiple_subscribers_and_lag_skip() {
        let hub = AudioHub::new();
        let mut sub1 = hub.subscribe();
        let mut sub2 = hub.subscribe();

        // Push one 4-sample (2-frame) packet and read by both subscribers.
        let mut pkt = Vec::new();
        for s in [10i16, -20, 30, -40] {
            pkt.extend_from_slice(&s.to_le_bytes());
        }
        hub.push_s16le(AUDIO_SAMPLE_RATE, AUDIO_CHANNELS, &pkt);

        let mut buf1 = [1i16; 4];
        assert!(sub1.read_frame(&mut buf1, Duration::from_millis(50)));
        assert_eq!(buf1, [10, -20, 30, -40]);

        let mut bytes2 = Vec::new();
        assert_eq!(sub2.try_read_bytes(16, &mut bytes2), 4);
        assert_eq!(bytes2, pkt);

        // Overflow RING_CAP with known ramp; stale subscriber jumps to live edge without blocking.
        let mut big = Vec::with_capacity((RING_CAP + 40) * 2);
        for i in 0..(RING_CAP + 40) {
            big.extend_from_slice(&((i % 1000) as i16).to_le_bytes());
        }
        hub.push_s16le(AUDIO_SAMPLE_RATE, AUDIO_CHANNELS, &big);

        let mut frame = [0i16; 4];
        assert!(sub1.read_frame(&mut frame, Duration::from_millis(10)));
        let base = (RING_CAP + 40 - 4) % 1000;
        assert_eq!(
            frame,
            [
                base as i16,
                (base + 1) as i16,
                (base + 2) as i16,
                (base + 3) as i16
            ]
        );

        // Timed-out read fills destination with zeros and returns false.
        let mut silence = [77i16; 4];
        assert!(!sub1.read_frame(&mut silence, Duration::from_millis(5)));
        assert_eq!(silence, [0, 0, 0, 0]);
    }
}
