import { host, mount, signal, Text, View } from "nsh";
import { Window } from "nsh/desktop";
import type {
  JsApprovalDecisionInput,
  JsBlockSnapshot,
  JsConnectivityResult,
  JsSecretStatusView,
  JsSettingsView,
  JsStateAxesSnapshot,
} from "furifuri-native";
import { ApprovalCard } from "./ApprovalCard";
import { CapsuleView } from "./CapsuleView";
import { FrozenMarkdownStream } from "./FrozenMarkdownStream";
import { ReasoningBlock } from "./ReasoningBlock";
import { SettingsPanel } from "./SettingsPanel";
import { ToolCallCard } from "./ToolCallCard";

function defaultSettings(): JsSettingsView {
  return {
    provider: {
      providerId: "gemini",
      apiBaseUrl: "https://generativelanguage.googleapis.com",
      primaryModel: "gemini-3.8-flash",
      liteModel: "gemini-3.5-flash-lite",
      proxyUrl: null,
      forceDirect: false,
      requestTimeoutMs: 60000,
    },
    outputSafetyMode: "auto",
    pttBinding: {
      kind: "single_modifier",
      modifier: "right_alt_option",
      modifiers: [],
      key: null,
    },
    showL0Badge: false,
    quickAskShortcut: "mod+shift+k",
    activeConversationId: "conv-1",
  };
}

