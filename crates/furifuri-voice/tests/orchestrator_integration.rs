//! Deterministic offline integration tests for [`furifuri_voice::orchestrator::VoiceOrchestrator`].
//!
//! Strictly uses `MockSttProvider`, `MockTtsProvider`, `MockPlaybackSink`, `MockVoiceClock`,
//! and deterministic synchronization primitives (zero real wall-clock `tokio::time::sleep`
//! dependencies and zero network requests).

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use furifuri_core::{
    AgentEvent, AudioTransport, BlockKind, BlockRole, ConversationAgentEvent, InterruptReason,
    InterruptedTurnInfo, MediaActivity, OutputSafetyMode, ProviderConfig, SegmentKind,
    SensitivityLevel, TtsBackendKind, TurnFailureKind, VoiceSettings,
};
use furifuri_voice::error::VoiceError;
use furifuri_voice::mock::{MockPlaybackSink, MockSttProvider, MockSttStep, MockTtsProvider};
use furifuri_voice::orchestrator::{
    NoopTailSummarizer, RuntimeNoticeLevel, SpeechInterruptionReport, TranscriptSource,
    VoiceEarconCue, VoiceOrchestrator, VoiceOrchestratorConfig, VoiceOrchestratorDeps,
    VoiceOrchestratorEvent,
};
use furifuri_voice::traits::{
    MediaActivityProbe, MockVoiceClock, PlaybackSink, SttProvider, SttSession, TailSummarizer,
    TtsProvider, VoiceClock,
};
use furifuri_voice::types::{
    ActivityMode, HotwordSet, PlaybackCursor, SttSessionConfig, TailSummaryRequest,
    TranscriptEvent,
};
use futures_util::future::BoxFuture;
use tokio::sync::{Notify, broadcast};
use tokio_util::sync::CancellationToken;

// ============================================================================
// Deterministic Test Doubles (Zero Wall-Clock Sleep)
// ============================================================================

struct ConfigurableMediaProbe {
    activity: Mutex<MediaActivity>,
}

impl ConfigurableMediaProbe {
    fn new(initial: MediaActivity) -> Self {
        Self {
            activity: Mutex::new(initial),
        }
    }

    fn set(&self, next: MediaActivity) {
        *self.activity.lock().unwrap() = next;
    }
}

impl MediaActivityProbe for ConfigurableMediaProbe {
    fn probe(&self) -> MediaActivity {
        *self.activity.lock().unwrap()
    }
}

struct MockTailSummarizer {
    summary: String,
    calls: Mutex<Vec<TailSummaryRequest>>,
}

impl MockTailSummarizer {
    fn new(summary: impl Into<String>) -> Self {
        Self {
            summary: summary.into(),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn recorded_calls(&self) -> Vec<TailSummaryRequest> {
        self.calls.lock().unwrap().clone()
    }
}

impl TailSummarizer for MockTailSummarizer {
    fn summarize_tail(
        &self,
        request: TailSummaryRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<String, VoiceError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(VoiceError::Cancelled);
            }
            self.calls.lock().unwrap().push(request);
            Ok(self.summary.clone())
        })
    }
}

/// Wraps [`MockSttProvider`] with a deterministic gate so tests can push PCM frames BEFORE
/// `SttProvider::open()` resolves and assert ordered pre-buffer flushing without wall-clock sleeps.
struct GatedSttProvider {
    inner: MockSttProvider,
    gate: Arc<Notify>,
    released: std::sync::atomic::AtomicBool,
    open_started: Arc<Notify>,
    started_flag: std::sync::atomic::AtomicBool,
    gated_once: std::sync::atomic::AtomicBool,
}

impl GatedSttProvider {
    fn new(inner: MockSttProvider) -> Self {
        Self {
            inner,
            gate: Arc::new(Notify::new()),
            released: std::sync::atomic::AtomicBool::new(false),
            open_started: Arc::new(Notify::new()),
            started_flag: std::sync::atomic::AtomicBool::new(false),
            gated_once: std::sync::atomic::AtomicBool::new(true),
        }
    }

    async fn wait_open_started(&self) {
        if self.started_flag.load(Ordering::Acquire) {
            return;
        }
        let notified = self.open_started.notified();
        if !self.started_flag.load(Ordering::Acquire) {
            notified.await;
        }
    }

    fn release_open(&self) {
        self.released.store(true, Ordering::Release);
        self.gate.notify_waiters();
    }
}

impl SttProvider for GatedSttProvider {
    fn provider_id(&self) -> &str {
        self.inner.provider_id()
    }

    fn open(
        &self,
        config: SttSessionConfig,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<Box<dyn SttSession>, VoiceError>> {
        Box::pin(async move {
            if self.gated_once.swap(false, Ordering::AcqRel) {
                self.started_flag.store(true, Ordering::Release);
                self.open_started.notify_waiters();
                if !self.released.load(Ordering::Acquire) {
                    let notified = self.gate.notified();
                    if !self.released.load(Ordering::Acquire) {
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => return Err(VoiceError::Cancelled),
                            _ = notified => {}
                        }
                    }
                }
            }
            self.inner.open(config, cancel).await
        })
    }
}

/// Controlled [`PlaybackSink`] that simulates an asynchronous speaker ring buffer where
/// `played_ms` and `is_playing` are advanced explicitly by tests (for mid-segment barge-in
/// and exact speaker-synchronized caption verification without wall-clock sleeps).
struct ControlledPlaybackSink {
    epoch: AtomicU64,
    clear_count: AtomicUsize,
    state: Mutex<ControlledPlaybackState>,
    write_notify: Notify,
}

struct ControlledPlaybackState {
    writes: Vec<(String, u64, usize)>,
    cursor: PlaybackCursor,
}

impl ControlledPlaybackSink {
    fn new() -> Self {
        Self {
            epoch: AtomicU64::new(0),
            clear_count: AtomicUsize::new(0),
            state: Mutex::new(ControlledPlaybackState {
                writes: Vec::new(),
                cursor: PlaybackCursor::default(),
            }),
            write_notify: Notify::new(),
        }
    }

    fn set_cursor(&self, segment_id: Option<&str>, played_ms: u64, is_playing: bool) {
        let mut guard = self.state.lock().unwrap();
        guard.cursor = PlaybackCursor {
            segment_id: segment_id.map(ToOwned::to_owned),
            epoch: self.epoch.load(Ordering::Acquire),
            played_ms,
            is_playing,
        };
    }

    fn clear_count(&self) -> usize {
        self.clear_count.load(Ordering::Acquire)
    }

    fn write_count(&self) -> usize {
        self.state.lock().unwrap().writes.len()
    }

    async fn wait_writes_at_least(&self, min_writes: usize) {
        for _ in 0..200 {
            if self.write_count() >= min_writes {
                return;
            }
            let notified = self.write_notify.notified();
            if self.write_count() >= min_writes {
                return;
            }
            tokio::select! {
                _ = notified => {}
                _ = tokio::task::yield_now() => {}
            }
        }
        panic!(
            "timed out waiting for {min_writes} writes (observed {})",
            self.write_count()
        );
    }
}

impl PlaybackSink for ControlledPlaybackSink {
    fn push_segment_pcm<'a>(
        &'a self,
        segment_id: &'a str,
        epoch: u64,
        samples: &'a [f32],
        _sample_rate_hz: u32,
        _channels: u16,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<(), VoiceError>> {
        Box::pin(async move {
            if samples.is_empty() {
                return Ok(());
            }
            if cancel.is_cancelled() || self.epoch.load(Ordering::Acquire) != epoch {
                return Err(VoiceError::Cancelled);
            }
            {
                let mut guard = self.state.lock().unwrap();
                if guard.cursor.segment_id.is_none() {
                    guard.cursor.segment_id = Some(segment_id.to_owned());
                    guard.cursor.epoch = epoch;
                    guard.cursor.played_ms = 0;
                    guard.cursor.is_playing = true;
                }
                guard
                    .writes
                    .push((segment_id.to_owned(), epoch, samples.len()));
            }
            self.write_notify.notify_waiters();
            Ok(())
        })
    }

