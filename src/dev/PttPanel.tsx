import { Ptt, type PttBindingInput, type PttEventPayload, type PttStatusSnapshot } from "furifuri-native";
import { cleanup, signal, Text, View } from "nsh";

const MAX_EVENT_LOG = 12;

const SINGLE_MODIFIER_BINDING: PttBindingInput = {
  kind: "single_modifier",
  modifier: "right_alt_option",
};

const RIGHT_CTRL_BINDING: PttBindingInput = {
  kind: "single_modifier",
  modifier: "right_control",
};

const COMBO_BINDING: PttBindingInput = {
  kind: "combo",
  modifiers: ["ctrl", "shift"],
  key: "Space",
};

function formatStateBadge(state: string): string {
  switch (state) {
    case "pressing":
      return "PRESSING (<250ms)";
    case "holding":
      return "HOLDING (>=250ms)";
    case "latched":
      return "LATCHED (Tap-to-Latch)";
    case "latch_releasing":
      return "RELEASING LATCH";
    default:
      return "IDLE";
  }
}

function formatBoolFlag(val: boolean | null | undefined): string {
  if (val === true) return "yes";
  if (val === false) return "no";
  return "n/a";
}

function formatEventLine(ev: PttEventPayload): string {
  const dur = ev.durationMs != null ? ` ${ev.durationMs}ms` : "";
  const detail = ev.message ?? ev.reason ?? ev.code ?? "";
  return `#${ev.seq} [${ev.kind}] state=${ev.state} mode=${ev.mode}${dur}${detail ? ` — ${detail}` : ""}`;
}

/**
 * Developer verification panel for cross-platform PTT hotkey & stuck-mic watchdog (M0-PR3).
 */
