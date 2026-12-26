//! Native UI, foreground focus restoration, `BlobStore`, and 30Hz `UiPatchCoalescer`
//! exports registered into `furifuri-native`.

use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use furifuri_core::{
    BlobRecord, BlobStore, BlobStoreError, BlockKind, BlockRole, BlockSnapshot, DraftSnapshot,
    ForegroundContext, IngestResult, LiveSessionState, SessionProjection, StreamEvent,
    UiPatchBatch, UiPatchCoalescer, UiPatchOp, decode_file_uri,
};
use nsh_core::prelude::{JsError, JsObject, Registry, module};

use crate::agent_host;
use crate::bridge_agent::{JsBackgroundTaskSnapshot, JsBlockMeta, JsStateAxesSnapshot};
use crate::bridge_voice::JsSpeechCaptionSnapshot;

fn coalescer() -> Arc<Mutex<UiPatchCoalescer>> {
    agent_host::shared_coalescer()
}

fn blob_store() -> Arc<BlobStore> {
    agent_host::shared_blob_store()
}

fn now_millis(explicit: Option<u64>) -> u64 {
    explicit.unwrap_or_else(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    })
}

pub(crate) fn register(registry: &mut Registry) {
    registry.module::<UiBridge>();
}

/// Platform-neutral foreground application/window context returned to TSX.
#[derive(Debug, Clone, Default, PartialEq, Eq, JsObject)]
pub struct JsForegroundContext {
    pub app_name: String,
    pub window_title: String,
    pub handle_token: String,
    pub bundle_id: Option<String>,
    pub window_id: Option<u32>,
}

impl From<ForegroundContext> for JsForegroundContext {
    fn from(value: ForegroundContext) -> Self {
        Self {
            app_name: value.app_name,
            window_title: value.window_title,
            handle_token: value.handle_token,
            bundle_id: value.bundle_id,
            window_id: value.window_id,
        }
    }
}

/// Content-addressed blob metadata returned after storing binary bytes on disk.
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct JsBlobRecord {
    pub blob_id: String,
    pub path: String,
    pub file_url: String,
    pub mime: String,
    pub byte_len: u64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub deduplicated: bool,
}

impl From<BlobRecord> for JsBlobRecord {
    fn from(value: BlobRecord) -> Self {
        Self {
            blob_id: value.blob_id,
            path: value.path.to_string_lossy().into_owned(),
            file_url: value.file_url,
            mime: value.mime,
            byte_len: value.byte_len,
            width: value.width,
            height: value.height,
            deduplicated: value.deduplicated,
        }
    }
}

/// Result of controlled `file://` URI decoding and `BlobStore` ingestion.
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct JsFileUriStoreResult {
    pub decoded_path: String,
    pub file_name: String,
    pub record: Option<JsBlobRecord>,
    pub byte_len: u64,
    pub too_large: bool,
    pub error: Option<String>,
}

/// A display block inside the authoritative session projection.
///
/// New M1 fields (`role`, `meta`) are `Option` so existing M0 TSX object literals
/// remain 100% type-compatible without modifying `src/**`.
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct JsBlockSnapshot {
    pub block_id: String,
    pub turn_id: String,
    pub kind: String,
    pub content: String,
    pub completed: bool,
    pub last_seq: u64,
    pub role: Option<String>,
    pub meta: Option<JsBlockMeta>,
}

impl From<BlockSnapshot> for JsBlockSnapshot {
    fn from(value: BlockSnapshot) -> Self {
        Self {
            block_id: value.block_id,
            turn_id: value.turn_id,
            kind: value.kind.as_str().to_owned(),
            content: value.content,
            completed: value.completed,
            last_seq: value.last_seq,
            role: Some(value.role.as_str().to_owned()),
            meta: value.meta.map(Into::into),
        }
    }
}

/// Active draft transcript snapshot.
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct JsDraftSnapshot {
    pub turn_id: String,
    pub stable_text: String,
    pub provisional_text: String,
}

impl From<DraftSnapshot> for JsDraftSnapshot {
    fn from(value: DraftSnapshot) -> Self {
        Self {
            turn_id: value.turn_id,
            stable_text: value.stable_text,
            provisional_text: value.provisional_text,
        }
    }
}

/// Authoritative session projection returned by `UiBridge.getSnapshot()`.
///
/// New M1/M2 fields (`conversation_id`, `epoch`, `axes`, `companion_phase`, `speech_caption`)
/// are `Option` so existing M0/M1 TSX projection helpers remain 100% type-compatible, while
/// Rust populates them automatically.
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct JsSessionProjection {
    pub revision: u64,
    pub active_turn_id: Option<String>,
    pub blocks: Vec<JsBlockSnapshot>,
    pub draft: Option<JsDraftSnapshot>,
    pub max_blocks: u64,
    pub total_accepted_events: u64,
    pub dropped_stale_events: u64,
    pub conversation_id: Option<String>,
    pub epoch: Option<u64>,
    pub axes: Option<JsStateAxesSnapshot>,
    pub companion_phase: Option<String>,
    pub speech_caption: Option<JsSpeechCaptionSnapshot>,
    pub background_tasks: Option<Vec<JsBackgroundTaskSnapshot>>,
    pub live_session_state: Option<String>,
}

impl From<SessionProjection> for JsSessionProjection {
    fn from(value: SessionProjection) -> Self {
        Self {
            revision: value.revision,
            active_turn_id: value.active_turn_id,
            blocks: value.blocks.into_iter().map(Into::into).collect(),
            draft: value.draft.map(Into::into),
            max_blocks: value.max_blocks as u64,
            total_accepted_events: value.total_accepted_events,
            dropped_stale_events: value.dropped_stale_events,
            conversation_id: Some(value.conversation_id),
            epoch: Some(value.epoch),
            axes: Some(value.axes.into()),
            companion_phase: Some(value.companion_phase.as_str().to_owned()),
            speech_caption: value.speech_caption.map(Into::into),
            background_tasks: Some(value.background_tasks.into_iter().map(Into::into).collect()),
            live_session_state: Some(value.live_session_state.as_str().to_owned()),
        }
    }
}

