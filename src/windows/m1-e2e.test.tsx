import fs from "fs/promises";
import process from "process";
import { expect, open, test } from "nsh/test";
import { AgentBridge, UiBridge } from "furifuri-native";

interface CapturedMenuItem {
  label?: string;
  type?: string;
  checked?: boolean;
  onSelect?: () => void;
  submenu?: CapturedMenuItem[];
}

interface CapturedTrayOptions {
  menu?: CapturedMenuItem[];
}

let tempDirNonce = 0;

function makeTinyPngBytes(): Uint8Array {
  return new Uint8Array([
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a,
    0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x02,
    0x08, 0x06, 0x00, 0x00, 0x00, 0x72, 0xb6, 0x0d,
    0x24,
  ]);
}

function makeTempDataDir(label: string): string {
  tempDirNonce += 1;
  const rawBase =
    process.env.TMPDIR || process.env.TEMP || process.env.TMP || "/tmp";
  const base = rawBase.replace(/[\\/]+$/, "");
  const sep = base.includes("\\") ? "\\" : "/";
  const stamp = `${Date.now()}-${Math.floor(Math.random() * 1e6)}-${tempDirNonce}`;
  return `${base}${sep}furifuri-m1-e2e-${label}-${stamp}`;
}

async function removeDirRecursive(target: string): Promise<void> {
  try {
    const entries = await fs.readdir(target, { withFileTypes: true });
    for (const entry of entries) {
      const sep = target.includes("\\") ? "\\" : "/";
      const fullPath = `${target}${sep}${entry.name}`;
      if (entry.isDirectory()) {
        await removeDirRecursive(fullPath);
      } else {
        await fs.unlink(fullPath);
      }
    }
    await fs.rmdir(target);
  } catch {
    // Best-effort cleanup when directory does not exist or fs capability is restricted.
  }
}

