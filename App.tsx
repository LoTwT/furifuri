import { cleanup, effect, mount, signal, untracked } from "nsh";
import { Application, Tray, Window } from "nsh/desktop";
import { AgentBridge } from "furifuri-native";
import {
  buildTrayMenu,
  isMainWindowVisible,
  toggleMainWindow,
} from "./src/tray-state";
import { CapsuleWindow } from "./src/windows/Capsule";
import { MainWindow } from "./src/windows/Main";
import { QuickAskWindow } from "./src/windows/QuickAsk";
import {
  appSettings,
  hydrateFromNative,
  openQuickAsk,
  setOutputSafetyMode,
  subscribeToAgentPatches,
} from "./src/windows/window-store";

function App() {
  const mainOpen = signal(false);

  const isMainMinimized = () => Boolean(Window.get("main")?.state()?.minimized);
  const isMainVisible = () => isMainWindowVisible(mainOpen(), isMainMinimized());
  const openMain = () => {
    mainOpen.set(true);
    Window.get("main")?.focus();
    void hydrateFromNative();
  };
  const hideMain = () => {
    if (untracked(mainOpen)) {
      mainOpen.set(false);
    }
  };
  const toggleMain = () =>
    toggleMainWindow({
      isOpen: mainOpen,
      isMinimized: isMainMinimized,
      openMain,
      hideMain,
    });
  const quitApp = () => {
    AgentBridge.shutdown();
    Application.quit();
  };

  const offReopen = Application.on("reopen", openMain);
  const offQuit = Application.on("quit", () => {
    AgentBridge.shutdown();
  });
  const stopPatches = subscribeToAgentPatches();

  void hydrateFromNative();

  effect(() => {
    const visible = isMainVisible();
    const safetyMode = appSettings().outputSafetyMode;
    Tray.set({
      tooltip: "Furifuri",
      title: [{ text: "Furifuri" }],
      menu: buildTrayMenu({
        mainVisible: visible,
        outputSafetyMode: safetyMode,
        onToggleMain: toggleMain,
        onOpenQuickAsk: () => {
          void openQuickAsk();
        },
        onSelectOutputSafetyMode: (mode) => {
          void setOutputSafetyMode(mode);
        },
        onQuit: quitApp,
      }),
      onClick: toggleMain,
    });
  });

  cleanup(() => {
    stopPatches();
    offQuit();
    offReopen();
    Tray.set(null);
  });

  return (
    <>
      <MainWindow open={mainOpen} onRequestHide={hideMain} onQuit={quitApp} />
      <CapsuleWindow onOpenMain={openMain} />
      <QuickAskWindow onOpenMain={openMain} />
    </>
  );
}

mount(App);
