import { expect, open, test } from "nsh/test";
import { AgentBridge, UiBridge } from "furifuri-native";
import {
  buildTrayMenu,
  formatTrayVoiceStatus,
  isMainWindowVisible,
  normalizeOutputSafetyMode,
  toggleMainWindow,
} from "./src/tray-state";
import { appSettings, hydrateFromNative, setOutputSafetyMode } from "./src/windows/window-store";
import { makeTempDataDir } from "./src/windows/test-helpers";

interface CapturedMenuItem {
  label?: string;
  type?: string;
  checked?: boolean;
  onSelect?: () => void;
  submenu?: CapturedMenuItem[];
}

interface CapturedTrayOptions {
  menu?: CapturedMenuItem[];
}

for (const platform of ["macos", "windows"] as const) {
  test(`[${platform}] starts tray-resident, restores minimized main on reopen, hides on close without quitting, and supports explicit quit`, async () => {
    const trayUpdates: Array<CapturedTrayOptions | null> = [];
    const latestMainMenuLabel = () => {
      const last = trayUpdates[trayUpdates.length - 1];
      return last?.menu?.[0]?.label ?? null;
    };

    const app = await open("./App.tsx", {
      platform,
      modules: {
        "nsh/desktop": {
          "Tray.set": (options: CapturedTrayOptions | null) => {
            trayUpdates.push(options);
          },
          "GlobalShortcut.register": () => true,
          "GlobalShortcut.unregister": () => {},
        },
      },
    });

    // Tray-resident startup: no windows open, tray offers Open, app stays alive.
    expect(app.windowIds()).toEqual([]);
    expect(app.quit()).toBe(false);
    expect(latestMainMenuLabel()).toBe("Open Main Window");

    // Opening the controlled main window via reopen shows Main and switches tray label to Hide.
    await app.reopen();
    expect(app.windowIds()).toEqual(["main"]);
    expect(app.window("main").state()).toMatchObject({
      visible: true,
      focused: true,
      minimized: false,
    });
    expect(latestMainMenuLabel()).toBe("Hide Main Window");
    expect(app.shows("id:main-window-root")).toBe(true);

    // Dev diagnostics drawer is collapsed by default so it does not clutter chat, and expands on toggle.
    expect(app.shows("id:dev-ptt-panel")).toBe(false);
    expect(app.shows("id:dev-audio-panel")).toBe(false);
    await app.press("id:main-toggle-dev");
    expect(app.shows("id:dev-ptt-panel")).toBe(true);
    expect(app.shows("id:dev-audio-panel")).toBe(true);

    // Minimizing an open main window updates tray label back to Open Main Window.
    await app.press("id:main-minimize-button");
    await app.waitUntil(() => app.window("main").state()?.minimized === true);
    expect(app.window("main").state()).toMatchObject({
      visible: false,
      focused: false,
      minimized: true,
    });
    expect(latestMainMenuLabel()).toBe("Open Main Window");

    // Reopen while main is already open but minimized restores and refocuses it.
    await app.reopen();
    await app.waitUntil(() => app.window("main").state()?.minimized === false);
    expect(app.window("main").state()).toMatchObject({
      visible: true,
      focused: true,
      minimized: false,
    });
    expect(latestMainMenuLabel()).toBe("Hide Main Window");

    // Close request hides the main window without terminating the app.
    await app.window("main").pressClose();
    expect(app.windowIds()).toEqual([]);
    expect(app.window("main").state()).toBeNull();
    expect(app.quit()).toBe(false);
    expect(latestMainMenuLabel()).toBe("Open Main Window");

    // Main window can be reopened and exited explicitly.
    await app.reopen();
    expect(app.windowIds()).toEqual(["main"]);
    await app.press("id:main-quit-button");
    expect(app.quit()).toBe(true);
  });

  test(`[${platform}] tray exposes QuickAsk + 3-mode output safety valve synced with SettingsPanel and triggers AgentBridge.shutdown on quit`, async () => {
    const dataDir = makeTempDataDir(`app-tray-${platform}`);
    AgentBridge.configureTestMockRuntime(
      JSON.stringify({
        data_dir: dataDir,
        coalesce_window_ms: 16,
        steps: [
          {
            chunks: [
              { type: "text", text: "In-flight before quit" },
              { type: "delay", ms: 3000 },
              { type: "text", text: "SHOULD_NOT_FINISH_AFTER_QUIT" },
            ],
          },
        ],
      }),
    );
    try {
      const trayUpdates: Array<CapturedTrayOptions | null> = [];

      const latestTray = () => {
        for (let i = trayUpdates.length - 1; i >= 0; i -= 1) {
          if (trayUpdates[i]) return trayUpdates[i]!;
        }
        return null;
      };

      const findSafetySubmenu = () =>
        latestTray()?.menu?.find((item) =>
          item.label?.startsWith("Output Safety Mode"),
        )?.submenu ?? [];

      const app = await open("./App.tsx", {
        platform,
        width: 1120,
        height: 760,
        modules: {
          "nsh/desktop": {
            "Tray.set": (options: CapturedTrayOptions | null) => {
              trayUpdates.push(options);
            },
            "GlobalShortcut.register": () => true,
            "GlobalShortcut.unregister": () => {},
          },
        },
      });

      await app.waitUntil(() => findSafetySubmenu().length === 3);
      expect(
        latestTray()?.menu?.some((item) => item.label === "Open Quick Ask"),
      ).toBe(true);
      expect(
        findSafetySubmenu().map((i) => ({ label: i.label, checked: i.checked })),
      ).toEqual([
        { label: "Auto", checked: true },
        { label: "Silent", checked: false },
        { label: "VoiceFirst", checked: false },
      ]);

      // Open Main -> switch safety mode in SettingsPanel -> persists and updates Tray checked state.
      await app.reopen();
      await app.press("id:main-toggle-settings");
      await app.waitFor("id:main-settings-panel");
      await app.press("id:settings-safety-voice_first");
      await app.press("id:settings-save-button");

      await app.waitUntil(() =>
        Boolean(
          findSafetySubmenu().find((i) => i.label === "VoiceFirst")?.checked,
        ),
      );
      expect(AgentBridge.getSettings().outputSafetyMode).toBe("voice_first");

      // Switch to Silent in SettingsPanel -> persists and updates Tray checked state.
      await app.press("id:settings-safety-silent");
      await app.press("id:settings-save-button");

      await app.waitUntil(() =>
        Boolean(
          findSafetySubmenu().find((i) => i.label === "Silent")?.checked,
        ),
      );
      expect(AgentBridge.getSettings().outputSafetyMode).toBe("silent");

      // Return to chat, start an in-flight turn, then quit:
      // Application.on("quit") must invoke real AgentBridge.shutdown() to close the active turn.
      await app.press("id:main-toggle-settings");
      await app.waitFor("id:main-composer-input");
      await app.type("id:main-composer-input", "Trigger in-flight turn");
      await app.press("id:main-send-button");
      await app.waitUntil(
        () =>
          app.texts().some((t) => t.includes("In-flight before quit")) &&
          UiBridge.getSnapshot().activeTurnId != null,
      );

      await app.press("id:main-quit-button");
      expect(app.quit()).toBe(true);
      // Real AgentBridge.shutdown() already tore down the active host and closed the in-flight turn.
      const afterQuitInterrupt = AgentBridge.interruptTurn();
      expect(afterQuitInterrupt.interrupted).toBe(false);
    } finally {
      AgentBridge.resetTestRuntime();
    }
  });
}

