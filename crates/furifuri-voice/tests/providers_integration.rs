//! 100% offline integration test suite for `furifuri-voice` providers:
//! - `GeminiLiveSttProvider` over loopback WS (Binary JSON frames, pre-buffer before `setupComplete`,
//!   hotwords, `Manual`/`AutoEndpoint`, timeouts, `goAway`, `tokio::select!` cancel safety);
//! - `GeminiTtsProvider` over loopback HTTP (SSE `audio/l16` + trailing empty text `STOP`,
//!   non-24kHz dynamic rates, non-streaming `audio/wav`, 429 `Retry-After`, secret redaction,
//!   bounded concurrent prefetch with strict FIFO ordering, cancel safety & abort);
//! - `ws_proxy` end-to-end HTTP `CONNECT` & `SOCKS5h` loopback tunnels, `https://` `Unsupported`;
//! - `MockSttProvider`, `MockTtsProvider`, and `MockPlaybackSink`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use base64::Engine as _;
use furifuri_core::{ProviderConfig, SegmentKind, SensitivityLevel, SpeechSegment};
use furifuri_voice::error::VoiceError;
use furifuri_voice::gemini_stt::{GEMINI_LIVE_WS_PATH, GeminiLiveSttProvider};
use furifuri_voice::gemini_tts::GeminiTtsProvider;
use furifuri_voice::mock::{MockPlaybackSink, MockSttProvider, MockSttStep, MockTtsProvider};
use furifuri_voice::traits::{PlaybackSink, SttProvider, TtsProvider};
use furifuri_voice::types::{
    ActivityMode, HotwordSet, SttSessionConfig, TranscriptEvent, TtsOutputRouting,
    TtsSessionConfig,
};
use furifuri_voice::ws_proxy::{WsMessage, connect_websocket};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio_tungstenite::accept_hdr_async;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_util::sync::CancellationToken;

fn test_segment(id: &str, text: &str) -> SpeechSegment {
    SpeechSegment {
        segment_id: id.into(),
        turn_id: "turn-test".into(),
        kind: SegmentKind::Verbatim,
        source: None,
        spoken_text: text.into(),
        anchors: Vec::new(),
    }
}

fn build_wav_16bit_mono(sample_rate_hz: u32, samples: &[i16]) -> Vec<u8> {
    let data_len = (samples.len() * 2) as u32;
    let byte_rate = sample_rate_hz * 2;
    let list_payload = b"INFO";
    let riff_size = 4 + (8 + 16) + (8 + list_payload.len() as u32) + (8 + data_len);

    let mut out = Vec::with_capacity((riff_size + 8) as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&sample_rate_hz.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"LIST");
    out.extend_from_slice(&(list_payload.len() as u32).to_le_bytes());
    out.extend_from_slice(list_payload);
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for &s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

async fn read_http_request(stream: &mut tokio::net::TcpStream) -> (String, String, String, Vec<u8>) {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).await.unwrap();
        buf.push(byte[0]);
    }
    let header_str = String::from_utf8_lossy(&buf).into_owned();
    let mut lines = header_str.split("\r\n");
    let req_line = lines.next().unwrap_or("").to_owned();
    let mut content_len: usize = 0;
    let mut api_key_hdr = String::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0);
            } else if k.eq_ignore_ascii_case("x-goog-api-key") {
                api_key_hdr = v.trim().to_owned();
            }
        }
    }
    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        stream.read_exact(&mut body).await.unwrap();
    }
    (req_line, header_str, api_key_hdr, body)
}

// ============================================================================
// 1. GeminiLiveSttProvider Integration Tests
// ============================================================================

