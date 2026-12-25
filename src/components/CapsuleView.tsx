import {
  type Accessor,
  computed,
  effect,
  linkedSignal,
  Text,
  untracked,
  View,
} from "nsh";
import type {
  AudioMeterSnapshot,
  JsApprovalDecisionInput,
  JsBackgroundTaskSnapshot,
  JsSpeechCaptionSnapshot,
  JsStateAxesSnapshot,
} from "furifuri-native";

export interface CapsulePendingApprovalView {
  requestId: string;
  toolName: string;
  summary: string;
  argsJson?: string;
  isBackground?: boolean;
  taskLabel?: string | null;
  riskReason?: string | null;
  taintedTriggered?: boolean;
  allowAppForTurn?: boolean;
  targetAppLabel?: string | null;
}

export interface CapsuleScreenCaptureNotice {
  capturedAtMs: number;
  summary?: string | null;
  token?: number;
}

/** Default 500ms accidental-click protection window for Capsule approval buttons (Sunna P0-1). */
export const CAPSULE_APPROVAL_CLICK_GUARD_MS = 500;

export type MaybeAccessor<T> = T | Accessor<T>;

function readMaybe<T>(value: MaybeAccessor<T>): T {
  return typeof value === "function" ? (value as Accessor<T>)() : value;
}

export interface CapsuleVisualState {
  phase: string;
  label: string;
  dotColorClass: string;
  borderColorClass: string;
  pulsing: boolean;
  canInterrupt: boolean;
  detailSummary: string;
}

/**
 * Pure priority derivation mirroring Rust `furifuri_core::derive_companion_phase`
 * so the Capsule never displays "Idle" while capturing, speaking, running tools,
 * streaming, thinking, or awaiting approval.
 */
export function deriveCompanionPhaseFromAxes(
  axes?: JsStateAxesSnapshot | null,
  explicitPhase?: string | null,
): string {
  if (explicitPhase && explicitPhase.trim().length > 0) {
    return explicitPhase.trim().toLowerCase();
  }
  if (!axes) {
    return "idle";
  }

  const input = (axes.inputState || "off").toLowerCase();
  const run = (axes.runState || "idle").toLowerCase();
  const speech = (axes.speechState || "silent").toLowerCase();

  if (input === "ptt_listening" || input === "vad_listening") {
    return "listening";
  }
  if (input === "finalizing") {
    return "finalizing";
  }
  if (run === "awaiting_approval") {
    return "awaiting_approval";
  }
  if (speech === "speaking") {
    return "speaking";
  }
  if (run === "tool_running") {
    return "tool_running";
  }
  if (run === "streaming") {
    return "streaming";
  }
  if (run === "thinking") {
    return "thinking";
  }
  if (speech === "synthesizing") {
    return "speaking";
  }
  if (input === "follow_up") {
    return "follow_up";
  }
  if (run === "error") {
    return "error";
  }
  if (axes.companionPhase && axes.companionPhase.trim().length > 0) {
    return axes.companionPhase.trim().toLowerCase();
  }
  return "idle";
}

