//! Standalone OS-native PCM TTS smoke probe for macOS (`AVSpeechSynthesizer`) and
//! Windows (`LO-WINDOWS` Session 1 WinRT `SpeechSynthesizer`).
//!
//! Verifies:
//! 1. `OsNativeTtsProvider` emits non-empty `f32` PCM (`TtsOutputRouting::InProcessPcm`);
//! 2. Reported sample rate is valid (`8_000..=192_000`) and audio RMS > 0 (not silence);
//! 3. `is_segment_end` is signaled cleanly;
//! 4. `cancel()` interrupts an in-progress utterance promptly without hanging.
//!
//! Note on macOS: `AVSpeechSynthesizer::writeUtterance_toBufferCallback` dispatches its buffer
//! and delegate callbacks on `NSRunLoop::mainRunLoop()` (`dispatch_get_main_queue()`). In the
//! desktop app, AppKit already pumps the main run loop; in this headless CLI probe, the main
//! thread pumps `NSRunLoop::mainRunLoop()` while the async probe runs on a Tokio worker runtime.

use std::time::{Duration, Instant};

use furifuri_core::{SegmentKind, SpeechSegment};
use furifuri_voice::os_tts::OsNativeTtsProvider;
use furifuri_voice::traits::TtsProvider;
use furifuri_voice::types::{TtsOutputRouting, TtsSessionConfig};
use tokio_util::sync::CancellationToken;

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    #[cfg(target_os = "macos")]
    {
        run_with_macos_main_runloop()
    }
    #[cfg(not(target_os = "macos"))]
    {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;
        rt.block_on(run_probe())
    }
}

#[cfg(target_os = "macos")]
fn run_with_macos_main_runloop() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use objc2::rc::autoreleasepool;
    use objc2_foundation::{NSDate, NSRunLoop};

    let done = Arc::new(AtomicBool::new(false));
    let done_bg = Arc::clone(&done);
    let handle = std::thread::Builder::new()
        .name("os-tts-probe-rt".into())
        .spawn(move || {
            let res = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)
                .and_then(|rt| rt.block_on(run_probe()));
            done_bg.store(true, Ordering::Release);
            res
        })?;

    while !done.load(Ordering::Acquire) {
        autoreleasepool(|_| {
            let run_loop = NSRunLoop::mainRunLoop();
            let until = NSDate::dateWithTimeIntervalSinceNow(0.01);
            run_loop.runUntilDate(&until);
        });
    }

    handle
        .join()
        .map_err(|_| std::io::Error::other("os_tts_probe worker thread panicked"))?
}

async fn run_probe() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let provider = OsNativeTtsProvider::new();
    assert_eq!(provider.provider_id(), "os-native-tts");
    assert_eq!(provider.output_routing(), TtsOutputRouting::InProcessPcm);

    println!("[os_tts_probe] platform={}", std::env::consts::OS);

    // 1. Full synthesis probe (mixed Chinese + English short phrase).
    let start = Instant::now();
    let cancel = CancellationToken::new();
    let mut session = provider
        .open_session(TtsSessionConfig::default(), cancel)
        .await?;
    assert_eq!(session.output_routing(), TtsOutputRouting::InProcessPcm);

    session
        .enqueue_segment(SpeechSegment {
            segment_id: "probe-seg-1".into(),
            turn_id: "probe-turn-1".into(),
            kind: SegmentKind::Verbatim,
            source: None,
            spoken_text: "你好，Furifuri 语音合成探针测试。Hello from OS native TTS.".into(),
            anchors: Vec::new(),
        })
        .await?;
    session.flush().await?;

    let mut total_samples: usize = 0;
    let mut chunk_count: usize = 0;
    let mut sample_rate_hz: u32 = 0;
    let mut channels: u16 = 0;
    let mut sum_sq: f64 = 0.0;
    let mut saw_segment_end = false;

    while let Some(chunk) = session.next_chunk().await? {
        chunk_count += 1;
        sample_rate_hz = chunk.sample_rate_hz;
        channels = chunk.channels;
        total_samples += chunk.pcm_f32.len();
        for &s in &chunk.pcm_f32 {
            sum_sq += f64::from(s) * f64::from(s);
        }
        if chunk.is_segment_end {
            saw_segment_end = true;
        }
    }

    let elapsed_ms = start.elapsed().as_millis();
    assert!(
        total_samples > 0,
        "expected non-empty PCM samples from OS TTS"
    );
    assert!(
        (8_000..=192_000).contains(&sample_rate_hz),
        "unexpected sample rate {sample_rate_hz} Hz"
    );
    assert!(channels >= 1, "unexpected channel count {channels}");
    let rms = (sum_sq / total_samples as f64).sqrt();
    assert!(rms > 0.0, "expected non-silent audio (RMS > 0), got {rms}");
    assert!(saw_segment_end, "expected final chunk to set is_segment_end=true");

    let duration_ms =
        (total_samples as f64 / (f64::from(sample_rate_hz) * f64::from(channels))) * 1_000.0;

    println!(
        "[os_tts_probe] synthesis_ok: sample_rate_hz={} channels={} chunks={} samples={} audio_ms={:.1} rms={:.5} elapsed_ms={}",
        sample_rate_hz, channels, chunk_count, total_samples, duration_ms, rms, elapsed_ms
    );

    // 2. Cancellation probe: interrupt a longer multi-sentence utterance promptly.
    let cancel_start = Instant::now();
    let mut cancel_session = provider
        .open_session(TtsSessionConfig::default(), CancellationToken::new())
        .await?;

    cancel_session
        .enqueue_segment(SpeechSegment {
            segment_id: "probe-cancel-1".into(),
            turn_id: "probe-turn-2".into(),
            kind: SegmentKind::Verbatim,
            source: None,
            spoken_text: "这是一段用于测试即时打断和取消响应速度的长语音合成文本，应当在收到首批音频后迅速停止输出。This is a longer sentence to verify immediate cancellation responsiveness."
                .into(),
            anchors: Vec::new(),
        })
        .await?;

    // Wait briefly for the first chunk (or 150ms max), then cancel immediately.
    let _ = tokio::time::timeout(Duration::from_millis(150), cancel_session.next_chunk()).await;
    cancel_session.cancel().await?;

    let drain_res = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(_chunk) = cancel_session.next_chunk().await? {}
        Ok::<(), furifuri_voice::error::VoiceError>(())
    })
    .await;
    assert!(
        drain_res.is_ok(),
        "cancel() did not terminate OS TTS session promptly"
    );
    let cancel_elapsed_ms = cancel_start.elapsed().as_millis();
    println!("[os_tts_probe] cancel_ok: elapsed_ms={cancel_elapsed_ms}");

    Ok(())
}
