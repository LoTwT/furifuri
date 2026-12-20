import { Text, View } from "nsh";
import { Window } from "nsh/desktop";

/**
 * L1.5 QuickAsk popup slot (implemented in M0-PR1).
 */
export function QuickAskWindow() {
  return (
    <Window
      id="quick-ask"
      kind="popup"
      open={false}
      defaultSize={{ width: 520, height: 120 }}
    >
      <View testID="quick-ask-window-root" class="flex-1 items-center justify-center">
        <Text class="text-foreground text-sm">Furifuri QuickAsk</Text>
      </View>
    </Window>
  );
}
