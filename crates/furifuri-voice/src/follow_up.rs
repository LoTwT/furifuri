//! Post-speech Follow-up window controller with deterministic [`VoiceClock`],
//! Bluetooth mic / external media gating, near-field RMS filtering, and local 10ms
//! VAD onset (>=300ms) + hangover (>=700ms) endpoint detection.

use std::sync::Arc;
use std::time::Duration;

use furifuri_core::{
    AudioTransport, DEFAULT_FOLLOW_UP_WINDOW_MS, DEFAULT_NEAR_FIELD_RMS_RATIO,
    FollowUpEnvironment, InputProvenance, MAX_FOLLOW_UP_WINDOW_MS, MAX_NEAR_FIELD_RMS_RATIO,
    MIN_FOLLOW_UP_WINDOW_MS, MIN_NEAR_FIELD_RMS_RATIO, MediaActivity, OutputSafetyMode,
    VoiceSettings,
};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::traits::VoiceClock;

/// Default local VAD frame step in milliseconds (10ms).
pub const DEFAULT_VAD_FRAME_MS: u64 = 10;
/// Minimum continuous near-field speech onset required before opening cloud STT (ms).
pub const DEFAULT_VAD_ONSET_MS: u64 = 300;
/// Continuous silence duration in `Capturing` required to trigger automatic `EndOfSpeech` (ms).
pub const DEFAULT_VAD_HANGOVER_MS: u64 = 700;
/// Hard safety cap on a single hands-free follow-up capture (ms).
pub const DEFAULT_MAX_CAPTURE_MS: u64 = 60_000;
/// Fallback minimum RMS floor used only when no prior PTT `baseline_rms` is available.
pub const DEFAULT_MIN_ABSOLUTE_RMS: f32 = 0.01;

/// Configuration for [`FollowUpController`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FollowUpConfig {
    pub enabled: bool,
    pub window_ms: u64,
    pub disable_follow_up_on_bluetooth: bool,
    pub near_field_rms_ratio: f32,
    pub min_absolute_rms: f32,
    pub frame_ms: u64,
    pub onset_ms: u64,
    pub hangover_ms: u64,
    pub max_capture_ms: u64,
}

impl Default for FollowUpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            window_ms: DEFAULT_FOLLOW_UP_WINDOW_MS,
            disable_follow_up_on_bluetooth: true,
            near_field_rms_ratio: DEFAULT_NEAR_FIELD_RMS_RATIO,
            min_absolute_rms: DEFAULT_MIN_ABSOLUTE_RMS,
            frame_ms: DEFAULT_VAD_FRAME_MS,
            onset_ms: DEFAULT_VAD_ONSET_MS,
            hangover_ms: DEFAULT_VAD_HANGOVER_MS,
            max_capture_ms: DEFAULT_MAX_CAPTURE_MS,
        }
    }
}

impl FollowUpConfig {
    /// Builds a normalized [`FollowUpConfig`] from persisted [`VoiceSettings`].
    pub fn from_voice_settings(settings: &VoiceSettings) -> Self {
        let normalized = settings.clone().normalized();
        Self {
            enabled: normalized.follow_up_enabled,
            window_ms: normalized.follow_up_window_ms,
            disable_follow_up_on_bluetooth: normalized.disable_follow_up_on_bluetooth,
            near_field_rms_ratio: normalized.near_field_rms_ratio,
            ..Self::default()
        }
        .normalized()
    }

    pub fn normalized(mut self) -> Self {
        self.window_ms = self
            .window_ms
            .clamp(MIN_FOLLOW_UP_WINDOW_MS, MAX_FOLLOW_UP_WINDOW_MS);
        self.near_field_rms_ratio = if self.near_field_rms_ratio.is_finite() {
            self.near_field_rms_ratio
                .clamp(MIN_NEAR_FIELD_RMS_RATIO, MAX_NEAR_FIELD_RMS_RATIO)
        } else {
            DEFAULT_NEAR_FIELD_RMS_RATIO
        };
        self.min_absolute_rms = if self.min_absolute_rms.is_finite() && self.min_absolute_rms >= 0.0
        {
            self.min_absolute_rms
        } else {
            DEFAULT_MIN_ABSOLUTE_RMS
        };
        self.frame_ms = self.frame_ms.max(1);
        self.onset_ms = self.onset_ms.max(self.frame_ms);
        self.hangover_ms = self.hangover_ms.max(self.frame_ms);
        self.max_capture_ms = self.max_capture_ms.max(self.hangover_ms);
        self
    }
}

