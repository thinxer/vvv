// SPDX-License-Identifier: MIT
pub use cuda_scanout::buffer::{DmabufBuffer, ReadGuard};
pub type Frame = apple_screen_sharing::capture::Frame<DmabufBuffer>;
