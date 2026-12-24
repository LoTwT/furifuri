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
    TtsProvider, TtsStreamSession, VoiceClock,
};
use furifuri_voice::types::{
    ActivityMode, HotwordSet, PlaybackCursor, SttSessionConfig, TailSummaryRequest,
    TranscriptEvent, TtsAudioChunk, TtsOutputRouting, TtsSessionConfig,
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

    // Advance virtual clock by 3500ms (new default threshold) so the status hint fires deterministically.
    yield_rounds(5).await;
    clock.advance_ms(3_500);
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

    // 1. ApprovalRequested immediately clears main AssistantTurn playback, plays the isolated
    //    ApprovalPrompt summary, emits ApprovalPromptFinished, and NEVER opens Follow-up.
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
    let writes_before_approval_prompt = playback.write_count();

    orch.on_conversation_event(conv_event(AgentEvent::ApprovalRequested {
        turn_id: "t-approval".into(),
        seq: 3,
        block_id: "card-1".into(),
        request_id: "req-1".into(),
        tool_name: "write_file".into(),
        summary: "Write file".into(),
        args_json: "{}".into(),
        risk_reason: None,
        tainted_triggered: false,
        approval_binding_hash: None,
        target_rect: None,
        allow_app_for_turn: false,
        target_app_label: None,
    }))
    .await;

    assert!(playback.clear_count() > clears_before);
    assert!(!orch.status().follow_up_active);
    playback
        .wait_writes_at_least(writes_before_approval_prompt + 1)
        .await;
    playback.set_cursor(None, 0, false);
    clock.advance_ms(30);
    let _ = recv_until(&mut rx, &mut events, |e| {
        matches!(
            e,
            VoiceOrchestratorEvent::ApprovalPromptFinished { request_id, .. }
                if request_id == "req-1"
        )
    })
    .await;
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

// ============================================================================
// Fix Round 1 Regression Tests (R1–R5 + F1–F2)
// ============================================================================

/// Scriptable streaming TTS provider that emits chunks on demand via a deterministic gate,
/// allowing tests to pause mid-segment (after chunk 0 with `is_segment_end == false`) or
/// between segments (after `seg-1` finishes while `seg-2` is still synthesizing).
struct SteppedTtsProvider {
    chunks_per_segment: usize,
    chunk_samples: usize,
    sample_rate_hz: u32,
    pause_after_chunks: usize,
    gate: Arc<Notify>,
    released: Arc<std::sync::atomic::AtomicBool>,
    emitted_chunks: Arc<AtomicUsize>,
    emitted_notify: Arc<Notify>,
    enqueued_segments: Arc<Mutex<Vec<furifuri_core::SpeechSegment>>>,
}

impl SteppedTtsProvider {
    fn new(chunks_per_segment: usize, chunk_samples: usize, pause_after_chunks: usize) -> Self {
        Self {
            chunks_per_segment,
            chunk_samples,
            sample_rate_hz: 24_000,
            pause_after_chunks,
            gate: Arc::new(Notify::new()),
            released: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            emitted_chunks: Arc::new(AtomicUsize::new(0)),
            emitted_notify: Arc::new(Notify::new()),
            enqueued_segments: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn release(&self) {
        self.released.store(true, Ordering::Release);
        self.gate.notify_waiters();
    }

    fn enqueued_segments(&self) -> Vec<furifuri_core::SpeechSegment> {
        self.enqueued_segments.lock().unwrap().clone()
    }
}

enum SteppedTtsCmd {
    Enqueue(furifuri_core::SpeechSegment),
    Flush,
}

impl TtsProvider for SteppedTtsProvider {
    fn provider_id(&self) -> &str {
        "stepped-mock-tts"
    }

    fn output_routing(&self) -> TtsOutputRouting {
        TtsOutputRouting::InProcessPcm
    }

    fn open_session(
        &self,
        _config: TtsSessionConfig,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<Box<dyn TtsStreamSession>, VoiceError>> {
        let chunks_per_segment = self.chunks_per_segment;
        let chunk_samples = self.chunk_samples;
        let sample_rate_hz = self.sample_rate_hz;
        let pause_after_chunks = self.pause_after_chunks;
        let gate = Arc::clone(&self.gate);
        let released = Arc::clone(&self.released);
        let emitted_chunks = Arc::clone(&self.emitted_chunks);
        let emitted_notify = Arc::clone(&self.emitted_notify);
        let enqueued_segments = Arc::clone(&self.enqueued_segments);

        Box::pin(async move {
            let session_cancel = cancel.child_token();
            let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::channel::<SteppedTtsCmd>(32);
            let (out_tx, out_rx) =
                tokio::sync::mpsc::channel::<Result<TtsAudioChunk, VoiceError>>(32);

            let bg_cancel = session_cancel.clone();
            tokio::spawn(async move {
                while let Some(cmd) = tokio::select! {
                    biased;
                    _ = bg_cancel.cancelled() => None,
                    c = cmd_rx.recv() => c,
                } {
                    match cmd {
                        SteppedTtsCmd::Flush => break,
                        SteppedTtsCmd::Enqueue(seg) => {
                            enqueued_segments.lock().unwrap().push(seg.clone());
                            for chunk_idx in 0..chunks_per_segment {
                                let count_so_far = emitted_chunks.load(Ordering::Acquire);
                                if count_so_far >= pause_after_chunks
                                    && !released.load(Ordering::Acquire)
                                {
                                    let notified = gate.notified();
                                    if !released.load(Ordering::Acquire) {
                                        tokio::select! {
                                            biased;
                                            _ = bg_cancel.cancelled() => return,
                                            _ = notified => {}
                                        }
                                    }
                                }
                                let chunk = TtsAudioChunk {
                                    segment_id: seg.segment_id.clone(),
                                    pcm_f32: vec![0.1f32; chunk_samples],
                                    sample_rate_hz,
                                    channels: 1,
                                    is_segment_end: chunk_idx + 1 == chunks_per_segment,
                                };
                                let ok = tokio::select! {
                                    biased;
                                    _ = bg_cancel.cancelled() => false,
                                    res = out_tx.send(Ok(chunk)) => res.is_ok(),
                                };
                                if !ok {
                                    return;
                                }
                                emitted_chunks.fetch_add(1, Ordering::AcqRel);
                                emitted_notify.notify_waiters();
                            }
                        }
                    }
                }
            });

            Ok(Box::new(SteppedTtsSession {
                cmd_tx: Some(cmd_tx),
                out_rx,
                cancel: session_cancel,
            }) as Box<dyn TtsStreamSession>)
        })
    }
}

struct SteppedTtsSession {
    cmd_tx: Option<tokio::sync::mpsc::Sender<SteppedTtsCmd>>,
    out_rx: tokio::sync::mpsc::Receiver<Result<TtsAudioChunk, VoiceError>>,
    cancel: CancellationToken,
}

impl TtsStreamSession for SteppedTtsSession {
    fn enqueue_segment(
        &mut self,
        segment: furifuri_core::SpeechSegment,
    ) -> BoxFuture<'_, Result<(), VoiceError>> {
        Box::pin(async move {
            let Some(tx) = self.cmd_tx.as_ref() else {
                return Err(VoiceError::Cancelled);
            };
            tx.send(SteppedTtsCmd::Enqueue(segment))
                .await
                .map_err(|_| VoiceError::Cancelled)
        })
    }

    fn flush(&mut self) -> BoxFuture<'_, Result<(), VoiceError>> {
        Box::pin(async move {
            if let Some(tx) = self.cmd_tx.take() {
                let _ = tx.send(SteppedTtsCmd::Flush).await;
            }
            Ok(())
        })
    }

    fn cancel(&mut self) -> BoxFuture<'_, Result<(), VoiceError>> {
        Box::pin(async move {
            self.cmd_tx = None;
            self.cancel.cancel();
            Ok(())
        })
    }

    fn output_routing(&self) -> TtsOutputRouting {
        TtsOutputRouting::InProcessPcm
    }

    fn next_chunk(&mut self) -> BoxFuture<'_, Result<Option<TtsAudioChunk>, VoiceError>> {
        Box::pin(async move {
            match self.out_rx.recv().await {
                Some(Ok(c)) => Ok(Some(c)),
                Some(Err(e)) => Err(e),
                None => Ok(None),
            }
        })
    }
}

/// Gated [`TailSummarizer`] that intentionally holds `router` lock until released by the test
/// (even after cancellation) to deterministically exercise queued `pending_router_init` races.
struct GatedTailSummarizer {
    started: Arc<Notify>,
    started_flag: std::sync::atomic::AtomicBool,
    release: Arc<Notify>,
    released_flag: std::sync::atomic::AtomicBool,
}

impl GatedTailSummarizer {
    fn new() -> Self {
        Self {
            started: Arc::new(Notify::new()),
            started_flag: std::sync::atomic::AtomicBool::new(false),
            release: Arc::new(Notify::new()),
            released_flag: std::sync::atomic::AtomicBool::new(false),
        }
    }