    fn clear_playback(&self) -> Result<u64, VoiceError> {
        self.clear_count.fetch_add(1, Ordering::AcqRel);
        let next = self.epoch.fetch_add(1, Ordering::AcqRel) + 1;
        let mut guard = self.state.lock().unwrap();
        guard.cursor = PlaybackCursor {
            segment_id: None,
            epoch: next,
            played_ms: 0,
            is_playing: false,
        };
        Ok(next)
    }

    fn playback_cursor(&self) -> PlaybackCursor {
        self.state.lock().unwrap().cursor.clone()
    }
}

/// Helper to receive the next event matching a predicate, driving yields deterministically.
async fn recv_until<F>(
    rx: &mut broadcast::Receiver<VoiceOrchestratorEvent>,
    recorded: &mut Vec<VoiceOrchestratorEvent>,
    mut predicate: F,
) -> VoiceOrchestratorEvent
where
    F: FnMut(&VoiceOrchestratorEvent) -> bool,
{
    for _ in 0..500 {
        while let Ok(ev) = rx.try_recv() {
            let matched = predicate(&ev);
            recorded.push(ev.clone());
            if matched {
                return ev;
            }
        }
        tokio::task::yield_now().await;
    }
    panic!("event predicate not satisfied; recorded events: {recorded:#?}");
}

async fn yield_rounds(n: usize) {
    for _ in 0..n {
        tokio::task::yield_now().await;
    }
}

fn drain_events(
    rx: &mut broadcast::Receiver<VoiceOrchestratorEvent>,
    out: &mut Vec<VoiceOrchestratorEvent>,
) {
    while let Ok(ev) = rx.try_recv() {
        out.push(ev);
    }
}

fn conv_event(event: AgentEvent) -> ConversationAgentEvent {
    ConversationAgentEvent {
        conversation_id: "conv-1".to_owned(),
        event,
    }
}

// ============================================================================
// Scenario 1: End-to-End Dual-Mode Main Pipeline
// (PTT + pre-buffer + streaming Partial/Final -> Progressive TTS -> Captions ->
//  Follow-up Auto-Entry -> 300ms near-field onset -> AutoEndpoint follow-up commit)
// ============================================================================

#[tokio::test]
async fn scenario_1_end_to_end_ptt_progressive_tts_captions_and_follow_up_chain() {
    let clock = Arc::new(MockVoiceClock::new(10_000));
    let media = Arc::new(ConfigurableMediaProbe::new(MediaActivity::Inactive));
    let playback = Arc::new(MockPlaybackSink::new());

    let raw_stt = MockSttProvider::new(Vec::new()).with_session_scripts(vec![
        // Session 1: PTT Manual
        vec![
            MockSttStep::Event(TranscriptEvent::Partial {
                text: "帮我查".into(),
            }),
            MockSttStep::WaitForFinish,
            MockSttStep::Event(TranscriptEvent::Final {
                text: "帮我查一下今天天气".into(),
                language_code: Some("zh-CN".into()),
            }),
            MockSttStep::Event(TranscriptEvent::EndOfTurn),
        ],
        // Session 2: Follow-up AutoEndpoint
        vec![
            MockSttStep::WaitForFinish,
            MockSttStep::Event(TranscriptEvent::Final {
                text: "明天呢".into(),
                language_code: Some("zh-CN".into()),
            }),
            MockSttStep::Event(TranscriptEvent::EndOfTurn),
        ],
    ]);
    let stt = Arc::new(GatedSttProvider::new(raw_stt.clone()));
    let tts = Arc::new(
        MockTtsProvider::new()
            .with_samples_per_segment(4_800)
            .with_chunks_per_segment(2),
    );

    let cfg = VoiceOrchestratorConfig {
        input_transport: AudioTransport::BuiltIn,
        output_transport: AudioTransport::BuiltIn,
        ..VoiceOrchestratorConfig::default()
    };

    let orch = VoiceOrchestrator::new(
        VoiceOrchestratorDeps {
            stt: Arc::clone(&stt) as Arc<dyn SttProvider>,
            primary_tts: Arc::clone(&tts) as Arc<dyn TtsProvider>,
            fallback_tts: None,
            playback: Arc::clone(&playback) as Arc<dyn PlaybackSink>,
            tail_summarizer: Arc::new(NoopTailSummarizer),
            media_probe: Arc::clone(&media) as Arc<dyn MediaActivityProbe>,
            clock: Arc::clone(&clock) as Arc<dyn VoiceClock>,
        },
        cfg,
    );

    let mut rx = orch.subscribe();
    let mut events = Vec::new();
    assert!(orch.status().ready);

    // 1. PTT Press + push pre-buffered PCM frames BEFORE SttProvider::open() resolves.
    let hotwords = HotwordSet::new(vec!["Furifuri".into()], SensitivityLevel::Normal, true);
    let interrupt = orch.on_ptt_press(hotwords.clone(), Some("zh-CN".into()));
    assert!(interrupt.is_none());
    assert!(orch.status().stt_active);

    // Wait until SttProvider::open() is actively mid-handshake, then push 5 pre-buffered frames.
    stt.wait_open_started().await;
    let frame = vec![500i16; 160]; // 10ms @ 16kHz
    for _ in 0..5 {
        orch.push_capture_frame(&frame, true, 0.20);
    }

    // Release STT handshake gate; all 5 pre-buffered frames must flush in order.
    stt.release_open();
    let draft_ev = recv_until(&mut rx, &mut events, |e| {
        matches!(
            e,
            VoiceOrchestratorEvent::DraftUpdated {
                source: TranscriptSource::Ptt,
                provisional_text,
                ..
            } if provisional_text == "帮我查"
        )
    })
    .await;
    assert!(matches!(
        draft_ev,
        VoiceOrchestratorEvent::DraftUpdated { .. }
    ));

    // Push 5 more frames while live, then release PTT.
    for _ in 0..5 {
        orch.push_capture_frame(&frame, true, 0.20);
    }
    orch.on_ptt_release();

    let committed = recv_until(&mut rx, &mut events, |e| {
        matches!(e, VoiceOrchestratorEvent::TranscriptCommitted { .. })
    })
    .await;
    assert_eq!(
        committed,
        VoiceOrchestratorEvent::TranscriptCommitted {
            text: "帮我查一下今天天气".into(),
            language_code: Some("zh-CN".into()),
            source: TranscriptSource::Ptt,
        }
    );
    assert_eq!(raw_stt.total_pushed_samples(), 10 * 160);
    assert_eq!(raw_stt.recorded_configs()[0].activity_mode, ActivityMode::Manual);
    assert_eq!(raw_stt.recorded_hotwords()[0], hotwords);
    assert!(events.contains(&VoiceOrchestratorEvent::EarconRequested(
        VoiceEarconCue::PttStart
    )));
    assert!(events.contains(&VoiceOrchestratorEvent::EarconRequested(
        VoiceEarconCue::PttStop
    )));

    // 2. Drive Assistant Turn via ConversationAgentEvent -> Progressive TTS -> Captions -> Follow-up.
    orch.begin_voice_turn("turn-1".into(), None);
    orch.on_conversation_event(conv_event(AgentEvent::TurnStarted {
        turn_id: "turn-1".into(),
        seq: 1,
    }))
    .await;
    orch.on_conversation_event(conv_event(AgentEvent::BlockStarted {
        turn_id: "turn-1".into(),
        seq: 2,
        block_id: "b-1".into(),
        role: BlockRole::Assistant,
        kind: BlockKind::Markdown,
        initial_text: String::new(),
        meta: None,
    }))
    .await;
    // Two distinct sentences so captions transition cleanly across segments.
    orch.on_conversation_event(conv_event(AgentEvent::BlockDelta {
        turn_id: "turn-1".into(),
        seq: 3,
        block_id: "b-1".into(),
        delta: "今天北京晴朗温暖，最高气温二十四度。".into(),
    }))
    .await;
    orch.on_conversation_event(conv_event(AgentEvent::BlockDelta {
        turn_id: "turn-1".into(),
        seq: 4,
        block_id: "b-1".into(),
        delta: "晚上微风很舒服，非常适合出门散步放松一下，记得带件薄外套以免着凉。".into(),
    }))
    .await;
    orch.on_conversation_event(conv_event(AgentEvent::BlockCompleted {
        turn_id: "turn-1".into(),
        seq: 5,
        block_id: "b-1".into(),
    }))
    .await;
    orch.on_conversation_event(conv_event(AgentEvent::TurnCompleted {
        turn_id: "turn-1".into(),
        seq: 6,
        usage: None,
    }))
    .await;

    // Wait for Follow-up auto-entry once all segments finish playing.
    let fu_ev = recv_until(&mut rx, &mut events, |e| {
        matches!(
            e,
            VoiceOrchestratorEvent::FollowUpChanged {
                active: true,
                expires_at_ms: Some(16_000)
            }
        )
    })
    .await;
    assert_eq!(
        fu_ev,
        VoiceOrchestratorEvent::FollowUpChanged {
            active: true,
            expires_at_ms: Some(16_000),
        }
    );
    drain_events(&mut rx, &mut events);
    assert!(events.contains(&VoiceOrchestratorEvent::EarconRequested(
        VoiceEarconCue::FollowUpOpen
    )));

    // Verify multi-segment synthesis and low-frequency caption switches (only on segment transitions + clear).
    assert!(playback.recorded_writes().len() >= 4); // >= 2 segments * 2 chunks
    let caption_events: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            VoiceOrchestratorEvent::CaptionChanged { caption } => Some(caption.clone()),
            _ => None,
        })
        .collect();
    // Should have >= 2 non-None captions (distinct segments) followed by final None clear.
    let non_none_seg_ids: Vec<_> = caption_events
        .iter()
        .filter_map(|c| c.as_ref().map(|s| s.segment_id.clone()))
        .collect();
    assert!(non_none_seg_ids.len() >= 2);
    // No consecutive duplicate segment captions (no high-frequency played_ms spam).
    for win in non_none_seg_ids.windows(2) {
        assert_ne!(win[0], win[1]);
    }
    assert_eq!(caption_events.last(), Some(&None));

    // 3. In Follow-up Armed state: push 300ms (30 * 10ms) near-field speech frames (rms 0.16 >= 0.20 * 0.5).
    let samples_before_fu = raw_stt.total_pushed_samples();
    for _ in 0..30 {
        clock.advance_ms(10);
        orch.push_capture_frame(&frame, true, 0.16);
    }
    assert!(orch.status().stt_active);

    // Push 700ms silence frames (70 * 10ms) to trigger AutoEndpoint EndOfSpeech -> finish_input().
    for _ in 0..70 {
        clock.advance_ms(10);
        orch.push_capture_frame(&frame, false, 0.001);
    }

    let fu_commit = recv_until(&mut rx, &mut events, |e| {
        matches!(
            e,
            VoiceOrchestratorEvent::TranscriptCommitted {
                source: TranscriptSource::FollowUp,
                ..
            }
        )
    })
    .await;
    assert_eq!(
        fu_commit,
        VoiceOrchestratorEvent::TranscriptCommitted {
            text: "明天呢".into(),
            language_code: Some("zh-CN".into()),
            source: TranscriptSource::FollowUp,
        }
    );

    // Verify AutoEndpoint mode & rolling pre-buffer drained into Follow-up STT (>= 30 onset frames).
    assert_eq!(raw_stt.open_count(), 2);
    assert_eq!(
        raw_stt.recorded_configs()[1].activity_mode,
        ActivityMode::AutoEndpoint
    );
    let fu_samples = raw_stt.total_pushed_samples() - samples_before_fu;
    assert!(
        fu_samples >= 30 * 160,
        "expected >= 30 pre-buffered onset frames drained, got {fu_samples} samples"
    );

    orch.shutdown(Duration::from_millis(50)).await;
    assert_eq!(orch.active_task_count(), 0);
}

