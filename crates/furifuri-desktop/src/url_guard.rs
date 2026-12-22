//! Strict URL validation and approval-summary formatting for `open_url`.
//!
//! Enforces an `http://` / `https://` scheme allowlist with RFC 1035 DNS host bounds,
//! rejecting dangerous schemes (`file://`, `javascript:`, `applescript://`, `smb://`,
//! `ssh://`, custom app schemes), embedded credentials (`user:pass@`), control characters,
//! and Unicode BiDi directional override characters.

use furifuri_core::is_bidi_control;
use url::{Host, Url};

use crate::error::DesktopActionError;

/// Maximum accepted raw URL byte length.
pub const MAX_URL_BYTES: usize = 4096;

/// Maximum UTF-8 character budget rendered in approval summaries.
pub const MAX_APPROVAL_URL_CHARS: usize = 512;

/// RFC 1035 maximum ASCII/Punycode domain length (excluding trailing root dot).
const MAX_DNS_DOMAIN_LEN: usize = 253;

/// RFC 1035 maximum single DNS label length.
const MAX_DNS_LABEL_LEN: usize = 63;

/// Maximum path width retained before compressing a long path when a query string is present,
/// keeping both authoritative `host` and `query` visible up front (including L1 Capsule 2-line
/// layout).
const MAX_PATH_CHARS_WITH_QUERY: usize = 48;

/// Validated, normalized `http://` or `https://` URL safe for browser handoff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedUrl {
    pub normalized: String,
    pub scheme: String,
    pub host: String,
}

