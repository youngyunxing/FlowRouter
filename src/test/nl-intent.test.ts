import { beforeEach, describe, expect, test, vi } from "vitest";
import type { ModelPolicy, RouteDecision, Task } from "../types";
import { DispatchExecutor, type DispatcherDeps } from "../utils/dispatchExecutor";

beforeEach(() => {
  localStorage.clear();
});

const POLICY = {
  tiers: { fast: "deepseek-flash", standard: "deepseek-flash", deep: "kimi-k3" },
} as unknown as ModelPolicy;

function makeTask(id: string, status: Task["status"] = "idle"): Task {
  return {
    id,
    projectId: "p1",
    name: id,
    prompt: id,
    agent: "claude",
    permissionMode: "full_access",
    status,
    createdAt: 1,
    claudeSessionId: `sid-${id}`,
  };
}

function makeExecutorDeps(overrides: Partial<DispatcherDeps> = {}): DispatcherDeps {
  const tasks = [makeTask("t0", "idle"), makeTask("t1", "idle")];
  return {
    getTasks: () => tasks,
    getProjects: () => [{ id: "p1", name: "Nezha", path: "/tmp/p1", lastOpenedAt: 1 }],
    getModelPolicy: () => POLICY,
    isAutoJumpEnabled: () => true,
    getUserNavEpoch: () => 0,
    isWindowVisible: () => true,
    getCurrentView: () => ({ projectId: "p1", selectedTaskId: "t0", isNewTask: false, localSession: null }),
    navigateToTask: () => {},
    restoreView: () => {},
    markTaskRead: () => {},
    sendInput: vi.fn(async () => true),
    resumeWithPrompt: vi.fn(async () => true),
    createTask: vi.fn(async () => "new-1"),
    forkTask: vi.fn(async () => "fork-1"),
    decide: vi.fn(async (): Promise<RouteDecision> => ({
      requestId: "req-1",
      action: "create_new",
      projectId: "p1",
      confidence: 0.95,
      reason: "新建",
      candidates: [],
      autoExecute: true,
      cleanPrompt: "帮我重构支付模块",
      difficulty: 4,
      workflow: "collab",
      explicitModel: false,
    })),
    recordExecution: vi.fn(async () => ({})),
    sendFeedback: vi.fn(async () => ({})),
    notify: () => {},
    ...overrides,
  };
}