for (const platform of ["macos", "windows"] as const) {
  // ---------------------------------------------------------------------------
  // E2E 1: Multimodal (text + BlobStore image) -> 30Hz patches -> FrozenMarkdownStream + CapsuleView
  // ---------------------------------------------------------------------------
  test(`[${platform}] E2E 1: multimodal image+text streaming through Main & QuickAsk updates FrozenMarkdownStream and CapsuleView`, async () => {
    const dataDir = makeTempDataDir(`multimodal-${platform}`);
    AgentBridge.configureTestMockRuntime(
      JSON.stringify({
        data_dir: dataDir,
        coalesce_window_ms: 16,
        steps: [
          {
            chunks: [
              {
                type: "thought",
                text: "Inspecting the attached 2x2 PNG image carefully.",
                thought_signature: "sig-e2e-1",
              },
              { type: "delay", ms: 40 },
              { type: "text", text: "## Image Summary\n" },
              { type: "delay", ms: 25 },
              { type: "text", text: "Detected a clean **2x2 PNG** attachment." },
            ],
            finish_reason: "STOP",
          },
          {
            chunks: [
              { type: "delay", ms: 40 },
              { type: "text", text: "QuickAsk multimodal answer received." },
            ],
            finish_reason: "STOP",
          },
        ],
      }),
    );

    try {
      const fixtureBlob = UiBridge.storeBlob(makeTinyPngBytes(), "image/png");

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
          "furifuri-native": {
            "UiBridge.captureForegroundContext": () => ({
              appName: "Preview",
              windowTitle: "diagram.png",
              handleToken: `${platform}:pid:1001`,
            }),
            "UiBridge.restoreForeground": () => true,
          },
        },
      });

      await app.reopen();
      await app.press("id:main-toggle-capsule");
      await app.waitUntil(() => app.windowIds().includes("capsule"));

      // Paste image + text into Main composer and submit.
      await app.paste("id:main-composer-input", {
        text: "Describe this PNG",
        files: [fixtureBlob.path],
      });
      await app.waitFor("id:main-attachment-chip-0");
      await app.press("id:main-send-button");

      // Wait for streamed reasoning + final Markdown reply via 30Hz subscribePatches.
      await app.waitUntil(
        () =>
          app.texts().some((t) =>
            t.includes("Detected a clean **2x2 PNG** attachment."),
          ) && app.texts().some((t) => t.includes("Furifuri · Idle")),
      );

      // Verify user prompt, persisted file:// image block under dataDir/blobs, and reasoning toggle.
      const texts = app.texts();
      expect(texts.some((t) => t.includes("Describe this PNG"))).toBe(true);
      expect(texts.some((t) => t.includes("file://") && t.includes("blobs"))).toBe(
        true,
      );

      const snap = UiBridge.getSnapshot();
      const reasoningBlock = snap.blocks.find((b) => b.kind === "reasoning");
      expect(reasoningBlock).toBeDefined();
      const reasoningToggleId = `id:reasoning-block-${reasoningBlock!.turnId}-${reasoningBlock!.blockId}-toggle`;
      await app.press(reasoningToggleId);
      expect(
        app.texts().some((t) =>
          t.includes("Inspecting the attached 2x2 PNG image carefully."),
        ),
      ).toBe(true);

      // Hide Main, open QuickAsk via Main-less flow: first open QuickAsk while Main is open then hide Main.
      await app.press("id:main-open-quick-ask");
      await app.waitUntil(() => app.windowIds().includes("quick-ask"));
      await app.window("main").pressClose();
      await app.waitUntil(() => !app.windowIds().includes("main"));

      await app.paste("id:quick-ask-input", {
        text: "QuickAsk with image",
        files: [fixtureBlob.path],
      });
      await app.waitFor("id:quick-ask-attachment-chip-0");
      await app.press("id:quick-ask-submit-button");
      await app.waitUntil(() => !app.windowIds().includes("quick-ask"));
      await app.waitUntil(() => app.windowIds().includes("capsule"));

      // Click Main button on Capsule to inspect the QuickAsk turn result in Main.
      await app.press("id:capsule-open-main");
      await app.waitUntil(() => app.windowIds().includes("main"));
      await app.waitUntil(() =>
        app.texts().some((t) =>
          t.includes("QuickAsk multimodal answer received."),
        ),
      );
    } finally {
      AgentBridge.resetTestRuntime();
      await removeDirRecursive(dataDir);
    }
  });

  // ---------------------------------------------------------------------------
  // E2E 2: Tool execution (`get_current_time`) + ApprovalCard Approve & Deny flows
  // ---------------------------------------------------------------------------
  test(`[${platform}] E2E 2a: tool execution and ApprovalCard Approve loop completes with assistant summary`, async () => {
    const dataDir = makeTempDataDir(`approval-approve-${platform}`);
    AgentBridge.configureTestMockRuntime(
      JSON.stringify({
        data_dir: dataDir,
        coalesce_window_ms: 16,
        steps: [
          {
            chunks: [
              {
                type: "function_call",
                call_id: "call-time-1",
                name: "get_current_time",
                args: { label: "e2e-clock" },
              },
              {
                type: "function_call",
                call_id: "call-env-1",
                name: "read_environment_summary",
                args: { section: "platform" },
              },
            ],
            finish_reason: "STOP",
          },
          {
            chunks: [
              {
                type: "text",
                text: "Approved tools finished: clock and host summary collected.",
              },
            ],
            finish_reason: "STOP",
          },
        ],
      }),
    );

    try {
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

      await app.reopen();
      await app.press("id:main-toggle-capsule");
      await app.waitUntil(() => app.windowIds().includes("capsule"));

      await app.type("id:main-composer-input", "Check time and environment");
      await app.press("id:main-send-button");

      // Wait for automatic get_current_time completion and NeedsUserConfirm ApprovalCard.
      let approvalRequestId = "";
      await app.waitUntil(() => {
        const snap = UiBridge.getSnapshot();
        const approval = snap.blocks.find(
          (b) => b.meta?.metaType === "approval" && b.meta?.status === "pending",
        );
        if (approval?.meta?.requestId) {
          approvalRequestId = approval.meta.requestId;
          return app.shows(`id:approval-card-${approvalRequestId}-approve`);
        }
        return false;
      });

      // Capsule reflects Approval Needed via orthogonal axes.
      expect(
        app.texts().some((t) => t.includes("Furifuri · Approval Needed")),
      ).toBe(true);
      expect(app.texts().some((t) => t.includes("get_current_time"))).toBe(true);
      expect(
        app.texts().some((t) => t.includes("read_environment_summary")),
      ).toBe(true);

      // Click Approve -> card becomes read-only Approved and tool finishes.
      await app.press(`id:approval-card-${approvalRequestId}-approve`);
      await app.waitUntil(() =>
        app.texts().some((t) =>
          t.includes(
            "Approved tools finished: clock and host summary collected.",
          ),
        ),
      );
      expect(app.shows(`id:approval-card-${approvalRequestId}-approve`)).toBe(
        false,
      );
      expect(app.shows(`id:approval-card-${approvalRequestId}-resolved`)).toBe(
        true,
      );
      expect(app.texts().some((t) => t.includes("Approved by user"))).toBe(true);
    } finally {
      AgentBridge.resetTestRuntime();
      await removeDirRecursive(dataDir);
    }
  });

  test(`[${platform}] E2E 2b: ApprovalCard Deny loop blocks tool execution and yields denial reply`, async () => {
    const dataDir = makeTempDataDir(`approval-deny-${platform}`);
    AgentBridge.configureTestMockRuntime(
      JSON.stringify({
        data_dir: dataDir,
        coalesce_window_ms: 16,
        steps: [
          {
            chunks: [
              {
                type: "function_call",
                call_id: "call-env-deny",
                name: "read_environment_summary",
                args: { section: "all" },
              },
            ],
            finish_reason: "STOP",
          },
          {
            chunks: [
              {
                type: "text",
                text: "Understood, skipped environment summary after denial.",
              },
            ],
            finish_reason: "STOP",
          },
        ],
      }),
    );

    try {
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

      await app.reopen();
      await app.type("id:main-composer-input", "Inspect environment");
      await app.press("id:main-send-button");

      let approvalRequestId = "";
      await app.waitUntil(() => {
        const snap = UiBridge.getSnapshot();
        const approval = snap.blocks.find(
          (b) => b.meta?.metaType === "approval" && b.meta?.status === "pending",
        );
        if (approval?.meta?.requestId) {
          approvalRequestId = approval.meta.requestId;
          return app.shows(`id:approval-card-${approvalRequestId}-deny`);
        }
        return false;
      });

      await app.press(`id:approval-card-${approvalRequestId}-deny`);
      await app.waitUntil(() =>
        app.texts().some((t) =>
          t.includes("Understood, skipped environment summary after denial."),
        ),
      );
      expect(app.shows(`id:approval-card-${approvalRequestId}-deny`)).toBe(false);
      expect(app.shows(`id:approval-card-${approvalRequestId}-resolved`)).toBe(
        true,
      );
      expect(app.texts().some((t) => t.includes("Denied by user"))).toBe(true);
    } finally {
      AgentBridge.resetTestRuntime();
      await removeDirRecursive(dataDir);
    }
  });

  // ---------------------------------------------------------------------------
  // E2E 3: Streaming Barge-in interrupt + immediate follow-up turn
  // ---------------------------------------------------------------------------
  test(`[${platform}] E2E 3: streaming barge-in interrupt closes turn cleanly and allows immediate follow-up`, async () => {
    const dataDir = makeTempDataDir(`barge-in-${platform}`);
    AgentBridge.configureTestMockRuntime(
      JSON.stringify({
        data_dir: dataDir,
        coalesce_window_ms: 16,
        steps: [
          {
            chunks: [
              { type: "text", text: "Partial streamed prefix..." },
              { type: "delay", ms: 2500 },
              { type: "text", text: "UNREACHABLE_TAIL_AFTER_CANCEL" },
            ],
            finish_reason: "STOP",
          },
          {
            chunks: [
              { type: "text", text: "Immediate follow-up completed cleanly." },
            ],
            finish_reason: "STOP",
          },
        ],
      }),
    );

    try {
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

      await app.reopen();
      await app.press("id:main-toggle-capsule");
      await app.waitUntil(() => app.windowIds().includes("capsule"));

      // Turn 1: starts slow stream, shows Stop button in Main & Capsule.
      await app.type("id:main-composer-input", "Start long response");
      await app.press("id:main-send-button");
      await app.waitUntil(
        () =>
          app.texts().some((t) => t.includes("Partial streamed prefix...")) &&
          app.shows("id:main-stop-button") &&
          app.shows("id:capsule-interrupt-button"),
      );

      // Interrupt mid-stream (use Main Stop button on macos and Capsule Stop button on windows).
      await app.press(
        platform === "macos"
          ? "id:main-stop-button"
          : "id:capsule-interrupt-button",
      );

      // Verify transactional closure returns axes to Idle and stops late tokens.
      await app.waitUntil(
        () =>
          !app.shows("id:main-stop-button") &&
          UiBridge.getSnapshot().activeTurnId == null &&
          UiBridge.getSnapshot().axes?.runState === "idle",
      );
      expect(
        app.texts().some((t) => t.includes("UNREACHABLE_TAIL_AFTER_CANCEL")),
      ).toBe(false);

      // Turn 2: immediately send follow-up turn and verify clean completion.
      await app.type("id:main-composer-input", "Second turn right after stop");
      await app.press("id:main-send-button");
      await app.waitUntil(() =>
        app.texts().some((t) =>
          t.includes("Immediate follow-up completed cleanly."),
        ),
      );
      expect(UiBridge.getSnapshot().axes?.runState).toBe("idle");
    } finally {
      AgentBridge.resetTestRuntime();
      await removeDirRecursive(dataDir);
    }
  });

  // ---------------------------------------------------------------------------
  // E2E 4: Conversation CRUD + Restart persistence (text + image blobs restored)
  // ---------------------------------------------------------------------------
  test(`[${platform}] E2E 4: conversation CRUD persists and hydrates messages + image blob paths across restart`, async () => {
    const dataDir = makeTempDataDir(`restart-${platform}`);
    AgentBridge.configureTestMockRuntime(
      JSON.stringify({
        data_dir: dataDir,
        coalesce_window_ms: 16,
        steps: [
          { chunks: [{ type: "text", text: "Alpha persisted reply." }] },
          { chunks: [{ type: "text", text: "Beta persisted reply." }] },
        ],
      }),
    );

    let convAId = "";
    let convBId = "";
    let convCId = "";
    let expectedBlobId = "";

    try {
      const fixtureBlob = UiBridge.storeBlob(makeTinyPngBytes(), "image/png");
      expectedBlobId = fixtureBlob.blobId;

      // Session 1: create/send multimodal in convA, create & rename convB, create & delete convC.
      const app1 = await open("../../App.tsx", {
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

      await app1.reopen();
      await app1.waitUntil(() => AgentBridge.listConversations(false).length >= 1);
      convAId = AgentBridge.listConversations(false)[0].id;

      await app1.paste("id:main-composer-input", {
        text: "Alpha question with image",
        files: [fixtureBlob.path],
      });
      await app1.waitFor("id:main-attachment-chip-0");
      await app1.press("id:main-send-button");
      await app1.waitUntil(() =>
        app1.texts().some((t) => t.includes("Alpha persisted reply.")),
      );

      // Create conversation B -> stream resets cleanly with zero ghost items from A.
      await app1.press("id:main-new-chat-button");
      await app1.waitUntil(() => AgentBridge.listConversations(false).length === 2);
      convBId = AgentBridge.listConversations(false).find(
        (c) => c.id !== convAId,
      )!.id;
      await app1.waitUntil(
        () =>
          app1.shows("id:stream-empty-state") &&
          UiBridge.getSnapshot().blocks.length === 0,
      );

      await app1.type("id:main-composer-input", "Beta question");
      await app1.press("id:main-send-button");
      await app1.waitUntil(() =>
        app1.texts().some((t) => t.includes("Beta persisted reply.")),
      );

      // Rename conversation B inline.
      await app1.press(`id:conv-rename-${convBId}`);
      await app1.waitFor(`id:conv-rename-input-${convBId}`);
      await app1.clear(`id:conv-rename-input-${convBId}`);
      await app1.type(`id:conv-rename-input-${convBId}`, "Renamed Beta");
      await app1.press(`id:conv-rename-save-${convBId}`);
      await app1.waitUntil(() =>
        app1.texts().some((t) => t.includes("Renamed Beta")),
      );

      // Create throwaway conversation C and delete it.
      await app1.press("id:main-new-chat-button");
      await app1.waitUntil(() => AgentBridge.listConversations(false).length === 3);
      convCId = AgentBridge.listConversations(false).find(
        (c) => c.id !== convAId && c.id !== convBId,
      )!.id;
      await app1.press(`id:conv-delete-${convCId}`);
      await app1.waitUntil(() => AgentBridge.listConversations(false).length === 2);

      // Switch back to convA so convA is persisted as active before restart.
      await app1.press(`id:conv-item-${convAId}`);
      await app1.waitUntil(() =>
        app1.texts().some((t) => t.includes("Alpha persisted reply.")),
      );

      // Simulate full application restart against the EXACT same dataDir.
      AgentBridge.configureTestMockRuntime(
        JSON.stringify({
          data_dir: dataDir,
          coalesce_window_ms: 16,
          steps: [],
        }),
      );

      const app2 = await open("../../App.tsx", {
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

      await app2.reopen();
      await app2.waitUntil(() =>
        app2.texts().some((t) => t.includes("Alpha persisted reply.")),
      );

      // Verify sidebar, historical messages, and persisted file:// image blob path under dataDir/blobs.
      const restoredTexts = app2.texts();
      expect(restoredTexts.some((t) => t.includes("Renamed Beta"))).toBe(true);
      expect(app2.shows(`id:conv-item-${convCId}`)).toBe(false);
      expect(
        restoredTexts.some((t) => t.includes("Alpha question with image")),
      ).toBe(true);
      expect(
        restoredTexts.some(
          (t) =>
            t.includes("file://") &&
            t.includes("blobs") &&
            t.includes(expectedBlobId.slice(0, 8)),
        ),
      ).toBe(true);

      // Switch to Renamed Beta after restart and confirm its persisted history hydrates too.
      await app2.press(`id:conv-item-${convBId}`);
      await app2.waitUntil(() =>
        UiBridge.getSnapshot().blocks.some((b) =>
          b.content.includes("Beta persisted reply."),
        ),
      );
      expect(
        UiBridge.getSnapshot().blocks.some((b) =>
          b.content.includes("Alpha persisted reply."),
        ),
      ).toBe(false);
    } finally {
      AgentBridge.resetTestRuntime();
      await removeDirRecursive(dataDir);
    }
  });

  // ---------------------------------------------------------------------------
  // E2E 5: Settings persistence, API key masking, Tray sync, and connectivity probe
  // ---------------------------------------------------------------------------
  test(`[${platform}] E2E 5: SettingsPanel persists config, syncs Tray safety valve, masks secrets, and runs connectivity probes`, async () => {
    const dataDir = makeTempDataDir(`settings-${platform}`);
    AgentBridge.configureTestMockRuntime(
      JSON.stringify({
        data_dir: dataDir,
        connectivity: {
          ok: true,
          provider_id: "mock",
          model: "gemini-2.5-pro",
          latency_ms: 88,
          endpoint: "https://generativelanguage.googleapis.com",
          used_proxy: true,
          message: "Mock Gemini reachable",
        },
      }),
    );

    try {
      const trayUpdates: Array<CapturedTrayOptions | null> = [];
      const findSafetySubmenu = () => {
        for (let i = trayUpdates.length - 1; i >= 0; i -= 1) {
          const item = trayUpdates[i]?.menu?.find((m) =>
            m.label?.startsWith("Output Safety Mode"),
          );
          if (item?.submenu) return item.submenu;
        }
        return [];
      };

      const app = await open("../../App.tsx", {
        platform,
        width: 1120,
        height: 760,
        modules: {
          "nsh/desktop": {
            "Tray.set": (options: CapturedTrayOptions | null) => {
              trayUpdates.push(options);
            },
            "GlobalShortcut.register": () => true,
            "GlobalShortcut.unregister": () => {},
          },
        },
      });

      await app.reopen();
      await app.press("id:main-toggle-settings");
      await app.waitFor("id:main-settings-panel");

      // Edit proxy, primary model, and output safety mode -> save.
      await app.type("id:settings-proxy-url-input", "http://127.0.0.1:7890");
      await app.clear("id:settings-primary-model-input");
      await app.type("id:settings-primary-model-input", "gemini-2.5-pro");
      await app.press("id:settings-safety-voice_first");
      await app.press("id:settings-save-button");
      await app.waitUntil(() =>
        app.texts().some((t) => t.includes("Settings saved.")),
      );

      // Verify persistence and Tray menu sync.
      const saved = AgentBridge.getSettings();
      expect(saved.provider.proxyUrl).toBe("http://127.0.0.1:7890");
      expect(saved.provider.primaryModel).toBe("gemini-2.5-pro");
      expect(saved.outputSafetyMode).toBe("voice_first");
      await app.waitUntil(() =>
        Boolean(
          findSafetySubmenu().find((i) => i.label === "VoiceFirst")?.checked,
        ),
      );

      // Switch output safety mode to Silent and save -> persists and syncs to Tray menu.
      await app.press("id:settings-safety-silent");
      await app.press("id:settings-save-button");
      await app.waitUntil(() =>
        Boolean(
          findSafetySubmenu().find((i) => i.label === "Silent")?.checked,
        ),
      );
      expect(AgentBridge.getSettings().outputSafetyMode).toBe("silent");

      // Save API key -> input scrubbed, masked hint shown, plaintext NEVER echoed.
      const secretPlaintext = "AIzaSyE2E-Secret-NeverLeak-7788";
      await app.type("id:settings-api-key-input", secretPlaintext);
      await app.press("id:settings-api-key-save");
      await app.waitUntil(() =>
        app.texts().some((t) => t.includes("AIza...7788")),
      );
      expect(app.value("id:settings-api-key-input")).toBe("");
      expect(app.texts().some((t) => t.includes(secretPlaintext))).toBe(false);

      // Connectivity probe success path.
      await app.press("id:settings-test-connectivity-button");
      await app.waitFor("id:settings-connectivity-result");
      expect(app.texts().some((t) => t.includes("88ms"))).toBe(true);
      expect(app.texts().some((t) => t.includes("Mock Gemini reachable"))).toBe(
        true,
      );

      // Clear API key -> returns to unconfigured state.
      await app.press("id:settings-api-key-clear");
      await app.waitUntil(() =>
        app.texts().some((t) => t.includes("No API key configured")),
      );
      expect(AgentBridge.getSecretStatus().hasKey).toBe(false);

      // Reconfigure mock connectivity failure on same dataDir and verify error presentation.
      AgentBridge.configureTestMockRuntime(
        JSON.stringify({
          data_dir: dataDir,
          connectivity: {
            ok: false,
            provider_id: "mock",
            model: "gemini-2.5-pro",
            latency_ms: 12,
            endpoint: "https://generativelanguage.googleapis.com",
            used_proxy: false,
            error_kind: "auth_error",
            message: "Invalid mock API key",
          },
        }),
      );
      await app.press("id:settings-test-connectivity-button");
      await app.waitFor("id:settings-connectivity-error");
      expect(app.texts().some((t) => t.includes("auth_error"))).toBe(true);
      expect(app.texts().some((t) => t.includes("Invalid mock API key"))).toBe(
        true,
      );
    } finally {
      AgentBridge.resetTestRuntime();
      await removeDirRecursive(dataDir);
    }
  });
}
