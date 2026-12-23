import { effect, Text, View, type Point, type Size } from "nsh";
import { displays, Window, type Display } from "nsh/desktop";
import { overlayHighlight, resolvePrimaryDisplay } from "./window-store";

export interface OverlayRectLike {
  x: number;
  y: number;
  width: number;
  height: number;
}

export interface OverlayWindowLayout {
  displayId: string | null;
  origin: Point;
  size: Size;
  /** Target highlight frame coordinates relative to the clamped overlay window origin. */
  innerRect: {
    x: number;
    y: number;
    width: number;
    height: number;
  };
  /** Whether the label badge sits above or below the highlight ring. */
  labelPlacement: "top" | "bottom";
  /** Label badge position & width cap relative to the overlay window origin. */
  labelTop: number;
  labelLeft: number;
  labelMaxWidth: number;
}

/** Stroke & glow margin surrounding `targetRect` on all four sides (logical Points). */
export const OVERLAY_RING_PADDING = 8;
/** Vertical space reserved for the lightweight badge pill (logical Points). */
export const OVERLAY_LABEL_HEIGHT = 28;
/** Minimum window width so short labels like `"即将操作 · 发送"` remain legible. */
export const OVERLAY_MIN_LABEL_WIDTH = 160;

const DEFAULT_FALLBACK_DISPLAY_BOUNDS = {
  origin: { x: 0, y: 0 },
  size: { width: 1440, height: 900 },
};

function intersectionArea(
  ax: number,
  ay: number,
  aw: number,
  ah: number,
  bx: number,
  by: number,
  bw: number,
  bh: number,
): number {
  const x1 = Math.max(ax, bx);
  const y1 = Math.max(ay, by);
  const x2 = Math.min(ax + aw, bx + bw);
  const y2 = Math.min(ay + ah, by + bh);
  if (x2 > x1 && y2 > y1) {
    return (x2 - x1) * (y2 - y1);
  }
  return 0;
}

/**
 * Computes a compact, single-display local bounding box for the NSH `kind="overlay"`
 * highlight window around `targetRect`:
 * 1. Picks the single primary-intersection display from `availableDisplays` strictly by
 *    geometric overlap area (never comparing `CGDirectDisplayID` against NSH's hashed
 *    `Display.id`), falling back to the primary display or a synthetic `1440×900` frame.
 * 2. Reserves `8pt` stroke padding around `targetRect` plus a `28pt` badge strip above
 *    (automatically flipping below when `targetRect` is near the top edge of the display).
 * 3. Strictly clamps the overlay window inside that single display's `bounds` (supporting
 *    negative coordinates on left/top secondary displays) and computes `innerRect` relative
 *    to the clamped window origin.
 */
