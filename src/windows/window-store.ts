import { type Bounds, type Point, type Size, platform, signal } from "nsh";
import { focusedWindow, Window, type Display } from "nsh/desktop";
import {
  UiBridge,
  type JsBlockSnapshot,
  type JsForegroundContext,
  type JsSessionProjection,
  type JsUiPatchBatch,
} from "furifuri-native";
import type { AttachmentChipItem } from "../components/AttachmentChips";

export type CapsuleStatus = "idle" | "listening" | "thinking" | "speaking";
export type QuickAskShortcutStatus = "pending" | "registered" | "conflict" | "unavailable";

/** Fixed outer transparent window bounds for Capsule (avoids OS window resize jank). */
export const CAPSULE_WINDOW_SIZE: Size = { width: 420, height: 168 };

/** Default QuickAsk global shortcut candidates (never hijacks Alt+Space). */
export const QUICK_ASK_SHORTCUT_CANDIDATES = [
  "mod+shift+k",
  "mod+shift+j",
  "mod+shift+;",
] as const;

export const DEFAULT_QUICK_ASK_SHORTCUT = QUICK_ASK_SHORTCUT_CANDIDATES[0];

export interface CapsulePlacementInput {
  os: string;
  visibleBounds: Bounds;
  cutouts?: Bounds[];
  windowSize?: Size;
}

/**
 * Computes default L1 Capsule placement:
 * - macOS: top-center (Dynamic Island / notch-aware slot)
 * - Windows: bottom-right above system tray
 * - Other desktops: top-center fallback
 */
export function computeCapsulePlacement(input: CapsulePlacementInput): Point {
  const size = input.windowSize ?? CAPSULE_WINDOW_SIZE;
  const vb = input.visibleBounds;

  if (input.os === "windows") {
    return {
      x: Math.round(vb.origin.x + vb.size.width - size.width - 16),
      y: Math.round(vb.origin.y + vb.size.height - size.height - 16),
    };
  }

  // macOS (and fallback): top-center, clearing any camera notch cutout if present.
  let topOffset = vb.origin.y + 8;
  if (input.cutouts && input.cutouts.length > 0) {
    const maxCutoutBottom = Math.max(
      ...input.cutouts.map((c) => c.origin.y + c.size.height),
    );
    if (maxCutoutBottom + 6 > topOffset) {
      topOffset = maxCutoutBottom + 6;
    }
  }

  return {
    x: Math.round(vb.origin.x + (vb.size.width - size.width) / 2),
    y: Math.round(topOffset),
  };
}

export function resolvePrimaryDisplay(list: Display[]): Display | null {
  if (list.length === 0) return null;
  return list.find((d) => d.primary) ?? list[0];
}

export function emptyProjection(maxBlocks = 2048): JsSessionProjection {
  return {
    revision: 0,
    activeTurnId: null,
    blocks: [],
    draft: null,
    maxBlocks,
    totalAcceptedEvents: 0,
    droppedStaleEvents: 0,
  };
}

/**
 * Applies a Rust `UiPatchBatch` onto a client `JsSessionProjection`.
 * Returns `null` when base revision mismatches so the caller re-syncs via `getSnapshot()`.
 */
export function applyClientPatchBatch(
  current: JsSessionProjection,
  batch: JsUiPatchBatch,
): JsSessionProjection | null {
  if (current.revision !== batch.baseRevision) {
    return null;
  }

  let activeTurnId = current.activeTurnId ?? null;
  let draft = current.draft ? { ...current.draft } : null;
  const maxBlocks = Math.max(1, batch.maxBlocks || current.maxBlocks || 2048);
  const blocks: JsBlockSnapshot[] = current.blocks.map((b) => ({ ...b }));

  for (const op of batch.ops) {
    switch (op.op) {
      case "turn_started":
        activeTurnId = op.turnId;
        break;
      case "turn_completed":
      case "turn_interrupted":
        if (activeTurnId === op.turnId) activeTurnId = null;
        if (draft && draft.turnId === op.turnId) draft = null;
        for (const block of blocks) {
          if (block.turnId === op.turnId && !block.completed) {
            block.completed = true;
            if (op.lastSeq != null) block.lastSeq = op.lastSeq;
          }
        }
        break;
      case "block_started":
        if (blocks.length >= maxBlocks) {
          blocks.splice(0, blocks.length + 1 - maxBlocks);
        }
        blocks.push({
          blockId: op.blockId ?? "",
          turnId: op.turnId,
          kind: op.kind ?? "markdown",
          content: op.text ?? "",
          completed: false,
          lastSeq: op.lastSeq ?? 0,
        });
        break;
      case "block_delta": {
        const target = blocks.find(
          (b) => b.turnId === op.turnId && b.blockId === op.blockId,
        );
        if (target) {
          target.content += op.text ?? "";
          if (op.lastSeq != null) target.lastSeq = op.lastSeq;
        }
        break;
      }
      case "block_completed": {
        const target = blocks.find(
          (b) => b.turnId === op.turnId && b.blockId === op.blockId,
        );
        if (target) {
          target.completed = true;
          if (op.lastSeq != null) target.lastSeq = op.lastSeq;
        }
        break;
      }
      case "draft_updated":
        draft = {
          turnId: op.turnId,
          stableText: op.text ?? "",
          provisionalText: op.provisionalText ?? "",
        };
        break;
      case "draft_cleared":
        if (draft && draft.turnId === op.turnId) draft = null;
        break;
    }
  }

  return {
    revision: batch.targetRevision,
    activeTurnId,
    blocks,
    draft,
    maxBlocks,
    totalAcceptedEvents:
      current.totalAcceptedEvents +
      Math.max(0, batch.targetRevision - batch.baseRevision),
    droppedStaleEvents: batch.totalDroppedStaleEvents,
  };
}

