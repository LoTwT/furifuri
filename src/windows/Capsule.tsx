import { Text, View } from "nsh";
import { Window } from "nsh/desktop";

/**
 * L1 Capsule floating panel slot (implemented in M0-PR1).
 */
export function CapsuleWindow() {
  return (
    <Window
      id="capsule"
      kind="panel"
      open={false}
      activate={false}
      workspaces="all"
      backdrop="hud"
      defaultSize={{ width: 320, height: 64 }}
    >
      <View testID="capsule-window-root" class="flex-1 items-center justify-center">
        <Text class="text-foreground text-sm">Furifuri Capsule</Text>
      </View>
    </Window>
  );
}
