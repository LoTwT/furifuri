import { expect, open, test } from "nsh/test";
import { AgentBridge, VoiceBridge } from "furifuri-native";
import { makeTempDataDir } from "./test-helpers";

for (const platform of ["macos", "windows"] as const) {
  test(`[${platform}] M5-PR1 E2E: Voice transport engine toggle saves immediately, reloads cleanly, preserves partial saves, and syncs liveSessionState`, async () => {
    const dataDir = makeTempDataDir(`m5-live-settings-${platform}`);
    const configured = AgentBridge.configureTestMockRuntime(
      JSON.stringify({
        data_dir: dataDir,
        initial_api_key: "AIzaSyM5LiveSettingsE2E",
        steps: [],
      }),
    );
    expect(configured).toBe(true);

    const app = await open("../../App.tsx", {
      platform,
      width: 1120,
      height: 860,
      modules: {
        "nsh/desktop": {
          "Tray.set": () => {},
          "GlobalShortcut.register": () => true,
          "GlobalShortcut.unregister": () => {},
        },
      },
    });

    try {
      await app.reopen();
      await app.waitUntil(() => app.shows("id:main-toggle-settings"));

      // Verify canonical defaults from native bridge.
      const initialSettings = AgentBridge.getSettings();
      expect(initialSettings.voice?.voiceTransportMode).toBe("cascade");
      expect(initialSettings.voice?.liveModel).toBe("gemini-live-1");
      expect(initialSettings.voice?.liveIdleSleepSecs).toBe(45);
      expect(initialSettings.voice?.liveHandsFreeSilenceSecs).toBe(18);
      expect(VoiceBridge.getVoiceStatus().liveSessionState).toBe("disconnected");
      expect(VoiceBridge.getLiveSessionState()).toBe("disconnected");

      // Open SettingsPanel and verify the voice dialogue engine selector is visible.
      await app.press("id:main-toggle-settings");
      await app.waitUntil(
        () =>
          app.shows("id:settings-voice-transport-mode-cascade") &&
          app.shows("id:settings-voice-transport-mode-live"),
      );
      expect(app.shows("id:settings-voice-live-state")).toBe(true);

      // Click Live full-duplex option -> persists immediately without pressing Save button.
      await app.press("id:settings-voice-transport-mode-live");
      await app.waitUntil(
        () => AgentBridge.getSettings().voice?.voiceTransportMode === "live",
      );

      // Verify partial save omitting new Live fields preserves persisted `live` mode.
      const current = AgentBridge.getSettings();
      const partialVoice = { ...current.voice! };
      delete partialVoice.voiceTransportMode;
      delete partialVoice.liveModel;
      delete partialVoice.liveIdleSleepSecs;
      delete partialVoice.liveHandsFreeSilenceSecs;
      const afterPartial = AgentBridge.saveSettings({
        ...current,
        voice: partialVoice,
      });
      expect(afterPartial.voice?.voiceTransportMode).toBe("live");
      expect(afterPartial.voice?.liveModel).toBe("gemini-live-1");
      expect(afterPartial.voice?.liveIdleSleepSecs).toBe(45);
      expect(afterPartial.voice?.liveHandsFreeSilenceSecs).toBe(18);

      // Verify invalid voiceTransportMode string is rejected by native bridge.
      let rejected = false;
      try {
        AgentBridge.saveSettings({
          ...current,
          voice: {
            ...current.voice!,
            voiceTransportMode: "invalid_transport",
          },
        });
      } catch {
        rejected = true;
      }
      expect(rejected).toBe(true);

      // Close and reopen Main -> `live` mode reloads cleanly from persisted settings.json.
      await app.window("main").pressClose();
      await app.reopen();
      await app.waitUntil(() => app.shows("id:settings-voice-transport-mode-live"));
      expect(AgentBridge.getSettings().voice?.voiceTransportMode).toBe("live");

      // Switch back to Cascade -> persists immediately and keeps liveSessionState disconnected.
      await app.press("id:settings-voice-transport-mode-cascade");
      await app.waitUntil(
        () => AgentBridge.getSettings().voice?.voiceTransportMode === "cascade",
      );
      expect(VoiceBridge.getVoiceStatus().liveSessionState).toBe("disconnected");
    } finally {
      AgentBridge.resetTestRuntime();
    }
  });
}
