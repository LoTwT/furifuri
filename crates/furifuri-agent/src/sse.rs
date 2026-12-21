//! Re-exports the shared byte-level SSE frame splitter and UTF-8 decoder from `furifuri-net`
//! to preserve 100% backward compatibility for existing `furifuri-agent` callers.

pub use furifuri_net::{SseDecodeError, SseEvent, SseFrameDecoder};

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