function StreamScenario() {
  const blocks = signal<JsBlockSnapshot[]>([]);
  const epoch = signal(1);
  const conversationId = signal("conv-a");
  const lastResolved = signal("none");
  const lastLink = signal("none");

  const startFirstActiveBlock = () => {
    blocks.set([
      {
        blockId: "b1",
        turnId: "t1",
        role: "assistant",
        kind: "markdown",
        content: "First streaming token…",
        completed: false,
        lastSeq: 1,
      },
    ]);
  };

  const loadMultiActiveTurn = () => {
    blocks.set([
      {
        blockId: "u1",
        turnId: "t1",
        role: "user",
        kind: "markdown",
        content: "Inspect `src/app.ts` and see [docs](https://example.com/docs)",
        completed: true,
        lastSeq: 1,
      },
      {
        blockId: "img1",
        turnId: "t1",
        role: "user",
        kind: "image",
        content: "file:///tmp/furifuri-demo.png",
        completed: true,
        lastSeq: 2,
        meta: {
          metaType: "image",
          blobId: "abcdef0123456789",
          mime: "image/png",
          width: 640,
          height: 480,
          byteLen: 2048,
          caption: "Screenshot preview",
        },
      },
      {
        blockId: "md1",
        turnId: "t1",
        role: "assistant",
        kind: "markdown",
        content: [
          "1. Ordered first item",
          "2. Ordered second with `inline_fn()`",
          "",
          "| ColA | ColB |",
          "| --- | --- |",
          "| val1 | val2 |",
        ].join("\n"),
        completed: true,
        lastSeq: 3,
      },
      {
        blockId: "ap-frozen",
        turnId: "t1",
        role: "system",
        kind: "artifact_card",
        content: "Write config file",
        completed: true,
        lastSeq: 4,
        meta: {
          metaType: "approval",
          requestId: "req-frozen-1",
          toolName: "write_file",
          summary: "Write config file",
          argsJson: '{"path":"config.json"}',
          status: "pending",
        },
      },
      // Concurrent active blocks in turn 2 (must stay in chronological order inside footer)
      {
        blockId: "r-active",
        turnId: "t2",
        role: "assistant",
        kind: "reasoning",
        content: "Checking workspace files before calling tools.",
        completed: false,
        lastSeq: 5,
        meta: { metaType: "reasoning", collapsed: false },
      },
      {
        blockId: "tc-active",
        turnId: "t2",
        role: "tool",
        kind: "tool_call",
        content: "",
        completed: false,
        lastSeq: 6,
        meta: {
          metaType: "tool_call",
          callId: "c-2",
          toolName: "read_file",
          argsJson: '{"path":"README.md"}',
          status: "running",
          cancelPolicy: "abortable",
          isError: false,
        },
      },
      {
        blockId: "ap-active",
        turnId: "t2",
        role: "system",
        kind: "artifact_card",
        content: "Execute shell command",
        completed: false,
        lastSeq: 7,
        meta: {
          metaType: "approval",
          requestId: "req-active-2",
          toolName: "run_shell",
          summary: "Execute shell command",
          argsJson: '{"cmd":"ls"}',
          status: "pending",
        },
      },
      {
        blockId: "err-active",
        turnId: "t2",
        role: "system",
        kind: "error_notice",
        content: "Temporary rate limit hit",
        completed: false,
        lastSeq: 8,
        meta: {
          metaType: "error",
          failureKind: "retryable",
          retryable: true,
          retryAfterMs: 1500,
          detail: "HTTP 429",
        },
      },
    ]);
  };

  const approveFrozenInPlace = () => {
    blocks.update((prev) =>
      prev.map((b) =>
        b.blockId === "ap-frozen"
          ? {
              ...b,
              lastSeq: b.lastSeq + 1,
              meta: {
                ...(b.meta ?? { metaType: "approval" }),
                status: "approved",
                reason: "User clicked approve",
              },
            }
          : b,
      ),
    );
  };

  const switchConversationEpoch = () => {
    conversationId.set("conv-b");
    epoch.set(2);
    blocks.set([
      {
        blockId: "b-new",
        turnId: "t-new",
        role: "assistant",
        kind: "markdown",
        content: "Fresh conversation B message",
        completed: true,
        lastSeq: 1,
      },
    ]);
  };

  const loadImageTrustBoundaryCases = () => {
    blocks.set([
      {
        blockId: "img-trusted",
        turnId: "t-img",
        role: "user",
        kind: "image",
        content: "",
        completed: true,
        lastSeq: 1,
        meta: {
          metaType: "image",
          blobId: "trustedblob01",
          mime: "image/png",
          width: 320,
          height: 240,
          byteLen: 1024,
        },
      },
      {
        blockId: "img-content-file",
        turnId: "t-img",
        role: "user",
        kind: "image",
        content: "file:///tmp/furifuri-test/blobs/contentonly02.png",
        completed: true,
        lastSeq: 2,
        meta: {
          metaType: "image",
          blobId: "contentonly02",
          mime: "image/png",
          width: 320,
          height: 240,
          byteLen: 1024,
        },
      },
      {
        blockId: "img-traversal",
        turnId: "t-img",
        role: "user",
        kind: "image",
        content: "",
        completed: true,
        lastSeq: 3,
        meta: {
          metaType: "image",
          blobId: "travblob03",
          mime: "image/png",
          width: 320,
          height: 240,
          byteLen: 1024,
        },
      },
      {
        blockId: "img-mismatch",
        turnId: "t-img",
        role: "user",
        kind: "image",
        content: "",
        completed: true,
        lastSeq: 4,
        meta: {
          metaType: "image",
          blobId: "expected04",
          mime: "image/png",
          width: 320,
          height: 240,
          byteLen: 1024,
        },
      },
    ]);
  };

  const resolveHarnessImageUrl = (block: JsBlockSnapshot): string | null => {
    switch (block.blockId) {
      case "img-trusted":
        return "file:///Users/demo/Library/Application%20Support/furifuri/blobs/trustedblob01.png";
      case "img-traversal":
        return "file:///tmp/furifuri/%2e%2e/secret/blobs/travblob03.png";
      case "img-mismatch":
        return "file:///tmp/furifuri/blobs/otherblob99.png";
      default:
        return null;
    }
  };

  return (
    <View testID="harness-stream-root" class="flex-1 p-3 gap-2 bg-background">
      <View class="flex-row flex-wrap gap-1.5">
        <View testID="btn-stream-first" class="px-2 py-1 bg-secondary rounded" onPress={startFirstActiveBlock}>
          <Text class="text-xs">FirstActive</Text>
        </View>
        <View testID="btn-stream-multi" class="px-2 py-1 bg-secondary rounded" onPress={loadMultiActiveTurn}>
          <Text class="text-xs">LoadMulti</Text>
        </View>
        <View testID="btn-stream-meta-update" class="px-2 py-1 bg-secondary rounded" onPress={approveFrozenInPlace}>
          <Text class="text-xs">ApproveFrozenMeta</Text>
        </View>
        <View testID="btn-stream-switch-epoch" class="px-2 py-1 bg-secondary rounded" onPress={switchConversationEpoch}>
          <Text class="text-xs">SwitchEpoch</Text>
        </View>
        <View testID="btn-stream-image-trust" class="px-2 py-1 bg-secondary rounded" onPress={loadImageTrustBoundaryCases}>
          <Text class="text-xs">ImageTrustCases</Text>
        </View>
      </View>
      <Text testID="stream-resolved-log" class="text-xs">{`resolved:${lastResolved()}`}</Text>
      <Text testID="stream-link-log" class="text-xs">{`link:${lastLink()}`}</Text>
      <FrozenMarkdownStream
        testID="harness-stream"
        blocks={blocks}
        epoch={epoch}
        conversationId={conversationId}
        onResolveApproval={(d: JsApprovalDecisionInput) => {
          lastResolved.set(`${d.requestId}:${d.approved ? "approved" : "denied"}`);
        }}
        onOpenLink={(href) => lastLink.set(href)}
        resolveImageUrl={resolveHarnessImageUrl}
      />
    </View>
  );
}

