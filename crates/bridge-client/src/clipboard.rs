//! Per-viewer clipboard event routing between `vvv-bridge` and streamer sessions.
use crate::InputSender;
use std::{
    collections::HashMap,
    sync::Mutex,
};
use tokio::sync::mpsc;
use vvv_bridge_proto::ClipboardFormat;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipboardEvent {
    /// The bridge is gone. Discard cached offers and outstanding requests.
    Detached,
    /// Guest updated its clipboard formats (`formats_mask == 0` means cleared/released).
    Grab { formats_mask: u8 },
    /// Guest requested `format` data from this primary viewer (`request_id` must be echoed).
    Request {
        request_id: u32,
        format: ClipboardFormat,
    },
    /// Guest replied to a prior [`ClipboardHub::request`] with `Some(format)` or `None` on failure.
    Data {
        request_id: u32,
        format: Option<ClipboardFormat>,
        data: Vec<u8>,
    },
}

#[derive(Default)]
struct State {
    sender: Option<InputSender>,
    listeners: HashMap<u64, mpsc::UnboundedSender<ClipboardEvent>>,
    /// Caches `Grab` events that arrived between `ViewerSeat::join` and `ClipboardHub::subscribe`.
    pending_grabs: HashMap<u64, u8>,
}

#[derive(Default)]
pub struct ClipboardHub {
    state: Mutex<State>,
}

impl ClipboardHub {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn attach(&self, sender: InputSender) {
        self.state.lock().unwrap().sender = Some(sender);
    }

    pub fn detach(&self) {
        let mut st = self.state.lock().unwrap();
        st.sender = None;
        st.pending_grabs.clear();
        st.listeners
            .retain(|_, tx| tx.send(ClipboardEvent::Detached).is_ok());
    }

    /// Subscribe to bridge clipboard events targeted at `viewer_id`.
    pub fn subscribe(&self, viewer_id: u64) -> mpsc::UnboundedReceiver<ClipboardEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut st = self.state.lock().unwrap();
        if let Some(mask) = st.pending_grabs.remove(&viewer_id)
            && mask != 0
        {
            let _ = tx.send(ClipboardEvent::Grab { formats_mask: mask });
        }
        st.listeners.insert(viewer_id, tx);
        rx
    }

    pub fn unsubscribe(&self, viewer_id: u64) {
        let mut st = self.state.lock().unwrap();
        st.listeners.remove(&viewer_id);
        st.pending_grabs.remove(&viewer_id);
    }

    pub fn dispatch(&self, viewer_id: u64, event: ClipboardEvent) {
        let mut st = self.state.lock().unwrap();
        if let Some(tx) = st.listeners.get(&viewer_id) {
            if tx.send(event).is_err() {
                st.listeners.remove(&viewer_id);
            }
            return;
        }
        match event {
            ClipboardEvent::Grab { formats_mask } => {
                if formats_mask == 0 {
                    st.pending_grabs.remove(&viewer_id);
                } else {
                    st.pending_grabs.insert(viewer_id, formats_mask);
                }
            }
            ClipboardEvent::Request { request_id, .. } => {
                // Viewer has no clipboard listener; NACK immediately so the guest never stalls.
                if let Some(sender) = st.sender.clone() {
                    drop(st);
                    let _ = sender.clipboard_data(viewer_id, request_id, None, &[]);
                }
            }
            ClipboardEvent::Data { .. } | ClipboardEvent::Detached => {}
        }
    }

    /// Advertise formats currently available on `viewer_id`'s clipboard (`0` releases).
    pub fn grab(&self, viewer_id: u64, formats_mask: u8) {
        let sender = self.state.lock().unwrap().sender.clone();
        if let Some(sender) = sender {
            let _ = sender.clipboard_grab(viewer_id, formats_mask);
        }
    }

    pub fn release(&self, viewer_id: u64) {
        self.grab(viewer_id, 0);
    }

    /// Request `format` from the guest clipboard on behalf of `viewer_id`.
    /// Returns `false` if no bridge connection is attached.
    pub fn request(&self, viewer_id: u64, request_id: u32, format: ClipboardFormat) -> bool {
        let sender = self.state.lock().unwrap().sender.clone();
        match sender {
            Some(s) => s.clipboard_request(viewer_id, request_id, format).is_ok(),
            None => false,
        }
    }

    /// Reply to a [`ClipboardEvent::Request`] from the guest.
    pub fn send_data(
        &self,
        viewer_id: u64,
        request_id: u32,
        format: Option<ClipboardFormat>,
        data: &[u8],
    ) {
        let sender = self.state.lock().unwrap().sender.clone();
        if let Some(sender) = sender {
            let _ = sender.clipboard_data(viewer_id, request_id, format, data);
        }
    }
}
