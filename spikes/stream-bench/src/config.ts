import { host } from "nsh";
import { Application } from "nsh/desktop";
import { BenchRuntime } from "stream-bench-native";
import type { BenchModeSelection, ResolvedBenchConfig } from "./types";

function normalizeMode(raw: string): BenchModeSelection {
  if (raw === "per-token" || raw === "coalesced-30hz" || raw === "both") {
    return raw;
  }
  return "both";
}

function applyCliArgs(base: ResolvedBenchConfig, args: readonly string[]): ResolvedBenchConfig {
  const next = { ...base };
  for (let i = 0; i < args.length; i++) {
    const arg = args[i];
    if (arg === "--auto-bench") {
      next.autoBench = true;
    } else if (arg.startsWith("--mode=")) {
      next.mode = normalizeMode(arg.slice("--mode=".length));
    } else if (arg === "--mode" && i + 1 < args.length) {
      i += 1;
      next.mode = normalizeMode(args[i]);
    } else if (arg.startsWith("--lines=")) {
      const n = Number(arg.slice("--lines=".length));
      if (Number.isFinite(n) && n >= 1) next.targetLines = Math.floor(n);
    } else if (arg === "--lines" && i + 1 < args.length) {
      i += 1;
      const n = Number(args[i]);
      if (Number.isFinite(n) && n >= 1) next.targetLines = Math.floor(n);
    } else if (arg.startsWith("--rate=")) {
      const n = Number(arg.slice("--rate=".length));
      if (Number.isFinite(n) && n >= 1) next.tokensPerSec = n;
    } else if (arg === "--rate" && i + 1 < args.length) {
      i += 1;
      const n = Number(args[i]);
      if (Number.isFinite(n) && n >= 1) next.tokensPerSec = n;
    } else if (arg.startsWith("--coalesce-ms=")) {
      const n = Number(arg.slice("--coalesce-ms=".length));
      if (Number.isFinite(n) && n >= 1) next.coalesceMs = Math.floor(n);
    } else if (arg === "--coalesce-ms" && i + 1 < args.length) {
      i += 1;
      const n = Number(args[i]);
      if (Number.isFinite(n) && n >= 1) next.coalesceMs = Math.floor(n);
    } else if (arg.startsWith("--max-wall-ms=")) {
      const n = Number(arg.slice("--max-wall-ms=".length));
      if (Number.isFinite(n) && n >= 0) next.maxWallMs = Math.floor(n);
    } else if (arg === "--max-wall-ms" && i + 1 < args.length) {
      i += 1;
      const n = Number(args[i]);
      if (Number.isFinite(n) && n >= 0) next.maxWallMs = Math.floor(n);
    } else if (arg.startsWith("--out=")) {
      const val = arg.slice("--out=".length).trim();
      if (val) next.outPath = val;
    } else if (arg === "--out" && i + 1 < args.length) {
      i += 1;
      const val = args[i].trim();
      if (val) next.outPath = val;
    }
  }
  return next;
}

/**
 * Resolves benchmark configuration from Rust OS environment / process args
 * merged with `Application.launch().args` (arguments passed after `--` to `nsh run`).
 */
export function resolveBenchConfig(
  overrides?: Partial<ResolvedBenchConfig>,
): ResolvedBenchConfig {
  const envCfg = BenchRuntime.envConfig();
  let resolved: ResolvedBenchConfig = {
    autoBench: envCfg.autoBench,
    mode: normalizeMode(envCfg.mode),
    targetLines: envCfg.targetLines,
    tokensPerSec: envCfg.tokensPerSec,
    coalesceMs: envCfg.coalesceMs,
    maxWallMs: envCfg.maxWallMs,
    outPath: envCfg.outPath ?? null,
    os: envCfg.os,
    arch: envCfg.arch,
  };

  const launchArgs = Application.launch().args;
  if (launchArgs.length > 0) {
    resolved = applyCliArgs(resolved, launchArgs);
  }

  const hostParams = host.params;
  if (typeof hostParams.autoBench === "boolean") {
    resolved.autoBench = hostParams.autoBench;
  }
  if (typeof hostParams.mode === "string") {
    resolved.mode = normalizeMode(hostParams.mode);
  }
  if (typeof hostParams.lines === "number" && hostParams.lines >= 1) {
    resolved.targetLines = Math.floor(hostParams.lines);
  }
  if (typeof hostParams.rate === "number" && hostParams.rate >= 1) {
    resolved.tokensPerSec = hostParams.rate;
  }
  if (typeof hostParams.coalesceMs === "number" && hostParams.coalesceMs >= 1) {
    resolved.coalesceMs = Math.floor(hostParams.coalesceMs);
  }
  if (typeof hostParams.maxWallMs === "number" && hostParams.maxWallMs >= 0) {
    resolved.maxWallMs = Math.floor(hostParams.maxWallMs);
  }
  if (typeof hostParams.outPath === "string" && hostParams.outPath.trim().length > 0) {
    resolved.outPath = hostParams.outPath.trim();
  }

  if (overrides) {
    resolved = {
      ...resolved,
      ...overrides,
    };
  }

  return resolved;
}