/** Derives color, copy, pulse indicator, and barge-in affordance from state axes + phase. */
export function deriveCapsuleVisualState(
  axes?: JsStateAxesSnapshot | null,
  explicitPhase?: string | null,
): CapsuleVisualState {
  const phase = deriveCompanionPhaseFromAxes(axes, explicitPhase);

  const details: string[] = [];
  if (axes) {
    if (axes.runningToolIds.length > 0) {
      details.push(`tools: ${axes.runningToolIds.length}`);
    }
    if (axes.awaitingApprovalId) {
      details.push(`approval: ${axes.awaitingApprovalId}`);
    }
    if (axes.speechState === "muted") {
      details.push("muted");
    }
    if (axes.backgroundTasks.length > 0) {
      details.push(`tasks: ${axes.backgroundTasks.length}`);
    }
    if (axes.errorMessage) {
      details.push(axes.errorMessage);
    }
  }

  const activeByAxes = Boolean(
    axes &&
      (axes.inputState !== "off" ||
        axes.runState === "thinking" ||
        axes.runState === "streaming" ||
        axes.runState === "tool_running" ||
        axes.runState === "awaiting_approval" ||
        axes.speechState === "speaking" ||
        axes.speechState === "synthesizing"),
  );

  switch (phase) {
    case "listening":
      return {
        phase,
        label: "Listening",
        dotColorClass: "bg-emerald-500",
        borderColorClass: "border-emerald-500/50",
        pulsing: true,
        canInterrupt: true,
        detailSummary: details.join(" · ") || "Voice capture active",
      };
    case "finalizing":
      return {
        phase,
        label: "Finalizing",
        dotColorClass: "bg-teal-500",
        borderColorClass: "border-teal-500/50",
        pulsing: true,
        canInterrupt: true,
        detailSummary: details.join(" · ") || "Finalizing transcript",
      };
    case "follow_up":
      return {
        phase,
        label: "Follow-up",
        dotColorClass: "bg-emerald-400",
        borderColorClass: "border-emerald-400/50",
        pulsing: true,
        canInterrupt: true,
        detailSummary: details.join(" · ") || "Listening for follow-up",
      };
    case "thinking":
      return {
        phase,
        label: "Thinking",
        dotColorClass: "bg-amber-500",
        borderColorClass: "border-amber-500/50",
        pulsing: true,
        canInterrupt: true,
        detailSummary: details.join(" · ") || "Reasoning",
      };
    case "streaming":
      return {
        phase,
        label: "Streaming",
        dotColorClass: "bg-sky-500",
        borderColorClass: "border-sky-500/50",
        pulsing: true,
        canInterrupt: true,
        detailSummary: details.join(" · ") || "Generating response",
      };
    case "tool_running":
      return {
        phase,
        label: "Running Tool",
        dotColorClass: "bg-violet-500",
        borderColorClass: "border-violet-500/50",
        pulsing: true,
        canInterrupt: true,
        detailSummary: details.join(" · ") || "Executing tool call",
      };
    case "awaiting_approval":
      return {
        phase,
        label: "Approval Needed",
        dotColorClass: "bg-orange-500",
        borderColorClass: "border-orange-500/60",
        pulsing: true,
        canInterrupt: true,
        detailSummary: details.join(" · ") || "Waiting for user decision",
      };
    case "speaking":
      return {
        phase,
        label: "Speaking",
        dotColorClass: "bg-sky-500",
        borderColorClass: "border-sky-500/50",
        pulsing: true,
        canInterrupt: true,
        detailSummary: details.join(" · ") || "Playing voice response",
      };
    case "error":
      return {
        phase,
        label: "Error",
        dotColorClass: "bg-destructive",
        borderColorClass: "border-destructive/60",
        pulsing: false,
        canInterrupt: activeByAxes,
        detailSummary: details.join(" · ") || "Turn failed",
      };
    case "idle":
    default:
      return {
        phase: "idle",
        label: "Idle",
        dotColorClass: "bg-muted-foreground",
        borderColorClass: "border-border/80",
        pulsing: false,
        canInterrupt: activeByAxes,
        detailSummary: details.join(" · ") || "Standing by",
      };
  }
}

export interface AudioMeterBarsState {
  active: boolean;
  source: "in" | "out" | "idle";
  level: number;
  heights: readonly [number, number, number, number];
}

export interface CapsuleCaptionDisplay {
  text: string;
  badge: string | null;
  source: "draft" | "caption" | "subtitle";
}

const METER_BAR_WEIGHTS = [0.55, 1.0, 0.85, 0.65] as const;

/**
 * Computes 4 compact capsule audio level bar heights (in px) from a 25Hz `AudioMeterSnapshot`.
 * Uses `inRms` while capturing, `outRms` while playing, and converges quietly to 3px when idle.
 */
export function computeAudioMeterBars(
  meter?: AudioMeterSnapshot | null,
): AudioMeterBarsState {
  if (!meter) {
    return { active: false, source: "idle", level: 0, heights: [3, 3, 3, 3] };
  }
  if (meter.capturing) {
    const level = Math.min(1, Math.max(0, meter.inRms * 3.0));
    const heights = METER_BAR_WEIGHTS.map((w) =>
      Math.max(4, Math.round(4 + level * w * 12)),
    ) as unknown as readonly [number, number, number, number];
    return { active: true, source: "in", level, heights };
  }
  if (meter.playing) {
    const level = Math.min(1, Math.max(0, meter.outRms * 3.0));
    const heights = METER_BAR_WEIGHTS.map((w) =>
      Math.max(4, Math.round(4 + level * w * 12)),
    ) as unknown as readonly [number, number, number, number];
    return { active: true, source: "out", level, heights };
  }
  return { active: false, source: "idle", level: 0, heights: [3, 3, 3, 3] };
}

/**
 * Returns true when the user configured `"gemini"` TTS, yet the live runtime automatically
 * fell back to `"os_native"` (e.g. transient rate limit, timeout, or network outage).
 */
export function isTtsFallbackActive(
  configuredBackend?: string | null,
  activeBackend?: string | null,
): boolean {
  return (
    (configuredBackend ?? "").trim().toLowerCase() === "gemini" &&
    (activeBackend ?? "").trim().toLowerCase() === "os_native"
  );
}

/** Formats speech caption `kind` / `mode` into a compact micro-badge label. */
export function formatCaptionBadge(
  caption?: JsSpeechCaptionSnapshot | null,
): string | null {
  if (!caption) return null;
  const kind = (caption.kind || "").toLowerCase();
  const mode = (caption.mode || "").toLowerCase();
  if (kind === "tail_summary" || mode === "tail_summary") return "Tail";
  if (kind === "bridge") return "Bridge";
  if (kind === "status_hint") return "Status";
  return "Speaking";
}

