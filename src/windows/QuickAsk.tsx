import {
  type Accessor,
  cleanup,
  effect,
  keymap,
  linkedSignal,
  signal,
  Text,
  untracked,
  View,
} from "nsh";
import { Input } from "nsh/base";
import { GlobalShortcut, Window } from "nsh/desktop";
import {
  AttachmentChips,
  ingestDroppedAttachments,
  ingestPastedAttachments,
  revokeAttachmentPreview,
  type AttachmentChipItem,
} from "../components/AttachmentChips";
import {
  QUICK_ASK_SHORTCUT_CANDIDATES,
  captureScreenForComposer,
  formatComposerScreenCaptureError,
  capturedForeground,
  classifyEscapeAction,
  closeQuickAsk,
  handleWindowEscape,
  interruptActiveTurn,
  isActiveTurnRunning,
  openCapsule,
  quickAskOpen,
  quickAskShortcut,
  quickAskShortcutStatus,
  quickAskShortcutWarning,
  sendUserTurn,
  sessionProjection,
  setQuickAskShortcut,
  speakingBlockId,
  toggleQuickAsk,
} from "./window-store";

export interface QuickAskWindowProps {
  onOpenMain?: () => void;
}

/**
 * L1.5 QuickAsk Spotlight-style popup window.
 *
 * - Captures foreground context before opening and restores focus via `UiBridge.restoreForeground`
 *   whenever closed by blur, `Esc`, cancel, or submission.
 * - Registers a configurable global shortcut (default `mod+shift+k`, never hijacking `alt+space`)
 *   and displays a conflict prompt when another app holds the keystroke.
 * - Submits text + `BlobStore` image/file attachment chips + foreground context directly to
 *   `AgentBridge.sendTurn(...)`, surfacing live progress in `Capsule` when `Main` is hidden.
 * - Supports `Esc` and a Stop button to interrupt an active turn during generation.
 */
function QuickAskEscapeInterrupt(props: {
  active: Accessor<boolean>;
  onInterrupt: () => void;
}) {
  effect(() => {
    if (!props.active()) return;
    return keymap.bind(
      "escape",
      () => {
        if (props.active()) {
          props.onInterrupt();
        }
      },
      { when: "always", scope: "window" },
    );
  });
  return null;
}

