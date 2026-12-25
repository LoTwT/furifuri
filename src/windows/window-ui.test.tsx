import { expect, open, test } from "nsh/test";
import { AgentBridge, UiBridge, type JsBlockSnapshot } from "furifuri-native";
import {
  ingestDroppedAttachments,
  ingestPastedAttachments,
} from "../components/AttachmentChips";
import {
  FrozenBlockCache,
  blockCacheKey,
  parseMarkdownSegments,
} from "../components/FrozenMarkdownStream";
import {
  CAPSULE_WINDOW_SIZE,
  DEFAULT_QUICK_ASK_SHORTCUT,
  QUICK_ASK_SHORTCUT_CANDIDATES,
  appSettings,
  applyClientPatchBatch,
  capsuleAutoSuppressed,
  classifyEscapeAction,
  closeCapsule,
  computeCapsulePlacement,
  emptyProjection,
  findPendingCapsuleApproval,
  handleIncomingPatchBatch,
  hydrateFromNative,
  openCapsule,
  saveSettings,
  sessionProjection,
  shouldAutoShowCapsule,
  shouldRestoreForegroundOnBlur,
  speakingBlockId,
  syncAutoCapsuleOnVoiceActivity,
} from "./window-store";
import { makeTempDataDir } from "./test-helpers";

// Valid 2x2 PNG bytes (8-byte signature + IHDR chunk) for BlobStore paste/drop verification.
function makeTinyPngBytes(): Uint8Array {
  return new Uint8Array([
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a,
    0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x02,
    0x08, 0x06, 0x00, 0x00, 0x00, 0x72, 0xb6, 0x0d,
    0x24,
  ]);
}

test("computeCapsulePlacement positions macOS top-center (notch-aware) and Windows bottom-right above tray", () => {
  const macPlain = computeCapsulePlacement({
    os: "macos",
    visibleBounds: { origin: { x: 0, y: 25 }, size: { width: 1440, height: 875 } },
  });
  expect(macPlain).toEqual({
    x: Math.round((1440 - CAPSULE_WINDOW_SIZE.width) / 2),
    y: 33,
  });

  const macNotch = computeCapsulePlacement({
    os: "macos",
    visibleBounds: { origin: { x: 0, y: 25 }, size: { width: 1512, height: 957 } },
    cutouts: [{ origin: { x: 660, y: 0 }, size: { width: 192, height: 38 } }],
  });
  expect(macNotch).toEqual({
    x: Math.round((1512 - CAPSULE_WINDOW_SIZE.width) / 2),
    y: 44,
  });

  const win = computeCapsulePlacement({
    os: "windows",
    visibleBounds: { origin: { x: 0, y: 0 }, size: { width: 1920, height: 1032 } },
  });
  expect(win).toEqual({
    x: 1920 - CAPSULE_WINDOW_SIZE.width - 16,
    y: 1032 - CAPSULE_WINDOW_SIZE.height - 16,
  });
});

test("FrozenBlockCache keys by turnId:blockId and freezes completed blocks across turns", () => {
  const cache = new FrozenBlockCache();
  const turn1Block: JsBlockSnapshot = {
    blockId: "b1",
    turnId: "t1",
    kind: "markdown",
    content: "# Summary\n- item 1\n```ts\nconst x = 1;\n```",
    completed: true,
    lastSeq: 3,
  };
  const turn2SameBlockId: JsBlockSnapshot = {
    blockId: "b1",
    turnId: "t2",
    kind: "markdown",
    content: "Second turn reusing b1",
    completed: true,
    lastSeq: 2,
  };

  const first = cache.getOrFreeze(turn1Block);
  const second = cache.getOrFreeze(turn2SameBlockId);
  expect(first.parseCount).toBe(1);
  expect(second.parseCount).toBe(1);
  expect(first.segments.map((s) => s.type)).toEqual(["heading", "bullet", "code"]);

  // Streaming 20 deltas into an active block must not re-parse or collide with frozen turns.
  for (let i = 1; i <= 20; i += 1) {
    const active: JsBlockSnapshot = {
      blockId: "b-active",
      turnId: "t3",
      kind: "markdown",
      content: `Streaming chunk ${i}`,
      completed: false,
      lastSeq: i,
    };
    cache.getOrFreeze(turn1Block);
    cache.getOrFreeze(turn2SameBlockId);
    const activeEntry = cache.getOrFreeze(active);
    expect(activeEntry.segments[0]).toEqual({
      type: "paragraph",
      text: `Streaming chunk ${i}`,
    });
  }

  expect(cache.parseCountOf("t1", "b1")).toBe(1);
  expect(cache.parseCountOf("t2", "b1")).toBe(1);
  expect(cache.frozenKeys()).toEqual([
    blockCacheKey("t1", "b1"),
    blockCacheKey("t2", "b1"),
  ]);
  expect(parseMarkdownSegments("> quote\nparagraph").map((s) => s.type)).toEqual([
    "quote",
    "paragraph",
  ]);
});

