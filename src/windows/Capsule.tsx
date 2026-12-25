import {
  cleanup,
  createAnimatedValue,
  effect,
  host,
  linkedSignal,
  platform,
  Text,
  untracked,
  View,
} from "nsh";
import { displays, Window } from "nsh/desktop";
import { Audio, type AudioMeterSnapshot } from "furifuri-native";
import { CapsuleView, isTtsFallbackActive } from "../components/CapsuleView";
import { formatAudioTransportLabel } from "../components/SettingsPanel";
import {
  CAPSULE_WINDOW_SIZE,
  appSettings,
  cancelFollowUpWindow,
  capsuleApprovalGuardMs,
  capsuleAutoHideDelayMs,
  capsuleAutoShown,
  capsuleAutoSuppressed,
  capsuleExpanded,
  capsuleOpen,
  capsuleStatus,
  capsuleSubtitle,
  clearScreenCapturePrivacyNotice,
  closeCapsule,
  computeCapsulePlacement,
  currentPlatformLabel,
  deriveAutoCapsuleStatus,
  deriveCapsuleSubtitle,
  findPendingCapsuleApproval,
  getActiveBackgroundTasksForConversation,
  getPendingApprovalId,
  interruptActiveTurn,
  isActiveTurnRunning,
  isCapsuleVisible,
  isVoiceAndRunIdle,
  openCapsule,
  resolveApproval,
  resolvePrimaryDisplay,
  screenCaptureNotice,
  sessionProjection,
  shouldAutoShowCapsule,
  speakingBlockId,
  stopSpeechOnly,
  toggleCapsuleExpanded,
  voiceStatus,
} from "./window-store";

export interface CapsuleWindowProps {
  onOpenMain?: () => void;
  /** Optional meter subscription override for deterministic headless tests (defaults to `Audio.subscribeMeters`). */
  subscribeMeters?: (
    listener: (snapshot: AudioMeterSnapshot) => void,
  ) => (() => void) | PromiseLike<() => void>;
}

const ZERO_AUDIO_METER: AudioMeterSnapshot = {
  inRms: 0,
  outRms: 0,
  vadActive: false,
  capturing: false,
  playing: false,
};

/**
 * L1 Capsule non-activating floating panel.
 *
 * - Fixed transparent outer window (`CAPSULE_WINDOW_SIZE`) with `pointerEvents="box-none"`
 *   so morphing between compact pill and expanded subtitle card never resizes the OS frame.
 * - Default placement: macOS top-center (Dynamic Island slot) / Windows bottom-right above tray.
 * - `activate={false}` & `focusable={false}` ensure showing and clicking never steal focus.
 * - Closes M1 `F-09`: subscribes to 25Hz `Audio.subscribeMeters` ONLY while `isCapsuleVisible()`
 *   is true and immediately calls the `Stop` handle + resets meters to zero on hide or unmount.
 * - Automatically surfaces on active voice input/playback/caption and auto-hides after
 *   `capsuleAutoHideDelayMs` once voice + run axes return to idle (unless pinned expanded).
 */
