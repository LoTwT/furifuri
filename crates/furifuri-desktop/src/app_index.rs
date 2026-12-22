//! Local application index metadata and deterministic fuzzy resolution.
//!
//! Used strictly internally by `open_app` so the model can never pass arbitrary
//! executable paths or CLI arguments, and never receives a raw `list_installed_apps`
//! tool declaration.

use std::collections::HashSet;
use std::path::PathBuf;

use furifuri_core::is_bidi_control;
use serde::{Deserialize, Serialize};

/// Maximum number of candidate entries returned when an application query is ambiguous.
pub const MAX_AMBIGUOUS_CANDIDATES: usize = 5;

/// Minimum score gap required between the #1 and #2 candidates for an automatic unique match.
const AMBIGUITY_SCORE_GAP: u32 = 100;

/// Authoritative metadata for a locally installed or running desktop application bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppEntry {
    pub display_name: String,
    #[serde(default)]
    pub bundle_name: Option<String>,
    pub bundle_id: String,
    pub app_path: PathBuf,
    #[serde(default)]
    pub aliases: Vec<String>,
}

impl AppEntry {
    /// Creates a new [`AppEntry`] with canonical fields.
    pub fn new(
        display_name: impl Into<String>,
        bundle_id: impl Into<String>,
        app_path: impl Into<PathBuf>,
    ) -> Self {
        Self {
            display_name: display_name.into(),
            bundle_name: None,
            bundle_id: bundle_id.into(),
            app_path: app_path.into(),
            aliases: Vec::new(),
        }
    }

    /// Extracts the `.app` file stem (e.g. `"Safari"` from `/Applications/Safari.app`).
    pub fn app_stem(&self) -> Option<&str> {
        self.app_path.file_stem().and_then(|s| s.to_str())
    }
}

/// Scored candidate summary for diagnostics and ambiguity reporting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppCandidate {
    pub display_name: String,
    pub bundle_id: String,
    pub score: u32,
}

/// Deterministic result of resolving a free-text `app_query` against the local app index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppResolution {
    /// Unambiguous high-confidence hit locked to a real indexed [`AppEntry`].
    Matched(AppEntry),
    /// Multiple plausible candidates with close scores (capped at [`MAX_AMBIGUOUS_CANDIDATES`]).
    Ambiguous(Vec<AppEntry>),
    /// No valid indexed application matched the query.
    NotFound,
}

/// Built-in bilingual alias equivalence groups (normalized lowercase).
const BILINGUAL_ALIAS_GROUPS: &[&[&str]] = &[
    &["访达", "finder", "com.apple.finder"],
    &["微信", "wechat", "weixin", "com.tencent.xinwechat"],
    &[
        "vs code",
        "vscode",
        "visual studio code",
        "com.microsoft.vscode",
    ],
    &[
        "safari",
        "浏览器",
        "safari浏览器",
        "safari 浏览器",
        "com.apple.safari",
    ],
    &[
        "chrome",
        "google chrome",
        "谷歌浏览器",
        "com.google.chrome",
    ],
    &["终端", "terminal", "com.apple.terminal"],
    &[
        "设置",
        "系统设置",
        "系统偏好设置",
        "system settings",
        "system preferences",
        "com.apple.systempreferences",
    ],
    &["备忘录", "notes", "com.apple.notes"],
    &["日历", "calendar", "com.apple.ical"],
    &["邮件", "mail", "com.apple.mail"],
    &["信息", "短信", "messages", "com.apple.mobilesms"],
    &["音乐", "music", "com.apple.music"],
    &["计算器", "calculator", "com.apple.calculator"],
    &[
        "活动监视器",
        "activity monitor",
        "com.apple.activitymonitor",
    ],
    &["飞书", "lark", "feishu", "com.electron.lark"],
    &["钉钉", "dingtalk", "com.alibaba.dingtalkmac"],
    &["qq", "腾讯qq", "com.tencent.qq"],
    &["网易云音乐", "neteasemusic", "com.netease.163music"],
    &["iterm", "iterm2", "com.googlecode.iterm2"],
    &["cursor", "com.todesktop.230313mzl4w4u92"],
    &["音乐播放器", "spotify", "com.spotify.client"],
    &["预览", "preview", "com.apple.preview"],
    &["文本编辑", "textedit", "com.apple.textedit"],
];

/// Sanitizes an authoritative string field for display in approval summaries (strips Unicode
/// BiDi override characters, replaces control characters with spaces, collapses whitespace,
/// and bounds length on UTF-8 boundaries).
pub(crate) fn sanitize_summary_text(raw: &str, max_chars: usize) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|&c| !is_bidi_control(c))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let compact = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for (idx, ch) in compact.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

