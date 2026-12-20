import { cleanup, effect, mount, signal } from "nsh";
import { Application, Tray, Window } from "nsh/desktop";
import { isMainWindowVisible, toggleMainWindow } from "./src/tray-state";
import { CapsuleWindow } from "./src/windows/Capsule";
import { MainWindow } from "./src/windows/Main";
import { QuickAskWindow } from "./src/windows/QuickAsk";

function App() {
  const mainOpen = signal(false);

  const isMainMinimized = () => Boolean(Window.get("main")?.state()?.minimized);
  const isMainVisible = () => isMainWindowVisible(mainOpen(), isMainMinimized());
  const openMain = () => {
    mainOpen.set(true);
    Window.get("main")?.focus();
  };
  const hideMain = () => mainOpen.set(false);
  const toggleMain = () =>
    toggleMainWindow({
      isOpen: mainOpen,
      isMinimized: isMainMinimized,
      openMain,
      hideMain,
    });
  const quitApp = () => Application.quit();

  const offReopen = Application.on("reopen", openMain);

  effect(() => {
    const visible = isMainVisible();
    Tray.set({
      tooltip: "Furifuri",
      title: [{ text: "Furifuri" }],
      menu: [
        {
          label: visible ? "Hide Main Window" : "Open Main Window",
          onSelect: toggleMain,
        },
        { type: "separator" },
        {
          label: "Quit Furifuri",
          onSelect: quitApp,
        },
      ],
      onClick: toggleMain,
    });
  });

  cleanup(() => {
    offReopen();
    Tray.set(null);
  });

  return (
    <>
      <MainWindow open={mainOpen} onRequestHide={hideMain} onQuit={quitApp} />
      <CapsuleWindow />
      <QuickAskWindow />
    </>
  );
}

mount(App);
