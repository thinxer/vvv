//! MS-RDPEA (`rdpsnd`) static virtual channel server pushing live 48 kHz stereo PCM audio.

use ironrdp_core::impl_as_any;
use ironrdp_pdu::PduResult;
use rdp_server::{ChannelName, ChannelSender, SvcEncode, SvcMessage, SvcProcessor, SvcServerProcessor};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
use tracing::{debug, info};
use vvv_desktop::{AUDIO_CHANNELS, AUDIO_SAMPLE_RATE, AudioHub};

pub const CHANNEL_NAME: ChannelName = ChannelName::from_static(b"rdpsnd\0\0");

const SNDC_WAVE: u8 = 0x02;
const SNDC_WAVECONFIRM: u8 = 0x05;
const SNDC_TRAINING: u8 = 0x06;
const SNDC_FORMATS: u8 = 0x07;
const SNDC_QUALITYMODE: u8 = 0x0C;
const SNDC_WAVE2: u8 = 0x0D;

const WAVE_FORMAT_PCM: u16 = 1;
const RDPSND_VERSION: u16 = 8;
const MAX_IN_FLIGHT_BLOCKS: u8 = 16;
// 20 ms at 48 kHz stereo S16LE = 1920 i16 samples = 3840 bytes.
const CHUNK_SAMPLES: usize = 1920;
const CHUNK_BYTES: usize = CHUNK_SAMPLES * 2;
const PUMP_TICK: Duration = Duration::from_millis(10);

#[derive(Debug)]
struct PduBytes(Vec<u8>);

impl ironrdp_core::Encode for PduBytes {
    fn encode(&self, dst: &mut ironrdp_core::WriteCursor<'_>) -> ironrdp_core::EncodeResult<()> {
        ironrdp_core::ensure_size!(in: dst, size: self.0.len());
        dst.write_slice(&self.0);
        Ok(())
    }

    fn name(&self) -> &'static str {
        "RdpsndPdu"
    }

    fn size(&self) -> usize {
        self.0.len()
    }
}

impl SvcEncode for PduBytes {}

#[derive(Debug, Default)]
struct RdpsndState {
    negotiated_version: u16,
    format_no: Option<u16>,
    trained: bool,
    last_confirmed: u8,
    next_block_no: u8,
    has_sent_wave: bool,
}

impl RdpsndState {
    fn in_flight(&self) -> u8 {
        if !self.has_sent_wave {
            0
        } else {
            self.next_block_no.wrapping_sub(self.last_confirmed)
        }
    }
}

/// Static virtual channel processor for MS-RDPEA audio output (`rdpsnd\0\0`).
pub struct RdpsndServer {
    channels: ChannelSender,
    audio: AudioHub,
    state: Arc<Mutex<RdpsndState>>,
    stop: Arc<AtomicBool>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl std::fmt::Debug for RdpsndServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RdpsndServer")
            .field("state", &self.state)
            .finish()
    }
}

impl_as_any!(RdpsndServer);

impl Drop for RdpsndServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl RdpsndServer {
    pub fn new(channels: ChannelSender, audio: AudioHub) -> Self {
        Self {
            channels,
            audio,
            state: Arc::new(Mutex::new(RdpsndState::default())),
            stop: Arc::new(AtomicBool::new(false)),
            task: None,
        }
    }

    fn spawn_audio_pump(&mut self) {
        if self.task.is_some() {
            return;
        }
        let channels = self.channels.clone();
        let hub = self.audio.clone();
        let state = self.state.clone();
        let stop = self.stop.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let task = handle.spawn(async move {
                run_audio_pump(channels, hub, state, stop).await;
            });
            self.task = Some(task);
        }
    }
}

impl SvcProcessor for RdpsndServer {
    fn channel_name(&self) -> ChannelName {
        CHANNEL_NAME
    }

    fn start(&mut self) -> PduResult<Vec<SvcMessage>> {
        Ok(vec![SvcMessage::from(PduBytes(encode_server_formats()))])
    }

