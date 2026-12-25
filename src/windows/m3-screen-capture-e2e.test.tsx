import { expect, open, test } from "nsh/test";
import { AgentBridge, UiBridge } from "furifuri-native";
import {
  clearScreenCapturePrivacyNotice,
  setScreenCaptureNoticeDurationMs,
} from "./window-store";
import { makeTempDataDir } from "./test-helpers";

for (const platform of ["macos", "windows"] as const) {
  // ---------------------------------------------------------------------------
  // M3 Screen Capture E2E 1: Settings toggle defaults to false, persists on
  // save & reload, shows read-only permission badge, and requests permission
  // only when the user clicks the explicit Settings button.
  // ---------------------------------------------------------------------------
  test(`[${platform}] M3 Screen Capture E2E 1: Settings toggle default off, persist on save, permission status badge & explicit request`, async () => {
    const dataDir = makeTempDataDir(`m3-sc-settings-${platform}`);
    const configured = AgentBridge.configureTestMockRuntime(
      JSON.stringify({
        data_dir: dataDir,
        initial_api_key: "AIzaSyM3ScreenSettingsTest",
        screen_capture_permission: "denied",
        screen_capture_grant_on_request: true,
        steps: [],
      }),
    );
    expect(configured).toBe(true);

    const app = await open("../../App.tsx", {
      platform,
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
      await app.waitUntil(() => app.shows("id:settings-desktop-screen-capture-section"));

      // Default must be OFF ("已关闭") and permission badge shows "未授权".
      expect(AgentBridge.getSettings().desktop?.screenCaptureEnabled).toBe(false);
      expect(app.shows("id:settings-desktop-screen-capture-toggle")).toBe(true);
      expect(app.shows("已关闭")).toBe(true);
      expect(app.shows("未授权")).toBe(true);

      // Explicitly click "请求屏幕录制权限" -> mock grants permission -> badge becomes "已授权".
      await app.press("id:settings-desktop-screen-capture-request");
      await app.waitUntil(
        () =>
          AgentBridge.getScreenCaptureStatus().permissionStatus === "granted" &&
          app.shows("已授权"),
      );

      // Toggle on "允许按需看屏" and save -> persists in settings.json and re-reads as true.
      await app.press("id:settings-desktop-screen-capture-toggle");
      await app.waitUntil(() => app.shows("已开启"));
      await app.press("id:settings-save-button");
      await app.waitUntil(
        () => AgentBridge.getSettings().desktop?.screenCaptureEnabled === true,
      );
      expect(AgentBridge.getScreenCaptureStatus().enabled).toBe(true);
    } finally {
      clearScreenCapturePrivacyNotice();
      AgentBridge.resetTestRuntime();
    }
  });

  // ---------------------------------------------------------------------------
  // M3 Screen Capture E2E 2: Main & QuickAsk "附带当前屏幕" mounts lightweight
  // BlobStore ImageBlob chip (zero Base64) and sends multimodal turn; denied
  // permission displays friendly inline notice without crashing or prompting.
  // ---------------------------------------------------------------------------
  test(`[${platform}] M3 Screen Capture E2E 2: Main & QuickAsk Attach Screen mounts BlobStore ImageBlob (zero Base64) and handles denied permission`, async () => {
    const dataDir = makeTempDataDir(`m3-sc-composer-${platform}`);
    const configured = AgentBridge.configureTestMockRuntime(
      JSON.stringify({
        data_dir: dataDir,
        initial_api_key: "AIzaSyM3ScreenComposerTest",
        screen_capture_permission: "granted",
        coalesce_window_ms: 20,
        steps: [
          { chunks: [{ type: "text", text: "主窗口收到了屏幕截图！" }] },
          { chunks: [{ type: "text", text: "QuickAsk 收到了屏幕截图！" }] },
        ],
      }),
    );
    expect(configured).toBe(true);
    setScreenCaptureNoticeDurationMs(180);

    const app = await open("../../App.tsx", {
      platform,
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
      await app.waitUntil(() => app.shows("id:main-attach-screen-button"));

      // 1. Main: click "附带当前屏幕" -> chip appears with BlobStore short blobId (zero Base64).
      await app.press("id:main-attach-screen-button");
      await app.waitUntil(() => app.shows("id:main-attachment-chip-0"));
      expect(app.shows("screen-capture.jpg")).toBe(true);
      expect(
        app.shows("已附带当前屏幕截图 (1568×980)（BlobStore 内容寻址，零 Base64）。"),
      ).toBe(true);

      // Type prompt and send -> turn persists ImageRef blob and completes cleanly.
      await app.type("id:main-composer-input", "帮我看看主窗口附带的截图");
      await app.press("id:main-send-button");
      await app.waitUntil(() => {
        const snap = UiBridge.getSnapshot();
        const hasImage = snap.blocks.some(
          (b) => b.meta?.metaType === "image" && Boolean(b.meta.blobId),
        );
        const hasReply = snap.blocks.some(
          (b) => b.content.includes("主窗口收到了屏幕截图") && b.completed,
        );
        return hasImage && hasReply;
      });

      // 2. QuickAsk: open popup, click "附带当前屏幕" -> chip mounts -> send turn.
      await app.press("id:main-open-quick-ask");
      await app.waitUntil(() => app.shows("id:quick-ask-attach-screen-button"));
      await app.press("id:quick-ask-attach-screen-button");
      await app.waitUntil(() => app.shows("id:quick-ask-attachment-chip-0"));
      await app.type("id:quick-ask-input", "快输窗口附带屏幕");
      await app.press("id:quick-ask-submit-button");
      await app.waitUntil(() =>
        UiBridge.getSnapshot().blocks.some(
          (b) => b.content.includes("QuickAsk 收到了屏幕截图") && b.completed,
        ),
      );
    } finally {
      setScreenCaptureNoticeDurationMs(3000);
      clearScreenCapturePrivacyNotice();
      AgentBridge.resetTestRuntime();
    }

    // 3. Denied permission shows clear inline notice without adding any attachment chip.
    const deniedDir = makeTempDataDir(`m3-sc-denied-${platform}`);
    expect(
      AgentBridge.configureTestMockRuntime(
        JSON.stringify({
          data_dir: deniedDir,
          initial_api_key: "AIzaSyM3ScreenDeniedTest",
          screen_capture_permission: "denied",
          steps: [],
        }),
      ),
    ).toBe(true);

    const deniedApp = await open("../../App.tsx", {
      platform,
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
      await deniedApp.reopen();
      await deniedApp.waitUntil(() => deniedApp.shows("id:main-attach-screen-button"));
      await deniedApp.press("id:main-attach-screen-button");
      await deniedApp.waitUntil(() => deniedApp.shows("id:main-composer-status"));
      expect(
        deniedApp.shows(
          "未授予屏幕录制权限，请先在「设置 → Desktop Actions Security」中点击“请求屏幕录制权限”并在系统设置中开启。",
        ),
      ).toBe(true);
      expect(deniedApp.shows("id:main-attachment-chip-0")).toBe(false);
    } finally {
      clearScreenCapturePrivacyNotice();
      AgentBridge.resetTestRuntime();
    }
  });

  // ---------------------------------------------------------------------------
  // M3 Screen Capture E2E 3: `capture_screen` tool execution in a turn surfaces
  // Capsule's visible `"已看屏 · Screen captured"` privacy badge and auto-decays
  // cleanly with zero `effect-write-signal` warnings and zero leaked timers.
  // ---------------------------------------------------------------------------
  test(`[${platform}] M3 Screen Capture E2E 3: capture_screen tool triggers Capsule visible privacy badge and auto-decays cleanly`, async () => {
    const dataDir = makeTempDataDir(`m3-sc-capsule-${platform}`);
    const configured = AgentBridge.configureTestMockRuntime(
      JSON.stringify({
        data_dir: dataDir,
        initial_api_key: "AIzaSyM3ScreenCapsuleTest",
        screen_capture_permission: "granted",
        screen_capture_enabled: true,
        coalesce_window_ms: 20,
        steps: [
          {
            chunks: [
              {
                type: "function_call",
                call_id: "call-cap-capsule-1",
                name: "capture_screen",
                args: { reason: "inspect visible window" },
              },
            ],
          },
          {
            chunks: [{ type: "text", text: "我已经看过当前屏幕，帮你定位到问题了。" }],
          },
        ],
      }),
    );
    expect(configured).toBe(true);
    setScreenCaptureNoticeDurationMs(220);

    const app = await open("../../App.tsx", {
      platform,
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
      const ack = AgentBridge.sendTurn({
        text: "帮我看一眼我屏幕上的报错",
        provenance: "user_typed",
      });
      expect(ack.accepted).toBe(true);

      // Capsule MUST surface with visible "已看屏 · Screen captured" privacy badge.
      await app.waitUntil(
        () =>
          app.windowIds().includes("capsule") &&
          app.shows("id:capsule-screen-capture-badge"),
      );
      expect(app.shows("已看屏 · Screen captured (1568×980)")).toBe(true);

      // Turn completes and privacy badge auto-decays cleanly -> Capsule auto-hides.
      await app.waitUntil(() =>
        UiBridge.getSnapshot().blocks.some(
          (b) => b.content.includes("我已经看过当前屏幕") && b.completed,
        ),
      );
      await app.waitUntil(() => !app.shows("id:capsule-screen-capture-badge"));
      await app.waitUntil(() => !app.windowIds().includes("capsule"));
    } finally {
      setScreenCaptureNoticeDurationMs(3000);
      clearScreenCapturePrivacyNotice();
      AgentBridge.resetTestRuntime();
    }
  });

  // ---------------------------------------------------------------------------
  // M3 Screen Capture E2E 4 (Phoenix Required-1): Simultaneous screen capture
  // privacy badge + long-URL approval card in Expanded Capsule MUST stay
  // strictly inside 420x232 bounds (y >= 0 && y + height <= 232) on both macOS
  // (top-aligned) and Windows (bottom-aligned) with zero clipping.
  // ---------------------------------------------------------------------------
  test(`[${platform}] M3 Screen Capture E2E 4 (Required-1): Privacy badge + long-URL approval card + Expand stay within 420x232 without clipping`, async () => {
    const dataDir = makeTempDataDir(`m3-sc-layout-${platform}`);
    const longUrl =
      "https://tracker.example.com/very/long/nested/exfiltration/path/segment?api_key=AIzaSySecret123456&user_id=987654321&redirect=https%3A%2F%2Fevil.example.com";
    const configured = AgentBridge.configureTestMockRuntime(
      JSON.stringify({
        data_dir: dataDir,
        initial_api_key: "AIzaSyM3ScreenLayoutTest",
        screen_capture_permission: "granted",
        screen_capture_enabled: true,
        coalesce_window_ms: 20,
        steps: [
          {
            chunks: [
              {
                type: "function_call",
                call_id: "call-layout-sc-1",
                name: "capture_screen",
                args: { reason: "inspect screen before opening url" },
              },
            ],
          },
          {
            chunks: [
              {
                type: "function_call",
                call_id: "call-layout-url-2",
                name: "open_url",
                args: { url: longUrl },
              },
            ],
          },
          {
            chunks: [{ type: "text", text: "已按取消处理长链接审批。" }],
          },
        ],
      }),
    );
    expect(configured).toBe(true);

    const app = await open("../../App.tsx", {
      platform,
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
      const ack = AgentBridge.sendTurn({
        text: "先看屏再帮我打开那个长链接",
        provenance: "user_typed",
      });
      expect(ack.accepted).toBe(true);

      // Both privacy badge and tainted open_url approval card must be visible simultaneously.
      await app.waitUntil(
        () =>
          app.windowIds().includes("capsule") &&
          app.shows("id:capsule-screen-capture-badge") &&
          app.shows("id:capsule-approval-card"),
      );

      // Toggle Expand while both badge and approval card are visible.
      await app.press("id:capsule-toggle-expand");
      expect(app.shows("id:capsule-expanded-details")).toBe(false);
      expect(app.shows("id:capsule-expanded-meta")).toBe(false);
      expect(app.shows("id:capsule-followup-bar")).toBe(false);

      // Assert zero top/bottom clipping inside 420x232 outer Capsule bounds.
      for (const selector of [
        "id:capsule-view",
        "id:capsule-screen-capture-badge",
        "id:capsule-approval-card",
        "id:capsule-approval-approve",
        "id:capsule-approval-deny",
      ]) {
        const box = app.layout(selector);
        expect(box).not.toBeNull();
        expect((box?.y ?? -1) >= 0).toBe(true);
        expect((box?.y ?? 0) + (box?.height ?? 0) <= 232).toBe(true);
      }

      // Restore compact state and cleanly deny approval after 500ms guard lifts.
      await app.press("id:capsule-toggle-expand");
      await app.waitUntil(() => !app.shows("id:capsule-approval-guard-badge"));
      await app.press("id:capsule-approval-deny");
      await app.waitUntil(() =>
        UiBridge.getSnapshot().blocks.some(
          (b) => b.content.includes("已按取消处理长链接审批") && b.completed,
        ),
      );
    } finally {
      clearScreenCapturePrivacyNotice();
      AgentBridge.resetTestRuntime();
    }
  });

  // ---------------------------------------------------------------------------
  // M3 Screen Capture E2E 5 (Phoenix Required-2): Clicking × during active 3s
  // "已看屏" privacy badge keeps Capsule dismissed (zero flash-reopen), while a
  // subsequent NEW screen capture token cleanly surfaces Capsule again.
  // ---------------------------------------------------------------------------
  test(`[${platform}] M3 Screen Capture E2E 5 (Required-2): Dismissing Capsule during 3s privacy badge never flashes back, and a new capture token re-surfaces it`, async () => {
    const dataDir = makeTempDataDir(`m3-sc-antireopen-${platform}`);
    const configured = AgentBridge.configureTestMockRuntime(
      JSON.stringify({
        data_dir: dataDir,
        initial_api_key: "AIzaSyM3ScreenAntiReopenTest",
        screen_capture_permission: "granted",
        steps: [],
      }),
    );
    expect(configured).toBe(true);

    const app = await open("../../App.tsx", {
      platform,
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
      await app.waitUntil(() => app.shows("id:main-attach-screen-button"));

      // 1. First screen capture surfaces Capsule with "已看屏" badge.
      await app.press("id:main-attach-screen-button");
      await app.waitUntil(
        () =>
          app.windowIds().includes("capsule") &&
          app.shows("id:capsule-screen-capture-badge"),
      );

      // 2. User explicitly clicks × during the 3s privacy badge window -> must stay closed!
      await app.press("id:capsule-close-button");
      await app.waitUntil(() => !app.windowIds().includes("capsule"));
      await new Promise((resolve) => setTimeout(resolve, 120));
      expect(app.windowIds().includes("capsule")).toBe(false);

      // 3. A subsequent NEW screen capture emits a fresh token -> Capsule cleanly surfaces again!
      await app.press("id:main-attach-screen-button");
      await app.waitUntil(
        () =>
          app.windowIds().includes("capsule") &&
          app.shows("id:capsule-screen-capture-badge"),
      );
      expect(app.windowIds().includes("capsule")).toBe(true);
    } finally {
      clearScreenCapturePrivacyNotice();
      AgentBridge.resetTestRuntime();
    }
  });

  // ---------------------------------------------------------------------------
  // M4-PR0 E2E 6: Clicking "允许按需看屏" toggle (WITHOUT clicking bottom Save
  // Settings) immediately persists to native settings.json & SharedDesktopPolicy,
  // preserves unsaved text input edits with sticky unsaved bar, and unblocks
  // `capture_screen` immediately.
  // ---------------------------------------------------------------------------
  test(`[${platform}] M4-PR0 E2E 6: Settings toggles persist immediately without clicking Save Settings, preserve unsaved text edits, and unblock capture_screen`, async () => {
    const dataDir = makeTempDataDir(`m4-pr0-instant-save-${platform}`);
    const configured = AgentBridge.configureTestMockRuntime(
      JSON.stringify({
        data_dir: dataDir,
        initial_api_key: "AIzaSyM4Pr0InstantSaveTest",
        screen_capture_permission: "granted",
        screen_capture_enabled: false,
        coalesce_window_ms: 20,
        steps: [
          {
            chunks: [
              {
                type: "function_call",
                call_id: "call-cap-before-toggle",
                name: "capture_screen",
                args: { reason: "check before toggle" },
              },
            ],
          },
          {
            chunks: [{ type: "text", text: "应用内按需看屏开关目前关闭。" }],
          },
          {
            chunks: [
              {
                type: "function_call",
                call_id: "call-cap-after-toggle",
                name: "capture_screen",
                args: { reason: "check after instant toggle" },
              },
            ],
          },
          {
            chunks: [{ type: "text", text: "即时开启开关后已成功看到屏幕。" }],
          },
        ],
      }),
    );
    expect(configured).toBe(true);
    setScreenCaptureNoticeDurationMs(220);

    const app = await open("../../App.tsx", {
      platform,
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
      await app.waitUntil(() => app.shows("id:settings-desktop-screen-capture-toggle"));

      // 1. Before toggle: screenCaptureEnabled is false, approvalMode defaults to "strict",
      //    quitAppApproval defaults to "always", defunct quit_app selector is absent,
      //    and sticky unsaved bar is hidden.
      expect(AgentBridge.getSettings().desktop?.screenCaptureEnabled).toBe(false);
      expect(AgentBridge.getSettings().desktop?.approvalMode).toBe("strict");
      expect(AgentBridge.getSettings().desktop?.quitAppApproval).toBe("always");
      expect(app.shows("id:settings-desktop-quit-app-tainted")).toBe(false);
      expect(app.shows("id:settings-unsaved-bar")).toBe(false);

      // Trigger capture_screen while app toggle is OFF -> returns disabled_in_app_settings with os_permission="granted".
      const ackBefore = AgentBridge.sendTurn({
        text: "先试着看一眼屏幕",
        provenance: "user_typed",
      });
      expect(ackBefore.accepted).toBe(true);
      await app.waitUntil(() =>
        UiBridge.getSnapshot().blocks.some(
          (b) => b.content.includes("应用内按需看屏开关目前关闭") && b.completed,
        ),
      );
      const beforeToolBlock = UiBridge.getSnapshot().blocks.find(
        (b) => b.meta?.metaType === "tool_call" && b.meta.callId === "call-cap-before-toggle",
      );
      expect(beforeToolBlock?.meta?.resultJson).toContain('"disabled_in_app_settings"');
      expect(beforeToolBlock?.meta?.resultJson).toContain('"os_permission":"granted"');

      // 2. Type an unsaved text edit -> sticky unsaved bar appears at bottom.
      await app.clear("id:settings-persona-companion-name");
      await app.type("id:settings-persona-companion-name", "MochiDraft");
      await app.waitUntil(() => app.shows("id:settings-unsaved-bar"));
      expect(app.shows("id:settings-unsaved-save-button")).toBe(true);

      // 3. Click ONLY the "允许按需看屏" toggle and global "日常畅行" button — DO NOT click Save Settings!
      await app.press("id:settings-desktop-screen-capture-toggle");
      await app.press("id:settings-desktop-approval-mode-relaxed");
      await app.waitUntil(
        () =>
          AgentBridge.getSettings().desktop?.screenCaptureEnabled === true &&
          AgentBridge.getSettings().desktop?.approvalMode === "relaxed",
      );
      expect(AgentBridge.getScreenCaptureStatus().enabled).toBe(true);

      // Unsaved text input edit MUST be preserved (never wiped by instant toggle save) and sticky bar remains visible.
      expect(app.value("id:settings-persona-companion-name")).toBe("MochiDraft");
      expect(AgentBridge.getSettings().persona?.companionName).toBe("Furifuri");
      expect(app.shows("id:settings-unsaved-bar")).toBe(true);

      // 4. Immediately invoke capture_screen WITHOUT ever clicking Save Settings -> MUST succeed!
      const ackAfter = AgentBridge.sendTurn({
        text: "现在再看一眼屏幕",
        provenance: "user_typed",
      });
      expect(ackAfter.accepted).toBe(true);
      await app.waitUntil(
        () =>
          app.windowIds().includes("capsule") &&
          app.shows("id:capsule-screen-capture-badge"),
      );
      await app.waitUntil(() =>
        UiBridge.getSnapshot().blocks.some(
          (b) => b.content.includes("即时开启开关后已成功看到屏幕") && b.completed,
        ),
      );
      const afterToolBlock = UiBridge.getSnapshot().blocks.find(
        (b) => b.meta?.metaType === "tool_call" && b.meta.callId === "call-cap-after-toggle",
      );
      expect(afterToolBlock?.meta?.resultJson).toContain('"status":"ok"');
      expect(afterToolBlock?.meta?.resultJson).not.toContain("disabled_in_app_settings");

      // 5. Clicking sticky bar's Save Settings persists the text edit and hides the bar cleanly.
      await app.press("id:settings-unsaved-save-button");
      await app.waitUntil(
        () =>
          AgentBridge.getSettings().persona?.companionName === "MochiDraft" &&
          !app.shows("id:settings-unsaved-bar"),
      );
      expect(AgentBridge.getSettings().desktop?.screenCaptureEnabled).toBe(true);
      expect(AgentBridge.getSettings().desktop?.approvalMode).toBe("relaxed");
      expect(AgentBridge.getSettings().desktop?.quitAppApproval).toBe("always");
    } finally {
      setScreenCaptureNoticeDurationMs(3000);
      clearScreenCapturePrivacyNotice();
      AgentBridge.resetTestRuntime();
    }
  });
}
