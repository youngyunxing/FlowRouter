import { beforeEach, describe, expect, test, vi } from "vitest";
import type { ModelPolicy, Project, RouteDecision, Task } from "../types";
import { SESSION_AUTO_HANDOFF_BYTES, buildOversizedHandoffNote, shouldAutoHandoffOversizedTask } from "../utils/sessionHandoff";
import { DispatchExecutor, type DispatcherDeps } from "../utils/dispatchExecutor";

beforeEach(() => {
  localStorage.clear();
});

const settle = async () => {
  for (let i = 0; i < 6; i++) await Promise.resolve();
};

function mkTask(overrides: Partial<Task> = {}): Task {
  return {
    id: "t-old",
    projectId: "p1",
    name: "小红书适配器",
    prompt: "原始任务",
    agent: "claude",
    permissionMode: "full_access",
    status: "done",
    processAlive: false,
    createdAt: 1,
    claudeSessionId: "sess-old-117mb",
    claudeSessionPath: "/tmp/sess-old-117mb.jsonl",
    ...overrides,
  };
}

describe("shouldAutoHandoffOversizedTask（超长会话自动交接安全边界）", () => {
  test("仅恢复型 resume 且体积超阈值才自动交接，活 PTY / 忙碌 / 活跃 worktree / shell 一律不切", () => {
    const T = SESSION_AUTO_HANDOFF_BYTES;
    expect(shouldAutoHandoffOversizedTask(mkTask(), T)).toBe(true);
    expect(shouldAutoHandoffOversizedTask(mkTask({ status: "failed" }), T + 1)).toBe(true);
    expect(shouldAutoHandoffOversizedTask(mkTask({ status: "idle", processAlive: false }), T)).toBe(true);

    // 差 1 字节未达阈值
    expect(shouldAutoHandoffOversizedTask(mkTask(), T - 1)).toBe(false);
    // 正在跑 / 排队 / 等权限绝不动
    expect(shouldAutoHandoffOversizedTask(mkTask({ status: "running", processAlive: true }), T * 5)).toBe(false);
    expect(shouldAutoHandoffOversizedTask(mkTask({ status: "pending", processAlive: true }), T * 5)).toBe(false);
    expect(shouldAutoHandoffOversizedTask(mkTask({ status: "input_required", processAlive: true }), T * 5)).toBe(false);
    // 进程仍活着（kind=send 活 PTY）不自动另开新任务避免双会话并发写
    expect(shouldAutoHandoffOversizedTask(mkTask({ status: "idle", processAlive: true }), T * 5)).toBe(false);
    // 活跃 worktree 保持隔离不切
    expect(shouldAutoHandoffOversizedTask(mkTask({ worktreePath: "/wt/a" }), T * 5)).toBe(false);
    // 已弃用 worktree（worktreePath 已清或 worktreeDiscarded=true）允许切
    expect(shouldAutoHandoffOversizedTask(mkTask({ worktreePath: "/wt/a", worktreeDiscarded: true }), T * 5)).toBe(true);
    expect(shouldAutoHandoffOversizedTask(mkTask({ agent: "shell" }), T * 5)).toBe(false);
    expect(shouldAutoHandoffOversizedTask(mkTask({ claudeSessionId: undefined }), T * 5)).toBe(false);
  });

  test("交接说明包含体积、保留原档承诺与本轮新需求", () => {
    const note = buildOversizedHandoffNote(117.8 * 1024 * 1024, "接着把剩余按钮做完");
    expect(note).toContain("117.8MB");
    expect(note).toContain("完整保留");
    expect(note).toContain("接着把剩余按钮做完");
  });
});

