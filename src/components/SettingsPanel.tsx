import {
  type Accessor,
  cleanup,
  computed,
  linkedSignal,
  Scroll,
  signal,
  Text,
  untracked,
  View,
} from "nsh";
import { Input } from "nsh/base";
import type {
  JsAccessibilityStatusView,
  JsAudioTransportInfo,
  JsConnectivityResult,
  JsDesktopSettingsView,
  JsMemoryRecord,
  JsPersonaSettingsView,
  JsPttKeySetting,
  JsScreenCaptureStatusView,
  JsSecretStatusView,
  JsSettingsView,
  JsUpdateMemoryInput,
  JsUpsertMemoryInput,
  JsVoiceSettingsView,
  JsVoiceStatus,
  PttStatusSnapshot,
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

export const TTS_BACKEND_OPTIONS: ReadonlyArray<{
  value: "gemini" | "os_native";
  label: string;
  description: string;
}> = [
  { value: "gemini", label: "Gemini", description: "Streaming cloud TTS" },
  { value: "os_native", label: "OS Native", description: "Local system speech" },
];

export const VOICE_TRANSPORT_MODE_OPTIONS: ReadonlyArray<{
  value: "cascade" | "live";
  label: string;
  description: string;
}> = [
  {
    value: "cascade",
    label: "标准级联（默认）",
    description: "STT → LLM → TTS 稳定链路",
  },
  {
    value: "live",
    label: "Live 全双工语音（实验性）",
    description: "直连 gemini-live-1 低延迟打断",
  },
];

const VALID_VOICE_TRANSPORT_MODES = new Set(["cascade", "live"]);
export const DEFAULT_LIVE_MODEL = "gemini-live-1";
export const DEFAULT_LIVE_IDLE_SLEEP_SECS = 45;
export const MIN_LIVE_IDLE_SLEEP_SECS = 10;
export const MAX_LIVE_IDLE_SLEEP_SECS = 300;
export const DEFAULT_LIVE_HANDS_FREE_SILENCE_SECS = 18;
export const MIN_LIVE_HANDS_FREE_SILENCE_SECS = 5;
export const MAX_LIVE_HANDS_FREE_SILENCE_SECS = 60;

export const DESKTOP_APPROVAL_MODE_OPTIONS: ReadonlyArray<{
  value: "strict" | "relaxed";
  label: string;
  description: string;
}> = [
  {
    value: "strict",
    label: "严格模式（默认）",
    description: "受污染轮次与外部操作均确认",
  },
  {
    value: "relaxed",
    label: "日常畅行",
    description: "本地原生应用基础操作免确认",
  },
];

const VALID_DESKTOP_APPROVAL_MODES = new Set(["strict", "relaxed"]);
const VALID_DESKTOP_APPROVAL_POLICIES = new Set(["tainted", "always"]);

export const MEMORY_CATEGORY_OPTIONS: ReadonlyArray<{
  value: "preference" | "profile" | "workflow" | "note";
  label: string;
}> = [
  { value: "preference", label: "Preference" },
  { value: "profile", label: "Profile" },
  { value: "workflow", label: "Workflow" },
  { value: "note", label: "Note" },
];

export const MAX_COMPANION_NAME_CHARS = 64;
export const MAX_USER_NICKNAME_CHARS = 64;
export const MAX_PERSONA_PROMPT_CHARS = 2000;

/** Canonical default `JsPersonaSettingsView` matching Rust `PersonaSettings::default()`. */
export function defaultPersonaSettingsView(): JsPersonaSettingsView {
  return {
    companionName: "Furifuri",
    userNickname: "",
    personaPrompt: "",
    memoryEnabled: true,
  };
}

/** Clones and normalizes an optional `JsPersonaSettingsView` with canonical defaults. */
export function normalizePersonaSettings(
  persona?: JsPersonaSettingsView | null,
): JsPersonaSettingsView {
  const base = defaultPersonaSettingsView();
  if (!persona) return base;
  const companionName = (persona.companionName ?? "").trim() || base.companionName;
  return {
    companionName,
    userNickname: (persona.userNickname ?? "").trim(),
    personaPrompt: (persona.personaPrompt ?? "").trim(),
    memoryEnabled: Boolean(persona.memoryEnabled ?? base.memoryEnabled),
  };
}

/** Validates persona settings length caps matching Rust `PersonaSettings::validate`. */
export function validatePersonaSettings(
  persona: JsPersonaSettingsView,
): string | null {
  const nameLen = Array.from((persona.companionName ?? "").trim()).length;
  if (nameLen > MAX_COMPANION_NAME_CHARS) {
    return `Companion name must be at most ${MAX_COMPANION_NAME_CHARS} characters.`;
  }
  const nickLen = Array.from((persona.userNickname ?? "").trim()).length;
  if (nickLen > MAX_USER_NICKNAME_CHARS) {
    return `User nickname must be at most ${MAX_USER_NICKNAME_CHARS} characters.`;
  }
  const promptLen = Array.from((persona.personaPrompt ?? "").trim()).length;
  if (promptLen > MAX_PERSONA_PROMPT_CHARS) {
    return `Persona prompt must be at most ${MAX_PERSONA_PROMPT_CHARS} characters.`;
  }
  return null;
}

/** Canonical default `JsDesktopSettingsView` matching Rust `DesktopSettings::default()`. */
export function defaultDesktopSettingsView(): JsDesktopSettingsView {
  return {
    approvalMode: "strict",
    openAppApproval: "tainted",
    openUrlApproval: "tainted",
    quitAppApproval: "always",
    screenCaptureEnabled: false,
    axReadEnabled: false,
    uiControlEnabled: false,
  };
}

/** Clones and normalizes an optional `JsDesktopSettingsView` with fail-safe defaults. */
export function normalizeDesktopSettings(
  desktop?: JsDesktopSettingsView | null,
): JsDesktopSettingsView {
  const base = defaultDesktopSettingsView();
  if (!desktop) return base;
  const approvalMode =
    desktop.approvalMode && VALID_DESKTOP_APPROVAL_MODES.has(desktop.approvalMode)
      ? desktop.approvalMode
      : base.approvalMode;
  const openApp = VALID_DESKTOP_APPROVAL_POLICIES.has(desktop.openAppApproval)
    ? desktop.openAppApproval
    : base.openAppApproval;
  const openUrl = VALID_DESKTOP_APPROVAL_POLICIES.has(desktop.openUrlApproval)
    ? desktop.openUrlApproval
    : base.openUrlApproval;
  const quitApp =
    desktop.quitAppApproval &&
    VALID_DESKTOP_APPROVAL_POLICIES.has(desktop.quitAppApproval)
      ? desktop.quitAppApproval
      : base.quitAppApproval;
  return {
    approvalMode,
    openAppApproval: openApp,
    openUrlApproval: openUrl,
    quitAppApproval: quitApp,
    screenCaptureEnabled: Boolean(desktop.screenCaptureEnabled ?? false),
    axReadEnabled: Boolean(desktop.axReadEnabled ?? false),
    uiControlEnabled: Boolean(desktop.uiControlEnabled ?? false),
  };
}

/** Formats screen recording permission status into a clear localized badge label. */
export function formatScreenCapturePermissionLabel(status?: string | null): string {
  switch ((status ?? "unsupported").trim().toLowerCase()) {
    case "granted":
      return "已授权";
    case "denied":
      return "未授权";
    case "unsupported":
    default:
      return "不支持";
  }
}

export interface AccessibilityStatusBadge {
  status: "ready" | "disabled_in_app_settings" | "os_permission_required" | "unsupported";
  osPermission: "granted" | "denied" | "unsupported";
  label: string;
}

/**
 * Computes the unified three-state Accessibility badge from the optimistic app toggle
 * (`axReadEnabled`) and read-only OS permission status (`granted` / `denied` / `unsupported`).
 */
export function formatAccessibilityStatusBadge(
  axReadEnabled: boolean,
  statusView?: JsAccessibilityStatusView | null,
): AccessibilityStatusBadge {
  const rawPerm = (statusView?.osPermission ?? "unsupported").trim().toLowerCase();
  const osPermission: "granted" | "denied" | "unsupported" =
    rawPerm === "granted"
      ? "granted"
      : rawPerm === "denied"
        ? "denied"
        : "unsupported";

  if (!axReadEnabled) {
    return {
      status: "disabled_in_app_settings",
      osPermission,
      label: `已在应用内关闭（系统权限：${formatScreenCapturePermissionLabel(osPermission)}）`,
    };
  }
  if (osPermission === "granted") {
    return {
      status: "ready",
      osPermission,
      label: "已就绪",
    };
  }
  if (osPermission === "denied") {
    return {
      status: "os_permission_required",
      osPermission,
      label: "需系统辅助功能权限",
    };
  }
  return {
    status: "unsupported",
    osPermission,
    label: "当前平台暂不支持",
  };
}

/** Validates desktop action approval policies matching Rust `DesktopSettings::validate`. */
export function validateDesktopSettings(
  desktop: JsDesktopSettingsView,
): string | null {
  const mode = desktop.approvalMode ?? "strict";
  if (!VALID_DESKTOP_APPROVAL_MODES.has(mode)) {
    return `Unsupported desktop approval mode "${mode}".`;
  }
  if (!VALID_DESKTOP_APPROVAL_POLICIES.has(desktop.openAppApproval)) {
    return `Unsupported open_app approval policy "${desktop.openAppApproval}".`;
  }
  if (!VALID_DESKTOP_APPROVAL_POLICIES.has(desktop.openUrlApproval)) {
    return `Unsupported open_url approval policy "${desktop.openUrlApproval}".`;
  }
  const quitPolicy = desktop.quitAppApproval ?? "always";
  if (!VALID_DESKTOP_APPROVAL_POLICIES.has(quitPolicy)) {
    return `Unsupported quit_app approval policy "${quitPolicy}".`;
  }
  return null;
}

/** Canonical default `JsVoiceSettingsView` matching Rust `VoiceSettings::default()`. */
export function defaultVoiceSettingsView(): JsVoiceSettingsView {
  return {
    sttModel: "gemini-transcribe-live-1",
    ttsModel: "gemini-3.8-flash-lite-tts",
    ttsVoice: "Kore",
    ttsBackend: "gemini",
    inputDeviceId: null,
    followUpEnabled: true,
    followUpWindowMs: 6000,
    disableFollowUpOnBluetooth: true,
    nearFieldRmsRatio: 0.5,
    pttChimeEnabled: true,
    firstSentenceMinChars: 12,
    speechBudgetChars: 120,
    hotwordsEnabled: true,
    statusHintsEnabled: true,
    voiceTransportMode: "cascade",
    liveModel: DEFAULT_LIVE_MODEL,
    liveIdleSleepSecs: DEFAULT_LIVE_IDLE_SLEEP_SECS,
    liveHandsFreeSilenceSecs: DEFAULT_LIVE_HANDS_FREE_SILENCE_SECS,
  };
}

/** Clones and normalizes an optional `JsVoiceSettingsView` with canonical defaults. */
export function normalizeVoiceSettings(
  voice?: JsVoiceSettingsView | null,
): JsVoiceSettingsView {
  const base = defaultVoiceSettingsView();
  if (!voice) return base;
  const transportMode =
    voice.voiceTransportMode && VALID_VOICE_TRANSPORT_MODES.has(voice.voiceTransportMode)
      ? voice.voiceTransportMode
      : base.voiceTransportMode;
  return {
    ...(voice.apiBaseUrl !== undefined ? { apiBaseUrl: voice.apiBaseUrl } : {}),
    sttModel: voice.sttModel ?? base.sttModel,
    ttsModel: voice.ttsModel ?? base.ttsModel,
    ttsVoice: voice.ttsVoice ?? base.ttsVoice,
    ttsBackend: voice.ttsBackend ?? base.ttsBackend,
    inputDeviceId: voice.inputDeviceId ?? null,
    followUpEnabled: voice.followUpEnabled ?? base.followUpEnabled,
    followUpWindowMs: voice.followUpWindowMs ?? base.followUpWindowMs,
    disableFollowUpOnBluetooth:
      voice.disableFollowUpOnBluetooth ?? base.disableFollowUpOnBluetooth,
    nearFieldRmsRatio: voice.nearFieldRmsRatio ?? base.nearFieldRmsRatio,
    pttChimeEnabled: voice.pttChimeEnabled ?? base.pttChimeEnabled,
    firstSentenceMinChars:
      voice.firstSentenceMinChars ?? base.firstSentenceMinChars,
    speechBudgetChars: voice.speechBudgetChars ?? base.speechBudgetChars,
    hotwordsEnabled: voice.hotwordsEnabled ?? base.hotwordsEnabled,
    statusHintsEnabled: voice.statusHintsEnabled ?? base.statusHintsEnabled,
    voiceTransportMode: transportMode,
    liveModel: (voice.liveModel ?? "").trim() || base.liveModel,
    liveIdleSleepSecs: voice.liveIdleSleepSecs ?? base.liveIdleSleepSecs,
    liveHandsFreeSilenceSecs:
      voice.liveHandsFreeSilenceSecs ?? base.liveHandsFreeSilenceSecs,
  };
}

export const MIN_FOLLOW_UP_WINDOW_MS = 1000;
export const MAX_FOLLOW_UP_WINDOW_MS = 30000;
export const MIN_NEAR_FIELD_RMS_RATIO = 0.0;
export const MAX_NEAR_FIELD_RMS_RATIO = 2.0;
export const MIN_FIRST_SENTENCE_MIN_CHARS = 1;
const VALID_TTS_BACKENDS = new Set(["gemini", "os_native", "mock"]);
const VALID_SINGLE_MODIFIER_IDS = new Set([
  "right_alt_option",
  "right_option",
  "right_alt",
  "roption",
  "ralt",
  "left_alt_option",
  "left_option",
  "left_alt",
  "loption",
  "lalt",
  "right_control",
  "right_ctrl",
  "rctrl",
  "left_control",
  "left_ctrl",
  "lctrl",
  "right_shift",
  "rshift",
  "left_shift",
  "lshift",
]);
const VALID_COMBO_MODIFIERS = new Set([
  "ctrl",
  "control",
  "alt",
  "option",
  "opt",
  "shift",
  "meta",
  "cmd",
  "command",
  "super",
  "win",
]);

function isValidPttComboKey(rawKey: string): boolean {
  const upper = rawKey.trim().toUpperCase();
  if (upper === "SPACE") return true;
  if (/^(KEY)?[A-Z]$/.test(upper)) return true;
  if (/^(DIGIT)?[0-9]$/.test(upper)) return true;
  if (/^F([1-9]|1[0-2])$/.test(upper)) return true;
  return false;
}

/**
 * Validates `JsPttKeySetting` strictly matching Rust `furifuri-ptt` / `bridge_ptt::parse_binding`.
 * Blank `combo.key` normalizes to `"Space"` and blank `single_modifier.modifier` normalizes
 * to `"right_alt_option"`. Returns `null` when valid or a human-readable error message.
 */
export function validatePttBinding(binding: JsPttKeySetting): string | null {
  const kind = (binding.kind ?? "").trim().toLowerCase();
  if (kind === "single_modifier" || kind === "single" || kind === "modifier") {
    const mod = (binding.modifier ?? "").trim().toLowerCase();
    if (mod.length > 0 && !VALID_SINGLE_MODIFIER_IDS.has(mod)) {
      return `Unsupported single modifier "${binding.modifier}".`;
    }
    return null;
  }
  if (kind === "combo" || kind === "hotkey") {
    const cleanedMods = (binding.modifiers ?? [])
      .map((m) => m.trim().toLowerCase())
      .filter((m) => m.length > 0);
    if (cleanedMods.length === 0) {
      return "Combo binding must include at least one modifier.";
    }
    for (const mod of cleanedMods) {
      if (!VALID_COMBO_MODIFIERS.has(mod)) {
        return `Unsupported combo modifier "${mod}".`;
      }
    }
    const normalizedKey = (binding.key ?? "").trim() || "Space";
    if (!isValidPttComboKey(normalizedKey)) {
      return `Unsupported combo key "${normalizedKey}" (supported: Space, A-Z, 0-9, F1-F12).`;
    }
    return null;
  }
  return `Unsupported PTT binding kind "${binding.kind}".`;
}

/**
 * Validates voice settings strictly matching Rust `VoiceSettings::validate` and
 * `bridge_voice.rs::TryFrom<JsVoiceSettingsView>`. Returns `null` when valid or a
 * human-readable error message when invalid.
 */
export function validateVoiceSettings(voice: JsVoiceSettingsView): string | null {
  if (!voice.sttModel || voice.sttModel.trim().length === 0) {
    return "STT Model must not be empty.";
  }
  if (!voice.ttsModel || voice.ttsModel.trim().length === 0) {
    return "TTS Model must not be empty.";
  }
  if (!voice.ttsVoice || voice.ttsVoice.trim().length === 0) {
    return "TTS Voice must not be empty.";
  }
  if (!VALID_TTS_BACKENDS.has(voice.ttsBackend)) {
    return `Unsupported TTS backend "${voice.ttsBackend}".`;
  }
  if (
    !Number.isFinite(voice.followUpWindowMs) ||
    !Number.isInteger(voice.followUpWindowMs) ||
    voice.followUpWindowMs < MIN_FOLLOW_UP_WINDOW_MS ||
    voice.followUpWindowMs > MAX_FOLLOW_UP_WINDOW_MS
  ) {
    return `Follow-up Window must be an integer between ${MIN_FOLLOW_UP_WINDOW_MS} and ${MAX_FOLLOW_UP_WINDOW_MS} ms.`;
  }
  if (
    !Number.isFinite(voice.nearFieldRmsRatio) ||
    !Number.isFinite(Math.fround(voice.nearFieldRmsRatio)) ||
    voice.nearFieldRmsRatio < MIN_NEAR_FIELD_RMS_RATIO ||
    voice.nearFieldRmsRatio > MAX_NEAR_FIELD_RMS_RATIO
  ) {
    return `Near-field RMS Ratio must be a finite number between ${MIN_NEAR_FIELD_RMS_RATIO} and ${MAX_NEAR_FIELD_RMS_RATIO}.`;
  }
  if (
    !Number.isFinite(voice.firstSentenceMinChars) ||
    !Number.isInteger(voice.firstSentenceMinChars) ||
    voice.firstSentenceMinChars < MIN_FIRST_SENTENCE_MIN_CHARS
  ) {
    return `First-sentence minimum characters must be an integer >= ${MIN_FIRST_SENTENCE_MIN_CHARS}.`;
  }
  if (
    !Number.isFinite(voice.speechBudgetChars) ||
    !Number.isInteger(voice.speechBudgetChars) ||
    voice.speechBudgetChars < voice.firstSentenceMinChars
  ) {
    return "Speech budget characters must be an integer >= firstSentenceMinChars.";
  }
  const transportMode = voice.voiceTransportMode ?? "cascade";
  if (!VALID_VOICE_TRANSPORT_MODES.has(transportMode)) {
    return `Unsupported voice transport mode "${transportMode}".`;
  }
  const liveModel = voice.liveModel ?? DEFAULT_LIVE_MODEL;
  if (liveModel.trim().length === 0) {
    return "Live Model must not be empty.";
  }
  const liveIdleSleepSecs = voice.liveIdleSleepSecs ?? DEFAULT_LIVE_IDLE_SLEEP_SECS;
  if (
    !Number.isFinite(liveIdleSleepSecs) ||
    !Number.isInteger(liveIdleSleepSecs) ||
    liveIdleSleepSecs < MIN_LIVE_IDLE_SLEEP_SECS ||
    liveIdleSleepSecs > MAX_LIVE_IDLE_SLEEP_SECS
  ) {
    return `Live Idle Sleep must be an integer between ${MIN_LIVE_IDLE_SLEEP_SECS} and ${MAX_LIVE_IDLE_SLEEP_SECS} seconds.`;
  }
  const liveHandsFreeSilenceSecs =
    voice.liveHandsFreeSilenceSecs ?? DEFAULT_LIVE_HANDS_FREE_SILENCE_SECS;
  if (
    !Number.isFinite(liveHandsFreeSilenceSecs) ||
    !Number.isInteger(liveHandsFreeSilenceSecs) ||
    liveHandsFreeSilenceSecs < MIN_LIVE_HANDS_FREE_SILENCE_SECS ||
    liveHandsFreeSilenceSecs > MAX_LIVE_HANDS_FREE_SILENCE_SECS
  ) {
    return `Live Hands-Free Silence must be an integer between ${MIN_LIVE_HANDS_FREE_SILENCE_SECS} and ${MAX_LIVE_HANDS_FREE_SILENCE_SECS} seconds.`;
  }
  return null;
}

/** Formats audio transport kind into a compact human-readable badge label. */
export function formatAudioTransportLabel(transport?: string | null): string {
  switch ((transport ?? "unknown").toLowerCase()) {
    case "built_in":
      return "Built-in";
    case "usb":
      return "USB";
    case "bluetooth":
      return "Bluetooth";
    case "other":
      return "Other";
    case "unknown":
    default:
      return "Unknown";
  }
}

function formatBoolDiagnostic(
  value: boolean | null | undefined,
  trueLabel: string,
  falseLabel: string,
): string {
  if (value === true) return trueLabel;
  if (value === false) return falseLabel;
  return "N/A";
}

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
    voice: normalizeVoiceSettings(settings.voice),
    desktop: normalizeDesktopSettings(settings.desktop),
    persona: normalizePersonaSettings(settings.persona),
  };
}

