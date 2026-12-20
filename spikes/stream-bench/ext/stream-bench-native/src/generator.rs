//! Deterministic synthetic streaming Markdown generator for M0-PR2.
//!
//! Produces an exact target line count (default 5,000 lines) containing
//! headings, body paragraphs, bullet/numbered lists, and multiple fenced
//! code blocks (`rust`, `tsx`, `json`), then tokenizes those lines into a
//! deterministic stream suitable for 200 tok/s replay.

/// A single streamed token chunk from the synthetic generator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamToken {
    /// Raw UTF-8 text chunk (may end with `\n`).
    pub text: String,
    /// Number of line breaks (`\n`) terminated by this token (0 or 1).
    pub lines_completed: u32,
}

/// Summary statistics of a generated synthetic Markdown document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DocumentStats {
    pub target_lines: u32,
    pub total_tokens: u32,
    pub total_chars: u32,
    pub heading_count: u32,
    pub paragraph_count: u32,
    pub list_count: u32,
    pub code_block_count: u32,
}

/// Generates an exact `target_lines` vector of deterministic Markdown lines
/// (without trailing `\n` on each element).
pub fn generate_markdown_lines(target_lines: usize) -> Vec<String> {
    if target_lines == 0 {
        return Vec::new();
    }

    let mut lines = Vec::with_capacity(target_lines);
    let mut section: usize = 1;

    while lines.len() < target_lines {
        let block = build_section(section);
        for line in block {
            if lines.len() >= target_lines {
                break;
            }
            lines.push(line);
        }
        section += 1;
    }

    // Ensure no fenced code block is left unclosed at the exact cutoff line.
    let mut in_fence = false;
    for line in &lines {
        if line.starts_with("```") {
            in_fence = !in_fence;
        }
    }
    if in_fence && let Some(last) = lines.last_mut() {
        *last = "```".to_owned();
    }

    lines
}

fn build_section(section: usize) -> Vec<String> {
    let latency_ms = 14 + (section * 7) % 19;
    let batch_size = 5 + (section % 4);
    let rev = section * 31;

    vec![
        format!("## Section {section}: Streaming Projection & Coalescing Pass"),
        String::new(),
        format!(
            "Furifuri maintains an authoritative **SessionProjection** (`rev={rev}`) in Rust so UI windows can hydrate via `core.getSnapshot()` and then apply coalesced `UiPatchBatch` frames."
        ),
        format!(
            "During section {section}, incoming deltas arrive at *200 tok/s* and merge into ~{batch_size} tokens per 33ms window while keeping [docs/architecture.md](https://furifuri.dev/docs/arch#{section}) invariants intact."
        ),
        String::new(),
        format!("### {section}.1 Key Pipeline Guarantees"),
        format!("- Monotonic control sequence `seq={rev}` drops late deltas from cancelled turns."),
        format!("- Completed Markdown blocks are frozen once finalized to prevent O(n^2) re-layout."),
        format!("- Audio PCM remains on the Rust ring buffer; UI only receives 30Hz RMS meters."),
        format!("1. Buffer incoming token deltas for section {section} within the 33ms frame window."),
        format!("2. Finalize completed paragraphs, lists, and fenced code blocks incrementally."),
        format!("3. Post a single typed `UiPatchBatch` across QuickJS with target budget <= {latency_ms}ms."),
        String::new(),
        "```rust".to_owned(),
        format!("pub fn coalesce_section_{section}(tokens: &[&str], rev: u64) -> usize {{"),
        "    let mut merged_bytes = 0usize;".to_owned(),
        "    for token in tokens {".to_owned(),
        "        merged_bytes += token.len();".to_owned(),
        "    }".to_owned(),
        format!("    if rev == {rev} {{ merged_bytes + {batch_size} }} else {{ merged_bytes }}"),
        "}".to_owned(),
        "```".to_owned(),
        String::new(),
        format!(
            "When rendering long responses in the main panel, isolating the active streaming block avoids touching the previously committed rows in section {section}."
        ),
        String::new(),
        "```tsx".to_owned(),
        format!("export function SectionCard{section}(props: {{ text: string }}) {{"),
        "  return (".to_owned(),
        "    <View class=\"px-3 py-2 rounded-md bg-muted\">".to_owned(),
        "      <Text class=\"text-sm text-foreground\">{props.text}</Text>".to_owned(),
        "    </View>".to_owned(),
        "  );".to_owned(),
        "}".to_owned(),
        "```".to_owned(),
        String::new(),
        "```json".to_owned(),
        "{".to_owned(),
        format!("  \"section\": {section},"),
        format!("  \"revision\": {rev},"),
        format!("  \"windowMs\": 33,"),
        format!("  \"expectedTokensPerBatch\": {batch_size}"),
        "}".to_owned(),
        "```".to_owned(),
        String::new(),
    ]
}