#[tokio::test]
async fn gemini_stt_real_binary_protocol_prebuffer_hotwords_and_manual_activity() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let secret_key = "AIzaSySttTestSecretKey0001";

    let captured_frames: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let frames_server = Arc::clone(&captured_frames);
    let expected_key = secret_key.to_owned();

    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = accept_hdr_async(tcp, |req: &Request, resp: Response| {
            assert_eq!(req.uri().path(), GEMINI_LIVE_WS_PATH);
            assert!(
                req.uri().query().is_none(),
                "API key must NEVER be in query string"
            );
            assert_eq!(
                req.headers()
                    .get("x-goog-api-key")
                    .and_then(|v| v.to_str().ok()),
                Some(expected_key.as_str())
            );
            Ok(resp)
        })
        .await
        .unwrap();

        // 1. First frame MUST be `setup`.
        let setup_msg = ws.next().await.unwrap().unwrap();
        let setup_val: Value = serde_json::from_str(setup_msg.to_text().unwrap()).unwrap();
        frames_server.lock().await.push(setup_val.clone());

        // Delay `setupComplete` slightly so client pre-buffers early 10ms audio frames!
        tokio::time::sleep(Duration::from_millis(60)).await;

        // Send Binary UTF-8 JSON `setupComplete` (matching real Gemini Live server!).
        ws.send(WsMessage::Binary(
            br#"{"setupComplete":{}}"#.to_vec().into(),
        ))
        .await
        .unwrap();

        // Collect client frames until `activityEnd` arrives.
        loop {
            let msg = ws.next().await.unwrap().unwrap();
            let text = match msg {
                WsMessage::Text(t) => t.to_string(),
                WsMessage::Close(_) => break,
                _ => continue,
            };
            let v: Value = serde_json::from_str(&text).unwrap();
            let is_end = v
                .get("realtimeInput")
                .and_then(|r| r.get("activityEnd"))
                .is_some();
            frames_server.lock().await.push(v);
            if is_end {
                break;
            }
        }

        // Emit real Binary UTF-8 JSON serverContent sequence!
        ws.send(WsMessage::Binary(
            json!({
                "serverContent": {
                    "interimInputTranscription": { "text": "你好" }
                }
            })
            .to_string()
            .into_bytes()
            .into(),
        ))
        .await
        .unwrap();

        ws.send(WsMessage::Binary(
            json!({
                "serverContent": {
                    "inputTranscription": {
                        "text": "你好，Furifuri",
                        "languageCode": "zh-CN"
                    }
                }
            })
            .to_string()
            .into_bytes()
            .into(),
        ))
        .await
        .unwrap();

        ws.send(WsMessage::Binary(
            json!({
                "serverContent": {
                    "generationComplete": true
                }
            })
            .to_string()
            .into_bytes()
            .into(),
        ))
        .await
        .unwrap();

        let _ = ws.close(None).await;
    });

    let provider = GeminiLiveSttProvider::new();
    let cfg = SttSessionConfig {
        model: "gemini-transcribe-live-1".into(),
        activity_mode: ActivityMode::Manual,
        hotwords: HotwordSet::new(
            vec!["Furifuri".into(), "sonora".into()],
            SensitivityLevel::Normal,
            true,
        ),
        provider: ProviderConfig {
            api_base_url: format!("http://{addr}"),
            force_direct: true,
            ..ProviderConfig::default()
        },
        api_key: Some(secret_key.into()),
        ..SttSessionConfig::default()
    };

    let mut session = provider
        .open(cfg, CancellationToken::new())
        .await
        .expect("STT session should open");

    // Immediately push 3 x 10ms frames BEFORE `setupComplete` arrives (pre-buffered!).
    for _ in 0..3 {
        session.push_audio_16k(&vec![1200i16; 160]).await.unwrap();
    }
    // Wait for `setupComplete` and push 6 more 10ms frames (960 samples = 60ms batch).
    tokio::time::sleep(Duration::from_millis(90)).await;
    for _ in 0..6 {
        session.push_audio_16k(&vec![-1200i16; 160]).await.unwrap();
    }
    session.finish_input().await.unwrap();

    let mut events = Vec::new();
    while let Some(ev) = session.next_event().await.unwrap() {
        events.push(ev);
    }
    server.await.unwrap();

    assert_eq!(
        events,
        vec![
            TranscriptEvent::Partial {
                text: "你好".into()
            },
            TranscriptEvent::Final {
                text: "你好，Furifuri".into(),
                language_code: Some("zh-CN".into()),
            },
            TranscriptEvent::EndOfTurn,
        ]
    );

    let frames = captured_frames.lock().await;
    assert_eq!(frames[0]["setup"]["model"], "models/gemini-transcribe-live-1");
    assert_eq!(
        frames[0]["setup"]["inputAudioTranscription"]["customVocabulary"],
        json!(["Furifuri", "sonora"])
    );
    assert_eq!(
        frames[0]["setup"]["realtimeInputConfig"]["automaticActivityDetection"]["disabled"],
        json!(true)
    );
    // Frame 1 must be `activityStart` before any audio frame.
    assert!(frames[1]["realtimeInput"]["activityStart"].is_object());

    // Verify all 9 x 160 = 1440 pre-buffered + live samples arrived intact (zero word loss).
    let mut total_decoded_samples = 0usize;
    for f in frames.iter() {
        if let Some(audio) = f.get("realtimeInput").and_then(|r| r.get("audio")) {
            assert_eq!(audio["mimeType"], "audio/pcm;rate=16000");
            let raw = base64::engine::general_purpose::STANDARD
                .decode(audio["data"].as_str().unwrap())
                .unwrap();
            total_decoded_samples += raw.len() / 2;
        }
    }
    assert_eq!(total_decoded_samples, 9 * 160);
    assert!(frames.last().unwrap()["realtimeInput"]["activityEnd"].is_object());
}