function formatPttSummary(binding: JsPttKeySetting): string {
  if (binding.kind === "combo") {
    const parts = [...binding.modifiers];
    const key = binding.key?.trim() || "Space";
    parts.push(key);
    return parts.length > 0 ? parts.join("+") : "ctrl+shift+Space";
  }
  return binding.modifier?.trim() || "right_alt_option";
}

export interface SettingsPanelProps {
  settings: MaybeAccessor<JsSettingsView>;
  secretStatus: MaybeAccessor<JsSecretStatusView>;
  voiceStatus?: MaybeAccessor<JsVoiceStatus | null | undefined>;
  audioTransports?: MaybeAccessor<JsAudioTransportInfo[] | null | undefined>;
  pttDiagnostics?: MaybeAccessor<PttStatusSnapshot | null | undefined>;
  screenCaptureStatus?: MaybeAccessor<JsScreenCaptureStatusView | null | undefined>;
  accessibilityStatus?: MaybeAccessor<JsAccessibilityStatusView | null | undefined>;
  memories?: MaybeAccessor<JsMemoryRecord[] | null | undefined>;
  onRefreshMemories?: () =>
    | JsMemoryRecord[]
    | void
    | Promise<JsMemoryRecord[] | void>;
  onUpsertMemory?: (
    input: JsUpsertMemoryInput,
  ) => JsMemoryRecord | void | Promise<JsMemoryRecord | void>;
  onUpdateMemory?: (
    input: JsUpdateMemoryInput,
  ) => JsMemoryRecord | void | Promise<JsMemoryRecord | void>;
  onDeleteMemory?: (
    idOrKey: string,
  ) => boolean | void | Promise<boolean | void>;
  onClearMemories?: () => number | void | Promise<number | void>;
  onRequestScreenCapturePermission?: () =>
    | JsScreenCaptureStatusView
    | void
    | Promise<JsScreenCaptureStatusView | void>;
  onRequestAccessibilityPermission?: () =>
    | JsAccessibilityStatusView
    | void
    | Promise<JsAccessibilityStatusView | void>;
  onRefreshDiagnostics?: () => void | Promise<void>;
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
interface InstantSettingsSlice {
  outputSafetyMode: string;
  showL0Badge: boolean;
  statusHintsEnabled: boolean;
  voiceTransportMode: string;
  approvalMode: string;
  openAppApproval: string;
  openUrlApproval: string;
  quitAppApproval: string;
  screenCaptureEnabled: boolean;
  axReadEnabled: boolean;
  uiControlEnabled: boolean;
  memoryEnabled: boolean;
}

function extractInstantSlice(settings: JsSettingsView): InstantSettingsSlice {
  const voice = normalizeVoiceSettings(settings.voice);
  const desktop = normalizeDesktopSettings(settings.desktop);
  const persona = normalizePersonaSettings(settings.persona);
  return {
    outputSafetyMode: settings.outputSafetyMode,
    showL0Badge: Boolean(settings.showL0Badge),
    statusHintsEnabled: Boolean(voice.statusHintsEnabled ?? true),
    voiceTransportMode: voice.voiceTransportMode ?? "cascade",
    approvalMode: desktop.approvalMode ?? "strict",
    openAppApproval: desktop.openAppApproval,
    openUrlApproval: desktop.openUrlApproval,
    quitAppApproval: desktop.quitAppApproval ?? "always",
    screenCaptureEnabled: Boolean(desktop.screenCaptureEnabled),
    axReadEnabled: Boolean(desktop.axReadEnabled),
    uiControlEnabled: Boolean(desktop.uiControlEnabled),
    memoryEnabled: Boolean(persona.memoryEnabled),
  };
}

function applyInstantSlice(
  base: JsSettingsView,
  patch: Partial<InstantSettingsSlice>,
): JsSettingsView {
  const next = cloneSettings(base);
  if (patch.outputSafetyMode !== undefined) {
    next.outputSafetyMode = patch.outputSafetyMode;
  }
  if (patch.showL0Badge !== undefined) {
    next.showL0Badge = patch.showL0Badge;
  }
  if (patch.statusHintsEnabled !== undefined || patch.voiceTransportMode !== undefined) {
    const voice = normalizeVoiceSettings(next.voice);
    if (patch.statusHintsEnabled !== undefined) {
      voice.statusHintsEnabled = patch.statusHintsEnabled;
    }
    if (patch.voiceTransportMode !== undefined) {
      voice.voiceTransportMode = patch.voiceTransportMode;
    }
    next.voice = voice;
  }
  const desktop = normalizeDesktopSettings(next.desktop);
  if (patch.approvalMode !== undefined) {
    desktop.approvalMode = patch.approvalMode;
  }
  if (patch.openAppApproval !== undefined) {
    desktop.openAppApproval = patch.openAppApproval;
  }
  if (patch.openUrlApproval !== undefined) {
    desktop.openUrlApproval = patch.openUrlApproval;
  }
  if (patch.quitAppApproval !== undefined) {
    desktop.quitAppApproval = patch.quitAppApproval;
  }
  if (patch.screenCaptureEnabled !== undefined) {
    desktop.screenCaptureEnabled = patch.screenCaptureEnabled;
  }
  if (patch.axReadEnabled !== undefined) {
    desktop.axReadEnabled = patch.axReadEnabled;
  }
  if (patch.uiControlEnabled !== undefined) {
    desktop.uiControlEnabled = patch.uiControlEnabled;
  }
  next.desktop = desktop;

  const persona = normalizePersonaSettings(next.persona);
  if (patch.memoryEnabled !== undefined) {
    persona.memoryEnabled = patch.memoryEnabled;
  }
  next.persona = persona;
  return next;
}

function serializeFormFields(settings: JsSettingsView): string {
  const {
    statusHintsEnabled: _instantStatusHints,
    voiceTransportMode: _instantVoiceTransportMode,
    ...manualVoice
  } = normalizeVoiceSettings(settings.voice);
  const persona = normalizePersonaSettings(settings.persona);
  return JSON.stringify({
    provider: {
      providerId: settings.provider.providerId,
      apiBaseUrl: settings.provider.apiBaseUrl,
      primaryModel: settings.provider.primaryModel,
      liteModel: settings.provider.liteModel,
      plannerModel: settings.provider.plannerModel ?? null,
      proxyUrl: settings.provider.proxyUrl ?? null,
      forceDirect: Boolean(settings.provider.forceDirect),
      requestTimeoutMs: settings.provider.requestTimeoutMs,
    },
    pttBinding: {
      kind: settings.pttBinding.kind,
      modifier: settings.pttBinding.modifier ?? null,
      modifiers: [...settings.pttBinding.modifiers],
      key: settings.pttBinding.key ?? null,
    },
    quickAskShortcut: settings.quickAskShortcut,
    voice: manualVoice,
    persona: {
      companionName: persona.companionName,
      userNickname: persona.userNickname,
      personaPrompt: persona.personaPrompt,
    },
  });
}

function areStringArraysEqual(a: readonly string[], b: readonly string[]): boolean {
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i += 1) {
    if (a[i] !== b[i]) return false;
  }
  return true;
}