// Shared reactive window state across Main, Capsule, and QuickAsk.
export const capsuleOpen = signal(false);
export const capsuleExpanded = signal(false);
export const capsuleStatus = signal<CapsuleStatus>("idle");
export const capsuleSubtitle = signal("Ready — non-activating floating panel");
export const capsulePressCount = signal(0);

export const quickAskOpen = signal(false);
export const quickAskShortcut = signal<string>(DEFAULT_QUICK_ASK_SHORTCUT);
export const quickAskShortcutStatus = signal<QuickAskShortcutStatus>("pending");
export const quickAskShortcutWarning = signal<string | null>(null);
export const capturedForeground = signal<JsForegroundContext | null>(null);
export const lastForegroundRestore = signal<{
  token: string;
  restored: boolean;
  reason: string;
} | null>(null);

export const sessionProjection = signal<JsSessionProjection>(emptyProjection());
export const lastPatchStats = signal<{
  batches: number;
  coalescedDeltas: number;
  droppedStale: number;
}>({ batches: 0, coalescedDeltas: 0, droppedStale: 0 });

let turnCounter = 0;
let activeProbeTurn: { turnId: string; nextSeq: number } | null = null;

export interface BlurRestoreDecisionDeps {
  isMainFocused?: () => boolean;
  focusedAppWindow?: () => { id: string } | null;
  captureCurrent?: () => JsForegroundContext | PromiseLike<JsForegroundContext>;
  isSelfToken?: (token: string) => boolean | PromiseLike<boolean>;
}

/**
 * Decides whether closing `QuickAsk` due to `"blur"` should restore `capturedToken`.
 *
 * Returns `false` when focus has already moved to another Furifuri window (e.g. `Main`)
 * or to a new external application window (`handleToken !== capturedToken` and not self),
 * avoiding stealing focus away from the user's explicit click target.
 */
export async function shouldRestoreForegroundOnBlur(
  capturedToken: string,
  deps?: BlurRestoreDecisionDeps,
): Promise<boolean> {
  if (!capturedToken) return false;

  const mainFocused = deps?.isMainFocused
    ? deps.isMainFocused()
    : Boolean(Window.get("main")?.state()?.focused);
  if (mainFocused) return false;

  const focusedWin = deps?.focusedAppWindow
    ? deps.focusedAppWindow()
    : focusedWindow();
  if (focusedWin && focusedWin.id !== "quick-ask") return false;

  try {
    const current = await resolveSyncOrAsync(
      deps?.captureCurrent
        ? deps.captureCurrent()
        : UiBridge.captureForegroundContext(),
    );
    const currentToken = current?.handleToken ?? "";
    if (!currentToken || currentToken === capturedToken) {
      return true;
    }
    const isSelf = await resolveSyncOrAsync(
      deps?.isSelfToken
        ? deps.isSelfToken(currentToken)
        : UiBridge.isCurrentProcessToken(currentToken),
    );
    return Boolean(isSelf);
  } catch {
    return true;
  }
}

function isPromiseLike<T>(value: unknown): value is PromiseLike<T> {
  return (
    value !== null &&
    (typeof value === "object" || typeof value === "function") &&
    typeof (value as PromiseLike<T>).then === "function"
  );
}

async function resolveSyncOrAsync<T>(value: T | PromiseLike<T>): Promise<T> {
  if (isPromiseLike<T>(value)) {
    return await value;
  }
  return value;
}