describe("DispatchExecutor 超长会话自动分叉接入（卡片与记录不错配）", () => {
  function buildDeps(tasks: Task[], decision: RouteDecision, handoffImpl: DispatcherDeps["handoffOversizedTask"]) {
    const resumeWithPrompt = vi.fn(async (_task: Task, _prompt: string, _modelId?: string) => true);
    const sendInput = vi.fn(async () => true);
    const activities: Array<Record<string, unknown>> = [];
    const records: Array<Record<string, unknown>> = [];
    const deps: DispatcherDeps = {
      getTasks: () => tasks,
      getProjects: () => [{ id: "p1", name: "量化", path: "/tmp/p1", lastOpenedAt: 1 }] as Project[],
      getModelPolicy: () => ({ tiers: { fast: "ds", standard: "ds", deep: "kimi" } }) as unknown as ModelPolicy,
      isAutoJumpEnabled: () => true,
      getUserNavEpoch: () => 0,
      isWindowVisible: () => true,
      getCurrentView: () => ({ projectId: "p1", selectedTaskId: "t-old", isNewTask: false, localSession: null }),
      navigateToTask: vi.fn(),
      restoreView: vi.fn(),
      markTaskRead: vi.fn(),
      sendInput,
      resumeWithPrompt,
      handoffOversizedTask: handoffImpl,
      createTask: vi.fn(async () => "never"),
      forkTask: vi.fn(async () => null),
      decide: vi.fn(async () => decision),
      recordExecution: vi.fn(async (input) => {
        records.push(input as unknown as Record<string, unknown>);
        return { ok: true };
      }),
      sendFeedback: vi.fn(async () => ({})),
      notify: vi.fn(),
      onDispatchActivity: (ev) => {
        activities.push(ev as unknown as Record<string, unknown>);
      },
    };
    return { deps, resumeWithPrompt, sendInput, activities, records };
  }

  test("休眠超长会话 handoff 成功 → 原 resume 不调用，记录与跳转都指向新任务 newTaskId", async () => {
    const oldTask = mkTask();
    const decision: RouteDecision = {
      requestId: "req-ho-1",
      action: "resume_inactive",
      taskId: oldTask.id,
      projectId: "p1",
      confidence: 0.9,
      reason: "继续旧会话",
      candidates: [],
      autoExecute: true,
      cleanPrompt: "继续处理副仓统计",
    };
    const handoff = vi.fn(async () => ({ newTaskId: "t-new-handoff", sizeBytes: SESSION_AUTO_HANDOFF_BYTES * 4 }));
    const h = buildDeps([oldTask], decision, handoff);
    const ex = new DispatchExecutor(h.deps, { sleep: async () => {} });
    await ex.submitPrompt("继续处理副仓统计");
    await settle();

    expect(h.resumeWithPrompt).not.toHaveBeenCalled();
    expect(h.sendInput).not.toHaveBeenCalled();
    expect(handoff).toHaveBeenCalledTimes(1);
    expect(h.records).toHaveLength(1);
    expect(h.records[0]).toMatchObject({ result: "created", targetTaskId: "t-new-handoff", action: "resume_inactive", origin: "route_llm" });
    expect(h.activities.some((a) => a.kind === "waiting_reply" && a.taskId === "t-new-handoff")).toBe(true);
    expect(h.deps.navigateToTask).toHaveBeenCalledWith("p1", "t-new-handoff");
  });

  test("handoff 返回 null 或抛错 → 自动兜底走原 resumeWithPrompt，绝不丢用户消息", async () => {
    const oldTask = mkTask();
    const decision: RouteDecision = {
      requestId: "req-fb",
      action: "resume_inactive",
      taskId: oldTask.id,
      projectId: "p1",
      confidence: 0.9,
      reason: "继续",
      candidates: [],
      autoExecute: true,
      cleanPrompt: "兜底需求原文",
    };
    const h1 = buildDeps([oldTask], decision, vi.fn(async () => null));
    await new DispatchExecutor(h1.deps, { sleep: async () => {} }).submitPrompt("兜底需求原文");
    await settle();
    expect(h1.resumeWithPrompt).toHaveBeenCalledTimes(1);
    expect(h1.resumeWithPrompt.mock.calls[0][0]).toMatchObject({ id: "t-old" });
    expect(h1.resumeWithPrompt.mock.calls[0][1]).toBe("兜底需求原文");

    const h2 = buildDeps([oldTask], { ...decision, requestId: "req-fb2" }, vi.fn(async () => { throw new Error("LLM 超时"); }));
    await new DispatchExecutor(h2.deps, { sleep: async () => {} }).submitPrompt("兜底需求原文");
    await settle();
    expect(h2.resumeWithPrompt).toHaveBeenCalledTimes(1);
    expect(h2.records[0]).toMatchObject({ result: "resumed_with_prompt", targetTaskId: "t-old" });
  });

  test("followUpOnTask（回复继续处理）锁定旧卡超长自动分叉时，预写卡按 requestId 原地更新 taskId 且保留 replyToRecordId", async () => {
    const oldTask = mkTask({ status: "done", processAlive: false });
    const h = buildDeps([oldTask], {} as RouteDecision, vi.fn(async () => ({ newTaskId: "t-new-fu", sizeBytes: 30 * 1024 * 1024 })));
    const ex = new DispatchExecutor(h.deps, { sleep: async () => {} });
    const res = await ex.followUpOnTask("t-old", "接着改比例尺", { replyToRecordId: "rec-source-1" });
    await settle();

    expect(res.ok).toBe(true);
    expect(h.resumeWithPrompt).not.toHaveBeenCalled();
    const queued = h.activities.find((a) => a.kind === "queued");
    const waiting = h.activities.find((a) => a.kind === "waiting_reply");
    expect(queued).toMatchObject({ taskId: "t-old", replyToRecordId: "rec-source-1" });
    // 同一 requestId：后端 apply_activity_in 按 requestId 原地更新并把 task_id 改绑为 newTaskId
    expect(waiting).toMatchObject({ taskId: "t-new-fu", replyToRecordId: "rec-source-1", requestId: queued?.requestId });
    expect(h.records[0]).toMatchObject({ targetTaskId: "t-new-fu", result: "created" });
  });
});