export function computeOverlayWindowLayout(
  targetRect: OverlayRectLike,
  availableDisplays: readonly Display[],
): OverlayWindowLayout {
  const tx = Number.isFinite(targetRect.x) ? Math.round(targetRect.x) : 0;
  const ty = Number.isFinite(targetRect.y) ? Math.round(targetRect.y) : 0;
  const tw = Number.isFinite(targetRect.width)
    ? Math.max(1, Math.round(targetRect.width))
    : 1;
  const th = Number.isFinite(targetRect.height)
    ? Math.max(1, Math.round(targetRect.height))
    : 1;

  let chosenDisplay: Display | null = null;
  let bestArea = 0;
  for (const disp of availableDisplays) {
    const db = disp.bounds;
    const area = intersectionArea(
      tx,
      ty,
      tw,
      th,
      db.origin.x,
      db.origin.y,
      db.size.width,
      db.size.height,
    );
    if (area > bestArea) {
      bestArea = area;
      chosenDisplay = disp;
    }
  }

  if (!chosenDisplay) {
    chosenDisplay = resolvePrimaryDisplay([...availableDisplays]);
  }

  const db = chosenDisplay?.bounds ?? DEFAULT_FALLBACK_DISPLAY_BOUNDS;
  const dbLeft = Math.round(db.origin.x);
  const dbTop = Math.round(db.origin.y);
  const dbWidth = Math.max(1, Math.round(db.size.width));
  const dbHeight = Math.max(1, Math.round(db.size.height));
  const dbRight = dbLeft + dbWidth;
  const dbBottom = dbTop + dbHeight;

  const spaceAbove = ty - dbTop;
  const labelPlacement: "top" | "bottom" =
    spaceAbove >= OVERLAY_RING_PADDING + OVERLAY_LABEL_HEIGHT ? "top" : "bottom";

  const idealLeft = tx - OVERLAY_RING_PADDING;
  const idealRight = Math.max(
    tx + tw + OVERLAY_RING_PADDING,
    idealLeft + OVERLAY_MIN_LABEL_WIDTH,
  );
  const idealTop =
    labelPlacement === "top"
      ? ty - OVERLAY_RING_PADDING - OVERLAY_LABEL_HEIGHT
      : ty - OVERLAY_RING_PADDING;
  const idealBottom =
    labelPlacement === "top"
      ? ty + th + OVERLAY_RING_PADDING
      : ty + th + OVERLAY_RING_PADDING + OVERLAY_LABEL_HEIGHT;

  const desiredWidth = Math.min(dbWidth, Math.max(1, idealRight - idealLeft));
  const desiredHeight = Math.min(dbHeight, Math.max(1, idealBottom - idealTop));

  const winLeft = Math.round(
    Math.min(Math.max(idealLeft, dbLeft), dbRight - desiredWidth),
  );
  const winTop = Math.round(
    Math.min(Math.max(idealTop, dbTop), dbBottom - desiredHeight),
  );
  const winWidth = Math.max(1, Math.min(Math.round(desiredWidth), dbRight - winLeft));
  const winHeight = Math.max(1, Math.min(Math.round(desiredHeight), dbBottom - winTop));

  const clippedLeft = Math.max(winLeft, Math.min(winLeft + winWidth - 1, tx));
  const clippedTop = Math.max(winTop, Math.min(winTop + winHeight - 1, ty));
  const clippedRight = Math.max(
    clippedLeft + 1,
    Math.min(winLeft + winWidth, tx + tw),
  );
  const clippedBottom = Math.max(
    clippedTop + 1,
    Math.min(winTop + winHeight, ty + th),
  );

  const innerRect = {
    x: Math.round(clippedLeft - winLeft),
    y: Math.round(clippedTop - winTop),
    width: Math.max(1, Math.round(clippedRight - clippedLeft)),
    height: Math.max(1, Math.round(clippedBottom - clippedTop)),
  };

  const labelTop =
    labelPlacement === "top"
      ? Math.max(2, innerRect.y - OVERLAY_LABEL_HEIGHT + 2)
      : Math.min(
          Math.max(0, winHeight - OVERLAY_LABEL_HEIGHT + 2),
          innerRect.y + innerRect.height + 4,
        );
  const labelLeft = Math.max(4, Math.min(Math.max(4, winWidth - 120), innerRect.x));
  const labelMaxWidth = Math.max(40, winWidth - labelLeft - 4);

  return {
    displayId: chosenDisplay?.id ?? null,
    origin: { x: winLeft, y: winTop },
    size: { width: winWidth, height: winHeight },
    innerRect,
    labelPlacement,
    labelTop,
    labelLeft,
    labelMaxWidth,
  };
}

/** Formats the lightweight overlay badge text for `approval_preview` vs `pointer`. */
export function formatOverlayBadgeText(
  kind: string,
  label?: string | null,
): string {
  const cleaned = (label ?? "").trim();
  if (kind === "approval_preview") {
    return cleaned ? `即将操作 · ${cleaned}` : "即将操作";
  }
  return cleaned ? `这里 · ${cleaned}` : "这里";
}

