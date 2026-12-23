import { expect, open, test } from "nsh/test";
import { AgentBridge, UiBridge } from "furifuri-native";
import {
  clearScreenCapturePrivacyNotice,
  overlayHighlight,
} from "./window-store";
import { makeTempDataDir } from "./test-helpers";

for (const os of ["macos", "windows"] as const) {
  // ---------------------------------------------------------------------------
  // M4-PR4 E2E 1: SettingsPanel "桌面操控" instant-save toggle (default off,
  // instant-save without unsaved bar, persisted readback)
  // ---------------------------------------------------------------------------
  test(`[${os}] M4-PR4 E2E 1: SettingsPanel UI control instant toggle defaults off, saves immediately without unsaved bar, and persists`, async () => {
    const dataDir = makeTempDataDir(`m4-ui-control-settings-${os}`);
    expect(
      AgentBridge.configureTestMockRuntime(
        JSON.stringify({
          data_dir: dataDir,
          initial_api_key: "AIzaSyM4Pr4UiControlSettings",
          ax_permission: "granted",
          ax_read_enabled: true,
          ui_control_enabled: false,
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
      await app.waitUntil(() => app.shows("id:settings-desktop-ui-control-section"));

      // Default off.
      expect(AgentBridge.getSettings().desktop?.uiControlEnabled).toBe(false);
      expect(app.shows("桌面操控（输入 / 点击 / 提交）")).toBe(true);

      // Toggle ON -> saves IMMEDIATELY without triggering bottom unsaved changes bar.
      await app.press("id:settings-desktop-ui-control-toggle");
      await app.waitUntil(
        () => AgentBridge.getSettings().desktop?.uiControlEnabled === true,
      );
      expect(app.shows("id:settings-unsaved-bar")).toBe(false);

      // Toggle OFF -> persists cleanly without triggering unsaved bar.
      await app.press("id:settings-desktop-ui-control-toggle");
      await app.waitUntil(
        () => AgentBridge.getSettings().desktop?.uiControlEnabled === false,
      );
      expect(app.shows("id:settings-unsaved-bar")).toBe(false);
    } finally {
      overlayHighlight.set(null);
      clearScreenCapturePrivacyNotice();
      AgentBridge.resetTestRuntime();
    }
  });

  // ---------------------------------------------------------------------------
  // M4-PR4 E2E 2: Controlled UI action with target_rect opens amber Overlay
  // approval preview and clears automatically on approve and deny
  // ---------------------------------------------------------------------------
  test(`[${os}] M4-PR4 E2E 2: Controlled UI action triggers amber Overlay approval preview and clears on approve & deny`, async () => {
    const dataDir = makeTempDataDir(`m4-ui-control-overlay-${os}`);
    expect(
      AgentBridge.configureTestMockRuntime(
        JSON.stringify({
          data_dir: dataDir,
          initial_api_key: "AIzaSyM4Pr4UiControlOverlay",
          ax_permission: "granted",
          ax_read_enabled: true,
          ui_control_enabled: true,
          coalesce_window_ms: 20,
          steps: [
            // Turn 1: read_ui -> focus_and_type(submit=true) -> approve -> text
            {
              chunks: [
                {
                  type: "function_call",
                  call_id: "call-m4-read-ui",
                  name: "read_ui",
                  args: {},
                },
              ],
            },
            {
              chunks: [
                {
                  type: "function_call",
                  call_id: "call-m4-type-submit",
                  name: "focus_and_type",
                  args: {
                    element_id: "#1",
                    text: "https://furifuri.dev",
                    submit: true,
                  },
                },
              ],
            },
            {
              chunks: [{ type: "text", text: "已在地址栏输入并提交。" }],
            },
            // Turn 2: submit_element(#1) -> deny -> Overlay clears
            {
              chunks: [
                {
                  type: "function_call",
                  call_id: "call-m4-submit-deny",
                  name: "submit_element",
                  args: {
                    element_id: "#1",
                  },
                },
              ],
            },
            {
              chunks: [{ type: "text", text: "好的，已取消提交。" }],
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
      expect(app.windowIds().includes("overlay")).toBe(false);

      // Turn 1: read_ui caches #1 (Address and Search, frame 260,96,680,28),
      // then focus_and_type(submit=true) surfaces amber ApprovalPreview Overlay!
      AgentBridge.sendTurn({
        text: "在地址栏输入 https://furifuri.dev 并回车",
        provenance: "user_typed",
      });

      await app.waitUntil(
        () =>
          app.windowIds().includes("overlay") &&
          app.shows("id:overlay-highlight-box") &&
          AgentBridge.getOverlayHighlight()?.kind === "approval_preview",
      );

      const preview1 = AgentBridge.getOverlayHighlight();
      expect(preview1?.kind).toBe("approval_preview");
      expect(preview1?.rect).toEqual({ x: 260, y: 96, width: 680, height: 28 });
      expect(preview1?.requestId).toBeTruthy();

      // Approve -> Overlay closes immediately and focus_and_type completes via mock executor.
      AgentBridge.resolveApproval({
        requestId: preview1!.requestId!,
        approved: true,
        reason: null,
      });

      await app.waitUntil(() => !app.windowIds().includes("overlay"));
      expect(AgentBridge.getOverlayHighlight()).toBe(null);

      await app.waitUntil(() =>
        UiBridge.getSnapshot().blocks.some(
          (b) =>
            b.meta?.metaType === "tool_call" &&
            b.meta.toolName === "focus_and_type" &&
            (b.meta.resultJson ?? "").includes("unicode_cgevent"),
        ),
      );
      await app.waitUntil(() =>
        UiBridge.getSnapshot().blocks.some(
          (b) => b.content.includes("已在地址栏输入并提交") && b.completed,
        ),
      );

      // Turn 2: submit_element(#1) surfaces amber ApprovalPreview Overlay; denying clears it cleanly.
      AgentBridge.sendTurn({
        text: "再提交一次",
        provenance: "user_typed",
      });

      await app.waitUntil(
        () =>
          app.windowIds().includes("overlay") &&
          app.shows("id:overlay-highlight-box") &&
          AgentBridge.getOverlayHighlight()?.kind === "approval_preview",
      );

      const preview2 = AgentBridge.getOverlayHighlight();
      expect(preview2?.requestId).toBeTruthy();

      AgentBridge.resolveApproval({
        requestId: preview2!.requestId!,
        approved: false,
        reason: "用户拒绝",
      });

      await app.waitUntil(() => !app.windowIds().includes("overlay"));
      expect(AgentBridge.getOverlayHighlight()).toBe(null);
      await app.waitUntil(() =>
        UiBridge.getSnapshot().blocks.some(
          (b) => b.content.includes("好的，已取消提交") && b.completed,
        ),
      );
    } finally {
      overlayHighlight.set(null);
      clearScreenCapturePrivacyNotice();
      AgentBridge.resetTestRuntime();
    }
  });
}
