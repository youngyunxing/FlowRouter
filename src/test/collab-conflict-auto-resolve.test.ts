import { describe, expect, test, vi } from "vitest";
import type { CollabRunRecord, Task } from "../types";
import { makeInitialRunRecord, buildConflictValueScreenPrompt } from "../utils/collabLogic";
import { CollabRunner, type CollabRunnerCallbacks, type CollabRunnerIO } from "../utils/collabRunner";

const flush = async () => {
  for (let i = 0; i < 40; i++) await Promise.resolve();
};

function makeTask(id: string, status: Task["status"] = "idle", worktreePath?: string): Task {
  return {
    id,
    projectId: "p1",
    name: `会话-${id}`,
    prompt: `任务 ${id}`,
    agent: "claude",
    permissionMode: "full_access",
    status,
    createdAt: 1,
    updatedAt: 1,
    worktreePath: worktreePath ?? `/tmp/proj/.nezha/worktrees/${id}`,
    worktreeBranch: `feat/${id}`,
  } as Task;
}

function harness(overrides?: {
  tasks?: Task[];
  mergeResult?: { summary: string; conflictCount?: number };
  prepareImpl?: CollabRunnerIO["prepareConflictResolve"];
  finalizeImpl?: CollabRunnerIO["finalizeConflictResolve"];
  onSend?: (task: Task, prompt: string, n: number) => void;
}) {
  let now = 1_000_000;
  const clock = {
    now: () => now,
    sleep: async (ms: number) => {
      now += ms;
      await Promise.resolve();
    },
  };

  const tasks = overrides?.tasks ?? [makeTask("exec1"), makeTask("w1"), makeTask("w2")];
  const base = makeInitialRunRecord(
    {
      runId: "run_auto_resolve_1",
      projectId: "p1",
      objective: "实现每日复盘功能",
      originalPrompt: "实现每日复盘功能",
      difficulty: 4,
      limits: { maxSubtasks: 4 },
      parallelWorkers: true,
      verifyCommand: null,
      allowVerify: false,
      permissionMode: "full_access",
    },
    now,
  );
  const run: CollabRunRecord = {
    ...base,
    stage: "done",
    statusNote: "Reviewer 审查通过",
    workerTaskIds: ["w1", "w2"],
    executorTaskId: "exec1",
    workerAssignments: [
      { taskId: "w1", role: "worker", title: "数据抓取", scopePrompt: "写 fetch", history: [] },
      { taskId: "w2", role: "worker", title: "发布渲染", scopePrompt: "写 render", history: [] },
    ],
  };

  const sendSpy = vi.fn(async (t: Task, prompt: string) => {
    overrides?.onSend?.(t, prompt, sendSpy.mock.calls.length);
    return true;
  });

  const mergeSpy = vi.fn(async () => overrides?.mergeResult ?? { summary: "首轮已合入部分改动，仍有 2 项冲突", conflictCount: 2 });
  const cleanupSpy = vi.fn(async (a: { projectId: string; taskIds: string[] }) => ({
    cleanedTaskIds: a.taskIds,
    summary: `已清理 ${a.taskIds.length} 个无用残留 worktree（已备份）`,
  }));
  const notifySpy = vi.fn();

  const io: CollabRunnerIO = {
    runPlanner: vi.fn(),
    runReviewer: vi.fn(),
    getSessionUsage: vi.fn(async () => ({ totalTokens: 0, contextTokens: 0, durationSecs: 0 })),
    saveRun: vi.fn(async () => {}),
    prepareConflictResolve:
      overrides?.prepareImpl ??
      vi.fn(async () => ({
        resolvePath: "/tmp/proj/.nezha/worktrees/resolve-runauto",
        branch: "nezha/collab-resolve-runauto",
        baseCommit: "base123",
        conflictFiles: ["scripts/a.py"],
        backupDir: "/Users/x/.nezha/backups/conflict-auto/20261228-1",
        summary: "已准备冲突处理目录",
      })),
    finalizeConflictResolve: overrides?.finalizeImpl ?? vi.fn(async () => ({ ok: true, landedFiles: ["scripts/a.py"], summary: "剩余冲突已按价值筛查自动解算并合入主工作区" })),
  };

  const callbacks: CollabRunnerCallbacks = {
    getTasks: () => tasks.map((t) => ({ ...t })),
    getProjects: () => [{ id: "p1", name: "项目", path: "/tmp/proj", lastOpenedAt: 1 } as never],
    submitNewTask: vi.fn(async () => null),
    resumeTaskWithPrompt: sendSpy,
    sendFollowUpToExecutor: sendSpy,
    cancelTask: vi.fn(async () => {}),
    mergeWorktreesToWorkspace: mergeSpy,
    cleanupUselessWorktrees: cleanupSpy,
    notifyHumanNeeded: notifySpy,
  };

  const runner = new CollabRunner(io, callbacks, clock);
  (runner as unknown as { runs: CollabRunRecord[] }).runs.push(run);
  const trigger = (runner as unknown as { triggerAutoMerge: (id: string) => void }).triggerAutoMerge.bind(runner);
  return { runner, runId: run.runId, tasks, trigger, sendSpy, mergeSpy, cleanupSpy, notifySpy, io };
}

