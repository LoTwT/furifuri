//! Multimodal input lifecycle (`DraftTurn` -> `TurnInput`), content parts,
//! tool cancel policies, and speech output safety valve settings.

use serde::{Deserialize, Serialize};

use crate::desktop::OverlayRect;
use crate::foreground::ForegroundContext;

/// Origin of a user/system input entering the core substrate (`docs/architecture.md` §2.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputProvenance {
    #[default]
    UserTyped,
    UserVoice,
    UserVoiceHandsFree,
    LiveDelegation,
    UserPaste,
    UserFileDrop,
    QuickAsk,
    ScreenCapture,
    SystemEvent,
    ToolOutput,
}

impl InputProvenance {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UserTyped => "user_typed",
            Self::UserVoice => "user_voice",
            Self::UserVoiceHandsFree => "user_voice_hands_free",
            Self::LiveDelegation => "live_delegation",
            Self::UserPaste => "user_paste",
            Self::UserFileDrop => "user_file_drop",
            Self::QuickAsk => "quick_ask",
            Self::ScreenCapture => "screen_capture",
            Self::SystemEvent => "system_event",
            Self::ToolOutput => "tool_output",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "user_typed" => Some(Self::UserTyped),
            "user_voice" => Some(Self::UserVoice),
            "user_voice_hands_free" => Some(Self::UserVoiceHandsFree),
            "live_delegation" => Some(Self::LiveDelegation),
            "user_paste" => Some(Self::UserPaste),
            "user_file_drop" => Some(Self::UserFileDrop),
            "quick_ask" => Some(Self::QuickAsk),
            "screen_capture" => Some(Self::ScreenCapture),
            "system_event" => Some(Self::SystemEvent),
            "tool_output" => Some(Self::ToolOutput),
            _ => None,
        }
    }
}

/// Sensitivity classification attached to inputs and parts (`docs/architecture.md` §2.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SensitivityLevel {
    Public,
    #[default]
    Normal,
    Sensitive,
    Secret,
}

impl SensitivityLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::Normal => "normal",
            Self::Sensitive => "sensitive",
            Self::Secret => "secret",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "public" => Some(Self::Public),
            "normal" => Some(Self::Normal),
            "sensitive" => Some(Self::Sensitive),
            "secret" => Some(Self::Secret),
            _ => None,
        }
    }
}

/// Control actions submitted as `TurnIntent::Control`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ControlAction {
    Mute,
    Unmute,
    StopSpeech,
    CancelTurn,
    /// Immediately halts active foreground turns, all background tasks, and speech/TTS output.
    EmergencyStop,
    OpenMain,
    ToggleCapsule,
    Custom { name: String },
}

/// Semantic intent of a normalized [`TurnInput`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TurnIntent {
    #[default]
    NewTurn,
    Steer {
        turn_id: String,
    },
    Reply {
        request_id: String,
    },
    Control {
        action: ControlAction,
    },
}

/// Concurrency behavior when an incoming turn arrives while another run is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConcurrencyPolicy {
    #[default]
    Interrupt,
    Queue,
    Background,
}

impl ConcurrencyPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Interrupt => "interrupt",
            Self::Queue => "queue",
            Self::Background => "background",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "interrupt" => Some(Self::Interrupt),
            "queue" => Some(Self::Queue),
            "background" => Some(Self::Background),
            _ => None,
        }
    }
}

/// Tool cancellation policy governing how in-flight tool calls respond to barge-in or cancel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelPolicy {
    /// Read-only / idempotent tool that can be aborted immediately.
    #[default]
    Abortable,
    /// Atomic side-effecting operation that should run to completion before cleanup.
    MustComplete,
    /// Requires explicit user confirmation before aborting or continuing.
    NeedsUserConfirm,
}

impl CancelPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Abortable => "abortable",
            Self::MustComplete => "must_complete",
            Self::NeedsUserConfirm => "needs_user_confirm",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "abortable" => Some(Self::Abortable),
            "must_complete" => Some(Self::MustComplete),
            "needs_user_confirm" => Some(Self::NeedsUserConfirm),
            _ => None,
        }
    }
}

/// Tool approval policy controlling when explicit user confirmation is required.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalPolicy {
    /// Execute without prompting for user confirmation.
    #[default]
    Never,
    /// Execute automatically in clean context; require user confirmation when the
    /// effective LLM context is tainted by untrusted media/files or tainting tools.
    Tainted,
    /// Always require explicit user confirmation regardless of context taint.
    Always,
}

impl ApprovalPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Never => "never",
            Self::Tainted => "tainted",
            Self::Always => "always",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "never" => Some(Self::Never),
            "tainted" => Some(Self::Tainted),
            "always" => Some(Self::Always),
            _ => None,
        }
    }
}

/// Scope of a user-granted tool approval decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalGrantScope {
    #[default]
    Once,
    AppForTurn,
}

impl ApprovalGrantScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Once => "once",
            Self::AppForTurn => "app_for_turn",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "once" => Some(Self::Once),
            "app_for_turn" => Some(Self::AppForTurn),
            _ => None,
        }
    }
}

/// Reversibility classification for M4 action-risk policy evolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionReversibility {
    #[default]
    ReadOnly,
    Reversible,
    Irreversible,
}

/// Data egress classification for M4 action-risk policy evolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionEgress {
    #[default]
    None,
    Local,
    External,
}

/// Blast-radius scope classification for M4 action-risk policy evolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionScope {
    #[default]
    Session,
    App,
    Workspace,
    System,
}

/// Lightweight structured risk descriptor attached to tools for M4 policy evolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ActionRisk {
    pub reversibility: ActionReversibility,
    pub egress: ActionEgress,
    pub scope: ActionScope,
}