test("tray Output Safety Mode onSelect persists via setOutputSafetyMode and syncs reactive appSettings", async () => {
  const dataDir = makeTempDataDir("app-tray-onselect");
  AgentBridge.configureTestMockRuntime(
    JSON.stringify({ data_dir: dataDir, steps: [] }),
  );
  try {
    await hydrateFromNative();
    expect(appSettings().outputSafetyMode).toBe("auto");

    const menu = buildTrayMenu({
      mainVisible: false,
      outputSafetyMode: appSettings().outputSafetyMode,
      onToggleMain: () => {},
      onOpenQuickAsk: () => {},
      onSelectOutputSafetyMode: (mode) => {
        void setOutputSafetyMode(mode);
      },
      onQuit: () => {},
    });

    const safetySubmenu = menu.find(
      (item) => "label" in item && item.label?.startsWith("Output Safety Mode"),
    );
    expect(safetySubmenu).toBeDefined();
    if (safetySubmenu && "submenu" in safetySubmenu && safetySubmenu.submenu) {
      const silentEntry = safetySubmenu.submenu.find(
        (i): i is Exclude<typeof i, null | undefined | false | { type: "separator" }> =>
          typeof i === "object" && i !== null && !("type" in i) && i.label === "Silent",
      );
      expect(silentEntry?.onSelect).toBeDefined();
      silentEntry!.onSelect!();
    }

    // Wait a microtask tick for setOutputSafetyMode to persist.
    await Promise.resolve();
    await Promise.resolve();
    expect(appSettings().outputSafetyMode).toBe("silent");
    expect(AgentBridge.getSettings().outputSafetyMode).toBe("silent");
  } finally {
    AgentBridge.resetTestRuntime();
  }
});

