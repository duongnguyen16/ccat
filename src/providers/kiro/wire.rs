//! Kiro's answer is an AWS event stream (`application/vnd.amazon.eventstream`): binary frames, each a 12-byte prelude
//! (total length, headers length, CRC-32 of those 8 bytes), the headers, the JSON payload and a CRC-32 of everything
//! before it. This module only turns bytes into `Event`s; what an event means for Claude Code is in `proxy`.
//!
//! Event names and fields were checked against live `GenerateAssistantResponse` answers (2026-11-07, see
//! `docs/kiro-compatibility.md`); the frame layout is the AWS event-stream encoding.

use serde_json::Value;
use std::io::{self, Read};

/// Frames above this are refused rather than buffered: Kiro's own frames are a few hundred bytes.
const MAX_FRAME: usize = 16 << 20;

/// One decoded frame: `kind` is `:event-type` (or `:exception-type` for an exception), `payload` its JSON.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Frame {
    pub(crate) message_type: String,
    pub(crate) kind: String,
    pub(crate) payload: Value,
}

#[derive(Debug)]
pub(crate) enum WireError {
    /// The stream ended in the middle of a frame.
    Truncated,
    /// A checksum or length did not hold: the bytes are not an event stream (or were damaged).
    Corrupt(String),
    Io(io::Error),
}

impl std::fmt::Display for WireError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            WireError::Truncated => f.write_str("the event stream ended mid-frame"),
            WireError::Corrupt(why) => write!(f, "malformed event stream: {why}"),
            WireError::Io(e) => write!(f, "event stream read failed: {e}"),
        }
    }
}

/// Reads frames one at a time from an HTTP body.
pub(crate) struct Frames<R> {
    inner: R,
}

impl<R: Read> Frames<R> {
    pub(crate) fn new(inner: R) -> Self {
        Frames { inner }
    }

    /// The next frame; `Ok(None)` at a clean end (no byte of a new frame read).
    pub(crate) fn next_frame(&mut self) -> Result<Option<Frame>, WireError> {
        let mut prelude = [0u8; 12];
        let mut got = 0;
        while got < prelude.len() {
            match self.inner.read(&mut prelude[got..]) {
                Ok(0) if got == 0 => return Ok(None),
                Ok(0) => return Err(WireError::Truncated),
                Ok(n) => got += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(WireError::Io(e)),
            }
        }
        let total = u32::from_be_bytes(prelude[0..4].try_into().unwrap()) as usize;
        let headers_len = u32::from_be_bytes(prelude[4..8].try_into().unwrap()) as usize;
        let prelude_crc = u32::from_be_bytes(prelude[8..12].try_into().unwrap());
        if crc32fast::hash(&prelude[..8]) != prelude_crc {
            return Err(WireError::Corrupt("prelude checksum mismatch".into()));
        }
        if !(16..=MAX_FRAME).contains(&total) || headers_len > total - 16 {
            return Err(WireError::Corrupt(format!("frame length {total} / headers {headers_len}")));
        }
        let mut rest = vec![0u8; total - 12];
        self.inner.read_exact(&mut rest).map_err(|e| if e.kind() == io::ErrorKind::UnexpectedEof { WireError::Truncated } else { WireError::Io(e) })?;
        let (body, crc) = rest.split_at(rest.len() - 4);
        let mut h = crc32fast::Hasher::new();
        h.update(&prelude);
        h.update(body);
        if h.finalize() != u32::from_be_bytes(crc.try_into().unwrap()) {
            return Err(WireError::Corrupt("message checksum mismatch".into()));
        }
        let (headers, payload) = body.split_at(headers_len);
        let (message_type, kind) = header_names(headers);
        let payload = if payload.is_empty() { Value::Null } else { serde_json::from_slice(payload).unwrap_or(Value::Null) };
        Ok(Some(Frame { message_type, kind, payload }))
    }
}

