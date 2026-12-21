//! Pre-TTS `SpeakableSanitizer` with exact `(spoken_char_idx, absolute_utf8_byte_offset)`
//! anchor tracking aligned to valid UTF-8 character boundaries.

use furifuri_core::floor_char_boundary;
use serde::{Deserialize, Serialize};

/// Default maximum character length of an inline code span spoken verbatim.
pub const DEFAULT_MAX_INLINE_CODE_CHARS: usize = 35;
/// Default spoken placeholder replacing bare HTTP(S) URLs.
pub const DEFAULT_URL_PLACEHOLDER: &str = "这个链接";
/// Default spoken placeholder replacing inline code spans longer than `max_inline_code_chars`.
pub const DEFAULT_LONG_CODE_PLACEHOLDER: &str = "这段代码";

/// Configuration knobs for [`SpeakableSanitizer`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SanitizerConfig {
    pub max_inline_code_chars: usize,
    pub url_placeholder: String,
    pub long_code_placeholder: String,
}

impl Default for SanitizerConfig {
    fn default() -> Self {
        Self {
            max_inline_code_chars: DEFAULT_MAX_INLINE_CODE_CHARS,
            url_placeholder: DEFAULT_URL_PLACEHOLDER.to_owned(),
            long_code_placeholder: DEFAULT_LONG_CODE_PLACEHOLDER.to_owned(),
        }
    }
}

/// Output of [`SpeakableSanitizer::sanitize`], preserving strictly monotonic character-to-byte
/// anchors into the raw generated text and structured non-speakable block signals.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SanitizedSpan {
    /// Clean, TTS-ready text.
    pub spoken_text: String,
    /// Strictly monotonic `(spoken_char_idx, absolute_utf8_byte_offset_in_generated)` anchors.
    /// Every byte offset lies on a valid UTF-8 character boundary.
    pub anchors: Vec<(u32, usize)>,
    /// `true` if a Markdown fenced code block (```` ``` ```` / `~~~`) was detected and stripped.
    pub hit_code_fence: bool,
    /// `true` if a GFM pipe table was detected and stripped.
    pub hit_table: bool,
}

/// Pure, platform-independent Markdown-to-speech sanitizer with UTF-8 byte anchor projection.
#[derive(Debug, Clone, Default)]
pub struct SpeakableSanitizer {
    config: SanitizerConfig,
}

