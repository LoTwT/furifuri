import {
  type Accessor,
  computed,
  Image,
  type JSX,
  linkedSignal,
  List,
  type ReadonlyListSource,
  Text,
  View,
} from "nsh";
import { Link } from "nsh/base";
import type {
  JsApprovalDecisionInput,
  JsBlockMeta,
  JsBlockSnapshot,
} from "furifuri-native";
import { ApprovalCard } from "./ApprovalCard";
import { ReasoningBlock } from "./ReasoningBlock";
import { ToolCallCard } from "./ToolCallCard";

export type InlineMarkdownToken =
  | { type: "text"; text: string }
  | { type: "code"; code: string }
  | { type: "link"; label: string; href: string };

export type MarkdownSegment =
  | { type: "heading"; level: number; text: string }
  | { type: "code"; language: string; code: string }
  | { type: "quote"; text: string }
  | { type: "bullet"; text: string }
  | { type: "ordered"; index: number; text: string }
  | { type: "table"; headers: string[]; rows: string[][] }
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

export interface PartitionedBlocks {
  /** Index of the first non-completed block (equal to `blocks.length` when all are completed). */
  splitIdx: number;
  /** Contiguous finalized prefix `[0..splitIdx)` fed into virtualized `<List each={...}>`. */
  frozenPrefix: JsBlockSnapshot[];
  /** Chronological active tail `[splitIdx..end)` rendered inside `<List footer={...}>`. */
  activeTail: JsBlockSnapshot[];
}

/** Composite block cache key preventing cross-turn collisions when `blockId` repeats. */
export function blockCacheKey(turnId: string, blockId: string): string {
  return `${turnId}:${blockId}`;
}

/**
 * Splits blocks into a contiguous finalized prefix `[0..splitIdx)` and a
 * chronological active tail `[splitIdx..end)`. Preserves exact chronological order
 * even when multiple active blocks (e.g. reasoning + parallel tool calls + approval)
 * run concurrently in a single turn.
 */
export function partitionBlocks(
  blocks: readonly JsBlockSnapshot[],
): PartitionedBlocks {
  let splitIdx = 0;
  while (splitIdx < blocks.length && blocks[splitIdx].completed) {
    splitIdx += 1;
  }
  return {
    splitIdx,
    frozenPrefix: blocks.slice(0, splitIdx),
    activeTail: blocks.slice(splitIdx),
  };
}

function metaEquals(
  a?: JsBlockMeta | null,
  b?: JsBlockMeta | null,
): boolean {
  if (a === b) return true;
  if (!a || !b) return false;
  return (
    a.metaType === b.metaType &&
    a.callId === b.callId &&
    a.requestId === b.requestId &&
    a.toolName === b.toolName &&
    a.summary === b.summary &&
    a.argsJson === b.argsJson &&
    a.resultJson === b.resultJson &&
    a.status === b.status &&
    a.cancelPolicy === b.cancelPolicy &&
    a.isError === b.isError &&
    a.thoughtSignature === b.thoughtSignature &&
    a.reason === b.reason &&
    a.blobId === b.blobId &&
    a.mime === b.mime &&
    a.width === b.width &&
    a.height === b.height &&
    a.byteLen === b.byteLen &&
    a.caption === b.caption &&
    a.collapsed === b.collapsed &&
    a.durationMs === b.durationMs &&
    a.failureKind === b.failureKind &&
    a.retryAfterMs === b.retryAfterMs &&
    a.finishReason === b.finishReason &&
    a.retryable === b.retryable &&
    a.detail === b.detail
  );
}

function blockSnapshotEquals(a: JsBlockSnapshot, b: JsBlockSnapshot): boolean {
  if (a === b) return true;
  return (
    a.turnId === b.turnId &&
    a.blockId === b.blockId &&
    a.kind === b.kind &&
    a.role === b.role &&
    a.content === b.content &&
    a.completed === b.completed &&
    a.lastSeq === b.lastSeq &&
    metaEquals(a.meta, b.meta)
  );
}

/**
 * Immutable indexed source backing NSH's virtualized `<List>` for frozen blocks.
 *
 * Handles:
 * - O(1) tail appends via `spliceFrom` returning `[prevLen, 0, added]`
 * - Hard resets on conversation / `epoch` switch (`undefined` full replace, zero ghost items)
 * - Head eviction beyond `maxBlocks` (e.g. >2048 sliding window -> clean replace)
 * - In-place metadata updates on already-frozen blocks (e.g. Approval Pending -> Approved -> `[k, 1, 1]`)
 */
export class FrozenBlockSource implements ReadonlyListSource<JsBlockSnapshot> {
  readonly length: number;
  readonly epoch: number;
  private readonly items: readonly JsBlockSnapshot[];