export function openCapsule(subtitle?: string, status: CapsuleStatus = "speaking"): void {
  if (subtitle) capsuleSubtitle.set(subtitle);
  capsuleStatus.set(status);
  capsuleOpen.set(true);
}

export function closeCapsule(): void {
  capsuleOpen.set(false);
}

export function toggleCapsule(): void {
  if (capsuleOpen()) {
    closeCapsule();
  } else {
    openCapsule();
  }
}

export function toggleCapsuleExpanded(): void {
  capsuleExpanded.update((prev) => !prev);
  capsulePressCount.update((n) => n + 1);
}

/**
 * Captures the active foreground application/window context BEFORE opening `QuickAsk`.
 */
export async function openQuickAsk(): Promise<void> {
  if (quickAskOpen()) {
    Window.get("quick-ask")?.focus();
    return;
  }
  try {
    const ctx = await resolveSyncOrAsync(UiBridge.captureForegroundContext());
    capturedForeground.set(ctx);
  } catch {
    capturedForeground.set({ appName: "", windowTitle: "", handleToken: "" });
  }
  quickAskOpen.set(true);
  Window.get("quick-ask")?.focus();
}

/**
 * Closes `QuickAsk` and restores focus to the previously captured foreground app/window.
 *
 * - Explicit dismissals (`"escape"`, `"cancel"`, `"submit"`, `"shortcut"`, `"close"`) always restore.
 * - `"blur"` first verifies focus did not intentionally move to another Furifuri window or
 *   to a different external foreground window before restoring `capturedForeground`.
 */
export async function closeQuickAsk(reason: string): Promise<void> {
  if (!quickAskOpen()) return;
  quickAskOpen.set(false);
  const ctx = capturedForeground();
  const token = ctx?.handleToken ?? "";
  if (!token) {
    lastForegroundRestore.set({ token: "", restored: false, reason });
    return;
  }

  if (reason === "blur") {
    const shouldRestore = await shouldRestoreForegroundOnBlur(token);
    if (!shouldRestore) {
      lastForegroundRestore.set({ token, restored: false, reason });
      return;
    }
  }

  try {
    const restored = await resolveSyncOrAsync(UiBridge.restoreForeground(token));
    lastForegroundRestore.set({ token, restored: Boolean(restored), reason });
  } catch {
    lastForegroundRestore.set({ token, restored: false, reason });
  }
}

export async function toggleQuickAsk(): Promise<void> {
  if (quickAskOpen()) {
    await closeQuickAsk("shortcut");
  } else {
    await openQuickAsk();
  }
}

/**
 * Pulls the authoritative projection snapshot from Rust (cold start / window reopen recovery).
 */
export async function syncProjectionSnapshot(): Promise<JsSessionProjection> {
  const snap = await resolveSyncOrAsync(UiBridge.getSnapshot());
  sessionProjection.set(snap);
  return snap;
}

/**
 * Flushes any due (or forced) 30Hz patch batch from Rust and applies it to TSX state.
 * Falls back to `syncProjectionSnapshot()` if client revision diverged.
 */
export async function drainCoalescedPatches(force = false, nowMs?: number): Promise<JsUiPatchBatch | null> {
  const batch = await resolveSyncOrAsync(
    force ? UiBridge.flushPatches(nowMs ?? null) : UiBridge.flushIfDue(nowMs ?? null),
  );
  if (!batch) return null;

  const next = applyClientPatchBatch(sessionProjection(), batch);
  if (next) {
    sessionProjection.set(next);
  } else {
    await syncProjectionSnapshot();
  }

  lastPatchStats.update((prev) => ({
    batches: prev.batches + 1,
    coalescedDeltas: prev.coalescedDeltas + batch.coalescedDeltaCount,
    droppedStale: prev.droppedStale + batch.droppedStaleCount,
  }));
  return batch;
}

async function finalizeOpenProbeTurn(nowMs: number): Promise<void> {
  if (!activeProbeTurn) return;
  const { turnId, nextSeq } = activeProbeTurn;
  activeProbeTurn = null;
  await resolveSyncOrAsync(
    UiBridge.ingestEvent(
      { eventType: "turn_completed", turnId, seq: nextSeq },
      nowMs,
    ),
  );
}

/**
 * Commits a user message (plus optional attachment chips) through the Rust `UiPatchCoalescer`
 * and updates both Main's frozen stream and Capsule's subtitle preview.
 */
