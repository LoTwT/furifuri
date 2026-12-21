import { type Accessor, cleanup, computed, linkedSignal, Scroll, signal, Text, View } from "nsh";
import { Input } from "nsh/base";
import type {
  JsConnectivityResult,
  JsPttKeySetting,
  JsSecretStatusView,
  JsSettingsView,
} from "furifuri-native";

export type MaybeAccessor<T> = T | Accessor<T>;

function readMaybe<T>(value: MaybeAccessor<T>): T {
  return typeof value === "function" ? (value as Accessor<T>)() : value;
}

export type ConnectivityState =
  | { phase: "idle" }
  | { phase: "testing" }
  | { phase: "success"; result: JsConnectivityResult }
  | { phase: "error"; message: string; errorKind?: string | null; result?: JsConnectivityResult };

export const OUTPUT_SAFETY_MODES: ReadonlyArray<{
  value: "auto" | "silent" | "voice_first";
  label: string;
  description: string;
}> = [
  { value: "auto", label: "Auto", description: "Follow input modality" },
  { value: "silent", label: "Silent", description: "Never emit speech" },
  { value: "voice_first", label: "VoiceFirst", description: "Speak typed replies too" },
];

export const SINGLE_MODIFIER_PRESETS: ReadonlyArray<{ value: string; label: string }> = [
  { value: "right_alt_option", label: "Right Option / Alt" },
  { value: "right_control", label: "Right Control" },
];

/** Returns true when API key is overridden by an environment variable (read-only). */
export function isEnvOverrideSource(source?: string | null): boolean {
  const normalized = (source ?? "").toLowerCase();
  return normalized === "env_var" || normalized === "env_override" || normalized === "envoverride";
}

/** Formats secret source into a human-readable badge label without exposing secrets. */
export function formatSecretSourceLabel(source?: string | null): string {
  if (isEnvOverrideSource(source)) return "EnvOverride";
  switch ((source ?? "none").toLowerCase()) {
    case "keychain":
      return "Keychain";
    case "memory":
      return "Memory";
    case "none":
    default:
      return "Not Set";
  }
}

function cloneSettings(settings: JsSettingsView): JsSettingsView {
  return {
    provider: { ...settings.provider },
    outputSafetyMode: settings.outputSafetyMode,
    pttBinding: {
      kind: settings.pttBinding.kind,
      modifier: settings.pttBinding.modifier ?? null,
      modifiers: [...settings.pttBinding.modifiers],
      key: settings.pttBinding.key ?? null,
    },
    showL0Badge: settings.showL0Badge,
    quickAskShortcut: settings.quickAskShortcut,
    activeConversationId: settings.activeConversationId ?? null,
  };
}

function formatPttSummary(binding: JsPttKeySetting): string {
  if (binding.kind === "combo") {
    const parts = [...binding.modifiers];
    if (binding.key) parts.push(binding.key);
    return parts.length > 0 ? parts.join("+") : "ctrl+shift+Space";
  }
  return binding.modifier || "right_alt_option";
}

export interface SettingsPanelProps {
  settings: MaybeAccessor<JsSettingsView>;
  secretStatus: MaybeAccessor<JsSecretStatusView>;
  onSaveSettings?: (
    settings: JsSettingsView,
  ) => JsSettingsView | void | Promise<JsSettingsView | void>;
  onSaveApiKey?: (
    apiKey: string,
  ) => JsSecretStatusView | void | Promise<JsSecretStatusView | void>;
  onClearApiKey?: () => JsSecretStatusView | void | Promise<JsSecretStatusView | void>;
  onTestConnectivity?: (model?: string | null) => Promise<JsConnectivityResult>;
  testID?: string;
}

/**
 * Application and provider settings panel:
 * - Masked API key form (`JsSecretStatusView`, `EnvOverride` read-only badge, never echoes plaintext)
 * - Proxy URL, force-direct toggle, primary/lite model IDs
 * - Output safety valve (`Auto` / `Silent` / `VoiceFirst`), PTT key binding, L0 micro-badge toggle
 * - Async connectivity probe (`Promise<JsConnectivityResult>`) with loading, latency, and error states
 */