impl SpeakableSanitizer {
    pub fn new(config: SanitizerConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &SanitizerConfig {
        &self.config
    }

    /// Convenience wrapper assuming `raw` starts at byte offset `0`.
    pub fn sanitize_str(&self, raw: &str) -> SanitizedSpan {
        self.sanitize(raw, 0)
    }

    /// Sanitizes `raw` (whose start corresponds to `base_offset` inside the turn's `generated`
    /// text) into speakable text with strictly monotonic anchors and block-level signals.
    pub fn sanitize(&self, raw: &str, base_offset: usize) -> SanitizedSpan {
        self.sanitize_with_context(raw, base_offset, true, None)
    }

    /// Context-aware variant of [`Self::sanitize`] for streaming chunks that may start mid-line.
    ///
    /// When `at_line_start` is `false`, `lines[0]` will never be treated as a Markdown fenced
    /// code block, GFM table, horizontal rule, heading, blockquote, or list item, and boundary
    /// checks at index 0 consult `prev_char`.
    pub fn sanitize_with_context(
        &self,
        raw: &str,
        base_offset: usize,
        at_line_start: bool,
        prev_char: Option<char>,
    ) -> SanitizedSpan {
        let mut hit_code_fence = false;
        let mut hit_table = false;
        let mut out = AnchorBuilder::new(raw, base_offset);

        let lines = split_lines_with_offsets(raw);
        let mut idx = 0usize;

        while idx < lines.len() {
            let line = lines[idx];
            let line_at_start = idx > 0 || at_line_start;

            if !line_at_start {
                if line.content.trim().is_empty() {
                    out.mark_separator(line.end_with_newline);
                } else {
                    self.sanitize_inline(line.content, line.start, prev_char, &mut out);
                    out.mark_separator(line.end_with_newline);
                }
                idx += 1;
                continue;
            }

            // 1. Fenced code blocks (``` or ~~~), optionally nested under blockquote markers.
            let stripped_quote = strip_blockquote_prefix(line.content);
            if let Some((fence_char, fence_len)) = detect_code_fence(stripped_quote.text) {
                hit_code_fence = true;
                idx += 1;
                while idx < lines.len() {
                    let inner_quote = strip_blockquote_prefix(lines[idx].content);
                    if is_closing_code_fence(inner_quote.text, fence_char, fence_len) {
                        idx += 1;
                        break;
                    }
                    idx += 1;
                }
                continue;
            }

            // 2. GFM tables: header line containing `|` followed by a valid separator row.
            if idx + 1 < lines.len()
                && looks_like_table_header(stripped_quote.text)
                && is_gfm_table_separator(strip_blockquote_prefix(lines[idx + 1].content).text)
            {
                hit_table = true;
                idx += 2;
                while idx < lines.len() {
                    let row = strip_blockquote_prefix(lines[idx].content).text.trim();
                    if row.is_empty() || !row.contains('|') {
                        break;
                    }
                    idx += 1;
                }
                continue;
            }

            // 3. Blank lines & horizontal rules act as soft separators.
            let trimmed = stripped_quote.text.trim();
            if trimmed.is_empty() || is_horizontal_rule(trimmed) {
                out.mark_separator(line.end_with_newline);
                idx += 1;
                continue;
            }

            // 4. Strip line-start Markdown prefixes (heading, blockquote, list, checkbox).
            let (body, body_rel_start) = strip_line_prefixes(line.content);
            let body_start = line.start + body_rel_start;
            let body_clean = strip_trailing_heading_hashes(body, line.content);

            self.sanitize_inline(body_clean, body_start, None, &mut out);
            out.mark_separator(line.end_with_newline);
            idx += 1;
        }

        let (spoken_text, anchors) = out.finish();
        SanitizedSpan {
            spoken_text,
            anchors,
            hit_code_fence,
            hit_table,
        }
    }

    /// Sanitizes ONLY the prefix of `raw` before the first code fence or GFM table, returning
    /// the sanitized pre-block span and the local byte offset where the non-speakable block
    /// begins (if any). Useful for streaming `Tail Handoff` so prose before a code block is
    /// handled cleanly without speaking anything after the fence.
    pub fn sanitize_until_non_speakable(
        &self,
        raw: &str,
        base_offset: usize,
    ) -> (SanitizedSpan, Option<usize>) {
        self.sanitize_until_non_speakable_with_context(raw, base_offset, true, None)
    }

    /// Context-aware variant of [`Self::sanitize_until_non_speakable`] for streaming chunks that
    /// may start mid-line.
    pub fn sanitize_until_non_speakable_with_context(
        &self,
        raw: &str,
        base_offset: usize,
        at_line_start: bool,
        prev_char: Option<char>,
    ) -> (SanitizedSpan, Option<usize>) {
        let lines = split_lines_with_offsets(raw);
        let mut stop_at: Option<(usize, bool, bool)> = None;

        for idx in 0..lines.len() {
            if idx == 0 && !at_line_start {
                continue;
            }
            let stripped = strip_blockquote_prefix(lines[idx].content);
            if detect_code_fence(stripped.text).is_some() {
                stop_at = Some((lines[idx].start, true, false));
                break;
            }
            if idx + 1 < lines.len()
                && looks_like_table_header(stripped.text)
                && is_gfm_table_separator(strip_blockquote_prefix(lines[idx + 1].content).text)
            {
                stop_at = Some((lines[idx].start, false, true));
                break;
            }
        }

        if let Some((offset, is_fence, is_table)) = stop_at {
            let mut span =
                self.sanitize_with_context(&raw[..offset], base_offset, at_line_start, prev_char);
            span.hit_code_fence |= is_fence;
            span.hit_table |= is_table;
            (span, Some(offset))
        } else {
            (
                self.sanitize_with_context(raw, base_offset, at_line_start, prev_char),
                None,
            )
        }
    }

    /// Computes the largest valid UTF-8 byte prefix of `raw` that does not end mid-construct
    /// (such as an unclosed Markdown link, inline code span, bare URL, file path, emphasis
    /// run, or potential GFM table header awaiting its separator line).
    pub fn safe_streaming_prefix_len(&self, raw: &str) -> usize {
        self.safe_streaming_prefix_len_with_context(raw, true, None)
    }

    /// Context-aware variant of [`Self::safe_streaming_prefix_len`] for streaming chunks that
    /// may start mid-line.
    pub fn safe_streaming_prefix_len_with_context(
        &self,
        raw: &str,
        at_line_start: bool,
        prev_char: Option<char>,
    ) -> usize {
        if raw.is_empty() {
            return 0;
        }

        let lines = split_lines_with_offsets(raw);
        let Some(&last_line) = lines.last() else {
            return 0;
        };
        let last_idx = lines.len() - 1;
        let last_at_start = last_idx > 0 || at_line_start;
        let has_trailing_newline = last_line.end_with_newline > last_line.end;

        if !has_trailing_newline {
            // If the penultimate line looks like a GFM table header and the trailing partial
            // line only contains separator prefix chars (`|`, `:`, `-`, whitespace), hold back
            // to the start of the penultimate line so token-by-token `|`/`|:` never leaks the
            // table header as spoken prose.
            if lines.len() >= 2 {
                let prev_idx = lines.len() - 2;
                let prev_at_start = prev_idx > 0 || at_line_start;
                if prev_at_start {
                    let prev_stripped = strip_blockquote_prefix(lines[prev_idx].content).text;
                    let last_stripped = strip_blockquote_prefix(last_line.content).text;
                    if looks_like_table_header(prev_stripped)
                        && is_potential_table_separator_prefix(last_stripped)
                    {
                        return lines[prev_idx].start;
                    }
                }
            }

            if last_at_start {
                let trimmed = strip_blockquote_prefix(last_line.content).text.trim_start();
                if should_hold_line_start_prefix(trimmed) {
                    return last_line.start;
                }
            }

            // Hold back any incomplete inline construct on the last line.
            let line_prev_char = if last_idx == 0 { prev_char } else { None };
            if let Some(hold_rel) = find_incomplete_inline_start(last_line.content, line_prev_char)
            {
                return floor_char_boundary(raw, last_line.start + hold_rel);
            }
        }

        // If the last line ended with `\n` and looked like a table header at line start, hold it
        // back one more delta so the next line can confirm whether it is a GFM table separator.
        if has_trailing_newline && last_at_start {
            let stripped = strip_blockquote_prefix(last_line.content).text;
            if looks_like_table_header(stripped) {
                return last_line.start;
            }
        }

        raw.len()
    }

    fn sanitize_inline(
        &self,
        text: &str,
        text_base: usize,
        prev_char: Option<char>,
        out: &mut AnchorBuilder<'_>,
    ) {
        let bytes = text.as_bytes();
        let mut i = 0usize;

        while i < text.len() {
            let b = bytes[i];

            // 1. Backslash escape: `\*`, `\_`, `\[`, `` \` ``, `\\`, etc.
            if b == b'\\' && i + 1 < text.len() {
                let next_char = text[i + 1..].chars().next().unwrap();
                if is_escapable_markdown_punct(next_char) {
                    let end = i + 1 + next_char.len_utf8();
                    out.push_char(next_char, text_base + i, text_base + end);
                    i = end;
                    continue;
                }
            }

            // 2. Inline code span: `...` or ``...``
            if b == b'`' {
                let ticks = count_consecutive(bytes, i, b'`');
                if let Some((inner_start, inner_end, after_close)) =
                    find_closing_backticks(text, i + ticks, ticks)
                {
                    let inner = text[inner_start..inner_end].trim();
                    let inner_chars = inner.chars().count();
                    if inner_chars > self.config.max_inline_code_chars {
                        out.push_atomic_replacement(
                            &self.config.long_code_placeholder,
                            text_base + i,
                            text_base + after_close,
                        );
                    } else if !inner.is_empty() {
                        // Trim offsets inside `text` so anchors point straight to the code chars.
                        let lead_ws = text[inner_start..inner_end].len()
                            - text[inner_start..inner_end].trim_start().len();
                        let abs_inner = text_base + inner_start + lead_ws;
                        for (rel, ch) in inner.char_indices() {
                            if ch.is_whitespace() {
                                out.mark_separator(abs_inner + rel + ch.len_utf8());
                            } else {
                                out.push_char(
                                    ch,
                                    abs_inner + rel,
                                    abs_inner + rel + ch.len_utf8(),
                                );
                            }
                        }
                    }
                    i = after_close;
                    continue;
                }
                // Unclosed backtick: skip raw marker.
                i += ticks;
                continue;
            }

            // 3. Markdown image `![alt](url)` or link `[label](url)`
            if b == b'!'
                && i + 1 < text.len()
                && bytes[i + 1] == b'['
                && let Some((label_start, label_end, after_link)) = parse_markdown_link(text, i + 1)
            {
                let label = &text[label_start..label_end];
                if !label.trim().is_empty() {
                    self.sanitize_inline(label, text_base + label_start, None, out);
                }
                i = after_link;
                continue;
            }
            if b == b'['
                && let Some((label_start, label_end, after_link)) = parse_markdown_link(text, i)
            {
                let label = &text[label_start..label_end];
                if !label.trim().is_empty() {
                    self.sanitize_inline(label, text_base + label_start, None, out);
                }
                i = after_link;
                continue;
            }

            // 4. Bare HTTP(S) URL -> placeholder mapped to exact URL end.
            if (b == b'h' || b == b'H') && has_http_scheme(&text[i..]) {
                let url_end = scan_bare_url_end(text, i);
                if url_end > i + 8 {
                    out.push_atomic_replacement(
                        &self.config.url_placeholder,
                        text_base + i,
                        text_base + url_end,
                    );
                    i = url_end;
                    continue;
                }
            }

            // 5. Long file path (>= 2 `/` or `\`) -> basename mapped to exact path end.
            if is_path_start_boundary(text, i, prev_char)
                && let Some((path_end, basename)) = scan_long_file_path(text, i)
            {
                out.push_atomic_replacement(basename, text_base + i, text_base + path_end);
                i = path_end;
                continue;
            }

            // 6. Strikethrough `~~`
            if b == b'~' && i + 1 < text.len() && bytes[i + 1] == b'~' {
                i += 2;
                continue;
            }

            // 7. Emphasis markers `*` and `_`
            if b == b'*' {
                let run = count_consecutive(bytes, i, b'*');
                if is_emphasis_star(text, i, run, prev_char) {
                    i += run;
                    continue;
                }
                for offset in 0..run {
                    out.push_char('*', text_base + i + offset, text_base + i + offset + 1);
                }
                i += run;
                continue;
            }
            if b == b'_' {
                let run = count_consecutive(bytes, i, b'_');
                if is_emphasis_underscore(text, i, run, prev_char) {
                    i += run;
                    continue;
                }
                for offset in 0..run {
                    out.push_char('_', text_base + i + offset, text_base + i + offset + 1);
                }
                i += run;
                continue;
            }

            // 8. Normal character (or whitespace collapsed cleanly).
            let ch = text[i..].chars().next().unwrap();
            let end = i + ch.len_utf8();
            if ch.is_whitespace() {
                out.mark_separator(text_base + end);
            } else {
                out.push_char(ch, text_base + i, text_base + end);
            }
            i = end;
        }
    }
}

/// Internal builder that guarantees:
/// 1. No leading/trailing whitespace in `spoken_text`,
/// 2. Strictly monotonic `(spoken_char_idx, raw_byte_offset)` anchors,
/// 3. Every byte offset is aligned to `floor_char_boundary` of `raw`.
struct AnchorBuilder<'a> {
    raw: &'a str,
    base_offset: usize,
    spoken: String,
    spoken_chars: u32,
    anchors: Vec<(u32, usize)>,
    pending_sep_byte: Option<usize>,
}

