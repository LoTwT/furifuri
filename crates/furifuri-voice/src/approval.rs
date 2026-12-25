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
    /// Live Tap-to-Latch hands-free microphone capture (strictly forbidden from approving).
    HandsFree,
}

/// Deterministic classification result for spoken approval transcripts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceApprovalDecision {
    /// Explicit short affirmative confirmation via `PhysicalPtt` only.
    Approve,
    /// Explicit batch confirmation granting a per-turn lease for the current ordinary app
    /// (`PhysicalPtt` only; downgraded to `Once` by the host if the pending action is ineligible).
    ApproveAppForTurn,
    /// Explicit cancellation or denial.
    Deny,
    /// Complete new instruction (`> 12` cleaned chars, `PhysicalPtt` only) superseding the approval.
    SupersedeNewTurn,
    /// Short noise, filler, hesitation, adversative pivot, or non-PTT affirmative (keep pending).
    AmbiguousOrNoise,
}

/// Maximum cleaned Unicode character length eligible for `Approve`.
const MAX_APPROVE_CHARS: usize = 10;
/// Maximum cleaned Unicode character length eligible for `ApproveAppForTurn`.
const MAX_APPROVE_APP_FOR_TURN_CHARS: usize = 24;
/// Minimum cleaned Unicode character length (exclusive) for `SupersedeNewTurn` over `PhysicalPtt`.
const SUPERSEDE_MIN_EXCLUSIVE_CHARS: usize = 12;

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

/// Strong explicit denial phrases recognized across short, medium, and longer pure-refusal
/// utterances when no adversative/redirection pivot is present (e.g. `"好…算了别打开"`,
/// `"不要打开这个应用取消吧"`, `"算了吧我不想让你打开这个应用了"`, `"别打开了，我不需要打开这个软件"`).
const STRONG_DENY_SUBSTRINGS_CJK: &[&str] = &[
    "不要",
    "不用",
    "不想",
    "不需要",
    "算了",
    "算啦",
    "算球",
    "取消",
    "拒绝",
    "禁止",
    "切勿",
    "撤回",
    "不行",
    "不可以",
    "不同意",
    "不允许",
    "不批准",
    "别打开",
    "别执行",
    "别继续",
    "别用",
    "别动",
    "别运行",
    "停止",
    "停下",
];

const STRONG_DENY_TOKENS_ASCII: &[&str] = &[
    "no", "nope", "nah", "cancel", "deny", "reject", "stop", "abort", "dont", "not", "never",
];

/// Chinese characters / phrases that forbid `Approve` and `ApproveAppForTurn`
/// (negation, refusal, hesitation, or adversative pivot).
const FORBIDDEN_APPROVE_CJK: &[&str] = &[
    "不", "别", "算了", "算啦", "算球", "慢", "等", "错", "换", "但", "不过", "停", "取消", "拒绝",
    "禁止", "切勿", "撤回",
];

/// ASCII words that forbid `Approve` and `ApproveAppForTurn` (matched on token boundaries so
/// e.g. `"no"` never rejects unrelated substrings, while `"not"` / `"don't"` / `"never"` /
/// `"nah"` / `"but"` / `"wait"` are strictly blocked).
const FORBIDDEN_APPROVE_ASCII_TOKENS: &[&str] = &[
    "no", "not", "dont", "wait", "cancel", "stop", "instead", "but", "nope", "nah", "deny",
    "reject", "abort", "never",
];

/// Adversative / redirection / replacement markers that indicate either an ambiguous pivot
/// (`"好的，不过换成 Safari"`) or a superseding re-instruction (`"不对，我是让你打开 Safari 不是 Mole"`)
/// rather than a pure denial.
const PIVOT_MARKERS_CJK: &[&str] = &[
    "但", "不过", "换", "改", "而是", "等", "慢", "不是", "我是让你", "帮我打开", "给我打开",
];
const PIVOT_TOKENS_ASCII: &[&str] = &[
    "but", "instead", "wait", "actually", "change", "switch", "rather", "else",
];