export function SettingsPanel(props: SettingsPanelProps) {
  let disposed = false;
  let probeSeq = 0;

  const draft = linkedSignal<JsSettingsView>(() => cloneSettings(readMaybe(props.settings)));
  const secretView = linkedSignal<JsSecretStatusView>(() => ({
    ...readMaybe(props.secretStatus),
  }));

  const envOverride = computed(() => isEnvOverrideSource(secretView().source));

  // Local transient input only: cleared on submit, unmount, or entering EnvOverride.
  const apiKeyDraft = linkedSignal<string>(() => {
    envOverride();
    return "";
  });
  const keyActionNotice = signal<string | null>(null);
  const keyActionBusy = signal(false);

  const saveBusy = signal(false);
  const saveNotice = signal<string | null>(null);

  // Invalidate any in-flight connectivity probe whenever parent settings or secretStatus change.
  const connectivity = linkedSignal<ConnectivityState>(() => {
    readMaybe(props.settings);
    readMaybe(props.secretStatus);
    probeSeq += 1;
    return { phase: "idle" };
  });

  cleanup(() => {
    disposed = true;
    probeSeq += 1;
    apiKeyDraft.set("");
  });

  const invalidateConnectivityProbe = () => {
    probeSeq += 1;
    connectivity.set({ phase: "idle" });
  };

  const providerFieldsChanged = (
    prev: JsSettingsView["provider"],
    next: JsSettingsView["provider"],
  ): boolean =>
    prev.providerId !== next.providerId ||
    prev.apiBaseUrl !== next.apiBaseUrl ||
    prev.primaryModel !== next.primaryModel ||
    prev.liteModel !== next.liteModel ||
    prev.proxyUrl !== next.proxyUrl ||
    prev.forceDirect !== next.forceDirect ||
    prev.requestTimeoutMs !== next.requestTimeoutMs;

  const updateDraft = (updater: (prev: JsSettingsView) => JsSettingsView) => {
    let providerChanged = false;
    draft.update((prev) => {
      const next = updater(cloneSettings(prev));
      providerChanged = providerFieldsChanged(prev.provider, next.provider);
      return next;
    });
    if (providerChanged) {
      invalidateConnectivityProbe();
    }
    saveNotice.set(null);
  };

  const handleSaveApiKey = async () => {
    if (keyActionBusy() || envOverride()) return;
    const raw = apiKeyDraft().trim();
    if (!raw) {
      keyActionNotice.set("Please enter an API key before saving.");
      return;
    }
    if (!props.onSaveApiKey) return;

    keyActionBusy.set(true);
    keyActionNotice.set(null);
    try {
      const updated = await Promise.resolve(props.onSaveApiKey(raw));
      if (disposed) return;
      // Immediately scrub plaintext draft from memory/input.
      apiKeyDraft.set("");
      if (updated) {
        secretView.set(updated);
      }
      invalidateConnectivityProbe();
      keyActionNotice.set("API key saved securely.");
    } catch (err) {
      if (disposed) return;
      keyActionNotice.set(`Failed to save API key: ${String(err)}`);
    } finally {
      if (!disposed) {
        keyActionBusy.set(false);
      }
    }
  };

  const handleClearApiKey = async () => {
    if (keyActionBusy() || envOverride()) return;
    if (!props.onClearApiKey) return;

    keyActionBusy.set(true);
    keyActionNotice.set(null);
    try {
      const updated = await Promise.resolve(props.onClearApiKey());
      if (disposed) return;
      apiKeyDraft.set("");
      if (updated) {
        secretView.set(updated);
      }
      invalidateConnectivityProbe();
      keyActionNotice.set("API key cleared.");
    } catch (err) {
      if (disposed) return;
      keyActionNotice.set(`Failed to clear API key: ${String(err)}`);
    } finally {
      if (!disposed) {
        keyActionBusy.set(false);
      }
    }
  };

  const handleSaveSettings = async () => {
    if (saveBusy() || !props.onSaveSettings) return;
    saveBusy.set(true);
    saveNotice.set(null);
    try {
      const payload = cloneSettings(draft());
      payload.provider.proxyUrl = payload.provider.proxyUrl?.trim() || null;
      payload.provider.primaryModel = payload.provider.primaryModel.trim();
      payload.provider.liteModel = payload.provider.liteModel.trim();
      const saved = await Promise.resolve(props.onSaveSettings(payload));
      if (disposed) return;
      if (saved) {
        draft.set(cloneSettings(saved));
      }
      saveNotice.set("Settings saved.");
    } catch (err) {
      if (disposed) return;
      saveNotice.set(`Failed to save settings: ${String(err)}`);
    } finally {
      if (!disposed) {
        saveBusy.set(false);
      }
    }
  };

  const handleTestConnectivity = async () => {
    if (connectivity().phase === "testing" || !props.onTestConnectivity) return;
    const seq = ++probeSeq;
    connectivity.set({ phase: "testing" });
    try {
      const model = draft().provider.primaryModel.trim() || null;
      const result = await props.onTestConnectivity(model);
      if (disposed || seq !== probeSeq) return;
      if (result.ok) {
        connectivity.set({ phase: "success", result });
      } else {
        connectivity.set({
          phase: "error",
          message: result.message || "Connectivity check failed.",
          errorKind: result.errorKind ?? null,
          result,
        });
      }
    } catch (err) {
      if (disposed || seq !== probeSeq) return;
      connectivity.set({
        phase: "error",
        message: err instanceof Error ? err.message : String(err),
      });
    }
  };

  return (
    <Scroll
      testID={props.testID ?? "settings-panel"}
      class="flex-1 rounded-lg border border-border bg-card p-4"
    >
      <View class="gap-4">
        <View class="gap-0.5">
          <Text class="text-foreground text-base font-semibold">Settings</Text>
          <Text class="text-muted-foreground text-xs">
            Provider credentials, network proxy, voice safety valve, and companion behavior.
          </Text>
        </View>

        {/* API Key Section */}
        <View
          testID="settings-api-key-section"
          class="p-3 rounded-md border border-border bg-background gap-2"
        >
          <View class="flex-row items-center justify-between gap-2">
            <Text class="text-foreground text-xs font-semibold">Gemini API Key</Text>
            <View class="flex-row items-center gap-1.5">
              {() =>
                envOverride() ? (
                  <View
                    testID="settings-env-override-badge"
                    class="px-2 py-0.5 rounded-full bg-amber-500/15 border border-amber-500/40"
                  >
                    <Text class="text-amber-600 text-[10px] font-medium">
                      EnvOverride · Read-only
                    </Text>
                  </View>
                ) : (
                  <View
                    testID="settings-secret-source-badge"
                    class="px-2 py-0.5 rounded-full bg-secondary"
                  >
                    <Text class="text-secondary-foreground text-[10px] font-medium">
                      {formatSecretSourceLabel(secretView().source)}
                    </Text>
                  </View>
                )
              }
            </View>
          </View>

          <Text testID="settings-secret-status" class="text-muted-foreground text-xs font-mono">
            {() => {
              const status = secretView();
              if (!status.hasKey) return "Status: No API key configured";
              const hint = status.maskedHint ? ` (${status.maskedHint})` : "";
              return `Status: Configured${hint}`;
            }}
          </Text>

          {() =>
            envOverride() ? (
              <Text
                testID="settings-env-override-note"
                class="text-amber-600 text-[11px]"
              >
                API key is supplied via environment variable. Unset the environment variable to manage keys here.
              </Text>
            ) : (
              <View class="flex-row items-center gap-2">
                <Input
                  testID="settings-api-key-input"
                  value={apiKeyDraft()}
                  masked={true}
                  placeholder="Enter API key (stored in OS keychain, never echoed)"
                  onChange={({ value }) => apiKeyDraft.set(value)}
                  class="flex-1 px-2.5 py-1.5 rounded-md border border-border bg-card text-foreground text-xs"
                />
                <View
                  testID="settings-api-key-save"
                  class="px-3 py-1.5 rounded-md bg-primary"
                  onPress={() => {
                    void handleSaveApiKey();
                  }}
                >
                  <Text class="text-primary-foreground text-xs font-medium">
                    {keyActionBusy() ? "Saving…" : "Save Key"}
                  </Text>
                </View>
                {() =>
                  secretView().hasKey ? (
                    <View
                      testID="settings-api-key-clear"
                      class="px-2.5 py-1.5 rounded-md bg-destructive"
                      onPress={() => {
                        void handleClearApiKey();
                      }}
                    >
                      <Text class="text-white text-xs font-medium">Clear</Text>
                    </View>
                  ) : null
                }
              </View>
            )
          }

          {() =>
            keyActionNotice() ? (
              <Text testID="settings-api-key-notice" class="text-muted-foreground text-[11px]">
                {keyActionNotice()}
              </Text>
            ) : null
          }
        </View>

        {/* Network & Models Section */}
        <View
          testID="settings-provider-section"
          class="p-3 rounded-md border border-border bg-background gap-2.5"
        >
          <Text class="text-foreground text-xs font-semibold">Network & Models</Text>

          <View class="gap-1">
            <Text class="text-muted-foreground text-[11px]">Proxy URL (optional)</Text>
            <Input
              testID="settings-proxy-url-input"
              value={draft().provider.proxyUrl ?? ""}
              placeholder="http://127.0.0.1:7890"
              onChange={({ value }) =>
                updateDraft((next) => {
                  next.provider.proxyUrl = value;
                  return next;
                })
              }
              class="px-2.5 py-1.5 rounded-md border border-border bg-card text-foreground text-xs"
            />
          </View>

          <View class="flex-row items-center justify-between gap-2">
            <View class="gap-0.5 flex-1">
              <Text class="text-foreground text-xs font-medium">Force Direct Connection</Text>
              <Text class="text-muted-foreground text-[11px]">
                Bypass system and configured proxies for API requests.
              </Text>
            </View>
            <View
              testID="settings-force-direct-toggle"
              class={
                draft().provider.forceDirect
                  ? "px-3 py-1 rounded-full bg-primary"
                  : "px-3 py-1 rounded-full bg-secondary"
              }
              onPress={() =>
                updateDraft((next) => {
                  next.provider.forceDirect = !next.provider.forceDirect;
                  return next;
                })
              }
            >
              <Text
                class={
                  draft().provider.forceDirect
                    ? "text-primary-foreground text-xs font-medium"
                    : "text-secondary-foreground text-xs font-medium"
                }
              >
                {draft().provider.forceDirect ? "Direct: On" : "Direct: Off"}
              </Text>
            </View>
          </View>

          <View class="flex-row gap-2">
            <View class="flex-1 gap-1">
              <Text class="text-muted-foreground text-[11px]">Primary Model ID</Text>
              <Input
                testID="settings-primary-model-input"
                value={draft().provider.primaryModel}
                placeholder="gemini-2.5-flash"
                onChange={({ value }) =>
                  updateDraft((next) => {
                    next.provider.primaryModel = value;
                    return next;
                  })
                }
                class="px-2.5 py-1.5 rounded-md border border-border bg-card text-foreground text-xs font-mono"
              />
            </View>
            <View class="flex-1 gap-1">
              <Text class="text-muted-foreground text-[11px]">Lite Model ID</Text>
              <Input
                testID="settings-lite-model-input"
                value={draft().provider.liteModel}
                placeholder="gemini-2.5-flash-lite"
                onChange={({ value }) =>
                  updateDraft((next) => {
                    next.provider.liteModel = value;
                    return next;
                  })
                }
                class="px-2.5 py-1.5 rounded-md border border-border bg-card text-foreground text-xs font-mono"
              />
            </View>
          </View>
        </View>

        {/* Output Safety Valve, PTT, L0 Badge Section */}
        <View
          testID="settings-companion-section"
          class="p-3 rounded-md border border-border bg-background gap-3"
        >
          <Text class="text-foreground text-xs font-semibold">Voice & Companion</Text>

          <View class="gap-1.5">
            <Text class="text-muted-foreground text-[11px]">Output Safety Valve</Text>
            <View class="flex-row gap-2">
              {OUTPUT_SAFETY_MODES.map((mode) => (
                <View
                  testID={`settings-safety-${mode.value}`}
                  class={
                    draft().outputSafetyMode === mode.value
                      ? "flex-1 px-2.5 py-1.5 rounded-md bg-primary"
                      : "flex-1 px-2.5 py-1.5 rounded-md bg-secondary border border-border"
                  }
                  onPress={() =>
                    updateDraft((next) => {
                      next.outputSafetyMode = mode.value;
                      return next;
                    })
                  }
                >
                  <Text
                    class={
                      draft().outputSafetyMode === mode.value
                        ? "text-primary-foreground text-xs font-medium"
                        : "text-secondary-foreground text-xs font-medium"
                    }
                  >
                    {mode.label}
                  </Text>
                  <Text
                    class={
                      draft().outputSafetyMode === mode.value
                        ? "text-primary-foreground/80 text-[10px]"
                        : "text-muted-foreground text-[10px]"
                    }
                  >
                    {mode.description}
                  </Text>
                </View>
              ))}
            </View>
          </View>

          <View class="gap-1.5">
            <View class="flex-row items-center justify-between">
              <Text class="text-muted-foreground text-[11px]">Push-to-Talk Key Binding</Text>
              <Text testID="settings-ptt-summary" class="text-foreground text-[11px] font-mono">
                {formatPttSummary(draft().pttBinding)}
              </Text>
            </View>
            <View class="flex-row gap-2">
              <View
                testID="settings-ptt-mode-single"
                class={
                  draft().pttBinding.kind !== "combo"
                    ? "px-2.5 py-1 rounded-md bg-primary"
                    : "px-2.5 py-1 rounded-md bg-secondary"
                }
                onPress={() =>
                  updateDraft((next) => {
                    next.pttBinding = {
                      kind: "single_modifier",
                      modifier: next.pttBinding.modifier || "right_alt_option",
                      modifiers: [],
                      key: null,
                    };
                    return next;
                  })
                }
              >
                <Text
                  class={
                    draft().pttBinding.kind !== "combo"
                      ? "text-primary-foreground text-xs"
                      : "text-secondary-foreground text-xs"
                  }
                >
                  Single Modifier
                </Text>
              </View>
              <View
                testID="settings-ptt-mode-combo"
                class={
                  draft().pttBinding.kind === "combo"
                    ? "px-2.5 py-1 rounded-md bg-primary"
                    : "px-2.5 py-1 rounded-md bg-secondary"
                }
                onPress={() =>
                  updateDraft((next) => {
                    next.pttBinding = {
                      kind: "combo",
                      modifier: null,
                      modifiers:
                        next.pttBinding.modifiers.length > 0
                          ? next.pttBinding.modifiers
                          : ["ctrl", "shift"],
                      key: next.pttBinding.key || "Space",
                    };
                    return next;
                  })
                }
              >
                <Text
                  class={
                    draft().pttBinding.kind === "combo"
                      ? "text-primary-foreground text-xs"
                      : "text-secondary-foreground text-xs"
                  }
                >
                  Key Combo
                </Text>
              </View>
            </View>

            {() =>
              draft().pttBinding.kind === "combo" ? (
                <Input
                  testID="settings-ptt-combo-key-input"
                  value={draft().pttBinding.key ?? ""}
                  placeholder="Space"
                  onChange={({ value }) =>
                    updateDraft((next) => {
                      next.pttBinding.key = value;
                      return next;
                    })
                  }
                  class="px-2.5 py-1.5 rounded-md border border-border bg-card text-foreground text-xs font-mono"
                />
              ) : (
                <View class="flex-row gap-2">
                  {SINGLE_MODIFIER_PRESETS.map((preset) => (
                    <View
                      testID={`settings-ptt-preset-${preset.value}`}
                      class={
                        draft().pttBinding.modifier === preset.value
                          ? "px-2.5 py-1 rounded-md bg-primary/20 border border-primary"
                          : "px-2.5 py-1 rounded-md bg-secondary"
                      }
                      onPress={() =>
                        updateDraft((next) => {
                          next.pttBinding = {
                            kind: "single_modifier",
                            modifier: preset.value,
                            modifiers: [],
                            key: null,
                          };
                          return next;
                        })
                      }
                    >
                      <Text class="text-foreground text-[11px]">{preset.label}</Text>
                    </View>
                  ))}
                </View>
              )
            }
          </View>

          <View class="flex-row items-center justify-between gap-2 pt-1 border-t border-border/60">
            <View class="gap-0.5 flex-1">
              <Text class="text-foreground text-xs font-medium">L0 Desktop Micro-Badge</Text>
              <Text class="text-muted-foreground text-[11px]">
                Show optional floating companion indicator on desktop (default tray-only).
              </Text>
            </View>
            <View
              testID="settings-l0-badge-toggle"
              class={
                draft().showL0Badge
                  ? "px-3 py-1 rounded-full bg-primary"
                  : "px-3 py-1 rounded-full bg-secondary"
              }
              onPress={() =>
                updateDraft((next) => {
                  next.showL0Badge = !next.showL0Badge;
                  return next;
                })
              }
            >
              <Text
                class={
                  draft().showL0Badge
                    ? "text-primary-foreground text-xs font-medium"
                    : "text-secondary-foreground text-xs font-medium"
                }
              >
                {draft().showL0Badge ? "L0 Badge: On" : "L0 Badge: Off"}
              </Text>
            </View>
          </View>
        </View>

        {/* Actions & Async Connectivity Test */}
        <View class="gap-2">
          <View class="flex-row items-center gap-2">
            <View
              testID="settings-save-button"
              class="px-3.5 py-2 rounded-md bg-primary"
              onPress={() => {
                void handleSaveSettings();
              }}
            >
              <Text class="text-primary-foreground text-xs font-medium">
                {saveBusy() ? "Saving…" : "Save Settings"}
              </Text>
            </View>
            <View
              testID="settings-test-connectivity-button"
              class={
                connectivity().phase === "testing"
                  ? "px-3.5 py-2 rounded-md bg-secondary/60"
                  : "px-3.5 py-2 rounded-md bg-secondary"
              }
              onPress={() => {
                void handleTestConnectivity();
              }}
            >
              <Text class="text-secondary-foreground text-xs font-medium">
                {connectivity().phase === "testing"
                  ? "Testing Connectivity…"
                  : "Test Connectivity"}
              </Text>
            </View>
          </View>

          {() =>
            saveNotice() ? (
              <Text testID="settings-save-notice" class="text-muted-foreground text-xs">
                {saveNotice()}
              </Text>
            ) : null
          }

          {() => {
            const state = connectivity();
            if (state.phase === "idle") return null;
            if (state.phase === "testing") {
              return (
                <View
                  testID="settings-connectivity-loading"
                  class="p-2.5 rounded-md border border-sky-500/40 bg-sky-500/10"
                >
                  <Text class="text-sky-600 text-xs">
                    Probing provider endpoint…
                  </Text>
                </View>
              );
            }
            if (state.phase === "success") {
              const res = state.result;
              return (
                <View
                  testID="settings-connectivity-result"
                  class="p-2.5 rounded-md border border-emerald-500/40 bg-emerald-500/10 gap-0.5"
                >
                  <Text class="text-emerald-600 text-xs font-medium">
                    {`Connected · ${res.model} · ${res.latencyMs}ms · ${res.usedProxy ? "proxy" : "direct"}`}
                  </Text>
                  <Text class="text-muted-foreground text-[11px]">{res.message}</Text>
                </View>
              );
            }
            return (
              <View
                testID="settings-connectivity-error"
                class="p-2.5 rounded-md border border-destructive/40 bg-destructive/10 gap-0.5"
              >
                <Text class="text-destructive text-xs font-medium">
                  {state.errorKind
                    ? `Connectivity failed (${state.errorKind})`
                    : "Connectivity failed"}
                </Text>
                <Text class="text-destructive text-[11px]">{state.message}</Text>
              </View>
            );
          }}
        </View>
      </View>
    </Scroll>
  );
}