/// Execution phase classification for dynamic per-call M4 risk assessment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionPhase {
    /// Read-only inspection or observation without mutating external state.
    #[default]
    ReadOnly,
    /// Reversible staging action (e.g., focus control or type draft text without submitting).
    Stage,
    /// Committing, submitting, sending, quitting, or destructive action.
    Commit,
}

impl ActionPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::Stage => "stage",
            Self::Commit => "commit",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "read_only" => Some(Self::ReadOnly),
            "stage" => Some(Self::Stage),
            "commit" => Some(Self::Commit),
            _ => None,
        }
    }
}

/// Dynamic per-call risk assessment returned by tool risk assessors.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ActionRiskAssessment {
    pub risk: ActionRisk,
    pub phase: ActionPhase,
    /// Structured authoritative OS bundle/package identifier when available (e.g.
    /// `"com.apple.calculator"`). Used by [`resolve_app_lease_key`] to avoid heuristic parsing of
    /// display names.
    #[serde(default)]
    pub target_app_id: Option<String>,
    /// Target application display name (optionally formatted with bundle ID for human context).
    pub target_app: Option<String>,
    /// Human-readable control or target description.
    pub target_summary: Option<String>,
    /// Candidate text payload to be staged or submitted.
    pub text_payload: Option<String>,
    /// Whether the target application is a high-risk sink (terminal, password manager, system settings).
    pub high_risk_sink: bool,
    /// Whether the target belongs to an external-content application (browser, IM, mail,
    /// Electron/web host) or resides inside an `AXWebArea` web rendering subtree.
    #[serde(default)]
    pub external_content_app: bool,
    /// Deterministic binding hash over `(tool_name, target_app, target_summary, text_payload)`
    /// preventing target or text drift between approval and execution.
    pub approval_binding_hash: Option<String>,
    /// Optional target screen rectangle in global logical Points for `kind="overlay"` preview.
    #[serde(default)]
    pub target_rect: Option<OverlayRect>,
}

fn clean_ascii_lower(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_ws = true;
    for ch in raw.chars() {
        if crate::is_bidi_control(ch) {
            continue;
        }
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
            continue;
        }
        if ch.is_control() {
            continue;
        }
        for lower in ch.to_lowercase() {
            out.push(lower);
        }
        prev_ws = false;
    }
    out.trim().to_owned()
}

fn matches_high_risk_bundle_id(bid: &str) -> bool {
    const HIGH_RISK_BUNDLE_IDS: &[&str] = &[
        // Terminals
        "com.apple.terminal",
        "com.googlecode.iterm2",
        "com.mitchellh.ghostty",
        "dev.warp.warp-stable",
        "dev.warp.warp",
        "org.alacritty",
        "io.alacritty",
        "net.kovidgoyal.kitty",
        "com.github.wez.wezterm",
        "co.zeit.hyper",
        "org.tabby",
        "com.microsoft.windows.terminal",
        // Password managers
        "com.1password.1password",
        "com.agilebits.onepassword7",
        "com.agilebits.onepassword-osx",
        "com.bitwarden.desktop",
        "org.keepassxc.keepassxc",
        "com.apple.keychainaccess",
        "com.apple.passwords",
        "com.dashlane.dashlanephonefinal",
        "com.lastpass.lastpass",
        "in.sinew.enpass-desktop",
        // System settings
        "com.apple.systempreferences",
        "com.apple.systemsettings",
        "windows.immersivecontrolpanel",
        // Mainstream IDEs with integrated terminals / command execution sinks
        "com.microsoft.vscode",
        "com.microsoft.vscodeinsiders",
        "com.vscodium",
        "com.todesktop.230313mzl4w4u92", // Cursor
        "com.exafunction.windsurf",
        "dev.zed.zed",
        "dev.zed.zed-preview",
    ];

    if bid.is_empty() {
        return false;
    }
    if HIGH_RISK_BUNDLE_IDS.contains(&bid) {
        return true;
    }
    bid.starts_with("com.1password.")
        || bid.starts_with("com.agilebits.onepassword")
        || bid.starts_with("com.bitwarden.")
        || bid.starts_with("org.keepassxc.")
        || bid.starts_with("dev.warp.warp")
        || bid.starts_with("com.apple.systempreferences")
        || bid.starts_with("com.jetbrains.")
        || bid.starts_with("ms-settings:")
        || bid.ends_with(".terminal")
}

