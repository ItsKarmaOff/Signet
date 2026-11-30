//! Stdio framing: a 4 byte length in the machine's byte order, then that many bytes of UTF-8 JSON.

use serde_json::Value;

/// Largest message a host may send to the browser (Chrome: 1 MB).
pub const MAX_FROM_HOST: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FrameError {
    #[error("message of {0} bytes exceeds the limit")]
    TooLarge(usize),
    #[error("message is not valid JSON")]
    Invalid,
}

/// The bytes to write to the host for `message`.
pub fn encode(message: &Value) -> Result<Vec<u8>, FrameError> {
    let body = serde_json::to_vec(message).map_err(|_| FrameError::Invalid)?;
    let len = u32::try_from(body.len()).map_err(|_| FrameError::TooLarge(body.len()))?;
    let mut out = Vec::with_capacity(body.len() + 4);
    out.extend_from_slice(&len.to_ne_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

/// Rebuilds messages from whatever chunks the host's stdout delivers.
#[derive(Default)]
pub struct Decoder {
    buf: Vec<u8>,
}

impl Decoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds bytes and returns the complete messages. An error is final: the port must close.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<Vec<Value>, FrameError> {
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        loop {
            let Some(head) = self.buf.first_chunk::<4>() else { break };
            let len = u32::from_ne_bytes(*head) as usize;
            if len > MAX_FROM_HOST {
                return Err(FrameError::TooLarge(len));
            }
            if self.buf.len() < 4 + len {
                break;
            }
            let value = serde_json::from_slice(&self.buf[4..4 + len]).map_err(|_| FrameError::Invalid)?;
            self.buf.drain(..4 + len);
            out.push(value);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_message_round_trips_with_its_length_prefix() {
        let bytes = encode(&json!({ "a": [1, "é"] })).unwrap();
        assert_eq!(u32::from_ne_bytes(bytes[..4].try_into().unwrap()) as usize, bytes.len() - 4);
        assert_eq!(Decoder::new().feed(&bytes).unwrap(), vec![json!({ "a": [1, "é"] })]);
    }

    #[test]
    fn chunks_and_back_to_back_messages_are_reassembled() {
        let mut all = encode(&json!(1)).unwrap();
        all.extend(encode(&json!("two")).unwrap());
        let mut d = Decoder::new();
        let mut got = Vec::new();
        for b in all.chunks(3) {
            got.extend(d.feed(b).unwrap());
        }
        assert_eq!(got, vec![json!(1), json!("two")]);
    }

    #[test]
    fn a_length_over_one_megabyte_is_refused_before_the_body_arrives() {
        let head = ((MAX_FROM_HOST + 1) as u32).to_ne_bytes();
        assert_eq!(Decoder::new().feed(&head), Err(FrameError::TooLarge(MAX_FROM_HOST + 1)));
        let mut ok = Vec::from((MAX_FROM_HOST as u32).to_ne_bytes());
        ok.push(b'x');
        assert_eq!(Decoder::new().feed(&ok), Ok(vec![]), "exactly the limit is allowed, the body is still coming");
    }

    #[test]
    fn a_body_that_is_not_json_is_an_error() {
        let mut bytes = Vec::from(3u32.to_ne_bytes());
        bytes.extend_from_slice(b"{{{");
        assert_eq!(Decoder::new().feed(&bytes), Err(FrameError::Invalid));
    }
}