/// Input stream event pushed into `UiBridge.ingestEvent()`.
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct JsStreamEvent {
    /// One of `"turn_started"`, `"turn_completed"`, `"turn_interrupted"`,
    /// `"block_started"`, `"block_delta"`, `"block_meta_updated"`, `"block_completed"`,
    /// `"draft_updated"`, `"draft_cleared"`, `"state_axes_updated"`,
    /// `"speech_caption_updated"`, `"speech_caption_cleared"`.
    pub event_type: String,
    pub turn_id: String,
    pub seq: u64,
    pub block_id: Option<String>,
    pub kind: Option<String>,
    pub text: Option<String>,
    pub provisional_text: Option<String>,
    pub role: Option<String>,
    pub meta: Option<JsBlockMeta>,
    pub axes: Option<JsStateAxesSnapshot>,
    pub speech_caption: Option<JsSpeechCaptionSnapshot>,
    pub background_task: Option<JsBackgroundTaskSnapshot>,
    pub live_session_state: Option<String>,
}

impl JsStreamEvent {
    pub(crate) fn into_core(self) -> Result<StreamEvent, JsError> {
        match self.event_type.as_str() {
            "turn_started" => Ok(StreamEvent::TurnStarted {
                turn_id: self.turn_id,
                seq: self.seq,
            }),
            "turn_completed" => Ok(StreamEvent::TurnCompleted {
                turn_id: self.turn_id,
                seq: self.seq,
            }),
            "turn_interrupted" => Ok(StreamEvent::TurnInterrupted {
                turn_id: self.turn_id,
                seq: self.seq,
            }),
            "block_started" => {
                let block_id = self
                    .block_id
                    .ok_or_else(|| JsError::Type("block_started requires blockId".into()))?;
                let kind = match self.kind.as_deref() {
                    Some(raw) => BlockKind::parse(raw)
                        .ok_or_else(|| JsError::Type(format!("unknown block kind `{raw}`")))?,
                    None => BlockKind::Markdown,
                };
                if self.role.is_some() || self.meta.is_some() {
                    let role = match self.role.as_deref() {
                        Some(raw) => BlockRole::parse(raw)
                            .ok_or_else(|| JsError::Type(format!("unknown block role `{raw}`")))?,
                        None => BlockRole::Assistant,
                    };
                    let meta = match self.meta {
                        Some(m) => Some(m.into_core()?),
                        None => None,
                    };
                    Ok(StreamEvent::RichBlockStarted {
                        turn_id: self.turn_id,
                        seq: self.seq,
                        block_id,
                        role,
                        kind,
                        initial_text: self.text.unwrap_or_default(),
                        meta,
                    })
                } else {
                    Ok(StreamEvent::BlockStarted {
                        turn_id: self.turn_id,
                        seq: self.seq,
                        block_id,
                        kind,
                        initial_text: self.text.unwrap_or_default(),
                    })
                }
            }
            "block_delta" => {
                let block_id = self
                    .block_id
                    .ok_or_else(|| JsError::Type("block_delta requires blockId".into()))?;
                Ok(StreamEvent::BlockDelta {
                    turn_id: self.turn_id,
                    seq: self.seq,
                    block_id,
                    delta: self.text.unwrap_or_default(),
                })
            }
            "block_meta_updated" => {
                let block_id = self
                    .block_id
                    .ok_or_else(|| JsError::Type("block_meta_updated requires blockId".into()))?;
                let meta = self
                    .meta
                    .ok_or_else(|| JsError::Type("block_meta_updated requires meta".into()))?
                    .into_core()?;
                Ok(StreamEvent::BlockMetaUpdated {
                    turn_id: self.turn_id,
                    seq: self.seq,
                    block_id,
                    meta,
                })
            }
            "block_completed" => {
                let block_id = self
                    .block_id
                    .ok_or_else(|| JsError::Type("block_completed requires blockId".into()))?;
                Ok(StreamEvent::BlockCompleted {
                    turn_id: self.turn_id,
                    seq: self.seq,
                    block_id,
                })
            }
            "draft_updated" => Ok(StreamEvent::DraftUpdated {
                turn_id: self.turn_id,
                seq: self.seq,
                stable_text: self.text.unwrap_or_default(),
                provisional_text: self.provisional_text.unwrap_or_default(),
            }),
            "draft_cleared" => Ok(StreamEvent::DraftCleared {
                turn_id: self.turn_id,
                seq: self.seq,
            }),
            "state_axes_updated" => {
                let axes = self
                    .axes
                    .ok_or_else(|| JsError::Type("state_axes_updated requires axes".into()))?
                    .into_core()?;
                Ok(StreamEvent::StateAxesUpdated {
                    turn_id: self.turn_id,
                    seq: self.seq,
                    axes,
                })
            }
            "speech_caption_updated" => {
                let caption = self
                    .speech_caption
                    .ok_or_else(|| {
                        JsError::Type("speech_caption_updated requires speechCaption".into())
                    })?
                    .try_into()?;
                Ok(StreamEvent::SpeechCaptionUpdated {
                    turn_id: self.turn_id,
                    seq: self.seq,
                    caption,
                })
            }
            "speech_caption_cleared" => Ok(StreamEvent::SpeechCaptionCleared {
                turn_id: self.turn_id,
                seq: self.seq,
            }),
            "background_task_updated" => {
                let task = self
                    .background_task
                    .ok_or_else(|| {
                        JsError::Type("background_task_updated requires backgroundTask".into())
                    })?
                    .try_into()?;
                Ok(StreamEvent::BackgroundTaskUpdated {
                    turn_id: self.turn_id,
                    seq: self.seq,
                    task,
                })
            }
            "live_session_state_updated" => {
                let raw = self.live_session_state.ok_or_else(|| {
                    JsError::Type(
                        "live_session_state_updated requires liveSessionState".into(),
                    )
                })?;
                let state = LiveSessionState::parse(raw.trim()).ok_or_else(|| {
                    JsError::Type(format!("unknown liveSessionState `{raw}`"))
                })?;
                Ok(StreamEvent::LiveSessionStateUpdated {
                    turn_id: self.turn_id,
                    seq: self.seq,
                    state,
                })
            }
            other => Err(JsError::Type(format!("unknown stream eventType `{other}`"))),
        }
    }
}

/// Result of `UiBridge.ingestEvent()`.
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct JsIngestResult {
    pub accepted: bool,
    pub revision: Option<u64>,
    pub dropped_reason: Option<String>,
}