    async fn wait_started(&self) {
        if self.started_flag.load(Ordering::Acquire) {
            return;
        }
        let notified = self.started.notified();
        if !self.started_flag.load(Ordering::Acquire) {
            notified.await;
        }
    }

    fn release(&self) {
        self.released_flag.store(true, Ordering::Release);
        self.release.notify_waiters();
    }
}

impl TailSummarizer for GatedTailSummarizer {
    fn summarize_tail(
        &self,
        _request: TailSummaryRequest,
        _cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<String, VoiceError>> {
        Box::pin(async move {
            self.started_flag.store(true, Ordering::Release);
            self.started.notify_waiters();
            if !self.released_flag.load(Ordering::Acquire) {
                let notified = self.release.notified();
                if !self.released_flag.load(Ordering::Acquire) {
                    notified.await;
                }
            }
            Ok("已总结完毕。".into())
        })
    }
}

/// `[R1]` Streaming multi-chunk TTS (`chunks_per_segment >= 4`): receiving chunk 0 (100ms,
/// `is_segment_end == false`) MUST NOT overwrite the character-rate duration estimate;
/// barge-in at 100ms MUST NOT over-report the end of the unheard sentence.
#[tokio::test]
async fn r1_streaming_multi_chunk_tts_never_over_reports_before_segment_end() {
    let clock = Arc::new(MockVoiceClock::new(1_000));
    let media = Arc::new(ConfigurableMediaProbe::new(MediaActivity::Inactive));
    let playback = Arc::new(ControlledPlaybackSink::new());
    // 4 chunks * 2400 samples @ 24kHz = 4 * 100ms = 400ms total; pause right after chunk 0 (100ms).
    let tts = Arc::new(SteppedTtsProvider::new(4, 2_400, 1));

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
        VoiceOrchestratorConfig::default(),
    );

    let long_sentence =
        "这是第一段很长很长的回复开头，中间还有非常多尚未合成也尚未播报出来的详细结论。";
    orch.begin_voice_turn("turn-r1".into(), None);
    orch.on_conversation_event(conv_event(AgentEvent::TurnStarted {
        turn_id: "turn-r1".into(),
        seq: 1,
    }))
    .await;
    orch.on_conversation_event(conv_event(AgentEvent::BlockStarted {
        turn_id: "turn-r1".into(),
        seq: 2,
        block_id: "b-r1".into(),
        role: BlockRole::Assistant,
        kind: BlockKind::Markdown,
        initial_text: long_sentence.into(),
        meta: None,
    }))
    .await;

    // Wait for ONLY chunk 0 (100ms, `is_segment_end == false`) to reach PlaybackSink.
    playback.wait_writes_at_least(1).await;
    yield_rounds(5).await;
    assert_eq!(playback.write_count(), 1);

    let seg_id = tts.enqueued_segments()[0].segment_id.clone();
    // Simulate speaker having played 100ms of this multi-second sentence.
    playback.set_cursor(Some(&seg_id), 100, true);

    let report = orch
        .stop_speech()
        .expect("barge-in must emit SpeechInterruptionReport");
    assert_eq!(report.turn_id, "turn-r1");
    let spoken_until = report.spoken_until.expect("spoken_until must be Some");
    assert!(
        spoken_until < long_sentence.len(),
        "barge-in at 100ms with is_segment_end==false must NEVER report full sentence length (got {spoken_until} vs {})",
        long_sentence.len()
    );
    assert!(
        report
            .spoken_text
            .as_deref()
            .is_none_or(|t| !t.contains("尚未播报出来的详细结论")),
        "unheard tail text must not appear in spoken_text: {:?}",
        report.spoken_text
    );

    tts.release();
    orch.shutdown(Duration::from_millis(50)).await;
}

/// `[R2]` `VoiceOrchestratorConfig::Debug` and `RuntimeNotice` redact `api_key` AND proxy
/// userinfo (`proxy_url` username/password, raw & percent-encoded).
#[tokio::test]
async fn r2_debug_and_runtime_notice_redact_proxy_credentials_and_api_key() {
    let api_key = "AIzaSyProxyTestSecretKey4242";
    let proxy_url = "socks5://proxy_user:proxy_secret@127.0.0.1:1080";
    let cfg = VoiceOrchestratorConfig {
        api_key: Some(api_key.to_owned()),
        provider: ProviderConfig {
            proxy_url: Some(proxy_url.to_owned()),
            ..ProviderConfig::default()
        },
        ..VoiceOrchestratorConfig::default()
    };

    let cfg_dbg = format!("{cfg:?}");
    assert!(!cfg_dbg.contains(api_key), "Debug leaked api_key: {cfg_dbg}");
    assert!(
        !cfg_dbg.contains("proxy_user"),
        "Debug leaked proxy_user: {cfg_dbg}"
    );
    assert!(
        !cfg_dbg.contains("proxy_secret"),
        "Debug leaked proxy_secret: {cfg_dbg}"
    );
    assert!(cfg_dbg.contains("[REDACTED]"));

    // Also verify percent-encoded proxy credentials in both Debug and RuntimeNotice.
    let encoded_cfg = VoiceOrchestratorConfig {
        api_key: Some(api_key.to_owned()),
        provider: ProviderConfig {
            proxy_url: Some("http://user%40corp:p%40ss%3Aword@127.0.0.1:8080".to_owned()),
            ..ProviderConfig::default()
        },
        ..VoiceOrchestratorConfig::default()
    };
    let encoded_dbg = format!("{encoded_cfg:?}");
    assert!(!encoded_dbg.contains("user%40corp"));
    assert!(!encoded_dbg.contains("p%40ss%3Aword"));

    // Trigger RuntimeNotice containing both proxy URL credentials and api_key.
    let failing_tts = Arc::new(MockTtsProvider::new().with_open_error(
        VoiceError::NetworkError(format!(
            "tunnel failed via {proxy_url} with key {api_key}"
        )),
    ));
    let orch = VoiceOrchestrator::new(
        VoiceOrchestratorDeps {
            stt: Arc::new(MockSttProvider::default()),
            primary_tts: failing_tts as Arc<dyn TtsProvider>,
            fallback_tts: None,
            playback: Arc::new(MockPlaybackSink::new()),
            tail_summarizer: Arc::new(NoopTailSummarizer),
            media_probe: Arc::new(ConfigurableMediaProbe::new(MediaActivity::Inactive)),
            clock: Arc::new(MockVoiceClock::new(0)),
        },
        cfg,
    );
    let mut rx = orch.subscribe();
    let mut events = Vec::new();
    assert!(orch.speak_block("blk-proxy".into(), "测试代理错误脱敏。".into()).accepted);

    let notice_ev = recv_until(&mut rx, &mut events, |e| {
        matches!(e, VoiceOrchestratorEvent::RuntimeNotice { code, .. } if code == "tts_failed")
    })
    .await;
    let VoiceOrchestratorEvent::RuntimeNotice { message, .. } = notice_ev else {
        panic!("expected RuntimeNotice");
    };
    assert!(!message.contains(api_key), "Notice leaked api_key: {message}");
    assert!(
        !message.contains("proxy_user"),
        "Notice leaked proxy_user: {message}"
    );
    assert!(
        !message.contains("proxy_secret"),
        "Notice leaked proxy_secret: {message}"
    );
    assert!(message.contains("[REDACTED]"));

    orch.shutdown(Duration::from_millis(50)).await;
}

