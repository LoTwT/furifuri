import { expect, open, test } from "nsh/test";
import { isMainWindowVisible, toggleMainWindow } from "./src/tray-state";

interface CapturedTrayOptions {
  menu?: Array<{ label?: string; type?: string }>;
}

for (const platform of ["macos", "windows"] as const) {
  test(`[${platform}] starts tray-resident, restores minimized main on reopen, hides on close without quitting, and supports explicit quit`, async () => {
    const trayUpdates: Array<CapturedTrayOptions | null> = [];
    const latestMainMenuLabel = () => {
      const last = trayUpdates[trayUpdates.length - 1];
      return last?.menu?.[0]?.label ?? null;
    };

    const app = await open("./App.tsx", {
      platform,
      modules: {
        "nsh/desktop": {
          "Tray.set": (options: CapturedTrayOptions | null) => {
            trayUpdates.push(options);
          },
        },
      },
    });

    // Tray-resident startup: no windows open, tray offers Open, app stays alive.
    expect(app.windowIds()).toEqual([]);
    expect(app.quit()).toBe(false);
    expect(latestMainMenuLabel()).toBe("Open Main Window");

    // Opening the controlled main window via reopen shows Main and switches tray label to Hide.
    await app.reopen();
    expect(app.windowIds()).toEqual(["main"]);
    expect(app.window("main").state()).toMatchObject({
      visible: true,
      focused: true,
      minimized: false,
    });
    expect(latestMainMenuLabel()).toBe("Hide Main Window");
    expect(app.shows("id:main-window-root")).toBe(true);
    expect(app.shows("id:dev-ptt-panel")).toBe(true);
    expect(app.shows("id:dev-audio-panel")).toBe(true);

    // Minimizing an open main window updates tray label back to Open Main Window.
    await app.press("id:main-minimize-button");
    await app.waitUntil(() => app.window("main").state()?.minimized === true);
    expect(app.window("main").state()).toMatchObject({
      visible: false,
      focused: false,
      minimized: true,
    });
    expect(latestMainMenuLabel()).toBe("Open Main Window");

    // Reopen while main is already open but minimized restores and refocuses it.
    await app.reopen();
    await app.waitUntil(() => app.window("main").state()?.minimized === false);
    expect(app.window("main").state()).toMatchObject({
      visible: true,
      focused: true,
      minimized: false,
    });
    expect(latestMainMenuLabel()).toBe("Hide Main Window");

    // Close request hides the main window without terminating the app.
    await app.window("main").pressClose();
    expect(app.windowIds()).toEqual([]);
    expect(app.window("main").state()).toBeNull();
    expect(app.quit()).toBe(false);
    expect(latestMainMenuLabel()).toBe("Open Main Window");

    // Main window can be reopened and exited explicitly.
    await app.reopen();
    expect(app.windowIds()).toEqual(["main"]);
    await app.press("id:main-quit-button");
    expect(app.quit()).toBe(true);
  });
}

test("tray toggle opens when closed or minimized and hides only when open and not minimized", () => {
  const calls: string[] = [];
  const openMain = () => calls.push("open");
  const hideMain = () => calls.push("hide");

  expect(isMainWindowVisible(false, false)).toBe(false);
  expect(isMainWindowVisible(true, true)).toBe(false);
  expect(isMainWindowVisible(true, false)).toBe(true);

  toggleMainWindow({ isOpen: () => false, isMinimized: () => false, openMain, hideMain });
  toggleMainWindow({ isOpen: () => true, isMinimized: () => true, openMain, hideMain });
  toggleMainWindow({ isOpen: () => true, isMinimized: () => false, openMain, hideMain });

  expect(calls).toEqual(["open", "open", "hide"]);
});
