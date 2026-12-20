import { expect, open, test } from "nsh/test";

for (const platform of ["macos", "windows"] as const) {
  test(`[${platform}] starts tray-resident, hides main window on close without quitting, and supports explicit quit`, async () => {
    const app = await open("./App.tsx", { platform });

    // Tray-resident startup: no windows open, app stays alive.
    expect(app.windowIds()).toEqual([]);
    expect(app.quit()).toBe(false);

    // Opening the controlled main window via reopen shows Main and its dev slots.
    await app.reopen();
    expect(app.windowIds()).toEqual(["main"]);
    expect(app.window("main").state()?.visible).toBe(true);
    expect(app.shows("id:main-window-root")).toBe(true);
    expect(app.shows("id:dev-ptt-panel")).toBe(true);
    expect(app.shows("id:dev-audio-panel")).toBe(true);

    // Close request hides the main window without terminating the app.
    await app.window("main").pressClose();
    expect(app.windowIds()).toEqual([]);
    expect(app.window("main").state()).toBeNull();
    expect(app.quit()).toBe(false);

    // Main window can be reopened and exited explicitly.
    await app.reopen();
    expect(app.windowIds()).toEqual(["main"]);
    await app.press("id:main-quit-button");
    expect(app.quit()).toBe(true);
  });
}
