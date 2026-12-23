//! Shared sensitive-application blocking policy enforced uniformly across
//! Accessibility tree reading (`read_ui`) and on-demand screen capture
//! (`capture_screen` & [`crate::ScreenCaptureObservationSource`]), closing `M3-F01`.

use furifuri_core::{ForegroundContext, ForegroundToken, is_bidi_control};
use serde::{Deserialize, Serialize};

/// Default password-manager and credential-vault bundle identifiers blocked from
/// both AX semantic reading and screen capture.
pub const DEFAULT_SENSITIVE_BUNDLE_IDS: &[&str] = &[
    "com.1password.1password",
    "com.agilebits.onepassword7",
    "com.agilebits.onepassword4",
    "com.bitwarden.desktop",
    "org.keepassxc.keepassxc",
    "com.apple.keychainaccess",
    "com.apple.Passwords",
    "com.dashlane.Dashlane",
    "com.lastpass.LastPass",
];

/// Default case-insensitive application-name substrings indicating password managers
/// or OS credential vaults.
pub const DEFAULT_SENSITIVE_APP_NAME_KEYWORDS: &[&str] = &[
    "1password",
    "bitwarden",
    "keepass",
    "keychain",
    "钥匙串访问",
];

/// Exact case-insensitive application names blocked as credential vaults
/// (exact match avoids false positives against generic editors or browsers).
pub const DEFAULT_SENSITIVE_APP_EXACT_NAMES: &[&str] = &["passwords", "密码", "钥匙串"];

/// System Settings / System Preferences bundle IDs whose privacy & security panels
/// must be blocked from automated screen or AX inspection.
pub const SYSTEM_SETTINGS_BUNDLE_IDS: &[&str] = &[
    "com.apple.systempreferences",
    "com.apple.Preferences",
];

/// Window-title keywords (case-insensitive) indicating a macOS System Settings
/// privacy, security, password, or TCC permissions panel.
pub const DEFAULT_PRIVACY_PANEL_TITLE_KEYWORDS: &[&str] = &[
    "privacy",
    "security",
    "touch id",
    "password",
    "passkey",
    "filevault",
    "lock screen",
    "accessibility",
    "screen recording",
    "screen & system audio",
    "input monitoring",
    "隐私",
    "安全性",
    "触控 id",
    "密码",
    "辅助功能",
    "录屏",
    "屏幕录制",
    "输入监控",
];

/// Lightweight metadata describing the currently focused application and window.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForegroundAppInfo {
    #[serde(default)]
    pub pid: Option<i32>,
    #[serde(default)]
    pub app_name: Option<String>,
    #[serde(default)]
    pub bundle_id: Option<String>,
    #[serde(default)]
    pub window_title: Option<String>,
}

impl ForegroundAppInfo {
    pub fn new(
        pid: Option<i32>,
        app_name: Option<impl Into<String>>,
        bundle_id: Option<impl Into<String>>,
        window_title: Option<impl Into<String>>,
    ) -> Self {
        Self {
            pid,
            app_name: app_name.map(Into::into),
            bundle_id: bundle_id.map(Into::into),
            window_title: window_title.map(Into::into),
        }
    }

    /// Converts into [`furifuri_core::ForegroundContext`] when an application name is present.
    pub fn to_foreground_context(&self) -> Option<ForegroundContext> {
        let app_name = self
            .app_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        let window_title = self
            .window_title
            .as_deref()
            .map(str::trim)
            .unwrap_or_default()
            .to_owned();
        let handle_token = self
            .pid
            .filter(|&p| p > 0)
            .map(|p| ForegroundToken::MacOsPid(p).encode())
            .unwrap_or_default();
        let mut ctx = ForegroundContext::new(app_name, window_title, handle_token);
        ctx.bundle_id = self
            .bundle_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        Some(ctx)
    }
}

/// Reason returned when [`SensitiveAppPolicy`] blocks inspection of a foreground app/window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SensitiveAppMatch {
    /// Machine-readable rule category (e.g. `"sensitive_bundle_id"`, `"sensitive_app_name"`,
    /// `"system_settings_privacy_panel"`).
    pub rule: String,
    /// Human-readable explanation suitable for structured tool responses and logs.
    pub reason: String,
    #[serde(default)]
    pub app_name: Option<String>,
    #[serde(default)]
    pub bundle_id: Option<String>,
    #[serde(default)]
    pub window_title: Option<String>,
}

impl std::fmt::Display for SensitiveAppMatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

/// Shared privacy policy blocking password managers, credential vaults, and OS privacy
/// panels across both AX semantic tree reading and on-demand screen capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SensitiveAppPolicy {
    blocked_bundle_ids: Vec<String>,
    blocked_name_keywords: Vec<String>,
    blocked_exact_names: Vec<String>,
    privacy_panel_title_keywords: Vec<String>,
}

impl Default for SensitiveAppPolicy {
    fn default() -> Self {
        Self {
            blocked_bundle_ids: DEFAULT_SENSITIVE_BUNDLE_IDS
                .iter()
                .map(|s| s.to_lowercase())
                .collect(),
            blocked_name_keywords: DEFAULT_SENSITIVE_APP_NAME_KEYWORDS
                .iter()
                .map(|s| s.to_lowercase())
                .collect(),
            blocked_exact_names: DEFAULT_SENSITIVE_APP_EXACT_NAMES
                .iter()
                .map(|s| s.to_lowercase())
                .collect(),
            privacy_panel_title_keywords: DEFAULT_PRIVACY_PANEL_TITLE_KEYWORDS
                .iter()
                .map(|s| s.to_lowercase())
                .collect(),
        }
    }
}

