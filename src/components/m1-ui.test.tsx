import { expect, open, test } from "nsh/test";
import type { JsBlockSnapshot, JsStateAxesSnapshot } from "furifuri-native";
import {
  computeAudioMeterBars,
  deriveCapsuleCaptionDisplay,
  deriveCapsuleVisualState,
  deriveCompanionPhaseFromAxes,
  formatCaptionBadge,
  formatFollowUpCountdown,
  isTtsFallbackActive,
} from "./CapsuleView";
import {
  canRenderNativeImageSource,
  extractImageSource,
  FrozenBlockCache,
  FrozenBlockSource,
  isTrustedBlobFileImageUrl,
  parseInlineMarkdown,
  parseMarkdownSegments,
  partitionBlocks,
} from "./FrozenMarkdownStream";
import {
  formatReasoningDuration,
  summarizeReasoningText,
} from "./ReasoningBlock";
import {
  defaultVoiceSettingsView,
  formatAudioTransportLabel,
  formatSecretSourceLabel,
  isEnvOverrideSource,
  normalizeVoiceSettings,
  validatePttBinding,
  validateVoiceSettings,
} from "./SettingsPanel";
import { pttKeySettingToBindingInput } from "../windows/window-store";
import {
  formatCancelPolicyLabel,
  resolveToolStatus,
  summarizeToolArgs,
} from "./ToolCallCard";

function makeBlock(
  overrides: Partial<JsBlockSnapshot> & { turnId: string; blockId: string },
): JsBlockSnapshot {
  return {
    kind: "markdown",
    role: "assistant",
    content: "",
    completed: true,
    lastSeq: 1,
    ...overrides,
  };
}

// -----------------------------------------------------------------------------
// 1. Pure unit tests: Markdown parsing, partitioning, FrozenBlockSource, helpers
// -----------------------------------------------------------------------------

test("parseMarkdownSegments parses tables, ordered lists, headings, code fences, and inline tokens", () => {
  const md = [
    "# Title",
    "1. First ordered item with `const a = 1`",
    "2. Second ordered item with [Furifuri](https://example.com/furi)",
    "",
    "| Tool | Policy | Notes |",
    "| --- | :---: | ---: |",
    "| search | abortable | see `grep` |",
    "| write | must_complete | https://example.com/spec |",
    "",
    "Paragraph with `inline` and [safe](https://example.com) and [bad](javascript:alert(1)).",
  ].join("\n");

  const segments = parseMarkdownSegments(md);
  expect(segments.map((s) => s.type)).toEqual([
    "heading",
    "ordered",
    "ordered",
    "table",
    "paragraph",
  ]);

  expect(segments[1]).toEqual({
    type: "ordered",
    index: 1,
    text: "First ordered item with `const a = 1`",
  });
  expect(segments[3]).toEqual({
    type: "table",
    headers: ["Tool", "Policy", "Notes"],
    rows: [
      ["search", "abortable", "see `grep`"],
      ["write", "must_complete", "https://example.com/spec"],
    ],
  });

  const inline = parseInlineMarkdown(
    "Use `cargo test` via [Docs](https://docs.rs) or https://example.com/path. Ignore [xss](javascript:alert(1)).",
  );
  expect(inline).toEqual([
    { type: "text", text: "Use " },
    { type: "code", code: "cargo test" },
    { type: "text", text: " via " },
    { type: "link", label: "Docs", href: "https://docs.rs" },
    { type: "text", text: " or " },
    { type: "link", label: "https://example.com/path", href: "https://example.com/path" },
    { type: "text", text: ". Ignore [xss](javascript:alert(1))." },
  ]);

  // Unsafe schemes, protocol-relative URLs, whitespace, and control chars must degrade to plain text.
  const rejected = parseInlineMarkdown(
    "[local](file:///etc/passwd) [proto](//evil.com/x) [data](data:text/html,hi) [sp](https://example.com/a b) [ctrl](https://example.com/\u0007x)",
  );
  expect(rejected.every((t) => t.type === "text")).toBe(true);

  // Allowed safe targets: https, http, mailto, #anchor, single-slash relative path.
  const allowed = parseInlineMarkdown(
    "[m](mailto:a@b.com) [h](#sec) [r](/docs/guide) [dot](./a) [up](../b)",
  );
  expect(allowed.filter((t) => t.type === "link")).toEqual([
    { type: "link", label: "m", href: "mailto:a@b.com" },
    { type: "link", label: "h", href: "#sec" },
    { type: "link", label: "r", href: "/docs/guide" },
    { type: "link", label: "dot", href: "./a" },
    { type: "link", label: "up", href: "../b" },
  ]);
});