export function CapsuleWindow(props: CapsuleWindowProps) {
  const morphProgress = createAnimatedValue(0);
  const audioMeter = linkedSignal<AudioMeterSnapshot>(() => {
    isCapsuleVisible();
    return { ...ZERO_AUDIO_METER };
  });
  const followUpRemainingMs = linkedSignal<number | null>(() => {
    const visible = isCapsuleVisible();
    const axes = sessionProjection().axes;
    const isFollowUp = (axes?.inputState ?? "off").toLowerCase() === "follow_up";
    const expiresAt = axes?.followUpExpiresAtMs ?? null;
    if (!visible || !isFollowUp || expiresAt == null) {
      return null;
    }
    return Math.max(0, expiresAt - Date.now());
  });

  let autoHideTimer: ReturnType<typeof setTimeout> | null = null;

  const clearAutoHideTimer = () => {
    if (autoHideTimer !== null) {
      clearTimeout(autoHideTimer);
      autoHideTimer = null;
    }
  };

  cleanup(() => {
    clearAutoHideTimer();
    clearScreenCapturePrivacyNotice();
  });

  const placementOrigin = () => {
    const primary = resolvePrimaryDisplay(displays());
    if (!primary) {
      return computeCapsulePlacement({
        os: platform.os,
        visibleBounds: {
          origin: { x: 0, y: 0 },
          size: { width: 1440, height: 900 },
        },
      });
    }
    return computeCapsulePlacement({
      os: platform.os,
      visibleBounds: primary.visibleBounds,
      cutouts: primary.cutouts,
    });
  };

  // M1 F-09: strictly on-demand 25Hz Audio.subscribeMeters bound to Capsule visibility.
  effect(() => {
    if (!isCapsuleVisible()) {
      return;
    }

    let active = true;
    let stopMeters: (() => void) | null = null;
    const invokeStop = (fn: () => void) => {
      try {
        fn();
      } catch {
        // Ignore teardown errors during shutdown.
      }
    };

    try {
      const subscriber = props.subscribeMeters ?? Audio.subscribeMeters;
      const sub = subscriber((snapshot) => {
        if (!active) return;
        audioMeter.set(snapshot);
      }) as (() => void) | PromiseLike<() => void>;

      if (typeof sub === "function") {
        stopMeters = sub;
      } else if (
        sub !== null &&
        typeof sub === "object" &&
        typeof (sub as PromiseLike<() => void>).then === "function"
      ) {
        void Promise.resolve(sub).then((fn) => {
          if (typeof fn !== "function") return;
          if (!active) {
            invokeStop(fn);
          } else {
            stopMeters = fn;
          }
        });
      }
    } catch {
      // Ignore when native Audio bridge is stubbed or unavailable.
    }

    return () => {
      active = false;
      if (stopMeters) {
        const fn = stopMeters;
        stopMeters = null;
        invokeStop(fn);
      }
    };
  });

  const effectiveAutoHideDelayMs = () => {
    const paramDelay = (host.params as Record<string, unknown> | undefined)
      ?.capsuleAutoHideDelayMs;
    if (
      typeof paramDelay === "number" &&
      Number.isFinite(paramDelay) &&
      paramDelay >= 0
    ) {
      return Math.round(paramDelay);
    }
    return capsuleAutoHideDelayMs();
  };

  const effectiveApprovalGuardMs = () => {
    const paramGuard = (host.params as Record<string, unknown> | undefined)
      ?.capsuleApprovalGuardMs;
    if (
      typeof paramGuard === "number" &&
      Number.isFinite(paramGuard) &&
      paramGuard >= 0
    ) {
      return Math.round(paramGuard);
    }
    return capsuleApprovalGuardMs();
  };

  let lastEffectApprovalId: string | null = null;
  let lastEffectCaptureToken: number | null = null;

  // Smart non-focus-stealing auto-show on voice/approval/screen-capture activity & configurable auto-hide on idle.
  effect(() => {
    const proj = sessionProjection();
    const blockSpeaking = speakingBlockId();
    const captureNotice = screenCaptureNotice();
    const expanded = capsuleExpanded();
    const delayMs = effectiveAutoHideDelayMs();
    const showL0Badge = appSettings().showL0Badge;
    const isOpen = capsuleOpen();
    const wasAutoShown = capsuleAutoShown();
    const suppressed = capsuleAutoSuppressed();
    const pendingApprovalId = getPendingApprovalId(proj);
    const newApprovalArrived =
      pendingApprovalId !== null && pendingApprovalId !== lastEffectApprovalId;
    lastEffectApprovalId = pendingApprovalId;
    const captureToken = captureNotice?.token ?? null;
    const newCaptureArrived =
      captureToken !== null && captureToken !== lastEffectCaptureToken;
    lastEffectCaptureToken = captureToken;

    if (shouldAutoShowCapsule(proj) || blockSpeaking !== null || captureNotice !== null) {
      clearAutoHideTimer();
      if (!isOpen && (!suppressed || newApprovalArrived || newCaptureArrived)) {
        queueMicrotask(() => {
          const latest = untracked(sessionProjection);
          const latestCapture = untracked(screenCaptureNotice);
          if ((newApprovalArrived || newCaptureArrived) && untracked(capsuleAutoSuppressed)) {
            capsuleAutoSuppressed.set(false);
          }
          if (
            (shouldAutoShowCapsule(latest) ||
              untracked(speakingBlockId) !== null ||
              latestCapture !== null) &&
            !untracked(capsuleAutoSuppressed) &&
            !untracked(capsuleOpen)
          ) {
            openCapsule(undefined, deriveAutoCapsuleStatus(latest), { auto: true });
          }
        });
      }
      return;
    }

    if (suppressed) {
      queueMicrotask(() => {
        if (
          !shouldAutoShowCapsule(untracked(sessionProjection)) &&
          untracked(speakingBlockId) === null &&
          untracked(screenCaptureNotice) === null &&
          untracked(capsuleAutoSuppressed)
        ) {
          capsuleAutoSuppressed.set(false);
        }
      });
    }

    if (isVoiceAndRunIdle(proj)) {
      if (isOpen && wasAutoShown && !expanded && !showL0Badge) {
        clearAutoHideTimer();
        autoHideTimer = setTimeout(() => {
          autoHideTimer = null;
          if (
            isVoiceAndRunIdle(untracked(sessionProjection)) &&
            untracked(capsuleAutoShown) &&
            !untracked(capsuleExpanded)
          ) {
            closeCapsule();
          }
        }, delayMs);
      } else {
        clearAutoHideTimer();
      }
    } else {
      clearAutoHideTimer();
    }

    return () => {
      clearAutoHideTimer();
    };
  });

  // Follow-up countdown display timer (active only while visible in follow_up state).
  effect(() => {
    const visible = isCapsuleVisible();
    const axes = sessionProjection().axes;
    const isFollowUp = (axes?.inputState ?? "off").toLowerCase() === "follow_up";
    const expiresAt = axes?.followUpExpiresAtMs ?? null;

    if (!visible || !isFollowUp || expiresAt == null) {
      return;
    }

    if (expiresAt <= Date.now()) return;

    const timer = setInterval(() => {
      const rem = Math.max(0, expiresAt - Date.now());
      followUpRemainingMs.set(rem);
      if (rem <= 0) {
        clearInterval(timer);
      }
    }, 200);

    return () => {
      clearInterval(timer);
    };
  });

  effect(() => {
    const open = isCapsuleVisible();
    const origin = placementOrigin();
    if (!open) return;
    Window.get("capsule")?.setBounds({ origin });
  });

  effect(() => {
    const expanded = capsuleExpanded();
    void morphProgress.timing(expanded ? 1 : 0, { duration: 180 });
  });

  const containerAlignmentClass = () =>
    platform.os === "windows" ? "justify-end items-end" : "justify-start items-center";

  const pillScale = morphProgress.interpolate({
    inputRange: [0, 1],
    outputRange: [0.98, 1],
    extrapolate: "clamp",
  });

  const draftText = () => {
    const draft = sessionProjection().draft;
    if (!draft) return null;
    const combined = `${draft.stableText}${draft.provisionalText}`.trim();
    return combined.length > 0 ? combined : null;
  };

  const handleCapsuleInterrupt = () => {
    const proj = sessionProjection();
    const turnActive = isActiveTurnRunning(proj);
    void stopSpeechOnly().then(() => {
      if (turnActive) {
        void interruptActiveTurn("user_barge_in");
      }
    });
  };

  return (
    <Window
      id="capsule"
      kind="panel"
      title="Furifuri Capsule"
      open={isCapsuleVisible()}
      activate={false}
      focusable={false}
      workspaces="all"
      backdrop="hud"
      frame="none"
      transparent={true}
      shadow={false}
      level="floating"
      resizable={false}
      minimizable={false}
      maximizable={false}
      pointerEvents="box-none"
      defaultSize={CAPSULE_WINDOW_SIZE}
      defaultPosition={placementOrigin()}
      onOpenChange={({ open }) => {
        if (!open && untracked(isCapsuleVisible)) closeCapsule();
      }}
    >
      <View
        testID="capsule-window-root"
        style={{ pointerEvents: "box-none" }}
        class={`flex-1 p-2 ${containerAlignmentClass()}`}
      >
        <View
          testID="capsule-surface"
          style={{ pointerEvents: "auto", transform: [{ scale: pillScale }] }}
          class="gap-1"
        >
          <CapsuleView
            testID="capsule-view"
            axes={() => sessionProjection().axes ?? null}
            companionPhase={() => {
              const axes = sessionProjection().axes;
              const blockSpeaking = speakingBlockId() !== null;
              if (!axes) {
                return blockSpeaking ? "speaking" : capsuleStatus();
              }
              if (
                blockSpeaking &&
                (axes.inputState || "off").toLowerCase() === "off" &&
                (axes.runState || "idle").toLowerCase() === "idle"
              ) {
                return "speaking";
              }
              return undefined;
            }}
            subtitle={() =>
              deriveCapsuleSubtitle(sessionProjection(), capsuleSubtitle())
            }
            draftText={draftText}
            speechCaption={() => sessionProjection().speechCaption ?? null}
            ttsFallbackActive={() =>
              isTtsFallbackActive(
                appSettings().voice?.ttsBackend,
                voiceStatus().ttsBackend,
              )
            }
            voiceTransportMode={() =>
              appSettings().voice?.voiceTransportMode ?? "cascade"
            }
            liveSessionState={() =>
              sessionProjection().liveSessionState ??
              voiceStatus().liveSessionState ??
              "disconnected"
            }
            activeBackgroundTasks={() =>
              getActiveBackgroundTasksForConversation(sessionProjection())
            }
            audioMeter={audioMeter}
            followUpRemainingMs={followUpRemainingMs}
            screenCaptureNotice={screenCaptureNotice}
            pendingApproval={() => findPendingCapsuleApproval(sessionProjection())}
            approvalGuardMs={effectiveApprovalGuardMs}
            onResolveApproval={(decision) => {
              void resolveApproval(decision);
            }}
            expanded={capsuleExpanded}
            platformLabel={currentPlatformLabel}
            onToggleExpand={toggleCapsuleExpanded}
            onOpenMain={props.onOpenMain}
            onStopSpeech={() => {
              void stopSpeechOnly();
            }}
            onCancelFollowUp={() => {
              void cancelFollowUpWindow();
            }}
            onInterrupt={handleCapsuleInterrupt}
            onClose={closeCapsule}
          />

          {() => {
            if (
              !capsuleExpanded() ||
              findPendingCapsuleApproval(sessionProjection()) != null
            ) {
              return null;
            }
            const vs = voiceStatus();
            const isLive =
              (appSettings().voice?.voiceTransportMode ?? "cascade") === "live";
            const liveState =
              sessionProjection().liveSessionState ??
              vs.liveSessionState ??
              "disconnected";
            return (
              <View
                testID="capsule-expanded-meta"
                class="px-3 flex-row items-center justify-between"
              >
                <Text class="text-muted-foreground text-[10px] font-mono">
                  {isLive
                    ? `live:${liveState} · tts:${vs.ttsBackend} · in:${formatAudioTransportLabel(vs.inputTransport)}`
                    : `tts:${vs.ttsBackend} · mode:${vs.speechMode} · in:${formatAudioTransportLabel(vs.inputTransport)}`}
                </Text>
              </View>
            );
          }}
        </View>
      </View>
    </Window>
  );
}
