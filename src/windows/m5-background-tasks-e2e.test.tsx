import { expect, test } from "nsh/test";
import {
  UiBridge,
  type JsBackgroundTaskSnapshot,
  type JsSessionProjection,
} from "furifuri-native";
import {
  applyClientPatchBatch,
  emptyProjection,
  getActiveBackgroundTasksForConversation,
} from "./window-store";

function makeTask(
  taskId: string,
  status: string,
  extra?: Partial<JsBackgroundTaskSnapshot>,
): JsBackgroundTaskSnapshot {
  return {
    taskId,
    callId: `call-${taskId}`,
    label: `Task ${taskId}`,
    goal: `Goal for ${taskId}`,
    requiresGui: false,
    status,
    summary: null,
    error: null,
    startedAtMs: 1000,
    finishedAtMs: null,
    ...extra,
  };
}

for (const platform of ["macos", "windows"] as const) {
  test(`[${platform}] M5-PR2a BackgroundTasks projection syncs Rust <-> QuickJS transitions and enforces bounded 20-item retention`, () => {
    const initial = UiBridge.resetSession();
    expect(initial.backgroundTasks ?? []).toEqual([]);

    let client: JsSessionProjection = {
      ...emptyProjection(initial.maxBlocks),
      conversationId: initial.conversationId ?? "",
      epoch: initial.epoch ?? 0,
      revision: initial.revision,
    };

    // 1. State transitions: queued -> running -> awaiting_approval -> completed
    const transitions = [
      { seq: 1, task: makeTask("bg-a", "queued", { requiresGui: true }) },
      { seq: 2, task: makeTask("bg-a", "running", { requiresGui: true }) },
      { seq: 3, task: makeTask("bg-a", "awaiting_approval", { requiresGui: true }) },
      {
        seq: 4,
        task: makeTask("bg-a", "completed", {
          requiresGui: true,
          summary: "已打开计算器并完成计算",
          finishedAtMs: 2500,
        }),
      },
      {
        seq: 5,
        task: makeTask("bg-b", "running", { requiresGui: false }),
      },
      {
        seq: 6,
        task: makeTask("bg-c", "failed", {
          error: "timeout",
          summary: "后台任务失败",
          finishedAtMs: 2600,
        }),
      },
      {
        seq: 7,
        task: makeTask("bg-d", "cancelled", {
          summary: "已取消",
          finishedAtMs: 2700,
        }),
      },
    ];

    for (const step of transitions) {
      const res = UiBridge.ingestEvent(
        {
          eventType: "background_task_updated",
          turnId: step.task.taskId,
          seq: step.seq,
          backgroundTask: step.task,
        },
        100 + step.seq,
      );
      expect(res.accepted).toBe(true);
    }

    const batch1 = UiBridge.flushPatches(200);
    expect(batch1).not.toBeNull();
    // bg-a's 4 transitions coalesced into 1 op + bg-b + bg-c + bg-d = 4 ops.
    expect(batch1!.ops.length).toBe(4);

    const next1 = applyClientPatchBatch(client, batch1!);
    expect(next1).not.toBeNull();
    client = next1!;

    const rustSnap1 = UiBridge.getSnapshot();
    expect(client.revision).toBe(rustSnap1.revision);
    expect(client.backgroundTasks).toEqual(rustSnap1.backgroundTasks);
    expect(client.backgroundTasks?.length).toBe(4);
    expect(client.backgroundTasks?.find((t) => t.taskId === "bg-a")?.status).toBe("completed");
    expect(client.backgroundTasks?.find((t) => t.taskId === "bg-b")?.status).toBe("running");
    expect(client.backgroundTasks?.find((t) => t.taskId === "bg-c")?.status).toBe("failed");
    expect(client.backgroundTasks?.find((t) => t.taskId === "bg-d")?.status).toBe("cancelled");

    // 2. Push 20 more completed tasks -> bounded at 20 total, preserving active `bg-b` and
    // evicting oldest terminal entries (`bg-a`, `bg-c`, `bg-d`, `done-0`).
    let seq = 10;
    for (let i = 0; i < 20; i += 1) {
      seq += 1;
      const id = `done-${i}`;
      const res = UiBridge.ingestEvent(
        {
          eventType: "background_task_updated",
          turnId: id,
          seq,
          backgroundTask: makeTask(id, "completed", {
            summary: `ok-${i}`,
            finishedAtMs: 3000 + i,
          }),
        },
        300 + i,
      );
      expect(res.accepted).toBe(true);
    }

    const batch2 = UiBridge.flushPatches(500);
    expect(batch2).not.toBeNull();
    const next2 = applyClientPatchBatch(client, batch2!);
    expect(next2).not.toBeNull();
    client = next2!;

    const rustSnap2 = UiBridge.getSnapshot();
    expect(client.backgroundTasks).toEqual(rustSnap2.backgroundTasks);
    expect(client.backgroundTasks?.length).toBe(20);
    expect(client.backgroundTasks?.some((t) => t.taskId === "bg-b")).toBe(true);
    expect(client.backgroundTasks?.some((t) => t.taskId === "bg-a")).toBe(false);
    expect(client.backgroundTasks?.some((t) => t.taskId === "done-19")).toBe(true);

    // M5-PR3 Follow-up-2: empty active conversationId MUST fail-closed (never leak unattributed/foreign tasks).
    const emptyConvTasks = getActiveBackgroundTasksForConversation({
      ...emptyProjection(),
      conversationId: "",
      backgroundTasks: [
        makeTask("bg-empty-conv", "running", { conversationId: "" }),
        makeTask("bg-foreign-conv", "running", { conversationId: "conv-1" }),
      ],
    });
    expect(emptyConvTasks).toEqual([]);
  });
}