/// A single coalesced patch operation inside [`JsUiPatchBatch`].
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct JsUiPatchOp {
    pub op: String,
    pub turn_id: String,
    pub block_id: Option<String>,
    pub kind: Option<String>,
    pub text: Option<String>,
    pub provisional_text: Option<String>,
    pub last_seq: Option<u64>,
    pub role: Option<String>,
    pub meta: Option<JsBlockMeta>,
    pub axes: Option<JsStateAxesSnapshot>,
    pub companion_phase: Option<String>,
    pub speech_caption: Option<JsSpeechCaptionSnapshot>,
    pub background_task: Option<JsBackgroundTaskSnapshot>,
    pub live_session_state: Option<String>,
}

impl From<UiPatchOp> for JsUiPatchOp {
    fn from(value: UiPatchOp) -> Self {
        match value {
            UiPatchOp::TurnStarted { turn_id } => Self {
                op: "turn_started".into(),
                turn_id,
                block_id: None,
                kind: None,
                text: None,
                provisional_text: None,
                last_seq: None,
                role: None,
                meta: None,
                axes: None,
                companion_phase: None,
                speech_caption: None,
                background_task: None,
                live_session_state: None,
            },
            UiPatchOp::TurnCompleted { turn_id, last_seq } => Self {
                op: "turn_completed".into(),
                turn_id,
                block_id: None,
                kind: None,
                text: None,
                provisional_text: None,
                last_seq: Some(last_seq),
                role: None,
                meta: None,
                axes: None,
                companion_phase: None,
                speech_caption: None,
                background_task: None,
                live_session_state: None,
            },
            UiPatchOp::TurnInterrupted { turn_id, last_seq } => Self {
                op: "turn_interrupted".into(),
                turn_id,
                block_id: None,
                kind: None,
                text: None,
                provisional_text: None,
                last_seq: Some(last_seq),
                role: None,
                meta: None,
                axes: None,
                companion_phase: None,
                speech_caption: None,
                background_task: None,
                live_session_state: None,
            },
            UiPatchOp::BlockStarted {
                turn_id,
                block_id,
                role,
                kind,
                initial_text,
                meta,
                last_seq,
            } => Self {
                op: "block_started".into(),
                turn_id,
                block_id: Some(block_id),
                kind: Some(kind.as_str().to_owned()),
                text: Some(initial_text),
                provisional_text: None,
                last_seq: Some(last_seq),
                role: Some(role.as_str().to_owned()),
                meta: meta.map(Into::into),
                axes: None,
                companion_phase: None,
                speech_caption: None,
                background_task: None,
                live_session_state: None,
            },
            UiPatchOp::BlockDelta {
                turn_id,
                block_id,
                delta,
                last_seq,
            } => Self {
                op: "block_delta".into(),
                turn_id,
                block_id: Some(block_id),
                kind: None,
                text: Some(delta),
                provisional_text: None,
                last_seq: Some(last_seq),
                role: None,
                meta: None,
                axes: None,
                companion_phase: None,
                speech_caption: None,
                background_task: None,
                live_session_state: None,
            },
            UiPatchOp::BlockMetaUpdated {
                turn_id,
                block_id,
                meta,
                last_seq,
            } => Self {
                op: "block_meta_updated".into(),
                turn_id,
                block_id: Some(block_id),
                kind: None,
                text: None,
                provisional_text: None,
                last_seq: Some(last_seq),
                role: None,
                meta: Some(meta.into()),
                axes: None,
                companion_phase: None,
                speech_caption: None,
                background_task: None,
                live_session_state: None,
            },
            UiPatchOp::BlockCompleted {
                turn_id,
                block_id,
                last_seq,
            } => Self {
                op: "block_completed".into(),
                turn_id,
                block_id: Some(block_id),
                kind: None,
                text: None,
                provisional_text: None,
                last_seq: Some(last_seq),
                role: None,
                meta: None,
                axes: None,
                companion_phase: None,
                speech_caption: None,
                background_task: None,
                live_session_state: None,
            },
            UiPatchOp::DraftUpdated {
                turn_id,
                stable_text,
                provisional_text,
            } => Self {
                op: "draft_updated".into(),
                turn_id,
                block_id: None,
                kind: None,
                text: Some(stable_text),
                provisional_text: Some(provisional_text),
                last_seq: None,
                role: None,
                meta: None,
                axes: None,
                companion_phase: None,
                speech_caption: None,
                background_task: None,
                live_session_state: None,
            },
            UiPatchOp::DraftCleared { turn_id } => Self {
                op: "draft_cleared".into(),
                turn_id,
                block_id: None,
                kind: None,
                text: None,
                provisional_text: None,
                last_seq: None,
                role: None,
                meta: None,
                axes: None,
                companion_phase: None,
                speech_caption: None,
                background_task: None,
                live_session_state: None,
            },
            UiPatchOp::StateAxesUpdated {
                axes,
                companion_phase,
                last_seq,
            } => Self {
                op: "state_axes_updated".into(),
                turn_id: String::new(),
                block_id: None,
                kind: None,
                text: None,
                provisional_text: None,
                last_seq: Some(last_seq),
                role: None,
                meta: None,
                axes: Some(axes.into()),
                companion_phase: Some(companion_phase.as_str().to_owned()),
                speech_caption: None,
                background_task: None,
                live_session_state: None,
            },
            UiPatchOp::SpeechCaptionUpdated { caption, last_seq } => Self {
                op: "speech_caption_updated".into(),
                turn_id: caption.turn_id.clone(),
                block_id: None,
                kind: None,
                text: None,
                provisional_text: None,
                last_seq: Some(last_seq),
                role: None,
                meta: None,
                axes: None,
                companion_phase: None,
                speech_caption: Some(caption.into()),
                background_task: None,
                live_session_state: None,
            },
            UiPatchOp::SpeechCaptionCleared { turn_id, last_seq } => Self {
                op: "speech_caption_cleared".into(),
                turn_id,
                block_id: None,
                kind: None,
                text: None,
                provisional_text: None,
                last_seq: Some(last_seq),
                role: None,
                meta: None,
                axes: None,
                companion_phase: None,
                speech_caption: None,
                background_task: None,
                live_session_state: None,
            },
            UiPatchOp::BackgroundTaskUpdated { task, last_seq } => Self {
                op: "background_task_updated".into(),
                turn_id: task.task_id.clone(),
                block_id: None,
                kind: None,
                text: None,
                provisional_text: None,
                last_seq: Some(last_seq),
                role: None,
                meta: None,
                axes: None,
                companion_phase: None,
                speech_caption: None,
                background_task: Some(task.into()),
                live_session_state: None,
            },
            UiPatchOp::LiveSessionStateUpdated { state, last_seq } => Self {
                op: "live_session_state_updated".into(),
                turn_id: String::new(),
                block_id: None,
                kind: None,
                text: None,
                provisional_text: None,
                last_seq: Some(last_seq),
                role: None,
                meta: None,
                axes: None,
                companion_phase: None,
                speech_caption: None,
                background_task: None,
                live_session_state: Some(state.as_str().to_owned()),
            },
        }
    }
}