/// `[R3]` `pending_router_init` MUST NOT be taken before acquiring `router` lock, stale
/// queued turns MUST NOT overwrite a newer turn's router state, and `update_safety_mode(Silent)`
/// applied while `pending_router_init` is queued MUST take effect.
#[tokio::test]
async fn r3_pending_router_init_respects_generation_and_live_safety_mode() {
    let clock = Arc::new(MockVoiceClock::new(1_000));
    let media = Arc::new(ConfigurableMediaProbe::new(MediaActivity::Inactive));
    let playback = Arc::new(MockPlaybackSink::new());
    let tts = Arc::new(MockTtsProvider::new().with_samples_per_segment(2_400));
    let gated_summarizer = Arc::new(GatedTailSummarizer::new());

    let cfg = VoiceOrchestratorConfig {
        input_transport: AudioTransport::BuiltIn,
        output_transport: AudioTransport::BuiltIn,
        voice_settings: VoiceSettings {
            speech_budget_chars: 25,
            first_sentence_min_chars: 8,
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
            tail_summarizer: Arc::clone(&gated_summarizer) as Arc<dyn TailSummarizer>,
            media_probe: Arc::clone(&media) as Arc<dyn MediaActivityProbe>,
            clock: Arc::clone(&clock) as Arc<dyn VoiceClock>,
        },
        cfg,
    );

    // 1. Start turn-1 exceeding budget so TurnCompleted holds `router` lock in GatedTailSummarizer.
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
        initial_text: "第一轮先说出开头的一小段，后面接着超过预算的很长很长细节分析内容。".into(),
        meta: None,
    }))
    .await;

    let orch_t1 = orch.clone();
    let t1_complete = tokio::spawn(async move {
        orch_t1
            .on_conversation_event(conv_event(AgentEvent::TurnCompleted {
                turn_id: "turn-1".into(),
                seq: 3,
                usage: None,
            }))
            .await;
    });
    gated_summarizer.wait_started().await;

    // 2. While turn-1 holds `router`, start turn-2 (queues pending_router_init) and queue an event.
    orch.begin_voice_turn("turn-2".into(), None);
    let orch_t2 = orch.clone();
    let t2_event = tokio::spawn(async move {
        orch_t2
            .on_conversation_event(conv_event(AgentEvent::BlockStarted {
                turn_id: "turn-2".into(),
                seq: 1,
                block_id: "b-2".into(),
                role: BlockRole::Assistant,
                kind: BlockKind::Markdown,
                initial_text: "第二轮过期文本绝不应覆盖第三轮。".into(),
                meta: None,
            }))
            .await;
    });
    yield_rounds(5).await;

    // 3. Preempt with turn-3 while turn-1 STILL holds `router` lock!
    orch.begin_voice_turn("turn-3".into(), None);
    let mut rx = orch.subscribe();
    let mut events = Vec::new();
    let orch_t3 = orch.clone();
    let t3_events = tokio::spawn(async move {
        orch_t3
            .on_conversation_event(conv_event(AgentEvent::TurnStarted {
                turn_id: "turn-3".into(),
                seq: 1,
            }))
            .await;
        orch_t3
            .on_conversation_event(conv_event(AgentEvent::BlockStarted {
                turn_id: "turn-3".into(),
                seq: 2,
                block_id: "b-3".into(),
                role: BlockRole::Assistant,
                kind: BlockKind::Markdown,
                initial_text: "第三轮新回复正常完整播报。".into(),
                meta: None,
            }))
            .await;
        orch_t3
            .on_conversation_event(conv_event(AgentEvent::TurnCompleted {
                turn_id: "turn-3".into(),
                seq: 3,
                usage: None,
            }))
            .await;
    });
    yield_rounds(5).await;

    // Release turn-1: turn-2's stale event MUST be dropped without clobbering turn-3!
    gated_summarizer.release();
    t1_complete.await.unwrap();
    t2_event.await.unwrap();
    t3_events.await.unwrap();

    let _ = recv_until(&mut rx, &mut events, |e| {
        matches!(e, VoiceOrchestratorEvent::FollowUpChanged { active: true, .. })
    })
    .await;

    let enqueued = tts.enqueued_segments();
    assert!(
        enqueued.iter().any(|s| s.turn_id == "turn-3" && s.spoken_text.contains("第三轮新回复")),
        "turn-3 must synthesize normally; enqueued: {enqueued:#?}"
    );
    assert!(
        !enqueued.iter().any(|s| s.turn_id == "turn-2"),
        "stale turn-2 must never synthesize"
    );

    // 4. Verify `update_safety_mode(Silent)` applied while `pending_router_init` is queued takes effect.
    let gated2 = Arc::new(GatedTailSummarizer::new());
    let tts2 = Arc::new(MockTtsProvider::new().with_samples_per_segment(2_400));
    let orch2 = VoiceOrchestrator::new(
        VoiceOrchestratorDeps {
            stt: Arc::new(MockSttProvider::default()),
            primary_tts: Arc::clone(&tts2) as Arc<dyn TtsProvider>,
            fallback_tts: None,
            playback: Arc::new(MockPlaybackSink::new()),
            tail_summarizer: Arc::clone(&gated2) as Arc<dyn TailSummarizer>,
            media_probe: Arc::clone(&media) as Arc<dyn MediaActivityProbe>,
            clock: Arc::clone(&clock) as Arc<dyn VoiceClock>,
        },
        VoiceOrchestratorConfig {
            voice_settings: VoiceSettings {
                speech_budget_chars: 25,
                first_sentence_min_chars: 8,
                ..VoiceSettings::default()
            },
            ..VoiceOrchestratorConfig::default()
        },
    );
    orch2.begin_voice_turn("s-1".into(), None);
    orch2
        .on_conversation_event(conv_event(AgentEvent::BlockStarted {
            turn_id: "s-1".into(),
            seq: 1,
            block_id: "sb-1".into(),
            role: BlockRole::Assistant,
            kind: BlockKind::Markdown,
            initial_text: "先超预算进入总结锁住路由器，后面都是很长的多余细节文字内容。".into(),
            meta: None,
        }))
        .await;
    let orch2_c = orch2.clone();
    let s1_done = tokio::spawn(async move {
        orch2_c
            .on_conversation_event(conv_event(AgentEvent::TurnCompleted {
                turn_id: "s-1".into(),
                seq: 2,
                usage: None,
            }))
            .await;
    });
    gated2.wait_started().await;

    // Queue s-2 while router is locked, then switch global safety mode to Silent BEFORE release!
    orch2.begin_voice_turn("s-2".into(), None);
    orch2.update_safety_mode(OutputSafetyMode::Silent);
    let orch2_s2 = orch2.clone();
    let s2_task = tokio::spawn(async move {
        orch2_s2
            .on_conversation_event(conv_event(AgentEvent::BlockStarted {
                turn_id: "s-2".into(),
                seq: 1,
                block_id: "sb-2".into(),
                role: BlockRole::Assistant,
                kind: BlockKind::Markdown,
                initial_text: "静音模式下绝对不应该出声播报这一句。".into(),
                meta: None,
            }))
            .await;
        orch2_s2
            .on_conversation_event(conv_event(AgentEvent::TurnCompleted {
                turn_id: "s-2".into(),
                seq: 2,
                usage: None,
            }))
            .await;
    });
    yield_rounds(5).await;
    gated2.release();
    s1_done.await.unwrap();
    s2_task.await.unwrap();

    assert!(
        !tts2.enqueued_segments().iter().any(|s| s.turn_id == "s-2"),
        "Silent mode applied while pending_router_init was queued must suppress s-2 speech"
    );

    orch.shutdown(Duration::from_millis(50)).await;
    orch2.shutdown(Duration::from_millis(50)).await;
}

/// `[R4a]` Inter-segment gap barge-in: when `seg-1` finishes draining (`cursor = { None, false }`)
/// while `seg-2` is still synthesizing, barge-in MUST preserve `seg-1`'s `spoken_until` and
/// `spoken_text`.
#[tokio::test]
async fn r4a_barge_in_during_inter_segment_gap_preserves_completed_seg1() {
    let clock = Arc::new(MockVoiceClock::new(1_000));
    let media = Arc::new(ConfigurableMediaProbe::new(MediaActivity::Inactive));
    let playback = Arc::new(ControlledPlaybackSink::new());
    // 1 chunk per segment (200ms); pause right after seg-1 completes (before seg-2 emits chunks).
    let tts = Arc::new(SteppedTtsProvider::new(1, 4_800, 1));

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
        VoiceOrchestratorConfig::default(),
    );

    let part1 = "第一句已经完全播完并排空了，";
    let part2 = "第二句还在云端合成当中尚未到达扬声器，这段非常长用来保证触发第二分段。";
    orch.begin_voice_turn("turn-gap".into(), None);
    orch.on_conversation_event(conv_event(AgentEvent::TurnStarted {
        turn_id: "turn-gap".into(),
        seq: 1,
    }))
    .await;
    orch.on_conversation_event(conv_event(AgentEvent::BlockStarted {
        turn_id: "turn-gap".into(),
        seq: 2,
        block_id: "b-gap".into(),
        role: BlockRole::Assistant,
        kind: BlockKind::Markdown,
        initial_text: format!("{part1}{part2}"),
        meta: None,
    }))
    .await;

    // Wait for seg-1 chunk (is_segment_end == true) to be pushed; seg-2 is paused in TTS.
    playback.wait_writes_at_least(1).await;
    yield_rounds(5).await;
    assert_eq!(playback.write_count(), 1);

    // Speaker finishes playing seg-1 and drains to idle (`segment_id: None, is_playing: false`)
    // on the same epoch while seg-2 is still synthesizing!
    playback.set_cursor(None, 0, false);

    let report = orch
        .on_ptt_press(HotwordSet::empty(), None)
        .expect("barge-in in inter-segment gap must still return SpeechInterruptionReport");
    assert_eq!(report.turn_id, "turn-gap");
    assert_eq!(report.spoken_until, Some(part1.len()));
    assert_eq!(report.spoken_text.as_deref(), Some(part1));

    tts.release();
    orch.shutdown(Duration::from_millis(50)).await;
}

