import { expect, open, test } from "nsh/test";
import type { Display } from "nsh/desktop";
import { AgentBridge, UiBridge } from "furifuri-native";
import { formatAccessibilityStatusBadge } from "../components/SettingsPanel";
import {
  computeOverlayWindowLayout,
  formatOverlayBadgeText,
  OVERLAY_LABEL_HEIGHT,
  OVERLAY_RING_PADDING,
} from "./Overlay";
import {
  clearScreenCapturePrivacyNotice,
  overlayHighlight,
} from "./window-store";
import { makeTempDataDir } from "./test-helpers";

function makeDisplay(
  id: string,
  x: number,
  y: number,
  width: number,
  height: number,
  primary: boolean,
): Display {
  return {
    id,
    name: primary ? "Primary" : "Secondary",
    primary,
    scaleFactor: 2,
    bounds: { origin: { x, y }, size: { width, height } },
    visibleBounds: { origin: { x, y }, size: { width, height } },
    cutouts: [],
  };
}

// -----------------------------------------------------------------------------
// Pure unit checks: computeOverlayWindowLayout, badge formatting & AX 3-state
// -----------------------------------------------------------------------------
test("computeOverlayWindowLayout selects single primary-intersection display, clamps negative secondary coords, and flips top-edge labels", () => {
  const primary = makeDisplay("disp-primary", 0, 0, 1512, 982, true);
  const leftSecondary = makeDisplay("disp-left", -1440, -200, 1440, 900, false);
  const allDisplays = [primary, leftSecondary];

  // 1. Standard target on primary display -> compact local box (never fullscreen) with label on top.
  const layoutPrimary = computeOverlayWindowLayout(
    { x: 260, y: 96, width: 680, height: 28 },
    allDisplays,
  );
  expect(layoutPrimary.displayId).toBe("disp-primary");
  expect(layoutPrimary.labelPlacement).toBe("top");
  expect(layoutPrimary.origin).toEqual({
    x: 260 - OVERLAY_RING_PADDING,
    y: 96 - OVERLAY_RING_PADDING - OVERLAY_LABEL_HEIGHT,
  });
  expect(layoutPrimary.size.width).toBe(680 + OVERLAY_RING_PADDING * 2);
  expect(layoutPrimary.size.height).toBe(
    28 + OVERLAY_RING_PADDING * 2 + OVERLAY_LABEL_HEIGHT,
  );
  expect(layoutPrimary.size.width).toBeLessThan(primary.bounds.size.width);
  expect(layoutPrimary.size.height).toBeLessThan(primary.bounds.size.height);
  expect(layoutPrimary.innerRect).toEqual({
    x: OVERLAY_RING_PADDING,
    y: OVERLAY_RING_PADDING + OVERLAY_LABEL_HEIGHT,
    width: 680,
    height: 28,
  });

  // 2. Target near top edge of display -> flips badge to bottom and clamps window inside display.
  const layoutTopEdge = computeOverlayWindowLayout(
    { x: 100, y: 4, width: 120, height: 24 },
    allDisplays,
  );
  expect(layoutTopEdge.displayId).toBe("disp-primary");
  expect(layoutTopEdge.labelPlacement).toBe("bottom");
  expect(layoutTopEdge.origin.y).toBeGreaterThanOrEqual(0);
  expect(layoutTopEdge.labelTop).toBeGreaterThanOrEqual(
    layoutTopEdge.innerRect.y + layoutTopEdge.innerRect.height,
  );

  // 3. Target on negative-coordinate left secondary display -> chooses secondary by overlap area
  //    and clamps strictly within [-1440, 0] x [-200, 700].
  const layoutSecondary = computeOverlayWindowLayout(
    { x: -1436, y: -120, width: 200, height: 40 },
    allDisplays,
  );
  expect(layoutSecondary.displayId).toBe("disp-left");
  expect(layoutSecondary.origin.x).toBeGreaterThanOrEqual(-1440);
  expect(layoutSecondary.origin.x + layoutSecondary.size.width).toBeLessThanOrEqual(0);
  expect(layoutSecondary.origin.y).toBeGreaterThanOrEqual(-200);
  expect(layoutSecondary.origin.y + layoutSecondary.size.height).toBeLessThanOrEqual(700);
  expect(layoutSecondary.innerRect.width).toBe(200);
  expect(layoutSecondary.innerRect.height).toBe(40);

  // 4. Empty displays list falls back safely to 1440x900.
  const layoutFallback = computeOverlayWindowLayout(
    { x: 400, y: 200, width: 180, height: 36 },
    [],
  );
  expect(layoutFallback.displayId).toBe(null);
  expect(layoutFallback.origin.x).toBeGreaterThanOrEqual(0);
  expect(layoutFallback.origin.y).toBeGreaterThanOrEqual(0);

  // 5. Badge labels & three-state AX status formatting.
  expect(formatOverlayBadgeText("approval_preview", "发送按钮")).toBe(
    "即将操作 · 发送按钮",
  );
  expect(formatOverlayBadgeText("pointer", "搜索框")).toBe("这里 · 搜索框");
  expect(
    formatAccessibilityStatusBadge(false, {
      enabled: false,
      osPermission: "denied",
      status: "disabled_in_app_settings",
      message: null,
    }).label,
  ).toBe("已在应用内关闭（系统权限：未授权）");
  expect(
    formatAccessibilityStatusBadge(true, {
      enabled: true,
      osPermission: "granted",
      status: "ready",
      message: null,
    }).label,
  ).toBe("已就绪");
  expect(
    formatAccessibilityStatusBadge(true, {
      enabled: true,
      osPermission: "denied",
      status: "os_permission_required",
      message: null,
    }).label,
  ).toBe("需系统辅助功能权限");
  expect(
    formatAccessibilityStatusBadge(true, {
      enabled: true,
      osPermission: "unsupported",
      status: "unsupported",
      message: null,
    }).label,
  ).toBe("当前平台暂不支持");
});

