// Ambient fallback for the repository root's `tsconfig.json` (`include: ["**/*.ts", "**/*.tsx"]`),
// which scans `spikes/stream-bench/` without loading `spikes/stream-bench/.nsh/types/`.
// Excluded by `spikes/stream-bench/tsconfig.json` so the spike itself type-checks directly
// against the Rust-generated `.nsh/types/stream-bench-native.d.ts`.

declare module "stream-bench-native" {
  export interface EnvBenchConfig {
    autoBench: boolean;
    mode: string;
    targetLines: number;
    tokensPerSec: number;
    coalesceMs: number;
    maxWallMs: number;
    outPath?: string | null;
    os: string;
    arch: string;
    rawArgs: string[];
  }

  export interface GeneratorSummary {
    targetLines: number;
    totalTokens: number;
    totalChars: number;
    headingCount: number;
    paragraphCount: number;
    listCount: number;
    codeBlockCount: number;
  }

  export interface MarkdownBlock {
    id: number;
    kind: string;
    language: string;
    text: string;
    lineStart: number;
    lineCount: number;
    frozen: boolean;
  }

  export interface MemorySample {
    currentBytes: number;
    osPeakBytes: number;
  }

  export interface PerTokenEvent {
    seq: number;
    token: string;
    totalTokens: number;
    plannedTokens: number;
    totalLines: number;
    targetLines: number;
    rustElapsedMs: number;
    done: boolean;
    timedOut: boolean;
  }

  export interface UiPatchBatch {
    revision: number;
    finalizedBlocks: MarkdownBlock[];
    activeBlock?: MarkdownBlock | null;
    tokensInBatch: number;
    totalTokens: number;
    plannedTokens: number;
    totalLines: number;
    targetLines: number;
    rustElapsedMs: number;
    done: boolean;
    timedOut: boolean;
  }

  export interface BenchRuntimeModule {
    envConfig(): EnvBenchConfig;
    memoryBytes(): MemorySample;
    previewStats(targetLines: number): GeneratorSummary;
    emitReport(jsonLine: string, outPath?: string | null): boolean;
    tempDir(): string;
    readReport(path: string): string;
    removeReport(path: string): boolean;
  }

  export const BenchRuntime: BenchRuntimeModule;

  export class StreamFeeder {
    constructor(
      mode: string,
      targetLines: number,
      tokensPerSec: number,
      coalesceMs: number,
      maxWallMs: number,
    );
    get summary(): GeneratorSummary;
    startPerToken(onToken: (event: PerTokenEvent) => void): () => void;
    startCoalesced(onBatch: (batch: UiPatchBatch) => void): () => void;
    get mode(): string;
    dispose(): void;
    [Symbol.dispose](): void;
  }
}