/// `[R4b]` Pre-`TurnCompleted` cursor polling: while a turn is still streaming (e.g. a long
/// code block after `seg-1` + `Bridge`), advancing `PlaybackSink` cursor + `MockVoiceClock`
/// MUST transition L1 captions from `seg-1` to `seg-2` BEFORE `TurnCompleted` arrives.
#[tokio::test]
async fn r4b_cursor_polling_updates_l1_captions_before_turn_completed() {
    let clock = Arc::new(MockVoiceClock::new(1_000));
    let media = Arc::new(ConfigurableMediaProbe::new(MediaActivity::Inactive));
    let playback = Arc::new(ControlledPlaybackSink::new());
    let tts = Arc::new(
        MockTtsProvider::new()
            .with_samples_per_segment(4_800)
            .with_chunks_per_segment(1),
    );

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
        VoiceOrchestratorConfig::default(),
    );

    let mut rx = orch.subscribe();
    let mut events = Vec::new();

    orch.begin_voice_turn("turn-pre-complete".into(), None);
    orch.on_conversation_event(conv_event(AgentEvent::TurnStarted {
        turn_id: "turn-pre-complete".into(),
        seq: 1,
    }))
    .await;
    orch.on_conversation_event(conv_event(AgentEvent::BlockStarted {
        turn_id: "turn-pre-complete".into(),
        seq: 2,
        block_id: "b-pc".into(),
        role: BlockRole::Assistant,
        kind: BlockKind::Markdown,
        initial_text: "先说一段简短开场白，\n```rust\nfn streaming_still_going() {}\n".into(),
        meta: None,
    }))
    .await;

    // Note: TurnCompleted has NOT been sent yet! Both seg-1 (Verbatim) and seg-2 (Bridge) are pushed.
    playback.wait_writes_at_least(2).await;
    let segs = tts.enqueued_segments();
    assert!(segs.len() >= 2);
    let seg1_id = segs[0].segment_id.clone();
    let seg2_id = segs[1].segment_id.clone();

    // Verify seg-1 caption arrived first.
    let _ = recv_until(&mut rx, &mut events, |e| {
        matches!(
            e,
            VoiceOrchestratorEvent::CaptionChanged { caption: Some(c) } if c.segment_id == seg1_id
        )
    })
    .await;

    // Now advance PlaybackSink cursor to seg-2 and advance virtual clock by one poll tick (30ms)
    // WITHOUT sending TurnCompleted!
    playback.set_cursor(Some(&seg2_id), 20, true);
    yield_rounds(5).await;
    clock.advance_ms(30);

    let cap2 = recv_until(&mut rx, &mut events, |e| {
        matches!(
            e,
            VoiceOrchestratorEvent::CaptionChanged { caption: Some(c) } if c.segment_id == seg2_id
        )
    })
    .await;
    assert!(matches!(
        cap2,
        VoiceOrchestratorEvent::CaptionChanged { caption: Some(c) } if c.segment_id == seg2_id
    ));

    orch.shutdown(Duration::from_millis(50)).await;
}

/// `[R5a]` Status hint ticker starting at `MockVoiceClock::new(0)` with `TurnStarted` arriving
/// at `t = 200ms`: MUST NOT break prematurely at `t = 3500ms`, MUST emit hint #1 at `t = 3700ms`,
/// and MUST NOT emit a 2nd hint under the new default (`max_status_hints = 1`).
#[tokio::test]
async fn r5a_status_hint_ticker_survives_zero_clock_origin_and_respects_single_hint_default() {
    let clock = Arc::new(MockVoiceClock::new(0));
    let media = Arc::new(ConfigurableMediaProbe::new(MediaActivity::Inactive));
    let playback = Arc::new(MockPlaybackSink::new());
    let tts = Arc::new(MockTtsProvider::new().with_samples_per_segment(2_400));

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
        VoiceOrchestratorConfig::default(),
    );

    // Begin at clock == 0.
    orch.begin_voice_turn("turn-zero-clock".into(), None);
    yield_rounds(5).await;

    // TurnStarted + Reasoning arrive at t = 200ms (shifting router.started_at_ms to 200ms).
    clock.advance_ms(200);
    orch.on_conversation_event(conv_event(AgentEvent::TurnStarted {
        turn_id: "turn-zero-clock".into(),
        seq: 1,
    }))
    .await;
    orch.on_conversation_event(conv_event(AgentEvent::BlockStarted {
        turn_id: "turn-zero-clock".into(),
        seq: 2,
        block_id: "r-zero".into(),
        role: BlockRole::Assistant,
        kind: BlockKind::Reasoning,
        initial_text: "thinking...".into(),
        meta: None,
    }))
    .await;

    // Advance to t = 3500ms: router isn't due yet (needs 200 + 3500 = 3700ms); ticker MUST NOT break!
    clock.advance_ms(3_300);
    yield_rounds(10).await;
    assert_eq!(tts.enqueued_segments().len(), 0);

    // Advance to t = 3700ms: hint #1 MUST fire!
    clock.advance_ms(200);
    for _ in 0..100 {
        if !tts.enqueued_segments().is_empty() {
            break;
        }
        tokio::task::yield_now().await;
    }
    let segs_after_first = tts.enqueued_segments();
    assert_eq!(segs_after_first.len(), 1);
    assert_eq!(segs_after_first[0].kind, SegmentKind::StatusHint);
    assert_eq!(segs_after_first[0].spoken_text, "我想一下…");

    // Advance by 10_000ms: default max_status_hints = 1, so NO 2nd hint may fire!
    yield_rounds(5).await;
    clock.advance_ms(10_000);
    yield_rounds(20).await;
    assert_eq!(
        tts.enqueued_segments().len(),
        1,
        "default max_status_hints = 1 must never emit a 2nd status hint"
    );

    orch.shutdown(Duration::from_millis(50)).await;
}

/// `[M4-Polish 4]` When `VoiceSettings::status_hints_enabled` is `false`, `VoiceOrchestrator`
/// does not spawn a status hint timer and emits 0 status hints even after long waits;
/// hot-updating `status_hints_enabled` via `update_settings` takes effect immediately.
#[tokio::test]
async fn m4_polish_4_status_hints_disabled_emits_zero_hints_and_hot_updates() {
    let clock = Arc::new(MockVoiceClock::new(1_000));
    let media = Arc::new(ConfigurableMediaProbe::new(MediaActivity::Inactive));
    let playback = Arc::new(MockPlaybackSink::new());
    let tts = Arc::new(MockTtsProvider::new().with_samples_per_segment(2_400));

    let mut cfg = VoiceOrchestratorConfig::default();
    cfg.voice_settings.status_hints_enabled = false;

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

    // Turn 1 with status_hints_enabled = false: even after 30s, 0 status hints!
    orch.begin_voice_turn("turn-hints-off".into(), None);
    orch.on_conversation_event(conv_event(AgentEvent::TurnStarted {
        turn_id: "turn-hints-off".into(),
        seq: 1,
    }))
    .await;
    orch.on_conversation_event(conv_event(AgentEvent::BlockStarted {
        turn_id: "turn-hints-off".into(),
        seq: 2,
        block_id: "r-off".into(),
        role: BlockRole::Assistant,
        kind: BlockKind::Reasoning,
        initial_text: "thinking...".into(),
        meta: None,
    }))
    .await;
    clock.advance_ms(30_000);
    yield_rounds(20).await;
    assert_eq!(tts.enqueued_segments().len(), 0);

    orch.on_conversation_event(conv_event(AgentEvent::TurnCompleted {
        turn_id: "turn-hints-off".into(),
        seq: 3,
        usage: None,
    }))
    .await;

    // Hot-enable status_hints_enabled = true via update_settings -> Turn 2 emits 1 hint at 3.5s!
    let updated = VoiceSettings {
        status_hints_enabled: true,
        ..VoiceSettings::default()
    };
    orch.update_settings(updated);

    orch.begin_voice_turn("turn-hints-on".into(), None);
    orch.on_conversation_event(conv_event(AgentEvent::TurnStarted {
        turn_id: "turn-hints-on".into(),
        seq: 4,
    }))
    .await;
    orch.on_conversation_event(conv_event(AgentEvent::BlockStarted {
        turn_id: "turn-hints-on".into(),
        seq: 5,
        block_id: "r-on".into(),
        role: BlockRole::Assistant,
        kind: BlockKind::Reasoning,
        initial_text: "thinking again...".into(),
        meta: None,
    }))
    .await;
    yield_rounds(5).await;
    clock.advance_ms(3_499);
    yield_rounds(10).await;
    assert_eq!(tts.enqueued_segments().len(), 0);

    clock.advance_ms(1);
    for _ in 0..100 {
        if !tts.enqueued_segments().is_empty() {
            break;
        }
        tokio::task::yield_now().await;
    }
    let segs = tts.enqueued_segments();
    assert_eq!(segs.len(), 1);
    assert_eq!(segs[0].kind, SegmentKind::StatusHint);

    orch.shutdown(Duration::from_millis(50)).await;
}

