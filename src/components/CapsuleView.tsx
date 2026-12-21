import { type Accessor, computed, Text, View } from "nsh";
import type { JsStateAxesSnapshot } from "furifuri-native";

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

export interface CapsuleViewProps {
  axes?: MaybeAccessor<JsStateAxesSnapshot | null | undefined>;
  companionPhase?: MaybeAccessor<string | null | undefined>;
  subtitle?: MaybeAccessor<string | null | undefined>;
  expanded?: MaybeAccessor<boolean>;
  platformLabel?: MaybeAccessor<string | null | undefined>;
  onToggleExpand?: () => void;
  onOpenMain?: () => void;
  onInterrupt?: () => void;
  onClose?: () => void;
  testID?: string;
}

/**
 * Pure presentation component for the L1 floating Capsule window.
 * Derives visual status color, label, pulsing indicator, and one-click Barge-in
 * affordance from orthogonal `JsStateAxesSnapshot` + `companionPhase`.
 */
export function CapsuleView(props: CapsuleViewProps) {
  const currentAxes = () => (props.axes !== undefined ? readMaybe(props.axes) : null);
  const currentPhaseProp = () =>
    props.companionPhase !== undefined ? readMaybe(props.companionPhase) : null;
  const isExpanded = () => (props.expanded !== undefined ? readMaybe(props.expanded) : false);
  const subtitleText = () =>
    (props.subtitle !== undefined ? readMaybe(props.subtitle) : null) ||
    visual().detailSummary;

  const visual = computed(() =>
    deriveCapsuleVisualState(currentAxes(), currentPhaseProp()),
  );

  return (
    <View
      testID={props.testID ?? "capsule-view"}
      class={
        isExpanded()
          ? `w-[388px] rounded-2xl border ${visual().borderColorClass} bg-card/95 px-4 py-3 gap-2`
          : `w-[312px] rounded-full border ${visual().borderColorClass} bg-card/95 px-3.5 py-2 gap-1`
      }
    >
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
        </View>

        <View class="flex-row items-center gap-1.5">
          {() =>
            visual().canInterrupt ? (
              <View
                testID="capsule-interrupt-button"
                class="px-2 py-0.5 rounded-full bg-destructive"
                onPress={() => props.onInterrupt?.()}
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

      <Text
        testID="capsule-subtitle-text"
        class="text-muted-foreground text-xs"
        style={{ numberOfLines: isExpanded() ? 3 : 1 }}
      >
        {subtitleText()}
      </Text>

      {() =>
        isExpanded() ? (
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