/// Coalesced UI patch batch emitted every 16–33ms.
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct JsUiPatchBatch {
    pub base_revision: u64,
    pub target_revision: u64,
    pub window_ms: u64,
    pub max_blocks: u64,
    pub emitted_at_ms: u64,
    pub coalesced_delta_count: u64,
    pub dropped_stale_count: u64,
    pub total_dropped_stale_events: u64,
    pub ops: Vec<JsUiPatchOp>,
    pub conversation_id: Option<String>,
    pub epoch: Option<u64>,
}

impl From<UiPatchBatch> for JsUiPatchBatch {
    fn from(value: UiPatchBatch) -> Self {
        Self {
            base_revision: value.base_revision,
            target_revision: value.target_revision,
            window_ms: value.window_ms,
            max_blocks: value.max_blocks as u64,
            emitted_at_ms: value.emitted_at_ms,
            coalesced_delta_count: value.coalesced_delta_count,
            dropped_stale_count: value.dropped_stale_count,
            total_dropped_stale_events: value.total_dropped_stale_events,
            ops: value.ops.into_iter().map(Into::into).collect(),
            conversation_id: Some(value.conversation_id),
            epoch: Some(value.epoch),
        }
    }
}

/// Captures lightweight OS app-level foreground metadata (`app_name` + `bundle_id` ONLY,
/// intentionally omitting `window_title` and skipping window-list/AX IPC) for cache-friendly
/// `<active_window>` wire projection.
pub(crate) fn capture_active_window_app_metadata() -> Option<ForegroundContext> {
    platform_foreground::capture_active_app_metadata()
}

/// Native bridge exposing UI projection coalescing, local blob storage, and
/// foreground focus capture/restoration to TSX.
#[module]
pub(crate) struct UiBridge;

#[module]
impl UiBridge {
    /// Captures the currently active foreground application/window context without
    /// requiring macOS Accessibility permissions.
    pub(crate) fn capture_foreground_context() -> JsForegroundContext {
        platform_foreground::capture_foreground_context().into()
    }

    /// Best-effort restoration of foreground focus to the app/window identified by `token`.
    pub(crate) fn restore_foreground(token: String) -> bool {
        platform_foreground::restore_foreground(&token)
    }

    /// Returns `true` when `token` belongs to the current Furifuri process.
    pub(crate) fn is_current_process_token(token: String) -> bool {
        platform_foreground::is_current_process_token(&token)
    }

    /// Sets the `UiPatchCoalescer` window (clamped to 16–33ms) and returns the effective window.
    pub(crate) fn configure_coalescer(window_ms: u64) -> u64 {
        let c = coalescer();
        let mut guard = c.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.set_window_ms(window_ms)
    }

    /// Resets the authoritative session projection and returns the fresh empty snapshot.
    pub(crate) fn reset_session() -> JsSessionProjection {
        let c = coalescer();
        let mut guard = c.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.reset();
        guard.get_snapshot().into()
    }

    /// Returns the full authoritative `SessionProjection` for cold-start or window reopen sync.
    pub(crate) fn get_snapshot() -> JsSessionProjection {
        let c = coalescer();
        let guard = c.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.get_snapshot().into()
    }

    /// Ingests a control-plane stream event into the Rust `UiPatchCoalescer`.
    pub(crate) fn ingest_event(
        event: JsStreamEvent,
        now_ms: Option<u64>,
    ) -> Result<JsIngestResult, JsError> {
        let core_event = event.into_core()?;
        let c = coalescer();
        let mut guard = c.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let result = match guard.ingest(core_event, now_millis(now_ms)) {
            IngestResult::Accepted { revision } => JsIngestResult {
                accepted: true,
                revision: Some(revision),
                dropped_reason: None,
            },
            IngestResult::DroppedStale { reason } => JsIngestResult {
                accepted: false,
                revision: None,
                dropped_reason: Some(reason.as_str().to_owned()),
            },
        };
        Ok(result)
    }

    /// Flushes a coalesced `UiPatchBatch` if the 16–33ms window has elapsed.
    pub(crate) fn flush_if_due(now_ms: Option<u64>) -> Option<JsUiPatchBatch> {
        let c = coalescer();
        let mut guard = c.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.flush_if_due(now_millis(now_ms)).map(Into::into)
    }

    /// Immediately flushes any pending coalesced operations into a `UiPatchBatch`.
    pub(crate) fn flush_patches(now_ms: Option<u64>) -> Option<JsUiPatchBatch> {
        let c = coalescer();
        let mut guard = c.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.flush(now_millis(now_ms)).map(Into::into)
    }

    /// Persists binary bytes (e.g. pasted/dropped image) to local content-addressed `BlobStore`.
    pub(crate) fn store_blob(bytes: Vec<u8>, mime: String) -> Result<JsBlobRecord, JsError> {
        blob_store()
            .put(&bytes, &mime)
            .map(Into::into)
            .map_err(|err| JsError::Error(err.to_string()))
    }

    /// Decodes a `file://` URI (handling UTF-8 percent-encoding, Windows drive letters and UNC paths),
    /// validates it is a regular file within `DEFAULT_MAX_BLOB_BYTES`, and persists it to `BlobStore`.
    pub(crate) fn store_blob_from_file_uri(
        uri: String,
        mime_hint: Option<String>,
    ) -> JsFileUriStoreResult {
        let path = match decode_file_uri(&uri) {
            Ok(path) => path,
            Err(err) => {
                return JsFileUriStoreResult {
                    decoded_path: String::new(),
                    file_name: uri,
                    record: None,
                    byte_len: 0,
                    too_large: false,
                    error: Some(err.to_string()),
                };
            }
        };

        let decoded_path = path.to_string_lossy().into_owned();
        let file_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&decoded_path)
            .to_owned();