/// `[M4-Polish R2 LOW-2]` Disabling `VoiceSettings::status_hints_enabled` mid-turn via
/// `update_settings` MUST immediately sync the active `ProgressiveSpeechRouter` so neither
/// the background hint timer nor inline `poll_status_hint` on subsequent events emits a hint.
#[tokio::test]
async fn m4_polish_r2_low2_mid_turn_update_settings_disables_active_router_status_hints() {
    let clock = Arc::new(MockVoiceClock::new(2_000));
    let media = Arc::new(ConfigurableMediaProbe::new(MediaActivity::Inactive));
    let playback = Arc::new(MockPlaybackSink::new());
    let tts = Arc::new(MockTtsProvider::new().with_samples_per_segment(2_400));

    let mut cfg = VoiceOrchestratorConfig::default();
    cfg.voice_settings.status_hints_enabled = true;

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

    orch.begin_voice_turn("turn-mid-disable".into(), None);
    orch.on_conversation_event(conv_event(AgentEvent::TurnStarted {
        turn_id: "turn-mid-disable".into(),
        seq: 1,
    }))
    .await;
    orch.on_conversation_event(conv_event(AgentEvent::BlockStarted {
        turn_id: "turn-mid-disable".into(),
        seq: 2,
        block_id: "r-mid".into(),
        role: BlockRole::Assistant,
        kind: BlockKind::Reasoning,
        initial_text: "thinking...".into(),
        meta: None,
    }))
    .await;
    yield_rounds(5).await;

    // Advance 2s (before 3.5s threshold), then disable status hints mid-turn!
    clock.advance_ms(2_000);
    orch.update_settings(VoiceSettings {
        status_hints_enabled: false,
        ..VoiceSettings::default()
    });

    // Advance well past 3.5s and also feed another Reasoning delta (exercises inline poll_status_hint).
    clock.advance_ms(5_000);
    yield_rounds(20).await;
    orch.on_conversation_event(conv_event(AgentEvent::BlockDelta {
        turn_id: "turn-mid-disable".into(),
        seq: 3,
        block_id: "r-mid".into(),
        delta: " still thinking...".into(),
    }))
    .await;
    clock.advance_ms(5_000);
    yield_rounds(20).await;

    assert_eq!(
        tts.enqueued_segments().len(),
        0,
        "mid-turn disabling status_hints_enabled must suppress both timer and inline status hints"
    );

    orch.shutdown(Duration::from_millis(50)).await;
}

/// `[R5b]` Follow-up batched PCM framing (40ms = 640 samples/call): MUST trigger `StartSttCapture`
/// after 300ms (inside the 8th 40ms batch at the 30th 10ms frame) with zero pre-buffer overflow
/// or lost opening samples, and forward remaining samples from the same batch into STT.
#[tokio::test]
async fn r5b_follow_up_batched_40ms_frames_trigger_at_300ms_without_prebuffer_overflow() {
    let clock = Arc::new(MockVoiceClock::new(10_000));
    let media = Arc::new(ConfigurableMediaProbe::new(MediaActivity::Inactive));
    let playback = Arc::new(MockPlaybackSink::new());
    let stt = Arc::new(MockSttProvider::new(vec![
        MockSttStep::WaitForFinish,
        MockSttStep::Event(TranscriptEvent::Final {
            text: "追问内容".into(),
            language_code: Some("zh-CN".into()),
        }),
        MockSttStep::Event(TranscriptEvent::EndOfTurn),
    ]));
    let tts = Arc::new(MockTtsProvider::new().with_samples_per_segment(2_400));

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

    // Run a short assistant voice turn so Follow-up arms cleanly.
    orch.begin_voice_turn("t-batch-fu".into(), None);
    orch.on_conversation_event(conv_event(AgentEvent::TurnStarted {
        turn_id: "t-batch-fu".into(),
        seq: 1,
    }))
    .await;
    orch.on_conversation_event(conv_event(AgentEvent::BlockStarted {
        turn_id: "t-batch-fu".into(),
        seq: 2,
        block_id: "b-bfu".into(),
        role: BlockRole::Assistant,
        kind: BlockKind::Markdown,
        initial_text: "请说你的下一个问题。".into(),
        meta: None,
    }))
    .await;
    orch.on_conversation_event(conv_event(AgentEvent::TurnCompleted {
        turn_id: "t-batch-fu".into(),
        seq: 3,
        usage: None,
    }))
    .await;

    let _ = recv_until(&mut rx, &mut events, |e| {
        matches!(e, VoiceOrchestratorEvent::FollowUpChanged { active: true, .. })
    })
    .await;

    // Push 40ms batches (640 samples @ 16kHz each):
    // - 7 batches = 280ms (28 * 10ms frames) -> must NOT open STT yet.
    let batch_40ms = vec![321i16; 640];
    for _ in 0..7 {
        clock.advance_ms(40);
        orch.push_capture_frame(&batch_40ms, true, 0.20);
    }
    assert!(!orch.status().stt_active);
    assert_eq!(stt.open_count(), 0);

    // - 8th 40ms batch reaches 300ms (30th 10ms frame) mid-batch and drains ALL 4800 prebuffered
    //   samples + forwards the remaining 320 samples (total 5120 = 8 * 640 samples)!
    clock.advance_ms(40);
    orch.push_capture_frame(&batch_40ms, true, 0.20);
    assert!(orch.status().stt_active);

    // Push 18 * 40ms = 720ms silence batches to trigger 700ms hangover EndOfSpeech -> finish_input.
    let silence_40ms = vec![0i16; 640];
    for _ in 0..18 {
        clock.advance_ms(40);
        orch.push_capture_frame(&silence_40ms, false, 0.001);
    }

    let committed = recv_until(&mut rx, &mut events, |e| {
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
        committed,
        VoiceOrchestratorEvent::TranscriptCommitted {
            text: "追问内容".into(),
            language_code: Some("zh-CN".into()),
            source: TranscriptSource::FollowUp,
        }
    );
    assert_eq!(stt.open_count(), 1);
    // All 8 opening speech batches (8 * 640 = 5120 samples) + hangover batches reached STT with
    // zero dropped opening samples!
    assert!(
        stt.total_pushed_samples() >= 8 * 640,
        "expected >= 5120 samples pushed without clipping, got {}",
        stt.total_pushed_samples()
    );

    orch.shutdown(Duration::from_millis(50)).await;
}

/// `[F1]/[F2]` Verifies:
/// 1. Disabling `follow_up_enabled` while `FollowUpState::Capturing` cancels active Follow-up STT;
/// 2. STT stream error after emitting a non-empty `DraftUpdated` emits an empty `DraftUpdated`;
/// 3. `stop_speech()` on a `ManualBlock` calls `clear_playback()` only once (no duplicate clear).
#[tokio::test]
async fn f1_f2_follow_up_disable_cancels_stt_error_clears_draft_and_manual_stop_clears_once() {
    let clock = Arc::new(MockVoiceClock::new(5_000));
    let media = Arc::new(ConfigurableMediaProbe::new(MediaActivity::Inactive));
    let playback = Arc::new(ControlledPlaybackSink::new());
    let stt = Arc::new(MockSttProvider::new(Vec::new()).with_session_scripts(vec![
        // Session 1 (PTT): emits Partial then errors -> must emit empty DraftUpdated to clear UI!
        vec![
            MockSttStep::Event(TranscriptEvent::Partial {
                text: "说到一半断网".into(),
            }),
            MockSttStep::Error(VoiceError::NetworkError("ws reset".into())),
        ],
        // Session 2 (FollowUp): stays open waiting for finish so update_settings can cancel it.
        vec![MockSttStep::WaitForFinish],
    ]));
    let tts = Arc::new(MockTtsProvider::new().with_samples_per_segment(2_400));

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
        VoiceOrchestratorConfig {
            input_transport: AudioTransport::BuiltIn,
            output_transport: AudioTransport::BuiltIn,
            ..VoiceOrchestratorConfig::default()
        },
    );

    let mut rx = orch.subscribe();
    let mut events = Vec::new();

    // 1. STT stream error after non-empty DraftUpdated MUST emit empty DraftUpdated.
    orch.on_ptt_press(HotwordSet::empty(), None);
    let _ = recv_until(&mut rx, &mut events, |e| {
        matches!(
            e,
            VoiceOrchestratorEvent::DraftUpdated {
                source: TranscriptSource::Ptt,
                provisional_text,
                ..
            } if provisional_text == "说到一半断网"
        )
    })
    .await;
    let cleared = recv_until(&mut rx, &mut events, |e| {
        matches!(
            e,
            VoiceOrchestratorEvent::DraftUpdated {
                source: TranscriptSource::Ptt,
                stable_text,
                provisional_text,
            } if stable_text.is_empty() && provisional_text.is_empty()
        )
    })
    .await;
    assert!(matches!(
        cleared,
        VoiceOrchestratorEvent::DraftUpdated { .. }
    ));

    // 2. `stop_speech()` on a ManualBlock calls `clear_playback()` only once.
    let writes_before = playback.write_count();
    assert!(orch.speak_block("blk-once".into(), "卡片朗读测试单次清空。".into()).accepted);
    playback.wait_writes_at_least(writes_before + 1).await;
    let clears_before = playback.clear_count();
    assert!(orch.stop_speech().is_none());
    assert_eq!(
        playback.clear_count(),
        clears_before + 1,
        "stop_speech on ManualBlock must call clear_playback() exactly once"
    );

    // 3. Disabling `follow_up_enabled` while `FollowUpState::Capturing` cancels active Follow-up STT.
    let writes_before_fu = playback.write_count();
    orch.begin_voice_turn("t-fu-disable".into(), None);
    orch.on_conversation_event(conv_event(AgentEvent::TurnStarted {
        turn_id: "t-fu-disable".into(),
        seq: 1,
    }))
    .await;
    orch.on_conversation_event(conv_event(AgentEvent::BlockStarted {
        turn_id: "t-fu-disable".into(),
        seq: 2,
        block_id: "b-fud".into(),
        role: BlockRole::Assistant,
        kind: BlockKind::Markdown,
        initial_text: "请继续说。".into(),
        meta: None,
    }))
    .await;
    orch.on_conversation_event(conv_event(AgentEvent::TurnCompleted {
        turn_id: "t-fu-disable".into(),
        seq: 3,
        usage: None,
    }))
    .await;
    playback.wait_writes_at_least(writes_before_fu + 1).await;
    playback.set_cursor(None, 0, false);
    clock.advance_ms(30);

    let _ = recv_until(&mut rx, &mut events, |e| {
        matches!(e, VoiceOrchestratorEvent::FollowUpChanged { active: true, .. })
    })
    .await;

    // Trigger Follow-up Capturing (30 * 10ms = 300ms).
    let frame = vec![200i16; 160];
    for _ in 0..30 {
        clock.advance_ms(10);
        orch.push_capture_frame(&frame, true, 0.25);
    }
    assert!(orch.status().follow_up_active);
    assert!(orch.status().stt_active);

    // Disable follow_up_enabled mid-Capturing -> must cancel both Follow-up AND its STT session!
    orch.update_settings(VoiceSettings {
        follow_up_enabled: false,
        ..VoiceSettings::default()
    });
    assert!(!orch.status().follow_up_active);
    assert!(!orch.status().stt_active);

    orch.shutdown(Duration::from_millis(50)).await;
}