#[tokio::test]
async fn gemini_stt_startup_timeout_finalize_fallback_go_away_and_cancel_safety() {
    // A. StartupTimeout when server never sends `setupComplete`.
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let _ = ws.next().await; // read setup, never send setupComplete
            tokio::time::sleep(Duration::from_millis(400)).await;
        });

        let cfg = SttSessionConfig {
            startup_timeout_ms: 80,
            provider: ProviderConfig {
                api_base_url: format!("http://{addr}"),
                force_direct: true,
                ..ProviderConfig::default()
            },
            api_key: Some("AIzaSyTimeoutKey".into()),
            ..SttSessionConfig::default()
        };
        let mut session = GeminiLiveSttProvider::new()
            .open(cfg, CancellationToken::new())
            .await
            .unwrap();
        let err = session
            .next_event()
            .await
            .expect_err("must hit StartupTimeout");
        assert!(matches!(err, VoiceError::StartupTimeout { timeout_ms: 80 }));
        server.abort();
    }

    // B. Finalize timeout with prior partial falls back to Final(last_partial) + EndOfTurn.
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let _ = ws.next().await; // setup
            ws.send(WsMessage::Binary(br#"{"setupComplete":{}}"#.to_vec().into()))
                .await
                .unwrap();
            ws.send(WsMessage::Binary(
                br#"{"serverContent":{"interimInputTranscription":{"text":"partial fallback"}}}"#
                    .to_vec()
                    .into(),
            ))
            .await
            .unwrap();
            // Hold open past finalize_timeout_ms without sending Final.
            tokio::time::sleep(Duration::from_millis(400)).await;
        });

        let cfg = SttSessionConfig {
            finalize_timeout_ms: 100,
            provider: ProviderConfig {
                api_base_url: format!("http://{addr}"),
                force_direct: true,
                ..ProviderConfig::default()
            },
            api_key: Some("AIzaSyFinalizeKey".into()),
            ..SttSessionConfig::default()
        };
        let mut session = GeminiLiveSttProvider::new()
            .open(cfg, CancellationToken::new())
            .await
            .unwrap();
        let first = session.next_event().await.unwrap().unwrap();
        assert_eq!(
            first,
            TranscriptEvent::Partial {
                text: "partial fallback".into()
            }
        );
        session.finish_input().await.unwrap();
        let second = session.next_event().await.unwrap().unwrap();
        assert_eq!(
            second,
            TranscriptEvent::Final {
                text: "partial fallback".into(),
                language_code: None,
            }
        );
        let third = session.next_event().await.unwrap().unwrap();
        assert_eq!(third, TranscriptEvent::EndOfTurn);
        assert!(session.next_event().await.unwrap().is_none());
        server.abort();
    }

    // C. `goAway` maps to VoiceError::Retryable, and `tokio::select!` cancel safety preserves events.
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let _ = ws.next().await; // setup
            ws.send(WsMessage::Text(r#"{"setupComplete":{}}"#.into()))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(40)).await;
            ws.send(WsMessage::Binary(
                br#"{"serverContent":{"interimInputTranscription":{"text":"kept-1"}}}"#
                    .to_vec()
                    .into(),
            ))
            .await
            .unwrap();
            tokio::time::sleep(Duration::from_millis(30)).await;
            ws.send(WsMessage::Binary(
                br#"{"goAway":{"timeLeft":"1s"}}"#.to_vec().into(),
            ))
            .await
            .unwrap();
        });

        let cfg = SttSessionConfig {
            activity_mode: ActivityMode::AutoEndpoint,
            provider: ProviderConfig {
                api_base_url: format!("http://{addr}"),
                force_direct: true,
                ..ProviderConfig::default()
            },
            api_key: Some("AIzaSySelectSafeKey".into()),
            ..SttSessionConfig::default()
        };
        let mut session = GeminiLiveSttProvider::new()
            .open(cfg, CancellationToken::new())
            .await
            .unwrap();

        // Repeatedly cancel `next_event()` inside `tokio::select!` before the event arrives.
        let mut got_partial = None;
        for _ in 0..20 {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(8)) => {}
                res = session.next_event() => {
                    got_partial = res.unwrap();
                    break;
                }
            }
        }
        assert_eq!(
            got_partial,
            Some(TranscriptEvent::Partial {
                text: "kept-1".into()
            })
        );

        let err = session
            .next_event()
            .await
            .expect_err("goAway must yield Retryable error");
        assert!(matches!(err, VoiceError::Retryable { .. }));
        server.await.unwrap();
    }
}

// ============================================================================
// 2. GeminiTtsProvider Integration Tests
// ============================================================================

