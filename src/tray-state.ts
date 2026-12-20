export interface MainTrayToggleDeps {
  isOpen: () => boolean;
  isMinimized: () => boolean;
  openMain: () => void;
  hideMain: () => void;
}

export function isMainWindowVisible(open: boolean, minimized?: boolean): boolean {
  return open && !minimized;
}

export function toggleMainWindow(deps: MainTrayToggleDeps): void {
  if (isMainWindowVisible(deps.isOpen(), deps.isMinimized())) {
    deps.hideMain();
  } else {
    deps.openMain();
  }
}