test("F-08 image file:// trust boundary allows only validated authoritative resolver blob URLs", () => {
  // Valid POSIX, macOS percent-encoded spaces, Windows drive, localhost, case-insensitive extension.
  expect(
    isTrustedBlobFileImageUrl(
      "file:///Users/alice/Library/Application%20Support/furifuri/blobs/abc123def.png",
      "abc123def",
    ),
  ).toBe(true);
  expect(
    isTrustedBlobFileImageUrl(
      "file:///C:/Users/Alice%20Smith/AppData/Local/furifuri/blobs/ABC123DEF.WEBP",
      "abc123def",
    ),
  ).toBe(true);
  expect(
    isTrustedBlobFileImageUrl(
      "file://localhost/tmp/furifuri-test-1/blobs/blob_42.jpg",
      "blob_42",
    ),
  ).toBe(true);
  expect(
    isTrustedBlobFileImageUrl(
      "file:///tmp/furifuri-test-1/blobs/blob-no-ext",
      "blob-no-ext",
    ),
  ).toBe(true);

  // Reject encoded traversal (`%2e%2e`, `%5c..`), malformed percent encoding, raw whitespace/control chars.
  expect(
    isTrustedBlobFileImageUrl(
      "file:///tmp/furifuri/%2e%2e/secret/blobs/abc123.png",
      "abc123",
    ),
  ).toBe(false);
  expect(
    isTrustedBlobFileImageUrl(
      "file:///tmp/furifuri/dir%5c..%5cblobs/abc123.png",
      "abc123",
    ),
  ).toBe(false);
  expect(
    isTrustedBlobFileImageUrl("file:///tmp/blobs/%E0%A4%A", "abc123"),
  ).toBe(false);
  expect(
    isTrustedBlobFileImageUrl(
      "file:///tmp/my dir/blobs/abc123.png",
      "abc123",
    ),
  ).toBe(false);
  expect(
    isTrustedBlobFileImageUrl(
      "file:///tmp/blobs/abc123.png%00.txt",
      "abc123",
    ),
  ).toBe(false);

  // Reject mismatched blobId, empty blobId, non-blobs parent, remote host, disallowed extension.
  expect(
    isTrustedBlobFileImageUrl("file:///tmp/blobs/other999.png", "abc123"),
  ).toBe(false);
  expect(
    isTrustedBlobFileImageUrl("file:///tmp/blobs/abc123.png", ""),
  ).toBe(false);
  expect(
    isTrustedBlobFileImageUrl("file:///tmp/blobs/abc123.png", null),
  ).toBe(false);
  expect(
    isTrustedBlobFileImageUrl("file:///tmp/notblobs/abc123.png", "abc123"),
  ).toBe(false);
  expect(
    isTrustedBlobFileImageUrl("file://evil.host/blobs/abc123.png", "abc123"),
  ).toBe(false);
  expect(
    isTrustedBlobFileImageUrl("file:///tmp/blobs/abc123.sh", "abc123"),
  ).toBe(false);

  // Source-based trust boundary: block.content fallback `file://` is ALWAYS rejected even if path matches.
  const contentFallbackBlock = makeBlock({
    turnId: "t1",
    blockId: "img-fallback",
    kind: "image",
    content: "file:///tmp/data/blobs/abc123.png",
    meta: { metaType: "image", blobId: "abc123", mime: "image/png" },
  });
  const untrustedSource = extractImageSource(contentFallbackBlock);
  expect(untrustedSource?.fromTrustedResolver).toBe(false);
  expect(canRenderNativeImageSource(untrustedSource, "abc123")).toBe(false);

  // Authoritative resolveImageUrl returning valid `/blobs/<blobId>.png` is allowed.
  const trustedSource = extractImageSource(
    contentFallbackBlock,
    () => "file:///tmp/data/blobs/abc123.png",
  );
  expect(trustedSource?.fromTrustedResolver).toBe(true);
  expect(canRenderNativeImageSource(trustedSource, "abc123")).toBe(true);

  // Regular Markdown links MUST continue to reject `file://` even when targeting `/blobs/`.
  const mdFileLink = parseInlineMarkdown(
    "[blob](file:///tmp/data/blobs/abc123.png)",
  );
  expect(mdFileLink.every((t) => t.type === "text")).toBe(true);
});

test("partitionBlocks preserves contiguous frozen prefix and chronological multi-active tail", () => {
  const blocks: JsBlockSnapshot[] = [
    makeBlock({ turnId: "t1", blockId: "b1", completed: true }),
    makeBlock({ turnId: "t1", blockId: "b2", completed: true }),
    makeBlock({ turnId: "t2", blockId: "r1", kind: "reasoning", completed: false }),
    makeBlock({ turnId: "t2", blockId: "tc1", kind: "tool_call", completed: true }),
    makeBlock({ turnId: "t2", blockId: "tc2", kind: "tool_call", completed: false }),
    makeBlock({ turnId: "t2", blockId: "ap1", kind: "artifact_card", completed: false }),
  ];

  const { splitIdx, frozenPrefix, activeTail } = partitionBlocks(blocks);
  expect(splitIdx).toBe(2);
  expect(frozenPrefix.map((b) => b.blockId)).toEqual(["b1", "b2"]);
  // Even though tc1 completed, it stays in activeTail after r1 so chronological order never inverts.
  expect(activeTail.map((b) => b.blockId)).toEqual(["r1", "tc1", "tc2", "ap1"]);
});

