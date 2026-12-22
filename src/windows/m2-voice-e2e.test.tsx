import { expect, open, test } from "nsh/test";
import {
  AgentBridge,
  Ptt,
  UiBridge,
  VoiceBridge,
  type JsAudioTransportInfo,
  type JsInterruptTurnInput,
  type JsVoiceStatus,
  type PttStatusSnapshot,
} from "furifuri-native";
import {
  CAPSULE_WINDOW_SIZE,
  appSettings,
  computeCapsulePlacement,
  hydrateFromNative,
  pttDiagnostics,
  saveSettings,
} from "./window-store";
import {
  hasNativeTestVoiceRuntimeHook,
  makeTempDataDir,
} from "./test-helpers";

interface MeterStats {
  subscribeCount: number;
  stopCount: number;
  activeCount: number;
  deliveredCount: number;
}

interface CapturedMenuItem {
  label?: string;
  type?: string;
  disabled?: boolean;
  checked?: boolean;
  submenu?: CapturedMenuItem[];
}

interface CapturedTrayOptions {
  tooltip?: string;
  title?: Array<{ text?: string }>;
  menu?: CapturedMenuItem[];
}

function makeMeterSpy() {
  let latest: MeterStats = {
    subscribeCount: 0,
    stopCount: 0,
    activeCount: 0,
    deliveredCount: 0,
  };
  return {
    stats: (): MeterStats => latest,
    interceptToken: (token: string): boolean => {
      const prefix = "__voice_e2e__:meter-stats:";
      if (token.startsWith(prefix)) {
        latest = JSON.parse(token.slice(prefix.length)) as MeterStats;
        return false;
      }
      return UiBridge.isCurrentProcessToken(token);
    },
  };
}

function makeMockPttDiagnostics(platform: "macos" | "windows"): PttStatusSnapshot {
  if (platform === "windows") {
    return {
      running: true,
      state: "idle",
      mode: "none",
      bindingKind: "single_modifier",
      bindingLabel: "Right Alt",
      backend: "win32_wh_keyboard_ll",
      platform: "windows",
      latchThresholdMs: 250,
      watchdogIntervalMs: 50,
      hardTimeoutMs: 60000,
      activeSessionId: null,
      conflictError: null,
      lastError: null,
      accessibilityTrusted: null,
      inputMonitoringGranted: null,
      secureInputEnabled: null,
      altgrLayoutDetected: true,
      altMenuSuppressionCount: 2,
      notes: ["AltGr keyboard layout detected"],
    };
  }
  return {
    running: true,
    state: "idle",
    mode: "none",
    bindingKind: "single_modifier",
    bindingLabel: "Right Option",
    backend: "macos_nsevent_flags_changed",
    platform: "macos",
    latchThresholdMs: 250,
    watchdogIntervalMs: 50,
    hardTimeoutMs: 60000,
    activeSessionId: null,
    conflictError: null,
    lastError: null,
    accessibilityTrusted: true,
    inputMonitoringGranted: true,
    secureInputEnabled: false,
    altgrLayoutDetected: null,
    altMenuSuppressionCount: 0,
    notes: [],
  };
}

function makeMockAudioTransports(): JsAudioTransportInfo[] {
  return [
    {
      deviceId: "mic-builtin",
      name: "Built-in Microphone",
      kind: "input",
      transport: "built_in",
      isDefault: true,
    },
    {
      deviceId: "mic-usb",
      name: "Studio USB Mic",
      kind: "input",
      transport: "usb",
      isDefault: false,
    },
    {
      deviceId: "mic-bt",
      name: "AirPods Pro Hands-Free",
      kind: "input",
      transport: "bluetooth",
      isDefault: false,
    },
    {
      deviceId: "spk-bt",
      name: "AirPods Pro Stereo",
      kind: "output",
      transport: "bluetooth",
      isDefault: true,
    },
  ];
}

function makeMockVoiceStatus(): JsVoiceStatus {
  return {
    ready: true,
    sttActive: false,
    ttsActive: false,
    followUpActive: false,
    followUpExpiresAtMs: null,
    speechMode: "progressive",
    ttsBackend: "gemini",
    activeSegmentId: null,
    caption: null,
    inputTransport: "built_in",
    outputTransport: "bluetooth",
    mediaActivity: "inactive",
  };
}

