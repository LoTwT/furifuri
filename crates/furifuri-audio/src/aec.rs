//! Pure-Rust WebRTC APM wrapper built on `sonora = "0.3.0"`.
//!
//! Runs AEC3, Noise Suppression, High-Pass Filter, and AGC2 in-process on 10 ms
//! 16 kHz mono frames (160 samples) without using macOS `VoiceProcessingIO` or
//! any C/C++ build scripts.

use sonora::config::{
    AdaptiveDigital, EchoCanceller, GainController2, HighPassFilter, NoiseSuppression,
    NoiseSuppressionLevel,
};
use sonora::{AudioProcessing, AudioProcessingStats, Config, StreamConfig};

use crate::error::AudioError;
use crate::types::{CAPTURE_FRAME_SAMPLES, CAPTURE_SAMPLE_RATE_HZ};

/// Configuration for [`AecProcessor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AecConfig {
    pub aec_enabled: bool,
    pub noise_suppression: bool,
    pub agc2_enabled: bool,
}

impl Default for AecConfig {
    fn default() -> Self {
        Self {
            aec_enabled: true,
            noise_suppression: true,
            agc2_enabled: true,
        }
    }
}

/// Metrics returned for each processed 10 ms capture frame.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct AecFrameMetrics {
    /// Input capture RMS before AEC/NS.
    pub raw_in_rms: f32,
    /// Output capture RMS after AEC/NS/AGC2.
    pub cleaned_rms: f32,
    /// Lightweight hysteresis VAD flag based on cleaned capture energy.
    pub vad_active: bool,
}

/// Pure-Rust in-process `sonora` APM processor operating at 16 kHz mono (10 ms frames).
pub struct AecProcessor {
    apm: AudioProcessing,
    render_scratch: [f32; CAPTURE_FRAME_SAMPLES],
    vad_active: bool,
    vad_hangover_frames: u8,
}

impl AecProcessor {
    /// Creates a new `sonora` APM pipeline configured for 16 kHz mono 10 ms frames.
    pub fn new(cfg: AecConfig) -> Self {
        let stream_cfg = StreamConfig::new(CAPTURE_SAMPLE_RATE_HZ, 1);

        let apm_config = Config {
            high_pass_filter: Some(HighPassFilter::default()),
            echo_canceller: cfg.aec_enabled.then(EchoCanceller::default),
            noise_suppression: cfg.noise_suppression.then_some(NoiseSuppression {
                level: NoiseSuppressionLevel::Moderate,
                analyze_linear_aec_output_when_available: cfg.aec_enabled,
            }),
            gain_controller2: cfg.agc2_enabled.then(|| GainController2 {
                input_volume_controller: false,
                adaptive_digital: Some(AdaptiveDigital::default()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let apm = AudioProcessing::builder()
            .config(apm_config)
            .capture_config(stream_cfg)
            .render_config(stream_cfg)
            .build();

        Self {
            apm,
            render_scratch: [0.0; CAPTURE_FRAME_SAMPLES],
            vad_active: false,
            vad_hangover_frames: 0,
        }
    }

    /// Sets the estimated render-to-capture acoustic/buffer delay in milliseconds.
    pub fn set_stream_delay_ms(&mut self, delay_ms: i32) {
        let _ = self.apm.set_stream_delay_ms(delay_ms);
    }

    /// Feeds one 10 ms (160-sample @ 16 kHz) far-end render reference frame to AEC3.
    pub fn process_render_10ms(
        &mut self,
        render: &[f32; CAPTURE_FRAME_SAMPLES],
    ) -> Result<(), AudioError> {
        let mut out_slice: &mut [f32] = &mut self.render_scratch;
        self.apm
            .process_render_f32(&[render.as_slice()], std::slice::from_mut(&mut out_slice))
            .map_err(|e| AudioError::Processing(e.to_string()))
    }

    /// Processes one 10 ms (160-sample @ 16 kHz) near-end microphone frame through
    /// AEC3 / NS / AGC2 and writes the cleaned samples into `output`.
    pub fn process_capture_10ms(
        &mut self,
        input: &[f32; CAPTURE_FRAME_SAMPLES],
        output: &mut [f32; CAPTURE_FRAME_SAMPLES],
    ) -> Result<AecFrameMetrics, AudioError> {
        let raw_in_rms = compute_rms(input);
        let mut out_slice: &mut [f32] = output.as_mut_slice();
        self.apm
            .process_capture_f32(&[input.as_slice()], std::slice::from_mut(&mut out_slice))
            .map_err(|e| AudioError::Processing(e.to_string()))?;

        let cleaned_rms = compute_rms(output);
        let vad_active = self.update_vad(cleaned_rms);

        Ok(AecFrameMetrics {
            raw_in_rms,
            cleaned_rms,
            vad_active,
        })
    }

    /// Returns the latest `sonora` internal statistics (ERL, ERLE, delay, residual echo).
    pub fn statistics(&self) -> AudioProcessingStats {
        self.apm.statistics().clone()
    }

    fn update_vad(&mut self, cleaned_rms: f32) -> bool {
        // Hysteresis energy gate with 120 ms (12 frames) hangover on cleaned speech.
        const ON_THRESHOLD: f32 = 0.018;
        const OFF_THRESHOLD: f32 = 0.009;
        const HANGOVER_FRAMES: u8 = 12;

        if cleaned_rms >= ON_THRESHOLD {
            self.vad_active = true;
            self.vad_hangover_frames = HANGOVER_FRAMES;
        } else if self.vad_active {
            if cleaned_rms >= OFF_THRESHOLD {
                self.vad_hangover_frames = HANGOVER_FRAMES;
            } else if self.vad_hangover_frames > 0 {
                self.vad_hangover_frames -= 1;
            } else {
                self.vad_active = false;
            }
        }
        self.vad_active
    }
}

/// Computes root-mean-square amplitude in `[0.0, 1.0]` for a slice of normalized PCM samples.
#[inline]
pub fn compute_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = samples
        .iter()
        .map(|&s| {
            let v = s as f64;
            v * v
        })
        .sum();
    ((sum_sq / samples.len() as f64).sqrt() as f32).clamp(0.0, 1.0)
}