test("FrozenBlockSource handles O(1) tail append, epoch reset, >2048 head eviction, and in-place frozen meta updates", () => {
  const b0 = makeBlock({ turnId: "t1", blockId: "b0", content: "hello", lastSeq: 1 });
  const b1 = makeBlock({
    turnId: "t1",
    blockId: "ap1",
    kind: "artifact_card",
    content: "Approve?",
    lastSeq: 2,
    meta: {
      metaType: "approval",
      requestId: "req-1",
      toolName: "write_file",
      summary: "Approve?",
      argsJson: "{}",
      status: "pending",
    },
  });
  const b2 = makeBlock({ turnId: "t1", blockId: "b2", content: "done", lastSeq: 3 });

  const s1 = new FrozenBlockSource([b0, b1], 1);
  const s2 = new FrozenBlockSource([b0, b1, b2], 1);
  // 1. O(1) tail append
  expect(s2.spliceFrom(s1)).toEqual([2, 0, 1]);

  // 2. Conversation / epoch switch -> full replace (undefined)
  const sEpoch2 = new FrozenBlockSource([b0, b1, b2], 2);
  expect(sEpoch2.spliceFrom(s2)).toBeUndefined();

  // 3. In-place meta update on already-frozen approval block at index 1 -> exact [1, 1, 1]
  const b1Approved: JsBlockSnapshot = {
    ...b1,
    lastSeq: 4,
    meta: {
      ...(b1.meta!),
      status: "approved",
    },
  };
  const sMetaUpdated = new FrozenBlockSource([b0, b1Approved, b2], 1);
  expect(sMetaUpdated.spliceFrom(s2)).toEqual([1, 1, 1]);
  expect(s2.equalsPrefix([b0, b1Approved, b2])).toBe(false);

  // 4. Sliding window >2048 block head eviction -> clean full replace (undefined, no ghost items)
  const windowA: JsBlockSnapshot[] = [];
  for (let i = 0; i < 2048; i += 1) {
    windowA.push(makeBlock({ turnId: "t-big", blockId: `b-${i}`, content: `line ${i}`, lastSeq: i + 1 }));
  }
  const windowB = [
    ...windowA.slice(2),
    makeBlock({ turnId: "t-big", blockId: "b-2048", content: "line 2048", lastSeq: 2049 }),
    makeBlock({ turnId: "t-big", blockId: "b-2049", content: "line 2049", lastSeq: 2050 }),
  ];
  const srcBigA = new FrozenBlockSource(windowA, 1);
  const srcBigB = new FrozenBlockSource(windowB, 1);
  expect(srcBigB.length).toBe(2048);
  expect(srcBigB.at(0).blockId).toBe("b-2");
  expect(srcBigB.at(2047).blockId).toBe("b-2049");
  expect(srcBigB.spliceFrom(srcBigA)).toBeUndefined();
});