for (const platform of ["macos", "windows"] as const) {
  // ---------------------------------------------------------------------------
  // Voice E2E 1: Capsule on-demand 25Hz Audio.subscribeMeters (M1 F-09 regression)
  // ---------------------------------------------------------------------------
  test(`[${platform}] Voice E2E 1 (F-09): Capsule subscribes to 25Hz Audio meters ONLY while visible and unsubscribes immediately on hide/unmount`, async () => {
    const meterSpy = makeMeterSpy();

    const app = await open("./m2-voice-e2e.harness.tsx", {
      platform,
      width: 1120,
      height: 760,
      modules: {
        "nsh/desktop": {
          "Tray.set": () => {},
          "GlobalShortcut.register": () => true,
          "GlobalShortcut.unregister": () => {},
        },
        "furifuri-native": {
          "UiBridge.isCurrentProcessToken": meterSpy.interceptToken,
        },
      },
    });

    // Startup tray-resident: Capsule is hidden -> ZERO meter subscription.
    expect(app.windowIds()).toEqual([]);
    expect(meterSpy.stats()).toEqual({
      subscribeCount: 0,
      stopCount: 0,
      activeCount: 0,
      deliveredCount: 0,
    });

    // Open Main (Capsule still hidden) -> still ZERO meter subscription.
    await app.reopen();
    expect(meterSpy.stats().subscribeCount).toBe(0);

    // Open Capsule -> subscribes once and renders waveform meter bars.
    await app.press("id:main-toggle-capsule");
    await app.waitUntil(
      () =>
        app.windowIds().includes("capsule") &&
        meterSpy.stats().subscribeCount === 1,
    );
    expect(meterSpy.stats().activeCount).toBe(1);
    expect(app.shows("id:capsule-audio-meter")).toBe(true);
    expect(app.shows("id:capsule-audio-meter-bar-0")).toBe(true);
    expect(app.shows("id:capsule-audio-meter-bar-3")).toBe(true);

    // Idle baseline height is quiet (3px).
    const idleHeight = app.layout("id:capsule-audio-meter-bar-1")?.height ?? 0;
    expect(idleHeight).toBeLessThanOrEqual(4);

    // Push capturing audio meter snapshot -> active level bar rises.
    await app.host.send("push-meter", {
      inRms: 0.45,
      outRms: 0,
      vadActive: true,
      capturing: true,
      playing: false,
    });
    await app.waitUntil(
      () => (app.layout("id:capsule-audio-meter-bar-1")?.height ?? 0) > 8,
    );
    expect(meterSpy.stats().deliveredCount).toBe(1);

    // Push playback audio meter snapshot -> output meter stays responsive.
    await app.host.send("push-meter", {
      inRms: 0,
      outRms: 0.5,
      vadActive: false,
      capturing: false,
      playing: true,
    });
    await app.waitUntil(() => meterSpy.stats().deliveredCount === 2);
    expect(
      app.layout("id:capsule-audio-meter-bar-1")?.height ?? 0,
    ).toBeGreaterThan(8);

    // Hide Capsule -> immediately invokes Stop handle and prevents further updates.
    await app.press("id:capsule-close-button");
    await app.waitUntil(
      () =>
        !app.windowIds().includes("capsule") &&
        meterSpy.stats().stopCount === 1,
    );
    expect(meterSpy.stats().activeCount).toBe(0);

    // Pushing another meter snapshot while hidden must NOT increment deliveredCount.
    await app.host.send("push-meter", {
      inRms: 0.8,
      outRms: 0,
      vadActive: true,
      capturing: true,
      playing: false,
    });
    expect(meterSpy.stats().deliveredCount).toBe(2);
    expect(meterSpy.stats().subscribeCount).toBe(1);

    // Reopen Capsule -> subscribes again (count=2), then explicit quit unmounts cleanly.
    await app.press("id:main-toggle-capsule");
    await app.waitUntil(
      () =>
        app.windowIds().includes("capsule") &&
        meterSpy.stats().subscribeCount === 2,
    );
    expect(meterSpy.stats().activeCount).toBe(1);

    await app.press("id:main-quit-button");
    expect(app.quit()).toBe(true);
  });

  // ---------------------------------------------------------------------------
  // Voice E2E 2: L1 live draft + speech caption + Follow-up countdown & cancel + auto-show/auto-hide
  // ---------------------------------------------------------------------------
  test(`[${platform}] Voice E2E 2: L1 live draft, speech caption, follow-up countdown/cancel, and auto-show/auto-hide lifecycle`, async () => {
    const dataDir = makeTempDataDir(`voice-l1-${platform}`);
    AgentBridge.configureTestMockRuntime(
      JSON.stringify({ data_dir: dataDir, steps: [] }),
    );

    const meterSpy = makeMeterSpy();
    let cancelFollowUpCalls = 0;

    try {
      const app = await open("./m2-voice-e2e.harness.tsx", {
        platform,
        width: 1120,
        height: 760,
        host: {
          params: { capsuleAutoHideDelayMs: 60 },
        },
        modules: {
          "nsh/desktop": {
            "Tray.set": () => {},
            "GlobalShortcut.register": () => true,
            "GlobalShortcut.unregister": () => {},
          },
          "furifuri-native": {
            "UiBridge.isCurrentProcessToken": meterSpy.interceptToken,
            "VoiceBridge.cancelFollowUp": () => {
              cancelFollowUpCalls += 1;
              return { accepted: true, reason: null };
            },
          },
        },
      });

      await app.reopen();
      expect(app.windowIds()).toEqual(["main"]);
      expect(meterSpy.stats().subscribeCount).toBe(0);

      // 1. Real Rust UiBridge.ingestEvent: PTT listening + live draft -> auto-shows Capsule WITHOUT stealing focus.
      await app.host.send("ingest-voice-events", {
        events: [
          {
            eventType: "state_axes_updated",
            turnId: "",
            seq: 1,
            axes: {
              inputState: "ptt_listening",
              followUpExpiresAtMs: null,
              runState: "idle",
              runningToolIds: [],
              speechState: "silent",
              overlayState: "capsule_visible",
              backgroundTasks: [],
              companionPhase: "listening",
            },
          },
          {
            eventType: "turn_started",
            turnId: "t-voice-1",
            seq: 1,
          },
          {
            eventType: "draft_updated",
            turnId: "t-voice-1",
            seq: 2,
            text: "Explain ",
            provisionalText: "Rust borrowing",
          },
        ],
      });

      await app.waitUntil(() => app.windowIds().includes("capsule"));
      expect(app.window("capsule").state()).toMatchObject({
        visible: true,
        focused: false,
      });
      expect(app.window("main").state()).toMatchObject({
        visible: true,
        focused: true,
      });
      await app.waitUntil(() => meterSpy.stats().subscribeCount === 1);
      expect(meterSpy.stats().activeCount).toBe(1);
      expect(app.texts().some((t) => t.includes("Explain Rust borrowing"))).toBe(
        true,
      );
      expect(app.shows("id:capsule-caption-badge")).toBe(true);
      expect(app.texts().some((t) => t === "Live")).toBe(true);

      // 2. Speech caption (Tail handoff) takes over when recording finishes.
      await app.host.send("ingest-voice-events", {
        events: [
          { eventType: "draft_cleared", turnId: "t-voice-1", seq: 3 },
          { eventType: "turn_completed", turnId: "t-voice-1", seq: 4 },
          {
            eventType: "state_axes_updated",
            turnId: "",
            seq: 2,
            axes: {
              inputState: "off",
              followUpExpiresAtMs: null,
              runState: "idle",
              runningToolIds: [],
              speechState: "speaking",
              speakingSegmentId: "seg-tail-1",
              speakingPlayedMs: 120,
              overlayState: "capsule_visible",
              backgroundTasks: [],
              companionPhase: "speaking",
            },
          },
          {
            eventType: "speech_caption_updated",
            turnId: "t-voice-1",
            seq: 1,
            speechCaption: {
              turnId: "t-voice-1",
              segmentId: "seg-tail-1",
              text: "Full code is in the Main panel.",
              kind: "tail_summary",
              mode: "tail_summary",
            },
          },
        ],
      });

      await app.waitUntil(() =>
        app.texts().some((t) => t.includes("Full code is in the Main panel.")),
      );
      expect(app.texts().some((t) => t === "Tail")).toBe(true);

      // 3. Follow-up window with countdown + one-click Cancel button.
      await app.host.send("ingest-voice-events", {
        events: [
          { eventType: "speech_caption_cleared", turnId: "t-voice-1", seq: 2 },
          {
            eventType: "state_axes_updated",
            turnId: "",
            seq: 3,
            axes: {
              inputState: "follow_up",
              followUpExpiresAtMs: Date.now() + 6000,
              runState: "idle",
              runningToolIds: [],
              speechState: "silent",
              overlayState: "capsule_visible",
              backgroundTasks: [],
              companionPhase: "follow_up",
            },
          },
        ],
      });

      await app.waitFor("id:capsule-followup-bar");
      expect(app.shows("id:capsule-cancel-followup")).toBe(true);
      expect(app.texts().some((t) => /Follow-up · \d+s/.test(t))).toBe(true);

      await app.press("id:capsule-cancel-followup");
      await app.waitUntil(() => cancelFollowUpCalls === 1);

      // 4. Axes return to idle/silent/off -> Capsule auto-hides & unsubscribes meters immediately.
      await app.host.send("ingest-voice-events", {
        events: [
          {
            eventType: "state_axes_updated",
            turnId: "",
            seq: 4,
            axes: {
              inputState: "off",
              followUpExpiresAtMs: null,
              runState: "idle",
              runningToolIds: [],
              speechState: "silent",
              overlayState: "none",
              backgroundTasks: [],
              companionPhase: "idle",
            },
          },
        ],
      });

      await app.waitUntil(
        () =>
          !app.windowIds().includes("capsule") &&
          meterSpy.stats().stopCount === 1,
      );
      expect(meterSpy.stats().activeCount).toBe(0);
      expect(app.windowIds()).toEqual(["main"]);
    } finally {
      AgentBridge.resetTestRuntime();
    }
  });

  // ---------------------------------------------------------------------------
  // Voice E2E 3: Main block read-aloud button & Esc strict isolation
  // ---------------------------------------------------------------------------
  test(`[${platform}] Voice E2E 3: Main read-aloud button calls VoiceBridge.speakBlock and Esc stops block speech WITHOUT calling interruptTurn, while active LLM turns still barge-in`, async () => {
    const dataDir = makeTempDataDir(`voice-esc-${platform}`);
    AgentBridge.configureTestMockRuntime(
      JSON.stringify({
        data_dir: dataDir,
        coalesce_window_ms: 16,
        steps: [
          {
            chunks: [
              { type: "text", text: "Completed card ready to read aloud." },
            ],
            finish_reason: "STOP",
          },
          {
            chunks: [
              { type: "text", text: "Streaming active turn response..." },
              { type: "delay", ms: 2500 },
              { type: "text", text: "UNREACHABLE_AFTER_ESC_BARGE_IN" },
            ],
            finish_reason: "STOP",
          },
        ],
      }),
    );

    const speakCalls: Array<{ blockId: string; text: string }> = [];
    const interruptCalls: Array<JsInterruptTurnInput | null | undefined> = [];
    const callOrder: string[] = [];
    let stopSpeechCalls = 0;

    try {
      const app = await open("../../App.tsx", {
        platform,
        width: 1120,
        height: 760,
        host: {
          params: { capsuleAutoHideDelayMs: 60 },
        },
        modules: {
          "nsh/desktop": {
            "Tray.set": () => {},
            "GlobalShortcut.register": () => true,
            "GlobalShortcut.unregister": () => {},
          },
          "furifuri-native": {
            "VoiceBridge.speakBlock": (blockId: string, text: string) => {
              speakCalls.push({ blockId, text });
              callOrder.push("speakBlock");
              return { accepted: true, reason: null };
            },
            "VoiceBridge.stopSpeech": () => {
              stopSpeechCalls += 1;
              callOrder.push("stopSpeech");
              return { accepted: true, reason: null };
            },
            "AgentBridge.interruptTurn": (
              input?: JsInterruptTurnInput | null,
            ) => {
              interruptCalls.push(input);
              callOrder.push("interruptTurn");
              return AgentBridge.interruptTurn(input ?? null);
            },
          },
        },
      });

      await app.reopen();

      // Turn 1: send prompt and wait for finalized assistant markdown block.
      await app.type("id:main-composer-input", "Say something short");
      await app.press("id:main-send-button");
      await app.waitUntil(() =>
        app.texts().some((t) =>
          t.includes("Completed card ready to read aloud."),
        ),
      );

      const assistantBlock = UiBridge.getSnapshot().blocks.find(
        (b) =>
          b.completed &&
          (b.role ?? "assistant") === "assistant" &&
          b.content.includes("Completed card ready to read aloud."),
      );
      expect(assistantBlock).toBeDefined();
      const speakBtnSelector = `id:block-speak-button-${assistantBlock!.blockId}`;
      expect(app.shows(speakBtnSelector)).toBe(true);

      // Click Speak button -> calls VoiceBridge.speakBlock, switches button to Stop,
      // and [F-1] auto-opens Capsule in Speaking phase on the very first frame.
      await app.press(speakBtnSelector);
      await app.waitUntil(() => speakCalls.length === 1);
      expect(speakCalls[0]).toEqual({
        blockId: assistantBlock!.blockId,
        text: "Completed card ready to read aloud.",
      });
      await app.waitUntil(
        () =>
          app.texts().some((t) => t === "Stop") &&
          app.texts().some((t) => t.includes("Furifuri · Speaking")),
      );

      // Press Esc while manually reading aloud (no active LLM turn):
      // MUST call VoiceBridge.stopSpeech ONLY and NEVER call AgentBridge.interruptTurn!
      await app.keyboard.press("escape");
      await app.waitUntil(() => stopSpeechCalls === 1);
      expect(interruptCalls).toHaveLength(0);
      await app.waitUntil(() => !app.texts().some((t) => t === "Stop"));

      // [R-2] Switching/creating conversation while manually reading aloud stops speech and resets speakingBlockId.
      await app.press(speakBtnSelector);
      await app.waitUntil(() => speakCalls.length === 2);
      await app.waitUntil(() => app.texts().some((t) => t === "Stop"));
      const convAId = AgentBridge.listConversations(false)[0].id;

      await app.press("id:main-new-chat-button");
      await app.waitUntil(
        () =>
          stopSpeechCalls === 2 &&
          AgentBridge.listConversations(false).length === 2,
      );
      expect(interruptCalls).toHaveLength(0);

      // Switching back to original conversation must show Speak (never stuck on Stop).
      await app.press(`id:conv-item-${convAId}`);
      await app.waitUntil(() => app.shows(speakBtnSelector));
      expect(app.texts().some((t) => t === "Stop")).toBe(false);

      // Turn 2: start an active streaming LLM turn, then press Esc -> stops speech FIRST then interrupts turn.
      await app.type("id:main-composer-input", "Stream long output");
      await app.press("id:main-send-button");
      await app.waitUntil(
        () =>
          app.texts().some((t) =>
            t.includes("Streaming active turn response..."),
          ) && app.shows("id:main-stop-button"),
      );

      const stopIdxBefore = callOrder.length;
      await app.keyboard.press("escape");
      await app.waitUntil(
        () =>
          interruptCalls.length === 1 &&
          !app.shows("id:main-stop-button") &&
          UiBridge.getSnapshot().axes?.runState === "idle",
      );

      const turnEscEvents = callOrder.slice(stopIdxBefore);
      expect(turnEscEvents).toEqual(["stopSpeech", "interruptTurn"]);
      expect(interruptCalls[0]?.reason).toBe("user_barge_in");
      expect(
        app.texts().some((t) => t.includes("UNREACHABLE_AFTER_ESC_BARGE_IN")),
      ).toBe(false);
    } finally {
      AgentBridge.resetTestRuntime();
    }
  });

  // ---------------------------------------------------------------------------
  // Voice E2E 4: SettingsPanel voice config round-trip persistence + PTT & transport diagnostics
  // ---------------------------------------------------------------------------
  test(`[${platform}] Voice E2E 4: SettingsPanel persists full voice settings round-trip and displays PTT & audio transport diagnostics`, async () => {
    const dataDir = makeTempDataDir(`voice-settings-${platform}`);
    AgentBridge.configureTestMockRuntime(
      JSON.stringify({ data_dir: dataDir, steps: [] }),
    );

    let statusFetchCount = 0;
    let transportFetchCount = 0;
    let pttFetchCount = 0;

    try {
      const app = await open("../../App.tsx", {
        platform,
        width: 1120,
        height: 920,
        modules: {
          "nsh/desktop": {
            "Tray.set": () => {},
            "GlobalShortcut.register": () => true,
            "GlobalShortcut.unregister": () => {},
          },
          "furifuri-native": {
            "VoiceBridge.getVoiceStatus": () => {
              statusFetchCount += 1;
              return makeMockVoiceStatus();
            },
            "VoiceBridge.listAudioTransports": () => {
              transportFetchCount += 1;
              return makeMockAudioTransports();
            },
            "Ptt.getStatus": () => {
              pttFetchCount += 1;
              return makeMockPttDiagnostics(platform);
            },
          },
        },
      });

      await app.reopen();
      await app.press("id:main-toggle-settings");
      await app.waitFor("id:settings-voice-section");
      await app.waitFor("id:settings-voice-diagnostics-section");

      // Diagnostics render pipeline status, audio transports, and platform-specific PTT badges.
      await app.waitUntil(() =>
        app.texts().some((t) => t.includes("Built-in Microphone")),
      );
      const diagTexts = app.texts();
      expect(diagTexts.some((t) => t.includes("TTS: gemini"))).toBe(true);
      expect(diagTexts.some((t) => t.includes("Mode: progressive"))).toBe(true);
      expect(diagTexts.some((t) => t.includes("Built-in"))).toBe(true);
      expect(diagTexts.some((t) => t.includes("Bluetooth"))).toBe(true);
      expect(diagTexts.some((t) => t.includes("USB"))).toBe(true);

      if (platform === "macos") {
        expect(app.shows("id:settings-ptt-diag-ax")).toBe(true);
        expect(app.shows("id:settings-ptt-diag-input-mon")).toBe(true);
        expect(app.shows("id:settings-ptt-diag-secure-input")).toBe(true);
        expect(diagTexts.some((t) => t.includes("Accessibility: Trusted"))).toBe(
          true,
        );
      } else {
        expect(app.shows("id:settings-ptt-diag-altgr")).toBe(true);
        expect(app.shows("id:settings-ptt-diag-hook")).toBe(true);
        expect(diagTexts.some((t) => t.includes("AltGr: Detected"))).toBe(true);
      }

      // Refresh diagnostics button re-queries VoiceBridge & Ptt in parallel.
      const prevStatusCount = statusFetchCount;
      const prevTransportCount = transportFetchCount;
      const prevPttCount = pttFetchCount;
      await app.press("id:settings-voice-diagnostics-refresh");
      await app.waitUntil(
        () =>
          statusFetchCount > prevStatusCount &&
          transportFetchCount > prevTransportCount &&
          pttFetchCount > prevPttCount,
      );

      // Modify voice settings across backend, voice, input device, follow-up, BT guard, chime, hotwords.
      await app.press("id:settings-voice-tts-backend-os_native");
      await app.clear("id:settings-voice-tts-voice-input");
      await app.type("id:settings-voice-tts-voice-input", "Aoede");
      await app.press("id:settings-voice-input-device-mic-builtin");
      await app.press("id:settings-voice-followup-toggle");
      await app.press("id:settings-voice-disable-bt-followup-toggle");
      await app.press("id:settings-voice-ptt-chime-toggle");
      await app.press("id:settings-voice-hotwords-toggle");

      await app.press("id:settings-save-button");
      await app.waitUntil(() =>
        app.texts().some((t) => t.includes("Settings saved.")),
      );

      // Verify persisted round-trip in Rust storage.
      const saved = AgentBridge.getSettings();
      expect(saved.voice).toMatchObject({
        sttModel: "gemini-transcribe-live-1",
        ttsModel: "gemini-3.8-flash-lite-tts",
        ttsVoice: "Aoede",
        ttsBackend: "os_native",
        inputDeviceId: "mic-builtin",
        followUpEnabled: false,
        disableFollowUpOnBluetooth: false,
        pttChimeEnabled: false,
        hotwordsEnabled: false,
      });

      // Close and reopen Main (re-hydrates from native) -> SettingsPanel reflects persisted values.
      await app.window("main").pressClose();
      await app.reopen();
      await app.waitFor("id:settings-voice-tts-voice-input");
      expect(app.value("id:settings-voice-tts-voice-input")).toBe("Aoede");
      expect(app.texts().some((t) => t.includes("Follow-up: Off"))).toBe(true);
      expect(app.texts().some((t) => t.includes("BT Guard: Off"))).toBe(true);
    } finally {
      AgentBridge.resetTestRuntime();
    }
  });

  // ---------------------------------------------------------------------------
  // Voice E2E 5: Cross-platform Capsule placement & Tray voice state sync
  // ---------------------------------------------------------------------------
  test(`[${platform}] Voice E2E 5: cross-platform Capsule placement and Tray voice phase + Stop Speech sync`, async () => {
    const dataDir = makeTempDataDir(`voice-tray-${platform}`);
    AgentBridge.configureTestMockRuntime(
      JSON.stringify({ data_dir: dataDir, steps: [] }),
    );

    const trayUpdates: Array<CapturedTrayOptions | null> = [];
    const latestTray = (): CapturedTrayOptions | null => {
      for (let i = trayUpdates.length - 1; i >= 0; i -= 1) {
        if (trayUpdates[i]) return trayUpdates[i]!;
      }
      return null;
    };
    let stopSpeechCalls = 0;

    try {
      // Verify deterministic platform placement rules (macOS top-center notch-aware / Windows bottom-right tray).
      if (platform === "macos") {
        const placed = computeCapsulePlacement({
          os: "macos",
          visibleBounds: { origin: { x: 0, y: 25 }, size: { width: 1512, height: 957 } },
          cutouts: [{ origin: { x: 660, y: 0 }, size: { width: 192, height: 38 } }],
        });
        expect(placed).toEqual({
          x: Math.round((1512 - CAPSULE_WINDOW_SIZE.width) / 2),
          y: 44,
        });
      } else {
        const placed = computeCapsulePlacement({
          os: "windows",
          visibleBounds: { origin: { x: 0, y: 0 }, size: { width: 1920, height: 1032 } },
        });
        expect(placed).toEqual({
          x: 1920 - CAPSULE_WINDOW_SIZE.width - 16,
          y: 1032 - CAPSULE_WINDOW_SIZE.height - 16,
        });
      }

      const app = await open("./m2-voice-e2e.harness.tsx", {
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
          "furifuri-native": {
            "VoiceBridge.stopSpeech": () => {
              stopSpeechCalls += 1;
              return { accepted: true, reason: null };
            },
          },
        },
      });

      await app.waitUntil(() => latestTray() !== null);
      expect(latestTray()?.tooltip).toBe("Furifuri");
      expect(
        latestTray()?.menu?.some((item) => item.label === "Show Capsule"),
      ).toBe(true);

      // Listening phase -> Tray reflects Listening and Capsule auto-opens ("Hide Capsule").
      await app.host.send("ingest-voice-events", {
        events: [
          {
            eventType: "state_axes_updated",
            turnId: "",
            seq: 1,
            axes: {
              inputState: "ptt_listening",
              followUpExpiresAtMs: null,
              runState: "idle",
              runningToolIds: [],
              speechState: "silent",
              overlayState: "capsule_visible",
              backgroundTasks: [],
              companionPhase: "listening",
            },
          },
        ],
      });

      await app.waitUntil(
        () =>
          latestTray()?.tooltip === "Furifuri · Listening" &&
          Boolean(
            latestTray()?.menu?.some((item) => item.label === "Hide Capsule"),
          ),
      );
      expect(
        latestTray()?.menu?.some(
          (item) => item.label === "Voice: Listening" && item.disabled === true,
        ),
      ).toBe(true);

      // Speaking phase -> Tray exposes "Stop Speech" shortcut that invokes VoiceBridge.stopSpeech.
      await app.host.send("ingest-voice-events", {
        events: [
          {
            eventType: "state_axes_updated",
            turnId: "",
            seq: 2,
            axes: {
              inputState: "off",
              followUpExpiresAtMs: null,
              runState: "idle",
              runningToolIds: [],
              speechState: "speaking",
              speakingSegmentId: "seg-1",
              speakingPlayedMs: 80,
              overlayState: "capsule_visible",
              backgroundTasks: [],
              companionPhase: "speaking",
            },
          },
        ],
      });

      await app.waitUntil(
        () =>
          latestTray()?.tooltip === "Furifuri · Speaking" &&
          Boolean(
            latestTray()?.menu?.some((item) => item.label === "Stop Speech"),
          ),
      );
      await app.host.send("invoke-tray-stop-speech");
      await app.waitUntil(() => stopSpeechCalls === 1);

      // Follow-up phase -> Tray reflects Follow-up.
      await app.host.send("ingest-voice-events", {
        events: [
          {
            eventType: "state_axes_updated",
            turnId: "",
            seq: 3,
            axes: {
              inputState: "follow_up",
              followUpExpiresAtMs: Date.now() + 5000,
              runState: "idle",
              runningToolIds: [],
              speechState: "silent",
              overlayState: "capsule_visible",
              backgroundTasks: [],
              companionPhase: "follow_up",
            },
          },
        ],
      });

      await app.waitUntil(
        () =>
          latestTray()?.tooltip === "Furifuri · Follow-up" &&
          Boolean(
            latestTray()?.menu?.some((item) => item.label === "Voice: Follow-up"),
          ),
      );

      // [F-2] Pure text block_delta streaming while tray signature is unchanged must NOT rebuild Tray.set.
      await app.host.send("ingest-voice-events", {
        events: [
          {
            eventType: "state_axes_updated",
            turnId: "",
            seq: 4,
            axes: {
              inputState: "off",
              followUpExpiresAtMs: null,
              runState: "streaming",
              runningToolIds: [],
              speechState: "silent",
              overlayState: "none",
              backgroundTasks: [],
              companionPhase: "streaming",
            },
          },
          { eventType: "turn_started", turnId: "t-tray-dedup", seq: 1 },
          {
            eventType: "block_started",
            turnId: "t-tray-dedup",
            seq: 2,
            blockId: "b-dedup",
            kind: "markdown",
            text: "Start",
          },
        ],
      });
      await app.waitUntil(() => latestTray()?.tooltip === "Furifuri");
      const trayCountBeforeDeltas = trayUpdates.length;

      for (let i = 0; i < 4; i += 1) {
        await app.host.send("ingest-voice-events", {
          events: [
            {
              eventType: "block_delta",
              turnId: "t-tray-dedup",
              seq: 3 + i,
              blockId: "b-dedup",
              text: ` chunk-${i}`,
            },
          ],
        });
      }
      await app.wait(40);
      expect(trayUpdates.length).toBe(trayCountBeforeDeltas);
    } finally {
      AgentBridge.resetTestRuntime();
    }
  });

  // ---------------------------------------------------------------------------
  // Voice E2E 6 (R-1 regression): Manual Capsule dismiss stays hidden during active voice session
  // ---------------------------------------------------------------------------
  test(`[${platform}] Voice E2E 6 (R-1): manually closing Capsule during speaking or follow-up does not flash back open until a new voice session starts`, async () => {
    const dataDir = makeTempDataDir(`voice-r1-${platform}`);
    AgentBridge.configureTestMockRuntime(
      JSON.stringify({ data_dir: dataDir, steps: [] }),
    );

    const meterSpy = makeMeterSpy();

    try {
      const app = await open("./m2-voice-e2e.harness.tsx", {
        platform,
        width: 1120,
        height: 760,
        modules: {
          "nsh/desktop": {
            "Tray.set": () => {},
            "GlobalShortcut.register": () => true,
            "GlobalShortcut.unregister": () => {},
          },
          "furifuri-native": {
            "UiBridge.isCurrentProcessToken": meterSpy.interceptToken,
          },
        },
      });

      await app.reopen();
      expect(app.windowIds()).toEqual(["main"]);

      // 1. Voice speaking starts -> Capsule auto-opens.
      await app.host.send("ingest-voice-events", {
        events: [
          {
            eventType: "state_axes_updated",
            turnId: "",
            seq: 1,
            axes: {
              inputState: "off",
              followUpExpiresAtMs: null,
              runState: "idle",
              runningToolIds: [],
              speechState: "speaking",
              speakingSegmentId: "seg-r1-1",
              speakingPlayedMs: 50,
              overlayState: "capsule_visible",
              backgroundTasks: [],
              companionPhase: "speaking",
            },
          },
          {
            eventType: "speech_caption_updated",
            turnId: "t-r1-1",
            seq: 1,
            speechCaption: {
              turnId: "t-r1-1",
              segmentId: "seg-r1-1",
              text: "First spoken sentence.",
              kind: "verbatim",
              mode: "progressive",
            },
          },
        ],
      });
      await app.waitUntil(() => app.windowIds().includes("capsule"));

      // 2. User manually clicks Capsule close button (`×`) while speaking -> MUST stay closed across microtasks and subsequent 33ms caption patches.
      await app.press("id:capsule-close-button");
      await app.waitUntil(() => !app.windowIds().includes("capsule"));
      await app.wait(60);
      expect(app.windowIds()).toEqual(["main"]);
      expect(meterSpy.stats().activeCount).toBe(0);

      await app.host.send("ingest-voice-events", {
        events: [
          {
            eventType: "speech_caption_updated",
            turnId: "t-r1-1",
            seq: 2,
            speechCaption: {
              turnId: "t-r1-1",
              segmentId: "seg-r1-2",
              text: "Second spoken sentence while dismissed.",
              kind: "verbatim",
              mode: "progressive",
            },
          },
        ],
      });
      await app.wait(60);
      expect(app.windowIds()).toEqual(["main"]);

      // 3. Explicit user toggle (`Show Capsule` -> `Hide Capsule`) works and suppresses flash-back in follow-up too.
      await app.press("id:main-toggle-capsule");
      await app.waitUntil(() => app.windowIds().includes("capsule"));

      await app.host.send("ingest-voice-events", {
        events: [
          { eventType: "speech_caption_cleared", turnId: "t-r1-1", seq: 3 },
          {
            eventType: "state_axes_updated",
            turnId: "",
            seq: 2,
            axes: {
              inputState: "follow_up",
              followUpExpiresAtMs: Date.now() + 6000,
              runState: "idle",
              runningToolIds: [],
              speechState: "silent",
              overlayState: "capsule_visible",
              backgroundTasks: [],
              companionPhase: "follow_up",
            },
          },
        ],
      });
      await app.waitFor("id:capsule-followup-bar");

      await app.press("id:main-toggle-capsule");
      await app.waitUntil(() => !app.windowIds().includes("capsule"));
      await app.wait(60);
      expect(app.windowIds()).toEqual(["main"]);

      // 4. Voice returns to idle then a new PTT capture starts -> suppression resets and Capsule auto-opens again!
      await app.host.send("ingest-voice-events", {
        events: [
          {
            eventType: "state_axes_updated",
            turnId: "",
            seq: 3,
            axes: {
              inputState: "off",
              followUpExpiresAtMs: null,
              runState: "idle",
              runningToolIds: [],
              speechState: "silent",
              overlayState: "none",
              backgroundTasks: [],
              companionPhase: "idle",
            },
          },
        ],
      });
      await app.wait(40);
      expect(app.windowIds()).toEqual(["main"]);

      await app.host.send("ingest-voice-events", {
        events: [
          {
            eventType: "state_axes_updated",
            turnId: "",
            seq: 4,
            axes: {
              inputState: "ptt_listening",
              followUpExpiresAtMs: null,
              runState: "idle",
              runningToolIds: [],
              speechState: "silent",
              overlayState: "capsule_visible",
              backgroundTasks: [],
              companionPhase: "listening",
            },
          },
        ],
      });
      await app.waitUntil(() => app.windowIds().includes("capsule"));
      expect(app.texts().some((t) => t.includes("Furifuri · Listening"))).toBe(
        true,
      );
    } finally {
      AgentBridge.resetTestRuntime();
    }
  });

  // ---------------------------------------------------------------------------
  // Voice E2E 7 (Real Native Full-Stack): PTT -> STT -> AgentRuntime -> Progressive TTS -> Capsule -> Follow-up
  // ---------------------------------------------------------------------------
  test(`[${platform}] Voice E2E 7 (Real Native): PTT -> STT -> AgentRuntime -> Progressive TTS -> UiPatch -> Capsule & Follow-up`, async () => {
    const dataDir = makeTempDataDir(`native-voice-loop-${platform}`);
    AgentBridge.configureTestMockRuntime(
      JSON.stringify({
        data_dir: dataDir,
        coalesce_window_ms: 16,
        steps: [
          {
            chunks: [
              {
                type: "text",
                text: "Sunny twenty-four degrees with a light breeze today.",
              },
            ],
            finish_reason: "STOP",
          },
        ],
      }),
    );

    try {
      const cfg = VoiceBridge.configureTestVoiceRuntime({
        sttPartials: ["Weather", "Weather today"],
        sttFinal: "What is the weather today?",
        autoFinishPlayback: false,
        inputTransport: "built_in",
        outputTransport: "built_in",
        mediaActivity: "inactive",
        ttsChunkDurationMs: 220,
      });
      expect(cfg.accepted).toBe(true);
      expect(VoiceBridge.getVoiceStatus().ready).toBe(true);

      // Zero `furifuri-native` mocks: exercises real Rust VoiceBridge + Ptt + AgentBridge + UiBridge.
      const app = await open("../../App.tsx", {
        platform,
        width: 1120,
        height: 760,
        host: {
          params: { capsuleAutoHideDelayMs: 60 },
        },
        modules: {
          "nsh/desktop": {
            "Tray.set": () => {},
            "GlobalShortcut.register": () => true,
            "GlobalShortcut.unregister": () => {},
          },
        },
      });

      await app.reopen();
      expect(app.windowIds()).toEqual(["main"]);

      // 1. Trigger real native PTT hold + synthetic speech frame -> live draft auto-opens Capsule without stealing focus.
      const down = Ptt.simulateKeyDown();
      expect(down.state).toBe("pressing");
      expect(VoiceBridge.simulateVoiceCaptureFrame(0.35, true, 120).accepted).toBe(
        true,
      );

      await app.waitUntil(
        () =>
          app.windowIds().includes("capsule") &&
          app.texts().some((t) => t.includes("Weather")),
      );
      expect(app.window("capsule").state()).toMatchObject({
        visible: true,
        focused: false,
      });
      expect(app.window("main").state()).toMatchObject({
        visible: true,
        focused: true,
      });
      expect(app.shows("id:capsule-caption-badge")).toBe(true);
      expect(app.texts().some((t) => t === "Live")).toBe(true);

      // Wait past the 250ms Hold threshold so keyUp ends Hold cleanly and commits STT final -> AgentRuntime -> TTS.
      await app.wait(270);
      const up = Ptt.simulateKeyUp();
      expect(up.state).toBe("idle");

      // 2. Real AgentRuntime reply + real Progressive TTS caption stream into Capsule via 30Hz UiPatchBatch.
      await app.waitUntil(
        () =>
          VoiceBridge.getVoiceStatus().ttsActive &&
          app.texts().some((t) =>
            t.includes("Sunny twenty-four degrees with a light breeze today."),
          ) &&
          app.texts().some((t) => t.includes("Furifuri · Speaking")),
      );
      expect(app.shows("id:capsule-tts-fallback-badge")).toBe(false);

      // 3. Complete native playback -> real Follow-up window opens and Capsule displays countdown + Cancel button.
      expect(VoiceBridge.finishTestVoicePlayback().accepted).toBe(true);
      await app.waitUntil(
        () =>
          VoiceBridge.getVoiceStatus().followUpActive &&
          app.shows("id:capsule-followup-bar") &&
          app.shows("id:capsule-cancel-followup"),
      );
      expect(app.texts().some((t) => /Follow-up · \d+s/.test(t))).toBe(true);

      // Cancel Follow-up from Capsule button -> real VoiceBridge.cancelFollowUp closes Follow-up & auto-hides Capsule.
      await app.press("id:capsule-cancel-followup");
      await app.waitUntil(
        () =>
          !VoiceBridge.getVoiceStatus().followUpActive &&
          !app.windowIds().includes("capsule"),
      );
    } finally {
      AgentBridge.resetTestRuntime();
    }
  });

  // ---------------------------------------------------------------------------
  // Voice E2E 8 (Real Native Full-Stack): Real speakBlock + cross-card switch [F-4] + Esc isolation
  // ---------------------------------------------------------------------------
  test(`[${platform}] Voice E2E 8 (Real Native): VoiceBridge.speakBlock, cross-card switch [F-4], and Esc stops speech without interrupting turns`, async () => {
    const dataDir = makeTempDataDir(`native-speak-block-${platform}`);
    AgentBridge.configureTestMockRuntime(
      JSON.stringify({
        data_dir: dataDir,
        coalesce_window_ms: 16,
        steps: [
          {
            chunks: [
              { type: "text", text: "First native assistant card body." },
            ],
            finish_reason: "STOP",
          },
          {
            chunks: [
              { type: "text", text: "Second native assistant card body." },
            ],
            finish_reason: "STOP",
          },
        ],
      }),
    );

    try {
      expect(
        VoiceBridge.configureTestVoiceRuntime({
          autoFinishPlayback: false,
          inputTransport: "built_in",
          outputTransport: "built_in",
          mediaActivity: "inactive",
          ttsChunkDurationMs: 240,
        }).accepted,
      ).toBe(true);

      const app = await open("../../App.tsx", {
        platform,
        width: 1120,
        height: 760,
        host: {
          params: { capsuleAutoHideDelayMs: 60 },
        },
        modules: {
          "nsh/desktop": {
            "Tray.set": () => {},
            "GlobalShortcut.register": () => true,
            "GlobalShortcut.unregister": () => {},
          },
        },
      });

      await app.reopen();

      // Generate two finalized assistant cards in the real SQLite-backed conversation.
      await app.type("id:main-composer-input", "Card one");
      await app.press("id:main-send-button");
      await app.waitUntil(() =>
        app.texts().some((t) => t.includes("First native assistant card body.")),
      );

      await app.type("id:main-composer-input", "Card two");
      await app.press("id:main-send-button");
      await app.waitUntil(() =>
        app.texts().some((t) =>
          t.includes("Second native assistant card body."),
        ),
      );

      const blocks = UiBridge.getSnapshot().blocks;
      const blockA = blocks.find(
        (b) =>
          b.completed &&
          (b.role ?? "assistant") === "assistant" &&
          b.content.includes("First native assistant card body."),
      );
      const blockB = blocks.find(
        (b) =>
          b.completed &&
          (b.role ?? "assistant") === "assistant" &&
          b.content.includes("Second native assistant card body."),
      );
      expect(blockA).toBeDefined();
      expect(blockB).toBeDefined();

      // 1. Click Speak on Block A -> real VoiceBridge.speakBlock starts playback & projects caption.
      await app.press(`id:block-speak-button-${blockA!.blockId}`);
      await app.waitUntil(
        () =>
          VoiceBridge.getVoiceStatus().ttsActive &&
          UiBridge.getSnapshot().speechCaption?.turnId === blockA!.blockId &&
          app.texts().some((t) => t === "Stop"),
      );

      // 2. [F-4] Cross-card switch: click Speak on Block B directly while Block A is speaking.
      await app.press(`id:block-speak-button-${blockB!.blockId}`);
      await app.waitUntil(
        () =>
          VoiceBridge.getVoiceStatus().ttsActive &&
          UiBridge.getSnapshot().speechCaption?.turnId === blockB!.blockId &&
          app.texts().some((t) => t === "Stop"),
      );

      // 3. Press Esc -> real VoiceBridge.stopSpeech stops playback cleanly with zero turn interruption & zero Follow-up.
      await app.keyboard.press("escape");
      await app.waitUntil(
        () =>
          !VoiceBridge.getVoiceStatus().ttsActive &&
          UiBridge.getSnapshot().speechCaption == null &&
          !app.texts().some((t) => t === "Stop"),
      );
      expect(UiBridge.getSnapshot().activeTurnId).toBeNull();
      expect(UiBridge.getSnapshot().axes?.runState).toBe("idle");
      expect(VoiceBridge.getVoiceStatus().followUpActive).toBe(false);
    } finally {
      AgentBridge.resetTestRuntime();
    }
  });

  // ---------------------------------------------------------------------------
  // Voice E2E 9 (Real Native Full-Stack): SettingsPanel voice persistence synced live into VoiceBridge
  // ---------------------------------------------------------------------------
  test(`[${platform}] Voice E2E 9 (Real Native): SettingsPanel voice config persists in AgentBridge and syncs live into VoiceBridge.getVoiceStatus`, async () => {
    const dataDir = makeTempDataDir(`native-voice-settings-${platform}`);
    AgentBridge.configureTestMockRuntime(
      JSON.stringify({ data_dir: dataDir, steps: [] }),
    );

    try {
      expect(
        VoiceBridge.configureTestVoiceRuntime({
          inputTransport: "bluetooth",
          outputTransport: "bluetooth",
          mediaActivity: "inactive",
          autoFinishPlayback: true,
        }).accepted,
      ).toBe(true);

      const app = await open("../../App.tsx", {
        platform,
        width: 1120,
        height: 920,
        modules: {
          "nsh/desktop": {
            "Tray.set": () => {},
            "GlobalShortcut.register": () => true,
            "GlobalShortcut.unregister": () => {},
          },
        },
      });

      await app.reopen();
      await app.press("id:main-toggle-settings");
      await app.waitFor("id:settings-voice-section");
      await app.waitFor("id:settings-voice-diagnostics-section");

      // Real mock Bluetooth transport from M2-PR5b native runtime renders in SettingsPanel.
      await app.waitUntil(() =>
        app.texts().some((t) => t.includes("In: Bluetooth")),
      );
      expect(app.texts().some((t) => t.includes("TTS: gemini"))).toBe(true);

      // Update ttsBackend, followUpEnabled, and disableFollowUpOnBluetooth via UI and save.
      await app.press("id:settings-voice-tts-backend-os_native");
      await app.press("id:settings-voice-followup-toggle");
      await app.press("id:settings-voice-disable-bt-followup-toggle");
      await app.press("id:settings-save-button");
      await app.waitUntil(() =>
        app.texts().some((t) => t.includes("Settings saved.")),
      );

      // Both AgentBridge.getSettings() and live VoiceBridge.getVoiceStatus() reflect the saved settings.
      const saved = AgentBridge.getSettings();
      expect(saved.voice).toMatchObject({
        ttsBackend: "os_native",
        followUpEnabled: false,
        disableFollowUpOnBluetooth: false,
      });
      await app.waitUntil(
        () => VoiceBridge.getVoiceStatus().ttsBackend === "os_native",
      );

      await app.press("id:settings-voice-diagnostics-refresh");
      await app.waitUntil(() =>
        app.texts().some((t) => t.includes("TTS: os_native")),
      );
    } finally {
      AgentBridge.resetTestRuntime();
    }
  });
}

