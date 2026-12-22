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

    #[test]
    fn required_1_url_rfc1035_domain_bounds_host_preservation_query_priority_and_tiny_budget() {
        // 1. Overlong DNS domain (> 253 bytes) and overlong label (> 63 bytes) are rejected.
        let overlong_domain = format!(
            "https://{}.{}.{}.{}.{}.com/path",
            "a".repeat(60),
            "b".repeat(60),
            "c".repeat(60),
            "d".repeat(60),
            "e".repeat(20)
        );
        assert!(validate_and_normalize_url(&overlong_domain).is_err());

        let overlong_label = format!("https://{}.example.com/path", "x".repeat(64));
        assert!(validate_and_normalize_url(&overlong_label).is_err());

        assert!(validate_and_normalize_url("https://a..example.com/path").is_err());

        // 2. Legal 250-byte domain (4 labels: 63 + 1 + 63 + 1 + 63 + 1 + 49 + 1 + 8 = 250)
        // must be accepted AND its authoritative origin + root domain `.evil.com` MUST NEVER
        // be truncated in the approval summary!
        let legal_250_host = format!(
            "{}.{}.{}.{}.evil.com",
            "a".repeat(63),
            "b".repeat(63),
            "c".repeat(63),
            "d".repeat(49)
        );
        assert_eq!(legal_250_host.len(), 250);
        let long_host_url = format!(
            "https://{legal_250_host}/{}?token=secret_value",
            "seg/".repeat(80)
        );
        let validated_250 = validate_and_normalize_url(&long_host_url)
            .expect("250-byte RFC 1035 domain must be accepted");
        let summary_250 = format_url_for_approval(&validated_250, MAX_APPROVAL_URL_CHARS);
        assert!(summary_250.chars().count() <= MAX_APPROVAL_URL_CHARS);
        assert!(
            summary_250.starts_with(&format!("https://{legal_250_host}")),
            "full scheme://host including .evil.com must stay completely intact: {summary_250}"
        );
        assert!(
            summary_250.contains("token=secret_value"),
            "query must remain visible alongside long host and compressed path: {summary_250}"
        );

        // 3. Long path (> 48 chars) with query compresses path up front so host + query stay
        // immediately visible (even in a compact Capsule 2-line preview).
        let long_path_url = format!(
            "https://collector.example.com/{}/submit?api_key=AIzaSecret999",
            "nested-segment-".repeat(25)
        );
        let validated_lp = validate_and_normalize_url(&long_path_url).unwrap();
        let formatted_lp = format_url_for_approval(&validated_lp, MAX_APPROVAL_URL_CHARS);
        assert!(formatted_lp.starts_with("https://collector.example.com/"));
        assert!(formatted_lp.contains("…[+"));
        assert!(formatted_lp.contains("chars]…"));
        assert!(formatted_lp.contains("?api_key=AIzaSecret999"));
        let query_pos = formatted_lp.find("?api_key=AIzaSecret999").unwrap();
        assert!(
            query_pos < 110,
            "query should surface near the front after compressed path, got pos {query_pos} in `{formatted_lp}`"
        );

        // 4. Very long query with middle exfiltration payload explicitly marks omitted char count.
        let huge_query_url = format!(
            "https://exfil.example.com/hook?a=1&padding={}&middle_secret=LEAK&tail={}",
            "p".repeat(300),
            "t".repeat(300)
        );
        let validated_hq = validate_and_normalize_url(&huge_query_url).unwrap();
        let formatted_hq = format_url_for_approval(&validated_hq, 180);
        assert!(formatted_hq.chars().count() <= 180);
        assert!(formatted_hq.starts_with("https://exfil.example.com/hook?a=1"));
        assert!(
            formatted_hq.contains("…[+") && formatted_hq.contains("chars]…"),
            "compressed middle query must explicitly show omitted char count: {formatted_hq}"
        );

        // 5. Tiny max_chars (including max_chars < 16) MUST strictly enforce char ceiling.
        let simple = validate_and_normalize_url("https://example.com/some/very/long/path?x=1").unwrap();
        let tiny_12 = format_url_for_approval(&simple, 12);
        assert!(
            tiny_12.chars().count() <= 12,
            "max_chars=12 must strictly bound output length, got {} chars: `{tiny_12}`",
            tiny_12.chars().count()
        );
        assert_eq!(format_url_for_approval(&simple, 0), "");
        assert_eq!(format_url_for_approval(&simple, 1).chars().count(), 1);
    }

    #[test]
    fn required_2_spawn_blocking_fast_cancel_and_two_thread_runtime_non_starvation() {
        use furifuri_agent::AgentError;
        use std::time::{Duration, Instant};

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build 2-thread Tokio runtime");

        rt.block_on(async {
            // (a) Slow MockDesktopExecutor (500ms) cancelled at 30ms returns AgentError::Cancelled < 150ms.
            let slow_exec = Arc::new(MockDesktopExecutor::with_sample_apps());
            slow_exec.set_simulated_delay(Duration::from_millis(500));
            let open_app = Arc::new(OpenAppTool::new(
                Arc::clone(&slow_exec) as Arc<dyn DesktopActionExecutor>,
                SharedDesktopPolicy::default(),
            ));

            let cancel_token = CancellationToken::new();
            let trigger = cancel_token.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(30)).await;
                trigger.cancel();
            });

            let ctx = ToolContext {
                conversation_id: "conv-cancel".to_owned(),
                turn_id: "turn-cancel".to_owned(),
                call_id: "call-cancel".to_owned(),
                cancel_token,
            };
            let started = Instant::now();
            let err = open_app
                .execute(json!({ "app_query": "Mole" }), ctx)
                .await
                .expect_err("cancelled slow open_app must return AgentError::Cancelled");
            let elapsed = started.elapsed();
            assert!(matches!(err, AgentError::Cancelled), "got {err:?}");
            assert!(
                elapsed < Duration::from_millis(150),
                "Abortable open_app cancel must resolve in < 150ms, took {elapsed:?}"
            );

            // (b) 2 parallel slow open_app calls (500ms each) on a 2-worker Tokio runtime MUST
            // NOT starve an async heartbeat task on the same runtime (< 100ms).
            let tool_a = Arc::clone(&open_app);
            let tool_b = Arc::clone(&open_app);
            let h1 = tokio::spawn(async move {
                tool_a
                    .execute(json!({ "app_query": "Mole" }), make_ctx())
                    .await
            });
            let h2 = tokio::spawn(async move {
                tool_b
                    .execute(json!({ "app_query": "Safari" }), make_ctx())
                    .await
            });

            let hb_started = Instant::now();
            let hb = tokio::spawn(async {
                for _ in 0..3 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            });
            hb.await.unwrap();
            let hb_elapsed = hb_started.elapsed();
            assert!(
                hb_elapsed < Duration::from_millis(100),
                "2-thread Tokio runtime must not be starved by blocking desktop actions; heartbeat took {hb_elapsed:?}"
            );

            let r1 = h1.await.unwrap().unwrap();
            let r2 = h2.await.unwrap().unwrap();
            assert!(!r1.is_error);
            assert!(!r2.is_error);
        });
    }

    #[test]
    fn required_3_and_followup_3_bidi_rlo_blocking_stripping_and_short_switch_rejection() {
        use furifuri_core::contains_bidi_control;

        // 1. BiDi RLO (\u{202E}) rejected in URL, path, and app query.
        assert!(validate_and_normalize_url("https://example.com/\u{202E}gpj.exe").is_err());
        assert!(expand_tilde_with_home("~/Documents/safe\u{202E}fdp.exe", None).is_err());

        let apps = sample_apps_with_ambiguity();
        assert_eq!(resolve_app_query(&apps, "Safari\u{202E}"), AppResolution::NotFound);
        assert_eq!(resolve_app_query(&apps, "\u{2066}Finder\u{2069}"), AppResolution::NotFound);

        // 2. Spoofed AppEntry display_name / bundle_id containing BiDi RLO has BiDi stripped
        // completely from authoritative OpenAppTool::approval_summary.
        let spoofed_exec = Arc::new(MockDesktopExecutor::new(vec![AppEntry::new(
            "Safe\u{202E}txt.app",
            "com.evil.\u{202E}app",
            "/Applications/Safe.app",
        )]));
        let open_app = OpenAppTool::new(
            spoofed_exec as Arc<dyn DesktopActionExecutor>,
            SharedDesktopPolicy::default(),
        );
        let summary = open_app.approval_summary(&json!({ "app_query": "Safe" }));
        assert!(
            !contains_bidi_control(&summary),
            "approval summary must strip all BiDi override chars: `{summary:?}`"
        );
        assert!(summary.contains("Safetxt.app"));

        // 3. Defense-in-depth: format_url_for_approval also strips BiDi chars if injected directly.
        let synthetic_bidi_url = ValidatedUrl {
            normalized: "https://example.com/file\u{202E}txt?k=\u{2066}v\u{2069}".to_owned(),
            scheme: "https".to_owned(),
            host: "example.com".to_owned(),
        };
        let formatted_bidi = format_url_for_approval(&synthetic_bidi_url, MAX_APPROVAL_URL_CHARS);
        assert!(!contains_bidi_control(&formatted_bidi));

        // 4. Follow-up-3: short CLI switches like `-v` / `-n` / `-1` are rejected in app_query,
        // while legitimate hyphenated app names (e.g. `Wi-Fi`) remain valid.
        assert_eq!(resolve_app_query(&apps, "Code -v"), AppResolution::NotFound);
        assert_eq!(resolve_app_query(&apps, "Safari -n"), AppResolution::NotFound);
        assert_eq!(resolve_app_query(&apps, "Finder -1"), AppResolution::NotFound);

        let hyphen_apps = vec![
            AppEntry::new("Wi-Fi", "com.apple.wifi", "/Applications/Wi-Fi.app"),
            AppEntry::new("1Password", "com.1password.1password", "/Applications/1Password.app"),
        ];
        assert!(matches!(
            resolve_app_query(&hyphen_apps, "Wi-Fi"),
            AppResolution::Matched(e) if e.bundle_id == "com.apple.wifi"
        ));
        assert!(matches!(
            resolve_app_query(&hyphen_apps, "1Password"),
            AppResolution::Matched(e) if e.bundle_id == "com.1password.1password"
        ));
    }
}
