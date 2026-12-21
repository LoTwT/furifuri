import { type Accessor, computed, linkedSignal, Text, View } from "nsh";
import type { JsBlockSnapshot } from "furifuri-native";

export type MaybeAccessor<T> = T | Accessor<T>;

function readMaybe<T>(value: MaybeAccessor<T>): T {
  return typeof value === "function" ? (value as Accessor<T>)() : value;
}

/** Formats millisecond duration into a compact human-readable label. */
export function formatReasoningDuration(durationMs?: number | null): string | null {
  if (durationMs === null || durationMs === undefined || durationMs < 0) {
    return null;
  }
  if (durationMs < 1000) {
    return `${Math.round(durationMs)}ms`;
  }
  return `${(durationMs / 1000).toFixed(1)}s`;
}

/** Extracts a concise single-line summary from reasoning content for collapsed view. */
export function summarizeReasoningText(content: string, maxChars = 84): string {
  const firstLine = content
    .replace(/\r\n/g, "\n")
    .split("\n")
    .map((line) => line.trim())
    .find((line) => line.length > 0);
  if (!firstLine) {
    return "Reasoning process";
  }
  if (firstLine.length <= maxChars) {
    return firstLine;
  }
  return `${firstLine.slice(0, maxChars - 1)}…`;
}

export interface ReasoningBlockProps {
  block: MaybeAccessor<JsBlockSnapshot>;
  /** Optional controlled collapsed state (recommended inside recycled `<List>` rows). */
  collapsed?: MaybeAccessor<boolean>;
  /** Optional toggle callback; when omitted, toggles internal per-block state. */
  onToggle?: (nextCollapsed: boolean) => void;
  testID?: string;
}

/**
 * Collapsible agent reasoning block showing live streaming indicator,
 * collapsed single-line summary, optional duration, and expandable full thoughts.
 */
export function ReasoningBlock(props: ReasoningBlockProps) {
  const readBlock = () => readMaybe(props.block);

  const blockIdentity = computed(() => {
    const b = readBlock();
    return `${b.turnId}:${b.blockId}`;
  });

  // Automatically clears local override if a recycled row swaps to another block.
  const localCollapsedOverride = linkedSignal<boolean | null>(() => {
    blockIdentity();
    return null;
  });

  const isCollapsed = computed(() => {
    if (props.collapsed !== undefined) {
      return readMaybe(props.collapsed);
    }
    const override = localCollapsedOverride();
    if (override !== null) {
      return override;
    }
    const b = readBlock();
    if (b.meta?.collapsed !== null && b.meta?.collapsed !== undefined) {
      return b.meta.collapsed;
    }
    return b.completed;
  });

  const rootTestID = () => {
    const b = readBlock();
    return props.testID ?? `reasoning-block-${b.turnId}-${b.blockId}`;
  };

  const handleToggle = () => {
    const next = !isCollapsed();
    if (props.onToggle) {
      props.onToggle(next);
    } else {
      localCollapsedOverride.set(next);
    }
  };

  return (
    <View
      testID={rootTestID()}
      class="rounded-md border border-border/80 bg-muted/40 overflow-hidden"
    >
      <View
        testID={`${rootTestID()}-toggle`}
        class="flex-row items-center justify-between gap-2 px-2.5 py-2"
        onPress={handleToggle}
      >
        <View class="flex-row items-center gap-2 flex-1">
          {() => {
            const b = readBlock();
            return !b.completed ? (
              <View
                testID={`${rootTestID()}-streaming`}
                class="flex-row items-center gap-1.5"
              >
                <View class="w-2 h-2 rounded-full bg-amber-500" />
                <Text class="text-amber-600 text-[11px] font-medium">
                  Thinking…
                </Text>
              </View>
            ) : (
              <View class="flex-row items-center gap-1.5">
                <View class="w-2 h-2 rounded-full bg-muted-foreground/60" />
                <Text class="text-muted-foreground text-[11px] font-medium">
                  Thought
                </Text>
              </View>
            );
          }}

          {() => {
            const b = readBlock();
            const duration = formatReasoningDuration(b.meta?.durationMs);
            return duration ? (
              <Text
                testID={`${rootTestID()}-duration`}
                class="text-muted-foreground text-[11px]"
              >
                {duration}
              </Text>
            ) : null;
          }}

          {() =>
            isCollapsed() ? (
              <Text
                testID={`${rootTestID()}-summary`}
                class="text-muted-foreground text-xs flex-1"
                style={{ numberOfLines: 1 }}
              >
                {summarizeReasoningText(readBlock().content)}
              </Text>
            ) : null
          }
        </View>

        <Text class="text-muted-foreground text-[11px] font-medium">
          {isCollapsed() ? "Show ▸" : "Hide ▾"}
        </Text>
      </View>

      {() =>
        !isCollapsed() ? (
          <View
            testID={`${rootTestID()}-body`}
            class="px-2.5 pb-2.5 pt-1 border-t border-border/60"
          >
            <Text class="text-muted-foreground text-xs">
              {readBlock().content || "…"}
            </Text>
          </View>
        ) : null
      }
    </View>
  );
}