impl<'a> AnchorBuilder<'a> {
    fn new(raw: &'a str, base_offset: usize) -> Self {
        Self {
            raw,
            base_offset,
            spoken: String::new(),
            spoken_chars: 0,
            anchors: Vec::new(),
            pending_sep_byte: None,
        }
    }

    fn align_local_to_abs(&self, local_byte: usize) -> usize {
        self.base_offset + floor_char_boundary(self.raw, local_byte)
    }

    fn mark_separator(&mut self, local_end_byte: usize) {
        if self.spoken_chars == 0 {
            return;
        }
        let aligned = self.align_local_to_abs(local_end_byte);
        self.pending_sep_byte = Some(match self.pending_sep_byte {
            Some(prev) => prev.max(aligned),
            None => aligned,
        });
    }

    fn flush_pending_separator(&mut self, next_local_start: usize) {
        let Some(sep_end) = self.pending_sep_byte.take() else {
            return;
        };
        if self.spoken.is_empty() {
            return;
        }
        let prev_char = self.spoken.chars().last().unwrap_or(' ');
        // Do not insert an extra space immediately after CJK punctuation that already carries a pause.
        if matches!(prev_char, '，' | '。' | '！' | '？' | '；' | '、' | '：') {
            return;
        }
        let target_byte = sep_end.min(self.align_local_to_abs(next_local_start));
        let last_b = self.anchors.last().map(|&(_, b)| b).unwrap_or(0);
        // Only emit the space if we can preserve strict monotonicity in byte offset,
        // or borrow `sep_end` directly when it exceeds `last_b`.
        let chosen_byte = if target_byte > last_b {
            target_byte
        } else if sep_end > last_b {
            sep_end
        } else {
            return;
        };
        self.spoken.push(' ');
        self.spoken_chars += 1;
        self.push_abs_anchor(self.spoken_chars, chosen_byte);
    }