describe("协同剩余冲突自动价值筛查解算", () => {
  test("prompt 明确写入用户拍板规则：有用的保留、没用的直接舍弃删掉且不改主目录", () => {
    const p = buildConflictValueScreenPrompt({
      resolvePath: "/tmp/resolve-x",
      round: 2,
      maxRounds: 3,
      conflictFiles: ["a.py", "b.py"],
      workerSummaries: [{ title: "抓取", scope: "写 fetch" }],
      verifyCommand: "pytest -q",
      lastFailureReason: "a.py 还有冲突标记",
    });
    expect(p).toContain("有用的必须留下");
    expect(p).toContain("没用的直接舍弃删掉");
    expect(p).toContain("以主工作区现有内容为准");
    expect(p).toContain("改回旧版");
    expect(p).toContain("a.py");
    expect(p).toContain("- b.py");
    expect(p).toContain("/tmp/resolve-x");
    expect(p).toContain("pytest -q");
    expect(p).toContain("上一轮自动检查未通过原因");
    expect(p).toContain("a.py 还有冲突标记");
  });

  test("三方合并首轮干净落地（conflictCount=0）：不派 LLM 解冲突，直接清理已无用的残留 worker worktree", async () => {
    const tasks = [makeTask("exec1"), makeTask("w1"), makeTask("w2", "running")];
    const h = harness({ tasks, mergeResult: { summary: "主工作区成果核对：本次新合入 2 项", conflictCount: 0 } });
    h.trigger(h.runId);
    await flush();

    expect(h.sendSpy).not.toHaveBeenCalled();
    expect(h.io.prepareConflictResolve).not.toHaveBeenCalled();
    // w2 正在 running 绝不清理；只清理空闲的 w1
    expect(h.cleanupSpy).toHaveBeenCalledTimes(1);
    expect(h.cleanupSpy.mock.calls[0][0]).toEqual({ projectId: "p1", taskIds: ["w1"] });
    expect(h.runner.getRun(h.runId)!.statusNote).toContain("主工作区成果核对");
  });

  test("剩余冲突：派负责人按价值筛查解算 → 验证通过后落地 → 备份后清理无用 worktree，且不发误报告警", async () => {
    const h = harness();
    h.trigger(h.runId);
    await flush();

    expect(h.io.prepareConflictResolve).toHaveBeenCalledTimes(1);
    expect(h.sendSpy).toHaveBeenCalledTimes(1);
    const prompt = h.sendSpy.mock.calls[0][1];
    expect(prompt).toContain("没用的直接舍弃删掉");
    expect(prompt).toContain("scripts/a.py");
    expect(h.io.finalizeConflictResolve).toHaveBeenCalledTimes(1);
    expect(h.cleanupSpy).toHaveBeenCalledTimes(1);
    expect(h.notifySpy).not.toHaveBeenCalled();
    const note = h.runner.getRun(h.runId)!.statusNote;
    expect(note).toContain("剩余冲突已按价值筛查自动解算并合入主工作区");
    expect(note).toContain("已备份");
  });

  test("3 轮仍未解净（冲突标记未除）：绝不清理 worktree、绝不声称已合入，主动推送告警告知未强写", async () => {
    const finSpy = vi.fn(async () => ({
      ok: false,
      landedFiles: [],
      summary: "",
      reason: "仍有未清干净的冲突标记（未写入主工作区）：scripts/a.py",
    }));
    const h = harness({ finalizeImpl: finSpy });
    h.trigger(h.runId);
    await flush();

    expect(finSpy).toHaveBeenCalledTimes(3);
    // 标记/验证类失败复用同一个冲突处理目录让负责人继续改，不重复从头合并
    expect(h.io.prepareConflictResolve).toHaveBeenCalledTimes(1);
    expect(h.sendSpy).toHaveBeenCalledTimes(3);
    expect(h.sendSpy.mock.calls[1][1]).toContain("上一轮自动检查未通过原因");
    expect(h.cleanupSpy).not.toHaveBeenCalled();
    expect(h.notifySpy).toHaveBeenCalledTimes(1);
    expect(h.notifySpy.mock.calls[0][0]).toContain("主工作区未强改");
    const note = h.runner.getRun(h.runId)!.statusNote;
    expect(note).toContain("主工作区未被强改");
    expect(note).not.toContain("已合入主工作区");
  });

  test("负责人在解算时弹出权限确认：立即停止重试并主动推送告知，不空转烧轮次", async () => {
    const tasks = [makeTask("exec1"), makeTask("w1"), makeTask("w2")];
    let hRef: ReturnType<typeof harness> | null = null;
    hRef = harness({
      tasks,
      onSend: (_t, _p, n) => {
        if (n === 1 && hRef) hRef.tasks[0].status = "input_required";
      },
    });
    hRef.trigger(hRef.runId);
    await flush();

    const h = hRef!;
    expect(h.io.finalizeConflictResolve).not.toHaveBeenCalled();
    expect(h.cleanupSpy).not.toHaveBeenCalled();
    expect(h.notifySpy).toHaveBeenCalledTimes(1);
    expect(h.runner.getRun(h.runId)!.statusNote).toContain("权限/提问");
  });
});
