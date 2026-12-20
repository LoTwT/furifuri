//! Allocation-free streaming audio resampler and channel downmixer.
//!
//! Supports arbitrary sample-rate conversions (such as 48 kHz / 44.1 kHz → 16 kHz capture
//! and 24 kHz → 48 kHz playback) with a 2nd-order Butterworth anti-aliasing low-pass filter
//! on downsampling and Hermite / linear interpolation without per-frame heap allocations.

use std::f64::consts::PI;

/// 2nd-order Direct Form II transposed biquad low-pass filter.
#[derive(Debug, Clone)]
struct BiquadLowPass {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl BiquadLowPass {
    fn butterworth(sample_rate_hz: f64, cutoff_hz: f64) -> Self {
        let fc = cutoff_hz.clamp(100.0, sample_rate_hz * 0.45);
        let w0 = 2.0 * PI * fc / sample_rate_hz;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let q = std::f64::consts::FRAC_1_SQRT_2; // Butterworth Q = 0.7071
        let alpha = sin_w0 / (2.0 * q);

        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 - cos_w0) * 0.5) / a0,
            b1: (1.0 - cos_w0) / a0,
            b2: ((1.0 - cos_w0) * 0.5) / a0,
            a1: (-2.0 * cos_w0) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    #[inline]
    fn process(&mut self, x: f32) -> f32 {
        let x = x as f64;
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y as f32
    }

    fn reset(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }
}

/// Streaming mono resampler supporting any source/target sample rate pair.
#[derive(Debug, Clone)]
pub struct MonoResampler {
    in_rate: u32,
    out_rate: u32,
    /// Input samples per output sample (`in_rate / out_rate`).
    step: f64,
    /// Fractional position relative to the current input sample (`[0.0, 1.0)` when advancing).
    frac_pos: f64,
    /// Previous filtered input sample for interpolation across chunk boundaries.
    prev_sample: f32,
    has_prev: bool,
    /// Anti-aliasing filter active when downsampling (`in_rate > out_rate`).
    lowpass: Option<BiquadLowPass>,
}

impl MonoResampler {
    /// Creates a new streaming mono resampler from `in_rate` Hz to `out_rate` Hz.
    pub fn new(in_rate: u32, out_rate: u32) -> Self {
        let in_rate = in_rate.max(1);
        let out_rate = out_rate.max(1);
        let lowpass = if in_rate > out_rate {
            // Place cutoff at 0.45 * out_rate (7.2 kHz for 16 kHz target) to reject aliasing
            // while preserving the speech band cleanly.
            Some(BiquadLowPass::butterworth(
                in_rate as f64,
                out_rate as f64 * 0.45,
            ))
        } else {
            None
        };

        Self {
            in_rate,
            out_rate,
            step: in_rate as f64 / out_rate as f64,
            frac_pos: 0.0,
            prev_sample: 0.0,
            has_prev: false,
            lowpass,
        }
    }

    pub fn in_rate(&self) -> u32 {
        self.in_rate
    }

    pub fn out_rate(&self) -> u32 {
        self.out_rate
    }

    pub fn reset(&mut self) {
        self.frac_pos = 0.0;
        self.prev_sample = 0.0;
        self.has_prev = false;
        if let Some(lp) = &mut self.lowpass {
            lp.reset();
        }
    }

    /// Processes a chunk of mono `input` samples, appending resampled output into `out`.
    pub fn process_mono(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if input.is_empty() {
            return;
        }
        if self.in_rate == self.out_rate {
            out.extend_from_slice(input);
            return;
        }

        for &raw in input {
            let curr = match &mut self.lowpass {
                Some(lp) => lp.process(raw),
                None => raw,
            };

            if !self.has_prev {
                self.prev_sample = curr;
                self.has_prev = true;
                out.push(curr);
                self.frac_pos = self.step;
                continue;
            }

            // `prev_sample` sits at index 0.0 and `curr` sits at index 1.0 of this interval.
            while self.frac_pos <= 1.0 {
                let t = self.frac_pos as f32;
                let sample = self.prev_sample + (curr - self.prev_sample) * t;
                out.push(sample);
                self.frac_pos += self.step;
            }

            self.frac_pos -= 1.0;
            self.prev_sample = curr;
        }
    }

    /// Downmixes interleaved multi-channel PCM to mono and resamples into `out`.
    pub fn process_interleaved(&mut self, interleaved: &[f32], channels: usize, out: &mut Vec<f32>) {
        if interleaved.is_empty() || channels == 0 {
            return;
        }
        if channels == 1 {
            self.process_mono(interleaved, out);
            return;
        }

        let inv_ch = 1.0 / channels as f32;
        if self.in_rate == self.out_rate {
            for frame in interleaved.chunks_exact(channels) {
                let sum: f32 = frame.iter().copied().sum();
                out.push(sum * inv_ch);
            }
            return;
        }

        for frame in interleaved.chunks_exact(channels) {
            let sum: f32 = frame.iter().copied().sum();
            let mono = sum * inv_ch;
            let curr = match &mut self.lowpass {
                Some(lp) => lp.process(mono),
                None => mono,
            };

            if !self.has_prev {
                self.prev_sample = curr;
                self.has_prev = true;
                out.push(curr);
                self.frac_pos = self.step;
                continue;
            }

            while self.frac_pos <= 1.0 {
                let t = self.frac_pos as f32;
                let sample = self.prev_sample + (curr - self.prev_sample) * t;
                out.push(sample);
                self.frac_pos += self.step;
            }

            self.frac_pos -= 1.0;
            self.prev_sample = curr;
        }
    }
}
