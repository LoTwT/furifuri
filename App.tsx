import { cleanup, effect, mount, signal, untracked } from "nsh";
import { Application, Tray, Window } from "nsh/desktop";
import { AgentBridge } from "furifuri-native";
import { deriveCompanionPhaseFromAxes } from "./src/components/CapsuleView";
import {
  buildTrayMenu,
  formatTrayVoiceStatus,
  isMainWindowVisible,
  toggleMainWindow,
} from "./src/tray-state";
import { CapsuleWindow } from "./src/windows/Capsule";
import { MainWindow } from "./src/windows/Main";
import { OverlayWindow } from "./src/windows/Overlay";
import { QuickAskWindow } from "./src/windows/QuickAsk";
import {
  appSettings,
  clearScreenCapturePrivacyNotice,
  hydrateFromNative,
  isCapsuleVisible,
  isSpeechActiveInProjection,
  openQuickAsk,
  overlayHighlight,
  sessionProjection,
  setOutputSafetyMode,
  speakingBlockId,
  stopSpeechOnly,
  subscribeToAgentPatches,
  subscribeToOverlayHighlight,
  toggleCapsule,
} from "./src/windows/window-store";

function App() {
  const mainOpen = signal(false);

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
    clearScreenCapturePrivacyNotice();
    overlayHighlight.set(null);
    AgentBridge.shutdown();
    Application.quit();
  };

  const offReopen = Application.on("reopen", openMain);
  const offQuit = Application.on("quit", () => {
    clearScreenCapturePrivacyNotice();
    overlayHighlight.set(null);
    AgentBridge.shutdown();
  });
  const stopPatches = subscribeToAgentPatches();
  const stopOverlay = subscribeToOverlayHighlight();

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

    // Deduplicate by scalar signature so 30Hz pure text block_delta patches never
    // rebuild the native system tray when tray state is unchanged.
    const signature = `${visible ? 1 : 0}|${safetyMode}|${capVisible ? 1 : 0}|${voiceSummary.label}|${speechActive ? 1 : 0}`;
    if (signature === lastTraySignature) return;
    lastTraySignature = signature;

    Tray.set({
      tooltip: voiceSummary.tooltip,
      title: [{ text: voiceSummary.title }],
      menu: buildTrayMenu({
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
      }),
      onClick: toggleMain,
    });
  });

  cleanup(() => {
    clearScreenCapturePrivacyNotice();
    overlayHighlight.set(null);
    stopOverlay();
    stopPatches();
    offQuit();
    offReopen();
    Tray.set(null);
  });

  return (
    <>
      <MainWindow open={mainOpen} onRequestHide={hideMain} onQuit={quitApp} />
      <CapsuleWindow onOpenMain={openMain} />
      <QuickAskWindow onOpenMain={openMain} />
      <OverlayWindow />
    </>
  );
}

mount(App);
