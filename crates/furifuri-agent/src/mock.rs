//! Scriptable [`MockLlmProvider`] for offline development, golden tests, and M1-PR4 E2E suites.
//!
//! Supports streaming text deltas, reasoning/thought deltas with `thoughtSignature`, parallel
//! `functionCall` batches, configurable delays (responsive to `CancellationToken`), simulated
//! structured [`furifuri_core::TurnFailureKind`] errors, and request recording for assertions.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use furifuri_core::{ConversationItem, ForegroundContext, TurnFailureKind, UsageStats};
use futures_util::future::BoxFuture;
use futures_util::stream;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::error::AgentError;
use crate::provider::{
    AgentLlmProvider, ConnectivityReport, ConnectivityRequest, LlmTurnRequest,
    ProviderEventStream, ProviderFunctionCall, ProviderStreamEvent, ToolDeclaration,
};

/// Single scripted chunk emitted by a [`MockStep`].
#[derive(Debug, Clone)]
pub enum MockStreamChunk {
    /// Emits a `ProviderStreamEvent::TextDelta`.
    Text(String),
    /// Emits a `ProviderStreamEvent::ThoughtDelta` with optional `thought_signature`.
    Thought {
        text: String,
        thought_signature: Option<String>,
    },
    /// Emits a `ProviderStreamEvent::FunctionCall`.
    FunctionCall(ProviderFunctionCall),
    /// Emits a `ProviderStreamEvent::Usage`.
    Usage(UsageStats),
    /// Sleeps for `Duration`, aborting immediately with `AgentError::Cancelled` if cancelled.
    Delay(Duration),
    /// Fails the stream with a structured `TurnFailureKind`.
    Error {
        kind: TurnFailureKind,
        message: String,
    },
}

impl MockStreamChunk {
    /// Convenience constructor building a Gemini-compatible `ProviderFunctionCall` with
    /// verbatim `provider_raw_json` (including optional `thoughtSignature`).
    pub fn function_call(
        call_id: impl Into<String>,
        name: impl Into<String>,
        args: Value,
        thought_signature: Option<String>,
    ) -> Self {
        let call_id = call_id.into();
        let name = name.into();
        let mut fc = Map::new();
        fc.insert("id".to_owned(), Value::String(call_id.clone()));
        fc.insert("name".to_owned(), Value::String(name.clone()));
        fc.insert("args".to_owned(), args.clone());

        let mut part = Map::new();
        part.insert("functionCall".to_owned(), Value::Object(fc));
        if let Some(sig) = &thought_signature {
            part.insert("thoughtSignature".to_owned(), Value::String(sig.clone()));
        }
        let provider_raw_json = Value::Object(part).to_string();

        Self::FunctionCall(ProviderFunctionCall {
            call_id,
            name,
            args,
            provider_raw_json,
            thought_signature,
        })
    }
}

/// Scripted response for one `stream_turn` invocation.
#[derive(Debug, Clone, Default)]
pub struct MockStep {
    pub chunks: Vec<MockStreamChunk>,
    pub finish_reason: Option<String>,
    pub final_usage: Option<UsageStats>,
}

impl MockStep {
    pub fn new(chunks: Vec<MockStreamChunk>) -> Self {
        Self {
            chunks,
            finish_reason: Some("STOP".to_owned()),
            final_usage: None,
        }
    }

    pub fn with_usage(mut self, usage: UsageStats) -> Self {
        self.final_usage = Some(usage);
        self
    }

    pub fn text(chunks: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self::new(
            chunks
                .into_iter()
                .map(|c| MockStreamChunk::Text(c.into()))
                .collect(),
        )
    }

    pub fn error(kind: TurnFailureKind, message: impl Into<String>) -> Self {
        Self::new(vec![MockStreamChunk::Error {
            kind,
            message: message.into(),
        }])
    }
}

/// Sanitized snapshot of an [`LlmTurnRequest`] recorded by [`MockLlmProvider`] (never stores
/// plaintext API keys).
#[derive(Debug, Clone)]
pub struct RecordedLlmRequest {
    pub conversation_id: String,
    pub turn_id: String,
    pub model: String,
    pub system_instruction: Option<String>,
    pub items: Vec<ConversationItem>,
    pub tools: Vec<ToolDeclaration>,
    pub had_api_key: bool,
    pub active_foreground: Option<ForegroundContext>,
    pub thinking_level: Option<String>,
}

/// Scriptable mock implementation of [`AgentLlmProvider`].
#[derive(Clone, Default)]
pub struct MockLlmProvider {
    steps: Arc<Mutex<VecDeque<MockStep>>>,
    recorded: Arc<Mutex<Vec<RecordedLlmRequest>>>,
    connectivity: Arc<Mutex<Option<ConnectivityReport>>>,
}

impl MockLlmProvider {
    pub fn new() -> Self {
        Self::default()
    }

    /// Enqueues a scripted response step to be consumed FIFO by `stream_turn`.
    pub fn push_step(&self, step: MockStep) -> &Self {
        self.steps
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push_back(step);
        self
    }

    /// Convenience helper enqueuing a simple streamed text reply.
    pub fn push_text_reply(&self, text: impl Into<String>) -> &Self {
        self.push_step(MockStep::text([text.into()]))
    }

    /// Convenience helper enqueuing a structured provider error.
    pub fn push_error(&self, kind: TurnFailureKind, message: impl Into<String>) -> &Self {
        self.push_step(MockStep::error(kind, message))
    }

    /// Overrides the report returned by [`AgentLlmProvider::test_connectivity`].
    pub fn set_connectivity_report(&self, report: ConnectivityReport) -> &Self {
        *self.connectivity.lock().unwrap_or_else(|p| p.into_inner()) = Some(report);
        self
    }