fn validate_dns_domain(domain: &str) -> Result<(), DesktopActionError> {
    if domain.is_empty() || domain.starts_with('.') || domain.contains("..") {
        return Err(DesktopActionError::InvalidArgument(
            "url domain host is empty or contains empty DNS labels".to_owned(),
        ));
    }
    let dns_name = domain.strip_suffix('.').unwrap_or(domain);
    if dns_name.is_empty() || dns_name.len() > MAX_DNS_DOMAIN_LEN {
        return Err(DesktopActionError::InvalidArgument(format!(
            "url domain host exceeds RFC 1035 limit of {MAX_DNS_DOMAIN_LEN} bytes"
        )));
    }
    for label in dns_name.split('.') {
        if label.is_empty() || label.len() > MAX_DNS_LABEL_LEN {
            return Err(DesktopActionError::InvalidArgument(format!(
                "url domain label must be 1..={MAX_DNS_LABEL_LEN} bytes per RFC 1035"
            )));
        }
    }
    Ok(())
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
        .any(|c| c.is_control() || c.is_whitespace() || is_bidi_control(c))
    {
        return Err(DesktopActionError::SecurityBlocked(
            "url must not contain control, BiDi override, or whitespace characters".to_owned(),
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

    let host = match parsed.host() {
        Some(Host::Domain(domain)) => {
            validate_dns_domain(domain)?;
            domain.to_owned()
        }
        Some(Host::Ipv4(addr)) => addr.to_string(),
        Some(Host::Ipv6(addr)) => format!("[{addr}]"),
        None => {
            return Err(DesktopActionError::InvalidArgument(
                "url must include a non-empty host".to_owned(),
            ));
        }
    };

    // Defense-in-depth: ensure normalized string contains no control or BiDi chars.
    let normalized = parsed.as_str().to_owned();
    if normalized
        .chars()
        .any(|c| c.is_control() || is_bidi_control(c))
    {
        return Err(DesktopActionError::SecurityBlocked(
            "normalized url contains control or BiDi characters".to_owned(),
        ));
    }

    Ok(ValidatedUrl {
        normalized,
        scheme,
        host,
    })
}

fn strip_unsafe_url_chars(s: &str) -> String {
    s.chars()
        .filter(|&c| !c.is_control() && !is_bidi_control(c))
        .collect()
}

fn truncate_strict_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return text.to_owned();
    }
    if max_chars == 1 {
        return "…".to_owned();
    }
    let mut out: String = chars[..max_chars - 1].iter().collect();
    out.push('…');
    out
}

/// Compresses a URL segment (`path` / `query` / `fragment`) into `<= budget` Unicode chars,
/// preferring explicit middle ellipsis with exact omitted count (`…[+N chars]…`) whenever
/// budget permits so hidden middle parameters are always signaled clearly.
fn compress_segment_with_count(seg: &str, budget: usize) -> String {
    if budget == 0 {
        return String::new();
    }
    let chars: Vec<char> = seg.chars().collect();
    let total = chars.len();
    if total <= budget {
        return seg.to_owned();
    }

    let max_marker_len = format!("…[+{total} chars]…").chars().count();
    if budget >= max_marker_len + 4 {
        let keep = budget - max_marker_len;
        let head_len = ((keep * 3) / 5).max(2).min(keep - 2);
        let tail_len = keep - head_len;
        let omitted = total.saturating_sub(head_len + tail_len);
        let head: String = chars[..head_len].iter().collect();
        let tail: String = chars[total - tail_len..].iter().collect();
        return format!("{head}…[+{omitted} chars]…{tail}");
    }

    truncate_strict_chars(seg, budget)
}

/// Formats a [`ValidatedUrl`] for explicit user approval review:
/// - Strips control and Unicode BiDi override characters;
/// - Strictly obeys `max_chars` for every budget (including `max_chars < 16`);
/// - Preserves full `scheme://host(:port)` without truncation whenever `origin <= max_chars`;
/// - When `query` is present and `path` is long, compresses `path` first so both authoritative
///   `host` and `query` surface up front;
/// - Marks any omitted middle `path`/`query` characters explicitly as `…[+N chars]…`.
pub fn format_url_for_approval(url: &ValidatedUrl, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }

    let Ok(parsed) = Url::parse(&url.normalized) else {
        return truncate_strict_chars(&strip_unsafe_url_chars(&url.normalized), max_chars);
    };

    let port_suffix = parsed
        .port()
        .map(|p| format!(":{p}"))
        .unwrap_or_default();
    let origin = strip_unsafe_url_chars(&format!("{}://{}{}", url.scheme, url.host, port_suffix));
    let path = strip_unsafe_url_chars(parsed.path());
    let query = parsed
        .query()
        .map(|q| format!("?{}", strip_unsafe_url_chars(q)));
    let fragment = parsed
        .fragment()
        .map(|f| format!("#{}", strip_unsafe_url_chars(f)));

    let origin_len = origin.chars().count();
    if origin_len >= max_chars {
        let full = format!(
            "{origin}{path}{}{}",
            query.as_deref().unwrap_or(""),
            fragment.as_deref().unwrap_or("")
        );
        return truncate_strict_chars(&full, max_chars);
    }

    let remaining = max_chars - origin_len;
    let path_len = path.chars().count();

    if let Some(query_part) = query {
        let query_len = query_part.chars().count();
        let frag_part = fragment.unwrap_or_default();
        let frag_len = frag_part.chars().count();

        // Compress long paths aggressively when query is present so query params are never
        // pushed out of view (even when total length would fit in 512 chars).
        let rendered_path = if path_len > MAX_PATH_CHARS_WITH_QUERY
            || path_len + query_len > remaining
        {
            let max_path_budget = MAX_PATH_CHARS_WITH_QUERY.min((remaining / 4).max(8));
            let budget = path_len.min(max_path_budget).min(remaining);
            compress_segment_with_count(&path, budget)
        } else {
            path
        };

        let after_path = remaining.saturating_sub(rendered_path.chars().count());
        let (rendered_query, rendered_frag) = if query_len + frag_len <= after_path {
            (query_part, frag_part)
        } else if frag_len > 0 && after_path > 24 && query_len <= after_path.saturating_sub(8) {
            let frag_budget = after_path - query_len;
            (query_part, compress_segment_with_count(&frag_part, frag_budget))
        } else {
            // Prioritize query over fragment when space is tight.
            (compress_segment_with_count(&query_part, after_path), String::new())
        };

        return format!("{origin}{rendered_path}{rendered_query}{rendered_frag}");
    }

    let frag_part = fragment.unwrap_or_default();
    let frag_len = frag_part.chars().count();
    if path_len + frag_len <= remaining {
        return format!("{origin}{path}{frag_part}");
    }

    let frag_budget = if frag_len > 0 && remaining > 24 {
        frag_len.min((remaining / 5).max(8))
    } else {
        0
    };
    let path_budget = remaining.saturating_sub(frag_budget);
    let rendered_path = compress_segment_with_count(&path, path_budget);
    let rendered_frag = if frag_budget > 0 {
        compress_segment_with_count(&frag_part, remaining.saturating_sub(rendered_path.chars().count()))
    } else {
        String::new()
    };

    format!("{origin}{rendered_path}{rendered_frag}")
}