test("applyClientPatchBatch finalizes open blocks on TurnInterrupted, trims maxBlocks, and avoids double-counting drops", () => {
  let state = emptyProjection(2);
  state.droppedStaleEvents = 2;

  const next = applyClientPatchBatch(state, {
    baseRevision: 0,
    targetRevision: 6,
    windowMs: 33,
    maxBlocks: 2,
    emittedAtMs: 100,
    coalescedDeltaCount: 2,
    droppedStaleCount: 1,
    totalDroppedStaleEvents: 2,
    ops: [
      { op: "turn_started", turnId: "t1" },
      { op: "block_started", turnId: "t1", blockId: "b1", kind: "markdown", text: "old", lastSeq: 2 },
      { op: "turn_interrupted", turnId: "t1", lastSeq: 3 },
      { op: "turn_started", turnId: "t2" },
      { op: "block_started", turnId: "t2", blockId: "b1", kind: "markdown", text: "mid", lastSeq: 2 },
      { op: "block_started", turnId: "t2", blockId: "b2", kind: "markdown", text: "new", lastSeq: 3 },
    ],
  });

  expect(next).not.toBeNull();
  expect(next!.blocks.map((b) => `${b.turnId}:${b.blockId}`)).toEqual(["t2:b1", "t2:b2"]);
  expect(next!.totalAcceptedEvents).toBe(6);
  expect(next!.droppedStaleEvents).toBe(2);

  // Verify TurnInterrupted finalizes an in-flight block when not evicted.
  const interrupted = applyClientPatchBatch(emptyProjection(4), {
    baseRevision: 0,
    targetRevision: 3,
    windowMs: 33,
    maxBlocks: 4,
    emittedAtMs: 200,
    coalescedDeltaCount: 0,
    droppedStaleCount: 0,
    totalDroppedStaleEvents: 0,
    ops: [
      { op: "turn_started", turnId: "t1" },
      { op: "block_started", turnId: "t1", blockId: "b1", kind: "markdown", text: "partial", lastSeq: 2 },
      { op: "turn_interrupted", turnId: "t1", lastSeq: 3 },
    ],
  });
  expect(interrupted!.blocks[0]).toMatchObject({
    turnId: "t1",
    blockId: "b1",
    completed: true,
    lastSeq: 3,
  });
});

test("applyClientPatchBatch supports M1 ops, epoch/conversation mismatch resync, and copy-on-write identity for frozen blocks", () => {
  const initial = emptyProjection(16);
  initial.conversationId = "conv-1";
  initial.epoch = 2;

  const afterStart = applyClientPatchBatch(initial, {
    conversationId: "conv-1",
    epoch: 2,
    baseRevision: 0,
    targetRevision: 4,
    windowMs: 33,
    maxBlocks: 16,
    emittedAtMs: 100,
    coalescedDeltaCount: 0,
    droppedStaleCount: 0,
    totalDroppedStaleEvents: 0,
    ops: [
      { op: "turn_started", turnId: "t1" },
      {
        op: "block_started",
        turnId: "t1",
        blockId: "u1",
        role: "user",
        kind: "markdown",
        text: "Hello",
        lastSeq: 2,
      },
      { op: "block_completed", turnId: "t1", blockId: "u1", lastSeq: 3 },
      {
        op: "block_started",
        turnId: "t1",
        blockId: "a1",
        role: "assistant",
        kind: "markdown",
        text: "Hi",
        lastSeq: 4,
      },
    ],
  });
  expect(afterStart).not.toBeNull();
  const frozenUserBlockRef = afterStart!.blocks[0];
  const activeAssistantBlockRef = afterStart!.blocks[1];

  // Delta + meta + state axes update only copies touched blocks; untouched frozen blocks keep exact `===` ref.
  const afterDelta = applyClientPatchBatch(afterStart!, {
    conversationId: "conv-1",
    epoch: 2,
    baseRevision: 4,
    targetRevision: 7,
    windowMs: 33,
    maxBlocks: 16,
    emittedAtMs: 133,
    coalescedDeltaCount: 1,
    droppedStaleCount: 0,
    totalDroppedStaleEvents: 0,
    ops: [
      { op: "block_delta", turnId: "t1", blockId: "a1", text: " there!", lastSeq: 5 },
      {
        op: "block_meta_updated",
        turnId: "t1",
        blockId: "a1",
        meta: { metaType: "reasoning", collapsed: false, durationMs: 42 },
        lastSeq: 6,
      },
      {
        op: "state_axes_updated",
        turnId: "",
        companionPhase: "streaming",
        axes: {
          inputState: "off",
          runState: "streaming",
          runningToolIds: [],
          speechState: "silent",
          overlayState: "none",
          backgroundTasks: [],
          companionPhase: "streaming",
        },
        lastSeq: 7,
      },
    ],
  });

  expect(afterDelta).not.toBeNull();
  // O(1) copy-on-write invariant: untouched frozen block preserves exact object reference.
  expect(afterDelta!.blocks[0]).toBe(frozenUserBlockRef);
  // Modified active block gets a new cloned object without mutating previous snapshot.
  expect(afterDelta!.blocks[1]).not.toBe(activeAssistantBlockRef);
  expect(activeAssistantBlockRef.content).toBe("Hi");
  expect(afterDelta!.blocks[1].content).toBe("Hi there!");
  expect(afterDelta!.blocks[1].meta).toMatchObject({ metaType: "reasoning", durationMs: 42 });
  expect(afterDelta!.companionPhase).toBe("streaming");
  expect(afterDelta!.axes?.runState).toBe("streaming");

  // Mismatched epoch, conversationId, or revision returns null to trigger getSnapshot().
  expect(
    applyClientPatchBatch(afterDelta!, {
      conversationId: "conv-1",
      epoch: 3,
      baseRevision: 7,
      targetRevision: 8,
      windowMs: 33,
      maxBlocks: 16,
      emittedAtMs: 166,
      coalescedDeltaCount: 0,
      droppedStaleCount: 0,
      totalDroppedStaleEvents: 0,
      ops: [],
    }),
  ).toBeNull();

  expect(
    applyClientPatchBatch(afterDelta!, {
      conversationId: "conv-2",
      epoch: 2,
      baseRevision: 7,
      targetRevision: 8,
      windowMs: 33,
      maxBlocks: 16,
      emittedAtMs: 166,
      coalescedDeltaCount: 0,
      droppedStaleCount: 0,
      totalDroppedStaleEvents: 0,
      ops: [],
    }),
  ).toBeNull();

  expect(
    applyClientPatchBatch(afterDelta!, {
      conversationId: "conv-1",
      epoch: 2,
      baseRevision: 7,
      targetRevision: 8,
      windowMs: 33,
      maxBlocks: 16,
      emittedAtMs: 166,
      coalescedDeltaCount: 0,
      droppedStaleCount: 0,
      totalDroppedStaleEvents: 0,
      ops: [{ op: "conversation_hydrated", turnId: "" }],
    }),
  ).toBeNull();

  // M2 speech_caption_updated + state_axes_updated(followUpExpiresAtMs) + speech_caption_cleared
  // MUST preserve exact `===` object reference of untouched frozen blocks.
  const afterCaption = applyClientPatchBatch(afterDelta!, {
    conversationId: "conv-1",
    epoch: 2,
    baseRevision: 7,
    targetRevision: 9,
    windowMs: 33,
    maxBlocks: 16,
    emittedAtMs: 180,
    coalescedDeltaCount: 0,
    droppedStaleCount: 0,
    totalDroppedStaleEvents: 0,
    ops: [
      {
        op: "speech_caption_updated",
        turnId: "t1",
        lastSeq: 8,
        speechCaption: {
          turnId: "t1",
          segmentId: "seg-1",
          text: "Speaking answer aloud.",
          kind: "verbatim",
          mode: "progressive",
        },
      },
      {
        op: "state_axes_updated",
        turnId: "",
        companionPhase: "follow_up",
        lastSeq: 9,
        axes: {
          inputState: "follow_up",
          followUpExpiresAtMs: 99999999,
          runState: "idle",
          runningToolIds: [],
          speechState: "silent",
          overlayState: "capsule_visible",
          backgroundTasks: [],
          companionPhase: "follow_up",
        },
      },
    ],
  });
  expect(afterCaption).not.toBeNull();
  expect(afterCaption!.blocks[0]).toBe(frozenUserBlockRef);
  expect(afterCaption!.speechCaption).toEqual({
    turnId: "t1",
    segmentId: "seg-1",
    text: "Speaking answer aloud.",
    kind: "verbatim",
    mode: "progressive",
  });
  expect(afterCaption!.axes?.followUpExpiresAtMs).toBe(99999999);

  const afterClearCaption = applyClientPatchBatch(afterCaption!, {
    conversationId: "conv-1",
    epoch: 2,
    baseRevision: 9,
    targetRevision: 10,
    windowMs: 33,
    maxBlocks: 16,
    emittedAtMs: 210,
    coalescedDeltaCount: 0,
    droppedStaleCount: 0,
    totalDroppedStaleEvents: 0,
    ops: [{ op: "speech_caption_cleared", turnId: "t1", lastSeq: 10 }],
  });
  expect(afterClearCaption).not.toBeNull();
  expect(afterClearCaption!.blocks[0]).toBe(frozenUserBlockRef);
  expect(afterClearCaption!.speechCaption).toBeNull();

  // Escape priority classification:
  const idleProj = emptyProjection();
  expect(classifyEscapeAction(idleProj, "blk-1")).toBe("stop_block_speech");
  expect(
    classifyEscapeAction(
      {
        ...idleProj,
        axes: { ...idleProj.axes!, inputState: "follow_up", followUpExpiresAtMs: 5000 },
      },
      null,
    ),
  ).toBe("cancel_follow_up");
  expect(
    classifyEscapeAction(
      {
        ...idleProj,
        activeTurnId: "t1",
        axes: { ...idleProj.axes!, runState: "streaming" },
      },
      null,
    ),
  ).toBe("interrupt_turn_or_speech");
  expect(
    classifyEscapeAction(
      {
        ...idleProj,
        axes: { ...idleProj.axes!, inputState: "vad_listening" },
      },
      null,
    ),
  ).toBe("interrupt_turn_or_speech");
  expect(
    classifyEscapeAction(
      {
        ...idleProj,
        axes: { ...idleProj.axes!, inputState: "ptt_listening" },
      },
      null,
    ),
  ).toBe("interrupt_turn_or_speech");
  expect(classifyEscapeAction(idleProj, null)).toBe("fallback");
});

