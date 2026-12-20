//! Native feeder, 30Hz coalescer, and telemetry helpers for `spikes/stream-bench`.
//!
//! Exposes `BenchRuntime` (`#[module]`) and `StreamFeeder` (`#[class]`) to TSX
//! via `nsh-core 0.10.0`.

mod generator;
mod memory;
mod parser;

use std::{
    io::Write,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use nsh_core::prelude::*;
// Reference pinned `nsh-dev = "=0.10.0"` so `cargo::unused_dependencies` stays clean
// while preventing `nsh 0.10.0`'s dev-host from resolving upstream `nsh-dev 0.10.1`.
use nsh_dev as _;

use crate::{
    generator::{StreamToken, compute_document_stats},
    memory::{MemorySample, sample_process_memory},
    parser::{IncrementalMarkdownParser, MarkdownBlock},
};

/// Native module entry point for `spikes/stream-bench`.
#[native_module("stream-bench-native")]
fn native(registry: &mut Registry) {
    registry.module::<BenchRuntime>().class::<StreamFeeder>();
}

/// Runtime environment and CLI configuration discovered from the OS process.
#[derive(Debug, Clone, PartialEq, JsObject)]
pub struct EnvBenchConfig {
    /// Whether `--auto-bench` or `FURIFURI_AUTO_BENCH=1` is active.
    pub auto_bench: bool,
    /// Selected benchmark mode: `"both"`, `"coalesced-30hz"`, or `"per-token"`.
    pub mode: String,
    /// Target Markdown line count (default 5000).
    pub target_lines: u32,
    /// Stream rate in tokens per second (default 200).
    pub tokens_per_sec: f64,
    /// Coalescing window in milliseconds for `coalesced-30hz` (default 33).
    pub coalesce_ms: u32,
    /// Safety wall-clock cap per mode in milliseconds (default 180000; 0 disables).
    pub max_wall_ms: u32,
    /// Optional path to write the structured JSON report.
    pub out_path: Option<String>,
    /// Operating system (`"macos"`, `"windows"`, `"linux"`, ...).
    pub os: String,
    /// CPU architecture (`"aarch64"`, `"x86_64"`, ...).
    pub arch: String,
    /// Raw process CLI arguments.
    pub raw_args: Vec<String>,
}

/// Summary of the deterministic synthetic Markdown document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, JsObject)]
pub struct GeneratorSummary {
    /// Exact line count produced.
    pub target_lines: u32,
    /// Total token chunks in the stream.
    pub total_tokens: u32,
    /// Total UTF-8 bytes in the stream.
    pub total_chars: u32,
    /// Number of H2/H3 heading blocks.
    pub heading_count: u32,
    /// Number of paragraph blocks.
    pub paragraph_count: u32,
    /// Number of list blocks.
    pub list_count: u32,
    /// Number of fenced code blocks.
    pub code_block_count: u32,
}

/// One unbatched token crossing Rust → QuickJS in `per-token` mode.
#[derive(Debug, Clone, PartialEq, JsObject)]
pub struct PerTokenEvent {
    /// Monotonic boundary call sequence number (1-based).
    pub seq: u32,
    /// Raw token text delta.
    pub token: String,
    /// Cumulative tokens delivered so far.
    pub total_tokens: u32,
    /// Total tokens in the full 5,000-line document.
    pub planned_tokens: u32,
    /// Cumulative lines completed so far.
    pub total_lines: u32,
    /// Target lines for the full document.
    pub target_lines: u32,
    /// Wall-clock milliseconds since stream start on the Rust side.
    pub rust_elapsed_ms: f64,
    /// `true` on the final delivery of the run.
    pub done: bool,
    /// `true` if terminated early by `max_wall_ms`.
    pub timed_out: bool,
}

/// One 33ms-coalesced patch batch crossing Rust → QuickJS in `coalesced-30hz` mode.
#[derive(Debug, Clone, PartialEq, JsObject)]
pub struct UiPatchBatch {
    /// Monotonic batch revision (1-based).
    pub revision: u32,
    /// Newly finalized immutable Markdown blocks to append once and freeze.
    pub finalized_blocks: Vec<MarkdownBlock>,
    /// Currently streaming active block (replaces only the active slot).
    pub active_block: Option<MarkdownBlock>,
    /// Number of tokens merged into this single boundary crossing.
    pub tokens_in_batch: u32,
    /// Cumulative tokens delivered so far.
    pub total_tokens: u32,
    /// Total tokens in the full document.
    pub planned_tokens: u32,
    /// Cumulative lines completed so far.
    pub total_lines: u32,
    /// Target lines for the full document.
    pub target_lines: u32,
    /// Wall-clock milliseconds since stream start on the Rust side.
    pub rust_elapsed_ms: f64,
    /// `true` on the final batch of the run.
    pub done: bool,
    /// `true` if terminated early by `max_wall_ms`.
    pub timed_out: bool,
}

/// Process environment, memory telemetry, and report output helpers.
#[module]
pub struct BenchRuntime;

#[module]
impl BenchRuntime {
    /// Reads benchmark configuration from environment variables and process args.
    pub fn env_config() -> EnvBenchConfig {
        let raw_args: Vec<String> = std::env::args().skip(1).collect();
        parse_bench_config(&raw_args)
    }

    /// Samples current and OS-peak process memory in bytes.
    pub fn memory_bytes() -> MemorySample {
        sample_process_memory()
    }

    /// Returns deterministic synthetic Markdown document stats for `target_lines`.
    pub fn preview_stats(target_lines: u32) -> GeneratorSummary {
        let (_tokens, stats) = compute_document_stats(target_lines as usize);
        GeneratorSummary {
            target_lines: stats.target_lines,
            total_tokens: stats.total_tokens,
            total_chars: stats.total_chars,
            heading_count: stats.heading_count,
            paragraph_count: stats.paragraph_count,
            list_count: stats.list_count,
            code_block_count: stats.code_block_count,
        }
    }

    /// Prints the structured JSON line to stdout (flushed) and optionally writes it to disk.
    pub fn emit_report(json_line: String, out_path: Option<String>) -> Result<bool, String> {
        let stdout = std::io::stdout();
        let mut handle = stdout.lock();
        let _ = writeln!(handle, "FURIFURI_STREAM_BENCH_JSON={json_line}");
        let _ = handle.flush();

        if let Some(path) = out_path.filter(|p| !p.trim().is_empty()) {
            let file_path = std::path::Path::new(&path);
            if let Some(parent) = file_path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("failed to create parent directory: {e}"))?;
            }
            std::fs::write(file_path, format!("{json_line}\n"))
                .map_err(|e| format!("failed to write report to {path}: {e}"))?;
        }

        Ok(true)
    }

    /// Returns the OS temporary directory path.
    pub fn temp_dir() -> String {
        std::env::temp_dir().to_string_lossy().into_owned()
    }

    /// Reads a previously emitted JSON report file from disk.
    pub fn read_report(path: String) -> Result<String, String> {
        std::fs::read_to_string(&path).map_err(|e| format!("failed to read {path}: {e}"))
    }

    /// Removes a report file if it exists.
    pub fn remove_report(path: String) -> bool {
        std::fs::remove_file(&path).is_ok()
    }
}

