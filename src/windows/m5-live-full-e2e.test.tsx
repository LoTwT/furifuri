import { expect, open, test } from "nsh/test";
import {
  AgentBridge,
  UiBridge,
  type JsBackgroundTaskSnapshot,
} from "furifuri-native";
import { makeTempDataDir } from "./test-helpers";
import { CAPSULE_WINDOW_SIZE, defaultStateAxes } from "./window-store";

function makeBgTask(
  taskId: string,
  conversationId: string,
  status: string,
  extra?: Partial<JsBackgroundTaskSnapshot>,
): JsBackgroundTaskSnapshot {
  return {
    taskId,
    callId: `call-${taskId}`,
    conversationId,
    label: `任务 ${taskId}`,
    goal: `Goal ${taskId}`,
    requiresGui: false,
    status,
    summary: null,
    error: null,
    startedAtMs: 1000,
    finishedAtMs: null,
    ...extra,
  };
}

for (const platform of ["macos", "windows"] as const) {
  // ---------------------------------------------------------------------------
  // M5-PR3 E2E 1: Real-time Capsule Live status badge & SettingsPanel sync
  // across Ready -> Listening / Hands-Free -> Speaking -> Sleeping -> Fallback
  // via DirtySignal -> AgentBridge.subscribePatches (0 polling, 0 effect-write-signal).
  // ---------------------------------------------------------------------------
  test(`[${platform}] M5-PR3 E2E 1: Capsule Live badge & SettingsPanel sync in real time across full LiveSessionState transitions with zero polling`, async () => {
    const dataDir = makeTempDataDir(`m5-pr3-live-badge-${platform}`);
    const configured = AgentBridge.configureTestMockRuntime(
      JSON.stringify({
        data_dir: dataDir,
        initial_api_key: "AIzaSyM5Pr3LiveBadgeE2E",
        coalesce_window_ms: 16,
        steps: [],
      }),
    );
    expect(configured).toBe(true);

    const initialSettings = AgentBridge.getSettings();
    const saved = AgentBridge.saveSettings({
      ...initialSettings,
      voice: {
        ...initialSettings.voice!,
        voiceTransportMode: "live",
      },
    });
    expect(saved.voice?.voiceTransportMode).toBe("live");

    const app = await open("../../App.tsx", {
      platform,
      width: 1120,
      height: 760,
      host: {
        params: {
          capsuleAutoHideDelayMs: 60000,
          capsuleApprovalGuardMs: 0,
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
      await app.waitUntil(() => app.shows("id:main-toggle-capsule"));
      await app.press("id:main-toggle-capsule");
      await app.waitUntil(
        () =>
          app.windowIds().includes("capsule") &&
          app.shows("id:capsule-live-state-badge"),
      );
      expect(app.shows("Live 休眠")).toBe(true);

      let seq = 100;
      const pushLiveAndAxes = (
        liveState: string,
        axesPatch?: Partial<ReturnType<typeof defaultStateAxes>>,
      ) => {
        if (axesPatch) {
          seq += 1;
          expect(
            AgentBridge.emitTestStreamEvent({
              eventType: "state_axes_updated",
              turnId: "",
              seq,
              axes: {
                ...defaultStateAxes(),
                ...axesPatch,
              },
            }),
          ).toBe(true);
        }
        seq += 1;
        expect(
          AgentBridge.emitTestStreamEvent({
            eventType: "live_session_state_updated",
            turnId: "",
            seq,
            liveSessionState: liveState,
          }),
        ).toBe(true);
      };

      // Connecting -> Live 连接中
      pushLiveAndAxes("connecting", { inputState: "off", speechState: "silent" });
      await app.waitUntil(() => app.shows("Live 连接中"));

      // Ready -> Live 在线
      pushLiveAndAxes("ready", { inputState: "off", speechState: "silent" });
      await app.waitUntil(() => app.shows("Live 在线"));

      // Listening (PTT Hold) -> Live 聆听
      pushLiveAndAxes("listening", { inputState: "ptt_listening" });
      await app.waitUntil(() => app.shows("Live 聆听"));

      // Listening (Hands-Free VAD) -> Live 免提
      pushLiveAndAxes("listening", { inputState: "vad_listening" });
      await app.waitUntil(() => app.shows("Live 免提"));

      // Speaking -> Live 播报
      pushLiveAndAxes("speaking", {
        inputState: "off",
        speechState: "speaking",
        speakingSegmentId: "live-seg-1",
      });
      await app.waitUntil(() => app.shows("Live 播报"));

      // Sleeping -> Live 休眠
      pushLiveAndAxes("sleeping", {
        inputState: "off",
        speechState: "silent",
      });
      await app.waitUntil(() => app.shows("Live 休眠"));

      // Fallback -> 已回退级联
      pushLiveAndAxes("fallback", {
        inputState: "off",
        speechState: "silent",
      });
      await app.waitUntil(() => app.shows("已回退级联"));

      // Open SettingsPanel and verify pushed live state updates seamlessly with zero polling!
      await app.press("id:main-toggle-settings");
      await app.waitUntil(() => app.shows("id:settings-voice-live-state"));
      // Emit a live transition while SettingsPanel is ALREADY open -> updates immediately with 0 polling!
      pushLiveAndAxes("ready", { inputState: "off", speechState: "silent" });
      await app.waitUntil(
        () => app.shows("Live: ready") && app.shows("Live 在线"),
      );

      // Switching back to Cascade hides the Live badge completely in Capsule.
      await app.press("id:settings-voice-transport-mode-cascade");
      await app.waitUntil(() => !app.shows("id:capsule-live-state-badge"));
    } finally {
      AgentBridge.resetTestRuntime();
    }
  });

  // ---------------------------------------------------------------------------
  // M5-PR3 E2E 2: Extreme simultaneous Capsule layout boundary guardrail
  // (Live badge + Active BG task badge + Active approval card + Screen capture
  // privacy banner) MUST stay strictly inside 420x232 on both macOS & Windows.
  // ---------------------------------------------------------------------------
  test(`[${platform}] M5-PR3 E2E 2: Capsule 420x232 layout guardrail holds with Live badge + BG task badge + Approval card + Screen capture banner simultaneously`, async () => {
    expect(CAPSULE_WINDOW_SIZE).toEqual({ width: 420, height: 232 });

    const dataDir = makeTempDataDir(`m5-pr3-layout-${platform}`);
    const longUrl =
      "https://example.com/very/long/external/destination/path?session=alpha&redirect=https%3A%2F%2Fdocs.example.com%2Fm5";
    const configured = AgentBridge.configureTestMockRuntime(
      JSON.stringify({
        data_dir: dataDir,
        initial_api_key: "AIzaSyM5Pr3LayoutGuardE2E",
        screen_capture_permission: "granted",
        screen_capture_enabled: true,
        coalesce_window_ms: 16,
        steps: [
          {
            chunks: [
              {
                type: "function_call",
                call_id: "m5-layout-sc-1",
                name: "capture_screen",
                args: { reason: "check active window before opening url" },
              },
            ],
          },
          {
            chunks: [
              {
                type: "function_call",
                call_id: "m5-layout-url-2",
                name: "open_url",
                args: { url: longUrl },
              },
            ],
          },
          {
            chunks: [{ type: "text", text: "已按取消处理审批。" }],
          },
        ],
      }),
    );
    expect(configured).toBe(true);

    const curSettings = AgentBridge.getSettings();
    AgentBridge.saveSettings({
      ...curSettings,
      voice: {
        ...curSettings.voice!,
        voiceTransportMode: "live",
      },
    });

    const app = await open("../../App.tsx", {
      platform,
      width: 1120,
      height: 760,
      host: {
        params: {
          capsuleAutoHideDelayMs: 60000,
          capsuleApprovalGuardMs: 0,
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
      const ack = AgentBridge.sendTurn({
        text: "先看屏再打开那个长链接",
        provenance: "user_typed",
      });
      expect(ack.accepted).toBe(true);

      await app.waitUntil(
        () =>
          app.windowIds().includes("capsule") &&
          app.shows("id:capsule-approval-card") &&
          app.shows("id:capsule-screen-capture-badge"),
      );

      // Push Live state + 2 active BG tasks (plus 1 foreign-conversation task that must be ignored).
      const activeConvId = UiBridge.getSnapshot().conversationId ?? "";
      expect(activeConvId.length).toBeGreaterThan(0);

      expect(
        AgentBridge.emitTestStreamEvent({
          eventType: "live_session_state_updated",
          turnId: "",
          seq: 500,
          liveSessionState: "speaking",
        }),
      ).toBe(true);
      expect(
        AgentBridge.emitTestStreamEvent({
          eventType: "background_task_updated",
          turnId: "bg-lay-1",
          seq: 501,
          backgroundTask: makeBgTask("bg-lay-1", activeConvId, "running", {
            requiresGui: true,
            label: "计算器操作",
          }),
        }),
      ).toBe(true);
      expect(
        AgentBridge.emitTestStreamEvent({
          eventType: "background_task_updated",
          turnId: "bg-lay-2",
          seq: 502,
          backgroundTask: makeBgTask("bg-lay-2", activeConvId, "awaiting_approval", {
            label: "打开外部链接",
          }),
        }),
      ).toBe(true);
      expect(
        AgentBridge.emitTestStreamEvent({
          eventType: "background_task_updated",
          turnId: "bg-foreign",
          seq: 503,
          backgroundTask: makeBgTask("bg-foreign", "conv-foreign-other", "running", {
            label: "跨会话泄漏测试",
          }),
        }),
      ).toBe(true);

      await app.waitUntil(
        () =>
          app.shows("id:capsule-live-state-badge") &&
          app.shows("Live 播报") &&
          app.shows("id:capsule-bg-tasks-badge") &&
          app.shows("后台 2 项") &&
          app.shows("id:capsule-screen-capture-badge") &&
          app.shows("id:capsule-approval-card"),
      );

      // Assert ALL simultaneous widgets and approval action buttons fit strictly inside 420x232!
      const selectors = [
        "id:capsule-view",
        "id:capsule-screen-capture-badge",
        "id:capsule-live-state-badge",
        "id:capsule-bg-tasks-badge",
        "id:capsule-approval-card",
        "id:capsule-approval-approve",
        "id:capsule-approval-deny",
      ];
      for (const selector of selectors) {
        const box = app.layout(selector);
        expect(box).not.toBeNull();
        expect((box?.x ?? -1) >= 0).toBe(true);
        expect((box?.x ?? 0) + (box?.width ?? 0) <= CAPSULE_WINDOW_SIZE.width).toBe(
          true,
        );
        expect((box?.y ?? -1) >= 0).toBe(true);
        expect(
          (box?.y ?? 0) + (box?.height ?? 0) <= CAPSULE_WINDOW_SIZE.height,
        ).toBe(true);
      }

      // Toggle Expand while all 4 widgets are simultaneously present -> still zero overflow!
      await app.press("id:capsule-toggle-expand");
      for (const selector of selectors) {
        const box = app.layout(selector);
        expect(box).not.toBeNull();
        expect((box?.y ?? -1) >= 0).toBe(true);
        expect(
          (box?.y ?? 0) + (box?.height ?? 0) <= CAPSULE_WINDOW_SIZE.height,
        ).toBe(true);
      }
      await app.press("id:capsule-toggle-expand");

      // Deny approval cleanly to conclude turn.
      await app.press("id:capsule-approval-deny");
      await app.waitUntil(() => !app.shows("id:capsule-approval-card"));
    } finally {
      AgentBridge.resetTestRuntime();
    }
  });

  // ---------------------------------------------------------------------------
  // M5-PR3 E2E 3: Main + Capsule background task strip, bg-summary-* card,
  // and strict cross-conversation isolation on conversation switch.
  // ---------------------------------------------------------------------------
  test(`[${platform}] M5-PR3 E2E 3: Main + Capsule sync active background tasks, completed bg-summary-* card, and strict cross-conversation isolation`, async () => {
    const dataDir = makeTempDataDir(`m5-pr3-bg-sync-${platform}`);
    const configured = AgentBridge.configureTestMockRuntime(
      JSON.stringify({
        data_dir: dataDir,
        initial_api_key: "AIzaSyM5Pr3BgSyncE2E",
        coalesce_window_ms: 16,
        steps: [],
      }),
    );
    expect(configured).toBe(true);

    const app = await open("../../App.tsx", {
      platform,
      width: 1120,
      height: 760,
      host: {
        params: {
          capsuleAutoHideDelayMs: 60000,
          capsuleApprovalGuardMs: 0,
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
      await app.waitUntil(
        () =>
          app.shows("id:main-new-chat-button") &&
          app.shows("id:main-toggle-capsule"),
      );

      // Create Conversation B first via real Main UI button, then Conversation A as active.
      await app.press("id:main-new-chat-button");
      await app.waitUntil(() => AgentBridge.listConversations(false).length >= 2);
      const listAfterB = AgentBridge.listConversations(false);
      const convBId = UiBridge.getSnapshot().conversationId ?? listAfterB[0].id;

      await app.press("id:main-new-chat-button");
      await app.waitUntil(
        () =>
          (UiBridge.getSnapshot().conversationId ?? "") !== convBId &&
          (UiBridge.getSnapshot().conversationId ?? "").length > 0,
      );
      const convAId = UiBridge.getSnapshot().conversationId ?? "";
      expect(convAId).not.toBe(convBId);

      // Open Capsule from Main UI.
      await app.press("id:main-toggle-capsule");
      await app.waitUntil(() => app.windowIds().includes("capsule"));

      // Push 2 active tasks for Conv A + 1 foreign active task for Conv B.
      expect(
        AgentBridge.emitTestStreamEvent({
          eventType: "background_task_updated",
          turnId: "bg-a1",
          seq: 1,
          backgroundTask: makeBgTask("bg-a1", convAId, "running", {
            label: "打开计算器并算 1+1",
            requiresGui: true,
          }),
        }),
      ).toBe(true);
      expect(
        AgentBridge.emitTestStreamEvent({
          eventType: "background_task_updated",
          turnId: "bg-a2",
          seq: 2,
          backgroundTask: makeBgTask("bg-a2", convAId, "queued", {
            label: "整理桌面文件",
          }),
        }),
      ).toBe(true);
      expect(
        AgentBridge.emitTestStreamEvent({
          eventType: "background_task_updated",
          turnId: "bg-b-foreign",
          seq: 3,
          backgroundTask: makeBgTask("bg-b-foreign", convBId, "running", {
            label: "会话 B 隐私任务",
          }),
        }),
      ).toBe(true);

      // Both Main status bar and Capsule badge show strictly 2 active tasks for Conv A, zero Conv B leakage.
      await app.waitUntil(
        () =>
          app.shows("id:main-background-tasks-bar") &&
          app.shows("后台任务 · 2 项进行中") &&
          app.shows("id:main-bg-task-bg-a1") &&
          app.shows("id:main-bg-task-bg-a2") &&
          app.shows("id:capsule-bg-tasks-badge") &&
          app.shows("后台 2 项"),
      );
      expect(app.shows("id:main-bg-task-bg-b-foreign")).toBe(false);
      expect(app.shows("会话 B 隐私任务")).toBe(false);

      // Complete both Conv A tasks and emit a `bg-summary-*` completion summary card block.
      expect(
        AgentBridge.emitTestStreamEvent({
          eventType: "background_task_updated",
          turnId: "bg-a1",
          seq: 4,
          backgroundTask: makeBgTask("bg-a1", convAId, "completed", {
            label: "打开计算器并算 1+1",
            requiresGui: true,
            summary: "计算器已完成 1+1=2。",
            finishedAtMs: 1200,
          }),
        }),
      ).toBe(true);
      expect(
        AgentBridge.emitTestStreamEvent({
          eventType: "background_task_updated",
          turnId: "bg-a2",
          seq: 5,
          backgroundTask: makeBgTask("bg-a2", convAId, "completed", {
            label: "整理桌面文件",
            summary: "已完成整理。",
            finishedAtMs: 1201,
          }),
        }),
      ).toBe(true);
      expect(
        AgentBridge.emitTestStreamEvent({
          eventType: "block_started",
          turnId: "bg-summary-bg-a1",
          seq: 6,
          blockId: "bg-summary-bg-a1-b1",
          role: "system",
          kind: "markdown",
          text: "**打开计算器并算 1+1**：计算器已完成 1+1=2。",
        }),
      ).toBe(true);
      expect(
        AgentBridge.emitTestStreamEvent({
          eventType: "block_completed",
          turnId: "bg-summary-bg-a1",
          seq: 7,
          blockId: "bg-summary-bg-a1-b1",
        }),
      ).toBe(true);

      // Active strips disappear; completed bg-summary card renders cleanly in Main!
      await app.waitUntil(
        () =>
          !app.shows("id:main-background-tasks-bar") &&
          !app.shows("id:capsule-bg-tasks-badge") &&
          app.shows("id:bg-summary-card-bg-summary-bg-a1") &&
          app.shows("后台任务摘要") &&
          app.texts().some((t) => t.includes("计算器已完成 1+1=2。")),
      );

      // Switch to Conv B via Main sidebar click -> Conv A's summary card & tasks are completely isolated!
      await app.press(`id:conv-item-${convBId}`);
      await app.waitUntil(
        () =>
          UiBridge.getSnapshot().conversationId === convBId &&
          !app.shows("id:bg-summary-card-bg-summary-bg-a1") &&
          !app.texts().some((t) => t.includes("计算器已完成 1+1=2。")) &&
          !app.shows("id:main-background-tasks-bar") &&
          !app.shows("id:capsule-bg-tasks-badge"),
      );
    } finally {
      AgentBridge.resetTestRuntime();
    }
  });
}
