//! Cross-platform hardware & DSP probe for `furifuri-audio` (macOS + Windows).
//!
//! Usage:
//!   cargo run --release -p furifuri-audio --example audio_probe
//!   cargo run --release -p furifuri-audio --example audio_probe -- --transports
//!   cargo run --release -p furifuri-audio --example audio_probe -- --input "<device name or id>"
//!   cargo run --release -p furifuri-audio --example audio_probe -- --watch-hotswap 10

use std::env;
use std::f32::consts::TAU;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use furifuri_audio::{
    AecConfig, AecProcessor, AudioEngine, AudioError, CAPTURE_FRAME_SAMPLES,
    CAPTURE_SAMPLE_RATE_HZ, CaptureConfig,
};

struct ProbeArgs {
    input_device: Option<String>,
    capture_ms: u64,
    watch_hotswap_secs: u64,
    skip_playback: bool,
    transports_only: bool,
}

fn parse_args() -> ProbeArgs {
    let mut args = ProbeArgs {
        input_device: None,
        capture_ms: 400,
        watch_hotswap_secs: 0,
        skip_playback: false,
        transports_only: false,
    };

    let mut iter = env::args().skip(1);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--input" => {
                args.input_device = iter.next();
            }
            "--capture-ms" => {
                if let Some(v) = iter.next()
                    && let Ok(ms) = v.parse::<u64>()
                {
                    args.capture_ms = ms.clamp(100, 10_000);
                }
            }
            "--watch-hotswap" => {
                if let Some(v) = iter.next()
                    && let Ok(secs) = v.parse::<u64>()
                {
                    args.watch_hotswap_secs = secs.min(60);
                }
            }
            "--skip-playback" => {
                args.skip_playback = true;
            }
            "--transports" => {
                args.transports_only = true;
            }
            _ => {}
        }
    }
    args
}

fn run_synthetic_aec_bench() {
    let mut aec = AecProcessor::new(AecConfig {
        aec_enabled: true,
        noise_suppression: false,
        agc2_enabled: false,
    });
    aec.set_stream_delay_ms(30);

    let total_frames = 450usize;
    let total_samples = total_frames * CAPTURE_FRAME_SAMPLES;
    let mut far_end = vec![0.0f32; total_samples];
    let mut rng_state: u64 = 0x5EED_CAFE_BABE_1234;
    let mut lp_state = 0.0f32;
    for (i, slot) in far_end.iter_mut().enumerate() {
        rng_state ^= rng_state >> 12;
        rng_state ^= rng_state << 25;
        rng_state ^= rng_state >> 27;
        let raw = (rng_state.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 40) as f32
            / ((1u32 << 24) as f32)
            * 2.0
            - 1.0;
        lp_state = 0.65 * lp_state + 0.35 * raw;
        let env = 0.55 + 0.45 * (TAU * 3.0 * i as f32 / CAPTURE_SAMPLE_RATE_HZ as f32).sin();
        *slot = (lp_state * 0.55 * env).clamp(-0.85, 0.85);
    }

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
    println!(
        "[AEC3 Bench] ERLE={erle_db:.2} dB (sonora_erle={:?}, delay_ms={:?}), avg_10ms_frame={avg_frame_ms:.4} ms ({})",
        stats.echo_return_loss_enhancement,
        stats.delay_ms,
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        }
    );
}