    fn process(&mut self, payload: &[u8]) -> PduResult<Vec<SvcMessage>> {
        if payload.len() < 4 {
            return Ok(Vec::new());
        }
        let msg_type = payload[0];
        let body_size = u16::from_le_bytes([payload[2], payload[3]]) as usize;
        let body = payload.get(4..4 + body_size).unwrap_or(&payload[4..]);

        match msg_type {
            SNDC_FORMATS => {
                let Some((client_version, format_no)) = parse_client_formats_pcm_48k_stereo(body) else {
                    debug!("rdpsnd: client offered no compatible 48kHz stereo S16LE format");
                    return Ok(Vec::new());
                };
                let negotiated = client_version.min(RDPSND_VERSION);
                {
                    let mut st = self.state.lock().unwrap();
                    st.negotiated_version = negotiated;
                    st.format_no = Some(format_no);
                }
                info!(
                    client_version,
                    negotiated_version = negotiated,
                    format_no,
                    "rdpsnd: negotiated 48kHz stereo PCM audio"
                );
                Ok(vec![SvcMessage::from(PduBytes(encode_server_training()))])
            }
            SNDC_TRAINING => {
                let start_pump = {
                    let mut st = self.state.lock().unwrap();
                    st.trained = st.format_no.is_some();
                    st.trained
                };
                if start_pump {
                    self.spawn_audio_pump();
                }
                Ok(Vec::new())
            }
            SNDC_WAVECONFIRM => {
                if body.len() >= 4 {
                    let confirmed = body[2];
                    let mut st = self.state.lock().unwrap();
                    st.last_confirmed = confirmed;
                }
                Ok(Vec::new())
            }
            SNDC_QUALITYMODE => {
                debug!("rdpsnd: received client quality mode");
                Ok(Vec::new())
            }
            other => {
                debug!(msg_type = other, len = payload.len(), "rdpsnd: ignoring unknown PDU");
                Ok(Vec::new())
            }
        }
    }
}

impl SvcServerProcessor for RdpsndServer {}

async fn run_audio_pump(
    channels: ChannelSender,
    hub: AudioHub,
    state: Arc<Mutex<RdpsndState>>,
    stop: Arc<AtomicBool>,
) {
    let mut sub = hub.subscribe();
    let mut interval = tokio::time::interval(PUMP_TICK);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut pending = Vec::<u8>::with_capacity(CHUNK_BYTES * 2);
    let mut quiet_ticks = 0u8;
    let epoch = Instant::now();

    while !stop.load(Ordering::Acquire) {
        interval.tick().await;
        if stop.load(Ordering::Acquire) {
            break;
        }
        let read = sub.try_read_bytes(CHUNK_SAMPLES * 2, &mut pending);
        if read == 0 {
            quiet_ticks = quiet_ticks.saturating_add(1);
        } else {
            quiet_ticks = 0;
        }

        while pending.len() >= CHUNK_BYTES || (!pending.is_empty() && quiet_ticks >= 1) {
            let take = pending.len().min(CHUNK_BYTES);
            let take = (take / 4) * 4;
            if take == 0 {
                pending.clear();
                break;
            }
            let (version, format_no, block_no, can_send) = {
                let mut st = state.lock().unwrap();
                let Some(fmt) = st.format_no else {
                    break;
                };
                if !st.trained || st.in_flight() >= MAX_IN_FLIGHT_BLOCKS {
                    (st.negotiated_version, fmt, 0, false)
                } else {
                    st.next_block_no = st.next_block_no.wrapping_add(1);
                    st.has_sent_wave = true;
                    (st.negotiated_version, fmt, st.next_block_no, true)
                }
            };
            if !can_send {
                // Keep bounded latency if client stalls WAVECONFIRM.
                if pending.len() > CHUNK_BYTES * 4 {
                    let drop_n = pending.len() - CHUNK_BYTES * 2;
                    pending.drain(..drop_n);
                }
                break;
            }

            let pcm: Vec<u8> = pending.drain(..take).collect();
            let ts_ms = epoch.elapsed().as_millis() as u32;
            let pdus = encode_wave_pdus(version, format_no, block_no, ts_ms, &pcm);
            if channels.send_svc(CHANNEL_NAME, pdus).is_err() {
                return;
            }
        }
    }
}

