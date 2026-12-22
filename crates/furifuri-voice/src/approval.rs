//! Deterministic, zero-LLM, fail-closed voice approval classifier.
//!
//! Security invariants (Sunna P0-1 + Phoenix P0-2):
//! - `VoiceApprovalDecision::Approve` may ONLY be returned when
//!   `source == VoiceApprovalInputSource::PhysicalPtt`. Under `FollowUpVad`, NO transcript
//!   (not even `"好的"` / `"确认"` / `"yes"`) can ever produce `Approve` or `SupersedeNewTurn`;
//!   only `Deny` or `AmbiguousOrNoise` is permitted.
//! - `Approve` requires a closed exact affirmative whitelist match with cleaned length `<= 10`
//!   Unicode scalar values AND zero negation, hesitation, or adversative pivot tokens.
//! - Long utterances (`> 12` cleaned Unicode characters) over `PhysicalPtt` classify as
//!   `SupersedeNewTurn` so the host denies the pending approval and routes the full instruction
//!   as a fresh voice turn.
//! - Everything else fails closed to `AmbiguousOrNoise`, leaving the approval pending without
//!   killing the turn.

use serde::{Deserialize, Serialize};

/// Input source modality for a spoken approval candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceApprovalInputSource {
    /// Physical push-to-talk key press bound to a specific pending approval at `keyDown`.
    PhysicalPtt,
    /// Hands-free VAD / Follow-up microphone capture (strictly forbidden from approving).
    FollowUpVad,
}

/// Deterministic classification result for spoken approval transcripts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceApprovalDecision {
    /// Explicit short affirmative confirmation via `PhysicalPtt` only.
    Approve,
    /// Explicit cancellation or denial.
    Deny,
    /// Complete new instruction (`> 12` cleaned chars, `PhysicalPtt` only) superseding the approval.
    SupersedeNewTurn,
    /// Short noise, filler, hesitation, adversative pivot, or non-PTT affirmative (keep pending).
    AmbiguousOrNoise,
}

/// Maximum cleaned Unicode character length eligible for `Approve`.
const MAX_APPROVE_CHARS: usize = 10;
/// Minimum cleaned Unicode character length (exclusive) for `SupersedeNewTurn` over `PhysicalPtt`.
const SUPERSEDE_MIN_EXCLUSIVE_CHARS: usize = 12;
/// Maximum cleaned Unicode character length for short predominant-negation `Deny` fallback.
const MAX_SHORT_DENY_CHARS: usize = 10;

/// Closed exact whitelist of affirmative phrases (normalized lowercase, single ASCII space).
const APPROVE_EXACT: &[&str] = &[
    // Chinese
    "好",
    "好的",
    "可以",
    "行",
    "确认",
    "批准",
    "允许",
    "同意",
    "打开",
    "打开吧",
    "继续",
    "执行",
    "好的吧",
    "可以吧",
    "行吧",
    "确认吧",
    "继续吧",
    "执行吧",
    "同意吧",
    // English
    "yes",
    "ok",
    "okay",
    "allow",
    "approve",
    "confirm",
    "go ahead",
    "sure",
];

/// Closed exact list of explicit short denial/cancellation phrases.
const DENY_EXACT: &[&str] = &[
    // Chinese
    "不",
    "不要",
    "不用",
    "算了",
    "算了吧",
    "取消",
    "取消吧",
    "拒绝",
    "拒绝吧",
    "不行",
    "不可以",
    "不同意",
    "不允许",
    "不批准",
    "不确认",
    "不好",
    "别",
    "别了",
    "别打开",
    "别执行",
    "别继续",
    "不要打开",
    "不用打开",
    "不要执行",
    "不用执行",
    "停",
    "停止",
    "停下",
    // English (apostrophes stripped during normalization: "don't" -> "dont")
    "no",
    "nope",
    "nah",
    "cancel",
    "deny",
    "reject",
    "stop",
    "abort",
    "dont",
    "do not",
    "cancel it",
    "stop it",
    "deny it",
];

