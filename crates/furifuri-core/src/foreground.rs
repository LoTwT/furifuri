//! Platform-independent foreground application/window context and token codecs.

use serde::{Deserialize, Serialize};

/// Platform-neutral snapshot of the foreground application/window captured
/// immediately before presenting a focus-taking surface such as `QuickAsk`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForegroundContext {
    pub app_name: String,
    pub window_title: String,
    pub handle_token: String,
}

impl ForegroundContext {
    /// Creates a new foreground context.
    pub fn new(
        app_name: impl Into<String>,
        window_title: impl Into<String>,
        handle_token: impl Into<String>,
    ) -> Self {
        Self {
            app_name: app_name.into(),
            window_title: window_title.into(),
            handle_token: handle_token.into(),
        }
    }

    /// Returns `true` when no identifying metadata or handle token is present.
    pub fn is_empty(&self) -> bool {
        self.app_name.is_empty() && self.window_title.is_empty() && self.handle_token.is_empty()
    }

    /// Human-readable label for compact UI badges.
    pub fn display_label(&self) -> String {
        match (self.app_name.trim(), self.window_title.trim()) {
            ("", "") => String::new(),
            (app, "") => app.to_owned(),
            ("", title) => title.to_owned(),
            (app, title) => format!("{app} — {title}"),
        }
    }
}

/// Typed representation of serialized cross-platform foreground handle tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForegroundToken {
    /// macOS running application process identifier (`macos:pid:<pid>`).
    MacOsPid(i32),
    /// Windows Win32 `HWND` encoded as hexadecimal (`win32:hwnd:0x<hex>`).
    Win32Hwnd(usize),
}

impl ForegroundToken {
    /// Encodes this token into a stable string representation suitable for TSX transport.
    pub fn encode(&self) -> String {
        match self {
            Self::MacOsPid(pid) => format!("macos:pid:{pid}"),
            Self::Win32Hwnd(hwnd) => format!("win32:hwnd:0x{hwnd:x}"),
        }
    }

    /// Parses a token string previously produced by [`Self::encode`].
    pub fn parse(token: &str) -> Option<Self> {
        let trimmed = token.trim();
        if let Some(rest) = trimmed.strip_prefix("macos:pid:") {
            let pid = rest.parse::<i32>().ok()?;
            return (pid > 0).then_some(Self::MacOsPid(pid));
        }
        if let Some(rest) = trimmed.strip_prefix("win32:hwnd:") {
            let hex = rest
                .strip_prefix("0x")
                .or_else(|| rest.strip_prefix("0X"))?;
            let hwnd = usize::from_str_radix(hex, 16).ok()?;
            return (hwnd != 0).then_some(Self::Win32Hwnd(hwnd));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_and_parses_platform_tokens() {
        let mac = ForegroundToken::MacOsPid(4242);
        assert_eq!(mac.encode(), "macos:pid:4242");
        assert_eq!(ForegroundToken::parse("macos:pid:4242"), Some(mac));

        let win = ForegroundToken::Win32Hwnd(0x001a_2b3c);
        assert_eq!(win.encode(), "win32:hwnd:0x1a2b3c");
        assert_eq!(ForegroundToken::parse("win32:hwnd:0x1a2b3c"), Some(win));
        assert_eq!(ForegroundToken::parse("win32:hwnd:0X1A2B3C"), Some(win));
    }

    #[test]
    fn rejects_invalid_or_zero_tokens() {
        assert_eq!(ForegroundToken::parse(""), None);
        assert_eq!(ForegroundToken::parse("macos:pid:0"), None);
        assert_eq!(ForegroundToken::parse("macos:pid:-5"), None);
        assert_eq!(ForegroundToken::parse("win32:hwnd:0x0"), None);
        assert_eq!(ForegroundToken::parse("win32:hwnd:1234"), None);
        assert_eq!(ForegroundToken::parse("linux:x11:12"), None);
    }

    #[test]
    fn formats_display_labels_cleanly() {
        assert!(ForegroundContext::default().is_empty());
        assert_eq!(ForegroundContext::default().display_label(), "");
        assert_eq!(
            ForegroundContext::new("Safari", "", "macos:pid:1").display_label(),
            "Safari"
        );
        assert_eq!(
            ForegroundContext::new("", "README.md", "win32:hwnd:0x1").display_label(),
            "README.md"
        );
        assert_eq!(
            ForegroundContext::new("Code", "App.tsx", "macos:pid:99").display_label(),
            "Code — App.tsx"
        );
    }
}
