// Transport layer for communicating with the Faderpunk.
//
// Since firmware v1.11 the device is a pure USB-MIDI device; the config
// protocol runs as SysEx on its second virtual MIDI cable ("Faderpunk Config").
//
// Wire format (see faderpunk/libfp/src/sysex.rs):
//   F0 7D 46 50 01 <7-bit packed: [2-byte BE payload length][postcard payload]> F7

use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use midir::{Ignore, MidiInput, MidiInputConnection, MidiOutput, MidiOutputConnection};

use crate::protocol::{ConfigMsgIn, ConfigMsgOut};

const SYSEX_START: u8 = 0xF0;
const SYSEX_EOX: u8 = 0xF7;
const SYSEX_HEADER: [u8; 4] = [0x7D, 0x46, 0x50, 0x01];
const PROBE_TIMEOUT: Duration = Duration::from_millis(300);
const RECV_TIMEOUT: Duration = Duration::from_secs(3);

/// Represents a connected Faderpunk device.
pub struct FaderpunkDevice {
    out: std::cell::RefCell<MidiOutputConnection>,
    _input: MidiInputConnection<()>,
    rx: Receiver<Vec<u8>>,
}

/// Every 7 bytes become 8: a leading byte holding their high bits, then the low 7 bits of each.
fn pack_7bit(src: &[u8]) -> Vec<u8> {
    let mut dst = Vec::with_capacity(src.len() + src.len().div_ceil(7));
    for group in src.chunks(7) {
        let msb = group.iter().enumerate().fold(0, |m, (i, b)| m | (b >> 7) << i);
        dst.push(msb);
        dst.extend(group.iter().map(|b| b & 0x7F));
    }
    dst
}

fn unpack_7bit(src: &[u8]) -> Result<Vec<u8>> {
    let mut dst = Vec::with_capacity(src.len());
    for group in src.chunks(8) {
        if group.len() < 2 || group.iter().any(|b| b & 0x80 != 0) {
            bail!("Corrupted SysEx payload");
        }
        dst.extend(group[1..].iter().enumerate().map(|(i, b)| b | ((group[0] >> i) & 1) << 7));
    }
    Ok(dst)
}

fn encode_frame(msg: &ConfigMsgIn) -> Result<Vec<u8>> {
    let payload = postcard::to_allocvec(msg).context("Failed to serialize message")?;
    let mut plain = vec![(payload.len() >> 8) as u8, payload.len() as u8];
    plain.extend_from_slice(&payload);

    let mut frame = vec![SYSEX_START];
    frame.extend_from_slice(&SYSEX_HEADER);
    frame.extend(pack_7bit(&plain));
    frame.push(SYSEX_EOX);
    Ok(frame)
}

/// Returns the postcard payload of a config frame, or None if the message isn't one.
fn decode_frame(frame: &[u8]) -> Option<Result<Vec<u8>>> {
    let packed = frame
        .strip_prefix(&[SYSEX_START])?
        .strip_prefix(&SYSEX_HEADER)?
        .strip_suffix(&[SYSEX_EOX])?;
    Some(unpack_7bit(packed).and_then(|plain| {
        let len = plain.get(..2).map(|l| (l[0] as usize) << 8 | l[1] as usize);
        match len.and_then(|len| plain.get(2..2 + len)) {
            Some(payload) => Ok(payload.to_vec()),
            None => bail!("Corrupted message (length prefix exceeds frame)"),
        }
    }))
}

impl FaderpunkDevice {
    /// Find and connect to a Faderpunk device.
    ///
    /// The config cable is whichever Faderpunk port pair answers GetVersion;
    /// names only decide the order we try them in (same as the configurator).
    pub fn open() -> Result<Self> {
        let is_fp = |name: &str| name.to_lowercase().contains("faderpunk");
        let rank = |name: &str| !name.to_lowercase().contains("config"); // config ports first

        let lister_out = MidiOutput::new("faderpunk-cli")?;
        let lister_in = MidiInput::new("faderpunk-cli")?;
        let mut outs: Vec<String> =
            lister_out.ports().iter().filter_map(|p| lister_out.port_name(p).ok()).filter(|n| is_fp(n)).collect();
        let mut ins: Vec<String> =
            lister_in.ports().iter().filter_map(|p| lister_in.port_name(p).ok()).filter(|n| is_fp(n)).collect();
        if outs.is_empty() || ins.is_empty() {
            bail!("Faderpunk not found — is it connected via USB?");
        }
        outs.sort_by_key(|n| rank(n));
        ins.sort_by_key(|n| rank(n));

        for out_name in &outs {
            for in_name in &ins {
                if let Ok(dev) = Self::connect(out_name, in_name) {
                    dev.out.borrow_mut().send(&encode_frame(&ConfigMsgIn::GetVersion)?)?;
                    if matches!(dev.receive_timeout(PROBE_TIMEOUT), Ok(ConfigMsgOut::Version { .. })) {
                        return Ok(dev);
                    }
                }
            }
        }
        bail!(
            "Faderpunk found, but no MIDI port answered the config protocol (ports: {}).\n\
             Firmware older than v1.11 is not supported. On macOS, a stale port list after a \
             firmware update is fixed by unplugging the device, deleting it in Audio MIDI Setup \
             (MIDI Studio), and plugging it back in.",
            outs.join(", ")
        )
    }