    fn ensure_start_anchor(&mut self, local_start: usize) {
        if self.anchors.is_empty() {
            let aligned = self.align_local_to_abs(local_start);
            self.anchors.push((0, aligned));
        }
    }

    fn push_abs_anchor(&mut self, spoken_char_idx: u32, abs_byte: usize) {
        if let Some(&(prev_c, prev_b)) = self.anchors.last() {
            if spoken_char_idx <= prev_c {
                return;
            }
            if abs_byte <= prev_b {
                // Skip emitting a non-strictly-increasing intermediate anchor; the next token
                // whose byte offset advances will emit a strictly monotonic anchor.
                return;
            }
        }
        self.anchors.push((spoken_char_idx, abs_byte));
    }

    fn push_char(&mut self, ch: char, local_start: usize, local_end: usize) {
        self.flush_pending_separator(local_start);
        self.ensure_start_anchor(local_start);
        self.spoken.push(ch);
        self.spoken_chars += 1;
        let abs_end = self.align_local_to_abs(local_end);
        self.push_abs_anchor(self.spoken_chars, abs_end);
    }

    fn push_atomic_replacement(
        &mut self,
        replacement: &str,
        local_start: usize,
        local_end: usize,
    ) {
        if replacement.is_empty() {
            return;
        }
        self.flush_pending_separator(local_start);
        self.ensure_start_anchor(local_start);
        self.spoken.push_str(replacement);
        self.spoken_chars += replacement.chars().count() as u32;
        let abs_end = self.align_local_to_abs(local_end);
        self.push_abs_anchor(self.spoken_chars, abs_end);
    }