function ReasoningScenario() {
  const block = signal<JsBlockSnapshot>({
    blockId: "r1",
    turnId: "t1",
    role: "assistant",
    kind: "reasoning",
    content: "Step 1: analyze requirements.\nStep 2: verify edge cases carefully.",
    completed: true,
    lastSeq: 3,
    meta: {
      metaType: "reasoning",
      collapsed: true,
      durationMs: 1250,
    },
  });

  return (
    <View testID="harness-reasoning-root" class="flex-1 p-3 gap-2 bg-background">
      <View
        testID="btn-reasoning-stream"
        class="px-2 py-1 bg-secondary rounded"
        onPress={() =>
          block.update((b) => ({
            ...b,
            completed: false,
            meta: { ...(b.meta ?? { metaType: "reasoning" }), collapsed: false },
          }))
        }
      >
        <Text class="text-xs">SetStreaming</Text>
      </View>
      <ReasoningBlock block={block} testID="test-reasoning" />
    </View>
  );
}

function ToolScenario() {
  const blocks: JsBlockSnapshot[] = [
    {
      blockId: "tc-run",
      turnId: "t1",
      kind: "tool_call",
      content: "",
      completed: false,
      lastSeq: 1,
      meta: {
        metaType: "tool_call",
        callId: "c1",
        toolName: "web_search",
        argsJson: '{"query":"furifuri"}',
        status: "running",
        cancelPolicy: "abortable",
        isError: false,
      },
    },
    {
      blockId: "tc-ok",
      turnId: "t1",
      kind: "tool_call",
      content: "",
      completed: true,
      lastSeq: 2,
      meta: {
        metaType: "tool_call",
        callId: "c2",
        toolName: "write_note",
        argsJson: '{"file":"todo.md"}',
        resultJson: '{"saved":true}',
        status: "succeeded",
        cancelPolicy: "must_complete",
        durationMs: 320,
        isError: false,
      },
    },
    {
      blockId: "tc-cancel",
      turnId: "t1",
      kind: "tool_call",
      content: "[Cancelled by user barge-in]",
      completed: true,
      lastSeq: 3,
      meta: {
        metaType: "tool_call",
        callId: "c3",
        toolName: "shell_exec",
        argsJson: '{"cmd":"sleep 30"}',
        status: "cancelled",
        cancelPolicy: "needs_user_confirm",
        isError: true,
      },
    },
    {
      blockId: "tc-fail",
      turnId: "t1",
      kind: "tool_call",
      content: "",
      completed: true,
      lastSeq: 4,
      meta: {
        metaType: "tool_call",
        callId: "c4",
        toolName: "fetch_url",
        argsJson: '{"url":"https://bad.invalid"}',
        resultJson: "DNS resolution failed",
        status: "failed",
        cancelPolicy: "abortable",
        durationMs: 1450,
        isError: true,
      },
    },
  ];

  return (
    <View testID="harness-tool-root" class="flex-1 p-3 gap-2 bg-background">
      {blocks.map((b) => (
        <ToolCallCard block={b} testID={b.blockId} />
      ))}
    </View>
  );
}