fn parse_bench_config(args: &[String]) -> EnvBenchConfig {
    let mut auto_bench = env_truthy("FURIFURI_AUTO_BENCH");
    let mut mode = std::env::var("FURIFURI_BENCH_MODE").unwrap_or_else(|_| "both".to_owned());
    let mut target_lines = env_u32("FURIFURI_BENCH_LINES").unwrap_or(5000);
    let mut tokens_per_sec = env_f64("FURIFURI_BENCH_RATE").unwrap_or(200.0);
    let mut coalesce_ms = env_u32("FURIFURI_BENCH_COALESCE_MS").unwrap_or(33);
    let mut max_wall_ms = env_u32("FURIFURI_BENCH_MAX_WALL_MS").unwrap_or(180_000);
    let mut out_path = std::env::var("FURIFURI_BENCH_OUT")
        .ok()
        .filter(|s| !s.trim().is_empty());

    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--auto-bench" {
            auto_bench = true;
        } else if let Some(val) = arg.strip_prefix("--mode=") {
            mode = val.to_owned();
        } else if arg == "--mode" && i + 1 < args.len() {
            i += 1;
            mode = args[i].clone();
        } else if let Some(val) = arg.strip_prefix("--lines=") {
            if let Ok(parsed) = val.parse::<u32>() {
                target_lines = parsed;
            }
        } else if arg == "--lines" && i + 1 < args.len() {
            i += 1;
            if let Ok(parsed) = args[i].parse::<u32>() {
                target_lines = parsed;
            }
        } else if let Some(val) = arg.strip_prefix("--rate=") {
            if let Ok(parsed) = val.parse::<f64>() {
                tokens_per_sec = parsed;
            }
        } else if arg == "--rate" && i + 1 < args.len() {
            i += 1;
            if let Ok(parsed) = args[i].parse::<f64>() {
                tokens_per_sec = parsed;
            }
        } else if let Some(val) = arg.strip_prefix("--coalesce-ms=") {
            if let Ok(parsed) = val.parse::<u32>() {
                coalesce_ms = parsed;
            }
        } else if arg == "--coalesce-ms" && i + 1 < args.len() {
            i += 1;
            if let Ok(parsed) = args[i].parse::<u32>() {
                coalesce_ms = parsed;
            }
        } else if let Some(val) = arg.strip_prefix("--max-wall-ms=") {
            if let Ok(parsed) = val.parse::<u32>() {
                max_wall_ms = parsed;
            }
        } else if arg == "--max-wall-ms" && i + 1 < args.len() {
            i += 1;
            if let Ok(parsed) = args[i].parse::<u32>() {
                max_wall_ms = parsed;
            }
        } else if let Some(val) = arg.strip_prefix("--out=") {
            if !val.trim().is_empty() {
                out_path = Some(val.to_owned());
            }
        } else if arg == "--out" && i + 1 < args.len() {
            i += 1;
            if !args[i].trim().is_empty() {
                out_path = Some(args[i].clone());
            }
        }
        i += 1;
    }

    EnvBenchConfig {
        auto_bench,
        mode,
        target_lines: target_lines.max(1),
        tokens_per_sec: tokens_per_sec.max(1.0),
        coalesce_ms: coalesce_ms.max(1),
        max_wall_ms,
        out_path,
        os: std::env::consts::OS.to_owned(),
        arch: std::env::consts::ARCH.to_owned(),
        raw_args: args.to_vec(),
    }
}