export function PttPanel() {
  const status = signal<PttStatusSnapshot>(Ptt.getStatus());
  const events = signal<PttEventPayload[]>([]);
  const actionError = signal<string | null>(null);
  const busy = signal(false);

  const refreshStatus = () => {
    status.set(Ptt.getStatus());
  };

  const offEvent = Ptt.onEvent((ev) => {
    events.update((prev) => [ev, ...prev].slice(0, MAX_EVENT_LOG));
    refreshStatus();
  });

  cleanup(() => {
    offEvent();
  });

  const runAsync = async (fn: () => Promise<PttStatusSnapshot>) => {
    if (busy()) return;
    busy.set(true);
    actionError.set(null);
    try {
      const next = await fn();
      status.set(next);
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      actionError.set(msg);
      refreshStatus();
    } finally {
      busy.set(false);
    }
  };

  const toggleListening = () => {
    void runAsync(() => (status().running ? Ptt.stop() : Ptt.start()));
  };

  const applyBinding = (binding: PttBindingInput) => {
    void runAsync(() => Ptt.configure(binding));
  };

  const cancelActive = () => {
    actionError.set(null);
    status.set(Ptt.cancel());
  };

  const clearLog = () => {
    events.set([]);
  };

  const isListening = () => status().state !== "idle";
  const bannerError = () => status().conflictError ?? actionError() ?? status().lastError;

  const diagnosticSummary = () => {
    const s = status();
    if (s.platform === "macos") {
      return `macOS | AX=${formatBoolFlag(s.accessibilityTrusted)} | InputMon=${formatBoolFlag(s.inputMonitoringGranted)} | SecureInput=${formatBoolFlag(s.secureInputEnabled)}`;
    }
    if (s.platform === "windows") {
      return `Windows | AltGr=${formatBoolFlag(s.altgrLayoutDetected)} | VK0xE8 masks=${s.altMenuSuppressionCount}`;
    }
    return `Platform: ${s.platform}`;
  };

  const isSingleDefaultActive = () =>
    status().bindingKind === "single_modifier" &&
    !status().bindingLabel.includes("Ctrl") &&
    !status().bindingLabel.includes("Control");

  return (
    <View testID="dev-ptt-panel" class="p-3 rounded-lg border border-border gap-2.5 bg-card">
      <View class="flex-row items-center justify-between gap-2">
        <View class="gap-0.5">
          <Text class="text-foreground font-semibold text-sm">PTT Diagnostics (M0-PR3)</Text>
          <Text class="text-muted-foreground text-xs">
            {`${status().bindingLabel} · ${status().backend} · ${status().latchThresholdMs}ms / ${status().watchdogIntervalMs}ms WD / ${Math.round(status().hardTimeoutMs / 1000)}s cap`}
          </Text>
        </View>
        <View
          testID="ptt-state-badge"
          class={isListening() ? "px-2 py-1 rounded bg-primary" : "px-2 py-1 rounded bg-secondary"}
        >
          <Text
            class={
              isListening()
                ? "text-primary-foreground text-xs font-medium"
                : "text-secondary-foreground text-xs font-medium"
            }
          >
            {formatStateBadge(status().state)}
          </Text>
        </View>
      </View>

      <View class="flex-row flex-wrap items-center gap-2">
        <View
          testID="ptt-toggle-listen"
          class={
            status().running
              ? "px-2.5 py-1 rounded-md bg-destructive"
              : "px-2.5 py-1 rounded-md bg-primary"
          }
          onPress={toggleListening}
        >
          <Text
            class={
              status().running
                ? "text-white text-xs font-medium"
                : "text-primary-foreground text-xs font-medium"
            }
          >
            {status().running ? "Stop Listening" : "Start Listening"}
          </Text>
        </View>

        <View
          testID="ptt-mode-single"
          class={
            isSingleDefaultActive()
              ? "px-2.5 py-1 rounded-md bg-accent border border-primary"
              : "px-2.5 py-1 rounded-md bg-secondary"
          }
          onPress={() => applyBinding(SINGLE_MODIFIER_BINDING)}
        >
          <Text class="text-secondary-foreground text-xs">Single Modifier</Text>
        </View>

        <View
          testID="ptt-mode-combo"
          class={
            status().bindingKind === "combo"
              ? "px-2.5 py-1 rounded-md bg-accent border border-primary"
              : "px-2.5 py-1 rounded-md bg-secondary"
          }
          onPress={() => applyBinding(COMBO_BINDING)}
        >
          <Text class="text-secondary-foreground text-xs">Combo (Ctrl+Shift+Space)</Text>
        </View>

        <View
          testID="ptt-mode-rctrl"
          class="px-2.5 py-1 rounded-md bg-secondary"
          onPress={() => applyBinding(RIGHT_CTRL_BINDING)}
        >
          <Text class="text-secondary-foreground text-xs">Right Ctrl (AltGr fallback)</Text>
        </View>

        <View
          testID="ptt-cancel-button"
          class="px-2.5 py-1 rounded-md bg-secondary"
          onPress={cancelActive}
        >
          <Text class="text-secondary-foreground text-xs">Cancel</Text>
        </View>

        <View
          testID="ptt-clear-log"
          class="px-2.5 py-1 rounded-md bg-secondary"
          onPress={clearLog}
        >
          <Text class="text-secondary-foreground text-xs">Clear</Text>
        </View>
      </View>

      {bannerError() ? (
        <View
          testID="ptt-conflict-banner"
          class="p-2 rounded-md bg-destructive/15 border border-destructive"
        >
          <Text class="text-destructive text-xs font-medium">{bannerError()}</Text>
        </View>
      ) : null}

      <View class="gap-0.5">
        <Text class="text-muted-foreground text-xs">
          {`Listener: ${status().running ? "active" : "stopped"} · Mode: ${status().mode} · ${diagnosticSummary()}`}
        </Text>
        {status().notes.length > 0 ? (
          <Text class="text-muted-foreground text-xs">{status().notes[0]}</Text>
        ) : null}
      </View>

      <View
        testID="ptt-event-stream"
        class="p-2 rounded-md bg-muted/50 border border-border gap-1"
      >
        <Text class="text-foreground text-xs font-medium">
          {`Event Stream (${events().length}/${MAX_EVENT_LOG})`}
        </Text>
        {events().length === 0 ? (
          <Text class="text-muted-foreground text-xs">
            No PTT events yet. Click Start Listening and hold (&gt;=250ms) or tap (&lt;250ms).
          </Text>
        ) : (
          <View class="gap-0.5">
            {events().map((ev) => (
              <Text class="text-foreground text-xs">{formatEventLine(ev)}</Text>
            ))}
          </View>
        )}
      </View>
    </View>
  );
}