// ============================================================================
// Scenario 2: Mid-Playback Barge-in (Both PTT and `stop_speech()`)
// ============================================================================

#[tokio::test]
async fn scenario_2_barge_in_via_ptt_and_stop_speech_reports_conservative_spoken_until() {
    let clock = Arc::new(MockVoiceClock::new(1_000));
    let media = Arc::new(ConfigurableMediaProbe::new(MediaActivity::Inactive));
    let playback = Arc::new(ControlledPlaybackSink::new());
    let stt = Arc::new(MockSttProvider::new(vec![
        MockSttStep::WaitForFinish,
        MockSttStep::Event(TranscriptEvent::EndOfTurn),
    ]));
    let tts = Arc::new(
        MockTtsProvider::new()
            .with_samples_per_segment(4_800) // 200ms @ 24kHz
            .with_chunks_per_segment(1),
    );

    let cfg = VoiceOrchestratorConfig {
        input_transport: AudioTransport::BuiltIn,
        output_transport: AudioTransport::BuiltIn,
        ..VoiceOrchestratorConfig::default()
    };

    let orch = VoiceOrchestrator::new(
        VoiceOrchestratorDeps {
            stt: Arc::clone(&stt) as Arc<dyn SttProvider>,
            primary_tts: Arc::clone(&tts) as Arc<dyn TtsProvider>,
            fallback_tts: None,
            playback: Arc::clone(&playback) as Arc<dyn PlaybackSink>,
            tail_summarizer: Arc::new(NoopTailSummarizer),
            media_probe: Arc::clone(&media) as Arc<dyn MediaActivityProbe>,
            clock: Arc::clone(&clock) as Arc<dyn VoiceClock>,
        },
        cfg,
    );

    let mut rx = orch.subscribe();
    let mut events = Vec::new();

    // --- Part A: Barge-in via `on_ptt_press` during active playback ---
    orch.begin_voice_turn("turn-a".into(), None);
    orch.on_conversation_event(conv_event(AgentEvent::TurnStarted {
        turn_id: "turn-a".into(),
        seq: 1,
    }))
    .await;
    orch.on_conversation_event(conv_event(AgentEvent::BlockStarted {
        turn_id: "turn-a".into(),
        seq: 2,
        block_id: "b-a".into(),
        role: BlockRole::Assistant,
        kind: BlockKind::Markdown,
        initial_text: String::new(),
        meta: None,
    }))
    .await;
    // Emit two segments: seg-1 completed, seg-2 halfway played at barge-in time.
    let raw_part1 = "第一句已经完整播报结束了，";
    let raw_part2 = "第二句前半段已经听到了，第二句后半段还没播到那里去呢，所以绝对不能算进去。";
    orch.on_conversation_event(conv_event(AgentEvent::BlockDelta {
        turn_id: "turn-a".into(),
        seq: 3,
        block_id: "b-a".into(),
        delta: format!("{raw_part1}{raw_part2}"),
    }))
    .await;

    playback.wait_writes_at_least(2).await;
    // Simulate playback cursor having finished seg-1 and playing 100ms / 200ms of seg-2.
    let segs = tts.enqueued_segments();
    assert!(segs.len() >= 2);
    let seg2_id = segs[1].segment_id.clone();
    playback.set_cursor(Some(&seg2_id), 100, true);

    let clears_before = playback.clear_count();
    let report = orch
        .on_ptt_press(HotwordSet::empty(), None)
        .expect("barge-in during AssistantTurn must return SpeechInterruptionReport");

    assert_eq!(playback.clear_count(), clears_before + 1);
    assert_eq!(report.turn_id, "turn-a");
    let full_raw = format!("{raw_part1}{raw_part2}");
    let spoken_until = report.spoken_until.expect("spoken_until must be Some");
    assert!(full_raw.is_char_boundary(spoken_until));
    assert!(
        spoken_until >= raw_part1.len() && spoken_until < full_raw.len(),
        "expected conservative spoken_until in [{}..{}), got {spoken_until}",
        raw_part1.len(),
        full_raw.len()
    );
    let spoken_text = report.spoken_text.as_deref().unwrap_or("");
    assert!(spoken_text.contains("第一句已经完整播报结束了"));
    assert!(!spoken_text.contains("绝对不能算进去"));

    let st = orch.status();
    assert!(!st.tts_active);
    assert!(st.caption.is_none());
    assert!(!st.follow_up_active);

    drain_events(&mut rx, &mut events);
    assert!(events.contains(&VoiceOrchestratorEvent::SpeechInterrupted(report)));
    assert!(events.contains(&VoiceOrchestratorEvent::CaptionChanged { caption: None }));

    // Cancel the PTT session started by barge-in.
    orch.on_ptt_cancel();

    // --- Part B: Barge-in via `stop_speech()` during a 600ms StatusHint ---
    events.clear();
    orch.begin_voice_turn("turn-b".into(), None);
    orch.on_conversation_event(conv_event(AgentEvent::TurnStarted {
        turn_id: "turn-b".into(),
        seq: 1,
    }))
    .await;
    orch.on_conversation_event(conv_event(AgentEvent::BlockStarted {
        turn_id: "turn-b".into(),
        seq: 2,
        block_id: "r-b".into(),
        role: BlockRole::Assistant,
        kind: BlockKind::Reasoning,
        initial_text: "analyzing...".into(),
        meta: None,
    }))
    .await;

    // Advance virtual clock by 600ms so the status hint fires deterministically.
    yield_rounds(5).await;
    clock.advance_ms(600);
    let writes_before = playback.write_count();
    playback.wait_writes_at_least(writes_before + 1).await;

    let hint_seg_id = tts.enqueued_segments().last().unwrap().segment_id.clone();
    playback.set_cursor(Some(&hint_seg_id), 50, true);

    let clears_before_stop = playback.clear_count();
    let stop_report = orch
        .stop_speech()
        .expect("stop_speech during status hint must return SpeechInterruptionReport");
    assert_eq!(playback.clear_count(), clears_before_stop + 1);
    assert_eq!(
        stop_report,
        SpeechInterruptionReport {
            turn_id: "turn-b".into(),
            spoken_until: Some(0),
            spoken_text: None,
            spoken_extras: vec!["我想一下…".into()],
        }
    );
    assert!(!orch.status().tts_active);
    assert!(!orch.status().follow_up_active);
    assert!(orch.status().caption.is_none());

    orch.shutdown(Duration::from_millis(50)).await;
}

