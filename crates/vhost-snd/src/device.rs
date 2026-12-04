//! VirtIO-Sound device state machine with a single 48 kHz stereo S16LE playback stream.

use crate::protocol::*;
use std::collections::VecDeque;
use std::io;
use std::mem::{size_of, size_of_val};
use std::time::{Duration, Instant};
use vhost_gpu::protocol::{VHOST_USER_F_PROTOCOL_FEATURES, VIRTIO_F_VERSION_1, as_pod_bytes};
use vhost_gpu::vhost::{BackendReq, VhostHandler};
use vhost_gpu::vring::{GuestMemory, Reader, SplitVring, Writer};

const MAX_PENDING_TX: usize = 256;
const MAX_PERIOD_BYTES: usize = 1024 * 1024;
const AUDIO_EMIT_CHUNK_BYTES: usize = 16 * 1024;
const MAX_CLOCK_BEHIND: Duration = Duration::from_millis(50);
const MIN_PERIOD_DURATION: Duration = Duration::from_micros(250);

/// Sink receiving paced 48 kHz stereo S16LE guest playback PCM frames.
pub trait AudioSink {
    fn audio_pcm(&mut self, sample_rate: u32, channels: u16, pcm: &[u8]);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamState {
    Idle,
    SetParams,
    Prepared,
    Running,
    Stopped,
    Released,
}

#[derive(Debug)]
struct PendingTx {
    head: u16,
    written: u32,
    pcm: Vec<u8>,
}

/// Sans-IO VirtIO-Sound device handling control requests and real-time-paced TX playback.
pub struct VirtioSndDevice {
    state: StreamState,
    buffer_bytes: u32,
    period_bytes: u32,
    pending_tx: VecDeque<PendingTx>,
    queued_bytes: usize,
    next_release_at: Option<Instant>,
}

impl Default for VirtioSndDevice {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtioSndDevice {
    pub fn new() -> Self {
        Self {
            state: StreamState::Idle,
            buffer_bytes: 0,
            period_bytes: 0,
            pending_tx: VecDeque::new(),
            queued_bytes: 0,
            next_release_at: None,
        }
    }

    fn clear_pending_tx(&mut self) {
        self.pending_tx.clear();
        self.queued_bytes = 0;
        self.next_release_at = None;
    }

    fn flush_pending_tx_used(&mut self, txq: &mut SplitVring) {
        if self.pending_tx.is_empty() {
            return;
        }
        while let Some(tx) = self.pending_tx.pop_front() {
            txq.push_used(tx.head, tx.written);
        }
        self.queued_bytes = 0;
        self.next_release_at = None;
        txq.signal_used();
    }

    pub fn process_ctrlq(
        &mut self,
        mem: &GuestMemory,
        ctrlq: &mut SplitVring,
        txq: &mut SplitVring,
        now: Instant,
    ) -> io::Result<()> {
        let mut completed = false;
        while let Some(chain) = ctrlq.pop_avail(mem)? {
            let head = chain.head;
            let (mut reader, mut writer) = chain.split();
            self.handle_ctrl_request(&mut reader, &mut writer, txq, now);
            let written = writer.written();
            ctrlq.push_used(head, written);
            completed = true;
        }
        if completed {
            ctrlq.signal_used();
        }
        Ok(())
    }