    /// Returns all sanitized requests observed so far.
    pub fn recorded_requests(&self) -> Vec<RecordedLlmRequest> {
        self.recorded
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Returns the number of remaining scripted steps in the queue.
    pub fn remaining_steps(&self) -> usize {
        self.steps.lock().unwrap_or_else(|p| p.into_inner()).len()
    }
}

impl AgentLlmProvider for MockLlmProvider {
    fn provider_id(&self) -> &str {
        "mock"
    }

    fn stream_turn(
        &self,
        request: LlmTurnRequest,
        cancel_token: CancellationToken,
    ) -> BoxFuture<'_, Result<ProviderEventStream, AgentError>> {
        Box::pin(async move {
            if cancel_token.is_cancelled() {
                return Err(AgentError::Cancelled);
            }

            let recorded = RecordedLlmRequest {
                conversation_id: request.conversation_id.clone(),
                turn_id: request.turn_id.clone(),
                model: request.effective_model().to_owned(),
                system_instruction: request.system_instruction.clone(),
                items: request.items.clone(),
                tools: request.tools.clone(),
                had_api_key: request
                    .api_key
                    .as_deref()
                    .is_some_and(|k| !k.trim().is_empty()),
                active_foreground: request.active_foreground.clone(),
                thinking_level: request.thinking_level.clone(),
            };
            self.recorded
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(recorded);

            let step = self
                .steps
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .pop_front()
                .unwrap_or_else(|| MockStep::text(["[mock default reply]"]));

            struct MockStreamState {
                chunks: VecDeque<MockStreamChunk>,
                finish_reason: Option<String>,
                final_usage: Option<UsageStats>,
                cancel_token: CancellationToken,
                done: bool,
            }

            let initial = MockStreamState {
                chunks: step.chunks.into_iter().collect(),
                finish_reason: step.finish_reason,
                final_usage: step.final_usage,
                cancel_token,
                done: false,
            };

            let ev_stream = stream::unfold(initial, |mut state| async move {
                loop {
                    if state.done {
                        return None;
                    }
                    if state.cancel_token.is_cancelled() {
                        state.done = true;
                        return Some((Err(AgentError::Cancelled), state));
                    }

                    let Some(chunk) = state.chunks.pop_front() else {
                        state.done = true;
                        return Some((
                            Ok(ProviderStreamEvent::Completed {
                                finish_reason: state.finish_reason.clone(),
                                usage: state.final_usage.clone(),
                            }),
                            state,
                        ));
                    };

                    match chunk {
                        MockStreamChunk::Delay(dur) => {
                            tokio::select! {
                                _ = state.cancel_token.cancelled() => {
                                    state.done = true;
                                    return Some((Err(AgentError::Cancelled), state));
                                }
                                _ = tokio::time::sleep(dur) => {}
                            }
                        }
                        MockStreamChunk::Text(text) => {
                            let raw = json!({ "text": text }).to_string();
                            return Some((
                                Ok(ProviderStreamEvent::TextDelta {
                                    text,
                                    provider_raw_json: Some(raw),
                                    thought_signature: None,
                                }),
                                state,
                            ));
                        }
                        MockStreamChunk::Thought {
                            text,
                            thought_signature,
                        } => {
                            let mut part = Map::new();
                            part.insert("thought".to_owned(), Value::Bool(true));
                            part.insert("text".to_owned(), Value::String(text.clone()));
                            if let Some(sig) = &thought_signature {
                                part.insert(
                                    "thoughtSignature".to_owned(),
                                    Value::String(sig.clone()),
                                );
                            }
                            let raw = Value::Object(part).to_string();
                            return Some((
                                Ok(ProviderStreamEvent::ThoughtDelta {
                                    text,
                                    provider_raw_json: Some(raw),
                                    thought_signature,
                                }),
                                state,
                            ));
                        }
                        MockStreamChunk::FunctionCall(fc) => {
                            return Some((Ok(ProviderStreamEvent::FunctionCall(fc)), state));
                        }
                        MockStreamChunk::Usage(u) => {
                            state.final_usage = Some(u.clone());
                            return Some((Ok(ProviderStreamEvent::Usage(u)), state));
                        }
                        MockStreamChunk::Error { kind, message } => {
                            state.done = true;
                            return Some((Err(AgentError::Provider { kind, message }), state));
                        }
                    }
                }
            });

            let boxed: ProviderEventStream = Box::pin(ev_stream);
            Ok(boxed)
        })
    }

    fn test_connectivity(
        &self,
        request: ConnectivityRequest,
        cancel_token: CancellationToken,
    ) -> BoxFuture<'_, Result<ConnectivityReport, AgentError>> {
        Box::pin(async move {
            let model = request.effective_model().to_owned();
            if cancel_token.is_cancelled() {
                return Ok(ConnectivityReport {
                    ok: false,
                    provider_id: self.provider_id().to_owned(),
                    model,
                    latency_ms: 0,
                    endpoint: request.config.api_base_url,
                    used_proxy: false,
                    error_kind: Some(TurnFailureKind::Cancelled),
                    message: "Mock connectivity probe cancelled".to_owned(),
                });
            }

            if let Some(custom) = self
                .connectivity
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
            {
                return Ok(custom);
            }

            Ok(ConnectivityReport {
                ok: true,
                provider_id: self.provider_id().to_owned(),
                model,
                latency_ms: 1,
                endpoint: request.config.api_base_url,
                used_proxy: !request.config.force_direct && request.config.proxy_url.is_some(),
                error_kind: None,
                message: "Mock provider connectivity probe succeeded".to_owned(),
            })
        })
    }
}