for (const os of ["macos", "windows"] as const) {
  // ---------------------------------------------------------------------------
  // M4-PR3 E2E 1: SettingsPanel Accessibility opt-in toggle (default off,
  // instant-save without unsaved bar), three-state badge, and explicit request
  // ---------------------------------------------------------------------------
  test(`[${os}] M4-PR3 E2E 1: SettingsPanel Accessibility instant toggle, three-state badge, and explicit permission request`, async () => {
    const dataDir = makeTempDataDir(`m4-ax-settings-${os}`);
    expect(
      AgentBridge.configureTestMockRuntime(
        JSON.stringify({
          data_dir: dataDir,
          initial_api_key: "AIzaSyM4Pr3AxSettings",
          ax_permission: "denied",
          ax_grant_on_request: true,
          ax_read_enabled: false,
          steps: [],
        }),
      ),
    ).toBe(true);

    const app = await open("../../App.tsx", {
      platform: os,
      width: 1120,
      height: 760,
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
      await app.press("id:main-toggle-settings");
      await app.waitUntil(() => app.shows("id:settings-desktop-ax-section"));

      // Default off + denied OS permission -> zero OS prompts, shows unified disabled badge + request button.
      expect(AgentBridge.getSettings().desktop?.axReadEnabled).toBe(false);
      expect(AgentBridge.getAccessibilityStatus().status).toBe(
        "disabled_in_app_settings",
      );
      expect(app.shows("已在应用内关闭（系统权限：未授权）")).toBe(true);
      expect(app.shows("id:settings-desktop-ax-request")).toBe(true);

      // Toggle ON -> saves IMMEDIATELY without triggering bottom unsaved changes bar.
      await app.press("id:settings-desktop-ax-toggle");
      await app.waitUntil(
        () =>
          AgentBridge.getSettings().desktop?.axReadEnabled === true &&
          app.shows("需系统辅助功能权限"),
      );
      expect(app.shows("id:settings-unsaved-bar")).toBe(false);

      // Click explicit "请求辅助功能权限" -> mock grants -> badge updates to "已就绪".
      await app.press("id:settings-desktop-ax-request");
      await app.waitUntil(
        () =>
          AgentBridge.getAccessibilityStatus().status === "ready" &&
          app.shows("已就绪"),
      );
      expect(app.shows("id:settings-desktop-ax-request")).toBe(false);

      // Switch mock to unsupported and refresh diagnostics inside App realm -> badge cleanly reports "当前平台暂不支持".
      AgentBridge.setTestAccessibilityState("unsupported", false, null);
      await app.press("id:settings-voice-diagnostics-refresh");
      await app.waitUntil(() => app.shows("当前平台暂不支持"));
    } finally {
      overlayHighlight.set(null);
      clearScreenCapturePrivacyNotice();
      AgentBridge.resetTestRuntime();
    }
  });

  // ---------------------------------------------------------------------------
  // M4-PR3 E2E 2: read_ui opt-in gating -> snapshot cache -> highlight_element
  // mounts click-through Overlay window and auto-hides after TTL
  // ---------------------------------------------------------------------------
  test(`[${os}] M4-PR3 E2E 2: read_ui caches snapshot and highlight_element drives click-through Overlay window with TTL auto-hide`, async () => {
    const dataDir = makeTempDataDir(`m4-ax-highlight-${os}`);
    expect(
      AgentBridge.configureTestMockRuntime(
        JSON.stringify({
          data_dir: dataDir,
          initial_api_key: "AIzaSyM4Pr3AxHighlight",
          ax_permission: "granted",
          ax_read_enabled: false,
          coalesce_window_ms: 20,
          steps: [
            {
              chunks: [
                {
                  type: "function_call",
                  call_id: "call-read-disabled",
                  name: "read_ui",
                  args: {},
                },
              ],
            },
            {
              chunks: [
                { type: "text", text: "请先在设置中打开界面读取开关。" },
              ],
            },
            {
              chunks: [
                {
                  type: "function_call",
                  call_id: "call-read-enabled",
                  name: "read_ui",
                  args: {},
                },
              ],
            },
            {
              chunks: [
                {
                  type: "function_call",
                  call_id: "call-highlight-elem",
                  name: "highlight_element",
                  args: {
                    element_id: "#1",
                    label: "搜索地址栏",
                    duration_ms: 500,
                  },
                },
              ],
            },
            {
              chunks: [{ type: "text", text: "已经为你高亮搜索地址栏。" }],
            },
          ],
        }),
      ),
    ).toBe(true);

    const app = await open("../../App.tsx", {
      platform: os,
      width: 1120,
      height: 760,
      modules: {
        "nsh/desktop": {
          "Tray.set": () => {},
          "GlobalShortcut.register": () => true,
          "GlobalShortcut.unregister": () => {},
        },
      },
    });

    try {
      // Initially closed with zero overlay window mounted.
      expect(app.windowIds().includes("overlay")).toBe(false);

      // Turn 1: ax_read_enabled == false -> read_ui returns disabled_in_app_settings (zero popup).
      AgentBridge.sendTurn({
        text: "读一下当前窗口",
        provenance: "user_typed",
      });
      await app.waitUntil(() =>
        UiBridge.getSnapshot().blocks.some(
          (b) =>
            b.meta?.metaType === "tool_call" &&
            b.meta.toolName === "read_ui" &&
            (b.meta.resultJson ?? "").includes("disabled_in_app_settings"),
        ),
      );
      await app.waitUntil(() =>
        UiBridge.getSnapshot().blocks.some(
          (b) => b.content.includes("请先在设置中打开界面读取开关") && b.completed,
        ),
      );

      // Enable ax_read_enabled via settings -> Turn 2 reads UI & highlights element #1.
      const currentSettings = AgentBridge.getSettings();
      AgentBridge.saveSettings({
        ...currentSettings,
        desktop: {
          openAppApproval: currentSettings.desktop?.openAppApproval ?? "tainted",
          openUrlApproval: currentSettings.desktop?.openUrlApproval ?? "tainted",
          quitAppApproval: currentSettings.desktop?.quitAppApproval ?? "always",
          screenCaptureEnabled:
            currentSettings.desktop?.screenCaptureEnabled ?? false,
          axReadEnabled: true,
        },
      });

      AgentBridge.sendTurn({
        text: "帮我指认地址栏位置",
        provenance: "user_typed",
      });

      await app.waitUntil(
        () =>
          app.windowIds().includes("overlay") &&
          app.shows("id:overlay-highlight-box") &&
          app.shows("这里 · 搜索地址栏"),
      );

      // After 500ms TTL expires, Overlay auto-closes cleanly without residue.
      await app.waitUntil(() => !app.windowIds().includes("overlay"));
      expect(AgentBridge.getOverlayHighlight()).toBe(null);
    } finally {
      overlayHighlight.set(null);
      clearScreenCapturePrivacyNotice();
      AgentBridge.resetTestRuntime();
    }
  });

  // ---------------------------------------------------------------------------
  // M4-PR3 E2E 3: ApprovalRequested with target_rect opens ApprovalPreview
  // Overlay (`即将操作 · ...`), and ApprovalResolved / EmergencyStop clears it
  // ---------------------------------------------------------------------------
  test(`[${os}] M4-PR3 E2E 3: ApprovalRequested target_rect surfaces ApprovalPreview Overlay and clears on resolveApproval & EmergencyStop`, async () => {
    const dataDir = makeTempDataDir(`m4-ax-approval-preview-${os}`);
    expect(
      AgentBridge.configureTestMockRuntime(
        JSON.stringify({
          data_dir: dataDir,
          initial_api_key: "AIzaSyM4Pr3ApprovalPreview",
          coalesce_window_ms: 20,
          approval_preview_tool_rect: { x: 240, y: 120, width: 160, height: 36 },
          steps: [
            {
              chunks: [
                {
                  type: "function_call",
                  call_id: "call-apr-preview-e2e",
                  name: "mock_approval_preview_action",
                  args: { label: "发送邮件" },
                },
              ],
            },
            {
              chunks: [{ type: "text", text: "邮件发送确认完成。" }],
            },
          ],
        }),
      ),
    ).toBe(true);

    const app = await open("../../App.tsx", {
      platform: os,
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

    try {
      AgentBridge.sendTurn({
        text: "帮我发送这封邮件",
        provenance: "user_typed",
      });

      // Overlay automatically surfaces amber ApprovalPreview badge while awaiting approval.
      await app.waitUntil(
        () =>
          app.windowIds().includes("overlay") &&
          app.shows("id:overlay-highlight-box") &&
          app.shows("即将操作 · 发送邮件"),
      );

      const activeOverlay = AgentBridge.getOverlayHighlight();
      expect(activeOverlay?.kind).toBe("approval_preview");
      expect(activeOverlay?.requestId).toBeTruthy();

      // Resolve approval -> Overlay closes immediately.
      AgentBridge.resolveApproval({
        requestId: activeOverlay!.requestId!,
        approved: true,
        reason: null,
      });

      await app.waitUntil(() => !app.windowIds().includes("overlay"));
      expect(AgentBridge.getOverlayHighlight()).toBe(null);

      // EmergencyStop also immediately clears any active overlay highlight.
      AgentBridge.triggerTestOverlayHighlight(
        "pointer",
        { x: 180, y: 200, width: 140, height: 32 },
        "紧急停止测试",
        null,
        5000,
      );
      await app.waitUntil(
        () =>
          app.windowIds().includes("overlay") &&
          app.shows("这里 · 紧急停止测试"),
      );

      AgentBridge.emergencyStop();
      await app.waitUntil(() => !app.windowIds().includes("overlay"));
      expect(AgentBridge.getOverlayHighlight()).toBe(null);
    } finally {
      overlayHighlight.set(null);
      clearScreenCapturePrivacyNotice();
      AgentBridge.resetTestRuntime();
    }
  });
}