#[tokio::test]
async fn gemini_tts_sse_l16_dynamic_rates_trailing_stop_wav_and_error_handling() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let secret_key = "AIzaSyTtsSecretKey88888";
    let expected_key = secret_key.to_owned();

    let server = tokio::spawn(async move {
        // Request 1: SSE `audio/l16; rate=24000; channels=1` + trailing `{"text": ""}` + `STOP`.
        {
            let (mut sock, _) = listener.accept().await.unwrap();
            let (req_line, _hdrs, api_key, body) = read_http_request(&mut sock).await;
            assert!(req_line.starts_with(
                "POST /v1beta/models/gemini-3.8-flash-lite-tts:streamGenerateContent?alt=sse HTTP/1.1"
            ));
            assert!(!req_line.contains("key="));
            assert_eq!(api_key, expected_key);

            let req_json: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(req_json["contents"][0]["parts"][0]["text"], "第一句");
            assert_eq!(
                req_json["generationConfig"]["responseModalities"],
                json!(["AUDIO"])
            );
            assert_eq!(req_json["generationConfig"]["temperature"], json!(0.2));
            let expected_seed = furifuri_voice::gemini_tts::derive_tts_session_seed("Kore");
            assert!(expected_seed > 0);
            assert_eq!(req_json["generationConfig"]["seed"], json!(expected_seed));
            assert_eq!(
                req_json["generationConfig"]["speechConfig"]["voiceConfig"]["prebuiltVoiceConfig"]
                    ["voiceName"],
                "Kore"
            );

            let pcm1 = base64::engine::general_purpose::STANDARD
                .encode([0x00u8, 0x40, 0x00, 0xC0]); // +0.5, -0.5
            let ev1 = json!({
                "candidates": [{
                    "content": {
                        "parts": [{
                            "inlineData": {
                                "mimeType": "audio/l16; rate=24000; channels=1",
                                "data": pcm1
                            }
                        }]
                    }
                }]
            });
            let ev2 = json!({
                "candidates": [{
                    "content": { "parts": [{ "text": "" }] },
                    "finishReason": "STOP"
                }]
            });
            let body_sse = format!("data: {ev1}\r\n\r\ndata: {ev2}\r\n\r\n");
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body_sse.len(),
                body_sse
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        }

        // Request 2: Non-streaming `audio/wav` with 16kHz rate (verifies no 24kHz hardcoding
        // and cross-segment seed/temperature consistency).
        {
            let (mut sock, _) = listener.accept().await.unwrap();
            let (_req_line, _hdrs, _api_key, body) = read_http_request(&mut sock).await;
            let req_json: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(req_json["contents"][0]["parts"][0]["text"], "第二句");
            assert_eq!(req_json["generationConfig"]["temperature"], json!(0.2));
            assert_eq!(
                req_json["generationConfig"]["seed"],
                json!(furifuri_voice::gemini_tts::derive_tts_session_seed("Kore"))
            );
            let wav = build_wav_16bit_mono(16_000, &[8_192, -8_192, 16_384]);
            let wav_b64 = base64::engine::general_purpose::STANDARD.encode(&wav);
            let json_body = json!({
                "candidates": [{
                    "content": {
                        "parts": [{
                            "inlineData": {
                                "mimeType": "audio/wav",
                                "data": wav_b64
                            }
                        }]
                    },
                    "finishReason": "STOP"
                }]
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                json_body.len(),
                json_body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        }

        // Request 3: HTTP 429 with `Retry-After: 3` echoing the API key (must redact!).
        {
            let (mut sock, _) = listener.accept().await.unwrap();
            let (_req_line, _hdrs, _api_key, _body) = read_http_request(&mut sock).await;
            let err_body = format!(
                r#"{{"error":{{"code":429,"message":"quota exceeded for {expected_key}"}}}}"#
            );
            let resp = format!(
                "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nRetry-After: 3\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                err_body.len(),
                err_body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        }
    });

    let provider = GeminiTtsProvider::new().with_max_in_flight(1);
    let make_cfg = || TtsSessionConfig {
        model: "gemini-3.8-flash-lite-tts".into(),
        voice: "Kore".into(),
        provider: ProviderConfig {
            api_base_url: format!("http://{addr}"),
            force_direct: true,
            ..ProviderConfig::default()
        },
        api_key: Some(secret_key.into()),
        ..TtsSessionConfig::default()
    };

    // Session 1: SSE L16 + WAV segment.
    let mut sess1 = provider
        .open_session(make_cfg(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(sess1.output_routing(), TtsOutputRouting::InProcessPcm);
    sess1.enqueue_segment(test_segment("seg-1", "第一句")).await.unwrap();
    sess1.enqueue_segment(test_segment("seg-2", "第二句")).await.unwrap();
    sess1.flush().await.unwrap();

    let mut chunks = Vec::new();
    while let Some(c) = sess1.next_chunk().await.unwrap() {
        chunks.push(c);
    }

    let seg1_chunks: Vec<_> = chunks.iter().filter(|c| c.segment_id == "seg-1").collect();
    assert!(!seg1_chunks.is_empty());
    assert_eq!(seg1_chunks[0].sample_rate_hz, 24_000);
    assert_eq!(seg1_chunks[0].channels, 1);
    assert!(seg1_chunks.last().unwrap().is_segment_end);

    let seg2_chunks: Vec<_> = chunks.iter().filter(|c| c.segment_id == "seg-2").collect();
    assert_eq!(seg2_chunks.len(), 1);
    assert_eq!(seg2_chunks[0].sample_rate_hz, 16_000);
    assert_eq!(seg2_chunks[0].channels, 1);
    assert_eq!(seg2_chunks[0].pcm_f32.len(), 3);
    assert!(seg2_chunks[0].is_segment_end);

    // Session 2: First-segment 429 failure surfaces Retryable with retry_after_ms=3000 & redacted key.
    let mut sess2 = provider
        .open_session(make_cfg(), CancellationToken::new())
        .await
        .unwrap();
    sess2.enqueue_segment(test_segment("seg-fail", "触发限流")).await.unwrap();
    sess2.flush().await.unwrap();
    let err = sess2
        .next_chunk()
        .await
        .expect_err("429 must return Retryable error");
    match &err {
        VoiceError::Retryable {
            message,
            retry_after_ms,
        } => {
            assert_eq!(*retry_after_ms, Some(3_000));
            assert!(!message.contains(secret_key));
            assert!(message.contains("[REDACTED]"));
        }
        other => panic!("expected Retryable, got {other:?}"),
    }

    server.await.unwrap();
}

#[tokio::test]
async fn gemini_tts_bounded_prefetch_preserves_fifo_order_and_cancel_safety() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let active_in_flight = Arc::new(AtomicUsize::new(0));
    let peak_in_flight = Arc::new(AtomicUsize::new(0));
    let active_srv = Arc::clone(&active_in_flight);
    let peak_srv = Arc::clone(&peak_in_flight);

    let server = tokio::spawn(async move {
        for _ in 0..3 {
            let (mut sock, _) = listener.accept().await.unwrap();
            let active = Arc::clone(&active_srv);
            let peak = Arc::clone(&peak_srv);
            tokio::spawn(async move {
                let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(cur, Ordering::SeqCst);

                let (_req_line, _hdrs, _key, body) = read_http_request(&mut sock).await;
                let req_json: Value = serde_json::from_slice(&body).unwrap();
                let text = req_json["contents"][0]["parts"][0]["text"]
                    .as_str()
                    .unwrap_or("");

                // Make seg-1 slower than seg-2 so seg-2 finishes prefetching while seg-1 is in flight.
                let delay_ms = match text {
                    "seg-1" => 140,
                    "seg-2" => 15,
                    _ => 15,
                };
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;

                let sample_val: i16 = match text {
                    "seg-1" => 4_000,
                    "seg-2" => 8_000,
                    _ => 12_000,
                };
                let wav = build_wav_16bit_mono(24_000, &[sample_val; 16]);
                let b64 = base64::engine::general_purpose::STANDARD.encode(&wav);
                let json_body = json!({
                    "candidates": [{
                        "content": { "parts": [{ "inlineData": { "mimeType": "audio/wav", "data": b64 } }] },
                        "finishReason": "STOP"
                    }]
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    json_body.len(),
                    json_body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                active.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });

    let provider = GeminiTtsProvider::new().with_max_in_flight(2);
    let cfg = TtsSessionConfig {
        provider: ProviderConfig {
            api_base_url: format!("http://{addr}"),
            force_direct: true,
            ..ProviderConfig::default()
        },
        api_key: Some("AIzaSyPrefetchKey".into()),
        ..TtsSessionConfig::default()
    };

    let mut session = provider
        .open_session(cfg, CancellationToken::new())
        .await
        .unwrap();
    session.enqueue_segment(test_segment("seg-1", "seg-1")).await.unwrap();
    session.enqueue_segment(test_segment("seg-2", "seg-2")).await.unwrap();
    session.enqueue_segment(test_segment("seg-3", "seg-3")).await.unwrap();
    session.flush().await.unwrap();

    // Exercise `tokio::select!` cancel safety while draining all 3 segments.
    let mut ordered_ids = Vec::new();
    loop {
        let mut next_opt = None;
        let mut ended = false;
        for _ in 0..50 {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(12)) => {}
                res = session.next_chunk() => {
                    match res.unwrap() {
                        Some(chunk) => next_opt = Some(chunk),
                        None => ended = true,
                    }
                    break;
                }
            }
        }
        if ended {
            break;
        }
        if let Some(chunk) = next_opt {
            assert!(chunk.is_segment_end);
            ordered_ids.push(chunk.segment_id);
        }
    }

    server.await.unwrap();
    assert_eq!(ordered_ids, vec!["seg-1", "seg-2", "seg-3"]);
    assert_eq!(
        peak_in_flight.load(Ordering::SeqCst),
        2,
        "must prefetch concurrently up to max_in_flight=2 and never exceed 2"
    );
}

// ============================================================================
// 3. Proxy-Aware WebSocket End-to-End Tunnel Tests (HTTP CONNECT & SOCKS5h)
// ============================================================================

#[tokio::test]
async fn ws_proxy_end_to_end_http_connect_and_socks5h_tunnels() {
    // Target loopback WS echo server.
    let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_addr = target_listener.local_addr().unwrap();
    let target_task = tokio::spawn(async move {
        for _ in 0..2 {
            let (tcp, _) = target_listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut ws = accept_hdr_async(tcp, |req: &Request, resp: Response| {
                    assert_eq!(
                        req.headers()
                            .get("x-goog-api-key")
                            .and_then(|v| v.to_str().ok()),
                        Some("AIzaSyProxyKey99")
                    );
                    Ok(resp)
                })
                .await
                .unwrap();
                if let Some(Ok(WsMessage::Text(txt))) = ws.next().await {
                    ws.send(WsMessage::Text(format!("echo:{txt}").into()))
                        .await
                        .unwrap();
                }
                let _ = ws.close(None).await;
            });
        }
    });

    // A. HTTP CONNECT proxy with Basic auth forwarding to target WS server.
    let http_proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_proxy_addr = http_proxy_listener.local_addr().unwrap();
    let http_proxy_task = tokio::spawn(async move {
        let (mut client, _) = http_proxy_listener.accept().await.unwrap();
        let (req_line, hdrs, _, _) = read_http_request(&mut client).await;
        assert!(req_line.starts_with(&format!("CONNECT 127.0.0.1:{} HTTP/1.1", target_addr.port())));
        assert!(hdrs.contains("Proxy-Authorization: Basic dXNlcjpwYXNz"));
        let mut upstream = tokio::net::TcpStream::connect(target_addr).await.unwrap();
        client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .unwrap();
        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    });

    let http_proxy_cfg = ProviderConfig {
        force_direct: false,
        proxy_url: Some(format!("http://user:pass@{http_proxy_addr}")),
        ..ProviderConfig::default()
    };
    let mut ws1 = connect_websocket(
        &format!("ws://127.0.0.1:{}/ws/echo", target_addr.port()),
        &[("x-goog-api-key".into(), "AIzaSyProxyKey99".into())],
        &http_proxy_cfg,
        Duration::from_secs(5),
        None,
        &["AIzaSyProxyKey99"],
        CancellationToken::new(),
    )
    .await
    .expect("WS over HTTP CONNECT proxy should succeed");
    ws1.send(WsMessage::Text("hello-connect".into())).await.unwrap();
    let reply1 = ws1.next().await.unwrap().unwrap();
    assert_eq!(reply1.to_text().unwrap(), "echo:hello-connect");
    let _ = ws1.close(None).await;
    drop(ws1);
    let _ = http_proxy_task.await;

    // B. SOCKS5h proxy forwarding to target WS server.
    let socks_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let socks_addr = socks_listener.local_addr().unwrap();
    let socks_task = tokio::spawn(async move {
        let (mut client, _) = socks_listener.accept().await.unwrap();
        let mut greet = [0u8; 3];
        client.read_exact(&mut greet).await.unwrap();
        assert_eq!(greet, [0x05, 0x01, 0x00]);
        client.write_all(&[0x05, 0x00]).await.unwrap();

        let mut req_hdr = [0u8; 4];
        client.read_exact(&mut req_hdr).await.unwrap();
        assert_eq!(req_hdr[0..3], [0x05, 0x01, 0x00]);
        let dest_port = match req_hdr[3] {
            0x01 => {
                let mut ip_port = [0u8; 6];
                client.read_exact(&mut ip_port).await.unwrap();
                u16::from_be_bytes([ip_port[4], ip_port[5]])
            }
            0x03 => {
                let mut len = [0u8; 1];
                client.read_exact(&mut len).await.unwrap();
                let mut domain_port = vec![0u8; usize::from(len[0]) + 2];
                client.read_exact(&mut domain_port).await.unwrap();
                let n = domain_port.len();
                u16::from_be_bytes([domain_port[n - 2], domain_port[n - 1]])
            }
            other => panic!("unexpected ATYP {other}"),
        };
        assert_eq!(dest_port, target_addr.port());
        let mut upstream = tokio::net::TcpStream::connect(target_addr).await.unwrap();
        client
            .write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0])
            .await
            .unwrap();
        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    });

    let socks_cfg = ProviderConfig {
        force_direct: false,
        proxy_url: Some(format!("socks5://{socks_addr}")),
        ..ProviderConfig::default()
    };
    let mut ws2 = connect_websocket(
        &format!("ws://127.0.0.1:{}/ws/echo", target_addr.port()),
        &[("x-goog-api-key".into(), "AIzaSyProxyKey99".into())],
        &socks_cfg,
        Duration::from_secs(5),
        None,
        &["AIzaSyProxyKey99"],
        CancellationToken::new(),
    )
    .await
    .expect("WS over SOCKS5h proxy should succeed");
    ws2.send(WsMessage::Text("hello-socks5h".into())).await.unwrap();
    let reply2 = ws2.next().await.unwrap().unwrap();
    assert_eq!(reply2.to_text().unwrap(), "echo:hello-socks5h");
    let _ = ws2.close(None).await;
    drop(ws2);
    let _ = socks_task.await;
    target_task.await.unwrap();

    // C. `https://` proxy explicitly returns `VoiceError::Unsupported`.
    let https_cfg = ProviderConfig {
        force_direct: false,
        proxy_url: Some("https://proxy.example.com:8443".into()),
        ..ProviderConfig::default()
    };
    let err = connect_websocket(
        "wss://generativelanguage.googleapis.com/ws/bidi",
        &[],
        &https_cfg,
        Duration::from_secs(2),
        None,
        &[],
        CancellationToken::new(),
    )
    .await
    .expect_err("https:// proxy must return Unsupported");
    assert!(matches!(err, VoiceError::Unsupported(_)));
}

// ============================================================================
// 4. MockSttProvider, MockTtsProvider & MockPlaybackSink Tests
// ============================================================================

#[tokio::test]
async fn mock_stt_tts_and_playback_sink_scriptable_behaviors() {
    // MockSttProvider
    let stt = MockSttProvider::new(vec![
        MockSttStep::Event(TranscriptEvent::Partial {
            text: "测".into(),
        }),
        MockSttStep::WaitForFinish,
        MockSttStep::Event(TranscriptEvent::Final {
            text: "测试完成".into(),
            language_code: Some("zh-CN".into()),
        }),
        MockSttStep::Event(TranscriptEvent::EndOfTurn),
    ]);

    let stt_cfg = SttSessionConfig {
        hotwords: HotwordSet::new(vec!["Furifuri".into()], SensitivityLevel::Normal, true),
        ..SttSessionConfig::default()
    };
    let mut stt_sess = stt.open(stt_cfg, CancellationToken::new()).await.unwrap();
    stt_sess.push_audio_16k(&[0i16; 320]).await.unwrap();
    assert_eq!(
        stt_sess.next_event().await.unwrap(),
        Some(TranscriptEvent::Partial { text: "测".into() })
    );
    stt_sess.finish_input().await.unwrap();
    assert_eq!(
        stt_sess.next_event().await.unwrap(),
        Some(TranscriptEvent::Final {
            text: "测试完成".into(),
            language_code: Some("zh-CN".into()),
        })
    );
    assert_eq!(
        stt_sess.next_event().await.unwrap(),
        Some(TranscriptEvent::EndOfTurn)
    );
    assert_eq!(stt.open_count(), 1);
    assert_eq!(stt.total_pushed_samples(), 320);
    assert_eq!(stt.recorded_hotwords()[0].terms(), &["Furifuri"]);

    // MockTtsProvider with sine PCM, custom routing, and mid-segment 429 injection
    let tts = MockTtsProvider::new()
        .with_output_routing(TtsOutputRouting::ExternalSystemAudio)
        .with_sample_rate_hz(24_000)
        .with_samples_per_segment(2_400)
        .with_chunks_per_segment(2)
        .with_failure_at_segment(
            1,
            VoiceError::Retryable {
                message: "mock 429".into(),
                retry_after_ms: Some(1_500),
            },
        );
    assert_eq!(tts.output_routing(), TtsOutputRouting::ExternalSystemAudio);

    let mut tts_sess = tts
        .open_session(TtsSessionConfig::default(), CancellationToken::new())
        .await
        .unwrap();
    tts_sess
        .enqueue_segment(test_segment("m-1", "第一段"))
        .await
        .unwrap();
    tts_sess
        .enqueue_segment(test_segment("m-2", "第二段触发429"))
        .await
        .unwrap();
    tts_sess.flush().await.unwrap();

    let c1 = tts_sess.next_chunk().await.unwrap().unwrap();
    let c2 = tts_sess.next_chunk().await.unwrap().unwrap();
    assert_eq!(c1.segment_id, "m-1");
    assert!(!c1.is_segment_end);
    assert!(c2.is_segment_end);
    assert_eq!(c1.pcm_f32.len() + c2.pcm_f32.len(), 2_400);

    let err = tts_sess.next_chunk().await.expect_err("segment 1 must fail with 429");
    assert_eq!(
        err,
        VoiceError::Retryable {
            message: "mock 429".into(),
            retry_after_ms: Some(1_500),
        }
    );

    // MockPlaybackSink epoch and stale-epoch rejection
    let sink = MockPlaybackSink::new();
    let ep0 = sink.current_epoch();
    sink.push_segment_pcm("m-1", ep0, &c1.pcm_f32, 24_000, 1, CancellationToken::new())
        .await
        .unwrap();
    assert!(sink.playback_cursor().is_playing);
    assert_eq!(sink.playback_cursor().played_ms, 50);

    let ep1 = sink.clear_playback().unwrap();
    assert_eq!(ep1, ep0 + 1);
    let stale = sink
        .push_segment_pcm("m-1", ep0, &c2.pcm_f32, 24_000, 1, CancellationToken::new())
        .await;
    assert_eq!(stale, Err(VoiceError::Cancelled));
}

#[tokio::test]
async fn gemini_tts_cancel_aborts_in_flight_request_and_stt_finalize_timeout_without_partial() {
    // 1. GeminiTtsProvider::cancel() immediately aborts a hanging HTTP TTS request.
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut sock).await;
            // Hold connection open without sending any response body.
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let cfg = TtsSessionConfig {
            provider: ProviderConfig {
                api_base_url: format!("http://{addr}"),
                force_direct: true,
                ..ProviderConfig::default()
            },
            api_key: Some("AIzaSyCancelAbortKey".into()),
            ..TtsSessionConfig::default()
        };
        let mut session = GeminiTtsProvider::new()
            .open_session(cfg, CancellationToken::new())
            .await
            .unwrap();
        session
            .enqueue_segment(test_segment("hang-1", "挂起的请求"))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;

        let started = std::time::Instant::now();
        session.cancel().await.unwrap();
        let next = tokio::time::timeout(Duration::from_millis(250), session.next_chunk())
            .await
            .expect("cancel must unblock next_chunk immediately")
            .unwrap();
        assert!(next.is_none());
        assert!(started.elapsed() < Duration::from_millis(250));
        server.abort();
    }

    // 2. GeminiLiveSttProvider finalize timeout with NO prior partial returns FinalizeTimeout.
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let _ = ws.next().await; // setup
            ws.send(WsMessage::Binary(br#"{"setupComplete":{}}"#.to_vec().into()))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(400)).await;
        });

        let cfg = SttSessionConfig {
            finalize_timeout_ms: 80,
            provider: ProviderConfig {
                api_base_url: format!("http://{addr}"),
                force_direct: true,
                ..ProviderConfig::default()
            },
            api_key: Some("AIzaSyNoPartialTimeoutKey".into()),
            ..SttSessionConfig::default()
        };
        let mut session = GeminiLiveSttProvider::new()
            .open(cfg, CancellationToken::new())
            .await
            .unwrap();
        session.push_audio_16k(&vec![500i16; 320]).await.unwrap();
        session.finish_input().await.unwrap();
        let err = session
            .next_event()
            .await
            .expect_err("must hit FinalizeTimeout with no partial");
        assert!(matches!(err, VoiceError::FinalizeTimeout { timeout_ms: 80 }));
        server.abort();
    }
}