test("feature-detection helper confirms M2-PR5b native test voice runtime hook is linked", () => {
  expect(hasNativeTestVoiceRuntimeHook()).toBe(true);
});

test("hydrateFromNative syncs persisted pttBinding and saveSettings hot-reloads Ptt runtime & pttDiagnostics without installing OS hooks", async () => {
  const dataDir = makeTempDataDir("ptt-binding-hotreload");
  AgentBridge.configureTestMockRuntime(
    JSON.stringify({ data_dir: dataDir, steps: [] }),
  );
  try {
    // Persist non-default binding directly in native storage, then hydrateFromNative() must sync Ptt runtime.
    const initial = AgentBridge.getSettings();
    expect(initial.provider.primaryModel).toBe("gemini-3.8-flash");
    expect(initial.provider.liteModel).toBe("gemini-3.5-flash-lite");

    AgentBridge.saveSettings({
      ...initial,
      pttBinding: {
        kind: "single_modifier",
        modifier: "right_control",
        modifiers: [],
        key: null,
      },
    });

    await hydrateFromNative();
    expect(Ptt.getStatus().running).toBe(false);
    expect(Ptt.getStatus().bindingKind).toBe("single_modifier");
    expect(Ptt.getStatus().bindingLabel).toMatch(/Control|Ctrl/i);
    expect(pttDiagnostics()?.bindingLabel).toBe(Ptt.getStatus().bindingLabel);

    // Hot-reload via saveSettings() to combo binding -> Ptt.getStatus() and pttDiagnostics update immediately.
    await saveSettings({
      ...appSettings(),
      pttBinding: {
        kind: "combo",
        modifier: null,
        modifiers: ["ctrl", "shift"],
        key: "Space",
      },
    });
    expect(Ptt.getStatus().running).toBe(false);
    expect(Ptt.getStatus().bindingKind).toBe("combo");
    expect(Ptt.getStatus().bindingLabel).toContain("Space");
    expect(pttDiagnostics()?.bindingKind).toBe("combo");
    expect(pttDiagnostics()?.bindingLabel).toBe(Ptt.getStatus().bindingLabel);

    // Hot-reload back to right_alt_option -> reflected immediately without restart.
    await saveSettings({
      ...appSettings(),
      pttBinding: {
        kind: "single_modifier",
        modifier: "right_alt_option",
        modifiers: [],
        key: null,
      },
    });
    expect(Ptt.getStatus().running).toBe(false);
    expect(Ptt.getStatus().bindingKind).toBe("single_modifier");
    expect(Ptt.getStatus().bindingLabel).toMatch(/Option|Alt/i);
    expect(pttDiagnostics()?.bindingLabel).toBe(Ptt.getStatus().bindingLabel);
  } finally {
    AgentBridge.resetTestRuntime();
  }
});

