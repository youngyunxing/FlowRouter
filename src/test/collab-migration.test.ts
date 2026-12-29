import { describe, expect, test } from "vitest";
import type { CollabRunRecord, Task } from "../types";
import { migrateCollabTaskOwnership } from "../utils/collabLogic";

function task(id: string, extra: Partial<Task> = {}): Task {
  return {
    id,
    projectId: "p1",
    name: id,
    prompt: id,
    agent: "claude",
    permissionMode: "full_access",
    status: "done",
    createdAt: 1,
    ...extra,
  };
}

function run(id: string, stage: string, exec: string | null, workers: string[], parallel = true): CollabRunRecord {
  return {
    runId: id,
    projectId: "p1",
    objective: "目标",
    originalPrompt: "目标",
    stage,
    statusNote: "",
    limits: { maxSubtasks: 4 },
    parallelWorkers: parallel,
    allowVerify: false,
    permissionMode: "full_access",
    executorTaskId: exec,
    workerTaskIds: workers,
    fixRoundsCompleted: 0,
    reviews: [],
    startedAt: 1,
    updatedAt: 1,
    stageStartedAt: 1,
    executorStartedAt: 1,
    usedTotalTokens: 0,
  };
}

describe("已有协同会话迁移（补齐 collabRunId/collabRole）", () => {
  test("按 run 权威清单补齐成员归属并标角色，软删除与普通任务不动；重复执行幂等", () => {
    const tasks = [
      task("normal1"),
      task("w1"), // 并行主执行器（同时在 workerTaskIds 第一个）
      task("w2"), // 并行子 Agent
      task("e1"), // 单执行器
      task("w3", { deleted: true }), // 软删除不碰
      task("orphanW", { prompt: "你是并行 Worker 之一…" }), // 不在任何 run 里的孤儿不乱编归属
    ];
    const runs = [
      run("runA", "done", "w1", ["w1", "w2"], true),
      run("runB", "executing", "e1", [], false),
      run("runC", "cancelled", null, ["w3"], true),
    ];

    const first = migrateCollabTaskOwnership(tasks, runs);
    expect(first.changedIds).toEqual(["w1", "w2", "e1"]);
    const byId = new Map(first.nextTasks.map((t) => [t.id, t]));
    expect(byId.get("w1")).toMatchObject({ collabRunId: "runA", collabRole: "executor" });
    expect(byId.get("w2")).toMatchObject({ collabRunId: "runA", collabRole: "worker" });
    expect(byId.get("e1")).toMatchObject({ collabRunId: "runB", collabRole: "executor" });
    expect(byId.get("normal1")?.collabRunId).toBeUndefined();
    expect(byId.get("w3")?.collabRunId).toBeUndefined();
    expect(byId.get("orphanW")?.collabRunId).toBeUndefined();

    // 第二次运行：无变更且元素引用完全一致（不会反复触发写盘）
    const second = migrateCollabTaskOwnership(first.nextTasks, runs);
    expect(second.changedIds).toEqual([]);
    for (let i = 0; i < first.nextTasks.length; i++) {
      expect(second.nextTasks[i]).toBe(first.nextTasks[i]);
    }
  });
});

import { COLLAB_WORKER_DETACH_AFTER_MS, isDetachedCollabWorker, upsertCollabMergeStatusNote } from "../utils/collabLogic";

describe("终态超 24h 弃用 worker 去协同归属 & 合并摘要幂等更新", () => {
  test("终态超 24h 且 worktreeDiscarded 的 worker 清标签且不再强补；executor 与未弃用成员不动；二次运行幂等", () => {
    const T0 = 1_800_000_000_000;
    const nowMs = T0 + COLLAB_WORKER_DETACH_AFTER_MS + 60_000; // T0 + 24h1m
    const r = { ...run("runDone", "done", "exec1", ["exec1", "wDetached", "wKeep"], true), updatedAt: T0 };
    const tasks = [
      task("exec1", { worktreeDiscarded: true, collabRunId: "runDone", collabRole: "executor" }),
      task("wDetached", { worktreeDiscarded: true, collabRunId: "runDone", collabRole: "worker" }),
      task("wDetachedNoTag", { worktreeDiscarded: true }), // 已无标签也不再补
      task("wKeep", { worktreeDiscarded: false }), // 未弃用 worktree 的 worker 仍保留归属
    ];

    const first = migrateCollabTaskOwnership(tasks, [r], nowMs);
    const byId = new Map(first.nextTasks.map((t) => [t.id, t]));
    expect(byId.get("exec1")).toMatchObject({ collabRunId: "runDone", collabRole: "executor" });
    expect(byId.get("wDetached")?.collabRunId).toBeUndefined();
    expect(byId.get("wDetached")?.collabRole).toBeUndefined();
    expect(byId.get("wDetachedNoTag")?.collabRunId).toBeUndefined();
    expect(byId.get("wKeep")).toMatchObject({ collabRunId: "runDone", collabRole: "worker" });
    expect(first.changedIds).toEqual(["wDetached", "wKeep"]);

    const second = migrateCollabTaskOwnership(first.nextTasks, [r], nowMs);
    expect(second.changedIds).toEqual([]);
    expect(second.nextTasks[1]).toBe(first.nextTasks[1]);

    // 未超 24h 时 wDetached 仍保留/补齐归属（阈值生效）
    const before24 = migrateCollabTaskOwnership(tasks, [r], T0 + COLLAB_WORKER_DETACH_AFTER_MS - 1_000);
    expect(before24.nextTasks[1]).toMatchObject({ collabRunId: "runDone", collabRole: "worker" });
    expect(isDetachedCollabWorker(r, tasks[1], T0 + COLLAB_WORKER_DETACH_AFTER_MS - 1_000)).toBe(false);
  });

  test("upsertCollabMergeStatusNote 替换旧合入摘要且不重复追加、保留已清理后缀", () => {
    const first = upsertCollabMergeStatusNote("Reviewer 审查通过（0 high）", "主工作区成果核对（共核对 1 项）：无文件改动 1 项。说「提交」我再自动提交");
    expect(first).toBe("Reviewer 审查通过（0 high）。主工作区成果核对（共核对 1 项）：无文件改动 1 项。说「提交」我再自动提交");

    const second = upsertCollabMergeStatusNote(
      `${first}；已清理 2 个无用 worktree（已备份）`,
      "主工作区成果核对（共核对 1 项，当前分支 HEAD abc1234）：已由子会话直接提交进当前分支 1 项。主工作区无未提交改动，无需再提交",
    );
    expect(second).toContain("已由子会话直接提交进当前分支 1 项");
    expect(second).toContain("；已清理 2 个无用 worktree（已备份）");
    expect(second).not.toContain("说「提交」我再自动提交");
    expect(second.indexOf("主工作区成果核对（")).toBe(second.lastIndexOf("主工作区成果核对（"));
  });
});