/// Question, per-step/individual confirmation, and exception/conditional markers that MUST block
/// `ApproveAppForTurn` (preventing e.g. `"每次都确认"`, `"这个都确认吗？"`, `"都确认，除了提交"`,
/// `"why approve all?"` from ever being misclassified as a batch lease grant).
const BATCH_APPROVE_BLOCKERS_CJK: &[&str] = &[
    // Questions
    "吗", "呢", "为什么", "为啥", "怎么", "是否", "谁",
    // Opposite per-step / individual confirmation qualifiers
    "每次", "每步", "每一步", "每个", "逐个", "逐一", "单次", "单独",
    // Exception / conditional qualifiers
    "除了", "除非", "可是", "虽然",
];

const BATCH_APPROVE_BLOCKERS_ASCII_TOKENS: &[&str] = &[
    // Questions
    "why",
    "whether",
    "should",
    "what",
    "who",
    // Opposite per-step / individual confirmation qualifiers
    "every",
    "each",
    "individually",
    "separately",
    // Exception / conditional qualifiers
    "except",
    "unless",
    "only",
];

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

/// Exact or substring CJK batch-confirmation markers eligible for `ApproveAppForTurn`
/// (strictly under `PhysicalPtt`, `<= 24` cleaned chars, with zero forbidden/pivot markers).
const BATCH_APPROVE_CJK_MARKERS: &[&str] = &[
    "后续操作都确认",
    "后续都确认",
    "后面都确认",
    "全部确认",
    "全都确认",
    "都确认",
    "全部允许",
    "全都允许",
    "都允许",
    "全部同意",
    "全都同意",
    "都同意",
    "全部批准",
    "全都批准",
    "都批准",
    "本轮免确认",
    "后续免确认",
    "都免确认",
];

/// Consecutive ASCII token sequences eligible for `ApproveAppForTurn` (word-boundary safe).
const BATCH_APPROVE_ASCII_SEQUENCES: &[&[&str]] = &[
    &["approve", "all"],
    &["allow", "all"],
    &["confirm", "all"],
];

fn contains_ascii_token_sequence(tokens: &[String], seq: &[&str]) -> bool {
    if seq.is_empty() || tokens.len() < seq.len() {
        return false;
    }
    tokens
        .windows(seq.len())
        .any(|win| win.iter().zip(seq.iter()).all(|(t, s)| t == s))
}

fn contains_batch_approve_blocker(raw: &str, norm: &NormalizedTranscript) -> bool {
    if raw.contains('?') || raw.contains('？') {
        return true;
    }
    if BATCH_APPROVE_BLOCKERS_CJK
        .iter()
        .any(|marker| norm.compact.contains(marker))
    {
        return true;
    }
    norm.tokens
        .iter()
        .any(|tok| BATCH_APPROVE_BLOCKERS_ASCII_TOKENS.contains(&tok.as_str()))
}

fn is_batch_approve_for_turn(norm: &NormalizedTranscript) -> bool {
    if BATCH_APPROVE_CJK_MARKERS
        .iter()
        .any(|marker| norm.compact.contains(marker))
    {
        return true;
    }
    BATCH_APPROVE_ASCII_SEQUENCES
        .iter()
        .any(|seq| contains_ascii_token_sequence(&norm.tokens, seq))
}

fn is_exact_deny(norm: &NormalizedTranscript) -> bool {
    DENY_EXACT.contains(&norm.spaced.as_str()) || DENY_EXACT.contains(&norm.compact.as_str())
}