test("[macos] Capsule renders minimal OS Fallback micro-badge only when configured gemini TTS falls back to os_native", async () => {
  const dataDir = makeTempDataDir("capsule-os-fallback");
  AgentBridge.configureTestMockRuntime(
    JSON.stringify({
      data_dir: dataDir,
      coalesce_window_ms: 16,
      steps: [
        {
          chunks: [{ type: "text", text: "Primary TTS failed so OS fallback speaks cleanly." }],
          finish_reason: "STOP",
        },
      ],
    }),
  );

  try {
    expect(
      VoiceBridge.configureTestVoiceRuntime({
        sttFinal: "Speak with fallback",
        primaryTtsError: "retryable",
        autoFinishPlayback: false,
        inputTransport: "built_in",
        outputTransport: "built_in",
        mediaActivity: "inactive",
        ttsChunkDurationMs: 240,
      }).accepted,
    ).toBe(true);

    const app = await open("../../App.tsx", {
      platform: "macos",
      width: 1120,
      height: 760,
      host: { params: { capsuleAutoHideDelayMs: 60 } },
      modules: {
        "nsh/desktop": {
          "Tray.set": () => {},
          "GlobalShortcut.register": () => true,
          "GlobalShortcut.unregister": () => {},
        },
      },
    });

    await app.reopen();

    // Trigger real PTT hold -> STT final -> primary Gemini TTS retryable failure -> automatic OS Native fallback.
    Ptt.simulateKeyDown();
    VoiceBridge.simulateVoiceCaptureFrame(0.35, true, 120);
    await app.wait(270);
    Ptt.simulateKeyUp();

    await app.waitUntil(
      () =>
        VoiceBridge.getVoiceStatus().ttsBackend === "os_native" &&
        app.windowIds().includes("capsule") &&
        app.shows("id:capsule-tts-fallback-badge"),
    );
    expect(app.texts().some((t) => t === "OS Fallback")).toBe(true);

    expect(VoiceBridge.finishTestVoicePlayback().accepted).toBe(true);
    await app.waitUntil(() => !VoiceBridge.getVoiceStatus().ttsActive);
  } finally {
    AgentBridge.resetTestRuntime();
  }
});

