import {
  batch,
  cleanup,
  effect,
  fpsEnabled,
  List,
  type ListRef,
  mount,
  perfStats,
  platform,
  Scroll,
  type ScrollRef,
  setFpsEnabled,
  setFpsMode,
  signal,
  Text,
  View,
} from "nsh";
import { Application, Window } from "nsh/desktop";
import {
  BenchRuntime,
  type MarkdownBlock,
  type PerTokenEvent,
  StreamFeeder,
  type UiPatchBatch,
} from "stream-bench-native";
import { BlockView } from "./src/BlockView";
import { resolveBenchConfig } from "./src/config";
import { FrozenBlockSource, parseFullMarkdownNaive } from "./src/markdown";
import { ModeTelemetry } from "./src/metrics";
import type {
  BenchMode,
  BenchModeSelection,
  FullBenchReport,
  ModeReport,
  ResolvedBenchConfig,
} from "./src/types";

export interface BenchAppProps {
  configOverrides?: Partial<ResolvedBenchConfig>;
  onReport?: (report: FullBenchReport) => void;
  disableAutoQuit?: boolean;
}

function formatMb(bytes: number | null): string {
  if (bytes === null || bytes <= 0) return "--";
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

function round2(n: number): number {
  return Math.round(n * 100) / 100;
}

export function StreamBenchApp(props: BenchAppProps = {}) {
  const cfg = resolveBenchConfig(props.configOverrides);
  const docSummary = BenchRuntime.previewStats(cfg.targetLines);

  const running = signal(false);
  const activeMode = signal<BenchMode>("coalesced-30hz");
  const statusText = signal(cfg.autoBench ? "Auto-bench queued..." : "Ready");
  const deliveredLines = signal(0);
  const deliveredTokens = signal(0);
  const bridgeCalls = signal(0);
  const completedReports = signal<ModeReport[]>([]);
  const lastReportJson = signal<string | null>(null);

  // `coalesced-30hz` state: append-only frozen list + isolated active block signal.
  let frozenEpoch = 1;
  let frozenBacking: MarkdownBlock[] = [];
  const frozenSource = signal<FrozenBlockSource>(new FrozenBlockSource(frozenBacking, 0, frozenEpoch));
  const activeBlock = signal<MarkdownBlock | null>(null);
  let listRef: ListRef | null = null;

  // `per-token` state: naive accumulated string re-parsed into all blocks per token.
  let naiveRawMarkdown = "";
  const naiveBlocks = signal<MarkdownBlock[]>([]);
  let scrollRef: ScrollRef | null = null;

  let activeStop: (() => void) | null = null;
  let activeTelemetry: ModeTelemetry | null = null;
  let activeFeeder: StreamFeeder | null = null;
  let disposed = false;

  // Enable NSH's native performance monitor (`nsh::fps` + `perfStats()`).
  setFpsEnabled(true);
  setFpsMode("collapsed");

  effect(() => {
    const stats = perfStats();
    if (stats && activeTelemetry) {
      activeTelemetry.recordNativePerf(stats);
    }
  });

  const resetViewport = () => {
    frozenEpoch += 1;
    frozenBacking = [];
    naiveRawMarkdown = "";
    batch(() => {
      frozenSource.set(new FrozenBlockSource(frozenBacking, 0, frozenEpoch));
      activeBlock.set(null);
      naiveBlocks.set([]);
      deliveredLines.set(0);
      deliveredTokens.set(0);
      bridgeCalls.set(0);
    });
  };

  const stopActiveRun = () => {
    if (activeStop) {
      activeStop();
      activeStop = null;
    }
    if (activeTelemetry) {
      activeTelemetry.stop();
      activeTelemetry = null;
    }
    if (activeFeeder) {
      activeFeeder.dispose();
      activeFeeder = null;
    }
  };

  const runSingleMode = (mode: BenchMode): Promise<ModeReport> => {
    return new Promise((resolve) => {
      stopActiveRun();
      resetViewport();

      const feeder = new StreamFeeder(
        mode,
        cfg.targetLines,
        cfg.tokensPerSec,
        cfg.coalesceMs,
        cfg.maxWallMs,
      );
      activeFeeder = feeder;
      const summary = feeder.summary;

      const telemetry = new ModeTelemetry({
        mode,
        targetLines: summary.targetLines,
        plannedTokens: summary.totalTokens,
        configuredTokensPerSec: cfg.tokensPerSec,
        coalesceWindowMs: mode === "coalesced-30hz" ? cfg.coalesceMs : 0,
      });
      activeTelemetry = telemetry;

      batch(() => {
        activeMode.set(mode);
        running.set(true);
        statusText.set(`Running ${mode} (${summary.targetLines} lines @ ${cfg.tokensPerSec} tok/s)`);
      });

      const finishRun = (finalState: {
        deliveredLines: number;
        deliveredTokens: number;
        finalizedBlockCount: number;
        rustElapsedMs: number;
        timedOut: boolean;
      }) => {
        const report = telemetry.finish({
          ...finalState,
          fpsMonitorEnabled: fpsEnabled(),
        });
        activeTelemetry = null;
        if (activeStop) {
          activeStop();
          activeStop = null;
        }
        if (activeFeeder) {
          activeFeeder.dispose();
          activeFeeder = null;
        }
        resolve(report);
      };

      if (mode === "coalesced-30hz") {
        activeStop = feeder.startCoalesced((patch: UiPatchBatch) => {
          if (disposed) return;
          const t0 = performance.now();

          batch(() => {
            if (patch.finalizedBlocks.length > 0) {
              for (let i = 0; i < patch.finalizedBlocks.length; i++) {
                frozenBacking.push(patch.finalizedBlocks[i]);
              }
              frozenSource.set(
                new FrozenBlockSource(frozenBacking, frozenBacking.length, frozenEpoch),
              );
            }
            activeBlock.set(patch.activeBlock ?? null);
            deliveredLines.set(patch.totalLines);
            deliveredTokens.set(patch.totalTokens);
            bridgeCalls.set(patch.revision);
          });

          if (patch.finalizedBlocks.length > 0 || patch.done) {
            listRef?.scrollToEnd({ animated: false });
          }

          telemetry.recordBridgeCall(performance.now() - t0);

          if (patch.done) {
            finishRun({
              deliveredLines: patch.totalLines,
              deliveredTokens: patch.totalTokens,
              finalizedBlockCount: frozenBacking.length,
              rustElapsedMs: patch.rustElapsedMs,
              timedOut: patch.timedOut,
            });
          }
        });
      } else {
        activeStop = feeder.startPerToken((ev: PerTokenEvent) => {
          if (disposed) return;
          const t0 = performance.now();

          naiveRawMarkdown += ev.token;
          const parsed = parseFullMarkdownNaive(naiveRawMarkdown);

          batch(() => {
            naiveBlocks.set(parsed);
            deliveredLines.set(ev.totalLines);
            deliveredTokens.set(ev.totalTokens);
            bridgeCalls.set(ev.seq);
          });

          scrollRef?.scrollToEnd({ animated: false });

          telemetry.recordBridgeCall(performance.now() - t0);

          if (ev.done) {
            finishRun({
              deliveredLines: ev.totalLines,
              deliveredTokens: ev.totalTokens,
              finalizedBlockCount: parsed.length,
              rustElapsedMs: ev.rustElapsedMs,
              timedOut: ev.timedOut,
            });
          }
        });
      }
    });
  };

  const runSuite = async (selection: BenchModeSelection, autoQuitAfter: boolean) => {
    if (running()) return;

    // Run `coalesced-30hz` first when running both so its memory baseline is not
    // inflated by `per-token`'s higher peak retention inside the same process.
    const sequence: BenchMode[] =
      selection === "both" ? ["coalesced-30hz", "per-token"] : [selection];

    const results: ModeReport[] = [];
    completedReports.set([]);
    lastReportJson.set(null);

    for (let i = 0; i < sequence.length; i++) {
      if (disposed) return;
      if (i > 0) {
        statusText.set(`Cooling down before ${sequence[i]}...`);
        resetViewport();
        await new Promise((r) => setTimeout(r, cfg.targetLines >= 1000 ? 600 : 20));
      }
      const modeResult = await runSingleMode(sequence[i]);
      results.push(modeResult);
      completedReports.set([...results]);
    }

    const coalesced = results.find((r) => r.mode === "coalesced-30hz");
    const perToken = results.find((r) => r.mode === "per-token");
    const comparison =
      coalesced && perToken && coalesced.bridgeCalls > 0
        ? {
            bridgeCallReductionRatio: round2(perToken.bridgeCalls / coalesced.bridgeCalls),
            jsHandleP95Speedup:
              coalesced.jsHandleP95Ms > 0
                ? round2(perToken.jsHandleP95Ms / coalesced.jsHandleP95Ms)
                : null,
            wallSpeedup:
              coalesced.wallMs > 0 ? round2(perToken.wallMs / coalesced.wallMs) : null,
          }
        : undefined;

    const fullReport: FullBenchReport = {
      schemaVersion: 1,
      timestampIso: new Date().toISOString(),
      platform: {
        os: cfg.os,
        arch: cfg.arch,
        nshPlatform: platform.name,
        nshOsVersion: platform.version,
      },
      config: {
        modeSelection: selection,
        targetLines: cfg.targetLines,
        tokensPerSec: cfg.tokensPerSec,
        coalesceMs: cfg.coalesceMs,
        maxWallMs: cfg.maxWallMs,
      },
      document: docSummary,
      results,
      comparison,
    };

    const jsonLine = JSON.stringify(fullReport);
    lastReportJson.set(jsonLine);
    statusText.set("Completed");
    running.set(false);

    BenchRuntime.emitReport(jsonLine, cfg.outPath);
    console.log(`FURIFURI_STREAM_BENCH_JSON=${jsonLine}`);
    props.onReport?.(fullReport);

    if (autoQuitAfter && !props.disableAutoQuit) {
      setTimeout(() => {
        if (!disposed) {
          Application.quit();
        }
      }, 150);
    }
  };

  if (cfg.autoBench) {
    const startDelay = cfg.targetLines >= 1000 ? 400 : 10;
    const timerId = setTimeout(() => {
      if (!disposed) {
        void runSuite(cfg.mode, true);
      }
    }, startDelay);
    cleanup(() => clearTimeout(timerId));
  }

  cleanup(() => {
    disposed = true;
    stopActiveRun();
  });

  return (
    <Window
      id="main"
      kind="normal"
      title="Furifuri Stream Bench (M0-PR2)"
      defaultSize={{ width: 980, height: 740 }}
    >
      <View testID="bench-root" class="flex-1 bg-background">
        {/* Header & controls */}
        <View class="px-4 py-3 border-b border-border gap-2">
          <View class="flex-row items-center justify-between gap-2">
            <View class="gap-0.5">
              <Text class="text-foreground font-semibold" style={{ fontSize: 16 }}>
                Furifuri M0-PR2 Stream Bench
              </Text>
              <Text testID="bench-status" class="text-muted-foreground" style={{ fontSize: 12 }}>
                {statusText()}
              </Text>
            </View>
            <View class="flex-row gap-2">
              <View
                testID="btn-run-coalesced"
                class="px-3 py-1.5 rounded-md bg-primary"
                onPress={() => void runSuite("coalesced-30hz", false)}
              >
                <Text class="text-primary-foreground font-medium" style={{ fontSize: 12 }}>
                  Coalesced 30Hz
                </Text>
              </View>
              <View
                testID="btn-run-per-token"
                class="px-3 py-1.5 rounded-md bg-secondary"
                onPress={() => void runSuite("per-token", false)}
              >
                <Text class="text-secondary-foreground font-medium" style={{ fontSize: 12 }}>
                  Per-Token
                </Text>
              </View>
              <View
                testID="btn-run-both"
                class="px-3 py-1.5 rounded-md bg-secondary"
                onPress={() => void runSuite("both", false)}
              >
                <Text class="text-secondary-foreground font-medium" style={{ fontSize: 12 }}>
                  Run Both
                </Text>
              </View>
              <View
                testID="btn-stop"
                class="px-3 py-1.5 rounded-md bg-destructive"
                onPress={() => {
                  stopActiveRun();
                  running.set(false);
                  statusText.set("Stopped");
                }}
              >
                <Text class="text-white font-medium" style={{ fontSize: 12 }}>
                  Stop
                </Text>
              </View>
            </View>
          </View>

          {/* Live Telemetry HUD */}
          <View class="flex-row flex-wrap gap-4">
            <Text testID="hud-mode" class="text-foreground" style={{ fontSize: 12 }}>
              {`Mode: ${activeMode()}`}
            </Text>
            <Text testID="hud-lines" class="text-foreground" style={{ fontSize: 12 }}>
              {`Lines: ${deliveredLines()} / ${cfg.targetLines}`}
            </Text>
            <Text testID="hud-tokens" class="text-foreground" style={{ fontSize: 12 }}>
              {`Tokens: ${deliveredTokens()} / ${docSummary.totalTokens}`}
            </Text>
            <Text testID="hud-bridge" class="text-foreground" style={{ fontSize: 12 }}>
              {`Bridge calls: ${bridgeCalls()}`}
            </Text>
            <Text testID="hud-fps" class="text-foreground" style={{ fontSize: 12 }}>
              {`nsh::fps: ${perfStats() ? `${perfStats()!.fps.toFixed(1)} fps (drop ${(perfStats()!.dropped * 100).toFixed(1)}%)` : "--"}`}
            </Text>
            <Text testID="hud-mem" class="text-foreground" style={{ fontSize: 12 }}>
              {`Mem: ${formatMb(perfStats()?.memory ?? BenchRuntime.memoryBytes().currentBytes)}`}
            </Text>
          </View>

          {/* Completed Summary Strip */}
          <If when={completedReports().length > 0}>
            <View testID="bench-summary" class="gap-1 pt-1">
              <Each of={completedReports()} key={(r) => r.mode}>
                {(rep) => (
                  <Text class="text-muted-foreground" style={{ fontSize: 11, fontFamily: "monospace" }}>
                    {`[${rep().mode}] lines=${rep().deliveredLines}/${rep().targetLines} wall=${rep().wallMs}ms calls=${rep().bridgeCalls} jsP50=${rep().jsHandleP50Ms}ms jsP95=${rep().jsHandleP95Ms}ms rafFps=${rep().rafFpsAvg} rafP95=${rep().rafFrameP95Ms}ms peakMem=${formatMb(rep().memoryPeakBytes)}${rep().timedOut ? " (TIMED_OUT)" : ""}`}
                  </Text>
                )}
              </Each>
            </View>
          </If>
        </View>

        {/* Streaming Markdown Viewport */}
        <View class="flex-1">
          <If when={activeMode() === "coalesced-30hz"}>
            <List
              testID="coalesced-list"
              class="flex-1"
              each={frozenSource()}
              keyExtractor={(b) => String(b.id)}
              estimatedItemSize={72}
              maintainVisibleContentPosition={{ autoscrollToBottomThreshold: 240 }}
              ref={(node) => {
                listRef = node;
              }}
              footer={() => (
                <If when={activeBlock()}>
                  {(blk) => (
                    <View testID="active-streaming-block" class="border-l-2 border-primary">
                      <BlockView block={blk} />
                    </View>
                  )}
                </If>
              )}
            >
              {(block) => <BlockView block={block} />}
            </List>
          </If>

          <If when={activeMode() === "per-token"}>
            <Scroll
              testID="naive-scroll"
              class="flex-1"
              ref={(node) => {
                scrollRef = node;
              }}
            >
              <View class="pb-8">
                <Each of={naiveBlocks()} key="index">
                  {(block) => <BlockView block={block} />}
                </Each>
              </View>
            </Scroll>
          </If>
        </View>

        <If when={lastReportJson() !== null}>
          <View testID="bench-complete-marker" style={{ height: 1 }} />
        </If>
      </View>
    </Window>
  );
}

mount(() => <StreamBenchApp />);
