import type { GeneratorSummary, MarkdownBlock } from "stream-bench-native";

export type BenchMode = "coalesced-30hz" | "per-token";
export type BenchModeSelection = BenchMode | "both";

export interface ResolvedBenchConfig {
  autoBench: boolean;
  mode: BenchModeSelection;
  targetLines: number;
  tokensPerSec: number;
  coalesceMs: number;
  maxWallMs: number;
  outPath: string | null;
  os: string;
  arch: string;
}

export type RenderBlock = MarkdownBlock;

export interface NativePerfSummary {
  enabled: boolean;
  sampleCount: number;
  fpsAvg: number | null;
  fpsMin: number | null;
  fpsMax: number | null;
  refreshRateHz: number | null;
  droppedAvg: number | null;
  droppedMax: number | null;
  memoryStartBytes: number | null;
  memoryPeakBytes: number | null;
  memoryEndBytes: number | null;
}

export interface ModeReport {
  mode: BenchMode;
  targetLines: number;
  deliveredLines: number;
  plannedTokens: number;
  deliveredTokens: number;
  configuredTokensPerSec: number;
  coalesceWindowMs: number;
  timedOut: boolean;
  completedAllLines: boolean;
  nominalStreamMs: number;
  wallMs: number;
  rustElapsedMs: number;
  effectiveTokensPerSec: number;
  bridgeCalls: number;
  avgTokensPerBridgeCall: number;
  finalizedBlockCount: number;
  jsHandleTotalMs: number;
  jsHandleAvgMs: number;
  jsHandleP50Ms: number;
  jsHandleP95Ms: number;
  jsHandleMaxMs: number;
  rafFrameCount: number;
  rafFpsAvg: number;
  rafFrameP50Ms: number;
  rafFrameP95Ms: number;
  rafFrameMaxMs: number;
  jankFramesOver33ms: number;
  jankFramesOver50ms: number;
  memoryStartBytes: number;
  memoryPeakBytes: number;
  memoryEndBytes: number;
  memoryOsPeakBytes: number;
  nativePerf: NativePerfSummary;
}

export interface FullBenchReport {
  schemaVersion: 1;
  timestampIso: string;
  platform: {
    os: string;
    arch: string;
    nshPlatform: string;
    nshOsVersion: string;
  };
  config: {
    modeSelection: BenchModeSelection;
    targetLines: number;
    tokensPerSec: number;
    coalesceMs: number;
    maxWallMs: number;
  };
  document: GeneratorSummary;
  results: ModeReport[];
  comparison?: {
    bridgeCallReductionRatio: number;
    jsHandleP95Speedup: number | null;
    wallSpeedup: number | null;
  };
}
