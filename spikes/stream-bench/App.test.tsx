import { nativeModule } from "nsh";
import { expect, open, test } from "nsh/test";
import type { BenchRuntimeModule } from "stream-bench-native";
import { FrozenBlockSource, parseFullMarkdownNaive } from "./src/markdown";
import { percentile } from "./src/stats";
import type { FullBenchReport } from "./src/types";

function tryBenchRuntime(): BenchRuntimeModule | null {
  try {
    return nativeModule<{ BenchRuntime: BenchRuntimeModule }>("stream-bench-native").BenchRuntime;
  } catch {
    return null;
  }
}

function tempReportPath(runtime: BenchRuntimeModule, tag: string): string {
  const dir = runtime.tempDir();
  const sep = dir.endsWith("/") || dir.endsWith("\\") ? "" : "/";
  return `${dir}${sep}furifuri-stream-bench-test-${tag}-${Date.now()}-${Math.floor(Math.random() * 1e6)}.json`;
}

test("auto-bench runs both modes, emits structured JSON, reduces bridge calls, and quits cleanly", async () => {
  // Root `nsh test` scans subdirectories without loading `spikes/stream-bench/nsh.json`.
  // Skip spike-host integration when running outside `spikes/stream-bench/`.
  const runtime = tryBenchRuntime();
  if (!runtime) return;

  const outPath = tempReportPath(runtime, "auto");
  try {
    const app = await open("./App.tsx", {
      platform: "macos",
      width: 980,
      height: 740,
      host: {
        params: {
          autoBench: true,
          mode: "both",
          lines: 80,
          rate: 800,
          coalesceMs: 33,
          maxWallMs: 15000,
          outPath,
        },
      },
    });

    await app.waitUntil(() => app.quit() === true, { timeout: 15000 });

    const report = JSON.parse(runtime.readReport(outPath)) as FullBenchReport;
    expect(report.schemaVersion).toBe(1);
    expect(report.config.targetLines).toBe(80);
    expect(report.results.length).toBe(2);

    const coalesced = report.results.find((r) => r.mode === "coalesced-30hz");
    const perToken = report.results.find((r) => r.mode === "per-token");
    expect(coalesced).toBeDefined();
    expect(perToken).toBeDefined();

    expect(coalesced!.completedAllLines).toBe(true);
    expect(perToken!.completedAllLines).toBe(true);
    expect(coalesced!.deliveredLines).toBe(80);
    expect(perToken!.deliveredLines).toBe(80);
    expect(coalesced!.deliveredTokens).toBe(perToken!.deliveredTokens);
    expect(coalesced!.bridgeCalls).toBeLessThan(perToken!.bridgeCalls);
    expect(coalesced!.avgTokensPerBridgeCall).toBeGreaterThan(1);
    expect(perToken!.avgTokensPerBridgeCall).toBe(1);
    expect(coalesced!.memoryPeakBytes).toBeGreaterThan(0);
    expect(report.comparison!.bridgeCallReductionRatio).toBeGreaterThan(1);
  } finally {
    runtime.removeReport(outPath);
  }
});

test("interactive UI runs coalesced-30hz on button press without quitting", async () => {
  const runtime = tryBenchRuntime();
  if (!runtime) return;

  const outPath = tempReportPath(runtime, "interactive");
  try {
    const app = await open("./App.tsx", {
      platform: "windows",
      width: 980,
      height: 740,
      host: {
        params: {
          autoBench: false,
          lines: 45,
          rate: 1200,
          coalesceMs: 20,
          outPath,
        },
      },
    });

    expect(app.shows("id:bench-root")).toBe(true);
    expect(app.quit()).toBe(false);

    await app.press("id:btn-run-coalesced");
    await app.waitUntil(() => app.shows("id:bench-complete-marker"), { timeout: 10000 });

    expect(app.quit()).toBe(false);
    expect(app.shows("id:bench-summary")).toBe(true);

    const report = JSON.parse(runtime.readReport(outPath)) as FullBenchReport;
    expect(report.results.length).toBe(1);
    expect(report.results[0].mode).toBe("coalesced-30hz");
    expect(report.results[0].deliveredLines).toBe(45);
  } finally {
    runtime.removeReport(outPath);
  }
});

test("parseFullMarkdownNaive parses headings, paragraphs, lists, and code fences", () => {
  const sample = [
    "## Heading Two",
    "",
    "Paragraph line one.",
    "Paragraph line two.",
    "",
    "### Heading Three",
    "- bullet one",
    "1. ordered two",
    "",
    "```rust",
    "fn main() {}",
    "```",
  ].join("\n");

  const blocks = parseFullMarkdownNaive(sample);
  expect(blocks.map((b) => b.kind)).toEqual(["h2", "paragraph", "h3", "list", "code"]);
  expect(blocks[4].language).toBe("rust");
  expect(blocks[4].text).toBe("fn main() {}");
});

test("FrozenBlockSource reports O(1) append spliceFrom across matching epochs", () => {
  const backing = [
    { id: 1, kind: "h2", language: "", text: "A", lineStart: 1, lineCount: 1, frozen: true },
  ];
  const s1 = new FrozenBlockSource(backing, 1, 1);
  backing.push(
    { id: 2, kind: "paragraph", language: "", text: "B", lineStart: 2, lineCount: 1, frozen: true },
    { id: 3, kind: "code", language: "rs", text: "C", lineStart: 3, lineCount: 1, frozen: true },
  );
  const s2 = new FrozenBlockSource(backing, 3, 1);
  const sReset = new FrozenBlockSource([], 0, 2);

  expect(s2.spliceFrom(s1)).toEqual([1, 0, 2]);
  expect(sReset.spliceFrom(s2)).toBeUndefined();
});

test("percentile computes P50 and P95 accurately", () => {
  const samples = Array.from({ length: 100 }, (_, i) => i + 1);
  expect(percentile(samples, 50)).toBe(50);
  expect(percentile(samples, 95)).toBe(95);
  expect(percentile([], 95)).toBe(0);
});
