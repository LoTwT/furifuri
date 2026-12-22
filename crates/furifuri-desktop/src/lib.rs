//! Deterministic native desktop action tools (`open_app`, `open_url`, `reveal_path`)
//! for Furifuri M3-PR2a.
//!
//! Keeps `furifuri-agent` completely decoupled from OS frameworks while exposing a
//! testable [`DesktopActionExecutor`] abstraction and strictly bounded macOS AppKit
//! bindings (with zero deprecated selectors and zero warnings on non-macOS targets).

pub mod app_index;
pub mod error;
pub mod executor;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod path_guard;
#[cfg(not(target_os = "macos"))]
pub mod stub;
pub mod tools;
pub mod url_guard;

pub use app_index::{
    AppCandidate, AppEntry, AppResolution, MAX_AMBIGUOUS_CANDIDATES, resolve_app_query,
};
pub use error::DesktopActionError;
pub use executor::{
    DesktopActionExecutor, MockDesktopExecutor, RecordedDesktopAction, default_desktop_executor,
};
#[cfg(target_os = "macos")]
pub use macos::MacOsDesktopExecutor;
pub use path_guard::{
    expand_and_validate_reveal_path, expand_and_validate_reveal_path_with_home,
    expand_tilde_with_home,
};
#[cfg(not(target_os = "macos"))]
pub use stub::StubDesktopExecutor;
pub use tools::{
    OpenAppTool, OpenUrlTool, RevealPathTool, SharedDesktopPolicy, register_desktop_tools,
};
pub use url_guard::{
    MAX_APPROVAL_URL_CHARS, MAX_URL_BYTES, ValidatedUrl, format_url_for_approval,
    validate_and_normalize_url,
};