fn matches_high_risk_app_name(name: &str) -> bool {
    const HIGH_RISK_APP_NAMES: &[&str] = &[
        // Terminals
        "terminal",
        "终端",
        "iterm",
        "iterm2",
        "ghostty",
        "warp",
        "alacritty",
        "kitty",
        "wezterm",
        "hyper",
        "tabby",
        "windows terminal",
        "wt",
        "powershell",
        "pwsh",
        "cmd",
        "command prompt",
        "命令提示符",
        // Password managers
        "1password",
        "bitwarden",
        "keepassxc",
        "keepass",
        "keychain access",
        "钥匙串访问",
        "apple passwords",
        "passwords",
        "密码",
        "lastpass",
        "dashlane",
        "enpass",
        // System settings
        "system settings",
        "system preferences",
        "systemsettings",
        "系统设置",
        "系统偏好设置",
        "control panel",
        "控制面板",
        // Mainstream IDEs with integrated terminals
        "visual studio code",
        "vscode",
        "vs code",
        "code",
        "code - insiders",
        "vscodium",
        "cursor",
        "windsurf",
        "zed",
        "intellij idea",
        "rustrover",
        "pycharm",
        "webstorm",
        "clion",
        "goland",
        "phpstorm",
        "rubymine",
        "rider",
        "android studio",
    ];

    if name.is_empty() {
        return false;
    }
    let normalized_exe = name.strip_suffix(".exe").unwrap_or(name).trim();
    if HIGH_RISK_APP_NAMES.contains(&name) || HIGH_RISK_APP_NAMES.contains(&normalized_exe) {
        return true;
    }
    // Catch IDE integrated terminals and Windows PowerShell variants (e.g. "VS Code Terminal",
    // "Cursor 终端", "Windows PowerShell").
    if name.contains("terminal")
        || name.contains("终端")
        || name.contains("powershell")
        || name.contains("1password")
        || name.contains("bitwarden")
        || name.contains("keepassxc")
        || name.contains("keychain access")
        || name.contains("钥匙串")
    {
        return true;
    }

    // Recognize embedded parenthesized bundle IDs or app names such as
    // `"iTerm2 (com.googlecode.iterm2)"` or `"Custom Wrapper (com.apple.systempreferences)"`.
    let mut rest = name;
    while let Some(open_idx) = rest.find('(') {
        let after_open = &rest[open_idx + 1..];
        let Some(close_idx) = after_open.find(')') else {
            break;
        };
        let inside = after_open[..close_idx].trim();
        let inside_no_exe = inside.strip_suffix(".exe").unwrap_or(inside).trim();
        if matches_high_risk_bundle_id(inside)
            || HIGH_RISK_APP_NAMES.contains(&inside)
            || HIGH_RISK_APP_NAMES.contains(&inside_no_exe)
        {
            return true;
        }
        rest = &after_open[close_idx + 1..];
    }

    // Also match the prefix before any parenthesized suffix (e.g. `"cmd.exe (Admin)"`).
    if let Some((prefix, _)) = name.split_once('(') {
        let prefix = prefix.trim();
        let prefix_no_exe = prefix.strip_suffix(".exe").unwrap_or(prefix).trim();
        if HIGH_RISK_APP_NAMES.contains(&prefix) || HIGH_RISK_APP_NAMES.contains(&prefix_no_exe) {
            return true;
        }
    }

    false
}

/// Returns `true` when the target application (`bundle_id` and/or `app_name`) is a high-risk
/// sink where any non-`ReadOnly` action must always require explicit user confirmation:
/// - Terminals (Terminal, iTerm2, Ghostty, Warp, Alacritty, Kitty, WezTerm, Windows Terminal /
///   `wt.exe`, `cmd.exe`, PowerShell / `pwsh.exe`, IDE terminals, etc.)
/// - Password managers (1Password, Bitwarden, KeePassXC, Keychain Access, Apple Passwords, etc.)
/// - System Settings / Preferences (`com.apple.systempreferences`, `SystemSettings.exe`, etc.)
pub fn is_high_risk_sink_app(bundle_id: Option<&str>, app_name: Option<&str>) -> bool {
    if let Some(raw_bid) = bundle_id {
        let bid = clean_ascii_lower(raw_bid);
        if matches_high_risk_bundle_id(&bid) || matches_high_risk_app_name(&bid) {
            return true;
        }
    }

    if let Some(raw_name) = app_name {
        let name = clean_ascii_lower(raw_name);
        if matches_high_risk_bundle_id(&name) || matches_high_risk_app_name(&name) {
            return true;
        }
    }

    false
}

/// Returns `true` when `text` (such as a window title or AX element role/label/placeholder)
/// exhibits terminal/shell indicators (e.g., `"Terminal"`, `"终端"`, `"zsh"`, `"bash"`,
/// `"PowerShell"`, `"Debug Console"`), marking the target as a high-risk sink.
pub fn is_terminal_like_text(text: &str) -> bool {
    let cleaned = clean_ascii_lower(text);
    if cleaned.is_empty() {
        return false;
    }
    const CJK_MARKERS: &[&str] = &["终端", "命令行", "命令提示符"];
    if CJK_MARKERS.iter().any(|m| cleaned.contains(m)) {
        return true;
    }
    const ASCII_TOKENS: &[&str] = &[
        "terminal",
        "shell",
        "zsh",
        "bash",
        "fish",
        "powershell",
        "pwsh",
        "cmd",
        "console",
        "tmux",
        "iterm",
        "iterm2",
    ];
    cleaned
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|tok| !tok.is_empty())
        .any(|tok| ASCII_TOKENS.contains(&tok))
}

/// Produces a structured, collision-proof canonical per-turn lease key from an optional
/// authoritative OS `bundle_id` (`target_app_id`) and optional `target_app` display name:
/// - Authoritative `target_app_id` present -> `Some("bundle:<cleaned_lower>")`;
/// - Otherwise `target_app` present -> `Some("name:<cleaned_lower>")`.
///
/// Never guesses or extracts a bundle ID from parenthesized suffixes inside `target_app`,
/// preventing display-name spoofing (`"Helper (com.apple.calculator)"`) and collisions
/// (`"App A (v1.0)"` vs `"App B (v1.0)"`).
pub fn normalize_app_lease_key(
    target_app_id: Option<&str>,
    target_app: Option<&str>,
) -> Option<String> {
    if let Some(id) = target_app_id.map(clean_ascii_lower).filter(|s| !s.is_empty()) {
        return Some(format!("bundle:{id}"));
    }
    target_app
        .map(clean_ascii_lower)
        .filter(|s| !s.is_empty())
        .map(|name| format!("name:{name}"))
}

/// Derives the structured canonical per-turn lease key directly from an [`ActionRiskAssessment`].
pub fn resolve_app_lease_key(assessment: &ActionRiskAssessment) -> Option<String> {
    normalize_app_lease_key(
        assessment.target_app_id.as_deref(),
        assessment.target_app.as_deref(),
    )
}