/// M3-PR1 Integration Test A:
/// `ApprovalRequested` pauses main speech without emitting `SpeechInterrupted`, speaks the
/// deterministic summary on the isolated `ApprovalPrompt` channel, emits
/// `ApprovalPromptFinished` upon completion (and immediately in `Silent` mode), and NEVER
/// opens Follow-up while awaiting approval.
#[tokio::test(flavor = "current_thread")]
async fn m3_approval_requested_speaks_isolated_prompt_emits_finished_and_blocks_follow_up() {
    let clock = Arc::new(MockVoiceClock::new(1_000));
    let media = Arc::new(ConfigurableMediaProbe::new(MediaActivity::Inactive));
    let playback = Arc::new(ControlledPlaybackSink::new());
    let stt = Arc::new(MockSttProvider::new(Vec::new()));
    let tts = Arc::new(MockTtsProvider::new().with_samples_per_segment(2_400));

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
        VoiceOrchestratorConfig {
            input_transport: AudioTransport::BuiltIn,
            output_transport: AudioTransport::BuiltIn,
            ..VoiceOrchestratorConfig::default()
        },
    );

    let mut rx = orch.subscribe();
    let mut events = Vec::new();

    orch.begin_voice_turn("t-apr-1".into(), None);
    orch.on_conversation_event(conv_event(AgentEvent::TurnStarted {
        turn_id: "t-apr-1".into(),
        seq: 1,
    }))
    .await;
    orch.on_conversation_event(conv_event(AgentEvent::BlockStarted {
        turn_id: "t-apr-1".into(),
        seq: 2,
        block_id: "b-pre".into(),
        role: BlockRole::Assistant,
        kind: BlockKind::Markdown,
        initial_text: "我先帮你准备一下接下来的桌面操作。".into(),
        meta: None,
    }))
    .await;
    playback.wait_writes_at_least(1).await;

    let writes_before_prompt = playback.write_count();
    orch.on_conversation_event(conv_event(AgentEvent::ApprovalRequested {
        turn_id: "t-apr-1".into(),
        seq: 3,
        block_id: "apr-card-1".into(),
        request_id: "req-1".into(),
        tool_name: "open_app".into(),
        summary: "打开应用 Safari".into(),
        args_json: r#"{"app":"Safari"}"#.into(),
        risk_reason: None,
        tainted_triggered: false,
        approval_binding_hash: None,
        target_rect: None,
        allow_app_for_turn: false,
        target_app_label: None,
    }))
    .await;

    // Isolated ApprovalPrompt is synthesized and played.
    playback.wait_writes_at_least(writes_before_prompt + 1).await;
    let prompt_caption = recv_until(&mut rx, &mut events, |e| {
        matches!(
            e,
            VoiceOrchestratorEvent::CaptionChanged { caption: Some(c) }
                if c.text.contains("打开应用 Safari") && c.kind == SegmentKind::StatusHint
        )
    })
    .await;
    assert!(matches!(
        prompt_caption,
        VoiceOrchestratorEvent::CaptionChanged { caption: Some(_) }
    ));

    // Finish playback of ApprovalPrompt -> emits ApprovalPromptFinished, NEVER opens Follow-up,
    // and NEVER emits SpeechInterrupted.
    playback.set_cursor(None, 0, false);
    clock.advance_ms(30);
    let finished = recv_until(&mut rx, &mut events, |e| {
        matches!(
            e,
            VoiceOrchestratorEvent::ApprovalPromptFinished {
                turn_id,
                request_id,
            } if turn_id == "t-apr-1" && request_id == "req-1"
        )
    })
    .await;
    assert!(matches!(
        finished,
        VoiceOrchestratorEvent::ApprovalPromptFinished { .. }
    ));
    assert!(!orch.status().follow_up_active);
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, VoiceOrchestratorEvent::SpeechInterrupted(_))),
        "ApprovalRequested and ApprovalPrompt must never emit SpeechInterrupted"
    );

    // Silent mode emits ApprovalPromptFinished immediately with zero TTS writes.
    orch.update_safety_mode(OutputSafetyMode::Silent);
    let writes_before_silent = playback.write_count();
    orch.on_conversation_event(conv_event(AgentEvent::ApprovalRequested {
        turn_id: "t-apr-1".into(),
        seq: 4,
        block_id: "apr-card-2".into(),
        request_id: "req-silent".into(),
        tool_name: "open_app".into(),
        summary: "打开应用 Finder".into(),
        args_json: "{}".into(),
        risk_reason: None,
        tainted_triggered: false,
        approval_binding_hash: None,
        target_rect: None,
        allow_app_for_turn: false,
        target_app_label: None,
    }))
    .await;
    let silent_finished = recv_until(&mut rx, &mut events, |e| {
        matches!(
            e,
            VoiceOrchestratorEvent::ApprovalPromptFinished { request_id, .. }
                if request_id == "req-silent"
        )
    })
    .await;
    assert!(matches!(
        silent_finished,
        VoiceOrchestratorEvent::ApprovalPromptFinished { .. }
    ));
    assert_eq!(playback.write_count(), writes_before_silent);

    orch.shutdown(Duration::from_millis(50)).await;
}