export function QuickAskWindow(props: QuickAskWindowProps) {
  const inputText = signal("");
  const attachments = signal<AttachmentChipItem[]>([]);
  const dragActive = signal(false);
  const capturingScreen = signal(false);
  const notice = signal<string | null>(null);
  // Reset transient IME composition state whenever QuickAsk open state changes (e.g. closed/hidden)
  // so reopening never leaves Enter submission permanently blocked by a missed compositionend.
  const imeComposing = linkedSignal(() => {
    quickAskOpen();
    return false;
  });

  const turnActive = () => isActiveTurnRunning(sessionProjection());
  const escapeInterceptActive = () =>
    classifyEscapeAction(sessionProjection(), speakingBlockId()) !== "fallback";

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

  const handleAttachScreen = async () => {
    if (capturingScreen()) return;
    capturingScreen.set(true);
    try {
      const res = await captureScreenForComposer();
      if (res.ok && res.blobId) {
        const chip: AttachmentChipItem = {
          id: `screen-${res.blobId.slice(0, 12)}-${Date.now().toString(36)}`,
          kind: "image",
          name: "screen-capture.jpg",
          mime: res.mime ?? "image/jpeg",
          byteLen: res.byteLen ?? 0,
          blobId: res.blobId,
          previewUrl: res.fileUrl ?? undefined,
          width: res.width ?? null,
          height: res.height ?? null,
          source: "screen",
        };
        attachments.update((prev) => [...prev, chip]);
        notice.set(null);
      } else {
        notice.set(formatComposerScreenCaptureError(res));
      }
    } catch (err) {
      notice.set(`截屏失败: ${String(err)}`);
    } finally {
      capturingScreen.set(false);
    }
  };

  const handleSubmit = async () => {
    if (imeComposing()) return;
    const text = inputText();
    const items = attachments();
    if (!text.trim() && items.length === 0) return;

    const mainVisible = Boolean(Window.get("main")?.state()?.visible);
    try {
      await sendUserTurn({
        text,
        attachments: items,
        provenance: "quick_ask",
        foreground: capturedForeground(),
      });
      clearDraft();
      await closeQuickAsk("submit");
      if (!mainVisible) {
        openCapsule(text.trim() || `${items.length} attachment(s)`, "thinking");
      }
    } catch (err) {
      notice.set(`Failed to send turn: ${String(err)}`);
    }
  };

  const handleOpenMain = () => {
    quickAskOpen.set(false);
    props.onOpenMain?.();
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
    void setQuickAskShortcut(next);
  };

  return (
    <Window
      id="quick-ask"
      kind="popup"
      title="Furifuri QuickAsk"
      open={quickAskOpen()}
      closeOnBlur={true}
      closeOnEscape={!escapeInterceptActive()}
      backdrop="popover"
      defaultSize={{ width: 560, height: 236 }}
      defaultPosition="center"
      onOpenChange={({ open, reason }) => {
        if (!open && untracked(quickAskOpen)) {
          void closeQuickAsk(reason);
        }
      }}
    >
      <QuickAskEscapeInterrupt
        active={escapeInterceptActive}
        onInterrupt={() => {
          void handleWindowEscape();
        }}
      />
      <View
        testID="quick-ask-window-root"
        class={
          dragActive()
            ? "flex-1 p-4 gap-3 bg-background border-2 border-primary rounded-xl"
            : "flex-1 p-4 gap-3 bg-background border border-border rounded-xl"
        }
        onFileDragEnter={() => dragActive.set(true)}
        onFileDragLeave={() => dragActive.set(false)}
        onFileDrop={(event) => {
          dragActive.set(false);
          void ingestDroppedAttachments(event).then((res) => {
            if (res.added.length > 0) {
              attachments.update((prev) => [...prev, ...res.added]);
            }
            if (res.warnings.length > 0) {
              notice.set(res.warnings.join(" "));
            }
          });
        }}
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
            {() =>
              props.onOpenMain ? (
                <View
                  testID="quick-ask-open-main"
                  class="px-2 py-0.5 rounded bg-secondary"
                  onPress={handleOpenMain}
                >
                  <Text class="text-secondary-foreground text-[11px]">Main</Text>
                </View>
              ) : null
            }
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
          placeholder="Ask Furifuri anything, paste an image, or drop files…"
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

        <View class="flex-row items-center justify-between gap-2">
          <Text class="text-muted-foreground text-[11px]">
            {imeComposing()
              ? "IME composing…"
              : turnActive()
                ? "Generating… press Esc or Stop to interrupt"
                : "Esc or blur restores previous window focus"}
          </Text>
          <View class="flex-row items-center gap-1.5">
            <View
              testID="quick-ask-attach-screen-button"
              class={
                capturingScreen()
                  ? "px-2.5 py-1 rounded-md bg-secondary/60 border border-border"
                  : "px-2.5 py-1 rounded-md bg-secondary border border-border"
              }
              onPress={() => {
                void handleAttachScreen();
              }}
            >
              <Text class="text-secondary-foreground text-xs font-medium">
                {capturingScreen() ? "截屏中…" : "附带当前屏幕"}
              </Text>
            </View>
            {() =>
              turnActive() ? (
                <View
                  testID="quick-ask-stop-button"
                  class="px-3 py-1 rounded-md bg-destructive"
                  onPress={() => {
                    void interruptActiveTurn("user_cancel");
                  }}
                >
                  <Text class="text-white text-xs font-medium">Stop</Text>
                </View>
              ) : null
            }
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
      </View>
    </Window>
  );
}
