import type { PerfStats } from "nsh";
import { BenchRuntime } from "stream-bench-native";
import { average, percentile, round2 } from "./stats";
import type { BenchMode, ModeReport, NativePerfSummary } from "./types";

export { average, percentile };

export class ModeTelemetry {
  readonly mode: BenchMode;
  readonly targetLines: number;
  readonly plannedTokens: number;
  readonly configuredTokensPerSec: number;
  readonly coalesceWindowMs: number;

  private readonly wallStartMs: number;
  private readonly memoryStartBytes: number;
  private memoryPeakBytes: number;
  private memoryOsPeakBytes: number;
  private bridgeCalls = 0;
  private readonly handleDurationsMs: number[] = [];
  private readonly rafIntervalsMs: number[] = [];
  private readonly nativeSamples: PerfStats[] = [];
  private rafId: number | undefined;
  private lastRafMs: number | null = null;
  private memTimerId: number | undefined;
  private stopped = false;

  constructor(params: {
    mode: BenchMode;
    targetLines: number;
    plannedTokens: number;
    configuredTokensPerSec: number;
    coalesceWindowMs: number;
  }) {
    this.mode = params.mode;
    this.targetLines = params.targetLines;
    this.plannedTokens = params.plannedTokens;
    this.configuredTokensPerSec = params.configuredTokensPerSec;
    this.coalesceWindowMs = params.coalesceWindowMs;
    this.wallStartMs = performance.now();

    const initialMem = BenchRuntime.memoryBytes();
    this.memoryStartBytes = initialMem.currentBytes;
    this.memoryPeakBytes = initialMem.currentBytes;
    this.memoryOsPeakBytes = initialMem.osPeakBytes;

    this.startRafLoop();
    this.memTimerId = setInterval(() => this.sampleMemory(), 250);
  }

  private startRafLoop(): void {
    const tick = (ts: number) => {
      if (this.stopped) return;
      if (this.lastRafMs !== null) {
        const dt = ts - this.lastRafMs;
        if (dt >= 0 && dt < 60_000) {
          this.rafIntervalsMs.push(dt);
        }
      }
      this.lastRafMs = ts;
      this.rafId = requestAnimationFrame(tick);
    };
    this.rafId = requestAnimationFrame(tick);
  }

  sampleMemory(): void {
    const sample = BenchRuntime.memoryBytes();
    if (sample.currentBytes > this.memoryPeakBytes) {
      this.memoryPeakBytes = sample.currentBytes;
    }
    if (sample.osPeakBytes > this.memoryOsPeakBytes) {
      this.memoryOsPeakBytes = sample.osPeakBytes;
    }
  }

  recordNativePerf(stats: PerfStats | null): void {
    if (!stats || this.stopped) return;
    this.nativeSamples.push(stats);
    if (typeof stats.memory === "number" && stats.memory > this.memoryPeakBytes) {
      this.memoryPeakBytes = stats.memory;
    }
  }

  recordBridgeCall(handleDurationMs: number): void {
    this.bridgeCalls += 1;
    this.handleDurationsMs.push(handleDurationMs);
  }

  stop(): void {
    if (this.stopped) return;
    this.stopped = true;
    if (this.rafId !== undefined) {
      cancelAnimationFrame(this.rafId);
      this.rafId = undefined;
    }
    if (this.memTimerId !== undefined) {
      clearInterval(this.memTimerId);
      this.memTimerId = undefined;
    }
  }