/// M3-PR1 Integration Test B:
/// `ApprovalResolved` (both `Approved` and `Denied` branches) resumes the paused turn's
/// `ActiveSpeechHandle` so post-approval LLM streaming speaks normally without going silent
/// and NEVER re-speaks the pre-approval prefix.
#[tokio::test(flavor = "current_thread")]
async fn m3_approval_resolved_approved_and_denied_resumes_speech_without_repeating_prefix() {
    use furifuri_core::ApprovalStatus;

    for (branch_idx, (status, suffix_text)) in [
        (ApprovalStatus::Approved, "已经帮你打开 Safari 了。"),
        (ApprovalStatus::Denied, "好的，已按你的要求取消打开。"),
    ]
    .into_iter()
    .enumerate()
    {
        let clock = Arc::new(MockVoiceClock::new(2_000));
        let media = Arc::new(ConfigurableMediaProbe::new(MediaActivity::Inactive));
        let playback = Arc::new(ControlledPlaybackSink::new());
        let stt = Arc::new(MockSttProvider::new(Vec::new()));
        let tts = Arc::new(MockTtsProvider::new().with_samples_per_segment(2_400));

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
            VoiceOrchestratorConfig {
                input_transport: AudioTransport::BuiltIn,
                output_transport: AudioTransport::BuiltIn,
                ..VoiceOrchestratorConfig::default()
            },
        );

        let mut rx = orch.subscribe();
        let mut events = Vec::new();
        let turn_id = format!("t-apr-resume-{branch_idx}");
        let req_id = format!("req-resume-{branch_idx}");

        orch.begin_voice_turn(turn_id.clone(), None);
        orch.on_conversation_event(conv_event(AgentEvent::TurnStarted {
            turn_id: turn_id.clone(),
            seq: 1,
        }))
        .await;
        orch.on_conversation_event(conv_event(AgentEvent::BlockStarted {
            turn_id: turn_id.clone(),
            seq: 2,
            block_id: "b-prefix".into(),
            role: BlockRole::Assistant,
            kind: BlockKind::Markdown,
            initial_text: "我先帮你准备一下打开应用的操作。".into(),
            meta: None,
        }))
        .await;
        playback.wait_writes_at_least(1).await;

        // Pause for approval and let ApprovalPrompt finish.
        let writes_before_prompt = playback.write_count();
        orch.on_conversation_event(conv_event(AgentEvent::ApprovalRequested {
            turn_id: turn_id.clone(),
            seq: 3,
            block_id: "apr-card".into(),
            request_id: req_id.clone(),
            tool_name: "open_app".into(),
            summary: "打开应用 Safari".into(),
            args_json: "{}".into(),
            risk_reason: None,
            tainted_triggered: false,
            approval_binding_hash: None,
            target_rect: None,
            allow_app_for_turn: false,
            target_app_label: None,
        }))
        .await;
        playback.wait_writes_at_least(writes_before_prompt + 1).await;
        playback.set_cursor(None, 0, false);
        clock.advance_ms(30);
        let _ = recv_until(&mut rx, &mut events, |e| {
            matches!(
                e,
                VoiceOrchestratorEvent::ApprovalPromptFinished { request_id, .. }
                    if request_id == &req_id
            )
        })
        .await;

        // Resolve approval -> orchestrator remounts ActiveSpeechHandle.
        orch.on_conversation_event(conv_event(AgentEvent::ApprovalResolved {
            turn_id: turn_id.clone(),
            seq: 4,
            block_id: "apr-card".into(),
            request_id: req_id.clone(),
            tool_name: "open_app".into(),
            summary: "打开应用 Safari".into(),
            args_json: "{}".into(),
            status,
            reason: None,
            risk_reason: None,
            tainted_triggered: false,
            approval_binding_hash: None,
            target_rect: None,
            allow_app_for_turn: false,
            target_app_label: None,
        }))
        .await;

        let writes_before_suffix = playback.write_count();
        let events_len_before_suffix = events.len();
        orch.on_conversation_event(conv_event(AgentEvent::BlockStarted {
            turn_id: turn_id.clone(),
            seq: 5,
            block_id: "b-suffix".into(),
            role: BlockRole::Assistant,
            kind: BlockKind::Markdown,
            initial_text: suffix_text.into(),
            meta: None,
        }))
        .await;
        orch.on_conversation_event(conv_event(AgentEvent::TurnCompleted {
            turn_id: turn_id.clone(),
            seq: 6,
            usage: None,
        }))
        .await;

        playback.wait_writes_at_least(writes_before_suffix + 1).await;
        let suffix_cap = recv_until(&mut rx, &mut events, |e| {
            matches!(
                e,
                VoiceOrchestratorEvent::CaptionChanged { caption: Some(c) }
                    if c.text.contains(suffix_text)
            )
        })
        .await;
        assert!(matches!(
            suffix_cap,
            VoiceOrchestratorEvent::CaptionChanged { caption: Some(_) }
        ));

        // Verify the pre-approval prefix was NEVER re-spoken after ApprovalResolved.
        let post_approval_captions: Vec<String> = events[events_len_before_suffix..]
            .iter()
            .filter_map(|e| match e {
                VoiceOrchestratorEvent::CaptionChanged { caption: Some(c) } => Some(c.text.clone()),
                _ => None,
            })
            .collect();
        assert!(
            !post_approval_captions
                .iter()
                .any(|c| c.contains("我先帮你准备一下")),
            "post-approval speech must NOT repeat pre-approval prefix: {post_approval_captions:?}"
        );

        orch.shutdown(Duration::from_millis(50)).await;
    }
}

/// M3-PR1 Integration Test C:
/// Barge-in AFTER `ApprovalResolved` reports `spoken_until` accurately aligned to
/// `generated_prefix_bytes + post_approval_heard_bytes` (aligned to full turn `generated_text`)
/// without repeating the prefix or polluting `spoken_until` with `ApprovalPrompt`.
#[tokio::test(flavor = "current_thread")]
async fn m3_post_approval_barge_in_aligns_spoken_until_with_prefix_byte_offset() {
    use furifuri_core::ApprovalStatus;

    let clock = Arc::new(MockVoiceClock::new(3_000));
    let media = Arc::new(ConfigurableMediaProbe::new(MediaActivity::Inactive));
    let playback = Arc::new(ControlledPlaybackSink::new());
    let stt = Arc::new(MockSttProvider::new(vec![MockSttStep::WaitForFinish]));
    let tts = Arc::new(MockTtsProvider::new().with_samples_per_segment(2_400));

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
        VoiceOrchestratorConfig {
            input_transport: AudioTransport::BuiltIn,
            output_transport: AudioTransport::BuiltIn,
            ..VoiceOrchestratorConfig::default()
        },
    );

    let mut rx = orch.subscribe();
    let mut events = Vec::new();
    let prefix = "我先帮你准备一下前半段的桌面操作。";
    let suffix_part1 = "应用已经成功打开了，";
    let suffix_part2 = "并且为你切到了主页界面。";
    let full_generated = format!("{prefix}{suffix_part1}{suffix_part2}");

    orch.begin_voice_turn("t-barge-apr".into(), None);
    orch.on_conversation_event(conv_event(AgentEvent::TurnStarted {
        turn_id: "t-barge-apr".into(),
        seq: 1,
    }))
    .await;
    orch.on_conversation_event(conv_event(AgentEvent::BlockStarted {
        turn_id: "t-barge-apr".into(),
        seq: 2,
        block_id: "b-pre".into(),
        role: BlockRole::Assistant,
        kind: BlockKind::Markdown,
        initial_text: prefix.into(),
        meta: None,
    }))
    .await;
    playback.wait_writes_at_least(1).await;
    // Simulate prefix completely heard before ApprovalRequested arrives.
    let prefix_seg_id = match recv_until(&mut rx, &mut events, |e| {
        matches!(e, VoiceOrchestratorEvent::CaptionChanged { caption: Some(c) } if c.text.contains("前半段"))
    })
    .await
    {
        VoiceOrchestratorEvent::CaptionChanged { caption: Some(c) } => c.segment_id,
        _ => unreachable!(),
    };
    playback.set_cursor(Some(&prefix_seg_id), 100, true);

    // Pause for approval, interrupt ApprovalPrompt via PTT (must NOT emit SpeechInterrupted!),
    // then resolve approval.
    let writes_before_prompt = playback.write_count();
    orch.on_conversation_event(conv_event(AgentEvent::ApprovalRequested {
        turn_id: "t-barge-apr".into(),
        seq: 3,
        block_id: "apr-card".into(),
        request_id: "req-barge".into(),
        tool_name: "open_app".into(),
        summary: "打开应用 Safari".into(),
        args_json: "{}".into(),
        risk_reason: None,
        tainted_triggered: false,
        approval_binding_hash: None,
        target_rect: None,
        allow_app_for_turn: false,
        target_app_label: None,
    }))
    .await;
    playback.wait_writes_at_least(writes_before_prompt + 1).await;
    let ptt_during_prompt = orch.on_ptt_press(HotwordSet::empty(), None);
    assert!(
        ptt_during_prompt.is_none(),
        "pressing PTT during ApprovalPrompt must NOT produce SpeechInterruptionReport"
    );
    orch.on_ptt_cancel();

    orch.on_conversation_event(conv_event(AgentEvent::ApprovalResolved {
        turn_id: "t-barge-apr".into(),
        seq: 4,
        block_id: "apr-card".into(),
        request_id: "req-barge".into(),
        tool_name: "open_app".into(),
        summary: "打开应用 Safari".into(),
        args_json: "{}".into(),
        status: ApprovalStatus::Approved,
        reason: Some("voice_ptt_confirmed".into()),
        risk_reason: None,
        tainted_triggered: false,
        approval_binding_hash: None,
        target_rect: None,
        allow_app_for_turn: false,
        target_app_label: None,
    }))
    .await;

    let writes_before_suffix = playback.write_count();
    orch.on_conversation_event(conv_event(AgentEvent::BlockStarted {
        turn_id: "t-barge-apr".into(),
        seq: 5,
        block_id: "b-post".into(),
        role: BlockRole::Assistant,
        kind: BlockKind::Markdown,
        initial_text: format!("{suffix_part1}{suffix_part2}"),
        meta: None,
    }))
    .await;
    playback.wait_writes_at_least(writes_before_suffix + 1).await;

    let suffix_seg_id = match recv_until(&mut rx, &mut events, |e| {
        matches!(e, VoiceOrchestratorEvent::CaptionChanged { caption: Some(c) } if c.text.contains("应用已经成功打开了"))
    })
    .await
    {
        VoiceOrchestratorEvent::CaptionChanged { caption: Some(c) } => c.segment_id,
        _ => unreachable!(),
    };
    // Simulate hearing ~55% of the post-approval segment (2400 samples @ 24kHz = 100ms total;
    // played 55ms -> conservatively floors to clause boundary "应用已经成功打开了，").
    playback.set_cursor(Some(&suffix_seg_id), 55, true);

    let report = orch
        .on_ptt_press(HotwordSet::empty(), None)
        .expect("barge-in during post-approval AssistantTurn speech must emit report");

    assert_eq!(report.turn_id, "t-barge-apr");
    let offset = report
        .spoken_until
        .expect("post-approval barge-in must compute aligned spoken_until");
    assert!(
        offset > prefix.len(),
        "spoken_until ({offset}) must include pre-approval prefix bytes ({})",
        prefix.len()
    );
    assert!(
        offset <= full_generated.len(),
        "spoken_until ({offset}) must not exceed full_generated.len() ({})",
        full_generated.len()
    );
    assert!(full_generated.is_char_boundary(offset));
    assert_eq!(&full_generated[..offset], format!("{prefix}{suffix_part1}"));
    let heard = report.spoken_text.as_deref().unwrap_or("");
    assert!(heard.contains("前半段"));
    assert!(heard.contains("应用已经成功打开了"));
    assert!(
        !heard.contains("需要确认"),
        "ApprovalPrompt text must never leak into spoken_text: {heard:?}"
    );

    orch.shutdown(Duration::from_millis(50)).await;
}