fn main() {
    let args = parse_args();
    println!(
        "=== Furifuri Audio Probe (os={}, arch={}) ===",
        env::consts::OS,
        env::consts::ARCH
    );

    let engine = AudioEngine::new();
    println!(
        "[Idle Check] capturing={}, playing={}, output_stream_open={}, monitor_backend={}",
        engine.is_capturing(),
        engine.is_playing(),
        engine.is_output_stream_open(),
        engine.device_monitor_backend()
    );

    match engine.list_devices() {
        Ok(list) => {
            println!(
                "[Devices] inputs={}, outputs={}",
                list.inputs.len(),
                list.outputs.len()
            );
            for (idx, dev) in list.inputs.iter().enumerate() {
                println!(
                    "  IN[{idx}] {} transport={} name={:?} id={:?} rate={:?} ch={:?}",
                    if dev.is_default { "[DEFAULT]" } else { "         " },
                    dev.transport.as_str(),
                    dev.name,
                    dev.id,
                    dev.sample_rate_hz,
                    dev.channels
                );
            }
            for (idx, dev) in list.outputs.iter().enumerate() {
                println!(
                    "  OUT[{idx}] {} transport={} name={:?} id={:?} rate={:?} ch={:?}",
                    if dev.is_default { "[DEFAULT]" } else { "         " },
                    dev.transport.as_str(),
                    dev.name,
                    dev.id,
                    dev.sample_rate_hz,
                    dev.channels
                );
            }
        }
        Err(err) => {
            println!("[Devices] enumeration error: {err}");
        }
    }

    let media = engine.probe_external_media();
    let eff_in_transport = engine.active_or_default_input_transport(args.input_device.as_deref());
    let def_out_transport = engine.default_output_transport();
    let eff_in_bt = engine.is_effective_input_bluetooth(args.input_device.as_deref());
    println!(
        "[Transports & Media] effective_input_transport={}, default_output_transport={}, effective_input_bluetooth={}, external_media={}",
        eff_in_transport.as_str(),
        def_out_transport.as_str(),
        eff_in_bt,
        media.as_str()
    );

    if args.transports_only {
        println!("=== Transport & Media Probe Complete ===");
        return;
    }

    // Synthetic sonora AEC3 verification.
    run_synthetic_aec_bench();

    // Playback tone + instant clear probe.
    if !args.skip_playback {
        println!("[Playback] queuing 440 Hz test tone (1200 ms @ 24 kHz)...");
        match engine.play_test_tone(440.0, 1200, 24_000, 0.15) {
            Ok(written) => {
                println!("[Playback] queued {written} native-rate mono samples");
                thread::sleep(Duration::from_millis(250));
                let mid = engine.meter_snapshot();
                println!(
                    "[Playback] mid-tone meter: playing={}, out_rms={:.4}",
                    mid.playing, mid.out_rms
                );
                let clear = engine.clear_playback();
                let post = engine.meter_snapshot();
                println!(
                    "[Playback] clear_playback: discarded_samples={}, clear_ms={:.4} ms, post_playing={}",
                    clear.discarded_samples, clear.clear_ms, post.playing
                );
            }
            Err(AudioError::NoOutputDevice) => {
                println!("[Playback] skipped: AudioError::NoOutputDevice");
            }
            Err(err) => {
                println!("[Playback] error: {err}");
            }
        }
    }

    // Capture start/stop timing & 16 kHz DSP frame counter probe.
    let frame_counter = Arc::new(AtomicUsize::new(0));
    let counter_clone = Arc::clone(&frame_counter);
    engine.set_capture_frame_sink(Some(Arc::new(move |_frame| {
        counter_clone.fetch_add(1, Ordering::Relaxed);
    })));

    let capture_cfg = CaptureConfig {
        device_id: args.input_device.clone(),
        ..Default::default()
    };
    println!(
        "[Capture] starting capture (device={:?}, duration={} ms)...",
        capture_cfg.device_id, args.capture_ms
    );

    match engine.start_capture(capture_cfg) {
        Ok(start_report) => {
            println!(
                "[Capture] opened {:?} ({} Hz, {} ch) in {:.2} ms",
                start_report.device_name,
                start_report.native_sample_rate_hz,
                start_report.native_channels,
                start_report.open_ms
            );
            thread::sleep(Duration::from_millis(args.capture_ms));
            let meter = engine.meter_snapshot();
            let frames = frame_counter.load(Ordering::Relaxed);
            println!(
                "[Capture] after {} ms: pcm_16k_10ms_frames={}, meter={{in_rms={:.4}, vad={}, capturing={}}}",
                args.capture_ms, frames, meter.in_rms, meter.vad_active, meter.capturing
            );

            if args.watch_hotswap_secs > 0 {
                println!(
                    "[HotSwap] watching default device changes for {} s (switch default mic/speaker now)...",
                    args.watch_hotswap_secs
                );
                let deadline = Instant::now() + Duration::from_secs(args.watch_hotswap_secs);
                let mut last_count = engine.hotswap_rebuild_count();
                while Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(200));
                    let count = engine.hotswap_rebuild_count();
                    if count != last_count {
                        println!("[HotSwap] rebuilt active stream (total_rebuilds={count})");
                        last_count = count;
                    }
                }
            }

            let stop_report = engine.stop_capture();
            println!(
                "[Capture] stopped (was_capturing={}, close_ms={:.2} ms), post_capturing={}",
                stop_report.was_capturing,
                stop_report.close_ms,
                engine.is_capturing()
            );
        }
        Err(AudioError::NoInputDevice) => {
            println!(
                "[Capture] typed error as expected on headless/no-mic host: AudioError::NoInputDevice"
            );
        }
        Err(err) => {
            println!("[Capture] error: {err}");
        }
    }

    println!("=== Probe Complete ===");
}