// ============================================================================
// Scenario 3: Primary TTS Automatic Fallback (429 / 401 / Timeout) & No Fallback on Cancelled
// ============================================================================

#[tokio::test]
async fn scenario_3_tts_fallback_on_retryable_and_auth_but_never_on_cancelled() {
    let secret = "AIzaSyTopSecretVoiceKey123456";
    let clock = Arc::new(MockVoiceClock::new(2_000));
    let media = Arc::new(ConfigurableMediaProbe::new(MediaActivity::Inactive));
    let playback = Arc::new(MockPlaybackSink::new());

    // Part A: Primary fails at segment 1 with 429 Retryable containing secret -> seamless fallback.
    let primary_tts = Arc::new(
        MockTtsProvider::new()
            .with_samples_per_segment(2_400)
            .with_chunks_per_segment(1)
            .with_failure_at_segment(
                1,
                VoiceError::Retryable {
                    message: format!("HTTP 429 rate limited for key {secret}"),
                    retry_after_ms: Some(1_000),
                },
            ),
    );
    let fallback_tts = Arc::new(
        MockTtsProvider::new()
            .with_samples_per_segment(2_400)
            .with_chunks_per_segment(1),
    );

    let cfg = VoiceOrchestratorConfig {
        api_key: Some(secret.to_owned()),
        input_transport: AudioTransport::BuiltIn,
        output_transport: AudioTransport::BuiltIn,
        fallback_tts_backend: TtsBackendKind::OsNative,
        ..VoiceOrchestratorConfig::default()
    };

    let orch = VoiceOrchestrator::new(
        VoiceOrchestratorDeps {
            stt: Arc::new(MockSttProvider::default()),
            primary_tts: Arc::clone(&primary_tts) as Arc<dyn TtsProvider>,
            fallback_tts: Some(Arc::clone(&fallback_tts) as Arc<dyn TtsProvider>),
            playback: Arc::clone(&playback) as Arc<dyn PlaybackSink>,
            tail_summarizer: Arc::new(NoopTailSummarizer),
            media_probe: Arc::clone(&media) as Arc<dyn MediaActivityProbe>,
            clock: Arc::clone(&clock) as Arc<dyn VoiceClock>,
        },
        cfg,
    );

    let mut rx = orch.subscribe();
    let mut events = Vec::new();

    orch.begin_voice_turn("turn-fb".into(), None);
    orch.on_conversation_event(conv_event(AgentEvent::TurnStarted {
        turn_id: "turn-fb".into(),
        seq: 1,
    }))
    .await;
    orch.on_conversation_event(conv_event(AgentEvent::BlockStarted {
        turn_id: "turn-fb".into(),
        seq: 2,
        block_id: "b-fb".into(),
        role: BlockRole::Assistant,
        kind: BlockKind::Markdown,
        initial_text: "第一句由主语音正常播报完成，然后第二句会触发四二九限流并自动切换到本地备用语音继续把剩下的内容完整念出来。".into(),
        meta: None,
    }))
    .await;
    orch.on_conversation_event(conv_event(AgentEvent::TurnCompleted {
        turn_id: "turn-fb".into(),
        seq: 3,
        usage: None,
    }))
    .await;

    // Wait for completion (Follow-up armed proves the turn finished cleanly via fallback!).
    let _ = recv_until(&mut rx, &mut events, |e| {
        matches!(
            e,
            VoiceOrchestratorEvent::FollowUpChanged { active: true, .. }
        )
    })
    .await;

    // Primary synthesized segment 0 and failed on segment 1; fallback picked up from segment 1!
    assert_eq!(primary_tts.open_count(), 1);
    assert_eq!(fallback_tts.open_count(), 1);
    let primary_segs = primary_tts.enqueued_segments();
    let fallback_segs = fallback_tts.enqueued_segments();
    assert!(primary_segs.len() >= 2);
    assert!(!fallback_segs.is_empty());
    assert_eq!(fallback_segs[0].segment_id, primary_segs[1].segment_id);
    // Segment 0 must NOT be repeated by fallback.
    assert!(
        !fallback_segs
            .iter()
            .any(|s| s.segment_id == primary_segs[0].segment_id)
    );

    // Verify redacted RuntimeNotice and status.tts_backend transition during fallback.
    let notice = events
        .iter()
        .find_map(|e| match e {
            VoiceOrchestratorEvent::RuntimeNotice {
                level,
                code,
                message,
            } if code == "tts_fallback_activated" => Some((*level, message.clone())),
            _ => None,
        })
        .expect("fallback RuntimeNotice must be emitted");
    assert_eq!(notice.0, RuntimeNoticeLevel::Warning);
    assert!(!notice.1.contains(secret));
    assert!(notice.1.contains("[REDACTED]"));
    assert!(events.iter().any(|e| matches!(
        e,
        VoiceOrchestratorEvent::StatusChanged(s) if s.tts_backend == TtsBackendKind::OsNative
    )));

    orch.shutdown(Duration::from_millis(50)).await;

    // Part B: Primary returns VoiceError::AuthError on open_session -> fallback takes over from seg 0.
    let primary_auth_fail = Arc::new(
        MockTtsProvider::new().with_open_error(VoiceError::AuthError(format!("invalid {secret}"))),
    );
    let fallback_auth = Arc::new(MockTtsProvider::new().with_samples_per_segment(2_400));
    let playback_b = Arc::new(MockPlaybackSink::new());
    let cfg_b = VoiceOrchestratorConfig {
        api_key: Some(secret.to_owned()),
        ..VoiceOrchestratorConfig::default()
    };
    let orch_b = VoiceOrchestrator::new(
        VoiceOrchestratorDeps {
            stt: Arc::new(MockSttProvider::default()),
            primary_tts: Arc::clone(&primary_auth_fail) as Arc<dyn TtsProvider>,
            fallback_tts: Some(Arc::clone(&fallback_auth) as Arc<dyn TtsProvider>),
            playback: Arc::clone(&playback_b) as Arc<dyn PlaybackSink>,
            tail_summarizer: Arc::new(NoopTailSummarizer),
            media_probe: Arc::new(ConfigurableMediaProbe::new(MediaActivity::Inactive)),
            clock: Arc::new(MockVoiceClock::new(0)),
        },
        cfg_b,
    );
    let mut rx_b = orch_b.subscribe();
    let mut events_b = Vec::new();
    let res = orch_b.speak_block("blk-auth".into(), "认证失败时自动切到备用语音播报。".into());
    assert!(res.accepted);
    let _ = recv_until(&mut rx_b, &mut events_b, |e| {
        matches!(e, VoiceOrchestratorEvent::CaptionChanged { caption: None })
    })
    .await;
    assert_eq!(primary_auth_fail.open_count(), 1);
    assert_eq!(fallback_auth.open_count(), 1);
    assert!(!playback_b.recorded_writes().is_empty());
    orch_b.shutdown(Duration::from_millis(50)).await;

    // Part C: Primary returns VoiceError::Cancelled -> MUST NEVER trigger fallback!
    let primary_cancelled =
        Arc::new(MockTtsProvider::new().with_failure_at_segment(0, VoiceError::Cancelled));
    let fallback_never = Arc::new(MockTtsProvider::new());
    let playback_c = Arc::new(MockPlaybackSink::new());
    let orch_c = VoiceOrchestrator::new(
        VoiceOrchestratorDeps {
            stt: Arc::new(MockSttProvider::default()),
            primary_tts: Arc::clone(&primary_cancelled) as Arc<dyn TtsProvider>,
            fallback_tts: Some(Arc::clone(&fallback_never) as Arc<dyn TtsProvider>),
            playback: Arc::clone(&playback_c) as Arc<dyn PlaybackSink>,
            tail_summarizer: Arc::new(NoopTailSummarizer),
            media_probe: Arc::new(ConfigurableMediaProbe::new(MediaActivity::Inactive)),
            clock: Arc::new(MockVoiceClock::new(0)),
        },
        VoiceOrchestratorConfig::default(),
    );
    let mut rx_c = orch_c.subscribe();
    let mut events_c = Vec::new();
    let res_c = orch_c.speak_block("blk-cancel".into(), "取消错误绝不触发备用语音降级。".into());
    assert!(res_c.accepted);
    let _ = recv_until(&mut rx_c, &mut events_c, |e| {
        matches!(e, VoiceOrchestratorEvent::StatusChanged(s) if !s.tts_active)
    })
    .await;
    assert_eq!(primary_cancelled.open_count(), 1);
    assert_eq!(
        fallback_never.open_count(),
        0,
        "VoiceError::Cancelled must NEVER trigger fallback TTS"
    );
    assert!(!events_c.iter().any(|e| matches!(
        e,
        VoiceOrchestratorEvent::RuntimeNotice { code, .. } if code == "tts_fallback_activated"
    )));
    orch_c.shutdown(Duration::from_millis(50)).await;

    // Part D: Primary times out AND fallback also fails -> at most 1 fallback, clean end,
    // no Follow-up, redacted RuntimeNotice emitted, text stream remains unblocked.
    let primary_timeout = Arc::new(MockTtsProvider::new().with_failure_at_segment(
        0,
        VoiceError::StartupTimeout { timeout_ms: 5_000 },
    ));
    let fallback_also_fails = Arc::new(MockTtsProvider::new().with_failure_at_segment(
        0,
        VoiceError::NetworkError(format!("fallback broken for {secret}")),
    ));
    let cfg_d = VoiceOrchestratorConfig {
        api_key: Some(secret.to_owned()),
        input_transport: AudioTransport::BuiltIn,
        output_transport: AudioTransport::BuiltIn,
        ..VoiceOrchestratorConfig::default()
    };
    let orch_d = VoiceOrchestrator::new(
        VoiceOrchestratorDeps {
            stt: Arc::new(MockSttProvider::default()),
            primary_tts: Arc::clone(&primary_timeout) as Arc<dyn TtsProvider>,
            fallback_tts: Some(Arc::clone(&fallback_also_fails) as Arc<dyn TtsProvider>),
            playback: Arc::new(MockPlaybackSink::new()),
            tail_summarizer: Arc::new(NoopTailSummarizer),
            media_probe: Arc::new(ConfigurableMediaProbe::new(MediaActivity::Inactive)),
            clock: Arc::new(MockVoiceClock::new(0)),
        },
        cfg_d,
    );
    let mut rx_d = orch_d.subscribe();
    let mut events_d = Vec::new();
    orch_d.begin_voice_turn("turn-double-fail".into(), None);
    orch_d
        .on_conversation_event(conv_event(AgentEvent::TurnStarted {
            turn_id: "turn-double-fail".into(),
            seq: 1,
        }))
        .await;
    orch_d
        .on_conversation_event(conv_event(AgentEvent::BlockStarted {
            turn_id: "turn-double-fail".into(),
            seq: 2,
            block_id: "b-df".into(),
            role: BlockRole::Assistant,
            kind: BlockKind::Markdown,
            initial_text: "主备语音同时失败时应当干净收尾，绝不死循环。".into(),
            meta: None,
        }))
        .await;
    orch_d
        .on_conversation_event(conv_event(AgentEvent::TurnCompleted {
            turn_id: "turn-double-fail".into(),
            seq: 3,
            usage: None,
        }))
        .await;
    let _ = recv_until(&mut rx_d, &mut events_d, |e| {
        matches!(e, VoiceOrchestratorEvent::RuntimeNotice { code, .. } if code == "tts_failed")
    })
    .await;
    yield_rounds(5).await;
    drain_events(&mut rx_d, &mut events_d);

    assert_eq!(primary_timeout.open_count(), 1);
    assert_eq!(fallback_also_fails.open_count(), 1);
    assert!(!orch_d.status().tts_active);
    assert!(orch_d.status().caption.is_none());
    assert!(!orch_d.status().follow_up_active);
    for ev in &events_d {
        if let VoiceOrchestratorEvent::RuntimeNotice { message, .. } = ev {
            assert!(!message.contains(secret));
        }
    }
    orch_d.shutdown(Duration::from_millis(50)).await;
}