impl SensitiveAppPolicy {
    /// Creates a policy populated with the default password-manager and OS privacy-panel rules.
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends additional bundle identifiers (matched case-insensitively).
    pub fn with_extra_bundle_ids(
        mut self,
        bundle_ids: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        for id in bundle_ids {
            let norm = normalize_match_text(&id.into());
            if !norm.is_empty() && !self.blocked_bundle_ids.contains(&norm) {
                self.blocked_bundle_ids.push(norm);
            }
        }
        self
    }

    /// Appends additional case-insensitive application-name substrings.
    pub fn with_extra_name_keywords(
        mut self,
        keywords: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        for kw in keywords {
            let norm = normalize_match_text(&kw.into());
            if !norm.is_empty() && !self.blocked_name_keywords.contains(&norm) {
                self.blocked_name_keywords.push(norm);
            }
        }
        self
    }

    /// Appends additional System Settings privacy-panel window title keywords.
    pub fn with_extra_privacy_title_keywords(
        mut self,
        keywords: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        for kw in keywords {
            let norm = normalize_match_text(&kw.into());
            if !norm.is_empty() && !self.privacy_panel_title_keywords.contains(&norm) {
                self.privacy_panel_title_keywords.push(norm);
            }
        }
        self
    }

    /// Evaluates `app` against all sensitive-application rules.
    pub fn check(&self, app: &ForegroundAppInfo) -> Option<SensitiveAppMatch> {
        self.check_fields(
            app.bundle_id.as_deref(),
            app.app_name.as_deref(),
            app.window_title.as_deref(),
        )
    }

    /// Returns `true` when `app` is blocked by any sensitive-application rule.
    pub fn is_blocked(&self, app: &ForegroundAppInfo) -> bool {
        self.check(app).is_some()
    }

    /// Evaluates raw optional `(bundle_id, app_name, window_title)` fields against all rules.
    pub fn check_fields(
        &self,
        bundle_id: Option<&str>,
        app_name: Option<&str>,
        window_title: Option<&str>,
    ) -> Option<SensitiveAppMatch> {
        let norm_bundle = bundle_id.map(normalize_match_text).unwrap_or_default();
        let norm_name = app_name.map(normalize_match_text).unwrap_or_default();
        let norm_title = window_title.map(normalize_match_text).unwrap_or_default();

        let clean_name = app_name
            .map(sanitize_label)
            .filter(|s| !s.is_empty());
        let clean_bundle = bundle_id
            .map(sanitize_label)
            .filter(|s| !s.is_empty());
        let clean_title = window_title
            .map(sanitize_label)
            .filter(|s| !s.is_empty());

        // 1. Exact sensitive bundle ID match (password managers & OS credential vaults).
        if !norm_bundle.is_empty()
            && self
                .blocked_bundle_ids
                .iter()
                .any(|blocked| blocked == &norm_bundle)
        {
            return Some(SensitiveAppMatch {
                rule: "sensitive_bundle_id".to_owned(),
                reason: format!(
                    "blocked inspection of sensitive application ({})",
                    clean_bundle.as_deref().unwrap_or("protected bundle")
                ),
                app_name: clean_name,
                bundle_id: clean_bundle,
                window_title: clean_title,
            });
        }

        // 2. Sensitive application name exact or substring match.
        if !norm_name.is_empty()
            && (self.blocked_exact_names.iter().any(|exact| exact == &norm_name)
                || self
                    .blocked_name_keywords
                    .iter()
                    .any(|kw| norm_name.contains(kw.as_str())))
        {
            return Some(SensitiveAppMatch {
                rule: "sensitive_app_name".to_owned(),
                reason: format!(
                    "blocked inspection of sensitive application ({})",
                    clean_name.as_deref().unwrap_or("protected app")
                ),
                app_name: clean_name,
                bundle_id: clean_bundle,
                window_title: clean_title,
            });
        }

        // 3. System Settings / System Preferences privacy & security panels.
        let is_system_settings = SYSTEM_SETTINGS_BUNDLE_IDS
            .iter()
            .any(|id| norm_bundle == id.to_lowercase())
            || matches!(
                norm_name.as_str(),
                "system settings" | "system preferences" | "系统设置" | "系统偏好设置"
            );

        if is_system_settings
            && !norm_title.is_empty()
            && self
                .privacy_panel_title_keywords
                .iter()
                .any(|kw| norm_title.contains(kw.as_str()))
        {
            return Some(SensitiveAppMatch {
                rule: "system_settings_privacy_panel".to_owned(),
                reason: "blocked inspection of System Settings privacy/security panel".to_owned(),
                app_name: clean_name,
                bundle_id: clean_bundle,
                window_title: clean_title,
            });
        }

        None
    }
}

fn normalize_match_text(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|&c| !is_bidi_control(c))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    cleaned
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn sanitize_label(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|&c| !is_bidi_control(c))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}
