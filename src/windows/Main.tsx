import {
  type Accessor,
  cleanup,
  effect,
  keymap,
  linkedSignal,
  openUrl,
  Scroll,
  signal,
  Text,
  untracked,
  View,
} from "nsh";
import { Input } from "nsh/base";
import { Window } from "nsh/desktop";
import {
  UiBridge,
  type JsApprovalDecisionInput,
  type JsBlockSnapshot,
} from "furifuri-native";
import {
  AttachmentChips,
  ingestDroppedAttachments,
  ingestPastedAttachments,
  revokeAttachmentPreview,
  type AttachmentChipItem,
} from "../components/AttachmentChips";
import { FrozenMarkdownStream } from "../components/FrozenMarkdownStream";
import { SettingsPanel } from "../components/SettingsPanel";
import { AudioPanel } from "../dev/AudioPanel";
import { PttPanel } from "../dev/PttPanel";
import {
  accessibilityStatus,
  activeConversationId,
  appSettings,
  audioTransports,
  captureScreenForComposer,
  formatComposerScreenCaptureError,
  classifyEscapeAction,
  clearApiKey,
  clearMemories,
  conversations,
  createConversation,
  deleteConversation,
  deleteMemory,
  devPanelOpen,
  getActiveBackgroundTasksForConversation,
  handleWindowEscape,
  interruptActiveTurn,
  isActiveTurnRunning,
  isCapsuleVisible,
  lastForegroundRestore,
  lastPatchStats,
  memories,
  modelTier,
  openQuickAsk,
  pttDiagnostics,
  quickAskShortcut,
  quickAskShortcutStatus,
  quickAskShortcutWarning,
  refreshMemories,
  refreshVoiceDiagnostics,
  renameConversation,
  requestAccessibilityPermission,
  requestScreenCapturePermission,
  resolveApproval,
  runCoalescedStreamProbe,
  saveApiKey,
  saveSettings,
  screenCaptureStatus,
  secretStatus,
  sendUserTurn,
  sessionProjection,
  settingsOpen,
  speakMessageBlock,
  speakingBlockId,
  stopSpeechOnly,
  switchConversation,
  testConnectivity,
  toggleCapsule,
  toggleModelTier,
  updateMemory,
  upsertMemory,
  voiceStatus,
} from "./window-store";

export interface MainWindowProps {
  open: Accessor<boolean>;
  onRequestHide: () => void;
  onQuit: () => void;
}

function resolvePersistedImageUrl(block: JsBlockSnapshot): string | null {
  const blobId = block.meta?.blobId;
  if (!blobId) return null;
  try {
    return UiBridge.getBlobMeta(blobId)?.fileUrl ?? null;
  } catch {
    return null;
  }
}

