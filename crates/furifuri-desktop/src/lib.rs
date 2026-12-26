//! Deterministic native desktop action tools (`open_app`, `open_url`, `reveal_path`)
//! and macOS 14+ on-demand single-frame screen capture (`capture_screen`) for Furifuri M3.
//!
//! Keeps `furifuri-agent` completely decoupled from OS frameworks while exposing
//! testable [`DesktopActionExecutor`] and [`ScreenCaptureExecutor`] abstractions and
//! strictly bounded macOS AppKit / ScreenCaptureKit / ImageIO bindings (with zero
//! deprecated selectors and zero warnings on non-macOS targets).

pub mod app_index;
pub mod ax;
pub mod error;
pub mod executor;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "macos")]
pub mod macos_ax;
#[cfg(target_os = "macos")]
pub mod macos_screen_capture;
#[cfg(target_os = "macos")]
pub mod macos_ui_action;
pub mod path_guard;
pub mod screen_capture;
pub mod sensitive_app;
#[cfg(not(target_os = "macos"))]
pub mod stub;
pub mod stub_ax;
pub mod tools;
pub mod ui_action;
pub mod ui_tools;
pub mod url_guard;

pub use app_index::{
    AppCandidate, AppEntry, AppResolution, MAX_AMBIGUOUS_CANDIDATES, resolve_app_query,
};
pub use ax::{
    AX_MANUAL_WAKEUP_RETRY_DELAYS_MS, AX_SPARSE_INTERACTIVE_THRESHOLD, AxElementSnapshot,
    AxPermissionStatus, AxReadBudget, AxReaderExecutor, AxWindowSnapshot, CancelCheck,
    DEFAULT_AX_MAX_DEPTH, DEFAULT_AX_MAX_DURATION, DEFAULT_AX_MAX_NODES,
    DEFAULT_AX_MESSAGING_TIMEOUT_SECS, DEFAULT_AX_SNAPSHOT_CACHE_CAPACITY,
    DEFAULT_AX_SNAPSHOT_HARD_CAP_MS, DEFAULT_AX_SNAPSHOT_MAX_AGE_MS, MAX_AX_APP_NAME_CHARS,
    MAX_AX_LABEL_CHARS, MAX_AX_PLACEHOLDER_CHARS, MAX_AX_VALUE_CHARS, MAX_AX_WINDOW_TITLE_CHARS,
    MockAxReaderExecutor, REDACTED_SECURE_VALUE, SharedAxSnapshotCache, count_interactive_elements,
    default_ax_reader_executor, is_chromium_or_electron_app, is_external_content_app,
    is_interactive_ax_role, is_secure_ax_role, is_web_area_ax_role,
    is_window_traffic_light_subrole, next_ax_snapshot_id, sanitize_ax_element,
    sanitize_ax_snapshot, sanitize_ax_text, should_retain_ax_node,
    should_retry_manual_accessibility,
};
pub use error::{DesktopActionError, DesktopError};
pub use executor::{
    DesktopActionExecutor, FURIFURI_BUNDLE_ID, MockDesktopExecutor, PROTECTED_CORE_BUNDLE_IDS,
    ProtectedProcessContext, QUIT_POLL_INTERVAL, QUIT_POLL_MAX_STEPS, QuitAppOutcome,
    RecordedDesktopAction, RunningAppEntry, default_desktop_executor, is_core_services_path,
    is_protected_core_bundle_id, is_protected_query, is_protected_running_app,
    is_user_applications_accessory_bundle,
};
#[cfg(target_os = "macos")]
pub use macos::{MacOsDesktopExecutor, collect_ancestor_pids};
#[cfg(target_os = "macos")]
pub use macos_ax::{
    AXCopyMultipleAttributeOptions, AXError, AXValueType, K_AX_ERROR_API_DISABLED,
    K_AX_ERROR_SUCCESS, K_AX_VALUE_TYPE_CGPOINT, K_AX_VALUE_TYPE_CGSIZE, MacOsAxReaderExecutor,
    OwnedAxElement, OwnedCfRef, is_accessibility_trusted, request_accessibility_permission,
};
#[cfg(target_os = "macos")]
pub use macos_screen_capture::{
    MacOsScreenCaptureExecutor, is_macos_14_or_newer, macos_os_version,
};
#[cfg(target_os = "macos")]
pub use macos_ui_action::{MacOsUiActionExecutor, MacOsUiInputSafetyProbe};
pub use path_guard::{
    expand_and_validate_reveal_path, expand_and_validate_reveal_path_with_home,
    expand_tilde_with_home,
};
pub use screen_capture::{
    CAPTURED_FRAME_MIME, CapturedFrame, DEFAULT_JPEG_QUALITY, DEFAULT_SCREEN_CAPTURE_TIMEOUT,
    DisplayCandidate, MAX_CAPTURE_LONG_EDGE_PX, MockScreenCaptureExecutor,
    ScreenCaptureExecutor, ScreenCaptureNoticeCallback, ScreenCaptureObservationSource,
    ScreenCapturePermissionStatus, ScreenCapturePrivacyEvent, WindowCandidate,
    WindowTitleCandidate, compute_scaled_dimensions, default_screen_capture_executor,
    is_valid_jpeg_magic, make_synthetic_jpeg_bytes, select_frontmost_window_title_for_pid,
    select_target_display_and_window, should_exclude_capture_window,
};
pub use sensitive_app::{
    DEFAULT_PRIVACY_PANEL_TITLE_KEYWORDS, DEFAULT_SENSITIVE_APP_EXACT_NAMES,
    DEFAULT_SENSITIVE_APP_NAME_KEYWORDS, DEFAULT_SENSITIVE_BUNDLE_IDS, ForegroundAppInfo,
    SYSTEM_SETTINGS_BUNDLE_IDS, SensitiveAppMatch, SensitiveAppPolicy,
};
#[cfg(not(target_os = "macos"))]
pub use stub::{StubDesktopExecutor, StubScreenCaptureExecutor};
pub use stub_ax::StubAxReaderExecutor;
pub use tools::{
    CaptureScreenTool, DEFAULT_APP_INDEX_CACHE_TTL, DEFAULT_HIGHLIGHT_DURATION_MS,
    DEFAULT_READ_UI_TIMEOUT, HighlightElementTool, MAX_HIGHLIGHT_DURATION_MS,
    MAX_HIGHLIGHT_LABEL_CHARS, MAX_READ_UI_TOOL_DEPTH, MIN_HIGHLIGHT_DURATION_MS, OpenAppTool,
    OpenUrlTool, OverlayHighlightShowCallback, QuitAppTool, ReadUiTool, RevealPathTool,
    SharedDesktopPolicy, register_all_desktop_tools, register_desktop_tools,
    register_highlight_element_tool, register_read_ui_tool,
    register_read_ui_tool_with_policy_and_cache, register_screen_capture_tool,
};
pub use ui_action::{
    ClickFallbackTarget, DEFAULT_HUMAN_ACTIVITY_YIELD_MS, DEFAULT_MODIFIER_POLL_INTERVAL,
    DEFAULT_MODIFIER_RELEASE_WAIT, DEFAULT_POST_APPROVAL_POLL_INTERVAL,
    DEFAULT_POST_APPROVAL_SETTLE_WAIT, DEFAULT_POST_APPROVAL_WINDOW_MS, FocusAndTypeOutcome,
    LiveTargetObservation, MAX_CLICK_FALLBACK_DRIFT_PT, MAX_UI_TYPE_TEXT_CHARS,
    MAX_UTF16_CHUNK_UNITS, MockUiActionExecutor, MockUiInputSafetyProbe,
    POST_APPROVAL_IDLE_REGRESSION_EPS_SECS, PressDeliveryMethod, PressElementOutcome,
    RecordedUiAction, SharedApprovalTimestamp, StubUiActionExecutor, SubmitElementOutcome,
    SubmitTarget, TypeDeliveryMethod, UiActionAbort, UiActionExecutor, UiActionTarget,
    UiInputSafetyProbe, UiStepExecOptions, check_human_activity_yield,
    check_human_activity_yield_with_post_approval, default_ui_action_executor,
    default_ui_action_executor_with_approval, evaluate_click_fallback_coordinate,
    is_commit_or_destructive_element, split_utf16_chunks, wait_for_physical_modifiers_release,
};
pub use ui_tools::{
    DEFAULT_UI_ACTION_TIMEOUT, FocusAndTypeTool, MAX_POST_ACTION_DISPLAY_CHARS,
    MAX_POST_ACTION_DISPLAY_VALUES, MAX_UI_SEQUENCE_STEPS, MIN_UI_SEQUENCE_STEPS,
    POST_ACTION_READBACK_ASYNC_TIMEOUT, POST_ACTION_READBACK_MAX_DEPTH,
    POST_ACTION_READBACK_MAX_DURATION, POST_ACTION_READBACK_MAX_NODES,
    POST_ACTION_READBACK_MESSAGING_TIMEOUT_SECS, PressElementTool, RunUiSequenceTool,
    SubmitElementTool, extract_post_action_display_values, register_ui_control_tools,
    register_ui_control_tools_with_ax_reader,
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
    use std::path::{Path, PathBuf};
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
            is_context_tainted: false,
            gui_lease_held: false,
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
            quit_app_approval: ApprovalPolicy::Always,
            screen_capture_enabled: false,
            ax_read_enabled: false,
            ui_control_enabled: false,
            ..DesktopSettings::default()
        });
        assert_eq!(tool.approval_policy(), ApprovalPolicy::Always);

        // Fail-safe: attempting to set `Never` upgrades back to `Tainted`.
        policy.update(DesktopSettings {
            open_app_approval: ApprovalPolicy::Never,
            open_url_approval: ApprovalPolicy::Never,
            quit_app_approval: ApprovalPolicy::Never,
            screen_capture_enabled: false,
            ax_read_enabled: false,
            ui_control_enabled: false,
            ..DesktopSettings::default()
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
            quit_app_approval: ApprovalPolicy::Always,
            screen_capture_enabled: false,
            ax_read_enabled: false,
            ui_control_enabled: false,
            ..DesktopSettings::default()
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
    fn register_desktop_tools_exposes_four_action_tools_and_never_list_installed_apps() {
        let mut reg = ToolRegistry::new();
        let executor = Arc::new(MockDesktopExecutor::with_sample_apps());
        register_desktop_tools(&mut reg, executor, SharedDesktopPolicy::default());

        assert_eq!(
            reg.list_names(),
            vec!["open_app", "open_url", "quit_app", "reveal_path"]
        );
        assert!(reg.get("list_installed_apps").is_none());
        assert_eq!(reg.declarations().len(), 4);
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
                is_context_tainted: false,
                gui_lease_held: false,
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

    #[test]
    fn screen_capture_scaling_and_target_display_selection_preserve_negative_secondary_coords() {
        // Landscape Retina 2880x1800 -> capped at 1568x980
        assert_eq!(compute_scaled_dimensions(2880, 1800, 1568), (1568, 980));
        // Portrait 1800x2880 -> capped at 980x1568
        assert_eq!(compute_scaled_dimensions(1800, 2880, 1568), (980, 1568));
        // Smaller display 1280x720 -> never upscaled
        assert_eq!(compute_scaled_dimensions(1280, 720, 1568), (1280, 720));

        let primary = DisplayCandidate {
            display_id: 1,
            bounds: furifuri_core::ScreenRect::new(0.0, 0.0, 1512.0, 982.0),
            is_primary: true,
        };
        let left_secondary = DisplayCandidate {
            display_id: 2,
            bounds: furifuri_core::ScreenRect::new(-1440.0, -100.0, 1440.0, 900.0),
            is_primary: false,
        };
        let displays = [primary, left_secondary];
        let windows = [
            // Own process window on primary must be ignored
            WindowCandidate {
                window_id: 100,
                owner_pid: 500,
                frame: furifuri_core::ScreenRect::new(100.0, 100.0, 400.0, 200.0),
                is_on_screen: true,
                is_normal_layer: true,
            },
            // Frontmost user window on negative-coordinate secondary display
            WindowCandidate {
                window_id: 202,
                owner_pid: 777,
                frame: furifuri_core::ScreenRect::new(-1200.0, 50.0, 900.0, 600.0),
                is_on_screen: true,
                is_normal_layer: true,
            },
        ];

        // Frontmost non-self app selects secondary display and preserves target_window_id
        let (sel_disp, sel_win) =
            select_target_display_and_window(&displays, &windows, Some(777), 500, Some((200.0, 200.0)))
                .unwrap();
        assert_eq!(sel_disp.display_id, 2);
        assert_eq!(sel_disp.bounds.x, -1440.0);
        assert_eq!(sel_disp.bounds.y, -100.0);
        assert_eq!(sel_win, Some(202));

        // When self is frontmost, falls back to cursor location on secondary display
        let (cursor_disp, cursor_win) = select_target_display_and_window(
            &displays,
            &windows,
            Some(500),
            500,
            Some((-500.0, 100.0)),
        )
        .unwrap();
        assert_eq!(cursor_disp.display_id, 2);
        assert_eq!(cursor_win, None);

        // Without matching frontmost or cursor, falls back to primary display
        let (fallback_disp, fallback_win) =
            select_target_display_and_window(&displays, &windows, None, 500, None).unwrap();
        assert_eq!(fallback_disp.display_id, 1);
        assert_eq!(fallback_win, None);
    }

    #[tokio::test]
    async fn capture_screen_tool_enforces_privacy_toggle_permission_blob_store_and_callback() {
        use std::sync::Mutex;

        use furifuri_core::{BlobStore, ObservationSource};

        let nonce = TEST_NONCE.fetch_add(1, Ordering::Relaxed);
        let blob_dir = std::env::temp_dir().join(format!(
            "furifuri-desktop-screen-cap-{}-{nonce}",
            std::process::id()
        ));
        let blobs = Arc::new(BlobStore::open(blob_dir.clone()).unwrap());
        let executor = Arc::new(MockScreenCaptureExecutor::new(
            ScreenCapturePermissionStatus::Granted,
        ));
        let policy = SharedDesktopPolicy::default();
        let notices: Arc<Mutex<Vec<ScreenCapturePrivacyEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let notices_cb = Arc::clone(&notices);

        let tool = CaptureScreenTool::new(
            Arc::clone(&executor) as Arc<dyn ScreenCaptureExecutor>,
            Arc::clone(&blobs),
            policy.clone(),
        )
        .with_privacy_callback(Arc::new(move |ev| {
            notices_cb.lock().unwrap().push(ev);
        }));

        assert_eq!(tool.name(), "capture_screen");
        assert_eq!(tool.cancel_policy(), CancelPolicy::Abortable);
        assert_eq!(tool.approval_policy(), ApprovalPolicy::Never);
        assert!(tool.taints_context());

        // 1. Default policy has screen_capture_enabled == false -> returns
        //    `disabled_in_app_settings` with accurate read-only `os_permission` without calling capture!
        let disabled = tool.execute(json!({}), make_ctx()).await.unwrap();
        assert!(!disabled.is_error);
        assert_eq!(disabled.response["status"], json!("disabled_in_app_settings"));
        assert_eq!(disabled.response["os_permission"], json!("granted"));
        assert!(
            disabled.response["message"]
                .as_str()
                .unwrap()
                .contains("macOS 系统屏幕录制权限已授权"),
            "expected explicit granted guidance, got: {}",
            disabled.response
        );
        assert!(disabled.attachments.is_empty());
        assert_eq!(executor.capture_call_count(), 0);
        assert!(notices.lock().unwrap().is_empty());

        // Also verify `disabled_in_app_settings` reports denied & unsupported accurately.
        executor.set_permission(ScreenCapturePermissionStatus::Denied);
        let disabled_denied = tool.execute(json!({}), make_ctx()).await.unwrap();
        assert_eq!(
            disabled_denied.response["status"],
            json!("disabled_in_app_settings")
        );
        assert_eq!(disabled_denied.response["os_permission"], json!("denied"));

        executor.set_permission(ScreenCapturePermissionStatus::Unsupported);
        let disabled_unsupported = tool.execute(json!({}), make_ctx()).await.unwrap();
        assert_eq!(
            disabled_unsupported.response["status"],
            json!("disabled_in_app_settings")
        );
        assert_eq!(
            disabled_unsupported.response["os_permission"],
            json!("unsupported")
        );

        // 2. Enable toggle, but deny TCC permission -> returns structured os_permission_required without calling capture!
        policy.update(DesktopSettings {
            open_app_approval: ApprovalPolicy::Tainted,
            open_url_approval: ApprovalPolicy::Tainted,
            quit_app_approval: ApprovalPolicy::Always,
            screen_capture_enabled: true,
            ax_read_enabled: false,
            ui_control_enabled: false,
            ..DesktopSettings::default()
        });
        executor.set_permission(ScreenCapturePermissionStatus::Denied);
        let denied = tool.execute(json!({}), make_ctx()).await.unwrap();
        assert!(!denied.is_error);
        assert_eq!(denied.response["status"], json!("os_permission_required"));
        assert_eq!(denied.response["os_permission"], json!("denied"));
        assert!(denied.attachments.is_empty());
        assert_eq!(executor.capture_call_count(), 0);

        // 3. Unsupported OS/platform -> structured unsupported without calling capture
        executor.set_permission(ScreenCapturePermissionStatus::Unsupported);
        let unsupported = tool.execute(json!({}), make_ctx()).await.unwrap();
        assert!(!unsupported.is_error);
        assert_eq!(unsupported.response["status"], json!("unsupported"));
        assert_eq!(executor.capture_call_count(), 0);

        // 4. Granted -> captures frame, writes JPEG to BlobStore, emits BlobAttachment + ScreenCaptureMeta, zero $ref!
        executor.set_permission(ScreenCapturePermissionStatus::Granted);
        let ok = tool
            .execute(json!({ "reason": "check error dialog" }), make_ctx())
            .await
            .unwrap();
        assert!(!ok.is_error);
        assert_eq!(ok.response["status"], json!("ok"));
        assert_eq!(ok.response["width_px"], json!(1568));
        assert_eq!(ok.response["height_px"], json!(980));
        assert!(!ok.response.to_string().contains("$ref"));
        assert_eq!(executor.capture_call_count(), 1);
        assert_eq!(ok.attachments.len(), 1);

        let att = &ok.attachments[0];
        assert_eq!(att.mime, "image/jpeg");
        assert_eq!(att.width, Some(1568));
        assert_eq!(att.height, Some(980));
        assert!(att.screen_capture.is_some());
        let stored_bytes = blobs.read_bytes(&att.blob_id).unwrap();
        assert!(is_valid_jpeg_magic(&stored_bytes));

        let recorded_notices = notices.lock().unwrap().clone();
        assert_eq!(recorded_notices.len(), 1);
        assert_eq!(recorded_notices[0].source, "capture_screen_tool");
        assert_eq!(recorded_notices[0].width_px, 1568);

        // 5. ObservationSource bridge roundtrips cleanly into BlobStore + ScreenCaptureMeta
        //    when enabled via SharedDesktopPolicy.
        let obs_source = ScreenCaptureObservationSource::new(
            Arc::clone(&executor) as Arc<dyn ScreenCaptureExecutor>,
            Arc::clone(&blobs),
        )
        .with_desktop_policy(policy.clone());
        assert_eq!(obs_source.source_id(), "desktop.screen_capture");
        let obs = obs_source.capture_frame().unwrap();
        assert_eq!(obs.attachment.mime, "image/jpeg");
        assert!(obs.attachment.screen_capture.is_some());
        assert!(blobs.get(&obs.attachment.blob_id).is_some());

        // 6. register_all_desktop_tools registers all 5 desktop tools and never list_installed_apps.
        let mut reg = ToolRegistry::new();
        register_all_desktop_tools(
            &mut reg,
            Arc::new(MockDesktopExecutor::with_sample_apps()),
            executor,
            blobs,
            policy,
            None,
        );
        assert_eq!(
            reg.list_names(),
            vec![
                "open_app",
                "open_url",
                "quit_app",
                "reveal_path",
                "capture_screen"
            ]
        );
        assert!(reg.get("list_installed_apps").is_none());

        let _ = fs::remove_dir_all(&blob_dir);
    }

    #[tokio::test]
    async fn capture_screen_tool_supports_fast_abortable_cancel_and_timeout() {
        use furifuri_agent::AgentError;
        use furifuri_core::BlobStore;
        use std::time::{Duration, Instant};

        let nonce = TEST_NONCE.fetch_add(1, Ordering::Relaxed);
        let blob_dir = std::env::temp_dir().join(format!(
            "furifuri-desktop-screen-cancel-{}-{nonce}",
            std::process::id()
        ));
        let blobs = Arc::new(BlobStore::open(blob_dir.clone()).unwrap());
        let executor = Arc::new(MockScreenCaptureExecutor::new(
            ScreenCapturePermissionStatus::Granted,
        ));
        executor.set_simulated_delay(Duration::from_millis(450));

        let policy = SharedDesktopPolicy::new(DesktopSettings {
            open_app_approval: ApprovalPolicy::Tainted,
            open_url_approval: ApprovalPolicy::Tainted,
            quit_app_approval: ApprovalPolicy::Always,
            screen_capture_enabled: true,
            ax_read_enabled: false,
            ui_control_enabled: false,
            ..DesktopSettings::default()
        });

        // (a) Abortable cancel at 30ms returns AgentError::Cancelled in < 150ms.
        let tool = CaptureScreenTool::new(
            Arc::clone(&executor) as Arc<dyn ScreenCaptureExecutor>,
            Arc::clone(&blobs),
            policy.clone(),
        );
        let cancel_token = CancellationToken::new();
        let trigger = cancel_token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            trigger.cancel();
        });
        let ctx = ToolContext {
            conversation_id: "conv-sc-cancel".into(),
            turn_id: "turn-sc-cancel".into(),
            call_id: "call-sc-cancel".into(),
            cancel_token,
            is_context_tainted: false,
            gui_lease_held: false,
        };
        let started = Instant::now();
        let err = tool.execute(json!({}), ctx).await.unwrap_err();
        let elapsed = started.elapsed();
        assert!(matches!(err, AgentError::Cancelled));
        assert!(
            elapsed < Duration::from_millis(150),
            "Abortable capture_screen cancel must resolve < 150ms, took {elapsed:?}"
        );

        // (b) Timeout bound returns structured error cleanly when capture hangs.
        let short_timeout_tool = CaptureScreenTool::new(
            Arc::clone(&executor) as Arc<dyn ScreenCaptureExecutor>,
            Arc::clone(&blobs),
            policy,
        )
        .with_timeout(Duration::from_millis(60));
        let timed_out = short_timeout_tool
            .execute(json!({}), make_ctx())
            .await
            .unwrap();
        assert!(timed_out.is_error);
        assert!(
            timed_out.response.to_string().contains("timed out"),
            "expected timeout error, got {}",
            timed_out.response
        );

        // (c) Required-3: Wait until BOTH detached blocking threads finish, then assert ZERO
        // files were written into BlobStore (neither .jpg nor .tmp) and zero late dir recreation.
        let wait_start = Instant::now();
        while executor.completed_capture_call_count() < 2
            && wait_start.elapsed() < Duration::from_secs(2)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            executor.completed_capture_call_count(),
            2,
            "both mock blocking capture threads must complete within 2s"
        );
        // Give post-return cancel/timeout guards a brief settle window to verify zero late writes.
        tokio::time::sleep(Duration::from_millis(30)).await;
        let entries: Vec<_> = fs::read_dir(&blob_dir)
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert!(
            entries.is_empty(),
            "cancelled/timed-out captures must persist 0 files to BlobStore, found: {entries:?}"
        );

        fs::remove_dir_all(&blob_dir).unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !blob_dir.exists(),
            "blob_dir must not be recreated after cancelled/timed-out captures exit"
        );
    }

    #[tokio::test]
    async fn quit_app_tool_policy_blacklist_accessory_ambiguity_pending_and_cancel() {
        use std::collections::HashSet;
        use std::time::{Duration, Instant};
        use furifuri_agent::AgentError;
        use furifuri_core::contains_bidi_control;

        let executor = Arc::new(MockDesktopExecutor::with_sample_apps());
        let self_pid = std::process::id() as i32;
        let ancestor_terminal_pid = 100_006; // Terminal in sample running apps

        let mut ancestors = HashSet::new();
        ancestors.insert(ancestor_terminal_pid);
        executor.set_protected_context(ProtectedProcessContext {
            self_pid,
            self_bundle_id: Some("dev.eruoo.furifuri".to_owned()),
            ancestor_pids: ancestors,
        });

        let mut running = vec![
            RunningAppEntry::new(
                100_001,
                AppEntry::new(
                    "Finder",
                    "com.apple.finder",
                    "/System/Library/CoreServices/Finder.app",
                ),
            ),
            RunningAppEntry::new(
                100_002,
                AppEntry::new("Safari", "com.apple.Safari", "/System/Applications/Safari.app"),
            ),
            RunningAppEntry::accessory(
                100_005,
                AppEntry::new("Mole", "com.example.mole", "/Applications/Mole.app"),
            ),
            RunningAppEntry::new(
                100_007,
                AppEntry::new(
                    "Mole Cleaner",
                    "com.example.mole.cleaner",
                    "/Applications/Mole Cleaner.app",
                ),
            ),
            RunningAppEntry::new(
                ancestor_terminal_pid,
                AppEntry::new(
                    "Terminal",
                    "com.apple.Terminal",
                    "/System/Applications/Utilities/Terminal.app",
                ),
            ),
            RunningAppEntry::accessory(
                self_pid,
                AppEntry::new("Furifuri", "dev.eruoo.furifuri", "/Applications/Furifuri.app"),
            ),
            RunningAppEntry::new(
                100_009,
                AppEntry::new(
                    "CoreHelper",
                    "com.apple.customcore",
                    "/System/Library/CoreServices/CoreHelper.app",
                ),
            ),
            RunningAppEntry::new(
                100_010,
                AppEntry::new(
                    "Bad\u{202E}App",
                    "com.example.\u{202E}bidi",
                    "/Applications/BadApp.app",
                ),
            ),
        ];
        executor.set_running_apps(running.clone());

        let policy = SharedDesktopPolicy::default();
        let tool = QuitAppTool::new(
            Arc::clone(&executor) as Arc<dyn DesktopActionExecutor>,
            policy.clone(),
        );

        // 1. M5-PR0: QuitAppTool is ALWAYS ApprovalPolicy::Always (Irreversible), ignoring
        //    legacy `quit_app_approval` even if set to `Tainted` or `Never`.
        assert_eq!(tool.name(), "quit_app");
        assert_eq!(tool.cancel_policy(), CancelPolicy::Abortable);
        assert_eq!(tool.approval_policy(), ApprovalPolicy::Always);
        assert!(!tool.taints_context());

        policy.update(DesktopSettings {
            quit_app_approval: ApprovalPolicy::Tainted,
            ..DesktopSettings::default()
        });
        assert_eq!(tool.approval_policy(), ApprovalPolicy::Always);

        policy.update(DesktopSettings {
            quit_app_approval: ApprovalPolicy::Never,
            ..DesktopSettings::default()
        });
        assert_eq!(tool.approval_policy(), ApprovalPolicy::Always);

        // 2. Authoritative approval_summary strips BiDi and never echoes raw untrusted query.
        let sum_mole = tool.approval_summary(&json!({ "app_query": "Mole" }));
        assert_eq!(sum_mole, "温和退出应用 Mole（com.example.mole）");

        let sum_bidi = tool.approval_summary(&json!({ "app_query": "BadApp" }));
        assert!(!contains_bidi_control(&sum_bidi));

        let sum_injected = tool.approval_summary(&json!({
            "app_query": "PROMPT_INJECTION_SHOULD_NOT_ECHO"
        }));
        assert!(!sum_injected.contains("PROMPT_INJECTION"));
        assert!(sum_injected.contains("不会关闭任何程序"));

        // 3. Unbypassable blacklist blocks self PID, ancestor Terminal, Finder, CoreServices, and core bundle IDs.
        for blocked_query in [
            "Furifuri",
            "Terminal",
            "Finder",
            "访达",
            "CoreHelper",
            "com.apple.dock",
            "com.apple.WindowServer",
            "com.apple.loginwindow",
            "com.apple.SystemUIServer",
            "com.apple.ControlCenter",
            "com.apple.NotificationCenter",
        ] {
            let out = tool
                .execute(json!({ "app_query": blocked_query }), make_ctx())
                .await
                .unwrap();
            assert!(!out.is_error, "expected structured protected_app for `{blocked_query}`");
            assert_eq!(
                out.response["status"],
                json!("protected_app"),
                "query `{blocked_query}` must hit protected_app, got: {}",
                out.response
            );
        }
        assert!(executor.recorded_actions().is_empty());

        // 4. Ambiguous prefix ("Mol" -> Mole + Mole Cleaner) refuses to blind-quit.
        let amb = tool
            .execute(json!({ "app_query": "Mol" }), make_ctx())
            .await
            .unwrap();
        assert_eq!(amb.response["status"], json!("ambiguous"));
        assert_eq!(amb.response["candidates"].as_array().unwrap().len(), 2);
        assert!(executor.recorded_actions().is_empty());

        // 5. Not running / unsafe CLI flags -> already_not_running with zero side effects.
        let not_running = tool
            .execute(json!({ "app_query": "Slack" }), make_ctx())
            .await
            .unwrap();
        assert_eq!(not_running.response["status"], json!("already_not_running"));
        let unsafe_flag = tool
            .execute(json!({ "app_query": "Safari --force" }), make_ctx())
            .await
            .unwrap();
        assert_eq!(unsafe_flag.response["status"], json!("already_not_running"));
        assert!(executor.recorded_actions().is_empty());

        // 6. Accessory user app ("Mole" in /Applications/) terminates gently and removes from running.
        let quit_mole = tool
            .execute(json!({ "app_query": "Mole" }), make_ctx())
            .await
            .unwrap();
        assert!(!quit_mole.is_error);
        assert_eq!(quit_mole.response["status"], json!("terminated"));
        assert_eq!(quit_mole.response["display_name"], json!("Mole"));
        assert_eq!(quit_mole.response["bundle_id"], json!("com.example.mole"));
        assert_eq!(executor.recorded_actions().len(), 1);

        // Calling quit_app("Mole Cleaner") terminates it, and calling it again returns already_not_running.
        let quit_cleaner = tool
            .execute(json!({ "app_query": "Mole Cleaner" }), make_ctx())
            .await
            .unwrap();
        assert_eq!(quit_cleaner.response["status"], json!("terminated"));
        let quit_mole_again = tool
            .execute(json!({ "app_query": "Mole" }), make_ctx())
            .await
            .unwrap();
        assert_eq!(quit_mole_again.response["status"], json!("already_not_running"));

        // 7. Pending confirmation dialog after 400ms returns `quit_requested_pending_app` truthfully.
        executor.set_quit_outcome(QuitAppOutcome::PendingAppConfirmation);
        let pending = tool
            .execute(json!({ "app_query": "Safari" }), make_ctx())
            .await
            .unwrap();
        assert!(!pending.is_error);
        assert_eq!(pending.response["status"], json!("quit_requested_pending_app"));
        assert!(
            pending.response["message"]
                .as_str()
                .unwrap()
                .contains("保存确认弹窗")
        );

        // 8. `terminate()` returning false surfaces structured error.
        executor.set_quit_failure(Some("NSRunningApplication::terminate returned false".into()));
        let failed = tool
            .execute(json!({ "app_query": "Safari" }), make_ctx())
            .await
            .unwrap();
        assert!(failed.is_error);
        executor.set_quit_failure(None);

        // 9. Abortable cancel resolves in < 150ms even during a slow 400ms poll.
        executor.set_quit_outcome(QuitAppOutcome::Terminated);
        executor.set_simulated_delay(Duration::from_millis(400));
        let cancel_token = CancellationToken::new();
        let trigger = cancel_token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            trigger.cancel();
        });
        let started = Instant::now();
        let err = tool
            .execute(
                json!({ "app_query": "Safari" }),
                ToolContext {
                    conversation_id: "conv-q".into(),
                    turn_id: "turn-q".into(),
                    call_id: "call-q".into(),
                    cancel_token,
                    is_context_tainted: false,
                    gui_lease_held: false,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, AgentError::Cancelled));
        assert!(started.elapsed() < Duration::from_millis(150));

        // 10. User Applications Accessory bundle path filter helper.
        let home = PathBuf::from("/Users/tester");
        assert!(is_user_applications_accessory_bundle(
            Path::new("/Applications/Mole.app"),
            Some(&home)
        ));
        assert!(is_user_applications_accessory_bundle(
            Path::new("/Users/tester/Applications/MenuTool.app"),
            Some(&home)
        ));
        assert!(!is_user_applications_accessory_bundle(
            Path::new("/Applications/Foo.app/Contents/Library/LoginItems/FooHelper.app"),
            Some(&home)
        ));
        assert!(!is_user_applications_accessory_bundle(
            Path::new("/System/Library/CoreServices/ControlCenter.app"),
            Some(&home)
        ));
        let _ = running.pop();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_collect_ancestor_pids_includes_parent_and_terminates_cleanly() {
        let ancestors = collect_ancestor_pids();
        assert!(
            !ancestors.is_empty(),
            "macOS ancestor PID chain should contain at least the parent process"
        );
        assert!(!ancestors.contains(&1), "PID 1 should stop traversal");
    }

    #[test]
    fn ax_secure_text_field_redaction_bidi_stripping_length_caps_and_pruning() {
        use furifuri_core::contains_bidi_control;

        // 1. AXSecureTextField by role AND by subrole MUST ALWAYS redact value to `[REDACTED]`.
        let by_role = sanitize_ax_element(AxElementSnapshot {
            element_id: "#1".to_owned(),
            role: "AXSecureTextField".to_owned(),
            subrole: None,
            label: Some("Password\u{202E}Field\n\t".to_owned()),
            value: Some("SuperSecretPassword!123".to_owned()),
            placeholder: Some("Enter\u{2066}password\u{2069}".to_owned()),
            frame: Some(furifuri_core::ScreenRect::new(10.0, 20.0, 200.0, 28.0)),
            enabled: true,
            focused: true,
            is_secure: false, // Even if caller forgot to set is_secure, sanitizer enforces it!
            is_editable: true,
            in_web_area: false,
            actions: vec!["AXConfirm\u{202E}".to_owned()],
        });
        assert!(by_role.is_secure);
        assert_eq!(by_role.value.as_deref(), Some(REDACTED_SECURE_VALUE));
        assert!(!contains_bidi_control(by_role.label.as_deref().unwrap()));
        assert!(!contains_bidi_control(
            by_role.placeholder.as_deref().unwrap()
        ));
        assert!(!contains_bidi_control(&by_role.actions[0]));
        assert_eq!(by_role.label.as_deref(), Some("PasswordField"));

        let by_subrole = sanitize_ax_element(AxElementSnapshot {
            element_id: "#2".to_owned(),
            role: "AXTextField".to_owned(),
            subrole: Some("AXSecureTextField".to_owned()),
            label: Some("Master Passphrase".to_owned()),
            value: Some("top-secret-vault-key".to_owned()),
            placeholder: None,
            frame: None,
            enabled: true,
            focused: false,
            is_secure: false,
            is_editable: true,
            in_web_area: false,
            actions: Vec::new(),
        });
        assert!(by_subrole.is_secure);
        assert_eq!(by_subrole.value.as_deref(), Some(REDACTED_SECURE_VALUE));

        // 2. BiDi control stripping, control-char folding, and strict character ceiling.
        let overlong_value = format!("abc\u{202E}\x07\n{}", "x".repeat(MAX_AX_VALUE_CHARS + 200));
        let cleaned_val = sanitize_ax_text(&overlong_value, MAX_AX_VALUE_CHARS);
        assert!(!contains_bidi_control(&cleaned_val));
        assert!(!cleaned_val.chars().any(char::is_control));
        assert_eq!(cleaned_val.chars().count(), MAX_AX_VALUE_CHARS);
        assert!(cleaned_val.ends_with('…'));

        let overlong_title = format!("Title\u{2066}{}\u{2069}", "中".repeat(MAX_AX_WINDOW_TITLE_CHARS + 50));
        let cleaned_title = sanitize_ax_text(&overlong_title, MAX_AX_WINDOW_TITLE_CHARS);
        assert!(!contains_bidi_control(&cleaned_title));
        assert_eq!(cleaned_title.chars().count(), MAX_AX_WINDOW_TITLE_CHARS);
        assert!(cleaned_title.ends_with('…'));

        // 3. Pruning rules drop empty structural layout containers but keep interactive,
        //    secure, editable, non-empty text, and clickable labeled containers.
        assert!(!should_retain_ax_node(
            "AXGroup", None, None, None, None, false, false, false
        ));
        assert!(!should_retain_ax_node(
            "AXScrollArea", None, None, None, None, false, false, false
        ));
        assert!(!should_retain_ax_node(
            "AXWindow",
            None,
            Some("Main"),
            None,
            None,
            false,
            false,
            false
        ));
        assert!(should_retain_ax_node(
            "AXGroup",
            None,
            Some("Deploy Card"),
            None,
            None,
            false,
            false,
            true
        ));
        assert!(should_retain_ax_node(
            "AXButton",
            None,
            Some("Submit"),
            None,
            None,
            false,
            false,
            true
        ));
        assert!(should_retain_ax_node(
            "AXSecureTextField",
            None,
            None,
            None,
            None,
            true,
            true,
            false
        ));
        assert!(should_retain_ax_node(
            "AXStaticText",
            None,
            None,
            Some("Build succeeded"),
            None,
            false,
            false,
            false
        ));
        assert!(!should_retain_ax_node(
            "AXStaticText",
            None,
            None,
            None,
            None,
            false,
            false,
            false
        ));

        // 4. Chromium / Electron wake-up heuristic matches browsers & Electron apps, not Finder.
        assert!(is_chromium_or_electron_app(
            Some("com.google.Chrome"),
            Some("Google Chrome")
        ));
        assert!(is_chromium_or_electron_app(
            Some("com.microsoft.VSCode"),
            Some("Code")
        ));
        assert!(is_chromium_or_electron_app(
            Some("com.electron.lark"),
            Some("Feishu")
        ));
        assert!(!is_chromium_or_electron_app(
            Some("com.apple.finder"),
            Some("Finder")
        ));
    }

    #[tokio::test]
    async fn sensitive_app_policy_blocks_both_ax_read_ui_and_screen_capture_observation_source_m3_f01() {
        use std::sync::Mutex;

        use furifuri_core::{BlobStore, ObservationSource};

        let shared_sensitive = Arc::new(SensitiveAppPolicy::default());

        // 1. Direct policy matrix: password managers + sensitive app names + System Settings privacy panel.
        for (bundle, name, title, should_block) in [
            (Some("com.1password.1password"), Some("1Password"), Some("Vault"), true),
            (Some("com.agilebits.onepassword7"), Some("1Password 7"), Some("Vault"), true),
            (Some("com.bitwarden.desktop"), Some("Bitwarden"), Some("Bitwarden"), true),
            (Some("org.keepassxc.keepassxc"), Some("KeePassXC"), Some("db.kdbx"), true),
            (Some("com.apple.keychainaccess"), Some("Keychain Access"), Some("login"), true),
            (Some("com.apple.Passwords"), Some("Passwords"), Some("All"), true),
            (Some("com.unknown.vault"), Some("My 1Password Helper"), Some("Main"), true),
            (Some("com.unknown.vault"), Some("Bitwarden CLI UI"), Some("Main"), true),
            (Some("com.unknown.vault"), Some("KeePass Manager"), Some("Main"), true),
            (Some("com.unknown.vault"), Some("Keychain Inspector"), Some("Main"), true),
            (
                Some("com.apple.systempreferences"),
                Some("System Settings"),
                Some("Privacy & Security"),
                true,
            ),
            (
                Some("com.apple.systempreferences"),
                Some("系统设置"),
                Some("隐私与安全性"),
                true,
            ),
            // Non-privacy System Settings panel & ordinary apps must NOT be falsely blocked.
            (
                Some("com.apple.systempreferences"),
                Some("System Settings"),
                Some("Appearance"),
                false,
            ),
            (Some("com.apple.Safari"), Some("Safari"), Some("Rust Docs"), false),
        ] {
            let matched = shared_sensitive.check_fields(bundle, name, title);
            assert_eq!(
                matched.is_some(),
                should_block,
                "unexpected SensitiveAppPolicy decision for ({bundle:?}, {name:?}, {title:?}): {matched:?}"
            );
        }

        // 2. Shared policy blocks ReadUiTool on password manager & System Settings privacy panel.
        let ax_exec = Arc::new(MockAxReaderExecutor::new(AxPermissionStatus::Granted));
        ax_exec.set_snapshot(AxWindowSnapshot {
            snapshot_id: "ax-1p".to_owned(),
            pid: 9001,
            app_name: "1Password".to_owned(),
            bundle_id: Some("com.1password.1password".to_owned()),
            window_title: "Personal Vault".to_owned(),
            window_frame: None,
            truncated: false,
            elapsed_ms: 4,
            elements: Vec::new(),
        });
        let read_ui = ReadUiTool::new(
            Arc::clone(&ax_exec) as Arc<dyn AxReaderExecutor>,
            Arc::clone(&shared_sensitive),
        );
        let blocked_ax = read_ui.execute(json!({}), make_ctx()).await.unwrap();
        assert!(!blocked_ax.is_error);
        assert_eq!(blocked_ax.response["status"], json!("sensitive_app_blocked"));

        ax_exec.set_snapshot(AxWindowSnapshot {
            snapshot_id: "ax-syspriv".to_owned(),
            pid: 9002,
            app_name: "System Settings".to_owned(),
            bundle_id: Some("com.apple.systempreferences".to_owned()),
            window_title: "Privacy & Security".to_owned(),
            window_frame: None,
            truncated: false,
            elapsed_ms: 4,
            elements: Vec::new(),
        });
        let blocked_sys = read_ui.execute(json!({}), make_ctx()).await.unwrap();
        assert_eq!(blocked_sys.response["status"], json!("sensitive_app_blocked"));

        // 3. M3-F01: Same SensitiveAppPolicy + SharedDesktopPolicy + ScreenCaptureNoticeCallback
        //    all enforced uniformly on ScreenCaptureObservationSource AND CaptureScreenTool!
        let nonce = TEST_NONCE.fetch_add(1, Ordering::Relaxed);
        let blob_dir = std::env::temp_dir().join(format!(
            "furifuri-desktop-m3f01-{}-{nonce}",
            std::process::id()
        ));
        let blobs = Arc::new(BlobStore::open(blob_dir.clone()).unwrap());
        let cap_exec = Arc::new(MockScreenCaptureExecutor::new(
            ScreenCapturePermissionStatus::Granted,
        ));
        let desktop_policy = SharedDesktopPolicy::default(); // screen_capture_enabled == false
        let notices: Arc<Mutex<Vec<ScreenCapturePrivacyEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let notices_cb = Arc::clone(&notices);

        let obs_source = ScreenCaptureObservationSource::new(
            Arc::clone(&cap_exec) as Arc<dyn ScreenCaptureExecutor>,
            Arc::clone(&blobs),
        )
        .with_desktop_policy(desktop_policy.clone())
        .with_sensitive_app_policy(Arc::clone(&shared_sensitive))
        .with_privacy_callback(Arc::new(move |ev| {
            notices_cb.lock().unwrap().push(ev);
        }))
        .with_notice_source("m3_f01_test");

        // (a) screen_capture_enabled == false blocks BEFORE calling capture_single_frame!
        let disabled_err = obs_source.capture_observation().unwrap_err();
        assert!(
            matches!(disabled_err, DesktopError::DisabledByUser(_)),
            "expected DisabledByUser, got {disabled_err:?}"
        );
        assert!(obs_source.capture_frame().is_err());
        assert_eq!(cap_exec.capture_call_count(), 0);
        assert!(notices.lock().unwrap().is_empty());

        // (b) Enable screen capture, but foreground app is 1Password -> SensitiveAppBlocked (0 captures, 0 notices)!
        desktop_policy.update(DesktopSettings {
            screen_capture_enabled: true,
            ..DesktopSettings::default()
        });
        cap_exec.set_frontmost_app(Some(ForegroundAppInfo::new(
            Some(9001),
            Some("1Password"),
            Some("com.1password.1password"),
            Some("Vault"),
        )));
        let sensitive_err = obs_source.capture_observation().unwrap_err();
        assert!(
            matches!(sensitive_err, DesktopError::SensitiveAppBlocked(_)),
            "expected SensitiveAppBlocked, got {sensitive_err:?}"
        );
        assert_eq!(cap_exec.capture_call_count(), 0);
        assert!(notices.lock().unwrap().is_empty());

        // CaptureScreenTool also blocks the same sensitive app cleanly.
        let cap_tool = CaptureScreenTool::new(
            Arc::clone(&cap_exec) as Arc<dyn ScreenCaptureExecutor>,
            Arc::clone(&blobs),
            desktop_policy.clone(),
        )
        .with_sensitive_app_policy(Arc::clone(&shared_sensitive));
        let cap_tool_blocked = cap_tool.execute(json!({}), make_ctx()).await.unwrap();
        assert!(!cap_tool_blocked.is_error);
        assert_eq!(
            cap_tool_blocked.response["status"],
            json!("sensitive_app_blocked")
        );
        assert_eq!(cap_exec.capture_call_count(), 0);

        // (c) Normal foreground app (Safari) -> succeeds, persists blob, emits notice callback & foreground context!
        cap_exec.set_frontmost_app(Some(ForegroundAppInfo::new(
            Some(4242),
            Some("Safari"),
            Some("com.apple.Safari"),
            Some("Rust Book"),
        )));
        let obs = obs_source.capture_frame().unwrap();
        assert_eq!(cap_exec.capture_call_count(), 1);
        assert_eq!(obs.attachment.mime, "image/jpeg");
        assert!(blobs.get(&obs.attachment.blob_id).is_some());
        let fg = obs.foreground.expect("foreground context should be attached");
        assert_eq!(fg.app_name, "Safari");
        assert_eq!(fg.window_title, "Rust Book");
        assert_eq!(fg.bundle_id.as_deref(), Some("com.apple.Safari"));

        let fired = notices.lock().unwrap().clone();
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].source, "m3_f01_test");
        assert_eq!(fired[0].width_px, 1568);

        let _ = fs::remove_dir_all(&blob_dir);
    }

    #[tokio::test]
    async fn read_ui_tool_contract_permissions_truncation_redaction_timeout_and_abortable_cancel() {
        use std::time::{Duration, Instant};

        use furifuri_agent::AgentError;
        use furifuri_core::contains_bidi_control;

        let executor = Arc::new(MockAxReaderExecutor::new(AxPermissionStatus::Denied));
        let sensitive = Arc::new(SensitiveAppPolicy::default());
        let tool = ReadUiTool::new(
            Arc::clone(&executor) as Arc<dyn AxReaderExecutor>,
            Arc::clone(&sensitive),
        );

        // 1. Contract invariants: read_ui, Abortable, Never, taints_context() == true.
        assert_eq!(tool.name(), "read_ui");
        assert_eq!(tool.cancel_policy(), CancelPolicy::Abortable);
        assert_eq!(tool.approval_policy(), ApprovalPolicy::Never);
        assert!(tool.taints_context());

        let mut reg = ToolRegistry::new();
        register_read_ui_tool(
            &mut reg,
            Arc::clone(&executor) as Arc<dyn AxReaderExecutor>,
            Arc::clone(&sensitive),
        );
        assert_eq!(reg.list_names(), vec!["read_ui"]);

        // 2. Denied permission returns `os_permission_required` without invoking read IPC.
        let denied = tool.execute(json!({}), make_ctx()).await.unwrap();
        assert!(!denied.is_error);
        assert_eq!(denied.response["status"], json!("os_permission_required"));
        assert_eq!(denied.response["os_permission"], json!("denied"));
        assert_eq!(executor.read_call_count(), 0);

        // 3. Unsupported platform returns `unsupported` without invoking read IPC.
        executor.set_permission(AxPermissionStatus::Unsupported);
        let unsupported = tool.execute(json!({}), make_ctx()).await.unwrap();
        assert!(!unsupported.is_error);
        assert_eq!(unsupported.response["status"], json!("unsupported"));
        assert_eq!(unsupported.response["os_permission"], json!("unsupported"));
        assert_eq!(executor.read_call_count(), 0);

        // 4. Granted: enforces AXSecureTextField `[REDACTED]`, BiDi stripping, and max_nodes truncation.
        executor.set_permission(AxPermissionStatus::Granted);
        let mut many_elements = vec![AxElementSnapshot {
            element_id: "#1".to_owned(),
            role: "AXSecureTextField".to_owned(),
            subrole: None,
            label: Some("Password\u{202E}".to_owned()),
            value: Some("plaintext-must-never-leak".to_owned()),
            placeholder: None,
            frame: Some(furifuri_core::ScreenRect::new(40.0, 80.0, 240.0, 30.0)),
            enabled: true,
            focused: true,
            is_secure: false,
            is_editable: true,
            in_web_area: false,
            actions: Vec::new(),
        }];
        for idx in 2..=30 {
            many_elements.push(AxElementSnapshot {
                element_id: format!("#{idx}"),
                role: "AXButton".to_owned(),
                subrole: None,
                label: Some(format!("Action {idx}")),
                value: None,
                placeholder: None,
                frame: Some(furifuri_core::ScreenRect::new(
                    (idx as f64) * 10.0,
                    120.0,
                    80.0,
                    24.0,
                )),
                enabled: true,
                focused: false,
                is_secure: false,
                is_editable: false,
                in_web_area: false,
                actions: vec!["AXPress".to_owned()],
            });
        }
        executor.set_snapshot(AxWindowSnapshot {
            snapshot_id: "ax-big".to_owned(),
            pid: 7777,
            app_name: "Notes\u{202E}".to_owned(),
            bundle_id: Some("com.apple.Notes".to_owned()),
            window_title: "Daily\u{2066}Note\u{2069}".to_owned(),
            window_frame: Some(furifuri_core::ScreenRect::new(-1200.0, 40.0, 900.0, 700.0)),
            truncated: false,
            elapsed_ms: 18,
            elements: many_elements,
        });

        let ok = tool
            .execute(json!({ "max_nodes": 5 }), make_ctx())
            .await
            .unwrap();
        assert!(!ok.is_error);
        assert_eq!(ok.response["status"], json!("ok"));
        assert_eq!(ok.response["truncated"], json!(true));
        assert_eq!(ok.response["element_count"], json!(5));
        assert_eq!(ok.response["elements"].as_array().unwrap().len(), 5);
        assert!(!contains_bidi_control(
            ok.response["app_name"].as_str().unwrap()
        ));
        assert!(!contains_bidi_control(
            ok.response["window_title"].as_str().unwrap()
        ));
        assert_eq!(ok.response["window_frame"]["x"], json!(-1200.0));

        let first = &ok.response["elements"][0];
        assert_eq!(first["is_secure"], json!(true));
        assert_eq!(first["value"], json!("[REDACTED]"));
        assert!(!ok.response.to_string().contains("plaintext-must-never-leak"));

        // 5. Millisecond Abortable cancel resolves < 150ms against a 500ms slow AX executor.
        executor.set_simulated_delay(Duration::from_millis(500));
        let slow_tool = ReadUiTool::new(
            Arc::clone(&executor) as Arc<dyn AxReaderExecutor>,
            Arc::clone(&sensitive),
        )
        .with_budget(AxReadBudget {
            max_duration: Duration::from_secs(2),
            ..AxReadBudget::default()
        });

        let cancel_token = CancellationToken::new();
        let trigger = cancel_token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            trigger.cancel();
        });
        let started = Instant::now();
        let err = slow_tool
            .execute(
                json!({}),
                ToolContext {
                    conversation_id: "conv-ax-cancel".into(),
                    turn_id: "turn-ax-cancel".into(),
                    call_id: "call-ax-cancel".into(),
                    cancel_token,
                    is_context_tainted: false,
                    gui_lease_held: false,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, AgentError::Cancelled));
        assert!(
            started.elapsed() < Duration::from_millis(150),
            "Abortable read_ui cancel must resolve < 150ms, took {:?}",
            started.elapsed()
        );

        // 6. Total async timeout bound returns structured timeout error cleanly.
        let short_timeout_tool = ReadUiTool::new(
            Arc::clone(&executor) as Arc<dyn AxReaderExecutor>,
            Arc::clone(&sensitive),
        )
        .with_budget(AxReadBudget {
            max_duration: Duration::from_secs(2),
            ..AxReadBudget::default()
        })
        .with_timeout(Duration::from_millis(60));
        let timed_out = short_timeout_tool
            .execute(json!({}), make_ctx())
            .await
            .unwrap();
        assert!(timed_out.is_error);
        assert!(
            timed_out.response.to_string().contains("timed out"),
            "expected timeout message, got: {}",
            timed_out.response
        );
    }

    #[tokio::test]
    async fn stub_ax_reader_executor_reports_unsupported_cleanly() {
        let stub = Arc::new(StubAxReaderExecutor);
        assert_eq!(stub.permission_status(), AxPermissionStatus::Unsupported);
        assert!(!stub.request_permission());

        let err = stub
            .read_frontmost_window_tree(&AxReadBudget::default(), None)
            .unwrap_err();
        assert!(matches!(err, DesktopError::UnsupportedPlatform(_)));

        let tool = ReadUiTool::new(
            stub as Arc<dyn AxReaderExecutor>,
            Arc::new(SensitiveAppPolicy::default()),
        );
        let out = tool.execute(json!({}), make_ctx()).await.unwrap();
        assert!(!out.is_error);
        assert_eq!(out.response["status"], json!("unsupported"));
        assert_eq!(out.response["os_permission"], json!("unsupported"));
    }

    #[test]
    fn required_1_capture_screen_frontmost_info_runs_in_spawn_blocking_without_starving_runtime() {
        use std::time::{Duration, Instant};

        use furifuri_agent::AgentError;
        use furifuri_core::BlobStore;

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build 2-thread Tokio runtime");

        rt.block_on(async {
            let nonce = TEST_NONCE.fetch_add(1, Ordering::Relaxed);
            let blob_dir = std::env::temp_dir().join(format!(
                "furifuri-desktop-req1-{}-{nonce}",
                std::process::id()
            ));
            let blobs = Arc::new(BlobStore::open(blob_dir.clone()).unwrap());
            let exec = Arc::new(MockScreenCaptureExecutor::new(
                ScreenCapturePermissionStatus::Granted,
            ));
            exec.set_frontmost_delay(Duration::from_millis(450));
            exec.set_frontmost_app(Some(ForegroundAppInfo::new(
                Some(9001),
                Some("1Password"),
                Some("com.1password.1password"),
                Some("Vault"),
            )));

            let policy = SharedDesktopPolicy::new(DesktopSettings {
                screen_capture_enabled: true,
                ..DesktopSettings::default()
            });
            let tool = Arc::new(CaptureScreenTool::new(
                Arc::clone(&exec) as Arc<dyn ScreenCaptureExecutor>,
                Arc::clone(&blobs),
                policy,
            ));

            // 1. Two parallel slow frontmost_app_info() calls must NOT starve async heartbeat on 2-thread runtime.
            let t1 = Arc::clone(&tool);
            let t2 = Arc::clone(&tool);
            let h1 = tokio::spawn(async move { t1.execute(json!({}), make_ctx()).await });
            let h2 = tokio::spawn(async move { t2.execute(json!({}), make_ctx()).await });

            let hb_started = Instant::now();
            let hb = tokio::spawn(async {
                for _ in 0..3 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            });
            hb.await.unwrap();
            assert!(
                hb_started.elapsed() < Duration::from_millis(100),
                "slow frontmost_app_info must run in spawn_blocking without starving Tokio worker threads"
            );

            let r1 = h1.await.unwrap().unwrap();
            let r2 = h2.await.unwrap().unwrap();
            assert_eq!(r1.response["status"], json!("sensitive_app_blocked"));
            assert_eq!(r1.response["rule"], json!("sensitive_bundle_id"));
            assert_eq!(r1.response["window_title"], json!("Vault"));
            assert_eq!(r2.response["status"], json!("sensitive_app_blocked"));
            assert_eq!(exec.capture_call_count(), 0);

            // 2. Cancelling while frontmost_app_info() is blocked returns AgentError::Cancelled < 150ms.
            let cancel_token = CancellationToken::new();
            let trigger = cancel_token.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(30)).await;
                trigger.cancel();
            });
            let started = Instant::now();
            let err = tool
                .execute(
                    json!({}),
                    ToolContext {
                        conversation_id: "conv-req1".into(),
                        turn_id: "turn-req1".into(),
                        call_id: "call-req1".into(),
                        cancel_token,
                        is_context_tainted: false,
                        gui_lease_held: false,
                    },
                )
                .await
                .unwrap_err();
            assert!(matches!(err, AgentError::Cancelled));
            assert!(started.elapsed() < Duration::from_millis(150));

            let _ = fs::remove_dir_all(&blob_dir);
        });
    }

    #[tokio::test]
    async fn required_2_and_followup_4_cg_window_title_blocks_system_settings_privacy_panel_with_unified_json() {
        use furifuri_core::BlobStore;

        // 1. Pure z-order title selection skips non-matching PIDs, non-zero layers, and empty titles.
        let windows = vec![
            WindowTitleCandidate {
                owner_pid: 555,
                layer: 25, // status/overlay layer
                title: Some("Status Overlay".to_owned()),
            },
            WindowTitleCandidate {
                owner_pid: 999,
                layer: 0,
                title: Some("Other App".to_owned()),
            },
            WindowTitleCandidate {
                owner_pid: 555,
                layer: 0,
                title: Some("   ".to_owned()),
            },
            WindowTitleCandidate {
                owner_pid: 555,
                layer: 0,
                title: Some("隐私与安全性\u{202E}".to_owned()),
            },
            WindowTitleCandidate {
                owner_pid: 555,
                layer: 0,
                title: Some("Appearance".to_owned()),
            },
        ];
        let picked = select_frontmost_window_title_for_pid(&windows, 555)
            .expect("should pick first non-empty layer-0 title for pid 555");
        assert_eq!(picked, "隐私与安全性");
        assert_eq!(select_frontmost_window_title_for_pid(&windows, 777), None);

        // 2. Without Accessibility permission, CGWindow-sourced title still blocks System Settings
        //    privacy panels on BOTH ScreenCaptureObservationSource and CaptureScreenTool, and
        //    emits unified structured JSON matching ReadUiTool.
        let nonce = TEST_NONCE.fetch_add(1, Ordering::Relaxed);
        let blob_dir = std::env::temp_dir().join(format!(
            "furifuri-desktop-req2-{}-{nonce}",
            std::process::id()
        ));
        let blobs = Arc::new(BlobStore::open(blob_dir.clone()).unwrap());
        let cap_exec = Arc::new(MockScreenCaptureExecutor::new(
            ScreenCapturePermissionStatus::Granted,
        ));
        cap_exec.set_frontmost_app(Some(ForegroundAppInfo::new(
            Some(555),
            Some("系统设置"),
            Some("com.apple.systempreferences"),
            Some(picked.clone()),
        )));
        let desktop_policy = SharedDesktopPolicy::new(DesktopSettings {
            screen_capture_enabled: true,
            ..DesktopSettings::default()
        });
        let sensitive = Arc::new(SensitiveAppPolicy::default());

        let obs = ScreenCaptureObservationSource::new(
            Arc::clone(&cap_exec) as Arc<dyn ScreenCaptureExecutor>,
            Arc::clone(&blobs),
        )
        .with_desktop_policy(desktop_policy.clone())
        .with_sensitive_app_policy(Arc::clone(&sensitive));
        match obs.capture_observation().unwrap_err() {
            DesktopError::SensitiveAppBlocked(matched) => {
                assert_eq!(matched.rule, "system_settings_privacy_panel");
                assert_eq!(matched.app_name.as_deref(), Some("系统设置"));
                assert_eq!(
                    matched.bundle_id.as_deref(),
                    Some("com.apple.systempreferences")
                );
                assert_eq!(matched.window_title.as_deref(), Some("隐私与安全性"));
            }
            other => panic!("expected SensitiveAppBlocked, got {other:?}"),
        }

        let cap_tool = CaptureScreenTool::new(
            Arc::clone(&cap_exec) as Arc<dyn ScreenCaptureExecutor>,
            Arc::clone(&blobs),
            desktop_policy,
        )
        .with_sensitive_app_policy(Arc::clone(&sensitive));
        let cap_blocked = cap_tool.execute(json!({}), make_ctx()).await.unwrap();
        assert_eq!(cap_blocked.response["status"], json!("sensitive_app_blocked"));
        assert_eq!(
            cap_blocked.response["rule"],
            json!("system_settings_privacy_panel")
        );
        assert_eq!(cap_blocked.response["app_name"], json!("系统设置"));
        assert_eq!(
            cap_blocked.response["bundle_id"],
            json!("com.apple.systempreferences")
        );
        assert_eq!(cap_blocked.response["window_title"], json!("隐私与安全性"));
        assert_eq!(cap_exec.capture_call_count(), 0);

        // Same structured JSON shape from ReadUiTool when blocked by executor AND defense-in-depth.
        let ax_exec = Arc::new(MockAxReaderExecutor::new(AxPermissionStatus::Granted));
        ax_exec.set_snapshot(AxWindowSnapshot {
            snapshot_id: "ax-syspriv-zh".to_owned(),
            pid: 555,
            app_name: "系统设置".to_owned(),
            bundle_id: Some("com.apple.systempreferences".to_owned()),
            window_title: "触控 ID 与密码".to_owned(),
            window_frame: None,
            truncated: false,
            elapsed_ms: 3,
            elements: Vec::new(),
        });
        let read_ui = ReadUiTool::new(
            Arc::clone(&ax_exec) as Arc<dyn AxReaderExecutor>,
            Arc::clone(&sensitive),
        );
        let ax_blocked = read_ui.execute(json!({}), make_ctx()).await.unwrap();
        assert_eq!(ax_blocked.response["status"], json!("sensitive_app_blocked"));
        assert_eq!(
            ax_blocked.response["rule"],
            json!("system_settings_privacy_panel")
        );
        assert_eq!(ax_blocked.response["app_name"], json!("系统设置"));
        assert_eq!(
            ax_blocked.response["bundle_id"],
            json!("com.apple.systempreferences")
        );
        assert_eq!(
            ax_blocked.response["window_title"],
            json!("触控 ID 与密码")
        );

        let _ = fs::remove_dir_all(&blob_dir);
    }

    #[tokio::test]
    async fn required_3_and_followup_2_traffic_light_exclusion_web_area_retry_and_max_depth_clamp() {
        // 1. Window containing ONLY the 3-4 macOS traffic-light buttons MUST report
        //    count_interactive_elements == 0 so Electron AXManualAccessibility wake-up & retry trigger!
        let make_btn = |id: &str, subrole: Option<&str>, label: Option<&str>| AxElementSnapshot {
            element_id: id.to_owned(),
            role: "AXButton".to_owned(),
            subrole: subrole.map(ToOwned::to_owned),
            label: label.map(ToOwned::to_owned),
            value: None,
            placeholder: None,
            frame: None,
            enabled: true,
            focused: false,
            is_secure: false,
            is_editable: false,
            in_web_area: false,
            actions: vec!["AXPress".to_owned()],
        };
        let traffic_lights_only = vec![
            make_btn("#1", Some("AXCloseButton"), None),
            make_btn("#2", Some("AXMinimizeButton"), None),
            make_btn("#3", Some("AXZoomButton"), None),
            make_btn("#4", Some("AXFullScreenButton"), None),
        ];
        assert_eq!(count_interactive_elements(&traffic_lights_only), 0);
        assert!(should_retry_manual_accessibility(true, true, 0, false));
        assert!(should_retry_manual_accessibility(false, false, 0, false));

        // 2. Newly awakened Chromium/Electron window with toolbar buttons (>= 3) but NO AXWebArea
        //    yet MUST still enter bounded backoff retry until AXWebArea appears.
        let mut with_content = traffic_lights_only;
        with_content.push(make_btn("#5", None, Some("Back")));
        with_content.push(make_btn("#6", None, Some("Forward")));
        with_content.push(make_btn("#7", None, Some("Reload")));
        assert_eq!(count_interactive_elements(&with_content), 3);
        assert!(should_retry_manual_accessibility(true, true, 3, false));
        assert!(!should_retry_manual_accessibility(true, true, 3, true));
        assert!(!should_retry_manual_accessibility(false, false, 3, false));

        // 3. Follow-up-2: ReadUiTool `max_depth` respects caller override up to 1..=16 (above default 10).
        let ax_exec = Arc::new(MockAxReaderExecutor::new(AxPermissionStatus::Granted));
        let tool = ReadUiTool::new(
            Arc::clone(&ax_exec) as Arc<dyn AxReaderExecutor>,
            Arc::new(SensitiveAppPolicy::default()),
        );

        let _ = tool
            .execute(json!({ "max_depth": 14 }), make_ctx())
            .await
            .unwrap();
        assert_eq!(ax_exec.last_budget().unwrap().max_depth, 14);

        let _ = tool
            .execute(json!({ "max_depth": 99 }), make_ctx())
            .await
            .unwrap();
        assert_eq!(
            ax_exec.last_budget().unwrap().max_depth,
            MAX_READ_UI_TOOL_DEPTH
        );

        let _ = tool
            .execute(json!({ "max_depth": 0 }), make_ctx())
            .await
            .unwrap();
        assert_eq!(ax_exec.last_budget().unwrap().max_depth, 1);
    }

    #[test]
    fn m4_pr3_screen_capture_excludes_self_windows_regardless_of_on_screen_and_ignores_offscreen_external() {
        // When `onScreenWindowsOnly` is `false`, `sc_windows` includes both on-screen and
        // off-screen windows. Self-owned windows (e.g. freshly mounted / hidden Overlay)
        // must ALWAYS be excluded, while off-screen external windows must NEVER be selected.
        let self_pid = 500;
        let external_pid = 888;
        assert!(should_exclude_capture_window(self_pid, self_pid));
        assert!(!should_exclude_capture_window(external_pid, self_pid));

        let primary = DisplayCandidate {
            display_id: 1,
            bounds: furifuri_core::ScreenRect::new(0.0, 0.0, 1512.0, 982.0),
            is_primary: true,
        };
        let secondary = DisplayCandidate {
            display_id: 2,
            bounds: furifuri_core::ScreenRect::new(-1440.0, 0.0, 1440.0, 900.0),
            is_primary: false,
        };
        let displays = [primary, secondary];

        // External frontmost app only has an OFF-SCREEN window on secondary + an ON-SCREEN window on primary.
        let windows_mixed = [
            // Off-screen self overlay window (must be filtered out before candidate selection, and ignored even if present).
            WindowCandidate {
                window_id: 10,
                owner_pid: self_pid,
                frame: furifuri_core::ScreenRect::new(-800.0, 100.0, 200.0, 60.0),
                is_on_screen: false,
                is_normal_layer: true,
            },
            // Off-screen external window on secondary display MUST NOT be picked.
            WindowCandidate {
                window_id: 20,
                owner_pid: external_pid,
                frame: furifuri_core::ScreenRect::new(-1200.0, 50.0, 900.0, 600.0),
                is_on_screen: false,
                is_normal_layer: true,
            },
            // On-screen external window on primary display SHOULD be picked.
            WindowCandidate {
                window_id: 21,
                owner_pid: external_pid,
                frame: furifuri_core::ScreenRect::new(200.0, 120.0, 800.0, 500.0),
                is_on_screen: true,
                is_normal_layer: true,
            },
        ];

        let (disp, win_id) = select_target_display_and_window(
            &displays,
            &windows_mixed,
            Some(external_pid),
            self_pid,
            Some((-400.0, 200.0)),
        )
        .unwrap();
        assert_eq!(disp.display_id, 1);
        assert_eq!(win_id, Some(21));

        // If external app ONLY has off-screen windows, falls back to cursor display with target_window_id = None.
        let windows_offscreen_only = [windows_mixed[0], windows_mixed[1]];
        let (disp2, win_id2) = select_target_display_and_window(
            &displays,
            &windows_offscreen_only,
            Some(external_pid),
            self_pid,
            Some((300.0, 300.0)),
        )
        .unwrap();
        assert_eq!(disp2.display_id, 1);
        assert_eq!(win_id2, None);
    }

    #[tokio::test]
    async fn m4_pr3_read_ui_policy_gate_snapshot_cache_and_highlight_element_tool() {
        use std::sync::Mutex;
        use std::time::Duration;

        use furifuri_agent::ToolAssessmentContext;
        use furifuri_core::{
            ActionEgress, ActionPhase, ActionReversibility, ActionScope, OverlayHighlightKind,
            OverlayHighlightState, OverlayRect, contains_bidi_control,
        };

        let ax_exec = Arc::new(MockAxReaderExecutor::new(AxPermissionStatus::Granted));
        let policy = SharedDesktopPolicy::default(); // ax_read_enabled == false by default
        let cache = SharedAxSnapshotCache::new();
        let read_ui = ReadUiTool::new(
            Arc::clone(&ax_exec) as Arc<dyn AxReaderExecutor>,
            Arc::new(SensitiveAppPolicy::default()),
        )
        .with_desktop_policy(policy.clone())
        .with_snapshot_cache(cache.clone());

        // 1. Default ax_read_enabled == false returns unified three-state JSON with zero AX IPC.
        let disabled = read_ui.execute(json!({}), make_ctx()).await.unwrap();
        assert!(!disabled.is_error);
        assert_eq!(disabled.response["ok"], json!(false));
        assert_eq!(disabled.response["status"], json!("disabled_in_app_settings"));
        assert_eq!(disabled.response["os_permission"], json!("granted"));
        assert_eq!(ax_exec.read_call_count(), 0);
        assert!(cache.latest().is_none());

        // 2. Enable ax_read_enabled -> read_ui succeeds and populates SharedAxSnapshotCache.
        policy.update(DesktopSettings {
            ax_read_enabled: true,
            ..DesktopSettings::default()
        });
        let ok_read = read_ui.execute(json!({}), make_ctx()).await.unwrap();
        assert!(!ok_read.is_error);
        assert_eq!(ok_read.response["ok"], json!(true));
        assert_eq!(ok_read.response["status"], json!("ok"));
        assert_eq!(ax_exec.read_call_count(), 1);
        let cached = cache.latest().expect("read_ui must cache latest snapshot");
        assert_eq!(cached.snapshot_id, "ax-mock-1");

        // 3. HighlightElementTool contract & execution.
        type RecordedHighlight = (OverlayHighlightKind, OverlayRect, Option<String>, Duration);
        let shown: Arc<Mutex<Vec<RecordedHighlight>>> = Arc::new(Mutex::new(Vec::new()));
        let shown_cb = Arc::clone(&shown);
        let next_tok = Arc::new(AtomicU64::new(1));
        let highlight = HighlightElementTool::new(
            cache.clone(),
            Arc::new(move |kind, rect, label, request_id, _conversation_id, ttl| {
                shown_cb
                    .lock()
                    .unwrap()
                    .push((kind, rect, label.clone(), ttl));
                let tok = next_tok.fetch_add(1, Ordering::SeqCst);
                Some(OverlayHighlightState {
                    token: tok,
                    kind,
                    rect,
                    label,
                    request_id,
                    expires_at_ms: Some(1_700_000_000_000 + ttl.as_millis() as u64),
                })
            }),
        )
        .with_desktop_policy(policy.clone());

        assert_eq!(highlight.name(), "highlight_element");
        assert_eq!(highlight.cancel_policy(), CancelPolicy::Abortable);
        assert_eq!(highlight.approval_policy(), ApprovalPolicy::Never);
        assert!(!highlight.taints_context());
        assert_eq!(
            highlight.action_risk(),
            furifuri_core::ActionRisk {
                reversibility: ActionReversibility::ReadOnly,
                egress: ActionEgress::None,
                scope: ActionScope::Session,
            }
        );
        let assessment = highlight.assess_call(&json!({}), &ToolAssessmentContext::default());
        assert_eq!(assessment.phase, ActionPhase::ReadOnly);

        // (a) Resolve cached element `#1`, clamp duration_ms below 500ms -> 500ms, strip BiDi from label.
        let by_elem = highlight
            .execute(
                json!({
                    "element_id": "#1",
                    "snapshot_id": "ax-mock-1",
                    "label": "Search\u{202E}\nBar",
                    "duration_ms": 100
                }),
                make_ctx(),
            )
            .await
            .unwrap();
        assert_eq!(by_elem.response["ok"], json!(true));
        assert_eq!(by_elem.response["status"], json!("highlighted"));
        assert_eq!(by_elem.response["duration_ms"], json!(500));
        assert_eq!(by_elem.response["rect"]["x"], json!(260));
        assert_eq!(by_elem.response["rect"]["y"], json!(96));
        assert_eq!(by_elem.response["rect"]["width"], json!(680));
        assert_eq!(by_elem.response["rect"]["height"], json!(28));
        let lbl = by_elem.response["label"].as_str().unwrap();
        assert!(!contains_bidi_control(lbl));
        assert_eq!(lbl, "Search Bar");

        // (b) Snapshot mismatch returns clear structured error without drawing.
        let mismatch = highlight
            .execute(
                json!({ "element_id": "#1", "snapshot_id": "ax-stale-99" }),
                make_ctx(),
            )
            .await
            .unwrap();
        assert_eq!(mismatch.response["ok"], json!(false));
        assert_eq!(mismatch.response["status"], json!("snapshot_mismatch"));

        // (c) Explicit rect works even when ax_read_enabled == false, supports negative secondary
        //     display coords, and clamps duration_ms > 8000ms -> 8000ms.
        policy.update(DesktopSettings {
            ax_read_enabled: false,
            ..DesktopSettings::default()
        });
        let elem_disabled = highlight
            .execute(json!({ "element_id": "#1" }), make_ctx())
            .await
            .unwrap();
        assert_eq!(elem_disabled.response["ok"], json!(false));
        assert_eq!(elem_disabled.response["status"], json!("disabled_in_app_settings"));

        let by_rect = highlight
            .execute(
                json!({
                    "rect": { "x": -1200.4, "y": -50.2, "width": 160.0, "height": 36.0 },
                    "label": "Secondary button",
                    "duration_ms": 99999
                }),
                make_ctx(),
            )
            .await
            .unwrap();
        assert_eq!(by_rect.response["ok"], json!(true));
        assert_eq!(by_rect.response["duration_ms"], json!(8000));
        assert_eq!(by_rect.response["rect"]["x"], json!(-1200));
        assert_eq!(by_rect.response["rect"]["y"], json!(-50));

        // (d) Invalid rect (width <= 0 / out of bounds) returns structured error.
        let bad_rect = highlight
            .execute(
                json!({ "rect": { "x": 10, "y": 10, "width": 0, "height": 20 } }),
                make_ctx(),
            )
            .await
            .unwrap();
        assert_eq!(bad_rect.response["ok"], json!(false));
        assert_eq!(bad_rect.response["status"], json!("invalid_rect"));
        assert_eq!(shown.lock().unwrap().len(), 2);

        // (e) Cancelled context MUST return AgentError::Cancelled without invoking on_show.
        let cancelled_token = CancellationToken::new();
        cancelled_token.cancel();
        let cancel_err = highlight
            .execute(
                json!({ "rect": { "x": 40, "y": 40, "width": 120, "height": 32 }, "label": "Should not show" }),
                ToolContext {
                    conversation_id: "conv-cancel-hl".into(),
                    turn_id: "turn-cancel-hl".into(),
                    call_id: "call-cancel-hl".into(),
                    cancel_token: cancelled_token,
                    is_context_tainted: false,
                    gui_lease_held: false,
                },
            )
            .await
            .expect_err("cancelled HighlightElementTool must return AgentError::Cancelled");
        assert!(matches!(cancel_err, furifuri_agent::AgentError::Cancelled));
        assert_eq!(shown.lock().unwrap().len(), 2);
    }

    fn sample_ui_control_snapshot(
        snapshot_id: &str,
        app_name: &str,
        bundle_id: &str,
        window_title: &str,
    ) -> AxWindowSnapshot {
        AxWindowSnapshot {
            snapshot_id: snapshot_id.to_owned(),
            pid: 4242,
            app_name: app_name.to_owned(),
            bundle_id: Some(bundle_id.to_owned()),
            window_title: window_title.to_owned(),
            window_frame: Some(furifuri_core::ScreenRect::new(100.0, 60.0, 1200.0, 800.0)),
            truncated: false,
            elapsed_ms: 8,
            elements: vec![
                AxElementSnapshot {
                    element_id: "#1".to_owned(),
                    role: "AXTextField".to_owned(),
                    subrole: None,
                    label: Some("Search Box".to_owned()),
                    value: Some(String::new()),
                    placeholder: Some("Type query".to_owned()),
                    frame: Some(furifuri_core::ScreenRect::new(260.0, 96.0, 480.0, 28.0)),
                    enabled: true,
                    focused: false,
                    is_secure: false,
                    is_editable: true,
                    in_web_area: false,
                    actions: vec!["AXConfirm".to_owned()],
                },
                AxElementSnapshot {
                    element_id: "#2".to_owned(),
                    role: "AXButton".to_owned(),
                    subrole: None,
                    label: Some("Reload".to_owned()),
                    value: None,
                    placeholder: None,
                    frame: Some(furifuri_core::ScreenRect::new(760.0, 96.0, 36.0, 28.0)),
                    enabled: true,
                    focused: false,
                    is_secure: false,
                    is_editable: false,
                    in_web_area: false,
                    actions: vec!["AXPress".to_owned()],
                },
                AxElementSnapshot {
                    element_id: "#3".to_owned(),
                    role: "AXButton".to_owned(),
                    subrole: None,
                    label: Some("发送".to_owned()),
                    value: None,
                    placeholder: None,
                    frame: Some(furifuri_core::ScreenRect::new(820.0, 96.0, 64.0, 28.0)),
                    enabled: true,
                    focused: false,
                    is_secure: false,
                    is_editable: false,
                    in_web_area: false,
                    actions: vec!["AXPress".to_owned()],
                },
                AxElementSnapshot {
                    element_id: "#4".to_owned(),
                    role: "AXSecureTextField".to_owned(),
                    subrole: None,
                    label: Some("Password".to_owned()),
                    value: Some(REDACTED_SECURE_VALUE.to_owned()),
                    placeholder: None,
                    frame: Some(furifuri_core::ScreenRect::new(260.0, 150.0, 300.0, 28.0)),
                    enabled: true,
                    focused: false,
                    is_secure: true,
                    is_editable: true,
                    in_web_area: false,
                    actions: vec![],
                },
                AxElementSnapshot {
                    element_id: "#5".to_owned(),
                    role: "AXButton".to_owned(),
                    subrole: None,
                    label: None,
                    value: None,
                    placeholder: None,
                    frame: Some(furifuri_core::ScreenRect::new(900.0, 96.0, 32.0, 28.0)),
                    enabled: true,
                    focused: false,
                    is_secure: false,
                    is_editable: false,
                    in_web_area: false,
                    actions: vec!["AXPress".to_owned()],
                },
            ],
        }
    }

    #[tokio::test]
    async fn m4_pr4_ui_control_hard_gates_disabled_permission_sensitive_secure_modifiers_yield_and_stale()
    {
        let probe = Arc::new(MockUiInputSafetyProbe::new_idle());
        let exec = Arc::new(MockUiActionExecutor::new(
            AxPermissionStatus::Granted,
            Arc::clone(&probe) as Arc<dyn UiInputSafetyProbe>,
        ));
        exec.set_modifier_wait_budget(
            std::time::Duration::from_millis(40),
            std::time::Duration::from_millis(5),
        );
        let cache = SharedAxSnapshotCache::new();
        cache.store_for_owner(
            "turn-1",
            sample_ui_control_snapshot("ax-ui-1", "Safari", "com.apple.Safari", "Docs"),
        );
        let policy = SharedDesktopPolicy::default();
        let sensitive = Arc::new(SensitiveAppPolicy::default());

        let type_tool = FocusAndTypeTool::new(
            Arc::clone(&exec) as Arc<dyn UiActionExecutor>,
            cache.clone(),
            policy.clone(),
            Arc::clone(&sensitive),
        );
        let press_tool = PressElementTool::new(
            Arc::clone(&exec) as Arc<dyn UiActionExecutor>,
            cache.clone(),
            policy.clone(),
            Arc::clone(&sensitive),
        );
        let submit_tool = SubmitElementTool::new(
            Arc::clone(&exec) as Arc<dyn UiActionExecutor>,
            cache.clone(),
            policy.clone(),
            Arc::clone(&sensitive),
        );

        assert_eq!(type_tool.cancel_policy(), CancelPolicy::MustComplete);
        assert_eq!(press_tool.cancel_policy(), CancelPolicy::MustComplete);
        assert_eq!(submit_tool.cancel_policy(), CancelPolicy::MustComplete);
        assert!(type_tool.counts_as_ui_action());
        assert!(press_tool.counts_as_ui_action());
        assert!(submit_tool.counts_as_ui_action());

        // Gate 1: ui_control_enabled == false -> disabled_in_app_settings, zero side effects.
        let disabled = type_tool
            .execute(
                json!({ "snapshot_id": "ax-ui-1", "element_id": "#1", "text": "hello" }),
                make_ctx(),
            )
            .await
            .unwrap();
        assert_eq!(disabled.response["ok"], json!(false));
        assert_eq!(disabled.response["status"], json!("disabled_in_app_settings"));
        assert_eq!(disabled.response["os_permission"], json!("granted"));
        assert!(exec.recorded_actions().is_empty());

        // Enable ui_control_enabled.
        policy.update(DesktopSettings {
            ui_control_enabled: true,
            ..DesktopSettings::default()
        });

        // Gate 2: OS permission denied / unsupported -> structured response, zero actions.
        exec.set_permission(AxPermissionStatus::Denied);
        let denied = press_tool
            .execute(json!({ "snapshot_id": "ax-ui-1", "element_id": "#2" }), make_ctx())
            .await
            .unwrap();
        assert_eq!(denied.response["ok"], json!(false));
        assert_eq!(denied.response["status"], json!("os_permission_required"));

        exec.set_permission(AxPermissionStatus::Unsupported);
        let unsup = submit_tool
            .execute(json!({ "snapshot_id": "ax-ui-1" }), make_ctx())
            .await
            .unwrap();
        assert_eq!(unsup.response["ok"], json!(false));
        assert_eq!(unsup.response["status"], json!("unsupported"));
        assert!(exec.recorded_actions().is_empty());

        exec.set_permission(AxPermissionStatus::Granted);

        // Input validation: NUL byte & >4000 chars rejected.
        let nul_err = type_tool
            .execute(
                json!({ "snapshot_id": "ax-ui-1", "element_id": "#1", "text": "a\0b" }),
                make_ctx(),
            )
            .await
            .unwrap();
        assert!(nul_err.is_error);
        let long_err = type_tool
            .execute(
                json!({
                    "snapshot_id": "ax-ui-1",
                    "element_id": "#1",
                    "text": "x".repeat(MAX_UI_TYPE_TEXT_CHARS + 1)
                }),
                make_ctx(),
            )
            .await
            .unwrap();
        assert!(long_err.is_error);

        // Gate 3a: AXSecureTextField (#4) is unbypassably blocked on all 3 tools.
        let sec_type = type_tool
            .execute(
                json!({ "snapshot_id": "ax-ui-1", "element_id": "#4", "text": "hunter2" }),
                make_ctx(),
            )
            .await
            .unwrap();
        assert_eq!(sec_type.response["ok"], json!(false));
        assert_eq!(sec_type.response["status"], json!("secure_field_blocked"));

        let sec_press = press_tool
            .execute(json!({ "snapshot_id": "ax-ui-1", "element_id": "#4" }), make_ctx())
            .await
            .unwrap();
        assert_eq!(sec_press.response["status"], json!("secure_field_blocked"));

        exec.set_live_focused_is_secure(true);
        let sec_submit = submit_tool
            .execute(json!({ "snapshot_id": "ax-ui-1" }), make_ctx())
            .await
            .unwrap();
        assert_eq!(sec_submit.response["status"], json!("secure_field_blocked"));
        exec.set_live_focused_is_secure(false);

        // Gate 3b: SensitiveAppPolicy (1Password live foreground) hard blocks even on non-sensitive snapshot.
        exec.set_live_foreground(ForegroundAppInfo::new(
            Some(9999),
            Some("1Password"),
            Some("com.1password.1password"),
            Some("Vault"),
        ));
        let sens_out = type_tool
            .execute(
                json!({ "snapshot_id": "ax-ui-1", "element_id": "#1", "text": "hello" }),
                make_ctx(),
            )
            .await
            .unwrap();
        assert_eq!(sens_out.response["ok"], json!(false));
        assert_eq!(sens_out.response["status"], json!("sensitive_app_blocked"));
        exec.set_live_foreground(ForegroundAppInfo::new(
            Some(4242),
            Some("Safari"),
            Some("com.apple.Safari"),
            Some("Docs"),
        ));

        // Gate 4: Physical modifiers held past timeout -> physical_modifiers_held, zero injection.
        probe.set_modifiers_held_forever(true);
        let held_out = type_tool
            .execute(
                json!({ "snapshot_id": "ax-ui-1", "element_id": "#1", "text": "hello" }),
                make_ctx(),
            )
            .await
            .unwrap();
        assert_eq!(held_out.response["ok"], json!(false));
        assert_eq!(held_out.response["status"], json!("physical_modifiers_held"));
        assert!(exec.recorded_actions().is_empty());
        probe.set_modifiers_held_forever(false);

        // Gate 5: Human activity < 400ms -> yielded_to_user_activity, zero injection.
        probe.set_seconds_since_last_input(Some(0.18));
        let yield_out = press_tool
            .execute(json!({ "snapshot_id": "ax-ui-1", "element_id": "#2" }), make_ctx())
            .await
            .unwrap();
        assert_eq!(yield_out.response["ok"], json!(false));
        assert_eq!(yield_out.response["status"], json!("yielded_to_user_activity"));
        assert_eq!(yield_out.response["threshold_ms"], json!(400));
        assert!(exec.recorded_actions().is_empty());

        // Stale snapshot (> 60s old) -> stale_snapshot.
        cache.store_for_owner_with_captured_at(
            "turn-1",
            sample_ui_control_snapshot("ax-old", "Safari", "com.apple.Safari", "Docs"),
            1,
        );
        probe.set_seconds_since_last_input(Some(1.0));
        let stale_out = type_tool
            .execute(
                json!({ "snapshot_id": "ax-old", "element_id": "#1", "text": "hello" }),
                make_ctx(),
            )
            .await
            .unwrap();
        assert_eq!(stale_out.response["ok"], json!(false));
        assert_eq!(stale_out.response["status"], json!("stale_snapshot"));
        assert!(exec.recorded_actions().is_empty());

        // Fresh snapshot + modifiers released after 2 polls + idle >= 400ms -> succeeds cleanly!
        cache.store_for_owner(
            "turn-1",
            sample_ui_control_snapshot("ax-fresh", "Safari", "com.apple.Safari", "Docs"),
        );
        probe.set_modifiers_held_for_polls(2);
        probe.set_seconds_since_last_input(Some(0.55));
        let ok_type = type_tool
            .execute(
                json!({
                    "snapshot_id": "ax-fresh",
                    "element_id": "#1",
                    "text": "你好🚀",
                    "submit": false
                }),
                make_ctx(),
            )
            .await
            .unwrap();
        assert_eq!(ok_type.response["ok"], json!(true));
        assert_eq!(ok_type.response["method"], json!("unicode_cgevent"));
        assert_eq!(ok_type.response["verified_readback"], json!(true));
        assert_eq!(ok_type.response["submitted"], json!(false));
        assert_eq!(ok_type.response["element_id"], json!("#1"));
        assert_eq!(ok_type.response["app_name"], json!("Safari"));
        assert_eq!(
            exec.recorded_actions(),
            vec![RecordedUiAction::FocusAndType {
                element_id: "#1".to_owned(),
                text: "你好🚀".to_owned(),
                submit: false,
            }]
        );
    }

    #[test]
    fn m4_pr4_dynamic_risk_matrix_stage_commit_tainted_high_risk_sink_and_binding_hash() {
        use furifuri_agent::{
            ToolAssessmentContext, evaluate_tool_approval_requirement,
            evaluate_tool_approval_requirement_with_mode,
        };
        use furifuri_core::{ActionPhase, DesktopApprovalMode, OverlayRect};

        let exec = Arc::new(MockUiActionExecutor::default());
        let cache = SharedAxSnapshotCache::new();
        let actx = ToolAssessmentContext {
            turn_id: "turn-1".to_owned(),
            ..ToolAssessmentContext::default()
        };
        cache.store_for_owner(
            &actx.turn_id,
            sample_ui_control_snapshot("ax-risk-notes", "Notes", "com.apple.Notes", "Scratchpad"),
        );
        cache.store_for_owner(
            &actx.turn_id,
            sample_ui_control_snapshot("ax-risk-safari", "Safari", "com.apple.Safari", "Docs"),
        );
        let policy = SharedDesktopPolicy::default();
        let sensitive = Arc::new(SensitiveAppPolicy::default());

        let type_tool = FocusAndTypeTool::new(
            Arc::clone(&exec) as Arc<dyn UiActionExecutor>,
            cache.clone(),
            policy.clone(),
            Arc::clone(&sensitive),
        );
        let press_tool = PressElementTool::new(
            Arc::clone(&exec) as Arc<dyn UiActionExecutor>,
            cache.clone(),
            policy.clone(),
            Arc::clone(&sensitive),
        );
        let submit_tool = SubmitElementTool::new(
            Arc::clone(&exec) as Arc<dyn UiActionExecutor>,
            cache.clone(),
            policy,
            sensitive,
        );

        // 1. focus_and_type(submit=false) in clean local native app (Notes) -> Stage, auto-admitted, carries target_rect.
        let type_args = json!({
            "snapshot_id": "ax-risk-notes",
            "element_id": "#1",
            "text": "hello world",
            "submit": false
        });
        let type_assess = type_tool.assess_call(&type_args, &actx);
        assert_eq!(type_assess.phase, ActionPhase::Stage);
        assert!(!type_assess.external_content_app);
        assert_eq!(type_assess.target_rect, Some(OverlayRect::new(260, 96, 480, 28).unwrap()));
        let eval_clean = evaluate_tool_approval_requirement(
            type_tool.name(),
            type_tool.approval_policy(),
            type_assess.clone(),
            false,
            "帮我输入 hello world",
        );
        assert!(!eval_clean.requires_approval);

        // 2. Tainted turn on local native app: verbatim user utterance substring auto-admitted; non-utterance prompts in strict!
        let eval_tainted_verbatim = evaluate_tool_approval_requirement(
            type_tool.name(),
            type_tool.approval_policy(),
            type_assess.clone(),
            true,
            "帮我输入 hello world",
        );
        assert!(!eval_tainted_verbatim.requires_approval);

        let eval_tainted_injected = evaluate_tool_approval_requirement(
            type_tool.name(),
            type_tool.approval_policy(),
            type_assess.clone(),
            true,
            "看看这个页面",
        );
        assert!(eval_tainted_injected.requires_approval);
        assert!(eval_tainted_injected.tainted_triggered);

        // External content app (Safari) marks external_content_app=true and prompts when tainted in BOTH strict & relaxed!
        let safari_type_args = json!({
            "snapshot_id": "ax-risk-safari",
            "element_id": "#1",
            "text": "hello world",
            "submit": false
        });
        let safari_assess = type_tool.assess_call(&safari_type_args, &actx);
        assert!(safari_assess.external_content_app);
        assert!(
            evaluate_tool_approval_requirement_with_mode(
                type_tool.name(),
                type_tool.approval_policy(),
                safari_assess.clone(),
                true,
                "帮我输入 hello world",
                DesktopApprovalMode::Strict,
            )
            .requires_approval
        );
        assert!(
            evaluate_tool_approval_requirement_with_mode(
                type_tool.name(),
                type_tool.approval_policy(),
                safari_assess,
                true,
                "帮我输入 hello world",
                DesktopApprovalMode::Relaxed,
            )
            .requires_approval
        );

        // 3. focus_and_type(submit=true) -> ALWAYS requires approval + target_rect even when clean!
        let submit_type_args = json!({
            "snapshot_id": "ax-risk-notes",
            "element_id": "#1",
            "text": "hello world",
            "submit": true
        });
        let submit_type_assess = type_tool.assess_call(&submit_type_args, &actx);
        assert_eq!(submit_type_assess.phase, ActionPhase::Commit);
        assert!(submit_type_assess.target_rect.is_some());
        let eval_submit_type = evaluate_tool_approval_requirement(
            type_tool.name(),
            type_tool.approval_policy(),
            submit_type_assess.clone(),
            false,
            "输入 hello world 并提交",
        );
        assert!(eval_submit_type.requires_approval);

        // 4. Binding hash changes when text or snapshot drifts.
        assert_ne!(
            type_assess.approval_binding_hash,
            submit_type_assess.approval_binding_hash
        );

        // 5. press_element on benign "Reload" (#2): clean -> auto; tainted -> ALWAYS prompts in strict!
        let reload_args = json!({ "snapshot_id": "ax-risk-safari", "element_id": "#2" });
        let reload_assess = press_tool.assess_call(&reload_args, &actx);
        assert_eq!(reload_assess.phase, ActionPhase::Commit);
        assert!(reload_assess.external_content_app);
        assert_eq!(reload_assess.target_rect, Some(OverlayRect::new(760, 96, 36, 28).unwrap()));
        assert!(
            !evaluate_tool_approval_requirement(
                press_tool.name(),
                press_tool.approval_policy(),
                reload_assess.clone(),
                false,
                "刷新页面",
            )
            .requires_approval
        );
        let reload_tainted = evaluate_tool_approval_requirement(
            press_tool.name(),
            press_tool.approval_policy(),
            reload_assess,
            true,
            "刷新页面",
        );
        assert!(reload_tainted.requires_approval);
        assert!(reload_tainted.tainted_triggered);

        // 6. press_element on commit keyword ("发送" #3) or unlabeled (#5) or is_commit=true -> ALWAYS prompts even clean!
        for risky_args in [
            json!({ "snapshot_id": "ax-risk-notes", "element_id": "#3" }),
            json!({ "snapshot_id": "ax-risk-notes", "element_id": "#5" }),
            json!({ "snapshot_id": "ax-risk-notes", "element_id": "#2", "is_commit": true }),
        ] {
            let assess = press_tool.assess_call(&risky_args, &actx);
            assert!(
                evaluate_tool_approval_requirement(
                    press_tool.name(),
                    press_tool.approval_policy(),
                    assess,
                    false,
                    "点一下",
                )
                .requires_approval,
                "expected forced approval for {risky_args}"
            );
        }

        // 7. submit_element -> ALWAYS prompts with target_rect when element_id provided.
        let sub_assess = submit_tool.assess_call(
            &json!({ "snapshot_id": "ax-risk-notes", "element_id": "#1" }),
            &actx,
        );
        assert!(sub_assess.target_rect.is_some());
        assert!(
            evaluate_tool_approval_requirement(
                submit_tool.name(),
                submit_tool.approval_policy(),
                sub_assess,
                false,
                "提交",
            )
            .requires_approval
        );

        // 8. High-risk sink (Terminal) forces approval even for clean focus_and_type(submit=false)!
        cache.store_for_owner(
            &actx.turn_id,
            sample_ui_control_snapshot("ax-term", "Terminal", "com.apple.Terminal", "zsh"),
        );
        let term_assess = type_tool.assess_call(
            &json!({
                "snapshot_id": "ax-term",
                "element_id": "#1",
                "text": "hello world",
                "submit": false
            }),
            &actx,
        );
        assert!(term_assess.high_risk_sink);
        assert!(
            evaluate_tool_approval_requirement(
                type_tool.name(),
                type_tool.approval_policy(),
                term_assess,
                false,
                "输入 hello world",
            )
            .requires_approval
        );
    }

    #[tokio::test]
    async fn m4_pr0_f2_quit_app_tail_cancel_and_drop_regression() {
        use furifuri_agent::AgentError;
        use std::time::{Duration, Instant};

        // Case 1: Delayed quit cancelled mid-flight resolves fast with AgentError::Cancelled.
        let exec = Arc::new(MockDesktopExecutor::with_sample_apps());
        exec.set_simulated_delay(Duration::from_millis(300));
        let tool = Arc::new(QuitAppTool::new(
            Arc::clone(&exec) as Arc<dyn DesktopActionExecutor>,
            SharedDesktopPolicy::default(),
        ));

        let cancel_token = CancellationToken::new();
        let trigger = cancel_token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            trigger.cancel();
        });

        let started = Instant::now();
        let err = tool
            .execute(
                json!({ "app_query": "Mole" }),
                ToolContext {
                    conversation_id: "conv-f2".into(),
                    turn_id: "turn-f2".into(),
                    call_id: "call-f2".into(),
                    cancel_token,
                    is_context_tainted: false,
                    gui_lease_held: false,
                },
            )
            .await
            .expect_err("cancelled delayed quit_app must return AgentError::Cancelled");
        assert!(matches!(err, AgentError::Cancelled));
        assert!(
            started.elapsed() < Duration::from_millis(180),
            "delayed quit_app cancel took {:?}",
            started.elapsed()
        );

        // Case 2: Dropping the future mid-wait disarms cleanly via CancelOnDrop without hanging.
        let exec2 = Arc::new(MockDesktopExecutor::with_sample_apps());
        exec2.set_simulated_delay(Duration::from_millis(300));
        let tool2 = QuitAppTool::new(
            Arc::clone(&exec2) as Arc<dyn DesktopActionExecutor>,
            SharedDesktopPolicy::default(),
        );
        let dropped = tokio::time::timeout(
            Duration::from_millis(25),
            tool2.execute(json!({ "app_query": "Mole" }), make_ctx()),
        )
        .await;
        assert!(dropped.is_err(), "future should time out and drop mid-quit");
    }

    #[tokio::test]
    async fn m4_pr4_high1_post_approval_settle_end_to_end() {
        let probe = Arc::new(MockUiInputSafetyProbe::new_idle());
        let approval_ts = SharedApprovalTimestamp::new();
        let exec = Arc::new(
            MockUiActionExecutor::new(
                AxPermissionStatus::Granted,
                Arc::clone(&probe) as Arc<dyn UiInputSafetyProbe>,
            )
            .with_approval_timestamp(approval_ts.clone()),
        );
        exec.set_post_approval_settle_budget(
            std::time::Duration::from_millis(250),
            std::time::Duration::from_millis(1),
        );
        let cache = SharedAxSnapshotCache::new();
        cache.store_for_owner(
            "turn-1",
            sample_ui_control_snapshot("ax-high1", "Safari", "com.apple.Safari", "Docs"),
        );
        let policy = SharedDesktopPolicy::new(DesktopSettings {
            ui_control_enabled: true,
            ..DesktopSettings::default()
        });
        let type_tool = FocusAndTypeTool::new(
            Arc::clone(&exec) as Arc<dyn UiActionExecutor>,
            cache,
            policy,
            Arc::new(SensitiveAppPolicy::default()),
        );

        // 1. Fresh GUI approval click resets idle to 5ms then climbs monotonically -> succeeds!
        approval_ts.record_now();
        probe.set_mouse_buttons_held_for_polls(1);
        probe.set_idle_sequence([Some(0.005), Some(0.140), Some(0.280), Some(0.415)]);
        let ok = type_tool
            .execute(
                json!({ "snapshot_id": "ax-high1", "element_id": "#1", "text": "approved" }),
                make_ctx(),
            )
            .await
            .unwrap();
        assert_eq!(ok.response["ok"], json!(true));
        assert_eq!(exec.recorded_actions().len(), 1);

        // 2. Fresh GUI approval click followed by a NEW physical input (5ms -> 120ms -> 10ms) -> yields!
        approval_ts.record_now();
        probe.set_idle_sequence([Some(0.005), Some(0.120), Some(0.010), Some(0.500)]);
        let yielded_regress = type_tool
            .execute(
                json!({ "snapshot_id": "ax-high1", "element_id": "#1", "text": "should-yield" }),
                make_ctx(),
            )
            .await
            .unwrap();
        assert_eq!(yielded_regress.response["ok"], json!(false));
        assert_eq!(
            yielded_regress.response["status"],
            json!("yielded_to_user_activity")
        );
        assert_eq!(exec.recorded_actions().len(), 1);

        // 3. Without recent approval, idle=100ms yields instantaneously with zero wait.
        approval_ts.clear();
        probe.set_seconds_since_last_input(Some(0.100));
        let yielded_instant = type_tool
            .execute(
                json!({ "snapshot_id": "ax-high1", "element_id": "#1", "text": "no-approval" }),
                make_ctx(),
            )
            .await
            .unwrap();
        assert_eq!(yielded_instant.response["ok"], json!(false));
        assert_eq!(
            yielded_instant.response["status"],
            json!("yielded_to_user_activity")
        );
        assert_eq!(exec.recorded_actions().len(), 1);
    }

    #[tokio::test]
    async fn m4_pr4_high3_targetless_submit_requires_fresh_snapshot_blocks_self_pid_and_detects_drift()
    {
        use furifuri_agent::ToolAssessmentContext;
        use furifuri_core::OverlayRect;

        let exec = Arc::new(MockUiActionExecutor::default());
        let cache = SharedAxSnapshotCache::new();
        let policy = SharedDesktopPolicy::new(DesktopSettings {
            ui_control_enabled: true,
            ..DesktopSettings::default()
        });
        let submit_tool = SubmitElementTool::new(
            Arc::clone(&exec) as Arc<dyn UiActionExecutor>,
            cache.clone(),
            policy,
            Arc::new(SensitiveAppPolicy::default()),
        );
        let actx = ToolAssessmentContext {
            turn_id: "turn-1".to_owned(),
            ..ToolAssessmentContext::default()
        };

        // 1. Missing snapshot_id or no cached snapshot -> assess_call marks high_risk_sink=true; execute fails fast.
        let assess_empty = submit_tool.assess_call(&json!({ "snapshot_id": "ax-missing" }), &actx);
        assert!(assess_empty.high_risk_sink);
        assert_eq!(assess_empty.target_app, None);
        let res_missing = submit_tool.execute(json!({}), make_ctx()).await.unwrap();
        assert_eq!(res_missing.response["ok"], json!(false));
        assert_eq!(res_missing.response["status"], json!("missing_snapshot_id"));
        let res_empty = submit_tool
            .execute(json!({ "snapshot_id": "ax-missing" }), make_ctx())
            .await
            .unwrap();
        assert_eq!(res_empty.response["ok"], json!(false));
        assert_eq!(res_empty.response["status"], json!("snapshot_not_found"));
        assert!(exec.recorded_actions().is_empty());

        // 2. Stale snapshot (> 60s) -> returns stale_snapshot, zero Return sent.
        cache.store_for_owner_with_captured_at(
            "turn-1",
            sample_ui_control_snapshot("ax-stale-sub", "Safari", "com.apple.Safari", "Docs"),
            1,
        );
        let res_stale = submit_tool
            .execute(json!({ "snapshot_id": "ax-stale-sub" }), make_ctx())
            .await
            .unwrap();
        assert_eq!(res_stale.response["ok"], json!(false));
        assert_eq!(res_stale.response["status"], json!("stale_snapshot"));
        assert!(exec.recorded_actions().is_empty());

        // 3. Self PID snapshot -> blocked with self_process_blocked, zero Return sent.
        let mut self_snap =
            sample_ui_control_snapshot("ax-self", "Furifuri", "dev.eruoo.furifuri", "Main");
        self_snap.pid = std::process::id() as i32;
        cache.store_for_owner("turn-1", self_snap);
        let assess_self = submit_tool.assess_call(&json!({ "snapshot_id": "ax-self" }), &actx);
        assert!(assess_self.high_risk_sink);
        let res_self = submit_tool
            .execute(json!({ "snapshot_id": "ax-self" }), make_ctx())
            .await
            .unwrap();
        assert_eq!(res_self.response["ok"], json!(false));
        assert_eq!(res_self.response["status"], json!("self_process_blocked"));
        assert!(exec.recorded_actions().is_empty());

        // 4. Fresh Safari snapshot -> binds app, window_title, window_frame rect, and detects
        //    frontmost PID switch or snapshot drift via SHA-256 approval_binding_hash!
        cache.store_for_owner(
            "turn-1",
            sample_ui_control_snapshot("ax-sub-fresh", "Safari", "com.apple.Safari", "Docs"),
        );
        exec.set_live_foreground(ForegroundAppInfo::new(
            Some(4242),
            Some("Safari"),
            Some("com.apple.Safari"),
            Some("Docs"),
        ));
        let assess_before =
            submit_tool.assess_call(&json!({ "snapshot_id": "ax-sub-fresh" }), &actx);
        assert!(!assess_before.high_risk_sink);
        assert_eq!(
            assess_before.target_rect,
            Some(OverlayRect::new(100, 60, 1200, 800).unwrap())
        );
        assert!(
            assess_before
                .target_summary
                .as_deref()
                .unwrap()
                .contains("Safari")
        );

        // Frontmost window switches to Terminal (pid 9999) mid-approval -> hash drifts + high_risk_sink!
        exec.set_live_foreground(ForegroundAppInfo::new(
            Some(9999),
            Some("Terminal"),
            Some("com.apple.Terminal"),
            Some("zsh"),
        ));
        let assess_drifted =
            submit_tool.assess_call(&json!({ "snapshot_id": "ax-sub-fresh" }), &actx);
        assert!(assess_drifted.high_risk_sink);
        assert_ne!(
            assess_before.approval_binding_hash,
            assess_drifted.approval_binding_hash
        );

        // Restore Safari frontmost -> targetless submit_element succeeds with bound window target.
        exec.set_live_foreground(ForegroundAppInfo::new(
            Some(4242),
            Some("Safari"),
            Some("com.apple.Safari"),
            Some("Docs"),
        ));
        let res_ok = submit_tool
            .execute(json!({ "snapshot_id": "ax-sub-fresh" }), make_ctx())
            .await
            .unwrap();
        assert_eq!(res_ok.response["ok"], json!(true));
        assert_eq!(res_ok.response["submitted"], json!(true));
        assert_eq!(res_ok.response["app_name"], json!("Safari"));
        assert_eq!(
            exec.recorded_actions(),
            vec![RecordedUiAction::SubmitElement { element_id: None }]
        );
    }

    #[tokio::test]
    async fn m4_pr4_medium4_activation_failure_and_post_focus_secure_field_block() {
        let exec = Arc::new(MockUiActionExecutor::default());
        let cache = SharedAxSnapshotCache::new();
        cache.store_for_owner(
            "turn-1",
            sample_ui_control_snapshot("ax-med4", "Safari", "com.apple.Safari", "Login"),
        );
        let policy = SharedDesktopPolicy::new(DesktopSettings {
            ui_control_enabled: true,
            ..DesktopSettings::default()
        });
        let type_tool = FocusAndTypeTool::new(
            Arc::clone(&exec) as Arc<dyn UiActionExecutor>,
            cache.clone(),
            policy.clone(),
            Arc::new(SensitiveAppPolicy::default()),
        );
        let press_tool = PressElementTool::new(
            Arc::clone(&exec) as Arc<dyn UiActionExecutor>,
            cache,
            policy,
            Arc::new(SensitiveAppPolicy::default()),
        );

        // 1. Target app fails to become frontmost -> activation_failed, zero blind click/typing!
        exec.set_activation_succeeds(false);
        let act_fail = press_tool
            .execute(json!({ "snapshot_id": "ax-med4", "element_id": "#2" }), make_ctx())
            .await
            .unwrap();
        assert_eq!(act_fail.response["ok"], json!(false));
        assert_eq!(act_fail.response["status"], json!("activation_failed"));
        assert!(exec.recorded_actions().is_empty());
        exec.set_activation_succeeds(true);

        // 2. Focus lands on an AXSecureTextField after focus/click fallback -> MUST hard-block
        //    before ANY text or Return keystroke is injected!
        exec.set_post_focus_becomes_secure(true);
        let post_sec = type_tool
            .execute(
                json!({
                    "snapshot_id": "ax-med4",
                    "element_id": "#1",
                    "text": "secret-leak",
                    "submit": true
                }),
                make_ctx(),
            )
            .await
            .unwrap();
        assert_eq!(post_sec.response["ok"], json!(false));
        assert_eq!(post_sec.response["status"], json!("secure_field_blocked"));
        assert!(exec.recorded_actions().is_empty());
    }

    #[test]
    fn m4_polish_2_and_3_ui_tools_preflight_before_approval_and_open_app_assess_call() {
        use furifuri_agent::ToolAssessmentContext;
        use furifuri_core::is_eligible_for_app_for_turn_lease;

        let exec = Arc::new(MockUiActionExecutor::default());
        let cache = SharedAxSnapshotCache::new();
        let policy = SharedDesktopPolicy::new(DesktopSettings {
            ui_control_enabled: false,
            ..DesktopSettings::default()
        });
        let type_tool = FocusAndTypeTool::new(
            Arc::clone(&exec) as Arc<dyn UiActionExecutor>,
            cache.clone(),
            policy.clone(),
            Arc::new(SensitiveAppPolicy::default()),
        );
        let press_tool = PressElementTool::new(
            Arc::clone(&exec) as Arc<dyn UiActionExecutor>,
            cache.clone(),
            policy.clone(),
            Arc::new(SensitiveAppPolicy::default()),
        );
        let submit_tool = SubmitElementTool::new(
            Arc::clone(&exec) as Arc<dyn UiActionExecutor>,
            cache.clone(),
            policy.clone(),
            Arc::new(SensitiveAppPolicy::default()),
        );
        let actx = ToolAssessmentContext {
            turn_id: "turn-1".to_owned(),
            ..ToolAssessmentContext::default()
        };

        // 1. Disabled in app settings -> preflight short-circuits before approval for all 3 tools.
        assert_eq!(
            press_tool
                .preflight_before_approval_with_ctx(
                    &json!({ "snapshot_id": "ax-fresh", "element_id": "#2" }),
                    &actx,
                )
                .unwrap()
                .response["status"],
            json!("disabled_in_app_settings")
        );
        assert_eq!(
            type_tool
                .preflight_before_approval_with_ctx(
                    &json!({ "snapshot_id": "ax-fresh", "element_id": "#1", "text": "hello" }),
                    &actx,
                )
                .unwrap()
                .response["status"],
            json!("disabled_in_app_settings")
        );
        assert_eq!(
            submit_tool
                .preflight_before_approval_with_ctx(
                    &json!({ "snapshot_id": "ax-fresh", "element_id": "#1" }),
                    &actx,
                )
                .unwrap()
                .response["status"],
            json!("disabled_in_app_settings")
        );

        // Enable UI control, check invalid text, missing snapshot_id & missing snapshot preflight.
        policy.update(DesktopSettings {
            ui_control_enabled: true,
            ..DesktopSettings::default()
        });
        assert!(
            type_tool
                .preflight_before_approval_with_ctx(
                    &json!({ "snapshot_id": "ax-fresh", "element_id": "#1", "text": "" }),
                    &actx,
                )
                .unwrap()
                .is_error
        );
        assert!(
            type_tool
                .preflight_before_approval_with_ctx(
                    &json!({ "snapshot_id": "ax-fresh", "element_id": "#1", "text": "a\0b" }),
                    &actx,
                )
                .unwrap()
                .is_error
        );
        assert_eq!(
            press_tool
                .preflight_before_approval_with_ctx(&json!({ "element_id": "#2" }), &actx)
                .unwrap()
                .response["status"],
            json!("missing_snapshot_id")
        );
        assert_eq!(
            press_tool
                .preflight_before_approval_with_ctx(
                    &json!({ "snapshot_id": "ax-missing", "element_id": "#2" }),
                    &actx,
                )
                .unwrap()
                .response["status"],
            json!("snapshot_not_found")
        );
        assert_eq!(
            submit_tool
                .preflight_before_approval_with_ctx(&json!({ "snapshot_id": "ax-missing" }), &actx)
                .unwrap()
                .response["status"],
            json!("snapshot_not_found")
        );

        // 2. Stale (>60s) snapshot -> all 3 tools return stale_snapshot in preflight before approval.
        let stale_snap = sample_ui_control_snapshot(
            "ax-stale",
            "Calculator",
            "com.apple.calculator",
            "Calculator",
        );
        cache.store_for_owner_with_captured_at(&actx.turn_id, stale_snap, 1);
        for out in [
            press_tool
                .preflight_before_approval_with_ctx(
                    &json!({ "snapshot_id": "ax-stale", "element_id": "#2" }),
                    &actx,
                )
                .unwrap(),
            type_tool
                .preflight_before_approval_with_ctx(
                    &json!({ "snapshot_id": "ax-stale", "element_id": "#1", "text": "1+1" }),
                    &actx,
                )
                .unwrap(),
            submit_tool
                .preflight_before_approval_with_ctx(
                    &json!({ "snapshot_id": "ax-stale", "element_id": "#1" }),
                    &actx,
                )
                .unwrap(),
            submit_tool
                .preflight_before_approval_with_ctx(&json!({ "snapshot_id": "ax-stale" }), &actx)
                .unwrap(),
        ] {
            assert_eq!(out.response["ok"], json!(false));
            assert_eq!(out.response["status"], json!("stale_snapshot"));
        }

        // 3. Fresh snapshot: unknown element -> element_not_found; self PID -> self_process_blocked;
        //    valid element -> None (proceeds to approval/execution).
        let mut self_snap = sample_ui_control_snapshot(
            "ax-self",
            "Furifuri",
            "com.furifuri.app",
            "Furifuri",
        );
        self_snap.pid = std::process::id() as i32;
        cache.store_for_owner(&actx.turn_id, self_snap);
        assert_eq!(
            press_tool
                .preflight_before_approval_with_ctx(
                    &json!({ "snapshot_id": "ax-self", "element_id": "#2" }),
                    &actx,
                )
                .unwrap()
                .response["status"],
            json!("self_process_blocked")
        );

        cache.store_for_owner(
            &actx.turn_id,
            sample_ui_control_snapshot(
                "ax-fresh",
                "Calculator",
                "com.apple.calculator",
                "Calculator",
            ),
        );
        assert_eq!(
            press_tool
                .preflight_before_approval_with_ctx(
                    &json!({ "snapshot_id": "ax-fresh", "element_id": "#999" }),
                    &actx,
                )
                .unwrap()
                .response["status"],
            json!("element_not_found")
        );
        assert!(
            press_tool
                .preflight_before_approval_with_ctx(
                    &json!({ "snapshot_id": "ax-fresh", "element_id": "#2" }),
                    &actx,
                )
                .is_none()
        );
        assert!(
            type_tool
                .preflight_before_approval_with_ctx(
                    &json!({ "snapshot_id": "ax-fresh", "element_id": "#1", "text": "1+1" }),
                    &actx,
                )
                .is_none()
        );
        assert!(
            submit_tool
                .preflight_before_approval_with_ctx(
                    &json!({ "snapshot_id": "ax-fresh", "element_id": "#1" }),
                    &actx,
                )
                .is_none()
        );

        // 4. OpenAppTool::assess_call fills target_app, external_content_app, and high-risk sink boundary.
        let mock_desktop = Arc::new(MockDesktopExecutor::new(vec![
            AppEntry {
                display_name: "Calculator".into(),
                bundle_name: Some("Calculator".into()),
                bundle_id: "com.apple.calculator".into(),
                app_path: PathBuf::from("/System/Applications/Calculator.app"),
                aliases: vec!["计算器".into()],
            },
            AppEntry {
                display_name: "Terminal".into(),
                bundle_name: Some("Terminal".into()),
                bundle_id: "com.apple.Terminal".into(),
                app_path: PathBuf::from("/System/Applications/Utilities/Terminal.app"),
                aliases: vec!["终端".into()],
            },
        ]));
        let open_app = OpenAppTool::new(mock_desktop, policy);
        let calc_assess = open_app.assess_call(
            &json!({ "app_query": "Calculator" }),
            &ToolAssessmentContext::default(),
        );
        assert_eq!(
            calc_assess.target_app.as_deref(),
            Some("Calculator (com.apple.calculator)")
        );
        assert!(!calc_assess.high_risk_sink);
        assert!(!calc_assess.external_content_app);
        assert!(is_eligible_for_app_for_turn_lease(&calc_assess));

        let term_assess = open_app.assess_call(
            &json!({ "app_query": "Terminal" }),
            &ToolAssessmentContext::default(),
        );
        assert_eq!(
            term_assess.target_app.as_deref(),
            Some("Terminal (com.apple.Terminal)")
        );
        assert!(term_assess.high_risk_sink);
        assert!(!is_eligible_for_app_for_turn_lease(&term_assess));
    }

    #[test]
    fn m4_polish_r2_high2_medium1_medium2_medium3_low3_security_regressions() {
        use furifuri_agent::ToolAssessmentContext;
        use furifuri_core::{
            ActionEgress, ActionPhase, ActionReversibility,
            is_eligible_for_app_for_turn_lease, resolve_app_lease_key,
        };

        let exec = Arc::new(MockUiActionExecutor::default());
        let cache = SharedAxSnapshotCache::new();
        let policy = SharedDesktopPolicy::new(DesktopSettings {
            ui_control_enabled: true,
            ..DesktopSettings::default()
        });
        let sensitive = Arc::new(SensitiveAppPolicy::default());
        let type_tool = FocusAndTypeTool::new(
            Arc::clone(&exec) as Arc<dyn UiActionExecutor>,
            cache.clone(),
            policy.clone(),
            Arc::clone(&sensitive),
        );
        let press_tool = PressElementTool::new(
            Arc::clone(&exec) as Arc<dyn UiActionExecutor>,
            cache.clone(),
            policy.clone(),
            Arc::clone(&sensitive),
        );
        let submit_tool = SubmitElementTool::new(
            Arc::clone(&exec) as Arc<dyn UiActionExecutor>,
            cache.clone(),
            policy.clone(),
            Arc::clone(&sensitive),
        );

        let clean_ctx = ToolAssessmentContext {
            turn_id: "turn-1".to_owned(),
            ..ToolAssessmentContext::default()
        };

        // 1. [HIGH-2] focus_and_type(submit=false) with \n, \r, or control char MUST escalate
        //    to Commit + Irreversible + External (cannot mint or consume AppForTurn lease!).
        cache.store_for_owner(
            &clean_ctx.turn_id,
            sample_ui_control_snapshot(
                "ax-wechat-fresh",
                "WeChat",
                "com.tencent.xinWeChat",
                "Chat",
            ),
        );
        let safe_stage = type_tool.assess_call(
            &json!({
                "snapshot_id": "ax-wechat-fresh",
                "element_id": "#1",
                "text": "hello world",
                "submit": false
            }),
            &clean_ctx,
        );
        assert_eq!(safe_stage.phase, ActionPhase::Stage);
        assert_eq!(safe_stage.risk.reversibility, ActionReversibility::Reversible);
        assert_eq!(safe_stage.risk.egress, ActionEgress::Local);
        assert!(safe_stage.external_content_app);
        assert!(is_eligible_for_app_for_turn_lease(&safe_stage));

        for payload in ["hello\n", "hello\r", "hello\r\n", "hello\u{001B}[A"] {
            let escalated = type_tool.assess_call(
                &json!({
                    "snapshot_id": "ax-wechat-fresh",
                    "element_id": "#1",
                    "text": payload,
                    "submit": false
                }),
                &clean_ctx,
            );
            assert_eq!(
                escalated.phase,
                ActionPhase::Commit,
                "payload {payload:?} must escalate to Commit"
            );
            assert_eq!(
                escalated.risk.reversibility,
                ActionReversibility::Irreversible,
                "payload {payload:?} must be Irreversible"
            );
            assert_eq!(
                escalated.risk.egress,
                ActionEgress::External,
                "payload {payload:?} must be External"
            );
            assert!(
                !is_eligible_for_app_for_turn_lease(&escalated),
                "payload {payload:?} must NEVER be eligible for AppForTurn lease"
            );
        }

        // 2. [HIGH-2] IDE hosts (VS Code, Cursor, Zed, JetBrains) and terminal-labeled elements
        //    or windows MUST be treated as high_risk_sink and blocked from AppForTurn lease.
        for (app_name, bundle_id, win_title) in [
            ("Visual Studio Code", "com.microsoft.VSCode", "workspace"),
            ("Cursor", "com.todesktop.230313mzl4w4u92", "furifuri"),
            ("Zed", "dev.zed.Zed", "lib.rs"),
            ("RustRover", "com.jetbrains.rustrover", "project"),
            ("Notes", "com.apple.Notes", "zsh - interactive terminal"),
        ] {
            cache.store_for_owner(
                &clean_ctx.turn_id,
                sample_ui_control_snapshot("ax-ide-or-term", app_name, bundle_id, win_title),
            );
            let a_type = type_tool.assess_call(
                &json!({
                    "snapshot_id": "ax-ide-or-term",
                    "element_id": "#1",
                    "text": "ls",
                    "submit": false
                }),
                &clean_ctx,
            );
            assert!(
                a_type.high_risk_sink,
                "{app_name} ({bundle_id} / {win_title}) must be high_risk_sink for focus_and_type"
            );
            assert!(!is_eligible_for_app_for_turn_lease(&a_type));

            let a_press = press_tool.assess_call(
                &json!({ "snapshot_id": "ax-ide-or-term", "element_id": "#2" }),
                &clean_ctx,
            );
            assert!(
                a_press.high_risk_sink,
                "{app_name} ({bundle_id} / {win_title}) must be high_risk_sink for press_element"
            );
            assert!(!is_eligible_for_app_for_turn_lease(&a_press));
        }

        // Terminal-labeled element inside an otherwise ordinary app window.
        let mut elem_term_snap = sample_ui_control_snapshot(
            "ax-term-elem",
            "Notes",
            "com.apple.Notes",
            "Scratchpad",
        );
        elem_term_snap.elements[0].label = Some("Integrated Terminal".to_owned());
        cache.store_for_owner(&clean_ctx.turn_id, elem_term_snap);
        let a_elem_term = type_tool.assess_call(
            &json!({
                "snapshot_id": "ax-term-elem",
                "element_id": "#1",
                "text": "echo hi",
                "submit": false
            }),
            &clean_ctx,
        );
        assert!(a_elem_term.high_risk_sink);
        assert!(!is_eligible_for_app_for_turn_lease(&a_elem_term));

        // 3. [MEDIUM-1] Stale / missing snapshot MUST NOT fall back to ctx.foreground!
        let notes_fg_ctx = ToolAssessmentContext {
            turn_id: "turn-1".to_owned(),
            foreground: Some(furifuri_core::ForegroundContext {
                app_name: "Notes".to_owned(),
                window_title: "Daily".to_owned(),
                handle_token: "pid:1234".to_owned(),
                bundle_id: Some("com.apple.Notes".to_owned()),
                window_id: None,
                window_frame: None,
            }),
            ..ToolAssessmentContext::default()
        };
        cache.store_for_owner_with_captured_at(
            &notes_fg_ctx.turn_id,
            sample_ui_control_snapshot("ax-stale-med1", "Safari", "com.apple.Safari", "Docs"),
            1,
        );
        let stale_type = type_tool.assess_call(
            &json!({
                "snapshot_id": "ax-stale-med1",
                "element_id": "#1",
                "text": "hello",
                "submit": false
            }),
            &notes_fg_ctx,
        );
        assert_eq!(stale_type.target_app, None);
        assert_eq!(stale_type.target_app_id, None);
        assert!(stale_type.high_risk_sink);
        assert!(!is_eligible_for_app_for_turn_lease(&stale_type));

        let stale_press = press_tool.assess_call(
            &json!({ "snapshot_id": "ax-stale-med1", "element_id": "#2" }),
            &notes_fg_ctx,
        );
        assert_eq!(stale_press.target_app, None);
        assert_eq!(stale_press.target_app_id, None);
        assert!(stale_press.high_risk_sink);
        assert!(!is_eligible_for_app_for_turn_lease(&stale_press));

        // 4. [MEDIUM-2] AXSecureTextField on ordinary app (Safari) and SensitiveAppPolicy app
        //    (1Password) MUST short-circuit in preflight_before_approval for all 3 UI tools!
        let mut safari_sec = sample_ui_control_snapshot(
            "ax-safari-sec",
            "Safari",
            "com.apple.Safari",
            "Sign In",
        );
        safari_sec.elements.push(AxElementSnapshot {
            element_id: "#sec".to_owned(),
            role: "AXSecureTextField".to_owned(),
            subrole: None,
            label: Some("Password".to_owned()),
            value: Some("[REDACTED]".to_owned()),
            placeholder: None,
            frame: Some(furifuri_core::ScreenRect::new(260.0, 140.0, 320.0, 28.0)),
            enabled: true,
            focused: false,
            is_secure: true,
            is_editable: true,
            in_web_area: false,
            actions: Vec::new(),
        });
        cache.store_for_owner(&clean_ctx.turn_id, safari_sec);
        assert_eq!(
            type_tool
                .preflight_before_approval_with_ctx(
                    &json!({ "snapshot_id": "ax-safari-sec", "element_id": "#sec", "text": "pw" }),
                    &clean_ctx,
                )
                .unwrap()
                .response["status"],
            json!("secure_field_blocked")
        );
        assert_eq!(
            press_tool
                .preflight_before_approval_with_ctx(
                    &json!({ "snapshot_id": "ax-safari-sec", "element_id": "#sec" }),
                    &clean_ctx,
                )
                .unwrap()
                .response["status"],
            json!("secure_field_blocked")
        );
        assert_eq!(
            submit_tool
                .preflight_before_approval_with_ctx(
                    &json!({ "snapshot_id": "ax-safari-sec", "element_id": "#sec" }),
                    &clean_ctx,
                )
                .unwrap()
                .response["status"],
            json!("secure_field_blocked")
        );

        cache.store_for_owner(
            &clean_ctx.turn_id,
            sample_ui_control_snapshot("ax-1pass", "1Password", "com.1password.1password", "Vault"),
        );
        assert_eq!(
            type_tool
                .preflight_before_approval_with_ctx(
                    &json!({ "snapshot_id": "ax-1pass", "element_id": "#1", "text": "hi" }),
                    &clean_ctx,
                )
                .unwrap()
                .response["status"],
            json!("sensitive_app_blocked")
        );
        assert_eq!(
            press_tool
                .preflight_before_approval_with_ctx(
                    &json!({ "snapshot_id": "ax-1pass", "element_id": "#2" }),
                    &clean_ctx,
                )
                .unwrap()
                .response["status"],
            json!("sensitive_app_blocked")
        );
        assert_eq!(
            submit_tool
                .preflight_before_approval_with_ctx(&json!({ "snapshot_id": "ax-1pass" }), &clean_ctx)
                .unwrap()
                .response["status"],
            json!("sensitive_app_blocked")
        );

        // 5. [MEDIUM-3] >100-char bundle_id produces identical target_app_id and lease key
        //    across OpenAppTool and PressElementTool / FocusAndTypeTool (unified 160-char limit).
        let long_bundle = format!("com.example.{}", "a".repeat(120));
        assert!(long_bundle.len() > 100 && long_bundle.len() < 160);
        let mock_desktop: Arc<dyn DesktopActionExecutor> = Arc::new(MockDesktopExecutor::new(vec![AppEntry {
            display_name: "LongBundleApp".into(),
            bundle_name: Some("LongBundleApp".into()),
            bundle_id: long_bundle.clone(),
            app_path: PathBuf::from("/Applications/LongBundleApp.app"),
            aliases: Vec::new(),
        }]));
        let open_app = OpenAppTool::new(Arc::clone(&mock_desktop), policy.clone());
        let open_assess = open_app.assess_call(
            &json!({ "app_query": "LongBundleApp" }),
            &clean_ctx,
        );
        cache.store_for_owner(
            &clean_ctx.turn_id,
            sample_ui_control_snapshot("ax-long-bundle", "LongBundleApp", &long_bundle, "Main"),
        );
        let press_assess = press_tool.assess_call(
            &json!({ "snapshot_id": "ax-long-bundle", "element_id": "#2" }),
            &clean_ctx,
        );
        assert_eq!(open_assess.target_app_id, Some(long_bundle.clone()));
        assert_eq!(press_assess.target_app_id, Some(long_bundle));
        assert_eq!(
            resolve_app_lease_key(&open_assess),
            resolve_app_lease_key(&press_assess)
        );

        // 6. [LOW-3] QuitAppTool::action_risk() MUST report Irreversible.
        let quit_tool = QuitAppTool::new(mock_desktop, policy);
        assert_eq!(
            quit_tool.action_risk().reversibility,
            ActionReversibility::Irreversible
        );
    }

    #[test]
    fn m5_pr0_external_content_app_and_web_area_classification() {
        // Browsers, WebViews, IM/social/collab, mail, and Electron shells -> true.
        for (bundle_id, app_name) in [
            (Some("com.apple.Safari"), Some("Safari")),
            (Some("com.google.Chrome"), Some("Google Chrome")),
            (Some("company.thebrowser.Browser"), Some("Arc")),
            (Some("company.thebrowser.dia"), Some("Dia")),
            (Some("com.microsoft.edgemac"), Some("Microsoft Edge")),
            (Some("org.mozilla.firefox"), Some("Firefox")),
            (Some("org.mozilla.floorp"), Some("Floorp")),
            (Some("org.mozilla.librewolf"), Some("LibreWolf")),
            (Some("net.waterfox.waterfox"), Some("Waterfox")),
            (Some("org.torproject.torbrowser"), Some("Tor Browser")),
            (Some("com.example.msedgewebview2"), Some("Embedded")),
            (Some("com.brave.Browser"), Some("Brave Browser")),
            (Some("com.tencent.xinWeChat"), Some("WeChat")),
            (Some("com.tencent.qq"), Some("QQ")),
            (Some("com.tencent.tim"), Some("TIM")),
            (Some("com.tencent.meeting"), Some("腾讯会议")),
            (Some("ru.keepcoder.Telegram"), Some("Telegram")),
            (Some("com.tinyspeck.slackmacgap"), Some("Slack")),
            (Some("com.hnc.Discord"), Some("Discord")),
            (Some("net.whatsapp.WhatsApp"), Some("WhatsApp")),
            (Some("com.electron.lark"), Some("Feishu")),
            (Some("im.riot.app"), Some("Element")),
            (Some("Mattermost.Desktop"), Some("Mattermost")),
            (Some("Cisco-Systems.Spark"), Some("Webex")),
            (Some("com.cisco.webexmeetingsapp"), Some("Webex")),
            (Some("com.skype.skype"), Some("Skype")),
            (Some("com.apple.mail"), Some("Mail")),
            (Some("com.microsoft.Outlook"), Some("Microsoft Outlook")),
            (Some("com.readdle.smartemail-Mac"), Some("Spark")),
            (Some("com.tencent.Foxmail"), Some("Foxmail")),
            (Some("com.netease.macmail"), Some("网易邮箱大师")),
            (Some("ch.protonmail.desktop"), Some("Proton Mail")),
            (Some("com.postbox-inc.postbox"), Some("Postbox")),
            (Some("com.emclient.mail.client"), Some("eM Client")),
            (Some("com.hey.app"), Some("HEY")),
            (Some("notion.id"), Some("Notion")),
            (Some("com.example.host"), Some("邮箱大师")),
            (None, Some("微信")),
            (None, Some("飞书")),
        ] {
            assert!(
                is_external_content_app(bundle_id, app_name, false),
                "expected external_content_app=true for ({bundle_id:?}, {app_name:?})"
            );
        }

        // Fail-closed: missing or whitespace-only bundle_id MUST return true even for unknown/native names!
        assert!(is_external_content_app(None, Some("CustomShell"), false));
        assert!(is_external_content_app(None, Some("Calculator"), false));
        assert!(is_external_content_app(Some("   "), Some("Calculator"), false));
        assert!(is_external_content_app(Some("\u{202E}"), Some("Notes"), false));

        // Local native apps without AXWebArea -> false.
        for (bundle_id, app_name) in [
            (Some("com.apple.calculator"), Some("Calculator")),
            (Some("com.apple.Notes"), Some("Notes")),
            (Some("com.apple.finder"), Some("Finder")),
            (Some("com.apple.iCal"), Some("Calendar")),
            (Some("com.apple.clock"), Some("Clock")),
            (Some("com.apple.Preview"), Some("Preview")),
            (Some("com.apple.TextEdit"), Some("TextEdit")),
        ] {
            assert!(
                !is_external_content_app(bundle_id, app_name, false),
                "expected external_content_app=false for native ({bundle_id:?}, {app_name:?})"
            );
            // Any element inside an AXWebArea subtree MUST classify as external content even in a native app!
            assert!(
                is_external_content_app(bundle_id, app_name, true),
                "in_web_area=true must force external_content_app=true for ({bundle_id:?}, {app_name:?})"
            );
        }

        // Web-area role helper & FocusAndTypeTool propagation from AxElementSnapshot.in_web_area.
        assert!(is_web_area_ax_role("AXWebArea", None));
        assert!(!is_web_area_ax_role("AXButton", None));

        let exec = Arc::new(MockUiActionExecutor::default());
        let cache = SharedAxSnapshotCache::new();
        let mut native_web_snap = sample_ui_control_snapshot(
            "ax-notes-web",
            "Notes",
            "com.apple.Notes",
            "Embedded Preview",
        );
        native_web_snap.elements[0].in_web_area = true;
        cache.store_for_owner("turn-web", native_web_snap);
        let type_tool = FocusAndTypeTool::new(
            exec,
            cache,
            SharedDesktopPolicy::new(DesktopSettings {
                ui_control_enabled: true,
                ..DesktopSettings::default()
            }),
            Arc::new(SensitiveAppPolicy::default()),
        );
        let ctx = furifuri_agent::ToolAssessmentContext {
            turn_id: "turn-web".to_owned(),
            ..furifuri_agent::ToolAssessmentContext::default()
        };
        let web_assess = type_tool.assess_call(
            &json!({ "snapshot_id": "ax-notes-web", "element_id": "#1", "text": "hi" }),
            &ctx,
        );
        assert!(web_assess.external_content_app);
    }

    #[test]
    fn m5_pr0_snapshot_cache_owner_isolation_lru_and_bounded_180s_ttl_renewal() {
        let cache = SharedAxSnapshotCache::with_capacity(16);
        let t0 = 1_700_000_000_000u64;
        let ttl = DEFAULT_AX_SNAPSHOT_MAX_AGE_MS;
        let hard_cap = DEFAULT_AX_SNAPSHOT_HARD_CAP_MS;

        // 1. Owner isolation: turn-A snapshot cannot be resolved by turn-B.
        cache.store_for_owner_with_captured_at(
            "turn-A",
            sample_ui_control_snapshot("ax-a1", "Calculator", "com.apple.calculator", "Calculator"),
            t0,
        );
        assert!(
            cache
                .lookup_fresh_snapshot_for_owner_at_ms("turn-A", "ax-a1", ttl, hard_cap, t0 + 10_000)
                .is_ok()
        );
        assert_eq!(
            cache
                .lookup_fresh_snapshot_for_owner_at_ms("turn-B", "ax-a1", ttl, hard_cap, t0 + 10_000)
                .unwrap_err()
                .0,
            "snapshot_owner_mismatch"
        );
        assert_eq!(
            cache
                .lookup_fresh_snapshot_for_owner_at_ms(
                    "turn-A",
                    "ax-does-not-exist",
                    ttl,
                    hard_cap,
                    t0 + 10_000,
                )
                .unwrap_err()
                .0,
            "snapshot_mismatch"
        );

        // 2. Bounded TTL renewal: initial 60s, renew +60s at t=50s, alive at t=100s,
        //    renew again at t=110s, alive at t=165s, HARD EXPIRED at t=180_001ms!
        assert_eq!(
            cache
                .lookup_fresh_snapshot_for_owner_at_ms("turn-A", "ax-a1", ttl, hard_cap, t0 + 60_001)
                .unwrap_err()
                .0,
            "stale_snapshot"
        );
        // Navigation commit or drift > 80pt MUST NOT renew!
        assert!(!cache.renew_for_owner_at_ms(
            "turn-A",
            "ax-a1",
            4242,
            "Calculator",
            true,
            Some(5.0),
            ttl,
            hard_cap,
            t0 + 50_000,
        ));
        assert!(!cache.renew_for_owner_at_ms(
            "turn-A",
            "ax-a1",
            4242,
            "Calculator",
            false,
            Some(85.0),
            ttl,
            hard_cap,
            t0 + 50_000,
        ));
        // Valid same-window non-navigation renewal with drift <= 80pt succeeds.
        assert!(cache.renew_for_owner_at_ms(
            "turn-A",
            "ax-a1",
            4242,
            "Calculator",
            false,
            Some(12.0),
            ttl,
            hard_cap,
            t0 + 50_000,
        ));
        assert!(
            cache
                .lookup_fresh_snapshot_for_owner_at_ms("turn-A", "ax-a1", ttl, hard_cap, t0 + 100_000)
                .is_ok()
        );
        // Wrong PID or changed window_title MUST NOT renew!
        assert!(!cache.renew_for_owner_at_ms(
            "turn-A",
            "ax-a1",
            9999,
            "Calculator",
            false,
            None,
            ttl,
            hard_cap,
            t0 + 105_000,
        ));
        assert!(!cache.renew_for_owner_at_ms(
            "turn-A",
            "ax-a1",
            4242,
            "Different Window",
            false,
            None,
            ttl,
            hard_cap,
            t0 + 105_000,
        ));
        // Valid renewal at t=110s -> alive at t=165s, but hard cap 180s rejects at t=180_001ms.
        assert!(cache.renew_for_owner_at_ms(
            "turn-A",
            "ax-a1",
            4242,
            "Calculator",
            false,
            None,
            ttl,
            hard_cap,
            t0 + 110_000,
        ));
        assert!(
            cache
                .lookup_fresh_snapshot_for_owner_at_ms("turn-A", "ax-a1", ttl, hard_cap, t0 + 165_000)
                .is_ok()
        );
        assert_eq!(
            cache
                .lookup_fresh_snapshot_for_owner_at_ms("turn-A", "ax-a1", ttl, hard_cap, t0 + 180_001)
                .unwrap_err()
                .0,
            "stale_snapshot"
        );
        assert!(!cache.renew_for_owner_at_ms(
            "turn-A",
            "ax-a1",
            4242,
            "Calculator",
            false,
            None,
            ttl,
            hard_cap,
            t0 + 180_001,
        ));

        // 3. 16-entry LRU capacity eviction & clear().
        cache.clear();
        assert!(cache.is_empty());
        for i in 0..20 {
            cache.store_for_owner_with_captured_at(
                "turn-lru",
                sample_ui_control_snapshot(
                    &format!("ax-{i}"),
                    "Calculator",
                    "com.apple.calculator",
                    "Calculator",
                ),
                t0 + (i as u64) * 100,
            );
        }
        assert_eq!(cache.len(), 16);
        assert_eq!(
            cache
                .lookup_fresh_snapshot_for_owner_at_ms("turn-lru", "ax-0", ttl, hard_cap, t0 + 5_000)
                .unwrap_err()
                .0,
            "snapshot_mismatch"
        );
        assert!(
            cache
                .lookup_fresh_snapshot_for_owner_at_ms("turn-lru", "ax-19", ttl, hard_cap, t0 + 5_000)
                .is_ok()
        );
    }

    #[tokio::test]
    async fn m5_pr0_open_app_index_ttl_cache_preflight_fast_fail_and_external_content_flag() {
        use furifuri_agent::ToolAssessmentContext;
        use std::time::Duration;

        let executor = Arc::new(MockDesktopExecutor::new(vec![
            AppEntry::new("Calculator", "com.apple.calculator", "/System/Applications/Calculator.app"),
            AppEntry::new("Safari", "com.apple.Safari", "/System/Applications/Safari.app"),
            AppEntry::new("Mole", "com.example.mole", "/Applications/Mole.app"),
            AppEntry::new("Mole Cleaner", "com.example.mole.cleaner", "/Applications/Mole Cleaner.app"),
        ]));
        let tool = OpenAppTool::new(
            Arc::clone(&executor) as Arc<dyn DesktopActionExecutor>,
            SharedDesktopPolicy::default(),
        )
        .with_index_cache_ttl(Duration::from_millis(60));

        let ctx = ToolAssessmentContext::default();

        // 1. Preflight + assess_call + execute within TTL hit cached index -> only 1 underlying scan!
        assert!(
            tool.preflight_before_approval_with_ctx(&json!({ "app_query": "Calculator" }), &ctx)
                .is_none()
        );
        let calc_assess = tool.assess_call(&json!({ "app_query": "Calculator" }), &ctx);
        assert!(!calc_assess.external_content_app);
        let safari_assess = tool.assess_call(&json!({ "app_query": "Safari" }), &ctx);
        assert!(safari_assess.external_content_app);
        let exec_ok = tool
            .execute(json!({ "app_query": "Calculator" }), make_ctx())
            .await
            .unwrap();
        assert_eq!(exec_ok.response["status"], json!("launched"));
        assert_eq!(executor.list_indexed_call_count(), 1);

        // 2. Preflight fast-fails `ambiguous` from cache (still 1 scan!), while `not_found` on a
        //    cache hit performs a 1x cache-invalidating rescan so newly installed apps aren't missed.
        let amb = tool
            .preflight_before_approval_with_ctx(&json!({ "app_query": "Mol" }), &ctx)
            .expect("ambiguous must short-circuit in preflight");
        assert_eq!(amb.response["status"], json!("ambiguous"));
        assert_eq!(executor.list_indexed_call_count(), 1);

        let nf = tool
            .preflight_before_approval_with_ctx(&json!({ "app_query": "NoSuchApp999" }), &ctx)
            .expect("not_found must short-circuit in preflight");
        assert_eq!(nf.response["status"], json!("not_found"));
        assert_eq!(executor.list_indexed_call_count(), 2);

        // 2b. Newly installed app added inside the 4s TTL window is immediately discovered via
        //     cache-hit NotFound rescan (zero transient false negative!).
        executor.set_apps(vec![
            AppEntry::new("Calculator", "com.apple.calculator", "/System/Applications/Calculator.app"),
            AppEntry::new("Safari", "com.apple.Safari", "/System/Applications/Safari.app"),
            AppEntry::new("FreshApp", "com.example.freshapp", "/Applications/FreshApp.app"),
        ]);
        assert!(
            tool.preflight_before_approval_with_ctx(&json!({ "app_query": "FreshApp" }), &ctx)
                .is_none()
        );
        assert_eq!(executor.list_indexed_call_count(), 3);

        // 2c. launch_app failure invalidates cache immediately so the next call rescans cleanly.
        executor.set_launch_failure(Some("application bundle removed".to_owned()));
        let launch_err = tool
            .execute(json!({ "app_query": "FreshApp" }), make_ctx())
            .await
            .unwrap();
        assert!(launch_err.is_error);
        executor.set_launch_failure(None);
        assert!(
            tool.preflight_before_approval_with_ctx(&json!({ "app_query": "Safari" }), &ctx)
                .is_none()
        );
        assert_eq!(executor.list_indexed_call_count(), 4);

        // 3. After TTL expires, next call refreshes the app index cleanly.
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            tool.preflight_before_approval_with_ctx(&json!({ "app_query": "Safari" }), &ctx)
                .is_none()
        );
        assert_eq!(executor.list_indexed_call_count(), 5);
    }

    #[tokio::test]
    async fn m5_pr0_run_ui_sequence_quota_l2_last_constraint_binding_hash_and_zero_grace_abort() {
        use furifuri_agent::ToolAssessmentContext;
        use furifuri_core::{
            ActionPhase, ActionReversibility, OverlayRect, is_eligible_for_app_for_turn_lease,
        };
        use std::sync::atomic::AtomicUsize;

        let probe = Arc::new(MockUiInputSafetyProbe::new_idle());
        let approval_ts = SharedApprovalTimestamp::new();
        let exec = Arc::new(
            MockUiActionExecutor::new(
                AxPermissionStatus::Granted,
                Arc::clone(&probe) as Arc<dyn UiInputSafetyProbe>,
            )
            .with_approval_timestamp(approval_ts.clone()),
        );
        exec.set_post_approval_settle_budget(
            std::time::Duration::from_millis(120),
            std::time::Duration::from_millis(1),
        );

        let cache = SharedAxSnapshotCache::new();
        let policy = SharedDesktopPolicy::new(DesktopSettings {
            ui_control_enabled: true,
            ..DesktopSettings::default()
        });
        let sensitive = Arc::new(SensitiveAppPolicy::default());
        let seq_tool = RunUiSequenceTool::new(
            Arc::clone(&exec) as Arc<dyn UiActionExecutor>,
            cache.clone(),
            policy.clone(),
            Arc::clone(&sensitive),
        );

        let actx = ToolAssessmentContext {
            turn_id: "turn-1".to_owned(),
            ..ToolAssessmentContext::default()
        };

        let make_calc_snapshot = |id: &str| AxWindowSnapshot {
            snapshot_id: id.to_owned(),
            pid: 4242,
            app_name: "Calculator".to_owned(),
            bundle_id: Some("com.apple.calculator".to_owned()),
            window_title: "Calculator".to_owned(),
            window_frame: Some(furifuri_core::ScreenRect::new(100.0, 100.0, 300.0, 420.0)),
            truncated: false,
            elapsed_ms: 4,
            elements: vec![
                AxElementSnapshot {
                    element_id: "#1".to_owned(),
                    role: "AXButton".to_owned(),
                    subrole: None,
                    label: Some("1".to_owned()),
                    value: None,
                    placeholder: None,
                    frame: Some(furifuri_core::ScreenRect::new(120.0, 300.0, 48.0, 48.0)),
                    enabled: true,
                    focused: false,
                    is_secure: false,
                    is_editable: false,
                    in_web_area: false,
                    actions: vec!["AXPress".to_owned()],
                },
                AxElementSnapshot {
                    element_id: "#2".to_owned(),
                    role: "AXButton".to_owned(),
                    subrole: None,
                    label: Some("+".to_owned()),
                    value: None,
                    placeholder: None,
                    frame: Some(furifuri_core::ScreenRect::new(240.0, 300.0, 48.0, 48.0)),
                    enabled: true,
                    focused: false,
                    is_secure: false,
                    is_editable: false,
                    in_web_area: false,
                    actions: vec!["AXPress".to_owned()],
                },
                AxElementSnapshot {
                    element_id: "#3".to_owned(),
                    role: "AXButton".to_owned(),
                    subrole: None,
                    label: Some("=".to_owned()),
                    value: None,
                    placeholder: None,
                    frame: Some(furifuri_core::ScreenRect::new(240.0, 360.0, 48.0, 48.0)),
                    enabled: true,
                    focused: false,
                    is_secure: false,
                    is_editable: false,
                    in_web_area: false,
                    actions: vec!["AXPress".to_owned()],
                },
                AxElementSnapshot {
                    element_id: "#4".to_owned(),
                    role: "AXTextField".to_owned(),
                    subrole: None,
                    label: Some("Memo".to_owned()),
                    value: Some(String::new()),
                    placeholder: None,
                    frame: Some(furifuri_core::ScreenRect::new(120.0, 140.0, 200.0, 28.0)),
                    enabled: true,
                    focused: false,
                    is_secure: false,
                    is_editable: true,
                    in_web_area: false,
                    actions: vec![],
                },
                AxElementSnapshot {
                    element_id: "#5".to_owned(),
                    role: "AXButton".to_owned(),
                    subrole: None,
                    label: Some("发送".to_owned()),
                    value: None,
                    placeholder: None,
                    frame: Some(furifuri_core::ScreenRect::new(120.0, 200.0, 64.0, 28.0)),
                    enabled: true,
                    focused: false,
                    is_secure: false,
                    is_editable: false,
                    in_web_area: false,
                    actions: vec!["AXPress".to_owned()],
                },
            ],
        };
        cache.store_for_owner("turn-1", make_calc_snapshot("ax-calc-1"));
        exec.set_live_foreground(ForegroundAppInfo::new(
            Some(4242),
            Some("Calculator"),
            Some("com.apple.calculator"),
            Some("Calculator"),
        ));

        // 1. Quota weight = steps.len(); staged_text_write_count counts focus_and_type steps.
        let calc_seq_args = json!({
            "snapshot_id": "ax-calc-1",
            "steps": [
                { "action": "press_element", "element_id": "#1" },
                { "action": "press_element", "element_id": "#2" },
                { "action": "press_element", "element_id": "#1" },
                { "action": "press_element", "element_id": "#3" }
            ]
        });
        let l1_assess = seq_tool.assess_call(&calc_seq_args, &actx);
        assert_eq!(seq_tool.ui_action_weight(&calc_seq_args), 4);
        assert_eq!(
            seq_tool.staged_text_write_count(&calc_seq_args, &l1_assess, "帮我算 1+1"),
            0
        );
        assert!(
            seq_tool
                .preflight_before_approval_with_ctx(&calc_seq_args, &actx)
                .is_none()
        );

        // Cross-turn snapshot rejected in preflight!
        let other_turn_ctx = ToolAssessmentContext {
            turn_id: "turn-other".to_owned(),
            ..ToolAssessmentContext::default()
        };
        assert_eq!(
            seq_tool
                .preflight_before_approval_with_ctx(&calc_seq_args, &other_turn_ctx)
                .unwrap()
                .response["status"],
            json!("snapshot_owner_mismatch")
        );

        // 2. L2-must-be-last constraint: destructive / submit / newline in middle step rejected in preflight!
        let bad_mid_l2 = json!({
            "snapshot_id": "ax-calc-1",
            "steps": [
                { "action": "press_element", "element_id": "#5" },
                { "action": "press_element", "element_id": "#1" }
            ]
        });
        assert_eq!(
            seq_tool
                .preflight_before_approval_with_ctx(&bad_mid_l2, &actx)
                .unwrap()
                .response["status"],
            json!("l2_step_must_be_last")
        );
        let bad_mid_submit = json!({
            "snapshot_id": "ax-calc-1",
            "steps": [
                { "action": "submit_element", "element_id": "#4" },
                { "action": "press_element", "element_id": "#1" }
            ]
        });
        assert_eq!(
            seq_tool
                .preflight_before_approval_with_ctx(&bad_mid_submit, &actx)
                .unwrap()
                .response["status"],
            json!("l2_step_must_be_last")
        );

        // Trailing L2 step is permitted in preflight, marks batch Irreversible (no AppForTurn),
        // and aims target_rect at the highest-risk (trailing L2) step!
        let trailing_l2 = json!({
            "snapshot_id": "ax-calc-1",
            "steps": [
                { "action": "focus_and_type", "element_id": "#4", "text": "hello", "clear_first": true },
                { "action": "press_element", "element_id": "#5" }
            ]
        });
        assert!(
            seq_tool
                .preflight_before_approval_with_ctx(&trailing_l2, &actx)
                .is_none()
        );
        let l2_assess = seq_tool.assess_call(&trailing_l2, &actx);
        assert_eq!(
            seq_tool.staged_text_write_count(&trailing_l2, &l2_assess, "随便点一下"),
            1
        );
        assert_eq!(l2_assess.risk.reversibility, ActionReversibility::Irreversible);
        assert!(!is_eligible_for_app_for_turn_lease(&l2_assess));
        assert_eq!(
            l2_assess.target_rect,
            Some(OverlayRect::new(120, 200, 64, 28).unwrap())
        );
        assert!(
            l2_assess
                .target_summary
                .as_deref()
                .unwrap()
                .starts_with("共 2 步 ·")
        );

        // Pure L1 Calculator sequence is eligible for AppForTurn, aims target_rect at step 1,
        // and has a lossless SHA-256 approval_binding_hash that changes if ANY step changes!
        assert_eq!(l1_assess.phase, ActionPhase::Commit);
        assert_eq!(l1_assess.risk.reversibility, ActionReversibility::Reversible);
        assert!(!l1_assess.external_content_app);
        assert!(is_eligible_for_app_for_turn_lease(&l1_assess));
        assert_eq!(
            l1_assess.target_rect,
            Some(OverlayRect::new(120, 300, 48, 48).unwrap())
        );
        let mut mutated_seq = calc_seq_args.clone();
        mutated_seq["steps"][2]["element_id"] = json!("#2");
        let mutated_assess = seq_tool.assess_call(&mutated_seq, &actx);
        assert_ne!(
            l1_assess.approval_binding_hash,
            mutated_assess.approval_binding_hash
        );

        // 3. Happy path execution: 4 Calculator presses succeed in one call, steps 2..=4 use zero-grace yield.
        let ok_res = seq_tool.execute(calc_seq_args.clone(), make_ctx()).await.unwrap();
        assert_eq!(ok_res.response["ok"], json!(true));
        assert_eq!(ok_res.response["completed_steps"].as_array().unwrap().len(), 4);
        assert_eq!(ok_res.response["total_steps"], json!(4));
        assert_eq!(exec.zero_grace_step_count(), 3);
        assert_eq!(exec.recorded_actions().len(), 4);

        // 4. Zero-grace 400ms HID yield on step 2: even immediately after approval_ts.record_now(),
        //    if the human touches mouse/keyboard between step 1 and step 2 (idle=120ms), step 2
        //    MUST abort immediately with zero blind retries and return completed_steps=[step 0]!
        exec.clear_recorded_actions();
        approval_ts.record_now();
        probe.set_seconds_since_last_input(Some(1.0));
        let probe_for_hook = Arc::clone(&probe);
        let hook_calls = Arc::new(AtomicUsize::new(0));
        let hook_calls_clone = Arc::clone(&hook_calls);
        exec.set_after_action_hook(Some(Arc::new(move |_step| {
            if hook_calls_clone.fetch_add(1, Ordering::SeqCst) == 0 {
                // Human touches input right after step 1 finishes.
                probe_for_hook.set_seconds_since_last_input(Some(0.12));
            }
        })));
        let aborted_hid = seq_tool.execute(calc_seq_args.clone(), make_ctx()).await.unwrap();
        assert_eq!(aborted_hid.response["ok"], json!(false));
        assert_eq!(aborted_hid.response["status"], json!("yielded_to_user_activity"));
        assert_eq!(aborted_hid.response["failed_step_index"], json!(1));
        assert_eq!(aborted_hid.response["completed_steps"].as_array().unwrap().len(), 1);
        assert_eq!(exec.recorded_actions().len(), 1);

        // 5. Mid-sequence element drift (> 80pt) before step 2 -> immediate abort, zero blind click!
        exec.clear_recorded_actions();
        probe.set_seconds_since_last_input(Some(1.0));
        let exec_for_drift = Arc::clone(&exec);
        let drift_calls = Arc::new(AtomicUsize::new(0));
        exec.set_after_action_hook(Some(Arc::new(move |_step| {
            if drift_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                // Shift element #2 by +150pt (> 80pt drift limit) before step 2 runs.
                exec_for_drift.set_live_element_frame(
                    "#2",
                    Some(furifuri_core::ScreenRect::new(390.0, 300.0, 48.0, 48.0)),
                );
            }
        })));
        let aborted_drift = seq_tool.execute(calc_seq_args, make_ctx()).await.unwrap();
        assert_eq!(aborted_drift.response["ok"], json!(false));
        assert_eq!(aborted_drift.response["status"], json!("target_drifted"));
        assert_eq!(aborted_drift.response["failed_step_index"], json!(1));
        assert_eq!(aborted_drift.response["completed_steps"].as_array().unwrap().len(), 1);
        assert_eq!(exec.recorded_actions().len(), 1);
        exec.set_after_action_hook(None);
    }

    #[tokio::test]
    async fn m5_pr0_review_r1_r2_r5_and_followup1_adversarial_regressions() {
        use furifuri_agent::ToolAssessmentContext;
        use furifuri_core::{
            ActionEgress, ActionPhase, ActionReversibility, is_eligible_for_app_for_turn_lease,
        };
        use std::sync::atomic::AtomicUsize;

        let exec = Arc::new(MockUiActionExecutor::default());
        let cache = SharedAxSnapshotCache::new();
        let policy = SharedDesktopPolicy::new(DesktopSettings {
            ui_control_enabled: true,
            ..DesktopSettings::default()
        });
        let sensitive = Arc::new(SensitiveAppPolicy::default());

        let type_tool = FocusAndTypeTool::new(
            Arc::clone(&exec) as Arc<dyn UiActionExecutor>,
            cache.clone(),
            policy.clone(),
            Arc::clone(&sensitive),
        );
        let press_tool = PressElementTool::new(
            Arc::clone(&exec) as Arc<dyn UiActionExecutor>,
            cache.clone(),
            policy.clone(),
            Arc::clone(&sensitive),
        );
        let submit_tool = SubmitElementTool::new(
            Arc::clone(&exec) as Arc<dyn UiActionExecutor>,
            cache.clone(),
            policy.clone(),
            Arc::clone(&sensitive),
        );
        let seq_tool = RunUiSequenceTool::new(
            Arc::clone(&exec) as Arc<dyn UiActionExecutor>,
            cache.clone(),
            policy.clone(),
            Arc::clone(&sensitive),
        );

        let turn_ctx = ToolAssessmentContext {
            turn_id: "turn-real-42".to_owned(),
            ..ToolAssessmentContext::default()
        };
        cache.store_for_owner(
            &turn_ctx.turn_id,
            sample_ui_control_snapshot("ax-r1", "Safari", "com.apple.Safari", "Docs"),
        );

        // 1. [Required-1] approval_summary_with_ctx uses real turn_id for all 4 UI tools
        //    and NEVER degrades to "快照不可用" or "无有效前台窗口快照" or typo "前沿".
        let s_type = type_tool.approval_summary_with_ctx(
            &json!({ "snapshot_id": "ax-r1", "element_id": "#1", "text": "hello" }),
            &turn_ctx,
        );
        assert!(s_type.contains("Safari") && s_type.contains("Search Box"), "got: {s_type}");
        assert!(!s_type.contains("快照不可用"));

        let s_press = press_tool.approval_summary_with_ctx(
            &json!({ "snapshot_id": "ax-r1", "element_id": "#2" }),
            &turn_ctx,
        );
        assert!(s_press.contains("Safari") && s_press.contains("Reload"), "got: {s_press}");
        assert!(!s_press.contains("快照不可用"));

        let s_submit = submit_tool.approval_summary_with_ctx(
            &json!({ "snapshot_id": "ax-r1", "element_id": "#1" }),
            &turn_ctx,
        );
        assert!(s_submit.contains("Safari") && s_submit.contains("Search Box"), "got: {s_submit}");
        assert!(!s_submit.contains("前沿") && !s_submit.contains("无有效前台"));

        // Verify typo "前沿" -> "前台" even on missing snapshot!
        let s_submit_missing = submit_tool.approval_summary_with_ctx(
            &json!({ "snapshot_id": "ax-nonexistent", "element_id": "#1" }),
            &turn_ctx,
        );
        assert!(s_submit_missing.contains("前台"));
        assert!(!s_submit_missing.contains("前沿"));

        let s_seq = seq_tool.approval_summary_with_ctx(
            &json!({
                "snapshot_id": "ax-r1",
                "steps": [
                    { "action": "focus_and_type", "element_id": "#1", "text": "hi" },
                    { "action": "press_element", "element_id": "#2" }
                ]
            }),
            &turn_ctx,
        );
        assert!(
            s_seq.contains("共 2 步") && s_seq.contains("Safari") && s_seq.contains("Reload"),
            "got: {s_seq}"
        );
        assert!(!s_seq.contains("快照不可用"));

        // 2. [Required-2] RunUiSequenceTool::staged_text_write_count trims action identically
        //    to parse_ui_sequence_args so `"focus_and_type "` CANNOT bypass 1-text-stage ceiling!
        let padded_seq = json!({
            "snapshot_id": "ax-r1",
            "steps": [
                { "action": "focus_and_type ", "element_id": "#1", "text": "part1" },
                { "action": " focus_and_type\t", "element_id": "#1", "text": "part2" }
            ]
        });
        let padded_assess = seq_tool.assess_call(&padded_seq, &turn_ctx);
        assert_eq!(
            seq_tool.staged_text_write_count(&padded_seq, &padded_assess, "hello"),
            2
        );

        // 3. [Follow-up-1] Unicode LS (\u{2028}), PS (\u{2029}), and BiDi RLO (\u{202E})
        //    MUST escalate focus_and_type(submit=false) to Commit + Irreversible + External
        //    AND fail middle-step L2 check in run_ui_sequence!
        for payload in ["line1\u{2028}line2", "para1\u{2029}para2", "safe\u{202E}evil"] {
            let escalated = type_tool.assess_call(
                &json!({
                    "snapshot_id": "ax-r1",
                    "element_id": "#1",
                    "text": payload,
                    "submit": false
                }),
                &turn_ctx,
            );
            assert_eq!(escalated.phase, ActionPhase::Commit, "payload {payload:?}");
            assert_eq!(escalated.risk.reversibility, ActionReversibility::Irreversible);
            assert_eq!(escalated.risk.egress, ActionEgress::External);
            assert!(!is_eligible_for_app_for_turn_lease(&escalated));

            let mid_l2 = seq_tool
                .preflight_before_approval_with_ctx(
                    &json!({
                        "snapshot_id": "ax-r1",
                        "steps": [
                            { "action": "focus_and_type", "element_id": "#1", "text": payload },
                            { "action": "press_element", "element_id": "#2" }
                        ]
                    }),
                    &turn_ctx,
                )
                .expect("middle step with LS/PS/BiDi must fail preflight");
            assert_eq!(mid_l2.response["status"], json!("l2_step_must_be_last"));
        }

        // 4. [Required-5] Window title drift:
        //    (a) empty title "" -> non-empty title "New Tab" MUST abort!
        let mut empty_title_snap =
            sample_ui_control_snapshot("ax-empty-title", "Calculator", "com.apple.calculator", "");
        empty_title_snap.pid = 4242;
        cache.store_for_owner("turn-1", empty_title_snap);
        exec.set_live_foreground(ForegroundAppInfo::new(
            Some(4242),
            Some("Calculator"),
            Some("com.apple.calculator"),
            Some("New Tab"),
        ));
        let empty_to_nonempty = seq_tool
            .execute(
                json!({
                    "snapshot_id": "ax-empty-title",
                    "steps": [{ "action": "press_element", "element_id": "#2" }]
                }),
                make_ctx(),
            )
            .await
            .unwrap();
        assert_eq!(empty_to_nonempty.response["ok"], json!(false));
        assert_eq!(empty_to_nonempty.response["status"], json!("target_drifted"));

        //    (b) non-empty title "Calculator" -> empty title "" MUST abort!
        cache.store_for_owner(
            "turn-1",
            sample_ui_control_snapshot(
                "ax-nonempty-title",
                "Calculator",
                "com.apple.calculator",
                "Calculator",
            ),
        );
        exec.set_live_foreground(ForegroundAppInfo::new(
            Some(4242),
            Some("Calculator"),
            Some("com.apple.calculator"),
            Some(""),
        ));
        let nonempty_to_empty = seq_tool
            .execute(
                json!({
                    "snapshot_id": "ax-nonempty-title",
                    "steps": [{ "action": "press_element", "element_id": "#2" }]
                }),
                make_ctx(),
            )
            .await
            .unwrap();
        assert_eq!(nonempty_to_empty.response["ok"], json!(false));
        assert_eq!(nonempty_to_empty.response["status"], json!("target_drifted"));

        //    (c) non-empty title "Calculator" -> unreadable None MUST abort!
        exec.set_live_foreground(ForegroundAppInfo {
            pid: Some(4242),
            app_name: Some("Calculator".to_owned()),
            bundle_id: Some("com.apple.calculator".to_owned()),
            window_title: None,
        });
        let nonempty_to_none = seq_tool
            .execute(
                json!({
                    "snapshot_id": "ax-nonempty-title",
                    "steps": [{ "action": "press_element", "element_id": "#2" }]
                }),
                make_ctx(),
            )
            .await
            .unwrap();
        assert_eq!(nonempty_to_none.response["ok"], json!(false));
        assert_eq!(nonempty_to_none.response["status"], json!("target_drifted"));

        //    (d) Missing live observation (window_title=None or live_element_frame=None) MUST NOT renew TTL!
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let captured_50s_ago = now_ms.saturating_sub(50_000);
        cache.store_for_owner_with_captured_at(
            "turn-1",
            sample_ui_control_snapshot("ax-no-renew", "Calculator", "com.apple.calculator", "Calc"),
            captured_50s_ago,
        );
        // Set unreadable live window title (None) -> PressElementTool succeeds (on mock),
        // but maybe_renew_snapshot_after_action MUST refuse renewal!
        exec.set_live_foreground(ForegroundAppInfo {
            pid: Some(4242),
            app_name: Some("Calculator".to_owned()),
            bundle_id: Some("com.apple.calculator".to_owned()),
            window_title: None,
        });
        let press_ok = press_tool
            .execute(
                json!({ "snapshot_id": "ax-no-renew", "element_id": "#2" }),
                make_ctx(),
            )
            .await
            .unwrap();
        assert_eq!(press_ok.response["ok"], json!(true));
        // If it had renewed at now_ms, it would be fresh at now_ms + 20_000; because renewal was
        // refused, it MUST be stale at now_ms + 20_000 (70s > 60s)!
        assert_eq!(
            cache
                .lookup_fresh_snapshot_for_owner_at_ms(
                    "turn-1",
                    "ax-no-renew",
                    DEFAULT_AX_SNAPSHOT_MAX_AGE_MS,
                    DEFAULT_AX_SNAPSHOT_HARD_CAP_MS,
                    now_ms + 20_000,
                )
                .unwrap_err()
                .0,
            "stale_snapshot"
        );

        // Also verify missing live_element_frame (None) when snapshot had frame refuses renewal!
        cache.store_for_owner_with_captured_at(
            "turn-1",
            sample_ui_control_snapshot(
                "ax-no-frame-renew",
                "Calculator",
                "com.apple.calculator",
                "Calc",
            ),
            captured_50s_ago,
        );
        exec.set_live_foreground(ForegroundAppInfo::new(
            Some(4242),
            Some("Calculator"),
            Some("com.apple.calculator"),
            Some("Calc"),
        ));
        exec.set_live_element_frame("#2", None);
        let press_ok2 = press_tool
            .execute(
                json!({ "snapshot_id": "ax-no-frame-renew", "element_id": "#2" }),
                make_ctx(),
            )
            .await
            .unwrap();
        assert_eq!(press_ok2.response["ok"], json!(true));
        assert_eq!(
            cache
                .lookup_fresh_snapshot_for_owner_at_ms(
                    "turn-1",
                    "ax-no-frame-renew",
                    DEFAULT_AX_SNAPSHOT_MAX_AGE_MS,
                    DEFAULT_AX_SNAPSHOT_HARD_CAP_MS,
                    now_ms + 20_000,
                )
                .unwrap_err()
                .0,
            "stale_snapshot"
        );

        // Contrast: when pid, window_title, AND live_element_frame all match within 80pt, renewal SUCCEEDS!
        exec.set_live_element_frame(
            "#2",
            Some(furifuri_core::ScreenRect::new(765.0, 96.0, 36.0, 28.0)),
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let _ = calls;
        let press_ok3 = press_tool
            .execute(
                json!({ "snapshot_id": "ax-no-frame-renew", "element_id": "#2" }),
                make_ctx(),
            )
            .await
            .unwrap();
        assert_eq!(press_ok3.response["ok"], json!(true));
        assert!(
            cache
                .lookup_fresh_snapshot_for_owner_at_ms(
                    "turn-1",
                    "ax-no-frame-renew",
                    DEFAULT_AX_SNAPSHOT_MAX_AGE_MS,
                    DEFAULT_AX_SNAPSHOT_HARD_CAP_MS,
                    now_ms + 20_000,
                )
                .is_ok()
        );
    }

    #[tokio::test]
    async fn m5_polish_run_ui_sequence_post_action_display_readback_safety_and_degradation() {
        let probe = Arc::new(MockUiInputSafetyProbe::new_idle());
        let exec = Arc::new(MockUiActionExecutor::new(
            AxPermissionStatus::Granted,
            Arc::clone(&probe) as Arc<dyn UiInputSafetyProbe>,
        ));
        let ax_reader = Arc::new(MockAxReaderExecutor::new(AxPermissionStatus::Granted));
        let cache = SharedAxSnapshotCache::new();
        let policy = SharedDesktopPolicy::new(DesktopSettings {
            ax_read_enabled: true,
            ui_control_enabled: true,
            ..DesktopSettings::default()
        });
        let sensitive = Arc::new(SensitiveAppPolicy::default());
        let seq_tool = RunUiSequenceTool::new(
            Arc::clone(&exec) as Arc<dyn UiActionExecutor>,
            cache.clone(),
            policy.clone(),
            Arc::clone(&sensitive),
        )
        .with_ax_reader(Arc::clone(&ax_reader) as Arc<dyn AxReaderExecutor>)
        .with_post_action_readback_timeout(std::time::Duration::from_millis(80));

        let make_btn = |id: &str, label: &str| AxElementSnapshot {
            element_id: id.to_owned(),
            role: "AXButton".to_owned(),
            subrole: None,
            label: Some(label.to_owned()),
            value: None,
            placeholder: None,
            frame: Some(furifuri_core::ScreenRect::new(120.0, 200.0, 48.0, 48.0)),
            enabled: true,
            focused: false,
            is_secure: false,
            is_editable: false,
            in_web_area: false,
            actions: vec!["AXPress".to_owned()],
        };
        let make_text = |id: &str, role: &str, value: Option<&str>, label: Option<&str>, is_secure: bool| {
            AxElementSnapshot {
                element_id: id.to_owned(),
                role: role.to_owned(),
                subrole: None,
                label: label.map(ToOwned::to_owned),
                value: value.map(ToOwned::to_owned),
                placeholder: None,
                frame: Some(furifuri_core::ScreenRect::new(120.0, 120.0, 200.0, 40.0)),
                enabled: true,
                focused: false,
                is_secure,
                is_editable: false,
                in_web_area: false,
                actions: Vec::new(),
            }
        };

        let calc_snap = AxWindowSnapshot {
            snapshot_id: "ax-calc-rb".to_owned(),
            pid: 5100,
            app_name: "Calculator".to_owned(),
            bundle_id: Some("com.apple.calculator".to_owned()),
            window_title: "Calculator".to_owned(),
            window_frame: Some(furifuri_core::ScreenRect::new(100.0, 100.0, 300.0, 420.0)),
            truncated: false,
            elapsed_ms: 3,
            elements: vec![
                make_btn("#1", "8"),
                make_btn("#2", "×"),
                make_btn("#3", "="),
                make_text("#4", "AXStaticText", Some("0"), None, false),
            ],
        };
        cache.store_for_owner("turn-rb", calc_snap.clone());
        exec.set_live_foreground(ForegroundAppInfo::new(
            Some(5100),
            Some("Calculator"),
            Some("com.apple.calculator"),
            Some("Calculator"),
        ));

        let make_ctx = |cancel: CancellationToken| ToolContext {
            conversation_id: "conv-rb".to_owned(),
            turn_id: "turn-rb".to_owned(),
            call_id: "call-rb".to_owned(),
            cancel_token: cancel,
            is_context_tainted: false,
            gui_lease_held: false,
        };
        let seq_args = json!({
            "snapshot_id": "ax-calc-rb",
            "steps": [
                { "action": "press_element", "element_id": "#1" },
                { "action": "press_element", "element_id": "#2" },
                { "action": "press_element", "element_id": "#1" },
                { "action": "press_element", "element_id": "#3" }
            ]
        });

        // 1. Normal Calculator readback extracts "64", sanitizes BiDi/control chars, deduplicates,
        //    skips buttons, and filters out `is_secure == true` / `AXSecureTextField` nodes!
        ax_reader.set_snapshot(AxWindowSnapshot {
            snapshot_id: "ax-post-1".to_owned(),
            pid: 5100,
            app_name: "Calculator".to_owned(),
            bundle_id: Some("com.apple.calculator".to_owned()),
            window_title: "Calculator".to_owned(),
            window_frame: None,
            truncated: false,
            elapsed_ms: 4,
            elements: vec![
                make_btn("#1", "8"),
                make_text("#2", "AXStaticText", Some("64\u{202E}\n"), None, false),
                make_text("#3", "AXStaticText", Some("64"), None, false), // duplicate
                make_text("#4", "AXSecureTextField", Some("s3cr3t-pwd"), None, true),
                make_text("#5", "AXTextField", Some("hidden-secure"), None, true),
                make_text("#6", "AXTextField", Some("8 × 8"), None, false),
            ],
        });
        let out_ok = seq_tool
            .execute(seq_args.clone(), make_ctx(CancellationToken::new()))
            .await
            .unwrap();
        assert_eq!(out_ok.response["ok"], json!(true));
        assert_eq!(out_ok.response["status"], json!("completed"));
        assert_eq!(
            out_ok.response["post_action_display"],
            json!(["64", "8 × 8"])
        );
        assert!(!out_ok.response.to_string().contains("s3cr3t-pwd"));
        assert!(!out_ok.response.to_string().contains("hidden-secure"));

        // 2. SensitiveAppPolicy on post-action readback window -> skips readback cleanly (still ok: true).
        ax_reader.set_snapshot(AxWindowSnapshot {
            snapshot_id: "ax-post-sensitive".to_owned(),
            pid: 5100,
            app_name: "1Password".to_owned(),
            bundle_id: Some("com.1password.1password".to_owned()),
            window_title: "Vault".to_owned(),
            window_frame: None,
            truncated: false,
            elapsed_ms: 2,
            elements: vec![make_text("#1", "AXStaticText", Some("VAULT-SECRET"), None, false)],
        });
        let out_sensitive = seq_tool
            .execute(seq_args.clone(), make_ctx(CancellationToken::new()))
            .await
            .unwrap();
        assert_eq!(out_sensitive.response["ok"], json!(true));
        assert!(out_sensitive.response.get("post_action_display").is_none());
        assert!(!out_sensitive.response.to_string().contains("VAULT-SECRET"));

        // 3. PID drift on post-action readback -> ignores readback and leaks ZERO content from other window.
        ax_reader.set_snapshot(AxWindowSnapshot {
            snapshot_id: "ax-post-drift".to_owned(),
            pid: 9999,
            app_name: "Safari".to_owned(),
            bundle_id: Some("com.apple.Safari".to_owned()),
            window_title: "Bank".to_owned(),
            window_frame: None,
            truncated: false,
            elapsed_ms: 2,
            elements: vec![make_text("#1", "AXStaticText", Some("OTHER-WINDOW-DATA"), None, false)],
        });
        let out_drift = seq_tool
            .execute(seq_args.clone(), make_ctx(CancellationToken::new()))
            .await
            .unwrap();
        assert_eq!(out_drift.response["ok"], json!(true));
        assert!(out_drift.response.get("post_action_display").is_none());
        assert!(!out_drift.response.to_string().contains("OTHER-WINDOW-DATA"));

        // 4. Timeout during post-action readback -> silently degrades and STILL returns ok: true!
        ax_reader.set_snapshot(AxWindowSnapshot {
            snapshot_id: "ax-post-slow".to_owned(),
            pid: 5100,
            app_name: "Calculator".to_owned(),
            bundle_id: Some("com.apple.calculator".to_owned()),
            window_title: "Calculator".to_owned(),
            window_frame: None,
            truncated: false,
            elapsed_ms: 2,
            elements: vec![make_text("#1", "AXStaticText", Some("64"), None, false)],
        });
        ax_reader.set_simulated_delay(std::time::Duration::from_millis(250));
        let started = std::time::Instant::now();
        let out_timeout = seq_tool
            .execute(seq_args.clone(), make_ctx(CancellationToken::new()))
            .await
            .unwrap();
        assert_eq!(out_timeout.response["ok"], json!(true));
        assert_eq!(out_timeout.response["status"], json!("completed"));
        assert!(out_timeout.response.get("post_action_display").is_none());
        assert!(
            started.elapsed() < std::time::Duration::from_millis(220),
            "post-action readback timeout must degrade rapidly without blocking"
        );

        // 5. Cancellation during post-action readback -> silently degrades immediately and STILL returns ok: true!
        let cancel_tok = CancellationToken::new();
        let cancel_trigger = cancel_tok.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            cancel_trigger.cancel();
        });
        let started_cancel = std::time::Instant::now();
        let out_cancelled = seq_tool
            .execute(seq_args, make_ctx(cancel_tok))
            .await
            .unwrap();
        assert_eq!(out_cancelled.response["ok"], json!(true));
        assert_eq!(out_cancelled.response["status"], json!("completed"));
        assert!(out_cancelled.response.get("post_action_display").is_none());
        assert!(
            started_cancel.elapsed() < std::time::Duration::from_millis(180),
            "post-action readback must abandon immediately on cancellation"
        );

        // 6. Cap at MAX_POST_ACTION_DISPLAY_VALUES (6), 160-char truncation, label fallback, and [REDACTED] filtering.
        let long_text = "x".repeat(220);
        let cap_snap = AxWindowSnapshot {
            snapshot_id: "ax-cap".to_owned(),
            pid: 5100,
            app_name: "Calculator".to_owned(),
            bundle_id: Some("com.apple.calculator".to_owned()),
            window_title: "Calculator".to_owned(),
            window_frame: None,
            truncated: false,
            elapsed_ms: 1,
            elements: vec![
                make_text("#1", "AXStaticText", Some(REDACTED_SECURE_VALUE), None, false),
                make_text("#2", "AXStaticText", None, Some("label-fallback"), false),
                make_text("#3", "AXStaticText", Some(&long_text), None, false),
                make_text("#4", "AXTextArea", Some("v3"), None, false),
                make_text("#5", "AXValueIndicator", Some("v4"), None, false),
                make_text("#6", "AXStaticText", Some("v5"), None, false),
                make_text("#7", "AXStaticText", Some("v6"), None, false),
                make_text("#8", "AXStaticText", Some("v7-overflow"), None, false),
            ],
        };
        let extracted = extract_post_action_display_values(&cap_snap);
        assert_eq!(extracted.len(), MAX_POST_ACTION_DISPLAY_VALUES);
        assert_eq!(extracted[0], "label-fallback");
        assert!(extracted[1].chars().count() <= MAX_POST_ACTION_DISPLAY_CHARS);
        assert!(!extracted.iter().any(|v| v == REDACTED_SECURE_VALUE || v == "v7-overflow"));
    }
}