        match blob_store().put_from_path(&path, mime_hint.as_deref()) {
            Ok(record) => JsFileUriStoreResult {
                decoded_path,
                file_name,
                byte_len: record.byte_len,
                record: Some(record.into()),
                too_large: false,
                error: None,
            },
            Err(BlobStoreError::TooLarge { size, limit }) => JsFileUriStoreResult {
                decoded_path,
                file_name,
                record: None,
                byte_len: size as u64,
                too_large: true,
                error: Some(format!(
                    "file exceeds BlobStore limit ({size} bytes > {limit} bytes)"
                )),
            },
            Err(err) => JsFileUriStoreResult {
                decoded_path,
                file_name,
                record: None,
                byte_len: 0,
                too_large: false,
                error: Some(err.to_string()),
            },
        }
    }

    /// Looks up cached metadata for a stored `blobId`.
    pub(crate) fn get_blob_meta(blob_id: String) -> Option<JsBlobRecord> {
        blob_store().get(&blob_id).map(Into::into)
    }

    /// Removes a stored blob by `blobId`.
    pub(crate) fn remove_blob(blob_id: String) -> Result<bool, JsError> {
        blob_store()
            .remove(&blob_id)
            .map_err(|err| JsError::Error(err.to_string()))
    }
}

#[cfg(target_os = "macos")]
mod platform_foreground {
    use std::ffi::{CStr, c_char, c_int, c_ulong, c_void};
    use std::mem::transmute;

    use furifuri_core::{ForegroundContext, ForegroundToken};

    type ObjcId = *mut c_void;
    type ObjcSel = *mut c_void;
    type CFTypeRef = *const c_void;
    type CFTypeID = c_ulong;
    type CFArrayRef = *const c_void;
    type CFDictionaryRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFNumberRef = *const c_void;

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const K_CF_NUMBER_SINT32_TYPE: isize = 3;
    const K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY: u32 = 1 << 0;
    const K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: u32 = 1 << 4;
    const NS_APPLICATION_ACTIVATE_IGNORING_OTHER_APPS: usize = 1 << 1;

    #[link(name = "objc")]
    unsafe extern "C" {
        fn objc_getClass(name: *const c_char) -> ObjcId;
        fn sel_registerName(name: *const c_char) -> ObjcSel;
        fn objc_msgSend();
        fn objc_autoreleasePoolPush() -> *mut c_void;
        fn objc_autoreleasePoolPop(pool: *mut c_void);
    }

    struct AutoreleasePoolGuard(*mut c_void);

    impl AutoreleasePoolGuard {
        fn new() -> Self {
            Self(unsafe { objc_autoreleasePoolPush() })
        }
    }

