//! Consumer-side playback progress tracker (`SegmentPlaybackTracker`),
//! [`PlaybackTag`] (`Speech` vs `Earcon`), and built-in PTT earcon synthesis.
//!
//! Design invariant (P0):
//! Playback progress is ALWAYS derived from the lock-free ring buffer's monotonic
//! consumer cursor (`RingControl::effective_read_cursor()`), NEVER from producer
//! enqueue timestamps. Pushing 5.4 s of TTS audio instantaneously into the ring
//! buffer reports `played_ms == 0` until the real-time output callback actually
//! consumes those samples.

use std::collections::VecDeque;
use std::f32::consts::{PI, TAU};

/// Semantic tag attached to PCM samples written into the playback ring buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaybackTag {
    /// Synthesized speech belonging to a logical [`furifuri_core::SpeechSegment`].
    Speech { segment_id: String },
    /// Non-speech UI/PTT earcon tone. Flows through the playback ring and AEC3
    /// render reference stream, but NEVER registers in [`SegmentPlaybackTracker`].
    Earcon,
}

/// Built-in enveloped dual-tone PTT / feedback earcons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EarconKind {
    /// Short rising dual-tone cue when PTT capture opens.
    PttStart,
    /// Short falling dual-tone cue when PTT capture stops / commits.
    PttStop,
    /// Soft descending double-tone cue when PTT or playback is cancelled.
    Cancel,
    /// Deterministic gentle attention chime when a tool approval card surfaces (never Live TTS).
    ApprovalPrompt,
}

/// Monotonic consumer-ring sample span occupied by a [`PlaybackTag::Speech`] segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentSpan {
    pub epoch: u64,
    pub segment_id: String,
    /// Inclusive monotonic sample index in the playback ring where this span starts.
    pub start_sample: u64,
    /// Exclusive monotonic sample index in the playback ring where this span ends.
    pub end_sample: u64,
    /// Native output sample rate in Hz corresponding to `[start_sample, end_sample)`.
    pub output_sample_rate_hz: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TrackedSpan {
    span: SegmentSpan,
    /// Samples already played for the same `segment_id` in earlier non-contiguous spans
    /// within the same epoch (e.g., if a network underrun split a single segment).
    prior_samples: u64,
}

/// Consumer-aligned playback cursor snapshot used for L1 captions and barge-in truncation.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PlaybackCursor {
    pub epoch: u64,
    /// Currently playing speech segment ID, or `None` when idle or playing an earcon.
    pub segment_id: Option<String>,
    /// Milliseconds actually consumed by the output callback **within `segment_id`**
    /// (resets to `0` on segment transition).
    pub played_ms: u64,
    /// Whether playback audio is currently active in the output ring/callback.
    pub is_playing: bool,
    /// Speech segment IDs in `epoch` whose queued samples have been fully consumed.
    pub completed_segment_ids: Vec<String>,
}

/// Tracks queued [`PlaybackTag::Speech`] spans in the playback ring's monotonic sample
/// coordinate space and resolves the exact consumer-side [`PlaybackCursor`].
#[derive(Debug, Default)]
pub struct SegmentPlaybackTracker {
    tracked_epoch: u64,
    spans: VecDeque<TrackedSpan>,
    completed_segment_ids: Vec<String>,
    /// Cumulative consumed sample counts for recently completed segments in `tracked_epoch`,
    /// allowing seamless continuation if a subsequent chunk of the same segment arrives after
    /// a brief underrun.
    completed_segment_samples: Vec<(String, u64)>,
}