function ApprovalScenario() {
  const decisionLog = signal("none");
  const deferredCalls = signal(0);
  const emptyReqCalls = signal(0);
  const block = signal<JsBlockSnapshot>({
    blockId: "ap-1",
    turnId: "t1",
    kind: "artifact_card",
    content: "Delete temporary cache folder",
    completed: false,
    lastSeq: 1,
    meta: {
      metaType: "approval",
      requestId: "req-42",
      toolName: "delete_dir",
      summary: "Delete temporary cache folder",
      argsJson: '{"path":"/tmp/cache"}',
      status: "pending",
    },
  });
  const deferredBlock = signal<JsBlockSnapshot>({
    blockId: "ap-deferred",
    turnId: "t1",
    kind: "artifact_card",
    content: "Restart background worker",
    completed: false,
    lastSeq: 2,
    meta: {
      metaType: "approval",
      requestId: "req-deferred-9",
      toolName: "restart_worker",
      summary: "Restart background worker",
      argsJson: "{}",
      status: "pending",
    },
  });
  const emptyReqBlock: JsBlockSnapshot = {
    blockId: "ap-empty-req",
    turnId: "t1",
    kind: "artifact_card",
    content: "Missing request id action",
    completed: false,
    lastSeq: 3,
    meta: {
      metaType: "approval",
      requestId: "   ",
      toolName: "noop_tool",
      summary: "Missing request id action",
      argsJson: "{}",
      status: "pending",
    },
  };

  return (
    <View testID="harness-approval-root" class="flex-1 p-3 gap-2 bg-background">
      <Text testID="approval-decision-log" class="text-xs">{`decision:${decisionLog()}`}</Text>
      <Text testID="approval-deferred-log" class="text-xs">{`deferredCalls:${deferredCalls()}`}</Text>
      <Text testID="approval-empty-req-log" class="text-xs">{`emptyReqCalls:${emptyReqCalls()}`}</Text>
      <View
        testID="btn-approval-expire"
        class="px-2 py-1 bg-secondary rounded"
        onPress={() =>
          block.update((b) => ({
            ...b,
            completed: true,
            meta: { ...(b.meta ?? { metaType: "approval" }), status: "expired" },
          }))
        }
      >
        <Text class="text-xs">Expire</Text>
      </View>
      <ApprovalCard
        block={block}
        testID="test-approval"
        onResolve={(decision) => {
          decisionLog.set(`${decision.requestId}:${decision.approved ? "approved" : "denied"}`);
          block.update((b) => ({
            ...b,
            completed: true,
            meta: {
              ...(b.meta ?? { metaType: "approval" }),
              status: decision.approved ? "approved" : "denied",
            },
          }));
        }}
      />
      <ApprovalCard
        block={deferredBlock}
        testID="test-approval-deferred"
        onResolve={() => {
          // Intentionally does NOT immediately mutate meta.status (simulating 16-33ms coalescing gap).
          deferredCalls.update((c) => c + 1);
        }}
      />
      <ApprovalCard
        block={emptyReqBlock}
        testID="test-approval-empty-req"
        onResolve={() => {
          emptyReqCalls.update((c) => c + 1);
        }}
      />
    </View>
  );
}