fn env_truthy(key: &str) -> bool {
    std::env::var(key)
        .ok()
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
}

fn env_u32(key: &str) -> Option<u32> {
    std::env::var(key).ok().and_then(|v| v.trim().parse().ok())
}

fn env_f64(key: &str) -> Option<f64> {
    std::env::var(key).ok().and_then(|v| v.trim().parse().ok())
}

/// Deterministic Rust stream feeder driving either `per-token` or `coalesced-30hz` delivery.
#[class]
pub struct StreamFeeder {
    mode: String,
    target_lines: u32,
    tokens_per_sec: f64,
    coalesce_ms: u32,
    max_wall_ms: u32,
    tokens: Arc<Vec<StreamToken>>,
    summary: GeneratorSummary,
}

#[class]
impl StreamFeeder {
    /// Creates a deterministic feeder for `mode` (`"per-token"` or `"coalesced-30hz"`).
    pub fn new(
        mode: String,
        target_lines: u32,
        tokens_per_sec: f64,
        coalesce_ms: u32,
        max_wall_ms: u32,
    ) -> Self {
        let clamped_lines = target_lines.max(1);
        let (tokens, stats) = compute_document_stats(clamped_lines as usize);
        Self {
            mode,
            target_lines: stats.target_lines,
            tokens_per_sec: tokens_per_sec.max(1.0),
            coalesce_ms: coalesce_ms.max(1),
            max_wall_ms,
            tokens: Arc::new(tokens),
            summary: GeneratorSummary {
                target_lines: stats.target_lines,
                total_tokens: stats.total_tokens,
                total_chars: stats.total_chars,
                heading_count: stats.heading_count,
                paragraph_count: stats.paragraph_count,
                list_count: stats.list_count,
                code_block_count: stats.code_block_count,
            },
        }
    }

    /// Document and token stream summary.
    #[getter]
    pub fn summary(&self) -> GeneratorSummary {
        self.summary
    }

    /// Starts streaming tokens in `per-token` mode (one boundary crossing per token).
    pub fn start_per_token(
        &self,
        #[args(event)] on_token: Callback<PerTokenEvent>,
        cx: CallCx<'_>,
    ) -> Stop {
        let cancelled = Arc::new(AtomicBool::new(false));
        let stop_flag = cancelled.clone();
        let tokens = self.tokens.clone();
        let target_lines = self.target_lines;
        let tokens_per_sec = self.tokens_per_sec;
        let max_wall_ms = self.max_wall_ms;

        cx.start(async move {
            let started = Instant::now();
            let planned = tokens.len() as u32;
            let mut total_lines = 0u32;

            for (idx, tok) in tokens.iter().enumerate() {
                if cancelled.load(Ordering::Relaxed) {
                    return;
                }

                let target_elapsed = Duration::from_secs_f64((idx as f64) / tokens_per_sec);
                let elapsed = started.elapsed();
                if let Some(wait) = target_elapsed.checked_sub(elapsed) {
                    if wait >= Duration::from_millis(1) {
                        timer(wait).await;
                    }
                } else if idx > 0 {
                    // Yield 1ms so QuickJS and the host commit the previous token
                    // instead of starving frames in a tight loop.
                    timer(Duration::from_millis(1)).await;
                }

                if cancelled.load(Ordering::Relaxed) {
                    return;
                }

                let now_ms = started.elapsed().as_secs_f64() * 1000.0;
                total_lines += tok.lines_completed;
                let seq = (idx + 1) as u32;
                let timed_out = max_wall_ms > 0 && now_ms >= max_wall_ms as f64;
                let done = seq == planned || timed_out;

                on_token.post(PerTokenEvent {
                    seq,
                    token: tok.text.clone(),
                    total_tokens: seq,
                    planned_tokens: planned,
                    total_lines,
                    target_lines,
                    rust_elapsed_ms: now_ms,
                    done,
                    timed_out,
                });

                if done {
                    return;
                }
            }
        });

        Stop::new(move || {
            stop_flag.store(true, Ordering::Relaxed);
        })
    }

