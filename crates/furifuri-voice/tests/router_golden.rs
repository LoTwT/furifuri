//! Offline deterministic Golden Trace tests for `furifuri-voice` M2-PR2:
//! - `SpeakableSanitizer` rules, non-speakable block detection, and strict UTF-8 anchors
//! - `ProgressiveChunker` parameterized thresholds and anchor alignment
//! - `ProgressiveSpeechRouter` FastTrack / Guarded / Tail Handoff / 600ms StatusHint /
//!   3-position safety valve / Lagged protection / conservative barge-in `spoken_until`
//! - `FollowUpController` deterministic clock, Bluetooth mic vs output gating, external media
//!   guard, near-field RMS filter, and local 10ms VAD onset (>=300ms) + hangover (>=700ms).

use std::sync::{Arc, Mutex};

use furifuri_core::{
    AgentEvent, AudioTransport, BlockKind, BlockRole, CancelPolicy, FollowUpEnvironment,
    InputProvenance, MediaActivity, OutputSafetyMode, SegmentKind, SpeechMode, SpeechSegment,
    floor_char_boundary,
};
use furifuri_voice::chunker::{ChunkerConfig, ProgressiveChunker};
use furifuri_voice::error::VoiceError;
use furifuri_voice::follow_up::{
    EndOfSpeechReason, FollowUpAction, FollowUpConfig, FollowUpController, FollowUpSkipReason,
    FollowUpState,
};
use furifuri_voice::router::{
    DEFAULT_CODE_BRIDGE_PHRASE, DEFAULT_TABLE_BRIDGE_PHRASE, DEFAULT_TAIL_FALLBACK_BRIDGE_PHRASE,
    ProgressiveSpeechRouter, RouterAction, SpeechLane, SpeechRouterConfig, TurnSpeechContext,
};
use furifuri_voice::sanitizer::{SanitizerConfig, SpeakableSanitizer};
use furifuri_voice::traits::{MockVoiceClock, TailSummarizer, VoiceClock};
use furifuri_voice::types::{PlaybackCursor, TailSummaryRequest};
use futures_util::future::BoxFuture;
use tokio_util::sync::CancellationToken;

fn assert_anchors_valid(raw: &str, base_offset: usize, spoken: &str, anchors: &[(u32, usize)]) {
    let max_chars = spoken.chars().count() as u32;
    for win in anchors.windows(2) {
        assert!(
            win[0].0 < win[1].0,
            "spoken_char_idx must be strictly monotonic: {:?} vs {:?}",
            win[0],
            win[1]
        );
        assert!(
            win[0].1 < win[1].1,
            "raw byte offset must be strictly monotonic: {:?} vs {:?}",
            win[0],
            win[1]
        );
    }
    for &(c, abs_b) in anchors {
        assert!(
            c <= max_chars,
            "anchor char idx {c} exceeds spoken char count {max_chars} for {spoken:?}"
        );
        assert!(
            abs_b >= base_offset,
            "anchor byte {abs_b} precedes base_offset {base_offset}"
        );
        let local = abs_b - base_offset;
        assert!(
            local <= raw.len(),
            "anchor local byte {local} exceeds raw len {}",
            raw.len()
        );
        assert!(
            raw.is_char_boundary(local),
            "anchor byte {local} is not a UTF-8 char boundary in {raw:?}"
        );
        assert_eq!(floor_char_boundary(raw, local), local);
    }
}

fn collect_segments(actions: &[RouterAction]) -> Vec<SpeechSegment> {
    actions
        .iter()
        .filter_map(|a| match a {
            RouterAction::EmitSegment { segment, .. } => Some(segment.clone()),
            _ => None,
        })
        .collect()
}

struct RecordingTailSummarizer {
    requests: Mutex<Vec<TailSummaryRequest>>,
    response: Result<String, VoiceError>,
}