    impl Drop for AutoreleasePoolGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { objc_autoreleasePoolPop(self.0) };
            }
        }
    }

    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {}

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> CFArrayRef;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(cf: CFTypeRef);
        fn CFGetTypeID(cf: CFTypeRef) -> CFTypeID;
        fn CFStringGetTypeID() -> CFTypeID;
        fn CFNumberGetTypeID() -> CFTypeID;
        fn CFArrayGetCount(the_array: CFArrayRef) -> isize;
        fn CFArrayGetValueAtIndex(the_array: CFArrayRef, idx: isize) -> *const c_void;
        fn CFDictionaryGetValue(the_dict: CFDictionaryRef, key: *const c_void) -> *const c_void;
        fn CFStringCreateWithCString(
            alloc: CFTypeRef,
            c_str: *const c_char,
            encoding: u32,
        ) -> CFStringRef;
        fn CFStringGetCStringPtr(the_string: CFStringRef, encoding: u32) -> *const c_char;
        fn CFStringGetLength(the_string: CFStringRef) -> isize;
        fn CFStringGetMaximumSizeForEncoding(length: isize, encoding: u32) -> isize;
        fn CFStringGetCString(
            the_string: CFStringRef,
            buffer: *mut c_char,
            buffer_size: isize,
            encoding: u32,
        ) -> u8;
        fn CFNumberGetValue(
            number: CFNumberRef,
            the_type: isize,
            value_ptr: *mut c_void,
        ) -> u8;
    }

    fn msg_send_id(receiver: ObjcId, sel: ObjcSel) -> ObjcId {
        let f: unsafe extern "C" fn(ObjcId, ObjcSel) -> ObjcId =
            unsafe { transmute(objc_msgSend as *const c_void) };
        unsafe { f(receiver, sel) }
    }

    fn msg_send_id_i32(receiver: ObjcId, sel: ObjcSel, arg: c_int) -> ObjcId {
        let f: unsafe extern "C" fn(ObjcId, ObjcSel, c_int) -> ObjcId =
            unsafe { transmute(objc_msgSend as *const c_void) };
        unsafe { f(receiver, sel, arg) }
    }

    fn msg_send_i32(receiver: ObjcId, sel: ObjcSel) -> c_int {
        let f: unsafe extern "C" fn(ObjcId, ObjcSel) -> c_int =
            unsafe { transmute(objc_msgSend as *const c_void) };
        unsafe { f(receiver, sel) }
    }

    fn msg_send_cstr(receiver: ObjcId, sel: ObjcSel) -> *const c_char {
        let f: unsafe extern "C" fn(ObjcId, ObjcSel) -> *const c_char =
            unsafe { transmute(objc_msgSend as *const c_void) };
        unsafe { f(receiver, sel) }
    }

    fn msg_send_bool_usize(receiver: ObjcId, sel: ObjcSel, arg: usize) -> bool {
        let f: unsafe extern "C" fn(ObjcId, ObjcSel, usize) -> u8 =
            unsafe { transmute(objc_msgSend as *const c_void) };
        unsafe { f(receiver, sel, arg) != 0 }
    }

    fn nsstring_to_rust(ns_str: ObjcId) -> String {
        if ns_str.is_null() {
            return String::new();
        }
        let sel_utf8 = unsafe { sel_registerName(c"UTF8String".as_ptr()) };
        let ptr = msg_send_cstr(ns_str, sel_utf8);
        if ptr.is_null() {
            return String::new();
        }
        unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned()
    }

    pub(super) fn cfstring_to_rust(cf_str: CFStringRef) -> String {
        if cf_str.is_null() || unsafe { CFGetTypeID(cf_str) != CFStringGetTypeID() } {
            return String::new();
        }
        let fast = unsafe { CFStringGetCStringPtr(cf_str, K_CF_STRING_ENCODING_UTF8) };
        if !fast.is_null() {
            return unsafe { CStr::from_ptr(fast) }
                .to_string_lossy()
                .into_owned();
        }
        let len = unsafe { CFStringGetLength(cf_str) };
        let max_size = unsafe { CFStringGetMaximumSizeForEncoding(len, K_CF_STRING_ENCODING_UTF8) } + 1;
        if max_size <= 1 {
            return String::new();
        }
        let mut buf = vec![0u8; max_size as usize];
        let ok = unsafe {
            CFStringGetCString(
                cf_str,
                buf.as_mut_ptr() as *mut c_char,
                max_size,
                K_CF_STRING_ENCODING_UTF8,
            )
        };
        if ok == 0 {
            return String::new();
        }
        let nul_pos = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        String::from_utf8_lossy(&buf[..nul_pos]).into_owned()
    }

    pub(super) fn cf_number_i32(raw: CFTypeRef) -> Option<i32> {
        if raw.is_null() || unsafe { CFGetTypeID(raw) != CFNumberGetTypeID() } {
            return None;
        }
        let mut value: i32 = 0;
        let ok = unsafe {
            CFNumberGetValue(
                raw as CFNumberRef,
                K_CF_NUMBER_SINT32_TYPE,
                (&mut value as *mut i32).cast::<c_void>(),
            )
        };
        (ok != 0).then_some(value)
    }

    fn cf_dict_i32(dict: CFDictionaryRef, key: CFStringRef) -> Option<i32> {
        let raw = unsafe { CFDictionaryGetValue(dict, key) };
        cf_number_i32(raw)
    }

    /// Best-effort lookup of the frontmost standard window's title for `target_pid`.
    /// Never requests Accessibility or Screen Recording permissions; macOS simply omits
    /// `kCGWindowName` when Screen Recording is not granted.
    fn lookup_window_title_for_pid(target_pid: i32) -> String {
        let list = unsafe {
            CGWindowListCopyWindowInfo(
                K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS,
                0,
            )
        };
        if list.is_null() {
            return String::new();
        }

        let key_pid = unsafe {
            CFStringCreateWithCString(
                std::ptr::null(),
                c"kCGWindowOwnerPID".as_ptr(),
                K_CF_STRING_ENCODING_UTF8,
            )
        };
        let key_layer = unsafe {
            CFStringCreateWithCString(
                std::ptr::null(),
                c"kCGWindowLayer".as_ptr(),
                K_CF_STRING_ENCODING_UTF8,
            )
        };
        let key_name = unsafe {
            CFStringCreateWithCString(
                std::ptr::null(),
                c"kCGWindowName".as_ptr(),
                K_CF_STRING_ENCODING_UTF8,
            )
        };

        let mut title = String::new();
        if !key_pid.is_null() && !key_layer.is_null() && !key_name.is_null() {
            let count = unsafe { CFArrayGetCount(list) };
            for i in 0..count {
                let dict = unsafe { CFArrayGetValueAtIndex(list, i) } as CFDictionaryRef;
                if dict.is_null() {
                    continue;
                }
                if cf_dict_i32(dict, key_pid) != Some(target_pid) {
                    continue;
                }
                if cf_dict_i32(dict, key_layer) != Some(0) {
                    continue;
                }
                let name_ref = unsafe { CFDictionaryGetValue(dict, key_name) } as CFStringRef;
                let candidate = cfstring_to_rust(name_ref);
                if !candidate.is_empty() {
                    title = candidate;
                    break;
                }
            }
        }

        unsafe {
            if !key_name.is_null() {
                CFRelease(key_name);
            }
            if !key_layer.is_null() {
                CFRelease(key_layer);
            }
            if !key_pid.is_null() {
                CFRelease(key_pid);
            }
            CFRelease(list);
        }

        title
    }

    pub fn capture_foreground_context() -> ForegroundContext {
        let _pool = AutoreleasePoolGuard::new();
        let workspace_cls = unsafe { objc_getClass(c"NSWorkspace".as_ptr()) };
        if workspace_cls.is_null() {
            return ForegroundContext::default();
        }

        let sel_shared = unsafe { sel_registerName(c"sharedWorkspace".as_ptr()) };
        let workspace = msg_send_id(workspace_cls, sel_shared);
        if workspace.is_null() {
            return ForegroundContext::default();
        }

        let sel_frontmost = unsafe { sel_registerName(c"frontmostApplication".as_ptr()) };
        let app = msg_send_id(workspace, sel_frontmost);
        if app.is_null() {
            return ForegroundContext::default();
        }

        let sel_name = unsafe { sel_registerName(c"localizedName".as_ptr()) };
        let sel_bundle = unsafe { sel_registerName(c"bundleIdentifier".as_ptr()) };
        let sel_pid = unsafe { sel_registerName(c"processIdentifier".as_ptr()) };

        let app_name = nsstring_to_rust(msg_send_id(app, sel_name));
        let bundle_id = nsstring_to_rust(msg_send_id(app, sel_bundle));
        let pid = msg_send_i32(app, sel_pid);
        let handle_token = if pid > 0 {
            ForegroundToken::MacOsPid(pid).encode()
        } else {
            String::new()
        };
        let window_title = if pid > 0 {
            lookup_window_title_for_pid(pid)
        } else {
            String::new()
        };

        let mut ctx = ForegroundContext::new(app_name, window_title, handle_token);
        ctx.bundle_id = (!bundle_id.is_empty()).then_some(bundle_id);
        ctx
    }

    pub fn capture_active_app_metadata() -> Option<ForegroundContext> {
        let _pool = AutoreleasePoolGuard::new();
        let workspace_cls = unsafe { objc_getClass(c"NSWorkspace".as_ptr()) };
        if workspace_cls.is_null() {
            return None;
        }
        let sel_shared = unsafe { sel_registerName(c"sharedWorkspace".as_ptr()) };
        let workspace = msg_send_id(workspace_cls, sel_shared);
        if workspace.is_null() {
            return None;
        }
        let sel_frontmost = unsafe { sel_registerName(c"frontmostApplication".as_ptr()) };
        let app = msg_send_id(workspace, sel_frontmost);
        if app.is_null() {
            return None;
        }
        let sel_name = unsafe { sel_registerName(c"localizedName".as_ptr()) };
        let sel_bundle = unsafe { sel_registerName(c"bundleIdentifier".as_ptr()) };
        let app_name = nsstring_to_rust(msg_send_id(app, sel_name));
        let bundle_id = nsstring_to_rust(msg_send_id(app, sel_bundle));
        if app_name.trim().is_empty() && bundle_id.trim().is_empty() {
            return None;
        }
        let mut ctx = ForegroundContext::new(app_name, String::new(), String::new());
        ctx.bundle_id = (!bundle_id.trim().is_empty()).then_some(bundle_id);
        Some(ctx)
    }

    pub fn restore_foreground(token: &str) -> bool {
        let Some(ForegroundToken::MacOsPid(pid)) = ForegroundToken::parse(token) else {
            return false;
        };
        let _pool = AutoreleasePoolGuard::new();
        let cls = unsafe { objc_getClass(c"NSRunningApplication".as_ptr()) };
        if cls.is_null() {
            return false;
        }
        let sel_find =
            unsafe { sel_registerName(c"runningApplicationWithProcessIdentifier:".as_ptr()) };
        let app = msg_send_id_i32(cls, sel_find, pid);
        if app.is_null() {
            return false;
        }
        let sel_activate = unsafe { sel_registerName(c"activateWithOptions:".as_ptr()) };
        msg_send_bool_usize(app, sel_activate, NS_APPLICATION_ACTIVATE_IGNORING_OTHER_APPS)
    }

    pub fn is_current_process_token(token: &str) -> bool {
        matches!(
            ForegroundToken::parse(token),
            Some(ForegroundToken::MacOsPid(pid)) if pid > 0 && pid as u32 == std::process::id()
        )
    }
}