/**
 * Prioritizes live L1 subtitle display:
 * 1. Active voice capture (`ptt_listening` / `vad_listening` / `finalizing`) -> `draftText` (`Live`)
 * 2. Active speech playback caption -> `speechCaption.text` (`Tail` / `Bridge` / `Status` / `Speaking`)
 * 3. Any non-empty `draftText` -> `draftText` (`Live`)
 * 4. Fallback `subtitle` or `detailSummary`
 */
export function deriveCapsuleCaptionDisplay(input: {
  axes?: JsStateAxesSnapshot | null;
  draftText?: string | null;
  speechCaption?: JsSpeechCaptionSnapshot | null;
  subtitle?: string | null;
  fallback: string;
}): CapsuleCaptionDisplay {
  const inputState = (input.axes?.inputState ?? "off").toLowerCase();
  const recording =
    inputState === "ptt_listening" ||
    inputState === "vad_listening" ||
    inputState === "finalizing";
  const trimmedDraft = (input.draftText ?? "").trim();
  const trimmedCaption = (input.speechCaption?.text ?? "").trim();

  if (recording && trimmedDraft.length > 0) {
    return { text: trimmedDraft, badge: "Live", source: "draft" };
  }
  if (trimmedCaption.length > 0 && input.speechCaption) {
    return {
      text: trimmedCaption,
      badge: formatCaptionBadge(input.speechCaption),
      source: "caption",
    };
  }
  if (trimmedDraft.length > 0) {
    return { text: trimmedDraft, badge: "Live", source: "draft" };
  }
  const trimmedSubtitle = (input.subtitle ?? "").trim();
  return {
    text: trimmedSubtitle || input.fallback,
    badge: null,
    source: "subtitle",
  };
}

/** Formats follow-up remaining milliseconds as a short seconds countdown (e.g. `"6s"`). */
export function formatFollowUpCountdown(remainingMs?: number | null): string | null {
  if (remainingMs === null || remainingMs === undefined || !Number.isFinite(remainingMs)) {
    return null;
  }
  const clamped = Math.max(0, remainingMs);
  const seconds = Math.ceil(clamped / 1000);
  return `${seconds}s`;
}

export interface CapsuleLiveBadgeView {
  state: string;
  label: string;
  containerClass: string;
  textClass: string;
  dotClass: string;
}

/**
 * Derives the restrained compact Live transport status badge shown in Capsule when
 * `voiceTransportMode === "live"`. Returns `null` in Cascade mode.
 */
export function deriveLiveStatusBadge(
  voiceTransportMode?: string | null,
  liveSessionState?: string | null,
  axes?: JsStateAxesSnapshot | null,
): CapsuleLiveBadgeView | null {
  if ((voiceTransportMode ?? "").trim().toLowerCase() !== "live") {
    return null;
  }
  const state = (liveSessionState ?? "disconnected").trim().toLowerCase();
  const inputState = (axes?.inputState ?? "off").trim().toLowerCase();

  switch (state) {
    case "fallback":
      return {
        state,
        label: "已回退级联",
        containerClass:
          "flex-row items-center gap-1 px-1.5 py-0.5 rounded bg-amber-500/15 border border-amber-500/40",
        textClass: "text-amber-600 text-[10px] font-medium",
        dotClass: "w-1.5 h-1.5 rounded-full bg-amber-500",
      };
    case "connecting":
    case "reconnecting":
      return {
        state,
        label: "Live 连接中",
        containerClass:
          "flex-row items-center gap-1 px-1.5 py-0.5 rounded bg-sky-500/15 border border-sky-500/40",
        textClass: "text-sky-600 text-[10px] font-medium",
        dotClass: "w-1.5 h-1.5 rounded-full bg-sky-500",
      };
    case "speaking":
      return {
        state,
        label: "Live 播报",
        containerClass:
          "flex-row items-center gap-1 px-1.5 py-0.5 rounded bg-sky-500/15 border border-sky-500/40",
        textClass: "text-sky-600 text-[10px] font-medium",
        dotClass: "w-1.5 h-1.5 rounded-full bg-sky-500",
      };
    case "listening":
      if (inputState === "vad_listening") {
        return {
          state: "hands_free",
          label: "Live 免提",
          containerClass:
            "flex-row items-center gap-1 px-1.5 py-0.5 rounded bg-emerald-500/15 border border-emerald-500/40",
          textClass: "text-emerald-600 text-[10px] font-medium",
          dotClass: "w-1.5 h-1.5 rounded-full bg-emerald-500",
        };
      }
      return {
        state,
        label: "Live 聆听",
        containerClass:
          "flex-row items-center gap-1 px-1.5 py-0.5 rounded bg-emerald-500/15 border border-emerald-500/40",
        textClass: "text-emerald-600 text-[10px] font-medium",
        dotClass: "w-1.5 h-1.5 rounded-full bg-emerald-500",
      };
    case "ready":
      return {
        state,
        label: "Live 在线",
        containerClass:
          "flex-row items-center gap-1 px-1.5 py-0.5 rounded bg-teal-500/15 border border-teal-500/40",
        textClass: "text-teal-600 text-[10px] font-medium",
        dotClass: "w-1.5 h-1.5 rounded-full bg-teal-500",
      };
    case "sleeping":
    case "disconnected":
    default:
      return {
        state: "sleeping",
        label: "Live 休眠",
        containerClass:
          "flex-row items-center gap-1 px-1.5 py-0.5 rounded bg-muted border border-border/70",
        textClass: "text-muted-foreground text-[10px] font-medium",
        dotClass: "w-1.5 h-1.5 rounded-full bg-muted-foreground",
      };
  }
}

