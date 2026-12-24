import { type Accessor, computed, linkedSignal, Text, View } from "nsh";
import type {
  JsApprovalDecisionInput,
  JsBlockSnapshot,
} from "furifuri-native";
import { summarizeToolArgs } from "./ToolCallCard";

export type MaybeAccessor<T> = T | Accessor<T>;

function readMaybe<T>(value: MaybeAccessor<T>): T {
  return typeof value === "function" ? (value as Accessor<T>)() : value;
}

export interface ApprovalStatusPresentation {
  status: "pending" | "approved" | "denied" | "expired" | "cancelled";
  label: string;
  readonlyMessage: string;
  badgeClass: string;
  textClass: string;
}

/** Normalizes native `ApprovalStatus` strings into display state. */
export function resolveApprovalStatus(raw?: string | null): ApprovalStatusPresentation {
  switch ((raw ?? "pending").toLowerCase()) {
    case "approved":
      return {
        status: "approved",
        label: "Approved",
        readonlyMessage: "Approved by user",
        badgeClass: "bg-emerald-500/15 border border-emerald-500/40",
        textClass: "text-emerald-600",
      };
    case "denied":
      return {
        status: "denied",
        label: "Denied",
        readonlyMessage: "Denied by user",
        badgeClass: "bg-destructive/15 border border-destructive/40",
        textClass: "text-destructive",
      };
    case "expired":
      return {
        status: "expired",
        label: "Expired",
        readonlyMessage: "Expired — no action taken",
        badgeClass: "bg-muted border border-border",
        textClass: "text-muted-foreground",
      };
    case "cancelled":
    case "canceled":
      return {
        status: "cancelled",
        label: "Cancelled",
        readonlyMessage: "Cancelled before decision",
        badgeClass: "bg-muted border border-border",
        textClass: "text-muted-foreground",
      };
    case "pending":
    default:
      return {
        status: "pending",
        label: "Pending",
        readonlyMessage: "",
        badgeClass: "bg-amber-500/15 border border-amber-500/40",
        textClass: "text-amber-600",
      };
  }
}

export interface ApprovalCardProps {
  block: MaybeAccessor<JsBlockSnapshot>;
  onResolve?: (decision: JsApprovalDecisionInput) => void | Promise<void>;
  busy?: MaybeAccessor<boolean>;
  testID?: string;
}

/**
 * Interactive tool-execution approval card displaying `requestId`, tool name,
 * argument summary, risk/action explanation, Approve/Deny controls in pending state,
 * and a read-only summary once approved, denied, expired, or cancelled.
 */