// ============================================================================
// Scenario 4: Manual Block Read-Aloud (`speak_block`) Isolation Invariants
// ============================================================================

#[tokio::test]
async fn scenario_4_speak_block_isolation_and_rejection_invariants() {
    let clock = Arc::new(MockVoiceClock::new(5_000));
    let media = Arc::new(ConfigurableMediaProbe::new(MediaActivity::Inactive));
    let playback = Arc::new(ControlledPlaybackSink::new());
    let tts = Arc::new(
        MockTtsProvider::new()
            .with_samples_per_segment(4_800)
            .with_chunks_per_segment(1),
    );
    let cfg = VoiceOrchestratorConfig {
        input_transport: AudioTransport::BuiltIn,
        output_transport: AudioTransport::BuiltIn,
        ..VoiceOrchestratorConfig::default()
    };

    let orch = VoiceOrchestrator::new(
        VoiceOrchestratorDeps {
            stt: Arc::new(MockSttProvider::default()),
            primary_tts: Arc::clone(&tts) as Arc<dyn TtsProvider>,
            fallback_tts: None,
            playback: Arc::clone(&playback) as Arc<dyn PlaybackSink>,
            tail_summarizer: Arc::new(NoopTailSummarizer),
            media_probe: Arc::clone(&media) as Arc<dyn MediaActivityProbe>,
            clock: Arc::clone(&clock) as Arc<dyn VoiceClock>,
        },
        cfg,
    );

    let mut rx = orch.subscribe();
    let mut events = Vec::new();

    // 1. Blank block_id/text & pure code-fence rejections.
    let r_empty = orch.speak_block("   ".into(), "你好".into());
    assert!(!r_empty.accepted);
    assert_eq!(r_empty.reason.as_deref(), Some("empty_block_or_text"));

    let r_code = orch.speak_block("blk-code".into(), "```rust\nfn main() {}\n```".into());
    assert!(!r_code.accepted);
    assert_eq!(r_code.reason.as_deref(), Some("no_speakable_text"));

    // 2. Manual block speaks sanitized text, updates caption, and NEVER opens Follow-up on completion.
    let r_ok = orch.speak_block(
        "blk-1".into(),
        "请看 **[官方文档](https://example.com)** 的说明。".into(),
    );
    assert!(r_ok.accepted);
    playback.wait_writes_at_least(1).await;

    let cap_ev = recv_until(&mut rx, &mut events, |e| {
        matches!(e, VoiceOrchestratorEvent::CaptionChanged { caption: Some(_) })
    })
    .await;
    if let VoiceOrchestratorEvent::CaptionChanged { caption: Some(cap) } = cap_ev {
        assert_eq!(cap.turn_id, "blk-1");
        assert!(cap.text.contains("官方文档"));
        assert!(!cap.text.contains("https://"));
        assert!(!cap.text.contains("**"));
    } else {
        panic!("expected Some caption");
    }

    // Complete playback cleanly.
    playback.set_cursor(None, 0, false);
    clock.advance_ms(30);
    let _ = recv_until(&mut rx, &mut events, |e| {
        matches!(e, VoiceOrchestratorEvent::CaptionChanged { caption: None })
    })
    .await;
    yield_rounds(5).await;
    drain_events(&mut rx, &mut events);

    assert!(!orch.status().follow_up_active);
    assert!(!events.iter().any(|e| matches!(
        e,
        VoiceOrchestratorEvent::FollowUpChanged { active: true, .. }
    )));

    // 3. Interrupting a ManualBlock via `stop_speech()` emits ZERO SpeechInterrupted.
    events.clear();
    let writes_before = playback.write_count();
    assert!(orch.speak_block("blk-2".into(), "正在朗读第二张卡片的内容。".into()).accepted);
    playback.wait_writes_at_least(writes_before + 1).await;

    let stop_report = orch.stop_speech();
    assert!(
        stop_report.is_none(),
        "interrupting ManualBlock via stop_speech must NEVER return SpeechInterruptionReport"
    );
    drain_events(&mut rx, &mut events);
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, VoiceOrchestratorEvent::SpeechInterrupted(_))),
        "interrupting ManualBlock must emit ZERO SpeechInterrupted events"
    );

    // 4. Interrupting a ManualBlock via `on_ptt_press()` also emits ZERO SpeechInterrupted.
    events.clear();
    let writes_before2 = playback.write_count();
    assert!(orch.speak_block("blk-3".into(), "正在朗读第三张卡片的内容。".into()).accepted);
    playback.wait_writes_at_least(writes_before2 + 1).await;

    let ptt_report = orch.on_ptt_press(HotwordSet::empty(), None);
    assert!(
        ptt_report.is_none(),
        "interrupting ManualBlock via PTT must NEVER return SpeechInterruptionReport"
    );
    drain_events(&mut rx, &mut events);
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, VoiceOrchestratorEvent::SpeechInterrupted(_)))
    );
    orch.on_ptt_cancel();

    // 5. Conversely, `speak_block` interrupting an active AssistantTurn MUST still emit
    //    SpeechInterrupted for that prior AssistantTurn.
    events.clear();
    let writes_before3 = playback.write_count();
    orch.begin_voice_turn("turn-prior".into(), None);
    orch.on_conversation_event(conv_event(AgentEvent::TurnStarted {
        turn_id: "turn-prior".into(),
        seq: 1,
    }))
    .await;
    orch.on_conversation_event(conv_event(AgentEvent::BlockStarted {
        turn_id: "turn-prior".into(),
        seq: 2,
        block_id: "b-prior".into(),
        role: BlockRole::Assistant,
        kind: BlockKind::Markdown,
        initial_text: "上一轮助手回复正在播报，随后被手动朗读卡片打断。".into(),
        meta: None,
    }))
    .await;
    playback.wait_writes_at_least(writes_before3 + 1).await;
    let prior_seg = tts.enqueued_segments().last().unwrap().segment_id.clone();
    playback.set_cursor(Some(&prior_seg), 200, true);

    assert!(orch.speak_block("blk-4".into(), "开始朗读用户点击的卡片。".into()).accepted);
    drain_events(&mut rx, &mut events);
    assert!(events.iter().any(|e| matches!(
        e,
        VoiceOrchestratorEvent::SpeechInterrupted(r) if r.turn_id == "turn-prior"
    )));

    orch.shutdown(Duration::from_millis(50)).await;
}