test("FrozenBlockCache, ReasoningBlock, ToolCallCard, SettingsPanel, and CapsuleView pure derivations", () => {
  const cache = new FrozenBlockCache();
  const block = makeBlock({ turnId: "t1", blockId: "b1", content: "1. one\n2. two", lastSeq: 1 });
  expect(cache.getOrFreeze(block).parseCount).toBe(1);
  expect(cache.getOrFreeze(block).parseCount).toBe(1);

  expect(formatReasoningDuration(450)).toBe("450ms");
  expect(formatReasoningDuration(1850)).toBe("1.9s");
  expect(summarizeReasoningText("\n  First thought line  \nSecond line")).toBe("First thought line");

  expect(resolveToolStatus({ metaType: "tool_call", status: "succeeded" }, true).normalized).toBe("completed");
  // furifuri-core emits both `status: "cancelled"` and `isError: true` on synthetic barge-in cancellations.
  expect(resolveToolStatus({ metaType: "tool_call", status: "cancelled", isError: true }, true)).toMatchObject({
    normalized: "cancelled",
    label: "Cancelled",
  });
  expect(resolveToolStatus({ metaType: "tool_call", status: "failed", isError: true }, true).normalized).toBe("failed");
  expect(formatCancelPolicyLabel("must_complete")).toBe("Must Finish");
  expect(formatCancelPolicyLabel("needs_user_confirm")).toBe("Ask User");
  expect(summarizeToolArgs('{"path":"a.ts","limit":10}')).toBe('path="a.ts", limit=10');

  expect(isEnvOverrideSource("env_var")).toBe(true);
  expect(formatSecretSourceLabel("env_var")).toBe("EnvOverride");
  expect(formatSecretSourceLabel("keychain")).toBe("Keychain");

  // Orthogonal axes priority invariants matching furifuri-core::derive_companion_phase
  const speakingWhileRunIdle: JsStateAxesSnapshot = {
    inputState: "off",
    runState: "idle",
    runningToolIds: [],
    speechState: "speaking",
    speakingSegmentId: "seg-1",
    speakingPlayedMs: 300,
    overlayState: "capsule_visible",
    backgroundTasks: [],
    companionPhase: "idle", // intentionally stale: derivation from axes must never show Idle!
  };
  expect(deriveCompanionPhaseFromAxes(speakingWhileRunIdle)).toBe("speaking");
  expect(deriveCapsuleVisualState(speakingWhileRunIdle).canInterrupt).toBe(true);
  expect(deriveCapsuleVisualState(speakingWhileRunIdle).pulsing).toBe(true);

  const pttBargeIn: JsStateAxesSnapshot = {
    ...speakingWhileRunIdle,
    inputState: "ptt_listening",
    runState: "tool_running",
    runningToolIds: ["c1"],
  };
  expect(deriveCompanionPhaseFromAxes(pttBargeIn)).toBe("listening");

  // M2 voice helpers: meter bars, caption priority, countdown, transports, voice defaults
  expect(computeAudioMeterBars(null)).toMatchObject({
    active: false,
    source: "idle",
    heights: [3, 3, 3, 3],
  });
  const inBars = computeAudioMeterBars({
    inRms: 0.4,
    outRms: 0.1,
    vadActive: true,
    capturing: true,
    playing: false,
  });
  expect(inBars.active).toBe(true);
  expect(inBars.source).toBe("in");
  expect(inBars.heights[1]).toBeGreaterThan(4);

  const outBars = computeAudioMeterBars({
    inRms: 0,
    outRms: 0.5,
    vadActive: false,
    capturing: false,
    playing: true,
  });
  expect(outBars.active).toBe(true);
  expect(outBars.source).toBe("out");
  expect(outBars.heights[1]).toBeGreaterThan(4);

  expect(
    formatCaptionBadge({
      turnId: "t1",
      segmentId: "s1",
      text: "Tail",
      kind: "tail_summary",
      mode: "tail_summary",
    }),
  ).toBe("Tail");
  expect(
    formatCaptionBadge({
      turnId: "t1",
      segmentId: "s2",
      text: "Bridge",
      kind: "bridge",
      mode: "progressive",
    }),
  ).toBe("Bridge");

  expect(
    deriveCapsuleCaptionDisplay({
      axes: pttBargeIn,
      draftText: "Live partial transcript",
      speechCaption: {
        turnId: "t1",
        segmentId: "s1",
        text: "Old caption",
        kind: "verbatim",
        mode: "verbatim",
      },
      subtitle: "Fallback",
      fallback: "Idle",
    }),
  ).toEqual({ text: "Live partial transcript", badge: "Live", source: "draft" });

  expect(
    deriveCapsuleCaptionDisplay({
      axes: speakingWhileRunIdle,
      draftText: null,
      speechCaption: {
        turnId: "t1",
        segmentId: "s1",
        text: "Code is in the panel.",
        kind: "bridge",
        mode: "progressive",
      },
      subtitle: "Fallback",
      fallback: "Idle",
    }),
  ).toEqual({ text: "Code is in the panel.", badge: "Bridge", source: "caption" });

  expect(formatFollowUpCountdown(5200)).toBe("6s");
  expect(formatFollowUpCountdown(0)).toBe("0s");
  expect(formatFollowUpCountdown(null)).toBeNull();

  // TTS fallback micro-badge predicate: ONLY active when user configured "gemini" and runtime fell back to "os_native".
  expect(isTtsFallbackActive("gemini", "os_native")).toBe(true);
  expect(isTtsFallbackActive("gemini", "gemini")).toBe(false);
  expect(isTtsFallbackActive("os_native", "os_native")).toBe(false);
  expect(isTtsFallbackActive("gemini", "mock")).toBe(false);
  expect(isTtsFallbackActive(null, "os_native")).toBe(false);

  expect(formatAudioTransportLabel("built_in")).toBe("Built-in");
  expect(formatAudioTransportLabel("usb")).toBe("USB");
  expect(formatAudioTransportLabel("bluetooth")).toBe("Bluetooth");
  expect(normalizeVoiceSettings(null)).toEqual(defaultVoiceSettingsView());

  // R-3 validateVoiceSettings mirrors Rust bridge_voice.rs / storage.rs bounds
  const baseVoice = defaultVoiceSettingsView();
  expect(validateVoiceSettings(baseVoice)).toBeNull();
  expect(validateVoiceSettings({ ...baseVoice, followUpWindowMs: 1000, nearFieldRmsRatio: 0 })).toBeNull();
  expect(validateVoiceSettings({ ...baseVoice, followUpWindowMs: 30000, nearFieldRmsRatio: 2, ttsBackend: "os_native" })).toBeNull();
  expect(validateVoiceSettings({ ...baseVoice, sttModel: "   " })).not.toBeNull();
  expect(validateVoiceSettings({ ...baseVoice, ttsModel: "" })).not.toBeNull();
  expect(validateVoiceSettings({ ...baseVoice, ttsVoice: "  " })).not.toBeNull();
  expect(validateVoiceSettings({ ...baseVoice, ttsBackend: "invalid_backend" })).not.toBeNull();
  expect(validateVoiceSettings({ ...baseVoice, followUpWindowMs: 500 })).not.toBeNull();
  expect(validateVoiceSettings({ ...baseVoice, followUpWindowMs: 30001 })).not.toBeNull();
  expect(validateVoiceSettings({ ...baseVoice, followUpWindowMs: 1500.5 })).not.toBeNull();
  expect(validateVoiceSettings({ ...baseVoice, nearFieldRmsRatio: -0.1 })).not.toBeNull();
  expect(validateVoiceSettings({ ...baseVoice, nearFieldRmsRatio: 2.5 })).not.toBeNull();
  expect(validateVoiceSettings({ ...baseVoice, nearFieldRmsRatio: 1e100 })).not.toBeNull();
  expect(validateVoiceSettings({ ...baseVoice, nearFieldRmsRatio: Number.NaN })).not.toBeNull();
  expect(validateVoiceSettings({ ...baseVoice, firstSentenceMinChars: 0 })).not.toBeNull();
  expect(
    validateVoiceSettings({ ...baseVoice, firstSentenceMinChars: 20, speechBudgetChars: 10 }),
  ).not.toBeNull();

  // [R1] validatePttBinding and pttKeySettingToBindingInput blank normalization + invalid key rejection
  expect(
    validatePttBinding({
      kind: "single_modifier",
      modifier: "right_alt_option",
      modifiers: [],
      key: null,
    }),
  ).toBeNull();
  expect(
    validatePttBinding({
      kind: "combo",
      modifier: null,
      modifiers: ["ctrl", "shift"],
      key: "   ",
    }),
  ).toBeNull();
  expect(
    pttKeySettingToBindingInput({
      kind: "combo",
      modifier: null,
      modifiers: ["ctrl", "shift"],
      key: "   ",
    }),
  ).toMatchObject({ kind: "combo", modifiers: ["ctrl", "shift"], key: "Space" });
  expect(
    pttKeySettingToBindingInput({
      kind: "combo",
      modifier: null,
      modifiers: ["ctrl"],
      key: "",
    }),
  ).toMatchObject({ kind: "combo", modifiers: ["ctrl"], key: "Space" });
  expect(
    validatePttBinding({
      kind: "combo",
      modifier: null,
      modifiers: ["ctrl", "shift"],
      key: "F12",
    }),
  ).toBeNull();
  expect(
    validatePttBinding({
      kind: "combo",
      modifier: null,
      modifiers: ["ctrl", "shift"],
      key: "Enter",
    }),
  ).not.toBeNull();
  expect(
    validatePttBinding({
      kind: "combo",
      modifier: null,
      modifiers: [],
      key: "Space",
    }),
  ).not.toBeNull();
  expect(
    validatePttBinding({
      kind: "single_modifier",
      modifier: "caps_lock",
      modifiers: [],
      key: null,
    }),
  ).not.toBeNull();
});

