//! Parameterized progressive sentence chunker emitting [`furifuri_core::SpeechSegment`]s
//! with strictly monotonic UTF-8-aligned anchors.

use std::ops::Range;

use furifuri_core::{
    DEFAULT_FIRST_SENTENCE_MIN_CHARS, MIN_FIRST_SENTENCE_MIN_CHARS, SegmentKind, SpeechSegment,
    VoiceSettings,
};
use serde::{Deserialize, Serialize};

/// Default minimum characters for the first sentence (configurable: 10–20 for Gemini HTTP TTS,
/// 6–12 for OS TTS).
pub const DEFAULT_FIRST_SENTENCE_MAX_CHARS: usize = 40;
/// Default minimum characters for the second and subsequent sentences.
pub const DEFAULT_NEXT_SENTENCE_MIN_CHARS: usize = 30;
/// Default maximum characters for the second and subsequent sentences before forcing a split.
pub const DEFAULT_NEXT_SENTENCE_MAX_CHARS: usize = 70;

/// Parameterized thresholds for [`ProgressiveChunker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkerConfig {
    /// Minimum character count before splitting the first sentence on clause/sentence punctuation.
    pub first_sentence_min_chars: usize,
    /// Upper character cap for the first sentence when no punctuation appears.
    pub first_sentence_max_chars: usize,
    /// Minimum character count before splitting subsequent sentences.
    pub next_sentence_min_chars: usize,
    /// Maximum character count for subsequent sentences before forcing a boundary split.
    pub next_sentence_max_chars: usize,
}

impl Default for ChunkerConfig {
    fn default() -> Self {
        Self {
            first_sentence_min_chars: DEFAULT_FIRST_SENTENCE_MIN_CHARS,
            first_sentence_max_chars: DEFAULT_FIRST_SENTENCE_MAX_CHARS,
            next_sentence_min_chars: DEFAULT_NEXT_SENTENCE_MIN_CHARS,
            next_sentence_max_chars: DEFAULT_NEXT_SENTENCE_MAX_CHARS,
        }
    }
}

impl ChunkerConfig {
    /// Preset tuned for Gemini HTTP TTS (10–20 char first sentence, 30–70 char subsequent).
    pub fn for_gemini_tts() -> Self {
        Self::default()
    }

    /// Preset tuned for low-latency local OS TTS (6–12 char first sentence, 30–70 char subsequent).
    pub fn for_os_tts() -> Self {
        Self {
            first_sentence_min_chars: 8,
            first_sentence_max_chars: 32,
            next_sentence_min_chars: DEFAULT_NEXT_SENTENCE_MIN_CHARS,
            next_sentence_max_chars: DEFAULT_NEXT_SENTENCE_MAX_CHARS,
        }
    }

    /// Derives chunker thresholds from persisted [`VoiceSettings`].
    pub fn from_voice_settings(settings: &VoiceSettings) -> Self {
        Self {
            first_sentence_min_chars: settings
                .first_sentence_min_chars
                .max(MIN_FIRST_SENTENCE_MIN_CHARS),
            ..Self::default()
        }
        .normalized()
    }

    /// Clamps thresholds into consistent non-zero ranges.
    pub fn normalized(mut self) -> Self {
        self.first_sentence_min_chars = self
            .first_sentence_min_chars
            .max(MIN_FIRST_SENTENCE_MIN_CHARS);
        self.first_sentence_max_chars = self
            .first_sentence_max_chars
            .max(self.first_sentence_min_chars);
        self.next_sentence_min_chars = self.next_sentence_min_chars.max(1);
        self.next_sentence_max_chars = self
            .next_sentence_max_chars
            .max(self.next_sentence_min_chars);
        self
    }
}

/// Stateful incremental sentence chunker turning [`crate::sanitizer::SanitizedSpan`] streams into
/// TTS-ready [`SpeechSegment`]s with preserved absolute `generated` UTF-8 byte anchors.
#[derive(Debug, Clone)]
pub struct ProgressiveChunker {
    config: ChunkerConfig,
    turn_id: String,
    buffer: String,
    /// Anchors `(buffer_char_idx, absolute_utf8_byte_offset_in_generated)` for `buffer`.
    anchors: Vec<(u32, usize)>,
    emitted_count: usize,
    next_segment_seq: u64,
}