fn encode_server_formats() -> Vec<u8> {
    let mut pdu = Vec::with_capacity(42);
    pdu.push(SNDC_FORMATS);
    pdu.push(0);
    pdu.extend_from_slice(&(38u16).to_le_bytes()); // BodySize = 20 + 18
    pdu.extend_from_slice(&0u32.to_le_bytes()); // dwFlags
    pdu.extend_from_slice(&0u32.to_le_bytes()); // dwVolume
    pdu.extend_from_slice(&0u32.to_le_bytes()); // dwPitch
    pdu.extend_from_slice(&0u16.to_le_bytes()); // wDGramPort
    pdu.extend_from_slice(&1u16.to_le_bytes()); // wNumberOfFormats
    pdu.push(0); // cLastBlockConfirmed
    pdu.extend_from_slice(&RDPSND_VERSION.to_le_bytes()); // wVersion
    pdu.push(0); // bPad
    // AUDIO_FORMAT: PCM, 48 kHz, 2 ch, 16-bit
    pdu.extend_from_slice(&WAVE_FORMAT_PCM.to_le_bytes());
    pdu.extend_from_slice(&AUDIO_CHANNELS.to_le_bytes());
    pdu.extend_from_slice(&AUDIO_SAMPLE_RATE.to_le_bytes());
    pdu.extend_from_slice(&(AUDIO_SAMPLE_RATE * 4).to_le_bytes());
    pdu.extend_from_slice(&4u16.to_le_bytes());
    pdu.extend_from_slice(&16u16.to_le_bytes());
    pdu.extend_from_slice(&0u16.to_le_bytes()); // cbSize
    pdu
}

fn encode_server_training() -> Vec<u8> {
    let mut pdu = Vec::with_capacity(8);
    pdu.push(SNDC_TRAINING);
    pdu.push(0);
    pdu.extend_from_slice(&4u16.to_le_bytes());
    pdu.extend_from_slice(&0u16.to_le_bytes()); // wTimeStamp
    pdu.extend_from_slice(&0u16.to_le_bytes()); // wPackSize
    pdu
}

fn parse_client_formats_pcm_48k_stereo(body: &[u8]) -> Option<(u16, u16)> {
    if body.len() < 20 {
        return None;
    }
    let num_formats = u16::from_le_bytes([body[14], body[15]]);
    let version = u16::from_le_bytes([body[17], body[18]]);
    let mut pos = 20usize;
    for idx in 0..num_formats {
        if pos + 18 > body.len() {
            break;
        }
        let tag = u16::from_le_bytes([body[pos], body[pos + 1]]);
        let channels = u16::from_le_bytes([body[pos + 2], body[pos + 3]]);
        let sample_rate = u32::from_le_bytes([body[pos + 4], body[pos + 5], body[pos + 6], body[pos + 7]]);
        let bits = u16::from_le_bytes([body[pos + 14], body[pos + 15]]);
        let cb_size = u16::from_le_bytes([body[pos + 16], body[pos + 17]]) as usize;
        pos += 18;
        if pos + cb_size > body.len() {
            break;
        }
        pos += cb_size;
        if tag == WAVE_FORMAT_PCM
            && channels == AUDIO_CHANNELS
            && sample_rate == AUDIO_SAMPLE_RATE
            && bits == 16
        {
            return Some((version, idx));
        }
    }
    None
}