    fn handle_ctrl_request(
        &mut self,
        reader: &mut Reader<'_>,
        writer: &mut Writer<'_>,
        txq: &mut SplitVring,
        now: Instant,
    ) {
        let Ok(hdr) = reader.read_pod::<VirtioSndHdr>() else {
            let _ = write_status(writer, VIRTIO_SND_S_BAD_MSG);
            return;
        };
        let mut hdr_bytes = [0u8; size_of::<VirtioSndHdr>()];
        hdr_bytes.copy_from_slice(as_pod_bytes(&hdr));

        match hdr.code {
            VIRTIO_SND_R_JACK_INFO => {
                let Some(q) = read_rest::<VirtioSndQueryInfo>(&hdr_bytes, reader) else {
                    let _ = write_status(writer, VIRTIO_SND_S_BAD_MSG);
                    return;
                };
                if q.count == 0 {
                    let _ = write_status(writer, VIRTIO_SND_S_OK);
                } else {
                    let _ = write_status(writer, VIRTIO_SND_S_BAD_MSG);
                }
            }
            VIRTIO_SND_R_JACK_REMAP => {
                let _ = write_status(writer, VIRTIO_SND_S_NOT_SUPP);
            }
            VIRTIO_SND_R_PCM_INFO => {
                let Some(q) = read_rest::<VirtioSndQueryInfo>(&hdr_bytes, reader) else {
                    let _ = write_status(writer, VIRTIO_SND_S_BAD_MSG);
                    return;
                };
                if q.count == 0 {
                    let _ = write_status(writer, VIRTIO_SND_S_OK);
                    return;
                }
                let item_size = q.size as usize;
                if q.start_id != 0 || q.count != 1 || item_size < size_of::<VirtioSndPcmInfo>() {
                    let _ = write_status(writer, VIRTIO_SND_S_BAD_MSG);
                    return;
                }
                let info = VirtioSndPcmInfo {
                    hdr: VirtioSndInfo { hda_fn_nid: 0 },
                    features: 0,
                    formats: 1u64 << VIRTIO_SND_PCM_FMT_S16,
                    rates: 1u64 << VIRTIO_SND_PCM_RATE_48000,
                    direction: VIRTIO_SND_D_OUTPUT,
                    channels_min: AUDIO_CHANNELS as u8,
                    channels_max: AUDIO_CHANNELS as u8,
                    padding: [0; 5],
                };
                if writer.available() < size_of::<VirtioSndHdr>() + item_size {
                    let _ = write_status(writer, VIRTIO_SND_S_BAD_MSG);
                    return;
                }
                let _ = write_status(writer, VIRTIO_SND_S_OK);
                let _ = writer.write_all(as_pod_bytes(&info));
                let _ = write_zero_pad(writer, item_size - size_of::<VirtioSndPcmInfo>());
            }
            VIRTIO_SND_R_CHMAP_INFO => {
                let Some(q) = read_rest::<VirtioSndQueryInfo>(&hdr_bytes, reader) else {
                    let _ = write_status(writer, VIRTIO_SND_S_BAD_MSG);
                    return;
                };
                if q.count == 0 {
                    let _ = write_status(writer, VIRTIO_SND_S_OK);
                    return;
                }
                let item_size = q.size as usize;
                if q.start_id != 0 || q.count != 1 || item_size < size_of::<VirtioSndChmapInfo>() {
                    let _ = write_status(writer, VIRTIO_SND_S_BAD_MSG);
                    return;
                }
                let mut positions = [0u8; VIRTIO_SND_CHMAP_MAX_SIZE];
                positions[0] = VIRTIO_SND_CHMAP_FL;
                positions[1] = VIRTIO_SND_CHMAP_FR;
                let info = VirtioSndChmapInfo {
                    hdr: VirtioSndInfo { hda_fn_nid: 0 },
                    direction: VIRTIO_SND_D_OUTPUT,
                    channels: AUDIO_CHANNELS as u8,
                    positions,
                };
                if writer.available() < size_of::<VirtioSndHdr>() + item_size {
                    let _ = write_status(writer, VIRTIO_SND_S_BAD_MSG);
                    return;
                }
                let _ = write_status(writer, VIRTIO_SND_S_OK);
                let _ = writer.write_all(as_pod_bytes(&info));
                let _ = write_zero_pad(writer, item_size - size_of::<VirtioSndChmapInfo>());
            }
            VIRTIO_SND_R_PCM_SET_PARAMS => {
                let Some(params) = read_rest::<VirtioSndPcmSetParams>(&hdr_bytes, reader) else {
                    let _ = write_status(writer, VIRTIO_SND_S_BAD_MSG);
                    return;
                };
                if params.hdr.stream_id != 0 {
                    let _ = write_status(writer, VIRTIO_SND_S_BAD_MSG);
                    return;
                }
                if self.state == StreamState::Running {
                    let _ = write_status(writer, VIRTIO_SND_S_NOT_SUPP);
                    return;
                }
                if params.channels != AUDIO_CHANNELS as u8
                    || params.format != VIRTIO_SND_PCM_FMT_S16
                    || params.rate != VIRTIO_SND_PCM_RATE_48000
                {
                    let _ = write_status(writer, VIRTIO_SND_S_NOT_SUPP);
                    return;
                }
                let frame_bytes = u32::from(AUDIO_CHANNELS) * 2;
                if params.period_bytes == 0
                    || params.period_bytes % frame_bytes != 0
                    || params.buffer_bytes < params.period_bytes
                    || params.buffer_bytes % params.period_bytes != 0
                {
                    let _ = write_status(writer, VIRTIO_SND_S_BAD_MSG);
                    return;
                }
                self.flush_pending_tx_used(txq);
                self.buffer_bytes = params.buffer_bytes;
                self.period_bytes = params.period_bytes;
                self.state = StreamState::SetParams;
                let _ = write_status(writer, VIRTIO_SND_S_OK);
            }
            VIRTIO_SND_R_PCM_PREPARE => {
                let Some(pcm) = read_rest::<VirtioSndPcmHdr>(&hdr_bytes, reader) else {
                    let _ = write_status(writer, VIRTIO_SND_S_BAD_MSG);
                    return;
                };
                if pcm.stream_id != 0 {
                    let _ = write_status(writer, VIRTIO_SND_S_BAD_MSG);
                    return;
                }
                if !matches!(
                    self.state,
                    StreamState::SetParams
                        | StreamState::Prepared
                        | StreamState::Stopped
                        | StreamState::Released
                ) {
                    let _ = write_status(writer, VIRTIO_SND_S_NOT_SUPP);
                    return;
                }
                self.flush_pending_tx_used(txq);
                self.state = StreamState::Prepared;
                let _ = write_status(writer, VIRTIO_SND_S_OK);
            }
            VIRTIO_SND_R_PCM_START => {
                let Some(pcm) = read_rest::<VirtioSndPcmHdr>(&hdr_bytes, reader) else {
                    let _ = write_status(writer, VIRTIO_SND_S_BAD_MSG);
                    return;
                };
                if pcm.stream_id != 0 {
                    let _ = write_status(writer, VIRTIO_SND_S_BAD_MSG);
                    return;
                }
                if !matches!(self.state, StreamState::Prepared | StreamState::Stopped) {
                    let _ = write_status(writer, VIRTIO_SND_S_NOT_SUPP);
                    return;
                }
                self.state = StreamState::Running;
                self.next_release_at = Some(now);
                let _ = write_status(writer, VIRTIO_SND_S_OK);
            }
            VIRTIO_SND_R_PCM_STOP => {
                let Some(pcm) = read_rest::<VirtioSndPcmHdr>(&hdr_bytes, reader) else {
                    let _ = write_status(writer, VIRTIO_SND_S_BAD_MSG);
                    return;
                };
                if pcm.stream_id != 0 {
                    let _ = write_status(writer, VIRTIO_SND_S_BAD_MSG);
                    return;
                }
                if self.state != StreamState::Running {
                    let _ = write_status(writer, VIRTIO_SND_S_NOT_SUPP);
                    return;
                }
                self.state = StreamState::Stopped;
                self.next_release_at = None;
                let _ = write_status(writer, VIRTIO_SND_S_OK);
            }
            VIRTIO_SND_R_PCM_RELEASE => {
                let Some(pcm) = read_rest::<VirtioSndPcmHdr>(&hdr_bytes, reader) else {
                    let _ = write_status(writer, VIRTIO_SND_S_BAD_MSG);
                    return;
                };
                if pcm.stream_id != 0 {
                    let _ = write_status(writer, VIRTIO_SND_S_BAD_MSG);
                    return;
                }
                if !matches!(self.state, StreamState::Prepared | StreamState::Stopped) {
                    let _ = write_status(writer, VIRTIO_SND_S_NOT_SUPP);
                    return;
                }
                // Complete all queued txq buffers before responding to RELEASE per VirtIO-Sound spec.
                self.flush_pending_tx_used(txq);
                self.state = StreamState::Released;
                let _ = write_status(writer, VIRTIO_SND_S_OK);
            }
            _ => {
                let _ = write_status(writer, VIRTIO_SND_S_NOT_SUPP);
            }
        }
    }

