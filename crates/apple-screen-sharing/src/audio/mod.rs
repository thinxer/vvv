//! HP audio: AAC-ELD (48 kHz stereo, 480-sample frames) in raw RTP.

pub mod fdk;
pub mod rtp;
pub mod sender;

use std::time::Duration;

/// Live 48 kHz stereo PCM audio subscription read by [`sender::AudioSender`].
pub trait AudioStream: Send {
    fn read_frame(&mut self, out: &mut [i16], timeout: Duration);
}

/// Thread-safe source of live 48 kHz stereo PCM audio streams.
pub trait AudioSource: Send + Sync {
    fn subscribe(&self) -> Box<dyn AudioStream>;
}