export function ApprovalCard(props: ApprovalCardProps) {
  const readBlock = () => readMaybe(props.block);

  const rawRequestId = computed(() => readBlock().meta?.requestId?.trim() ?? "");

  const displayRequestId = computed(() => rawRequestId() || readBlock().blockId);

  const statusInfo = computed(() => resolveApprovalStatus(readBlock().meta?.status));

  // Stay locked after a non-failing submit across the 16-33ms coalescing window
  // until status leaves "pending" or requestId changes.
  const submitted = linkedSignal(() => {
    rawRequestId();
    statusInfo().status;
    return false;
  });

  const isBusy = computed(() => {
    const externalBusy = props.busy !== undefined ? readMaybe(props.busy) : false;
    return externalBusy || submitted();
  });

  const canSubmit = computed(
    () => rawRequestId().length > 0 && statusInfo().status === "pending" && !isBusy(),
  );

  const rootTestID = () => props.testID ?? `approval-card-${displayRequestId()}`;

  const submitDecision = (approved: boolean, scope?: "once" | "app_for_turn") => {
    const reqId = rawRequestId();
    if (!reqId || statusInfo().status !== "pending" || isBusy()) return;
    if (!props.onResolve) return;

    submitted.set(true);
    try {
      const payload: JsApprovalDecisionInput =
        scope !== undefined
          ? { requestId: reqId, approved, scope }
          : { requestId: reqId, approved };
      const maybePromise = props.onResolve(payload);
      if (maybePromise && typeof (maybePromise as Promise<void>).then === "function") {
        void (maybePromise as Promise<void>).catch(() => {
          if (rawRequestId() === reqId && statusInfo().status === "pending") {
            submitted.set(false);
          }
        });
      }
    } catch {
      if (rawRequestId() === reqId && statusInfo().status === "pending") {
        submitted.set(false);
      }
    }
  };

  return (
    <View
      testID={rootTestID()}
      class={
        statusInfo().status === "pending"
          ? "rounded-md border border-amber-500/50 bg-amber-500/5 p-3 gap-2"
          : "rounded-md border border-border bg-card p-3 gap-2"
      }
    >
      <View class="flex-row items-center justify-between gap-2">
        <View class="flex-row items-center gap-2 flex-1">
          <Text class="text-foreground text-xs font-semibold">
            {statusInfo().status === "pending" ? "Approval Required" : "Approval Decision"}
          </Text>
          <Text
            testID={`${rootTestID()}-request-id`}
            class="text-muted-foreground text-[11px] font-mono"
          >
            {`#${displayRequestId()}`}
          </Text>
        </View>
        <View
          testID={`${rootTestID()}-status`}
          class={`px-2 py-0.5 rounded-full ${statusInfo().badgeClass}`}
        >
          <Text class={`text-[10px] font-medium ${statusInfo().textClass}`}>
            {statusInfo().label}
          </Text>
        </View>
      </View>

      <View class="gap-1">
        {() => {
          const meta = readBlock().meta;
          const tainted = Boolean(meta?.taintedTriggered);
          const riskLabel =
            meta?.riskReason?.trim() || (tainted ? "受外部内容影响" : "");
          if (!riskLabel) return null;
          return (
            <View
              testID={`${rootTestID()}-risk-badge`}
              class={
                tainted
                  ? "self-start px-2 py-0.5 rounded-full bg-amber-500/15 border border-amber-500/40"
                  : "self-start px-2 py-0.5 rounded-full bg-destructive/10 border border-destructive/30"
              }
            >
              <Text
                class={
                  tainted
                    ? "text-amber-600 text-[10px] font-medium"
                    : "text-destructive text-[10px] font-medium"
                }
              >
                {riskLabel}
              </Text>
            </View>
          );
        }}
        <Text
          testID={`${rootTestID()}-tool-name`}
          class="text-foreground text-xs font-mono font-medium"
        >
          {`Tool: ${readBlock().meta?.toolName || "unknown_tool"}`}
        </Text>
        <Text
          testID={`${rootTestID()}-summary`}
          class="text-foreground text-xs"
        >
          {readBlock().meta?.summary || readBlock().content || "Action requires confirmation."}
        </Text>
        <Text
          testID={`${rootTestID()}-args`}
          class="text-muted-foreground text-[11px] font-mono"
        >
          {`Args: ${summarizeToolArgs(readBlock().meta?.argsJson)}`}
        </Text>
      </View>

      {() => {
        const info = statusInfo();
        const meta = readBlock().meta;
        const reason = meta?.reason;
        if (info.status === "pending") {
          const allowAppForTurn = Boolean(meta?.allowAppForTurn);
          const appLabel = meta?.targetAppLabel?.trim() || "";
          const leaseLabel = appLabel
            ? `本轮对 ${appLabel} 免确认`
            : "本轮对该应用免确认";
          return (
            <View class="flex-row flex-wrap items-center gap-2 pt-1">
              <View
                testID={`${rootTestID()}-approve`}
                class={
                  canSubmit()
                    ? "px-3 py-1.5 rounded-md bg-primary"
                    : "px-3 py-1.5 rounded-md bg-primary/50"
                }
                onPress={() => submitDecision(true)}
              >
                <Text class="text-primary-foreground text-xs font-medium">
                  {isBusy() ? "Working…" : "Approve"}
                </Text>
              </View>
              {allowAppForTurn ? (
                <View
                  testID={`${rootTestID()}-approve-app-for-turn`}
                  class={
                    canSubmit()
                      ? "px-2.5 py-1.5 rounded-md border border-primary/40 bg-primary/10"
                      : "px-2.5 py-1.5 rounded-md border border-primary/20 bg-primary/5"
                  }
                  onPress={() => submitDecision(true, "app_for_turn")}
                >
                  <Text class="text-primary text-xs font-medium">
                    {isBusy() ? "Working…" : leaseLabel}
                  </Text>
                </View>
              ) : null}
              <View
                testID={`${rootTestID()}-deny`}
                class={
                  canSubmit()
                    ? "px-3 py-1.5 rounded-md bg-destructive"
                    : "px-3 py-1.5 rounded-md bg-destructive/50"
                }
                onPress={() => submitDecision(false)}
              >
                <Text class="text-white text-xs font-medium">Deny</Text>
              </View>
            </View>
          );
        }

        return (
          <View
            testID={`${rootTestID()}-resolved`}
            class="px-2.5 py-1.5 rounded bg-muted/60 border border-border/60"
          >
            <Text class="text-muted-foreground text-xs">
              {reason ? `${info.readonlyMessage} (${reason})` : info.readonlyMessage}
            </Text>
          </View>
        );
      }}
    </View>
  );
}