impl ProgressiveChunker {
    pub fn new(turn_id: impl Into<String>, config: ChunkerConfig) -> Self {
        Self {
            config: config.normalized(),
            turn_id: turn_id.into(),
            buffer: String::new(),
            anchors: Vec::new(),
            emitted_count: 0,
            next_segment_seq: 1,
        }
    }

    pub fn config(&self) -> ChunkerConfig {
        self.config
    }

    pub fn emitted_count(&self) -> usize {
        self.emitted_count
    }

    pub fn pending_text(&self) -> &str {
        &self.buffer
    }

    pub fn pending_char_count(&self) -> usize {
        self.buffer.chars().count()
    }

    pub fn is_empty(&self) -> bool {
        self.buffer.trim().is_empty()
    }

    /// Resets the chunker for a new turn while retaining its [`ChunkerConfig`].
    pub fn reset(&mut self, turn_id: impl Into<String>) {
        self.turn_id = turn_id.into();
        self.buffer.clear();
        self.anchors.clear();
        self.emitted_count = 0;
        self.next_segment_seq = 1;
    }

    /// Clears buffered text without resetting the segment sequence counter.
    pub fn clear_pending(&mut self) {
        self.buffer.clear();
        self.anchors.clear();
    }

    /// Appends a [`crate::sanitizer::SanitizedSpan`] and drains all newly ready [`SpeechSegment`]s.
    pub fn push_sanitized(
        &mut self,
        spoken_text: &str,
        anchors: &[(u32, usize)],
    ) -> Vec<SpeechSegment> {
        if !spoken_text.is_empty() {
            let base_chars = self.buffer.chars().count() as u32;
            self.buffer.push_str(spoken_text);
            for &(c, b) in anchors {
                let shifted_c = base_chars.saturating_add(c);
                if let Some(&(prev_c, prev_b)) = self.anchors.last()
                    && (shifted_c <= prev_c || b <= prev_b)
                {
                    continue;
                }
                self.anchors.push((shifted_c, b));
            }
        }
        self.drain_ready()
    }

    /// Flushes any remaining buffered text as a final [`SpeechSegment`] (e.g. on turn end).
    pub fn flush(&mut self) -> Option<SpeechSegment> {
        if self.buffer.trim().is_empty() {
            self.buffer.clear();
            self.anchors.clear();
            return None;
        }
        let total_chars = self.buffer.chars().count();
        self.split_prefix(total_chars)
    }

    fn drain_ready(&mut self) -> Vec<SpeechSegment> {
        let mut out = Vec::new();
        while let Some(split_chars) = self.find_split_point() {
            if let Some(seg) = self.split_prefix(split_chars) {
                out.push(seg);
            } else {
                break;
            }
        }
        out
    }

    fn find_split_point(&self) -> Option<usize> {
        let chars: Vec<(usize, char)> = self.buffer.char_indices().collect();
        let total = chars.len();
        if total == 0 {
            return None;
        }

        if self.emitted_count == 0 {
            let min_c = self.config.first_sentence_min_chars;
            let max_c = self.config.first_sentence_max_chars;
            if total < min_c {
                return None;
            }

            let scan_limit = total.min(max_c);
            for idx in (min_c - 1)..scan_limit {
                if is_first_sentence_punct(&chars, idx) {
                    let split = consume_trailing_closers(&chars, idx + 1, scan_limit);
                    return Some(self.align_split_to_atomic_boundary(split, min_c, max_c));
                }
            }

            if total >= max_c {
                return Some(self.find_forced_split(&chars, min_c, max_c));
            }
            None
        } else {
            let min_c = self.config.next_sentence_min_chars;
            let max_c = self.config.next_sentence_max_chars;
            if total < min_c {
                return None;
            }

            let scan_limit = total.min(max_c);
            // Prefer sentence-ending punctuation inside `[min_c, max_c]`.
            for idx in (min_c - 1)..scan_limit {
                if is_sentence_end_punct(&chars, idx) {
                    let split = consume_trailing_closers(&chars, idx + 1, scan_limit);
                    return Some(self.align_split_to_atomic_boundary(split, min_c, max_c));
                }
            }

            if total < max_c {
                return None;
            }

            // Reached `max_c`: fall back to clause punctuation inside `[min_c, max_c]`,
            // then any punctuation `<= max_c`, then whitespace, then hard char boundary.
            for idx in (min_c - 1..scan_limit).rev() {
                if is_clause_punct(&chars, idx) {
                    let split = consume_trailing_closers(&chars, idx + 1, scan_limit);
                    return Some(self.align_split_to_atomic_boundary(split, min_c, max_c));
                }
            }
            for idx in (0..min_c.saturating_sub(1)).rev() {
                if is_sentence_end_punct(&chars, idx) || is_clause_punct(&chars, idx) {
                    let split = consume_trailing_closers(&chars, idx + 1, scan_limit);
                    return Some(self.align_split_to_atomic_boundary(split, 1, max_c));
                }
            }

            Some(self.find_forced_split(&chars, min_c, max_c))
        }
    }

