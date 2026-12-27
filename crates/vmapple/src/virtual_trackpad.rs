//! Experimental macOS Virtual Trackpad using AppleVirtualPlatformHIDBridge.
//! The guest owns the HID service. Only typed gestures cross the host socket.
use anyhow::{Context, Result};
use base::{EventToken, RawDescriptor, WaitContext, WorkerThread};
use devices::virtio::{DeviceType, Interrupt, Queue, VirtioDevice};
use std::{
    collections::BTreeMap,
    io::{ErrorKind, Read, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
};
use vm_memory::GuestMemory;
use vvv_bridge_proto::mac_gesture::MacGesture;

fn attach() -> Vec<u8> {
    // Service zero, attach, vendor/product, primary usage page and usage.
    let mut out = vec![0, 1];
    out.extend(0x05acu16.to_le_bytes());
    out.extend(0x8106u16.to_le_bytes());
    out.extend(1u32.to_le_bytes());
    out.extend(2u32.to_le_bytes());
    out.extend_from_slice(br#"<dict>
<key>Manufacturer</key><string>Apple Inc.</string>
<key>Product</key><string>Virtual Trackpad</string>
<key>HIDScrollResolution</key><integer>26214400</integer>
<key>HIDSupportsScrollAcceleration</key><false/>
<key>DeviceUsagePairs</key><array>
<dict><key>DeviceUsagePage</key><integer>1</integer><key>DeviceUsage</key><integer>2</integer></dict>
<dict><key>DeviceUsagePage</key><integer>1</integer><key>DeviceUsage</key><integer>1</integer></dict>
</array></dict>"#);
    out.push(0);
    out
}

fn record(out: &mut Vec<u8>, kind: u32, phase: u8, child: bool, xyz: [i32; 3]) {
    let depth = u32::from(child);
    let options = (u32::from(phase) << 24) | (depth << 16);
    for n in [28, kind, options, depth] {
        out.extend(n.to_le_bytes());
    }
    for n in xyz {
        out.extend(n.to_le_bytes());
    }
}

fn encode(event: MacGesture) -> Vec<u8> {
    // Service zero, dispatch, then an IOHID event header and flattened records.
    let mut out = Vec::with_capacity(86);
    out.extend([0, 2]);
    out.extend([0; 24]);
    out.extend(
        if matches!(event, MacGesture::Scroll { .. }) {
            2u32
        } else {
            1u32
        }
        .to_le_bytes(),
    );
    let scalar = |n: f64| (n * 65536.).round() as i32;
    match event {
        MacGesture::Scroll {
            phase,
            momentum,
            x,
            y,
        } => {
            // HID uses a phase bitfield. Core Graphics momentum is an enum.
            let phase = phase
                | match momentum {
                    1 => 0x20,
                    2 => 0x10,
                    3 => 0x40,
                    _ => 0,
                };
            // Recover device motion from the viewer's natural scroll points.
            // Truncate the accelerated child toward zero. Rounding a tenth of
            // a line up can turn a one-point drag into two points in AppKit.
            let units = |v: i32, divisor: i64| {
                (-i64::from(v) * 65536 / divisor).clamp(i32::MIN as i64, i32::MAX as i64) as i32
            };
            record(&mut out, 6, phase, false, [units(x, 1), units(y, 1), 0]);
            record(&mut out, 6, phase, true, [units(x, 10), units(y, 10), 0]);
        }
        MacGesture::Magnify { phase, delta } => {
            record(&mut out, 7, phase, false, [0, 0, scalar(delta)])
        }
        MacGesture::Rotate { phase, degrees } => record(
            &mut out,
            5,
            phase,
            false,
            [0, 0, scalar(degrees.to_radians())],
        ),
    }
    out
}

#[derive(EventToken)]
enum Token {
    Cmd,
    Rx,
    Input,
    Kill,
}

pub struct Device {
    socket: PathBuf,
    worker: Option<WorkerThread<()>>,
}
impl Device {
    pub fn new(socket: PathBuf) -> Self {
        Self {
            socket,
            worker: None,
        }
    }
}

// Hold one packet until Darwin supplies a buffer. The stream provides the
// remaining backpressure. Never schedule a gap or synthesize a motion sample.
fn run(mut rx: Queue, mut cmd: Queue, socket: PathBuf, kill: &base::Event) -> Result<()> {
    let wait = WaitContext::build_with(&[
        (rx.event(), Token::Rx),
        (cmd.event(), Token::Cmd),
        (kill, Token::Kill),
    ])?;
    let mut stream: Option<UnixStream> = None;
    let mut reading = false;
    let mut bytes = [0; MacGesture::SIZE];
    let mut offset = 0;
    let mut pending = Some(attach());
    loop {
        while let Some(msg) = pending.as_ref()
            && let Some(mut d) = rx.pop()
        {
            // A short descriptor cannot carry part of an HID event. Return
            // it unused and keep the complete record for the next buffer.
            if d.writer.available_bytes() >= msg.len() {
                d.writer.write_all(msg)?;
                pending = None;
            }
            rx.add_used(d);
            rx.trigger_interrupt();
        }
        if let Some(input) = stream.as_ref() {
            if !reading && pending.is_none() {
                wait.add(input, Token::Input)?;
                reading = true;
            } else if reading && pending.is_some() {
                wait.delete(input)?;
                reading = false;
            }
        }
        for event in wait.wait()? {
            match event.token {
                Token::Kill => return Ok(()),
                Token::Rx => {
                    rx.event().wait()?;
                }
                Token::Cmd => {
                    cmd.event().wait()?;
                    while let Some(d) = cmd.pop() {
                        // The built-in service sets device properties on open.
                        // Acknowledge the command before exposing the capability.
                        cmd.add_used(d);
                        cmd.trigger_interrupt();
                        if stream.is_none() {
                            let input = UnixStream::connect(&socket)?;
                            input.set_nonblocking(true)?;
                            stream = Some(input);
                            eprintln!("virtual trackpad: guest HID service ready");
                        }
                    }
                }
                Token::Input => {
                    let Some(input) = stream.as_mut() else {
                        continue;
                    };
                    match input.read(&mut bytes[offset..]) {
                        Ok(0) => return Ok(()),
                        Ok(n) => {
                            offset += n;
                            if offset == bytes.len() {
                                if let Some(event) = MacGesture::decode(&bytes) {
                                    pending = Some(encode(event));
                                }
                                offset = 0;
                            }
                        }
                        Err(e)
                            if matches!(
                                e.kind(),
                                ErrorKind::Interrupted | ErrorKind::WouldBlock
                            ) => {}
                        Err(e) => return Err(e.into()),
                    }
                }
            }
        }
    }
}
impl VirtioDevice for Device {
    fn debug_label(&self) -> String {
        "virtual-trackpad".into()
    }
    fn keep_rds(&self) -> Vec<RawDescriptor> {
        Vec::new()
    }
    fn device_type(&self) -> DeviceType {
        DeviceType::Input
    }
    fn queue_max_sizes(&self) -> &[u16] {
        &[16, 16]
    }
    fn features(&self) -> u64 {
        1 << 32
    }
    fn activate(
        &mut self,
        _: GuestMemory,
        _: Interrupt,
        mut qs: BTreeMap<usize, Queue>,
    ) -> Result<()> {
        let rx = qs.remove(&0).context("event queue")?;
        let cmd = qs.remove(&1).context("command queue")?;
        let socket = self.socket.clone();
        self.worker = Some(WorkerThread::start(self.debug_label(), move |kill| {
            if let Err(e) = run(rx, cmd, socket, &kill) {
                eprintln!("virtual trackpad: {e:#}");
            }
        }));
        Ok(())
    }
    fn reset(&mut self) -> Result<()> {
        if let Some(w) = self.worker.take() {
            w.stop();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn precise_motion_and_distinct_momentum_boundaries() {
        for (phase, momentum, expected) in [
            (128, 0, 128),
            (1, 0, 1),
            (2, 0, 2),
            (4, 0, 4),
            (8, 0, 8),
            (0, 1, 32),
            (0, 2, 16),
            (0, 3, 64),
        ] {
            let msg = encode(MacGesture::Scroll {
                phase,
                momentum,
                x: 1,
                y: -1,
            });
            assert_eq!(msg.len(), 86);
            assert_eq!(&msg[..2], &[0, 2]);
            assert_eq!(msg[26], 2);
            assert_eq!(msg[41], expected);
            assert_eq!(msg[69], expected);
            assert_eq!(msg[68], 1);
            assert_eq!(msg[70], 1);
            assert_eq!(msg[74..78], (-6553i32).to_le_bytes());
            assert_eq!(msg[78..82], 6553i32.to_le_bytes());
        }
    }
    #[test]
    fn incremental_transforms_use_z_and_radians() {
        for (ev, kind, z) in [
            (
                MacGesture::Magnify {
                    phase: 4,
                    delta: -0.125,
                },
                7,
                -8192i32,
            ),
            (
                MacGesture::Rotate {
                    phase: 4,
                    degrees: 90.0,
                },
                5,
                102944,
            ),
        ] {
            let msg = encode(ev);
            assert_eq!(msg.len(), 58);
            assert_eq!(msg[34], kind);
            assert_eq!(msg[41], 4);
            assert_eq!(msg[54..], z.to_le_bytes());
        }
    }
}