    /// Starts streaming tokens in `coalesced-30hz` mode (merging tokens per `coalesce_ms` window).
    pub fn start_coalesced(
        &self,
        #[args(batch)] on_batch: Callback<UiPatchBatch>,
        cx: CallCx<'_>,
    ) -> Stop {
        let cancelled = Arc::new(AtomicBool::new(false));
        let stop_flag = cancelled.clone();
        let tokens = self.tokens.clone();
        let target_lines = self.target_lines;
        let tokens_per_sec = self.tokens_per_sec;
        let coalesce_ms = self.coalesce_ms;
        let max_wall_ms = self.max_wall_ms;

        cx.start(async move {
            let started = Instant::now();
            let planned = tokens.len();
            let window = Duration::from_millis(coalesce_ms as u64);
            let mut parser = IncrementalMarkdownParser::new();
            let mut cursor = 0usize;
            let mut total_lines = 0u32;
            let mut revision = 0u32;
            let mut tick_index = 1u64;

            while cursor < planned {
                if cancelled.load(Ordering::Relaxed) {
                    return;
                }

                let target_elapsed = window.saturating_mul(tick_index as u32);
                let elapsed = started.elapsed();
                if let Some(wait) = target_elapsed.checked_sub(elapsed) {
                    if wait >= Duration::from_millis(1) {
                        timer(wait).await;
                    }
                } else {
                    timer(Duration::from_millis(1)).await;
                }
                tick_index += 1;

                if cancelled.load(Ordering::Relaxed) {
                    return;
                }

                let now_elapsed = started.elapsed();
                let now_ms = now_elapsed.as_secs_f64() * 1000.0;
                let timed_out = max_wall_ms > 0 && now_ms >= max_wall_ms as f64;

                let due = if timed_out {
                    cursor
                } else {
                    let expected = (now_elapsed.as_secs_f64() * tokens_per_sec).floor() as usize;
                    expected.max(cursor + 1).min(planned)
                };

                let mut tokens_in_batch = 0u32;
                while cursor < due {
                    let tok = &tokens[cursor];
                    parser.push_delta(&tok.text);
                    total_lines += tok.lines_completed;
                    cursor += 1;
                    tokens_in_batch += 1;
                }

                let done = cursor >= planned || timed_out;
                if done {
                    parser.finish();
                }

                let (finalized_blocks, active_block) = parser.take_delta();
                revision += 1;

                on_batch.post(UiPatchBatch {
                    revision,
                    finalized_blocks,
                    active_block,
                    tokens_in_batch,
                    total_tokens: cursor as u32,
                    planned_tokens: planned as u32,
                    total_lines,
                    target_lines,
                    rust_elapsed_ms: now_ms,
                    done,
                    timed_out,
                });

                if done {
                    return;
                }
            }
        });

        Stop::new(move || {
            stop_flag.store(true, Ordering::Relaxed);
        })
    }

    /// Configured mode label.
    #[getter]
    pub fn mode(&self) -> String {
        self.mode.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cli_flags_for_auto_bench() {
        let args = vec![
            "--auto-bench".to_owned(),
            "--mode=coalesced-30hz".to_owned(),
            "--lines".to_owned(),
            "2500".to_owned(),
            "--rate=250".to_owned(),
            "--coalesce-ms=33".to_owned(),
            "--max-wall-ms=60000".to_owned(),
            "--out=/tmp/bench.json".to_owned(),
        ];
        let cfg = parse_bench_config(&args);
        assert!(cfg.auto_bench);
        assert_eq!(cfg.mode, "coalesced-30hz");
        assert_eq!(cfg.target_lines, 2500);
        assert_eq!(cfg.tokens_per_sec, 250.0);
        assert_eq!(cfg.coalesce_ms, 33);
        assert_eq!(cfg.max_wall_ms, 60_000);
        assert_eq!(cfg.out_path.as_deref(), Some("/tmp/bench.json"));
    }
}
