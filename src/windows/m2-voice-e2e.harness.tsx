import { cleanup, effect, host, mount, signal, untracked } from "nsh";
import { Application, Tray, Window } from "nsh/desktop";
import {
  AgentBridge,
  UiBridge,
  type AudioMeterSnapshot,
  type JsStreamEvent,
} from "furifuri-native";
import { deriveCompanionPhaseFromAxes } from "../components/CapsuleView";
import {
  buildTrayMenu,
  formatTrayVoiceStatus,
  isMainWindowVisible,
  toggleMainWindow,
} from "../tray-state";
import { CapsuleWindow } from "./Capsule";
import { MainWindow } from "./Main";
import { QuickAskWindow } from "./QuickAsk";
import {
  appSettings,
  drainCoalescedPatches,
  hydrateFromNative,
  isCapsuleVisible,
  isSpeechActiveInProjection,
  openQuickAsk,
  sessionProjection,
  setCapsuleAutoHideDelayMs,
  setOutputSafetyMode,
  speakingBlockId,
  stopSpeechOnly,
  subscribeToAgentPatches,
  toggleCapsule,
} from "./window-store";

interface MeterTelemetry {
  subscribeCount: number;
  stopCount: number;
  activeCount: number;
  deliveredCount: number;
}

/**
 * Headless E2E harness mounting the exact production `MainWindow`, `CapsuleWindow`,
 * `QuickAskWindow`, and `Tray` with in-VM `host.on` command channels so tests can:
 * - Drive deterministic 25Hz `AudioMeterSnapshot` frames and assert exact `Stop` cleanup (M1 F-09)
 * - Ingest real Rust `UiBridge.ingestEvent` + `drainCoalescedPatches` voice batches
 * - Verify live `Tray.set` voice status updates and invoke Tray menu actions cleanly.
 */
