//! Frame, cursor and display contracts shared by desktop producers and viewers.
pub mod audio;
mod cursor;
mod display;
mod frame;
mod pixels;
pub mod wheel;

pub const DEFAULT_AVG_BITRATE: std::num::NonZeroU32 =
    std::num::NonZeroU32::new(20_000_000).unwrap();

pub use audio::{AUDIO_CHANNELS, AUDIO_SAMPLE_RATE, AudioHub, AudioSubscriber};
pub use cursor::ObserverCursor;
pub use display::{
    DEFAULT_REFRESH_HZ, DisplayLayout, MAX_DISPLAY_HEIGHT, MAX_DISPLAY_WIDTH, MAX_REFRESH_HZ,
    MIN_DISPLAY_HEIGHT, MIN_DISPLAY_WIDTH, MIN_REFRESH_HZ, clamp_refresh_hz,
    is_valid_display_size,
};
pub use frame::{Frame, FrameBuffer, monotonic_now};
pub use pixels::{CursorImage, Rect};

/// Geometry shared by the takeover button renderer and pointer input handling.
pub mod take_control {
    pub const BUTTON_X: usize = 12;
    pub const BUTTON_Y: usize = 12;
    pub const HEIGHT: usize = 32;
    pub const LABEL: &str = "TAKE CONTROL";
    pub const fn label_width(text: &str) -> usize {
        20 + text.len() * 12
    }
    pub fn hit(x: i32, y: i32) -> bool {
        (BUTTON_X as i32..(BUTTON_X + label_width(LABEL)) as i32).contains(&x)
            && (BUTTON_Y as i32..(BUTTON_Y + HEIGHT) as i32).contains(&y)
    }
}