// -----------------------------------------------------------------------------
// 2. Headless UI integration tests (real NSH List, Input, Press, reactivity)
// -----------------------------------------------------------------------------

test("FrozenMarkdownStream avoids double empty state on first streaming block, renders multi-active footer, updates frozen meta in-place, and resets on epoch switch", async () => {
  const app = await open("./m1-ui.harness.tsx", {
    platform: "macos",
    width: 900,
    height: 720,
    host: { params: { scenario: "stream" } },
  });

  // Initially empty: empty state renders inside footer.
  expect(app.shows("id:stream-empty-state")).toBe(true);

  // First streaming block arrives (frozenPrefix.length === 0, activeTail.length === 1):
  // empty state MUST disappear (no <List empty> + footer double overlap!).
  await app.press("id:btn-stream-first");
  expect(app.shows("id:stream-empty-state")).toBe(false);
  expect(app.shows("id:active-block-t1-b1")).toBe(true);
  expect(app.texts().some((t) => t.includes("First streaming token"))).toBe(true);

  // Load mixed frozen prefix (user bubble, image file://, ordered list + table, frozen pending approval)
  // + concurrent active tail (reasoning + running tool + pending approval + error notice).
  await app.press("id:btn-stream-multi");
  expect(app.shows("id:stream-empty-state")).toBe(false);
  expect(app.shows("id:frozen-block-t1-u1")).toBe(true);
  expect(app.shows("id:image-block-t1-img1")).toBe(true);
  expect(app.texts().some((t) => t.includes("file:///tmp/furifuri-demo.png"))).toBe(true);
  expect(app.texts().some((t) => t.includes("Ordered first item"))).toBe(true);
  expect(app.texts().some((t) => t.includes("ColA") && true)).toBe(true);
  expect(app.texts().some((t) => t.includes("val2"))).toBe(true);

  // Active tail renders all 4 concurrent blocks in chronological order.
  expect(app.shows("id:active-block-t2-r-active")).toBe(true);
  expect(app.shows("id:active-block-t2-tc-active")).toBe(true);
  expect(app.shows("id:active-block-t2-ap-active")).toBe(true);
  expect(app.shows("id:active-block-t2-err-active")).toBe(true);

  // Clicking Approve on active ApprovalCard invokes onResolveApproval callback.
  await app.press("id:approval-card-req-active-2-approve");
  expect(app.texts().some((t) => t.includes("resolved:req-active-2:approved"))).toBe(true);

  // Already-frozen approval card in <List> starts pending with Approve/Deny buttons,
  // then updates in-place to read-only Approved state without ghost items.
  expect(app.shows("id:approval-card-req-frozen-1-approve")).toBe(true);
  await app.press("id:btn-stream-meta-update");
  expect(app.shows("id:approval-card-req-frozen-1-approve")).toBe(false);
  expect(app.shows("id:approval-card-req-frozen-1-resolved")).toBe(true);
  expect(app.texts().some((t) => t.includes("User clicked approve"))).toBe(true);

  // Switching conversation epoch clears all prior frozen + active blocks with zero ghost items.
  await app.press("id:btn-stream-switch-epoch");
  expect(app.shows("id:frozen-block-t1-u1")).toBe(false);
  expect(app.shows("id:active-block-t2-r-active")).toBe(false);
  expect(app.shows("id:frozen-block-t-new-b-new")).toBe(true);
  expect(app.texts().some((t) => t.includes("Fresh conversation B message"))).toBe(true);

  // F-08 UI trust boundary: only authoritative resolver with valid `/blobs/<blobId>.png`
  // renders native `<Image>`; `block.content` `file://`, `%2e%2e` traversal, and mismatched
  // blobId degrade to safe metadata placeholders.
  await app.press("id:btn-stream-image-trust");
  expect(app.shows("id:image-block-preview-t-img-img-trusted")).toBe(true);
  expect(app.shows("id:image-block-placeholder-t-img-img-trusted")).toBe(false);

  expect(app.shows("id:image-block-preview-t-img-img-content-file")).toBe(false);
  expect(app.shows("id:image-block-placeholder-t-img-img-content-file")).toBe(true);

  expect(app.shows("id:image-block-preview-t-img-img-traversal")).toBe(false);
  expect(app.shows("id:image-block-placeholder-t-img-img-traversal")).toBe(true);

  expect(app.shows("id:image-block-preview-t-img-img-mismatch")).toBe(false);
  expect(app.shows("id:image-block-placeholder-t-img-img-mismatch")).toBe(true);
});