#[tokio::test]
async fn r1_gemini_tts_first_segment_429_preserves_retryable_across_late_enqueue_and_flush() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let secret_key = "AIzaSyR1LateFlushKey0001";
    let key_srv = secret_key.to_owned();

    let server = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let (_req_line, _hdrs, _key, _body) = read_http_request(&mut sock).await;
        let err_body = format!(
            r#"{{"error":{{"code":429,"message":"rate limit hit for {key_srv}"}}}}"#
        );
        let resp = format!(
            "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nRetry-After: 3\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            err_body.len(),
            err_body
        );
        sock.write_all(resp.as_bytes()).await.unwrap();
    });

    let cfg = TtsSessionConfig {
        provider: ProviderConfig {
            api_base_url: format!("http://{addr}"),
            force_direct: true,
            ..ProviderConfig::default()
        },
        api_key: Some(secret_key.into()),
        ..TtsSessionConfig::default()
    };

    let mut session = GeminiTtsProvider::new()
        .open_session(cfg, CancellationToken::new())
        .await
        .unwrap();

    // Enqueue first segment, then wait 40ms so the coordinator observes HTTP 429 and exits
    // before the caller enqueues segment 2 and calls flush().
    session
        .enqueue_segment(test_segment("seg-1", "首句触发429"))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;

    let enq2 = session
        .enqueue_segment(test_segment("seg-2", "第二句延迟入队"))
        .await;
    assert!(
        !matches!(enq2, Err(VoiceError::Cancelled)),
        "late enqueue_segment after upstream 429 must NOT return VoiceError::Cancelled: {enq2:?}"
    );
    enq2.unwrap();

    let flush_res = session.flush().await;
    assert!(
        !matches!(flush_res, Err(VoiceError::Cancelled)),
        "late flush after upstream 429 must NOT return VoiceError::Cancelled: {flush_res:?}"
    );
    flush_res.unwrap();

    let err = session
        .next_chunk()
        .await
        .expect_err("next_chunk must still deliver authoritative 429 Retryable error");
    match err {
        VoiceError::Retryable {
            message,
            retry_after_ms,
        } => {
            assert_eq!(retry_after_ms, Some(3_000));
            assert!(!message.contains(secret_key));
            assert!(message.contains("[REDACTED]"));
        }
        other => panic!("expected VoiceError::Retryable with retry_after_ms=Some(3000), got {other:?}"),
    }

    server.await.unwrap();
}