function SettingsScenario(params: Record<string, unknown>) {
  const settings = signal<JsSettingsView>(defaultSettings());
  const isEnv = Boolean(params.envOverride);
  const secretStatus = signal<JsSecretStatusView>(
    isEnv
      ? { hasKey: true, source: "env_var", maskedHint: "AIza...ENV1" }
      : { hasKey: false, source: "none", maskedHint: null },
  );
  const savedSettingsJson = signal("none");
  const savedApiKeyLen = signal(0);
  const connectivityMode = signal<"ok" | "fail">(
    params.connectivityFail ? "fail" : "ok",
  );
  const pendingProbes: Array<(res: JsConnectivityResult) => void> = [];

  return (
    <View testID="harness-settings-root" class="flex-1 p-3 gap-2 bg-background">
      <View class="flex-row flex-wrap gap-2">
        <View
          testID="btn-resolve-probe-ok"
          class="px-2 py-1 bg-secondary rounded"
          onPress={() => {
            const resolver = pendingProbes.pop();
            resolver?.({
              ok: true,
              providerId: "gemini",
              model: settings().provider.primaryModel,
              latencyMs: 142,
              endpoint: settings().provider.apiBaseUrl,
              usedProxy: Boolean(settings().provider.proxyUrl && !settings().provider.forceDirect),
              errorKind: null,
              message: "Healthy response from Gemini",
            });
          }}
        >
          <Text class="text-xs">ResolveProbeOk</Text>
        </View>
        <View
          testID="btn-resolve-probe-err"
          class="px-2 py-1 bg-secondary rounded"
          onPress={() => {
            const resolver = pendingProbes.pop();
            resolver?.({
              ok: false,
              providerId: "gemini",
              model: settings().provider.primaryModel,
              latencyMs: 0,
              endpoint: settings().provider.apiBaseUrl,
              usedProxy: false,
              errorKind: "auth_error",
              message: "Invalid API key",
            });
          }}
        >
          <Text class="text-xs">ResolveProbeErr</Text>
        </View>
        <View
          testID="btn-resolve-stale-first-probe"
          class="px-2 py-1 bg-secondary rounded"
          onPress={() => {
            const oldest = pendingProbes.shift();
            oldest?.({
              ok: false,
              providerId: "gemini",
              model: "stale-model",
              latencyMs: 999,
              endpoint: settings().provider.apiBaseUrl,
              usedProxy: false,
              errorKind: "network_error",
              message: "STALE_PROBE_SHOULD_NOT_APPLY",
            });
          }}
        >
          <Text class="text-xs">ResolveStaleFirst</Text>
        </View>
        <View
          testID="btn-toggle-env-override"
          class="px-2 py-1 bg-secondary rounded"
          onPress={() => {
            secretStatus.set({
              hasKey: true,
              source: "env_var",
              maskedHint: "AIza...ENV9",
            });
          }}
        >
          <Text class="text-xs">EnableEnvOverride</Text>
        </View>
        <View
          testID="btn-disable-env-override"
          class="px-2 py-1 bg-secondary rounded"
          onPress={() => {
            secretStatus.set({
              hasKey: false,
              source: "none",
              maskedHint: null,
            });
          }}
        >
          <Text class="text-xs">DisableEnvOverride</Text>
        </View>
      </View>

      <Text testID="settings-saved-log" class="text-xs">{savedSettingsJson()}</Text>
      <Text testID="settings-apikey-len" class="text-xs">{`keyLen:${savedApiKeyLen()}`}</Text>

      <SettingsPanel
        settings={settings}
        secretStatus={secretStatus}
        onSaveApiKey={(key) => {
          savedApiKeyLen.set(key.length);
          const next: JsSecretStatusView = {
            hasKey: true,
            source: "keychain",
            maskedHint: `${key.slice(0, 4)}...${key.slice(-4)}`,
          };
          secretStatus.set(next);
          return next;
        }}
        onClearApiKey={() => {
          const next: JsSecretStatusView = {
            hasKey: false,
            source: "none",
            maskedHint: null,
          };
          secretStatus.set(next);
          return next;
        }}
        onSaveSettings={(next) => {
          settings.set(next);
          savedSettingsJson.set(JSON.stringify(next));
          return next;
        }}
        onTestConnectivity={() =>
          new Promise<JsConnectivityResult>((resolve) => {
            if (params.manualProbe) {
              pendingProbes.push(resolve);
              return;
            }
            if (connectivityMode() === "fail") {
              resolve({
                ok: false,
                providerId: "gemini",
                model: settings().provider.primaryModel,
                latencyMs: 0,
                endpoint: settings().provider.apiBaseUrl,
                usedProxy: false,
                errorKind: "network_error",
                message: "Proxy unreachable",
              });
            } else {
              resolve({
                ok: true,
                providerId: "gemini",
                model: settings().provider.primaryModel,
                latencyMs: 88,
                endpoint: settings().provider.apiBaseUrl,
                usedProxy: false,
                errorKind: null,
                message: "OK",
              });
            }
          })
        }
      />
    </View>
  );
}

