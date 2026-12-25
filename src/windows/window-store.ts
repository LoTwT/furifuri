import {
  type Bounds,
  type Point,
  type Size,
  platform,
  signal,
  untracked,
} from "nsh";
import { focusedWindow, Window, type Display } from "nsh/desktop";
import {
  AgentBridge,
  Ptt,
  UiBridge,
  VoiceBridge,
  type JsAccessibilityStatusView,
  type JsApprovalDecisionInput,
  type JsApprovalDecisionResult,
  type JsAttachmentPartInput,
  type JsAudioTransportInfo,
  type JsBackgroundTaskSnapshot,
  type JsBlockSnapshot,
  type JsComposerScreenCaptureResult,
  type JsConnectivityResult,
  type JsConversationSummary,
  type JsForegroundContext,
  type JsInterruptTurnResult,
  type JsMemoryRecord,
  type JsOverlayHighlight,
  type JsPttKeySetting,
  type JsScreenCaptureStatusView,
  type JsSecretStatusView,
  type JsSendTurnAck,
  type JsSessionProjection,
  type JsSettingsView,
  type JsSpeechCaptionSnapshot,
  type JsStateAxesSnapshot,
  type JsUiPatchBatch,
  type JsUpdateMemoryInput,
  type JsUpsertMemoryInput,
  type JsVoiceActionResult,
  type JsVoiceSettingsView,
  type JsVoiceStatus,
  type PttBindingInput,
  type PttStatusSnapshot,
} from "furifuri-native";
import type { AttachmentChipItem } from "../components/AttachmentChips";
import type { CapsuleScreenCaptureNotice } from "../components/CapsuleView";
import {
  defaultDesktopSettingsView,
  defaultPersonaSettingsView,
  defaultVoiceSettingsView,
  normalizeDesktopSettings,
  normalizePersonaSettings,
  normalizeVoiceSettings,
} from "../components/SettingsPanel";
import type { OutputSafetyModeValue } from "../tray-state";

export {
  defaultDesktopSettingsView,
  defaultPersonaSettingsView,
  defaultVoiceSettingsView,
  normalizeDesktopSettings,
  normalizePersonaSettings,
  normalizeVoiceSettings,
};

export type CapsuleStatus = "idle" | "listening" | "thinking" | "speaking";
export type QuickAskShortcutStatus = "pending" | "registered" | "conflict" | "unavailable";
export type ModelTierValue = "fast" | "pro";

/** Fixed outer transparent window bounds for Capsule (avoids OS window resize jank). */
export const CAPSULE_WINDOW_SIZE: Size = { width: 420, height: 232 };

/** Default accidental-click guard period (ms) for newly surfaced Capsule approval buttons (Sunna P0-1). */
export const DEFAULT_CAPSULE_APPROVAL_GUARD_MS = 500;

export interface PendingCapsuleApproval {
  requestId: string;
  toolName: string;
  summary: string;
  argsJson: string;
  isBackground: boolean;
  taskLabel?: string | null;
  riskReason?: string | null;
  taintedTriggered?: boolean;
  allowAppForTurn?: boolean;
  targetAppLabel?: string | null;
}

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

export function defaultStateAxes(): JsStateAxesSnapshot {
  return {
    inputState: "off",
    followUpExpiresAtMs: null,
    runState: "idle",
    runningToolIds: [],
    awaitingApprovalId: null,
    errorMessage: null,
    speechState: "silent",
    speakingSegmentId: null,
    speakingPlayedMs: null,
    overlayState: "none",
    backgroundTasks: [],
    attentionReason: null,
    companionPhase: "idle",
  };
}

export function defaultVoiceStatus(): JsVoiceStatus {
  return {
    ready: false,
    sttActive: false,
    ttsActive: false,
    followUpActive: false,
    followUpExpiresAtMs: null,
    speechMode: "silent",
    ttsBackend: "gemini",
    activeSegmentId: null,
    caption: null,
    inputTransport: "unknown",
    outputTransport: "unknown",
    mediaActivity: "unknown",
    liveSessionState: "disconnected",
  };
}

export function defaultSettingsView(): JsSettingsView {
  return {
    provider: {
      providerId: "gemini",
      apiBaseUrl: "https://generativelanguage.googleapis.com",
      primaryModel: "gemini-3.8-flash",
      liteModel: "gemini-3.5-flash-lite",
      proxyUrl: null,
      forceDirect: false,
      requestTimeoutMs: 60000,
      plannerModel: null,
    },
    outputSafetyMode: "auto",
    pttBinding: {
      kind: "single_modifier",
      modifier: "right_alt_option",
      modifiers: [],
      key: null,
    },
    showL0Badge: false,
    quickAskShortcut: DEFAULT_QUICK_ASK_SHORTCUT,
    activeConversationId: null,
    voice: defaultVoiceSettingsView(),
    desktop: defaultDesktopSettingsView(),
    persona: defaultPersonaSettingsView(),
  };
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
    conversationId: "",
    epoch: 0,
    axes: defaultStateAxes(),
    companionPhase: "idle",
    speechCaption: null,
    backgroundTasks: [],
    liveSessionState: "disconnected",
  };
}

export const ACTIVE_BACKGROUND_TASK_STATUSES = new Set([
  "queued",
  "running",
  "awaiting_approval",
]);

/**
 * Filters `projection.backgroundTasks` to active (`queued` / `running` / `awaiting_approval`)
 * tasks belonging strictly to the currently hydrated `projection.conversationId` (zero
 * cross-conversation leakage).
 */
export function getActiveBackgroundTasksForConversation(
  projection: JsSessionProjection,
): JsBackgroundTaskSnapshot[] {
  const activeConvId = (projection.conversationId ?? "").trim();
  const tasks = projection.backgroundTasks ?? [];
  return tasks.filter((task) => {
    const status = (task.status ?? "").trim().toLowerCase();
    if (!ACTIVE_BACKGROUND_TASK_STATUSES.has(status)) return false;
    const taskConvId = (task.conversationId ?? "").trim();
    if (activeConvId.length > 0 && taskConvId !== activeConvId) {
      return false;
    }
    return true;
  });
}

const DEFAULT_MAX_BACKGROUND_TASKS = 20;

function isTerminalBackgroundTaskStatus(status: string): boolean {
  return status === "completed" || status === "failed" || status === "cancelled";
}

function upsertClientBackgroundTask(
  tasks: JsBackgroundTaskSnapshot[],
  incoming: JsBackgroundTaskSnapshot,
  maxEntries = DEFAULT_MAX_BACKGROUND_TASKS,
): void {
  const cap = Math.max(1, maxEntries);
  const idx = tasks.findIndex((t) => t.taskId === incoming.taskId);
  if (idx !== -1) {
    tasks[idx] = { ...incoming };
  } else {
    tasks.push({ ...incoming });
  }
  while (tasks.length > cap) {
    const terminalIdx = tasks.findIndex((t) =>
      isTerminalBackgroundTaskStatus(t.status),
    );
    if (terminalIdx !== -1) {
      tasks.splice(terminalIdx, 1);
    } else {
      tasks.shift();
    }
  }
}

/**
 * Applies a Rust `UiPatchBatch` onto a client `JsSessionProjection` using copy-on-write
 * block updates so untouched frozen blocks preserve object identity (`===`) for
 * `FrozenBlockSource`'s O(1) prefix comparison.
 *
 * Returns `null` when revision, epoch, or conversationId diverges (or on a hydration/reset op)
 * so the caller immediately re-aligns via `UiBridge.getSnapshot()`.
 */