function WindowEscapeInterrupt(props: {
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
  const capturingScreen = signal(false);
  const statusNotice = signal<string | null>(null);

  const renamingConversationId = signal<string | null>(null);
  const renameDraft = signal("");

  const turnActive = () => isActiveTurnRunning(sessionProjection());
  const escapeActive = () =>
    classifyEscapeAction(sessionProjection(), speakingBlockId()) !== "fallback" ||
    settingsOpen();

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
        const dims =
          res.width && res.height ? ` (${res.width}×${res.height})` : "";
        statusNotice.set(`已附带当前屏幕截图${dims}（BlobStore 内容寻址，零 Base64）。`);
      } else {
        statusNotice.set(formatComposerScreenCaptureError(res));
      }
    } catch (err) {
      statusNotice.set(`截屏失败: ${String(err)}`);
    } finally {
      capturingScreen.set(false);
    }
  };

  const handleSend = async () => {
    if (imeComposing()) return;
    const text = composerText();
    const items = attachments();
    if (!text.trim() && items.length === 0) return;

    try {
      await sendUserTurn({
        text,
        attachments: items,
        provenance: "user_typed",
      });
      for (const item of items) {
        revokeAttachmentPreview(item);
      }
      attachments.set([]);
      composerText.set("");
      statusNotice.set(null);
    } catch (err) {
      statusNotice.set(`Failed to send message: ${String(err)}`);
    }
  };

  const handleResolveApproval = async (decision: JsApprovalDecisionInput) => {
    try {
      await resolveApproval(decision);
    } catch (err) {
      statusNotice.set(`Failed to resolve approval: ${String(err)}`);
    }
  };

  const handleOpenLink = (href: string) => {
    if (!href) return;
    void openUrl(href).catch(() => {
      statusNotice.set(`Could not open external link: ${href}`);
    });
  };

  const handleCreateConversation = async () => {
    try {
      await createConversation();
      renamingConversationId.set(null);
      settingsOpen.set(false);
    } catch (err) {
      statusNotice.set(`Failed to create conversation: ${String(err)}`);
    }
  };

  const handleSwitchConversation = async (id: string) => {
    try {
      await switchConversation(id);
      renamingConversationId.set(null);
      settingsOpen.set(false);
    } catch (err) {
      statusNotice.set(`Failed to switch conversation: ${String(err)}`);
    }
  };

  const startRename = (id: string, currentTitle: string) => {
    renamingConversationId.set(id);
    renameDraft.set(currentTitle);
  };

  const commitRename = async (id: string) => {
    const nextTitle = renameDraft().trim();
    if (!nextTitle) {
      renamingConversationId.set(null);
      return;
    }
    try {
      await renameConversation(id, nextTitle);
      renamingConversationId.set(null);
    } catch (err) {
      statusNotice.set(`Failed to rename conversation: ${String(err)}`);
    }
  };

  const handleDeleteConversation = async (id: string) => {
    try {
      await deleteConversation(id);
      if (renamingConversationId() === id) {
        renamingConversationId.set(null);
      }
    } catch (err) {
      statusNotice.set(`Failed to delete conversation: ${String(err)}`);
    }
  };

  const activeTitle = () => {
    const id = activeConversationId();
    const match = conversations().find((c) => c.id === id);
    return match?.title || "Furifuri";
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
        if (!open && untracked(props.open)) props.onRequestHide();
      }}
      defaultSize={{ width: 1020, height: 720 }}
    >
      <WindowEscapeInterrupt
        active={escapeActive}
        onInterrupt={() => {
          void handleWindowEscape({
            onFallback: () => {
              if (settingsOpen()) {
                settingsOpen.set(false);
              }
            },
          });
        }}
      />
      <View testID="main-window-root" class="flex-1 flex-row bg-background">
        {/* Left Conversation Sidebar */}
        <View
          testID="main-sidebar"
          class="w-[240px] border-r border-border bg-card/60 p-3 gap-2.5"
        >
          <View class="flex-row items-center justify-between gap-2">
            <Text class="text-foreground text-sm font-semibold">Conversations</Text>
            <View
              testID="main-new-chat-button"
              class="px-2.5 py-1 rounded-md bg-primary"
              onPress={() => {
                void handleCreateConversation();
              }}
            >
              <Text class="text-primary-foreground text-xs font-medium">+ New Chat</Text>
            </View>
          </View>

          <Scroll testID="main-conversation-list" class="flex-1">
            <View class="gap-1.5">
              {() => {
                const list = conversations();
                const currentId = activeConversationId();
                const editingId = renamingConversationId();

                if (list.length === 0) {
                  return (
                    <Text class="text-muted-foreground text-xs px-1 py-2">
                      No conversations yet.
                    </Text>
                  );
                }

                return list.map((conv) => {
                  const isActive = conv.id === currentId;
                  const isEditing = editingId === conv.id;

                  if (isEditing) {
                    return (
                      <View
                        testID={`conv-rename-row-${conv.id}`}
                        class="p-2 rounded-md border border-primary bg-background gap-1.5"
                      >
                        <Input
                          testID={`conv-rename-input-${conv.id}`}
                          value={renameDraft()}
                          autoFocus={true}
                          submitBehavior="submit"
                          onChange={({ value }) => renameDraft.set(value)}
                          onSubmit={() => {
                            void commitRename(conv.id);
                          }}
                          class="px-2 py-1 rounded border border-border bg-card text-foreground text-xs"
                        />
                        <View class="flex-row items-center gap-1.5">
                          <View
                            testID={`conv-rename-save-${conv.id}`}
                            class="px-2 py-0.5 rounded bg-primary"
                            onPress={() => {
                              void commitRename(conv.id);
                            }}
                          >
                            <Text class="text-primary-foreground text-[11px]">Save</Text>
                          </View>
                          <View
                            testID={`conv-rename-cancel-${conv.id}`}
                            class="px-2 py-0.5 rounded bg-secondary"
                            onPress={() => renamingConversationId.set(null)}
                          >
                            <Text class="text-secondary-foreground text-[11px]">Cancel</Text>
                          </View>
                        </View>
                      </View>
                    );
                  }

                  return (
                    <View
                      testID={`conv-item-${conv.id}`}
                      class={
                        isActive
                          ? "p-2 rounded-md border border-primary/50 bg-primary/10 gap-1"
                          : "p-2 rounded-md border border-border/60 bg-background/70 gap-1"
                      }
                      onPress={() => {
                        void handleSwitchConversation(conv.id);
                      }}
                    >
                      <View class="flex-row items-center justify-between gap-1">
                        <Text
                          testID={`conv-title-${conv.id}`}
                          class={
                            isActive
                              ? "text-foreground text-xs font-semibold flex-1"
                              : "text-foreground text-xs font-medium flex-1"
                          }
                          style={{ numberOfLines: 1 }}
                        >
                          {conv.title}
                        </Text>
                        <Text class="text-muted-foreground text-[10px] font-mono">
                          {`${conv.turnCount}t`}
                        </Text>
                      </View>

                      {conv.previewText ? (
                        <Text
                          testID={`conv-preview-${conv.id}`}
                          class="text-muted-foreground text-[11px]"
                          style={{ numberOfLines: 1 }}
                        >
                          {conv.previewText}
                        </Text>
                      ) : null}

                      <View class="flex-row items-center gap-1.5 pt-0.5">
                        <View
                          testID={`conv-rename-${conv.id}`}
                          class="px-1.5 py-0.5 rounded bg-secondary"
                          onPress={() => startRename(conv.id, conv.title)}
                        >
                          <Text class="text-secondary-foreground text-[10px]">Rename</Text>
                        </View>
                        <View
                          testID={`conv-delete-${conv.id}`}
                          class="px-1.5 py-0.5 rounded bg-destructive/15"
                          onPress={() => {
                            void handleDeleteConversation(conv.id);
                          }}
                        >
                          <Text class="text-destructive text-[10px]">Delete</Text>
                        </View>
                      </View>
                    </View>
                  );
                });
              }}
            </View>
          </Scroll>
        </View>

        {/* Main Conversation / Settings Column */}
        <View class="flex-1 p-4 gap-3">
          <View class="flex-row items-center justify-between gap-2">
            <View class="gap-0.5 flex-1">
              <Text
                testID="main-active-title"
                class="text-foreground text-lg font-semibold"
                style={{ numberOfLines: 1 }}
              >
                {settingsOpen() ? "Settings" : activeTitle()}
              </Text>
              <Text
                testID="main-projection-meta"
                class="text-muted-foreground text-xs"
              >
                {`rev ${sessionProjection().revision} · batches ${lastPatchStats().batches} · coalesced ${lastPatchStats().coalescedDeltas} · dropped ${sessionProjection().droppedStaleEvents}`}
              </Text>
            </View>

            <View class="flex-row flex-wrap items-center gap-1.5">
              <View
                testID="main-model-tier-toggle"
                class={
                  modelTier() === "pro"
                    ? "px-2.5 py-1.5 rounded-md bg-violet-500/15 border border-violet-500/40"
                    : "px-2.5 py-1.5 rounded-md bg-secondary border border-border"
                }
                onPress={() => {
                  void toggleModelTier().catch((err) => {
                    statusNotice.set(`Failed to switch model tier: ${String(err)}`);
                  });
                }}
              >
                <Text
                  testID="main-model-tier-label"
                  class={
                    modelTier() === "pro"
                      ? "text-violet-600 text-xs font-semibold"
                      : "text-secondary-foreground text-xs font-medium"
                  }
                >
                  {modelTier() === "pro" ? "Pro" : "Fast"}
                </Text>
              </View>
              <View
                testID="main-toggle-settings"
                class={
                  settingsOpen()
                    ? "px-2.5 py-1.5 rounded-md bg-primary"
                    : "px-2.5 py-1.5 rounded-md bg-secondary"
                }
                onPress={() => {
                  const nextOpen = !settingsOpen();
                  settingsOpen.set(nextOpen);
                  if (nextOpen) {
                    void refreshVoiceDiagnostics();
                    void refreshMemories();
                  }
                }}
              >
                <Text
                  class={
                    settingsOpen()
                      ? "text-primary-foreground text-xs font-medium"
                      : "text-secondary-foreground text-xs"
                  }
                >
                  {settingsOpen() ? "Back to Chat" : "Settings"}
                </Text>
              </View>
              <View
                testID="main-toggle-capsule"
                class="px-2.5 py-1.5 rounded-md bg-secondary"
                onPress={toggleCapsule}
              >
                <Text class="text-secondary-foreground text-xs">
                  {isCapsuleVisible() ? "Hide Capsule" : "Show Capsule"}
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
                testID="main-toggle-dev"
                class={
                  devPanelOpen()
                    ? "px-2.5 py-1.5 rounded-md bg-primary"
                    : "px-2.5 py-1.5 rounded-md bg-secondary"
                }
                onPress={() => devPanelOpen.update((prev) => !prev)}
              >
                <Text
                  class={
                    devPanelOpen()
                      ? "text-primary-foreground text-xs font-medium"
                      : "text-secondary-foreground text-xs"
                  }
                >
                  {devPanelOpen() ? "Hide Dev" : "Dev"}
                </Text>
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
                {`QuickAsk ${quickAskShortcut()} (${quickAskShortcutStatus()}) · safety: ${appSettings().outputSafetyMode}` +
                  (lastForegroundRestore()
                    ? ` · last focus restore (${lastForegroundRestore()!.reason}): ${lastForegroundRestore()!.restored ? "ok" : "skipped"}`
                    : "")}
              </Text>
            )
          }

          {() =>
            settingsOpen() ? (
              <SettingsPanel
                testID="main-settings-panel"
                settings={appSettings}
                secretStatus={secretStatus}
                voiceStatus={voiceStatus}
                audioTransports={audioTransports}
                pttDiagnostics={pttDiagnostics}
                screenCaptureStatus={screenCaptureStatus}
                accessibilityStatus={accessibilityStatus}
                memories={memories}
                onRefreshMemories={refreshMemories}
                onUpsertMemory={upsertMemory}
                onUpdateMemory={updateMemory}
                onDeleteMemory={deleteMemory}
                onClearMemories={clearMemories}
                onRequestScreenCapturePermission={requestScreenCapturePermission}
                onRequestAccessibilityPermission={requestAccessibilityPermission}
                onRefreshDiagnostics={refreshVoiceDiagnostics}
                onSaveSettings={saveSettings}
                onSaveApiKey={saveApiKey}
                onClearApiKey={clearApiKey}
                onTestConnectivity={testConnectivity}
              />
            ) : (
              <View class="flex-1 gap-3">
                {() => {
                  const activeTasks = getActiveBackgroundTasksForConversation(
                    sessionProjection(),
                  );
                  if (activeTasks.length === 0) return null;
                  const formatBgStatus = (status: string): string => {
                    switch (status.toLowerCase()) {
                      case "queued":
                        return "排队中";
                      case "awaiting_approval":
                        return "待确认";
                      case "running":
                      default:
                        return "执行中";
                    }
                  };
                  return (
                    <View
                      testID="main-background-tasks-bar"
                      class="px-3 py-2 rounded-lg border border-violet-500/30 bg-violet-500/10 flex-row flex-wrap items-center gap-2"
                    >
                      <View class="flex-row items-center gap-1.5">
                        <View class="w-2 h-2 rounded-full bg-violet-500" />
                        <Text
                          testID="main-background-tasks-count"
                          class="text-violet-600 text-xs font-semibold"
                        >
                          {`后台任务 · ${activeTasks.length} 项进行中`}
                        </Text>
                      </View>
                      {activeTasks.map((task) => (
                        <View
                          testID={`main-bg-task-${task.taskId}`}
                          class="px-2 py-0.5 rounded-full bg-background/85 border border-violet-500/30 flex-row items-center gap-1.5"
                        >
                          <Text
                            class="text-foreground text-[11px] font-medium"
                            style={{ numberOfLines: 1 }}
                          >
                            {task.label}
                          </Text>
                          <Text class="text-violet-600 text-[10px]">
                            {`${formatBgStatus(task.status)}${task.requiresGui ? " · GUI" : ""}`}
                          </Text>
                        </View>
                      ))}
                    </View>
                  );
                }}

                <FrozenMarkdownStream
                  testID="main-markdown-stream"
                  blocks={() => sessionProjection().blocks}
                  conversationId={() => sessionProjection().conversationId}
                  epoch={() => sessionProjection().epoch}
                  onResolveApproval={handleResolveApproval}
                  onOpenLink={handleOpenLink}
                  resolveImageUrl={resolvePersistedImageUrl}
                  speakingBlockId={speakingBlockId}
                  onSpeakBlock={(blockId, text) => {
                    void speakMessageBlock(blockId, text);
                  }}
                  onStopSpeech={() => {
                    void stopSpeechOnly();
                  }}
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
                      testID="main-attach-screen-button"
                      class={
                        capturingScreen()
                          ? "px-2.5 py-2 rounded-md bg-secondary/60 border border-border"
                          : "px-2.5 py-2 rounded-md bg-secondary border border-border"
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
                          testID="main-stop-button"
                          class="px-3.5 py-2 rounded-md bg-destructive"
                          onPress={() => {
                            void interruptActiveTurn("user_cancel");
                          }}
                        >
                          <Text class="text-white text-xs font-medium">Stop</Text>
                        </View>
                      ) : null
                    }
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
                    statusNotice() || imeComposing() || turnActive() ? (
                      <Text
                        testID="main-composer-status"
                        class="text-muted-foreground text-[11px]"
                      >
                        {imeComposing()
                          ? "IME composing…"
                          : statusNotice() || "Generating… press Esc or Stop to interrupt"}
                      </Text>
                    ) : null
                  }
                </View>
              </View>
            )
          }

          {/* Collapsible Dev Diagnostics Drawer (PTT / Audio / 30Hz Probe) */}
          {() =>
            devPanelOpen() ? (
              <View
                testID="main-dev-drawer"
                class="p-3 rounded-lg border border-border bg-card/80 gap-2.5"
              >
                <View class="flex-row items-center justify-between">
                  <Text class="text-foreground text-xs font-semibold">
                    Developer Diagnostics
                  </Text>
                  <View
                    testID="main-run-stream-probe"
                    class="px-2.5 py-1 rounded-md bg-secondary"
                    onPress={() => {
                      void runCoalescedStreamProbe();
                    }}
                  >
                    <Text class="text-secondary-foreground text-xs">30Hz Probe</Text>
                  </View>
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
            ) : null
          }
        </View>
      </View>
    </Window>
  );
}
