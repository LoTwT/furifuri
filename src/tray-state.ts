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

export interface TrayMenuDeps {
  mainVisible: boolean;
  outputSafetyMode: string;
  onToggleMain: () => void;
  onOpenQuickAsk: () => void;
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
 * - Separator
 * - Output Safety Mode 3-mode submenu (`Auto` / `Silent` / `VoiceFirst`) with checked state
 * - Separator
 * - Quit Furifuri
 */
export function buildTrayMenu(deps: TrayMenuDeps): MenuItem[] {
  const activeMode = normalizeOutputSafetyMode(deps.outputSafetyMode);
  const modeLabel = formatOutputSafetyModeLabel(activeMode);

  return [
    {
      label: deps.mainVisible ? "Hide Main Window" : "Open Main Window",
      onSelect: deps.onToggleMain,
    },
    {
      label: "Open Quick Ask",
      onSelect: deps.onOpenQuickAsk,
    },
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
  ];
}