#[tokio::test]
async fn f3_gemini_stt_emits_trailing_partial_and_end_of_turn_after_prior_final() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let _ = ws.next().await; // setup
        ws.send(WsMessage::Binary(br#"{"setupComplete":{}}"#.to_vec().into()))
            .await
            .unwrap();
        // First half is finalized formally (`inputTranscription` clears `last_partial`).
        ws.send(WsMessage::Binary(
            json!({
                "serverContent": {
                    "inputTranscription": {
                        "text": "前半句已定稿",
                        "languageCode": "zh-CN"
                    }
                }
            })
            .to_string()
            .into_bytes()
            .into(),
        ))
        .await
        .unwrap();
        // Second half arrives only as `interimInputTranscription` before finalize timeout.
        ws.send(WsMessage::Binary(
            json!({
                "serverContent": {
                    "interimInputTranscription": {
                        "text": "后半句暂未定稿"
                    }
                }
            })
            .to_string()
            .into_bytes()
            .into(),
        ))
        .await
        .unwrap();
        // Hold open past finalize_timeout_ms without sending a second Final or EndOfTurn.
        tokio::time::sleep(Duration::from_millis(400)).await;
    });

    let cfg = SttSessionConfig {
        finalize_timeout_ms: 90,
        provider: ProviderConfig {
            api_base_url: format!("http://{addr}"),
            force_direct: true,
            ..ProviderConfig::default()
        },
        api_key: Some("AIzaSyTrailingPartialKey".into()),
        ..SttSessionConfig::default()
    };

    let mut session = GeminiLiveSttProvider::new()
        .open(cfg, CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(
        session.next_event().await.unwrap(),
        Some(TranscriptEvent::Final {
            text: "前半句已定稿".into(),
            language_code: Some("zh-CN".into()),
        })
    );
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(TranscriptEvent::Partial {
            text: "后半句暂未定稿".into(),
        })
    );

    session.finish_input().await.unwrap();

    assert_eq!(
        session.next_event().await.unwrap(),
        Some(TranscriptEvent::Final {
            text: "后半句暂未定稿".into(),
            language_code: None,
        })
    );
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(TranscriptEvent::EndOfTurn)
    );
    assert!(session.next_event().await.unwrap().is_none());

    server.abort();
}