fn normalize_spaced(raw: &str) -> String {
    let trimmed = raw.trim().to_lowercase();
    let stripped = trimmed.strip_suffix(".app").unwrap_or(&trimmed);
    let mut out = String::with_capacity(stripped.len());
    let mut prev_space = true;
    for ch in stripped.chars() {
        if ch.is_alphanumeric() || is_cjk(ch) {
            out.push(ch);
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    out.trim().to_owned()
}

fn normalize_compact(raw: &str) -> String {
    normalize_spaced(raw)
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect()
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x3040..=0x30FF | 0xAC00..=0xD7AF
    )
}

fn tokenize(normalized: &str) -> Vec<&str> {
    normalized.split_whitespace().filter(|t| !t.is_empty()).collect()
}

/// Rejects path-like or command-like inputs (`/` / `\` / control & BiDi chars / long or short
/// CLI switch tokens such as `--args` or `-v`) so models can never smuggle raw executable
/// paths or CLI arguments into `open_app`.
pub(crate) fn is_safe_app_query(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 256 {
        return false;
    }
    if trimmed
        .chars()
        .any(|c| c.is_control() || is_bidi_control(c))
    {
        return false;
    }
    if trimmed.contains('/') || trimmed.contains('\\') {
        return false;
    }
    if trimmed.split_whitespace().any(|tok| {
        tok.starts_with("--")
            || (tok.starts_with('-')
                && tok.len() >= 2
                && tok.as_bytes()[1].is_ascii_alphanumeric())
    }) {
        return false;
    }
    true
}

fn alias_group_for(term_spaced: &str, term_compact: &str, raw_lower: &str) -> Option<usize> {
    for (idx, group) in BILINGUAL_ALIAS_GROUPS.iter().enumerate() {
        for &alias in *group {
            if alias == raw_lower || alias == term_spaced || normalize_compact(alias) == term_compact
            {
                return Some(idx);
            }
        }
    }
    None
}

fn entry_belongs_to_alias_group(entry: &AppEntry, group_idx: usize) -> bool {
    let group = BILINGUAL_ALIAS_GROUPS[group_idx];
    let bundle_lower = entry.bundle_id.trim().to_lowercase();
    let names = candidate_name_strings(entry);

    for &alias in group {
        if !bundle_lower.is_empty() && bundle_lower == alias {
            return true;
        }
        let alias_spaced = normalize_spaced(alias);
        let alias_compact = normalize_compact(alias);
        for name in &names {
            if normalize_spaced(name) == alias_spaced || normalize_compact(name) == alias_compact {
                return true;
            }
        }
    }
    false
}

fn candidate_name_strings(entry: &AppEntry) -> Vec<&str> {
    let mut names = Vec::with_capacity(3 + entry.aliases.len());
    if !entry.display_name.trim().is_empty() {
        names.push(entry.display_name.as_str());
    }
    if let Some(bn) = entry.bundle_name.as_deref()
        && !bn.trim().is_empty()
    {
        names.push(bn);
    }
    if let Some(stem) = entry.app_stem()
        && !stem.trim().is_empty()
    {
        names.push(stem);
    }
    for alias in &entry.aliases {
        if !alias.trim().is_empty() {
            names.push(alias.as_str());
        }
    }
    names
}

/// Computes a deterministic match score for `entry` against a pre-validated query.
///
/// Priority chain:
/// 1. Exact Bundle ID (`1000`)
/// 2. Exact display name / bundle name / `.app` stem (`900`)
/// 3. Exact bilingual alias group hit (`880`)
/// 4. Prefix match (`750` word-boundary prefix, `720` character prefix)
/// 5. Case-insensitive substring match (`620`)
/// 6. Normalized token subset match (`560`)
fn score_entry(entry: &AppEntry, raw_lower: &str, q_spaced: &str, q_compact: &str, q_alias_group: Option<usize>) -> u32 {
    let mut best = 0u32;

    // 1. Exact Bundle ID
    let bundle_lower = entry.bundle_id.trim().to_lowercase();
    if !bundle_lower.is_empty() && bundle_lower == raw_lower {
        return 1000;
    }

    let names = candidate_name_strings(entry);
    let q_tokens = tokenize(q_spaced);
    let allow_fuzzy = q_compact.chars().count() >= 2;

    // 2. Exact display name / bundle name / .app stem / explicit alias
    for name in &names {
        let n_spaced = normalize_spaced(name);
        let n_compact = normalize_compact(name);
        if (!q_spaced.is_empty() && n_spaced == q_spaced)
            || (!q_compact.is_empty() && n_compact == q_compact)
        {
            best = best.max(900);
        }
    }

    // 3. Exact bilingual alias group hit
    if let Some(group_idx) = q_alias_group
        && entry_belongs_to_alias_group(entry, group_idx)
    {
        best = best.max(880);
    }

    if !allow_fuzzy {
        return best;
    }

    // 4. Prefix match, 5. Substring match, 6. Normalized token match
    for name in &names {
        let n_spaced = normalize_spaced(name);
        let n_compact = normalize_compact(name);

        if n_spaced.starts_with(q_spaced) && !q_spaced.is_empty() {
            let boundary_prefix = n_spaced.len() == q_spaced.len()
                || n_spaced
                    .as_bytes()
                    .get(q_spaced.len())
                    .is_some_and(|&b| b == b' ');
            best = best.max(if boundary_prefix { 750 } else { 720 });
        } else if n_compact.starts_with(q_compact) && !q_compact.is_empty() {
            best = best.max(720);
        }

        if n_spaced.contains(q_spaced) || n_compact.contains(q_compact) {
            best = best.max(620);
        }

        if !q_tokens.is_empty() {
            let n_tokens = tokenize(&n_spaced);
            if !n_tokens.is_empty()
                && q_tokens
                    .iter()
                    .all(|qt| n_tokens.iter().any(|nt| nt == qt || nt.starts_with(qt)))
            {
                best = best.max(560);
            }
        }
    }

    // Also allow bundle ID suffix/segment matching (e.g. "apple.finder" -> "com.apple.finder")
    if !bundle_lower.is_empty() && raw_lower.contains('.') && bundle_lower.contains(raw_lower) {
        best = best.max(620);
    }

    best
}

/// Deterministically resolves `query` against a list of locally indexed applications.
///
/// - Only entries present in `indexed_apps` can ever be returned.
/// - Returns [`AppResolution::Matched`] only on a clear high-confidence winner (either a
///   single match or a top match beating the runner-up by more than `AMBIGUITY_SCORE_GAP`).
/// - Returns [`AppResolution::Ambiguous`] (at most 5 candidates) when multiple candidates
///   have close scores, so the LLM asks the user to clarify instead of guessing.
/// - Returns [`AppResolution::NotFound`] when the query is unsafe, blank, or matches nothing.
pub fn resolve_app_query(indexed_apps: &[AppEntry], query: &str) -> AppResolution {
    if !is_safe_app_query(query) {
        return AppResolution::NotFound;
    }

    let raw_lower = query.trim().to_lowercase();
    let q_spaced = normalize_spaced(&raw_lower);
    let q_compact = normalize_compact(&raw_lower);
    if q_compact.is_empty() {
        return AppResolution::NotFound;
    }
    let q_alias_group = alias_group_for(&q_spaced, &q_compact, &raw_lower);

    let mut scored: Vec<(u32, &AppEntry)> = indexed_apps
        .iter()
        .filter_map(|entry| {
            let score = score_entry(entry, &raw_lower, &q_spaced, &q_compact, q_alias_group);
            (score > 0).then_some((score, entry))
        })
        .collect();

    if scored.is_empty() {
        return AppResolution::NotFound;
    }

    // Deterministic sort: score desc, display_name asc (case-insensitive), bundle_id asc.
    scored.sort_by(|(sa, a), (sb, b)| {
        sb.cmp(sa)
            .then_with(|| {
                a.display_name
                    .to_lowercase()
                    .cmp(&b.display_name.to_lowercase())
            })
            .then_with(|| a.bundle_id.cmp(&b.bundle_id))
            .then_with(|| a.app_path.cmp(&b.app_path))
    });

    // Deduplicate identical bundle_id + app_path if caller passed duplicates.
    let mut seen = HashSet::new();
    scored.retain(|(_, entry)| {
        let key = if entry.bundle_id.is_empty() {
            entry.app_path.to_string_lossy().to_lowercase()
        } else {
            format!(
                "{}::{}",
                entry.bundle_id.to_lowercase(),
                entry.app_path.to_string_lossy().to_lowercase()
            )
        };
        seen.insert(key)
    });

    let (top_score, top_entry) = scored[0];
    if scored.len() == 1 {
        return AppResolution::Matched(top_entry.clone());
    }

    let second_score = scored[1].0;
    if top_score > second_score.saturating_add(AMBIGUITY_SCORE_GAP) {
        return AppResolution::Matched(top_entry.clone());
    }

    // Close scores -> return up to MAX_AMBIGUOUS_CANDIDATES plausible candidates for clarification.
    let threshold = top_score.saturating_sub(AMBIGUITY_SCORE_GAP);
    let candidates: Vec<AppEntry> = scored
        .into_iter()
        .filter(|(score, _)| *score >= threshold)
        .take(MAX_AMBIGUOUS_CANDIDATES)
        .map(|(_, entry)| entry.clone())
        .collect();

    if candidates.len() == 1 {
        AppResolution::Matched(candidates[0].clone())
    } else {
        AppResolution::Ambiguous(candidates)
    }
}