    fn connect(out_name: &str, in_name: &str) -> Result<Self> {
        let midi_out = MidiOutput::new("faderpunk-cli")?;
        let port = midi_out.ports().into_iter().find(|p| midi_out.port_name(p).as_deref() == Ok(out_name));
        let out = midi_out
            .connect(&port.context("MIDI output port disappeared")?, "faderpunk-cli-out")
            .map_err(|e| anyhow::anyhow!("Failed to open MIDI output: {e}"))?;

        let mut midi_in = MidiInput::new("faderpunk-cli")?;
        midi_in.ignore(Ignore::None); // we need SysEx
        let port = midi_in.ports().into_iter().find(|p| midi_in.port_name(p).as_deref() == Ok(in_name));
        let (tx, rx) = channel();
        let input = midi_in
            .connect(
                &port.context("MIDI input port disappeared")?,
                "faderpunk-cli-in",
                move |_, data, _| {
                    let _ = tx.send(data.to_vec());
                },
                (),
            )
            .map_err(|e| anyhow::anyhow!("Failed to open MIDI input: {e}"))?;

        Ok(FaderpunkDevice { out: out.into(), _input: input, rx })
    }

    fn receive_timeout(&self, timeout: Duration) -> Result<ConfigMsgOut> {
        loop {
            let frame = self.rx.recv_timeout(timeout).context("Timed out waiting for device response")?;
            // Anything that isn't a config frame (clock, notes, other SysEx) is skipped.
            if let Some(payload) = decode_frame(&frame) {
                return postcard::from_bytes(&payload?).context("Failed to deserialize device response");
            }
        }
    }

    /// Send a message to the device.
    pub async fn send(&self, msg: &ConfigMsgIn) -> Result<()> {
        self.out.borrow_mut().send(&encode_frame(msg)?).context("Failed to send MIDI SysEx")
    }

    /// Receive a single message from the device.
    pub async fn receive(&mut self) -> Result<ConfigMsgOut> {
        self.receive_timeout(RECV_TIMEOUT)
    }

    /// Send a message and receive the response.
    pub async fn send_receive(&mut self, msg: &ConfigMsgIn) -> Result<ConfigMsgOut> {
        self.send(msg).await?;
        self.receive().await
    }

    /// Send a message that triggers a batch response, collect all messages.
    pub async fn send_receive_batch(&mut self, msg: &ConfigMsgIn) -> Result<Vec<ConfigMsgOut>> {
        self.send(msg).await?;

        // First response should be BatchMsgStart(count)
        let start = self.receive().await?;
        let count = match start {
            ConfigMsgOut::BatchMsgStart(n) => n,
            other => bail!("Expected BatchMsgStart, got: {:?}", other),
        };

        let mut results = Vec::with_capacity(count);
        for _ in 0..count {
            results.push(self.receive().await?);
        }

        // Expect BatchMsgEnd
        let end = self.receive().await?;
        if !matches!(end, ConfigMsgOut::BatchMsgEnd) {
            bail!("Expected BatchMsgEnd, got: {:?}", end);
        }

        Ok(results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_matches_firmware_wire_format() {
        // GetVersion is variant 10: plain = [0, 1, 10], packed = [msbs=0, 0, 1, 10]
        let frame = encode_frame(&ConfigMsgIn::GetVersion).unwrap();
        assert_eq!(frame, [0xF0, 0x7D, 0x46, 0x50, 0x01, 0x00, 0x00, 0x01, 0x0A, 0xF7]);
        assert_eq!(decode_frame(&frame).unwrap().unwrap(), [10]);
        assert!(decode_frame(&[0xF0, 0x7E, 0x00, 0xF7]).is_none()); // foreign SysEx
    }

    #[test]
    fn pack_7bit_round_trips_high_bits() {
        let data: Vec<u8> = (0..=255).collect();
        let packed = pack_7bit(&data);
        assert!(packed.iter().all(|b| b & 0x80 == 0));
        assert_eq!(unpack_7bit(&packed).unwrap(), data);
    }
}
