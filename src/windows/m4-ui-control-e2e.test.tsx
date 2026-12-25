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
                    snapshot_id: "ax-mock-1",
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
            // Turn 2: read_ui -> submit_element(#1) -> deny -> Overlay clears
            {
              chunks: [
                {
                  type: "function_call",
                  call_id: "call-m4-read-ui-2",
                  name: "read_ui",
                  args: {},
                },
              ],
            },
            {
              chunks: [
                {
                  type: "function_call",
                  call_id: "call-m4-submit-deny",
                  name: "submit_element",
                  args: {
                    snapshot_id: "ax-mock-1",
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
                  args: { snapshot_id: "ax-mock-1", element_id: "#2" },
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
                  args: { snapshot_id: "ax-mock-1", element_id: "#2" },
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
                  args: { snapshot_id: "ax-mock-1", element_id: "#1" },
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
      expect(apr1.meta?.summary).toContain("Safari");
      expect(apr1.meta?.summary).toContain("Reload");
      expect(apr1.meta?.summary).not.toContain("快照不可用");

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
      expect(apr2.meta?.summary).toContain("Safari");
      expect(apr2.meta?.summary).toContain("Address and Search");
      expect(apr2.meta?.summary).not.toContain("无有效前台");
      expect(apr2.meta?.summary).not.toContain("前沿");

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

  // ---------------------------------------------------------------------------
  // M5-PR0 E2E 5: Two-tier global confirmation mode (`strict` / `relaxed`)
  // instant-save persistence + restart reload echo + optional "外链始终确认"
  // toggle + legacy JSON compatibility + run_ui_sequence 0-prompt native vs
  // 1-card external-content app verification
  // ---------------------------------------------------------------------------
  test(`[${os}] M5-PR0 E2E 5: Global approval mode strict/relaxed persists across reload, hides defunct dropdowns, and gates run_ui_sequence by external-content source`, async () => {
    const dataDir = makeTempDataDir(`m5-pr0-tiers-seq-${os}`);
    const calcSnapshot = {
      snapshot_id: "ax-calc-e2e",
      pid: 5151,
      app_name: "Calculator",
      bundle_id: "com.apple.calculator",
      window_title: "Calculator",
      window_frame: { x: 100, y: 100, width: 300, height: 420 },
      truncated: false,
      elapsed_ms: 4,
      elements: [
        {
          element_id: "#1",
          role: "AXButton",
          subrole: null,
          label: "1",
          value: null,
          placeholder: null,
          frame: { x: 120, y: 300, width: 48, height: 48 },
          enabled: true,
          focused: false,
          is_secure: false,
          is_editable: false,
          in_web_area: false,
          actions: ["AXPress"],
        },
        {
          element_id: "#2",
          role: "AXButton",
          subrole: null,
          label: "+",
          value: null,
          placeholder: null,
          frame: { x: 220, y: 300, width: 48, height: 48 },
          enabled: true,
          focused: false,
          is_secure: false,
          is_editable: false,
          in_web_area: false,
          actions: ["AXPress"],
        },
        {
          element_id: "#3",
          role: "AXButton",
          subrole: null,
          label: "=",
          value: null,
          placeholder: null,
          frame: { x: 220, y: 360, width: 48, height: 48 },
          enabled: true,
          focused: false,
          is_secure: false,
          is_editable: false,
          in_web_area: false,
          actions: ["AXPress"],
        },
      ],
    };

    expect(
      AgentBridge.configureTestMockRuntime(
        JSON.stringify({
          data_dir: dataDir,
          initial_api_key: "AIzaSyM5Pr0TiersSeqKey",
          ax_permission: "granted",
          ax_read_enabled: true,
          ui_control_enabled: true,
          ax_snapshot: calcSnapshot,
          coalesce_window_ms: 20,
          steps: [
            // Turn 1 (in `relaxed` mode on local native Calculator):
            // read_ui -> run_ui_sequence (1, +, 1, =) executes with ZERO approval cards!
            {
              chunks: [
                {
                  type: "function_call",
                  call_id: "call-m5-calc-read",
                  name: "read_ui",
                  args: {},
                },
              ],
            },
            {
              chunks: [
                {
                  type: "function_call",
                  call_id: "call-m5-calc-seq",
                  name: "run_ui_sequence",
                  args: {
                    snapshot_id: "ax-calc-e2e",
                    steps: [
                      { action: "press_element", element_id: "#1" },
                      { action: "press_element", element_id: "#2" },
                      { action: "press_element", element_id: "#1" },
                      { action: "press_element", element_id: "#3" },
                    ],
                  },
                },
              ],
            },
            {
              chunks: [{ type: "text", text: "已在计算器上连续完成 1+1=。" }],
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
      await app.reopen();
      await app.press("id:main-toggle-settings");
      await app.waitUntil(() => app.shows("id:settings-desktop-approval-mode-strict"));

      // 1. Defaults to `strict`, defunct open_app/quit_app selectors are gone, one-line explanation is visible.
      expect(AgentBridge.getSettings().desktop?.approvalMode).toBe("strict");
      expect(AgentBridge.getSettings().desktop?.openUrlApproval).toBe("tainted");
      expect(app.shows("id:settings-desktop-open-app-always")).toBe(false);
      expect(app.shows("id:settings-desktop-quit-app-always")).toBe(false);
      expect(app.shows("日常畅行")).toBe(true);
      expect(app.shows("外链始终确认")).toBe(true);

      // 1b. [Required-3] Legacy openAppApproval="always" MUST be preserved when toggling
      //     global approvalMode in SettingsPanel (never silently overwritten to "tainted")!
      const currentSettings = AgentBridge.getSettings();
      await AgentBridge.saveSettings({
        ...currentSettings,
        desktop: {
          approvalMode: "strict",
          openAppApproval: "always",
          openUrlApproval: "tainted",
          quitAppApproval: "always",
          screenCaptureEnabled: currentSettings.desktop?.screenCaptureEnabled ?? false,
          axReadEnabled: currentSettings.desktop?.axReadEnabled ?? true,
          uiControlEnabled: currentSettings.desktop?.uiControlEnabled ?? true,
        },
      });
      await app.window("main").pressClose();
      await app.reopen();
      await app.waitUntil(() => app.shows("id:settings-desktop-approval-mode-strict"));
      expect(AgentBridge.getSettings().desktop?.openAppApproval).toBe("always");

      // 2. Switch to `relaxed` and toggle "外链始终确认" ON -> instant-save, zero unsaved bar,
      //    AND legacy `openAppApproval: "always"` MUST remain intact!
      await app.press("id:settings-desktop-approval-mode-relaxed");
      await app.press("id:settings-desktop-open-url-always-toggle");
      await app.waitUntil(
        () =>
          AgentBridge.getSettings().desktop?.approvalMode === "relaxed" &&
          AgentBridge.getSettings().desktop?.openUrlApproval === "always",
      );
      expect(AgentBridge.getSettings().desktop?.openAppApproval).toBe("always");
      expect(app.shows("id:settings-unsaved-bar")).toBe(false);

      // 3. Re-hydrate from persisted disk state in the SAME dataDir -> reload echoes `relaxed`,
      //    `openUrlApproval: "always"`, AND preserved `openAppApproval: "always"`!
      await app.window("main").pressClose();
      await app.reopen();
      await app.waitUntil(() => app.shows("id:settings-desktop-approval-mode-relaxed"));
      expect(AgentBridge.getSettings().desktop?.approvalMode).toBe("relaxed");
      expect(AgentBridge.getSettings().desktop?.openUrlApproval).toBe("always");
      expect(AgentBridge.getSettings().desktop?.openAppApproval).toBe("always");

      // 4. Close settings and run Calculator `run_ui_sequence` in `relaxed` mode -> 0 approval cards!
      await app.press("id:main-toggle-settings");
      AgentBridge.sendTurn({
        text: "帮我用计算器算 1+1",
        provenance: "user_typed",
      });

      await app.waitUntil(() =>
        UiBridge.getSnapshot().blocks.some(
          (b) => b.content.includes("已在计算器上连续完成 1+1=") && b.completed,
        ),
      );
      const seqToolBlock = UiBridge.getSnapshot().blocks.find(
        (b) =>
          b.meta?.metaType === "tool_call" &&
          b.meta.toolName === "run_ui_sequence",
      );
      expect(seqToolBlock?.meta?.resultJson).toContain('"ok":true');
      expect(seqToolBlock?.meta?.resultJson).toContain('"total_steps":4');
      const approvalBlocks = UiBridge.getSnapshot().blocks.filter(
        (b) => b.meta?.metaType === "approval",
      );
      expect(approvalBlocks.length).toBe(0);
    } finally {
      overlayHighlight.set(null);
      clearScreenCapturePrivacyNotice();
      AgentBridge.resetTestRuntime();
    }
  });

  // ---------------------------------------------------------------------------
  // M5-PR0 E2E 6: External-content app (Safari) run_ui_sequence in `relaxed`
  // mode STILL prompts a single batch approval card whose summary carries the
  // real turn-owned snapshot app name, element labels, and step chain (never
  // degrading to "快照不可用")!
  // ---------------------------------------------------------------------------
  test(`[${os}] M5-PR0 E2E 6: External-content Safari run_ui_sequence in relaxed mode prompts 1 batch card with real context-aware summary`, async () => {
    const dataDir = makeTempDataDir(`m5-pr0-safari-seq-summary-${os}`);
    expect(
      AgentBridge.configureTestMockRuntime(
        JSON.stringify({
          data_dir: dataDir,
          initial_api_key: "AIzaSyM5Pr0SafariSeqKey",
          ax_permission: "granted",
          ax_read_enabled: true,
          ui_control_enabled: true,
          approval_mode: "relaxed",
          coalesce_window_ms: 20,
          steps: [
            {
              chunks: [
                {
                  type: "function_call",
                  call_id: "call-m5-safari-read",
                  name: "read_ui",
                  args: {},
                },
              ],
            },
            {
              chunks: [
                {
                  type: "function_call",
                  call_id: "call-m5-safari-seq",
                  name: "run_ui_sequence",
                  args: {
                    snapshot_id: "ax-mock-1",
                    steps: [
                      {
                        action: "focus_and_type",
                        element_id: "#1",
                        text: "furifuri",
                      },
                      { action: "press_element", element_id: "#2" },
                    ],
                  },
                },
              ],
            },
            {
              chunks: [{ type: "text", text: "Safari 批量操作已确认完成。" }],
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
      await app.reopen();
      AgentBridge.sendTurn({
        text: "在 Safari 中输入 furifuri 并刷新",
        provenance: "user_typed",
      });

      await app.waitUntil(() =>
        UiBridge.getSnapshot().blocks.some(
          (b) =>
            b.meta?.metaType === "approval" &&
            b.meta.status === "pending" &&
            b.meta.toolName === "run_ui_sequence",
        ),
      );

      const apr = UiBridge.getSnapshot().blocks.find(
        (b) =>
          b.meta?.metaType === "approval" &&
          b.meta.status === "pending" &&
          b.meta.toolName === "run_ui_sequence",
      )!;
      expect(apr.meta?.targetAppLabel).toBe("Safari");
      expect(apr.meta?.summary).toContain("共 2 步");
      expect(apr.meta?.summary).toContain("Safari");
      expect(apr.meta?.summary).toContain("Address and Search");
      expect(apr.meta?.summary).toContain("Reload");
      expect(apr.meta?.summary).not.toContain("快照不可用");

      AgentBridge.resolveApproval({
        requestId: apr.meta!.requestId!,
        approved: true,
        reason: null,
      });

      await app.waitUntil(() =>
        UiBridge.getSnapshot().blocks.some(
          (b) => b.content.includes("Safari 批量操作已确认完成") && b.completed,
        ),
      );
      const seqBlock = UiBridge.getSnapshot().blocks.find(
        (b) =>
          b.meta?.metaType === "tool_call" &&
          b.meta.toolName === "run_ui_sequence",
      );
      expect(seqBlock?.meta?.resultJson).toContain('"ok":true');
    } finally {
      overlayHighlight.set(null);
      clearScreenCapturePrivacyNotice();
      AgentBridge.resetTestRuntime();
    }
  });
}
