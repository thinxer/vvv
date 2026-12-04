//! HP audio: AAC-ELD (48 kHz stereo, 480-sample frames) in raw RTP.

pub mod fdk;
pub mod rtp;
pub mod sender;

pub use vvv_desktop::AudioHub;