function hasUnsavedFormEdits(
  draft: JsSettingsView,
  saved: JsSettingsView,
  followUpWindowText: string,
  nearFieldRatioText: string,
): boolean {
  if ((draft.provider.proxyUrl ?? "") !== (saved.provider.proxyUrl ?? "")) return true;
  if (Boolean(draft.provider.forceDirect) !== Boolean(saved.provider.forceDirect)) return true;
  if (draft.provider.primaryModel !== saved.provider.primaryModel) return true;
  if (draft.provider.liteModel !== saved.provider.liteModel) return true;
  if ((draft.provider.plannerModel ?? "") !== (saved.provider.plannerModel ?? "")) return true;

  if (draft.pttBinding.kind !== saved.pttBinding.kind) return true;
  if ((draft.pttBinding.modifier ?? null) !== (saved.pttBinding.modifier ?? null)) return true;
  if ((draft.pttBinding.key ?? null) !== (saved.pttBinding.key ?? null)) return true;
  if (!areStringArraysEqual(draft.pttBinding.modifiers, saved.pttBinding.modifiers)) return true;

  if (draft.quickAskShortcut !== saved.quickAskShortcut) return true;

  const dv = normalizeVoiceSettings(draft.voice);
  const sv = normalizeVoiceSettings(saved.voice);
  if (dv.sttModel !== sv.sttModel) return true;
  if (dv.ttsBackend !== sv.ttsBackend) return true;
  if (dv.ttsModel !== sv.ttsModel) return true;
  if (dv.ttsVoice !== sv.ttsVoice) return true;
  if ((dv.inputDeviceId ?? null) !== (sv.inputDeviceId ?? null)) return true;
  if (Boolean(dv.followUpEnabled) !== Boolean(sv.followUpEnabled)) return true;
  if (Boolean(dv.disableFollowUpOnBluetooth) !== Boolean(sv.disableFollowUpOnBluetooth)) {
    return true;
  }
  if (Boolean(dv.pttChimeEnabled) !== Boolean(sv.pttChimeEnabled)) return true;
  if (Boolean(dv.hotwordsEnabled) !== Boolean(sv.hotwordsEnabled)) return true;
  if (followUpWindowText !== String(sv.followUpWindowMs)) return true;
  if (nearFieldRatioText !== String(sv.nearFieldRmsRatio)) return true;

  const dp = draft.persona ?? defaultPersonaSettingsView();
  const sp = normalizePersonaSettings(saved.persona);
  if ((dp.companionName ?? "") !== sp.companionName) return true;
  if ((dp.userNickname ?? "") !== sp.userNickname) return true;
  if ((dp.personaPrompt ?? "") !== sp.personaPrompt) return true;

  return false;
}

