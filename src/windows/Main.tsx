import { type Accessor, cleanup, effect, linkedSignal, signal, Text, View } from "nsh";
import { Input } from "nsh/base";
import { Window } from "nsh/desktop";
import {
  AttachmentChips,
  ingestDroppedAttachments,
  ingestPastedAttachments,
  revokeAttachmentPreview,
  type AttachmentChipItem,
} from "../components/AttachmentChips";
import { FrozenMarkdownStream } from "../components/FrozenMarkdownStream";
import { AudioPanel } from "../dev/AudioPanel";
import { PttPanel } from "../dev/PttPanel";
import {
  capsuleOpen,
  commitPromptTurn,
  lastForegroundRestore,
  lastPatchStats,
  openQuickAsk,
  quickAskShortcut,
  quickAskShortcutStatus,
  quickAskShortcutWarning,
  runCoalescedStreamProbe,
  sessionProjection,
  syncProjectionSnapshot,
  toggleCapsule,
} from "./window-store";

export interface MainWindowProps {
  open: Accessor<boolean>;
  onRequestHide: () => void;
  onQuit: () => void;
}

export function MainWindow(props: MainWindowProps) {
  const composerText = signal("");
  const attachments = signal<AttachmentChipItem[]>([]);
  const dragActive = signal(false);
  // Reset transient IME composition state whenever Main open state changes (e.g. closed/hidden)
  // so reopening never leaves Enter submission blocked by a missed compositionend.
  const imeComposing = linkedSignal(() => {
    props.open();
    return false;
  });
  const statusNotice = signal<string | null>(null);

  // Pull authoritative projection snapshot whenever Main opens/reopens (recovery after hide).
  effect(() => {
    if (props.open()) {
      void Promise.resolve().then(() => syncProjectionSnapshot());
    }
  });

  cleanup(() => {
    for (const item of attachments()) {
      revokeAttachmentPreview(item);
    }
  });

  const removeAttachment = (id: string) => {
    attachments.update((list) => {
      const target = list.find((item) => item.id === id);
      if (target) revokeAttachmentPreview(target);
      return list.filter((item) => item.id !== id);
    });
  };

  const handleSend = async () => {
    if (imeComposing()) return;
    const text = composerText();
    const items = attachments();
    if (!text.trim() && items.length === 0) return;

    await commitPromptTurn(text, items, "main");
    for (const item of items) {
      revokeAttachmentPreview(item);
    }
    attachments.set([]);
    composerText.set("");
    statusNotice.set(null);
  };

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
      defaultSize={{ width: 840, height: 680 }}
    >
      <View testID="main-window-root" class="flex-1 p-5 gap-3 bg-background">
        <View class="flex-row items-center justify-between gap-2">
          <View class="gap-0.5">
            <Text class="text-foreground text-xl font-semibold">Furifuri</Text>
            <Text
              testID="main-projection-meta"
              class="text-muted-foreground text-xs"
            >
              {`rev ${sessionProjection().revision} · batches ${lastPatchStats().batches} · coalesced ${lastPatchStats().coalescedDeltas} · dropped ${sessionProjection().droppedStaleEvents}`}
            </Text>
          </View>
          <View class="flex-row gap-2">
            <View
              testID="main-toggle-capsule"
              class="px-2.5 py-1.5 rounded-md bg-secondary"
              onPress={toggleCapsule}
            >
              <Text class="text-secondary-foreground text-xs">
                {capsuleOpen() ? "Hide Capsule" : "Show Capsule"}
              </Text>
            </View>
            <View
              testID="main-open-quick-ask"
              class="px-2.5 py-1.5 rounded-md bg-secondary"
              onPress={() => {
                void openQuickAsk();
              }}
            >
              <Text class="text-secondary-foreground text-xs">
                {`QuickAsk (${quickAskShortcut()})`}
              </Text>
            </View>
            <View
              testID="main-run-stream-probe"
              class="px-2.5 py-1.5 rounded-md bg-secondary"
              onPress={() => {
                void runCoalescedStreamProbe();
              }}
            >
              <Text class="text-secondary-foreground text-xs">30Hz Probe</Text>
            </View>
            <View
              testID="main-minimize-button"
              class="px-2.5 py-1.5 rounded-md bg-secondary"
              onPress={() => Window.get("main")?.minimize()}
            >
              <Text class="text-secondary-foreground text-xs">Minimize</Text>
            </View>
            <View
              testID="main-hide-button"
              class="px-2.5 py-1.5 rounded-md bg-secondary"
              onPress={props.onRequestHide}
            >
              <Text class="text-secondary-foreground text-xs">Hide</Text>
            </View>
            <View
              testID="main-quit-button"
              class="px-2.5 py-1.5 rounded-md bg-destructive"
              onPress={props.onQuit}
            >
              <Text class="text-white text-xs">Quit</Text>
            </View>
          </View>
        </View>

        {() =>
          quickAskShortcutWarning() ? (
            <Text
              testID="main-shortcut-conflict-banner"
              class="text-amber-600 text-xs"
            >
              {quickAskShortcutWarning()}
            </Text>
          ) : (
            <Text class="text-muted-foreground text-xs">
              {`Tray-resident M0 shell · QuickAsk shortcut ${quickAskShortcut()} (${quickAskShortcutStatus()})` +
                (lastForegroundRestore()
                  ? ` · last focus restore (${lastForegroundRestore()!.reason}): ${lastForegroundRestore()!.restored ? "ok" : "skipped"}`
                  : "")}
            </Text>
          )
        }

        <FrozenMarkdownStream
          testID="main-markdown-stream"
          blocks={() => sessionProjection().blocks}
        />

        <View
          testID="main-drop-zone"
          class={
            dragActive()
              ? "p-3 rounded-lg border-2 border-primary bg-primary/5 gap-2"
              : "p-3 rounded-lg border border-border bg-card gap-2"
          }
          onFileDragEnter={() => dragActive.set(true)}
          onFileDragLeave={() => dragActive.set(false)}
          onFileDrop={(event) => {
            dragActive.set(false);
            void ingestDroppedAttachments(event).then((res) => {
              if (res.added.length > 0) {
                attachments.update((prev) => [...prev, ...res.added]);
                statusNotice.set(`Attached ${res.added.length} dropped item(s).`);
              }
              if (res.warnings.length > 0) {
                statusNotice.set(res.warnings.join(" "));
              }
            });
          }}
        >
          {() =>
            attachments().length > 0 ? (
              <AttachmentChips
                items={attachments}
                onRemove={removeAttachment}
                testIDPrefix="main-attachment"
              />
            ) : null
          }

          <View class="flex-row items-center gap-2">
            <Input
              testID="main-composer-input"
              value={composerText()}
              placeholder="Message Furifuri, paste an image, or drop files here…"
              submitBehavior="submit"
              onChange={({ value }) => composerText.set(value)}
              onCompositionChange={({ composing }) => imeComposing.set(composing)}
              onSubmit={() => {
                void handleSend();
              }}
              onPaste={(event) => {
                if (
                  event.files.length === 0 &&
                  event.tooLarge.length === 0 &&
                  event.uris.length === 0
                ) {
                  return;
                }
                void ingestPastedAttachments(event).then((res) => {
                  if (res.added.length > 0) {
                    attachments.update((prev) => [...prev, ...res.added]);
                    statusNotice.set(
                      `Stored ${res.added.length} pasted attachment(s) in BlobStore.`,
                    );
                  }
                  if (res.warnings.length > 0) {
                    statusNotice.set(res.warnings.join(" "));
                  }
                });
              }}
              class="flex-1 px-3 py-2 rounded-md border border-border bg-background text-foreground text-sm"
            />
            <View
              testID="main-send-button"
              class="px-3.5 py-2 rounded-md bg-primary"
              onPress={() => {
                void handleSend();
              }}
            >
              <Text class="text-primary-foreground text-xs font-medium">Send</Text>
            </View>
          </View>

          {() =>
            statusNotice() || imeComposing() ? (
              <Text testID="main-composer-status" class="text-muted-foreground text-[11px]">
                {imeComposing() ? "IME composing…" : statusNotice()}
              </Text>
            ) : null
          }
        </View>

        <View class="flex-row gap-3">
          <View class="flex-1">
            <PttPanel />
          </View>
          <View class="flex-1">
            <AudioPanel />
          </View>
        </View>
      </View>
    </Window>
  );
}