/// Deterministically splits `lines` into realistic streaming tokens.
///
/// Rejoining `token.text` across all returned tokens equals `lines.join("\n") + "\n"`.
pub fn tokenize_markdown_lines(lines: &[String]) -> Vec<StreamToken> {
    let mut tokens = Vec::with_capacity(lines.len() * 2);

    for line in lines {
        if line.is_empty() || line.starts_with("```") || line.len() <= 28 {
            tokens.push(StreamToken {
                text: format!("{line}\n"),
                lines_completed: 1,
            });
            continue;
        }

        // Split longer lines into ~24-36 byte chunks on whitespace boundaries
        // so 5,000 lines produce ~8,500-9,500 realistic stream tokens (~45s @ 200 tok/s).
        let bytes = line.as_bytes();
        let mut start = 0usize;
        let len = bytes.len();

        while start < len {
            let remaining = len - start;
            if remaining <= 36 {
                tokens.push(StreamToken {
                    text: format!("{}\n", &line[start..len]),
                    lines_completed: 1,
                });
                break;
            }

            // Pick a clean UTF-8 boundary near 30 bytes, preferring space.
            let target = (start + 30).min(len);
            let split_at = find_split_point(line, start, target);
            tokens.push(StreamToken {
                text: line[start..split_at].to_owned(),
                lines_completed: 0,
            });
            start = split_at;
        }
    }

    tokens
}

fn find_split_point(line: &str, start: usize, target: usize) -> usize {
    let mut best_space = None;
    for (rel_idx, ch) in line[start..].char_indices() {
        let abs = start + rel_idx;
        let end = abs + ch.len_utf8();
        if end > target + 8 {
            break;
        }
        if ch.is_ascii_whitespace() && end > start + 14 {
            best_space = Some(end);
            if end >= target {
                break;
            }
        }
    }
    if let Some(pos) = best_space {
        return pos;
    }

    // Fallback to nearest valid UTF-8 boundary at or after `target`.
    let mut pos = target;
    while pos < line.len() && !line.is_char_boundary(pos) {
        pos += 1;
    }
    pos.max(start + 1)
}

/// Computes structural summary metrics for a generated synthetic document.
pub fn compute_document_stats(target_lines: usize) -> (Vec<StreamToken>, DocumentStats) {
    let lines = generate_markdown_lines(target_lines);
    let tokens = tokenize_markdown_lines(&lines);

    let mut heading_count = 0u32;
    let mut paragraph_count = 0u32;
    let mut list_count = 0u32;
    let mut code_block_count = 0u32;

    let mut in_code = false;
    let mut in_paragraph = false;
    let mut in_list = false;

    for line in &lines {
        if line.starts_with("```") {
            in_paragraph = false;
            in_list = false;
            if !in_code {
                code_block_count += 1;
                in_code = true;
            } else {
                in_code = false;
            }
            continue;
        }
        if in_code {
            continue;
        }
        if line.trim().is_empty() {
            in_paragraph = false;
            in_list = false;
            continue;
        }
        if line.starts_with("## ") || line.starts_with("### ") {
            heading_count += 1;
            in_paragraph = false;
            in_list = false;
            continue;
        }
        let is_list = line.starts_with("- ")
            || line
                .split_once(". ")
                .is_some_and(|(num, _)| !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()));
        if is_list {
            if !in_list {
                list_count += 1;
                in_list = true;
            }
            in_paragraph = false;
        } else {
            if !in_paragraph {
                paragraph_count += 1;
                in_paragraph = true;
            }
            in_list = false;
        }
    }

    let total_chars: u32 = tokens.iter().map(|t| t.text.len() as u32).sum();
    let stats = DocumentStats {
        target_lines: lines.len() as u32,
        total_tokens: tokens.len() as u32,
        total_chars,
        heading_count,
        paragraph_count,
        list_count,
        code_block_count,
    };

    (tokens, stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_exact_5000_lines_and_roundtrips_tokens() {
        let lines = generate_markdown_lines(5000);
        assert_eq!(lines.len(), 5000);

        let tokens = tokenize_markdown_lines(&lines);
        assert!(tokens.len() > 5000, "multi-token lines should exceed line count");

        let reconstructed: String = tokens.iter().map(|t| t.text.as_str()).collect();
        let expected = format!("{}\n", lines.join("\n"));
        assert_eq!(reconstructed, expected);

        let completed_lines: u32 = tokens.iter().map(|t| t.lines_completed).sum();
        assert_eq!(completed_lines, 5000);
    }

    #[test]
    fn includes_all_required_markdown_constructs_and_is_deterministic() {
        let (tokens_a, stats_a) = compute_document_stats(5000);
        let (tokens_b, stats_b) = compute_document_stats(5000);

        assert_eq!(stats_a, stats_b);
        assert_eq!(tokens_a, tokens_b);
        assert_eq!(stats_a.target_lines, 5000);
        assert!(stats_a.heading_count > 100);
        assert!(stats_a.paragraph_count > 100);
        assert!(stats_a.list_count > 50);
        assert!(stats_a.code_block_count > 150);
    }

    #[test]
    fn closes_open_fence_on_arbitrary_line_cutoffs() {
        for cutoff in [1, 15, 18, 22, 30, 39, 100] {
            let lines = generate_markdown_lines(cutoff);
            assert_eq!(lines.len(), cutoff);
            let fence_lines = lines.iter().filter(|l| l.starts_with("```")).count();
            assert_eq!(
                fence_lines % 2,
                0,
                "cutoff {cutoff} left an unclosed fenced code block"
            );
        }
    }
}