test("R-2 handleIncomingPatchBatch resets speakingBlockId on <33ms coalesced silent/cleared batches, turn_started, capture start, and foreign captions", () => {
  const prevProj = sessionProjection();
  const prevSpeaking = speakingBlockId();

  try {
    // (a) <33ms coalesced completion where prevSpeechActive was false, but batch carries speech_caption_cleared
    sessionProjection.set(emptyProjection(16));
    speakingBlockId.set("blk-1");
    handleIncomingPatchBatch({
      conversationId: "",
      epoch: 0,
      baseRevision: 0,
      targetRevision: 1,
      windowMs: 33,
      maxBlocks: 16,
      emittedAtMs: 100,
      coalescedDeltaCount: 0,
      droppedStaleCount: 0,
      totalDroppedStaleEvents: 0,
      ops: [{ op: "speech_caption_cleared", turnId: "block-blk-1", lastSeq: 1 }],
    });
    expect(speakingBlockId()).toBeNull();

    // (b) <33ms coalesced completion where prevSpeechActive was false, but batch carries state_axes_updated(silent)
    speakingBlockId.set("blk-2");
    handleIncomingPatchBatch({
      conversationId: "",
      epoch: 0,
      baseRevision: 1,
      targetRevision: 2,
      windowMs: 33,
      maxBlocks: 16,
      emittedAtMs: 133,
      coalescedDeltaCount: 0,
      droppedStaleCount: 0,
      totalDroppedStaleEvents: 0,
      ops: [
        {
          op: "state_axes_updated",
          turnId: "",
          lastSeq: 2,
          companionPhase: "idle",
          axes: {
            inputState: "off",
            followUpExpiresAtMs: null,
            runState: "idle",
            runningToolIds: [],
            speechState: "silent",
            overlayState: "none",
            backgroundTasks: [],
            companionPhase: "idle",
          },
        },
      ],
    });
    expect(speakingBlockId()).toBeNull();

    // (c) Own block caption (`block-blk-3`) preserves speakingBlockId, whereas foreign turnId clears it
    speakingBlockId.set("blk-3");
    handleIncomingPatchBatch({
      conversationId: "",
      epoch: 0,
      baseRevision: 2,
      targetRevision: 3,
      windowMs: 33,
      maxBlocks: 16,
      emittedAtMs: 166,
      coalescedDeltaCount: 0,
      droppedStaleCount: 0,
      totalDroppedStaleEvents: 0,
      ops: [
        {
          op: "speech_caption_updated",
          turnId: "block-blk-3",
          lastSeq: 3,
          speechCaption: {
            turnId: "block-blk-3",
            segmentId: "seg-1",
            text: "Reading block 3",
            kind: "verbatim",
            mode: "verbatim",
          },
        },
      ],
    });
    expect(speakingBlockId()).toBe("blk-3");

    handleIncomingPatchBatch({
      conversationId: "",
      epoch: 0,
      baseRevision: 3,
      targetRevision: 4,
      windowMs: 33,
      maxBlocks: 16,
      emittedAtMs: 200,
      coalescedDeltaCount: 0,
      droppedStaleCount: 0,
      totalDroppedStaleEvents: 0,
      ops: [
        {
          op: "speech_caption_updated",
          turnId: "turn-other",
          lastSeq: 4,
          speechCaption: {
            turnId: "turn-other",
            segmentId: "seg-2",
            text: "Different turn speaking",
            kind: "verbatim",
            mode: "progressive",
          },
        },
      ],
    });
    expect(speakingBlockId()).toBeNull();

    // (d) turn_started resets speakingBlockId
    speakingBlockId.set("blk-4");
    handleIncomingPatchBatch({
      conversationId: "",
      epoch: 0,
      baseRevision: 4,
      targetRevision: 5,
      windowMs: 33,
      maxBlocks: 16,
      emittedAtMs: 233,
      coalescedDeltaCount: 0,
      droppedStaleCount: 0,
      totalDroppedStaleEvents: 0,
      ops: [{ op: "turn_started", turnId: "t-next" }],
    });
    expect(speakingBlockId()).toBeNull();

    // (e) [F-4] Cross-block switch from A -> B (with no active LLM turn): stale speech_caption_cleared
    // for A while B is actively speaking MUST NOT clear speakingBlockId = "blk-b".
    sessionProjection.set(emptyProjection(16));
    speakingBlockId.set("blk-b");
    handleIncomingPatchBatch({
      conversationId: "",
      epoch: 0,
      baseRevision: 0,
      targetRevision: 2,
      windowMs: 33,
      maxBlocks: 16,
      emittedAtMs: 266,
      coalescedDeltaCount: 0,
      droppedStaleCount: 0,
      totalDroppedStaleEvents: 0,
      ops: [
        { op: "speech_caption_cleared", turnId: "blk-a", lastSeq: 1 },
        {
          op: "speech_caption_updated",
          turnId: "blk-b",
          lastSeq: 2,
          speechCaption: {
            turnId: "blk-b",
            segmentId: "seg-b-1",
            text: "Now reading block B.",
            kind: "verbatim",
            mode: "verbatim",
          },
        },
      ],
    });
    expect(speakingBlockId()).toBe("blk-b");
  } finally {
    sessionProjection.set(prevProj);
    speakingBlockId.set(prevSpeaking);
  }
});