  finish(finalState: {
    deliveredLines: number;
    deliveredTokens: number;
    finalizedBlockCount: number;
    rustElapsedMs: number;
    timedOut: boolean;
    fpsMonitorEnabled: boolean;
  }): ModeReport {
    this.stop();
    const endMem = BenchRuntime.memoryBytes();
    if (endMem.currentBytes > this.memoryPeakBytes) {
      this.memoryPeakBytes = endMem.currentBytes;
    }
    if (endMem.osPeakBytes > this.memoryOsPeakBytes) {
      this.memoryOsPeakBytes = endMem.osPeakBytes;
    }

    const wallMs = Math.max(0.01, performance.now() - this.wallStartMs);
    const nominalStreamMs = (this.plannedTokens / this.configuredTokensPerSec) * 1000;
    const effectiveTokensPerSec = finalState.deliveredTokens / (wallMs / 1000);

    let jsHandleTotalMs = 0;
    let jsHandleMaxMs = 0;
    for (let i = 0; i < this.handleDurationsMs.length; i++) {
      const d = this.handleDurationsMs[i];
      jsHandleTotalMs += d;
      if (d > jsHandleMaxMs) jsHandleMaxMs = d;
    }

    let rafFrameMaxMs = 0;
    let jankFramesOver33ms = 0;
    let jankFramesOver50ms = 0;
    for (let i = 0; i < this.rafIntervalsMs.length; i++) {
      const dt = this.rafIntervalsMs[i];
      if (dt > rafFrameMaxMs) rafFrameMaxMs = dt;
      if (dt > 33.4) jankFramesOver33ms += 1;
      if (dt > 50.0) jankFramesOver50ms += 1;
    }

    const rafAvgMs = average(this.rafIntervalsMs);
    const rafFpsAvg = rafAvgMs > 0 ? 1000 / rafAvgMs : 0;

    const nativePerf = summarizeNativePerf(this.nativeSamples, finalState.fpsMonitorEnabled);

    return {
      mode: this.mode,
      targetLines: this.targetLines,
      deliveredLines: finalState.deliveredLines,
      plannedTokens: this.plannedTokens,
      deliveredTokens: finalState.deliveredTokens,
      configuredTokensPerSec: this.configuredTokensPerSec,
      coalesceWindowMs: this.coalesceWindowMs,
      timedOut: finalState.timedOut,
      completedAllLines: !finalState.timedOut && finalState.deliveredLines >= this.targetLines,
      nominalStreamMs: round2(nominalStreamMs),
      wallMs: round2(wallMs),
      rustElapsedMs: round2(finalState.rustElapsedMs),
      effectiveTokensPerSec: round2(effectiveTokensPerSec),
      bridgeCalls: this.bridgeCalls,
      avgTokensPerBridgeCall:
        this.bridgeCalls > 0 ? round2(finalState.deliveredTokens / this.bridgeCalls) : 0,
      finalizedBlockCount: finalState.finalizedBlockCount,
      jsHandleTotalMs: round2(jsHandleTotalMs),
      jsHandleAvgMs: round2(average(this.handleDurationsMs)),
      jsHandleP50Ms: round2(percentile(this.handleDurationsMs, 50)),
      jsHandleP95Ms: round2(percentile(this.handleDurationsMs, 95)),
      jsHandleMaxMs: round2(jsHandleMaxMs),
      rafFrameCount: this.rafIntervalsMs.length,
      rafFpsAvg: round2(rafFpsAvg),
      rafFrameP50Ms: round2(percentile(this.rafIntervalsMs, 50)),
      rafFrameP95Ms: round2(percentile(this.rafIntervalsMs, 95)),
      rafFrameMaxMs: round2(rafFrameMaxMs),
      jankFramesOver33ms,
      jankFramesOver50ms,
      memoryStartBytes: this.memoryStartBytes,
      memoryPeakBytes: this.memoryPeakBytes,
      memoryEndBytes: endMem.currentBytes,
      memoryOsPeakBytes: this.memoryOsPeakBytes,
      nativePerf,
    };
  }
}

function summarizeNativePerf(samples: readonly PerfStats[], enabled: boolean): NativePerfSummary {
  if (samples.length === 0) {
    return {
      enabled,
      sampleCount: 0,
      fpsAvg: null,
      fpsMin: null,
      fpsMax: null,
      refreshRateHz: null,
      droppedAvg: null,
      droppedMax: null,
      memoryStartBytes: null,
      memoryPeakBytes: null,
      memoryEndBytes: null,
    };
  }

  const fpsVals = samples.map((s) => s.fps);
  const droppedVals = samples.map((s) => s.dropped);
  const memVals = samples.map((s) => s.memory).filter((m): m is number => typeof m === "number");
  const refresh = samples.find((s) => typeof s.refreshRate === "number")?.refreshRate ?? null;

  return {
    enabled,
    sampleCount: samples.length,
    fpsAvg: round2(average(fpsVals)),
    fpsMin: round2(Math.min(...fpsVals)),
    fpsMax: round2(Math.max(...fpsVals)),
    refreshRateHz: refresh !== null ? round2(refresh) : null,
    droppedAvg: round2(average(droppedVals)),
    droppedMax: round2(Math.max(...droppedVals)),
    memoryStartBytes: memVals.length > 0 ? memVals[0] : null,
    memoryPeakBytes: memVals.length > 0 ? Math.max(...memVals) : null,
    memoryEndBytes: memVals.length > 0 ? memVals[memVals.length - 1] : null,
  };
}