/// M3-PR1 F1 + F2 regression:
/// - F1: Sequential ApprovalRequested -> ApprovalResolved -> immediate second ApprovalRequested
///   (with zero intervening BlockDelta) preserves `prefix_spoken_until` and `prefix_spoken_text`.
/// - F2: Terminal events (`TurnInterrupted` / `TurnFailed` / `TurnCompleted`) stop an active
///   `ApprovalPrompt` / `speak_approval_hint` even when `paused_turn_speech` is `None`.
#[tokio::test(flavor = "current_thread")]
async fn m3_f1_f2_nested_approval_preserves_prefix_and_terminal_event_stops_approval_hint() {
    use furifuri_core::ApprovalStatus;

    let clock = Arc::new(MockVoiceClock::new(4_000));
    let media = Arc::new(ConfigurableMediaProbe::new(MediaActivity::Inactive));
    let playback = Arc::new(ControlledPlaybackSink::new());
    let stt = Arc::new(MockSttProvider::new(Vec::new()));
    let tts = Arc::new(MockTtsProvider::new().with_samples_per_segment(2_400));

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
        VoiceOrchestratorConfig {
            input_transport: AudioTransport::BuiltIn,
            output_transport: AudioTransport::BuiltIn,
            ..VoiceOrchestratorConfig::default()
        },
    );

    let mut rx = orch.subscribe();
    let mut events = Vec::new();
    let prefix = "我先帮你准备一下多步审批的前半段内容。";

    // --- Part 1 (F1): Nested approvals without intervening BlockDelta preserve prefix_spoken_until ---
    orch.begin_voice_turn("t-f1-nested".into(), None);
    orch.on_conversation_event(conv_event(AgentEvent::TurnStarted {
        turn_id: "t-f1-nested".into(),
        seq: 1,
    }))
    .await;
    orch.on_conversation_event(conv_event(AgentEvent::BlockStarted {
        turn_id: "t-f1-nested".into(),
        seq: 2,
        block_id: "b-pre".into(),
        role: BlockRole::Assistant,
        kind: BlockKind::Markdown,
        initial_text: prefix.into(),
        meta: None,
    }))
    .await;
    playback.wait_writes_at_least(1).await;
    let pre_seg = match recv_until(&mut rx, &mut events, |e| {
        matches!(e, VoiceOrchestratorEvent::CaptionChanged { caption: Some(c) } if c.text.contains("多步审批"))
    })
    .await
    {
        VoiceOrchestratorEvent::CaptionChanged { caption: Some(c) } => c.segment_id,
        _ => unreachable!(),
    };
    playback.set_cursor(Some(&pre_seg), 100, true);

    // First approval pause + resolve.
    orch.on_conversation_event(conv_event(AgentEvent::ApprovalRequested {
        turn_id: "t-f1-nested".into(),
        seq: 3,
        block_id: "apr-1".into(),
        request_id: "req-nested-1".into(),
        tool_name: "open_app".into(),
        summary: "步骤一确认".into(),
        args_json: "{}".into(),
        risk_reason: None,
        tainted_triggered: false,
        approval_binding_hash: None,
        target_rect: None,
        allow_app_for_turn: false,
        target_app_label: None,
    }))
    .await;
    orch.on_conversation_event(conv_event(AgentEvent::ApprovalResolved {
        turn_id: "t-f1-nested".into(),
        seq: 4,
        block_id: "apr-1".into(),
        request_id: "req-nested-1".into(),
        tool_name: "open_app".into(),
        summary: "步骤一确认".into(),
        args_json: "{}".into(),
        status: ApprovalStatus::Approved,
        reason: None,
        risk_reason: None,
        tainted_triggered: false,
        approval_binding_hash: None,
        target_rect: None,
        allow_app_for_turn: false,
        target_app_label: None,
    }))
    .await;

    // Immediate second approval BEFORE any new BlockDelta!
    orch.on_conversation_event(conv_event(AgentEvent::ApprovalRequested {
        turn_id: "t-f1-nested".into(),
        seq: 5,
        block_id: "apr-2".into(),
        request_id: "req-nested-2".into(),
        tool_name: "open_app".into(),
        summary: "步骤二确认".into(),
        args_json: "{}".into(),
        risk_reason: None,
        tainted_triggered: false,
        approval_binding_hash: None,
        target_rect: None,
        allow_app_for_turn: false,
        target_app_label: None,
    }))
    .await;
    orch.on_conversation_event(conv_event(AgentEvent::ApprovalResolved {
        turn_id: "t-f1-nested".into(),
        seq: 6,
        block_id: "apr-2".into(),
        request_id: "req-nested-2".into(),
        tool_name: "open_app".into(),
        summary: "步骤二确认".into(),
        args_json: "{}".into(),
        status: ApprovalStatus::Approved,
        reason: None,
        risk_reason: None,
        tainted_triggered: false,
        approval_binding_hash: None,
        target_rect: None,
        allow_app_for_turn: false,
        target_app_label: None,
    }))
    .await;

    let writes_before_post = playback.write_count();
    let suffix = "两步审批都已经顺利完成，继续处理后续任务。";
    orch.on_conversation_event(conv_event(AgentEvent::BlockStarted {
        turn_id: "t-f1-nested".into(),
        seq: 7,
        block_id: "b-post".into(),
        role: BlockRole::Assistant,
        kind: BlockKind::Markdown,
        initial_text: suffix.into(),
        meta: None,
    }))
    .await;
    playback.wait_writes_at_least(writes_before_post + 1).await;

    let report = orch
        .on_ptt_press(HotwordSet::empty(), None)
        .expect("barge-in after nested approvals must preserve prefix spoken progress");
    assert!(
        report.spoken_until.is_some_and(|off| off >= prefix.len()),
        "spoken_until ({:?}) must preserve pre-approval prefix bytes ({})",
        report.spoken_until,
        prefix.len()
    );
    assert!(
        report
            .spoken_text
            .as_deref()
            .is_some_and(|s| s.contains("多步审批")),
        "spoken_text must preserve pre-approval prefix text: {:?}",
        report.spoken_text
    );
    orch.on_ptt_cancel();

    // --- Part 2 (F2): TurnInterrupted stops active speak_approval_hint even with paused_turn_speech == None ---
    orch.clear_paused_turn_speech();
    let writes_before_hint = playback.write_count();
    assert!(
        orch.speak_approval_hint(
            "t-f2-hint".into(),
            "req-f2".into(),
            "未识别到明确确认，请点击按钮或按住说话说确认。".into(),
        )
        .accepted
    );
    playback.wait_writes_at_least(writes_before_hint + 1).await;
    assert!(orch.status().tts_active);

    let clears_before = playback.clear_count();
    orch.on_conversation_event(conv_event(AgentEvent::TurnInterrupted {
        turn_id: "t-f2-hint".into(),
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
    assert!(playback.clear_count() > clears_before);
    assert!(
        !orch.status().tts_active,
        "TurnInterrupted must stop active ApprovalPrompt/hint even when paused_turn_speech is None"
    );

    orch.shutdown(Duration::from_millis(50)).await;
}
