import { expect, open, test } from "nsh/test";
import {
  AgentBridge,
  Ptt,
  UiBridge,
  VoiceBridge,
} from "furifuri-native";
import { CAPSULE_WINDOW_SIZE } from "./window-store";
import {
  hasNativeTestVoiceRuntimeHook,
  makeTempDataDir,
} from "./test-helpers";

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

async function pttHoldAndRelease(rms = 0.35, durationMs = 120): Promise<void> {
  const down = Ptt.simulateKeyDown();
  expect(down.state).toBe("pressing");
  expect(VoiceBridge.simulateVoiceCaptureFrame(rms, true, durationMs).accepted).toBe(true);
  // Exceed 250ms Tap-to-Latch threshold so keyUp cleanly emits PttEvent::Ended.
  await sleep(270);
  const up = Ptt.simulateKeyUp();
  expect(up.state).toBe("idle");
}

for (const platform of ["macos", "windows"] as const) {
  // ---------------------------------------------------------------------------
  // M3 Approval E2E 1: Silent mode / QuickAsk triggers auto-show Capsule even
  // after prior manual hide, and fits inside 420x232 without bottom clipping.
  // ---------------------------------------------------------------------------
  test(`[${platform}] M3 Approval E2E 1: Silent mode & QuickAsk approval auto-surfaces Capsule even after manual hide and fits 420x232`, async () => {
    const dataDir = makeTempDataDir(`m3-apr-silent-${platform}`);
    const configured = AgentBridge.configureTestMockRuntime(
      JSON.stringify({
        data_dir: dataDir,
        initial_api_key: "AIzaSyM3SilentApprovalTestKey",
        coalesce_window_ms: 20,
        steps: [
          {
            chunks: [
              {
                type: "function_call",
                call_id: "call-silent-1",
                name: "read_environment_summary",
                args: { scope: "host" },
              },
            ],
          },
          {
            chunks: [{ type: "text", text: "静默模式下的审批已拒绝。" }],
          },
        ],
      }),
    );
    expect(configured).toBe(true);

    // Explicitly switch to Silent output mode before opening windows.
    const cur = AgentBridge.getSettings();
    AgentBridge.saveSettings({ ...cur, outputSafetyMode: "silent" });

    const app = await open("../../App.tsx", {
      platform,
      width: 1120,
      height: 760,
      host: { params: { capsuleAutoHideDelayMs: 120 } },
      modules: {
        "nsh/desktop": {
          "Tray.set": () => {},
          "GlobalShortcut.register": () => true,
          "GlobalShortcut.unregister": () => {},
        },
      },
    });

    try {
      // Open Main, toggle Capsule open, then manually dismiss Capsule (simulating user hiding it).
      await app.reopen();
      await app.press("id:main-toggle-capsule");
      await app.waitUntil(() => app.windowIds().includes("capsule"));
      await app.press("id:capsule-close-button");
      await app.waitUntil(() => !app.windowIds().includes("capsule"));

      // Submit a QuickAsk turn in Silent mode that triggers a NeedsUserConfirm tool approval.
      const ack = AgentBridge.sendTurn({
        text: "帮我检查一下本机环境",
        provenance: "quick_ask",
      });
      expect(ack.accepted).toBe(true);

      // Capsule MUST automatically surface despite Silent mode and prior manual hide!
      await app.waitUntil(
        () =>
          app.windowIds().includes("capsule") &&
          app.shows("id:capsule-approval-card"),
      );
      expect(app.shows("id:capsule-approval-tool-name")).toBe(true);
      expect(app.shows("id:capsule-approval-summary")).toBe(true);
      expect(app.shows("id:capsule-approval-hint")).toBe(true);
      expect(app.shows("id:capsule-approval-approve")).toBe(true);
      expect(app.shows("id:capsule-approval-deny")).toBe(true);

      // Verify outer Capsule height is 232 and the rendered approval surface is not clipped.
      expect(CAPSULE_WINDOW_SIZE.height).toBe(232);
      // F3: Even if user toggles Expand while approval card is active, expanded details/meta stay
      // collapsed so the Capsule never overflows 232px (especially on Windows bottom-aligned layout).
      await app.press("id:capsule-toggle-expand");
      expect(app.shows("id:capsule-expanded-details")).toBe(false);
      expect(app.shows("id:capsule-expanded-meta")).toBe(false);
      const surfaceLayout = app.layout("id:capsule-view");
      expect(surfaceLayout).not.toBeNull();
      expect((surfaceLayout?.height ?? 0) <= CAPSULE_WINDOW_SIZE.height).toBe(true);
      await app.press("id:capsule-toggle-expand");

      // Wait out 500ms guard and click Deny -> resolves cleanly.
      await app.waitUntil(() => !app.shows("id:capsule-approval-guard-badge"));
      await app.press("id:capsule-approval-deny");

      await app.waitUntil(() => {
        const snap = UiBridge.getSnapshot();
        const denied = snap.blocks.some(
          (b) =>
            b.meta?.metaType === "approval" &&
            b.meta.status === "denied",
        );
        const replyDone = snap.blocks.some(
          (b) => b.content.includes("静默模式下的审批已拒绝") && b.completed,
        );
        return denied && replyDone && snap.axes?.runState === "idle";
      });
    } finally {
      AgentBridge.resetTestRuntime();
    }
  });

  // ---------------------------------------------------------------------------
  // M3 Approval E2E 2: 500ms accidental-click guard blocks early clicks and
  // delivers Approve cleanly after 500ms (Sunna P0-1).
  // ---------------------------------------------------------------------------
  test(`[${platform}] M3 Approval E2E 2 (Sunna P0-1): 500ms click guard blocks early Approve/Deny and allows click after 500ms`, async () => {
    const dataDir = makeTempDataDir(`m3-apr-guard-${platform}`);
    const configured = AgentBridge.configureTestMockRuntime(
      JSON.stringify({
        data_dir: dataDir,
        initial_api_key: "AIzaSyM3GuardTestKey",
        coalesce_window_ms: 20,
        steps: [
          {
            chunks: [
              {
                type: "function_call",
                call_id: "call-guard-1",
                name: "read_environment_summary",
                args: { scope: "host" },
              },
            ],
          },
          {
            chunks: [{ type: "text", text: "五百毫秒保护期过后已批准并完成读取。" }],
          },
        ],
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
      AgentBridge.sendTurn({
        text: "请读取环境信息",
        provenance: "user_typed",
      });

      await app.waitUntil(
        () =>
          app.windowIds().includes("capsule") &&
          app.shows("id:capsule-approval-card"),
      );

      // Guard badge is active immediately on first render (< 500ms).
      expect(app.shows("id:capsule-approval-guard-badge")).toBe(true);

      // Clicking Approve and Deny during the 500ms guard window MUST NOT resolve the approval!
      await app.press("id:capsule-approval-approve");
      await app.press("id:capsule-approval-deny");
      await sleep(80);
      expect(UiBridge.getSnapshot().axes?.runState).toBe("awaiting_approval");
      expect(app.shows("id:capsule-approval-card")).toBe(true);

      // Once 500ms elapses, guard badge disappears and clicking Approve resolves natively.
      await app.waitUntil(() => !app.shows("id:capsule-approval-guard-badge"));
      await app.press("id:capsule-approval-approve");

      await app.waitUntil(() => {
        const snap = UiBridge.getSnapshot();
        const approved = snap.blocks.some(
          (b) =>
            b.meta?.metaType === "approval" &&
            b.meta.status === "approved",
        );
        const completedReply = snap.blocks.some(
          (b) =>
            b.content.includes("五百毫秒保护期过后已批准并完成读取") &&
            b.completed,
        );
        return approved && completedReply;
      });
      expect(app.shows("id:capsule-approval-card")).toBe(false);
    } finally {
      AgentBridge.resetTestRuntime();
    }
  });

  // ---------------------------------------------------------------------------
  // M3 Approval E2E 3: Full native + TSX voice approval closed loop:
  // PTT does not kill awaiting turn, ambiguous pivot stays pending, PhysicalPtt
  // "确认" approves and resumes post-approval caption in Capsule.
  // ---------------------------------------------------------------------------
  test(`[${platform}] M3 Approval E2E 3: Native + TSX voice approval closed loop (PTT no-kill, ambiguous stays pending, confirm resumes caption)`, async () => {
    if (!hasNativeTestVoiceRuntimeHook()) {
      return;
    }

    const dataDir = makeTempDataDir(`m3-apr-voice-${platform}`);
    const configured = AgentBridge.configureTestMockRuntime(
      JSON.stringify({
        data_dir: dataDir,
        initial_api_key: "AIzaSyM3VoiceLoopTestKey",
        coalesce_window_ms: 20,
        steps: [
          {
            chunks: [
              { type: "text", text: "我先帮你准备检查当前环境信息。" },
              {
                type: "function_call",
                call_id: "call-voice-apr-1",
                name: "read_environment_summary",
                args: { scope: "host" },
              },
            ],
          },
          {
            chunks: [
              { type: "text", text: "审批通过后已经帮你完成环境检查了。" },
            ],
          },
        ],
      }),
    );
    expect(configured).toBe(true);

    const voiceCfg = VoiceBridge.configureTestVoiceRuntime({
      dataDir,
      sttFinals: ["帮我检查一下环境", "好的，不过换成 Safari", "确认"],
      sttLanguageCode: "zh-CN",
      ttsChunkDurationMs: 180,
      inputTransport: "built_in",
      outputTransport: "built_in",
      mediaActivity: "inactive",
      autoFinishPlayback: false,
    });
    expect(voiceCfg.accepted).toBe(true);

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
      // 1. Speak initial voice turn -> hits NeedsUserConfirm approval -> Capsule surfaces approval card.
      await pttHoldAndRelease();

      await app.waitUntil(
        () =>
          app.windowIds().includes("capsule") &&
          app.shows("id:capsule-approval-card") &&
          UiBridge.getSnapshot().axes?.runState === "awaiting_approval",
      );

      // 2. Press PTT and say ambiguous pivot "好的，不过换成 Safari":
      //    - MUST NOT kill awaiting turn;
      //    - Approval card MUST remain pending and visible!
      await pttHoldAndRelease();
      await sleep(150);
      expect(UiBridge.getSnapshot().axes?.runState).toBe("awaiting_approval");
      expect(app.shows("id:capsule-approval-card")).toBe(true);

      // 3. Press PTT and say "确认" -> resolves approval as `voice_ptt_confirmed` and resumes
      //    post-approval speech caption inside Capsule!
      await pttHoldAndRelease();

      await app.waitUntil(() => {
        const snap = UiBridge.getSnapshot();
        const approved = snap.blocks.some(
          (b) =>
            b.meta?.metaType === "approval" &&
            b.meta.status === "approved" &&
            b.meta.reason === "voice_ptt_confirmed",
        );
        const resumedCaption = Boolean(
          snap.speechCaption?.text?.includes("审批通过后已经帮你完成环境检查了"),
        );
        return approved && resumedCaption;
      });

      expect(app.shows("id:capsule-approval-card")).toBe(false);
      expect(VoiceBridge.finishTestVoicePlayback().accepted).toBe(true);
      await app.waitUntil(() => !VoiceBridge.getVoiceStatus().ttsActive);
      if (VoiceBridge.getVoiceStatus().followUpActive) {
        VoiceBridge.cancelFollowUp();
        await app.waitUntil(() => !VoiceBridge.getVoiceStatus().followUpActive);
      }
      await app.waitUntil(() => !app.windowIds().includes("capsule"));
    } finally {
      AgentBridge.resetTestRuntime();
    }
  });

  // ---------------------------------------------------------------------------
  // M3 Approval E2E 4: Follow-up VAD "好的" is strictly blocked from approving
  // a pending background approval rendered in Capsule (Sunna P0-1 + Phoenix P0-2).
  // ---------------------------------------------------------------------------
  test(`[${platform}] M3 Approval E2E 4: FollowUpVad '好的' is intercepted and keeps background approval pending in Capsule`, async () => {
    if (!hasNativeTestVoiceRuntimeHook()) {
      return;
    }

    const dataDir = makeTempDataDir(`m3-apr-vad-${platform}`);
    const configured = AgentBridge.configureTestMockRuntime(
      JSON.stringify({
        data_dir: dataDir,
        initial_api_key: "AIzaSyM3VadBlockTestKey",
        coalesce_window_ms: 20,
        steps: [
          {
            chunks: [{ type: "text", text: "第一轮语音回答已经完成了，随时可以继续问我。" }],
          },
          {
            chunks: [
              {
                type: "function_call",
                call_id: "call-bg-vad-e2e",
                name: "read_environment_summary",
                args: { scope: "bg" },
              },
            ],
          },
          {
            chunks: [{ type: "text", text: "后台任务已按取消处理。" }],
          },
        ],
      }),
    );
    expect(configured).toBe(true);

    const voiceCfg = VoiceBridge.configureTestVoiceRuntime({
      dataDir,
      sttFinals: ["你好", "好的"],
      sttLanguageCode: "zh-CN",
      ttsChunkDurationMs: 120,
      inputTransport: "built_in",
      outputTransport: "built_in",
      mediaActivity: "inactive",
      autoFinishPlayback: true,
    });
    expect(voiceCfg.accepted).toBe(true);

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
      // 1. Voice turn finishes and opens Follow-up window.
      await pttHoldAndRelease();
      await app.waitUntil(() => VoiceBridge.getVoiceStatus().followUpActive);

      // 2. Background task enters AwaitingApproval -> Capsule displays the pending background approval card.
      AgentBridge.sendTurn({
        text: "后台检查环境",
        provenance: "user_typed",
        concurrencyPolicy: "background",
      });
      await app.waitUntil(
        () =>
          app.windowIds().includes("capsule") &&
          app.shows("id:capsule-approval-card") &&
          Boolean(
            UiBridge.getSnapshot().axes?.backgroundTasks.some(
              (t) => Boolean(t.pendingApprovalId),
            ),
          ),
      );

      // 3. Trigger Follow-up VAD onset (300ms) + hangover (700ms) -> commits "好的" via FollowUpVad!
      for (let i = 0; i < 30; i += 1) {
        expect(VoiceBridge.simulateVoiceCaptureFrame(0.35, true, 10).accepted).toBe(true);
      }
      for (let i = 0; i < 75; i += 1) {
        expect(VoiceBridge.simulateVoiceCaptureFrame(0.0, false, 10).accepted).toBe(true);
      }
      await sleep(200);

      // Background approval MUST still be pending (FollowUpVad MUST NEVER approve!).
      expect(
        UiBridge.getSnapshot().axes?.backgroundTasks.some((t) =>
          Boolean(t.pendingApprovalId),
        ),
      ).toBe(true);
      expect(app.shows("id:capsule-approval-card")).toBe(true);

      // Cleanly deny via Capsule UI button after 500ms guard lifts and wait for background task exit.
      await app.waitUntil(() => !app.shows("id:capsule-approval-guard-badge"));
      await app.press("id:capsule-approval-deny");
      await app.waitUntil(
        () =>
          !app.shows("id:capsule-approval-card") &&
          (UiBridge.getSnapshot().axes?.backgroundTasks.length ?? 0) === 0,
      );
    } finally {
      AgentBridge.resetTestRuntime();
    }
  });
}