    pub fn process_txq(
        &mut self,
        mem: &GuestMemory,
        txq: &mut SplitVring,
        now: Instant,
    ) -> io::Result<()> {
        let mut completed_immediately = false;
        while let Some(chain) = txq.pop_avail(mem)? {
            let head = chain.head;
            let (mut reader, mut writer) = chain.split();
            let Ok(xfer) = reader.read_pod::<VirtioSndPcmXfer>() else {
                let _ = write_pcm_status(&mut writer, VIRTIO_SND_S_IO_ERR, 0);
                let written = writer.written();
                txq.push_used(head, written);
                completed_immediately = true;
                continue;
            };
            if xfer.stream_id != 0
                || !matches!(
                    self.state,
                    StreamState::Prepared | StreamState::Running | StreamState::Stopped
                )
            {
                let _ = write_pcm_status(&mut writer, VIRTIO_SND_S_IO_ERR, 0);
                let written = writer.written();
                txq.push_used(head, written);
                completed_immediately = true;
                continue;
            }
            let payload_len = reader.remaining();
            if payload_len > MAX_PERIOD_BYTES {
                let _ = write_pcm_status(&mut writer, VIRTIO_SND_S_BAD_MSG, 0);
                let written = writer.written();
                txq.push_used(head, written);
                completed_immediately = true;
                continue;
            }
            let mut pcm = vec![0u8; payload_len];
            if reader.read_exact(&mut pcm).is_err() {
                let _ = write_pcm_status(&mut writer, VIRTIO_SND_S_IO_ERR, 0);
                let written = writer.written();
                txq.push_used(head, written);
                completed_immediately = true;
                continue;
            }

            if self.pending_tx.len() >= MAX_PENDING_TX
                && let Some(dropped) = self.pending_tx.pop_front()
            {
                self.queued_bytes = self.queued_bytes.saturating_sub(dropped.pcm.len());
                txq.push_used(dropped.head, dropped.written);
                completed_immediately = true;
            }

            let latency_bytes = self.queued_bytes.saturating_add(pcm.len()).min(u32::MAX as usize) as u32;
            let _ = write_pcm_status(&mut writer, VIRTIO_SND_S_OK, latency_bytes);
            let written = writer.written();

            if self.state == StreamState::Running && self.pending_tx.is_empty() {
                if self.next_release_at.is_none_or(|t| t + MAX_CLOCK_BEHIND < now) {
                    self.next_release_at = Some(now);
                }
            }
            self.queued_bytes += pcm.len();
            self.pending_tx.push_back(PendingTx { head, written, pcm });
        }
        if completed_immediately {
            txq.signal_used();
        }
        Ok(())
    }

