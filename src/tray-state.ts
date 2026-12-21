import type { MenuItem } from "nsh/desktop";

export type OutputSafetyModeValue = "auto" | "silent" | "voice_first";

export const TRAY_OUTPUT_SAFETY_MODES: ReadonlyArray<{
  value: OutputSafetyModeValue;
  label: string;
}> = [
  { value: "auto", label: "Auto" },
  { value: "silent", label: "Silent" },
  { value: "voice_first", label: "VoiceFirst" },
];

export interface MainTrayToggleDeps {
  isOpen: () => boolean;
  isMinimized: () => boolean;
  openMain: () => void;
  hideMain: () => void;
}

export interface TrayVoiceStatusSummary {
  active: boolean;
  label: string;
  tooltip: string;
  title: string;
}

export interface TrayMenuDeps {
  mainVisible: boolean;
  outputSafetyMode: string;
  capsuleVisible?: boolean;
  voicePhase?: string | null;
  speechActive?: boolean;
  onToggleMain: () => void;
  onOpenQuickAsk: () => void;
  onToggleCapsule?: () => void;
  onStopSpeech?: () => void;
  onSelectOutputSafetyMode: (mode: OutputSafetyModeValue) => void;
  onQuit: () => void;
}

export function normalizeOutputSafetyMode(
  raw?: string | null,
): OutputSafetyModeValue {
  switch ((raw ?? "auto").toLowerCase()) {
    case "silent":
      return "silent";
    case "voice_first":
    case "voicefirst":
      return "voice_first";
    case "auto":
    default:
      return "auto";
  }
}

export function formatOutputSafetyModeLabel(raw?: string | null): string {
  const mode = normalizeOutputSafetyMode(raw);
  return (
    TRAY_OUTPUT_SAFETY_MODES.find((item) => item.value === mode)?.label ?? "Auto"
  );
}

/** Derives concise L0 tray status copy reflecting active voice/follow-up phases. */
export function formatTrayVoiceStatus(
  voicePhase?: string | null,
): TrayVoiceStatusSummary {
  switch ((voicePhase ?? "idle").toLowerCase()) {
    case "listening":
      return {
        active: true,
        label: "Listening",
        tooltip: "Furifuri · Listening",
        title: "Furifuri · Listening",
      };
    case "finalizing":
      return {
        active: true,
        label: "Finalizing",
        tooltip: "Furifuri · Finalizing",
        title: "Furifuri · Finalizing",
      };
    case "speaking":
      return {
        active: true,
        label: "Speaking",
        tooltip: "Furifuri · Speaking",
        title: "Furifuri · Speaking",
      };
    case "follow_up":
      return {
        active: true,
        label: "Follow-up",
        tooltip: "Furifuri · Follow-up",
        title: "Furifuri · Follow-up",
      };
    default:
      return {
        active: false,
        label: "Idle",
        tooltip: "Furifuri",
        title: "Furifuri",
      };
  }
}

export function isMainWindowVisible(open: boolean, minimized?: boolean): boolean {
  return open && !minimized;
}

export function toggleMainWindow(deps: MainTrayToggleDeps): void {
  if (isMainWindowVisible(deps.isOpen(), deps.isMinimized())) {
    deps.hideMain();
  } else {
    deps.openMain();
  }
}

/**
 * Builds the L0 system tray menu:
 * - Item 0: Open / Hide Main Window
 * - Item 1: Open Quick Ask
 * - Optional Capsule show/hide toggle, Stop Speech shortcut, and active Voice status summary
 * - Separator
 * - Output Safety Mode 3-mode submenu (`Auto` / `Silent` / `VoiceFirst`) with checked state
 * - Separator
 * - Quit Furifuri
 */
export function buildTrayMenu(deps: TrayMenuDeps): MenuItem[] {
  const activeMode = normalizeOutputSafetyMode(deps.outputSafetyMode);
  const modeLabel = formatOutputSafetyModeLabel(activeMode);
  const voiceSummary = formatTrayVoiceStatus(deps.voicePhase);

  const items: MenuItem[] = [
    {
      label: deps.mainVisible ? "Hide Main Window" : "Open Main Window",
      onSelect: deps.onToggleMain,
    },
    {
      label: "Open Quick Ask",
      onSelect: deps.onOpenQuickAsk,
    },
  ];

  if (deps.onToggleCapsule) {
    items.push({
      label: deps.capsuleVisible ? "Hide Capsule" : "Show Capsule",
      onSelect: deps.onToggleCapsule,
    });
  }

  if (deps.speechActive && deps.onStopSpeech) {
    items.push({
      label: "Stop Speech",
      onSelect: deps.onStopSpeech,
    });
  }

  if (voiceSummary.active) {
    items.push({
      label: `Voice: ${voiceSummary.label}`,
      disabled: true,
    });
  }

  items.push(
    { type: "separator" },
    {
      label: `Output Safety Mode: ${modeLabel}`,
      submenu: TRAY_OUTPUT_SAFETY_MODES.map((entry) => ({
        label: entry.label,
        checked: activeMode === entry.value,
        onSelect: () => deps.onSelectOutputSafetyMode(entry.value),
      })),
    },
    { type: "separator" },
    {
      label: "Quit Furifuri",
      onSelect: deps.onQuit,
    },
  );

  return items;
}
