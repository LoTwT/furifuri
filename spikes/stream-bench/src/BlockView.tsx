import { Text, View } from "nsh";
import type { MarkdownBlock } from "stream-bench-native";

export interface BlockViewProps {
  block: () => MarkdownBlock;
}

/**
 * Renders one structured Markdown block (`h2`, `h3`, `paragraph`, `list`, `code`).
 *
 * Shared between `per-token` and `coalesced-30hz` modes so layout and text
 * rendering cost per block are directly comparable.
 */
export function BlockView(props: BlockViewProps) {
  return (
    <View class="px-4 py-1.5">
      <If when={props.block().kind === "h2"}>
        <Text class="text-foreground font-semibold" style={{ fontSize: 18 }}>
          {props.block().text}
        </Text>
      </If>
      <If when={props.block().kind === "h3"}>
        <Text class="text-foreground font-semibold" style={{ fontSize: 15 }}>
          {props.block().text}
        </Text>
      </If>
      <If when={props.block().kind === "paragraph"}>
        <Text class="text-foreground" style={{ fontSize: 13 }}>
          {props.block().text}
        </Text>
      </If>
      <If when={props.block().kind === "list"}>
        <View class="pl-3 border-l-2 border-border">
          <Text class="text-foreground" style={{ fontSize: 13 }}>
            {props.block().text}
          </Text>
        </View>
      </If>
      <If when={props.block().kind === "code"}>
        <View class="rounded-md bg-muted px-3 py-2 gap-1">
          <Text class="text-muted-foreground font-medium" style={{ fontSize: 11 }}>
            {props.block().language || "code"}
          </Text>
          <Text class="text-foreground" style={{ fontSize: 12, fontFamily: "monospace" }}>
            {props.block().text}
          </Text>
        </View>
      </If>
    </View>
  );
}
