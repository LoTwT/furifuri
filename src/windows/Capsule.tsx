import { createAnimatedValue, effect, platform, Text, View } from "nsh";
import { displays, Window } from "nsh/desktop";
import {
  CAPSULE_WINDOW_SIZE,
  capsuleExpanded,
  capsuleOpen,
  capsulePressCount,
  capsuleStatus,
  capsuleSubtitle,
  closeCapsule,
  computeCapsulePlacement,
  currentPlatformLabel,
  resolvePrimaryDisplay,
  toggleCapsuleExpanded,
} from "./window-store";

/**
 * L1 Capsule non-activating floating panel.
 *
 * - Fixed transparent outer window (`CAPSULE_WINDOW_SIZE`) with `pointerEvents="box-none"`
 *   so morphing between compact pill and expanded subtitle card never resizes the OS frame.
 * - Default placement: macOS top-center (Dynamic Island slot) / Windows bottom-right above tray.
 * - `activate={false}` & `focusable={false}` ensure showing and clicking never steal focus.
 */
export function CapsuleWindow() {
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
    const open = capsuleOpen();
    const origin = placementOrigin();
    if (!open) return;
    Window.get("capsule")?.setBounds({ origin });
  });

  effect(() => {
    const expanded = capsuleExpanded();
    void morphProgress.timing(expanded ? 1 : 0, { duration: 180 });
  });

  const statusColorClass = () => {
    switch (capsuleStatus()) {
      case "listening":
        return "bg-emerald-500";
      case "thinking":
        return "bg-amber-500";
      case "speaking":
        return "bg-sky-500";
      default:
        return "bg-muted-foreground";
    }
  };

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
      open={capsuleOpen()}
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
        if (!open) closeCapsule();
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
          class={
            capsuleExpanded()
              ? "w-[388px] rounded-2xl border border-border/80 bg-card/95 px-4 py-3 gap-2"
              : "w-[288px] rounded-full border border-border/80 bg-card/95 px-3.5 py-2 gap-1"
          }
        >
          <View class="flex-row items-center justify-between gap-2">
            <View class="flex-row items-center gap-2 flex-1">
              <View class={`w-2.5 h-2.5 rounded-full ${statusColorClass()}`} />
              <Text
                testID="capsule-status-label"
                class="text-foreground text-xs font-semibold"
              >
                {`Furifuri · ${capsuleStatus()}`}
              </Text>
            </View>
            <View class="flex-row items-center gap-1.5">
              <View
                testID="capsule-toggle-expand"
                class="px-2 py-0.5 rounded-full bg-secondary"
                onPress={toggleCapsuleExpanded}
              >
                <Text class="text-secondary-foreground text-[11px]">
                  {capsuleExpanded() ? "Compact" : "Expand"}
                </Text>
              </View>
              <View
                testID="capsule-close-button"
                class="px-2 py-0.5 rounded-full bg-secondary"
                onPress={closeCapsule}
              >
                <Text class="text-secondary-foreground text-[11px]">×</Text>
              </View>
            </View>
          </View>

          <Text
            testID="capsule-subtitle-text"
            class="text-muted-foreground text-xs"
            style={{ numberOfLines: capsuleExpanded() ? 3 : 1 }}
          >
            {capsuleSubtitle()}
          </Text>

          {() =>
            capsuleExpanded() ? (
              <View
                testID="capsule-expanded-meta"
                class="flex-row items-center justify-between pt-1 border-t border-border/60"
              >
                <Text class="text-muted-foreground text-[11px]">
                  {currentPlatformLabel()}
                </Text>
                <Text class="text-muted-foreground text-[11px]">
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