test("shouldRestoreForegroundOnBlur respects clicks on Main or another external app", async () => {
  const tokenA = "macos:pid:1111";

  // Clicked Main window -> do not steal focus back to app A.
  expect(
    await shouldRestoreForegroundOnBlur(tokenA, {
      isMainFocused: () => true,
      focusedAppWindow: () => ({ id: "main" }),
    }),
  ).toBe(false);

  // Clicked another external app B -> do not steal focus back to app A.
  expect(
    await shouldRestoreForegroundOnBlur(tokenA, {
      isMainFocused: () => false,
      focusedAppWindow: () => null,
      captureCurrent: () => ({
        appName: "Safari",
        windowTitle: "Docs",
        handleToken: "macos:pid:9999",
      }),
      isSelfToken: () => false,
    }),
  ).toBe(false);

  // Focus stayed on our own process with no other app window focused -> restore to app A.
  expect(
    await shouldRestoreForegroundOnBlur(tokenA, {
      isMainFocused: () => false,
      focusedAppWindow: () => null,
      captureCurrent: () => ({
        appName: "Furifuri",
        windowTitle: "",
        handleToken: "macos:pid:2222",
      }),
      isSelfToken: () => true,
    }),
  ).toBe(true);
});

test("local file:// URI paste and drop ingest real files into BlobStore", async () => {
  const fixtureBlob = UiBridge.storeBlob(makeTinyPngBytes(), "image/png");

  const dropped = await ingestDroppedAttachments({
    uris: [fixtureBlob.fileUrl],
    mimeTypes: ["image/png"],
    files: [],
    links: [],
  });
  expect(dropped.warnings).toEqual([]);
  expect(dropped.added).toHaveLength(1);
  expect(dropped.added[0]).toMatchObject({
    kind: "image",
    mime: "image/png",
    blobId: fixtureBlob.blobId,
    byteLen: fixtureBlob.byteLen,
    width: 2,
    height: 2,
    source: "drop",
  });

  const pasted = await ingestPastedAttachments({
    files: [],
    tooLarge: [],
    uris: [fixtureBlob.fileUrl],
  });
  expect(pasted.warnings).toEqual([]);
  expect(pasted.added).toHaveLength(1);
  expect(pasted.added[0]).toMatchObject({
    blobId: fixtureBlob.blobId,
    byteLen: fixtureBlob.byteLen,
    source: "paste",
  });

  UiBridge.removeBlob(fixtureBlob.blobId);
});

test("QuickAsk shortcut defaults never hijack Alt+Space", () => {
  expect(DEFAULT_QUICK_ASK_SHORTCUT).toBe("mod+shift+k");
  for (const candidate of QUICK_ASK_SHORTCUT_CANDIDATES) {
    expect(candidate.toLowerCase()).not.toBe("alt+space");
  }
});