/** Formats active background task count into a compact badge label (e.g. `"后台 1 项"`). */
export function formatActiveBackgroundTaskBadge(
  tasks?: readonly JsBackgroundTaskSnapshot[] | null,
): string | null {
  const count = tasks?.length ?? 0;
  if (count <= 0) return null;
  return `后台 ${count} 项`;
}

export interface CapsuleViewProps {
  axes?: MaybeAccessor<JsStateAxesSnapshot | null | undefined>;
  companionPhase?: MaybeAccessor<string | null | undefined>;
  subtitle?: MaybeAccessor<string | null | undefined>;
  expanded?: MaybeAccessor<boolean>;
  platformLabel?: MaybeAccessor<string | null | undefined>;
  audioMeter?: MaybeAccessor<AudioMeterSnapshot | null | undefined>;
  draftText?: MaybeAccessor<string | null | undefined>;
  speechCaption?: MaybeAccessor<JsSpeechCaptionSnapshot | null | undefined>;
  ttsFallbackActive?: MaybeAccessor<boolean | null | undefined>;
  voiceTransportMode?: MaybeAccessor<string | null | undefined>;
  liveSessionState?: MaybeAccessor<string | null | undefined>;
  activeBackgroundTasks?: MaybeAccessor<
    readonly JsBackgroundTaskSnapshot[] | null | undefined
  >;
  followUpRemainingMs?: MaybeAccessor<number | null | undefined>;
  screenCaptureNotice?: MaybeAccessor<CapsuleScreenCaptureNotice | null | undefined>;
  pendingApproval?: MaybeAccessor<CapsulePendingApprovalView | null | undefined>;
  approvalGuardMs?: MaybeAccessor<number | null | undefined>;
  onResolveApproval?: (decision: JsApprovalDecisionInput) => void | Promise<void>;
  onToggleExpand?: () => void;
  onOpenMain?: () => void;
  onInterrupt?: () => void;
  onStopSpeech?: () => void;
  onCancelFollowUp?: () => void;
  onClose?: () => void;
  testID?: string;
}

/**
 * Pure presentation component for the L1 floating Capsule window.
 * Derives visual status color, label, pulsing indicator, dynamic 25Hz audio level bars,
 * prioritized draft/speech captions, follow-up countdown, and one-click stop/barge-in
 * affordances from orthogonal `JsStateAxesSnapshot` + voice state.
 */