/// Lifecycle state of [`FollowUpController`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FollowUpState {
    Idle,
    Armed {
        expires_at_ms: u64,
        baseline_rms: f32,
    },
    Capturing {
        started_at_ms: u64,
        last_voice_at_ms: u64,
    },
    Commit,
    DiscardEmpty,
    Expired,
    Disabled,
}

/// Reason why a follow-up window was intentionally skipped after speech finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FollowUpSkipReason {
    Disabled,
    NonVoiceTurn,
    SilentMode,
    BluetoothMic,
    ExternalMediaActive,
    ExternalMediaUnknown,
}

/// Reason why a `Capturing` follow-up utterance ended automatically.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndOfSpeechReason {
    SilenceHangover,
    MaxDurationReached,
}

/// Action returned by [`FollowUpController`] transitions for the voice orchestrator.
#[derive(Debug, Clone, PartialEq)]
pub enum FollowUpAction {
    /// No state transition or external action needed.
    None,
    /// Follow-up window opened; mic stays local until VAD onset reaches `onset_ms`.
    Armed {
        expires_at_ms: u64,
        baseline_rms: f32,
    },
    /// Follow-up skipped (converged to PTT-only / `Idle` or `Disabled`).
    Skipped {
        reason: FollowUpSkipReason,
    },
    /// Short burst (< `onset_ms`) discarded locally without opening a cloud STT connection.
    DiscardedShortNoise {
        duration_ms: u64,
    },
    /// Near-field VAD onset >= `onset_ms` confirmed: caller should open STT and drain prebuffer.
    StartSttCapture {
        started_at_ms: u64,
        drain_prebuffer_ms: u64,
    },
    /// Local VAD hangover (>= `hangover_ms`) or 60s hard timeout ended the follow-up utterance.
    EndOfSpeech {
        reason: EndOfSpeechReason,
        duration_ms: u64,
    },
    /// Follow-up armed window elapsed without confirmed speech.
    Expired,
}

/// Controllable-clock state machine gating hands-free post-speech follow-up listening.
pub struct FollowUpController {
    config: FollowUpConfig,
    clock: Arc<dyn VoiceClock>,
    state: FollowUpState,
    active_baseline_rms: f32,
    onset_accum_ms: u64,
    silence_accum_ms: u64,
}

impl FollowUpController {
    pub fn new(config: FollowUpConfig, clock: Arc<dyn VoiceClock>) -> Self {
        let config = config.normalized();
        let initial_state = if config.enabled {
            FollowUpState::Idle
        } else {
            FollowUpState::Disabled
        };
        Self {
            config,
            clock,
            state: initial_state,
            active_baseline_rms: 0.0,
            onset_accum_ms: 0,
            silence_accum_ms: 0,
        }
    }

    pub fn config(&self) -> &FollowUpConfig {
        &self.config
    }

    pub fn state(&self) -> FollowUpState {
        self.state
    }

    pub fn onset_accum_ms(&self) -> u64 {
        self.onset_accum_ms
    }

    pub fn silence_accum_ms(&self) -> u64 {
        self.silence_accum_ms
    }

    /// Updates controller configuration (switching to `Disabled` if `enabled == false`).
    pub fn update_config(&mut self, config: FollowUpConfig) {
        self.config = config.normalized();
        if !self.config.enabled {
            self.state = FollowUpState::Disabled;
            self.onset_accum_ms = 0;
            self.silence_accum_ms = 0;
        } else if self.state == FollowUpState::Disabled {
            self.state = FollowUpState::Idle;
        }
    }

    /// Resets the controller back to `Idle` (or `Disabled` if disabled in config).
    pub fn reset(&mut self) {
        self.onset_accum_ms = 0;
        self.silence_accum_ms = 0;
        self.active_baseline_rms = 0.0;
        self.state = if self.config.enabled {
            FollowUpState::Idle
        } else {
            FollowUpState::Disabled
        };
    }