test("ReasoningBlock toggles collapsed summary and expanded body, and shows streaming indicator", async () => {
  const app = await open("./m1-ui.harness.tsx", {
    platform: "macos",
    width: 800,
    height: 600,
    host: { params: { scenario: "reasoning" } },
  });

  // Starts collapsed with summary + duration, body hidden.
  expect(app.shows("id:test-reasoning-summary")).toBe(true);
  expect(app.shows("id:test-reasoning-duration")).toBe(true);
  expect(app.shows("id:test-reasoning-body")).toBe(false);

  // Click toggle -> expands full body and hides summary.
  await app.press("id:test-reasoning-toggle");
  expect(app.shows("id:test-reasoning-body")).toBe(true);
  expect(app.shows("id:test-reasoning-summary")).toBe(false);
  expect(app.texts().some((t) => t.includes("Step 2: verify edge cases carefully."))).toBe(true);

  // Click toggle again -> collapses back.
  await app.press("id:test-reasoning-toggle");
  expect(app.shows("id:test-reasoning-body")).toBe(false);
  expect(app.shows("id:test-reasoning-summary")).toBe(true);

  // Switch to streaming state -> shows live Thinking indicator.
  await app.press("id:btn-reasoning-stream");
  expect(app.shows("id:test-reasoning-streaming")).toBe(true);
});

test("ToolCallCard displays tool name, args, status badges, CancelPolicy tags, duration, and result/error previews", async () => {
  const app = await open("./m1-ui.harness.tsx", {
    platform: "macos",
    width: 800,
    height: 600,
    host: { params: { scenario: "tool" } },
  });

  expect(app.shows("id:tc-run")).toBe(true);
  expect(app.shows("id:tc-ok")).toBe(true);
  expect(app.shows("id:tc-cancel")).toBe(true);
  expect(app.shows("id:tc-fail")).toBe(true);

  const texts = app.texts();
  expect(texts.some((t) => t.includes("web_search"))).toBe(true);
  expect(texts.some((t) => t.includes("Running"))).toBe(true);
  expect(texts.some((t) => t.includes("Abortable"))).toBe(true);

  expect(texts.some((t) => t.includes("write_note"))).toBe(true);
  expect(texts.some((t) => t.includes("Completed"))).toBe(true);
  expect(texts.some((t) => t.includes("Must Finish"))).toBe(true);
  expect(texts.some((t) => t.includes("320ms"))).toBe(true);
  expect(texts.some((t) => t.includes('{"saved":true}'))).toBe(true);

  expect(texts.some((t) => t.includes("Cancelled"))).toBe(true);
  expect(texts.some((t) => t.includes("Ask User"))).toBe(true);
  // tc-cancel has status="cancelled" + isError=true: must render Cancelled, not Failed.
  expect(texts.filter((t) => t === "Cancelled").length).toBe(1);
  expect(texts.filter((t) => t === "Failed").length).toBe(1);

  expect(texts.some((t) => t.includes("Failed"))).toBe(true);
  expect(texts.some((t) => t.includes("DNS resolution failed"))).toBe(true);
});