impl RecordingTailSummarizer {
    fn succeeding(text: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            response: Ok(text.into()),
        })
    }

    fn failing(err: VoiceError) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            response: Err(err),
        })
    }

    fn requests(&self) -> Vec<TailSummaryRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl TailSummarizer for RecordingTailSummarizer {
    fn summarize_tail(
        &self,
        request: TailSummaryRequest,
        _cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<String, VoiceError>> {
        self.requests.lock().unwrap().push(request);
        let res = self.response.clone();
        Box::pin(async move { res })
    }
}

// ============================================================================
// 1. SpeakableSanitizer Golden Tests
// ============================================================================

#[test]
fn sanitizer_strips_markdown_links_urls_paths_inline_code_and_preserves_utf8_anchors() {
    let sanitizer = SpeakableSanitizer::new(SanitizerConfig::default());

    let raw = concat!(
        "# 架构概览\n",
        "> **重要提示**：请阅读[设计文档](https://example.com/docs/v3)，\n",
        "- 参考链接 https://furifuri.dev/spec/voice-pipeline?lang=zh 。\n",
        "1. 修改 ext/furifuri-native/src/agent_host.rs 与 C:\\Users\\dev\\furifuri\\src\\router.rs 文件。\n",
        "短代码 `cargo test` 会直接念，超长代码 `let very_long_identifier_exceeding_thirty_five_chars = 42;` 会降级。\n",
        "保留下划线 `agent_host` 与 emoji 🎉🚀，日期 2026/12/21 不截断。\n",
    );

    let base_offset = 128;
    let span = sanitizer.sanitize(raw, base_offset);

    assert!(!span.hit_code_fence);
    assert!(!span.hit_table);

    // Markdown syntax removed, link label kept, URL omitted, bare URL -> 这个链接.
    assert!(!span.spoken_text.contains('#'));
    assert!(!span.spoken_text.contains("**"));
    assert!(!span.spoken_text.contains("https://"));
    assert!(span.spoken_text.contains("架构概览"));
    assert!(span.spoken_text.contains("重要提示"));
    assert!(span.spoken_text.contains("设计文档"));
    assert!(span.spoken_text.contains("这个链接"));

    // Long Unix and Windows paths shortened to basenames.
    assert!(span.spoken_text.contains("agent_host.rs"));
    assert!(!span.spoken_text.contains("ext/furifuri-native"));
    assert!(span.spoken_text.contains("router.rs"));
    assert!(!span.spoken_text.contains("C:\\Users"));

    // Short inline code kept, >35 char inline code replaced with bridge phrase.
    assert!(span.spoken_text.contains("cargo test"));
    assert!(span.spoken_text.contains("这段代码"));
    assert!(!span.spoken_text.contains("very_long_identifier"));

    // Intraword underscore, emoji, and calendar date preserved.
    assert!(span.spoken_text.contains("agent_host"));
    assert!(span.spoken_text.contains("🎉🚀"));
    assert!(span.spoken_text.contains("2026/12/21"));

    assert_anchors_valid(raw, base_offset, &span.spoken_text, &span.anchors);

    // Verify bare URL anchor maps exactly to the end of the URL span in `raw`.
    let bare_url = "https://furifuri.dev/spec/voice-pipeline?lang=zh";
    let expected_url_end = base_offset + raw.find(bare_url).unwrap() + bare_url.len();
    assert!(
        span.anchors.iter().any(|&(_, b)| b == expected_url_end),
        "bare URL anchor should map to exact URL span end {expected_url_end}, anchors={:?}",
        span.anchors
    );

    // Verify long path anchor maps exactly to the end of the path span in `raw`.
    let unix_path = "ext/furifuri-native/src/agent_host.rs";
    let expected_path_end = base_offset + raw.find(unix_path).unwrap() + unix_path.len();
    assert!(
        span.anchors.iter().any(|&(_, b)| b == expected_path_end),
        "long path anchor should map to exact path span end {expected_path_end}"
    );

    // Verify `[设计文档](https://...)` maps anchors onto the label text, not the URL.
    let label = "设计文档";
    let label_end = base_offset + raw.find(label).unwrap() + label.len();
    assert!(
        span.anchors.iter().any(|&(_, b)| b == label_end),
        "markdown link label anchor should map to label end {label_end}"
    );
}

#[test]
fn sanitizer_detects_and_strips_code_fences_and_gfm_tables() {
    let sanitizer = SpeakableSanitizer::default();

    let with_code = "先说结论。\n```rust\nfn main() { println!(\"hi\"); }\n```\n后面还有一句。";
    let code_span = sanitizer.sanitize_str(with_code);
    assert!(code_span.hit_code_fence);
    assert!(!code_span.hit_table);
    assert!(code_span.spoken_text.contains("先说结论。"));
    assert!(code_span.spoken_text.contains("后面还有一句。"));
    assert!(!code_span.spoken_text.contains("println"));
    assert_anchors_valid(with_code, 0, &code_span.spoken_text, &code_span.anchors);

    // Unclosed streaming code fence is also flagged and stripped.
    let unclosed = "看这里：\n```python\ndef fib(n):\n    return n";
    let unclosed_span = sanitizer.sanitize_str(unclosed);
    assert!(unclosed_span.hit_code_fence);
    assert_eq!(unclosed_span.spoken_text, "看这里：");
    assert_anchors_valid(unclosed, 0, &unclosed_span.spoken_text, &unclosed_span.anchors);

    // GFM table detected and stripped.
    let with_table = concat!(
        "下面是对比结果：\n",
        "| 项目 | 延迟 |\n",
        "| --- | ---: |\n",
        "| macOS | 0.045ms |\n",
        "| Windows | 0.064ms |\n",
        "\n结论是双平台达标。",
    );
    let table_span = sanitizer.sanitize_str(with_table);
    assert!(!table_span.hit_code_fence);
    assert!(table_span.hit_table);
    assert!(table_span.spoken_text.contains("下面是对比结果："));
    assert!(table_span.spoken_text.contains("结论是双平台达标。"));
    assert!(!table_span.spoken_text.contains("0.045ms"));
    assert_anchors_valid(with_table, 0, &table_span.spoken_text, &table_span.anchors);
}

// ============================================================================
// 2. ProgressiveChunker Golden Tests
// ============================================================================

#[test]
fn chunker_splits_first_sentence_aggressively_and_subsequent_sentences_in_30_to_70_window() {
    let sanitizer = SpeakableSanitizer::default();
    let raw = concat!(
        "今天天气非常晴朗，", // 9 chars (below default 12 -> waits for next clause)
        "非常适合出门散步！", // +9 = 18 chars (>= 12 -> emits first sentence at 18 chars)
        "接下来给你整理了三条实用建议，包括穿衣搭配和出行路线，希望能够帮到你。", // 34 chars (within [30, 70], ends at 。)
        "如果你还需要我帮你查一下附近公园的开放时间和交通路线也可以随时告诉我。", // 35 chars
    );
    let span = sanitizer.sanitize_str(raw);

    let mut chunker = ProgressiveChunker::new("turn-c1", ChunkerConfig::for_gemini_tts());
    let mut segments = chunker.push_sanitized(&span.spoken_text, &span.anchors);
    if let Some(last) = chunker.flush() {
        segments.push(last);
    }

    assert_eq!(segments.len(), 3);
    assert_eq!(segments[0].segment_id, "turn-c1-seg-1");
    assert_eq!(segments[1].segment_id, "turn-c1-seg-2");
    assert_eq!(segments[2].segment_id, "turn-c1-seg-3");
    assert_eq!(segments[0].spoken_text, "今天天气非常晴朗，非常适合出门散步！");
    assert_eq!(
        segments[1].spoken_text,
        "接下来给你整理了三条实用建议，包括穿衣搭配和出行路线，希望能够帮到你。"
    );
    assert_eq!(
        segments[2].spoken_text,
        "如果你还需要我帮你查一下附近公园的开放时间和交通路线也可以随时告诉我。"
    );

    for seg in &segments {
        assert_eq!(seg.turn_id, "turn-c1");
        assert_eq!(seg.kind, SegmentKind::Verbatim);
        assert!(seg.source.is_some());
        assert_anchors_valid(raw, 0, &seg.spoken_text, &seg.anchors);
    }

    // Parameterized OS TTS preset (first_sentence_min_chars = 8) emits on the very first comma!
    let mut os_chunker = ProgressiveChunker::new("turn-os", ChunkerConfig::for_os_tts());
    let os_segs = os_chunker.push_sanitized(&span.spoken_text, &span.anchors);
    assert_eq!(os_segs[0].spoken_text, "今天天气非常晴朗，");
}

#[test]
fn chunker_force_splits_overlong_unpunctuated_text_on_valid_utf8_and_word_boundaries() {
    let sanitizer = SpeakableSanitizer::default();

    // 1. Long unpunctuated Chinese (>70 chars) -> forced at valid UTF-8 char boundary.
    let cjk_runon = "这是一段完全没有任何标点符号的连续中文测试文本用于验证渐进切句器在超过七十个字符上限时能够安全地在合法字符边界进行强制切分并且不会触发任何切片恐慌现象";
    let span = sanitizer.sanitize_str(cjk_runon);
    let mut chunker = ProgressiveChunker::new(
        "turn-runon-zh",
        ChunkerConfig {
            first_sentence_min_chars: 10,
            first_sentence_max_chars: 20,
            next_sentence_min_chars: 30,
            next_sentence_max_chars: 70,
        },
    );
    let mut segs = chunker.push_sanitized(&span.spoken_text, &span.anchors);
    if let Some(tail) = chunker.flush() {
        segs.push(tail);
    }
    assert!(segs.len() >= 2);
    assert!(segs[0].spoken_text.chars().count() <= 20);
    assert!(segs[1].spoken_text.chars().count() <= 70);
    let rejoined: String = segs.iter().map(|s| s.spoken_text.as_str()).collect();
    assert_eq!(rejoined, cjk_runon);
    for seg in &segs {
        assert_anchors_valid(cjk_runon, 0, &seg.spoken_text, &seg.anchors);
    }

    // 2. Long unpunctuated English -> splits on word whitespace rather than mid-word.
    let en_runon = "one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen seventeen";
    let en_span = sanitizer.sanitize_str(en_runon);
    let mut en_chunker = ProgressiveChunker::new(
        "turn-runon-en",
        ChunkerConfig {
            first_sentence_min_chars: 12,
            first_sentence_max_chars: 25,
            next_sentence_min_chars: 30,
            next_sentence_max_chars: 50,
        },
    );
    let mut en_segs = en_chunker.push_sanitized(&en_span.spoken_text, &en_span.anchors);
    if let Some(tail) = en_chunker.flush() {
        en_segs.push(tail);
    }
    assert!(en_segs.len() >= 2);
    // Verify no English word was chopped in half.
    assert_eq!(en_segs[0].spoken_text, "one two three four five");
}

// ============================================================================
// 3. ProgressiveSpeechRouter Golden Trace Tests
// ============================================================================

#[tokio::test]
async fn router_golden_fast_track_chat_and_generated_isomorphism() {
    let clock = Arc::new(MockVoiceClock::new(1_000));
    let mut router = ProgressiveSpeechRouter::new(SpeechRouterConfig::default(), clock, None);
    let cancel = CancellationToken::new();

    let begin_actions = router.begin_turn(TurnSpeechContext {
        turn_id: "t-chat".into(),
        provenance: InputProvenance::UserVoice,
        user_prompt_text: "今天心情不错，聊两句".into(),
        has_attachments: false,
        has_heavy_tools: false,
    });
    assert_eq!(router.lane(), SpeechLane::FastTrack);
    assert!(matches!(
        begin_actions.as_slice(),
        [RouterAction::PlanUpdated {
            mode: SpeechMode::Progressive,
            ..
        }]
    ));

    // User markdown block & Assistant reasoning block must NOT enter `generated` or emit speech.
    let non_assistant = router
        .on_agent_event(
            &AgentEvent::BlockStarted {
                turn_id: "t-chat".into(),
                seq: 1,
                block_id: "b-user".into(),
                role: BlockRole::User,
                kind: BlockKind::Markdown,
                initial_text: "用户输入不应混入".into(),
                meta: None,
            },
            cancel.clone(),
        )
        .await;
    assert!(collect_segments(&non_assistant).is_empty());
    assert!(router.generated_text().is_empty());

    let reasoning = router
        .on_agent_event(
            &AgentEvent::BlockStarted {
                turn_id: "t-chat".into(),
                seq: 2,
                block_id: "b-reason".into(),
                role: BlockRole::Assistant,
                kind: BlockKind::Reasoning,
                initial_text: "内部思考内容不应播报".into(),
                meta: None,
            },
            cancel.clone(),
        )
        .await;
    assert!(collect_segments(&reasoning).is_empty());
    assert!(router.generated_text().is_empty());

    // Assistant Markdown streams first short sentence -> immediately emitted in FastTrack!
    let a1 = router
        .on_agent_event(
            &AgentEvent::BlockStarted {
                turn_id: "t-chat".into(),
                seq: 3,
                block_id: "b-ans".into(),
                role: BlockRole::Assistant,
                kind: BlockKind::Markdown,
                initial_text: "听起来今天状态超棒，".into(),
                meta: None,
            },
            cancel.clone(),
        )
        .await;
    assert!(collect_segments(&a1).is_empty()); // 10 chars < 12

    let a2 = router
        .on_agent_event(
            &AgentEvent::BlockDelta {
                turn_id: "t-chat".into(),
                seq: 4,
                block_id: "b-ans".into(),
                delta: "有什么开心事分享吗？".into(),
            },
            cancel.clone(),
        )
        .await;
    let segs2 = collect_segments(&a2);
    assert_eq!(segs2.len(), 1);
    assert_eq!(segs2[0].kind, SegmentKind::Verbatim);
    assert_eq!(segs2[0].spoken_text, "听起来今天状态超棒，有什么开心事分享吗？");

    let a3 = router
        .on_agent_event(
            &AgentEvent::TurnCompleted {
                turn_id: "t-chat".into(),
                seq: 5,
                usage: None,
            },
            cancel,
        )
        .await;
    assert!(collect_segments(&a3).is_empty());
    assert_eq!(
        router.generated_text(),
        "听起来今天状态超棒，有什么开心事分享吗？"
    );
}

#[tokio::test]
async fn router_golden_lead_in_hits_code_fence_and_table_zero_repetition_tail_handoff() {
    let clock = Arc::new(MockVoiceClock::new(2_000));
    let summarizer = RecordingTailSummarizer::succeeding("should not be called for code fence");
    let mut router = ProgressiveSpeechRouter::new(
        SpeechRouterConfig::default(),
        clock,
        Some(summarizer.clone()),
    );
    let cancel = CancellationToken::new();

    // FastTrack voice turn starts with prose, then hits a fenced code block.
    router.begin_turn(TurnSpeechContext::new(
        "t-code",
        InputProvenance::UserVoice,
    ));

    let a1 = router
        .on_agent_event(
            &AgentEvent::BlockStarted {
                turn_id: "t-code".into(),
                seq: 1,
                block_id: "b1".into(),
                role: BlockRole::Assistant,
                kind: BlockKind::Markdown,
                initial_text: "这个思路其实很简单，直接用双指针就能搞定。".into(),
                meta: None,
            },
            cancel.clone(),
        )
        .await;
    let segs1 = collect_segments(&a1);
    assert_eq!(segs1.len(), 1);
    assert_eq!(segs1[0].kind, SegmentKind::Verbatim);
    assert_eq!(
        segs1[0].spoken_text,
        "这个思路其实很简单，直接用双指针就能搞定。"
    );

    let a2 = router
        .on_agent_event(
            &AgentEvent::BlockDelta {
                turn_id: "t-code".into(),
                seq: 2,
                block_id: "b1".into(),
                delta: "\n```rust\nfn two_sum(nums: &[i32]) {}\n```\n下面还有一堆解释文字。".into(),
            },
            cancel.clone(),
        )
        .await;
    let segs2 = collect_segments(&a2);
    assert_eq!(segs2.len(), 1);
    assert_eq!(segs2[0].kind, SegmentKind::Bridge);
    assert_eq!(segs2[0].spoken_text, DEFAULT_CODE_BRIDGE_PHRASE);

    // Subsequent deltas and TurnCompleted stay completely silent (zero repetition, zero summarizer call).
    let a3 = router
        .on_agent_event(
            &AgentEvent::BlockDelta {
                turn_id: "t-code".into(),
                seq: 3,
                block_id: "b1".into(),
                delta: "更多补充说明不会再播报。".into(),
            },
            cancel.clone(),
        )
        .await;
    assert!(collect_segments(&a3).is_empty());

    let a4 = router
        .on_agent_event(
            &AgentEvent::TurnCompleted {
                turn_id: "t-code".into(),
                seq: 4,
                usage: None,
            },
            cancel.clone(),
        )
        .await;
    assert!(collect_segments(&a4).is_empty());
    assert!(
        summarizer.requests().is_empty(),
        "code fence handoff must be zero-latency Bridge without calling TailSummarizer"
    );

    // Also verify GFM table hit triggers table Bridge without repetition.
    router.begin_turn(TurnSpeechContext::new(
        "t-table",
        InputProvenance::UserVoice,
    ));
    let _ = router
        .on_agent_event(
            &AgentEvent::BlockStarted {
                turn_id: "t-table".into(),
                seq: 1,
                block_id: "b2".into(),
                role: BlockRole::Assistant,
                kind: BlockKind::Markdown,
                initial_text: "我帮你整理好了对比数据，结论已经很清楚了。".into(),
                meta: None,
            },
            cancel.clone(),
        )
        .await;
    let tbl_actions = router
        .on_agent_event(
            &AgentEvent::BlockDelta {
                turn_id: "t-table".into(),
                seq: 2,
                block_id: "b2".into(),
                delta: "\n| 模型 | 速度 |\n| --- | --- |\n| Flash | 快 |\n".into(),
            },
            cancel,
        )
        .await;
    let tbl_segs = collect_segments(&tbl_actions);
    // Remaining pre-table prose ("结论已经很清楚了。") flushes once without repeating the first
    // clause, followed immediately by the zero-latency table Bridge.
    assert_eq!(tbl_segs.len(), 2);
    assert_eq!(tbl_segs[0].kind, SegmentKind::Verbatim);
    assert_eq!(tbl_segs[0].spoken_text, "结论已经很清楚了。");
    assert_eq!(tbl_segs[1].kind, SegmentKind::Bridge);
    assert_eq!(tbl_segs[1].spoken_text, DEFAULT_TABLE_BRIDGE_PHRASE);
}

#[tokio::test]
async fn router_golden_long_prose_exceeding_budget_calls_tail_summarizer_with_already_spoken_and_fallbacks_on_error()
{
    let clock = Arc::new(MockVoiceClock::new(3_000));
    let summarizer = RecordingTailSummarizer::succeeding(
        "其余部署细节和回滚步骤我都整理在面板里了，你可以随时展开查看。",
    );
    let config = SpeechRouterConfig {
        speech_budget_chars: 75,
        ..SpeechRouterConfig::default()
    };
    let mut router = ProgressiveSpeechRouter::new(config.clone(), clock.clone(), Some(summarizer.clone()));
    let cancel = CancellationToken::new();

    router.begin_turn(TurnSpeechContext::new(
        "t-long",
        InputProvenance::UserVoice,
    ));

    let long_prose = concat!(
        "首先你可以先检查一下本地构建缓存是否正常，", // 20 chars
        "然后按顺序执行全量单元测试和静态检查确保没有回归问题出现，这一步在本地通常只需要几秒钟就能跑完。", // 46 chars (total 66 <= 75)
        "接下来进入第三阶段的配置校验环节，需要重点核对每个平台的条件编译开关、环境变量覆盖优先级以及离线降级路径是否一致。", // 56 chars (exceeds 75 -> Tail Handoff!)
        "最后再补充一下发布前的回滚预案和日志审计建议，确保线上出现波动时可以第一时间定位并恢复服务。", // 44 chars
    );

    let a1 = router
        .on_agent_event(
            &AgentEvent::BlockStarted {
                turn_id: "t-long".into(),
                seq: 1,
                block_id: "b1".into(),
                role: BlockRole::Assistant,
                kind: BlockKind::Markdown,
                initial_text: long_prose.into(),
                meta: None,
            },
            cancel.clone(),
        )
        .await;
    let verbatim_segs = collect_segments(&a1);
    assert_eq!(verbatim_segs.len(), 2);
    assert!(verbatim_segs.iter().all(|s| s.kind == SegmentKind::Verbatim));
    let total_verbatim_chars: usize = verbatim_segs
        .iter()
        .map(|s| s.spoken_text.chars().count())
        .sum();
    assert!(total_verbatim_chars <= 75);
    assert_eq!(router.mode(), SpeechMode::TailSummary);

    let a2 = router
        .on_agent_event(
            &AgentEvent::TurnCompleted {
                turn_id: "t-long".into(),
                seq: 2,
                usage: None,
            },
            cancel.clone(),
        )
        .await;
    let tail_segs = collect_segments(&a2);
    assert_eq!(tail_segs.len(), 1);
    assert_eq!(tail_segs[0].kind, SegmentKind::TailSummary);
    assert_eq!(
        tail_segs[0].spoken_text,
        "其余部署细节和回滚步骤我都整理在面板里了，你可以随时展开查看。"
    );

    // Verify `already_spoken_text` was passed verbatim and `remaining_text` holds ONLY the unspoken tail.
    let reqs = summarizer.requests();
    assert_eq!(reqs.len(), 1);
    let expected_already: String = verbatim_segs
        .iter()
        .map(|s| s.spoken_text.as_str())
        .collect();
    assert_eq!(reqs[0].turn_id, "t-long");
    assert_eq!(reqs[0].already_spoken_text, expected_already);
    assert!(reqs[0].remaining_text.starts_with("接下来进入第三阶段"));
    assert!(!reqs[0].remaining_text.contains("首先你可以先检查"));

    // Now verify TailSummarizer failure degrades cleanly into lightweight Bridge.
    let failing = RecordingTailSummarizer::failing(VoiceError::NetworkError("timeout".into()));
    let mut fallback_router = ProgressiveSpeechRouter::new(config, clock, Some(failing));
    fallback_router.begin_turn(TurnSpeechContext::new(
        "t-fallback",
        InputProvenance::UserVoice,
    ));
    let _ = fallback_router
        .on_agent_event(
            &AgentEvent::BlockStarted {
                turn_id: "t-fallback".into(),
                seq: 1,
                block_id: "b1".into(),
                role: BlockRole::Assistant,
                kind: BlockKind::Markdown,
                initial_text: long_prose.into(),
                meta: None,
            },
            cancel.clone(),
        )
        .await;
    let fb_done = fallback_router
        .on_agent_event(
            &AgentEvent::TurnCompleted {
                turn_id: "t-fallback".into(),
                seq: 2,
                usage: None,
            },
            cancel,
        )
        .await;
    let fb_segs = collect_segments(&fb_done);
    assert_eq!(fb_segs.len(), 1);
    assert_eq!(fb_segs[0].kind, SegmentKind::Bridge);
    assert_eq!(fb_segs[0].spoken_text, DEFAULT_TAIL_FALLBACK_BRIDGE_PHRASE);
}

#[tokio::test]
async fn router_golden_guarded_lookahead_and_600ms_status_hint_rate_limit() {
    let clock = Arc::new(MockVoiceClock::new(10_000));
    let mut router = ProgressiveSpeechRouter::new(
        SpeechRouterConfig {
            status_hint_delay_ms: 600,
            max_status_hints: 2,
            ..SpeechRouterConfig::default()
        },
        clock.clone(),
        None,
    );
    let cancel = CancellationToken::new();

    // Prompt mentions error/code + heavy tools -> Guarded lane.
    router.begin_turn(TurnSpeechContext {
        turn_id: "t-deep".into(),
        provenance: InputProvenance::UserVoice,
        user_prompt_text: "帮我排查这个报错日志的原因".into(),
        has_attachments: false,
        has_heavy_tools: true,
    });
    assert_eq!(router.lane(), SpeechLane::Guarded);

    // Model starts deep reasoning; at +599ms no hint yet.
    let _ = router
        .on_agent_event(
            &AgentEvent::BlockStarted {
                turn_id: "t-deep".into(),
                seq: 1,
                block_id: "b-reason".into(),
                role: BlockRole::Assistant,
                kind: BlockKind::Reasoning,
                initial_text: "分析堆栈...".into(),
                meta: None,
            },
            cancel.clone(),
        )
        .await;
    clock.advance_ms(599);
    assert!(router.poll_status_hint().is_none());

    // At +600ms first StatusHint fires.
    clock.advance_ms(1);
    let hint1 = router
        .poll_status_hint()
        .expect("first status hint should fire at 600ms");
    let RouterAction::EmitSegment {
        segment: seg_h1, ..
    } = hint1
    else {
        panic!("expected EmitSegment");
    };
    assert_eq!(seg_h1.kind, SegmentKind::StatusHint);
    assert_eq!(seg_h1.spoken_text, "我想一下…");

    // Tool call starts; before repeat interval (3000ms) no second hint yet.
    let _ = router
        .on_agent_event(
            &AgentEvent::ToolCallRequested {
                turn_id: "t-deep".into(),
                seq: 2,
                block_id: "tc-1".into(),
                call_id: "c1".into(),
                name: "grep_logs".into(),
                args_json: "{}".into(),
                cancel_policy: CancelPolicy::Abortable,
                thought_signature: None,
            },
            cancel.clone(),
        )
        .await;
    clock.advance_ms(2_999);
    assert!(router.poll_status_hint().is_none());

    // At +3000ms second StatusHint fires.
    clock.advance_ms(1);
    let hint2 = router
        .poll_status_hint()
        .expect("second status hint should fire after repeat interval");
    assert!(matches!(
        hint2,
        RouterAction::EmitSegment {
            segment: SpeechSegment {
                kind: SegmentKind::StatusHint,
                ..
            },
            ..
        }
    ));

    // Rate-limited to max 2 hints per turn: even after 30s, never fires a 3rd hint!
    clock.advance_ms(30_000);
    assert!(router.poll_status_hint().is_none());

    // Tool completes; Guarded lane holds first 20 chars until lookahead (~60 chars) is satisfied.
    let _ = router
        .on_agent_event(
            &AgentEvent::ToolCallCompleted {
                turn_id: "t-deep".into(),
                seq: 3,
                block_id: "tc-1".into(),
                call_id: "c1".into(),
                name: "grep_logs".into(),
                args_json: "{}".into(),
                result_json: r#"{"ok":true}"#.into(),
                cancel_policy: CancelPolicy::Abortable,
                is_error: false,
                cancelled: false,
                thought_signature: None,
            },
            cancel.clone(),
        )
        .await;

    let early = router
        .on_agent_event(
            &AgentEvent::BlockStarted {
                turn_id: "t-deep".into(),
                seq: 4,
                block_id: "b-ans".into(),
                role: BlockRole::Assistant,
                kind: BlockKind::Markdown,
                initial_text: "找到根因了，是因为连接超时。".into(), // 14 chars < 60 lookahead
                meta: None,
            },
            cancel.clone(),
        )
        .await;
    assert!(
        collect_segments(&early).is_empty(),
        "Guarded lane must buffer until lookahead confirms clean prose"
    );

    // Once >=60 chars of clean prose accumulate with no code fence/table, Verbatim releases!
    let released = router
        .on_agent_event(
            &AgentEvent::BlockDelta {
                turn_id: "t-deep".into(),
                seq: 5,
                block_id: "b-ans".into(),
                delta: "刚才查日志看到上游代理握手超过了五秒，建议先把超时阈值稍微调大一点，并检查一下本地网络代理设置是否正常。".into(),
            },
            cancel,
        )
        .await;
    let released_segs = collect_segments(&released);
    assert!(!released_segs.is_empty());
    assert!(released_segs.iter().all(|s| s.kind == SegmentKind::Verbatim));
}

#[tokio::test]
async fn router_golden_three_safety_modes_and_stream_lagged_silence() {
    let clock = Arc::new(MockVoiceClock::new(0));
    let cancel = CancellationToken::new();

    // 1. Silent mode: even UserVoice produces zero segments.
    let mut silent_router = ProgressiveSpeechRouter::new(
        SpeechRouterConfig {
            safety_mode: OutputSafetyMode::Silent,
            ..SpeechRouterConfig::default()
        },
        clock.clone(),
        None,
    );
    silent_router.begin_turn(TurnSpeechContext::new(
        "t-silent",
        InputProvenance::UserVoice,
    ));
    assert_eq!(silent_router.lane(), SpeechLane::Silent);
    let a = silent_router
        .on_agent_event(
            &AgentEvent::BlockStarted {
                turn_id: "t-silent".into(),
                seq: 1,
                block_id: "b1".into(),
                role: BlockRole::Assistant,
                kind: BlockKind::Markdown,
                initial_text: "静音模式下绝对不应该发出任何语音分段。".into(),
                meta: None,
            },
            cancel.clone(),
        )
        .await;
    assert!(collect_segments(&a).is_empty());

    // 2. Auto mode: UserTyped stays silent, UserVoice speaks.
    let mut auto_router = ProgressiveSpeechRouter::new(
        SpeechRouterConfig {
            safety_mode: OutputSafetyMode::Auto,
            ..SpeechRouterConfig::default()
        },
        clock.clone(),
        None,
    );
    auto_router.begin_turn(TurnSpeechContext::new(
        "t-auto-text",
        InputProvenance::UserTyped,
    ));
    assert_eq!(auto_router.lane(), SpeechLane::Silent);

    auto_router.begin_turn(TurnSpeechContext::new(
        "t-auto-voice",
        InputProvenance::UserVoice,
    ));
    assert_eq!(auto_router.lane(), SpeechLane::FastTrack);

    // 3. VoiceFirst mode: UserTyped ALSO speaks.
    let mut vf_router = ProgressiveSpeechRouter::new(
        SpeechRouterConfig {
            safety_mode: OutputSafetyMode::VoiceFirst,
            ..SpeechRouterConfig::default()
        },
        clock,
        None,
    );
    vf_router.begin_turn(TurnSpeechContext::new(
        "t-vf-text",
        InputProvenance::UserTyped,
    ));
    assert_eq!(vf_router.lane(), SpeechLane::FastTrack);
    let vf_a = vf_router
        .on_agent_event(
            &AgentEvent::BlockStarted {
                turn_id: "t-vf-text".into(),
                seq: 1,
                block_id: "b1".into(),
                role: BlockRole::Assistant,
                kind: BlockKind::Markdown,
                initial_text: "语音优先模式下文字输入也会开口播报。".into(),
                meta: None,
            },
            cancel.clone(),
        )
        .await;
    assert_eq!(collect_segments(&vf_a).len(), 1);

    // 4. Broadcast `Lagged` immediately stops playback, switches to Silent, and ignores future deltas.
    let lag_actions = vf_router.on_stream_lagged();
    assert!(vf_router.is_silenced_by_lag());
    assert_eq!(vf_router.mode(), SpeechMode::Silent);
    assert!(matches!(
        lag_actions.as_slice(),
        [
            RouterAction::StopSpeech { .. },
            RouterAction::PlanUpdated {
                mode: SpeechMode::Silent,
                ..
            }
        ]
    ));

    let post_lag = vf_router
        .on_agent_event(
            &AgentEvent::BlockDelta {
                turn_id: "t-vf-text".into(),
                seq: 2,
                block_id: "b1".into(),
                delta: "丢事件之后的任何增量都必须保持静默。".into(),
            },
            cancel,
        )
        .await;
    assert!(post_lag.is_empty());
}

#[tokio::test]
async fn router_golden_barge_in_spoken_until_conservative_floor_status_hint_zero_and_cjk_safety() {
    let clock = Arc::new(MockVoiceClock::new(5_000));
    let mut router = ProgressiveSpeechRouter::new(
        SpeechRouterConfig {
            status_hint_delay_ms: 600,
            max_status_hints: 2,
            ..SpeechRouterConfig::default()
        },
        clock.clone(),
        None,
    );
    let cancel = CancellationToken::new();

    // Case A: Interrupted during 600ms StatusHint BEFORE any verbatim speech -> spoken_until = Some(0).
    router.begin_turn(TurnSpeechContext {
        turn_id: "t-barge-hint".into(),
        provenance: InputProvenance::UserVoice,
        user_prompt_text: "帮我查一下今天的日志报错".into(),
        has_attachments: false,
        has_heavy_tools: true,
    });
    let _ = router
        .on_agent_event(
            &AgentEvent::BlockStarted {
                turn_id: "t-barge-hint".into(),
                seq: 1,
                block_id: "b-reason".into(),
                role: BlockRole::Assistant,
                kind: BlockKind::Reasoning,
                initial_text: "正在分析...".into(),
                meta: None,
            },
            cancel.clone(),
        )
        .await;
    clock.advance_ms(650);
    let RouterAction::EmitSegment {
        segment: hint_seg, ..
    } = router.poll_status_hint().unwrap()
    else {
        panic!("expected hint segment");
    };

    let snap_during_hint = router.compute_spoken_snapshot(
        Some(&PlaybackCursor {
            segment_id: Some(hint_seg.segment_id.clone()),
            epoch: 1,
            played_ms: 250,
            is_playing: true,
        }),
        &[],
    );
    assert_eq!(snap_during_hint.spoken_until, Some(0));
    assert_eq!(snap_during_hint.spoken_text, None);
    assert_eq!(snap_during_hint.spoken_extras, vec!["我想一下…".to_owned()]);

    // Case B: Interrupted mid-Verbatim playback -> floors conservatively to nearest clause anchor
    // and ALWAYS lands on a valid UTF-8 CJK/Emoji boundary.
    router.begin_turn(TurnSpeechContext::new(
        "t-barge-mid",
        InputProvenance::UserVoice,
    ));
    let full_text = "第一句已经播完啦，🎉第二句刚开始说，后面还有没播完的内容。";
    let a1 = router
        .on_agent_event(
            &AgentEvent::BlockStarted {
                turn_id: "t-barge-mid".into(),
                seq: 1,
                block_id: "b1".into(),
                role: BlockRole::Assistant,
                kind: BlockKind::Markdown,
                initial_text: full_text.into(),
                meta: None,
            },
            cancel.clone(),
        )
        .await;
    let a2 = router
        .on_agent_event(
            &AgentEvent::TurnCompleted {
                turn_id: "t-barge-mid".into(),
                seq: 2,
                usage: None,
            },
            cancel,
        )
        .await;
    let mut segs = collect_segments(&a1);
    segs.extend(collect_segments(&a2));
    assert_eq!(segs.len(), 2);
    // seg 0: "第一句已经播完啦，🎉第二句刚开始说，" or similar depending on 12-char min; check exact segments!
    // "第一句已经播完啦，" is 9 chars (<12), so seg 0 reaches "第一句已经播完啦，🎉第二句刚开始说，" (18 chars),
    // seg 1 is "后面还有没播完的内容。" (11 chars).
    // Let's register exact 1000ms duration on seg 0 and interrupt at 700ms (~12 chars into 18 chars):
    // There is a comma at char 9 ("第一句已经播完啦，"), so conservative floor MUST snap DOWN to char 9!
    router.register_segment_duration_ms(&segs[0].segment_id, 1_000);
    let mid_snap = router.compute_spoken_snapshot(
        Some(&PlaybackCursor {
            segment_id: Some(segs[0].segment_id.clone()),
            epoch: 2,
            played_ms: 700,
            is_playing: true,
        }),
        &[],
    );
    let offset = mid_snap
        .spoken_until
        .expect("mid-verbatim barge-in must compute Some(offset)");
    assert!(full_text.is_char_boundary(offset));
    assert_eq!(
        &full_text[..offset],
        "第一句已经播完啦，",
        "must round DOWN conservatively to the completed clause punctuation"
    );
    assert_eq!(mid_snap.spoken_text.as_deref(), Some("第一句已经播完啦，"));

    // Now test seg 0 completed + seg 1 playing at 45% (unpunctuated interior before final `。`):
    // Must stay conservatively at seg 0's end (never over-reporting unfinished seg 1 clause).
    router.register_segment_duration_ms(&segs[1].segment_id, 1_000);
    let seg2_early_snap = router.compute_spoken_snapshot(
        Some(&PlaybackCursor {
            segment_id: Some(segs[1].segment_id.clone()),
            epoch: 2,
            played_ms: 450,
            is_playing: true,
        }),
        std::slice::from_ref(&segs[0].segment_id),
    );
    let offset2 = seg2_early_snap.spoken_until.unwrap();
    assert!(full_text.is_char_boundary(offset2));
    assert_eq!(&full_text[..offset2], "第一句已经播完啦，🎉第二句刚开始说，");
    assert_eq!(
        seg2_early_snap.spoken_text.as_deref(),
        Some("第一句已经播完啦，🎉第二句刚开始说，")
    );
}

// ============================================================================
// 4. FollowUpController Golden Tests
// ============================================================================

#[tokio::test]
async fn follow_up_golden_gating_rules_bluetooth_media_and_window_expiry() {
    let clock = Arc::new(MockVoiceClock::new(10_000));
    let mut ctrl = FollowUpController::new(FollowUpConfig::default(), clock.clone());

    let clean_env = FollowUpEnvironment {
        input_transport: AudioTransport::BuiltIn,
        output_transport: AudioTransport::BuiltIn,
        media_activity: MediaActivity::Inactive,
        last_ptt_rms: Some(0.20),
    };

    // Rule 1: Text turn and Silent mode do not arm follow-up.
    assert_eq!(
        ctrl.on_speech_finished(InputProvenance::UserTyped, OutputSafetyMode::VoiceFirst, &clean_env),
        FollowUpAction::Skipped {
            reason: FollowUpSkipReason::NonVoiceTurn
        }
    );
    assert_eq!(ctrl.state(), FollowUpState::Idle);

    assert_eq!(
        ctrl.on_speech_finished(InputProvenance::UserVoice, OutputSafetyMode::Silent, &clean_env),
        FollowUpAction::Skipped {
            reason: FollowUpSkipReason::SilentMode
        }
    );
    assert_eq!(ctrl.state(), FollowUpState::Idle);

    // Rule 2: Bluetooth MIC skips to Idle; Bluetooth OUTPUT + BuiltIn MIC keeps follow-up Armed!
    let bt_mic_env = FollowUpEnvironment {
        input_transport: AudioTransport::Bluetooth,
        output_transport: AudioTransport::Bluetooth,
        media_activity: MediaActivity::Inactive,
        last_ptt_rms: Some(0.20),
    };
    assert_eq!(
        ctrl.on_speech_finished(InputProvenance::UserVoice, OutputSafetyMode::Auto, &bt_mic_env),
        FollowUpAction::Skipped {
            reason: FollowUpSkipReason::BluetoothMic
        }
    );
    assert_eq!(ctrl.state(), FollowUpState::Idle);

    let bt_out_builtin_mic = FollowUpEnvironment {
        input_transport: AudioTransport::BuiltIn,
        output_transport: AudioTransport::Bluetooth,
        media_activity: MediaActivity::Inactive,
        last_ptt_rms: Some(0.20),
    };
    assert_eq!(
        ctrl.on_speech_finished(
            InputProvenance::UserVoice,
            OutputSafetyMode::Auto,
            &bt_out_builtin_mic
        ),
        FollowUpAction::Armed {
            expires_at_ms: 16_000,
            baseline_rms: 0.20,
        }
    );
    assert!(matches!(ctrl.state(), FollowUpState::Armed { .. }));

    // Verify 6s window expiry via controllable MockVoiceClock (and async waiter).
    let cancel = CancellationToken::new();
    clock.advance_ms(5_999);
    assert_eq!(ctrl.tick(), FollowUpAction::None);
    clock.advance_ms(1);
    assert_eq!(ctrl.tick(), FollowUpAction::Expired);
    assert_eq!(ctrl.state(), FollowUpState::Expired);
    assert!(!ctrl.wait_armed_deadline(cancel).await);

    // Rule 3: External media Active OR Unknown both converge to PTT-only (Idle).
    for (activity, expected_reason) in [
        (MediaActivity::Active, FollowUpSkipReason::ExternalMediaActive),
        (
            MediaActivity::Unknown,
            FollowUpSkipReason::ExternalMediaUnknown,
        ),
    ] {
        let env = FollowUpEnvironment {
            media_activity: activity,
            ..clean_env.clone()
        };
        assert_eq!(
            ctrl.on_speech_finished(InputProvenance::UserVoice, OutputSafetyMode::Auto, &env),
            FollowUpAction::Skipped {
                reason: expected_reason
            }
        );
        assert_eq!(ctrl.state(), FollowUpState::Idle);
    }
}

#[test]
fn follow_up_golden_near_field_rms_rejection_300ms_onset_700ms_hangover_and_60s_cap() {
    let clock = Arc::new(MockVoiceClock::new(1_000));
    let mut ctrl = FollowUpController::new(FollowUpConfig::default(), clock.clone());

    let env = FollowUpEnvironment {
        input_transport: AudioTransport::BuiltIn,
        output_transport: AudioTransport::BuiltIn,
        media_activity: MediaActivity::Inactive,
        last_ptt_rms: Some(0.20), // threshold = 0.20 * 0.5 = 0.10 (-6 dB)
    };
    assert!(matches!(
        ctrl.on_speech_finished(InputProvenance::UserVoice, OutputSafetyMode::Auto, &env),
        FollowUpAction::Armed { .. }
    ));

    // 1. Far-field / quiet TV voice (vad_active=true, rms=0.08 < 0.10) rejected even over 500ms.
    for _ in 0..50 {
        clock.advance_ms(10);
        assert_eq!(ctrl.on_vad_frame(true, 0.08), FollowUpAction::None);
    }
    assert!(matches!(ctrl.state(), FollowUpState::Armed { .. }));
    assert_eq!(ctrl.onset_accum_ms(), 0);

    // 2. Short near-field cough/click (<300ms: 29 frames = 290ms) MUST NOT open cloud STT
    //    and is discarded locally on the next silence frame.
    for _ in 0..29 {
        clock.advance_ms(10);
        assert_eq!(ctrl.on_vad_frame(true, 0.15), FollowUpAction::None);
    }
    assert!(matches!(ctrl.state(), FollowUpState::Armed { .. }));
    clock.advance_ms(10);
    assert_eq!(
        ctrl.on_vad_frame(false, 0.01),
        FollowUpAction::DiscardedShortNoise { duration_ms: 290 }
    );
    assert!(matches!(ctrl.state(), FollowUpState::Armed { .. }));

    // 3. Real near-field speech: 30 continuous 10ms frames (= 300ms onset) opens STT Capture!
    for i in 0..29 {
        clock.advance_ms(10);
        assert_eq!(
            ctrl.on_vad_frame(true, 0.12),
            FollowUpAction::None,
            "must not trigger onset before 300ms (frame {i})"
        );
    }
    clock.advance_ms(10);
    let started_at = clock.now_ms();
    assert_eq!(
        ctrl.on_vad_frame(true, 0.12),
        FollowUpAction::StartSttCapture {
            started_at_ms: started_at,
            drain_prebuffer_ms: 300,
        }
    );
    assert_eq!(
        ctrl.state(),
        FollowUpState::Capturing {
            started_at_ms: started_at,
            last_voice_at_ms: started_at,
        }
    );

    // User speaks for another 400ms, then pauses for 690ms (not yet hangover), then 700ms -> EndOfSpeech!
    for _ in 0..40 {
        clock.advance_ms(10);
        assert_eq!(ctrl.on_vad_frame(true, 0.18), FollowUpAction::None);
    }
    for _ in 0..69 {
        clock.advance_ms(10);
        assert_eq!(ctrl.on_vad_frame(false, 0.02), FollowUpAction::None);
    }
    assert!(matches!(ctrl.state(), FollowUpState::Capturing { .. }));
    clock.advance_ms(10);
    assert_eq!(
        ctrl.on_vad_frame(false, 0.02),
        FollowUpAction::EndOfSpeech {
            reason: EndOfSpeechReason::SilenceHangover,
            duration_ms: 1_100,
        }
    );
    assert_eq!(ctrl.state(), FollowUpState::Commit);

    // Blank finalized transcript transitions to DiscardEmpty.
    assert_eq!(ctrl.finalize_transcript("   "), FollowUpState::DiscardEmpty);

    // 4. Verify 60s hard capture timeout cap.
    assert!(matches!(
        ctrl.on_speech_finished(InputProvenance::UserVoice, OutputSafetyMode::Auto, &env),
        FollowUpAction::Armed { .. }
    ));
    for _ in 0..30 {
        clock.advance_ms(10);
        let _ = ctrl.on_vad_frame(true, 0.20);
    }
    assert!(matches!(ctrl.state(), FollowUpState::Capturing { .. }));

    // Continuous speech hits 60_000ms hard cap.
    clock.advance_ms(60_000);
    assert_eq!(
        ctrl.on_vad_frame(true, 0.20),
        FollowUpAction::EndOfSpeech {
            reason: EndOfSpeechReason::MaxDurationReached,
            duration_ms: 60_000,
        }
    );
    assert_eq!(ctrl.state(), FollowUpState::Commit);
}

// ============================================================================
// 5. Round 1 Fix Regression Tests (R1 - R4)
// ============================================================================

#[tokio::test]
async fn r1_streaming_backslash_before_multibyte_utf8_never_panics() {
    let sanitizer = SpeakableSanitizer::default();
    let samples = [r"请查看路径 C:\用户\桌面", r"\中文", r"\🎉"];

    for sample in samples {
        // Char-by-char incremental prefix scanning must never panic and must align to UTF-8.
        let mut prefix = String::new();
        for ch in sample.chars() {
            prefix.push(ch);
            let safe_len = sanitizer.safe_streaming_prefix_len(&prefix);
            assert!(prefix.is_char_boundary(safe_len));
            let span = sanitizer.sanitize_str(&prefix[..safe_len]);
            assert_anchors_valid(&prefix[..safe_len], 0, &span.spoken_text, &span.anchors);
        }

        // Full streaming replay through ProgressiveSpeechRouter char-by-char.
        let clock = Arc::new(MockVoiceClock::new(0));
        let mut router = ProgressiveSpeechRouter::new(SpeechRouterConfig::default(), clock, None);
        let cancel = CancellationToken::new();
        router.begin_turn(TurnSpeechContext::new("t-r1", InputProvenance::UserVoice));

        let mut seq = 1u64;
        for (idx, ch) in sample.chars().enumerate() {
            let ev = if idx == 0 {
                AgentEvent::BlockStarted {
                    turn_id: "t-r1".into(),
                    seq,
                    block_id: "b1".into(),
                    role: BlockRole::Assistant,
                    kind: BlockKind::Markdown,
                    initial_text: ch.to_string(),
                    meta: None,
                }
            } else {
                AgentEvent::BlockDelta {
                    turn_id: "t-r1".into(),
                    seq,
                    block_id: "b1".into(),
                    delta: ch.to_string(),
                }
            };
            seq += 1;
            let _ = router.on_agent_event(&ev, cancel.clone()).await;
        }
        let _ = router
            .on_agent_event(
                &AgentEvent::TurnCompleted {
                    turn_id: "t-r1".into(),
                    seq,
                    usage: None,
                },
                cancel,
            )
            .await;
        assert_eq!(router.generated_text(), sample);
    }
}

#[tokio::test]
async fn r2_streaming_line_start_context_token_table_intraword_underscore_and_leading_inline_code() {
    let clock = Arc::new(MockVoiceClock::new(0));
    let cancel = CancellationToken::new();

    // 1. Token-by-token GFM table must NOT leak the header as spoken prose.
    let mut table_router =
        ProgressiveSpeechRouter::new(SpeechRouterConfig::default(), clock.clone(), None);
    table_router.begin_turn(TurnSpeechContext::new(
        "t-r2-tbl",
        InputProvenance::UserVoice,
    ));
    let mut emitted_tbl = Vec::new();
    let table_chunks = [
        "先给你看结论，性能已经全部达标。\n",
        "| 平台 | 耗时 |\n",
        "|",
        " --- | --- |\n",
        "| macOS | 0.045ms |\n",
    ];
    for (idx, chunk) in table_chunks.iter().enumerate() {
        let ev = if idx == 0 {
            AgentEvent::BlockStarted {
                turn_id: "t-r2-tbl".into(),
                seq: 1,
                block_id: "b1".into(),
                role: BlockRole::Assistant,
                kind: BlockKind::Markdown,
                initial_text: (*chunk).to_owned(),
                meta: None,
            }
        } else {
            AgentEvent::BlockDelta {
                turn_id: "t-r2-tbl".into(),
                seq: (idx + 1) as u64,
                block_id: "b1".into(),
                delta: (*chunk).to_owned(),
            }
        };
        emitted_tbl.extend(collect_segments(
            &table_router.on_agent_event(&ev, cancel.clone()).await,
        ));
    }
    emitted_tbl.extend(collect_segments(
        &table_router
            .on_agent_event(
                &AgentEvent::TurnCompleted {
                    turn_id: "t-r2-tbl".into(),
                    seq: 10,
                    usage: None,
                },
                cancel.clone(),
            )
            .await,
    ));
    assert!(
        emitted_tbl
            .iter()
            .all(|s| !s.spoken_text.contains("平台") && !s.spoken_text.contains("耗时")),
        "GFM table header must never leak as spoken prose: {emitted_tbl:?}"
    );
    assert!(
        emitted_tbl
            .iter()
            .any(|s| s.kind == SegmentKind::Bridge && s.spoken_text == DEFAULT_TABLE_BRIDGE_PHRASE)
    );

    // 2. Mid-line `> 0`, `~~~ 标记`, and cross-chunk `spoken_` + `_until` must NOT be
    //    misclassified as line-start blockquote/fence or emphasis.
    let mut mid_router =
        ProgressiveSpeechRouter::new(SpeechRouterConfig::default(), clock.clone(), None);
    mid_router.begin_turn(TurnSpeechContext::new(
        "t-r2-mid",
        InputProvenance::UserVoice,
    ));
    let mid_chunks = [
        "先检查返回值 ",
        "> 0 且包含 ",
        "~~~ 标记以及字段 spoken_",
        "_until 是否完整。",
    ];
    let mut mid_segs = Vec::new();
    for (idx, chunk) in mid_chunks.iter().enumerate() {
        let ev = if idx == 0 {
            AgentEvent::BlockStarted {
                turn_id: "t-r2-mid".into(),
                seq: 1,
                block_id: "b1".into(),
                role: BlockRole::Assistant,
                kind: BlockKind::Markdown,
                initial_text: (*chunk).to_owned(),
                meta: None,
            }
        } else {
            AgentEvent::BlockDelta {
                turn_id: "t-r2-mid".into(),
                seq: (idx + 1) as u64,
                block_id: "b1".into(),
                delta: (*chunk).to_owned(),
            }
        };
        mid_segs.extend(collect_segments(
            &mid_router.on_agent_event(&ev, cancel.clone()).await,
        ));
    }
    mid_segs.extend(collect_segments(
        &mid_router
            .on_agent_event(
                &AgentEvent::TurnCompleted {
                    turn_id: "t-r2-mid".into(),
                    seq: 10,
                    usage: None,
                },
                cancel.clone(),
            )
            .await,
    ));
    assert!(
        mid_segs.iter().all(|s| s.kind == SegmentKind::Verbatim),
        "mid-line `~~~` must not trigger code fence Bridge: {mid_segs:?}"
    );
    let combined_mid: String = mid_segs.iter().map(|s| s.spoken_text.as_str()).collect();
    assert!(combined_mid.contains("> 0"), "mid-line `> 0` must be preserved: {combined_mid:?}");
    assert!(combined_mid.contains("标记"), "mid-line `~~~ 标记` must be spoken: {combined_mid:?}");
    assert!(
        combined_mid.contains("spoken__until"),
        "cross-chunk intraword underscores must be preserved: {combined_mid:?}"
    );

    // 3. Leading single-backtick inline code on a line without `\n` must stream first sentence immediately.
    let mut inline_router = ProgressiveSpeechRouter::new(SpeechRouterConfig::default(), clock, None);
    inline_router.begin_turn(TurnSpeechContext::new(
        "t-r2-code",
        InputProvenance::UserVoice,
    ));
    let immediate = collect_segments(
        &inline_router
            .on_agent_event(
                &AgentEvent::BlockStarted {
                    turn_id: "t-r2-code".into(),
                    seq: 1,
                    block_id: "b1".into(),
                    role: BlockRole::Assistant,
                    kind: BlockKind::Markdown,
                    initial_text: "`Cargo.toml` 已经配置完毕，随时可以直接编译。".into(),
                    meta: None,
                },
                cancel,
            )
            .await,
    );
    assert_eq!(immediate.len(), 1);
    assert_eq!(immediate[0].kind, SegmentKind::Verbatim);
    assert_eq!(immediate[0].spoken_text, "Cargo.toml 已经配置完毕，");
}

#[tokio::test]
async fn r3_streaming_decimal_version_thousands_and_barge_in_context_aware_punctuation() {
    // 1. Streaming chunker defers trailing `.` / digit-`,` so `3.14`, `v0.10.0`, `5,000` never split.
    let sanitizer = SpeakableSanitizer::default();
    let cases = [
        ("当前实测平均延迟大约是 3.", "14 毫秒，表现非常稳定。"),
        ("我们已升级到版本 v0.10.", "0，并且完成了全量测试。"),
        ("本次一共处理了大约 5,", "000 条记录，没有发现异常。"),
    ];
    for (idx, (part1, part2)) in cases.iter().enumerate() {
        let mut chunker = ProgressiveChunker::new(format!("t-r3-{idx}"), ChunkerConfig::default());
        let s1 = sanitizer.sanitize(part1, 0);
        let segs1 = chunker.push_sanitized(&s1.spoken_text, &s1.anchors);
        assert!(
            segs1.is_empty(),
            "trailing numeric `.` or `,` in {part1:?} must defer splitting: {segs1:?}"
        );
        let s2 = sanitizer.sanitize(part2, part1.len());
        let mut segs = chunker.push_sanitized(&s2.spoken_text, &s2.anchors);
        if let Some(tail) = chunker.flush() {
            segs.push(tail);
        }
        assert!(!segs.is_empty());
        let first = &segs[0].spoken_text;
        assert!(
            first.contains("3.14") || first.contains("v0.10.0") || first.contains("5,000"),
            "number/version should remain intact in first segment, got {first:?}"
        );
    }

    // 2. Barge-in `floor_chars_to_clause` must NOT truncate at `3.` inside `"当前实测延迟是 3.14 毫秒左右。"`.
    let clock = Arc::new(MockVoiceClock::new(0));
    let mut router = ProgressiveSpeechRouter::new(SpeechRouterConfig::default(), clock, None);
    let cancel = CancellationToken::new();
    router.begin_turn(TurnSpeechContext::new("t-r3-barge", InputProvenance::UserVoice));

    let text = "当前实测延迟是 3.14 毫秒左右。";
    let mut segs = collect_segments(
        &router
            .on_agent_event(
                &AgentEvent::BlockStarted {
                    turn_id: "t-r3-barge".into(),
                    seq: 1,
                    block_id: "b1".into(),
                    role: BlockRole::Assistant,
                    kind: BlockKind::Markdown,
                    initial_text: text.into(),
                    meta: None,
                },
                cancel.clone(),
            )
            .await,
    );
    segs.extend(collect_segments(
        &router
            .on_agent_event(
                &AgentEvent::TurnCompleted {
                    turn_id: "t-r3-barge".into(),
                    seq: 2,
                    usage: None,
                },
                cancel,
            )
            .await,
    ));
    assert_eq!(segs.len(), 1);
    router.register_segment_duration_ms(&segs[0].segment_id, 1_000);

    // Interrupt at 700ms (~12 chars, right past `3.14` but before final `。`):
    // Must floor to 0 (start of clause), NEVER truncating at `3.`!
    let snap = router.compute_spoken_snapshot(
        Some(&PlaybackCursor {
            segment_id: Some(segs[0].segment_id.clone()),
            epoch: 1,
            played_ms: 700,
            is_playing: true,
        }),
        &[],
    );
    assert_eq!(snap.spoken_until, Some(0));
    assert_eq!(snap.spoken_text, None);
}

#[tokio::test]
async fn r4_cancelled_no_bridge_exact_budget_snapshot_precision_and_fast_track_short_intro() {
    let clock = Arc::new(MockVoiceClock::new(0));

    // 1. Cancelled state (either pre-cancelled token or Err(VoiceError::Cancelled)) must NOT emit fallback Bridge.
    let long_prose = concat!(
        "首先你可以先检查一下本地构建缓存是否正常，",
        "然后按顺序执行全量单元测试和静态检查确保没有回归问题出现，这一步在本地通常只需要几秒钟就能跑完。",
        "接下来进入第三阶段的配置校验环节，需要重点核对每个平台的条件编译开关、环境变量覆盖优先级以及离线降级路径是否一致。",
    );
    for pre_cancel in [true, false] {
        let summarizer = RecordingTailSummarizer::failing(VoiceError::Cancelled);
        let mut router = ProgressiveSpeechRouter::new(
            SpeechRouterConfig {
                speech_budget_chars: 75,
                ..SpeechRouterConfig::default()
            },
            clock.clone(),
            Some(summarizer),
        );
        router.begin_turn(TurnSpeechContext::new(
            "t-r4-cancel",
            InputProvenance::UserVoice,
        ));
        let cancel = CancellationToken::new();
        let _ = router
            .on_agent_event(
                &AgentEvent::BlockStarted {
                    turn_id: "t-r4-cancel".into(),
                    seq: 1,
                    block_id: "b1".into(),
                    role: BlockRole::Assistant,
                    kind: BlockKind::Markdown,
                    initial_text: long_prose.into(),
                    meta: None,
                },
                cancel.clone(),
            )
            .await;
        if pre_cancel {
            cancel.cancel();
        }
        let done_segs = collect_segments(
            &router
                .on_agent_event(
                    &AgentEvent::TurnCompleted {
                        turn_id: "t-r4-cancel".into(),
                        seq: 2,
                        usage: None,
                    },
                    cancel,
                )
                .await,
        );
        assert!(
            done_segs.is_empty(),
            "cancelled turn must never emit fallback Bridge (pre_cancel={pre_cancel}): {done_segs:?}"
        );
    }

    // 2. Exact budget match with trailing non-speakable markdown (e.g. `**`) must NOT trigger Tail Handoff.
    let summarizer_exact = RecordingTailSummarizer::succeeding("unexpected tail summary");
    let mut exact_router = ProgressiveSpeechRouter::new(
        SpeechRouterConfig {
            speech_budget_chars: 18,
            ..SpeechRouterConfig::default()
        },
        clock.clone(),
        Some(summarizer_exact.clone()),
    );
    exact_router.begin_turn(TurnSpeechContext::new(
        "t-r4-exact",
        InputProvenance::UserVoice,
    ));
    let cancel = CancellationToken::new();
    let a1 = collect_segments(
        &exact_router
            .on_agent_event(
                &AgentEvent::BlockStarted {
                    turn_id: "t-r4-exact".into(),
                    seq: 1,
                    block_id: "b1".into(),
                    role: BlockRole::Assistant,
                    kind: BlockKind::Markdown,
                    initial_text: "**一二三四五六七八九十一二三四五六七。**".into(), // exactly 18 spoken chars
                    meta: None,
                },
                cancel.clone(),
            )
            .await,
    );
    assert_eq!(a1.len(), 1);
    let a2 = collect_segments(
        &exact_router
            .on_agent_event(
                &AgentEvent::TurnCompleted {
                    turn_id: "t-r4-exact".into(),
                    seq: 2,
                    usage: None,
                },
                cancel.clone(),
            )
            .await,
    );
    assert!(
        a2.is_empty(),
        "exact budget with only trailing markdown syntax must not trigger Tail Handoff: {a2:?}"
    );
    assert!(summarizer_exact.requests().is_empty());

    // 3. `compute_spoken_snapshot`: safe_chars == 0 stays at 0 (not stripped `# ` byte 2), and
    //    prior segments before active_seg_id are implicitly merged as completed.
    let mut snap_router =
        ProgressiveSpeechRouter::new(SpeechRouterConfig::default(), clock.clone(), None);
    snap_router.begin_turn(TurnSpeechContext::new(
        "t-r4-snap",
        InputProvenance::UserVoice,
    ));
    let md_text = "# 第一句已经准备就绪，\n## 第二句刚刚开始播报，还没讲完。";
    let mut snap_segs = collect_segments(
        &snap_router
            .on_agent_event(
                &AgentEvent::BlockStarted {
                    turn_id: "t-r4-snap".into(),
                    seq: 1,
                    block_id: "b1".into(),
                    role: BlockRole::Assistant,
                    kind: BlockKind::Markdown,
                    initial_text: md_text.into(),
                    meta: None,
                },
                cancel.clone(),
            )
            .await,
    );
    snap_segs.extend(collect_segments(
        &snap_router
            .on_agent_event(
                &AgentEvent::TurnCompleted {
                    turn_id: "t-r4-snap".into(),
                    seq: 2,
                    usage: None,
                },
                cancel.clone(),
            )
            .await,
    ));
    assert!(snap_segs.len() >= 2);
    snap_router.register_segment_duration_ms(&snap_segs[0].segment_id, 1_000);
    snap_router.register_segment_duration_ms(&snap_segs[1].segment_id, 1_000);

    // Interrupt at start of seg 0 (safe_chars == 0): must be Some(0), NOT byte 2 after `# `!
    let snap0 = snap_router.compute_spoken_snapshot(
        Some(&PlaybackCursor {
            segment_id: Some(snap_segs[0].segment_id.clone()),
            epoch: 1,
            played_ms: 50,
            is_playing: true,
        }),
        &[],
    );
    assert_eq!(snap0.spoken_until, Some(0));
    assert_eq!(snap0.spoken_text, None);

    // Interrupt at start of seg 1 WITHOUT passing seg 0 in `completed_segments`:
    // Seg 0 must be implicitly merged as completed, and safe_chars == 0 on seg 1 must NOT
    // advance past `\n## ` to seg 1's start_byte!
    let snap1 = snap_router.compute_spoken_snapshot(
        Some(&PlaybackCursor {
            segment_id: Some(snap_segs[1].segment_id.clone()),
            epoch: 1,
            played_ms: 50,
            is_playing: true,
        }),
        &[],
    );
    let seg0_end = snap_segs[0].anchors.last().unwrap().1;
    assert_eq!(snap1.spoken_until, Some(seg0_end));
    assert_eq!(
        snap1.spoken_text.as_deref(),
        Some(snap_segs[0].spoken_text.as_str())
    );

    // 4. FastTrack short lead-in (<12 chars buffered in chunker) hitting code fence must NOT be dropped.
    let mut ft_router = ProgressiveSpeechRouter::new(SpeechRouterConfig::default(), clock, None);
    ft_router.begin_turn(TurnSpeechContext::new(
        "t-r4-ft",
        InputProvenance::UserVoice,
    ));
    let ft1 = collect_segments(
        &ft_router
            .on_agent_event(
                &AgentEvent::BlockStarted {
                    turn_id: "t-r4-ft".into(),
                    seq: 1,
                    block_id: "b1".into(),
                    role: BlockRole::Assistant,
                    kind: BlockKind::Markdown,
                    initial_text: "看这段代码：\n".into(), // 6 chars < 12 -> buffered in chunker
                    meta: None,
                },
                cancel.clone(),
            )
            .await,
    );
    assert!(ft1.is_empty());

    let ft2 = collect_segments(
        &ft_router
            .on_agent_event(
                &AgentEvent::BlockDelta {
                    turn_id: "t-r4-ft".into(),
                    seq: 2,
                    block_id: "b1".into(),
                    delta: "```rust\nfn main() {}\n```\n".into(),
                },
                cancel,
            )
            .await,
    );
    assert_eq!(ft2.len(), 2, "short FastTrack lead-in must flush before Bridge: {ft2:?}");
    assert_eq!(ft2[0].kind, SegmentKind::Verbatim);
    assert_eq!(ft2[0].spoken_text, "看这段代码：");
    assert_eq!(ft2[1].kind, SegmentKind::Bridge);
    assert_eq!(ft2[1].spoken_text, DEFAULT_CODE_BRIDGE_PHRASE);
}

// ============================================================================
// 6. Round 2 Fix Regression Tests (R2-Required-1)
// ============================================================================

#[tokio::test]
async fn r2_required_1_english_trailing_period_plus_leading_space_never_drops_first_segment() {
    let clock = Arc::new(MockVoiceClock::new(0));
    let mut router = ProgressiveSpeechRouter::new(SpeechRouterConfig::default(), clock, None);
    let cancel = CancellationToken::new();

    router.begin_turn(TurnSpeechContext::new(
        "t-r2-en-sep",
        InputProvenance::UserVoice,
    ));

    let part1 = "The build succeeded without any errors.";
    let part2 = " Next we can deploy to staging.";

    // Delta 1 ends with `.`, deferred by R3 until next chunk confirms it is not numeric/version.
    let segs1 = collect_segments(
        &router
            .on_agent_event(
                &AgentEvent::BlockStarted {
                    turn_id: "t-r2-en-sep".into(),
                    seq: 1,
                    block_id: "b1".into(),
                    role: BlockRole::Assistant,
                    kind: BlockKind::Markdown,
                    initial_text: part1.into(),
                    meta: None,
                },
                cancel.clone(),
            )
            .await,
    );
    assert!(segs1.is_empty());

    // Delta 2 begins with a leading space -> `needs_sep = true` injects `" "`, unlocking part1!
    let segs2 = collect_segments(
        &router
            .on_agent_event(
                &AgentEvent::BlockDelta {
                    turn_id: "t-r2-en-sep".into(),
                    seq: 2,
                    block_id: "b1".into(),
                    delta: part2.into(),
                },
                cancel.clone(),
            )
            .await,
    );
    let segs3 = collect_segments(
        &router
            .on_agent_event(
                &AgentEvent::TurnCompleted {
                    turn_id: "t-r2-en-sep".into(),
                    seq: 3,
                    usage: None,
                },
                cancel,
            )
            .await,
    );

    let mut all_segs = segs1;
    all_segs.extend(segs2);
    all_segs.extend(segs3);

    assert_eq!(
        all_segs.len(),
        2,
        "both sentences must be emitted without dropping segment 1: {all_segs:?}"
    );
    assert_eq!(all_segs[0].segment_id, "t-r2-en-sep-seg-1");
    assert_eq!(all_segs[1].segment_id, "t-r2-en-sep-seg-2");
    assert_eq!(all_segs[0].spoken_text, part1);
    assert_eq!(all_segs[1].spoken_text, "Next we can deploy to staging.");

    let full = router.generated_text();
    assert_eq!(full, format!("{part1}{part2}"));
    for seg in &all_segs {
        assert_anchors_valid(full, 0, &seg.spoken_text, &seg.anchors);
    }

    // Verify `spoken_until` tracks both segments accurately after seg-1 and seg-2 complete.
    let snap_after_1 = router.compute_spoken_snapshot(None, std::slice::from_ref(&all_segs[0].segment_id));
    assert_eq!(snap_after_1.spoken_until, Some(part1.len()));
    assert_eq!(snap_after_1.spoken_text.as_deref(), Some(part1));

    let snap_after_2 = router.compute_spoken_snapshot(
        None,
        &[all_segs[0].segment_id.clone(), all_segs[1].segment_id.clone()],
    );
    assert_eq!(snap_after_2.spoken_until, Some(full.len()));
}

#[tokio::test]
async fn r2_required_1_max_chars_minus_one_forced_split_on_separator_never_drops_segment() {
    let clock = Arc::new(MockVoiceClock::new(0));
    let config = SpeechRouterConfig::default(); // first_sentence_max_chars = 40
    let mut router = ProgressiveSpeechRouter::new(config, clock, None);
    let cancel = CancellationToken::new();

    router.begin_turn(TurnSpeechContext::new(
        "t-r2-max-sep",
        InputProvenance::UserVoice,
    ));

    // Exactly 39 unpunctuated characters (`first_sentence_max_chars - 1`).
    let part1 = "alpha beta gamma delta epsilon zeta eta";
    assert_eq!(part1.chars().count(), 39);
    let part2 = " theta iota kappa lambda";

    let segs1 = collect_segments(
        &router
            .on_agent_event(
                &AgentEvent::BlockStarted {
                    turn_id: "t-r2-max-sep".into(),
                    seq: 1,
                    block_id: "b1".into(),
                    role: BlockRole::Assistant,
                    kind: BlockKind::Markdown,
                    initial_text: part1.into(),
                    meta: None,
                },
                cancel.clone(),
            )
            .await,
    );
    assert!(segs1.is_empty());

    // Delta 2 starts with a space -> `needs_sep = true` injects `" "`, hitting 40 chars and
    // forcing a split that MUST be emitted (never dropped) with contiguous segment IDs.
    let segs2 = collect_segments(
        &router
            .on_agent_event(
                &AgentEvent::BlockDelta {
                    turn_id: "t-r2-max-sep".into(),
                    seq: 2,
                    block_id: "b1".into(),
                    delta: part2.into(),
                },
                cancel.clone(),
            )
            .await,
    );
    let segs3 = collect_segments(
        &router
            .on_agent_event(
                &AgentEvent::TurnCompleted {
                    turn_id: "t-r2-max-sep".into(),
                    seq: 3,
                    usage: None,
                },
                cancel,
            )
            .await,
    );

    let mut all_segs = segs1;
    all_segs.extend(segs2);
    all_segs.extend(segs3);

    assert_eq!(
        all_segs.len(),
        2,
        "forced split triggered by separator space must not be dropped: {all_segs:?}"
    );
    assert_eq!(all_segs[0].segment_id, "t-r2-max-sep-seg-1");
    assert_eq!(all_segs[1].segment_id, "t-r2-max-sep-seg-2");
    assert_eq!(all_segs[0].spoken_text, part1);
    assert_eq!(all_segs[1].spoken_text, "theta iota kappa lambda");
}

#[tokio::test]
async fn m4_polish_4_default_3500ms_single_status_hint_and_zero_disable() {
    use furifuri_core::VoiceSettings;

    // 1. Default SpeechRouterConfig: delay = 3500ms, max = 1 hint per turn.
    let clock = Arc::new(MockVoiceClock::new(20_000));
    let mut router = ProgressiveSpeechRouter::new(
        SpeechRouterConfig::default(),
        clock.clone(),
        None,
    );
    let cancel = CancellationToken::new();

    router.begin_turn(TurnSpeechContext {
        turn_id: "t-default-3500".into(),
        provenance: InputProvenance::UserVoice,
        user_prompt_text: "帮我查一下今天的天气".into(),
        has_attachments: false,
        has_heavy_tools: false,
    });
    let _ = router
        .on_agent_event(
            &AgentEvent::BlockStarted {
                turn_id: "t-default-3500".into(),
                seq: 1,
                block_id: "r1".into(),
                role: BlockRole::Assistant,
                kind: BlockKind::Reasoning,
                initial_text: "思考中...".into(),
                meta: None,
            },
            cancel.clone(),
        )
        .await;

    // At +3499ms -> still silent.
    clock.advance_ms(3_499);
    assert!(router.poll_status_hint().is_none());

    // At +3500ms -> 1st (and only) StatusHint fires.
    clock.advance_ms(1);
    let hint = router
        .poll_status_hint()
        .expect("default status hint should fire at 3500ms");
    assert!(matches!(
        hint,
        RouterAction::EmitSegment {
            segment: SpeechSegment {
                kind: SegmentKind::StatusHint,
                ..
            },
            ..
        }
    ));

    // Even after +30_000ms -> NO 2nd hint!
    clock.advance_ms(30_000);
    assert!(router.poll_status_hint().is_none());

    // 2. VoiceSettings { status_hints_enabled: false } -> max_status_hints == 0 -> completely silent.
    let voice_off = VoiceSettings {
        status_hints_enabled: false,
        ..VoiceSettings::default()
    };
    let cfg_off = SpeechRouterConfig::from_settings(OutputSafetyMode::Auto, &voice_off);
    assert_eq!(cfg_off.max_status_hints, 0);

    let clock_off = Arc::new(MockVoiceClock::new(30_000));
    let mut router_off = ProgressiveSpeechRouter::new(cfg_off, clock_off.clone(), None);
    router_off.begin_turn(TurnSpeechContext {
        turn_id: "t-hints-off".into(),
        provenance: InputProvenance::UserVoice,
        user_prompt_text: "帮我分析一下代码".into(),
        has_attachments: false,
        has_heavy_tools: false,
    });
    let _ = router_off
        .on_agent_event(
            &AgentEvent::BlockStarted {
                turn_id: "t-hints-off".into(),
                seq: 1,
                block_id: "r2".into(),
                role: BlockRole::Assistant,
                kind: BlockKind::Reasoning,
                initial_text: "分析中...".into(),
                meta: None,
            },
            cancel,
        )
        .await;
    clock_off.advance_ms(60_000);
    assert!(
        router_off.poll_status_hint().is_none(),
        "max_status_hints = 0 must never emit any status hint"
    );
}
