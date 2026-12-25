//! Local audio capture, playback, pure-Rust `sonora` AEC3, transport detection,
//! external media probing, consumer-side playback cursor tracking, and device hot-swap
//! crate for Furifuri.

pub mod aec;
pub mod device_monitor;
pub mod engine;
pub mod error;
pub mod media_probe;
pub mod meter;
pub mod playback_tracker;
pub mod resampler;
pub mod ring_buffer;
pub mod transport;
pub mod types;

pub const CRATE_NAME: &str = "furifuri-audio";

pub use aec::{AecConfig, AecFrameMetrics, AecProcessor, compute_rms};
pub use device_monitor::{
    DefaultDeviceMonitor, DeviceChangeCallback, DeviceEventCallback, DeviceMonitorEvent,
};
pub use engine::{AudioEngine, AudioEngineOptions, CaptureFrameSink};
#[doc(hidden)]
pub use engine::VirtualPlaybackHandle;
pub use error::AudioError;
pub use furifuri_core::{AudioTransport, FollowUpEnvironment, MediaActivity};
pub use meter::{MeterBus, MeterDownsampler, MeterSubscription};
pub use playback_tracker::{
    EarconKind, PlaybackCursor, PlaybackTag, SegmentPlaybackTracker, SegmentSpan,
    synthesize_earcon_pcm,
};
pub use resampler::MonoResampler;
pub use ring_buffer::{RingConsumer, RingControl, RingProducer, spsc_ring};
pub use transport::{
    classify_aggregate_subdevice_transports, classify_macos_transport_code,
    classify_windows_hardware_id, detect_device_transport, is_bluetooth_transport,
    strip_cpal_device_id_prefix,
};
pub use types::{
    AudioDeviceInfo, AudioDeviceKind, AudioDeviceList, AudioMeterSnapshot, CAPTURE_FRAME_SAMPLES,
    CAPTURE_SAMPLE_RATE_HZ, CaptureConfig, CaptureFrame, CaptureStartReport, CaptureStopReport,
    DEFAULT_DECLICK_FADE_MS, DEFAULT_IDLE_OUTPUT_RELEASE_MS, DEFAULT_METER_INTERVAL_MS,
    DEFAULT_PLAYOUT_JITTER_MS, PlaybackClearReport, f32_to_i16,
};

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn crate_identity_smoke() {
        assert_eq!(CRATE_NAME, "furifuri-audio");
    }

    /// Gate A: Lock-free playback ring buffer read/write, monotonic cursors, and <= 10 ms instant interrupt clear.
    #[test]
    fn playback_ring_buffer_read_write_and_instant_clear() {
        let (mut prod, mut cons, ctrl) = spsc_ring(48_000);
        assert!(ctrl.is_empty());
        assert_eq!(ctrl.write_cursor(), 0);
        assert_eq!(ctrl.effective_read_cursor(), 0);

        let tone: Vec<f32> = (0..24_000)
            .map(|i| (TAU * 440.0 * i as f32 / 48_000.0).sin() * 0.5)
            .collect();
        let written = prod.push_slice(&tone);
        assert_eq!(written, 24_000);
        assert_eq!(ctrl.occupied_len(), 24_000);
        assert_eq!(ctrl.write_cursor(), 24_000);
        assert_eq!(ctrl.effective_read_cursor(), 0);

        let mut head = [0.0f32; 480];
        let popped = cons.pop_slice(&mut head);
        assert_eq!(popped, 480);
        assert_eq!(head[..], tone[..480]);
        assert_eq!(ctrl.occupied_len(), 24_000 - 480);
        assert_eq!(ctrl.effective_read_cursor(), 480);

        // Interrupt: atomic clear must discard all remaining samples in << 10 ms.
        let started = Instant::now();
        let discarded = ctrl.clear();
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(discarded, 24_000 - 480);
        assert!(
            elapsed_ms < 10.0,
            "ring buffer clear took {elapsed_ms:.3} ms (must be <= 10 ms)"
        );
        assert!(ctrl.is_empty());
        assert_eq!(ctrl.effective_read_cursor(), 24_000);

        // Consumer immediately receives silence after clear.
        let mut after_clear = [1.0f32; 480];
        let read_after = cons.pop_or_silence(&mut after_clear);
        assert_eq!(read_after, 0);
        assert!(after_clear.iter().all(|&s| s == 0.0));

        // Subsequent push after clear works cleanly without stale audio leaking through.
        let next_wave = [0.25f32; 160];
        assert_eq!(prod.push_slice(&next_wave), 160);
        assert_eq!(ctrl.write_cursor(), 24_160);
        let mut read_next = [0.0f32; 160];
        assert_eq!(cons.pop_slice(&mut read_next), 160);
        assert_eq!(read_next, next_wave);
        assert_eq!(ctrl.effective_read_cursor(), 24_160);
    }

    /// Gate A: Streaming resampling to 16 kHz mono (48 kHz stereo -> 16 kHz mono, 44.1 kHz -> 16 kHz).
    #[test]
    fn resampler_48khz_and_44_1khz_to_16khz_mono() {
        // 48 kHz stereo -> 16 kHz mono (1 second = 48_000 stereo frames -> ~16_000 mono samples).
        let mut rs48 = MonoResampler::new(48_000, CAPTURE_SAMPLE_RATE_HZ);
        let mut stereo_48k = Vec::with_capacity(48_000 * 2);
        for i in 0..48_000 {
            let s = (TAU * 1_000.0 * i as f32 / 48_000.0).sin() * 0.6;
            stereo_48k.push(s);
            stereo_48k.push(s);
        }
        let mut out_16k = Vec::new();
        rs48.process_interleaved(&stereo_48k, 2, &mut out_16k);
        assert!(
            (out_16k.len() as isize - 16_000).abs() <= 4,
            "expected ~16000 samples, got {}",
            out_16k.len()
        );
        // Verify 1 kHz speech-band energy is preserved (~0.6 / sqrt(2) = 0.424 RMS).
        let rms = compute_rms(&out_16k[500..15_500]);
        assert!(
            rms > 0.35 && rms < 0.48,
            "unexpected 1 kHz resampled RMS: {rms}"
        );

        // 44.1 kHz mono -> 16 kHz mono (0.5 s = 22_050 samples -> ~8_000 samples).
        let mut rs441 = MonoResampler::new(44_100, CAPTURE_SAMPLE_RATE_HZ);
        let mono_441: Vec<f32> = (0..22_050)
            .map(|i| (TAU * 500.0 * i as f32 / 44_100.0).sin() * 0.5)
            .collect();
        let mut out_441 = Vec::new();
        rs441.process_mono(&mono_441, &mut out_441);
        assert!(
            (out_441.len() as isize - 8_000).abs() <= 4,
            "expected ~8000 samples, got {}",
            out_441.len()
        );

        // Anti-aliasing check: 12 kHz tone at 48 kHz must be strongly attenuated when downsampled to 16 kHz.
        let mut rs_alias = MonoResampler::new(48_000, CAPTURE_SAMPLE_RATE_HZ);
        let high_tone: Vec<f32> = (0..24_000)
            .map(|i| (TAU * 14_000.0 * i as f32 / 48_000.0).sin() * 0.8)
            .collect();
        let mut alias_out = Vec::new();
        rs_alias.process_mono(&high_tone, &mut alias_out);
        let alias_rms = compute_rms(&alias_out[200..]);
        assert!(
            alias_rms < 0.15,
            "anti-aliasing lowpass should attenuate 14 kHz tone, got RMS={alias_rms}"
        );
    }

    /// Streaming upsampling continuity: 24 kHz mono -> 48 kHz mono fed in irregular chunks
    /// must match single-shot output without clicks or phase discontinuities across boundaries.
    #[test]
    fn resampler_24khz_to_48khz_chunked_streaming_continuity() {
        let total_24k = 24_000usize; // 1.0 second @ 24 kHz
        let amp = 0.6f32;
        let freq = 440.0f32;
        let input_24k: Vec<f32> = (0..total_24k)
            .map(|i| (TAU * freq * i as f32 / 24_000.0).sin() * amp)
            .collect();

        // Single-shot reference.
        let mut rs_ref = MonoResampler::new(24_000, 48_000);
        let mut ref_out = Vec::with_capacity(48_000);
        rs_ref.process_mono(&input_24k, &mut ref_out);
        assert!(
            (ref_out.len() as isize - 48_000).abs() <= 4,
            "expected ~48000 samples, got {}",
            ref_out.len()
        );

        // Chunked streaming with irregular chunk sizes mimicking network TTS packets.
        let mut rs_stream = MonoResampler::new(24_000, 48_000);
        let mut stream_out = Vec::with_capacity(48_000);
        let chunk_sizes = [240usize, 137, 480, 511, 64, 960, 333];
        let mut cursor = 0usize;
        let mut step = 0usize;
        while cursor < input_24k.len() {
            let len = chunk_sizes[step % chunk_sizes.len()].min(input_24k.len() - cursor);
            rs_stream.process_mono(&input_24k[cursor..cursor + len], &mut stream_out);
            cursor += len;
            step += 1;
        }

        assert_eq!(stream_out.len(), ref_out.len());
        let max_diff = stream_out
            .iter()
            .zip(ref_out.iter())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(
            max_diff < 1e-6,
            "chunked 24k->48k output diverged from contiguous reference: max_diff={max_diff}"
        );

        // Verify waveform smoothness (no clicks/discontinuities) and expected RMS.
        let max_expected_step = TAU * freq / 48_000.0 * amp * 1.15;
        let max_step = stream_out
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0f32, f32::max);
        assert!(
            max_step <= max_expected_step,
            "detected discontinuity in 24k->48k stream: max_step={max_step} > {max_expected_step}"
        );
        let rms = compute_rms(&stream_out[100..stream_out.len() - 100]);
        assert!(
            (rms - amp / std::f32::consts::SQRT_2).abs() < 0.02,
            "unexpected 24k->48k RMS: {rms}"
        );
    }

    /// Gate A: 20–30 Hz control-plane meter downsampler enforces rate cap and preserves peaks/transitions.
    #[test]
    fn meter_downsampler_caps_rate_to_20_30hz_and_tracks_peaks() {
        let mut ds = MeterDownsampler::new(40); // 25 Hz
        let t0 = Instant::now();
        let mut emitted = Vec::new();

        // Feed 100 frames at 10 ms cadence (1 second total).
        for idx in 0..100u64 {
            let now = t0 + Duration::from_millis(idx * 10);
            let sample = AudioMeterSnapshot {
                in_rms: if idx % 4 == 2 { 0.75 } else { 0.10 },
                out_rms: 0.20,
                vad_active: idx % 4 == 2,
                capturing: true,
                playing: true,
            };
            if let Some(snap) = ds.push(now, sample) {
                emitted.push(snap);
            }
        }

        assert!(
            (20..=30).contains(&emitted.len()),
            "expected 20–30 meter snapshots/sec, got {}",
            emitted.len()
        );
        // Peak RMS and VAD from intra-window spikes must be preserved.
        assert!(emitted.iter().skip(1).all(|s| s.in_rms >= 0.74 && s.vad_active));

        // Transition to idle must emit immediately even before 40 ms elapses.
        let idle = ds.push(
            t0 + Duration::from_millis(1005),
            AudioMeterSnapshot {
                in_rms: 0.5,
                out_rms: 0.5,
                vad_active: true,
                capturing: false,
                playing: false,
            },
        );
        let idle = idle.expect("state transition must emit immediately");
        assert!(!idle.capturing);
        assert!(!idle.playing);
        assert_eq!(idle.in_rms, 0.0);
        assert_eq!(idle.out_rms, 0.0);
        assert!(!idle.vad_active);
    }

    /// Gate A: Idle zero-capture, no-devices media/transport defaults, & typed `AudioError::NoInputDevice`.
    #[test]
    fn engine_idle_zero_capture_and_no_input_device_error() {
        let engine = AudioEngine::with_no_devices_for_test();
        assert!(!engine.is_capturing());
        assert!(!engine.is_playing());
        assert!(!engine.is_output_stream_open());
        assert_eq!(engine.meter_snapshot(), AudioMeterSnapshot::default());
        assert_eq!(engine.probe_external_media(), MediaActivity::Inactive);
        assert_eq!(engine.default_input_transport(), AudioTransport::Unknown);
        assert_eq!(engine.default_output_transport(), AudioTransport::Unknown);
        assert!(!engine.is_effective_input_bluetooth(None));

        // Mock media activity override works deterministically in tests.
        engine.set_mock_media_activity(Some(MediaActivity::Active));
        assert_eq!(engine.probe_external_media(), MediaActivity::Active);
        engine.set_mock_media_activity(Some(MediaActivity::Inactive));
        assert_eq!(engine.probe_external_media(), MediaActivity::Inactive);

        let devices = engine.list_devices().expect("list_devices must not fail");
        assert!(devices.inputs.is_empty());
        assert!(devices.outputs.is_empty());

        let err = engine
            .start_capture(CaptureConfig::default())
            .expect_err("missing input device must return typed error");
        assert_eq!(err, AudioError::NoInputDevice);
        assert!(!engine.is_capturing());

        let pb_err = engine
            .play_test_tone(440.0, 200, 24_000, 0.2)
            .expect_err("missing output device must return typed error");
        assert_eq!(pb_err, AudioError::NoOutputDevice);

        let earcon_err = engine
            .play_earcon(EarconKind::PttStart)
            .expect_err("missing output device must return typed error");
        assert_eq!(earcon_err, AudioError::NoOutputDevice);

        // Stopping capture and clearing playback while idle must be safe no-ops.
        let stop_report = engine.stop_capture();
        assert!(!stop_report.was_capturing);
        let clear_report = engine.clear_playback();
        assert_eq!(clear_report.discarded_samples, 0);
        assert!(clear_report.clear_ms < 10.0);
        let cursor = engine.playback_cursor();
        assert_eq!(cursor.segment_id, None);
        assert_eq!(cursor.played_ms, 0);
        assert!(!cursor.is_playing);
        assert!(cursor.completed_segment_ids.is_empty());
    }

    /// Gate A: Synthetic far-end render stream + delayed room impulse response echo through
    /// pure-Rust `sonora` AEC3, asserting ERLE > 15 dB and < 1 ms per 10 ms frame.
    #[test]
    fn sonora_aec3_synthetic_echo_erle_and_frame_budget() {
        let mut aec = AecProcessor::new(AecConfig {
            aec_enabled: true,
            noise_suppression: false,
            agc2_enabled: false,
        });
        aec.set_stream_delay_ms(30);

        // Deterministic broadband speech-like far-end excitation (multi-band noise + modulated voice formants)
        // so AEC3's adaptive filter converges robustly just like real TTS playback.
        let total_frames = 450usize; // 4.5 seconds @ 10 ms/frame
        let total_samples = total_frames * CAPTURE_FRAME_SAMPLES;
        let mut far_end = vec![0.0f32; total_samples];
        let mut rng_state: u64 = 0x5EED_CAFE_BABE_1234;
        let mut lp_state = 0.0f32;
        for (i, slot) in far_end.iter_mut().enumerate() {
            // xorshift64* PRNG
            rng_state ^= rng_state >> 12;
            rng_state ^= rng_state << 25;
            rng_state ^= rng_state >> 27;
            let raw = (rng_state.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 40) as f32
                / ((1u32 << 24) as f32)
                * 2.0
                - 1.0;
            // Simple 1-pole speech-like spectral shaping + syllabic envelope.
            lp_state = 0.65 * lp_state + 0.35 * raw;
            let env = 0.55 + 0.45 * (TAU * 3.0 * i as f32 / CAPTURE_SAMPLE_RATE_HZ as f32).sin();
            *slot = (lp_state * 0.55 * env).clamp(-0.85, 0.85);
        }

        // Simulated room acoustic path: 30 ms bulk delay (480 samples @ 16 kHz) + 4-tap early reflections.
        let delay_samples = 480usize;
        let ir = [(0usize, 0.42f32), (17, -0.18), (43, 0.10), (89, -0.05)];
        let mut mic_echo = vec![0.0f32; total_samples];
        for i in 0..total_samples {
            let mut echo = 0.0f32;
            for &(tap, gain) in &ir {
                let src_idx = delay_samples + tap;
                if i >= src_idx {
                    echo += far_end[i - src_idx] * gain;
                }
            }
            mic_echo[i] = echo;
        }

        let mut render_frame = [0.0f32; CAPTURE_FRAME_SAMPLES];
        let mut capture_frame = [0.0f32; CAPTURE_FRAME_SAMPLES];
        let mut output_frame = [0.0f32; CAPTURE_FRAME_SAMPLES];

        let mut steady_in_energy = 0.0f64;
        let mut steady_out_energy = 0.0f64;
        let mut total_proc_ns = 0u128;

        for frame_idx in 0..total_frames {
            let start = frame_idx * CAPTURE_FRAME_SAMPLES;
            let end = start + CAPTURE_FRAME_SAMPLES;
            render_frame.copy_from_slice(&far_end[start..end]);
            capture_frame.copy_from_slice(&mic_echo[start..end]);

            let t0 = Instant::now();
            aec.process_render_10ms(&render_frame).unwrap();
            aec.process_capture_10ms(&capture_frame, &mut output_frame)
                .unwrap();
            total_proc_ns += t0.elapsed().as_nanos();

            // Measure steady-state ERLE over the final 2.5 seconds after filter convergence.
            if frame_idx >= 200 {
                for &s in &capture_frame {
                    steady_in_energy += (s as f64) * (s as f64);
                }
                for &s in &output_frame {
                    steady_out_energy += (s as f64) * (s as f64);
                }
            }
        }

        let erle_db = 10.0 * (steady_in_energy / steady_out_energy.max(1e-12)).log10();
        let avg_frame_ms = (total_proc_ns as f64 / total_frames as f64) / 1_000_000.0;
        let stats = aec.statistics();
        eprintln!(
            "[Gate A AEC3] ERLE={erle_db:.2} dB, avg_10ms_frame={avg_frame_ms:.4} ms, stats={stats:?}"
        );

        assert!(
            erle_db > 15.0,
            "expected sonora AEC3 ERLE > 15 dB, measured {erle_db:.2} dB (stats={stats:?})"
        );
        // Debug (`opt-level = 0`) runs unoptimized pure-Rust FFTs; release targets < 1.0 ms/frame.
        let frame_budget_ms = if cfg!(debug_assertions) { 2.5 } else { 1.0 };
        assert!(
            avg_frame_ms < frame_budget_ms,
            "expected 10 ms frame processing < {frame_budget_ms:.1} ms, measured {avg_frame_ms:.3} ms"
        );
    }
}