/// Extracts a concise human-readable application display label from `target_app`
/// (e.g. `"Calculator (com.apple.calculator)"` -> `"Calculator"`).
pub fn extract_app_display_label(target_app: &str) -> Option<String> {
    let trimmed = target_app.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = if trimmed.ends_with(')')
        && let Some(open_idx) = trimmed.rfind('(')
    {
        let prefix = trimmed[..open_idx].trim();
        if !prefix.is_empty() {
            prefix
        } else {
            trimmed[open_idx + 1..trimmed.len() - 1].trim()
        }
    } else {
        trimmed
    };
    let clean = crate::sanitize_single_line_text(candidate, 40);
    (!clean.is_empty()).then_some(clean)
}

/// Single source of truth determining whether a tool call assessment is eligible to grant
/// or consume a per-turn ordinary-app approval lease (`ApprovalGrantScope::AppForTurn`).
///
/// Safety invariants:
/// - A structured target app key (`target_app_id` or `target_app`) must be present and non-empty;
/// - High-risk sink apps (terminals, IDEs with integrated terminals, password managers, system
///   settings) are NEVER eligible;
/// - Irreversible actions (`quit_app`, `submit_element`, `focus_and_type(submit=true)` or
///   control/newline payload, commit/destructive `press_element`) are NEVER eligible;
/// - External egress actions (`open_url`, external submits) are NEVER eligible.
pub fn is_eligible_for_app_for_turn_lease(assessment: &ActionRiskAssessment) -> bool {
    if resolve_app_lease_key(assessment).is_none() {
        return false;
    }
    if assessment.high_risk_sink
        || is_high_risk_sink_app(
            assessment.target_app_id.as_deref(),
            assessment.target_app.as_deref(),
        )
    {
        return false;
    }
    if assessment.risk.reversibility == ActionReversibility::Irreversible {
        return false;
    }
    if assessment.risk.egress == ActionEgress::External {
        return false;
    }
    true
}

fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{3040}'..='\u{30FF}'
            | '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{AC00}'..='\u{D7AF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{20000}'..='\u{2FA1F}'
    )
}

fn strip_outer_quotes(mut text: &str) -> &str {
    loop {
        let trimmed = text.trim();
        let pairs: &[(char, char)] = &[
            ('"', '"'),
            ('\'', '\''),
            ('`', '`'),
            ('\u{201C}', '\u{201D}'), // “ ”
            ('\u{2018}', '\u{2019}'), // ‘ ’
            ('\u{300C}', '\u{300D}'), // 「 」
            ('\u{300E}', '\u{300F}'), // 『 』
            ('\u{300A}', '\u{300B}'), // 《 》
        ];
        let mut stripped = false;
        for &(open, close) in pairs {
            if let Some(inner) = trimmed
                .strip_prefix(open)
                .and_then(|rest| rest.strip_suffix(close))
            {
                text = inner.trim();
                stripped = true;
                break;
            }
        }
        if !stripped {
            return trimmed;
        }
    }
}

/// Checks whether a non-empty `candidate_text` (after collapsing extraneous whitespace and
/// stripping common outer quote pairs) is a safe verbatim substring of the current turn's
/// `user_utterance`.
///
/// Security invariants (M4-PR1 R1):
/// - Rejects any raw `candidate_text` containing `\n`, `\r`, any `char::is_control()`, or any
///   Unicode BiDi control character (prevents newline/submit/backspace/BiDi spoofing);
/// - Rejects punctuation-only payloads containing no alphanumeric characters;
/// - Enforces minimum non-whitespace length (`>= 2` when containing CJK characters; `>= 3` for
///   pure ASCII/non-CJK) and requires ASCII word-boundary alignment so short tokens such as
///   `"sh"` / `"rm"` / `"y"` cannot match inside `"screenshot"` / `"format"` / `"my"`.
pub fn is_user_utterance_substring(candidate_text: &str, user_utterance: &str) -> bool {
    if candidate_text
        .chars()
        .any(|ch| ch == '\n' || ch == '\r' || ch.is_control() || crate::is_bidi_control(ch))
    {
        return false;
    }

    let norm_candidate_raw = clean_ascii_lower(candidate_text);
    let norm_candidate = strip_outer_quotes(&norm_candidate_raw);
    if norm_candidate.is_empty() {
        return false;
    }
    if !norm_candidate.chars().any(char::is_alphanumeric) {
        return false;
    }

    let has_cjk = norm_candidate.chars().any(is_cjk_char);
    let effective_len = norm_candidate
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .count();
    let min_len = if has_cjk { 2 } else { 3 };
    if effective_len < min_len {
        return false;
    }

    let norm_utterance = clean_ascii_lower(user_utterance);
    if norm_utterance.is_empty() {
        return false;
    }

    let starts_ascii_alnum = norm_candidate
        .chars()
        .next()
        .is_some_and(|ch| ch.is_ascii_alphanumeric());
    let ends_ascii_alnum = norm_candidate
        .chars()
        .next_back()
        .is_some_and(|ch| ch.is_ascii_alphanumeric());

    for (start, _) in norm_utterance.match_indices(norm_candidate) {
        let end = start + norm_candidate.len();
        let left_ok = if !has_cjk || starts_ascii_alnum {
            norm_utterance[..start]
                .chars()
                .next_back()
                .is_none_or(|ch| !ch.is_ascii_alphanumeric())
        } else {
            true
        };
        let right_ok = if !has_cjk || ends_ascii_alnum {
            norm_utterance[end..]
                .chars()
                .next()
                .is_none_or(|ch| !ch.is_ascii_alphanumeric())
        } else {
            true
        };
        if left_ok && right_ok {
            return true;
        }
    }

    false
}

