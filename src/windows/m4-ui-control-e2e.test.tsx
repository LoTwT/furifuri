import { expect, open, test } from "nsh/test";
import { AgentBridge, UiBridge } from "furifuri-native";
import {
  CAPSULE_WINDOW_SIZE,
  clearScreenCapturePrivacyNotice,
  overlayHighlight,
  triggerScreenCapturePrivacyNotice,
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

  // ---------------------------------------------------------------------------
  // M4-Polish E2E 3: SettingsPanel slow-response voice status hints instant
  // toggle (default ON, saves immediately without unsaved bar, persists)
  // ---------------------------------------------------------------------------
  test(`[${os}] M4-Polish E2E 3: SettingsPanel voice statusHintsEnabled instant toggle defaults on and saves immediately without unsaved bar`, async () => {
    const dataDir = makeTempDataDir(`m4-polish-status-hints-${os}`);
    expect(
      AgentBridge.configureTestMockRuntime(
        JSON.stringify({
          data_dir: dataDir,
          initial_api_key: "AIzaSyM4PolishStatusHintsKey",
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
      await app.waitUntil(() => app.shows("id:settings-voice-status-hints-toggle"));

      // Defaults to enabled (true) with Chinese label visible.
      expect(AgentBridge.getSettings().voice?.statusHintsEnabled).toBe(true);
      expect(app.shows("慢响应语音提示（等待 ≥3.5 秒轻提示 1 句）")).toBe(true);

      // Toggle OFF -> persists immediately with zero unsaved bar!
      await app.press("id:settings-voice-status-hints-toggle");
      await app.waitUntil(
        () => AgentBridge.getSettings().voice?.statusHintsEnabled === false,
      );
      expect(app.shows("id:settings-unsaved-bar")).toBe(false);

      // Toggle ON -> persists immediately with zero unsaved bar!
      await app.press("id:settings-voice-status-hints-toggle");
      await app.waitUntil(
        () => AgentBridge.getSettings().voice?.statusHintsEnabled === true,
      );
      expect(app.shows("id:settings-unsaved-bar")).toBe(false);
    } finally {
      overlayHighlight.set(null);
      clearScreenCapturePrivacyNotice();
      AgentBridge.resetTestRuntime();
    }
  });

  // ---------------------------------------------------------------------------
  // M4-Polish E2E 4: ApprovalCard & CapsuleView "本轮免确认" button, 500ms guard,
  // 420x232 Capsule boundary, AppForTurn lease skipping repeat prompts, and
  // hiding the button on irreversible submit_element
  // ---------------------------------------------------------------------------
  test(`[${os}] M4-Polish E2E 4: ApprovalCard and CapsuleView AppForTurn button fits 420x232, skips repeat same-app prompts, and hides on irreversible submit`, async () => {
    const dataDir = makeTempDataDir(`m4-polish-app-lease-${os}`);
    expect(
      AgentBridge.configureTestMockRuntime(
        JSON.stringify({
          data_dir: dataDir,
          initial_api_key: "AIzaSyM4PolishAppLeaseKey",
          ax_permission: "granted",
          ax_read_enabled: true,
          ui_control_enabled: true,
          coalesce_window_ms: 20,
          steps: [
            // Step 1: read_ui caches Safari (#1 Address and Search, #2 Reload) and taints context.
            {
              chunks: [
                {
                  type: "function_call",
                  call_id: "call-lease-read-ui",
                  name: "read_ui",
                  args: {},
                },
              ],
            },
            // Step 2: ordinary press_element("#2") in tainted turn -> prompts WITH allowAppForTurn=true!
            {
              chunks: [
                {
                  type: "function_call",
                  call_id: "call-lease-press-1",
                  name: "press_element",
                  args: { element_id: "#2" },
                },
              ],
            },
            // Step 3: second ordinary press_element("#2") in same turn -> auto-runs via AppForTurn lease!
            {
              chunks: [
                {
                  type: "function_call",
                  call_id: "call-lease-press-2",
                  name: "press_element",
                  args: { element_id: "#2" },
                },
              ],
            },
            // Step 4: irreversible submit_element("#1") in same turn -> STILL prompts with allowAppForTurn=false!
            {
              chunks: [
                {
                  type: "function_call",
                  call_id: "call-lease-submit",
                  name: "submit_element",
                  args: { element_id: "#1" },
                },
              ],
            },
            {
              chunks: [{ type: "text", text: "本轮操控流程已完成。" }],
            },
          ],
        }),
      ),
    ).toBe(true);

    const app = await open("../../App.tsx", {
      platform: os,
      width: 1120,
      height: 760,
      host: {
        params: {
          capsuleAutoHideDelayMs: 60,
          capsuleApprovalGuardMs: 80,
        },
      },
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
      // Surface a screen capture notice simultaneously to stress-test Capsule 420x232 bounds!
      triggerScreenCapturePrivacyNotice("已看屏 · Safari");

      AgentBridge.sendTurn({
        text: "帮我刷新两次页面再提交",
        provenance: "user_typed",
      });

      // Wait for Step 2 ordinary press_element("#2") approval to appear in BOTH Main & Capsule.
      await app.waitUntil(
        () =>
          app.shows("id:capsule-approval-approve-app-for-turn") &&
          UiBridge.getSnapshot().blocks.some(
            (b) =>
              b.meta?.metaType === "approval" &&
              b.meta.status === "pending" &&
              b.meta.allowAppForTurn === true,
          ),
      );

      const apr1 = UiBridge.getSnapshot().blocks.find(
        (b) => b.meta?.metaType === "approval" && b.meta.status === "pending",
      )!;
      const req1 = apr1.meta!.requestId!;
      expect(apr1.meta?.allowAppForTurn).toBe(true);
      expect(apr1.meta?.targetAppLabel).toBe("Safari");

      // Main ApprovalCard shows "本轮对 Safari 免确认".
      expect(app.shows(`id:approval-card-${req1}-approve-app-for-turn`)).toBe(true);
      expect(app.texts().some((t) => t.includes("本轮对 Safari 免确认"))).toBe(true);

      // Capsule stays strictly inside 420x232 even with dual screen-capture banner + AppForTurn button!
      const capsuleLayout = app.layout("id:capsule-view");
      expect(capsuleLayout).not.toBeNull();
      expect((capsuleLayout?.width ?? 0) <= CAPSULE_WINDOW_SIZE.width).toBe(true);
      expect((capsuleLayout?.height ?? 0) <= CAPSULE_WINDOW_SIZE.height).toBe(true);

      // Wait for the click guard badge to clear, then click Capsule "本轮免确认".
      await app.waitUntil(() => !app.shows("id:capsule-approval-guard-badge"));
      await app.press("id:capsule-approval-approve-app-for-turn");

      // Step 3 (2nd press_element("#2")) MUST execute automatically without another approval!
      // Next pending approval MUST be Step 4 (irreversible submit_element("#1")) with allowAppForTurn=false!
      await app.waitUntil(() =>
        UiBridge.getSnapshot().blocks.some(
          (b) =>
            b.meta?.metaType === "approval" &&
            b.meta.status === "pending" &&
            b.meta.toolName === "submit_element",
        ),
      );

      const apr2 = UiBridge.getSnapshot().blocks.find(
        (b) =>
          b.meta?.metaType === "approval" &&
          b.meta.status === "pending" &&
          b.meta.toolName === "submit_element",
      )!;
      const req2 = apr2.meta!.requestId!;
      expect(apr2.meta?.allowAppForTurn).toBe(false);

      // Verify both ApprovalCard and CapsuleView HIDE the AppForTurn button on irreversible submit_element!
      expect(app.shows(`id:approval-card-${req2}-approve-app-for-turn`)).toBe(false);
      expect(app.shows("id:capsule-approval-approve-app-for-turn")).toBe(false);

      // Approve submit_element once -> turn completes!
      await app.waitUntil(() => !app.shows("id:capsule-approval-guard-badge"));
      await app.press("id:capsule-approval-approve");

      await app.waitUntil(() =>
        UiBridge.getSnapshot().blocks.some(
          (b) => b.content.includes("本轮操控流程已完成") && b.completed,
        ),
      );

      // Verify total approval cards in this turn is strictly 2 (press_element #1 + submit_element),
      // proving the 2nd press_element skipped confirmation via AppForTurn lease!
      const approvalBlocks = UiBridge.getSnapshot().blocks.filter(
        (b) => b.meta?.metaType === "approval",
      );
      expect(approvalBlocks.length).toBe(2);
    } finally {
      overlayHighlight.set(null);
      clearScreenCapturePrivacyNotice();
      AgentBridge.resetTestRuntime();
    }
  });
}
