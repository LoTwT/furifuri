import { expect, open, test } from "nsh/test";
import { AgentBridge } from "furifuri-native";
import { makeTempDataDir } from "./test-helpers";

for (const platform of ["macos", "windows"] as const) {
  // ---------------------------------------------------------------------------
  // M3 Persona & Memory E2E 1: Persona settings save, toggle memory_enabled,
  // reopen hydration, and omitted-persona preservation.
  // ---------------------------------------------------------------------------
  test(`[${platform}] M3 Persona & Memory E2E 1: Persona settings persist across save & reopen and preserve when omitted`, async () => {
    const dataDir = makeTempDataDir(`m3-persona-settings-${platform}`);
    const configured = AgentBridge.configureTestMockRuntime(
      JSON.stringify({
        data_dir: dataDir,
        initial_api_key: "AIzaSyM3PersonaSettingsTest",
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
      await app.press("id:main-toggle-settings");
      await app.waitUntil(() => app.shows("id:settings-persona-memory-section"));

      // Defaults: companionName="Furifuri", memoryEnabled=true.
      expect(AgentBridge.getSettings().persona).toMatchObject({
        companionName: "Furifuri",
        userNickname: "",
        personaPrompt: "",
        memoryEnabled: true,
      });

      // Edit companion name, user nickname, persona prompt, and toggle memory off.
      await app.clear("id:settings-persona-companion-name");
      await app.type("id:settings-persona-companion-name", "Mochi");
      await app.clear("id:settings-persona-user-nickname");
      await app.type("id:settings-persona-user-nickname", "Lo");
      await app.clear("id:settings-persona-prompt");
      await app.type("id:settings-persona-prompt", "Warm, brief, zero fluff.");
      await app.press("id:settings-persona-memory-toggle");
      await app.press("id:settings-save-button");

      await app.waitUntil(() => {
        const persona = AgentBridge.getSettings().persona;
        return (
          persona?.companionName === "Mochi" &&
          persona?.userNickname === "Lo" &&
          persona?.personaPrompt === "Warm, brief, zero fluff." &&
          persona?.memoryEnabled === false
        );
      });

      // Legacy save omitting `persona` must preserve persisted persona values.
      const current = AgentBridge.getSettings();
      const withoutPersona = { ...current };
      delete withoutPersona.persona;
      const preserved = AgentBridge.saveSettings(withoutPersona);
      expect(preserved.persona).toMatchObject({
        companionName: "Mochi",
        userNickname: "Lo",
        personaPrompt: "Warm, brief, zero fluff.",
        memoryEnabled: false,
      });

      // Close and reopen Main -> SettingsPanel re-hydrates persisted persona cleanly.
      await app.window("main").pressClose();
      await app.reopen();
      await app.waitUntil(() => app.shows("id:settings-persona-memory-section"));
      expect(app.value("id:settings-persona-companion-name")).toBe("Mochi");
      expect(app.value("id:settings-persona-user-nickname")).toBe("Lo");
      expect(app.value("id:settings-persona-prompt")).toBe(
        "Warm, brief, zero fluff.",
      );
    } finally {
      AgentBridge.resetTestRuntime();
    }
  });

  // ---------------------------------------------------------------------------
  // M3 Persona & Memory E2E 2: Full explicit memory CRUD (Add, Edit inline,
  // tainted badge clearing on user edit, Delete, Clear All) in SettingsPanel.
  // ---------------------------------------------------------------------------
  test(`[${platform}] M3 Persona & Memory E2E 2: Memory Add/Edit/Delete/Clear and tainted-to-clean edit flow`, async () => {
    const dataDir = makeTempDataDir(`m3-memory-crud-${platform}`);
    const configured = AgentBridge.configureTestMockRuntime(
      JSON.stringify({
        data_dir: dataDir,
        initial_api_key: "AIzaSyM3MemoryCrudTest",
        steps: [],
      }),
    );
    expect(configured).toBe(true);

    // Seed one tainted memory (simulating an approved write during a screenshot turn).
    const seededTainted = await AgentBridge.upsertMemory({
      key: "screen_stack",
      content: "Captured from screen: Rust + NSH",
      category: "workflow",
      tainted: true,
    });
    expect(seededTainted.tainted).toBe(true);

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
      await app.press("id:main-toggle-settings");
      await app.waitUntil(() => app.shows("id:settings-memory-manager"));
      await app.waitUntil(() =>
        app.shows(`id:settings-memory-row-${seededTainted.id}`),
      );

      // Seeded tainted memory displays the restrained tainted badge ("外部来源").
      expect(app.shows(`id:settings-memory-tainted-${seededTainted.id}`)).toBe(
        true,
      );

      // 1. Inline edit the tainted memory -> saving automatically clears tainted to false!
      await app.press(`id:settings-memory-edit-${seededTainted.id}`);
      await app.waitUntil(() =>
        app.shows(`id:settings-memory-edit-content-${seededTainted.id}`),
      );
      await app.clear(`id:settings-memory-edit-content-${seededTainted.id}`);
      await app.type(
        `id:settings-memory-edit-content-${seededTainted.id}`,
        "Verified stack: Rust + NSH 0.10",
      );
      await app.press(`id:settings-memory-edit-save-${seededTainted.id}`);

      await app.waitUntil(
        () =>
          app.shows(`id:settings-memory-row-${seededTainted.id}`) &&
          !app.shows(`id:settings-memory-tainted-${seededTainted.id}`),
      );
      const afterEdit = await AgentBridge.listMemories();
      const editedRecord = afterEdit.find((m) => m.id === seededTainted.id);
      expect(editedRecord?.tainted).toBe(false);
      expect(editedRecord?.content).toBe("Verified stack: Rust + NSH 0.10");

      // 2. Add a second memory via UI form.
      await app.type("id:settings-memory-add-key", "coffee_order");
      await app.type("id:settings-memory-add-content", "Oat milk latte");
      await app.press("id:settings-memory-add-cat-preference");
      await app.press("id:settings-memory-add-button");

      await app.waitUntil(() =>
        app.texts().some((t) => t.includes("Oat milk latte")),
      );
      const afterAdd = await AgentBridge.listMemories();
      expect(afterAdd.length).toBe(2);
      const coffeeRecord = afterAdd.find((m) => m.key === "coffee_order");
      expect(coffeeRecord?.tainted).toBe(false);
      expect(coffeeRecord?.category).toBe("preference");

      // 3. Delete one memory via row Delete button.
      await app.press(`id:settings-memory-delete-${seededTainted.id}`);
      await app.waitUntil(
        () => !app.shows(`id:settings-memory-row-${seededTainted.id}`),
      );
      expect((await AgentBridge.listMemories()).length).toBe(1);

      // 4. Clear All removes remaining memories and renders empty state.
      await app.press("id:settings-memory-clear-button");
      await app.waitUntil(() => app.shows("id:settings-memory-empty"));
      expect((await AgentBridge.listMemories()).length).toBe(0);
    } finally {
      AgentBridge.resetTestRuntime();
    }
  });
}