impl SegmentPlaybackTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Resets all tracked spans and completed segments for a new playback `epoch`.
    ///
    /// Enforces strict monotonicity: stale epochs (`epoch < self.tracked_epoch`) are ignored.
    pub fn reset_for_epoch(&mut self, epoch: u64) {
        if epoch < self.tracked_epoch {
            return;
        }
        self.tracked_epoch = epoch;
        self.spans.clear();
        self.completed_segment_ids.clear();
        self.completed_segment_samples.clear();
    }

    /// Synchronizes completion state against `final_read_cursor` before dropping or
    /// replacing the underlying playback ring buffer (e.g., idle output release or
    /// default-device hot-swap), then clears remaining sample-space spans because the
    /// next ring starts back at cursor `0`.
    ///
    /// Enforces strict monotonicity: stale epochs (`current_epoch < self.tracked_epoch`)
    /// are ignored without rolling back or wiping newer state.
    pub fn sync_and_reset_ring(&mut self, current_epoch: u64, final_read_cursor: u64) {
        if current_epoch < self.tracked_epoch {
            return;
        }
        if current_epoch > self.tracked_epoch {
            self.reset_for_epoch(current_epoch);
            return;
        }
        self.retire_completed_spans(final_read_cursor);
        self.spans.clear();
    }

    /// Records a newly written sample span `[start_sample, end_sample)` for `tag`.
    ///
    /// - [`PlaybackTag::Earcon`] is strictly ignored and never enters the tracker.
    /// - Empty spans (`end_sample <= start_sample`) are ignored.
    /// - Contiguous spans with identical `(epoch, segment_id, output_sample_rate_hz)` are
    ///   coalesced into a single span.
    pub fn record_span(
        &mut self,
        tag: &PlaybackTag,
        epoch: u64,
        start_sample: u64,
        end_sample: u64,
        output_sample_rate_hz: u32,
    ) {
        let PlaybackTag::Speech { segment_id } = tag else {
            return;
        };
        if end_sample <= start_sample || output_sample_rate_hz == 0 {
            return;
        }
        if epoch < self.tracked_epoch {
            return;
        }
        if epoch > self.tracked_epoch {
            self.reset_for_epoch(epoch);
        }

        // If this segment had temporarily finished (network underrun) and a new chunk arrives,
        // un-mark it from `completed_segment_ids` and carry forward its prior sample count.
        let mut prior_samples = 0u64;
        if let Some(pos) = self
            .completed_segment_ids
            .iter()
            .position(|id| id == segment_id)
        {
            self.completed_segment_ids.remove(pos);
        }
        if let Some(pos) = self
            .completed_segment_samples
            .iter()
            .position(|(id, _)| id == segment_id)
        {
            prior_samples = self.completed_segment_samples.remove(pos).1;
        }

        if let Some(last) = self.spans.back_mut()
            && last.span.epoch == epoch
            && last.span.segment_id == *segment_id
            && last.span.output_sample_rate_hz == output_sample_rate_hz
            && last.span.end_sample == start_sample
        {
            last.span.end_sample = end_sample;
            return;
        }

        // Also account for any still-pending earlier non-contiguous span of the same segment
        // (e.g., if an earcon was injected between chunks of the same segment).
        if prior_samples == 0 {
            let pending_same_seg: u64 = self
                .spans
                .iter()
                .filter(|s| s.span.segment_id == *segment_id)
                .map(|s| s.span.end_sample.saturating_sub(s.span.start_sample))
                .sum();
            prior_samples = pending_same_seg;
        }

        self.spans.push_back(TrackedSpan {
            span: SegmentSpan {
                epoch,
                segment_id: segment_id.clone(),
                start_sample,
                end_sample,
                output_sample_rate_hz,
            },
            prior_samples,
        });
    }

    /// Resolves the current consumer-side [`PlaybackCursor`] from `current_epoch`,
    /// `effective_read_cursor`, and `is_playing`.
    ///
    /// Enforces strict monotonicity: a stale `current_epoch < self.tracked_epoch` never
    /// downgrades `tracked_epoch` or clears newer segments, returning an empty cursor.
    pub fn resolve(
        &mut self,
        current_epoch: u64,
        effective_read_cursor: u64,
        is_playing: bool,
    ) -> PlaybackCursor {
        if current_epoch < self.tracked_epoch {
            return PlaybackCursor {
                epoch: current_epoch,
                segment_id: None,
                played_ms: 0,
                is_playing: false,
                completed_segment_ids: Vec::new(),
            };
        }
        if current_epoch > self.tracked_epoch {
            self.reset_for_epoch(current_epoch);
            return PlaybackCursor {
                epoch: current_epoch,
                segment_id: None,
                played_ms: 0,
                is_playing,
                completed_segment_ids: Vec::new(),
            };
        }

        self.retire_completed_spans(effective_read_cursor);

        let (segment_id, played_ms) = match self.spans.front() {
            Some(front) if effective_read_cursor >= front.span.start_sample => {
                let within_span = effective_read_cursor
                    .saturating_sub(front.span.start_sample)
                    .min(front.span.end_sample.saturating_sub(front.span.start_sample));
                let total_samples = front.prior_samples.saturating_add(within_span);
                let rate = u64::from(front.span.output_sample_rate_hz.max(1));
                let ms = total_samples.saturating_mul(1_000) / rate;
                (Some(front.span.segment_id.clone()), ms)
            }
            // Either no speech spans exist or consumer is still playing an earcon that
            // precedes the first queued speech span (`effective_read_cursor < start_sample`).
            _ => (None, 0),
        };

        PlaybackCursor {
            epoch: current_epoch,
            segment_id,
            played_ms,
            is_playing,
            completed_segment_ids: self.completed_segment_ids.clone(),
        }
    }

    fn retire_completed_spans(&mut self, effective_read_cursor: u64) {
        while let Some(front) = self.spans.front() {
            if effective_read_cursor >= front.span.end_sample {
                let done = self.spans.pop_front().expect("checked front");
                let seg_id = done.span.segment_id;
                let total_samples = done
                    .prior_samples
                    .saturating_add(done.span.end_sample.saturating_sub(done.span.start_sample));

                // Only mark completed once no later span in the queue belongs to the same segment.
                let has_more_same_seg = self.spans.iter().any(|s| s.span.segment_id == seg_id);
                if !has_more_same_seg {
                    if !self.completed_segment_ids.contains(&seg_id) {
                        self.completed_segment_ids.push(seg_id.clone());
                    }
                    if let Some(entry) = self
                        .completed_segment_samples
                        .iter_mut()
                        .find(|(id, _)| *id == seg_id)
                    {
                        entry.1 = total_samples;
                    } else {
                        self.completed_segment_samples.push((seg_id, total_samples));
                    }
                }
            } else {
                break;
            }
        }
    }
}

