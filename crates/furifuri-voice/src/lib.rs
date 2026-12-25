//! Voice pipeline crate for Furifuri: STT/TTS provider abstractions, Progressive speech
//! routing, SpeakableSanitizer, Tail Handoff, follow-up gating, and orchestration.
//!
//! Strictly depends only on `furifuri-core` and `furifuri-net` (never on `furifuri-storage`,
//! `furifuri-agent`, `furifuri-audio`, or `nsh-core`).
//!
//! Submodule re-exports are intentionally omitted from `lib.rs` so parallel M2 PRs
//! (`PR2`, `PR3`, `PR5a`) can implement their respective submodules with zero merge conflicts.

pub mod approval;
pub mod chunker;
pub mod error;
pub mod follow_up;
pub mod gemini_live;
pub mod gemini_stt;
pub mod gemini_tts;
pub mod mock;
pub mod orchestrator;
pub mod os_tts;
pub mod router;
pub mod sanitizer;
pub mod traits;
pub mod types;
pub mod ws_proxy;

pub use approval::{VoiceApprovalDecision, VoiceApprovalInputSource, classify_voice_approval};

pub const CRATE_NAME: &str = "furifuri-voice";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crate_identity_smoke() {
        assert_eq!(CRATE_NAME, "furifuri-voice");
    }
}
