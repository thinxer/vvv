/// Guest backing-pixel position, hotspot and straight-alpha ARGB bitmap.
#[derive(Clone)]
pub struct ObserverCursor {
    pub position: (i32, i32),
    pub hotspot: (u16, u16),
    pub width: u16,
    pub height: u16,
    pub pixels: std::sync::Arc<[u32]>,
    pub serial: u64,
}

impl ObserverCursor {
    pub fn key(&self) -> (u64, (i32, i32)) {
        (self.serial, self.position)
    }
    pub fn valid(&self) -> bool {
        self.pixels.len() == usize::from(self.width) * usize::from(self.height)
    }
}
