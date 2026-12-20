import { type Accessor, type JSX, Scroll, Text, View } from "nsh";
import type { JsBlockSnapshot } from "furifuri-native";

export type MarkdownSegment =
  | { type: "heading"; level: number; text: string }
  | { type: "code"; language: string; code: string }
  | { type: "quote"; text: string }
  | { type: "bullet"; text: string }
  | { type: "paragraph"; text: string };

export interface FrozenBlockEntry {
  key: string;
  turnId: string;
  blockId: string;
  content: string;
  lastSeq: number;
  segments: MarkdownSegment[];
  parseCount: number;
}

/** Composite block cache key preventing cross-turn collisions when `blockId` repeats. */
export function blockCacheKey(turnId: string, blockId: string): string {
  return `${turnId}:${blockId}`;
}

/**
 * Parses a block's markdown string into lightweight structural segments
 * (headings, fenced code blocks, blockquotes, bullet items, and paragraphs).
 */
export function parseMarkdownSegments(markdown: string): MarkdownSegment[] {
  const lines = markdown.replace(/\r\n/g, "\n").split("\n");
  const segments: MarkdownSegment[] = [];
  let inCodeFence = false;
  let codeLanguage = "";
  let codeLines: string[] = [];
  let paragraphLines: string[] = [];

  const flushParagraph = () => {
    if (paragraphLines.length === 0) return;
    segments.push({ type: "paragraph", text: paragraphLines.join("\n") });
    paragraphLines = [];
  };

  for (const line of lines) {
    const trimmed = line.trim();
    if (trimmed.startsWith("```")) {
      if (inCodeFence) {
        segments.push({
          type: "code",
          language: codeLanguage,
          code: codeLines.join("\n"),
        });
        inCodeFence = false;
        codeLanguage = "";
        codeLines = [];
      } else {
        flushParagraph();
        inCodeFence = true;
        codeLanguage = trimmed.slice(3).trim();
      }
      continue;
    }

    if (inCodeFence) {
      codeLines.push(line);
      continue;
    }

    if (trimmed.length === 0) {
      flushParagraph();
      continue;
    }

    const headingMatch = /^(#{1,3})\s+(.+)$/.exec(trimmed);
    if (headingMatch) {
      flushParagraph();
      segments.push({
        type: "heading",
        level: headingMatch[1].length,
        text: headingMatch[2],
      });
      continue;
    }

    if (trimmed.startsWith("> ")) {
      flushParagraph();
      segments.push({ type: "quote", text: trimmed.slice(2) });
      continue;
    }

    if (/^[-*]\s+/.test(trimmed)) {
      flushParagraph();
      segments.push({ type: "bullet", text: trimmed.replace(/^[-*]\s+/, "") });
      continue;
    }

    paragraphLines.push(line);
  }

  if (inCodeFence) {
    segments.push({
      type: "code",
      language: codeLanguage,
      code: codeLines.join("\n"),
    });
  }
  flushParagraph();

  return segments;
}

/**
 * Per-block freeze cache keyed by `${turnId}:${blockId}`: once a block is marked
 * `completed`, its parsed segments are frozen and never re-parsed while active blocks
 * stream deltas.
 */
export class FrozenBlockCache {
  private readonly frozen = new Map<string, FrozenBlockEntry>();

  getOrFreeze(block: JsBlockSnapshot): FrozenBlockEntry {
    const key = blockCacheKey(block.turnId, block.blockId);
    const existing = this.frozen.get(key);
    if (
      existing &&
      existing.content === block.content &&
      existing.lastSeq === block.lastSeq
    ) {
      return existing;
    }
    const entry: FrozenBlockEntry = {
      key,
      turnId: block.turnId,
      blockId: block.blockId,
      content: block.content,
      lastSeq: block.lastSeq,
      segments: parseMarkdownSegments(block.content),
      parseCount: (existing?.parseCount ?? 0) + 1,
    };
    if (block.completed) {
      this.frozen.set(key, entry);
    }
    return entry;
  }

  parseCountOf(turnId: string, blockId: string): number {
    return this.frozen.get(blockCacheKey(turnId, blockId))?.parseCount ?? 0;
  }

  frozenKeys(): string[] {
    return Array.from(this.frozen.keys());
  }

  clear(): void {
    this.frozen.clear();
  }
}

function renderSegments(segments: MarkdownSegment[], blockKind: string, rawContent: string) {
  if (blockKind === "code") {
    return (
      <View class="p-2.5 rounded-md bg-muted border border-border">
        <Text class="text-foreground text-xs font-mono">{rawContent}</Text>
      </View>
    );
  }

  if (blockKind === "reasoning") {
    return (
      <View class="p-2.5 rounded-md bg-muted/60 border border-border">
        <Text class="text-muted-foreground text-xs">{rawContent}</Text>
      </View>
    );
  }

  if (blockKind === "error_notice") {
    return (
      <View class="p-2.5 rounded-md bg-destructive/15 border border-destructive/40">
        <Text class="text-destructive text-xs">{rawContent}</Text>
      </View>
    );
  }

  if (segments.length === 0) {
    return <Text class="text-muted-foreground text-xs">…</Text>;
  }

  return (
    <View class="gap-1.5">
      {segments.map((seg) => {
        switch (seg.type) {
          case "heading":
            return (
              <Text
                class={
                  seg.level === 1
                    ? "text-foreground text-base font-semibold"
                    : "text-foreground text-sm font-semibold"
                }
              >
                {seg.text}
              </Text>
            );
          case "code":
            return (
              <View class="p-2.5 rounded-md bg-muted border border-border gap-1">
                {seg.language ? (
                  <Text class="text-muted-foreground text-[11px] font-mono">
                    {seg.language}
                  </Text>
                ) : null}
                <Text class="text-foreground text-xs font-mono">{seg.code}</Text>
              </View>
            );
          case "quote":
            return (
              <View class="pl-2.5 border-l-2 border-border">
                <Text class="text-muted-foreground text-xs">{seg.text}</Text>
              </View>
            );
          case "bullet":
            return <Text class="text-foreground text-sm">• {seg.text}</Text>;
          case "paragraph":
            return <Text class="text-foreground text-sm">{seg.text}</Text>;
        }
      })}
    </View>
  );
}

export interface FrozenMarkdownStreamProps {
  blocks: Accessor<JsBlockSnapshot[]>;
  cache?: FrozenBlockCache;
  testID?: string;
  emptyText?: string;
}

/**
 * Chronological block-level frozen streaming Markdown view:
 * - Renders all blocks in strict `props.blocks()` chronological order inside a single
 *   container so an unfinished earlier block never inverts order against later turns.
 * - Completed blocks are frozen in `FrozenBlockCache` (keyed by `${turnId}:${blockId}`)
 *   and reuse their parsed segments and rendered node across subsequent streaming deltas.
 */
export function FrozenMarkdownStream(props: FrozenMarkdownStreamProps) {
  const cache = props.cache ?? new FrozenBlockCache();
  const frozenNodeCache = new Map<
    string,
    { content: string; lastSeq: number; node: JSX.Element }
  >();

  const renderFrozenBlock = (block: JsBlockSnapshot): JSX.Element => {
    const key = blockCacheKey(block.turnId, block.blockId);
    const cached = frozenNodeCache.get(key);
    if (
      cached &&
      cached.content === block.content &&
      cached.lastSeq === block.lastSeq
    ) {
      return cached.node;
    }

    const entry = cache.getOrFreeze(block);
    const node = (
      <View
        testID={`frozen-block-${block.turnId}-${block.blockId}`}
        class="p-2.5 rounded-md bg-background border border-border/70 gap-1"
      >
        <View class="flex-row items-center justify-between">
          <Text class="text-muted-foreground text-[11px]">
            {block.kind} · frozen
          </Text>
          <Text class="text-muted-foreground text-[11px]">
            seq {block.lastSeq}
          </Text>
        </View>
        {renderSegments(entry.segments, block.kind, block.content)}
      </View>
    );
    frozenNodeCache.set(key, {
      content: block.content,
      lastSeq: block.lastSeq,
      node,
    });
    return node;
  };

  const renderActiveBlock = (block: JsBlockSnapshot): JSX.Element => {
    const segments = parseMarkdownSegments(block.content);
    return (
      <View
        testID={`active-block-${block.turnId}-${block.blockId}`}
        class="p-2.5 rounded-md bg-secondary/40 border border-primary/40 gap-1"
      >
        <View class="flex-row items-center justify-between">
          <Text class="text-primary text-[11px] font-medium">
            {block.kind} · streaming
          </Text>
          <Text class="text-muted-foreground text-[11px]">
            seq {block.lastSeq}
          </Text>
        </View>
        {renderSegments(segments, block.kind, block.content)}
      </View>
    );
  };

  return (
    <Scroll
      testID={props.testID ?? "frozen-markdown-stream"}
      class="flex-1 rounded-lg border border-border bg-card p-3"
    >
      <View testID="stream-blocks-container" class="gap-2.5">
        {() => {
          const allBlocks = props.blocks();
          if (allBlocks.length === 0) {
            return (
              <Text testID="stream-empty-state" class="text-muted-foreground text-xs">
                {props.emptyText ??
                  "No streaming blocks yet. Send a prompt or run the 30Hz stream probe."}
              </Text>
            );
          }

          // Prune cached nodes for evicted blocks (e.g. after maxBlocks trimming or reset).
          const liveKeys = new Set(
            allBlocks.map((b) => blockCacheKey(b.turnId, b.blockId)),
          );
          for (const key of frozenNodeCache.keys()) {
            if (!liveKeys.has(key)) {
              frozenNodeCache.delete(key);
            }
          }

          return allBlocks.map((block) =>
            block.completed ? renderFrozenBlock(block) : renderActiveBlock(block),
          );
        }}
      </View>
    </Scroll>
  );
}