test("tray toggle opens when closed or minimized and hides only when open and not minimized", () => {
  const calls: string[] = [];
  const openMain = () => calls.push("open");
  const hideMain = () => calls.push("hide");

  expect(isMainWindowVisible(false, false)).toBe(false);
  expect(isMainWindowVisible(true, true)).toBe(false);
  expect(isMainWindowVisible(true, false)).toBe(true);

  toggleMainWindow({ isOpen: () => false, isMinimized: () => false, openMain, hideMain });
  toggleMainWindow({ isOpen: () => true, isMinimized: () => true, openMain, hideMain });
  toggleMainWindow({ isOpen: () => true, isMinimized: () => false, openMain, hideMain });

  expect(calls).toEqual(["open", "open", "hide"]);
});

test("buildTrayMenu constructs QuickAsk and 3-mode output safety valve with accurate checked flags", () => {
  const selectedModes: string[] = [];
  const menu = buildTrayMenu({
    mainVisible: false,
    outputSafetyMode: "voice_first",
    onToggleMain: () => {},
    onOpenQuickAsk: () => {},
    onSelectOutputSafetyMode: (mode) => selectedModes.push(mode),
    onQuit: () => {},
  });

  expect(normalizeOutputSafetyMode("VOICE_FIRST")).toBe("voice_first");
  expect(normalizeOutputSafetyMode("unknown")).toBe("auto");
  expect(menu[0]).toMatchObject({ label: "Open Main Window" });
  expect(menu[1]).toMatchObject({ label: "Open Quick Ask" });

  const safetyMenu = menu.find(
    (item) => "label" in item && item.label?.startsWith("Output Safety Mode"),
  );
  expect(safetyMenu).toBeDefined();
  if (safetyMenu && "submenu" in safetyMenu && safetyMenu.submenu) {
    const entries = safetyMenu.submenu.filter(
      (i): i is Exclude<typeof i, null | undefined | false | { type: "separator" }> =>
        typeof i === "object" && i !== null && !("type" in i),
    );
    expect(entries.map((e) => [e.label, e.checked])).toEqual([
      ["Auto", false],
      ["Silent", false],
      ["VoiceFirst", true],
    ]);
    entries[1].onSelect?.();
    expect(selectedModes).toEqual(["silent"]);
  }

  // M2 voice tray status summary, Stop Speech, and Capsule toggle items
  expect(formatTrayVoiceStatus("listening")).toMatchObject({
    active: true,
    label: "Listening",
    tooltip: "Furifuri · Listening",
  });
  expect(formatTrayVoiceStatus("speaking")).toMatchObject({
    active: true,
    label: "Speaking",
    tooltip: "Furifuri · Speaking",
  });
  expect(formatTrayVoiceStatus("follow_up")).toMatchObject({
    active: true,
    label: "Follow-up",
    tooltip: "Furifuri · Follow-up",
  });
  expect(formatTrayVoiceStatus("idle")).toMatchObject({
    active: false,
    label: "Idle",
    tooltip: "Furifuri",
  });

  let capsuleToggled = 0;
  let speechStopped = 0;
  const voiceMenu = buildTrayMenu({
    mainVisible: true,
    outputSafetyMode: "auto",
    capsuleVisible: true,
    voicePhase: "speaking",
    speechActive: true,
    onToggleMain: () => {},
    onOpenQuickAsk: () => {},
    onToggleCapsule: () => {
      capsuleToggled += 1;
    },
    onStopSpeech: () => {
      speechStopped += 1;
    },
    onSelectOutputSafetyMode: () => {},
    onQuit: () => {},
  });

  const capsuleItem = voiceMenu.find(
    (item) => "label" in item && item.label === "Hide Capsule",
  );
  const stopSpeechItem = voiceMenu.find(
    (item) => "label" in item && item.label === "Stop Speech",
  );
  const voiceStatusItem = voiceMenu.find(
    (item) => "label" in item && item.label === "Voice: Speaking",
  );
  expect(capsuleItem).toBeDefined();
  expect(stopSpeechItem).toBeDefined();
  expect(voiceStatusItem).toMatchObject({ label: "Voice: Speaking", disabled: true });
  if (capsuleItem && "onSelect" in capsuleItem) capsuleItem.onSelect?.();
  if (stopSpeechItem && "onSelect" in stopSpeechItem) stopSpeechItem.onSelect?.();
  expect(capsuleToggled).toBe(1);
  expect(speechStopped).toBe(1);
});
