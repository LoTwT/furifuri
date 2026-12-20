import { expect, open, test } from "nsh/test";
import { UiBridge, type JsBlockSnapshot } from "furifuri-native";
import { FrozenBlockCache, parseMarkdownSegments } from "../components/FrozenMarkdownStream";
import {
  CAPSULE_WINDOW_SIZE,
  DEFAULT_QUICK_ASK_SHORTCUT,
  QUICK_ASK_SHORTCUT_CANDIDATES,
  computeCapsulePlacement,
} from "./window-store";

// Valid 2x2 PNG bytes (8-byte signature + IHDR chunk) for BlobStore paste verification.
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

test("FrozenBlockCache freezes completed markdown blocks while active block streams deltas", () => {
  const cache = new FrozenBlockCache();
  const completed: JsBlockSnapshot = {
    blockId: "b-done",
    turnId: "t1",
    kind: "markdown",
    content: "# Summary\n- item 1\n```ts\nconst x = 1;\n```",
    completed: true,
    lastSeq: 3,
  };

  const first = cache.getOrFreeze(completed);
  expect(first.parseCount).toBe(1);
  expect(first.segments.map((s) => s.type)).toEqual(["heading", "bullet", "code"]);

  // Simulate 20 streaming deltas arriving on another active block; completed block must not re-parse.
  for (let i = 1; i <= 20; i += 1) {
    const active: JsBlockSnapshot = {
      blockId: "b-active",
      turnId: "t1",
      kind: "markdown",
      content: `Streaming chunk ${i}`,
      completed: false,
      lastSeq: 3 + i,
    };
    cache.getOrFreeze(completed);
    const activeEntry = cache.getOrFreeze(active);
    expect(activeEntry.segments[0]).toEqual({
      type: "paragraph",
      text: `Streaming chunk ${i}`,
    });
  }

  expect(cache.parseCountOf("b-done")).toBe(1);
  expect(cache.frozenIds()).toEqual(["b-done"]);
  expect(parseMarkdownSegments("> quote\nparagraph").map((s) => s.type)).toEqual([
    "quote",
    "paragraph",
  ]);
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

test("QuickAsk captures foreground context, surfaces shortcut conflicts, stores pasted images in BlobStore, and restores focus on close", async () => {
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

  // Paste image + type text: image goes to BlobStore chip, no Base64 in text state.
  await app.paste("id:quick-ask-input", {
    text: "Check screenshot",
    files: [fixtureBlob.path],
  });
  await app.waitFor("id:quick-ask-attachment-chip-0");
  expect(app.value("id:quick-ask-input")).toBe("Check screenshot");
  expect(app.value("id:quick-ask-input")?.includes("data:image")).toBe(false);
  expect(app.texts().some((t) => t.includes("blob:") && t.includes("2×2"))).toBe(true);

  // Closing QuickAsk restores the captured foreground token.
  await app.press("id:quick-ask-close-button");
  await app.waitUntil(() => !app.windowIds().includes("quick-ask"));
  await app.waitUntil(() => restoreCalls.length === 1);
  expect(restoreCalls).toEqual(["macos:pid:4321"]);

  UiBridge.removeBlob(fixtureBlob.blobId);
});

test("Main handles pasted image chips, file drops, 30Hz coalesced stream probe, and snapshot recovery after hide/reopen", async () => {
  UiBridge.resetSession();
  const fixtureBlob = UiBridge.storeBlob(makeTinyPngBytes(), "image/png");

  const app = await open("../../App.tsx", {
    platform: "macos",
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

  // Drop a local file onto Main drop zone -> second attachment chip appears.
  await app.dropFiles("id:main-drop-zone", ["file:///tmp/furifuri-spec.pdf"]);
  await app.waitFor("id:main-attachment-chip-1");
  expect(app.texts().some((t) => t.includes("furifuri-spec.pdf"))).toBe(true);

  // IME composition updates composing status without corrupting composer text.
  await app.compose("id:main-composer-input", "nihao");
  expect(app.texts().some((t) => t.includes("IME composing"))).toBe(true);
  await app.compose("id:main-composer-input", "");

  // Trigger 30Hz coalesced stream probe -> completed block freezes, active block receives coalesced tokens, stale seq dropped.
  await app.press("id:main-run-stream-probe");
  await app.waitUntil(() =>
    app.texts().some((t) => t.includes("Coalesced tokens: [1] [2] [3] [4] [5]")),
  );
  expect(app.texts().some((t) => t.includes("[STALE-IGNORED]"))).toBe(false);
  expect(app.texts().some((t) => t.includes("dropped 1"))).toBe(true);

  // Hide Main without quitting, then reopen -> Main recovers projection from Rust getSnapshot().
  await app.window("main").pressClose();
  expect(app.windowIds()).toEqual([]);
  expect(app.quit()).toBe(false);

  await app.reopen();
  await app.waitUntil(() =>
    app.texts().some((t) => t.includes("Coalesced tokens: [1] [2] [3] [4] [5]")),
  );

  UiBridge.removeBlob(fixtureBlob.blobId);
  UiBridge.resetSession();
});
