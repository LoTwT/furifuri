import { cleanup, effect, mount, signal } from "nsh";
import { Application, Tray } from "nsh/desktop";
import { CapsuleWindow } from "./src/windows/Capsule";
import { MainWindow } from "./src/windows/Main";
import { QuickAskWindow } from "./src/windows/QuickAsk";

function App() {
  const mainOpen = signal(false);

  const openMain = () => mainOpen.set(true);
  const hideMain = () => mainOpen.set(false);
  const toggleMain = () => mainOpen.update((open) => !open);
  const quitApp = () => Application.quit();

  const offReopen = Application.on("reopen", openMain);

  effect(() => {
    const isOpen = mainOpen();
    Tray.set({
      tooltip: "Furifuri",
      title: [{ text: "Furifuri" }],
      menu: [
        {
          label: isOpen ? "Hide Main Window" : "Open Main Window",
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