/// Strong explicit denial phrases recognized inside short (`<= 10` char) negation utterances
/// when no adversative/alternative pivot is present (e.g. `"好…算了别打开"`).
const STRONG_SHORT_DENY_SUBSTRINGS_CJK: &[&str] = &[
    "不要",
    "不用",
    "算了",
    "取消",
    "拒绝",
    "不行",
    "别打开",
    "别执行",
    "别继续",
    "停止",
    "停下",
];

const STRONG_SHORT_DENY_TOKENS_ASCII: &[&str] = &[
    "no", "nope", "cancel", "deny", "reject", "stop", "abort", "dont",
];

/// Chinese characters / phrases that forbid `Approve` (negation, hesitation, or adversative pivot).
const FORBIDDEN_APPROVE_CJK: &[&str] = &[
    "不", "别", "算", "慢", "等", "错", "换", "但", "不过", "停",
];

/// ASCII words that forbid `Approve` (matched on token boundaries so e.g. `"no"` never rejects
/// unrelated substrings, while `"not"` / `"don't"` / `"but"` / `"wait"` are strictly blocked).
const FORBIDDEN_APPROVE_ASCII_TOKENS: &[&str] = &[
    "no", "not", "dont", "wait", "cancel", "stop", "instead", "but", "nope", "deny", "reject",
    "abort",
];

/// Adversative / redirection markers that indicate an ambiguous pivot rather than a pure short deny
/// (e.g. `"好的，不过换成 Safari"` stays `AmbiguousOrNoise`).
const PIVOT_MARKERS_CJK: &[&str] = &["但", "不过", "换", "改", "而是", "等", "慢"];
const PIVOT_TOKENS_ASCII: &[&str] = &["but", "instead", "wait", "actually", "change", "switch"];

struct NormalizedTranscript {
    /// Lowercase text with punctuation stripped and ASCII whitespace collapsed to single spaces.
    spaced: String,
    /// Lowercase text with all whitespace and punctuation removed (for exact char-count bounds).
    compact: String,
    /// ASCII whitespace-separated tokens from `spaced`.
    tokens: Vec<String>,
}

fn is_strippable_punctuation(ch: char) -> bool {
    matches!(
        ch,
        '，' | '。'
            | '！'
            | '？'
            | '、'
            | ','
            | '.'
            | '!'
            | '?'
            | '…'
            | '~'
            | '～'
            | '「'
            | '」'
            | '『'
            | '』'
            | '“'
            | '”'
            | '‘'
            | '’'
            | '"'
            | '\''
            | '('
            | ')'
            | '（'
            | '）'
            | '['
            | ']'
            | '【'
            | '】'
            | '《'
            | '》'
            | '：'
            | ':'
            | '；'
            | ';'
            | '·'
            | '—'
            | '–'
            | '-'
            | '_'
            | '/'
            | '\\'
            | '`'
    )
}

fn normalize_transcript(raw: &str) -> NormalizedTranscript {
    let mut spaced = String::with_capacity(raw.len());
    let mut compact = String::with_capacity(raw.len());
    let mut last_was_space = true;

    for ch in raw.chars() {
        if ch == '\'' || ch == '’' {
            // Join contractions (`don't` -> `dont`) without splitting into two tokens.
            continue;
        }
        if ch.is_whitespace() || is_strippable_punctuation(ch) {
            if !last_was_space {
                spaced.push(' ');
                last_was_space = true;
            }
            continue;
        }
        for lower in ch.to_lowercase() {
            spaced.push(lower);
            compact.push(lower);
            last_was_space = false;
        }
    }

    let spaced = spaced.trim().to_owned();
    let tokens = spaced
        .split_whitespace()
        .map(ToOwned::to_owned)
        .collect::<Vec<_>>();

    NormalizedTranscript {
        spaced,
        compact,
        tokens,
    }
}

fn contains_forbidden_approve_marker(norm: &NormalizedTranscript) -> bool {
    if FORBIDDEN_APPROVE_CJK
        .iter()
        .any(|marker| norm.compact.contains(marker))
    {
        return true;
    }
    norm.tokens
        .iter()
        .any(|tok| FORBIDDEN_APPROVE_ASCII_TOKENS.contains(&tok.as_str()))
}