export function SettingsPanel(props: SettingsPanelProps) {
  let disposed = false;
  let probeSeq = 0;

  // Track only manual-save form fields so instant toggle/policy saves updating `props.settings`
  // NEVER reset or discard unsaved user edits in text boxes, shortcuts, or voice inputs.
  const savedFormSig = computed(() => serializeFormFields(readMaybe(props.settings)));
  const draft = linkedSignal<JsSettingsView>(() => {
    savedFormSig();
    return untracked(() => cloneSettings(readMaybe(props.settings)));
  });
  const secretView = linkedSignal<JsSecretStatusView>(() => ({
    ...readMaybe(props.secretStatus),
  }));

  // Optimistic instant-save overlay for boolean toggles & segmented policy controls.
  const instantOverlay = signal<Partial<InstantSettingsSlice>>({});
  const effectiveInstant = computed<InstantSettingsSlice>(() => ({
    ...extractInstantSlice(readMaybe(props.settings)),
    ...instantOverlay(),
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
  const instantSaveBusy = signal(false);
  const instantSaveNotice = signal<string | null>(null);
  const instantSaveFailed = signal(false);
  const diagnosticsBusy = signal(false);
  const screenPermBusy = signal(false);
  const screenPermNotice = signal<string | null>(null);
  const axPermBusy = signal(false);
  const axPermNotice = signal<string | null>(null);
  const voiceExpanded = signal(true);

  const memoryAddKey = signal("");
  const memoryAddContent = signal("");
  const memoryAddCategory = signal<"preference" | "profile" | "workflow" | "note">("note");
  const memoryEditingId = signal<string | null>(null);
  const memoryEditKey = signal("");
  const memoryEditContent = signal("");
  const memoryEditCategory = signal<string>("note");
  const memoryBusy = signal(false);
  const memoryNotice = signal<string | null>(null);

  const followUpWindowText = linkedSignal<string>(() => {
    savedFormSig();
    const voice = untracked(() => normalizeVoiceSettings(readMaybe(props.settings).voice));
    return String(voice.followUpWindowMs);
  });
  const nearFieldRatioText = linkedSignal<string>(() => {
    savedFormSig();
    const voice = untracked(() => normalizeVoiceSettings(readMaybe(props.settings).voice));
    return String(voice.nearFieldRmsRatio);
  });

  const hasUnsavedChanges = computed(() =>
    hasUnsavedFormEdits(
      draft(),
      readMaybe(props.settings),
      followUpWindowText(),
      nearFieldRatioText(),
    ),
  );

  // Serialized write queue with latest-value coalescing shared by instant toggles and Save Settings.
  let writeQueueActive = false;
  let queuedInstantPatch: Partial<InstantSettingsSlice> = {};
  let queuedFullPayload: JsSettingsView | null = null;
  let fullSaveWaiters: Array<{
    resolve: (saved: JsSettingsView | void) => void;
    reject: (err: unknown) => void;
  }> = [];

  const reconcileInstantOverlay = (
    keys: ReadonlyArray<keyof InstantSettingsSlice>,
    savedSource?: JsSettingsView | void,
  ) => {
    const persisted = extractInstantSlice(savedSource ?? readMaybe(props.settings));
    instantOverlay.update((prev) => {
      let changed = false;
      const next: Partial<InstantSettingsSlice> = { ...prev };
      for (const k of keys) {
        if (k in queuedInstantPatch) continue;
        if (k in next && next[k] === persisted[k]) {
          delete next[k];
          changed = true;
        }
      }
      return changed ? next : prev;
    });
  };

  const drainWriteQueue = async () => {
    if (writeQueueActive || !props.onSaveSettings) return;
    writeQueueActive = true;
    try {
      while (!disposed) {
        if (queuedFullPayload !== null) {
          const baseFull = queuedFullPayload;
          queuedFullPayload = null;
          const waiters = fullSaveWaiters;
          fullSaveWaiters = [];
          const mergedInstant: Partial<InstantSettingsSlice> = {
            ...instantOverlay(),
            ...queuedInstantPatch,
          };
          const instantKeys = Object.keys(mergedInstant) as Array<keyof InstantSettingsSlice>;
          queuedInstantPatch = {};
          const payload = applyInstantSlice(baseFull, mergedInstant);

          try {
            const saved = await Promise.resolve(props.onSaveSettings(payload));
            if (!disposed) {
              reconcileInstantOverlay(instantKeys, saved);
            }
            for (const w of waiters) w.resolve(saved);
          } catch (err) {
            if (!disposed && instantKeys.length > 0) {
              instantOverlay.update((prev) => {
                let changed = false;
                const next: Partial<InstantSettingsSlice> = { ...prev };
                for (const k of instantKeys) {
                  if (
                    !(k in queuedInstantPatch) &&
                    k in next &&
                    next[k] === mergedInstant[k]
                  ) {
                    delete next[k];
                    changed = true;
                  }
                }
                return changed ? next : prev;
              });
            }
            for (const w of waiters) w.reject(err);
          }
          continue;
        }

        const pendingKeys = Object.keys(queuedInstantPatch) as Array<keyof InstantSettingsSlice>;
        if (pendingKeys.length === 0) break;

        const batchPatch = queuedInstantPatch;
        queuedInstantPatch = {};
        instantSaveBusy.set(true);
        instantSaveFailed.set(false);
        instantSaveNotice.set("保存中…");

        const effectivePatch: Partial<InstantSettingsSlice> = {
          ...instantOverlay(),
          ...batchPatch,
        };
        // Persist strictly against the last saved valid form fields + latest instant toggle state
        // so unsaved / partially-typed text fields are neither prematurely saved nor discarded.
        const payload = applyInstantSlice(readMaybe(props.settings), effectivePatch);

        try {
          const saved = await Promise.resolve(props.onSaveSettings(payload));
          if (disposed) break;
          reconcileInstantOverlay(pendingKeys, saved);
          instantSaveFailed.set(false);
          instantSaveNotice.set("已即时保存");
        } catch (err) {
          if (disposed) break;
          instantOverlay.update((prev) => {
            const next: Partial<InstantSettingsSlice> = { ...prev };
            for (const k of pendingKeys) {
              if (
                !(k in queuedInstantPatch) &&
                k in next &&
                next[k] === effectivePatch[k]
              ) {
                delete next[k];
              }
            }
            return next;
          });
          instantSaveFailed.set(true);
          instantSaveNotice.set(`即时保存失败: ${String(err)}`);
        }
      }
    } finally {
      writeQueueActive = false;
      if (!disposed) {
        instantSaveBusy.set(false);
      }
    }
  };

  const persistInstantPatch = (patch: Partial<InstantSettingsSlice>) => {
    instantOverlay.update((prev) => ({ ...prev, ...patch }));
    queuedInstantPatch = { ...queuedInstantPatch, ...patch };
    if (!props.onSaveSettings) return;
    void drainWriteQueue();
  };

  const currentVoice = () => normalizeVoiceSettings(draft().voice);
  const currentMemories = () =>
    (props.memories !== undefined ? readMaybe(props.memories) : null) ?? [];
  const currentVoiceStatus = () =>
    props.voiceStatus !== undefined ? readMaybe(props.voiceStatus) : null;
  const currentAudioTransports = () =>
    (props.audioTransports !== undefined ? readMaybe(props.audioTransports) : null) ?? [];
  const currentPttDiagnostics = () =>
    props.pttDiagnostics !== undefined ? readMaybe(props.pttDiagnostics) : null;
  const currentScreenCaptureStatus = () =>
    props.screenCaptureStatus !== undefined ? readMaybe(props.screenCaptureStatus) : null;
  const currentAccessibilityStatus = () =>
    props.accessibilityStatus !== undefined ? readMaybe(props.accessibilityStatus) : null;
  const isComboPtt = computed(() => draft().pttBinding.kind === "combo");
  const inputAudioTransports = computed(() =>
    currentAudioTransports().filter((item) => item.kind === "input"),
  );

  // Invalidate any in-flight connectivity probe whenever provider config or secretStatus change.
  const savedProviderSig = computed(() => {
    const p = readMaybe(props.settings).provider;
    return JSON.stringify([
      p.providerId,
      p.apiBaseUrl,
      p.primaryModel,
      p.liteModel,
      p.plannerModel ?? null,
      p.proxyUrl ?? null,
      Boolean(p.forceDirect),
      p.requestTimeoutMs,
    ]);
  });
  const connectivity = linkedSignal<ConnectivityState>(() => {
    savedProviderSig();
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
    (prev.plannerModel ?? null) !== (next.plannerModel ?? null) ||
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

  const updateVoiceDraft = (
    updater: (voice: JsVoiceSettingsView) => JsVoiceSettingsView,
  ) => {
    updateDraft((next) => {
      next.voice = updater(normalizeVoiceSettings(next.voice));
      return next;
    });
  };

  const updatePersonaDraft = (
    updater: (persona: JsPersonaSettingsView) => JsPersonaSettingsView,
  ) => {
    updateDraft((next) => {
      const prevPersona: JsPersonaSettingsView = next.persona ?? defaultPersonaSettingsView();
      next.persona = updater({ ...prevPersona });
      return next;
    });
  };

  const handleAddMemory = async () => {
    if (memoryBusy() || !props.onUpsertMemory) return;
    const key = memoryAddKey().trim();
    const content = memoryAddContent().trim();
    if (!key || !content) {
      memoryNotice.set("Please enter both memory key and content.");
      return;
    }
    memoryBusy.set(true);
    memoryNotice.set(null);
    try {
      await Promise.resolve(
        props.onUpsertMemory({
          key,
          content,
          category: memoryAddCategory(),
          tainted: false,
        }),
      );
      if (disposed) return;
      memoryAddKey.set("");
      memoryAddContent.set("");
      memoryAddCategory.set("note");
      memoryNotice.set("Memory saved.");
    } catch (err) {
      if (!disposed) {
        memoryNotice.set(`Failed to save memory: ${String(err)}`);
      }
    } finally {
      if (!disposed) {
        memoryBusy.set(false);
      }
    }
  };

  const startEditMemory = (record: JsMemoryRecord) => {
    memoryEditingId.set(record.id);
    memoryEditKey.set(record.key);
    memoryEditContent.set(record.content);
    memoryEditCategory.set(record.category || "note");
    memoryNotice.set(null);
  };

  const cancelEditMemory = () => {
    memoryEditingId.set(null);
    memoryEditKey.set("");
    memoryEditContent.set("");
    memoryEditCategory.set("note");
  };

  const handleSaveEditMemory = async (id: string) => {
    if (memoryBusy() || !props.onUpdateMemory) return;
    const key = memoryEditKey().trim();
    const content = memoryEditContent().trim();
    if (!key || !content) {
      memoryNotice.set("Memory key and content must not be empty.");
      return;
    }
    memoryBusy.set(true);
    memoryNotice.set(null);
    try {
      await Promise.resolve(
        props.onUpdateMemory({
          id,
          key,
          content,
          category: memoryEditCategory().trim() || "note",
          tainted: false,
        }),
      );
      if (disposed) return;
      cancelEditMemory();
      memoryNotice.set("Memory updated.");
    } catch (err) {
      if (!disposed) {
        memoryNotice.set(`Failed to update memory: ${String(err)}`);
      }
    } finally {
      if (!disposed) {
        memoryBusy.set(false);
      }
    }
  };

  const handleDeleteMemory = async (id: string) => {
    if (memoryBusy() || !props.onDeleteMemory) return;
    memoryBusy.set(true);
    memoryNotice.set(null);
    try {
      await Promise.resolve(props.onDeleteMemory(id));
      if (disposed) return;
      if (memoryEditingId() === id) {
        cancelEditMemory();
      }
      memoryNotice.set("Memory deleted.");
    } catch (err) {
      if (!disposed) {
        memoryNotice.set(`Failed to delete memory: ${String(err)}`);
      }
    } finally {
      if (!disposed) {
        memoryBusy.set(false);
      }
    }
  };

  const handleClearMemories = async () => {
    if (memoryBusy() || !props.onClearMemories) return;
    memoryBusy.set(true);
    memoryNotice.set(null);
    try {
      await Promise.resolve(props.onClearMemories());
      if (disposed) return;
      cancelEditMemory();
      memoryNotice.set("All memories cleared.");
    } catch (err) {
      if (!disposed) {
        memoryNotice.set(`Failed to clear memories: ${String(err)}`);
      }
    } finally {
      if (!disposed) {
        memoryBusy.set(false);
      }
    }
  };

  const handleRefreshDiagnostics = async () => {
    if (diagnosticsBusy() || !props.onRefreshDiagnostics) return;
    diagnosticsBusy.set(true);
    try {
      await Promise.resolve(props.onRefreshDiagnostics());
    } finally {
      if (!disposed) {
        diagnosticsBusy.set(false);
      }
    }
  };

  const handleSaveSettings = async () => {
    if (saveBusy() || !props.onSaveSettings) return;
    saveNotice.set(null);

    const rawWindow = followUpWindowText().trim();
    if (rawWindow.length === 0) {
      saveNotice.set(
        `Invalid voice settings: Follow-up Window must be an integer between ${MIN_FOLLOW_UP_WINDOW_MS} and ${MAX_FOLLOW_UP_WINDOW_MS} ms.`,
      );
      return;
    }
    const parsedWindow = Number(rawWindow);
    if (!Number.isFinite(parsedWindow) || !Number.isInteger(parsedWindow)) {
      saveNotice.set(
        `Invalid voice settings: Follow-up Window must be an integer between ${MIN_FOLLOW_UP_WINDOW_MS} and ${MAX_FOLLOW_UP_WINDOW_MS} ms.`,
      );
      return;
    }

    const rawRatio = nearFieldRatioText().trim();
    if (rawRatio.length === 0) {
      saveNotice.set(
        `Invalid voice settings: Near-field RMS Ratio must be a finite number between ${MIN_NEAR_FIELD_RMS_RATIO} and ${MAX_NEAR_FIELD_RMS_RATIO}.`,
      );
      return;
    }
    const parsedRatio = Number(rawRatio);
    if (!Number.isFinite(parsedRatio)) {
      saveNotice.set(
        `Invalid voice settings: Near-field RMS Ratio must be a finite number between ${MIN_NEAR_FIELD_RMS_RATIO} and ${MAX_NEAR_FIELD_RMS_RATIO}.`,
      );
      return;
    }

    const payload = applyInstantSlice(cloneSettings(draft()), effectiveInstant());
    payload.provider.proxyUrl = payload.provider.proxyUrl?.trim() || null;
    payload.provider.primaryModel = payload.provider.primaryModel.trim();
    payload.provider.liteModel = payload.provider.liteModel.trim();
    payload.provider.plannerModel = payload.provider.plannerModel?.trim() || null;

    if (payload.pttBinding.kind === "combo") {
      payload.pttBinding.modifier = null;
      payload.pttBinding.modifiers = payload.pttBinding.modifiers
        .map((m) => m.trim())
        .filter((m) => m.length > 0);
      payload.pttBinding.key = payload.pttBinding.key?.trim() || "Space";
    } else {
      payload.pttBinding.modifier =
        payload.pttBinding.modifier?.trim() || "right_alt_option";
      payload.pttBinding.modifiers = [];
      payload.pttBinding.key = null;
    }

    const pttError = validatePttBinding(payload.pttBinding);
    if (pttError) {
      saveNotice.set(`Invalid PTT binding: ${pttError}`);
      return;
    }

    const voice = normalizeVoiceSettings(payload.voice);
    voice.sttModel = voice.sttModel.trim();
    voice.ttsModel = voice.ttsModel.trim();
    voice.ttsVoice = voice.ttsVoice.trim();
    voice.inputDeviceId = voice.inputDeviceId?.trim() || null;
    voice.followUpWindowMs = parsedWindow;
    voice.nearFieldRmsRatio = parsedRatio;

    const voiceError = validateVoiceSettings(voice);
    if (voiceError) {
      saveNotice.set(`Invalid voice settings: ${voiceError}`);
      return;
    }
    payload.voice = voice;

    const desktop = normalizeDesktopSettings(payload.desktop);
    const desktopError = validateDesktopSettings(desktop);
    if (desktopError) {
      saveNotice.set(`Invalid desktop settings: ${desktopError}`);
      return;
    }
    payload.desktop = desktop;

    const rawPersona = payload.persona ?? defaultPersonaSettingsView();
    const personaError = validatePersonaSettings(rawPersona);
    if (personaError) {
      saveNotice.set(`Invalid persona settings: ${personaError}`);
      return;
    }
    payload.persona = normalizePersonaSettings({
      ...rawPersona,
      memoryEnabled: effectiveInstant().memoryEnabled,
    });

    saveBusy.set(true);
    try {
      const saved = await new Promise<JsSettingsView | void>((resolve, reject) => {
        queuedFullPayload = payload;
        fullSaveWaiters.push({ resolve, reject });
        void drainWriteQueue();
      });
      if (disposed) return;
      if (saved) {
        const cloned = cloneSettings(saved);
        draft.set(cloned);
        followUpWindowText.set(String(normalizeVoiceSettings(cloned.voice).followUpWindowMs));
        nearFieldRatioText.set(String(normalizeVoiceSettings(cloned.voice).nearFieldRmsRatio));
      }
      saveNotice.set("Settings saved.");
      instantSaveFailed.set(false);
      instantSaveNotice.set(null);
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
    <View
      testID={props.testID ?? "settings-panel"}
      class="flex-1 rounded-lg border border-border bg-card overflow-hidden"
    >
      <Scroll class="flex-1 p-4">
        <View class="gap-4">
          <View class="flex-row items-start justify-between gap-2">
            <View class="gap-0.5 flex-1">
              <Text class="text-foreground text-base font-semibold">Settings</Text>
              <Text class="text-muted-foreground text-xs">
                Provider credentials, network proxy, voice safety valve, and companion behavior.
              </Text>
            </View>
            {() =>
              instantSaveNotice() ? (
                <View
                  testID="settings-instant-save-notice"
                  class={
                    instantSaveBusy()
                      ? "px-2 py-0.5 rounded-full bg-secondary"
                      : instantSaveFailed()
                        ? "px-2 py-0.5 rounded-full bg-destructive/15 border border-destructive/40"
                        : "px-2 py-0.5 rounded-full bg-emerald-500/15 border border-emerald-500/40"
                  }
                >
                  <Text
                    testID={
                      instantSaveBusy()
                        ? "settings-instant-save-text-busy"
                        : instantSaveFailed()
                          ? "settings-instant-save-text-error"
                          : "settings-instant-save-text-ok"
                    }
                    class={
                      instantSaveBusy()
                        ? "text-secondary-foreground text-[10px] font-medium"
                        : instantSaveFailed()
                          ? "text-destructive text-[10px] font-medium"
                          : "text-emerald-600 text-[10px] font-medium"
                    }
                  >
                    {instantSaveNotice()}
                  </Text>
                </View>
              ) : null
            }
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
                placeholder="gemini-3.8-flash"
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
                placeholder="gemini-3.5-flash-lite"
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

          <View class="gap-1">
            <Text class="text-muted-foreground text-[11px]">Pro / Planner Model ID</Text>
            <Input
              testID="settings-planner-model-input"
              value={draft().provider.plannerModel ?? ""}
              placeholder="gemini-3.1-pro-preview"
              onChange={({ value }) =>
                updateDraft((next) => {
                  next.provider.plannerModel = value;
                  return next;
                })
              }
              class="px-2.5 py-1.5 rounded-md border border-border bg-card text-foreground text-xs font-mono"
            />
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
                    effectiveInstant().outputSafetyMode === mode.value
                      ? "flex-1 px-2.5 py-1.5 rounded-md bg-primary"
                      : "flex-1 px-2.5 py-1.5 rounded-md bg-secondary border border-border"
                  }
                  onPress={() =>
                    persistInstantPatch({ outputSafetyMode: mode.value })
                  }
                >
                  <Text
                    class={
                      effectiveInstant().outputSafetyMode === mode.value
                        ? "text-primary-foreground text-xs font-medium"
                        : "text-secondary-foreground text-xs font-medium"
                    }
                  >
                    {mode.label}
                  </Text>
                  <Text
                    class={
                      effectiveInstant().outputSafetyMode === mode.value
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
              isComboPtt() ? (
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
                effectiveInstant().showL0Badge
                  ? "px-3 py-1 rounded-full bg-primary"
                  : "px-3 py-1 rounded-full bg-secondary"
              }
              onPress={() =>
                persistInstantPatch({ showL0Badge: !effectiveInstant().showL0Badge })
              }
            >
              <Text
                class={
                  effectiveInstant().showL0Badge
                    ? "text-primary-foreground text-xs font-medium"
                    : "text-secondary-foreground text-xs font-medium"
                }
              >
                {effectiveInstant().showL0Badge ? "L0 Badge: On" : "L0 Badge: Off"}
              </Text>
            </View>
          </View>
        </View>

        {/* Voice & Speech Configuration Section */}
        <View
          testID="settings-voice-section"
          class="p-3 rounded-md border border-border bg-background gap-3"
        >
          <View class="flex-row items-center justify-between gap-2">
            <View class="gap-0.5 flex-1">
              <Text class="text-foreground text-xs font-semibold">Voice & Speech</Text>
              <Text class="text-muted-foreground text-[11px]">
                STT/TTS models, input device routing, follow-up guardrails, and chimes.
              </Text>
            </View>
            <View
              testID="settings-voice-collapse-toggle"
              class="px-2 py-1 rounded-md bg-secondary"
              onPress={() => voiceExpanded.update((prev) => !prev)}
            >
              <Text class="text-secondary-foreground text-[11px]">
                {voiceExpanded() ? "Collapse" : "Expand"}
              </Text>
            </View>
          </View>

          {/* Voice Transport Mode (Instant Effect) */}
          <View testID="settings-voice-transport-section" class="gap-1.5">
            <View class="flex-row items-center justify-between gap-2">
              <Text class="text-foreground text-xs font-medium">语音对话引擎</Text>
              {() => {
                const liveState = currentVoiceStatus()?.liveSessionState;
                return liveState ? (
                  <Text
                    testID="settings-voice-live-state"
                    class="text-muted-foreground text-[10px] font-mono"
                  >
                    {`Live: ${liveState}`}
                  </Text>
                ) : null;
              }}
            </View>
            <View class="flex-row gap-2">
              {VOICE_TRANSPORT_MODE_OPTIONS.map((option) => (
                <View
                  testID={`settings-voice-transport-mode-${option.value}`}
                  class={
                    effectiveInstant().voiceTransportMode === option.value
                      ? "flex-1 px-2.5 py-1.5 rounded-md bg-primary"
                      : "flex-1 px-2.5 py-1.5 rounded-md bg-secondary border border-border"
                  }
                  onPress={() =>
                    persistInstantPatch({
                      voiceTransportMode: option.value,
                    })
                  }
                >
                  <Text
                    class={
                      effectiveInstant().voiceTransportMode === option.value
                        ? "text-primary-foreground text-xs font-medium"
                        : "text-secondary-foreground text-xs font-medium"
                    }
                  >
                    {option.label}
                  </Text>
                  <Text
                    class={
                      effectiveInstant().voiceTransportMode === option.value
                        ? "text-primary-foreground/80 text-[10px]"
                        : "text-muted-foreground text-[10px]"
                    }
                  >
                    {option.description}
                  </Text>
                </View>
              ))}
            </View>
            <Text class="text-muted-foreground text-[11px]">
              默认级联模式；开启后直连 gemini-live-1 支持低延迟全双工与随时打断，不可用时自动回退级联。
            </Text>
          </View>

          {() =>
            voiceExpanded() ? (
              <View class="gap-3">
                {/* STT Model */}
                <View class="gap-1">
                  <Text class="text-muted-foreground text-[11px]">STT Model</Text>
                  <Input
                    testID="settings-voice-stt-model-input"
                    value={currentVoice().sttModel}
                    placeholder="gemini-transcribe-live-1"
                    onChange={({ value }) =>
                      updateVoiceDraft((voice) => ({ ...voice, sttModel: value }))
                    }
                    class="px-2.5 py-1.5 rounded-md border border-border bg-card text-foreground text-xs font-mono"
                  />
                </View>

                {/* TTS Backend */}
                <View class="gap-1.5">
                  <Text class="text-muted-foreground text-[11px]">TTS Backend</Text>
                  <View class="flex-row gap-2">
                    {TTS_BACKEND_OPTIONS.map((option) => (
                      <View
                        testID={`settings-voice-tts-backend-${option.value}`}
                        class={
                          currentVoice().ttsBackend === option.value
                            ? "flex-1 px-2.5 py-1.5 rounded-md bg-primary"
                            : "flex-1 px-2.5 py-1.5 rounded-md bg-secondary border border-border"
                        }
                        onPress={() =>
                          updateVoiceDraft((voice) => ({
                            ...voice,
                            ttsBackend: option.value,
                          }))
                        }
                      >
                        <Text
                          class={
                            currentVoice().ttsBackend === option.value
                              ? "text-primary-foreground text-xs font-medium"
                              : "text-secondary-foreground text-xs font-medium"
                          }
                        >
                          {option.label}
                        </Text>
                        <Text
                          class={
                            currentVoice().ttsBackend === option.value
                              ? "text-primary-foreground/80 text-[10px]"
                              : "text-muted-foreground text-[10px]"
                          }
                        >
                          {option.description}
                        </Text>
                      </View>
                    ))}
                  </View>
                </View>

                {/* TTS Model & Voice */}
                <View class="flex-row gap-2">
                  <View class="flex-1 gap-1">
                    <Text class="text-muted-foreground text-[11px]">TTS Model</Text>
                    <Input
                      testID="settings-voice-tts-model-input"
                      value={currentVoice().ttsModel}
                      placeholder="gemini-3.8-flash-lite-tts"
                      onChange={({ value }) =>
                        updateVoiceDraft((voice) => ({ ...voice, ttsModel: value }))
                      }
                      class="px-2.5 py-1.5 rounded-md border border-border bg-card text-foreground text-xs font-mono"
                    />
                  </View>
                  <View class="flex-1 gap-1">
                    <Text class="text-muted-foreground text-[11px]">TTS Voice</Text>
                    <Input
                      testID="settings-voice-tts-voice-input"
                      value={currentVoice().ttsVoice}
                      placeholder="Kore"
                      onChange={({ value }) =>
                        updateVoiceDraft((voice) => ({ ...voice, ttsVoice: value }))
                      }
                      class="px-2.5 py-1.5 rounded-md border border-border bg-card text-foreground text-xs font-mono"
                    />
                  </View>
                </View>

                {/* Microphone Input Device Selector */}
                <View class="gap-1.5">
                  <View class="flex-row items-center justify-between gap-2">
                    <Text class="text-muted-foreground text-[11px]">
                      Microphone Input Device
                    </Text>
                    <Text
                      testID="settings-voice-selected-input"
                      class="text-foreground text-[11px] font-mono"
                    >
                      {currentVoice().inputDeviceId ?? "System Default"}
                    </Text>
                  </View>
                  <View
                    testID="settings-voice-input-device-list"
                    class="flex-row flex-wrap gap-1.5"
                  >
                    <View
                      testID="settings-voice-input-device-default"
                      class={
                        currentVoice().inputDeviceId == null
                          ? "px-2.5 py-1 rounded-md bg-primary"
                          : "px-2.5 py-1 rounded-md bg-secondary border border-border"
                      }
                      onPress={() =>
                        updateVoiceDraft((voice) => ({ ...voice, inputDeviceId: null }))
                      }
                    >
                      <Text
                        class={
                          currentVoice().inputDeviceId == null
                            ? "text-primary-foreground text-[11px] font-medium"
                            : "text-secondary-foreground text-[11px]"
                        }
                      >
                        System Default
                      </Text>
                    </View>
                    {() =>
                      inputAudioTransports().map((device) => {
                        const selected = currentVoice().inputDeviceId === device.deviceId;
                        const badge = formatAudioTransportLabel(device.transport);
                        return (
                          <View
                            testID={`settings-voice-input-device-${device.deviceId}`}
                            class={
                              selected
                                ? "px-2.5 py-1 rounded-md bg-primary flex-row items-center gap-1.5"
                                : "px-2.5 py-1 rounded-md bg-secondary border border-border flex-row items-center gap-1.5"
                            }
                            onPress={() =>
                              updateVoiceDraft((voice) => ({
                                ...voice,
                                inputDeviceId: device.deviceId,
                              }))
                            }
                          >
                            <Text
                              class={
                                selected
                                  ? "text-primary-foreground text-[11px] font-medium"
                                  : "text-secondary-foreground text-[11px]"
                              }
                            >
                              {device.name}
                            </Text>
                            <View
                              class={
                                selected
                                  ? "px-1.5 py-0.5 rounded bg-primary-foreground/20"
                                  : "px-1.5 py-0.5 rounded bg-background/80"
                              }
                            >
                              <Text
                                class={
                                  selected
                                    ? "text-primary-foreground text-[10px]"
                                    : "text-muted-foreground text-[10px]"
                                }
                              >
                                {badge}
                              </Text>
                            </View>
                          </View>
                        );
                      })
                    }
                  </View>
                </View>

                {/* Follow-up Conversation Controls */}
                <View class="gap-2 pt-1.5 border-t border-border/60">
                  <View class="flex-row items-center justify-between gap-2">
                    <View class="gap-0.5 flex-1">
                      <Text class="text-foreground text-xs font-medium">
                        Follow-up Conversation
                      </Text>
                      <Text class="text-muted-foreground text-[11px]">
                        Keep a short post-speech listening window for hands-free follow-ups.
                      </Text>
                    </View>
                    <View
                      testID="settings-voice-followup-toggle"
                      class={
                        currentVoice().followUpEnabled
                          ? "px-3 py-1 rounded-full bg-primary"
                          : "px-3 py-1 rounded-full bg-secondary"
                      }
                      onPress={() =>
                        updateVoiceDraft((voice) => ({
                          ...voice,
                          followUpEnabled: !voice.followUpEnabled,
                        }))
                      }
                    >
                      <Text
                        class={
                          currentVoice().followUpEnabled
                            ? "text-primary-foreground text-xs font-medium"
                            : "text-secondary-foreground text-xs font-medium"
                        }
                      >
                        {currentVoice().followUpEnabled ? "Follow-up: On" : "Follow-up: Off"}
                      </Text>
                    </View>
                  </View>

                  <View class="flex-row gap-2">
                    <View class="flex-1 gap-1">
                      <Text class="text-muted-foreground text-[11px]">
                        Follow-up Window (ms)
                      </Text>
                      <Input
                        testID="settings-voice-followup-window-input"
                        value={followUpWindowText()}
                        placeholder="6000"
                        onChange={({ value }) => {
                          followUpWindowText.set(value);
                          saveNotice.set(null);
                          const trimmed = value.trim();
                          if (trimmed.length === 0) return;
                          const parsed = Number(trimmed);
                          if (Number.isFinite(parsed) && Number.isInteger(parsed)) {
                            updateVoiceDraft((voice) => ({
                              ...voice,
                              followUpWindowMs: parsed,
                            }));
                          }
                        }}
                        class="px-2.5 py-1.5 rounded-md border border-border bg-card text-foreground text-xs font-mono"
                      />
                    </View>
                    <View class="flex-1 gap-1">
                      <Text class="text-muted-foreground text-[11px]">
                        Near-field RMS Ratio
                      </Text>
                      <Input
                        testID="settings-voice-near-field-ratio-input"
                        value={nearFieldRatioText()}
                        placeholder="0.5"
                        onChange={({ value }) => {
                          nearFieldRatioText.set(value);
                          saveNotice.set(null);
                          const trimmed = value.trim();
                          if (trimmed.length === 0) return;
                          const parsed = Number(trimmed);
                          if (Number.isFinite(parsed)) {
                            updateVoiceDraft((voice) => ({
                              ...voice,
                              nearFieldRmsRatio: parsed,
                            }));
                          }
                        }}
                        class="px-2.5 py-1.5 rounded-md border border-border bg-card text-foreground text-xs font-mono"
                      />
                    </View>
                  </View>

                  <View class="flex-row items-center justify-between gap-2">
                    <View class="gap-0.5 flex-1">
                      <Text class="text-foreground text-xs font-medium">
                        Disable on Bluetooth
                      </Text>
                      <Text class="text-muted-foreground text-[11px]">
                        Release headset mic immediately after TTS to preserve A2DP stereo audio.
                      </Text>
                    </View>
                    <View
                      testID="settings-voice-disable-bt-followup-toggle"
                      class={
                        currentVoice().disableFollowUpOnBluetooth
                          ? "px-3 py-1 rounded-full bg-primary"
                          : "px-3 py-1 rounded-full bg-secondary"
                      }
                      onPress={() =>
                        updateVoiceDraft((voice) => ({
                          ...voice,
                          disableFollowUpOnBluetooth: !voice.disableFollowUpOnBluetooth,
                        }))
                      }
                    >
                      <Text
                        class={
                          currentVoice().disableFollowUpOnBluetooth
                            ? "text-primary-foreground text-xs font-medium"
                            : "text-secondary-foreground text-xs font-medium"
                        }
                      >
                        {currentVoice().disableFollowUpOnBluetooth
                          ? "BT Guard: On"
                          : "BT Guard: Off"}
                      </Text>
                    </View>
                  </View>
                </View>

                {/* PTT Chime & Hotwords Bias */}
                <View class="flex-row gap-2 pt-1.5 border-t border-border/60">
                  <View class="flex-1 flex-row items-center justify-between gap-2 p-2 rounded-md bg-card border border-border/60">
                    <Text class="text-foreground text-xs font-medium">PTT Chime</Text>
                    <View
                      testID="settings-voice-ptt-chime-toggle"
                      class={
                        currentVoice().pttChimeEnabled
                          ? "px-2.5 py-0.5 rounded-full bg-primary"
                          : "px-2.5 py-0.5 rounded-full bg-secondary"
                      }
                      onPress={() =>
                        updateVoiceDraft((voice) => ({
                          ...voice,
                          pttChimeEnabled: !voice.pttChimeEnabled,
                        }))
                      }
                    >
                      <Text
                        class={
                          currentVoice().pttChimeEnabled
                            ? "text-primary-foreground text-[11px] font-medium"
                            : "text-secondary-foreground text-[11px] font-medium"
                        }
                      >
                        {currentVoice().pttChimeEnabled ? "On" : "Off"}
                      </Text>
                    </View>
                  </View>

                  <View class="flex-1 flex-row items-center justify-between gap-2 p-2 rounded-md bg-card border border-border/60">
                    <Text class="text-foreground text-xs font-medium">Hotwords Bias</Text>
                    <View
                      testID="settings-voice-hotwords-toggle"
                      class={
                        currentVoice().hotwordsEnabled
                          ? "px-2.5 py-0.5 rounded-full bg-primary"
                          : "px-2.5 py-0.5 rounded-full bg-secondary"
                      }
                      onPress={() =>
                        updateVoiceDraft((voice) => ({
                          ...voice,
                          hotwordsEnabled: !voice.hotwordsEnabled,
                        }))
                      }
                    >
                      <Text
                        class={
                          currentVoice().hotwordsEnabled
                            ? "text-primary-foreground text-[11px] font-medium"
                            : "text-secondary-foreground text-[11px] font-medium"
                        }
                      >
                        {currentVoice().hotwordsEnabled ? "On" : "Off"}
                      </Text>
                    </View>
                  </View>
                </View>

                {/* Instant-save slow-response spoken status hint toggle */}
                <View
                  testID="settings-voice-status-hints-row"
                  class="flex-row items-center justify-between gap-2 p-2 rounded-md bg-card border border-border/60"
                >
                  <View class="gap-0.5 flex-1">
                    <Text class="text-foreground text-xs font-medium">
                      慢响应语音提示（等待 ≥3.5 秒轻提示 1 句）
                    </Text>
                    <Text class="text-muted-foreground text-[10px]">
                      切换即时保存；关闭后语音对话将不再播报「我查一下…」等等待提示。
                    </Text>
                  </View>
                  <View
                    testID="settings-voice-status-hints-toggle"
                    class={
                      effectiveInstant().statusHintsEnabled
                        ? "px-2.5 py-1 rounded-full bg-primary"
                        : "px-2.5 py-1 rounded-full bg-secondary"
                    }
                    onPress={() =>
                      persistInstantPatch({
                        statusHintsEnabled: !effectiveInstant().statusHintsEnabled,
                      })
                    }
                  >
                    <Text
                      class={
                        effectiveInstant().statusHintsEnabled
                          ? "text-primary-foreground text-[11px] font-medium"
                          : "text-secondary-foreground text-[11px] font-medium"
                      }
                    >
                      {effectiveInstant().statusHintsEnabled ? "已开启" : "已关闭"}
                    </Text>
                  </View>
                </View>
              </View>
            ) : null
          }
        </View>

        {/* Desktop Actions Security Policy Section */}
        <View
          testID="settings-desktop-section"
          class="p-3 rounded-md border border-border bg-background gap-3"
        >
          <View class="gap-0.5">
            <Text class="text-foreground text-xs font-semibold">
              Desktop Actions Security
            </Text>
            <Text class="text-muted-foreground text-[11px]">
              统一管理桌面操控的确认策略（修改后立即生效）。
            </Text>
          </View>

          <View class="gap-1.5">
            <Text class="text-foreground text-xs font-medium">全局确认模式</Text>
            <View class="flex-row gap-2">
              {DESKTOP_APPROVAL_MODE_OPTIONS.map((option) => (
                <View
                  testID={`settings-desktop-approval-mode-${option.value}`}
                  class={
                    effectiveInstant().approvalMode === option.value
                      ? "flex-1 px-2.5 py-1.5 rounded-md bg-primary"
                      : "flex-1 px-2.5 py-1.5 rounded-md bg-secondary border border-border"
                  }
                  onPress={() =>
                    persistInstantPatch({
                      approvalMode: option.value,
                    })
                  }
                >
                  <Text
                    class={
                      effectiveInstant().approvalMode === option.value
                        ? "text-primary-foreground text-xs font-medium"
                        : "text-secondary-foreground text-xs font-medium"
                    }
                  >
                    {option.label}
                  </Text>
                  <Text
                    class={
                      effectiveInstant().approvalMode === option.value
                        ? "text-primary-foreground/80 text-[10px]"
                        : "text-muted-foreground text-[10px]"
                    }
                  >
                    {option.description}
                  </Text>
                </View>
              ))}
            </View>
            <Text class="text-muted-foreground text-[11px]">
              日常畅行仅对本地原生应用的基础操作免确认；浏览器/聊天/邮件等外部内容应用及发送/删除/终端/密码框仍会确认。
            </Text>
          </View>

          {/* Optional Advanced Toggle: Always Confirm External URLs */}
          <View class="flex-row items-center justify-between gap-2 pt-2 border-t border-border/60">
            <View class="gap-0.5 flex-1">
              <Text class="text-foreground text-xs font-medium">
                外链始终确认
              </Text>
              <Text class="text-muted-foreground text-[11px]">
                开启后每次打开网页链接（open_url）都会弹出确认，无论当前处于哪种全局模式。
              </Text>
            </View>
            <View
              testID="settings-desktop-open-url-always-toggle"
              class={
                effectiveInstant().openUrlApproval === "always"
                  ? "px-2.5 py-1 rounded-md bg-primary"
                  : "px-2.5 py-1 rounded-md bg-secondary border border-border"
              }
              onPress={() =>
                persistInstantPatch({
                  openUrlApproval:
                    effectiveInstant().openUrlApproval === "always"
                      ? "tainted"
                      : "always",
                })
              }
            >
              <Text
                class={
                  effectiveInstant().openUrlApproval === "always"
                    ? "text-primary-foreground text-xs font-medium"
                    : "text-secondary-foreground text-xs font-medium"
                }
              >
                {effectiveInstant().openUrlApproval === "always" ? "已开启" : "已关闭"}
              </Text>
            </View>
          </View>

          {/* On-Demand Screen Capture Privacy Guardrail */}
          <View
            testID="settings-desktop-screen-capture-section"
            class="gap-2 pt-2 border-t border-border/60"
          >
            <View class="flex-row items-center justify-between gap-2">
              <View class="gap-0.5 flex-1">
                <Text class="text-foreground text-xs font-medium">
                  允许按需看屏（默认关闭）
                </Text>
                <Text class="text-muted-foreground text-[11px]">
                  开启后 Agent 可在对话中按需截取单帧屏幕（自动排除 Furifuri 自身窗口，并立即显示“已看屏”隐私提示）。
                </Text>
              </View>
              <View
                testID="settings-desktop-screen-capture-toggle"
                class={
                  effectiveInstant().screenCaptureEnabled
                    ? "px-3 py-1 rounded-full bg-primary"
                    : "px-3 py-1 rounded-full bg-secondary border border-border"
                }
                onPress={() =>
                  persistInstantPatch({
                    screenCaptureEnabled: !effectiveInstant().screenCaptureEnabled,
                  })
                }
              >
                <Text
                  class={
                    effectiveInstant().screenCaptureEnabled
                      ? "text-primary-foreground text-xs font-medium"
                      : "text-secondary-foreground text-xs font-medium"
                  }
                >
                  {effectiveInstant().screenCaptureEnabled ? "已开启" : "已关闭"}
                </Text>
              </View>
            </View>

            <View class="flex-row items-center justify-between gap-2">
              <View class="flex-row items-center gap-2">
                <Text class="text-muted-foreground text-[11px]">屏幕录制权限</Text>
                {() => {
                  const status = currentScreenCaptureStatus()?.permissionStatus ?? "unsupported";
                  const label = formatScreenCapturePermissionLabel(status);
                  const badgeClass =
                    status === "granted"
                      ? "px-2 py-0.5 rounded bg-emerald-500/15 border border-emerald-500/40"
                      : status === "denied"
                        ? "px-2 py-0.5 rounded bg-amber-500/15 border border-amber-500/40"
                        : "px-2 py-0.5 rounded bg-secondary";
                  const textClass =
                    status === "granted"
                      ? "text-emerald-600 text-[10px] font-medium"
                      : status === "denied"
                        ? "text-amber-600 text-[10px] font-medium"
                        : "text-muted-foreground text-[10px] font-medium";
                  return (
                    <View testID="settings-desktop-screen-capture-status" class={badgeClass}>
                      <Text class={textClass}>{label}</Text>
                    </View>
                  );
                }}
              </View>

              {() =>
                props.onRequestScreenCapturePermission ? (
                  <View
                    testID="settings-desktop-screen-capture-request"
                    class={
                      screenPermBusy()
                        ? "px-2.5 py-1 rounded-md bg-secondary/60"
                        : "px-2.5 py-1 rounded-md bg-secondary border border-border"
                    }
                    onPress={() => {
                      if (screenPermBusy() || !props.onRequestScreenCapturePermission) return;
                      screenPermBusy.set(true);
                      screenPermNotice.set(null);
                      void Promise.resolve(props.onRequestScreenCapturePermission())
                        .then((updated) => {
                          if (disposed) return;
                          if (updated && updated.permissionStatus === "granted") {
                            screenPermNotice.set("屏幕录制权限已授权。");
                          } else if (updated && updated.permissionStatus === "denied") {
                            screenPermNotice.set(
                              "尚未获得授权，请在系统设置「隐私与安全性 → 录屏与系统录音」中勾选 Furifuri。",
                            );
                          } else {
                            screenPermNotice.set("当前系统不支持原生屏幕录制权限请求。");
                          }
                        })
                        .catch((err) => {
                          if (!disposed) {
                            screenPermNotice.set(`请求权限失败: ${String(err)}`);
                          }
                        })
                        .finally(() => {
                          if (!disposed) {
                            screenPermBusy.set(false);
                          }
                        });
                    }}
                  >
                    <Text class="text-secondary-foreground text-[11px] font-medium">
                      {screenPermBusy() ? "请求中…" : "请求屏幕录制权限"}
                    </Text>
                  </View>
                ) : null
              }
            </View>

            {() =>
              screenPermNotice() ? (
                <Text
                  testID="settings-desktop-screen-capture-notice"
                  class="text-muted-foreground text-[11px]"
                >
                  {screenPermNotice()}
                </Text>
              ) : null
            }
          </View>

          {/* Read-Only Accessibility (read_ui) Privacy Guardrail */}
          <View
            testID="settings-desktop-ax-section"
            class="gap-2 pt-2 border-t border-border/60"
          >
            <View class="flex-row items-center justify-between gap-2">
              <View class="gap-0.5 flex-1">
                <Text class="text-foreground text-xs font-medium">
                  界面读取（辅助功能 / Accessibility）
                </Text>
                <Text class="text-muted-foreground text-[11px]">
                  默认关闭。开启后 Agent 可只读解析当前前台窗口语义树（密码框强制脱敏为 [REDACTED]，不执行点击或输入）。
                </Text>
              </View>
              <View
                testID="settings-desktop-ax-toggle"
                class={
                  effectiveInstant().axReadEnabled
                    ? "px-3 py-1 rounded-full bg-primary"
                    : "px-3 py-1 rounded-full bg-secondary border border-border"
                }
                onPress={() =>
                  persistInstantPatch({
                    axReadEnabled: !effectiveInstant().axReadEnabled,
                  })
                }
              >
                <Text
                  class={
                    effectiveInstant().axReadEnabled
                      ? "text-primary-foreground text-xs font-medium"
                      : "text-secondary-foreground text-xs font-medium"
                  }
                >
                  {effectiveInstant().axReadEnabled ? "已开启" : "已关闭"}
                </Text>
              </View>
            </View>

            <View class="flex-row items-center justify-between gap-2">
              <View class="flex-row items-center gap-2 flex-1">
                <Text class="text-muted-foreground text-[11px]">辅助功能状态</Text>
                {() => {
                  const badge = formatAccessibilityStatusBadge(
                    effectiveInstant().axReadEnabled,
                    currentAccessibilityStatus(),
                  );
                  const badgeClass =
                    badge.status === "ready"
                      ? "px-2 py-0.5 rounded bg-emerald-500/15 border border-emerald-500/40"
                      : badge.status === "os_permission_required"
                        ? "px-2 py-0.5 rounded bg-amber-500/15 border border-amber-500/40"
                        : "px-2 py-0.5 rounded bg-secondary";
                  const textClass =
                    badge.status === "ready"
                      ? "text-emerald-600 text-[10px] font-medium"
                      : badge.status === "os_permission_required"
                        ? "text-amber-600 text-[10px] font-medium"
                        : "text-muted-foreground text-[10px] font-medium";
                  return (
                    <View testID="settings-desktop-ax-status" class={badgeClass}>
                      <Text class={textClass}>{badge.label}</Text>
                    </View>
                  );
                }}
              </View>

              {() => {
                const badge = formatAccessibilityStatusBadge(
                  effectiveInstant().axReadEnabled,
                  currentAccessibilityStatus(),
                );
                if (
                  badge.osPermission !== "denied" ||
                  !props.onRequestAccessibilityPermission
                ) {
                  return null;
                }
                return (
                  <View
                    testID="settings-desktop-ax-request"
                    class={
                      axPermBusy()
                        ? "px-2.5 py-1 rounded-md bg-secondary/60"
                        : "px-2.5 py-1 rounded-md bg-secondary border border-border"
                    }
                    onPress={() => {
                      if (axPermBusy() || !props.onRequestAccessibilityPermission) return;
                      axPermBusy.set(true);
                      axPermNotice.set(null);
                      void Promise.resolve(props.onRequestAccessibilityPermission())
                        .then((updated) => {
                          if (disposed) return;
                          if (updated && updated.osPermission === "granted") {
                            axPermNotice.set("系统辅助功能权限已授权。");
                          } else if (updated && updated.osPermission === "denied") {
                            axPermNotice.set(
                              "尚未获得授权，请在系统设置「隐私与安全性 → 辅助功能」中勾选宿主应用。",
                            );
                          } else {
                            axPermNotice.set("当前平台暂不支持辅助功能权限请求。");
                          }
                        })
                        .catch((err) => {
                          if (!disposed) {
                            axPermNotice.set(`请求辅助功能权限失败: ${String(err)}`);
                          }
                        })
                        .finally(() => {
                          if (!disposed) {
                            axPermBusy.set(false);
                          }
                        });
                    }}
                  >
                    <Text class="text-secondary-foreground text-[11px] font-medium">
                      {axPermBusy() ? "请求中…" : "请求辅助功能权限"}
                    </Text>
                  </View>
                );
              }}
            </View>

            <Text class="text-muted-foreground text-[10px]">
              提示：macOS 开发模式 nsh dev 需向宿主终端或 IDE 授予系统辅助功能权限。
            </Text>

            {() =>
              axPermNotice() ? (
                <Text
                  testID="settings-desktop-ax-notice"
                  class="text-muted-foreground text-[11px]"
                >
                  {axPermNotice()}
                </Text>
              ) : null
            }
          </View>

          {/* Controlled UI Automation (focus_and_type / press_element / submit_element) */}
          <View
            testID="settings-desktop-ui-control-section"
            class="gap-2 pt-2 border-t border-border/60"
          >
            <View class="flex-row items-center justify-between gap-2">
              <View class="gap-0.5 flex-1">
                <Text class="text-foreground text-xs font-medium">
                  桌面操控（输入 / 点击 / 提交）
                </Text>
                <Text class="text-muted-foreground text-[11px]">
                  默认关闭。开启后允许在动态风险审批与高亮预览下执行聚焦填字、点击与提交；依赖辅助功能权限，敏感应用与密码框恒定拦截。
                </Text>
              </View>
              <View
                testID="settings-desktop-ui-control-toggle"
                class={
                  effectiveInstant().uiControlEnabled
                    ? "px-3 py-1 rounded-full bg-primary"
                    : "px-3 py-1 rounded-full bg-secondary border border-border"
                }
                onPress={() =>
                  persistInstantPatch({
                    uiControlEnabled: !effectiveInstant().uiControlEnabled,
                  })
                }
              >
                <Text
                  class={
                    effectiveInstant().uiControlEnabled
                      ? "text-primary-foreground text-xs font-medium"
                      : "text-secondary-foreground text-xs font-medium"
                  }
                >
                  {effectiveInstant().uiControlEnabled ? "已开启" : "已关闭"}
                </Text>
              </View>
            </View>
          </View>
        </View>

        {/* Persona & Memory Section */}
        <View
          testID="settings-persona-memory-section"
          class="p-3 rounded-md border border-border bg-background gap-3"
        >
          <View class="gap-0.5">
            <Text class="text-foreground text-xs font-semibold">
              Persona & Memory
            </Text>
            <Text class="text-muted-foreground text-[11px]">
              Lightweight companion persona and explicit long-term memory facts (changes apply immediately on save).
            </Text>
          </View>

          <View class="flex-row gap-2">
            <View class="flex-1 gap-1">
              <Text class="text-muted-foreground text-[11px]">Companion Name</Text>
              <Input
                testID="settings-persona-companion-name"
                value={draft().persona?.companionName ?? "Furifuri"}
                placeholder="Furifuri"
                onChange={({ value }) =>
                  updatePersonaDraft((persona) => ({
                    ...persona,
                    companionName: value,
                  }))
                }
                class="px-2.5 py-1.5 rounded-md border border-border bg-card text-foreground text-xs"
              />
            </View>
            <View class="flex-1 gap-1">
              <Text class="text-muted-foreground text-[11px]">User Nickname</Text>
              <Input
                testID="settings-persona-user-nickname"
                value={draft().persona?.userNickname ?? ""}
                placeholder="Optional nickname"
                onChange={({ value }) =>
                  updatePersonaDraft((persona) => ({
                    ...persona,
                    userNickname: value,
                  }))
                }
                class="px-2.5 py-1.5 rounded-md border border-border bg-card text-foreground text-xs"
              />
            </View>
          </View>

          <View class="gap-1">
            <Text class="text-muted-foreground text-[11px]">
              Persona Style Prompt (empty = built-in warm & concise style)
            </Text>
            <Input
              testID="settings-persona-prompt"
              value={draft().persona?.personaPrompt ?? ""}
              placeholder="Optional tone/style preference (up to 2000 chars)"
              onChange={({ value }) =>
                updatePersonaDraft((persona) => ({
                  ...persona,
                  personaPrompt: value,
                }))
              }
              class="px-2.5 py-1.5 rounded-md border border-border bg-card text-foreground text-xs"
            />
          </View>

          <View class="flex-row items-center justify-between gap-2 pt-1 border-t border-border/60">
            <View class="gap-0.5 flex-1">
              <Text class="text-foreground text-xs font-medium">
                启用长期记忆
              </Text>
              <Text class="text-muted-foreground text-[11px]">
                关闭后不再向提示词注入长期记忆，且记住/忘记工具将直接返回未启用。
              </Text>
            </View>
            <View
              testID="settings-persona-memory-toggle"
              class={
                effectiveInstant().memoryEnabled
                  ? "px-3 py-1 rounded-full bg-primary"
                  : "px-3 py-1 rounded-full bg-secondary border border-border"
              }
              onPress={() =>
                persistInstantPatch({
                  memoryEnabled: !effectiveInstant().memoryEnabled,
                })
              }
            >
              <Text
                class={
                  effectiveInstant().memoryEnabled
                    ? "text-primary-foreground text-xs font-medium"
                    : "text-secondary-foreground text-xs font-medium"
                }
              >
                {effectiveInstant().memoryEnabled ? "已开启" : "已关闭"}
              </Text>
            </View>
          </View>

          {/* Explicit Memory Manager */}
          <View
            testID="settings-memory-manager"
            class="gap-2 pt-2 border-t border-border/60"
          >
            <View class="flex-row items-center justify-between gap-2">
              <Text class="text-foreground text-xs font-medium">
                {`Explicit Memories (${currentMemories().length})`}
              </Text>
              <View class="flex-row items-center gap-1.5">
                {() =>
                  props.onRefreshMemories ? (
                    <View
                      testID="settings-memory-refresh-button"
                      class="px-2 py-0.5 rounded bg-secondary"
                      onPress={() => {
                        void Promise.resolve(props.onRefreshMemories?.());
                      }}
                    >
                      <Text class="text-secondary-foreground text-[11px]">Refresh</Text>
                    </View>
                  ) : null
                }
                {() =>
                  props.onClearMemories && currentMemories().length > 0 ? (
                    <View
                      testID="settings-memory-clear-button"
                      class="px-2 py-0.5 rounded bg-destructive/15"
                      onPress={() => {
                        void handleClearMemories();
                      }}
                    >
                      <Text class="text-destructive text-[11px] font-medium">Clear All</Text>
                    </View>
                  ) : null
                }
              </View>
            </View>

            {() =>
              props.onUpsertMemory ? (
                <View
                  testID="settings-memory-add-form"
                  class="p-2 rounded-md border border-border/70 bg-card/60 gap-2"
                >
                  <View class="flex-row gap-2">
                    <Input
                      testID="settings-memory-add-key"
                      value={memoryAddKey()}
                      placeholder="Key (e.g. preferred_editor)"
                      onChange={({ value }) => memoryAddKey.set(value)}
                      class="w-[160px] px-2 py-1 rounded border border-border bg-background text-foreground text-xs"
                    />
                    <Input
                      testID="settings-memory-add-content"
                      value={memoryAddContent()}
                      placeholder="Fact to remember..."
                      onChange={({ value }) => memoryAddContent.set(value)}
                      class="flex-1 px-2 py-1 rounded border border-border bg-background text-foreground text-xs"
                    />
                  </View>
                  <View class="flex-row items-center justify-between gap-2">
                    <View class="flex-row items-center gap-1">
                      {MEMORY_CATEGORY_OPTIONS.map((opt) => (
                        <View
                          testID={`settings-memory-add-cat-${opt.value}`}
                          class={
                            memoryAddCategory() === opt.value
                              ? "px-2 py-0.5 rounded bg-primary"
                              : "px-2 py-0.5 rounded bg-secondary"
                          }
                          onPress={() => memoryAddCategory.set(opt.value)}
                        >
                          <Text
                            class={
                              memoryAddCategory() === opt.value
                                ? "text-primary-foreground text-[10px] font-medium"
                                : "text-secondary-foreground text-[10px]"
                            }
                          >
                            {opt.label}
                          </Text>
                        </View>
                      ))}
                    </View>
                    <View
                      testID="settings-memory-add-button"
                      class="px-2.5 py-1 rounded-md bg-primary"
                      onPress={() => {
                        void handleAddMemory();
                      }}
                    >
                      <Text class="text-primary-foreground text-[11px] font-medium">
                        {memoryBusy() ? "Saving…" : "Add"}
                      </Text>
                    </View>
                  </View>
                </View>
              ) : null
            }

            {() =>
              memoryNotice() ? (
                <Text
                  testID="settings-memory-notice"
                  class="text-muted-foreground text-[11px]"
                >
                  {memoryNotice()}
                </Text>
              ) : null
            }

            <View testID="settings-memory-list" class="gap-1.5">
              {() => {
                const list = currentMemories();
                const editingId = memoryEditingId();
                if (list.length === 0) {
                  return (
                    <Text
                      testID="settings-memory-empty"
                      class="text-muted-foreground text-[11px]"
                    >
                      No saved memories yet.
                    </Text>
                  );
                }

                return list.map((mem) => {
                  const isEditing = editingId === mem.id;
                  if (isEditing) {
                    return (
                      <View
                        testID={`settings-memory-edit-row-${mem.id}`}
                        class="p-2 rounded-md border border-primary bg-card gap-1.5"
                      >
                        <View class="flex-row gap-2">
                          <Input
                            testID={`settings-memory-edit-key-${mem.id}`}
                            value={memoryEditKey()}
                            onChange={({ value }) => memoryEditKey.set(value)}
                            class="w-[160px] px-2 py-1 rounded border border-border bg-background text-foreground text-xs"
                          />
                          <Input
                            testID={`settings-memory-edit-content-${mem.id}`}
                            value={memoryEditContent()}
                            onChange={({ value }) => memoryEditContent.set(value)}
                            class="flex-1 px-2 py-1 rounded border border-border bg-background text-foreground text-xs"
                          />
                        </View>
                        <View class="flex-row items-center justify-between gap-2">
                          <View class="flex-row items-center gap-1">
                            {MEMORY_CATEGORY_OPTIONS.map((opt) => (
                              <View
                                testID={`settings-memory-edit-cat-${mem.id}-${opt.value}`}
                                class={
                                  memoryEditCategory() === opt.value
                                    ? "px-2 py-0.5 rounded bg-primary"
                                    : "px-2 py-0.5 rounded bg-secondary"
                                }
                                onPress={() => memoryEditCategory.set(opt.value)}
                              >
                                <Text
                                  class={
                                    memoryEditCategory() === opt.value
                                      ? "text-primary-foreground text-[10px] font-medium"
                                      : "text-secondary-foreground text-[10px]"
                                  }
                                >
                                  {opt.label}
                                </Text>
                              </View>
                            ))}
                          </View>
                          <View class="flex-row items-center gap-1.5">
                            <View
                              testID={`settings-memory-edit-save-${mem.id}`}
                              class="px-2 py-0.5 rounded bg-primary"
                              onPress={() => {
                                void handleSaveEditMemory(mem.id);
                              }}
                            >
                              <Text class="text-primary-foreground text-[11px] font-medium">
                                Save
                              </Text>
                            </View>
                            <View
                              testID={`settings-memory-edit-cancel-${mem.id}`}
                              class="px-2 py-0.5 rounded bg-secondary"
                              onPress={cancelEditMemory}
                            >
                              <Text class="text-secondary-foreground text-[11px]">Cancel</Text>
                            </View>
                          </View>
                        </View>
                      </View>
                    );
                  }

                  return (
                    <View
                      testID={`settings-memory-row-${mem.id}`}
                      class="p-2 rounded-md border border-border/70 bg-card/50 gap-1"
                    >
                      <View class="flex-row items-center justify-between gap-2">
                        <View class="flex-row flex-wrap items-center gap-1.5 flex-1">
                          <Text class="text-foreground text-xs font-semibold">
                            {mem.key}
                          </Text>
                          <View class="px-1.5 py-0.5 rounded bg-secondary">
                            <Text class="text-secondary-foreground text-[10px] font-mono">
                              {mem.category}
                            </Text>
                          </View>
                          {mem.tainted ? (
                            <View
                              testID={`settings-memory-tainted-${mem.id}`}
                              class="px-1.5 py-0.5 rounded bg-amber-500/15 border border-amber-500/40"
                            >
                              <Text class="text-amber-600 text-[10px] font-medium">
                                外部来源
                              </Text>
                            </View>
                          ) : null}
                        </View>
                        <View class="flex-row items-center gap-1.5">
                          {props.onUpdateMemory ? (
                            <View
                              testID={`settings-memory-edit-${mem.id}`}
                              class="px-2 py-0.5 rounded bg-secondary"
                              onPress={() => startEditMemory(mem)}
                            >
                              <Text class="text-secondary-foreground text-[10px]">Edit</Text>
                            </View>
                          ) : null}
                          {props.onDeleteMemory ? (
                            <View
                              testID={`settings-memory-delete-${mem.id}`}
                              class="px-2 py-0.5 rounded bg-destructive/15"
                              onPress={() => {
                                void handleDeleteMemory(mem.id);
                              }}
                            >
                              <Text class="text-destructive text-[10px]">Delete</Text>
                            </View>
                          ) : null}
                        </View>
                      </View>
                      <Text class="text-muted-foreground text-[11px]">{mem.content}</Text>
                    </View>
                  );
                });
              }}
            </View>
          </View>
        </View>

        {/* Read-only Voice & PTT Diagnostics Section */}
        <View
          testID="settings-voice-diagnostics-section"
          class="p-3 rounded-md border border-border bg-background gap-2"
        >
          <View class="flex-row items-center justify-between gap-2">
            <Text class="text-foreground text-xs font-semibold">
              Voice & PTT Diagnostics
            </Text>
            {() =>
              props.onRefreshDiagnostics ? (
                <View
                  testID="settings-voice-diagnostics-refresh"
                  class="px-2.5 py-1 rounded-md bg-secondary"
                  onPress={() => {
                    void handleRefreshDiagnostics();
                  }}
                >
                  <Text class="text-secondary-foreground text-[11px]">
                    {diagnosticsBusy() ? "Refreshing…" : "Refresh"}
                  </Text>
                </View>
              ) : null
            }
          </View>

          {() => {
            const vs = currentVoiceStatus();
            if (!vs) {
              return (
                <Text
                  testID="settings-voice-pipeline-status"
                  class="text-muted-foreground text-[11px] font-mono"
                >
                  Pipeline: unavailable
                </Text>
              );
            }
            return (
              <View
                testID="settings-voice-pipeline-status"
                class="flex-row flex-wrap gap-2"
              >
                <View class="px-2 py-0.5 rounded bg-secondary">
                  <Text class="text-secondary-foreground text-[10px] font-mono">
                    {`TTS: ${vs.ttsBackend}`}
                  </Text>
                </View>
                <View class="px-2 py-0.5 rounded bg-secondary">
                  <Text class="text-secondary-foreground text-[10px] font-mono">
                    {`Mode: ${vs.speechMode}`}
                  </Text>
                </View>
                <View class="px-2 py-0.5 rounded bg-secondary">
                  <Text class="text-secondary-foreground text-[10px] font-mono">
                    {`In: ${formatAudioTransportLabel(vs.inputTransport)}`}
                  </Text>
                </View>
                <View class="px-2 py-0.5 rounded bg-secondary">
                  <Text class="text-secondary-foreground text-[10px] font-mono">
                    {`Out: ${formatAudioTransportLabel(vs.outputTransport)}`}
                  </Text>
                </View>
                <View class="px-2 py-0.5 rounded bg-secondary">
                  <Text class="text-secondary-foreground text-[10px] font-mono">
                    {`Media: ${vs.mediaActivity}`}
                  </Text>
                </View>
                <View class="px-2 py-0.5 rounded bg-secondary">
                  <Text class="text-secondary-foreground text-[10px] font-mono">
                    {`Live: ${vs.liveSessionState ?? "disconnected"}`}
                  </Text>
                </View>
              </View>
            );
          }}

          {() => {
            const ptt = currentPttDiagnostics();
            if (!ptt) {
              return (
                <Text
                  testID="settings-ptt-diagnostics"
                  class="text-muted-foreground text-[11px] font-mono"
                >
                  PTT diagnostics: unavailable
                </Text>
              );
            }
            if (ptt.platform === "windows") {
              return (
                <View testID="settings-ptt-diagnostics" class="gap-1">
                  <View class="flex-row flex-wrap gap-2">
                    <View
                      testID="settings-ptt-diag-hook"
                      class="px-2 py-0.5 rounded bg-secondary"
                    >
                      <Text class="text-secondary-foreground text-[10px] font-mono">
                        {`Hook: ${ptt.running ? "Running" : "Stopped"} (${ptt.backend})`}
                      </Text>
                    </View>
                    <View
                      testID="settings-ptt-diag-altgr"
                      class={
                        ptt.altgrLayoutDetected
                          ? "px-2 py-0.5 rounded bg-amber-500/15 border border-amber-500/40"
                          : "px-2 py-0.5 rounded bg-secondary"
                      }
                    >
                      <Text
                        class={
                          ptt.altgrLayoutDetected
                            ? "text-amber-600 text-[10px] font-mono"
                            : "text-secondary-foreground text-[10px] font-mono"
                        }
                      >
                        {`AltGr: ${formatBoolDiagnostic(ptt.altgrLayoutDetected, "Detected", "None")}`}
                      </Text>
                    </View>
                  </View>
                  {ptt.conflictError ?? ptt.lastError ? (
                    <Text
                      testID="settings-ptt-diag-error"
                      class="text-destructive text-[11px]"
                    >
                      {ptt.conflictError ?? ptt.lastError}
                    </Text>
                  ) : null}
                </View>
              );
            }

            return (
              <View testID="settings-ptt-diagnostics" class="gap-1">
                <View class="flex-row flex-wrap gap-2">
                  <View
                    testID="settings-ptt-diag-ax"
                    class={
                      ptt.accessibilityTrusted === false
                        ? "px-2 py-0.5 rounded bg-amber-500/15 border border-amber-500/40"
                        : "px-2 py-0.5 rounded bg-secondary"
                    }
                  >
                    <Text
                      class={
                        ptt.accessibilityTrusted === false
                          ? "text-amber-600 text-[10px] font-mono"
                          : "text-secondary-foreground text-[10px] font-mono"
                      }
                    >
                      {`Accessibility: ${formatBoolDiagnostic(ptt.accessibilityTrusted, "Trusted", "Not Granted")}`}
                    </Text>
                  </View>
                  <View
                    testID="settings-ptt-diag-input-mon"
                    class={
                      ptt.inputMonitoringGranted === false
                        ? "px-2 py-0.5 rounded bg-amber-500/15 border border-amber-500/40"
                        : "px-2 py-0.5 rounded bg-secondary"
                    }
                  >
                    <Text
                      class={
                        ptt.inputMonitoringGranted === false
                          ? "text-amber-600 text-[10px] font-mono"
                          : "text-secondary-foreground text-[10px] font-mono"
                      }
                    >
                      {`Input Monitoring: ${formatBoolDiagnostic(ptt.inputMonitoringGranted, "Granted", "Not Granted")}`}
                    </Text>
                  </View>
                  <View
                    testID="settings-ptt-diag-secure-input"
                    class={
                      ptt.secureInputEnabled
                        ? "px-2 py-0.5 rounded bg-amber-500/15 border border-amber-500/40"
                        : "px-2 py-0.5 rounded bg-secondary"
                    }
                  >
                    <Text
                      class={
                        ptt.secureInputEnabled
                          ? "text-amber-600 text-[10px] font-mono"
                          : "text-secondary-foreground text-[10px] font-mono"
                      }
                    >
                      {`Secure Input: ${formatBoolDiagnostic(ptt.secureInputEnabled, "Active", "Off")}`}
                    </Text>
                  </View>
                </View>
                {ptt.conflictError ?? ptt.lastError ? (
                  <Text
                    testID="settings-ptt-diag-error"
                    class="text-destructive text-[11px]"
                  >
                    {ptt.conflictError ?? ptt.lastError}
                  </Text>
                ) : null}
              </View>
            );
          }}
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

      {() =>
        hasUnsavedChanges() ? (
          <View
            testID="settings-unsaved-bar"
            class="px-4 py-2.5 border-t border-border bg-card flex-row items-center justify-between gap-3"
          >
            <View class="gap-0.5 flex-1">
              <Text class="text-foreground text-xs font-medium">
                有未保存的文本或参数修改
              </Text>
              <Text class="text-muted-foreground text-[11px]">
                开关与策略按钮已即时生效；其余文本框、快捷键或语音参数请点击保存。
              </Text>
            </View>
            <View
              testID="settings-unsaved-save-button"
              class="px-3.5 py-1.5 rounded-md bg-primary"
              onPress={() => {
                void handleSaveSettings();
              }}
            >
              <Text class="text-primary-foreground text-xs font-medium">
                {saveBusy() ? "Saving…" : "Save Settings"}
              </Text>
            </View>
          </View>
        ) : null
      }
    </View>
  );
}