    /// Evaluates hard gating rules when assistant speech finishes and arms the follow-up window
    /// when all conditions pass.
    pub fn on_speech_finished(
        &mut self,
        turn_provenance: InputProvenance,
        safety_mode: OutputSafetyMode,
        env: &FollowUpEnvironment,
    ) -> FollowUpAction {
        self.onset_accum_ms = 0;
        self.silence_accum_ms = 0;

        if !self.config.enabled {
            self.state = FollowUpState::Disabled;
            return FollowUpAction::Skipped {
                reason: FollowUpSkipReason::Disabled,
            };
        }

        // Hard Rule 1: Only activate after a voice-originated turn (never text turns or Silent).
        if safety_mode == OutputSafetyMode::Silent {
            self.state = FollowUpState::Idle;
            return FollowUpAction::Skipped {
                reason: FollowUpSkipReason::SilentMode,
            };
        }
        if turn_provenance != InputProvenance::UserVoice {
            self.state = FollowUpState::Idle;
            return FollowUpAction::Skipped {
                reason: FollowUpSkipReason::NonVoiceTurn,
            };
        }

        // Hard Rule 2: Auto-disable ONLY when the capture mic itself is Bluetooth (HFP).
        // Bluetooth output + BuiltIn/USB mic keeps follow-up enabled!
        if env.input_transport == AudioTransport::Bluetooth
            && self.config.disable_follow_up_on_bluetooth
        {
            self.state = FollowUpState::Idle;
            return FollowUpAction::Skipped {
                reason: FollowUpSkipReason::BluetoothMic,
            };
        }

        // Hard Rule 3: External media false-trigger guard (conservatively treat Unknown as Active).
        match env.media_activity {
            MediaActivity::Active => {
                self.state = FollowUpState::Idle;
                return FollowUpAction::Skipped {
                    reason: FollowUpSkipReason::ExternalMediaActive,
                };
            }
            MediaActivity::Unknown => {
                self.state = FollowUpState::Idle;
                return FollowUpAction::Skipped {
                    reason: FollowUpSkipReason::ExternalMediaUnknown,
                };
            }
            MediaActivity::Inactive => {}
        }

        let baseline_rms = env
            .last_ptt_rms
            .filter(|r| r.is_finite() && *r > 0.0)
            .unwrap_or(0.0);
        let expires_at_ms = self.clock.now_ms().saturating_add(self.config.window_ms);

        self.active_baseline_rms = baseline_rms;
        self.state = FollowUpState::Armed {
            expires_at_ms,
            baseline_rms,
        };
        FollowUpAction::Armed {
            expires_at_ms,
            baseline_rms,
        }
    }

    /// Consumes one local 10ms VAD + RMS frame while `Armed` or `Capturing`.
    ///
    /// - In `Armed`: requires continuous `vad_active && rms >= baseline_rms * near_field_rms_ratio`
    ///   for at least `onset_ms` (default 300ms) before returning [`FollowUpAction::StartSttCapture`].
    ///   Short bursts `< onset_ms` are discarded locally without opening cloud STT.
    /// - In `Capturing`: triggers [`FollowUpAction::EndOfSpeech`] after continuous silence
    ///   `>= hangover_ms` (default 700ms) or upon hitting `max_capture_ms` (60s hard cap).
    pub fn on_vad_frame(&mut self, vad_active: bool, rms: f32) -> FollowUpAction {
        let now = self.clock.now_ms();

        match self.state {
            FollowUpState::Armed {
                expires_at_ms,
                baseline_rms,
            } => {
                if now >= expires_at_ms {
                    self.onset_accum_ms = 0;
                    self.state = FollowUpState::Expired;
                    return FollowUpAction::Expired;
                }

                let threshold = self.effective_rms_threshold(baseline_rms);
                let is_near_field_voice = vad_active && rms.is_finite() && rms >= threshold;

                if is_near_field_voice {
                    self.onset_accum_ms = self.onset_accum_ms.saturating_add(self.config.frame_ms);
                    if self.onset_accum_ms >= self.config.onset_ms {
                        let prebuffer_ms = self.onset_accum_ms;
                        self.onset_accum_ms = 0;
                        self.silence_accum_ms = 0;
                        self.state = FollowUpState::Capturing {
                            started_at_ms: now,
                            last_voice_at_ms: now,
                        };
                        return FollowUpAction::StartSttCapture {
                            started_at_ms: now,
                            drain_prebuffer_ms: prebuffer_ms,
                        };
                    }
                    FollowUpAction::None
                } else if self.onset_accum_ms > 0 {
                    let dropped = self.onset_accum_ms;
                    self.onset_accum_ms = 0;
                    FollowUpAction::DiscardedShortNoise {
                        duration_ms: dropped,
                    }
                } else {
                    FollowUpAction::None
                }
            }
            FollowUpState::Capturing {
                started_at_ms,
                mut last_voice_at_ms,
            } => {
                let elapsed = now.saturating_sub(started_at_ms);
                if elapsed >= self.config.max_capture_ms {
                    self.silence_accum_ms = 0;
                    self.state = FollowUpState::Commit;
                    return FollowUpAction::EndOfSpeech {
                        reason: EndOfSpeechReason::MaxDurationReached,
                        duration_ms: elapsed,
                    };
                }

                let threshold = self.effective_rms_threshold(self.active_baseline_rms);
                let is_near_field_voice = vad_active && rms.is_finite() && rms >= threshold;

                if is_near_field_voice {
                    last_voice_at_ms = now;
                    self.silence_accum_ms = 0;
                    self.state = FollowUpState::Capturing {
                        started_at_ms,
                        last_voice_at_ms,
                    };
                    FollowUpAction::None
                } else {
                    self.silence_accum_ms =
                        self.silence_accum_ms.saturating_add(self.config.frame_ms);
                    let silent_elapsed = now.saturating_sub(last_voice_at_ms);
                    if self.silence_accum_ms >= self.config.hangover_ms
                        || silent_elapsed >= self.config.hangover_ms
                    {
                        self.silence_accum_ms = 0;
                        self.state = FollowUpState::Commit;
                        return FollowUpAction::EndOfSpeech {
                            reason: EndOfSpeechReason::SilenceHangover,
                            duration_ms: elapsed,
                        };
                    }
                    FollowUpAction::None
                }
            }
            _ => FollowUpAction::None,
        }
    }