// ============================================================================
// Scenario 5: Follow-up Environment Gating & Virtual Clock Expiry / Cancellation
// ============================================================================

#[tokio::test]
async fn scenario_5_follow_up_gating_bluetooth_media_rms_clock_expiry_and_cancel() {
    let clock = Arc::new(MockVoiceClock::new(20_000));
    let media = Arc::new(ConfigurableMediaProbe::new(MediaActivity::Inactive));
    let playback = Arc::new(MockPlaybackSink::new());
    let stt = Arc::new(MockSttProvider::new(vec![
        MockSttStep::WaitForFinish,
        MockSttStep::Event(TranscriptEvent::Final {
            text: "测试".into(),
            language_code: None,
        }),
        MockSttStep::Event(TranscriptEvent::EndOfTurn),
    ]));
    let tts = Arc::new(MockTtsProvider::new().with_samples_per_segment(2_400));

    let cfg = VoiceOrchestratorConfig {
        input_transport: AudioTransport::Bluetooth,
        output_transport: AudioTransport::Bluetooth,
        ..VoiceOrchestratorConfig::default()
    };

    let orch = VoiceOrchestrator::new(
        VoiceOrchestratorDeps {
            stt: Arc::clone(&stt) as Arc<dyn SttProvider>,
            primary_tts: Arc::clone(&tts) as Arc<dyn TtsProvider>,
            fallback_tts: None,
            playback: Arc::clone(&playback) as Arc<dyn PlaybackSink>,
            tail_summarizer: Arc::new(NoopTailSummarizer),
            media_probe: Arc::clone(&media) as Arc<dyn MediaActivityProbe>,
            clock: Arc::clone(&clock) as Arc<dyn VoiceClock>,
        },
        cfg,
    );

    let mut rx = orch.subscribe();
    let mut events = Vec::new();

    // Establish PTT baseline RMS = 0.20 (so near-field threshold = 0.10).
    orch.on_ptt_press(HotwordSet::empty(), None);
    let frame = vec![100i16; 160];
    for _ in 0..5 {
        orch.push_capture_frame(&frame, true, 0.20);
    }
    orch.on_ptt_release();
    let _ = recv_until(&mut rx, &mut events, |e| {
        matches!(e, VoiceOrchestratorEvent::TranscriptCommitted { .. })
    })
    .await;

    // Helper closure to play a short assistant voice turn to completion.
    async fn run_short_turn(orch: &VoiceOrchestrator, turn_id: &str) {
        orch.begin_voice_turn(turn_id.to_owned(), None);
        orch.on_conversation_event(conv_event(AgentEvent::TurnStarted {
            turn_id: turn_id.to_owned(),
            seq: 1,
        }))
        .await;
        orch.on_conversation_event(conv_event(AgentEvent::BlockStarted {
            turn_id: turn_id.to_owned(),
            seq: 2,
            block_id: format!("b-{turn_id}"),
            role: BlockRole::Assistant,
            kind: BlockKind::Markdown,
            initial_text: "好的，已经处理完成了。".into(),
            meta: None,
        }))
        .await;
        orch.on_conversation_event(conv_event(AgentEvent::TurnCompleted {
            turn_id: turn_id.to_owned(),
            seq: 3,
            usage: None,
        }))
        .await;
    }

    // 1. Bluetooth HFP input mic -> Follow-up MUST be suppressed.
    run_short_turn(&orch, "t-bt").await;
    let _ = recv_until(&mut rx, &mut events, |e| {
        matches!(e, VoiceOrchestratorEvent::CaptionChanged { caption: None })
    })
    .await;
    yield_rounds(5).await;
    assert!(!orch.status().follow_up_active);

    // 2. BuiltIn mic + Bluetooth output (A2DP) + MediaActivity::Active -> suppressed by media.
    orch.update_transports(AudioTransport::BuiltIn, AudioTransport::Bluetooth);
    media.set(MediaActivity::Active);
    run_short_turn(&orch, "t-media").await;
    let _ = recv_until(&mut rx, &mut events, |e| {
        matches!(e, VoiceOrchestratorEvent::CaptionChanged { caption: None })
    })
    .await;
    yield_rounds(5).await;
    assert!(!orch.status().follow_up_active);
    assert_eq!(orch.status().media_activity, MediaActivity::Active);

    // 3. BuiltIn mic + MediaActivity::Inactive -> Follow-up arms!
    //    Far-field low RMS (0.04 < 0.10) MUST be rejected without opening STT.
    //    6000ms virtual clock advance MUST expire Follow-up cleanly.
    media.set(MediaActivity::Inactive);
    let stt_opens_before = stt.open_count();
    run_short_turn(&orch, "t-arm-expire").await;
    let _ = recv_until(&mut rx, &mut events, |e| {
        matches!(
            e,
            VoiceOrchestratorEvent::FollowUpChanged {
                active: true,
                expires_at_ms: Some(26_000)
            }
        )
    })
    .await;
    assert!(orch.status().follow_up_active);

    // Feed 500ms of far-field low RMS frames (0.04 < 0.20 * 0.5 = 0.10): must NOT trigger STT.
    for _ in 0..50 {
        clock.advance_ms(10);
        orch.push_capture_frame(&frame, true, 0.04);
    }
    yield_rounds(5).await;
    assert_eq!(stt.open_count(), stt_opens_before);
    assert!(orch.status().follow_up_active);

    // Advance virtual clock across the remaining 5500ms to hit 26_000ms deadline.
    clock.advance_ms(5_500);
    let _ = recv_until(&mut rx, &mut events, |e| {
        matches!(
            e,
            VoiceOrchestratorEvent::FollowUpChanged {
                active: false,
                expires_at_ms: None
            }
        )
    })
    .await;
    assert!(!orch.status().follow_up_active);

    // 4. `cancel_follow_up()` exits immediately.
    run_short_turn(&orch, "t-arm-cancel").await;
    let _ = recv_until(&mut rx, &mut events, |e| {
        matches!(
            e,
            VoiceOrchestratorEvent::FollowUpChanged { active: true, .. }
        )
    })
    .await;
    assert!(orch.status().follow_up_active);
    assert!(orch.cancel_follow_up());
    assert!(!orch.status().follow_up_active);
    assert!(!orch.cancel_follow_up()); // idempotent when already inactive

    orch.shutdown(Duration::from_millis(50)).await;
}

