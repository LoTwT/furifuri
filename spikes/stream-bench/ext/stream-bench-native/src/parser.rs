//! Incremental block-level Markdown parser for 30Hz coalesced patches.
//!
//! Mirrors Furifuri's `SessionProjection` design (`docs/architecture.md` §2.4):
//! finalized blocks are emitted once as immutable frozen entries, and only the
//! single currently-active block is updated on subsequent 33ms ticks.

use nsh_core::prelude::*;

/// One structured Markdown block crossing Rust → QuickJS.
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct MarkdownBlock {
    /// Monotonic immutable block identifier.
    pub id: u32,
    /// Block kind: `"h2"`, `"h3"`, `"paragraph"`, `"list"`, or `"code"`.
    pub kind: String,
    /// Code fence language when `kind == "code"`, else empty string.
    pub language: String,
    /// Block body text.
    pub text: String,
    /// 1-based start line in the generated Markdown stream.
    pub line_start: u32,
    /// Number of source lines covered by this block.
    pub line_count: u32,
    /// `true` once finalized (frozen); `false` while actively streaming.
    pub frozen: bool,
}

#[derive(Debug, Clone)]
struct ActiveBlock {
    id: u32,
    kind: &'static str,
    language: String,
    text: String,
    line_start: u32,
    line_count: u32,
}

/// Incremental line-and-block Markdown parser that emits newly finalized
/// frozen blocks separately from the single active streaming block.
#[derive(Debug, Default)]
pub struct IncrementalMarkdownParser {
    next_id: u32,
    current_line_no: u32,
    pending_line: String,
    active: Option<ActiveBlock>,
    newly_finalized: Vec<MarkdownBlock>,
    total_finalized: u32,
}

impl IncrementalMarkdownParser {
    pub fn new() -> Self {
        Self {
            next_id: 1,
            current_line_no: 1,
            pending_line: String::new(),
            active: None,
            newly_finalized: Vec::new(),
            total_finalized: 0,
        }
    }

    /// Feeds an arbitrary token delta into the incremental parser.
    pub fn push_delta(&mut self, delta: &str) {
        let mut rest = delta;
        while let Some(nl_pos) = rest.find('\n') {
            self.pending_line.push_str(&rest[..nl_pos]);
            let line = std::mem::take(&mut self.pending_line);
            self.consume_complete_line(&line);
            self.current_line_no += 1;
            rest = &rest[nl_pos + 1..];
        }
        if !rest.is_empty() {
            self.pending_line.push_str(rest);
        }
    }

    /// Flushes any trailing partial line and finalizes the active block at EOF.
    pub fn finish(&mut self) {
        if !self.pending_line.is_empty() {
            let line = std::mem::take(&mut self.pending_line);
            self.consume_complete_line(&line);
            self.current_line_no += 1;
        }
        self.finalize_active();
    }

    /// Drains newly finalized blocks and returns a snapshot of the active block.
    pub fn take_delta(&mut self) -> (Vec<MarkdownBlock>, Option<MarkdownBlock>) {
        let finalized = std::mem::take(&mut self.newly_finalized);
        let active = self.snapshot_active();
        (finalized, active)
    }

    /// Total finalized blocks emitted so far.
    #[cfg(test)]
    pub fn total_finalized(&self) -> u32 {
        self.total_finalized
    }

    fn consume_complete_line(&mut self, line: &str) {
        // Inside an open fenced code block: only a closing ``` ends it.
        if let Some(active) = self.active.as_mut()
            && active.kind == "code"
        {
            if line.trim_start().starts_with("```") {
                active.line_count += 1;
                self.finalize_active();
            } else {
                if !active.text.is_empty() {
                    active.text.push('\n');
                }
                active.text.push_str(line);
                active.line_count += 1;
            }
            return;
        }

        // Blank line closes paragraph or list blocks.
        if line.trim().is_empty() {
            self.finalize_active();
            return;
        }

        // Opening fenced code block.
        if let Some(lang) = line.strip_prefix("```") {
            self.finalize_active();
            let id = self.alloc_id();
            self.active = Some(ActiveBlock {
                id,
                kind: "code",
                language: lang.trim().to_owned(),
                text: String::new(),
                line_start: self.current_line_no,
                line_count: 1,
            });
            return;
        }

        // Headings finalize immediately as single-line blocks.
        if let Some(title) = line.strip_prefix("### ") {
            self.finalize_active();
            let id = self.alloc_id();
            self.emit_finalized(MarkdownBlock {
                id,
                kind: "h3".to_owned(),
                language: String::new(),
                text: title.to_owned(),
                line_start: self.current_line_no,
                line_count: 1,
                frozen: true,
            });
            return;
        }
        if let Some(title) = line.strip_prefix("## ") {
            self.finalize_active();
            let id = self.alloc_id();
            self.emit_finalized(MarkdownBlock {
                id,
                kind: "h2".to_owned(),
                language: String::new(),
                text: title.to_owned(),
                line_start: self.current_line_no,
                line_count: 1,
                frozen: true,
            });
            return;
        }

        // List items group contiguous bullet / ordered items into a list block.
        if is_list_line(line) {
            if let Some(active) = self.active.as_mut()
                && active.kind == "list"
            {
                active.text.push('\n');
                active.text.push_str(line);
                active.line_count += 1;
                return;
            }
            self.finalize_active();
            let id = self.alloc_id();
            self.active = Some(ActiveBlock {
                id,
                kind: "list",
                language: String::new(),
                text: line.to_owned(),
                line_start: self.current_line_no,
                line_count: 1,
            });
            return;
        }

        // Otherwise body paragraph line.
        if let Some(active) = self.active.as_mut()
            && active.kind == "paragraph"
        {
            active.text.push('\n');
            active.text.push_str(line);
            active.line_count += 1;
            return;
        }
        self.finalize_active();
        let id = self.alloc_id();
        self.active = Some(ActiveBlock {
            id,
            kind: "paragraph",
            language: String::new(),
            text: line.to_owned(),
            line_start: self.current_line_no,
            line_count: 1,
        });
    }

