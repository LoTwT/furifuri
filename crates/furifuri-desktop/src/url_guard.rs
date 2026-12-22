//! Strict URL validation and approval-summary formatting for `open_url`.
//!
//! Enforces an `http://` / `https://` scheme allowlist with non-empty host, rejecting
//! dangerous schemes (`file://`, `javascript:`, `applescript://`, `smb://`, `ssh://`,
//! custom app schemes), embedded credentials (`user:pass@`), and control characters.

use url::Url;

use crate::error::DesktopActionError;

/// Maximum accepted raw URL byte length.
pub const MAX_URL_BYTES: usize = 4096;

/// Maximum UTF-8 character budget rendered in approval summaries.
pub const MAX_APPROVAL_URL_CHARS: usize = 512;

/// Validated, normalized `http://` or `https://` URL safe for browser handoff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedUrl {
    pub normalized: String,
    pub scheme: String,
    pub host: String,
}

/// Validates and normalizes an input URL string against the strict `http`/`https` allowlist.
pub fn validate_and_normalize_url(raw: &str) -> Result<ValidatedUrl, DesktopActionError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(DesktopActionError::InvalidArgument(
            "url must not be empty".to_owned(),
        ));
    }
    if trimmed.len() > MAX_URL_BYTES {
        return Err(DesktopActionError::InvalidArgument(format!(
            "url exceeds maximum allowed length of {MAX_URL_BYTES} bytes"
        )));
    }
    if trimmed
        .chars()
        .any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(DesktopActionError::SecurityBlocked(
            "url must not contain control characters or raw whitespace".to_owned(),
        ));
    }

    // Reject scheme-relative / triple-slash ambiguities (e.g. `http:///no-host` or `http:foo`)
    // that WHATWG URL parsing would silently coerce into a host.
    let bytes = trimmed.as_bytes();
    let after_scheme = if bytes.len() >= 8 && bytes[..8].eq_ignore_ascii_case(b"https://") {
        &trimmed[8..]
    } else if bytes.len() >= 7 && bytes[..7].eq_ignore_ascii_case(b"http://") {
        &trimmed[7..]
    } else {
        return Err(DesktopActionError::SecurityBlocked(
            "url must start with http:// or https://".to_owned(),
        ));
    };
    if after_scheme.is_empty()
        || after_scheme.starts_with('/')
        || after_scheme.starts_with('\\')
    {
        return Err(DesktopActionError::InvalidArgument(
            "url must include a non-empty host immediately after http:// or https://".to_owned(),
        ));
    }

    let parsed = Url::parse(trimmed).map_err(|err| {
        DesktopActionError::InvalidArgument(format!("invalid url syntax: {err}"))
    })?;

    let scheme = parsed.scheme().to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(DesktopActionError::SecurityBlocked(format!(
            "url scheme `{scheme}` is not allowed; only http:// and https:// are permitted"
        )));
    }

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(DesktopActionError::SecurityBlocked(
            "url with embedded credentials (user:pass@) is not allowed".to_owned(),
        ));
    }

    let host = parsed
        .host_str()
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .ok_or_else(|| {
            DesktopActionError::InvalidArgument("url must include a non-empty host".to_owned())
        })?
        .to_owned();

    // Defense-in-depth: ensure normalized string contains no control chars.
    let normalized = parsed.as_str().to_owned();
    if normalized.chars().any(|c| c.is_control()) {
        return Err(DesktopActionError::SecurityBlocked(
            "normalized url contains control characters".to_owned(),
        ));
    }

    Ok(ValidatedUrl {
        normalized,
        scheme,
        host,
    })
}

/// Formats a [`ValidatedUrl`] for explicit user approval review, preserving `host`,
/// path, and full `query` string (with UTF-8-safe bounded truncation when very long).
pub fn format_url_for_approval(url: &ValidatedUrl, max_chars: usize) -> String {
    let cleaned: String = url
        .normalized
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let chars: Vec<char> = cleaned.chars().collect();
    if chars.len() <= max_chars || max_chars < 16 {
        return cleaned;
    }
    let head_len = (max_chars * 3) / 5;
    let tail_len = max_chars.saturating_sub(head_len + 1);
    let head: String = chars[..head_len].iter().collect();
    let tail: String = chars[chars.len().saturating_sub(tail_len)..]
        .iter()
        .collect();
    format!("{head}…{tail}")
}