// ============================================================================
// Scenario 6: Safety Interrupts (`ApprovalRequested`, `StreamLagged`, `TurnFailed`) & Tail Handoff
// ============================================================================

#[tokio::test]
async fn scenario_6_safety_interrupts_stream_lagged_and_tail_handoff() {
    let clock = Arc::new(MockVoiceClock::new(30_000));
    let media = Arc::new(ConfigurableMediaProbe::new(MediaActivity::Inactive));
    let playback = Arc::new(ControlledPlaybackSink::new());
    let tts = Arc::new(
        MockTtsProvider::new()
            .with_samples_per_segment(2_400)
            .with_chunks_per_segment(1),
    );
    let summarizer = Arc::new(MockTailSummarizer::new(
        "其余详细步骤已经整理好放在面板里了，你可以随时查看。",
    ));

    let cfg = VoiceOrchestratorConfig {
        input_transport: AudioTransport::BuiltIn,
        output_transport: AudioTransport::BuiltIn,
        voice_settings: VoiceSettings {
            speech_budget_chars: 40,
            first_sentence_min_chars: 10,
            ..VoiceSettings::default()
        },
        ..VoiceOrchestratorConfig::default()
    };

    let orch = VoiceOrchestrator::new(
        VoiceOrchestratorDeps {
            stt: Arc::new(MockSttProvider::default()),
            primary_tts: Arc::clone(&tts) as Arc<dyn TtsProvider>,
            fallback_tts: None,
            playback: Arc::clone(&playback) as Arc<dyn PlaybackSink>,
            tail_summarizer: Arc::clone(&summarizer) as Arc<dyn TailSummarizer>,
            media_probe: Arc::clone(&media) as Arc<dyn MediaActivityProbe>,
            clock: Arc::clone(&clock) as Arc<dyn VoiceClock>,
        },
        cfg,
    );

    let mut rx = orch.subscribe();
    let mut events = Vec::new();

    // 1. ApprovalRequested immediately silences TTS, clears playback & caption, and NEVER opens Follow-up.
    orch.begin_voice_turn("t-approval".into(), None);
    orch.on_conversation_event(conv_event(AgentEvent::TurnStarted {
        turn_id: "t-approval".into(),
        seq: 1,
    }))
    .await;
    orch.on_conversation_event(conv_event(AgentEvent::BlockStarted {
        turn_id: "t-approval".into(),
        seq: 2,
        block_id: "b-app".into(),
        role: BlockRole::Assistant,
        kind: BlockKind::Markdown,
        initial_text: "我现在准备帮你执行这个修改，".into(),
        meta: None,
    }))
    .await;
    playback.wait_writes_at_least(1).await;
    let clears_before = playback.clear_count();

    orch.on_conversation_event(conv_event(AgentEvent::ApprovalRequested {
        turn_id: "t-approval".into(),
        seq: 3,
        block_id: "card-1".into(),
        request_id: "req-1".into(),
        tool_name: "write_file".into(),
        summary: "Write file".into(),
        args_json: "{}".into(),
    }))
    .await;

    assert!(playback.clear_count() > clears_before);
    assert!(!orch.status().tts_active);
    assert!(orch.status().caption.is_none());
    assert!(!orch.status().follow_up_active);

    // 2. StreamLagged immediately silences TTS and prevents Follow-up.
    let writes_before_lag = playback.write_count();
    orch.begin_voice_turn("t-lag".into(), None);
    orch.on_conversation_event(conv_event(AgentEvent::TurnStarted {
        turn_id: "t-lag".into(),
        seq: 1,
    }))
    .await;
    orch.on_conversation_event(conv_event(AgentEvent::BlockStarted {
        turn_id: "t-lag".into(),
        seq: 2,
        block_id: "b-lag".into(),
        role: BlockRole::Assistant,
        kind: BlockKind::Markdown,
        initial_text: "这一段正在流式播报的时候发生了广播队列丢包，".into(),
        meta: None,
    }))
    .await;
    playback.wait_writes_at_least(writes_before_lag + 1).await;
    let clears_before_lag = playback.clear_count();

    orch.on_stream_lagged();
    assert!(playback.clear_count() > clears_before_lag);
    assert!(!orch.status().tts_active);
    assert!(!orch.status().follow_up_active);

    // 3. TurnFailed immediately silences TTS and NEVER opens Follow-up.
    let writes_before_fail = playback.write_count();
    orch.begin_voice_turn("t-fail".into(), None);
    orch.on_conversation_event(conv_event(AgentEvent::TurnStarted {
        turn_id: "t-fail".into(),
        seq: 1,
    }))
    .await;
    orch.on_conversation_event(conv_event(AgentEvent::BlockStarted {
        turn_id: "t-fail".into(),
        seq: 2,
        block_id: "b-fail".into(),
        role: BlockRole::Assistant,
        kind: BlockKind::Markdown,
        initial_text: "刚开始播报一会儿就遇到了上游模型错误，".into(),
        meta: None,
    }))
    .await;
    playback.wait_writes_at_least(writes_before_fail + 1).await;
    orch.on_conversation_event(conv_event(AgentEvent::TurnFailed {
        turn_id: "t-fail".into(),
        seq: 3,
        kind: TurnFailureKind::NetworkError,
        message: "connection reset".into(),
    }))
    .await;
    assert!(!orch.status().tts_active);
    assert!(!orch.status().follow_up_active);

    // Also verify TurnInterrupted silences cleanly without Follow-up.
    orch.begin_voice_turn("t-int".into(), None);
    orch.on_conversation_event(conv_event(AgentEvent::TurnInterrupted {
        turn_id: "t-int".into(),
        seq: 1,
        info: InterruptedTurnInfo {
            generated: String::new(),
            spoken_until: None,
            reason: InterruptReason::UserCancel,
            spoken_text: None,
            spoken_extras: Vec::new(),
        },
    }))
    .await;
    assert!(!orch.status().follow_up_active);

    // 4. Long prose exceeding speech_budget_chars (40) invokes TailSummarizer with already_spoken_text.
    let playback_tail = Arc::new(MockPlaybackSink::new());
    let tts_tail = Arc::new(MockTtsProvider::new().with_samples_per_segment(2_400));
    let cfg_tail = VoiceOrchestratorConfig {
        input_transport: AudioTransport::BuiltIn,
        output_transport: AudioTransport::BuiltIn,
        voice_settings: VoiceSettings {
            speech_budget_chars: 40,
            first_sentence_min_chars: 10,
            ..VoiceSettings::default()
        },
        ..VoiceOrchestratorConfig::default()
    };
    let orch_tail = VoiceOrchestrator::new(
        VoiceOrchestratorDeps {
            stt: Arc::new(MockSttProvider::default()),
            primary_tts: Arc::clone(&tts_tail) as Arc<dyn TtsProvider>,
            fallback_tts: None,
            playback: Arc::clone(&playback_tail) as Arc<dyn PlaybackSink>,
            tail_summarizer: Arc::clone(&summarizer) as Arc<dyn TailSummarizer>,
            media_probe: Arc::clone(&media) as Arc<dyn MediaActivityProbe>,
            clock: Arc::clone(&clock) as Arc<dyn VoiceClock>,
        },
        cfg_tail,
    );
    let mut rx_tail = orch_tail.subscribe();
    let mut events_tail = Vec::new();

    orch_tail.begin_voice_turn("t-tail".into(), None);
    orch_tail
        .on_conversation_event(conv_event(AgentEvent::TurnStarted {
            turn_id: "t-tail".into(),
            seq: 1,
        }))
        .await;
    orch_tail
        .on_conversation_event(conv_event(AgentEvent::BlockStarted {
            turn_id: "t-tail".into(),
            seq: 2,
            block_id: "b-tail".into(),
            role: BlockRole::Assistant,
            kind: BlockKind::Markdown,
            initial_text: "先给你一个简短结论，整体架构非常清晰稳定。接下来还有很长的第一部分细节分析、第二部分配置参数清单、第三部分性能基准数据和第四部分回滚策略说明。".into(),
            meta: None,
        }))
        .await;
    orch_tail
        .on_conversation_event(conv_event(AgentEvent::TurnCompleted {
            turn_id: "t-tail".into(),
            seq: 3,
            usage: None,
        }))
        .await;

    let _ = recv_until(&mut rx_tail, &mut events_tail, |e| {
        matches!(
            e,
            VoiceOrchestratorEvent::FollowUpChanged { active: true, .. }
        )
    })
    .await;

    let calls = summarizer.recorded_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].turn_id, "t-tail");
    assert!(!calls[0].already_spoken_text.is_empty());
    assert!(calls[0].remaining_text.contains("细节分析"));

    let enqueued = tts_tail.enqueued_segments();
    assert!(enqueued.iter().any(|s| s.kind == SegmentKind::TailSummary));
    assert!(
        enqueued
            .iter()
            .any(|s| s.spoken_text.contains("其余详细步骤已经整理好放在面板里了"))
    );

    drain_events(&mut rx, &mut events);
    orch.shutdown(Duration::from_millis(50)).await;
    orch_tail.shutdown(Duration::from_millis(50)).await;
}