/// `:message-type` and `:event-type` (or `:exception-type`) from a frame's headers. Other headers are skipped by
/// their encoded sizes; an unknown value type ends the walk (what was read so far stands).
fn header_names(mut h: &[u8]) -> (String, String) {
    let (mut message_type, mut kind) = (String::new(), String::new());
    while let Some((&name_len, rest)) = h.split_first() {
        let name_len = name_len as usize;
        if rest.len() < name_len + 1 {
            break;
        }
        let name = String::from_utf8_lossy(&rest[..name_len]).into_owned();
        let value_type = rest[name_len];
        h = &rest[name_len + 1..];
        let fixed = match value_type {
            0 | 1 => Some(0),
            2 => Some(1),
            3 => Some(2),
            4 => Some(4),
            5 | 8 => Some(8),
            9 => Some(16),
            6 | 7 => None,
            _ => break,
        };
        let len = match fixed {
            Some(n) => n,
            None => {
                if h.len() < 2 {
                    break;
                }
                let n = u16::from_be_bytes([h[0], h[1]]) as usize;
                h = &h[2..];
                n
            }
        };
        if h.len() < len {
            break;
        }
        if value_type == 7 {
            let value = String::from_utf8_lossy(&h[..len]).into_owned();
            match name.as_str() {
                ":message-type" => message_type = value,
                ":event-type" | ":exception-type" => kind = value,
                _ => {}
            }
        }
        h = &h[len..];
    }
    (message_type, kind)
}

/// Builds one frame: what a fake Kiro server in the tests sends (and a check that decoding round-trips).
#[cfg(test)]
pub(crate) fn encode(message_type: &str, kind: &str, payload: &Value) -> Vec<u8> {
    let mut headers = Vec::new();
    let kind_name = if message_type == "exception" { ":exception-type" } else { ":event-type" };
    for (name, value) in [(":message-type", message_type), (kind_name, kind), (":content-type", "application/json")] {
        headers.push(name.len() as u8);
        headers.extend_from_slice(name.as_bytes());
        headers.push(7);
        headers.extend_from_slice(&(value.len() as u16).to_be_bytes());
        headers.extend_from_slice(value.as_bytes());
    }
    let body = payload.to_string().into_bytes();
    let total = 12 + headers.len() + body.len() + 4;
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&(total as u32).to_be_bytes());
    out.extend_from_slice(&(headers.len() as u32).to_be_bytes());
    let crc = crc32fast::hash(&out);
    out.extend_from_slice(&crc.to_be_bytes());
    out.extend_from_slice(&headers);
    out.extend_from_slice(&body);
    let crc = crc32fast::hash(&out);
    out.extend_from_slice(&crc.to_be_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn all(bytes: &[u8]) -> Result<Vec<Frame>, WireError> {
        let mut f = Frames::new(io::Cursor::new(bytes.to_vec()));
        let mut out = Vec::new();
        while let Some(frame) = f.next_frame()? {
            out.push(frame);
        }
        Ok(out)
    }

    #[test]
    fn frames_round_trip_and_end_cleanly() {
        let mut bytes = encode("event", "assistantResponseEvent", &json!({ "content": "po" }));
        bytes.extend(encode("event", "assistantResponseEvent", &json!({ "content": "ng" })));
        bytes.extend(encode("exception", "ThrottlingException", &json!({ "message": "slow down" })));
        let frames = all(&bytes).unwrap();
        assert_eq!(frames.len(), 3);
        assert_eq!((frames[0].kind.as_str(), frames[0].payload["content"].as_str()), ("assistantResponseEvent", Some("po")));
        assert_eq!((frames[2].message_type.as_str(), frames[2].kind.as_str()), ("exception", "ThrottlingException"));
    }

    #[test]
    fn a_damaged_or_cut_stream_is_an_error_not_an_end() {
        let good = encode("event", "assistantResponseEvent", &json!({ "content": "hello" }));
        assert!(matches!(all(&good[..good.len() - 3]), Err(WireError::Truncated)), "cut mid-frame");
        assert!(matches!(all(&good[..5]), Err(WireError::Truncated)), "cut mid-prelude");
        let mut flipped = good.clone();
        let last = flipped.len() - 6;
        flipped[last] ^= 0x20;
        assert!(matches!(all(&flipped), Err(WireError::Corrupt(_))), "payload byte changed");
        assert!(matches!(all(br#"{"message":"not a stream"}"#), Err(WireError::Corrupt(_))), "a JSON error body is not mistaken for frames");
    }

    #[test]
    fn headers_of_other_types_are_skipped() {
        // A bool, an int32 and a uuid before the string headers.
        let mut h = Vec::new();
        h.extend([5u8]); h.extend(b"flag1"); h.push(0);
        h.extend([3u8]); h.extend(b"num"); h.push(4); h.extend(7u32.to_be_bytes());
        h.extend([2u8]); h.extend(b"id"); h.push(9); h.extend([0u8; 16]);
        h.extend([11u8]); h.extend(b":event-type"); h.push(7); h.extend(5u16.to_be_bytes()); h.extend(b"hello");
        assert_eq!(header_names(&h), (String::new(), "hello".to_string()));
    }
}
