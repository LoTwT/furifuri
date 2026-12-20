# Furifuri M0-PR2 Stream Bench (`spikes/stream-bench`)

Isolated NSH `0.10.0` (`--template mixed`) spike app for benchmarking Rust → QuickJS
streaming throughput and 5,000-line streaming Markdown rendering on macOS (AppKit)
and Windows (Win32 / Direct2D).

This spike lives outside the root Cargo workspace and main application bundle.

## Commands

Run all commands from `spikes/stream-bench/`:

```sh
# 1. Type check Rust + TSX
nsh check

# 2. Run Rust unit tests + headless TSX integration tests
nsh test

# 3. Verify bundle & QuickJS bytecode build
nsh build

# 4. Interactive run
nsh run

# 5. Automated 5,000-line @ 200 tok/s benchmark (macOS / Windows)
FURIFURI_AUTO_BENCH=1 nsh run --fps -v

# Or pass flags explicitly (also works with --out to save JSON)
nsh run --fps -v -- --auto-bench --mode=both --lines=5000 --rate=200 --coalesce-ms=33 --out=bench-report.json
```

## Environment Variables & Flags

| Flag | Env Var | Default | Description |
|---|---|---|---|
| `--auto-bench` | `FURIFURI_AUTO_BENCH=1` | `false` | Start automatically, emit JSON report, then quit |
| `--mode=<m>` | `FURIFURI_BENCH_MODE` | `both` | `both`, `coalesced-30hz`, or `per-token` |
| `--lines=<n>` | `FURIFURI_BENCH_LINES` | `5000` | Deterministic synthetic Markdown line count |
| `--rate=<tps>` | `FURIFURI_BENCH_RATE` | `200` | Target streaming rate in tokens/second |
| `--coalesce-ms=<ms>` | `FURIFURI_BENCH_COALESCE_MS` | `33` | Coalescing window (ms) for `coalesced-30hz` |
| `--max-wall-ms=<ms>` | `FURIFURI_BENCH_MAX_WALL_MS` | `180000` | Per-mode wall-clock safety cap (0 disables) |
| `--out=<path>` | `FURIFURI_BENCH_OUT` | none | Write structured JSON report to disk |

## Troubleshooting (`nsh 0.10.0` dev-host drift)

Only on an un-upgraded `nsh 0.10.0` machine, if `nsh run` fails to compile its generated
dev-host (`nsh-testing 0.10.0` vs upstream `nsh-dev 0.10.1` `TestStep::PressButton`), either
upgrade `nsh` CLI to `0.10.1` (`nsh upgrade`) or pin the generated workspace lockfile on demand:

```sh
cargo update --manifest-path .nsh/rust/Cargo.toml -p nsh-dev --precise 0.10.0
```