const DEFAULT_CLOSED_LAYOUT: OverlayWindowLayout = {
  displayId: null,
  origin: { x: 0, y: 0 },
  size: { width: 160, height: 64 },
  innerRect: { x: 8, y: 32, width: 144, height: 24 },
  labelPlacement: "top",
  labelTop: 4,
  labelLeft: 8,
  labelMaxWidth: 144,
};

/**
 * Click-through, non-activating NSH `kind="overlay"` target highlight window.
 *
 * Strictly adheres to all NSH 0.10.1 overlay redlines:
 * - `kind="overlay"`, `pointerEvents="none"` (100% click-through everywhere)
 * - `activate={false}` and `focusable={false}` (never steals focus; never calls `.focus()`)
 * - Local single-display bounding box around the active target (never fullscreen/multi-screen)
 * - Stays closed (`open={false}`) when `overlayHighlight() === null` (zero GPU residue)
 * - Zero `effect-write-signal` violations
 */
export function OverlayWindow() {
  const currentLayout = (): OverlayWindowLayout => {
    const active = overlayHighlight();
    if (!active) return DEFAULT_CLOSED_LAYOUT;
    return computeOverlayWindowLayout(active.rect, displays());
  };

  effect(() => {
    const active = overlayHighlight();
    if (!active) return;
    const layout = computeOverlayWindowLayout(active.rect, displays());
    Window.get("overlay")?.setBounds({
      origin: layout.origin,
      size: layout.size,
      animated: false,
    });
  });

  return (
    <Window
      id="overlay"
      kind="overlay"
      title="Furifuri Highlight Overlay"
      open={overlayHighlight() !== null}
      pointerEvents="none"
      activate={false}
      focusable={false}
      transparent={true}
      shadow={false}
      frame="none"
      level="aboveDock"
      workspaces="all"
      taskbar={false}
      resizable={false}
      movable={false}
      minimizable={false}
      maximizable={false}
      closable={false}
      closeOnEscape={false}
      closeOnBlur={false}
      closeOnPress={false}
      defaultPosition={currentLayout().origin}
      defaultSize={currentLayout().size}
    >
      {() => {
        const active = overlayHighlight();
        if (!active) return null;
        const layout = computeOverlayWindowLayout(active.rect, displays());
        const isApproval = active.kind === "approval_preview";
        const borderColor = isApproval ? "#F59E0B" : "#38BDF8";
        const fillColor = isApproval
          ? "rgba(245, 158, 11, 0.14)"
          : "rgba(56, 189, 248, 0.14)";
        const badgeBg = isApproval
          ? "rgba(24, 24, 27, 0.92)"
          : "rgba(15, 23, 42, 0.92)";
        const badgeTextColor = isApproval ? "#FDE68A" : "#BAE6FD";
        const badgeText = formatOverlayBadgeText(active.kind, active.label);

        return (
          <View
            testID="overlay-window-root"
            style={{
              pointerEvents: "none",
              position: "relative",
              width: layout.size.width,
              height: layout.size.height,
            }}
          >
            <View
              testID="overlay-highlight-box"
              style={{
                pointerEvents: "none",
                position: "absolute",
                left: layout.innerRect.x,
                top: layout.innerRect.y,
                width: layout.innerRect.width,
                height: layout.innerRect.height,
                borderWidth: 2.5,
                borderColor,
                borderRadius: 6,
                backgroundColor: fillColor,
              }}
            />

            <View
              testID="overlay-highlight-badge"
              style={{
                pointerEvents: "none",
                position: "absolute",
                left: layout.labelLeft,
                top: layout.labelTop,
                maxWidth: layout.labelMaxWidth,
                paddingLeft: 8,
                paddingRight: 8,
                paddingTop: 3,
                paddingBottom: 3,
                borderRadius: 6,
                borderWidth: 1,
                borderColor,
                backgroundColor: badgeBg,
              }}
            >
              <Text
                testID="overlay-highlight-label"
                style={{
                  color: badgeTextColor,
                  fontSize: 11,
                  fontWeight: "600",
                }}
              >
                {badgeText}
              </Text>
            </View>
          </View>
        );
      }}
    </Window>
  );
}