    fn finish(self) -> (String, Vec<(u32, usize)>) {
        if self.spoken.is_empty() {
            (String::new(), Vec::new())
        } else {
            (self.spoken, self.anchors)
        }
    }
}

#[derive(Clone, Copy)]
struct LineSlice<'a> {
    content: &'a str,
    start: usize,
    end: usize,
    end_with_newline: usize,
}

fn split_lines_with_offsets(raw: &str) -> Vec<LineSlice<'_>> {
    let mut lines = Vec::new();
    let bytes = raw.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'\n' {
            let content_end = if i > start && bytes[i - 1] == b'\r' {
                i - 1
            } else {
                i
            };
            lines.push(LineSlice {
                content: &raw[start..content_end],
                start,
                end: content_end,
                end_with_newline: i + 1,
            });
            i += 1;
            start = i;
        } else {
            i += 1;
        }
    }

    if start < raw.len() {
        lines.push(LineSlice {
            content: &raw[start..],
            start,
            end: raw.len(),
            end_with_newline: raw.len(),
        });
    }

    lines
}

struct Stripped<'a> {
    text: &'a str,
    offset: usize,
}

fn strip_blockquote_prefix(line: &str) -> Stripped<'_> {
    let mut rest = line;
    let mut offset = 0usize;
    loop {
        let trimmed = rest.trim_start_matches([' ', '\t']);
        let lead = rest.len() - trimmed.len();
        if let Some(after_gt) = trimmed.strip_prefix('>') {
            offset += lead + 1;
            if let Some(after_sp) = after_gt.strip_prefix(' ') {
                offset += 1;
                rest = after_sp;
            } else {
                rest = after_gt;
            }
        } else {
            break;
        }
    }
    Stripped { text: rest, offset }
}

fn detect_code_fence(line: &str) -> Option<(u8, usize)> {
    let trimmed = line.trim_start_matches(' ');
    let leading_spaces = line.len() - trimmed.len();
    if leading_spaces > 3 {
        return None;
    }
    let first = *trimmed.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let len = count_consecutive(trimmed.as_bytes(), 0, first);
    if len < 3 {
        return None;
    }
    // CommonMark: backtick info string cannot contain backticks.
    if first == b'`' && trimmed[len..].contains('`') {
        return None;
    }
    Some((first, len))
}

fn is_closing_code_fence(line: &str, fence_char: u8, open_len: usize) -> bool {
    let trimmed = line.trim_start_matches(' ');
    let leading_spaces = line.len() - trimmed.len();
    if leading_spaces > 3 {
        return false;
    }
    let len = count_consecutive(trimmed.as_bytes(), 0, fence_char);
    len >= open_len && trimmed[len..].trim().is_empty()
}

fn looks_like_table_header(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() || !trimmed.contains('|') {
        return false;
    }
    // Require at least one non-pipe/non-space cell character.
    trimmed
        .chars()
        .any(|c| c != '|' && !c.is_whitespace() && c != '-' && c != ':')
}

fn is_gfm_table_separator(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() || !trimmed.contains('-') || !trimmed.contains('|') {
        return false;
    }
    let mut has_dash_cell = false;
    for cell in trimmed.split('|') {
        let c = cell.trim();
        if c.is_empty() {
            continue;
        }
        let inner = c
            .strip_prefix(':')
            .unwrap_or(c)
            .strip_suffix(':')
            .unwrap_or(c.strip_prefix(':').unwrap_or(c));
        if inner.is_empty() || !inner.bytes().all(|b| b == b'-') {
            return false;
        }
        has_dash_cell = true;
    }
    has_dash_cell
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    let non_ws: Vec<u8> = trimmed
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    non_ws.len() >= 3
        && matches!(non_ws[0], b'-' | b'*' | b'_')
        && non_ws.iter().all(|&b| b == non_ws[0])
}

