import type { ReadonlyListSource } from "nsh";
import type { MarkdownBlock } from "stream-bench-native";

function isListLine(line: string): boolean {
  if (line.startsWith("- ")) return true;
  const dot = line.indexOf(". ");
  if (dot <= 0) return false;
  for (let i = 0; i < dot; i++) {
    const code = line.charCodeAt(i);
    if (code < 48 || code > 57) return false;
  }
  return true;
}

/**
 * Naive full-document Markdown parser used by `per-token` mode.
 *
 * Re-parses the entire accumulated raw Markdown string on every token update
 * so the benchmark quantifies the O(n^2) cost eliminated by incremental Rust
 * coalescing + frozen block rendering.
 */
export function parseFullMarkdownNaive(raw: string): MarkdownBlock[] {
  if (!raw) return [];
  const lines = raw.split("\n");
  const blocks: MarkdownBlock[] = [];
  let nextId = 1;
  let active: MarkdownBlock | null = null;

  const flush = () => {
    if (active) {
      blocks.push(active);
      active = null;
    }
  };

  for (let i = 0; i < lines.length; i++) {
    const line = lines[i];
    const lineNo = i + 1;

    if (active && active.kind === "code") {
      if (line.trimStart().startsWith("```")) {
        active.lineCount += 1;
        flush();
      } else {
        active.text = active.text.length > 0 ? `${active.text}\n${line}` : line;
        active.lineCount += 1;
      }
      continue;
    }

    if (line.trim().length === 0) {
      flush();
      continue;
    }

    if (line.startsWith("```")) {
      flush();
      active = {
        id: nextId++,
        kind: "code",
        language: line.slice(3).trim(),
        text: "",
        lineStart: lineNo,
        lineCount: 1,
        frozen: false,
      };
      continue;
    }

    if (line.startsWith("### ")) {
      flush();
      blocks.push({
        id: nextId++,
        kind: "h3",
        language: "",
        text: line.slice(4),
        lineStart: lineNo,
        lineCount: 1,
        frozen: false,
      });
      continue;
    }

    if (line.startsWith("## ")) {
      flush();
      blocks.push({
        id: nextId++,
        kind: "h2",
        language: "",
        text: line.slice(3),
        lineStart: lineNo,
        lineCount: 1,
        frozen: false,
      });
      continue;
    }

    if (isListLine(line)) {
      if (active && active.kind === "list") {
        active.text = `${active.text}\n${line}`;
        active.lineCount += 1;
      } else {
        flush();
        active = {
          id: nextId++,
          kind: "list",
          language: "",
          text: line,
          lineStart: lineNo,
          lineCount: 1,
          frozen: false,
        };
      }
      continue;
    }

    if (active && active.kind === "paragraph") {
      active.text = `${active.text}\n${line}`;
      active.lineCount += 1;
    } else {
      flush();
      active = {
        id: nextId++,
        kind: "paragraph",
        language: "",
        text: line,
        lineStart: lineNo,
        lineCount: 1,
        frozen: false,
      };
    }
  }

  flush();
  return blocks;
}

/**
 * Append-only immutable snapshot backing NSH's virtualized `<List>` in
 * `coalesced-30hz` mode. Reports exact O(1) append splices via `spliceFrom`
 * so previously finalized blocks are never diffed or re-rendered.
 */
export class FrozenBlockSource implements ReadonlyListSource<MarkdownBlock> {
  readonly length: number;
  private readonly items: readonly MarkdownBlock[];
  private readonly epoch: number;

  constructor(items: readonly MarkdownBlock[], length: number, epoch: number) {
    this.items = items;
    this.length = length;
    this.epoch = epoch;
  }

  at(index: number): MarkdownBlock {
    return this.items[index];
  }

  spliceFrom(
    previous: readonly MarkdownBlock[] | ReadonlyListSource<MarkdownBlock>,
  ): readonly [at: number, removed: number, inserted: number] | undefined {
    if (
      previous instanceof FrozenBlockSource &&
      previous.epoch === this.epoch &&
      this.length >= previous.length
    ) {
      return [previous.length, 0, this.length - previous.length];
    }
    return undefined;
  }
}