export async function commitPromptTurn(
  promptText: string,
  attachments: AttachmentChipItem[] = [],
  source: "main" | "quick-ask" = "main",
): Promise<void> {
  const trimmed = promptText.trim();
  if (!trimmed && attachments.length === 0) return;

  const baseMs = Date.now();
  await finalizeOpenProbeTurn(baseMs);

  turnCounter += 1;
  const turnId = `${source}-turn-${turnCounter}`;
  let seq = 1;

  const attachmentLines = attachments.map((item) =>
    item.blobId
      ? `- [${item.kind}] ${item.name} (blob:${item.blobId.slice(0, 8)}, ${item.mime})`
      : `- [${item.kind}] ${item.name}`,
  );
  const fullText = [
    trimmed ? `**You (${source})**: ${trimmed}` : `**You (${source})** sent attachments:`,
    ...attachmentLines,
  ].join("\n");

  await resolveSyncOrAsync(
    UiBridge.ingestEvent(
      { eventType: "turn_started", turnId, seq: seq++ },
      baseMs,
    ),
  );
  await resolveSyncOrAsync(
    UiBridge.ingestEvent(
      {
        eventType: "block_started",
        turnId,
        seq: seq++,
        blockId: `${turnId}-user`,
        kind: "markdown",
        text: fullText,
      },
      baseMs + 2,
    ),
  );
  await resolveSyncOrAsync(
    UiBridge.ingestEvent(
      {
        eventType: "block_completed",
        turnId,
        seq: seq++,
        blockId: `${turnId}-user`,
      },
      baseMs + 4,
    ),
  );
  await resolveSyncOrAsync(
    UiBridge.ingestEvent(
      { eventType: "turn_completed", turnId, seq: seq++ },
      baseMs + 6,
    ),
  );

  await drainCoalescedPatches(true, baseMs + 40);
  capsuleSubtitle.set(trimmed || `${attachments.length} attachment(s) queued`);
}

/**
 * Runs a deterministic 30Hz coalesced streaming demonstration across multiple blocks
 * (completed frozen block + active streaming block) through the real Rust `UiPatchCoalescer`.
 */
export async function runCoalescedStreamProbe(): Promise<void> {
  const t0 = Date.now();
  await finalizeOpenProbeTurn(t0);

  turnCounter += 1;
  const turnId = `probe-turn-${turnCounter}`;
  let seq = 1;

  await resolveSyncOrAsync(UiBridge.configureCoalescer(33));
  await resolveSyncOrAsync(
    UiBridge.ingestEvent({ eventType: "turn_started", turnId, seq: seq++ }, t0),
  );
  await resolveSyncOrAsync(
    UiBridge.ingestEvent(
      {
        eventType: "block_started",
        turnId,
        seq: seq++,
        blockId: `${turnId}-intro`,
        kind: "markdown",
        text: "## 30Hz Patch Coalescer Probe\nCompleted block stays frozen while active block streams.",
      },
      t0 + 2,
    ),
  );
  await resolveSyncOrAsync(
    UiBridge.ingestEvent(
      {
        eventType: "block_completed",
        turnId,
        seq: seq++,
        blockId: `${turnId}-intro`,
      },
      t0 + 4,
    ),
  );
  await resolveSyncOrAsync(
    UiBridge.ingestEvent(
      {
        eventType: "block_started",
        turnId,
        seq: seq++,
        blockId: `${turnId}-stream`,
        kind: "markdown",
        text: "Coalesced tokens:",
      },
      t0 + 6,
    ),
  );

  const chunks = [" [1]", " [2]", " [3]", " [4]", " [5]"];
  for (let i = 0; i < chunks.length; i += 1) {
    await resolveSyncOrAsync(
      UiBridge.ingestEvent(
        {
          eventType: "block_delta",
          turnId,
          seq: seq++,
          blockId: `${turnId}-stream`,
          text: chunks[i],
        },
        t0 + 8 + i * 4,
      ),
    );
  }

  // Inject an out-of-order seq to prove Rust drops it cleanly.
  await resolveSyncOrAsync(
    UiBridge.ingestEvent(
      {
        eventType: "block_delta",
        turnId,
        seq: 2,
        blockId: `${turnId}-stream`,
        text: " [STALE-IGNORED]",
      },
      t0 + 29,
    ),
  );

  activeProbeTurn = { turnId, nextSeq: seq };

  await drainCoalescedPatches(false, t0 + 35);
  capsuleSubtitle.set(`Streaming probe rev ${sessionProjection().revision}`);
  capsuleStatus.set("speaking");
}

export function currentPlatformLabel(): string {
  return platform.os === "windows"
    ? "Windows (bottom-right tray)"
    : platform.os === "macos"
      ? "macOS (top-center island)"
      : `${platform.os} (top-center)`;
}