for (const platform of ["macos", "windows"] as const) {
  test(`[${platform}] [R1] SettingsPanel rejects invalid PTT combo key without saving, normalizes blank combo key to Space, and renders non-conflict ptt.lastError`, async () => {
    const dataDir = makeTempDataDir(`ptt-r1-ui-${platform}`);
    AgentBridge.configureTestMockRuntime(
      JSON.stringify({ data_dir: dataDir, steps: [] }),
    );
    const nonConflictErr = "Corrupted persisted PTT binding fell back to Right Option";
    try {
      const app = await open("../../App.tsx", {
        platform,
        width: 1120,
        height: 920,
        modules: {
          "nsh/desktop": {
            "Tray.set": () => {},
            "GlobalShortcut.register": () => true,
            "GlobalShortcut.unregister": () => {},
          },
          "furifuri-native": {
            "Ptt.getStatus": () => ({
              ...makeMockPttDiagnostics(platform),
              conflictError: null,
              lastError: nonConflictErr,
            }),
          },
        },
      });

      await app.reopen();
      await app.press("id:main-toggle-settings");
      await app.waitFor("id:settings-ptt-diagnostics");

      // Non-conflict lastError renders clearly on both macOS and Windows.
      await app.waitUntil(() => app.shows("id:settings-ptt-diag-error"));
      expect(app.texts().some((t) => t.includes(nonConflictErr))).toBe(true);

      // Invalid combo key ("Enter") is rejected by SettingsPanel before touching persisted settings.
      await app.press("id:settings-ptt-mode-combo");
      await app.waitFor("id:settings-ptt-combo-key-input");
      await app.clear("id:settings-ptt-combo-key-input");
      await app.type("id:settings-ptt-combo-key-input", "Enter");
      await app.press("id:settings-save-button");
      await app.waitUntil(() =>
        app.texts().some((t) => t.includes("Invalid PTT binding:")),
      );
      expect(AgentBridge.getSettings().pttBinding.kind).toBe("single_modifier");

      // Whitespace-only combo key ("   ") normalizes cleanly to "Space" and saves.
      await app.clear("id:settings-ptt-combo-key-input");
      await app.type("id:settings-ptt-combo-key-input", "   ");
      await app.press("id:settings-save-button");
      await app.waitUntil(() =>
        app.texts().some((t) => t.includes("Settings saved.")),
      );
      expect(AgentBridge.getSettings().pttBinding).toMatchObject({
        kind: "combo",
        modifiers: ["ctrl", "shift"],
        key: "Space",
      });
    } finally {
      AgentBridge.resetTestRuntime();
    }
  });
}