    pub fn drain_due_tx(
        &mut self,
        txq: &mut SplitVring,
        now: Instant,
        sink: &mut impl AudioSink,
    ) -> Option<Duration> {
        if self.state != StreamState::Running {
            return None;
        }
        let mut release_at = self.next_release_at.unwrap_or(now);
        if release_at + MAX_CLOCK_BEHIND < now {
            release_at = now;
        }
        let mut completed = false;
        while !self.pending_tx.is_empty() {
            if now < release_at {
                break;
            }
            let front = self.pending_tx.pop_front().unwrap();
            self.queued_bytes = self.queued_bytes.saturating_sub(front.pcm.len());
            for chunk in front.pcm.chunks(AUDIO_EMIT_CHUNK_BYTES) {
                sink.audio_pcm(AUDIO_SAMPLE_RATE, AUDIO_CHANNELS, chunk);
            }
            txq.push_used(front.head, front.written);
            completed = true;

            let frames = (front.pcm.len() as u64) / (u64::from(AUDIO_CHANNELS) * 2);
            let period = Duration::from_nanos((frames * 1_000_000_000) / u64::from(AUDIO_SAMPLE_RATE))
                .max(MIN_PERIOD_DURATION);
            release_at += period;
            if release_at + MAX_CLOCK_BEHIND < now {
                release_at = now;
            }
        }
        if completed {
            txq.signal_used();
        }
        if self.pending_tx.is_empty() {
            self.next_release_at = Some(release_at);
            None
        } else {
            self.next_release_at = Some(release_at);
            Some(release_at.saturating_duration_since(now))
        }
    }