/// Returns `true` for pure denial / cancellation expressions (including 11..=12 char phrases
/// and longer polite refusals like `"算了吧我不想让你打开这个应用了"` or `"please don't open it"`),
/// strictly excluding utterances with adversative/redirection/replacement pivots.
fn is_pure_deny(norm: &NormalizedTranscript) -> bool {
    if is_exact_deny(norm) {
        return true;
    }
    if contains_pivot_marker(norm) {
        return false;
    }
    if STRONG_DENY_SUBSTRINGS_CJK
        .iter()
        .any(|kw| norm.compact.contains(kw))
    {
        return true;
    }
    norm.tokens
        .iter()
        .any(|tok| STRONG_DENY_TOKENS_ASCII.contains(&tok.as_str()))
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

    // Hard security gate (Sunna P0-1 + Phoenix P0-2 + M5 hands-free downgrade):
    // Non-physical-PTT sources (Follow-up VAD & Live HandsFree) can NEVER return
    // `Approve`, `ApproveAppForTurn`, or `SupersedeNewTurn` regardless of transcript.
    if source != VoiceApprovalInputSource::PhysicalPtt {
        return if is_pure_deny(&norm) {
            VoiceApprovalDecision::Deny
        } else {
            VoiceApprovalDecision::AmbiguousOrNoise
        };
    }

    // 1. Exact affirmative whitelist (PhysicalPtt only, <= 10 chars, zero negation/hesitation/pivot).
    if compact_len <= MAX_APPROVE_CHARS
        && !transcript.contains('?')
        && !transcript.contains('？')
        && !contains_forbidden_approve_marker(&norm)
        && !contains_pivot_marker(&norm)
        && (APPROVE_EXACT.contains(&norm.spaced.as_str())
            || APPROVE_EXACT.contains(&norm.compact.as_str()))
    {
        return VoiceApprovalDecision::Approve;
    }

    // 2. Pure denial / cancellation expressions MUST be evaluated BEFORE `ApproveAppForTurn` and
    //    `SupersedeNewTurn` so explicit refusals (e.g. `"取消全部确认"`, `"拒绝都确认"`,
    //    `"never approve all"`, `"nah allow all"`) are never hijacked by batch approval or noise.
    if is_pure_deny(&norm) {
        return VoiceApprovalDecision::Deny;
    }

    // 3. Explicit batch confirmation for the current ordinary app (PhysicalPtt only, <= 24 chars,
    //    no question marks/words, no per-step/exception qualifiers, zero negation/hesitation/pivot).
    //    Evaluated BEFORE `SupersedeNewTurn` so natural 13..=24-char batch confirmations
    //    (e.g. "计算器中的操作我都确认, 你直接把后续操作都执行完。") grant the per-turn lease.
    if compact_len <= MAX_APPROVE_APP_FOR_TURN_CHARS
        && !contains_forbidden_approve_marker(&norm)
        && !contains_pivot_marker(&norm)
        && !contains_batch_approve_blocker(transcript, &norm)
        && is_batch_approve_for_turn(&norm)
    {
        return VoiceApprovalDecision::ApproveAppForTurn;
    }

    // 4. Long complete new instructions (> 12 cleaned chars over PhysicalPtt) supersede the approval.
    if compact_len > SUPERSEDE_MIN_EXCLUSIVE_CHARS {
        return VoiceApprovalDecision::SupersedeNewTurn;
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

    #[test]
    fn r1_medium_and_long_pure_denials_classify_as_deny_without_supersede_or_ambiguous_gap() {
        let pure_refusals = [
            // Long Chinese pure refusals (> 12 chars)
            "算了吧我不想让你打开这个应用了",
            "不用了不要帮我执行这个操作了",
            "别打开了，我不需要打开这个软件",
            // Medium 11..=12 char gap
            "不要打开这个应用取消吧",
            "please cancel",
            // English uncontracted & polite refusals
            "do not open",
            "do not open this app",
            "please don't open it",
            "no please cancel this",
            "no i don't want that",
        ];

        for source in [
            VoiceApprovalInputSource::PhysicalPtt,
            VoiceApprovalInputSource::FollowUpVad,
        ] {
            for text in pure_refusals {
                assert_eq!(
                    classify_voice_approval(text, source),
                    VoiceApprovalDecision::Deny,
                    "pure refusal `{text}` under {source:?} must classify as Deny"
                );
            }
        }

        // Redirection / replacement long instructions MUST still supersede under PhysicalPtt
        // and stay AmbiguousOrNoise under FollowUpVad.
        for redirect in [
            "不对，我是让你打开 Safari 不是 Mole",
            "别打开了，帮我打开 Safari 吧",
            "Actually open Safari instead of Mole please",
            "No, open Safari instead please",
        ] {
            assert_eq!(
                classify_voice_approval(redirect, VoiceApprovalInputSource::PhysicalPtt),
                VoiceApprovalDecision::SupersedeNewTurn,
                "redirect `{redirect}` under PhysicalPtt must classify as SupersedeNewTurn"
            );
            assert_eq!(
                classify_voice_approval(redirect, VoiceApprovalInputSource::FollowUpVad),
                VoiceApprovalDecision::AmbiguousOrNoise,
                "redirect `{redirect}` under FollowUpVad must never approve or supersede"
            );
        }

        // Short ambiguous pivot remains AmbiguousOrNoise.
        assert_eq!(
            classify_voice_approval(
                "好的，不过换成 Safari",
                VoiceApprovalInputSource::PhysicalPtt
            ),
            VoiceApprovalDecision::AmbiguousOrNoise
        );
    }

    #[test]
    fn m4_polish_3_batch_approve_app_for_turn_requires_ptt_and_rejects_negation_and_pivots() {
        let batch_phrases = [
            "都确认",
            "全部确认",
            "后续都确认",
            "后续操作都确认",
            "后面都确认",
            "都允许",
            "全部允许",
            "都同意",
            "全部同意",
            "这个应用都确认",
            "计算器中的操作我都确认",
            "计算器里的后续操作我都确认了",
            "计算器中的操作我都确认, 你直接把后续操作都执行完。",
            "本轮免确认",
            "approve all",
            "Allow all!",
            "confirm all for this app",
        ];

        for phrase in batch_phrases {
            assert_eq!(
                classify_voice_approval(phrase, VoiceApprovalInputSource::PhysicalPtt),
                VoiceApprovalDecision::ApproveAppForTurn,
                "expected ApproveAppForTurn for PhysicalPtt `{phrase}`"
            );
            assert_eq!(
                classify_voice_approval(phrase, VoiceApprovalInputSource::FollowUpVad),
                VoiceApprovalDecision::AmbiguousOrNoise,
                "FollowUpVad must NEVER return ApproveAppForTurn for `{phrase}`"
            );
        }

        // [HIGH-1] Explicit denials containing batch keywords MUST classify as Deny (never hijacked!).
        for deny_with_batch in [
            "取消全部确认",
            "拒绝都确认",
            "算啦都确认取消",
            "禁止全部允许",
            "撤回全部确认",
            "never approve all",
            "nah allow all",
            "不要全部确认",
            "don't approve all",
            "no confirm all",
        ] {
            assert_eq!(
                classify_voice_approval(deny_with_batch, VoiceApprovalInputSource::PhysicalPtt),
                VoiceApprovalDecision::Deny,
                "explicit refusal `{deny_with_batch}` MUST classify as Deny"
            );
        }

        // [HIGH-1] Opposite per-step qualifiers, questions, exception clauses, and pivot traps
        // MUST NEVER classify as Approve or ApproveAppForTurn!
        let traps = [
            "每次都确认",
            "每一步都确认",
            "每个操作都确认",
            "逐个都确认",
            "单次都确认",
            "为什么要全部确认？",
            "这个都确认吗？",
            "都确认呢？",
            "都确认，除了提交",
            "全部允许除非退出",
            "别都确认",
            "全部确认，不过换成 Safari",
            "都确认等一下",
            "都允许但是先慢点",
            "why approve all?",
            "approve all except submit",
            "confirm each one",
            "allow all but wait",
        ];
        for trap in traps {
            let decision = classify_voice_approval(trap, VoiceApprovalInputSource::PhysicalPtt);
            assert_ne!(
                decision,
                VoiceApprovalDecision::ApproveAppForTurn,
                "trap `{trap}` must NEVER classify as ApproveAppForTurn"
            );
            assert_ne!(
                decision,
                VoiceApprovalDecision::Approve,
                "trap `{trap}` must NEVER classify as Approve"
            );
        }
    }

    #[test]
    fn hands_free_voice_source_never_approves_or_supersedes() {
        for phrase in [
            "好",
            "好的",
            "确认",
            "yes",
            "approve",
            "都确认",
            "这轮都允许",
            "帮我打开浏览器查一下今天的天气预报吧",
        ] {
            let decision = classify_voice_approval(phrase, VoiceApprovalInputSource::HandsFree);
            assert_eq!(
                decision,
                VoiceApprovalDecision::AmbiguousOrNoise,
                "hands-free phrase `{phrase}` must NEVER approve or supersede"
            );
        }
        assert_eq!(
            classify_voice_approval("取消", VoiceApprovalInputSource::HandsFree),
            VoiceApprovalDecision::Deny
        );
        assert_eq!(
            classify_voice_approval("cancel", VoiceApprovalInputSource::HandsFree),
            VoiceApprovalDecision::Deny
        );
    }
}