#[cfg(target_os = "windows")]
mod platform_foreground {
    use std::ffi::c_void;
    use std::path::Path;

    use furifuri_core::{ForegroundContext, ForegroundToken};

    type Hwnd = *mut c_void;
    type Handle = *mut c_void;

    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const SW_RESTORE: i32 = 9;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetForegroundWindow() -> Hwnd;
        fn GetWindowTextLengthW(h_wnd: Hwnd) -> i32;
        fn GetWindowTextW(h_wnd: Hwnd, lp_string: *mut u16, n_max_count: i32) -> i32;
        fn GetWindowThreadProcessId(h_wnd: Hwnd, lpdw_process_id: *mut u32) -> u32;
        fn IsWindow(h_wnd: Hwnd) -> i32;
        fn IsIconic(h_wnd: Hwnd) -> i32;
        fn ShowWindow(h_wnd: Hwnd, n_cmd_show: i32) -> i32;
        fn SetForegroundWindow(h_wnd: Hwnd) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(
            dw_desired_access: u32,
            b_inherit_handle: i32,
            dw_process_id: u32,
        ) -> Handle;
        fn QueryFullProcessImageNameW(
            h_process: Handle,
            dw_flags: u32,
            lp_exe_name: *mut u16,
            lpdw_size: *mut u32,
        ) -> i32;
        fn CloseHandle(h_object: Handle) -> i32;
    }

    struct ProcessHandle(Handle);

    impl Drop for ProcessHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    const MAX_WIN32_WINDOW_TITLE_UTF16: usize = 1024;

    fn read_window_title(hwnd: Hwnd) -> String {
        let len = unsafe { GetWindowTextLengthW(hwnd) };
        if len <= 0 {
            return String::new();
        }
        let capped = (len as usize).min(MAX_WIN32_WINDOW_TITLE_UTF16);
        let mut buf = vec![0u16; capped + 1];
        let copied = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
        if copied <= 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..copied as usize])
    }

    fn read_process_name(hwnd: Hwnd) -> String {
        let mut pid: u32 = 0;
        unsafe {
            GetWindowThreadProcessId(hwnd, &mut pid);
        }
        if pid == 0 {
            return String::new();
        }
        let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if raw.is_null() {
            return String::new();
        }
        let handle = ProcessHandle(raw);
        let mut buf = vec![0u16; 1024];
        let mut size = buf.len() as u32;
        let ok = unsafe { QueryFullProcessImageNameW(handle.0, 0, buf.as_mut_ptr(), &mut size) };
        if ok == 0 || size == 0 {
            return String::new();
        }
        let full_path = String::from_utf16_lossy(&buf[..size as usize]);
        Path::new(&full_path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&full_path)
            .to_owned()
    }

    pub fn capture_foreground_context() -> ForegroundContext {
        let hwnd = unsafe { GetForegroundWindow() };
        if hwnd.is_null() {
            return ForegroundContext::default();
        }
        let window_title = read_window_title(hwnd);
        let app_name = read_process_name(hwnd);
        let handle_token = ForegroundToken::Win32Hwnd(hwnd as usize).encode();
        ForegroundContext::new(app_name, window_title, handle_token)
    }

    pub fn capture_active_app_metadata() -> Option<ForegroundContext> {
        let hwnd = unsafe { GetForegroundWindow() };
        if hwnd.is_null() {
            return None;
        }
        let app_name = read_process_name(hwnd);
        if app_name.trim().is_empty() {
            return None;
        }
        Some(ForegroundContext::new(app_name, String::new(), String::new()))
    }

    pub fn restore_foreground(token: &str) -> bool {
        let Some(ForegroundToken::Win32Hwnd(raw_hwnd)) = ForegroundToken::parse(token) else {
            return false;
        };
        let hwnd = raw_hwnd as Hwnd;
        if hwnd.is_null() || unsafe { IsWindow(hwnd) } == 0 {
            return false;
        }
        if unsafe { IsIconic(hwnd) } != 0 {
            unsafe {
                ShowWindow(hwnd, SW_RESTORE);
            }
        }
        unsafe { SetForegroundWindow(hwnd) != 0 }
    }

    pub fn is_current_process_token(token: &str) -> bool {
        let Some(ForegroundToken::Win32Hwnd(raw_hwnd)) = ForegroundToken::parse(token) else {
            return false;
        };
        let hwnd = raw_hwnd as Hwnd;
        if hwnd.is_null() || unsafe { IsWindow(hwnd) } == 0 {
            return false;
        }
        let mut pid: u32 = 0;
        unsafe {
            GetWindowThreadProcessId(hwnd, &mut pid);
        }
        pid != 0 && pid == std::process::id()
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod platform_foreground {
    use furifuri_core::ForegroundContext;

    pub fn capture_foreground_context() -> ForegroundContext {
        ForegroundContext::default()
    }

    pub fn capture_active_app_metadata() -> Option<ForegroundContext> {
        None
    }

    pub fn restore_foreground(_token: &str) -> bool {
        false
    }

    pub fn is_current_process_token(_token: &str) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridge_coalescer_and_blob_store_roundtrip() {
        let _lock = crate::agent_host::test_bridge_lock();
        let _ = UiBridge::reset_session();
        assert_eq!(UiBridge::configure_coalescer(25), 25);

        let started = UiBridge::ingest_event(
            JsStreamEvent {
                event_type: "turn_started".into(),
                turn_id: "turn-bridge".into(),
                seq: 1,
                block_id: None,
                kind: None,
                text: None,
                provisional_text: None,
                role: None,
                meta: None,
                axes: None,
                speech_caption: None,
                background_task: None,
                live_session_state: None,
            },
            Some(100),
        )
        .unwrap();
        assert!(started.accepted);
        assert_eq!(started.revision, Some(1));

        let _ = UiBridge::ingest_event(
            JsStreamEvent {
                event_type: "block_started".into(),
                turn_id: "turn-bridge".into(),
                seq: 2,
                block_id: Some("b1".into()),
                kind: Some("markdown".into()),
                text: Some("Hi ".into()),
                provisional_text: None,
                role: None,
                meta: None,
                axes: None,
                speech_caption: None,
                background_task: None,
                live_session_state: None,
            },
            Some(105),
        )
        .unwrap();

        let _ = UiBridge::ingest_event(
            JsStreamEvent {
                event_type: "block_delta".into(),
                turn_id: "turn-bridge".into(),
                seq: 3,
                block_id: Some("b1".into()),
                kind: None,
                text: Some("Furifuri".into()),
                provisional_text: None,
                role: None,
                meta: None,
                axes: None,
                speech_caption: None,
                background_task: None,
                live_session_state: None,
            },
            Some(110),
        )
        .unwrap();

        assert!(UiBridge::flush_if_due(Some(120)).is_none());
        let batch = UiBridge::flush_if_due(Some(126)).expect("batch should flush after 25ms");
        assert_eq!(batch.base_revision, 0);
        assert_eq!(batch.target_revision, 3);
        assert_eq!(batch.coalesced_delta_count, 1);

        let snap = UiBridge::get_snapshot();
        assert_eq!(snap.revision, 3);
        assert_eq!(snap.blocks.len(), 1);
        assert_eq!(snap.blocks[0].content, "Hi Furifuri");

        let blob = UiBridge::store_blob(vec![1, 2, 3, 4], "application/octet-stream".into()).unwrap();
        assert_eq!(blob.byte_len, 4);
        assert!(UiBridge::get_blob_meta(blob.blob_id.clone()).is_some());
        assert!(UiBridge::remove_blob(blob.blob_id).unwrap());

        let _ = UiBridge::reset_session();
    }

    #[test]
    fn capture_foreground_context_is_safe_without_accessibility_permission() {
        let ctx = UiBridge::capture_foreground_context();
        if !ctx.handle_token.is_empty() {
            assert!(
                furifuri_core::ForegroundToken::parse(&ctx.handle_token).is_some(),
                "expected valid platform token, got `{}`",
                ctx.handle_token
            );
        }
        assert!(!UiBridge::restore_foreground("invalid-token".into()));
        #[cfg(target_os = "macos")]
        {
            let self_token =
                furifuri_core::ForegroundToken::MacOsPid(std::process::id() as i32).encode();
            assert!(UiBridge::is_current_process_token(self_token));
            assert!(!UiBridge::is_current_process_token("macos:pid:999999".into()));
        }
    }

    #[test]
    fn store_blob_from_file_uri_decodes_and_persists_local_file() {
        let _lock = crate::agent_host::test_bridge_lock();
        let temp_dir = std::env::temp_dir().join(format!(
            "furifuri-bridge-uri-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let file_path = temp_dir.join("hello world.png");
        let png = vec![
            0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13, b'I', b'H', b'D', b'R',
            0, 0, 0, 4, 0, 0, 0, 6, 8, 6, 0, 0, 0,
        ];
        std::fs::write(&file_path, &png).unwrap();

        let raw_path = file_path.to_string_lossy().replace('\\', "/");
        let uri = if raw_path.starts_with('/') {
            format!("file://{}", raw_path.replace(' ', "%20"))
        } else {
            format!("file:///{}", raw_path.replace(' ', "%20"))
        };

        let result = UiBridge::store_blob_from_file_uri(uri, None);
        assert!(result.error.is_none(), "unexpected error: {:?}", result.error);
        assert!(!result.too_large);
        assert_eq!(result.file_name, "hello world.png");
        let record = result.record.expect("expected stored blob record");
        assert_eq!(record.mime, "image/png");
        assert_eq!(record.width, Some(4));
        assert_eq!(record.height, Some(6));
        assert_eq!(record.byte_len, png.len() as u64);

        let _ = UiBridge::remove_blob(record.blob_id);
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_cf_type_id_guards_reject_mismatched_cf_objects() {
        use std::ffi::{c_char, c_void};

        #[link(name = "CoreFoundation", kind = "framework")]
        unsafe extern "C" {
            fn CFRelease(cf: *const c_void);
            fn CFStringCreateWithCString(
                alloc: *const c_void,
                c_str: *const c_char,
                encoding: u32,
            ) -> *const c_void;
            fn CFNumberCreate(
                alloc: *const c_void,
                the_type: isize,
                value_ptr: *const c_void,
            ) -> *const c_void;
        }

        let cf_str = unsafe {
            CFStringCreateWithCString(std::ptr::null(), c"furifuri".as_ptr(), 0x0800_0100)
        };
        assert!(!cf_str.is_null());
        let num_val: i32 = 42;
        let cf_num = unsafe {
            CFNumberCreate(
                std::ptr::null(),
                3,
                (&num_val as *const i32).cast::<c_void>(),
            )
        };
        assert!(!cf_num.is_null());

        // Matching types succeed; mismatched types are rejected safely without UB.
        assert_eq!(platform_foreground::cfstring_to_rust(cf_str), "furifuri");
        assert_eq!(platform_foreground::cfstring_to_rust(cf_num), "");
        assert_eq!(platform_foreground::cf_number_i32(cf_num), Some(42));
        assert_eq!(platform_foreground::cf_number_i32(cf_str), None);

        unsafe {
            CFRelease(cf_num);
            CFRelease(cf_str);
        }
    }
}
