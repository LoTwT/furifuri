//! Thin `nshm` glue crate exposing Furifuri's Rust crates to the NSH TSX layer.
//!
//! Parallel M0/M1 PRs register their exports inside their dedicated `bridge_*.rs`
//! module so this entry point does not need to be modified.

mod agent_host;
mod bridge_agent;
mod bridge_audio;
mod bridge_ptt;
mod bridge_ui;
mod bridge_voice;
mod live_coordinator;
mod live_task_bus;
mod voice_adapters;

use nsh_core::prelude::*;

#[native_module("furifuri-native")]
fn native(registry: &mut Registry) {
    bridge_ui::register(registry);
    bridge_agent::register(registry);
    bridge_ptt::register(registry);
    bridge_audio::register(registry);
    bridge_voice::register(registry);
}

#[cfg(test)]
mod tests {
    #[test]
    fn workspace_crates_linked() {
        assert_eq!(furifuri_core::CRATE_NAME, "furifuri-core");
        assert_eq!(furifuri_storage::CRATE_NAME, "furifuri-storage");
        assert_eq!(furifuri_agent::CRATE_NAME, "furifuri-agent");
        assert_eq!(furifuri_voice::CRATE_NAME, "furifuri-voice");
        assert_eq!(furifuri_ptt::CRATE_NAME, "furifuri-ptt");
        assert_eq!(furifuri_audio::CRATE_NAME, "furifuri-audio");
    }
}