fn strip_line_prefixes(line: &str) -> (&str, usize) {
    let q = strip_blockquote_prefix(line);
    let mut rest = q.text;
    let mut offset = q.offset;

    // Leading spaces/tabs.
    let trimmed = rest.trim_start_matches([' ', '\t']);
    offset += rest.len() - trimmed.len();
    rest = trimmed;

    // ATX heading: 1..=6 `#` followed by space/tab or EOL.
    let hashes = count_consecutive(rest.as_bytes(), 0, b'#');
    if (1..=6).contains(&hashes) {
        let after = &rest[hashes..];
        if after.is_empty() || after.starts_with([' ', '\t']) {
            let body = after.trim_start_matches([' ', '\t']);
            offset += rest.len() - body.len();
            return (body, offset);
        }
    }

    // Unordered list marker: `- `, `* `, `+ ` (and optional task list `[ ] ` / `[x] `).
    if let Some(first) = rest.as_bytes().first().copied()
        && matches!(first, b'-' | b'*' | b'+')
        && rest.len() >= 2
        && matches!(rest.as_bytes()[1], b' ' | b'\t')
    {
        let after = rest[1..].trim_start_matches([' ', '\t']);
        offset += rest.len() - after.len();
        rest = after;

        if rest.len() >= 4
            && rest.as_bytes()[0] == b'['
            && matches!(rest.as_bytes()[1], b' ' | b'x' | b'X')
            && rest.as_bytes()[2] == b']'
            && matches!(rest.as_bytes()[3], b' ' | b'\t')
        {
            let after_box = rest[3..].trim_start_matches([' ', '\t']);
            offset += rest.len() - after_box.len();
            rest = after_box;
        }
        return (rest, offset);
    }

    // Ordered list marker: `1. ` or `12) `.
    let digit_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digit_len > 0 && digit_len <= 9 && rest.len() > digit_len + 1 {
        let delim = rest.as_bytes()[digit_len];
        let next = rest.as_bytes()[digit_len + 1];
        if matches!(delim, b'.' | b')') && matches!(next, b' ' | b'\t') {
            let after = rest[digit_len + 1..].trim_start_matches([' ', '\t']);
            offset += rest.len() - after.len();
            return (after, offset);
        }
    }

    (rest, offset)
}

fn strip_trailing_heading_hashes<'a>(body: &'a str, full_line: &str) -> &'a str {
    let trimmed_full = strip_blockquote_prefix(full_line).text.trim_start();
    if !trimmed_full.starts_with('#') {
        return body;
    }
    let trimmed_end = body.trim_end_matches([' ', '\t']);
    let without_hashes = trimmed_end.trim_end_matches('#');
    if without_hashes.len() < trimmed_end.len()
        && (without_hashes.is_empty() || without_hashes.ends_with([' ', '\t']))
    {
        without_hashes.trim_end_matches([' ', '\t'])
    } else {
        body
    }
}

fn count_consecutive(bytes: &[u8], start: usize, target: u8) -> usize {
    bytes[start..].iter().take_while(|&&b| b == target).count()
}

fn is_escapable_markdown_punct(ch: char) -> bool {
    matches!(
        ch,
        '\\' | '`'
            | '*'
            | '_'
            | '{'
            | '}'
            | '['
            | ']'
            | '('
            | ')'
            | '#'
            | '+'
            | '-'
            | '.'
            | '!'
            | '~'
            | '|'
            | '>'
    )
}

fn find_closing_backticks(text: &str, start: usize, ticks: usize) -> Option<(usize, usize, usize)> {
    let bytes = text.as_bytes();
    let mut i = start;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let run = count_consecutive(bytes, i, b'`');
            if run == ticks {
                return Some((start, i, i + run));
            }
            i += run;
        } else {
            i += 1;
        }
    }
    None
}

/// Parses `[label](url)` starting at `start` (where `text.as_bytes()[start] == b'['`).
/// Returns `(label_start, label_end, index_after_closing_paren)`.
fn parse_markdown_link(text: &str, start: usize) -> Option<(usize, usize, usize)> {
    let bytes = text.as_bytes();
    if bytes.get(start) != Some(&b'[') {
        return None;
    }
    let mut depth = 0usize;
    let mut i = start + 1;
    let mut close_bracket = None;

    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                if i + 1 < bytes.len() {
                    let next_ch = text[i + 1..].chars().next().unwrap();
                    i += 1 + next_ch.len_utf8();
                } else {
                    i += 1;
                }
            }
            b'[' => {
                depth += 1;
                i += 1;
            }
            b']' => {
                if depth == 0 {
                    close_bracket = Some(i);
                    break;
                }
                depth -= 1;
                i += 1;
            }
            _ => {
                let ch = text[i..].chars().next().unwrap();
                i += ch.len_utf8();
            }
        }
    }

    let close_bracket = close_bracket?;
    if bytes.get(close_bracket + 1) != Some(&b'(') {
        return None;
    }

    let mut paren_depth = 1usize;
    let mut j = close_bracket + 2;
    while j < bytes.len() {
        match bytes[j] {
            b'\\' => {
                if j + 1 < bytes.len() {
                    let next_ch = text[j + 1..].chars().next().unwrap();
                    j += 1 + next_ch.len_utf8();
                } else {
                    j += 1;
                }
            }
            b'(' => {
                paren_depth += 1;
                j += 1;
            }
            b')' => {
                paren_depth -= 1;
                if paren_depth == 0 {
                    return Some((start + 1, close_bracket, j + 1));
                }
                j += 1;
            }
            _ => {
                let ch = text[j..].chars().next().unwrap();
                j += ch.len_utf8();
            }
        }
    }
    None
}