export function applyClientPatchBatch(
  current: JsSessionProjection,
  batch: JsUiPatchBatch,
): JsSessionProjection | null {
  if (current.revision !== batch.baseRevision) {
    return null;
  }
  if (
    batch.epoch != null &&
    current.epoch != null &&
    current.epoch !== batch.epoch
  ) {
    return null;
  }
  if (
    batch.conversationId != null &&
    current.conversationId != null &&
    current.conversationId !== batch.conversationId
  ) {
    return null;
  }

  let activeTurnId = current.activeTurnId ?? null;
  let draft = current.draft ? { ...current.draft } : null;
  let axes = current.axes ?? null;
  let companionPhase = current.companionPhase ?? axes?.companionPhase ?? "idle";
  let speechCaption: JsSpeechCaptionSnapshot | null = current.speechCaption ?? null;
  let backgroundTasks: JsBackgroundTaskSnapshot[] | null = current.backgroundTasks
    ? current.backgroundTasks.slice()
    : null;
  let liveSessionState: string = current.liveSessionState ?? "disconnected";
  const maxBlocks = Math.max(1, batch.maxBlocks || current.maxBlocks || 2048);

  // Shallow array copy only; copy individual blocks on write so untouched frozen blocks
  // retain exact object references (`===`) for `FrozenMarkdownStream`.
  const blocks: JsBlockSnapshot[] = current.blocks.slice();
  const mutableBlocks = new Set<JsBlockSnapshot>();

  const getMutableBlock = (idx: number): JsBlockSnapshot => {
    const existing = blocks[idx];
    if (mutableBlocks.has(existing)) {
      return existing;
    }
    const cloned: JsBlockSnapshot = { ...existing };
    blocks[idx] = cloned;
    mutableBlocks.add(cloned);
    return cloned;
  };

  for (const op of batch.ops) {
    switch (op.op) {
      case "conversation_hydrated":
      case "session_reset":
      case "reset":
        return null;

      case "turn_started":
        activeTurnId = op.turnId;
        break;

      case "turn_completed":
      case "turn_interrupted":
        if (activeTurnId === op.turnId) activeTurnId = null;
        if (draft && draft.turnId === op.turnId) draft = null;
        if (
          op.op === "turn_interrupted" &&
          speechCaption &&
          speechCaption.turnId === op.turnId
        ) {
          speechCaption = null;
        }
        for (let i = 0; i < blocks.length; i += 1) {
          const existing = blocks[i];
          if (existing.turnId === op.turnId && !existing.completed) {
            const target = getMutableBlock(i);
            target.completed = true;
            if (op.lastSeq != null) {
              target.lastSeq = Math.max(target.lastSeq, op.lastSeq);
            }
          }
        }
        break;

      case "block_started": {
        if (blocks.length >= maxBlocks) {
          blocks.splice(0, blocks.length + 1 - maxBlocks);
        }
        const created: JsBlockSnapshot = {
          blockId: op.blockId ?? "",
          turnId: op.turnId,
          kind: op.kind ?? "markdown",
          content: op.text ?? "",
          completed: false,
          lastSeq: op.lastSeq ?? 0,
          role: op.role ?? "assistant",
          meta: op.meta ?? null,
        };
        blocks.push(created);
        mutableBlocks.add(created);
        break;
      }

      case "block_delta": {
        const idx = blocks.findIndex(
          (b) => b.turnId === op.turnId && b.blockId === op.blockId,
        );
        if (idx !== -1) {
          const target = getMutableBlock(idx);
          target.content += op.text ?? "";
          if (op.lastSeq != null) {
            target.lastSeq = Math.max(target.lastSeq, op.lastSeq);
          }
        }
        break;
      }

      case "block_meta_updated": {
        const idx = blocks.findIndex(
          (b) => b.turnId === op.turnId && b.blockId === op.blockId,
        );
        if (idx !== -1) {
          const target = getMutableBlock(idx);
          target.meta = op.meta ?? null;
          if (op.lastSeq != null) {
            target.lastSeq = Math.max(target.lastSeq, op.lastSeq);
          }
        }
        break;
      }

      case "block_completed": {
        const idx = blocks.findIndex(
          (b) => b.turnId === op.turnId && b.blockId === op.blockId,
        );
        if (idx !== -1) {
          const target = getMutableBlock(idx);
          target.completed = true;
          if (op.lastSeq != null) {
            target.lastSeq = Math.max(target.lastSeq, op.lastSeq);
          }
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

      case "state_axes_updated":
        if (op.axes) {
          axes = {
            ...op.axes,
            followUpExpiresAtMs: op.axes.followUpExpiresAtMs ?? null,
          };
        }
        if (op.companionPhase) {
          companionPhase = op.companionPhase;
        } else if (op.axes?.companionPhase) {
          companionPhase = op.axes.companionPhase;
        }
        break;

      case "speech_caption_updated":
      case "set_caption":
        speechCaption = op.speechCaption ? { ...op.speechCaption } : null;
        break;

      case "speech_caption_cleared":
        if (
          !op.turnId ||
          (speechCaption && speechCaption.turnId === op.turnId)
        ) {
          speechCaption = null;
        }
        break;

      case "background_task_updated":
        if (op.backgroundTask) {
          if (!backgroundTasks) {
            backgroundTasks = [];
          }
          upsertClientBackgroundTask(backgroundTasks, op.backgroundTask);
        }
        break;

      case "live_session_state_updated":
        if (op.liveSessionState) {
          liveSessionState = op.liveSessionState;
        }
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
    conversationId: batch.conversationId ?? current.conversationId ?? "",
    epoch: batch.epoch ?? current.epoch ?? 0,
    axes,
    companionPhase,
    speechCaption,
    backgroundTasks: backgroundTasks ?? [],
    liveSessionState,
  };
}

/** Returns true when TTS synthesis, speech playback, or an active L1 speech caption is present. */
export function isSpeechActiveInProjection(projection: JsSessionProjection): boolean {
  const speech = (projection.axes?.speechState ?? "silent").toLowerCase();
  return (
    speech === "speaking" ||
    speech === "synthesizing" ||
    projection.speechCaption != null
  );
}

/**
 * Extracts the highest-priority pending approval request from `projection`:
 * 1. Foreground `RunAxis::AwaitingApproval` (`axes.awaitingApprovalId`)
 * 2. Queued background task awaiting approval (`axes.backgroundTasks`)
 * 3. Any pending approval block still uncompleted in `projection.blocks`
 */
export function findPendingCapsuleApproval(
  projection: JsSessionProjection,
): PendingCapsuleApproval | null {
  const axes = projection.axes;
  const blocks = projection.blocks ?? [];
  const activeConvId = projection.conversationId?.trim() ?? "";

  const findApprovalBlockById = (requestId: string): JsBlockSnapshot | null => {
    for (let i = blocks.length - 1; i >= 0; i -= 1) {
      const b = blocks[i];
      if (
        b.meta?.metaType === "approval" &&
        b.meta.requestId?.trim() === requestId
      ) {
        return b;
      }
    }
    return null;
  };

  const fgRunState = (axes?.runState ?? "idle").toLowerCase();
  const fgApprovalId = axes?.awaitingApprovalId?.trim() ?? "";
  if (fgRunState === "awaiting_approval" && fgApprovalId.length > 0) {
    const block = findApprovalBlockById(fgApprovalId);
    const status = (block?.meta?.status ?? "pending").toLowerCase();
    if (!block || status === "pending") {
      return {
        requestId: fgApprovalId,
        toolName: block?.meta?.toolName?.trim() || "tool",
        summary:
          block?.meta?.summary?.trim() ||
          block?.content?.trim() ||
          "Action requires confirmation.",
        argsJson: block?.meta?.argsJson ?? "{}",
        isBackground: false,
        taskLabel: null,
        riskReason: block?.meta?.riskReason ?? null,
        taintedTriggered: Boolean(block?.meta?.taintedTriggered),
        allowAppForTurn: Boolean(block?.meta?.allowAppForTurn),
        targetAppLabel: block?.meta?.targetAppLabel ?? null,
      };
    }
  }

  const bgTasks = axes?.backgroundTasks ?? [];
  for (const task of bgTasks) {
    const taskConvId = task.conversationId?.trim() ?? "";
    // Required-1: Never synthesize a degraded approval card from a foreign or unattributed
    // background task when an active conversation is hydrated.
    if (activeConvId.length > 0 && taskConvId !== activeConvId) {
      continue;
    }
    const reqId = task.pendingApprovalId?.trim() ?? "";
    const status = (task.status ?? "").toLowerCase();
    if (reqId.length > 0 || status === "awaiting_approval") {
      const resolvedReqId = reqId || task.taskId;
      const block = reqId ? findApprovalBlockById(reqId) : null;
      const blockStatus = (block?.meta?.status ?? "pending").toLowerCase();
      if (!block || blockStatus === "pending") {
        return {
          requestId: resolvedReqId,
          toolName: block?.meta?.toolName?.trim() || "background_tool",
          summary:
            block?.meta?.summary?.trim() ||
            block?.content?.trim() ||
            task.label ||
            "Background task requires confirmation.",
          argsJson: block?.meta?.argsJson ?? "{}",
          isBackground: true,
          taskLabel: task.label || null,
          riskReason: block?.meta?.riskReason ?? null,
          taintedTriggered: Boolean(block?.meta?.taintedTriggered || task.tainted),
          allowAppForTurn: Boolean(block?.meta?.allowAppForTurn),
          targetAppLabel: block?.meta?.targetAppLabel ?? null,
        };
      }
    }
  }

  for (let i = 0; i < blocks.length; i += 1) {
    const b = blocks[i];
    if (b.meta?.metaType !== "approval") continue;
    const reqId = b.meta.requestId?.trim() ?? "";
    const status = (b.meta.status ?? "pending").toLowerCase();
    if (!b.completed && status === "pending" && reqId.length > 0) {
      return {
        requestId: reqId,
        toolName: b.meta.toolName?.trim() || "tool",
        summary:
          b.meta.summary?.trim() ||
          b.content?.trim() ||
          "Action requires confirmation.",
        argsJson: b.meta.argsJson ?? "{}",
        isBackground: false,
        taskLabel: null,
        riskReason: b.meta.riskReason ?? null,
        taintedTriggered: Boolean(b.meta.taintedTriggered),
        allowAppForTurn: Boolean(b.meta.allowAppForTurn),
        targetAppLabel: b.meta.targetAppLabel ?? null,
      };
    }
  }

  return null;
}

/** Returns the active pending approval `requestId` (foreground or background), or `null`. */
export function getPendingApprovalId(projection: JsSessionProjection): string | null {
  return findPendingCapsuleApproval(projection)?.requestId ?? null;
}

/**
 * Returns true when voice capture, follow-up listening, TTS playback, a live speech caption,
 * or ANY pending approval (foreground `awaiting_approval` or queued background approval)
 * should automatically surface the non-activating L1 Capsule.
 */
export function shouldAutoShowCapsule(projection: JsSessionProjection): boolean {
  const axes = projection.axes;
  const inputActive = Boolean(axes && (axes.inputState || "off").toLowerCase() !== "off");
  const speechActive = Boolean(
    axes &&
      ((axes.speechState || "silent").toLowerCase() === "speaking" ||
        (axes.speechState || "silent").toLowerCase() === "synthesizing"),
  );
  const runAwaitingApproval =
    (axes?.runState ?? "idle").toLowerCase() === "awaiting_approval";
  const hasPendingApproval = getPendingApprovalId(projection) !== null;
  const liveState = (projection.liveSessionState ?? "disconnected").toLowerCase();
  const liveConnecting = liveState === "connecting" || liveState === "reconnecting";
  return (
    inputActive ||
    speechActive ||
    projection.speechCaption != null ||
    runAwaitingApproval ||
    hasPendingApproval ||
    liveConnecting
  );
}

/** Derives the coarse CapsuleStatus corresponding to active voice/run axes. */
export function deriveAutoCapsuleStatus(projection: JsSessionProjection): CapsuleStatus {
  const axes = projection.axes;
  const input = (axes?.inputState ?? "off").toLowerCase();
  if (input !== "off") return "listening";
  if (isSpeechActiveInProjection(projection)) return "speaking";
  if (isActiveTurnRunning(projection)) return "thinking";
  return "idle";
}

/** Returns true when a turn is currently running, streaming, running tools, or awaiting approval. */
export function isActiveTurnRunning(projection: JsSessionProjection): boolean {
  if (projection.activeTurnId) return true;
  const run = (projection.axes?.runState ?? "idle").toLowerCase();
  return (
    run === "thinking" ||
    run === "streaming" ||
    run === "tool_running" ||
    run === "awaiting_approval"
  );
}

/** Derives a concise live subtitle for the L1 Capsule from draft, active block, or fallback copy. */
export function deriveCapsuleSubtitle(
  projection: JsSessionProjection,
  fallbackSubtitle: string,
): string {
  const draft = projection.draft;
  if (draft) {
    const combined = `${draft.stableText}${draft.provisionalText}`.trim();
    if (combined.length > 0) return combined;
  }

  for (let i = projection.blocks.length - 1; i >= 0; i -= 1) {
    const block = projection.blocks[i];
    if (block.completed) continue;
    if (block.meta?.metaType === "approval") {
      return (
        block.meta.summary ||
        `Approval needed for ${block.meta.toolName || "tool"}`
      );
    }
    if (block.meta?.metaType === "tool_call" || block.kind === "tool_call") {
      return `Running ${block.meta?.toolName || "tool"}…`;
    }
    if (block.kind === "reasoning" || block.meta?.metaType === "reasoning") {
      const firstLine = block.content
        .split("\n")
        .map((line) => line.trim())
        .find((line) => line.length > 0);
      return firstLine ? `Thinking: ${firstLine}` : "Thinking…";
    }
    const text = block.content.trim();
    if (text.length > 0) {
      const lines = text
        .split("\n")
        .map((line) => line.trim())
        .filter((line) => line.length > 0);
      const snippet = lines[lines.length - 1] ?? text;
      return snippet.length > 140 ? `${snippet.slice(0, 139)}…` : snippet;
    }
  }

  return fallbackSubtitle;
}

// Shared reactive window state across Main, Capsule, QuickAsk, and Tray.
export const capsuleOpen = signal(false);
export const capsuleAutoShown = signal(false);
/** Suppresses automatic voice re-open after user manually dismisses Capsule during an active voice session. */
export const capsuleAutoSuppressed = signal(false);
export const capsuleAutoHideDelayMs = signal(2500);
export const capsuleApprovalGuardMs = signal(DEFAULT_CAPSULE_APPROVAL_GUARD_MS);
export const capsuleBadgeDismissed = signal(false);
export const capsuleExpanded = signal(false);
export const capsuleStatus = signal<CapsuleStatus>("idle");
export const capsuleSubtitle = signal("Ready — non-activating floating panel");
export const capsulePressCount = signal(0);

export const voiceStatus = signal<JsVoiceStatus>(defaultVoiceStatus());
export const audioTransports = signal<JsAudioTransportInfo[]>([]);
export const pttDiagnostics = signal<PttStatusSnapshot | null>(null);
export const screenCaptureStatus = signal<JsScreenCaptureStatusView>({
  permissionStatus: "unsupported",
  enabled: false,
  supported: false,
  lastCapturedAtMs: null,
  lastCaptureSummary: null,
});
export const accessibilityStatus = signal<JsAccessibilityStatusView>({
  enabled: false,
  osPermission: "unsupported",
  status: "disabled_in_app_settings",
  message: null,
});
/** Active click-through highlight displayed by the `kind="overlay"` window (null when hidden). */
export const overlayHighlight = signal<JsOverlayHighlight | null>(null);
/** Active visible privacy notice displayed at the top of Capsule after any screen capture. */
export const screenCaptureNotice = signal<CapsuleScreenCaptureNotice | null>(null);
/** Auto-decay duration (ms) for the Capsule "已看屏" / "Screen captured" privacy indicator (~3s). */
export const screenCaptureNoticeDurationMs = signal(3000);
/** Block ID currently being read aloud via manual card button (distinct from turn speech). */
export const speakingBlockId = signal<string | null>(null);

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
export const conversations = signal<JsConversationSummary[]>([]);
export const activeConversationId = signal<string | null>(null);
export const appSettings = signal<JsSettingsView>(defaultSettingsView());
export const modelTier = signal<ModelTierValue>("fast");
export const memories = signal<JsMemoryRecord[]>([]);
export const secretStatus = signal<JsSecretStatusView>({
  hasKey: false,
  source: "none",
  maskedHint: null,
});
export const settingsOpen = signal(false);
export const devPanelOpen = signal(false);

export const lastPatchStats = signal<{
  batches: number;
  coalescedDeltas: number;
  droppedStale: number;
}>({ batches: 0, coalescedDeltas: 0, droppedStale: 0 });

let turnCounter = 0;
let activeProbeTurn: { turnId: string; nextSeq: number } | null = null;
let lastAutoShownApprovalId: string | null = null;
let screenCaptureNoticeSeq = 0;
let screenCaptureNoticeTimer: ReturnType<typeof setTimeout> | null = null;

export function setScreenCaptureNoticeDurationMs(ms: number): void {
  screenCaptureNoticeDurationMs.set(Math.max(50, Math.round(ms)));
}

export function clearScreenCapturePrivacyNotice(): void {
  if (screenCaptureNoticeTimer !== null) {
    clearTimeout(screenCaptureNoticeTimer);
    screenCaptureNoticeTimer = null;
  }
  screenCaptureNotice.set(null);
}

/**
 * Surfaces a visible, restrained `"已看屏 · Screen captured"` privacy badge in the
 * non-activating L1 Capsule for ~3s (auto-decaying with clean timer teardown).
 */
export function triggerScreenCapturePrivacyNotice(
  summary = "已看屏 · Screen captured",
  capturedAtMs = Date.now(),
): void {
  if (screenCaptureNoticeTimer !== null) {
    clearTimeout(screenCaptureNoticeTimer);
    screenCaptureNoticeTimer = null;
  }
  screenCaptureNoticeSeq += 1;
  const token = screenCaptureNoticeSeq;
  screenCaptureNotice.set({ capturedAtMs, summary, token });

  // Never allow silent screen capture without visible user feedback.
  if (capsuleAutoSuppressed()) {
    capsuleAutoSuppressed.set(false);
  }
  if (!capsuleOpen()) {
    openCapsule(summary, deriveAutoCapsuleStatus(untracked(sessionProjection)), {
      auto: true,
    });
  }

  const durationMs = screenCaptureNoticeDurationMs();
  screenCaptureNoticeTimer = setTimeout(() => {
    screenCaptureNoticeTimer = null;
    if (untracked(screenCaptureNotice)?.token === token) {
      screenCaptureNotice.set(null);
    }
  }, durationMs);
}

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

/** Returns true when voice input, TTS playback, manual read-aloud, caption, approval, privacy notice, and agent run are all idle. */
export function isVoiceAndRunIdle(projection: JsSessionProjection): boolean {
  if (projection.activeTurnId) return false;
  if (projection.speechCaption != null) return false;
  if (speakingBlockId() !== null) return false;
  if (screenCaptureNotice() !== null) return false;
  if (getPendingApprovalId(projection) !== null) return false;
  const liveState = (projection.liveSessionState ?? "disconnected").toLowerCase();
  if (liveState === "connecting" || liveState === "reconnecting") return false;
  const axes = projection.axes;
  if (!axes) return true;
  const input = (axes.inputState || "off").toLowerCase();
  const run = (axes.runState || "idle").toLowerCase();
  const speech = (axes.speechState || "silent").toLowerCase();
  return (
    input === "off" &&
    run === "idle" &&
    (speech === "silent" || speech === "muted")
  );
}

/**
 * Syncs non-activating L1 Capsule visibility from incoming projection / manual read-aloud state.
 * Whenever a NEW pending `awaitingApprovalId` appears, automatically resets any prior
 * `capsuleAutoSuppressed` state so silent/QuickAsk approvals always surface the Capsule.
 */
export function syncAutoCapsuleOnVoiceActivity(
  projection: JsSessionProjection = sessionProjection(),
): void {
  const nextApprovalId = getPendingApprovalId(projection);
  if (nextApprovalId === null) {
    lastAutoShownApprovalId = null;
  } else if (nextApprovalId !== lastAutoShownApprovalId) {
    lastAutoShownApprovalId = nextApprovalId;
    if (capsuleAutoSuppressed()) {
      capsuleAutoSuppressed.set(false);
    }
  }

  const voiceActive =
    shouldAutoShowCapsule(projection) ||
    speakingBlockId() !== null ||
    screenCaptureNotice() !== null;
  if (!voiceActive) {
    if (capsuleAutoSuppressed()) {
      capsuleAutoSuppressed.set(false);
    }
    return;
  }
  if (!capsuleAutoSuppressed() && !capsuleOpen()) {
    openCapsule(undefined, deriveAutoCapsuleStatus(projection), { auto: true });
  }
}

export function isCapsuleVisible(): boolean {
  return capsuleOpen() || (appSettings().showL0Badge && !capsuleBadgeDismissed());
}

export function openCapsule(
  subtitle?: string,
  status: CapsuleStatus = "speaking",
  options?: { auto?: boolean },
): void {
  if (subtitle) capsuleSubtitle.set(subtitle);
  capsuleStatus.set(status);
  capsuleBadgeDismissed.set(false);
  if (options?.auto) {
    if (!capsuleOpen()) {
      capsuleAutoShown.set(true);
    }
  } else {
    capsuleAutoSuppressed.set(false);
    capsuleAutoShown.set(false);
  }
  capsuleOpen.set(true);
}

export function closeCapsule(): void {
  const voiceActive =
    shouldAutoShowCapsule(untracked(sessionProjection)) ||
    untracked(speakingBlockId) !== null ||
    untracked(screenCaptureNotice) !== null;
  if (voiceActive) {
    capsuleAutoSuppressed.set(true);
  }
  capsuleOpen.set(false);
  capsuleAutoShown.set(false);
  capsuleBadgeDismissed.set(true);
}

export function toggleCapsule(): void {
  if (isCapsuleVisible()) {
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

export function setCapsuleAutoHideDelayMs(ms: number): void {
  capsuleAutoHideDelayMs.set(Math.max(0, Math.round(ms)));
}

export function setCapsuleApprovalGuardMs(ms: number): void {
  capsuleApprovalGuardMs.set(Math.max(0, Math.round(ms)));
}

function syncVoiceLiveSessionState(nextState?: string | null): void {
  const normalized = nextState?.trim().toLowerCase();
  if (!normalized) return;
  if (untracked(voiceStatus).liveSessionState === normalized) return;
  voiceStatus.update((prev) =>
    prev.liveSessionState === normalized
      ? prev
      : { ...prev, liveSessionState: normalized },
  );
}

/**
 * Pulls the authoritative projection snapshot from Rust (cold start / window reopen recovery).
 */
export async function syncProjectionSnapshot(): Promise<JsSessionProjection> {
  const snap = await resolveSyncOrAsync(UiBridge.getSnapshot());
  sessionProjection.set(snap);
  syncVoiceLiveSessionState(snap.liveSessionState);
  if (snap.conversationId) {
    activeConversationId.set(snap.conversationId);
  }
  if (
    speakingBlockId() !== null &&
    (!isSpeechActiveInProjection(snap) || snap.activeTurnId != null)
  ) {
    speakingBlockId.set(null);
  }
  syncAutoCapsuleOnVoiceActivity(snap);
  return snap;
}

/** Normalizes native `getModelTier()` / `setModelTier()` strings into `"fast" | "pro"`. */
export function normalizeModelTier(raw?: string | null): ModelTierValue {
  return (raw ?? "").trim().toLowerCase() === "pro" ? "pro" : "fast";
}

/** Refreshes the active runtime model tier (`fast` | `pro`) from the native host. */
export async function refreshModelTier(): Promise<ModelTierValue> {
  try {
    const raw = await resolveSyncOrAsync(AgentBridge.getModelTier());
    const tier = normalizeModelTier(raw);
    modelTier.set(tier);
    return tier;
  } catch {
    return modelTier();
  }
}

/** Switches the active runtime model tier immediately (`fast` -> primary, `pro` -> planner). */
export async function setModelTier(tier: ModelTierValue): Promise<ModelTierValue> {
  const updated = normalizeModelTier(
    await resolveSyncOrAsync(AgentBridge.setModelTier(tier)),
  );
  modelTier.set(updated);
  return updated;
}

/** Toggles between `fast` and `pro` model tiers immediately. */
export async function toggleModelTier(): Promise<ModelTierValue> {
  const next: ModelTierValue = modelTier() === "pro" ? "fast" : "pro";
  return await setModelTier(next);
}

/** Refreshes the sidebar conversation list from native SQLite storage. */
export async function refreshConversations(): Promise<JsConversationSummary[]> {
  try {
    const list = await resolveSyncOrAsync(AgentBridge.listConversations(false));
    conversations.set(list);
    return list;
  } catch {
    return conversations();
  }
}

/** Refreshes the explicit long-term memory list from native SQLite storage. */
export async function refreshMemories(): Promise<JsMemoryRecord[]> {
  try {
    const list = await resolveSyncOrAsync(AgentBridge.listMemories());
    memories.set(list);
    return list;
  } catch {
    return memories();
  }
}

/** Inserts or updates a long-term memory via native bridge and refreshes reactive state. */
export async function upsertMemory(
  input: JsUpsertMemoryInput,
): Promise<JsMemoryRecord> {
  const saved = await resolveSyncOrAsync(AgentBridge.upsertMemory(input));
  await refreshMemories();
  return saved;
}

/** Updates an existing long-term memory by id (clearing tainted flag by default) and refreshes state. */
export async function updateMemory(
  input: JsUpdateMemoryInput,
): Promise<JsMemoryRecord> {
  const updated = await resolveSyncOrAsync(AgentBridge.updateMemory(input));
  await refreshMemories();
  return updated;
}

/** Deletes a long-term memory by id or key and refreshes state. */
export async function deleteMemory(idOrKey: string): Promise<boolean> {
  const deleted = await resolveSyncOrAsync(AgentBridge.deleteMemory(idOrKey));
  await refreshMemories();
  return deleted;
}

/** Clears all long-term memories and refreshes state. */
export async function clearMemories(): Promise<number> {
  const cleared = await resolveSyncOrAsync(AgentBridge.clearMemories());
  await refreshMemories();
  return cleared;
}

/** Converts persisted `JsPttKeySetting` into native `PttBindingInput`. */
export function pttKeySettingToBindingInput(
  binding: JsPttKeySetting,
): PttBindingInput {
  if (binding.kind === "combo") {
    return {
      kind: "combo",
      modifier: null,
      modifiers: [...binding.modifiers],
      key: binding.key?.trim() || "Space",
    };
  }
  return {
    kind: "single_modifier",
    modifier: binding.modifier?.trim() || "right_alt_option",
    modifiers: null,
    key: null,
  };
}

/** Structural equality check for persisted `JsPttKeySetting` values. */
export function arePttBindingsEqual(
  a: JsPttKeySetting,
  b: JsPttKeySetting,
): boolean {
  if (a.kind !== b.kind) return false;
  if ((a.modifier ?? null) !== (b.modifier ?? null)) return false;
  if ((a.key ?? null) !== (b.key ?? null)) return false;
  if (a.modifiers.length !== b.modifiers.length) return false;
  for (let i = 0; i < a.modifiers.length; i += 1) {
    if (a.modifiers[i] !== b.modifiers[i]) return false;
  }
  return true;
}

/**
 * Syncs persisted `JsPttKeySetting` into the native `Ptt` runtime and refreshes
 * `pttDiagnostics`.
 *
 * Delegates host classification to native `Ptt.configureAndStartDesktop`:
 * - Real desktop hosts (`nsh dev` / `nsh run` / packaged builds) configure and start/hot-reload
 *   global listening on the platform main thread (idempotent when unchanged).
 * - Headless `nsh test` and mock runtimes safely update binding config only without installing
 *   OS keyboard hooks or triggering permission prompts.
 * - Any conflict or permission error is captured into `pttDiagnostics` and never rejects.
 */
export async function syncPttRuntimeFromSettings(
  binding: JsPttKeySetting,
  options?: { autoStart?: boolean },
): Promise<PttStatusSnapshot | null> {
  const autoStart = options?.autoStart ?? true;
  const input = pttKeySettingToBindingInput(binding);
  try {
    const snap = await resolveSyncOrAsync(
      Ptt.configureAndStartDesktop(input, autoStart),
    );
    if (snap) {
      pttDiagnostics.set(snap);
      return snap;
    }
    return null;
  } catch (err) {
    const msg = err instanceof Error ? err.message : String(err);
    try {
      const latest = await resolveSyncOrAsync(Ptt.getStatus());
      if (latest) {
        const merged: PttStatusSnapshot = {
          ...latest,
          lastError: latest.lastError ?? msg,
        };
        pttDiagnostics.set(merged);
        return merged;
      }
    } catch {
      // Ignore secondary diagnostic fetch failure.
    }
    pttDiagnostics.update((prev) =>
      prev ? { ...prev, lastError: prev.lastError ?? msg } : null,
    );
    return null;
  }
}

/** Lightweight refresh of live `VoiceBridge.getVoiceStatus()` without enumerating hardware. */
export async function refreshVoiceStatus(): Promise<JsVoiceStatus | null> {
  try {
    const status = await resolveSyncOrAsync(VoiceBridge.getVoiceStatus());
    if (status) {
      voiceStatus.set(status);
      if (
        speakingBlockId() !== null &&
        !status.ttsActive &&
        status.caption == null &&
        !isSpeechActiveInProjection(untracked(sessionProjection))
      ) {
        speakingBlockId.set(null);
      }
      return status;
    }
  } catch {
    // Ignore when VoiceBridge is unavailable.
  }
  return null;
}

/** Read-only screen capture permission & toggle status refresh (zero OS TCC popups). */
export async function refreshScreenCaptureStatus(): Promise<JsScreenCaptureStatusView | null> {
  try {
    const status = await resolveSyncOrAsync(AgentBridge.getScreenCaptureStatus());
    if (status) {
      screenCaptureStatus.set(status);
      return status;
    }
  } catch {
    // Ignore when bridge is unavailable in isolated unit tests.
  }
  return null;
}

/** Explicitly requests OS Screen Recording permission (called only from Settings button). */
export async function requestScreenCapturePermission(): Promise<JsScreenCaptureStatusView> {
  const status = await resolveSyncOrAsync(
    AgentBridge.requestScreenCapturePermission(),
  );
  screenCaptureStatus.set(status);
  return status;
}

/** Read-only Accessibility (`read_ui`) toggle & three-state OS permission refresh (zero OS popups). */
export async function refreshAccessibilityStatus(): Promise<JsAccessibilityStatusView | null> {
  try {
    const status = await resolveSyncOrAsync(AgentBridge.getAccessibilityStatus());
    if (status) {
      accessibilityStatus.set(status);
      return status;
    }
  } catch {
    // Ignore when bridge is unavailable in isolated unit tests.
  }
  return null;
}

/** Explicitly requests OS Accessibility permission (called only from Settings button). */
export async function requestAccessibilityPermission(): Promise<JsAccessibilityStatusView> {
  const status = await resolveSyncOrAsync(
    AgentBridge.requestAccessibilityPermission(),
  );
  accessibilityStatus.set(status);
  return status;
}

/** Pulls the currently active overlay highlight snapshot from Rust. */
export async function refreshOverlayHighlight(): Promise<JsOverlayHighlight | null> {
  try {
    const current = await resolveSyncOrAsync(AgentBridge.getOverlayHighlight());
    overlayHighlight.set(current ?? null);
    return current ?? null;
  } catch {
    return overlayHighlight();
  }
}

/** Clears any active overlay highlight via Rust and resets local overlay signal immediately. */
export async function clearOverlayHighlight(): Promise<boolean> {
  overlayHighlight.set(null);
  try {
    return Boolean(await resolveSyncOrAsync(AgentBridge.clearOverlayHighlight()));
  } catch {
    return false;
  }
}

/**
 * Subscribes to Rust's event-driven `AgentBridge.subscribeOverlayHighlight` stream
 * (zero polling timers when idle) and returns a cleanup handle.
 */
export function subscribeToOverlayHighlight(): () => void {
  let disposed = false;
  let stopHandle: (() => void) | null = null;

  void refreshOverlayHighlight();

  try {
    const result = AgentBridge.subscribeOverlayHighlight((highlight) => {
      if (disposed) return;
      overlayHighlight.set(highlight ?? null);
    }) as (() => void) | PromiseLike<() => void>;

    if (isPromiseLike<() => void>(result)) {
      void Promise.resolve(result).then((fn) => {
        if (disposed) {
          if (typeof fn === "function") fn();
        } else if (typeof fn === "function") {
          stopHandle = fn;
        }
      });
    } else if (typeof result === "function") {
      stopHandle = result;
    }
  } catch {
    // Ignore if AgentBridge.subscribeOverlayHighlight is unavailable in an isolated unit test.
  }

  return () => {
    disposed = true;
    if (stopHandle) {
      const fn = stopHandle;
      stopHandle = null;
      try {
        fn();
      } catch {
        // Ignore teardown errors.
      }
    }
  };
}

/**
 * Captures a single frame for the Main / QuickAsk composer "Attach Screen" button,
 * storing JPEG bytes in Rust `BlobStore` (zero Base64 over QuickJS) and surfacing
 * the visible Capsule `"已看屏"` privacy badge on success.
 */
/**
 * Formats an inline composer screen-capture failure message using unified 3-state status codes
 * (`os_permission_required` | `disabled_in_app_settings` | `unsupported`).
 */
export function formatComposerScreenCaptureError(
  result: Pick<JsComposerScreenCaptureResult, "status" | "message">,
): string {
  const custom = result.message?.trim();
  if (custom) return custom;
  switch (result.status) {
    case "os_permission_required":
      return "未授予屏幕录制权限，请先在「设置 → Desktop Actions Security」中点击“请求屏幕录制权限”并在系统设置中开启。";
    case "disabled_in_app_settings":
      return "Furifuri 应用设置中的「允许按需看屏」开关处于关闭状态，请在「设置 → Desktop Actions Security」中打开。";
    case "unsupported":
      return "当前操作系统暂不支持按需截屏。";
    default:
      return "无法截取当前屏幕，请检查屏幕录制权限设置。";
  }
}

export async function captureScreenForComposer(): Promise<JsComposerScreenCaptureResult> {
  const result = await resolveSyncOrAsync(AgentBridge.captureScreenForComposer());
  if (result.ok && result.blobId) {
    const dims =
      result.width && result.height ? ` (${result.width}×${result.height})` : "";
    triggerScreenCapturePrivacyNotice(
      `已看屏 · Screen captured${dims}`,
      result.capturedAtMs ?? Date.now(),
    );
    void refreshScreenCaptureStatus();
  }
  return result;
}

/** Refreshes voice status, host audio endpoint transports, PTT diagnostics, screen capture, and accessibility status in parallel. */
export async function refreshVoiceDiagnostics(): Promise<void> {
  await Promise.all([
    refreshVoiceStatus(),
    refreshScreenCaptureStatus(),
    refreshAccessibilityStatus(),
    Promise.resolve()
      .then(() => resolveSyncOrAsync(VoiceBridge.listAudioTransports()))
      .then((transports) => {
        if (Array.isArray(transports)) audioTransports.set(transports);
      })
      .catch(() => {}),
    Promise.resolve()
      .then(() => resolveSyncOrAsync(Ptt.getStatus()))
      .then((diag) => {
        if (diag) pttDiagnostics.set(diag);
      })
      .catch(() => {}),
  ]);
}

/**
 * Stops speech synthesis/playback ONLY (`VoiceBridge.stopSpeech()`), never calling
 * `AgentBridge.interruptTurn` so `InterruptedTurnInfo` stays untouched.
 */
export async function stopSpeechOnly(): Promise<JsVoiceActionResult> {
  speakingBlockId.set(null);
  if (
    !shouldAutoShowCapsule(untracked(sessionProjection)) &&
    untracked(screenCaptureNotice) === null
  ) {
    capsuleAutoSuppressed.set(false);
  }
  let result: JsVoiceActionResult = { accepted: false, reason: "voice_bridge_unavailable" };
  try {
    result = await resolveSyncOrAsync(VoiceBridge.stopSpeech());
  } catch {
    // Ignore when VoiceBridge is stubbed/unavailable.
  }
  voiceStatus.update((prev) => ({
    ...prev,
    ttsActive: false,
    activeSegmentId: null,
    caption: null,
  }));
  return result;
}

/**
 * Requests manual read-aloud of a single message block via `VoiceBridge.speakBlock`.
 * Clicking the currently speaking block toggles it off via `stopSpeechOnly()`.
 */
export async function speakMessageBlock(
  blockId: string,
  text: string,
): Promise<JsVoiceActionResult> {
  if (!blockId.trim() || !text.trim()) {
    return { accepted: false, reason: "empty_block_or_text" };
  }
  if (speakingBlockId() === blockId) {
    return await stopSpeechOnly();
  }
  const result = await resolveSyncOrAsync(VoiceBridge.speakBlock(blockId, text));
  if (result.accepted) {
    capsuleAutoSuppressed.set(false);
    speakingBlockId.set(blockId);
    voiceStatus.update((prev) => ({
      ...prev,
      ttsActive: true,
    }));
    syncAutoCapsuleOnVoiceActivity();
  }
  return result;
}

/** Cancels an active post-speech follow-up listening window via `VoiceBridge.cancelFollowUp`. */
export async function cancelFollowUpWindow(): Promise<JsVoiceActionResult> {
  let result: JsVoiceActionResult = { accepted: false, reason: "voice_bridge_unavailable" };
  try {
    result = await resolveSyncOrAsync(VoiceBridge.cancelFollowUp());
  } catch {
    // Ignore when VoiceBridge is unavailable.
  }
  voiceStatus.update((prev) => ({
    ...prev,
    followUpActive: false,
    followUpExpiresAtMs: null,
  }));
  return result;
}

export type EscapeActionKind =
  | "stop_block_speech"
  | "cancel_follow_up"
  | "interrupt_turn_or_speech"
  | "fallback";

/**
 * Pure priority classification for `<Window>`-scoped `Esc`:
 * 1. Manual block read-aloud without an active LLM turn -> stop speech ONLY (never interruptTurn).
 * 2. Active follow-up window -> cancel follow-up.
 * 3. Active LLM turn or turn speech playback -> stop speech first, then interrupt turn if active.
 * 4. Otherwise -> fallback (close settings drawer / close popup).
 */
export function classifyEscapeAction(
  projection: JsSessionProjection,
  currentSpeakingBlockId: string | null,
): EscapeActionKind {
  const turnActive = isActiveTurnRunning(projection);
  const inputState = (projection.axes?.inputState ?? "off").toLowerCase();
  const speechActive = isSpeechActiveInProjection(projection);

  if (currentSpeakingBlockId !== null && !turnActive) {
    return "stop_block_speech";
  }
  if (inputState === "follow_up") {
    return "cancel_follow_up";
  }
  if (
    inputState === "vad_listening" ||
    inputState === "ptt_listening" ||
    turnActive ||
    speechActive ||
    currentSpeakingBlockId !== null
  ) {
    return "interrupt_turn_or_speech";
  }
  return "fallback";
}

/** Executes the prioritized `<Window>`-scoped `Esc` behavior across Main and QuickAsk. */
export async function handleWindowEscape(options?: {
  onFallback?: () => void;
}): Promise<EscapeActionKind> {
  const projection = sessionProjection();
  const action = classifyEscapeAction(projection, speakingBlockId());

  switch (action) {
    case "stop_block_speech":
      await stopSpeechOnly();
      return action;
    case "cancel_follow_up":
      await cancelFollowUpWindow();
      return action;
    case "interrupt_turn_or_speech": {
      const turnActive = isActiveTurnRunning(projection);
      await stopSpeechOnly();
      if (turnActive) {
        await interruptActiveTurn("user_barge_in");
      }
      return action;
    }
    case "fallback":
      options?.onFallback?.();
      return action;
  }
}

/**
 * Hydrates settings, masked secret status, conversation list, voice diagnostics, and
 * authoritative projection from the native Rust runtime.
 */
export async function hydrateFromNative(): Promise<void> {
  let hydratedPttBinding: JsPttKeySetting | null = null;
  try {
    const loadedSettings = await resolveSyncOrAsync(AgentBridge.getSettings());
    if (loadedSettings) {
      const normalizedSettings: JsSettingsView = {
        ...loadedSettings,
        voice: normalizeVoiceSettings(loadedSettings.voice),
        desktop: normalizeDesktopSettings(loadedSettings.desktop),
        persona: normalizePersonaSettings(loadedSettings.persona),
      };
      appSettings.set(normalizedSettings);
      hydratedPttBinding = normalizedSettings.pttBinding;
      if (normalizedSettings.quickAskShortcut?.trim()) {
        quickAskShortcut.set(normalizedSettings.quickAskShortcut.trim());
      }
      if (normalizedSettings.activeConversationId) {
        activeConversationId.set(normalizedSettings.activeConversationId);
      }
    }
  } catch {
    // Keep default settings if native bridge is stubbed or unavailable.
  }

  const syncedPtt = hydratedPttBinding
    ? await syncPttRuntimeFromSettings(hydratedPttBinding, { autoStart: true })
    : null;

  try {
    const loadedSecret = await resolveSyncOrAsync(AgentBridge.getSecretStatus());
    if (loadedSecret) {
      secretStatus.set(loadedSecret);
    }
  } catch {
    // Keep default unconfigured status.
  }

  const list = await refreshConversations();
  await refreshModelTier();
  await refreshMemories();
  await refreshVoiceDiagnostics();
  await refreshOverlayHighlight();
  if (syncedPtt?.lastError) {
    pttDiagnostics.update((prev) =>
      prev && !prev.lastError
        ? { ...prev, lastError: syncedPtt.lastError }
        : (prev ?? syncedPtt),
    );
  }

  try {
    const snap = await syncProjectionSnapshot();
    if (!activeConversationId()) {
      const fallbackId =
        snap.conversationId ||
        appSettings().activeConversationId ||
        list[0]?.id ||
        null;
      activeConversationId.set(fallbackId);
    }
  } catch {
    // Ignore snapshot fetch failure during isolated tests.
  }
}

/**
 * Applies a live 30Hz `JsUiPatchBatch` emitted by `AgentBridge.subscribePatches`,
 * falling back to `syncProjectionSnapshot()` whenever revision, epoch, or conversationId diverges.
 */
function isCaptionForSpeakingBlock(turnId: string, blockId: string): boolean {
  return turnId === blockId || turnId === `block-${blockId}`;
}

export function handleIncomingPatchBatch(batch: JsUiPatchBatch): void {
  const prev = sessionProjection();
  const prevSpeechActive = isSpeechActiveInProjection(prev);
  const prevInputState = (prev.axes?.inputState ?? "off").toLowerCase();
  const next = applyClientPatchBatch(prev, batch);
  if (next) {
    sessionProjection.set(next);
    syncVoiceLiveSessionState(next.liveSessionState);
    if (next.conversationId) {
      activeConversationId.set(next.conversationId);
    }

    const nextSpeechActive = isSpeechActiveInProjection(next);
    const nextInputState = (next.axes?.inputState ?? "off").toLowerCase();
    const hasTurnStarted = batch.ops.some((op) => op.op === "turn_started");

    const activeSpeakingBlock = speakingBlockId();
    if (activeSpeakingBlock !== null) {
      const shouldClearSpeakingBlock =
        (prevSpeechActive && !nextSpeechActive) ||
        batch.ops.some(
          (op) =>
            op.op === "turn_started" ||
            (op.op === "speech_caption_cleared" &&
              (!nextSpeechActive ||
                isCaptionForSpeakingBlock(op.turnId, activeSpeakingBlock))) ||
            (op.op === "state_axes_updated" && !nextSpeechActive),
        ) ||
        next.activeTurnId != null ||
        nextInputState !== "off" ||
        (next.speechCaption != null &&
          !isCaptionForSpeakingBlock(
            next.speechCaption.turnId,
            activeSpeakingBlock,
          ));

      if (shouldClearSpeakingBlock) {
        speakingBlockId.set(null);
      }
    }

    const prevApprovalId = getPendingApprovalId(prev);
    const nextApprovalId = getPendingApprovalId(next);
    const newApprovalArrived =
      nextApprovalId !== null && nextApprovalId !== prevApprovalId;
    const newCaptureStarted =
      prevInputState === "off" &&
      (nextInputState === "ptt_listening" || nextInputState === "vad_listening");
    if (
      hasTurnStarted ||
      newCaptureStarted ||
      newApprovalArrived ||
      (!shouldAutoShowCapsule(next) &&
        speakingBlockId() === null &&
        screenCaptureNotice() === null)
    ) {
      capsuleAutoSuppressed.set(false);
    }

    const speechCaptionChanged = batch.ops.some(
      (op) =>
        op.op === "speech_caption_updated" ||
        op.op === "set_caption" ||
        op.op === "speech_caption_cleared",
    );
    if (speechCaptionChanged || prevSpeechActive !== nextSpeechActive) {
      void refreshVoiceStatus();
    }

    // Surface visible Capsule "已看屏 · Screen captured" privacy badge whenever the
    // `capture_screen` tool completes with `status: "ok"`.
    for (const op of batch.ops) {
      if (
        (op.op === "block_meta_updated" || op.op === "block_started") &&
        op.meta?.metaType === "tool_call" &&
        op.meta.toolName === "capture_screen" &&
        op.meta.status === "succeeded" &&
        op.meta.resultJson
      ) {
        try {
          const parsed = JSON.parse(op.meta.resultJson) as {
            status?: string;
            width_px?: number;
            height_px?: number;
            captured_at_ms?: number;
          };
          if (parsed?.status === "ok") {
            const dims =
              parsed.width_px && parsed.height_px
                ? ` (${parsed.width_px}×${parsed.height_px})`
                : "";
            triggerScreenCapturePrivacyNotice(
              `已看屏 · Screen captured${dims}`,
              parsed.captured_at_ms ?? Date.now(),
            );
            void refreshScreenCaptureStatus();
          }
        } catch {
          // Ignore malformed JSON in test fixtures.
        }
      }
    }

    syncAutoCapsuleOnVoiceActivity(next);
  } else {
    void syncProjectionSnapshot();
  }

  lastPatchStats.update((prev) => ({
    batches: prev.batches + 1,
    coalescedDeltas: prev.coalescedDeltas + batch.coalescedDeltaCount,
    droppedStale: prev.droppedStale + batch.droppedStaleCount,
  }));

  const turnFinished = batch.ops.some(
    (op) => op.op === "turn_completed" || op.op === "turn_interrupted",
  );
  if (turnFinished) {
    void refreshConversations();
  }
}

/**
 * Subscribes to Rust's 30Hz `AgentBridge.subscribePatches` stream and returns a cleanup handle.
 * Always invoke the returned disposer in `cleanup()` so headless `nsh test` never hangs.
 */
export function subscribeToAgentPatches(): () => void {
  let disposed = false;
  let stopHandle: (() => void) | null = null;

  try {
    const result = AgentBridge.subscribePatches((batch) => {
      if (disposed) return;
      handleIncomingPatchBatch(batch);
    }) as (() => void) | PromiseLike<() => void>;

    if (isPromiseLike<() => void>(result)) {
      void Promise.resolve(result).then((fn) => {
        if (disposed) {
          if (typeof fn === "function") fn();
        } else if (typeof fn === "function") {
          stopHandle = fn;
        }
      });
    } else if (typeof result === "function") {
      stopHandle = result;
    }
  } catch {
    // Ignore if AgentBridge.subscribePatches is unavailable in an isolated test.
  }

  return () => {
    disposed = true;
    if (stopHandle) {
      const fn = stopHandle;
      stopHandle = null;
      try {
        fn();
      } catch {
        // Ignore teardown errors.
      }
    }
  };
}

/**
 * Flushes any due (or forced) 30Hz patch batch from Rust and applies it to TSX state.
 * Falls back to `syncProjectionSnapshot()` if client revision diverged.
 */
export async function drainCoalescedPatches(
  force = false,
  nowMs?: number,
): Promise<JsUiPatchBatch | null> {
  const batch = await resolveSyncOrAsync(
    force
      ? UiBridge.flushPatches(nowMs ?? null)
      : UiBridge.flushIfDue(nowMs ?? null),
  );
  if (!batch) return null;

  handleIncomingPatchBatch(batch);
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
  await drainCoalescedPatches(true, nowMs + 40);
}

function mapAttachmentChipsToParts(
  attachments: AttachmentChipItem[],
): JsAttachmentPartInput[] {
  return attachments.map((item) => {
    if (item.kind === "image" && item.blobId) {
      return {
        kind: "image_blob",
        blobId: item.blobId,
        mime: item.mime,
        width: item.width ?? null,
        height: item.height ?? null,
        byteLen: item.byteLen,
        fileName: item.name,
      };
    }
    if (item.blobId) {
      return {
        kind: "file_blob",
        blobId: item.blobId,
        mime: item.mime,
        byteLen: item.byteLen,
        fileName: item.name,
      };
    }
    return {
      kind: "context_ref",
      label: item.path || item.name,
      fileName: item.name,
    };
  });
}

export interface SendUserTurnOptions {
  text: string;
  attachments?: AttachmentChipItem[];
  provenance?:
    | "user_typed"
    | "user_voice"
    | "user_paste"
    | "user_file_drop"
    | "quick_ask";
  concurrencyPolicy?: "interrupt" | "queue" | "background";
  foreground?: JsForegroundContext | null;
  conversationId?: string | null;
}

/**
 * Submits a multimodal user turn to the live Rust `AgentRuntime` via `AgentBridge.sendTurn`.
 */
export async function sendUserTurn(
  options: SendUserTurnOptions,
): Promise<JsSendTurnAck | null> {
  const trimmed = options.text.trim();
  const items = options.attachments ?? [];
  if (!trimmed && items.length === 0) return null;

  const policy = options.concurrencyPolicy ?? "interrupt";
  if (policy === "interrupt" && speakingBlockId() !== null) {
    await stopSpeechOnly();
  }

  await finalizeOpenProbeTurn(Date.now());

  const parts = mapAttachmentChipsToParts(items);
  const ack = await resolveSyncOrAsync(
    AgentBridge.sendTurn({
      conversationId: options.conversationId ?? activeConversationId() ?? null,
      text: options.text,
      attachments: parts.length > 0 ? parts : null,
      provenance: options.provenance ?? "user_typed",
      concurrencyPolicy: policy,
      foreground: options.foreground ?? null,
    }),
  );

  if (ack.conversationId) {
    activeConversationId.set(ack.conversationId);
  }
  capsuleSubtitle.set(trimmed || `${items.length} attachment(s) sent`);
  void refreshConversations();
  return ack;
}

/** Interrupts the active agent turn with transactional closure. */
export async function interruptActiveTurn(
  reason: "user_barge_in" | "user_cancel" | "app_quit" | "superseded" = "user_barge_in",
  turnId?: string | null,
): Promise<JsInterruptTurnResult> {
  const result = await resolveSyncOrAsync(
    AgentBridge.interruptTurn({
      conversationId: activeConversationId() ?? null,
      turnId: turnId ?? sessionProjection().activeTurnId ?? null,
      reason,
    }),
  );
  void refreshConversations();
  return result;
}

/** Resolves a pending tool approval card (`approved` or `denied`). */
export async function resolveApproval(
  decision: JsApprovalDecisionInput,
): Promise<JsApprovalDecisionResult> {
  return await resolveSyncOrAsync(AgentBridge.resolveApproval(decision));
}

/** Creates a new conversation, activates it, hydrates projection, and refreshes the list. */
export async function createConversation(
  title?: string | null,
): Promise<JsConversationSummary> {
  if (speakingBlockId() !== null) {
    await stopSpeechOnly();
  }
  const summary = await resolveSyncOrAsync(
    AgentBridge.createConversation(title ?? null),
  );
  activeConversationId.set(summary.id);
  await syncProjectionSnapshot();
  await refreshConversations();
  return summary;
}

/** Switches active conversation, hydrates projection history, and refreshes the list. */
export async function switchConversation(
  conversationId: string,
): Promise<JsSessionProjection> {
  if (speakingBlockId() !== null) {
    await stopSpeechOnly();
  }
  const projection = await resolveSyncOrAsync(
    AgentBridge.switchConversation(conversationId),
  );
  sessionProjection.set(projection);
  syncVoiceLiveSessionState(projection.liveSessionState);
  activeConversationId.set(conversationId);
  syncAutoCapsuleOnVoiceActivity(projection);
  await refreshConversations();
  return projection;
}

/** Renames a conversation and refreshes the sidebar list. */
export async function renameConversation(
  conversationId: string,
  title: string,
): Promise<JsConversationSummary> {
  const updated = await resolveSyncOrAsync(
    AgentBridge.renameConversation(conversationId, title),
  );
  await refreshConversations();
  return updated;
}

/** Deletes a conversation, syncs fallback projection, and refreshes the sidebar list. */
export async function deleteConversation(
  conversationId: string,
): Promise<boolean> {
  if (speakingBlockId() !== null) {
    await stopSpeechOnly();
  }
  const removed = await resolveSyncOrAsync(
    AgentBridge.deleteConversation(conversationId),
  );
  if (removed) {
    const snap = await syncProjectionSnapshot();
    const list = await refreshConversations();
    const nextActive = snap.conversationId || list[0]?.id || null;
    activeConversationId.set(nextActive);
  }
  return removed;
}

/** Persists updated non-secret settings and syncs reactive store & shortcut/badge/PTT state. */
export async function saveSettings(
  next: JsSettingsView,
): Promise<JsSettingsView> {
  const prevSettings = appSettings();
  const prevBadge = prevSettings.showL0Badge;
  const prevPttBinding = prevSettings.pttBinding;
  const prevTtsBackend = prevSettings.voice?.ttsBackend;
  const prevVoiceTransportMode = prevSettings.voice?.voiceTransportMode;
  const payload: JsSettingsView = {
    ...next,
    provider: { ...next.provider },
    pttBinding: {
      ...next.pttBinding,
      modifiers: [...next.pttBinding.modifiers],
    },
    voice: normalizeVoiceSettings(
      next.voice
        ? {
            ...normalizeVoiceSettings(prevSettings.voice),
            ...next.voice,
            voiceTransportMode:
              next.voice.voiceTransportMode ??
              normalizeVoiceSettings(prevSettings.voice).voiceTransportMode,
            liveModel:
              next.voice.liveModel ??
              normalizeVoiceSettings(prevSettings.voice).liveModel,
            liveIdleSleepSecs:
              next.voice.liveIdleSleepSecs ??
              normalizeVoiceSettings(prevSettings.voice).liveIdleSleepSecs,
            liveHandsFreeSilenceSecs:
              next.voice.liveHandsFreeSilenceSecs ??
              normalizeVoiceSettings(prevSettings.voice).liveHandsFreeSilenceSecs,
          }
        : prevSettings.voice,
    ),
    desktop: normalizeDesktopSettings(
      next.desktop
        ? {
            ...normalizeDesktopSettings(prevSettings.desktop),
            ...next.desktop,
            approvalMode:
              next.desktop.approvalMode ??
              normalizeDesktopSettings(prevSettings.desktop).approvalMode,
          }
        : prevSettings.desktop,
    ),
    persona: normalizePersonaSettings(next.persona ?? prevSettings.persona),
  };
  const saved = await resolveSyncOrAsync(AgentBridge.saveSettings(payload));
  const normalizedSaved: JsSettingsView = {
    ...saved,
    voice: normalizeVoiceSettings(saved.voice),
    desktop: normalizeDesktopSettings(saved.desktop),
    persona: normalizePersonaSettings(saved.persona),
  };
  appSettings.set(normalizedSaved);
  if (
    normalizedSaved.quickAskShortcut?.trim() &&
    normalizedSaved.quickAskShortcut !== quickAskShortcut()
  ) {
    quickAskShortcut.set(normalizedSaved.quickAskShortcut.trim());
  }
  if (!prevBadge && normalizedSaved.showL0Badge) {
    capsuleBadgeDismissed.set(false);
  }
  const currentPttDiag = pttDiagnostics();
  const shouldSyncPtt =
    !arePttBindingsEqual(prevPttBinding, normalizedSaved.pttBinding) ||
    Boolean(currentPttDiag?.conflictError || currentPttDiag?.lastError) ||
    !currentPttDiag?.running;
  if (shouldSyncPtt) {
    await syncPttRuntimeFromSettings(normalizedSaved.pttBinding, {
      autoStart: true,
    });
  }
  if (
    prevTtsBackend !== normalizedSaved.voice?.ttsBackend ||
    prevVoiceTransportMode !== normalizedSaved.voice?.voiceTransportMode
  ) {
    void refreshVoiceStatus();
  }
  void refreshScreenCaptureStatus();
  void refreshAccessibilityStatus();
  return normalizedSaved;
}

/** Updates and persists the 3-mode output safety valve (`auto` / `silent` / `voice_first`). */
export async function setOutputSafetyMode(
  mode: OutputSafetyModeValue,
): Promise<JsSettingsView> {
  const current = appSettings();
  return await saveSettings({
    ...current,
    provider: { ...current.provider },
    pttBinding: {
      ...current.pttBinding,
      modifiers: [...current.pttBinding.modifiers],
    },
    voice: normalizeVoiceSettings(current.voice),
    desktop: normalizeDesktopSettings(current.desktop),
    persona: normalizePersonaSettings(current.persona),
    outputSafetyMode: mode,
  });
}

/** Updates the QuickAsk global shortcut signal and persists it via `saveSettings`. */
export async function setQuickAskShortcut(
  shortcut: string,
): Promise<JsSettingsView | null> {
  const trimmed = shortcut.trim();
  if (!trimmed) return null;
  quickAskShortcutStatus.set("pending");
  quickAskShortcutWarning.set(null);
  quickAskShortcut.set(trimmed);

  const current = appSettings();
  try {
    return await saveSettings({
      ...current,
      provider: { ...current.provider },
      pttBinding: {
        ...current.pttBinding,
        modifiers: [...current.pttBinding.modifiers],
      },
      voice: normalizeVoiceSettings(current.voice),
      desktop: normalizeDesktopSettings(current.desktop),
      persona: normalizePersonaSettings(current.persona),
      quickAskShortcut: trimmed,
    });
  } catch {
    return null;
  }
}

/** Stores a provider API key in the native secret store and updates masked status. */
export async function saveApiKey(apiKey: string): Promise<JsSecretStatusView> {
  const updated = await resolveSyncOrAsync(AgentBridge.setApiKey(apiKey));
  secretStatus.set(updated);
  return updated;
}

/** Clears the stored provider API key and updates masked status. */
export async function clearApiKey(): Promise<JsSecretStatusView> {
  const updated = await resolveSyncOrAsync(AgentBridge.clearApiKey());
  secretStatus.set(updated);
  return updated;
}

/** Executes an asynchronous provider connectivity probe. */
export async function testConnectivity(
  model?: string | null,
): Promise<JsConnectivityResult> {
  return await AgentBridge.testConnectivity(model ?? null);
}

/**
 * Legacy helper preserved for dev tooling compatibility; routes through `sendUserTurn`.
 */
export async function commitPromptTurn(
  promptText: string,
  attachments: AttachmentChipItem[] = [],
  source: "main" | "quick-ask" = "main",
): Promise<void> {
  await sendUserTurn({
    text: promptText,
    attachments,
    provenance: source === "quick-ask" ? "quick_ask" : "user_typed",
  });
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