test("ApprovalCard invokes approval callback and transitions to read-only resolved/expired states", async () => {
  const app = await open("./m1-ui.harness.tsx", {
    platform: "macos",
    width: 800,
    height: 600,
    host: { params: { scenario: "approval" } },
  });

  expect(app.texts().some((t) => t.includes("#req-42"))).toBe(true);
  expect(app.shows("id:test-approval-approve")).toBe(true);
  expect(app.shows("id:test-approval-deny")).toBe(true);

  await app.press("id:test-approval-deny");
  expect(app.texts().some((t) => t.includes("decision:req-42:denied"))).toBe(true);
  expect(app.shows("id:test-approval-approve")).toBe(false);
  expect(app.shows("id:test-approval-deny")).toBe(false);
  expect(app.shows("id:test-approval-resolved")).toBe(true);

  await app.press("id:btn-approval-expire");
  expect(app.texts().some((t) => t.includes("Expired — no action taken"))).toBe(true);

  // Coalescing-window re-entrancy guard: pressing Approve then Deny while meta.status
  // has not yet transitioned must invoke onResolve at most once.
  await app.press("id:test-approval-deferred-approve");
  await app.press("id:test-approval-deferred-deny");
  await app.press("id:test-approval-deferred-approve");
  expect(app.texts().some((t) => t.includes("deferredCalls:1"))).toBe(true);

  // Missing / blank requestId must never invoke onResolve.
  await app.press("id:test-approval-empty-req-approve");
  await app.press("id:test-approval-empty-req-deny");
  expect(app.texts().some((t) => t.includes("emptyReqCalls:0"))).toBe(true);
});

test("SettingsPanel saves masked API keys without echoing plaintext, handles EnvOverride badge, updates settings, and drives async testConnectivity state machine", async () => {
  const app = await open("./m1-ui.harness.tsx", {
    platform: "macos",
    width: 900,
    height: 760,
    host: { params: { scenario: "settings", manualProbe: true } },
  });

  const secretPlaintext = "AIzaSyD-TopSecret-DoNotEcho-9xQp";
  await app.type("id:settings-api-key-input", secretPlaintext);
  await app.press("id:settings-api-key-save");

  // Input scrubbed & masked hint displayed; plaintext NEVER echoed in rendered texts.
  expect(app.value("id:settings-api-key-input")).toBe("");
  expect(app.texts().some((t) => t.includes("AIza...9xQp"))).toBe(true);
  expect(app.texts().some((t) => t.includes(secretPlaintext))).toBe(false);
  expect(app.texts().some((t) => t.includes(`keyLen:${secretPlaintext.length}`))).toBe(true);

  // Clear API key works and returns to unconfigured state
  expect(app.shows("id:settings-api-key-clear")).toBe(true);
  await app.press("id:settings-api-key-clear");
  expect(app.shows("id:settings-api-key-clear")).toBe(false);
  expect(app.texts().some((t) => t.includes("No API key configured"))).toBe(true);

  // Toggle settings fields & save
  await app.type("id:settings-proxy-url-input", "http://127.0.0.1:7890");
  await app.press("id:settings-force-direct-toggle");
  await app.press("id:settings-safety-voice_first");
  await app.press("id:settings-ptt-mode-combo");
  await app.press("id:settings-l0-badge-toggle");
  await app.press("id:settings-save-button");

  const savedLog = app.texts().find((t) => t.includes('"outputSafetyMode"')) ?? "";
  expect(savedLog).toContain('"outputSafetyMode":"voice_first"');
  expect(savedLog).toContain('"forceDirect":true');
  expect(savedLog).toContain('"showL0Badge":true');
  expect(savedLog).toContain('"proxyUrl":"http://127.0.0.1:7890"');
  expect(savedLog).toContain('"ttsBackend":"gemini"');
  expect(savedLog).toContain('"sttModel":"gemini-transcribe-live-1"');

  // Async testConnectivity state machine: idle -> testing (loading) -> success
  await app.press("id:settings-test-connectivity-button");
  expect(app.shows("id:settings-connectivity-loading")).toBe(true);

  await app.press("id:btn-resolve-probe-ok");
  await app.waitFor("id:settings-connectivity-result");
  expect(app.shows("id:settings-connectivity-loading")).toBe(false);
  expect(app.texts().some((t) => t.includes("142ms"))).toBe(true);

  // Async testConnectivity error transition
  await app.press("id:settings-test-connectivity-button");
  expect(app.shows("id:settings-connectivity-loading")).toBe(true);
  await app.press("id:btn-resolve-probe-err");
  await app.waitFor("id:settings-connectivity-error");
  expect(app.texts().some((t) => t.includes("auth_error"))).toBe(true);
  expect(app.texts().some((t) => t.includes("Invalid API key"))).toBe(true);

  // Race guard: start Probe 1, edit provider config (invalidates Probe 1), start Probe 2;
  // late resolution of Probe 1 must NOT overwrite Probe 2's loading or final state.
  await app.press("id:settings-test-connectivity-button");
  expect(app.shows("id:settings-connectivity-loading")).toBe(true);
  await app.press("id:settings-force-direct-toggle");
  expect(app.shows("id:settings-connectivity-loading")).toBe(false);
  await app.press("id:settings-test-connectivity-button");
  expect(app.shows("id:settings-connectivity-loading")).toBe(true);
  await app.press("id:btn-resolve-stale-first-probe");
  expect(app.shows("id:settings-connectivity-loading")).toBe(true);
  expect(app.texts().some((t) => t.includes("STALE_PROBE_SHOULD_NOT_APPLY"))).toBe(false);
  await app.press("id:btn-resolve-probe-ok");
  await app.waitFor("id:settings-connectivity-result");
  expect(app.texts().some((t) => t.includes("142ms"))).toBe(true);

  // Entering EnvOverride clears any typed apiKeyDraft and removes mutable key input
  await app.type("id:settings-api-key-input", "AIzaSyD-TempDraft-ClearMe-1234");
  await app.press("id:btn-toggle-env-override");
  expect(app.shows("id:settings-env-override-badge")).toBe(true);
  expect(app.shows("id:settings-api-key-input")).toBe(false);
  expect(app.texts().some((t) => t.includes("EnvOverride"))).toBe(true);
  await app.press("id:btn-disable-env-override");
  expect(app.shows("id:settings-api-key-input")).toBe(true);
  expect(app.value("id:settings-api-key-input")).toBe("");
});

