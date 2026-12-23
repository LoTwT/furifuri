import { mount, signal, Text, View } from "nsh";
import { Window } from "nsh/desktop";
import type { JsSecretStatusView, JsSettingsView } from "furifuri-native";
import { SettingsPanel } from "../components/SettingsPanel";
import { defaultSettingsView } from "./window-store";

/**
 * Isolated headless harness verifying M4-PR0 F1 SettingsPanel failure paths:
 * 1. Instant toggle save failure displays the red destructive badge (`settings-instant-save-text-error`)
 *    and safely rolls back the optimistic toggle state;
 * 2. Full settings save failure safely rolls back any merged `instantOverlay` keys.
 */
function M4SettingsF1Harness() {
  const settings = signal<JsSettingsView>(defaultSettingsView());
  const secretStatus = signal<JsSecretStatusView>({
    hasKey: true,
    source: "memory",
    maskedHint: "AIza...1234",
  });
  const failNextSave = signal(true);
  const holdFullSave = signal(false);
  const saveAttempts = signal(0);
  let pendingFullReject: ((err: Error) => void) | null = null;

  const handleSaveSettings = (next: JsSettingsView): Promise<JsSettingsView> => {
    saveAttempts.update((n) => n + 1);
    if (holdFullSave()) {
      return new Promise<JsSettingsView>((_resolve, reject) => {
        pendingFullReject = reject;
      });
    }
    if (failNextSave()) {
      return Promise.reject(new Error("simulated_disk_full"));
    }
    settings.set(next);
    return Promise.resolve(next);
  };

  return (
    <Window
      id="main"
      kind="normal"
      title="M4 F1 Harness"
      defaultSize={{ width: 920, height: 820 }}
    >
      <View class="flex-1 p-3 gap-2 bg-background">
        <View class="flex-row items-center gap-2">
          <View
            testID="f1-toggle-fail-mode"
            class="px-2 py-1 rounded bg-secondary"
            onPress={() => failNextSave.update((prev) => !prev)}
          >
            <Text class="text-xs">
              {failNextSave() ? "Mode: Fail" : "Mode: Succeed"}
            </Text>
          </View>
          <View
            testID="f1-toggle-hold-mode"
            class="px-2 py-1 rounded bg-secondary"
            onPress={() => holdFullSave.update((prev) => !prev)}
          >
            <Text class="text-xs">
              {holdFullSave() ? "Hold: On" : "Hold: Off"}
            </Text>
          </View>
          <View
            testID="f1-reject-held-save"
            class="px-2 py-1 rounded bg-destructive"
            onPress={() => {
              const fn = pendingFullReject;
              pendingFullReject = null;
              fn?.(new Error("simulated_full_save_failed"));
            }}
          >
            <Text class="text-white text-xs">Reject Held</Text>
          </View>
          <Text testID="f1-save-attempts" class="text-xs text-muted-foreground">
            {`attempts:${saveAttempts()} safety:${settings().outputSafetyMode} l0:${String(settings().showL0Badge)}`}
          </Text>
        </View>

        <SettingsPanel
          testID="f1-settings-panel"
          settings={settings}
          secretStatus={secretStatus}
          onSaveSettings={handleSaveSettings}
        />
      </View>
    </Window>
  );
}

mount(M4SettingsF1Harness);