/// Generates a short, click-free dual-frequency enveloped mono PCM earcon.
pub fn synthesize_earcon_pcm(kind: EarconKind, sample_rate_hz: u32) -> Vec<f32> {
    let rate = sample_rate_hz.clamp(8_000, 96_000) as f32;
    let (duration_ms, f1_start, f1_end, f2_ratio, amplitude) = match kind {
        // Gentle rising chime (D5 -> F#5 + octave harmonic)
        EarconKind::PttStart => (75u32, 587.33f32, 739.99f32, 1.5f32, 0.14f32),
        // Gentle falling chime (E5 -> A4 + fifth harmonic)
        EarconKind::PttStop => (75u32, 659.25f32, 440.00f32, 1.5f32, 0.13f32),
        // Soft descending cancel cue (G4 -> D4)
        EarconKind::Cancel => (85u32, 392.00f32, 293.66f32, 1.25f32, 0.12f32),
        // Deterministic attention chime (C5 -> G5 + fifth harmonic) for approval cards
        EarconKind::ApprovalPrompt => (95u32, 523.25f32, 783.99f32, 1.5f32, 0.14f32),
    };

    let total_samples = ((rate * duration_ms as f32) / 1_000.0).round() as usize;
    let total_samples = total_samples.max(32);
    let mut out = Vec::with_capacity(total_samples);

    let mut phase1 = 0.0f32;
    let mut phase2 = 0.0f32;
    for i in 0..total_samples {
        let u = i as f32 / (total_samples.saturating_sub(1).max(1)) as f32;
        // Raised-cosine Hann envelope: smooth 0 -> 1 -> 0 with zero clicks.
        let env = 0.5 * (1.0 - (2.0 * PI * u).cos());
        let freq1 = f1_start + (f1_end - f1_start) * u;
        let freq2 = freq1 * f2_ratio;
        phase1 += TAU * freq1 / rate;
        phase2 += TAU * freq2 / rate;
        let sample = (phase1.sin() * 0.72 + phase2.sin() * 0.28) * env * amplitude;
        out.push(sample);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ring_buffer::spsc_ring;

    /// Verifies P0 consumer-side tracking: pushing 5.4 s of PCM instantaneously into a
    /// 48 kHz ring buffer must report `played_ms == 0` until the consumer actually reads
    /// samples, and `played_ms` must reset to `0` on segment transition.
    #[test]
    fn tracker_prevents_5_4s_producer_ahead_and_resets_across_segments() {
        let rate = 48_000u32;
        let (mut prod, mut cons, ctrl) = spsc_ring(262_144);
        let mut tracker = SegmentPlaybackTracker::new();

        // Producer pushes 5.4 s (259,200 samples) of seg-1 instantaneously.
        let seg1_samples = vec![0.1f32; 259_200];
        let s1_start = prod.write_cursor();
        let written1 = prod.push_slice(&seg1_samples);
        assert_eq!(written1, 259_200);
        let s1_end = prod.write_cursor();
        tracker.record_span(
            &PlaybackTag::Speech {
                segment_id: "seg-1".to_owned(),
            },
            1,
            s1_start,
            s1_end,
            rate,
        );

        // Consumer has NOT read anything yet -> MUST report 0 ms, NOT 5400 ms!
        let c0 = tracker.resolve(1, ctrl.effective_read_cursor(), true);
        assert_eq!(c0.epoch, 1);
        assert_eq!(c0.segment_id.as_deref(), Some("seg-1"));
        assert_eq!(c0.played_ms, 0);
        assert!(c0.completed_segment_ids.is_empty());

        // Consumer reads 480 ms (23,040 samples).
        let mut drain = vec![0.0f32; 23_040];
        assert_eq!(cons.pop_slice(&mut drain), 23_040);
        let c1 = tracker.resolve(1, ctrl.effective_read_cursor(), true);
        assert_eq!(c1.segment_id.as_deref(), Some("seg-1"));
        assert_eq!(c1.played_ms, 480);
        assert!(c1.completed_segment_ids.is_empty());

        // Push seg-2 (500 ms = 24,000 samples) right after seg-1 once space opens up.
        let mut drain_rest = vec![0.0f32; 236_160]; // remaining samples of seg-1
        assert_eq!(cons.pop_slice(&mut drain_rest[..24_000]), 24_000);
        let s2_start = prod.write_cursor();
        let written2 = prod.push_slice(&vec![0.2f32; 24_000]);
        assert_eq!(written2, 24_000);
        tracker.record_span(
            &PlaybackTag::Speech {
                segment_id: "seg-2".to_owned(),
            },
            1,
            s2_start,
            prod.write_cursor(),
            rate,
        );

        // Drain the rest of seg-1 completely.
        assert_eq!(cons.pop_slice(&mut drain_rest[24_000..]), 212_160);
        assert_eq!(ctrl.effective_read_cursor(), 259_200);

        // Exactly at boundary: seg-1 completed, seg-2 active at 0 ms!
        let c_boundary = tracker.resolve(1, ctrl.effective_read_cursor(), true);
        assert_eq!(c_boundary.segment_id.as_deref(), Some("seg-2"));
        assert_eq!(c_boundary.played_ms, 0);
        assert_eq!(c_boundary.completed_segment_ids, vec!["seg-1".to_owned()]);

        // Advance 125 ms (6,000 samples) into seg-2.
        let mut seg2_head = vec![0.0f32; 6_000];
        assert_eq!(cons.pop_slice(&mut seg2_head), 6_000);
        let c2 = tracker.resolve(1, ctrl.effective_read_cursor(), true);
        assert_eq!(c2.segment_id.as_deref(), Some("seg-2"));
        assert_eq!(c2.played_ms, 125);
        assert_eq!(c2.completed_segment_ids, vec!["seg-1".to_owned()]);

        // Finish seg-2 completely.
        let mut seg2_tail = vec![0.0f32; 18_000];
        assert_eq!(cons.pop_slice(&mut seg2_tail), 18_000);
        let c_done = tracker.resolve(1, ctrl.effective_read_cursor(), false);
        assert_eq!(c_done.segment_id, None);
        assert_eq!(c_done.played_ms, 0);
        assert!(!c_done.is_playing);
        assert_eq!(
            c_done.completed_segment_ids,
            vec!["seg-1".to_owned(), "seg-2".to_owned()]
        );
    }

    /// Verifies that `PlaybackTag::Earcon` before, between, and after speech segments
    /// never pollutes `SegmentPlaybackTracker` or misreports an active speech segment.
    #[test]
    fn earcon_tag_never_pollutes_segment_tracker() {
        let rate = 48_000u32;
        let (mut prod, mut cons, ctrl) = spsc_ring(65_536);
        let mut tracker = SegmentPlaybackTracker::new();

        // 1) Leading earcon: 100 ms (4,800 samples).
        let e1_start = prod.write_cursor();
        prod.push_slice(&vec![0.1f32; 4_800]);
        tracker.record_span(&PlaybackTag::Earcon, 3, e1_start, prod.write_cursor(), rate);

        // 2) Speech seg-a: 200 ms (9,600 samples).
        let a_start = prod.write_cursor();
        prod.push_slice(&vec![0.2f32; 9_600]);
        tracker.record_span(
            &PlaybackTag::Speech {
                segment_id: "seg-a".to_owned(),
            },
            3,
            a_start,
            prod.write_cursor(),
            rate,
        );

        // 3) Interstitial earcon: 100 ms (4,800 samples).
        let e2_start = prod.write_cursor();
        prod.push_slice(&vec![0.1f32; 4_800]);
        tracker.record_span(&PlaybackTag::Earcon, 3, e2_start, prod.write_cursor(), rate);

        // 4) Speech seg-b: 200 ms (9,600 samples).
        let b_start = prod.write_cursor();
        prod.push_slice(&vec![0.3f32; 9_600]);
        tracker.record_span(
            &PlaybackTag::Speech {
                segment_id: "seg-b".to_owned(),
            },
            3,
            b_start,
            prod.write_cursor(),
            rate,
        );

        // Mid-way through leading earcon (50 ms = 2,400 samples): NO speech segment active!
        let mut buf = vec![0.0f32; 2_400];
        cons.pop_slice(&mut buf);
        let during_e1 = tracker.resolve(3, ctrl.effective_read_cursor(), true);
        assert_eq!(during_e1.segment_id, None);
        assert_eq!(during_e1.played_ms, 0);
        assert!(during_e1.completed_segment_ids.is_empty());

        // Finish leading earcon + 50 ms of seg-a -> seg-a at 50 ms.
        let mut buf2 = vec![0.0f32; 4_800];
        cons.pop_slice(&mut buf2);
        let during_a = tracker.resolve(3, ctrl.effective_read_cursor(), true);
        assert_eq!(during_a.segment_id.as_deref(), Some("seg-a"));
        assert_eq!(during_a.played_ms, 50);

        // Finish seg-a + 50 ms of interstitial earcon -> seg-a completed, NO active speech!
        let mut buf3 = vec![0.0f32; 9_600];
        cons.pop_slice(&mut buf3);
        let during_e2 = tracker.resolve(3, ctrl.effective_read_cursor(), true);
        assert_eq!(during_e2.segment_id, None);
        assert_eq!(during_e2.played_ms, 0);
        assert_eq!(during_e2.completed_segment_ids, vec!["seg-a".to_owned()]);

        // Finish interstitial earcon + 100 ms of seg-b -> seg-b at 100 ms!
        let mut buf4 = vec![0.0f32; 7_200];
        cons.pop_slice(&mut buf4);
        let during_b = tracker.resolve(3, ctrl.effective_read_cursor(), true);
        assert_eq!(during_b.segment_id.as_deref(), Some("seg-b"));
        assert_eq!(during_b.played_ms, 100);
        assert_eq!(during_b.completed_segment_ids, vec!["seg-a".to_owned()]);

        // Epoch bump (barge-in clear) invalidates prior spans immediately.
        let after_clear = tracker.resolve(4, ctrl.effective_read_cursor(), false);
        assert_eq!(after_clear.epoch, 4);
        assert_eq!(after_clear.segment_id, None);
        assert_eq!(after_clear.played_ms, 0);
        assert!(after_clear.completed_segment_ids.is_empty());
    }

    #[test]
    fn tracker_epoch_is_strictly_monotonic_against_stale_resolve_and_sync() {
        let rate = 48_000u32;
        let mut tracker = SegmentPlaybackTracker::new();

        // Record active span in epoch 5.
        tracker.record_span(
            &PlaybackTag::Speech {
                segment_id: "seg-new".to_owned(),
            },
            5,
            0,
            48_000,
            rate,
        );

        // Stale resolve from older epoch 4 must NOT downgrade `tracked_epoch` or erase epoch 5!
        let stale = tracker.resolve(4, 24_000, true);
        assert_eq!(stale.epoch, 4);
        assert_eq!(stale.segment_id, None);
        assert_eq!(stale.played_ms, 0);
        assert!(!stale.is_playing);
        assert!(stale.completed_segment_ids.is_empty());

        // Stale `sync_and_reset_ring` and `reset_for_epoch` for older epoch 4 must also be no-ops.
        tracker.sync_and_reset_ring(4, 48_000);
        tracker.reset_for_epoch(4);

        // Epoch 5 state must remain completely intact!
        let current = tracker.resolve(5, 12_000, true);
        assert_eq!(current.epoch, 5);
        assert_eq!(current.segment_id.as_deref(), Some("seg-new"));
        assert_eq!(current.played_ms, 250);
        assert!(current.completed_segment_ids.is_empty());
    }

    #[test]
    fn synthesize_earcon_pcm_produces_bounded_click_free_waveforms() {
        for kind in [
            EarconKind::PttStart,
            EarconKind::PttStop,
            EarconKind::Cancel,
            EarconKind::ApprovalPrompt,
        ] {
            let pcm = synthesize_earcon_pcm(kind, 24_000);
            assert!(pcm.len() >= 1_500 && pcm.len() <= 2_500);
            assert!(pcm.first().copied().unwrap().abs() < 1e-4);
            assert!(pcm.last().copied().unwrap().abs() < 1e-4);
            let peak = pcm.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
            assert!(peak > 0.05 && peak <= 0.20, "unexpected peak={peak}");
        }
    }
}