function CapsuleScenario() {
  const expanded = signal(false);
  const openMainCount = signal(0);
  const interruptCount = signal(0);
  const axes = signal<JsStateAxesSnapshot>({
    inputState: "off",
    runState: "idle",
    runningToolIds: [],
    speechState: "silent",
    overlayState: "capsule_visible",
    backgroundTasks: [],
    companionPhase: "idle",
  });

  return (
    <View testID="harness-capsule-root" class="flex-1 p-3 gap-2 bg-background">
      <View class="flex-row flex-wrap gap-1.5">
        <View
          testID="btn-capsule-tool"
          class="px-2 py-1 bg-secondary rounded"
          onPress={() =>
            axes.set({
              inputState: "off",
              runState: "tool_running",
              runningToolIds: ["call-1", "call-2"],
              speechState: "muted",
              overlayState: "background_tasks",
              backgroundTasks: [{ taskId: "bg-1", label: "Indexing", progress: 60 }],
              companionPhase: "tool_running",
            })
          }
        >
          <Text class="text-xs">ToolRunning</Text>
        </View>
        <View
          testID="btn-capsule-bargein"
          class="px-2 py-1 bg-secondary rounded"
          onPress={() =>
            axes.set({
              inputState: "ptt_listening",
              runState: "streaming",
              runningToolIds: [],
              speechState: "speaking",
              speakingSegmentId: "seg-1",
              speakingPlayedMs: 250,
              overlayState: "capsule_visible",
              backgroundTasks: [],
              companionPhase: "listening",
            })
          }
        >
          <Text class="text-xs">PttBargeIn</Text>
        </View>
      </View>

      <Text testID="capsule-actions-log" class="text-xs">
        {`main:${openMainCount()} interrupt:${interruptCount()}`}
      </Text>

      <CapsuleView
        axes={axes}
        expanded={expanded}
        onToggleExpand={() => expanded.update((v) => !v)}
        onOpenMain={() => openMainCount.update((c) => c + 1)}
        onInterrupt={() => interruptCount.update((c) => c + 1)}
      />
    </View>
  );
}

function HarnessApp() {
  const params = (host.params ?? {}) as Record<string, unknown>;
  const scenario = String(params.scenario ?? "stream");

  return (
    <Window
      id="main"
      kind="normal"
      title="M1 UI Harness"
      defaultSize={{ width: 900, height: 720 }}
    >
      {scenario === "stream" ? <StreamScenario /> : null}
      {scenario === "reasoning" ? <ReasoningScenario /> : null}
      {scenario === "tool" ? <ToolScenario /> : null}
      {scenario === "approval" ? <ApprovalScenario /> : null}
      {scenario === "settings" ? <SettingsScenario {...params} /> : null}
      {scenario === "capsule" ? <CapsuleScenario /> : null}
    </Window>
  );
}

mount(HarnessApp);