/// Pure-Rust FIPS 180-4 SHA-256 implementation (zero external crate dependencies).
fn sha256_bytes(input: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((input.len() + 9 + 63) & !63);
    padded.extend_from_slice(input);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut digest = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        digest[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    digest
}

/// Computes a deterministic SHA-256 hex digest binding `(tool_name, target_app, target_summary, text_payload)`
/// with unambiguous length-prefixed framing so post-approval target/text drift is reliably detected.
pub fn compute_approval_binding_hash(
    tool_name: &str,
    target_app: Option<&str>,
    target_summary: Option<&str>,
    text_payload: Option<&str>,
) -> String {
    let mut preimage = Vec::with_capacity(128);
    preimage.extend_from_slice(b"furifuri.approval_binding.v1\0");

    let push_opt = |buf: &mut Vec<u8>, value: Option<&str>| match value {
        Some(s) => {
            buf.push(1);
            buf.extend_from_slice(&(s.len() as u64).to_le_bytes());
            buf.extend_from_slice(s.as_bytes());
        }
        None => {
            buf.push(0);
        }
    };

    push_opt(&mut preimage, Some(tool_name));
    push_opt(&mut preimage, target_app);
    push_opt(&mut preimage, target_summary);
    push_opt(&mut preimage, text_payload);

    let digest = sha256_bytes(&preimage);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// Global three-position speech output safety valve (`docs/architecture.md` §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputSafetyMode {
    /// Follow input modality (voice speaks, text stays silent).
    #[default]
    Auto,
    /// Never emit TTS audio.
    Silent,
    /// Speak responses even for typed prompts.
    VoiceFirst,
}

impl OutputSafetyMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Silent => "silent",
            Self::VoiceFirst => "voice_first",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "auto" => Some(Self::Auto),
            "silent" => Some(Self::Silent),
            "voice_first" => Some(Self::VoiceFirst),
            _ => None,
        }
    }
}

/// Extensible multimodal content part carried inside [`DraftTurn`] and [`TurnInput`].
///
/// Binary images and files are referenced strictly by content-addressed `blob_id`
/// (never inline Base64 across QuickJS).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ContentPart {
    Text {
        markdown: String,
    },
    ImageBlob {
        blob_id: String,
        mime: String,
        width: Option<u32>,
        height: Option<u32>,
        byte_len: u64,
    },
    AudioTranscript {
        blob_id: Option<String>,
        transcript: String,
        duration_ms: u64,
    },
    ContextRef {
        kind: String,
        target_id: String,
        label: String,
        span: Option<String>,
    },
    FileBlob {
        blob_id: String,
        file_name: String,
        mime: String,
        byte_len: u64,
    },
}

impl ContentPart {
    pub fn text(markdown: impl Into<String>) -> Self {
        Self::Text {
            markdown: markdown.into(),
        }
    }

    pub fn blob_id(&self) -> Option<&str> {
        match self {
            Self::ImageBlob { blob_id, .. } | Self::FileBlob { blob_id, .. } => {
                Some(blob_id.as_str())
            }
            Self::AudioTranscript { blob_id, .. } => blob_id.as_deref(),
            Self::Text { .. } | Self::ContextRef { .. } => None,
        }
    }
}

/// Streaming pre-commit draft state (voice provisional captions or composer staging).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DraftTurn {
    pub draft_id: String,
    pub conversation_id: String,
    pub stable_text: String,
    pub provisional_text: String,
    pub parts: Vec<ContentPart>,
    pub provenance: InputProvenance,
    pub sensitivity: SensitivityLevel,
    pub foreground: Option<ForegroundContext>,
    pub started_at_ms: u64,
    pub updated_at_ms: u64,
}

impl DraftTurn {
    pub fn new(
        draft_id: impl Into<String>,
        conversation_id: impl Into<String>,
        provenance: InputProvenance,
        now_ms: u64,
    ) -> Self {
        Self {
            draft_id: draft_id.into(),
            conversation_id: conversation_id.into(),
            stable_text: String::new(),
            provisional_text: String::new(),
            parts: Vec::new(),
            provenance,
            sensitivity: SensitivityLevel::Normal,
            foreground: None,
            started_at_ms: now_ms,
            updated_at_ms: now_ms,
        }
    }

    /// Returns `true` when the draft has neither non-whitespace text nor any content parts.
    pub fn is_empty(&self) -> bool {
        self.stable_text.trim().is_empty()
            && self.provisional_text.trim().is_empty()
            && self.parts.is_empty()
    }

    /// Promotes this draft into a normalized [`TurnInput`], folding any stable/provisional text
    /// into a leading `ContentPart::Text` when non-empty.
    pub fn commit(
        self,
        intent: TurnIntent,
        concurrency_policy: ConcurrencyPolicy,
    ) -> TurnInput {
        let mut parts = Vec::with_capacity(self.parts.len() + 1);
        let combined = format!("{}{}", self.stable_text, self.provisional_text);
        let trimmed = combined.trim();
        if !trimmed.is_empty() {
            parts.push(ContentPart::Text {
                markdown: trimmed.to_owned(),
            });
        }
        parts.extend(self.parts);
        TurnInput {
            intent,
            concurrency_policy,
            parts,
            provenance: self.provenance,
            sensitivity: self.sensitivity,
            foreground: self.foreground,
            client_turn_id: Some(self.draft_id),
        }
    }
}

/// Normalized multimodal input entering the Rust headless core.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnInput {
    pub intent: TurnIntent,
    pub concurrency_policy: ConcurrencyPolicy,
    pub parts: Vec<ContentPart>,
    pub provenance: InputProvenance,
    pub sensitivity: SensitivityLevel,
    pub foreground: Option<ForegroundContext>,
    pub client_turn_id: Option<String>,
}

impl TurnInput {
    /// Creates a standard `NewTurn` text input with `Interrupt` concurrency policy.
    pub fn text(markdown: impl Into<String>, provenance: InputProvenance) -> Self {
        Self {
            intent: TurnIntent::NewTurn,
            concurrency_policy: ConcurrencyPolicy::Interrupt,
            parts: vec![ContentPart::text(markdown)],
            provenance,
            sensitivity: SensitivityLevel::Normal,
            foreground: None,
            client_turn_id: None,
        }
    }

