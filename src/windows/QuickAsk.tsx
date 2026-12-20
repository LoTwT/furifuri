import { cleanup, effect, linkedSignal, signal, Text, View } from "nsh";
import { Input } from "nsh/base";
import { GlobalShortcut, Window } from "nsh/desktop";
import {
  AttachmentChips,
  ingestPastedAttachments,
  revokeAttachmentPreview,
  type AttachmentChipItem,
} from "../components/AttachmentChips";
import {
  QUICK_ASK_SHORTCUT_CANDIDATES,
  capturedForeground,
  closeQuickAsk,
  commitPromptTurn,
  quickAskOpen,
  quickAskShortcut,
  quickAskShortcutStatus,
  quickAskShortcutWarning,
  toggleQuickAsk,
} from "./window-store";

/**
 * L1.5 QuickAsk Spotlight-style popup window.
 *
 * - Captures foreground context before opening and restores focus via `UiBridge.restoreForeground`
 *   whenever closed by blur, `Esc`, cancel, or submission.
 * - Registers a configurable global shortcut (default `mod+shift+k`, never hijacking `alt+space`)
 *   and displays a conflict prompt when another app holds the keystroke.
 * - Supports text + image paste (`BlobStore` chips, zero Base64 in QuickJS state).
 */
export function QuickAskWindow() {
  const inputText = signal("");
  const attachments = signal<AttachmentChipItem[]>([]);
  const notice = signal<string | null>(null);
  // Reset transient IME composition state whenever QuickAsk open state changes (e.g. closed/hidden)
  // so reopening never leaves Enter submission permanently blocked by a missed compositionend.
  const imeComposing = linkedSignal(() => {
    quickAskOpen();
    return false;
  });

  // Register configurable global shortcut with explicit conflict detection.
  effect(() => {
    const shortcut = quickAskShortcut();
    let cancelled = false;

    Promise.resolve()
      .then(() =>
        GlobalShortcut.register(shortcut, () => {
          void toggleQuickAsk();
        }),
      )
      .then((taken) => {
        if (cancelled) return;
        if (taken) {
          quickAskShortcutStatus.set("registered");
          quickAskShortcutWarning.set(null);
        } else {
          quickAskShortcutStatus.set("conflict");
          quickAskShortcutWarning.set(
            `Global shortcut "${shortcut}" is unavailable or held by another app. Pick an alternate keystroke or open QuickAsk from Main.`,
          );
        }
      })
      .catch(() => {
        if (cancelled) return;
        quickAskShortcutStatus.set("unavailable");
        quickAskShortcutWarning.set(
          `Global shortcut "${shortcut}" could not be registered on this host.`,
        );
      });

    return () => {
      cancelled = true;
      GlobalShortcut.unregister(shortcut);
    };
  });

  cleanup(() => {
    for (const item of attachments()) {
      revokeAttachmentPreview(item);
    }
  });

  const clearDraft = () => {
    for (const item of attachments()) {
      revokeAttachmentPreview(item);
    }
    attachments.set([]);
    inputText.set("");
    notice.set(null);
    imeComposing.set(false);
  };

  const removeAttachment = (id: string) => {
    attachments.update((list) => {
      const target = list.find((item) => item.id === id);
      if (target) revokeAttachmentPreview(target);
      return list.filter((item) => item.id !== id);
    });
  };

  const handleSubmit = async () => {
    if (imeComposing()) return;
    const text = inputText();
    const items = attachments();
    if (!text.trim() && items.length === 0) return;

    await commitPromptTurn(text, items, "quick-ask");
    clearDraft();
    await closeQuickAsk("submit");
  };

  const foregroundLabel = () => {
    const ctx = capturedForeground();
    if (!ctx) return "No foreground context captured";
    if (ctx.appName && ctx.windowTitle) return `${ctx.appName} — ${ctx.windowTitle}`;
    if (ctx.appName) return ctx.appName;
    if (ctx.windowTitle) return ctx.windowTitle;
    return ctx.handleToken ? `Window (${ctx.handleToken})` : "Foreground captured";
  };

  const cycleShortcut = () => {
    const idx = QUICK_ASK_SHORTCUT_CANDIDATES.indexOf(
      quickAskShortcut() as (typeof QUICK_ASK_SHORTCUT_CANDIDATES)[number],
    );
    const next =
      QUICK_ASK_SHORTCUT_CANDIDATES[(idx + 1) % QUICK_ASK_SHORTCUT_CANDIDATES.length];
    quickAskShortcutStatus.set("pending");
    quickAskShortcutWarning.set(null);
    quickAskShortcut.set(next);
  };

  return (
    <Window
      id="quick-ask"
      kind="popup"
      title="Furifuri QuickAsk"
      open={quickAskOpen()}
      closeOnBlur={true}
      closeOnEscape={true}
      backdrop="popover"
      defaultSize={{ width: 560, height: 220 }}
      defaultPosition="center"
      onOpenChange={({ open, reason }) => {
        if (!open) {
          void closeQuickAsk(reason);
        }
      }}
    >
      <View
        testID="quick-ask-window-root"
        class="flex-1 p-4 gap-3 bg-background border border-border rounded-xl"
      >
        <View class="flex-row items-center justify-between gap-2">
          <View class="flex-row items-center gap-2 flex-1">
            <Text class="text-foreground text-sm font-semibold">QuickAsk</Text>
            <Text
              testID="quick-ask-foreground-badge"
              class="text-muted-foreground text-xs"
              style={{ numberOfLines: 1 }}
            >
              {`From: ${foregroundLabel()}`}
            </Text>
          </View>
          <View class="flex-row items-center gap-1.5">
            <View
              testID="quick-ask-shortcut-cycle"
              class="px-2 py-0.5 rounded bg-secondary"
              onPress={cycleShortcut}
            >
              <Text class="text-secondary-foreground text-[11px]">
                {`${quickAskShortcut()} (${quickAskShortcutStatus()})`}
              </Text>
            </View>
            <View
              testID="quick-ask-close-button"
              class="px-2 py-0.5 rounded bg-secondary"
              onPress={() => {
                void closeQuickAsk("cancel");
              }}
            >
              <Text class="text-secondary-foreground text-xs">Esc</Text>
            </View>
          </View>
        </View>

        {() =>
          quickAskShortcutWarning() ? (
            <Text
              testID="quick-ask-shortcut-warning"
              class="text-amber-600 text-xs"
            >
              {quickAskShortcutWarning()}
            </Text>
          ) : null
        }

        <Input
          testID="quick-ask-input"
          value={inputText()}
          placeholder="Ask Furifuri anything, or paste an image…"
          autoFocus={true}
          submitBehavior="submit"
          onChange={({ value }) => inputText.set(value)}
          onCompositionChange={({ composing }) => imeComposing.set(composing)}
          onSubmit={() => {
            void handleSubmit();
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
              }
              if (res.warnings.length > 0) {
                notice.set(res.warnings.join(" "));
              }
            });
          }}
          class="px-3 py-2 rounded-lg border border-border bg-card text-foreground text-sm"
        />

        {() =>
          attachments().length > 0 ? (
            <AttachmentChips
              items={attachments}
              onRemove={removeAttachment}
              testIDPrefix="quick-ask-attachment"
            />
          ) : null
        }

        {() =>
          notice() ? (
            <Text testID="quick-ask-notice" class="text-amber-600 text-xs">
              {notice()}
            </Text>
          ) : null
        }

        <View class="flex-row items-center justify-between">
          <Text class="text-muted-foreground text-[11px]">
            {imeComposing()
              ? "IME composing…"
              : "Esc or blur restores previous window focus"}
          </Text>
          <View
            testID="quick-ask-submit-button"
            class="px-3 py-1 rounded-md bg-primary"
            onPress={() => {
              void handleSubmit();
            }}
          >
            <Text class="text-primary-foreground text-xs font-medium">Send</Text>
          </View>
        </View>
      </View>
    </Window>
  );
}