  constructor(items: readonly JsBlockSnapshot[], epoch: number) {
    this.items = items;
    this.length = items.length;
    this.epoch = epoch;
  }

  at(index: number): JsBlockSnapshot {
    return this.items[index];
  }

  equalsPrefix(nextItems: readonly JsBlockSnapshot[]): boolean {
    if (this.length !== nextItems.length) return false;
    for (let i = 0; i < this.length; i += 1) {
      if (!blockSnapshotEquals(this.items[i], nextItems[i])) {
        return false;
      }
    }
    return true;
  }

  spliceFrom(
    previous: readonly JsBlockSnapshot[] | ReadonlyListSource<JsBlockSnapshot>,
  ): readonly [at: number, removed: number, inserted: number] | undefined {
    if (!(previous instanceof FrozenBlockSource)) {
      return undefined;
    }
    if (previous.epoch !== this.epoch) {
      return undefined;
    }
    if (previous.length === 0 || this.length === 0) {
      return undefined;
    }

    // Head key changed (e.g. >2048 block head eviction or session reset without epoch bump):
    // perform a clean full replacement so no ghost items or inverted order can linger.
    const prevHead = previous.items[0];
    const nextHead = this.items[0];
    if (
      blockCacheKey(prevHead.turnId, prevHead.blockId) !==
      blockCacheKey(nextHead.turnId, nextHead.blockId)
    ) {
      return undefined;
    }

    const minLen = Math.min(previous.length, this.length);
    let firstDiff = -1;
    for (let i = 0; i < minLen; i += 1) {
      if (!blockSnapshotEquals(previous.items[i], this.items[i])) {
        firstDiff = i;
        break;
      }
    }

    // Fast path: identical prefix, pure tail append or tail trim.
    if (firstDiff === -1) {
      if (this.length >= previous.length) {
        return [previous.length, 0, this.length - previous.length];
      }
      return [this.length, previous.length - this.length, 0];
    }

    // Narrow changed span from the tail so in-place meta updates (e.g. Approval resolved)
    // report the exact minimal `[k, 1, 1]` splice.
    let prevEnd = previous.length - 1;
    let nextEnd = this.length - 1;
    while (
      prevEnd > firstDiff &&
      nextEnd > firstDiff &&
      blockSnapshotEquals(previous.items[prevEnd], this.items[nextEnd])
    ) {
      prevEnd -= 1;
      nextEnd -= 1;
    }

    return [firstDiff, prevEnd - firstDiff + 1, nextEnd - firstDiff + 1];
  }
}

function isSafeLinkHref(href: string): boolean {
  const trimmed = href.trim();
  if (!trimmed) return false;
  if (/[\s\u0000-\u001f\u007f]/.test(trimmed)) return false;
  const lower = trimmed.toLowerCase();
  if (
    lower.startsWith("https://") ||
    lower.startsWith("http://") ||
    lower.startsWith("mailto:")
  ) {
    return true;
  }
  if (trimmed.startsWith("#")) {
    return true;
  }
  // Allow single-slash relative paths, rejecting protocol-relative `//...`.
  if (trimmed.startsWith("/") && !trimmed.startsWith("//")) {
    return true;
  }
  return trimmed.startsWith("./") || trimmed.startsWith("../");
}

/**
 * Tokenizes inline Markdown into plain text, `` `inline code` ``, and
 * `[label](url)` / bare `https://...` links without heavy regex backtracking.
 */
