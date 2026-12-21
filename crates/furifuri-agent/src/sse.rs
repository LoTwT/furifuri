//! Byte-level Server-Sent Events (SSE) frame splitter and UTF-8 decoder.
//!
//! Splits complete SSE frames directly on raw `Vec<u8>` boundaries (`\r\n\r\n`, `\n\n`,
//! and mixed `\r\n\n` / `\n\r\n`) *before* decoding UTF-8, guaranteeing multi-byte UTF-8
//! characters (e.g. CJK text or emoji) split across TCP packets never produce garbled text.

use thiserror::Error;

/// Errors returned while decoding raw SSE frames.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SseDecodeError {
    #[error("invalid UTF-8 sequence in SSE frame: {0}")]
    InvalidUtf8(String),
}

/// Decoded Server-Sent Event frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub id: Option<String>,
    pub data: String,
}

/// Incremental byte-level SSE frame decoder.
#[derive(Debug, Default)]
pub struct SseFrameDecoder {
    buffer: Vec<u8>,
}

impl SseFrameDecoder {
    pub fn new() -> Self {
        Self { buffer: Vec::new() }
    }

    /// Feeds raw network bytes and returns all complete SSE events delimited in the buffer.
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<SseEvent>, SseDecodeError> {
        if !chunk.is_empty() {
            self.buffer.extend_from_slice(chunk);
        }
        let mut events = Vec::new();
        while let Some((frame_end, delim_len)) = find_frame_delimiter(&self.buffer) {
            let frame_bytes: Vec<u8> = self.buffer.drain(..frame_end).collect();
            self.buffer.drain(..delim_len);
            if let Some(ev) = parse_frame_bytes(frame_bytes)? {
                events.push(ev);
            }
        }
        Ok(events)
    }

    /// Flushes any trailing unterminated frame when the underlying byte stream reaches EOF.
    pub fn finish(&mut self) -> Result<Option<SseEvent>, SseDecodeError> {
        if self.buffer.is_empty() {
            return Ok(None);
        }
        let remaining = std::mem::take(&mut self.buffer);
        parse_frame_bytes(remaining)
    }

    /// Returns the number of buffered bytes waiting for a frame delimiter.
    pub fn buffered_len(&self) -> usize {
        self.buffer.len()
    }
}

/// Finds the earliest SSE blank-line delimiter (`\r\n\r\n`, `\n\n`, `\r\n\n`, or `\n\r\n`)
/// in `buf`, returning `(frame_end_offset, delimiter_byte_len)`.
fn find_frame_delimiter(buf: &[u8]) -> Option<(usize, usize)> {
    if buf.len() < 2 {
        return None;
    }
    let mut i = 0;
    while i < buf.len() {
        if buf[i] == b'\r' {
            if i + 3 < buf.len() && buf[i + 1] == b'\n' && buf[i + 2] == b'\r' && buf[i + 3] == b'\n'
            {
                return Some((i, 4));
            }
            if i + 2 < buf.len() && buf[i + 1] == b'\n' && buf[i + 2] == b'\n' {
                return Some((i, 3));
            }
        } else if buf[i] == b'\n' {
            if i + 1 < buf.len() && buf[i + 1] == b'\n' {
                return Some((i, 2));
            }
            if i + 2 < buf.len() && buf[i + 1] == b'\r' && buf[i + 2] == b'\n' {
                return Some((i, 3));
            }
        }
        i += 1;
    }
    None
}

fn parse_frame_bytes(bytes: Vec<u8>) -> Result<Option<SseEvent>, SseDecodeError> {
    if bytes.is_empty() {
        return Ok(None);
    }
    let text = String::from_utf8(bytes).map_err(|err| SseDecodeError::InvalidUtf8(err.to_string()))?;

    let mut event_type: Option<String> = None;
    let mut event_id: Option<String> = None;
    let mut data_lines: Vec<&str> = Vec::new();

    for raw_line in text.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "data" => data_lines.push(value),
            "event" => event_type = Some(value.to_owned()),
            "id" => event_id = Some(value.to_owned()),
            _ => {}
        }
    }

    if data_lines.is_empty() {
        return Ok(None);
    }

    Ok(Some(SseEvent {
        event: event_type,
        id: event_id,
        data: data_lines.join("\n"),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_multibyte_cjk_across_arbitrary_byte_chunks_with_mixed_crlf_and_lf() {
        let raw = concat!(
            ": keep-alive comment\r\n\r\n",
            "data: {\"text\":\"你好，世界！🚀\"}\r\n\r\n",
            "event: message\n",
            "id: 42\n",
            "data: {\"line\":1}\n",
            "data: {\"text\":\"中文跨包切分不乱码\"}\n\n",
            "data: {\"tail\":\"混合换行\"}\r\n\n"
        )
        .as_bytes();

        // Feed 1 byte at a time so every multi-byte UTF-8 sequence and delimiter is split.
        let mut decoder = SseFrameDecoder::new();
        let mut events = Vec::new();
        for b in raw {
            events.extend(decoder.push(&[*b]).expect("valid utf-8 frame"));
        }
        if let Some(last) = decoder.finish().expect("clean eof") {
            events.push(last);
        }

        assert_eq!(events.len(), 3);
        assert_eq!(events[0].data, r#"{"text":"你好，世界！🚀"}"#);
        assert_eq!(events[1].event.as_deref(), Some("message"));
        assert_eq!(events[1].id.as_deref(), Some("42"));
        assert_eq!(
            events[1].data,
            "{\"line\":1}\n{\"text\":\"中文跨包切分不乱码\"}"
        );
        assert_eq!(events[2].data, r#"{"tail":"混合换行"}"#);
        assert_eq!(decoder.buffered_len(), 0);
    }

    #[test]
    fn finish_flushes_trailing_unterminated_frame() {
        let mut decoder = SseFrameDecoder::new();
        let first = decoder.push(b"data: {\"final\":true}").unwrap();
        assert!(first.is_empty());
        let tail = decoder.finish().unwrap().expect("should flush final event");
        assert_eq!(tail.data, r#"{"final":true}"#);
    }
}
