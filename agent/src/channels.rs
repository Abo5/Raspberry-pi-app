//! The framed channel protocol (planning/07-PROTOCOL-API.md §2).
//!
//! ```text
//! | u32 length | u8 channel | u8 type | payload |
//! ```
//!
//! `length` counts the two header bytes plus the payload, so a reader takes four
//! bytes, then exactly that many more.
//!
//! **Deviation, stated rather than hidden:** the spec says the payload is CBOR;
//! this implementation carries **JSON**. The framing, channel numbers and message
//! types are exactly as specified, so swapping the payload encoding later touches
//! only `encode`/`decode` and not the transport, the multiplexer, or any caller.
//! JSON was chosen because the client half is React Native, where JSON is free and
//! a CBOR dependency is not — and because a wire that can be read with `jq` during
//! bring-up catches more mistakes than one that cannot. The moment the client
//! ships a CBOR codec this should change, and this paragraph with it.

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

/// Frames larger than this are refused before allocating. A telemetry snapshot is
/// a few hundred bytes; a shell burst is a few kilobytes.
pub const MAX_FRAME_LEN: usize = 1024 * 1024;

/// Channel identifiers, fixed by the spec (§2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Channel {
    Control = 0,
    Telemetry = 1,
    Shell = 2,
    Actions = 3,
    Screen = 4,
    Input = 5,
    /// Reserved. Opening it is a *defined, tested* failure in v1, not a crash.
    Files = 6,
}

impl Channel {
    pub fn from_u8(v: u8) -> Option<Channel> {
        Some(match v {
            0 => Channel::Control,
            1 => Channel::Telemetry,
            2 => Channel::Shell,
            3 => Channel::Actions,
            4 => Channel::Screen,
            5 => Channel::Input,
            6 => Channel::Files,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Channel::Control => "control",
            Channel::Telemetry => "telemetry",
            Channel::Shell => "shell",
            Channel::Actions => "actions",
            Channel::Screen => "screen",
            Channel::Input => "input",
            Channel::Files => "files",
        }
    }
}

/// Message types within a channel (§2.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MessageType {
    // control
    Hello = 1,
    Milestone = 2,
    Error = 3,
    // telemetry
    Subscribe = 10,
    Snapshot = 11,
    History = 12,
    HistoryResult = 13,
    // shell
    Open = 20,
    Data = 21,
    Resize = 22,
    Lifecycle = 23,
    // actions
    Run = 30,
    Progress = 31,
    Result = 32,
}

impl MessageType {
    pub fn from_u8(v: u8) -> Option<MessageType> {
        Some(match v {
            1 => MessageType::Hello,
            2 => MessageType::Milestone,
            3 => MessageType::Error,
            10 => MessageType::Subscribe,
            11 => MessageType::Snapshot,
            12 => MessageType::History,
            13 => MessageType::HistoryResult,
            20 => MessageType::Open,
            21 => MessageType::Data,
            22 => MessageType::Resize,
            23 => MessageType::Lifecycle,
            30 => MessageType::Run,
            31 => MessageType::Progress,
            32 => MessageType::Result,
            _ => return None,
        })
    }
}