    fn find_forced_split(&self, chars: &[(usize, char)], min_c: usize, max_c: usize) -> usize {
        let limit = chars.len().min(max_c);
        // Prefer splitting on ASCII whitespace inside `[min_c, limit]` to preserve English words.
        for idx in (min_c..limit).rev() {
            if chars[idx].1.is_whitespace() {
                return self.align_split_to_atomic_boundary(idx + 1, min_c, max_c);
            }
        }
        // Fallback: whitespace anywhere before `min_c` if the token crossing `limit` is ASCII word.
        if limit < chars.len()
            && chars[limit - 1].1.is_ascii_alphanumeric()
            && chars[limit].1.is_ascii_alphanumeric()
        {
            for idx in (1..min_c).rev() {
                if chars[idx].1.is_whitespace() {
                    return self.align_split_to_atomic_boundary(idx + 1, 1, max_c);
                }
            }
        }
        self.align_split_to_atomic_boundary(limit, min_c, max_c)
    }

    /// Avoids splitting through the middle of an atomic replacement token (e.g. `"这个链接"` or
    /// `"agent_host.rs"`) whose anchors only appear at its start and end.
    fn align_split_to_atomic_boundary(&self, target: usize, min_c: usize, _max_c: usize) -> usize {
        if self.anchors.is_empty() || target == 0 {
            return target;
        }
        let target_u32 = target as u32;
        if self.anchors.iter().any(|&(c, _)| c == target_u32) {
            return target;
        }
        // Find surrounding anchor pair `(prev_c, _) < target < (next_c, _)`.
        let prev = self.anchors.iter().rev().find(|&&(c, _)| c < target_u32);
        let next = self.anchors.iter().find(|&&(c, _)| c > target_u32);
        if let (Some(&(prev_c, _)), Some(&(next_c, _))) = (prev, next) {
            // If `next_c - prev_c > 1`, `target` falls inside a multi-char atomic span.
            if next_c - prev_c > 1 {
                if (prev_c as usize) >= min_c && prev_c > 0 {
                    return prev_c as usize;
                }
                let total = self.buffer.chars().count();
                if (next_c as usize) <= total {
                    return next_c as usize;
                }
            }
        }
        target
    }