fn has_http_scheme(s: &str) -> bool {
    let lower_prefix: String = s.chars().take(8).map(|c| c.to_ascii_lowercase()).collect();
    lower_prefix.starts_with("https://") || lower_prefix.starts_with("http://")
}

fn scan_bare_url_end(text: &str, start: usize) -> usize {
    let mut end = start;
    for (rel, ch) in text[start..].char_indices() {
        if ch.is_whitespace()
            || matches!(
                ch,
                ')' | ']'
                    | '>'
                    | '"'
                    | '\''
                    | '`'
                    | '，'
                    | '。'
                    | '！'
                    | '？'
                    | '；'
                    | '、'
                    | '（'
                    | '）'
                    | '【'
                    | '】'
                    | '《'
                    | '》'
                    | '「'
                    | '」'
            )
        {
            break;
        }
        end = start + rel + ch.len_utf8();
    }

    // Trim trailing sentence punctuation so `See https://a.com.` keeps the period.
    while end > start {
        let last = text[start..end].chars().next_back().unwrap();
        if matches!(last, '.' | ',' | ';' | ':' | '!' | '?') {
            end -= last.len_utf8();
        } else {
            break;
        }
    }
    end
}

fn is_path_start_boundary(text: &str, idx: usize, prev_char: Option<char>) -> bool {
    let prev = if idx == 0 {
        prev_char
    } else {
        text[..idx].chars().next_back()
    };
    let Some(prev) = prev else {
        return true;
    };
    prev.is_whitespace()
        || (!prev.is_ascii_alphanumeric() && !matches!(prev, '_' | '-' | '/' | '\\' | '.'))
}

fn is_valid_path_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric()
        || matches!(
            ch,
            '/' | '\\' | '.' | '_' | '-' | ':' | '@' | '~' | '+'
        )
}

/// Scans a file path starting at `start` with at least 2 path separators (`/` or `\`).
/// Returns `(path_end, basename)` when valid.
fn scan_long_file_path(text: &str, start: usize) -> Option<(usize, &str)> {
    let first = text[start..].chars().next()?;
    if !is_valid_path_char(first) || first == ':' {
        return None;
    }

    let mut end = start;
    for (rel, ch) in text[start..].char_indices() {
        if !is_valid_path_char(ch) {
            break;
        }
        end = start + rel + ch.len_utf8();
    }

    // Trim trailing sentence punctuation (`crates/a/b/c.rs.` -> `crates/a/b/c.rs`).
    while end > start {
        let last = text[start..end].chars().next_back().unwrap();
        if matches!(last, '.' | ':' | '-') {
            end -= last.len_utf8();
        } else {
            break;
        }
    }

    let candidate = &text[start..end];
    if has_http_scheme(candidate) || candidate.contains("://") {
        return None;
    }

    let sep_count = candidate
        .bytes()
        .filter(|&b| b == b'/' || b == b'\\')
        .count();
    if sep_count < 2 {
        return None;
    }

    let segments: Vec<&str> = candidate
        .split(['/', '\\'])
        .filter(|s| !s.is_empty())
        .collect();
    if segments.is_empty() {
        return None;
    }

    // Do not misclassify calendar dates like `2026/12/21` as file paths.
    if segments
        .iter()
        .all(|seg| seg.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }

    let basename = *segments.last()?;
    if basename == "." || basename == ".." {
        return None;
    }

    Some((end, basename))
}

fn is_emphasis_star(text: &str, idx: usize, run: usize, prev_char: Option<char>) -> bool {
    if run >= 2 {
        return true;
    }
    let prev = if idx == 0 {
        prev_char
    } else {
        text[..idx].chars().next_back()
    };
    let next = text[idx + run..].chars().next();
    // Standalone `2 * 3` surrounded by spaces on both sides is multiplication, not emphasis.
    !(prev.is_some_and(char::is_whitespace) && next.is_some_and(char::is_whitespace))
}

fn is_emphasis_underscore(text: &str, idx: usize, run: usize, prev_char: Option<char>) -> bool {
    let prev = if idx == 0 {
        prev_char
    } else {
        text[..idx].chars().next_back()
    };
    let next = text[idx + run..].chars().next();
    let prev_word = prev.is_some_and(|c| c.is_ascii_alphanumeric());
    let next_word = next.is_some_and(|c| c.is_ascii_alphanumeric());
    // CommonMark: intraword `_` (like `agent_host` or `spoken_until`) is literal, not emphasis.
    if prev_word && next_word {
        return false;
    }
    !(prev.is_some_and(char::is_whitespace) && next.is_some_and(char::is_whitespace))
}

fn is_potential_table_separator_prefix(line: &str) -> bool {
    line.chars()
        .all(|c| c.is_whitespace() || matches!(c, '|' | ':' | '-'))
}