for (const platform of ["macos", "windows"] as const) {
  test(`[${platform}] Capsule opens and handles clicks without stealing focus from Main`, async () => {
    const app = await open("../../App.tsx", {
      platform,
      modules: {
        "nsh/desktop": {
          "Tray.set": () => {},
          "GlobalShortcut.register": () => true,
          "GlobalShortcut.unregister": () => {},
        },
      },
    });

    await app.reopen();
    expect(app.window("main").state()).toMatchObject({ visible: true, focused: true });

    await app.press("id:main-toggle-capsule");
    await app.waitUntil(() => app.windowIds().includes("capsule"));

    expect(app.window("capsule").state()).toMatchObject({
      visible: true,
      focused: false,
    });
    expect(app.window("main").state()).toMatchObject({
      visible: true,
      focused: true,
    });

    // Clicking inside Capsule expands its internal animated container without activating Capsule.
    await app.press("id:capsule-toggle-expand");
    expect(app.shows("id:capsule-expanded-meta")).toBe(true);
    expect(app.shows("id:capsule-expanded-details")).toBe(true);
    // M0 debug `clicks: N · no-focus` footer is replaced by read-only voice status summary.
    expect(app.texts().some((t) => t.includes("clicks:"))).toBe(false);
    expect(app.texts().some((t) => t.includes("tts:"))).toBe(true);
    expect(app.window("capsule").state()).toMatchObject({
      visible: true,
      focused: false,
    });
    expect(app.window("main").state()).toMatchObject({
      visible: true,
      focused: true,
    });

    await app.press("id:capsule-close-button");
    await app.waitUntil(() => !app.windowIds().includes("capsule"));
  });
}

test("QuickAsk captures foreground context, surfaces shortcut conflicts, persists cycled shortcut across Main reopen, stores pasted images in BlobStore, and restores focus on explicit close", async () => {
  const dataDir = makeTempDataDir("quickask-shortcut");
  AgentBridge.configureTestMockRuntime(
    JSON.stringify({ data_dir: dataDir, steps: [] }),
  );
  try {
    const registeredShortcuts: string[] = [];
    const captureCalls: number[] = [];
    const restoreCalls: string[] = [];

    // Create a real local PNG file via BlobStore so app.paste can read real image bytes.
    const fixtureBlob = UiBridge.storeBlob(makeTinyPngBytes(), "image/png");

    const app = await open("../../App.tsx", {
      platform: "macos",
      modules: {
        "nsh/desktop": {
          "Tray.set": () => {},
          "GlobalShortcut.register": (shortcut: string) => {
            registeredShortcuts.push(shortcut);
            // Simulate conflict on first shortcut, success on alternate.
            return shortcut !== DEFAULT_QUICK_ASK_SHORTCUT;
          },
          "GlobalShortcut.unregister": () => {},
        },
        "furifuri-native": {
          "UiBridge.captureForegroundContext": () => {
            captureCalls.push(Date.now());
            return {
              appName: "Code",
              windowTitle: "App.tsx",
              handleToken: "macos:pid:4321",
            };
          },
          "UiBridge.restoreForeground": (token: string) => {
            restoreCalls.push(token);
            return true;
          },
        },
      },
    });

    await app.reopen();
    await app.waitUntil(() => registeredShortcuts.includes(DEFAULT_QUICK_ASK_SHORTCUT));
    await app.waitFor("id:main-shortcut-conflict-banner");

    // Open QuickAsk from Main: captures foreground context before showing popup.
    await app.press("id:main-open-quick-ask");
    await app.waitUntil(() => app.windowIds().includes("quick-ask"));
    expect(captureCalls.length).toBe(1);
    expect(app.shows("id:quick-ask-window-root")).toBe(true);
    expect(app.texts().some((t) => t.includes("Code — App.tsx"))).toBe(true);

    // Cycle to the alternate conflict-free candidate shortcut and verify persistence.
    const nextCandidate = QUICK_ASK_SHORTCUT_CANDIDATES[1];
    await app.press("id:quick-ask-shortcut-cycle");
    await app.waitUntil(
      () =>
        registeredShortcuts.includes(nextCandidate) &&
        AgentBridge.getSettings().quickAskShortcut === nextCandidate,
    );
    expect(app.shows("id:quick-ask-shortcut-warning")).toBe(false);

    // Paste image + type text: image goes to BlobStore chip, no Base64 in text state.
    await app.paste("id:quick-ask-input", {
      text: "Check screenshot",
      files: [fixtureBlob.path],
    });
    await app.waitFor("id:quick-ask-attachment-chip-0");
    expect(app.value("id:quick-ask-input")).toBe("Check screenshot");
    expect(app.value("id:quick-ask-input")?.includes("data:image")).toBe(false);
    expect(app.texts().some((t) => t.includes("blob:") && t.includes("2×2"))).toBe(true);

    // Closing QuickAsk explicitly restores the captured foreground token.
    await app.press("id:quick-ask-close-button");
    await app.waitUntil(() => !app.windowIds().includes("quick-ask"));
    await app.waitUntil(() => restoreCalls.length === 1);
    expect(restoreCalls).toEqual(["macos:pid:4321"]);

    // Close and reopen Main (triggers hydrateFromNative): cycled shortcut must remain persisted.
    await app.window("main").pressClose();
    expect(app.windowIds()).toEqual([]);
    await app.reopen();
    await app.waitFor("id:main-open-quick-ask");
    await app.waitUntil(() =>
      app.texts().some((t) => t.includes(`QuickAsk (${nextCandidate})`)),
    );
    expect(app.shows("id:main-shortcut-conflict-banner")).toBe(false);
    expect(AgentBridge.getSettings().quickAskShortcut).toBe(nextCandidate);

    UiBridge.removeBlob(fixtureBlob.blobId);
  } finally {
    AgentBridge.resetTestRuntime();
  }
});

