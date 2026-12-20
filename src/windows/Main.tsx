import { type Accessor, Text, View } from "nsh";
import { Window } from "nsh/desktop";
import { AudioPanel } from "../dev/AudioPanel";
import { PttPanel } from "../dev/PttPanel";

export interface MainWindowProps {
  open: Accessor<boolean>;
  onRequestHide: () => void;
  onQuit: () => void;
}

export function MainWindow(props: MainWindowProps) {
  return (
    <Window
      id="main"
      kind="normal"
      title="Furifuri"
      open={props.open()}
      closeOnPress={false}
      onClosePress={props.onRequestHide}
      onOpenChange={({ open }) => {
        if (!open) props.onRequestHide();
      }}
      defaultSize={{ width: 720, height: 520 }}
    >
      <View testID="main-window-root" class="flex-1 p-6 gap-4 bg-background">
        <View class="flex-row items-center justify-between">
          <Text class="text-foreground text-xl font-semibold">Furifuri</Text>
          <View class="flex-row gap-2">
            <View
              testID="main-minimize-button"
              class="px-3 py-1.5 rounded-md bg-secondary"
              onPress={() => Window.get("main")?.minimize()}
            >
              <Text class="text-secondary-foreground text-sm">Minimize</Text>
            </View>
            <View
              testID="main-hide-button"
              class="px-3 py-1.5 rounded-md bg-secondary"
              onPress={props.onRequestHide}
            >
              <Text class="text-secondary-foreground text-sm">Hide</Text>
            </View>
            <View
              testID="main-quit-button"
              class="px-3 py-1.5 rounded-md bg-destructive"
              onPress={props.onQuit}
            >
              <Text class="text-white text-sm">Quit</Text>
            </View>
          </View>
        </View>
        <Text class="text-muted-foreground text-sm">
          Tray-resident M0 scaffold. Closing this window hides it without exiting.
        </Text>
        <View class="gap-3">
          <PttPanel />
          <AudioPanel />
        </View>
      </View>
    </Window>
  );
}