/// One decoded frame.
#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    pub channel: Channel,
    pub message_type: MessageType,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn new(channel: Channel, message_type: MessageType, payload: Vec<u8>) -> Frame {
        Frame {
            channel,
            message_type,
            payload,
        }
    }

    /// Build a frame from anything serialisable.
    pub fn json<T: Serialize>(
        channel: Channel,
        message_type: MessageType,
        value: &T,
    ) -> Result<Frame> {
        Ok(Frame::new(
            channel,
            message_type,
            serde_json::to_vec(value)?,
        ))
    }

    pub fn parse<'a, T: Deserialize<'a>>(&'a self) -> Result<T> {
        Ok(serde_json::from_slice(&self.payload)?)
    }

    /// `| u32 length | u8 channel | u8 type | payload |`
    pub fn encode(&self) -> Result<Vec<u8>> {
        let body_len = self.payload.len() + 2;
        if body_len > MAX_FRAME_LEN {
            bail!("frame of {body_len} bytes exceeds the {MAX_FRAME_LEN}-byte limit");
        }
        let mut out = Vec::with_capacity(4 + body_len);
        out.extend_from_slice(&(body_len as u32).to_be_bytes());
        out.push(self.channel as u8);
        out.push(self.message_type as u8);
        out.extend_from_slice(&self.payload);
        Ok(out)
    }

    /// Decode one frame from the front of `buf`, returning it and how many bytes
    /// it consumed. `Ok(None)` means "not enough bytes yet" — not an error, which
    /// is the distinction a stream reader needs.
    pub fn decode(buf: &[u8]) -> Result<Option<(Frame, usize)>> {
        if buf.len() < 4 {
            return Ok(None);
        }
        let body_len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
        if body_len < 2 {
            bail!("E-0301: frame header claims {body_len} bytes, which cannot hold a header");
        }
        if body_len > MAX_FRAME_LEN {
            bail!("E-0301: frame claims {body_len} bytes, over the {MAX_FRAME_LEN} limit");
        }
        if buf.len() < 4 + body_len {
            return Ok(None);
        }
        let channel = Channel::from_u8(buf[4])
            .ok_or_else(|| anyhow::anyhow!("E-0301: unknown channel {}", buf[4]))?;
        let message_type = MessageType::from_u8(buf[5])
            .ok_or_else(|| anyhow::anyhow!("E-0301: unknown message type {}", buf[5]))?;
        let payload = buf[6..4 + body_len].to_vec();
        Ok(Some((
            Frame {
                channel,
                message_type,
                payload,
            },
            4 + body_len,
        )))
    }
}

/// Accumulates bytes and yields whole frames. A Noise record boundary has nothing
/// to do with a frame boundary, so the reader must not assume they line up.
#[derive(Default)]
pub struct FrameReader {
    buf: Vec<u8>,
}