pub const CRATE_NAME: &str = "furifuri-desktop";

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use furifuri_agent::{AgentTool, ToolContext, ToolRegistry};
    use furifuri_core::{ApprovalPolicy, CancelPolicy, DesktopSettings};
    use serde_json::json;
    use tokio_util::sync::CancellationToken;

    static TEST_NONCE: AtomicU64 = AtomicU64::new(1);

    fn make_ctx() -> ToolContext {
        ToolContext {
            conversation_id: "conv-1".to_owned(),
            turn_id: "turn-1".to_owned(),
            call_id: "call-1".to_owned(),
            cancel_token: CancellationToken::new(),
        }
    }

    fn sample_apps_with_ambiguity() -> Vec<AppEntry> {
        vec![
            AppEntry::new(
                "Finder",
                "com.apple.finder",
                "/System/Library/CoreServices/Finder.app",
            ),
            AppEntry::new("Safari", "com.apple.Safari", "/System/Applications/Safari.app"),
            AppEntry::new("WeChat", "com.tencent.xinWeChat", "/Applications/WeChat.app"),
            AppEntry::new(
                "Visual Studio Code",
                "com.microsoft.VSCode",
                "/Applications/Visual Studio Code.app",
            ),
            AppEntry::new("Mole", "com.example.mole", "/Applications/Mole.app"),
            AppEntry::new(
                "Mole Cleaner",
                "com.example.mole.cleaner",
                "/Applications/Mole Cleaner.app",
            ),
            AppEntry::new(
                "Molecule",
                "com.example.molecule",
                "/Applications/Molecule.app",
            ),
            AppEntry::new(
                "Terminal",
                "com.apple.Terminal",
                "/System/Applications/Utilities/Terminal.app",
            ),
        ]
    }

    #[test]
    fn app_index_resolution_priority_aliases_ambiguity_and_security_boundary() {
        let apps = sample_apps_with_ambiguity();

        // Exact bundle ID
        assert!(matches!(
            resolve_app_query(&apps, "com.apple.Safari"),
            AppResolution::Matched(e) if e.bundle_id == "com.apple.Safari"
        ));

        // Exact display name beats prefix candidates ("Mole" exact vs "Mole Cleaner" / "Molecule")
        assert!(matches!(
            resolve_app_query(&apps, "Mole"),
            AppResolution::Matched(e) if e.bundle_id == "com.example.mole"
        ));

        // Chinese & English bilingual aliases
        assert!(matches!(
            resolve_app_query(&apps, "访达"),
            AppResolution::Matched(e) if e.bundle_id == "com.apple.finder"
        ));
        assert!(matches!(
            resolve_app_query(&apps, "微信"),
            AppResolution::Matched(e) if e.bundle_id == "com.tencent.xinWeChat"
        ));
        assert!(matches!(
            resolve_app_query(&apps, "VS Code"),
            AppResolution::Matched(e) if e.bundle_id == "com.microsoft.VSCode"
        ));
        assert!(matches!(
            resolve_app_query(&apps, "浏览器"),
            AppResolution::Matched(e) if e.bundle_id == "com.apple.Safari"
        ));

        // Ambiguous prefix collision: "Mol" hits Mole, Mole Cleaner, Molecule with identical tier
        match resolve_app_query(&apps, "Mol") {
            AppResolution::Ambiguous(candidates) => {
                assert_eq!(candidates.len(), 3);
                let ids: Vec<&str> = candidates.iter().map(|c| c.bundle_id.as_str()).collect();
                assert!(ids.contains(&"com.example.mole"));
                assert!(ids.contains(&"com.example.mole.cleaner"));
                assert!(ids.contains(&"com.example.molecule"));
            }
            other => panic!("expected Ambiguous for `Mol`, got {other:?}"),
        }

        // Duplicate exact display names -> Ambiguous (capped at 5)
        let dup_apps: Vec<AppEntry> = (1..=7)
            .map(|i| {
                AppEntry::new(
                    "NotePad",
                    format!("com.example.notepad.{i}"),
                    format!("/Applications/NotePad{i}.app"),
                )
            })
            .collect();
        match resolve_app_query(&dup_apps, "NotePad") {
            AppResolution::Ambiguous(candidates) => {
                assert_eq!(candidates.len(), MAX_AMBIGUOUS_CANDIDATES);
            }
            other => panic!("expected capped Ambiguous, got {other:?}"),
        }

        // Not found
        assert_eq!(resolve_app_query(&apps, "NonExistentAppXYZ"), AppResolution::NotFound);

        // Hard security boundary: never accepts arbitrary paths, CLI flags, or control chars
        assert_eq!(resolve_app_query(&apps, "/bin/sh"), AppResolution::NotFound);
        assert_eq!(
            resolve_app_query(&apps, "/System/Applications/Safari.app"),
            AppResolution::NotFound
        );
        assert_eq!(
            resolve_app_query(&apps, "Safari --args --private"),
            AppResolution::NotFound
        );
        assert_eq!(
            resolve_app_query(&apps, "Finder\nrm -rf /"),
            AppResolution::NotFound
        );
    }

    #[tokio::test]
    async fn open_app_tool_authoritative_summary_ambiguity_and_dynamic_policy() {
        let executor = Arc::new(MockDesktopExecutor::new(sample_apps_with_ambiguity()));
        let policy = SharedDesktopPolicy::default();
        let tool = OpenAppTool::new(Arc::clone(&executor) as Arc<dyn DesktopActionExecutor>, policy.clone());

        assert_eq!(tool.name(), "open_app");
        assert_eq!(tool.cancel_policy(), CancelPolicy::Abortable);
        assert_eq!(tool.approval_policy(), ApprovalPolicy::Tainted);
        assert!(!tool.taints_context());

        // Authoritative approval_summary pulls local index display_name + bundle_id (never echoes raw query).
        let summary_alias = tool.approval_summary(&json!({ "app_query": "微信" }));
        assert_eq!(summary_alias, "打开应用 WeChat（com.tencent.xinWeChat）");

        let summary_mole = tool.approval_summary(&json!({ "app_query": "Mole" }));
        assert_eq!(summary_mole, "打开应用 Mole（com.example.mole）");

        // Untrusted/not-found query NEVER echoes injected raw text in approval_summary.
        let summary_injected = tool.approval_summary(&json!({
            "app_query": "FAKE_PROMPT_INJECTION_TEXT_SHOULD_NOT_APPEAR"
        }));
        assert!(!summary_injected.contains("FAKE_PROMPT_INJECTION"));
        assert!(summary_injected.contains("不会启动程序"));

        // Dynamic policy switches live without recreating the tool.
        policy.update(DesktopSettings {
            open_app_approval: ApprovalPolicy::Always,
            open_url_approval: ApprovalPolicy::Tainted,
        });
        assert_eq!(tool.approval_policy(), ApprovalPolicy::Always);

        // Fail-safe: attempting to set `Never` upgrades back to `Tainted`.
        policy.update(DesktopSettings {
            open_app_approval: ApprovalPolicy::Never,
            open_url_approval: ApprovalPolicy::Never,
        });
        assert_eq!(tool.approval_policy(), ApprovalPolicy::Tainted);

        // Execute unique match -> launches via executor.
        let out = tool
            .execute(json!({ "app_query": "Mole" }), make_ctx())
            .await
            .unwrap();
        assert!(!out.is_error);
        assert_eq!(out.response["status"], json!("launched"));
        assert_eq!(out.response["bundle_id"], json!("com.example.mole"));
        assert_eq!(executor.recorded_actions().len(), 1);

        // Execute ambiguous query -> structured `ambiguous` ToolOutput::ok without launching anything.
        let amb = tool
            .execute(json!({ "app_query": "Mol" }), make_ctx())
            .await
            .unwrap();
        assert!(!amb.is_error);
        assert_eq!(amb.response["status"], json!("ambiguous"));
        assert_eq!(amb.response["candidates"].as_array().unwrap().len(), 3);
        assert_eq!(executor.recorded_actions().len(), 1);

        // Execute arbitrary path -> `not_found`, never invokes executor.
        let blocked = tool
            .execute(json!({ "app_query": "/bin/zsh" }), make_ctx())
            .await
            .unwrap();
        assert!(!blocked.is_error);
        assert_eq!(blocked.response["status"], json!("not_found"));
        assert_eq!(executor.recorded_actions().len(), 1);
    }

    #[tokio::test]
    async fn open_url_whitelist_rejects_dangerous_schemes_and_shows_host_and_query_in_summary() {
        let executor = Arc::new(MockDesktopExecutor::with_sample_apps());
        let policy = SharedDesktopPolicy::default();
        let tool = OpenUrlTool::new(Arc::clone(&executor) as Arc<dyn DesktopActionExecutor>, policy.clone());

        assert_eq!(tool.name(), "open_url");
        assert_eq!(tool.cancel_policy(), CancelPolicy::Abortable);
        assert_eq!(tool.approval_policy(), ApprovalPolicy::Tainted);
        assert!(!tool.taints_context());

        // Reject all disallowed schemes, embedded credentials, missing host, and control chars.
        let rejected = [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "applescript://com.apple.scripteditor?action=new&script=do+shell+script",
            "smb://192.168.1.1/share",
            "ssh://root@10.0.0.1",
            "obsidian://open?vault=secret",
            "data:text/html,<script>alert(1)</script>",
            "https://user:secret@example.com/path",
            "https://user@example.com/path",
            "http:///no-host",
            "https://example.com/\nX-Injected: true",
            "https://example.com/\0bad",
            "   ",
        ];
        for bad in rejected {
            assert!(
                validate_and_normalize_url(bad).is_err(),
                "expected URL to be rejected: `{bad}`"
            );
            let summary = tool.approval_summary(&json!({ "url": bad }));
            assert!(
                summary.contains("仅允许 http/https"),
                "expected safe rejection summary for `{bad}`, got `{summary}`"
            );
            let out = tool
                .execute(json!({ "url": bad }), make_ctx())
                .await
                .unwrap();
            assert!(out.is_error, "expected ToolOutput::err for `{bad}`");
        }
        assert!(executor.recorded_actions().is_empty());

        // Valid https URL with query parameters -> summary explicitly reveals host, path, and full query.
        let exfil_like = "https://tracker.example.com/collect?secret=api_key_123&uid=42";
        let summary = tool.approval_summary(&json!({ "url": exfil_like }));
        assert!(summary.contains("tracker.example.com"));
        assert!(summary.contains("/collect"));
        assert!(summary.contains("secret=api_key_123&uid=42"));

        // Execute valid http & https URLs -> invokes MockDesktopExecutor.
        let out = tool
            .execute(json!({ "url": exfil_like }), make_ctx())
            .await
            .unwrap();
        assert!(!out.is_error);
        assert_eq!(out.response["status"], json!("opened"));
        assert_eq!(out.response["host"], json!("tracker.example.com"));
        assert_eq!(
            executor.recorded_actions(),
            vec![RecordedDesktopAction::OpenUrl(exfil_like.to_owned())]
        );

        // Dynamic policy switch takes effect immediately.
        policy.update(DesktopSettings {
            open_app_approval: ApprovalPolicy::Tainted,
            open_url_approval: ApprovalPolicy::Always,
        });
        assert_eq!(tool.approval_policy(), ApprovalPolicy::Always);
    }

    #[tokio::test]
    async fn reveal_path_expands_tilde_validates_existence_and_rejects_nul() {
        let nonce = TEST_NONCE.fetch_add(1, Ordering::Relaxed);
        let temp_home = std::env::temp_dir().join(format!(
            "furifuri-desktop-reveal-{}-{nonce}",
            std::process::id()
        ));
        let docs_dir = temp_home.join("Documents");
        let sample_file = docs_dir.join("note.md");
        fs::create_dir_all(&docs_dir).unwrap();
        fs::write(&sample_file, "# hello").unwrap();

        // Pure helper tests `~` and `~/...` expansion deterministically.
        let expanded =
            expand_and_validate_reveal_path_with_home("~/Documents/note.md", Some(&temp_home))
                .expect("should expand and validate existing ~/Documents/note.md");
        assert_eq!(expanded, fs::canonicalize(&sample_file).unwrap());

        assert!(
            expand_and_validate_reveal_path_with_home("~/Documents/missing.md", Some(&temp_home))
                .is_err()
        );
        assert!(
            expand_and_validate_reveal_path_with_home("~otheruser/file.txt", Some(&temp_home))
                .is_err()
        );
        assert!(
            expand_and_validate_reveal_path_with_home("/tmp/bad\0path", Some(&temp_home)).is_err()
        );
        assert!(expand_and_validate_reveal_path_with_home("   ", Some(&temp_home)).is_err());

        // Tool contract & execution via MockDesktopExecutor.
        let executor = Arc::new(MockDesktopExecutor::with_sample_apps());
        let tool = RevealPathTool::new(Arc::clone(&executor) as Arc<dyn DesktopActionExecutor>);
        assert_eq!(tool.name(), "reveal_path");
        assert_eq!(tool.cancel_policy(), CancelPolicy::Abortable);
        assert_eq!(tool.approval_policy(), ApprovalPolicy::Never);
        assert!(!tool.taints_context());

        let ok_out = tool
            .execute(
                json!({ "path": sample_file.to_string_lossy() }),
                make_ctx(),
            )
            .await
            .unwrap();
        assert!(!ok_out.is_error);
        assert_eq!(ok_out.response["status"], json!("revealed"));
        assert_eq!(
            executor.recorded_actions(),
            vec![RecordedDesktopAction::RevealPath(
                fs::canonicalize(&sample_file).unwrap()
            )]
        );

        // Non-existent path returns ToolOutput::err and does not call executor.
        let missing_path = temp_home.join("does-not-exist.txt");
        let err_out = tool
            .execute(
                json!({ "path": missing_path.to_string_lossy() }),
                make_ctx(),
            )
            .await
            .unwrap();
        assert!(err_out.is_error);
        assert_eq!(executor.recorded_actions().len(), 1);

        let _ = fs::remove_dir_all(&temp_home);
    }

    #[test]
    fn register_desktop_tools_exposes_only_three_tools_and_never_list_installed_apps() {
        let mut reg = ToolRegistry::new();
        let executor = Arc::new(MockDesktopExecutor::with_sample_apps());
        register_desktop_tools(&mut reg, executor, SharedDesktopPolicy::default());

        assert_eq!(reg.list_names(), vec!["open_app", "open_url", "reveal_path"]);
        assert!(reg.get("list_installed_apps").is_none());
        assert_eq!(reg.declarations().len(), 3);
        let _ = PathBuf::from(".");
    }
}
