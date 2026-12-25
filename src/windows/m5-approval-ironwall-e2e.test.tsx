import { expect, open, test } from "nsh/test";
import { AgentBridge, UiBridge } from "furifuri-native";
import { makeTempDataDir } from "./test-helpers";

for (const platform of ["macos", "windows"] as const) {
  test(`[${platform}] M5-PR2b E2E: Live mode strict 1-card FIFO approval queue surfaces card #1 then card #2 after GUI resolution and restores clean idle state`, async () => {
    const dataDir = makeTempDataDir(`m5-pr2b-fifo-${platform}`);
    const configured = AgentBridge.configureTestMockRuntime(
      JSON.stringify({
        data_dir: dataDir,
        initial_api_key: "AIzaSyM5Pr2bFifoE2E",
        coalesce_window_ms: 20,
        approval_preview_tool_rect: {
          x: 240,
          y: 160,
          width: 180,
          height: 44,
        },
        steps: [
          {
            chunks: [
              {
                type: "function_call",
                call_id: "m5-fifo-call-1",
                name: "mock_approval_preview_action",
                args: {
                  label: "FIFO-CARD-ONE",
                  rect: { x: 240, y: 160, width: 180, height: 44 },
                },
              },
            ],
          },
          {
            chunks: [
              {
                type: "function_call",
                call_id: "m5-fifo-call-2",
                name: "mock_approval_preview_action",
                args: {
                  label: "FIFO-CARD-TWO",
                  rect: { x: 480, y: 260, width: 200, height: 48 },
                },
              },
            ],
          },
          {
            chunks: [{ type: "text", text: "第一项后台操作已批准完成。" }],
          },
          {
            chunks: [{ type: "text", text: "第二项后台操作已拒绝完成。" }],
          },
        ],
      }),
    );
    expect(configured).toBe(true);

    // Switch transport mode to Live before opening the app windows.
    const currentSettings = AgentBridge.getSettings();
    const saved = AgentBridge.saveSettings({
      ...currentSettings,
      voice: {
        ...currentSettings.voice!,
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
          capsuleAutoHideDelayMs: 60,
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
      const conv = AgentBridge.createConversation("M5-PR2b Live FIFO");
      AgentBridge.switchConversation(conv.id);

      // Dispatch 2 concurrent background tasks in the same conversation that BOTH require approval.
      const bg1 = AgentBridge.sendTurn({
        conversationId: conv.id,
        text: "后台任务一",
        concurrencyPolicy: "background",
      });
      expect(bg1.accepted).toBe(true);

      // Wait until Card #1 surfaces in Capsule UI + Overlay with its exact label & rect.
      await app.waitUntil(
        () =>
          app.windowIds().includes("capsule") &&
          app.shows("id:capsule-approval-card") &&
          app.shows("FIFO-CARD-ONE") &&
          AgentBridge.getOverlayHighlight()?.kind === "approval_preview",
      );

      const firstOverlay = AgentBridge.getOverlayHighlight();
      expect(firstOverlay?.kind).toBe("approval_preview");
      expect(firstOverlay?.label).toBe("FIFO-CARD-ONE");
      expect(firstOverlay?.rect.x).toBe(240);
      const firstReqId = firstOverlay?.requestId ?? null;
      expect(firstReqId).not.toBeNull();

      // Dispatch 2nd concurrent background task while Card #1 is still pending.
      const bg2 = AgentBridge.sendTurn({
        conversationId: conv.id,
        text: "后台任务二",
        concurrencyPolicy: "background",
      });
      expect(bg2.accepted).toBe(true);

      // Allow task 2 time to hit its approval gate; strictly ONLY 1 pending approval card may be
      // surfaced in UiBridge projection, Capsule UI, and Overlay while Card #1 is unresolved!
      await new Promise((resolve) => setTimeout(resolve, 120));
      const snapWhileFirstPending = UiBridge.getSnapshot();
      const pendingApprovalBlocks = snapWhileFirstPending.blocks.filter(
        (b) => b.meta?.metaType === "approval" && b.meta.status === "pending",
      );
      expect(pendingApprovalBlocks.length).toBe(1);
      expect(pendingApprovalBlocks[0].meta?.requestId).toBe(firstReqId);
      expect(AgentBridge.getOverlayHighlight()?.requestId).toBe(firstReqId);
      expect(app.shows("FIFO-CARD-TWO")).toBe(false);

      // Resolve Card #1 via Capsule GUI Approve button -> Card #2 MUST immediately surface in
      // BOTH Overlay AND Capsule UI!
      await app.press("id:capsule-approval-approve");

      await app.waitUntil(() => {
        const ov = AgentBridge.getOverlayHighlight();
        return (
          ov != null &&
          ov.kind === "approval_preview" &&
          ov.requestId != null &&
          ov.requestId !== firstReqId &&
          ov.label === "FIFO-CARD-TWO" &&
          app.shows("FIFO-CARD-TWO")
        );
      });

      const secondOverlay = AgentBridge.getOverlayHighlight();
      const secondReqId = secondOverlay?.requestId ?? null;
      expect(secondReqId).not.toBeNull();
      expect(secondReqId).not.toBe(firstReqId);
      expect(secondOverlay?.rect.x).toBe(480);

      // Strictly 1 pending approval card is visible for Card #2 as well.
      await app.waitUntil(() => {
        const snap = UiBridge.getSnapshot();
        const activePending = snap.blocks.filter(
          (b) => b.meta?.metaType === "approval" && b.meta.status === "pending",
        );
        return (
          activePending.length === 1 &&
          activePending[0].meta?.requestId === secondReqId &&
          app.shows("id:capsule-approval-card") &&
          app.shows("FIFO-CARD-TWO") &&
          !app.shows("FIFO-CARD-ONE") &&
          !app.shows("处理中…")
        );
      });

      // Resolve Card #2 via Capsule GUI Deny button -> approval card & overlay clear completely!
      await app.press("id:capsule-approval-deny");

      await app.waitUntil(() => {
        const snap = UiBridge.getSnapshot();
        const stillPending = snap.blocks.some(
          (b) => b.meta?.metaType === "approval" && b.meta.status === "pending",
        );
        const approvedCount = snap.blocks.filter(
          (b) => b.meta?.metaType === "approval" && b.meta.status === "approved",
        ).length;
        const deniedCount = snap.blocks.filter(
          (b) => b.meta?.metaType === "approval" && b.meta.status === "denied",
        ).length;
        return (
          !stillPending &&
          approvedCount === 1 &&
          deniedCount === 1 &&
          AgentBridge.getOverlayHighlight() === null &&
          !app.shows("id:capsule-approval-card") &&
          snap.axes?.runState === "idle" &&
          snap.axes?.speechState === "silent" &&
          snap.axes?.inputState === "off"
        );
      });

      expect(app.shows("id:capsule-approval-card")).toBe(false);
    } finally {
      AgentBridge.resetTestRuntime();
    }
  });
}