fn should_hold_line_start_prefix(trimmed: &str) -> bool {
    if trimmed.is_empty() {
        return true;
    }

    // Hold potential fenced code block openings (`>= 3` leading backticks/tildes, or 1–2
    // standalone backticks/tildes that could still extend to a fence), without blocking
    // normal inline code such as `` `Cargo.toml` 已经配置完毕... ``.
    let lead_bt = count_consecutive(trimmed.as_bytes(), 0, b'`');
    if lead_bt >= 3 || ((1..=2).contains(&lead_bt) && trimmed.len() == lead_bt) {
        return true;
    }
    let lead_ti = count_consecutive(trimmed.as_bytes(), 0, b'~');
    if lead_ti >= 3 || ((1..=2).contains(&lead_ti) && trimmed.len() == lead_ti) {
        return true;
    }

    if trimmed.starts_with('#') || trimmed.contains('|') {
        return true;
    }

    // Unclosed unordered list / blockquote / horizontal rule / task checkbox prefixes.
    let no_trail_ws = trimmed.trim_end();
    if matches!(
        no_trail_ws,
        "-" | "*" | "+" | ">" | "--" | "**" | "__" | "---" | "***" | "___" | "- [" | "* [" | "+ ["
    ) {
        return true;
    }

    // Unclosed ordered list prefix (`1`, `1.`, `1)`, `12.`, `12)` without body text yet).
    let digit_len = no_trail_ws
        .bytes()
        .take_while(|b| b.is_ascii_digit())
        .count();
    if digit_len > 0 && digit_len <= 9 {
        let rest = &no_trail_ws[digit_len..];
        if matches!(rest, "." | ")") {
            return true;
        }
    }

    false
}

/// Scans `line` for an unclosed inline Markdown construct or trailing token that may still
/// be receiving characters in the next streaming delta.
fn find_incomplete_inline_start(line: &str, prev_char: Option<char>) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                if i + 1 >= bytes.len() {
                    return Some(i);
                }
                let next_ch = line[i + 1..].chars().next().unwrap();
                i += 1 + next_ch.len_utf8();
            }
            b'`' => {
                let ticks = count_consecutive(bytes, i, b'`');
                if let Some((_, _, after_close)) = find_closing_backticks(line, i + ticks, ticks) {
                    i = after_close;
                } else {
                    return Some(i);
                }
            }
            b'!' if i + 1 < bytes.len() && bytes[i + 1] == b'[' => {
                if let Some((_, _, after_link)) = parse_markdown_link(line, i + 1) {
                    i = after_link;
                } else {
                    return Some(i);
                }
            }
            b'[' => {
                if let Some((_, _, after_link)) = parse_markdown_link(line, i) {
                    i = after_link;
                } else {
                    return Some(i);
                }
            }
            _ => {
                // Hold trailing URL / path token until delimited by whitespace or CJK punctuation.
                if (bytes[i] == b'h' || bytes[i] == b'H') && has_http_scheme(&line[i..]) {
                    let url_end = scan_bare_url_end(line, i);
                    if url_end == line.len() {
                        return Some(i);
                    }
                    i = url_end;
                    continue;
                }
                if is_path_start_boundary(line, i, prev_char)
                    && let Some((path_end, _)) = scan_long_file_path(line, i)
                {
                    if path_end == line.len() {
                        return Some(i);
                    }
                    i = path_end;
                    continue;
                }
                let ch = line[i..].chars().next().unwrap();
                i += ch.len_utf8();
            }
        }
    }

    // Hold trailing partial emphasis / scheme start (`*`, `_`, `~`, `!`), partial `http(s)://`,
    // or a trailing path token containing `/` or `\` that may still be receiving characters.
    if line.ends_with(['*', '_', '~', '!']) {
        let trim_start = line.trim_end_matches(['*', '_', '~', '!']).len();
        return Some(trim_start);
    }

    if let Some(tail_start) = find_trailing_unterminated_token(line) {
        return Some(tail_start);
    }

    None
}

fn find_trailing_unterminated_token(line: &str) -> Option<usize> {
    let token_start = line
        .char_indices()
        .rev()
        .find(|&(_, ch)| {
            ch.is_whitespace()
                || matches!(
                    ch,
                    '，' | '。' | '！' | '？' | '；' | '、' | '（' | '）' | '(' | ')' | '[' | ']'
                )
        })
        .map(|(idx, ch)| idx + ch.len_utf8())
        .unwrap_or(0);
    let tail = &line[token_start..];
    if tail.is_empty() {
        return None;
    }

    let lower = tail.to_ascii_lowercase();
    if "https://".starts_with(&lower) && lower.len() >= 2 {
        return Some(token_start);
    }
    if tail.contains('/') || tail.contains('\\') {
        return Some(token_start);
    }
    None
}