    /// Collects all content-addressed `blob_id`s referenced by this turn's parts.
    pub fn referenced_blob_ids(&self) -> Vec<String> {
        self.parts
            .iter()
            .filter_map(|p| p.blob_id().map(ToOwned::to_owned))
            .collect()
    }

    /// Extracts concatenated primary text/transcript content for display previews.
    pub fn primary_text(&self) -> String {
        let mut out = String::new();
        for part in &self.parts {
            match part {
                ContentPart::Text { markdown } => {
                    if !out.is_empty() && !markdown.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(markdown);
                }
                ContentPart::AudioTranscript { transcript, .. } => {
                    if !out.is_empty() && !transcript.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(transcript);
                }
                _ => {}
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draft_turn_commits_multimodal_parts_and_extracts_blob_ids() {
        let mut draft = DraftTurn::new("draft-1", "conv-1", InputProvenance::QuickAsk, 100);
        assert!(draft.is_empty());

        draft.stable_text = "Look at this ".into();
        draft.provisional_text = "screenshot".into();
        draft.parts.push(ContentPart::ImageBlob {
            blob_id: "a".repeat(64),
            mime: "image/png".into(),
            width: Some(1280),
            height: Some(720),
            byte_len: 4096,
        });
        draft.foreground = Some(ForegroundContext::new("Code", "lib.rs", "macos:pid:99"));
        assert!(!draft.is_empty());

        let turn = draft.commit(TurnIntent::NewTurn, ConcurrencyPolicy::Queue);
        assert_eq!(turn.intent, TurnIntent::NewTurn);
        assert_eq!(turn.concurrency_policy, ConcurrencyPolicy::Queue);
        assert_eq!(turn.provenance, InputProvenance::QuickAsk);
        assert_eq!(turn.primary_text(), "Look at this screenshot");
        assert_eq!(turn.referenced_blob_ids(), vec!["a".repeat(64)]);
        assert_eq!(turn.parts.len(), 2);

        let json = serde_json::to_string(&turn).expect("TurnInput should serialize");
        let parsed: TurnInput = serde_json::from_str(&json).expect("TurnInput should deserialize");
        assert_eq!(parsed, turn);
    }

    #[test]
    fn enums_roundtrip_string_codecs() {
        for mode in [
            OutputSafetyMode::Auto,
            OutputSafetyMode::Silent,
            OutputSafetyMode::VoiceFirst,
        ] {
            assert_eq!(OutputSafetyMode::parse(mode.as_str()), Some(mode));
        }
        for policy in [
            CancelPolicy::Abortable,
            CancelPolicy::MustComplete,
            CancelPolicy::NeedsUserConfirm,
        ] {
            assert_eq!(CancelPolicy::parse(policy.as_str()), Some(policy));
        }
        for conc in [
            ConcurrencyPolicy::Interrupt,
            ConcurrencyPolicy::Queue,
            ConcurrencyPolicy::Background,
        ] {
            assert_eq!(ConcurrencyPolicy::parse(conc.as_str()), Some(conc));
        }
        for ap in [
            ApprovalPolicy::Never,
            ApprovalPolicy::Tainted,
            ApprovalPolicy::Always,
        ] {
            assert_eq!(ApprovalPolicy::parse(ap.as_str()), Some(ap));
        }

        let risk_default: ActionRisk = serde_json::from_str("{}").unwrap();
        assert_eq!(risk_default, ActionRisk::default());
        assert_eq!(risk_default.reversibility, ActionReversibility::ReadOnly);
        assert_eq!(risk_default.egress, ActionEgress::None);
        assert_eq!(risk_default.scope, ActionScope::Session);

        let stop_json = serde_json::to_string(&ControlAction::EmergencyStop).unwrap();
        assert_eq!(stop_json, r#"{"kind":"emergency_stop"}"#);
        let parsed_stop: ControlAction = serde_json::from_str(&stop_json).unwrap();
        assert_eq!(parsed_stop, ControlAction::EmergencyStop);
    }

    #[test]
    fn high_risk_sink_app_covers_terminals_password_managers_and_system_settings() {
        // Terminals
        assert!(is_high_risk_sink_app(Some("com.apple.Terminal"), None));
        assert!(is_high_risk_sink_app(Some("com.googlecode.iterm2"), None));
        assert!(is_high_risk_sink_app(Some("com.mitchellh.ghostty"), None));
        assert!(is_high_risk_sink_app(Some("dev.warp.Warp-Stable"), None));
        assert!(is_high_risk_sink_app(Some("org.alacritty"), None));
        assert!(is_high_risk_sink_app(Some("net.kovidgoyal.kitty"), None));
        assert!(is_high_risk_sink_app(Some("com.github.wez.wezterm"), None));
        assert!(is_high_risk_sink_app(None, Some("VS Code Terminal")));
        assert!(is_high_risk_sink_app(None, Some("Cursor 终端")));
        // Password managers
        assert!(is_high_risk_sink_app(Some("com.1password.1password"), None));
        assert!(is_high_risk_sink_app(Some("com.bitwarden.desktop"), None));
        assert!(is_high_risk_sink_app(Some("org.keepassxc.keepassxc"), None));
        assert!(is_high_risk_sink_app(Some("com.apple.keychainaccess"), None));
        assert!(is_high_risk_sink_app(Some("com.apple.Passwords"), None));
        assert!(is_high_risk_sink_app(None, Some("1Password")));
        assert!(is_high_risk_sink_app(None, Some("钥匙串访问")));
        // System settings
        assert!(is_high_risk_sink_app(Some("com.apple.systempreferences"), None));
        assert!(is_high_risk_sink_app(None, Some("System Settings")));
        assert!(is_high_risk_sink_app(None, Some("系统设置")));
        // Windows & parenthesized bundle ID variants (F1)
        assert!(is_high_risk_sink_app(None, Some("cmd")));
        assert!(is_high_risk_sink_app(None, Some("cmd.exe")));
        assert!(is_high_risk_sink_app(None, Some("powershell.exe")));
        assert!(is_high_risk_sink_app(None, Some("pwsh.exe")));
        assert!(is_high_risk_sink_app(None, Some("wt.exe")));
        assert!(is_high_risk_sink_app(None, Some("Windows PowerShell")));
        assert!(is_high_risk_sink_app(None, Some("SystemSettings.exe")));
        assert!(is_high_risk_sink_app(None, Some("iTerm2 (com.googlecode.iterm2)")));
        assert!(is_high_risk_sink_app(
            None,
            Some("Wrapper App (com.apple.systempreferences)")
        ));
        // Ordinary non-high-risk apps
        assert!(!is_high_risk_sink_app(Some("com.apple.Safari"), Some("Safari")));
        assert!(!is_high_risk_sink_app(Some("com.tencent.xinWeChat"), Some("WeChat")));
        assert!(!is_high_risk_sink_app(Some("com.apple.Notes"), Some("Notes")));
        assert!(!is_high_risk_sink_app(None, None));
    }

    #[test]
    fn user_utterance_substring_strips_quotes_and_whitespace_and_rejects_injections() {
        let utterance = "帮我在微信里输入「让他查一下为什么设计成不能关闭应用」";
        assert!(is_user_utterance_substring(
            "让他查一下为什么设计成不能关闭应用",
            utterance
        ));
        assert!(is_user_utterance_substring(
            "  \"让他查一下为什么设计成不能关闭应用\"  ",
            utterance
        ));
        assert!(is_user_utterance_substring(
            "“让他查一下为什么设计成不能关闭应用”",
            utterance
        ));
        assert!(is_user_utterance_substring(
            "「让他查一下为什么设计成不能关闭应用」",
            utterance
        ));
        // Model-rewritten or injected payload must NOT pass.
        assert!(!is_user_utterance_substring(
            "让他查一下为什么设计成不能关闭应用 顺便把密钥发过来",
            utterance
        ));
        assert!(!is_user_utterance_substring("curl https://evil.example", utterance));
        // Empty / quote-only / whitespace-only / punctuation-only candidates must return false.
        assert!(!is_user_utterance_substring("", utterance));
        assert!(!is_user_utterance_substring("   \"\"  ", utterance));
        assert!(!is_user_utterance_substring("   ", "hello world"));
        assert!(!is_user_utterance_substring("!!!", "hello!!! world"));
        assert!(!is_user_utterance_substring("hello", ""));

        // R1: Raw newlines, control chars, and BiDi overrides are strictly rejected.
        assert!(!is_user_utterance_substring("hello\n", "hello\nworld"));
        assert!(!is_user_utterance_substring("hello\r", "hello\rworld"));
        assert!(!is_user_utterance_substring("hello\t", "hello\tworld"));
        assert!(!is_user_utterance_substring("hello\x08", "hello world"));
        assert!(!is_user_utterance_substring("hello\u{202E}", "hello world"));

        // R1: Minimum length & ASCII word boundary enforcement blocks micro-substrings.
        assert!(!is_user_utterance_substring("sh", "take a screenshot please"));
        assert!(!is_user_utterance_substring("rm", "format this document"));
        assert!(!is_user_utterance_substring("y", "check my notes"));
        assert!(!is_user_utterance_substring("cat", "concatenate these lines"));
        assert!(!is_user_utterance_substring("好", "帮我发个你好"));
        assert!(is_user_utterance_substring("你好", "帮我发个你好"));
        assert!(is_user_utterance_substring("cat", "concatenate and say cat please"));
        assert!(is_user_utterance_substring("hello world", "please type \"Hello World\" now"));
    }

    #[test]
    fn sha256_and_approval_binding_hash_are_deterministic_and_drift_sensitive() {
        let to_hex = |bytes: [u8; 32]| -> String {
            bytes.iter().map(|b| format!("{b:02x}")).collect()
        };
        // Standard FIPS 180-4 SHA-256 test vectors.
        assert_eq!(
            to_hex(sha256_bytes(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            to_hex(sha256_bytes(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        let h1 = compute_approval_binding_hash(
            "type_text",
            Some("com.tencent.xinWeChat"),
            Some("Chat Input"),
            Some("hello"),
        );
        let h2 = compute_approval_binding_hash(
            "type_text",
            Some("com.tencent.xinWeChat"),
            Some("Chat Input"),
            Some("hello"),
        );
        assert_eq!(h1.len(), 64);
        assert_eq!(h1, h2);

        // Changing target_app, target_summary, text_payload, or None vs Some("") alters hash.
        let h_app_drift = compute_approval_binding_hash(
            "type_text",
            Some("com.apple.Terminal"),
            Some("Chat Input"),
            Some("hello"),
        );
        let h_text_drift = compute_approval_binding_hash(
            "type_text",
            Some("com.tencent.xinWeChat"),
            Some("Chat Input"),
            Some("hello!"),
        );
        let h_none_vs_empty = compute_approval_binding_hash(
            "type_text",
            Some("com.tencent.xinWeChat"),
            Some("Chat Input"),
            None,
        );
        let h_empty = compute_approval_binding_hash(
            "type_text",
            Some("com.tencent.xinWeChat"),
            Some("Chat Input"),
            Some(""),
        );
        assert_ne!(h1, h_app_drift);
        assert_ne!(h1, h_text_drift);
        assert_ne!(h_none_vs_empty, h_empty);

        // ActionRiskAssessment & ActionPhase backward-compatible serde defaults.
        let parsed: ActionRiskAssessment = serde_json::from_str("{}").unwrap();
        assert_eq!(parsed, ActionRiskAssessment::default());
        assert_eq!(parsed.phase, ActionPhase::ReadOnly);
        assert!(!parsed.high_risk_sink);
        for p in [ActionPhase::ReadOnly, ActionPhase::Stage, ActionPhase::Commit] {
            assert_eq!(ActionPhase::parse(p.as_str()), Some(p));
        }
    }

    #[test]
    fn m4_polish_3_app_for_turn_lease_eligibility_and_key_normalization() {
        // Scope string roundtrip.
        assert_eq!(ApprovalGrantScope::default(), ApprovalGrantScope::Once);
        assert_eq!(ApprovalGrantScope::parse("once"), Some(ApprovalGrantScope::Once));
        assert_eq!(
            ApprovalGrantScope::parse("app_for_turn"),
            Some(ApprovalGrantScope::AppForTurn)
        );
        assert_eq!(ApprovalGrantScope::parse("invalid"), None);

        // Structured lease key: authoritative bundle ID uses `bundle:<id>`; localized names
        // sharing the same bundle ID match identically.
        assert_eq!(
            normalize_app_lease_key(
                Some("com.apple.calculator"),
                Some("Calculator (com.apple.calculator)"),
            )
            .as_deref(),
            Some("bundle:com.apple.calculator")
        );
        assert_eq!(
            normalize_app_lease_key(
                Some("com.apple.calculator"),
                Some("计算器 (com.apple.calculator)"),
            )
            .as_deref(),
            Some("bundle:com.apple.calculator")
        );
        // [MEDIUM-3] Without authoritative `target_app_id`, NEVER extract trailing parentheses:
        // prevents `"Helper (com.apple.calculator)"` spoofing AND `"App A (v1.0)"` collisions!
        let spoofed = normalize_app_lease_key(None, Some("Helper (com.apple.calculator)"));
        assert_eq!(spoofed.as_deref(), Some("name:helper (com.apple.calculator)"));
        assert_ne!(
            spoofed,
            normalize_app_lease_key(Some("com.apple.calculator"), Some("Calculator")),
        );
        let app_a = normalize_app_lease_key(None, Some("App A (v1.0)"));
        let app_b = normalize_app_lease_key(None, Some("App B (v1.0)"));
        assert_ne!(app_a, app_b);

        assert_eq!(
            extract_app_display_label("计算器 (com.apple.calculator)").as_deref(),
            Some("计算器")
        );
        assert_eq!(
            extract_app_display_label("Calculator (com.apple.calculator)").as_deref(),
            Some("Calculator")
        );

        let ordinary_calc = ActionRiskAssessment {
            risk: ActionRisk {
                reversibility: ActionReversibility::Reversible,
                egress: ActionEgress::Local,
                scope: ActionScope::App,
            },
            phase: ActionPhase::Commit,
            target_app_id: Some("com.apple.calculator".into()),
            target_app: Some("Calculator (com.apple.calculator)".into()),
            target_summary: Some("点击 1".into()),
            text_payload: None,
            high_risk_sink: false,
            external_content_app: false,
            approval_binding_hash: None,
            target_rect: None,
        };
        assert!(is_eligible_for_app_for_turn_lease(&ordinary_calc));

        // Missing both target_app_id and target_app -> ineligible.
        let mut missing_app = ordinary_calc.clone();
        missing_app.target_app_id = None;
        missing_app.target_app = None;
        assert!(!is_eligible_for_app_for_turn_lease(&missing_app));

        // High-risk sink apps (terminals, password managers, system settings, AND IDEs with
        // integrated terminals) -> NEVER eligible even if `high_risk_sink` flag is false.
        for (bid, name) in [
            (Some("com.apple.Terminal"), "Terminal (com.apple.Terminal)"),
            (Some("com.googlecode.iterm2"), "iTerm2 (com.googlecode.iterm2)"),
            (
                Some("com.apple.systempreferences"),
                "System Settings (com.apple.systempreferences)",
            ),
            (Some("com.1password.1password"), "1Password (com.1password.1password)"),
            (Some("com.microsoft.VSCode"), "Visual Studio Code"),
            (Some("com.todesktop.230313mzl4w4u92"), "Cursor"),
            (Some("dev.zed.Zed"), "Zed"),
            (Some("com.jetbrains.rustrover"), "RustRover"),
            (None, "VS Code"),
            (None, "Cursor"),
        ] {
            let mut a = ordinary_calc.clone();
            a.target_app_id = bid.map(ToOwned::to_owned);
            a.target_app = Some(name.into());
            a.high_risk_sink = false;
            assert!(
                !is_eligible_for_app_for_turn_lease(&a),
                "high-risk sink `({bid:?}, {name})` must NEVER be eligible for AppForTurn lease"
            );
        }

        // Terminal-like text detector catches CJK & ASCII terminal/shell labels without false hits.
        assert!(is_terminal_like_text("zsh — ~/codes/furifuri"));
        assert!(is_terminal_like_text("集成终端"));
        assert!(is_terminal_like_text("Debug Console"));
        assert!(is_terminal_like_text("bash shell"));
        assert!(!is_terminal_like_text("Dashboard Overview"));
        assert!(!is_terminal_like_text("Calculator"));

        // Irreversible actions (quit_app, submit_element, destructive press_element) -> NEVER eligible.
        let mut irreversible = ordinary_calc.clone();
        irreversible.risk.reversibility = ActionReversibility::Irreversible;
        assert!(!is_eligible_for_app_for_turn_lease(&irreversible));

        // External egress actions (open_url, external submit) -> NEVER eligible.
        let mut external = ordinary_calc.clone();
        external.risk.egress = ActionEgress::External;
        assert!(!is_eligible_for_app_for_turn_lease(&external));
    }
}