function VoiceE2EHarness() {
  const params = (host.params ?? {}) as Record<string, unknown>;
  if (typeof params.capsuleAutoHideDelayMs === "number") {
    setCapsuleAutoHideDelayMs(params.capsuleAutoHideDelayMs);
  }

  const mainOpen = signal(false);
  const meterTelemetry: MeterTelemetry = {
    subscribeCount: 0,
    stopCount: 0,
    activeCount: 0,
    deliveredCount: 0,
  };
  const activeMeterListeners = new Set<(snap: AudioMeterSnapshot) => void>();
  let lastTrayStopSpeech: (() => void) | null = null;

  const reportTelemetry = (kind: string, payload: unknown) => {
    try {
      // Forward JSON telemetry to the test runner's `UiBridge.isCurrentProcessToken` spy
      // without requiring `capabilities.host` or adding extra windows to `app.windowIds()`.
      UiBridge.isCurrentProcessToken(`__voice_e2e__:${kind}:${JSON.stringify(payload)}`);
    } catch {
      // Ignore if not mocked.
    }
  };

  const publishMeterTelemetry = () => {
    reportTelemetry("meter-stats", meterTelemetry);
  };

  const trackedSubscribeMeters = (
    listener: (snapshot: AudioMeterSnapshot) => void,
  ): (() => void) => {
    meterTelemetry.subscribeCount += 1;
    meterTelemetry.activeCount += 1;
    let active = true;
    const wrapped = (snap: AudioMeterSnapshot) => {
      if (!active) return;
      meterTelemetry.deliveredCount += 1;
      listener(snap);
      publishMeterTelemetry();
    };
    activeMeterListeners.add(wrapped);
    publishMeterTelemetry();

    return () => {
      if (!active) return;
      active = false;
      activeMeterListeners.delete(wrapped);
      meterTelemetry.stopCount += 1;
      meterTelemetry.activeCount = Math.max(0, meterTelemetry.activeCount - 1);
      publishMeterTelemetry();
    };
  };

  const isMainMinimized = () => Boolean(Window.get("main")?.state()?.minimized);
  const isMainVisible = () => isMainWindowVisible(mainOpen(), isMainMinimized());
  const openMain = () => {
    mainOpen.set(true);
    Window.get("main")?.focus();
    void hydrateFromNative();
  };
  const hideMain = () => {
    if (untracked(mainOpen)) {
      mainOpen.set(false);
    }
  };
  const toggleMain = () =>
    toggleMainWindow({
      isOpen: mainOpen,
      isMinimized: isMainMinimized,
      openMain,
      hideMain,
    });
  const quitApp = () => {
    AgentBridge.shutdown();
    Application.quit();
  };

  const offReopen = Application.on("reopen", openMain);
  const offQuit = Application.on("quit", () => {
    AgentBridge.shutdown();
  });
  const stopPatches = subscribeToAgentPatches();

  const offPushMeter = host.on("push-meter", (data) => {
    const snap = data as unknown as AudioMeterSnapshot;
    for (const listener of Array.from(activeMeterListeners)) {
      listener(snap);
    }
    publishMeterTelemetry();
  });

  const offIngestVoiceEvents = host.on("ingest-voice-events", (data) => {
    const payload = data as unknown as {
      events: JsStreamEvent[];
      nowMs?: number;
    };
    const baseMs = payload.nowMs ?? Date.now();
    for (let i = 0; i < payload.events.length; i += 1) {
      UiBridge.ingestEvent(payload.events[i], baseMs + i);
    }
    void drainCoalescedPatches(true, baseMs + payload.events.length + 40);
  });

  const offInvokeTrayStop = host.on("invoke-tray-stop-speech", () => {
    lastTrayStopSpeech?.();
  });

  void hydrateFromNative();

  let lastTraySignature: string | null = null;

  effect(() => {
    const visible = isMainVisible();
    const safetyMode = appSettings().outputSafetyMode;
    const capVisible = isCapsuleVisible();
    const proj = sessionProjection();
    const blockSpeaking = speakingBlockId() !== null;
    const derivedPhase = blockSpeaking
      ? "speaking"
      : deriveCompanionPhaseFromAxes(proj.axes);
    const speechActive = blockSpeaking || isSpeechActiveInProjection(proj);
    const voiceSummary = formatTrayVoiceStatus(derivedPhase);

    const signature = `${visible ? 1 : 0}|${safetyMode}|${capVisible ? 1 : 0}|${voiceSummary.label}|${speechActive ? 1 : 0}`;
    if (signature === lastTraySignature) return;
    lastTraySignature = signature;

    const menu = buildTrayMenu({
      mainVisible: visible,
      outputSafetyMode: safetyMode,
      capsuleVisible: capVisible,
      voicePhase: derivedPhase,
      speechActive,
      onToggleMain: toggleMain,
      onOpenQuickAsk: () => {
        void openQuickAsk();
      },
      onToggleCapsule: toggleCapsule,
      onStopSpeech: () => {
        void stopSpeechOnly();
      },
      onSelectOutputSafetyMode: (mode) => {
        void setOutputSafetyMode(mode);
      },
      onQuit: quitApp,
    });

    const stopItem = menu.find(
      (item): item is Exclude<typeof item, { type: "separator" }> =>
        !("type" in item) && item.label === "Stop Speech",
    );
    lastTrayStopSpeech = stopItem?.onSelect ?? null;

    Tray.set({
      tooltip: voiceSummary.tooltip,
      title: [{ text: voiceSummary.title }],
      menu,
      onClick: toggleMain,
    });
  });

  cleanup(() => {
    offInvokeTrayStop();
    offIngestVoiceEvents();
    offPushMeter();
    stopPatches();
    offQuit();
    offReopen();
    Tray.set(null);
  });

  return (
    <>
      <MainWindow open={mainOpen} onRequestHide={hideMain} onQuit={quitApp} />
      <CapsuleWindow
        onOpenMain={openMain}
        subscribeMeters={trackedSubscribeMeters}
      />
      <QuickAskWindow onOpenMain={openMain} />
    </>
  );
}

mount(VoiceE2EHarness);
