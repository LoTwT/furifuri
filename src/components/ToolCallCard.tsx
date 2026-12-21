import { type Accessor, Text, View } from "nsh";
import type { JsBlockMeta, JsBlockSnapshot } from "furifuri-native";

export type MaybeAccessor<T> = T | Accessor<T>;

function readMaybe<T>(value: MaybeAccessor<T>): T {
  return typeof value === "function" ? (value as Accessor<T>)() : value;
}

export interface ToolStatusPresentation {
  normalized: "running" | "completed" | "cancelled" | "failed" | "pending";
  label: string;
  badgeClass: string;
  textClass: string;
}

/** Maps native `ToolCallStatus` strings into consistent UI badge semantics. */
export function resolveToolStatus(
  meta?: JsBlockMeta | null,
  completed?: boolean,
): ToolStatusPresentation {
  const raw = (meta?.status ?? (completed ? "succeeded" : "running")).toLowerCase();
  // Check cancelled before `meta.isError` because furifuri-core marks synthetic
  // barge-in cancelled tool results with both `status: "cancelled"` and `isError: true`.
  if (raw === "cancelled" || raw === "canceled") {
    return {
      normalized: "cancelled",
      label: "Cancelled",
      badgeClass: "bg-muted border border-border",
      textClass: "text-muted-foreground",
    };
  }
  if (raw === "failed" || meta?.isError) {
    return {
      normalized: "failed",
      label: "Failed",
      badgeClass: "bg-destructive/15 border border-destructive/40",
      textClass: "text-destructive",
    };
  }
  if (raw === "succeeded" || raw === "completed") {
    return {
      normalized: "completed",
      label: "Completed",
      badgeClass: "bg-emerald-500/15 border border-emerald-500/40",
      textClass: "text-emerald-600",
    };
  }
  if (raw === "pending") {
    return {
      normalized: "pending",
      label: "Pending",
      badgeClass: "bg-amber-500/15 border border-amber-500/40",
      textClass: "text-amber-600",
    };
  }
  return {
    normalized: "running",
    label: "Running",
    badgeClass: "bg-sky-500/15 border border-sky-500/40",
    textClass: "text-sky-600",
  };
}

/** Maps native `CancelPolicy` values into concise UI tags. */
export function formatCancelPolicyLabel(policy?: string | null): string {
  switch ((policy ?? "abortable").toLowerCase()) {
    case "must_complete":
    case "must_finish":
      return "Must Finish";
    case "needs_user_confirm":
    case "ask_user":
      return "Ask User";
    case "abortable":
    default:
      return "Abortable";
  }
}

/** Produces a compact, single-line argument summary from JSON arguments. */
export function summarizeToolArgs(argsJson?: string | null, maxChars = 120): string {
  if (!argsJson) return "{}";
  const trimmed = argsJson.trim();
  if (!trimmed || trimmed === "{}") return "{}";
  try {
    const parsed: unknown = JSON.parse(trimmed);
    if (parsed && typeof parsed === "object" && !Array.isArray(parsed)) {
      const entries = Object.entries(parsed as Record<string, unknown>);
      if (entries.length === 0) return "{}";
      const summary = entries
        .map(([k, v]) => {
          const val = typeof v === "string" ? JSON.stringify(v) : JSON.stringify(v);
          return `${k}=${val}`;
        })
        .join(", ");
      return summary.length <= maxChars ? summary : `${summary.slice(0, maxChars - 1)}…`;
    }
  } catch {
    // Fall back to raw trimmed string when streaming partial JSON.
  }
  return trimmed.length <= maxChars ? trimmed : `${trimmed.slice(0, maxChars - 1)}…`;
}

function formatDurationMs(durationMs?: number | null): string | null {
  if (durationMs === null || durationMs === undefined || durationMs < 0) {
    return null;
  }
  if (durationMs < 1000) {
    return `${Math.round(durationMs)}ms`;
  }
  return `${(durationMs / 1000).toFixed(2)}s`;
}

function truncatePreview(text: string, maxChars = 240): string {
  const trimmed = text.trim();
  if (trimmed.length <= maxChars) return trimmed;
  return `${trimmed.slice(0, maxChars - 1)}…`;
}

export interface ToolCallCardProps {
  block: MaybeAccessor<JsBlockSnapshot>;
  testID?: string;
}

/**
 * Displays a tool execution card with tool name, compact argument summary,
 * lifecycle status badge, `CancelPolicy` tag, duration, and result/error preview.
 */
export function ToolCallCard(props: ToolCallCardProps) {
  const readBlock = () => readMaybe(props.block);

  const rootTestID = () => {
    const b = readBlock();
    return props.testID ?? `tool-call-card-${b.turnId}-${b.blockId}`;
  };

  return (
    <View
      testID={rootTestID()}
      class="rounded-md border border-border bg-card p-2.5 gap-1.5"
    >
      <View class="flex-row items-center justify-between gap-2">
        <View class="flex-row items-center gap-2 flex-1">
          <Text
            testID={`${rootTestID()}-name`}
            class="text-foreground text-xs font-semibold font-mono"
          >
            {readBlock().meta?.toolName || "tool_call"}
          </Text>
          <View
            testID={`${rootTestID()}-cancel-policy`}
            class="px-1.5 py-0.5 rounded bg-secondary"
          >
            <Text class="text-secondary-foreground text-[10px] font-medium">
              {formatCancelPolicyLabel(readBlock().meta?.cancelPolicy)}
            </Text>
          </View>
        </View>

        <View class="flex-row items-center gap-1.5">
          {() => {
            const duration = formatDurationMs(readBlock().meta?.durationMs);
            return duration ? (
              <Text
                testID={`${rootTestID()}-duration`}
                class="text-muted-foreground text-[11px] font-mono"
              >
                {duration}
              </Text>
            ) : null;
          }}
          {() => {
            const b = readBlock();
            const status = resolveToolStatus(b.meta, b.completed);
            return (
              <View
                testID={`${rootTestID()}-status`}
                class={`px-2 py-0.5 rounded-full ${status.badgeClass}`}
              >
                <Text class={`text-[10px] font-medium ${status.textClass}`}>
                  {status.label}
                </Text>
              </View>
            );
          }}
        </View>
      </View>

      <Text
        testID={`${rootTestID()}-args`}
        class="text-muted-foreground text-[11px] font-mono"
      >
        {`args: ${summarizeToolArgs(readBlock().meta?.argsJson)}`}
      </Text>

      {() => {
        const b = readBlock();
        const status = resolveToolStatus(b.meta, b.completed);
        const previewRaw = b.meta?.resultJson ?? (b.content.trim() ? b.content : null);
        if (!previewRaw) return null;

        const isErrorView = status.normalized === "failed";
        return (
          <View
            testID={`${rootTestID()}-result`}
            class={
              isErrorView
                ? "p-2 rounded bg-destructive/10 border border-destructive/30"
                : "p-2 rounded bg-muted/70 border border-border/60"
            }
          >
            <Text
              class={
                isErrorView
                  ? "text-destructive text-[11px] font-mono"
                  : "text-foreground text-[11px] font-mono"
              }
            >
              {truncatePreview(previewRaw)}
            </Text>
          </View>
        );
      }}
    </View>
  );
}