    fn snapshot_active(&self) -> Option<MarkdownBlock> {
        if let Some(active) = &self.active {
            let mut text = active.text.clone();
            let mut line_count = active.line_count;
            if !self.pending_line.is_empty() {
                if active.kind == "code" && self.pending_line.trim_start().starts_with("```") {
                    // Partial closing fence; avoid flashing raw backticks.
                } else {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&self.pending_line);
                    line_count += 1;
                }
            }
            return Some(MarkdownBlock {
                id: active.id,
                kind: active.kind.to_owned(),
                language: active.language.clone(),
                text,
                line_start: active.line_start,
                line_count,
                frozen: false,
            });
        }

        if self.pending_line.trim().is_empty() {
            return None;
        }

        let (kind, language, text) = if let Some(lang) = self.pending_line.strip_prefix("```") {
            ("code", lang.trim().to_owned(), String::new())
        } else if let Some(title) = self.pending_line.strip_prefix("### ") {
            ("h3", String::new(), title.to_owned())
        } else if let Some(title) = self.pending_line.strip_prefix("## ") {
            ("h2", String::new(), title.to_owned())
        } else if is_list_line(&self.pending_line) {
            ("list", String::new(), self.pending_line.clone())
        } else {
            ("paragraph", String::new(), self.pending_line.clone())
        };

        Some(MarkdownBlock {
            id: self.next_id,
            kind: kind.to_owned(),
            language,
            text,
            line_start: self.current_line_no,
            line_count: 1,
            frozen: false,
        })
    }

    fn finalize_active(&mut self) {
        if let Some(active) = self.active.take() {
            self.emit_finalized(MarkdownBlock {
                id: active.id,
                kind: active.kind.to_owned(),
                language: active.language,
                text: active.text,
                line_start: active.line_start,
                line_count: active.line_count,
                frozen: true,
            });
        }
    }

    fn emit_finalized(&mut self, block: MarkdownBlock) {
        self.total_finalized += 1;
        self.newly_finalized.push(block);
    }

    fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }
}

fn is_list_line(line: &str) -> bool {
    line.starts_with("- ")
        || line
            .split_once(". ")
            .is_some_and(|(num, _)| !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generator::compute_document_stats;

    #[test]
    fn incremental_parser_finalizes_all_blocks_from_5000_line_stream() {
        let (tokens, stats) = compute_document_stats(5000);
        let mut parser = IncrementalMarkdownParser::new();
        let mut collected = Vec::new();

        for (idx, tok) in tokens.iter().enumerate() {
            parser.push_delta(&tok.text);
            if idx % 7 == 0 {
                let (fin, _active) = parser.take_delta();
                collected.extend(fin);
            }
        }
        parser.finish();
        let (fin, active) = parser.take_delta();
        collected.extend(fin);

        assert!(active.is_none(), "no active block should remain after finish()");
        assert_eq!(collected.len() as u32, parser.total_finalized());

        let expected_blocks =
            stats.heading_count + stats.paragraph_count + stats.list_count + stats.code_block_count;
        assert_eq!(collected.len() as u32, expected_blocks);

        // Verify monotonic IDs and frozen flag on all finalized blocks.
        for (i, block) in collected.iter().enumerate() {
            assert!(block.frozen);
            assert_eq!(block.id, (i + 1) as u32);
        }

        let code_blocks = collected.iter().filter(|b| b.kind == "code").count() as u32;
        assert_eq!(code_blocks, stats.code_block_count);
    }
}