    /// Evaluates time-based transitions (armed window expiry, hangover timeout, 60s hard cap)
    /// against the injected [`VoiceClock`] even if no audio frames arrived.
    pub fn tick(&mut self) -> FollowUpAction {
        let now = self.clock.now_ms();
        match self.state {
            FollowUpState::Armed { expires_at_ms, .. } if now >= expires_at_ms => {
                self.onset_accum_ms = 0;
                self.state = FollowUpState::Expired;
                FollowUpAction::Expired
            }
            FollowUpState::Capturing {
                started_at_ms,
                last_voice_at_ms,
            } => {
                let elapsed = now.saturating_sub(started_at_ms);
                if elapsed >= self.config.max_capture_ms {
                    self.silence_accum_ms = 0;
                    self.state = FollowUpState::Commit;
                    return FollowUpAction::EndOfSpeech {
                        reason: EndOfSpeechReason::MaxDurationReached,
                        duration_ms: elapsed,
                    };
                }
                if now.saturating_sub(last_voice_at_ms) >= self.config.hangover_ms {
                    self.silence_accum_ms = 0;
                    self.state = FollowUpState::Commit;
                    return FollowUpAction::EndOfSpeech {
                        reason: EndOfSpeechReason::SilenceHangover,
                        duration_ms: elapsed,
                    };
                }
                FollowUpAction::None
            }
            _ => FollowUpAction::None,
        }
    }

    /// Finalizes a captured follow-up turn once STT finishes, transitioning to `DiscardEmpty`
    /// when the finalized transcript is blank or `Commit` otherwise.
    pub fn finalize_transcript(&mut self, transcript: &str) -> FollowUpState {
        self.onset_accum_ms = 0;
        self.silence_accum_ms = 0;
        if transcript.trim().is_empty() {
            self.state = FollowUpState::DiscardEmpty;
        } else {
            self.state = FollowUpState::Commit;
        }
        self.state
    }

    /// Explicitly cancels an active follow-up window (e.g. user pressed Escape or started PTT).
    pub fn cancel(&mut self) -> FollowUpState {
        self.onset_accum_ms = 0;
        self.silence_accum_ms = 0;
        self.state = match self.state {
            FollowUpState::Capturing { .. } => FollowUpState::DiscardEmpty,
            FollowUpState::Disabled => FollowUpState::Disabled,
            _ => FollowUpState::Idle,
        };
        self.state
    }

    /// Awaits the remaining duration of an `Armed` window on the injected [`VoiceClock`].
    /// Returns `true` if the deadline elapsed naturally, or `false` if cancelled / not armed.
    pub async fn wait_armed_deadline(&self, cancel: CancellationToken) -> bool {
        let FollowUpState::Armed { expires_at_ms, .. } = self.state else {
            return false;
        };
        let remaining_ms = expires_at_ms.saturating_sub(self.clock.now_ms());
        self.clock
            .sleep(Duration::from_millis(remaining_ms), cancel)
            .await
    }

    fn effective_rms_threshold(&self, baseline_rms: f32) -> f32 {
        if baseline_rms > 0.0 && baseline_rms.is_finite() {
            baseline_rms * self.config.near_field_rms_ratio
        } else {
            self.config.min_absolute_rms
        }
    }
}