export function parseInlineMarkdown(text: string): InlineMarkdownToken[] {
  if (!text) return [];
  const tokens: InlineMarkdownToken[] = [];
  let plainBuffer = "";
  let i = 0;

  const flushPlain = () => {
    if (plainBuffer.length > 0) {
      tokens.push({ type: "text", text: plainBuffer });
      plainBuffer = "";
    }
  };

  while (i < text.length) {
    const ch = text[i];

    // Inline code: `code`
    if (ch === "`") {
      const end = text.indexOf("`", i + 1);
      if (end > i + 1) {
        flushPlain();
        tokens.push({ type: "code", code: text.slice(i + 1, end) });
        i = end + 1;
        continue;
      }
    }

    // Markdown link: [label](href)
    if (ch === "[") {
      const closeBracket = text.indexOf("]", i + 1);
      if (closeBracket > i + 1 && text[closeBracket + 1] === "(") {
        const closeParen = text.indexOf(")", closeBracket + 2);
        if (closeParen > closeBracket + 2) {
          const label = text.slice(i + 1, closeBracket);
          const href = text.slice(closeBracket + 2, closeParen).trim();
          if (isSafeLinkHref(href)) {
            flushPlain();
            tokens.push({ type: "link", label, href });
            i = closeParen + 1;
            continue;
          }
          // Rejected link syntax degrades as literal plain text without re-scanning inner href as bare URL.
          plainBuffer += text.slice(i, closeParen + 1);
          i = closeParen + 1;
          continue;
        }
      }
    }

    // Bare HTTP(S) URL
    if (
      (text.startsWith("https://", i) || text.startsWith("http://", i)) &&
      (i === 0 || /[\s(]/.test(text[i - 1]))
    ) {
      let end = i;
      while (end < text.length && !/[\s<>"\u0000-\u001f\u007f]/.test(text[end])) {
        end += 1;
      }
      let url = text.slice(i, end);
      while (url.length > 8 && /[.,;:!?)]$/.test(url)) {
        url = url.slice(0, -1);
        end -= 1;
      }
      if (isSafeLinkHref(url)) {
        flushPlain();
        tokens.push({ type: "link", label: url, href: url });
        i = end;
        continue;
      }
    }

    plainBuffer += ch;
    i += 1;
  }

  flushPlain();
  return tokens;
}

function splitTableRow(line: string): string[] {
  let trimmed = line.trim();
  if (trimmed.startsWith("|")) trimmed = trimmed.slice(1);
  if (trimmed.endsWith("|") && !trimmed.endsWith("\\|")) {
    trimmed = trimmed.slice(0, -1);
  }
  const cells: string[] = [];
  let current = "";
  for (let i = 0; i < trimmed.length; i += 1) {
    if (trimmed[i] === "\\" && trimmed[i + 1] === "|") {
      current += "|";
      i += 1;
    } else if (trimmed[i] === "|") {
      cells.push(current.trim());
      current = "";
    } else {
      current += trimmed[i];
    }
  }
  cells.push(current.trim());
  return cells;
}

function isTableSeparatorLine(line: string): boolean {
  const trimmed = line.trim();
  if (!trimmed.includes("|") && !trimmed.includes("-")) return false;
  if (!trimmed.includes("|")) return false;
  const cells = splitTableRow(trimmed);
  if (cells.length === 0) return false;
  return cells.every((cell) => /^:?-{3,}:?$/.test(cell));
}

/**
 * Parses a block's markdown string into lightweight structural segments
 * (headings, fenced code blocks, tables, blockquotes, unordered/ordered lists, and paragraphs).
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

  for (let idx = 0; idx < lines.length; idx += 1) {
    const line = lines[idx];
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

    // GFM pipe table: header row + separator row + 0..N body rows.
    if (
      trimmed.includes("|") &&
      idx + 1 < lines.length &&
      isTableSeparatorLine(lines[idx + 1])
    ) {
      const headers = splitTableRow(trimmed);
      const sepCells = splitTableRow(lines[idx + 1]);
      if (headers.length > 0 && headers.length === sepCells.length) {
        flushParagraph();
        const rows: string[][] = [];
        idx += 2;
        while (idx < lines.length) {
          const rowTrimmed = lines[idx].trim();
          if (rowTrimmed.length === 0 || !rowTrimmed.includes("|")) {
            idx -= 1;
            break;
          }
          const parsedRow = splitTableRow(rowTrimmed);
          while (parsedRow.length < headers.length) {
            parsedRow.push("");
          }
          rows.push(parsedRow.slice(0, headers.length));
          idx += 1;
        }
        segments.push({ type: "table", headers, rows });
        continue;
      }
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

    const orderedMatch = /^(\d+)\.\s+(.+)$/.exec(trimmed);
    if (orderedMatch) {
      flushParagraph();
      segments.push({
        type: "ordered",
        index: Number(orderedMatch[1]),
        text: orderedMatch[2],
      });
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

function renderInlineText(
  text: string,
  textClass: string,
  onOpenLink?: (href: string) => void,
  prefix?: string,
): JSX.Element {
  const tokens = parseInlineMarkdown(text);
  if (
    tokens.length === 0 ||
    (tokens.length === 1 && tokens[0].type === "text")
  ) {
    return (
      <Text class={textClass}>
        {prefix ? `${prefix}${text}` : text}
      </Text>
    );
  }

  return (
    <Text class={textClass}>
      {prefix ? prefix : null}
      {tokens.map((tok) => {
        if (tok.type === "text") {
          return tok.text;
        }
        if (tok.type === "code") {
          return (
            <Text class="font-mono text-xs bg-muted px-1 rounded text-foreground">
              {tok.code}
            </Text>
          );
        }
        return (
          <Link
            href={tok.href}
            openWith={onOpenLink ? "app" : "system"}
            onOpen={({ href }) => onOpenLink?.(href)}
            class="text-primary underline"
          >
            <Text class="text-primary underline">{tok.label}</Text>
          </Link>
        );
      })}
    </Text>
  );
}

function renderMarkdownSegments(
  segments: MarkdownSegment[],
  onOpenLink?: (href: string) => void,
): JSX.Element {
  if (segments.length === 0) {
    return <Text class="text-muted-foreground text-xs">…</Text>;
  }

  return (
    <View class="gap-1.5">
      {segments.map((seg) => {
        switch (seg.type) {
          case "heading":
            return renderInlineText(
              seg.text,
              seg.level === 1
                ? "text-foreground text-base font-semibold"
                : "text-foreground text-sm font-semibold",
              onOpenLink,
            );
          case "code":
            // Monochrome monospace code rendering (M0-PR2 perf invariant: no heavy per-frame highlighting).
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
                {renderInlineText(seg.text, "text-muted-foreground text-xs", onOpenLink)}
              </View>
            );
          case "bullet":
            return renderInlineText(seg.text, "text-foreground text-sm", onOpenLink, "• ");
          case "ordered":
            return renderInlineText(
              seg.text,
              "text-foreground text-sm",
              onOpenLink,
              `${seg.index}. `,
            );
          case "table":
            return (
              <View class="rounded-md border border-border overflow-hidden">
                <View class="flex-row bg-muted/70 border-b border-border">
                  {seg.headers.map((header) => (
                    <View class="flex-1 px-2 py-1.5 border-r border-border/60">
                      {renderInlineText(
                        header,
                        "text-foreground text-xs font-semibold",
                        onOpenLink,
                      )}
                    </View>
                  ))}
                </View>
                {seg.rows.map((row) => (
                  <View class="flex-row border-b border-border/50">
                    {row.map((cell) => (
                      <View class="flex-1 px-2 py-1.5 border-r border-border/40">
                        {renderInlineText(
                          cell,
                          "text-foreground text-xs",
                          onOpenLink,
                        )}
                      </View>
                    ))}
                  </View>
                ))}
              </View>
            );
          case "paragraph":
            return renderInlineText(seg.text, "text-foreground text-sm", onOpenLink);
        }
      })}
    </View>
  );
}

export interface ResolvedImageSource {
  url: string;
  fromTrustedResolver: boolean;
}

const ALLOWED_BLOB_IMAGE_EXTENSIONS = new Set([
  ".png",
  ".jpg",
  ".jpeg",
  ".webp",
  ".gif",
  ".bmp",
  ".avif",
  ".heic",
  ".heif",
  ".svg",
]);

/**
 * Defense-in-depth validation for authoritative `resolveImageUrl` `file://` URLs:
 * 1. Raw URL must use `file://` (empty or `localhost` authority) and contain no raw
 *    whitespace, control characters, query, or fragment.
 * 2. Percent-decoding (`decodeURIComponent`) must succeed and yield no control characters
 *    or `..` traversal segments across either `/` or `\` separators.
 * 3. Decoded path must end with `/blobs/<meta.blobId>` (optionally with an allowed image
 *    extension, case-insensitive filename match) for a non-empty valid `meta.blobId`.
 */
export function isTrustedBlobFileImageUrl(
  url: string,
  blobId: string | null | undefined,
): boolean {
  const normalizedBlobId = blobId?.trim() ?? "";
  if (!normalizedBlobId || !/^[A-Za-z0-9_-]+$/.test(normalizedBlobId)) {
    return false;
  }
  if (!url || /[\s\u0000-\u001f\u007f?#]/.test(url)) {
    return false;
  }
  if (!url.toLowerCase().startsWith("file://")) {
    return false;
  }

  const rest = url.slice(7);
  let rawPath: string;
  if (rest.startsWith("/")) {
    rawPath = rest;
  } else {
    const slashIdx = rest.indexOf("/");
    if (slashIdx <= 0) return false;
    const authority = rest.slice(0, slashIdx);
    if (authority.toLowerCase() !== "localhost") {
      return false;
    }
    rawPath = rest.slice(slashIdx);
  }

  let decodedPath: string;
  try {
    decodedPath = decodeURIComponent(rawPath);
  } catch {
    return false;
  }

  if (/[\u0000-\u001f\u007f]/.test(decodedPath)) {
    return false;
  }

  const segments = decodedPath.split(/[\\/]/);
  if (segments.some((seg) => seg === "..")) {
    return false;
  }

  const nonEmpty = segments.filter((seg) => seg.length > 0);
  if (nonEmpty.length < 2) {
    return false;
  }
  const parentDir = nonEmpty[nonEmpty.length - 2];
  const fileName = nonEmpty[nonEmpty.length - 1];
  if (parentDir.toLowerCase() !== "blobs") {
    return false;
  }

  const lowerName = fileName.toLowerCase();
  const lowerBlobId = normalizedBlobId.toLowerCase();
  if (lowerName === lowerBlobId) {
    return true;
  }
  if (lowerName.startsWith(`${lowerBlobId}.`)) {
    const ext = lowerName.slice(lowerBlobId.length);
    return ALLOWED_BLOB_IMAGE_EXTENSIONS.has(ext);
  }
  return false;
}

export function extractImageSource(
  block: JsBlockSnapshot,
  resolveImageUrl?: (block: JsBlockSnapshot) => string | null | undefined,
): ResolvedImageSource | null {
  const custom = resolveImageUrl?.(block);
  if (typeof custom === "string" && custom.trim().length > 0) {
    // Preserve raw string for whitespace/control checks while ignoring empty responses.
    return { url: custom, fromTrustedResolver: true };
  }
  const trimmed = block.content.trim();
  if (
    trimmed.startsWith("file://") ||
    trimmed.startsWith("blob:") ||
    trimmed.startsWith("asset:") ||
    trimmed.startsWith("https://") ||
    trimmed.startsWith("http://")
  ) {
    return { url: trimmed, fromTrustedResolver: false };
  }
  return null;
}

export function canRenderNativeImageSource(
  source: ResolvedImageSource | null,
  blobId: string | null | undefined,
): boolean {
  if (!source) return false;
  const lower = source.url.toLowerCase();
  if (
    lower.startsWith("blob:") ||
    lower.startsWith("asset:") ||
    lower.startsWith("https://") ||
    lower.startsWith("http://")
  ) {
    return !/[\s\u0000-\u001f\u007f]/.test(source.url);
  }
  if (lower.startsWith("file://")) {
    // Trust boundary: ONLY authoritative `resolveImageUrl` callbacks (e.g. `UiBridge.getBlobMeta`)
    // passing deep `/blobs/<blobId>` validation may render a native `<Image>` from `file://`.
    // `block.content` fallback `file://` URLs are always rejected and degrade to a metadata card.
    return (
      source.fromTrustedResolver &&
      isTrustedBlobFileImageUrl(source.url, blobId)
    );
  }
  return false;
}

function renderImageBlock(
  block: JsBlockSnapshot,
  resolveImageUrl?: (block: JsBlockSnapshot) => string | null | undefined,
): JSX.Element {
  const meta = block.meta;
  const source = extractImageSource(block, resolveImageUrl);
  const src = source?.url ?? null;
  const canRenderNativeImage = canRenderNativeImageSource(source, meta?.blobId);
  const dims =
    meta?.width && meta?.height ? `${meta.width}×${meta.height}` : null;
  const details = [meta?.mime, dims, meta?.blobId ? `blob:${meta.blobId.slice(0, 8)}` : null]
    .filter(Boolean)
    .join(" · ");

  return (
    <View
      testID={`image-block-${block.turnId}-${block.blockId}`}
      class="gap-1.5"
    >
      {canRenderNativeImage && src ? (
        <Image
          testID={`image-block-preview-${block.turnId}-${block.blockId}`}
          src={src}
          class="w-48 h-32 rounded-md bg-muted border border-border object-cover"
        />
      ) : (
        <View
          testID={`image-block-placeholder-${block.turnId}-${block.blockId}`}
          class="px-2.5 py-2 rounded-md bg-muted/80 border border-border/80 flex-row items-center gap-2"
        >
          <Text class="text-foreground text-xs font-medium">Image</Text>
          {dims ? (
            <Text class="text-muted-foreground text-[11px] font-mono">{dims}</Text>
          ) : null}
        </View>
      )}
      {meta?.caption ? (
        <Text class="text-foreground text-xs">{meta.caption}</Text>
      ) : null}
      {src ? (
        <Text
          testID={`image-block-src-${block.turnId}-${block.blockId}`}
          class="text-muted-foreground text-[11px] font-mono"
        >
          {src}
        </Text>
      ) : null}
      {details ? (
        <Text class="text-muted-foreground text-[11px]">{details}</Text>
      ) : null}
    </View>
  );
}

function renderErrorCard(block: JsBlockSnapshot): JSX.Element {
  const meta = block.meta;
  return (
    <View
      testID={`error-card-${block.turnId}-${block.blockId}`}
      class="p-2.5 rounded-md bg-destructive/15 border border-destructive/40 gap-1"
    >
      <View class="flex-row items-center justify-between gap-2">
        <Text class="text-destructive text-xs font-semibold">
          {meta?.failureKind ? `Error · ${meta.failureKind}` : "Error"}
        </Text>
        {meta?.retryable ? (
          <Text class="text-destructive text-[10px] font-medium">
            {meta.retryAfterMs
              ? `Retryable (${meta.retryAfterMs}ms)`
              : "Retryable"}
          </Text>
        ) : null}
      </View>
      <Text class="text-destructive text-xs">
        {block.content || meta?.detail || "An error occurred."}
      </Text>
      {meta?.detail && meta.detail !== block.content ? (
        <Text class="text-destructive/80 text-[11px] font-mono">
          {meta.detail}
        </Text>
      ) : null}
    </View>
  );
}

interface BlockContentProps {
  block: Accessor<JsBlockSnapshot>;
  frozen: boolean;
  cache: FrozenBlockCache;
  reasoningCollapsedMap: Accessor<Record<string, boolean>>;
  onToggleReasoning: (key: string, nextCollapsed: boolean) => void;
  onResolveApproval?: (decision: JsApprovalDecisionInput) => void | Promise<void>;
  onOpenLink?: (href: string) => void;
  resolveImageUrl?: (block: JsBlockSnapshot) => string | null | undefined;
  speakingBlockId?: Accessor<string | null | undefined>;
  onSpeakBlock?: (blockId: string, text: string) => void | Promise<void>;
  onStopSpeech?: () => void | Promise<void>;
}

function StreamBlockView(props: BlockContentProps) {
  return (
    <View class="pb-2.5">
      {() => {
        const block = props.block();
        const key = blockCacheKey(block.turnId, block.blockId);
        const wrapperTestID = props.frozen
          ? `frozen-block-${block.turnId}-${block.blockId}`
          : `active-block-${block.turnId}-${block.blockId}`;

        // 1. Approval card (dispatched by metaType regardless of block.kind)
        if (block.meta?.metaType === "approval") {
          return (
            <View testID={wrapperTestID}>
              <ApprovalCard
                block={block}
                onResolve={props.onResolveApproval}
              />
            </View>
          );
        }

        // 2. Tool call card
        if (block.kind === "tool_call" || block.meta?.metaType === "tool_call") {
          return (
            <View testID={wrapperTestID}>
              <ToolCallCard block={block} />
            </View>
          );
        }

        // 3. Reasoning block
        if (block.kind === "reasoning" || block.meta?.metaType === "reasoning") {
          const map = props.reasoningCollapsedMap();
          const defaultCollapsed =
            block.meta?.collapsed !== null && block.meta?.collapsed !== undefined
              ? block.meta.collapsed
              : block.completed;
          const isCollapsed =
            Object.prototype.hasOwnProperty.call(map, key)
              ? map[key]
              : defaultCollapsed;
          return (
            <View testID={wrapperTestID}>
              <ReasoningBlock
                block={block}
                collapsed={isCollapsed}
                onToggle={(next) => props.onToggleReasoning(key, next)}
              />
            </View>
          );
        }

        // 4. Error notice card
        if (block.kind === "error_notice" || block.meta?.metaType === "error") {
          return (
            <View testID={wrapperTestID}>
              {renderErrorCard(block)}
            </View>
          );
        }

        // 5. User bubble (supports text Markdown or image attachment)
        if (block.role === "user") {
          const isImage =
            block.kind === "image" || block.meta?.metaType === "image";
          const segments = isImage
            ? []
            : block.completed
              ? props.cache.getOrFreeze(block).segments
              : parseMarkdownSegments(block.content);

          return (
            <View
              testID={wrapperTestID}
              class="p-2.5 rounded-lg bg-primary/10 border border-primary/30 gap-1"
            >
              <View class="flex-row items-center justify-between">
                <Text
                  testID={`user-bubble-${block.turnId}-${block.blockId}`}
                  class="text-primary text-[11px] font-semibold"
                >
                  You
                </Text>
                <Text class="text-muted-foreground text-[11px]">
                  {`seq ${block.lastSeq}`}
                </Text>
              </View>
              {isImage
                ? renderImageBlock(block, props.resolveImageUrl)
                : renderMarkdownSegments(segments, props.onOpenLink)}
            </View>
          );
        }

        // 6. Image block (assistant / system)
        if (block.kind === "image" || block.meta?.metaType === "image") {
          return (
            <View
              testID={wrapperTestID}
              class="p-2.5 rounded-md bg-background border border-border/70 gap-1"
            >
              <View class="flex-row items-center justify-between">
                <Text class="text-muted-foreground text-[11px]">
                  {`${block.kind} · ${props.frozen ? "frozen" : "streaming"}`}
                </Text>
                <Text class="text-muted-foreground text-[11px]">
                  {`seq ${block.lastSeq}`}
                </Text>
              </View>
              {renderImageBlock(block, props.resolveImageUrl)}
            </View>
          );
        }

        // 7. Standalone monochrome code block (no per-frame heavy syntax highlighting)
        if (block.kind === "code") {
          return (
            <View
              testID={wrapperTestID}
              class={
                props.frozen
                  ? "p-2.5 rounded-md bg-background border border-border/70 gap-1"
                  : "p-2.5 rounded-md bg-secondary/40 border border-primary/40 gap-1"
              }
            >
              <View class="flex-row items-center justify-between">
                <Text
                  class={
                    props.frozen
                      ? "text-muted-foreground text-[11px]"
                      : "text-primary text-[11px] font-medium"
                  }
                >
                  {`code · ${props.frozen ? "frozen" : "streaming"}`}
                </Text>
                <Text class="text-muted-foreground text-[11px]">
                  {`seq ${block.lastSeq}`}
                </Text>
              </View>
              <View class="p-2.5 rounded-md bg-muted border border-border">
                <Text class="text-foreground text-xs font-mono">
                  {block.content}
                </Text>
              </View>
            </View>
          );
        }

        // 7b. Completed Live background task summary card (`bg-summary-*`)
        if (block.turnId.startsWith("bg-summary-")) {
          const summarySegments = block.completed
            ? props.cache.getOrFreeze(block).segments
            : parseMarkdownSegments(block.content);
          return (
            <View
              testID={wrapperTestID}
              class="p-2.5 rounded-lg bg-violet-500/5 border border-violet-500/30 gap-1"
            >
              <View
                testID={`bg-summary-card-${block.turnId}`}
                class="flex-row items-center justify-between gap-2"
              >
                <View class="flex-row items-center gap-1.5">
                  <View class="w-1.5 h-1.5 rounded-full bg-violet-500" />
                  <Text class="text-violet-600 text-[11px] font-semibold">
                    后台任务摘要
                  </Text>
                </View>
                <Text class="text-muted-foreground text-[10px] font-mono">
                  {`seq ${block.lastSeq}`}
                </Text>
              </View>
              {renderMarkdownSegments(summarySegments, props.onOpenLink)}
            </View>
          );
        }

        // 8. Assistant / default Markdown block
        const segments = block.completed
          ? props.cache.getOrFreeze(block).segments
          : parseMarkdownSegments(block.content);
        const canSpeakBlock = Boolean(
          props.onSpeakBlock &&
            block.completed &&
            (block.role ?? "assistant") === "assistant" &&
            block.content.trim().length > 0,
        );

        return (
          <View
            testID={wrapperTestID}
            class={
              props.frozen
                ? "p-2.5 rounded-md bg-background border border-border/70 gap-1"
                : "p-2.5 rounded-md bg-secondary/40 border border-primary/40 gap-1"
            }
          >
            <View class="flex-row items-center justify-between gap-2">
              <Text
                class={
                  props.frozen
                    ? "text-muted-foreground text-[11px]"
                    : "text-primary text-[11px] font-medium"
                }
              >
                {`${block.kind} · ${props.frozen ? "frozen" : "streaming"}`}
              </Text>
              <View class="flex-row items-center gap-2">
                {canSpeakBlock
                  ? () => {
                      const isSpeaking =
                        props.speakingBlockId?.() === block.blockId;
                      return (
                        <View
                          testID={`block-speak-button-${block.blockId}`}
                          class={
                            isSpeaking
                              ? "px-2 py-0.5 rounded bg-destructive"
                              : "px-2 py-0.5 rounded bg-secondary"
                          }
                          onPress={() => {
                            if (isSpeaking) {
                              void props.onStopSpeech?.();
                            } else {
                              void props.onSpeakBlock?.(block.blockId, block.content);
                            }
                          }}
                        >
                          <Text
                            class={
                              isSpeaking
                                ? "text-white text-[10px] font-medium"
                                : "text-secondary-foreground text-[10px] font-medium"
                            }
                          >
                            {isSpeaking ? "Stop" : "Speak"}
                          </Text>
                        </View>
                      );
                    }
                  : null}
                <Text class="text-muted-foreground text-[11px]">
                  {`seq ${block.lastSeq}`}
                </Text>
              </View>
            </View>
            {renderMarkdownSegments(segments, props.onOpenLink)}
          </View>
        );
      }}
    </View>
  );
}

export interface FrozenMarkdownStreamProps {
  blocks: Accessor<JsBlockSnapshot[]>;
  cache?: FrozenBlockCache;
  testID?: string;
  emptyText?: string;
  /** Optional conversation epoch; changing it hard-resets the virtualized `<List>` source. */
  epoch?: Accessor<number | null | undefined>;
  /** Optional conversation ID; changing it hard-resets the virtualized `<List>` source. */
  conversationId?: Accessor<string | null | undefined>;
  /** Callback invoked when the user clicks Approve / Deny on an `ApprovalCard`. */
  onResolveApproval?: (decision: JsApprovalDecisionInput) => void | Promise<void>;
  /** Optional callback when a Markdown link is opened. */
  onOpenLink?: (href: string) => void;
  /** Optional custom resolver mapping an image block to a displayable URL (`file://` / `blob:`). */
  resolveImageUrl?: (block: JsBlockSnapshot) => string | null | undefined;
  /** Reactive block ID currently being manually read aloud (toggles Speak/Stop button state). */
  speakingBlockId?: Accessor<string | null | undefined>;
  /** Callback invoked when the user presses Speak on a finalized assistant text block. */
  onSpeakBlock?: (blockId: string, text: string) => void | Promise<void>;
  /** Callback invoked when the user presses Stop on the currently speaking assistant block. */
  onStopSpeech?: () => void | Promise<void>;
}

/**
 * Virtualized block-level frozen streaming view backed by NSH `<List>`:
 * - Partitions `blocks` into a contiguous finalized prefix `[0..splitIdx)` fed to
 *   `FrozenBlockSource` (`<List each={...}>`) and an active tail `[splitIdx..end)`
 *   rendered in chronological order inside `<List footer={...}>`.
 * - Never passes `<List empty={...}>` so empty state and streaming footer never overlap.
 * - Dispatches user bubbles, Markdown (tables, ordered lists, inline code, links),
 *   images (`file://`), `ReasoningBlock`, `ToolCallCard`, `ApprovalCard`, and error notices.
 */
export function FrozenMarkdownStream(props: FrozenMarkdownStreamProps) {
  const cache = props.cache ?? new FrozenBlockCache();

  let lastEpochKey: string | null = null;
  let sourceEpoch = 1;
  let lastSource: FrozenBlockSource | null = null;

  const sessionKey = computed(() => {
    const conv = props.conversationId ? props.conversationId() : undefined;
    const ep = props.epoch ? props.epoch() : undefined;
    return `${conv ?? ""}#${ep ?? ""}`;
  });

  // Per-block reasoning collapse overrides keyed by `${turnId}:${blockId}`,
  // automatically reset when conversation/epoch changes and safe across `<List>` cell recycling.
  const reasoningCollapsedMap = linkedSignal<Record<string, boolean>>(() => {
    sessionKey();
    return {};
  });

  const handleToggleReasoning = (key: string, nextCollapsed: boolean) => {
    reasoningCollapsedMap.update((prev) => ({
      ...prev,
      [key]: nextCollapsed,
    }));
  };

  const partitioned = computed(() => partitionBlocks(props.blocks()));

  const frozenSource = computed<FrozenBlockSource>(() => {
    const key = sessionKey();
    if (lastEpochKey !== null && key !== lastEpochKey) {
      sourceEpoch += 1;
      lastSource = null;
    }
    lastEpochKey = key;

    const prefix = partitioned().frozenPrefix;
    if (
      lastSource &&
      lastSource.epoch === sourceEpoch &&
      lastSource.equalsPrefix(prefix)
    ) {
      return lastSource;
    }

    const nextSource = new FrozenBlockSource(prefix, sourceEpoch);
    lastSource = nextSource;
    return nextSource;
  });

  return (
    <List
      testID={props.testID ?? "frozen-markdown-stream"}
      class="flex-1 rounded-lg border border-border bg-card"
      contentClass="p-3"
      each={frozenSource()}
      keyExtractor={(block) => blockCacheKey(block.turnId, block.blockId)}
      estimatedItemSize={76}
      maintainVisibleContentPosition={{ autoscrollToBottomThreshold: 240 }}
      footer={() => (
        <View testID="stream-footer-container">
          {() => {
            const { frozenPrefix, activeTail } = partitioned();
            if (frozenPrefix.length === 0 && activeTail.length === 0) {
              return (
                <Text
                  testID="stream-empty-state"
                  class="text-muted-foreground text-xs"
                >
                  {props.emptyText ??
                    "No streaming blocks yet. Send a prompt or run the 30Hz stream probe."}
                </Text>
              );
            }

            if (activeTail.length === 0) {
              return null;
            }

            return (
              <View testID="stream-active-tail">
                {activeTail.map((block) => (
                  <StreamBlockView
                    block={() => block}
                    frozen={false}
                    cache={cache}
                    reasoningCollapsedMap={reasoningCollapsedMap}
                    onToggleReasoning={handleToggleReasoning}
                    onResolveApproval={props.onResolveApproval}
                    onOpenLink={props.onOpenLink}
                    resolveImageUrl={props.resolveImageUrl}
                    speakingBlockId={props.speakingBlockId}
                    onSpeakBlock={props.onSpeakBlock}
                    onStopSpeech={props.onStopSpeech}
                  />
                ))}
              </View>
            );
          }}
        </View>
      )}
    >
      {(blockAccessor) => (
        <StreamBlockView
          block={blockAccessor}
          frozen={true}
          cache={cache}
          reasoningCollapsedMap={reasoningCollapsedMap}
          onToggleReasoning={handleToggleReasoning}
          onResolveApproval={props.onResolveApproval}
          onOpenLink={props.onOpenLink}
          resolveImageUrl={props.resolveImageUrl}
          speakingBlockId={props.speakingBlockId}
          onSpeakBlock={props.onSpeakBlock}
          onStopSpeech={props.onStopSpeech}
        />
      )}
    </List>
  );
}