describe("DispatchExecutor：驻留总控决策字段驱动协同/模型/提交/协同指挥", () => {
  test("workflow=collab 时自动走协同、不建单任务、不弹确认", async () => {
    const autoCollab = vi.fn(async () => true);
    const deps = makeExecutorDeps({ autoCollab });
    const ex = new DispatchExecutor(deps, { sleep: async () => {}, schedule: (fn: () => void) => setTimeout(fn, 0), cancelScheduled: (id: unknown) => clearTimeout(id as number) });
    await ex.submitPrompt("帮我重构支付模块", "p1", "desktop");
    expect(autoCollab).toHaveBeenCalledTimes(1);
    expect(deps.createTask).not.toHaveBeenCalled();
    expect(deps.recordExecution).toHaveBeenCalledWith(
      expect.objectContaining({ requestId: "req-1", action: "create_new", result: "collab_started", targetProjectId: "p1" }),
    );
    expect(ex.getSnapshot().phase).toBe("idle");
    expect(ex.getSnapshot().lastMessage).toContain("多模型协同");
  });

  test("autoCollab 返回 runId 时落 collab_started 成功审计并把 collabRunId 写入统一会话", async () => {
    const autoCollab = vi.fn(async () => "run_test_123");
    const recordExecution = vi.fn(async () => ({}));
    const onDispatchActivity = vi.fn();
    const deps = makeExecutorDeps({ autoCollab, recordExecution, onDispatchActivity });
    const ex = new DispatchExecutor(deps, { sleep: async () => {}, schedule: (fn: () => void) => setTimeout(fn, 0), cancelScheduled: (id: unknown) => clearTimeout(id as number) });
    await ex.submitPrompt("帮我重构支付模块", "p1", "desktop");
    expect(recordExecution).toHaveBeenCalledWith(
      expect.objectContaining({ requestId: "req-1", action: "create_new", result: "collab_started", targetProjectId: "p1" }),
    );
    expect(onDispatchActivity).toHaveBeenCalledWith(
      expect.objectContaining({ kind: "auto_collab", requestId: "req-1", projectId: "p1", collabRunId: "run_test_123" }),
    );
  });

  test("workflow=single 时按 explicitModel/modelTier/modelId 用指定模型新建任务", async () => {
    const autoCollab = vi.fn(async () => true);
    const createTask = vi.fn(async () => "new-model-1");
    const deps = makeExecutorDeps({
      autoCollab,
      createTask,
      decide: vi.fn(async (): Promise<RouteDecision> => ({
        requestId: "req-model",
        action: "create_new",
        projectId: "p1",
        confidence: 0.95,
        reason: "新建",
        candidates: [],
        autoExecute: true,
        cleanPrompt: "重构这个模块",
        difficulty: 5,
        workflow: "single",
        explicitModel: true,
        modelId: "kimi-k3",
        modelTier: "deep",
        taskName: "重构模块",
      })),
    });
    const ex = new DispatchExecutor(deps, { sleep: async () => {}, schedule: (fn: () => void) => setTimeout(fn, 0), cancelScheduled: (id: unknown) => clearTimeout(id as number) });
    await ex.submitPrompt("用 Kimi 重构这个模块", "p1", "desktop");
    expect(autoCollab).not.toHaveBeenCalled();
    expect(createTask).toHaveBeenCalledWith(
      expect.objectContaining({ projectId: "p1", prompt: "重构这个模块", modelId: "kimi-k3", name: "重构模块" }),
    );
  });

  test("驻留总控返回 commit_merge：执行自动提交回调、不建任务，桌面提示与远程回执用真实结果文案", async () => {
    const commitAndMerge = vi.fn(async () => ({ ok: true, message: "已提交 2 个文件并合并到主工作区" }));
    const recordExecution = vi.fn(async () => ({}));
    const notify = vi.fn();
    const remoteReports: Array<Record<string, unknown>> = [];
    const deps = makeExecutorDeps({
      commitAndMerge,
      recordExecution,
      notify,
      reportRemoteResult: (r) => remoteReports.push(r as unknown as Record<string, unknown>),
      decide: vi.fn(async (): Promise<RouteDecision> => ({
        requestId: "req-commit",
        action: "commit_merge",
        projectId: "p1",
        confidence: 0.95,
        reason: "用户要求提交合并",
        candidates: [],
        autoExecute: true,
        cleanPrompt: "提交",
        workflow: "single",
      })),
    });
    const clock = { sleep: async () => {}, schedule: (fn: () => void) => setTimeout(fn, 0), cancelScheduled: (id: unknown) => clearTimeout(id as number) };
    const ex = new DispatchExecutor(deps, clock);
    await ex.submitPrompt("提交", "p1", "desktop");
    expect(commitAndMerge).toHaveBeenCalledWith("提交", { projectId: "p1" });
    expect(deps.createTask).not.toHaveBeenCalled();
    expect(notify).toHaveBeenCalledWith("已提交 2 个文件并合并到主工作区", "success");
    expect(recordExecution).toHaveBeenCalledWith(
      expect.objectContaining({ requestId: "req-commit", action: "commit_merge", result: "committed", targetProjectId: "p1" }),
    );
    expect(ex.getSnapshot().lastMessage).toContain("已提交 2 个文件");

    await ex.executeRemotePrecomputedDecision(
      {
        requestId: "req-wx",
        action: "commit_merge",
        projectId: "p1",
        confidence: 0.95,
        reason: "提交",
        candidates: [],
        autoExecute: true,
        cleanPrompt: "提交",
        workflow: "single",
      },
      "提交",
      { channel: "wechat", chatKey: "wx-1", userText: "提交", requestId: "req-wx" },
    );
    expect(remoteReports.some((r) => r.kind === "commit_merge" && String(r.message).includes("已提交 2 个文件"))).toBe(true);
  });

  test("驻留总控返回 steer_collab：交给对应协同总控并回传总控回复（桌面/远程）", async () => {
    const steerCollab = vi.fn(async () => ({ ok: true, replyText: "已让子 Agent 先停掉视频" }));
    const remoteReports: Array<Record<string, unknown>> = [];
    const deps = makeExecutorDeps({
      steerCollab,
      reportRemoteResult: (r) => remoteReports.push(r as unknown as Record<string, unknown>),
    });
    const ex = new DispatchExecutor(deps, { sleep: async () => {}, schedule: (fn: () => void) => setTimeout(fn, 0), cancelScheduled: (id: unknown) => clearTimeout(id as number) });
    await ex.executeRemotePrecomputedDecision(
      {
        requestId: "req-steer",
        action: "steer_collab",
        projectId: "p1",
        collabRunId: "run_ml",
        confidence: 0.95,
        reason: "用户在指挥协同",
        candidates: [],
        autoExecute: true,
        cleanPrompt: "先别做视频",
        workflow: "single",
      },
      "给协同说 先别做视频",
      { channel: "wechat", chatKey: "wx-1", userText: "给协同说 先别做视频", requestId: "req-steer" },
    );
    expect(steerCollab).toHaveBeenCalledWith("run_ml", "先别做视频", { displayPrompt: "给协同说 先别做视频" });
    expect(remoteReports.some((r) => r.kind === "steer_collab" && String(r.message).includes("先停掉视频"))).toBe(true);
    expect(deps.createTask).not.toHaveBeenCalled();
  });
});
