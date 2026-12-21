import { createAnimatedValue, effect, platform, Text, untracked, View } from "nsh";
import { displays, Window } from "nsh/desktop";
import { CapsuleView } from "../components/CapsuleView";
import {
  CAPSULE_WINDOW_SIZE,
  capsuleExpanded,
  capsulePressCount,
  capsuleStatus,
  capsuleSubtitle,
  closeCapsule,
  computeCapsulePlacement,
  currentPlatformLabel,
  deriveCapsuleSubtitle,
  interruptActiveTurn,
  isCapsuleVisible,
  resolvePrimaryDisplay,
  sessionProjection,
  toggleCapsuleExpanded,
} from "./window-store";

export interface CapsuleWindowProps {
  onOpenMain?: () => void;
}

/**
 * L1 Capsule non-activating floating panel.
 *
 * - Fixed transparent outer window (`CAPSULE_WINDOW_SIZE`) with `pointerEvents="box-none"`
 *   so morphing between compact pill and expanded subtitle card never resizes the OS frame.
 * - Default placement: macOS top-center (Dynamic Island slot) / Windows bottom-right above tray.
 * - `activate={false}` & `focusable={false}` ensure showing and clicking never steal focus.
 * - Drives `CapsuleView` from authoritative orthogonal `projection.axes` (never passing a stale
 *   `"idle"` phase prop to override active axes).
 */
export function CapsuleWindow(props: CapsuleWindowProps) {
  const morphProgress = createAnimatedValue(0);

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
            companionPhase={() =>
              sessionProjection().axes ? undefined : capsuleStatus()
            }
            subtitle={() =>
              deriveCapsuleSubtitle(sessionProjection(), capsuleSubtitle())
            }
            expanded={capsuleExpanded}
            platformLabel={currentPlatformLabel}
            onToggleExpand={toggleCapsuleExpanded}
            onOpenMain={props.onOpenMain}
            onInterrupt={() => {
              void interruptActiveTurn("user_barge_in");
            }}
            onClose={closeCapsule}
          />

          {() =>
            capsuleExpanded() ? (
              <View
                testID="capsule-expanded-meta"
                class="px-3 flex-row items-center justify-between"
              >
                <Text class="text-muted-foreground text-[10px]">
                  {`clicks: ${capsulePressCount()} · no-focus`}
                </Text>
              </View>
            ) : null
          }
        </View>
      </View>
    </Window>
  );
}