    pub fn process_rxq(&mut self, mem: &GuestMemory, rxq: &mut SplitVring) -> io::Result<()> {
        let mut completed = false;
        while let Some(chain) = rxq.pop_avail(mem)? {
            let head = chain.head;
            let (_reader, mut writer) = chain.split();
            let _ = write_pcm_status(&mut writer, VIRTIO_SND_S_NOT_SUPP, 0);
            let written = writer.written();
            rxq.push_used(head, written);
            completed = true;
        }
        if completed {
            rxq.signal_used();
        }
        Ok(())
    }

    pub fn reset_device(&mut self) {
        self.clear_pending_tx();
        self.buffer_bytes = 0;
        self.period_bytes = 0;
        self.state = StreamState::Idle;
    }
}

impl VhostHandler for VirtioSndDevice {
    fn advertised_features(&self) -> u64 {
        (1u64 << VHOST_USER_F_PROTOCOL_FEATURES) | (1u64 << VIRTIO_F_VERSION_1)
    }

    fn protocol_features(&self) -> u64 {
        SND_PROTOCOL_FEATURES
    }

    fn queue_num(&self) -> u64 {
        NUM_QUEUES as u64
    }

    fn read_config(&self, offset: u32, dst: &mut [u8]) {
        let cfg = VirtioSndConfig {
            jacks: 0,
            streams: 1,
            chmaps: 1,
            controls: 0,
        };
        let bytes = as_pod_bytes(&cfg);
        let off = offset as usize;
        for (i, slot) in dst.iter_mut().enumerate() {
            *slot = bytes.get(off + i).copied().unwrap_or(0);
        }
    }

    fn reset(&mut self, _backend_req: Option<&dyn BackendReq>) {
        self.reset_device();
    }

    fn on_mem_table_changed(&mut self) {
        // `PendingTx` owns no raw pointers into `GuestMemory`, though pending guest descriptors
        // cannot be completed into an invalidated memory table.
        self.clear_pending_tx();
    }
}

fn write_status(writer: &mut Writer<'_>, code: u32) -> io::Result<()> {
    writer.write_all(as_pod_bytes(&VirtioSndHdr { code }))
}

fn write_pcm_status(writer: &mut Writer<'_>, status: u32, latency_bytes: u32) -> io::Result<()> {
    writer.write_all(as_pod_bytes(&VirtioSndPcmStatus {
        status,
        latency_bytes,
    }))
}

fn write_zero_pad(writer: &mut Writer<'_>, mut count: usize) -> io::Result<()> {
    const ZEROS: [u8; 64] = [0; 64];
    while count > 0 {
        let chunk = count.min(ZEROS.len());
        writer.write_all(&ZEROS[..chunk])?;
        count -= chunk;
    }
    Ok(())
}

fn read_rest<T: vhost_gpu::protocol::Pod>(
    hdr_bytes: &[u8; size_of::<VirtioSndHdr>()],
    reader: &mut Reader<'_>,
) -> Option<T> {
    let total = size_of::<T>();
    let hlen = size_of::<VirtioSndHdr>();
    let mut val = std::mem::MaybeUninit::<T>::uninit();
    let buf = unsafe { std::slice::from_raw_parts_mut(val.as_mut_ptr().cast::<u8>(), total) };
    buf[..hlen].copy_from_slice(hdr_bytes);
    if total > hlen {
        reader.read_exact(&mut buf[hlen..]).ok()?;
    }
    let _ = size_of_val(&buf);
    Some(unsafe { val.assume_init() })
}