// ============================================================================
// Scenario 7: High-Frequency Preemption Storm & `shutdown()` <= 50ms Budget (< 30ms)
// ============================================================================

#[tokio::test]
async fn scenario_7_rapid_preemption_and_shutdown_within_strict_budget() {
    let clock = Arc::new(MockVoiceClock::new(50_000));
    let media = Arc::new(ConfigurableMediaProbe::new(MediaActivity::Inactive));
    let playback = Arc::new(MockPlaybackSink::new());
    let stt = Arc::new(MockSttProvider::new(vec![
        MockSttStep::WaitForFinish,
        MockSttStep::Event(TranscriptEvent::Final {
            text: "   ".into(), // Blank transcript -> TranscriptEmpty
            language_code: None,
        }),
        MockSttStep::Event(TranscriptEvent::EndOfTurn),
    ]));
    let tts = Arc::new(MockTtsProvider::new().with_samples_per_segment(2_400));

    let cfg = VoiceOrchestratorConfig {
        input_transport: AudioTransport::BuiltIn,
        output_transport: AudioTransport::BuiltIn,
        provider: ProviderConfig::default(),
        ..VoiceOrchestratorConfig::default()
    };

    let orch = VoiceOrchestrator::new(
        VoiceOrchestratorDeps {
            stt: Arc::clone(&stt) as Arc<dyn SttProvider>,
            primary_tts: Arc::clone(&tts) as Arc<dyn TtsProvider>,
            fallback_tts: None,
            playback: Arc::clone(&playback) as Arc<dyn PlaybackSink>,
            tail_summarizer: Arc::new(NoopTailSummarizer),
            media_probe: Arc::clone(&media) as Arc<dyn MediaActivityProbe>,
            clock: Arc::clone(&clock) as Arc<dyn VoiceClock>,
        },
        cfg,
    );

    let mut rx = orch.subscribe();
    let mut events = Vec::new();
    let frame = vec![42i16; 160];

    // 1. Rapid press / push / cancel / release cycles + blank transcript must emit TranscriptEmpty.
    for i in 0..8 {
        orch.on_ptt_press(HotwordSet::empty(), None);
        orch.push_capture_frame(&frame, true, 0.18);
        if i % 2 == 0 {
            orch.on_ptt_cancel();
        } else {
            orch.on_ptt_release();
        }
    }

    // Final clean press -> release with blank STT result -> TranscriptEmpty (never commits empty).
    orch.on_ptt_press(HotwordSet::empty(), None);
    orch.push_capture_frame(&frame, false, 0.01);
    orch.on_ptt_release();
    let empty_ev = recv_until(&mut rx, &mut events, |e| {
        matches!(
            e,
            VoiceOrchestratorEvent::TranscriptEmpty {
                source: TranscriptSource::Ptt
            }
        )
    })
    .await;
    assert_eq!(
        empty_ev,
        VoiceOrchestratorEvent::TranscriptEmpty {
            source: TranscriptSource::Ptt,
        }
    );
    assert!(!events.iter().any(|e| matches!(
        e,
        VoiceOrchestratorEvent::TranscriptCommitted { text, .. } if text.trim().is_empty()
    )));

    // 2. Rapid multi-turn preemption + active status-hint ticker + active PTT + Follow-up,
    //    then immediate `shutdown(50ms)` must exit in < 30ms with 0 leaked tasks.
    for idx in 0..5 {
        let tid = format!("storm-turn-{idx}");
        orch.begin_voice_turn(tid.clone(), None);
        orch.on_conversation_event(conv_event(AgentEvent::TurnStarted {
            turn_id: tid.clone(),
            seq: 1,
        }))
        .await;
        orch.on_conversation_event(conv_event(AgentEvent::BlockStarted {
            turn_id: tid,
            seq: 2,
            block_id: format!("b-{idx}"),
            role: BlockRole::Assistant,
            kind: BlockKind::Markdown,
            initial_text: "这是一段快速抢占测试语音内容，马上就会被下一轮打断。".into(),
            meta: None,
        }))
        .await;
    }
    // Also spawn an active PTT session right before shutdown.
    orch.on_ptt_press(HotwordSet::empty(), None);
    yield_rounds(3).await;

    let start = Instant::now();
    orch.shutdown(Duration::from_millis(50)).await;
    let elapsed = start.elapsed();

    assert!(
        elapsed < Duration::from_millis(30),
        "shutdown took {elapsed:?}, exceeding 30ms target"
    );
    assert_eq!(
        orch.active_task_count(),
        0,
        "all background tasks must exit cleanly on shutdown"
    );

    let st = orch.status();
    assert!(!st.ready);
    assert!(!st.stt_active);
    assert!(!st.tts_active);
    assert!(!st.follow_up_active);
    assert!(st.caption.is_none());

    // Verify shutdown is idempotent and post-shutdown controls are safe no-ops.
    orch.shutdown(Duration::from_millis(50)).await;
    assert!(!orch.speak_block("after".into(), "hello".into()).accepted);
    assert!(orch.on_ptt_press(HotwordSet::empty(), None).is_none());

    // Also test runtime settings/credentials/safety updates and debug redaction.
    orch.update_safety_mode(OutputSafetyMode::Silent);
    orch.update_settings(VoiceSettings::default());
    orch.update_provider_credentials(
        ProviderConfig::default(),
        Some("AIzaSyNeverPrintMe999".into()),
    );
    let dbg = format!("{orch:?}");
    assert!(!dbg.contains("AIzaSyNeverPrintMe999"));
}