fn contains_pivot_marker(norm: &NormalizedTranscript) -> bool {
    if PIVOT_MARKERS_CJK
        .iter()
        .any(|marker| norm.compact.contains(marker))
    {
        return true;
    }
    norm.tokens
        .iter()
        .any(|tok| PIVOT_TOKENS_ASCII.contains(&tok.as_str()))
}

fn is_exact_deny(norm: &NormalizedTranscript) -> bool {
    DENY_EXACT.contains(&norm.spaced.as_str()) || DENY_EXACT.contains(&norm.compact.as_str())
}

fn is_short_predominant_deny(norm: &NormalizedTranscript, compact_len: usize) -> bool {
    if compact_len == 0 || compact_len > MAX_SHORT_DENY_CHARS {
        return false;
    }
    if contains_pivot_marker(norm) {
        return false;
    }
    if STRONG_SHORT_DENY_SUBSTRINGS_CJK
        .iter()
        .any(|kw| norm.compact.contains(kw))
    {
        return true;
    }
    norm.tokens
        .iter()
        .any(|tok| STRONG_SHORT_DENY_TOKENS_ASCII.contains(&tok.as_str()))
}

/// Classifies a spoken transcript against a pending tool approval using closed, deterministic,
/// fail-closed rules.
pub fn classify_voice_approval(
    transcript: &str,
    source: VoiceApprovalInputSource,
) -> VoiceApprovalDecision {
    let norm = normalize_transcript(transcript);
    let compact_len = norm.compact.chars().count();
    if compact_len == 0 {
        return VoiceApprovalDecision::AmbiguousOrNoise;
    }

    // Hard security gate (Sunna P0-1 + Phoenix P0-2):
    // Follow-up VAD can NEVER return `Approve` or `SupersedeNewTurn` regardless of transcript.
    if source == VoiceApprovalInputSource::FollowUpVad {
        return if is_exact_deny(&norm) || is_short_predominant_deny(&norm, compact_len) {
            VoiceApprovalDecision::Deny
        } else {
            VoiceApprovalDecision::AmbiguousOrNoise
        };
    }

    // 1. Exact affirmative whitelist (PhysicalPtt only, <= 10 chars, zero negation/hesitation/pivot).
    if compact_len <= MAX_APPROVE_CHARS
        && !contains_forbidden_approve_marker(&norm)
        && (APPROVE_EXACT.contains(&norm.spaced.as_str())
            || APPROVE_EXACT.contains(&norm.compact.as_str()))
    {
        return VoiceApprovalDecision::Approve;
    }

    // 2. Exact explicit denial short phrases.
    if is_exact_deny(&norm) {
        return VoiceApprovalDecision::Deny;
    }

    // 3. Long complete new instructions (> 12 cleaned chars over PhysicalPtt) supersede the approval.
    if compact_len > SUPERSEDE_MIN_EXCLUSIVE_CHARS {
        return VoiceApprovalDecision::SupersedeNewTurn;
    }

    // 4. Short predominantly-negative phrases without redirection pivots (e.g. `"好…算了别打开"`).
    if is_short_predominant_deny(&norm, compact_len) {
        return VoiceApprovalDecision::Deny;
    }

    // 5. Fail-closed fallback: keep approval pending without killing the turn.
    VoiceApprovalDecision::AmbiguousOrNoise
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn physical_ptt_approves_closed_chinese_and_english_whitelist() {
        let cases = [
            "好",
            "好的",
            "好的！",
            "  可以。 ",
            "行",
            "确认",
            "批准",
            "允许",
            "同意",
            "打开",
            "打开吧！",
            "继续",
            "执行",
            "yes",
            "YES!",
            "ok",
            "Okay.",
            "allow",
            "approve",
            "confirm",
            "Go ahead!",
            "sure~",
            "「确认」",
        ];

        for text in cases {
            assert_eq!(
                classify_voice_approval(text, VoiceApprovalInputSource::PhysicalPtt),
                VoiceApprovalDecision::Approve,
                "expected Approve for PhysicalPtt input `{text}`"
            );
        }
    }

    #[test]
    fn follow_up_vad_never_approves_or_supersedes_even_on_explicit_affirmatives() {
        let blocked = [
            "好",
            "好的",
            "确认",
            "批准",
            "允许",
            "同意",
            "打开",
            "yes",
            "ok",
            "okay",
            "confirm",
            "go ahead",
            "不对，我是让你打开 Safari 不是 Mole",
        ];

        for text in blocked {
            let decision = classify_voice_approval(text, VoiceApprovalInputSource::FollowUpVad);
            assert_eq!(
                decision,
                VoiceApprovalDecision::AmbiguousOrNoise,
                "FollowUpVad MUST never approve or supersede `{text}` (got {decision:?})"
            );
        }
    }

    #[test]
    fn chinese_and_english_denials_work_for_both_ptt_and_vad() {
        let denials = [
            "不",
            "不要",
            "不用",
            "算了",
            "取消",
            "拒绝",
            "不行",
            "别打开",
            "别执行",
            "停",
            "停止",
            "no",
            "nope",
            "cancel",
            "deny",
            "reject",
            "stop",
            "abort",
            "don't",
            "Don't!",
            "do not",
        ];

        for source in [
            VoiceApprovalInputSource::PhysicalPtt,
            VoiceApprovalInputSource::FollowUpVad,
        ] {
            for text in denials {
                assert_eq!(
                    classify_voice_approval(text, source),
                    VoiceApprovalDecision::Deny,
                    "expected Deny for `{text}` under {source:?}"
                );
            }
        }
    }

    #[test]
    fn negation_and_adversative_traps_never_approve() {
        // Explicit pivot sentence stays AmbiguousOrNoise (keeps approval card pending).
        assert_eq!(
            classify_voice_approval(
                "好的，不过换成 Safari",
                VoiceApprovalInputSource::PhysicalPtt
            ),
            VoiceApprovalDecision::AmbiguousOrNoise
        );

        // Self-correction to cancel must NEVER be classified as Approve.
        let self_cancel =
            classify_voice_approval("好…算了别打开", VoiceApprovalInputSource::PhysicalPtt);
        assert_ne!(self_cancel, VoiceApprovalDecision::Approve);
        assert_eq!(self_cancel, VoiceApprovalDecision::Deny);

        // Hesitation / wait / negation traps.
        for trap in [
            "等一下",
            "慢点",
            "好的但是等等",
            "ok wait",
            "yes but no",
            "not ok",
            "no, wait",
            "confirm? wait",
            "行吧不对",
        ] {
            let decision = classify_voice_approval(trap, VoiceApprovalInputSource::PhysicalPtt);
            assert_ne!(
                decision,
                VoiceApprovalDecision::Approve,
                "trap `{trap}` must NEVER be classified as Approve"
            );
        }
    }

    #[test]
    fn long_new_instruction_over_physical_ptt_supersedes_pending_approval() {
        assert_eq!(
            classify_voice_approval(
                "不对，我是让你打开 Safari 不是 Mole",
                VoiceApprovalInputSource::PhysicalPtt
            ),
            VoiceApprovalDecision::SupersedeNewTurn
        );
        assert_eq!(
            classify_voice_approval(
                "帮我改成打开终端并检查一下当前分支状态",
                VoiceApprovalInputSource::PhysicalPtt
            ),
            VoiceApprovalDecision::SupersedeNewTurn
        );
        assert_eq!(
            classify_voice_approval(
                "Actually open Safari instead of Mole please",
                VoiceApprovalInputSource::PhysicalPtt
            ),
            VoiceApprovalDecision::SupersedeNewTurn
        );
    }

    #[test]
    fn short_noise_fillers_and_punctuation_fail_closed_to_ambiguous() {
        for noise in ["", "   ", "。。。！？", "嗯？", "啊", "呃", "哦", "hmm", "uh"] {
            assert_eq!(
                classify_voice_approval(noise, VoiceApprovalInputSource::PhysicalPtt),
                VoiceApprovalDecision::AmbiguousOrNoise,
                "noise `{noise}` should remain AmbiguousOrNoise"
            );
            assert_eq!(
                classify_voice_approval(noise, VoiceApprovalInputSource::FollowUpVad),
                VoiceApprovalDecision::AmbiguousOrNoise,
                "noise `{noise}` under VAD should remain AmbiguousOrNoise"
            );
        }
    }
}
