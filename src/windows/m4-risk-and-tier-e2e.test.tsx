import { expect, open, test } from "nsh/test";
import { AgentBridge, UiBridge } from "furifuri-native";
import { CAPSULE_WINDOW_SIZE } from "./window-store";
import { makeTempDataDir } from "./test-helpers";

for (const platform of ["macos", "windows"] as const) {
  // ---------------------------------------------------------------------------
  // M4-PR1 E2E 1: Fast <-> Pro one-click model tier toggle in Main top bar and
  // Pro / Planner Model ID input persistence in SettingsPanel.
  // ---------------------------------------------------------------------------
  test(`[${platform}] M4-PR1 E2E 1: Fast <-> Pro top-bar toggle & Pro/Planner model input persist across reopen`, async () => {
    const dataDir = makeTempDataDir(`m4-tier-${platform}`);
    const configured = AgentBridge.configureTestMockRuntime(
      JSON.stringify({
        data_dir: dataDir,
        initial_api_key: "AIzaSyM4TierSwitchTest",
        steps: [],
      }),
    );
    expect(configured).toBe(true);

    const app = await open("../../App.tsx", {
      platform,
      width: 1120,
      height: 860,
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
      await app.waitUntil(() => app.shows("id:main-model-tier-toggle"));

      // Starts at Fast tier.
      expect(AgentBridge.getModelTier()).toBe("fast");
      expect(app.texts().some((t) => t === "Fast")).toBe(true);

      // Click top-bar toggle -> switches immediately to Pro tier.
      await app.press("id:main-model-tier-toggle");
      await app.waitUntil(() => AgentBridge.getModelTier() === "pro");
      expect(app.texts().some((t) => t === "Pro")).toBe(true);

      // Click again -> switches back to Fast tier.
      await app.press("id:main-model-tier-toggle");
      await app.waitUntil(() => AgentBridge.getModelTier() === "fast");
      expect(app.texts().some((t) => t === "Fast")).toBe(true);

      // Open Settings and configure Pro / Planner Model ID.
      await app.press("id:main-toggle-settings");
      await app.waitUntil(() => app.shows("id:settings-planner-model-input"));
      expect(app.value("id:settings-planner-model-input")).toBe("");

      await app.type("id:settings-planner-model-input", "gemini-3.1-pro-preview");
      await app.press("id:settings-save-button");

      await app.waitUntil(
        () =>
          AgentBridge.getSettings().provider.plannerModel ===
          "gemini-3.1-pro-preview",
      );

      // Close and reopen Main -> Planner model re-hydrates cleanly.
      await app.window("main").pressClose();
      await app.reopen();
      await app.waitUntil(() => app.shows("id:settings-planner-model-input"));
      expect(app.value("id:settings-planner-model-input")).toBe(
        "gemini-3.1-pro-preview",
      );
    } finally {
      AgentBridge.resetTestRuntime();
    }
  });

  // ---------------------------------------------------------------------------
  // M4-PR1 E2E 2: Approval risk reason & taint trigger badges render cleanly in
  // both Main ApprovalCard and non-activating Capsule (within 420x232 bounds).
  // ---------------------------------------------------------------------------
  test(`[${platform}] M4-PR1 E2E 2: Approval risk reason badge renders in ApprovalCard & Capsule without clipping`, async () => {
    const dataDir = makeTempDataDir(`m4-risk-badge-${platform}`);
    const configured = AgentBridge.configureTestMockRuntime(
      JSON.stringify({
        data_dir: dataDir,
        initial_api_key: "AIzaSyM4RiskBadgeTest",
        coalesce_window_ms: 20,
        steps: [
          {
            chunks: [
              {
                type: "function_call",
                call_id: "call-env-risk",
                name: "read_environment_summary",
                args: { section: "platform" },
              },
            ],
          },
          {
            chunks: [{ type: "text", text: "高危审批已确认完成。" }],
          },
        ],
      }),
    );
    expect(configured).toBe(true);

    const app = await open("../../App.tsx", {
      platform,
      width: 1120,
      height: 820,
      host: { params: { capsuleApprovalGuardMs: 0 } },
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
      const ack = AgentBridge.sendTurn({
        text: "请读取一下系统平台摘要",
        provenance: "user_typed",
      });
      expect(ack.accepted).toBe(true);

      // Wait for Capsule approval card + risk badge AND Main ApprovalCard risk badge.
      await app.waitUntil(
        () =>
          app.windowIds().includes("capsule") &&
          app.shows("id:capsule-approval-card") &&
          app.shows("id:capsule-approval-risk-badge"),
      );

      const snap = UiBridge.getSnapshot();
      const aprBlock = snap.blocks.find(
        (b) => b.meta?.metaType === "approval" && b.meta.status === "pending",
      );
      expect(aprBlock).toBeDefined();
      expect(aprBlock?.meta?.riskReason).toBe("高危操作确认");
      expect(aprBlock?.meta?.approvalBindingHash?.length).toBe(64);

      const reqId = aprBlock!.meta!.requestId!;
      await app.waitUntil(() =>
        app.shows(`id:approval-card-${reqId}-risk-badge`),
      );
      expect(app.texts().some((t) => t.includes("高危操作确认"))).toBe(true);

      // Capsule surface stays within 420x232 even with risk badge present.
      const capsuleLayout = app.layout("id:capsule-view");
      expect(capsuleLayout).not.toBeNull();
      expect((capsuleLayout?.height ?? 0) <= CAPSULE_WINDOW_SIZE.height).toBe(
        true,
      );

      await app.press("id:capsule-approval-approve");
      await app.waitUntil(() =>
        UiBridge.getSnapshot().blocks.some(
          (b) => b.content.includes("高危审批已确认完成") && b.completed,
        ),
      );
    } finally {
      AgentBridge.resetTestRuntime();
    }
  });

  // ---------------------------------------------------------------------------
  // M4-PR1 E2E 3 (M4-PR0 F1 closure): Instant toggle save failure shows red
  // destructive badge (`settings-instant-save-text-error`) and rolls back, AND
  // full settings save failure safely rolls back merged `instantOverlay`.
  // ---------------------------------------------------------------------------
  test(`[${platform}] M4-PR1 E2E 3 (M4-PR0 F1): Instant save failure uses destructive red badge and full save failure rolls back instantOverlay`, async () => {
    const app = await open("./m4-settings-f1.harness.tsx", {
      platform,
      width: 960,
      height: 860,
    });

    // 1. Instant toggle save fails -> shows red error badge and rolls back L0 toggle to Off.
    await app.waitUntil(() => app.shows("id:settings-l0-badge-toggle"));
    expect(app.texts().some((t) => t === "L0 Badge: Off")).toBe(true);

    await app.press("id:settings-l0-badge-toggle");
    await app.waitUntil(() => app.shows("id:settings-instant-save-text-error"));
    expect(app.shows("id:settings-instant-save-text-ok")).toBe(false);
    expect(app.texts().some((t) => t.includes("即时保存失败:"))).toBe(true);
    // Optimistic L0 toggle rolled back cleanly to Off.
    expect(app.texts().some((t) => t === "L0 Badge: Off")).toBe(true);

    // 2. Full settings save failure with merged instantOverlay:
    // Switch harness to hold save promise -> toggle L0 On (enters instantOverlay & starts in-flight),
    // also click Save Settings while save is held (queues full payload), then reject the held save
    // and ensure merged instantOverlay rolls back cleanly!
    await app.press("id:f1-toggle-hold-mode");
    await app.type("id:settings-planner-model-input", "gemini-3.1-pro-preview");
    await app.press("id:settings-save-button");
    await app.waitUntil(() =>
      app.texts().some((t) => t.startsWith("attempts:2")),
    );

    // Toggle L0 while first held full save is still running, then queue another full save?
    // Even simpler: reject held save #1 -> verify error notice, then queue L0 + full save simultaneously
    // by toggling hold off + fail on, pressing L0 + Save Settings back-to-back!
    await app.press("id:f1-reject-held-save");
    await app.waitUntil(() =>
      app.texts().some((t) => t.includes("Failed to save settings:")),
    );
    await app.press("id:f1-toggle-hold-mode"); // Hold: Off, Mode: Fail

    // Press L0 toggle (puts showL0Badge:true in instantOverlay & starts failing instant save),
    // immediately press Save Settings (merges instantOverlay into full save which ALSO fails).
    await app.press("id:settings-l0-badge-toggle");
    await app.press("id:settings-save-button");

    await app.waitUntil(() =>
      app.texts().some((t) => t.includes("Failed to save settings:")),
    );
    // After both fail, L0 toggle MUST be rolled back to persisted `Off` (not stuck `On` in instantOverlay!).
    await app.waitUntil(() => app.texts().some((t) => t === "L0 Badge: Off"));

    // 3. Switch harness to Succeed -> instant save now shows emerald ok badge and persists On.
    await app.press("id:f1-toggle-fail-mode");
    await app.press("id:settings-l0-badge-toggle");
    await app.waitUntil(() => app.shows("id:settings-instant-save-text-ok"));
    expect(app.shows("id:settings-instant-save-text-error")).toBe(false);
    expect(app.texts().some((t) => t === "L0 Badge: On")).toBe(true);
  });
}