test("Main handles pasted/dropped BlobStore chips, chronological multi-turn stream ordering, and snapshot recovery after hide/reopen", async () => {
  const dataDir = makeTempDataDir("main-stream-recovery");
  AgentBridge.configureTestMockRuntime(
    JSON.stringify({
      data_dir: dataDir,
      steps: [{ chunks: [{ type: "text", text: "Acknowledged follow-up." }] }],
    }),
  );
  try {
    const fixtureBlob = UiBridge.storeBlob(makeTinyPngBytes(), "image/png");

    const app = await open("../../App.tsx", {
      platform: "macos",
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

    await app.reopen();

    // Paste an image into Main composer -> stored in BlobStore as an attachment chip.
    await app.paste("id:main-composer-input", { files: [fixtureBlob.path] });
    await app.waitFor("id:main-attachment-chip-0");
    expect(app.texts().some((t) => t.includes("blob:") && t.includes("2×2"))).toBe(true);

    // Drop a real local file URI onto Main drop zone -> ingested into BlobStore via storeBlobFromFileUri.
    await app.dropFiles("id:main-drop-zone", [fixtureBlob.fileUrl]);
    await app.waitFor("id:main-attachment-chip-1");
    expect(app.texts().filter((t) => t.includes("blob:") && t.includes("2×2")).length).toBe(2);

    // IME composition updates composing status without corrupting composer text.
    await app.compose("id:main-composer-input", "nihao");
    expect(app.texts().some((t) => t.includes("IME composing"))).toBe(true);
    await app.compose("id:main-composer-input", "");

    // Open collapsible Dev drawer to trigger 30Hz coalesced stream probe, then collapse it
    // so the virtualized stream has full viewport height to display both turns chronologically.
    await app.press("id:main-toggle-dev");
    await app.press("id:main-run-stream-probe");
    await app.press("id:main-toggle-dev");
    await app.waitUntil(() =>
      app.texts().some((t) => t.includes("Coalesced tokens: [1] [2] [3] [4] [5]")),
    );
    expect(app.texts().some((t) => t.includes("[STALE-IGNORED]"))).toBe(false);
    expect(app.texts().some((t) => t.includes("dropped 1"))).toBe(true);

    await app.type("id:main-composer-input", "Follow-up after probe");
    await app.press("id:main-send-button");
    await app.waitUntil(() =>
      app.texts().some((t) => t.includes("Acknowledged follow-up.")),
    );

    const blocks = UiBridge.getSnapshot().blocks;
    const probeBlockIdx = blocks.findIndex((b) =>
      b.content.includes("Coalesced tokens: [1] [2] [3] [4] [5]"),
    );
    const followUpBlockIdx = blocks.findIndex((b) =>
      b.content.includes("Follow-up after probe"),
    );
    expect(probeBlockIdx).toBeGreaterThan(-1);
    expect(followUpBlockIdx).toBeGreaterThan(probeBlockIdx);

    const renderedTexts = app.texts();
    const probeIdx = renderedTexts.findIndex((t) =>
      t.includes("Coalesced tokens: [1] [2] [3] [4] [5]"),
    );
    const followUpIdx = renderedTexts.findIndex((t) =>
      t.includes("Follow-up after probe"),
    );
    expect(probeIdx).toBeGreaterThan(-1);
    expect(followUpIdx).toBeGreaterThan(probeIdx);

    // Hide Main without quitting, then reopen -> Main recovers projection from Rust getSnapshot().
    await app.window("main").pressClose();
    expect(app.windowIds()).toEqual([]);
    expect(app.quit()).toBe(false);

    await app.reopen();
    await app.waitUntil(() =>
      app.texts().some((t) => t.includes("Acknowledged follow-up.")),
    );
    expect(
      UiBridge.getSnapshot().blocks.some((b) =>
        b.content.includes("Follow-up after probe"),
      ),
    ).toBe(true);

    UiBridge.removeBlob(fixtureBlob.blobId);
  } finally {
    AgentBridge.resetTestRuntime();
  }
});

test("closing Main or QuickAsk mid-IME composition resets imeComposing so submit works on reopen", async () => {
  const dataDir = makeTempDataDir("ime-close-reset");
  AgentBridge.configureTestMockRuntime(
    JSON.stringify({
      data_dir: dataDir,
      steps: [
        { chunks: [{ type: "text", text: "Reply 1" }] },
        { chunks: [{ type: "text", text: "Reply 2" }] },
      ],
    }),
  );

  try {
    const app = await open("../../App.tsx", {
      platform: "macos",
      width: 1120,
      height: 860,
      modules: {
        "nsh/desktop": {
          "Tray.set": () => {},
          "GlobalShortcut.register": () => true,
          "GlobalShortcut.unregister": () => {},
        },
        "furifuri-native": {
          "UiBridge.captureForegroundContext": () => ({
            appName: "Notes",
            windowTitle: "Draft",
            handleToken: "macos:pid:5555",
          }),
          "UiBridge.restoreForeground": () => true,
        },
      },
    });

    await app.reopen();

    // 1. MainWindow: enter IME composition, close Main without ending composition, reopen and submit.
    await app.type("id:main-composer-input", "Main after IME close");
    await app.compose("id:main-composer-input", "nihao");
    expect(app.texts().some((t) => t.includes("IME composing"))).toBe(true);

    await app.window("main").pressClose();
    expect(app.windowIds()).toEqual([]);

    await app.reopen();
    await app.waitFor("id:main-composer-input");
    expect(app.texts().some((t) => t.includes("IME composing"))).toBe(false);

    await app.press("id:main-send-button");
    await app.waitUntil(() =>
      app.texts().some((t) => t.includes("Main after IME close")),
    );
    await app.waitUntil(() => app.texts().some((t) => t.includes("Reply 1")));

    // 2. QuickAskWindow: enter IME composition, close QuickAsk mid-composition, reopen and submit.
    await app.press("id:main-open-quick-ask");
    await app.waitUntil(() => app.windowIds().includes("quick-ask"));
    await app.type("id:quick-ask-input", "QuickAsk after IME close");
    await app.compose("id:quick-ask-input", "zhong");
    expect(app.texts().some((t) => t.includes("IME composing"))).toBe(true);

    await app.press("id:quick-ask-close-button");
    await app.waitUntil(() => !app.windowIds().includes("quick-ask"));

    await app.press("id:main-open-quick-ask");
    await app.waitUntil(() => app.windowIds().includes("quick-ask"));
    expect(app.texts().some((t) => t.includes("IME composing"))).toBe(false);

    await app.press("id:quick-ask-submit-button");
    await app.waitUntil(() => !app.windowIds().includes("quick-ask"));
    await app.waitUntil(() =>
      app.texts().some((t) => t.includes("QuickAsk after IME close")),
    );
    await app.waitUntil(() => app.texts().some((t) => t.includes("Reply 2")));
  } finally {
    AgentBridge.resetTestRuntime();
  }
});

test("AudioPanel automatically stops panel-initiated capture when MainWindow closes", async () => {
  let stopCaptureCalls = 0;

  const app = await open("../../App.tsx", {
    platform: "macos",
    modules: {
      "nsh/desktop": {
        "Tray.set": () => {},
        "GlobalShortcut.register": () => true,
        "GlobalShortcut.unregister": () => {},
      },
      "furifuri-native": {
        "Audio.listDevices": { inputs: [], outputs: [] },
        "Audio.getMeterSnapshot": {
          inRms: 0,
          outRms: 0,
          vadActive: false,
          capturing: false,
          playing: false,
        },
        "Audio.startCapture": {
          deviceId: "mock-mic",
          deviceName: "Mock Mic",
          nativeSampleRateHz: 48000,
          nativeChannels: 1,
          openMs: 1.2,
        },
        "Audio.stopCapture": () => {
          stopCaptureCalls += 1;
          return { wasCapturing: true, closeMs: 0.5 };
        },
      },
    },
  });

  // Closing while idle must NOT call stopCapture.
  await app.reopen();
  await app.press("id:main-toggle-dev");
  await app.waitFor("id:audio-start-capture");
  await app.window("main").pressClose();
  expect(stopCaptureCalls).toBe(0);

  // Starting capture from AudioPanel and closing MainWindow must call stopCapture once.
  await app.reopen();
  await app.waitFor("id:audio-start-capture");
  await app.press("id:audio-start-capture");
  await app.window("main").pressClose();
  await app.waitUntil(() => stopCaptureCalls === 1);
  expect(stopCaptureCalls).toBe(1);
});

test("M3-PR1 Capsule auto-show covers foreground & background approvals, height 232, and bypasses prior manual suppression on new requestId", () => {
  expect(CAPSULE_WINDOW_SIZE.height).toBe(232);

  // Foreground awaiting_approval auto-shows Capsule even in silent mode (no voice axes active).
  const fgApprovalProj = {
    ...emptyProjection(),
    axes: {
      ...emptyProjection().axes!,
      runState: "awaiting_approval",
      awaitingApprovalId: "req-fg-1",
      speechState: "muted",
    },
    blocks: [
      {
        blockId: "blk-apr-1",
        turnId: "t1",
        kind: "artifact_card",
        content: "打开应用 Safari",
        completed: false,
        lastSeq: 2,
        role: "system",
        meta: {
          metaType: "approval",
          requestId: "req-fg-1",
          toolName: "open_app",
          summary: "打开应用 Safari",
          argsJson: "{}",
          status: "pending",
        },
      },
    ],
  };
  expect(shouldAutoShowCapsule(fgApprovalProj)).toBe(true);
  expect(findPendingCapsuleApproval(fgApprovalProj)).toMatchObject({
    requestId: "req-fg-1",
    toolName: "open_app",
    summary: "打开应用 Safari",
    isBackground: false,
  });

  // Background task AwaitingApproval also auto-shows Capsule and surfaces background metadata.
  const bgApprovalProj = {
    ...emptyProjection(),
    axes: {
      ...emptyProjection().axes!,
      runState: "idle",
      overlayState: "background_tasks",
      backgroundTasks: [
        {
          taskId: "bg-1",
          label: "后台打开应用",
          progress: 20,
          status: "awaiting_approval",
          pendingApprovalId: "req-bg-1",
          tainted: false,
        },
      ],
    },
  };
  expect(shouldAutoShowCapsule(bgApprovalProj)).toBe(true);
  expect(findPendingCapsuleApproval(bgApprovalProj)).toMatchObject({
    requestId: "req-bg-1",
    isBackground: true,
    taskLabel: "后台打开应用",
  });

  // Manually suppressing Capsule while req-fg-1 is active must be bypassed when req-fg-2 arrives.
  sessionProjection.set(fgApprovalProj);
  openCapsule();
  closeCapsule();
  expect(capsuleAutoSuppressed()).toBe(true);

  const fgApproval2Proj = {
    ...fgApprovalProj,
    axes: { ...fgApprovalProj.axes!, awaitingApprovalId: "req-fg-2" },
    blocks: [
      {
        ...fgApprovalProj.blocks[0],
        blockId: "blk-apr-2",
        meta: { ...fgApprovalProj.blocks[0].meta!, requestId: "req-fg-2" },
      },
    ],
  };
  sessionProjection.set(fgApproval2Proj);
  syncAutoCapsuleOnVoiceActivity(fgApproval2Proj);
  expect(capsuleAutoSuppressed()).toBe(false);

  // Clean up shared signal state.
  sessionProjection.set(emptyProjection());
  closeCapsule();
  capsuleAutoSuppressed.set(false);
});

test("M3-PR2a SettingsPanel renders desktop action policies, persists Tainted/Always toggles, and re-hydrates cleanly", async () => {
  const dataDir = makeTempDataDir("desktop-settings-ui");
  AgentBridge.configureTestMockRuntime(
    JSON.stringify({
      data_dir: dataDir,
      steps: [],
    }),
  );
  try {
    const app = await open("../../App.tsx", {
      platform: "macos",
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

    await app.reopen();
    await app.waitFor("id:main-toggle-settings");
    await app.press("id:main-toggle-settings");
    await app.waitFor("id:settings-desktop-section");

    // Defaults start at `strict` global mode and `tainted` for open_url; defunct open_app/quit_app selectors are hidden.
    expect(AgentBridge.getSettings().desktop).toMatchObject({
      approvalMode: "strict",
      openAppApproval: "tainted",
      openUrlApproval: "tainted",
      quitAppApproval: "always",
    });
    expect(app.shows("id:settings-desktop-approval-mode-strict")).toBe(true);
    expect(app.shows("id:settings-desktop-approval-mode-relaxed")).toBe(true);
    expect(app.shows("id:settings-desktop-open-url-always-toggle")).toBe(true);
    expect(app.shows("id:settings-desktop-open-app-always")).toBe(false);
    expect(app.shows("id:settings-desktop-quit-app-always")).toBe(false);

    // Switch global mode -> relaxed and enable "外链始终确认" (instant-save, no Save button needed).
    await app.press("id:settings-desktop-approval-mode-relaxed");
    await app.press("id:settings-desktop-open-url-always-toggle");
    await app.waitUntil(
      () =>
        AgentBridge.getSettings().desktop?.approvalMode === "relaxed" &&
        AgentBridge.getSettings().desktop?.openUrlApproval === "always",
    );

    // Close and reopen Main (re-hydrates from native settings store) -> SettingsPanel stays open
    // and reflects persisted values.
    await app.window("main").pressClose();
    await app.reopen();
    await app.waitFor("id:settings-desktop-section");

    // Toggle "外链始终确认" back off (`tainted`) and switch back to `strict`.
    await app.press("id:settings-desktop-open-url-always-toggle");
    await app.press("id:settings-desktop-approval-mode-strict");
    await app.waitUntil(
      () =>
        AgentBridge.getSettings().desktop?.approvalMode === "strict" &&
        AgentBridge.getSettings().desktop?.openUrlApproval === "tainted",
    );
  } finally {
    AgentBridge.resetTestRuntime();
  }
});

test("M3-PR2a Follow-up-2: window-store saveSettings preserves persisted desktop policy when next.desktop is omitted", async () => {
  const dataDir = makeTempDataDir("desktop-settings-omit");
  AgentBridge.configureTestMockRuntime(
    JSON.stringify({
      data_dir: dataDir,
      steps: [],
    }),
  );
  try {
    await hydrateFromNative();
    const initial = appSettings();
    const savedAlways = await saveSettings({
      ...initial,
      desktop: {
        approvalMode: "relaxed",
        openAppApproval: "always",
        openUrlApproval: "tainted",
      },
    });
    expect(savedAlways.desktop).toMatchObject({
      approvalMode: "relaxed",
      openAppApproval: "always",
      openUrlApproval: "tainted",
    });

    // Legacy caller omitting `desktop` must retain `prevSettings.desktop` (`relaxed` / `always` / `tainted`).
    const withoutDesktop = { ...appSettings() };
    delete withoutDesktop.desktop;
    const preserved = await saveSettings(withoutDesktop);
    expect(preserved.desktop).toMatchObject({
      approvalMode: "relaxed",
      openAppApproval: "always",
      openUrlApproval: "tainted",
    });
    expect(AgentBridge.getSettings().desktop).toMatchObject({
      approvalMode: "relaxed",
      openAppApproval: "always",
      openUrlApproval: "tainted",
    });
  } finally {
    AgentBridge.resetTestRuntime();
  }
});

test("M3-PR3: window-store saveSettings preserves persisted persona when next.persona is omitted", async () => {
  const dataDir = makeTempDataDir("persona-settings-omit");
  AgentBridge.configureTestMockRuntime(
    JSON.stringify({
      data_dir: dataDir,
      steps: [],
    }),
  );
  try {
    await hydrateFromNative();
    const initial = appSettings();
    const savedCustom = await saveSettings({
      ...initial,
      persona: {
        companionName: "Mochi",
        userNickname: "Lo",
        personaPrompt: "Concise & friendly.",
        memoryEnabled: false,
      },
    });
    expect(savedCustom.persona).toMatchObject({
      companionName: "Mochi",
      userNickname: "Lo",
      personaPrompt: "Concise & friendly.",
      memoryEnabled: false,
    });

    const withoutPersona = { ...appSettings() };
    delete withoutPersona.persona;
    const preserved = await saveSettings(withoutPersona);
    expect(preserved.persona).toMatchObject({
      companionName: "Mochi",
      userNickname: "Lo",
      personaPrompt: "Concise & friendly.",
      memoryEnabled: false,
    });
    expect(AgentBridge.getSettings().persona).toMatchObject({
      companionName: "Mochi",
      userNickname: "Lo",
      personaPrompt: "Concise & friendly.",
      memoryEnabled: false,
    });
  } finally {
    AgentBridge.resetTestRuntime();
  }
});

test("M5-PR2b Required-1: findPendingCapsuleApproval strictly filters backgroundTasks by conversationId without synthesizing foreign degraded cards", () => {
  const convBProj = {
    ...emptyProjection(),
    conversationId: "conv-b",
    axes: {
      ...emptyProjection().axes!,
      runState: "idle",
      overlayState: "background_tasks",
      backgroundTasks: [
        {
          taskId: "bg-a",
          conversationId: "conv-a",
          label: "Foreign Conv A Task",
          progress: 50,
          status: "awaiting_approval",
          pendingApprovalId: "req-a",
          tainted: false,
        },
        {
          taskId: "bg-unattributed",
          label: "Legacy Unattributed Task",
          progress: 50,
          status: "awaiting_approval",
          pendingApprovalId: "req-legacy",
          tainted: false,
        },
        {
          taskId: "bg-b",
          conversationId: "conv-b",
          label: "Active Conv B Task",
          progress: 30,
          status: "awaiting_approval",
          pendingApprovalId: "req-b",
          tainted: false,
        },
      ],
    },
    blocks: [
      {
        blockId: "blk-b",
        turnId: "bg-b",
        kind: "artifact_card",
        content: "操作会话 B 的计算器",
        completed: false,
        lastSeq: 1,
        role: "system",
        meta: {
          metaType: "approval",
          requestId: "req-b",
          toolName: "press_element",
          summary: "操作会话 B 的计算器",
          argsJson: "{\"id\":\"btn-b\"}",
          status: "pending",
        },
      },
    ],
  };

  expect(findPendingCapsuleApproval(convBProj)).toMatchObject({
    requestId: "req-b",
    toolName: "press_element",
    summary: "操作会话 B 的计算器",
    isBackground: true,
    taskLabel: "Active Conv B Task",
  });

  // When Conv B has NO matching task or block, foreign Conv A tasks MUST yield null (never synthesize background_tool).
  const convCProj = {
    ...convBProj,
    conversationId: "conv-c",
    blocks: [],
  };
  expect(findPendingCapsuleApproval(convCProj)).toBeNull();
});