    fn split_prefix(&mut self, split_chars: usize) -> Option<SpeechSegment> {
        let total_chars = self.buffer.chars().count();
        let split_chars = split_chars.min(total_chars);
        if split_chars == 0 {
            return None;
        }

        let split_byte = char_idx_to_byte_idx(&self.buffer, split_chars);
        let left_raw = self.buffer[..split_byte].to_owned();
        let right_raw = self.buffer[split_byte..].to_owned();

        let left_lead_chars = left_raw
            .chars()
            .take_while(|c| c.is_whitespace())
            .count();
        let left_trimmed = left_raw.trim();
        let left_kept_chars = left_trimmed.chars().count();
        let left_end_char = (left_lead_chars + left_kept_chars) as u32;
        let left_lead_u32 = left_lead_chars as u32;

        let right_lead_chars = right_raw
            .chars()
            .take_while(|c| c.is_whitespace())
            .count();
        let right_trimmed = right_raw.trim_start().to_owned();
        let right_start_char = (split_chars + right_lead_chars) as u32;

        // Partition and re-index anchors while preserving strict monotonicity.
        let mut left_anchors: Vec<(u32, usize)> = Vec::new();
        let mut right_anchors: Vec<(u32, usize)> = Vec::new();
        let mut boundary_byte: Option<usize> = None;

        for &(c, b) in &self.anchors {
            if c <= left_end_char {
                boundary_byte = Some(b);
                if c >= left_lead_u32 {
                    let new_c = c - left_lead_u32;
                    if left_anchors
                        .last()
                        .is_none_or(|&(pc, pb)| new_c > pc && b > pb)
                    {
                        left_anchors.push((new_c, b));
                    }
                }
            } else if c < right_start_char {
                boundary_byte = Some(b);
            } else {
                let new_c = c - right_start_char;
                if right_anchors
                    .last()
                    .is_none_or(|&(pc, pb)| new_c > pc && b > pb)
                {
                    right_anchors.push((new_c, b));
                }
            }
        }

        // Ensure the remaining buffer starts cleanly from `(0, start_byte)` if non-empty.
        if !right_trimmed.is_empty() {
            if let (Some(b), Some(&(first_c, first_b))) = (boundary_byte, right_anchors.first())
                && first_c > 0
                && b < first_b
            {
                right_anchors.insert(0, (0, b));
            }
        } else {
            right_anchors.clear();
        }

        self.buffer = right_trimmed;
        self.anchors = right_anchors;

        if left_trimmed.is_empty() {
            return None;
        }

        let source: Option<Range<usize>> = match (left_anchors.first(), left_anchors.last()) {
            (Some(&(_, start)), Some(&(_, end))) if end >= start => Some(start..end),
            _ => None,
        };

        let seq = self.next_segment_seq;
        self.next_segment_seq += 1;
        self.emitted_count += 1;

        Some(SpeechSegment {
            segment_id: format!("{}-seg-{seq}", self.turn_id),
            turn_id: self.turn_id.clone(),
            kind: SegmentKind::Verbatim,
            source,
            spoken_text: left_trimmed.to_owned(),
            anchors: left_anchors,
        })
    }
}

fn char_idx_to_byte_idx(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(byte_idx, _)| byte_idx)
        .unwrap_or(s.len())
}

fn consume_trailing_closers(chars: &[(usize, char)], mut idx: usize, limit: usize) -> usize {
    while idx < limit {
        if matches!(
            chars[idx].1,
            '”' | '’' | '」' | '』' | '）' | '】' | '》' | '"' | '\'' | ')' | ']'
        ) {
            idx += 1;
        } else {
            break;
        }
    }
    idx
}

fn is_first_sentence_punct(chars: &[(usize, char)], idx: usize) -> bool {
    is_sentence_end_punct(chars, idx) || is_clause_punct(chars, idx)
}

fn is_sentence_end_punct(chars: &[(usize, char)], idx: usize) -> bool {
    let ch = chars[idx].1;
    match ch {
        '。' | '！' | '？' | '!' | '?' | '\n' => true,
        '.' => is_delimiting_ascii_period(chars, idx),
        _ => false,
    }
}

fn is_clause_punct(chars: &[(usize, char)], idx: usize) -> bool {
    let ch = chars[idx].1;
    match ch {
        '，' | '；' | '、' | ';' => true,
        ',' => is_delimiting_ascii_comma(chars, idx),
        _ => false,
    }
}

/// Distinguishes sentence-ending `.` from decimal numbers (`3.14`), versions (`v0.10.0`),
/// filenames (`router.rs`), and ellipses (`...`). In streaming mode (`next == None`), defers
/// a trailing `.` until the next chunk arrives (`flush()` handles turn completion).
fn is_delimiting_ascii_period(chars: &[(usize, char)], idx: usize) -> bool {
    let next = chars.get(idx + 1).map(|&(_, c)| c);
    match next {
        None => false,
        Some(c) if c.is_ascii_alphanumeric() => false,
        Some('.') => false, // Avoid splitting mid-ellipsis `...` until the final dot.
        _ => true,
    }
}

/// Distinguishes clause `,` from thousands separators (`1,000`). In streaming mode, defers a
/// trailing `,` immediately after a digit (`"5,"` + `"000"`) until the next chunk arrives.
fn is_delimiting_ascii_comma(chars: &[(usize, char)], idx: usize) -> bool {
    let prev = idx.checked_sub(1).and_then(|i| chars.get(i)).map(|&(_, c)| c);
    let next = chars.get(idx + 1).map(|&(_, c)| c);
    !(prev.is_some_and(|c| c.is_ascii_digit())
        && (next.is_none() || next.is_some_and(|c| c.is_ascii_digit())))
}