fn encode_wave_pdus(
    version: u16,
    format_no: u16,
    block_no: u8,
    timestamp_ms: u32,
    pcm: &[u8],
) -> Vec<SvcMessage> {
    let ts16 = timestamp_ms as u16;
    if version >= 8 {
        let mut pdu = Vec::with_capacity(16 + pcm.len());
        pdu.push(SNDC_WAVE2);
        pdu.push(0);
        pdu.extend_from_slice(&((12 + pcm.len()) as u16).to_le_bytes());
        pdu.extend_from_slice(&ts16.to_le_bytes());
        pdu.extend_from_slice(&format_no.to_le_bytes());
        pdu.push(block_no);
        pdu.extend_from_slice(&[0u8; 3]);
        pdu.extend_from_slice(&timestamp_ms.to_le_bytes());
        pdu.extend_from_slice(pcm);
        vec![SvcMessage::from(PduBytes(pdu))]
    } else {
        // Legacy SNDC_WAVE (< v8): WaveInfo carries first 4 PCM bytes; second PDU carries rest after 4-byte pad.
        let mut info = Vec::with_capacity(16);
        info.push(SNDC_WAVE);
        info.push(0);
        info.extend_from_slice(&((8 + pcm.len()) as u16).to_le_bytes());
        info.extend_from_slice(&ts16.to_le_bytes());
        info.extend_from_slice(&format_no.to_le_bytes());
        info.push(block_no);
        info.extend_from_slice(&[0u8; 3]);
        let split = pcm.len().min(4);
        info.extend_from_slice(&pcm[..split]);
        info.resize(16, 0);

        let mut data = Vec::with_capacity(4 + pcm.len().saturating_sub(4));
        data.extend_from_slice(&[0u8; 4]);
        data.extend_from_slice(&pcm[split..]);
        vec![SvcMessage::from(PduBytes(info)), SvcMessage::from(PduBytes(data))]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_formats_and_training_wire_encoding() {
        let fmt = encode_server_formats();
        assert_eq!(fmt.len(), 42);
        assert_eq!(fmt[0], SNDC_FORMATS);
        assert_eq!(u16::from_le_bytes([fmt[2], fmt[3]]), 38);
        assert_eq!(u16::from_le_bytes([fmt[18], fmt[19]]), 1);
        assert_eq!(u16::from_le_bytes([fmt[21], fmt[22]]), RDPSND_VERSION);
        assert_eq!(u16::from_le_bytes([fmt[24], fmt[25]]), WAVE_FORMAT_PCM);
        assert_eq!(u16::from_le_bytes([fmt[26], fmt[27]]), 2);
        assert_eq!(u32::from_le_bytes([fmt[28], fmt[29], fmt[30], fmt[31]]), 48_000);
        assert_eq!(u16::from_le_bytes([fmt[38], fmt[39]]), 16);

        let tr = encode_server_training();
        assert_eq!(tr, [SNDC_TRAINING, 0, 4, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn client_formats_selects_matching_index_with_cbsize_and_version() {
        let mut body = vec![0u8; 20];
        // wNumberOfFormats = 2, wVersion = 8
        body[14..16].copy_from_slice(&2u16.to_le_bytes());
        body[17..19].copy_from_slice(&8u16.to_le_bytes());
        // Format 0: Opus / unknown tag=0x0007 with cbSize=4 extra bytes
        body.extend_from_slice(&7u16.to_le_bytes());
        body.extend_from_slice(&2u16.to_le_bytes());
        body.extend_from_slice(&48_000u32.to_le_bytes());
        body.extend_from_slice(&96_000u32.to_le_bytes());
        body.extend_from_slice(&4u16.to_le_bytes());
        body.extend_from_slice(&16u16.to_le_bytes());
        body.extend_from_slice(&4u16.to_le_bytes());
        body.extend_from_slice(&[0xaa; 4]);
        // Format 1: PCM 48kHz stereo 16-bit, cbSize=0
        body.extend_from_slice(&WAVE_FORMAT_PCM.to_le_bytes());
        body.extend_from_slice(&2u16.to_le_bytes());
        body.extend_from_slice(&48_000u32.to_le_bytes());
        body.extend_from_slice(&192_000u32.to_le_bytes());
        body.extend_from_slice(&4u16.to_le_bytes());
        body.extend_from_slice(&16u16.to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());

        assert_eq!(parse_client_formats_pcm_48k_stereo(&body), Some((8, 1)));
    }

    #[test]
    fn wave2_and_legacy_wave_pdu_encoding_and_flow_control() {
        let pcm = [1u8, 2, 3, 4, 5, 6, 7, 8];
        let v8 = encode_wave_pdus(8, 3, 42, 0x1122_3344, &pcm);
        assert_eq!(v8.len(), 1);
        let raw8 = v8[0].encode_unframed_pdu().unwrap();
        assert_eq!(raw8[0], SNDC_WAVE2);
        assert_eq!(u16::from_le_bytes([raw8[2], raw8[3]]), 12 + 8);
        assert_eq!(u16::from_le_bytes([raw8[4], raw8[5]]), 0x3344);
        assert_eq!(u16::from_le_bytes([raw8[6], raw8[7]]), 3);
        assert_eq!(raw8[8], 42);
        assert_eq!(u32::from_le_bytes([raw8[12], raw8[13], raw8[14], raw8[15]]), 0x1122_3344);
        assert_eq!(&raw8[16..], &pcm);

        let v6 = encode_wave_pdus(6, 1, 7, 0x0000_0055, &pcm);
        assert_eq!(v6.len(), 2);
        let p0 = v6[0].encode_unframed_pdu().unwrap();
        let p1 = v6[1].encode_unframed_pdu().unwrap();
        assert_eq!(p0[0], SNDC_WAVE);
        assert_eq!(u16::from_le_bytes([p0[2], p0[3]]), 8 + 8);
        assert_eq!(p0[8], 7);
        assert_eq!(&p0[12..16], &[1, 2, 3, 4]);
        assert_eq!(&p1, &[0, 0, 0, 0, 5, 6, 7, 8]);

        let mut st = RdpsndState::default();
        assert_eq!(st.in_flight(), 0);
        st.has_sent_wave = true;
        st.next_block_no = 5;
        st.last_confirmed = 2;
        assert_eq!(st.in_flight(), 3);
        st.next_block_no = 2;
        st.last_confirmed = 250;
        assert_eq!(st.in_flight(), 8);
    }
}