test("[R2] saveSettings retries Ptt.configureAndStartDesktop with identical pttBinding when pttDiagnostics has conflictError or lastError and clears error on recovery", async () => {
  const dataDir = makeTempDataDir("ptt-r2-retry-self-heal");
  AgentBridge.configureTestMockRuntime(
    JSON.stringify({ data_dir: dataDir, steps: [] }),
  );
  try {
    await hydrateFromNative();
    const sameBinding = appSettings().pttBinding;

    // Case 1: Existing conflictError -> saving with identical pttBinding must retry and clear conflictError.
    pttDiagnostics.set({
      ...Ptt.getStatus(),
      running: false,
      conflictError: "Hotkey Ctrl+Shift+Space already registered by another app",
      lastError: "Hotkey Ctrl+Shift+Space already registered by another app",
    });
    expect(pttDiagnostics()?.conflictError).not.toBeNull();

    await saveSettings({
      ...appSettings(),
      pttBinding: {
        ...sameBinding,
        modifiers: [...sameBinding.modifiers],
      },
    });
    expect(pttDiagnostics()?.conflictError).toBeNull();
    expect(pttDiagnostics()?.lastError).toBeNull();

    // Case 2: Existing non-conflict lastError -> saving with identical pttBinding must retry and clear lastError.
    pttDiagnostics.set({
      ...Ptt.getStatus(),
      running: true,
      conflictError: null,
      lastError: "Input Monitoring permission was previously missing",
    });
    expect(pttDiagnostics()?.lastError).not.toBeNull();

    await saveSettings({
      ...appSettings(),
      pttBinding: {
        ...sameBinding,
        modifiers: [...sameBinding.modifiers],
      },
    });
    expect(pttDiagnostics()?.lastError).toBeNull();
  } finally {
    AgentBridge.resetTestRuntime();
  }
});