test("R-3 SettingsPanel blocks saving empty, non-numeric, or out-of-range voice fields instead of silently writing 0 or ignoring edits", async () => {
  const app = await open("./m1-ui.harness.tsx", {
    platform: "macos",
    width: 900,
    height: 920,
    host: { params: { scenario: "settings" } },
  });

  // 1. Clearing Near-field RMS Ratio must NOT silently write 0 or invoke onSaveSettings.
  await app.clear("id:settings-voice-near-field-ratio-input");
  await app.press("id:settings-save-button");
  expect(app.texts().some((t) => t.includes("Invalid voice settings"))).toBe(true);
  expect(app.texts().some((t) => t === "none")).toBe(true);

  // 2. Non-numeric input ("abc") must block save with clear notice.
  await app.type("id:settings-voice-near-field-ratio-input", "abc");
  await app.press("id:settings-save-button");
  expect(app.texts().some((t) => t.includes("Invalid voice settings"))).toBe(true);
  expect(app.texts().some((t) => t === "none")).toBe(true);

  // 3. Out-of-range Near-field RMS Ratio (2.5 > 2.0) must block save.
  await app.clear("id:settings-voice-near-field-ratio-input");
  await app.type("id:settings-voice-near-field-ratio-input", "2.5");
  await app.press("id:settings-save-button");
  expect(app.texts().some((t) => t.includes("Invalid voice settings"))).toBe(true);
  expect(app.texts().some((t) => t === "none")).toBe(true);

  // 4. Out-of-range Follow-up Window (500 < 1000) must block save even when ratio is valid.
  await app.clear("id:settings-voice-near-field-ratio-input");
  await app.type("id:settings-voice-near-field-ratio-input", "0.75");
  await app.clear("id:settings-voice-followup-window-input");
  await app.type("id:settings-voice-followup-window-input", "500");
  await app.press("id:settings-save-button");
  expect(app.texts().some((t) => t.includes("Invalid voice settings"))).toBe(true);
  expect(app.texts().some((t) => t === "none")).toBe(true);

  // 5. Restoring valid Follow-up Window (6000) lets save succeed with exact updated values.
  await app.clear("id:settings-voice-followup-window-input");
  await app.type("id:settings-voice-followup-window-input", "6000");
  await app.press("id:settings-save-button");
  expect(app.texts().some((t) => t.includes("Settings saved."))).toBe(true);
  const savedLog = app.texts().find((t) => t.includes('"nearFieldRmsRatio"')) ?? "";
  expect(savedLog).toContain('"nearFieldRmsRatio":0.75');
  expect(savedLog).toContain('"followUpWindowMs":6000');
});

test("CapsuleView derives status from orthogonal state axes, toggles expanded details, opens Main, and fires Barge-in interrupt", async () => {
  const app = await open("./m1-ui.harness.tsx", {
    platform: "macos",
    width: 600,
    height: 400,
    host: { params: { scenario: "capsule" } },
  });

  // Idle state: no pulse badge, no Stop/interrupt button.
  expect(app.texts().some((t) => t.includes("Furifuri · Idle"))).toBe(true);
  expect(app.shows("id:capsule-pulse-indicator")).toBe(false);
  expect(app.shows("id:capsule-interrupt-button")).toBe(false);

  // Switch to ToolRunning + background tasks
  await app.press("id:btn-capsule-tool");
  expect(app.texts().some((t) => t.includes("Furifuri · Running Tool"))).toBe(true);
  expect(app.shows("id:capsule-pulse-indicator")).toBe(true);
  expect(app.shows("id:capsule-interrupt-button")).toBe(true);

  // Expand details to inspect orthogonal axes & background tasks
  await app.press("id:capsule-toggle-expand");
  expect(app.shows("id:capsule-expanded-details")).toBe(true);
  expect(app.texts().some((t) => t.includes("run:tool_running"))).toBe(true);
  expect(app.texts().some((t) => t.includes("Indexing (60%)"))).toBe(true);

  // Switch to PTT Barge-in while speaking + streaming -> derives Listening (capture takes priority)
  await app.press("id:btn-capsule-bargein");
  expect(app.texts().some((t) => t.includes("Furifuri · Listening"))).toBe(true);

  // Press Open Main & one-click Stop (Barge-in) buttons
  await app.press("id:capsule-open-main");
  await app.press("id:capsule-interrupt-button");
  expect(app.texts().some((t) => t.includes("main:1 interrupt:1"))).toBe(true);
});