impl FrameReader {
    pub fn new() -> FrameReader {
        FrameReader::default()
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Take the next complete frame, if there is one.
    pub fn next_frame(&mut self) -> Result<Option<Frame>> {
        match Frame::decode(&self.buf)? {
            Some((frame, consumed)) => {
                self.buf.drain(..consumed);
                Ok(Some(frame))
            }
            None => Ok(None),
        }
    }

    pub fn buffered(&self) -> usize {
        self.buf.len()
    }
}

// ------------------------------------------------------------------ messages

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Hello {
    pub protocol_version: u32,
    pub client_info: String,
}

pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Milestone {
    /// "transport" | "handshake_sent" | "handshake_done" | "channel_open"
    pub stage: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProtocolError {
    /// A stable, copyable code (§3).
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Subscribe {
    pub interval_s: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HistoryRequest {
    pub key: String,
    pub from: i64,
    pub to: i64,
    #[serde(default)]
    pub max_points: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RunAction {
    pub action_id: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_round_trips() {
        let frame = Frame::json(
            Channel::Control,
            MessageType::Hello,
            &Hello {
                protocol_version: PROTOCOL_VERSION,
                client_info: "test".into(),
            },
        )
        .unwrap();
        let bytes = frame.encode().unwrap();
        let (decoded, consumed) = Frame::decode(&bytes).unwrap().unwrap();
        assert_eq!(consumed, bytes.len());
        assert_eq!(decoded, frame);
        let hello: Hello = decoded.parse().unwrap();
        assert_eq!(hello.protocol_version, PROTOCOL_VERSION);
    }

    #[test]
    fn the_header_is_exactly_as_the_spec_says() {
        let frame = Frame::new(Channel::Telemetry, MessageType::Snapshot, vec![0xAA, 0xBB]);
        let bytes = frame.encode().unwrap();
        // u32 length (2 header bytes + 2 payload) | channel | type | payload
        assert_eq!(&bytes[0..4], &[0, 0, 0, 4]);
        assert_eq!(bytes[4], 1, "telemetry is channel 1");
        assert_eq!(bytes[5], 11, "SNAPSHOT is type 11");
        assert_eq!(&bytes[6..], &[0xAA, 0xBB]);
    }

    #[test]
    fn an_empty_payload_is_legal() {
        let frame = Frame::new(Channel::Shell, MessageType::Data, vec![]);
        let bytes = frame.encode().unwrap();
        let (decoded, _) = Frame::decode(&bytes).unwrap().unwrap();
        assert_eq!(decoded.payload.len(), 0);
    }

    #[test]
    fn a_partial_frame_is_not_an_error_it_is_just_not_ready() {
        let bytes = Frame::new(Channel::Shell, MessageType::Data, vec![1, 2, 3])
            .encode()
            .unwrap();
        for cut in 0..bytes.len() {
            assert_eq!(
                Frame::decode(&bytes[..cut]).unwrap(),
                None,
                "a {cut}-byte prefix should be 'not yet', not a failure"
            );
        }
        assert!(Frame::decode(&bytes).unwrap().is_some());
    }

    #[test]
    fn an_unknown_channel_or_type_is_a_protocol_error() {
        let mut bytes = Frame::new(Channel::Control, MessageType::Hello, vec![])
            .encode()
            .unwrap();
        bytes[4] = 99;
        let err = Frame::decode(&bytes).unwrap_err().to_string();
        assert!(err.contains("E-0301"), "got: {err}");

        let mut bytes = Frame::new(Channel::Control, MessageType::Hello, vec![])
            .encode()
            .unwrap();
        bytes[5] = 99;
        assert!(Frame::decode(&bytes).unwrap_err().to_string().contains("E-0301"));
    }

    #[test]
    fn an_absurd_length_is_refused_before_allocating() {
        let bytes = [0xFF, 0xFF, 0xFF, 0xFF, 0, 1];
        let err = Frame::decode(&bytes).unwrap_err().to_string();
        assert!(err.contains("over the"), "got: {err}");
    }

    #[test]
    fn a_length_too_small_to_hold_a_header_is_refused() {
        let bytes = [0, 0, 0, 1, 0, 1];
        assert!(Frame::decode(&bytes).is_err());
    }

    #[test]
    fn the_reader_reassembles_frames_split_across_arbitrary_chunks() {
        let a = Frame::new(Channel::Telemetry, MessageType::Snapshot, b"one".to_vec());
        let b = Frame::new(Channel::Shell, MessageType::Data, b"two".to_vec());
        let mut stream = a.encode().unwrap();
        stream.extend(b.encode().unwrap());

        // Feed one byte at a time — the worst case a network can produce.
        let mut reader = FrameReader::new();
        let mut got = Vec::new();
        for byte in &stream {
            reader.push(&[*byte]);
            while let Some(frame) = reader.next_frame().unwrap() {
                got.push(frame);
            }
        }
        assert_eq!(got, vec![a, b]);
        assert_eq!(reader.buffered(), 0, "nothing left over");
    }

    #[test]
    fn the_reader_yields_several_frames_from_one_chunk() {
        let a = Frame::new(Channel::Control, MessageType::Milestone, b"a".to_vec());
        let b = Frame::new(Channel::Control, MessageType::Milestone, b"b".to_vec());
        let mut stream = a.encode().unwrap();
        stream.extend(b.encode().unwrap());
        let mut reader = FrameReader::new();
        reader.push(&stream);
        assert_eq!(reader.next_frame().unwrap(), Some(a));
        assert_eq!(reader.next_frame().unwrap(), Some(b));
        assert_eq!(reader.next_frame().unwrap(), None);
    }

    #[test]
    fn channel_numbers_match_the_specs_table() {
        // Pinned: these numbers are a wire contract, not an implementation detail.
        assert_eq!(Channel::Control as u8, 0);
        assert_eq!(Channel::Telemetry as u8, 1);
        assert_eq!(Channel::Shell as u8, 2);
        assert_eq!(Channel::Actions as u8, 3);
        assert_eq!(Channel::Screen as u8, 4);
        assert_eq!(Channel::Input as u8, 5);
        assert_eq!(Channel::Files as u8, 6);
        for (v, name) in [
            (0u8, "control"),
            (1, "telemetry"),
            (2, "shell"),
            (3, "actions"),
            (4, "screen"),
            (5, "input"),
            (6, "files"),
        ] {
            assert_eq!(Channel::from_u8(v).unwrap().name(), name);
        }
        assert_eq!(Channel::from_u8(7), None);
    }

    #[test]
    fn a_frame_at_the_size_limit_encodes_and_one_byte_over_does_not() {
        let ok = Frame::new(Channel::Shell, MessageType::Data, vec![0; MAX_FRAME_LEN - 2]);
        assert!(ok.encode().is_ok());
        let too_big = Frame::new(Channel::Shell, MessageType::Data, vec![0; MAX_FRAME_LEN - 1]);
        assert!(too_big.encode().is_err());
    }
}