export function CapsuleView(props: CapsuleViewProps) {
  const currentAxes = () => (props.axes !== undefined ? readMaybe(props.axes) : null);
  const currentPhaseProp = () =>
    props.companionPhase !== undefined ? readMaybe(props.companionPhase) : null;
  const isExpanded = () => (props.expanded !== undefined ? readMaybe(props.expanded) : false);
  const currentMeter = () =>
    props.audioMeter !== undefined ? readMaybe(props.audioMeter) : null;
  const currentDraft = () =>
    props.draftText !== undefined ? readMaybe(props.draftText) : null;
  const currentCaption = () =>
    props.speechCaption !== undefined ? readMaybe(props.speechCaption) : null;
  const isTtsFallback = () =>
    props.ttsFallbackActive !== undefined ? Boolean(readMaybe(props.ttsFallbackActive)) : false;
  const currentVoiceTransportMode = () =>
    props.voiceTransportMode !== undefined
      ? readMaybe(props.voiceTransportMode)
      : null;
  const currentLiveSessionState = () =>
    props.liveSessionState !== undefined
      ? readMaybe(props.liveSessionState)
      : null;
  const currentActiveBackgroundTasks = () =>
    props.activeBackgroundTasks !== undefined
      ? (readMaybe(props.activeBackgroundTasks) ?? [])
      : [];
  const currentFollowUpRemainingMs = () =>
    props.followUpRemainingMs !== undefined
      ? readMaybe(props.followUpRemainingMs)
      : null;
  const currentScreenCaptureNotice = () =>
    props.screenCaptureNotice !== undefined
      ? (readMaybe(props.screenCaptureNotice) ?? null)
      : null;
  const currentPendingApproval = () =>
    props.pendingApproval !== undefined
      ? (readMaybe(props.pendingApproval) ?? null)
      : null;
  const currentApprovalGuardMs = () => {
    const raw =
      props.approvalGuardMs !== undefined ? readMaybe(props.approvalGuardMs) : null;
    if (typeof raw === "number" && Number.isFinite(raw) && raw >= 0) {
      return Math.round(raw);
    }
    return CAPSULE_APPROVAL_CLICK_GUARD_MS;
  };

  const pendingApprovalId = computed(
    () => currentPendingApproval()?.requestId?.trim() ?? "",
  );

  // Sunna P0-1: 500ms accidental-click protection window automatically resets to `true`
  // on every newly surfaced `requestId` via `linkedSignal` (zero synchronous signal writes
  // inside `effect`, avoiding `effect-write-signal`).
  const approvalGuarded = linkedSignal<boolean>(() => {
    const reqId = pendingApprovalId();
    const guardMs = currentApprovalGuardMs();
    return reqId.length > 0 && guardMs > 0;
  });

  const approvalSubmitted = linkedSignal<boolean>(() => {
    pendingApprovalId();
    return false;
  });

  effect(() => {
    const reqId = pendingApprovalId();
    const guardMs = currentApprovalGuardMs();
    if (!reqId || guardMs <= 0) {
      return;
    }
    const timer = setTimeout(() => {
      if (untracked(pendingApprovalId) === reqId) {
        approvalGuarded.set(false);
      }
    }, guardMs);
    return () => {
      clearTimeout(timer);
    };
  });

  const canResolveApproval = computed(
    () =>
      pendingApprovalId().length > 0 &&
      !approvalGuarded() &&
      !approvalSubmitted(),
  );

  const submitCapsuleApproval = (
    approved: boolean,
    scope?: "once" | "app_for_turn",
  ) => {
    const reqId = pendingApprovalId();
    if (!reqId || approvalGuarded() || approvalSubmitted()) return;
    if (!props.onResolveApproval) return;
    approvalSubmitted.set(true);
    try {
      const payload: JsApprovalDecisionInput =
        scope !== undefined
          ? { requestId: reqId, approved, scope }
          : { requestId: reqId, approved };
      const maybePromise = props.onResolveApproval(payload);
      if (
        maybePromise &&
        typeof (maybePromise as Promise<void>).then === "function"
      ) {
        void (maybePromise as Promise<void>).catch(() => {
          if (untracked(pendingApprovalId) === reqId) {
            approvalSubmitted.set(false);
          }
        });
      }
    } catch {
      if (untracked(pendingApprovalId) === reqId) {
        approvalSubmitted.set(false);
      }
    }
  };

  const visual = computed(() => {
    const pending = currentPendingApproval();
    if (pending && !currentPhaseProp()) {
      return deriveCapsuleVisualState(currentAxes(), "awaiting_approval");
    }
    return deriveCapsuleVisualState(currentAxes(), currentPhaseProp());
  });

  const meterBars = computed(() => computeAudioMeterBars(currentMeter()));

  const captionDisplay = computed(() =>
    deriveCapsuleCaptionDisplay({
      axes: currentAxes(),
      draftText: currentDraft(),
      speechCaption: currentCaption(),
      subtitle: props.subtitle !== undefined ? readMaybe(props.subtitle) : null,
      fallback: visual().detailSummary,
    }),
  );

  const isFollowUpActive = computed(
    () => (currentAxes()?.inputState ?? "off").toLowerCase() === "follow_up",
  );

  const canStopOrInterrupt = computed(
    () =>
      visual().canInterrupt ||
      currentCaption() != null ||
      Boolean(currentMeter()?.playing),
  );

  const handleStopPress = () => {
    const ax = currentAxes();
    const input = (ax?.inputState ?? "off").toLowerCase();
    const run = (ax?.runState ?? "idle").toLowerCase();
    const speech = (ax?.speechState ?? "silent").toLowerCase();

    if (input === "follow_up" && props.onCancelFollowUp) {
      props.onCancelFollowUp();
      return;
    }
    const speechOnly =
      run === "idle" &&
      input === "off" &&
      (speech === "speaking" ||
        speech === "synthesizing" ||
        currentCaption() != null ||
        Boolean(currentMeter()?.playing));
    if (speechOnly && props.onStopSpeech) {
      props.onStopSpeech();
      return;
    }
    props.onInterrupt?.();
  };

  const hasDualBannerAndApproval = computed(
    () => currentScreenCaptureNotice() != null && currentPendingApproval() != null,
  );

  const liveBadge = computed(() =>
    deriveLiveStatusBadge(
      currentVoiceTransportMode(),
      currentLiveSessionState(),
      currentAxes(),
    ),
  );

  const bgTaskBadgeLabel = computed(() =>
    formatActiveBackgroundTaskBadge(currentActiveBackgroundTasks()),
  );

  return (
    <View
      testID={props.testID ?? "capsule-view"}
      class={
        hasDualBannerAndApproval()
          ? `w-[388px] rounded-2xl border ${visual().borderColorClass} bg-card/95 px-3.5 py-2 gap-1.5`
          : isExpanded() || currentPendingApproval() != null || currentScreenCaptureNotice() != null
            ? `w-[388px] rounded-2xl border ${visual().borderColorClass} bg-card/95 px-4 py-3 gap-2`
            : liveBadge() != null || bgTaskBadgeLabel() != null
              ? `w-[376px] rounded-full border ${visual().borderColorClass} bg-card/95 px-3.5 py-2 gap-1`
              : `w-[336px] rounded-full border ${visual().borderColorClass} bg-card/95 px-3.5 py-2 gap-1`
      }
    >
      {() => {
        const notice = currentScreenCaptureNotice();
        if (!notice) return null;
        return (
          <View
            testID="capsule-screen-capture-badge"
            class={
              hasDualBannerAndApproval()
                ? "flex-row items-center justify-between gap-2 px-2.5 py-0.5 rounded-full bg-sky-500/15 border border-sky-500/40"
                : "flex-row items-center justify-between gap-2 px-2.5 py-1 rounded-full bg-sky-500/15 border border-sky-500/40"
            }
          >
            <View class="flex-row items-center gap-1.5 flex-1">
              <View class="w-2 h-2 rounded-full bg-sky-500" />
              <Text
                testID="capsule-screen-capture-badge-text"
                class="text-sky-600 text-[11px] font-medium"
                style={{ numberOfLines: 1 }}
              >
                {notice.summary?.trim() || "已看屏 · Screen captured"}
              </Text>
            </View>
          </View>
        );
      }}

      <View class="flex-row items-center justify-between gap-2">
        <View class="flex-row items-center gap-2 flex-1">
          <View
            testID="capsule-status-indicator"
            class="flex-row items-center justify-center"
          >
            <View class={`w-2.5 h-2.5 rounded-full ${visual().dotColorClass}`} />
          </View>
          <Text
            testID="capsule-status-label"
            class="text-foreground text-xs font-semibold"
            style={{ numberOfLines: 1 }}
          >
            {`Furifuri · ${visual().label}`}
          </Text>
          {() =>
            visual().pulsing ? (
              <View
                testID="capsule-pulse-indicator"
                class="px-1.5 py-0.5 rounded-full bg-primary/15"
              >
                <Text class="text-primary text-[10px] font-medium">LIVE</Text>
              </View>
            ) : null
          }
          {() => {
            if (props.audioMeter === undefined) return null;
            const bars = meterBars();
            const barColorClass =
              bars.source === "in"
                ? "bg-emerald-500"
                : bars.source === "out"
                  ? "bg-sky-500"
                  : "bg-muted-foreground/40";
            return (
              <View
                testID="capsule-audio-meter"
                class="flex-row items-center gap-0.5 h-4 px-1"
              >
                {bars.heights.map((height, idx) => (
                  <View
                    testID={`capsule-audio-meter-bar-${idx}`}
                    class={`w-1 rounded-full ${barColorClass}`}
                    style={{ height }}
                  />
                ))}
              </View>
            );
          }}
        </View>

        <View class="flex-row items-center gap-1.5">
          {() =>
            canStopOrInterrupt() ? (
              <View
                testID="capsule-interrupt-button"
                class="px-2 py-0.5 rounded-full bg-destructive"
                onPress={handleStopPress}
              >
                <Text class="text-white text-[11px] font-medium">Stop</Text>
              </View>
            ) : null
          }
          <View
            testID="capsule-open-main"
            class="px-2 py-0.5 rounded-full bg-secondary"
            onPress={() => props.onOpenMain?.()}
          >
            <Text class="text-secondary-foreground text-[11px]">Main</Text>
          </View>
          <View
            testID="capsule-toggle-expand"
            class="px-2 py-0.5 rounded-full bg-secondary"
            onPress={() => props.onToggleExpand?.()}
          >
            <Text class="text-secondary-foreground text-[11px]">
              {isExpanded() ? "Compact" : "Expand"}
            </Text>
          </View>
          {() =>
            props.onClose ? (
              <View
                testID="capsule-close-button"
                class="px-2 py-0.5 rounded-full bg-secondary"
                onPress={() => props.onClose?.()}
              >
                <Text class="text-secondary-foreground text-[11px]">×</Text>
              </View>
            ) : null
          }
        </View>
      </View>

      <View class="flex-row items-center gap-1.5">
        {() => {
          const badge = liveBadge();
          if (!badge) return null;
          return (
            <View
              testID="capsule-live-state-badge"
              class={badge.containerClass}
            >
              <View class={badge.dotClass} />
              <Text
                testID="capsule-live-state-badge-text"
                class={badge.textClass}
                style={{ numberOfLines: 1 }}
              >
                {badge.label}
              </Text>
            </View>
          );
        }}
        {() => {
          const bgLabel = bgTaskBadgeLabel();
          if (!bgLabel) return null;
          return (
            <View
              testID="capsule-bg-tasks-badge"
              class="flex-row items-center gap-1 px-1.5 py-0.5 rounded bg-violet-500/15 border border-violet-500/40"
            >
              <View class="w-1.5 h-1.5 rounded-full bg-violet-500" />
              <Text
                testID="capsule-bg-tasks-badge-text"
                class="text-violet-600 text-[10px] font-medium"
                style={{ numberOfLines: 1 }}
              >
                {bgLabel}
              </Text>
            </View>
          );
        }}
        {() => {
          const display = captionDisplay();
          if (!display.badge) return null;
          return (
            <View
              testID="capsule-caption-badge"
              class={
                display.source === "draft"
                  ? "px-1.5 py-0.5 rounded bg-emerald-500/15"
                  : "px-1.5 py-0.5 rounded bg-sky-500/15"
              }
            >
              <Text
                class={
                  display.source === "draft"
                    ? "text-emerald-600 text-[10px] font-medium"
                    : "text-sky-600 text-[10px] font-medium"
                }
                style={{ numberOfLines: 1 }}
              >
                {display.badge}
              </Text>
            </View>
          );
        }}
        {() => {
          const display = captionDisplay();
          if (
            !isTtsFallback() ||
            (display.source !== "caption" && visual().phase !== "speaking")
          ) {
            return null;
          }
          return (
            <View
              testID="capsule-tts-fallback-badge"
              class="px-1.5 py-0.5 rounded bg-amber-500/15"
            >
              <Text
                class="text-amber-600 text-[10px] font-medium"
                style={{ numberOfLines: 1 }}
              >
                OS Fallback
              </Text>
            </View>
          );
        }}
        <Text
          testID="capsule-subtitle-text"
          class="text-muted-foreground text-xs flex-1"
          style={{
            numberOfLines:
              isExpanded() && currentPendingApproval() == null ? 3 : 1,
          }}
        >
          {captionDisplay().text}
        </Text>
      </View>

      {() => {
        const approval = currentPendingApproval();
        if (!approval) return null;
        const guarded = approvalGuarded();
        const submitting = approvalSubmitted();
        const enabled = canResolveApproval();
        return (
          <View
            testID="capsule-approval-card"
            class={
              hasDualBannerAndApproval()
                ? "rounded-xl border border-orange-500/40 bg-orange-500/10 px-2.5 py-1.5 gap-1"
                : "rounded-xl border border-orange-500/40 bg-orange-500/10 px-3 py-2 gap-1.5"
            }
          >
            <View class="flex-row items-center justify-between gap-2">
              <Text
                testID="capsule-approval-tool-name"
                class="text-foreground text-[11px] font-mono font-semibold flex-1"
                style={{ numberOfLines: 1 }}
              >
                {approval.isBackground
                  ? `[后台] ${approval.toolName}`
                  : approval.toolName}
              </Text>
              {(() => {
                const tainted = Boolean(approval.taintedTriggered);
                const riskLabel =
                  approval.riskReason?.trim() || (tainted ? "受外部内容影响" : "");
                if (!riskLabel) return null;
                return (
                  <View
                    testID="capsule-approval-risk-badge"
                    class={
                      tainted
                        ? "px-1.5 py-0.5 rounded bg-amber-500/20"
                        : "px-1.5 py-0.5 rounded bg-destructive/15"
                    }
                  >
                    <Text
                      class={
                        tainted
                          ? "text-amber-600 text-[10px] font-medium"
                          : "text-destructive text-[10px] font-medium"
                      }
                      style={{ numberOfLines: 1 }}
                    >
                      {riskLabel}
                    </Text>
                  </View>
                );
              })()}
              {guarded ? (
                <View
                  testID="capsule-approval-guard-badge"
                  class="px-1.5 py-0.5 rounded bg-orange-500/20"
                >
                  <Text class="text-orange-600 text-[10px] font-medium">
                    请确认…
                  </Text>
                </View>
              ) : null}
            </View>

            <Text
              testID="capsule-approval-summary"
              class="text-foreground text-xs"
              style={{ numberOfLines: hasDualBannerAndApproval() ? 1 : 2 }}
            >
              {approval.summary}
            </Text>

            <View class="flex-row items-center justify-between gap-2 pt-0.5">
              <Text
                testID="capsule-approval-hint"
                class="text-muted-foreground text-[10px] flex-1"
                style={{ numberOfLines: 1 }}
              >
                {approval.allowAppForTurn
                  ? "说「确认」/「都确认」或点击"
                  : "按住说话说「确认」或点击按钮"}
              </Text>
              <View class="flex-row items-center gap-1.5">
                <View
                  testID="capsule-approval-approve"
                  class={
                    enabled
                      ? "px-2 py-1 rounded-md bg-primary"
                      : "px-2 py-1 rounded-md bg-primary/40"
                  }
                  onPress={() => submitCapsuleApproval(true)}
                >
                  <Text class="text-primary-foreground text-[11px] font-medium">
                    {submitting ? "处理中…" : "确认"}
                  </Text>
                </View>
                {approval.allowAppForTurn ? (
                  <View
                    testID="capsule-approval-approve-app-for-turn"
                    class={
                      enabled
                        ? "px-2 py-1 rounded-md border border-primary/50 bg-primary/15"
                        : "px-2 py-1 rounded-md border border-primary/25 bg-primary/5"
                    }
                    onPress={() => submitCapsuleApproval(true, "app_for_turn")}
                  >
                    <Text class="text-primary text-[11px] font-medium">
                      {submitting ? "处理中…" : "本轮免确认"}
                    </Text>
                  </View>
                ) : null}
                <View
                  testID="capsule-approval-deny"
                  class={
                    enabled
                      ? "px-2 py-1 rounded-md bg-destructive"
                      : "px-2 py-1 rounded-md bg-destructive/40"
                  }
                  onPress={() => submitCapsuleApproval(false)}
                >
                  <Text class="text-white text-[11px] font-medium">取消</Text>
                </View>
              </View>
            </View>
          </View>
        );
      }}

      {() => {
        if (!isFollowUpActive() || currentPendingApproval() != null) return null;
        const countdown = formatFollowUpCountdown(currentFollowUpRemainingMs());
        return (
          <View
            testID="capsule-followup-bar"
            class="flex-row items-center justify-between gap-2 px-2.5 py-1 rounded-full bg-emerald-500/10 border border-emerald-500/30"
          >
            <Text
              testID="capsule-followup-countdown"
              class="text-emerald-600 text-[11px] font-medium"
            >
              {countdown
                ? `Follow-up · ${countdown}`
                : "Follow-up listening…"}
            </Text>
            <View
              testID="capsule-cancel-followup"
              class="px-2 py-0.5 rounded-full bg-secondary"
              onPress={() => props.onCancelFollowUp?.()}
            >
              <Text class="text-secondary-foreground text-[10px] font-medium">
                Cancel
              </Text>
            </View>
          </View>
        );
      }}

      {() =>
        isExpanded() && currentPendingApproval() == null ? (
          <View
            testID="capsule-expanded-details"
            class="gap-1 pt-1.5 border-t border-border/60"
          >
            {() => {
              const ax = currentAxes();
              if (!ax) {
                return (
                  <Text class="text-muted-foreground text-[11px]">
                    {visual().detailSummary}
                  </Text>
                );
              }
              return (
                <View class="gap-1">
                  <View class="flex-row flex-wrap gap-2">
                    <Text class="text-muted-foreground text-[11px] font-mono">
                      {`input:${ax.inputState}`}
                    </Text>
                    <Text class="text-muted-foreground text-[11px] font-mono">
                      {`run:${ax.runState}`}
                    </Text>
                    <Text class="text-muted-foreground text-[11px] font-mono">
                      {`speech:${ax.speechState}`}
                    </Text>
                    <Text class="text-muted-foreground text-[11px] font-mono">
                      {`overlay:${ax.overlayState}`}
                    </Text>
                  </View>
                  {ax.backgroundTasks.length > 0 ? (
                    <Text
                      testID="capsule-background-tasks"
                      class="text-muted-foreground text-[11px]"
                    >
                      {`Background tasks: ${ax.backgroundTasks
                        .map((t) =>
                          t.progress !== null && t.progress !== undefined
                            ? `${t.label} (${t.progress}%)`
                            : t.label,
                        )
                        .join(", ")}`}
                    </Text>
                  ) : currentActiveBackgroundTasks().length > 0 ? (
                    <Text
                      testID="capsule-background-tasks"
                      class="text-muted-foreground text-[11px]"
                    >
                      {`后台任务: ${currentActiveBackgroundTasks()
                        .map((t) => t.label)
                        .join(", ")}`}
                    </Text>
                  ) : null}
                  {ax.errorMessage ? (
                    <Text
                      testID="capsule-error-detail"
                      class="text-destructive text-[11px]"
                    >
                      {ax.errorMessage}
                    </Text>
                  ) : null}
                </View>
              );
            }}

            {() => {
              const label =
                props.platformLabel !== undefined ? readMaybe(props.platformLabel) : null;
              return label ? (
                <Text class="text-muted-foreground text-[10px]">{label}</Text>
              ) : null;
            }}
          </View>
        ) : null
      }
    </View>
  );
}
