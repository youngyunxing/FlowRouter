import { describe, expect, test, vi } from "vitest";
import type { ModelPolicy, RecordExecutionInput, RouteDecision, Task } from "../types";
import {
  decideWorkflowMode,
  hasExplicitModelCommand,
  parseCollabIntent,
  parseCommitIntent,
  parseModelIntent,
} from "../utils/nlIntent";
import { DispatchExecutor, type DispatchCreateTaskInput, type DispatcherDeps } from "../utils/dispatchExecutor";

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

describe("自然语言意图解析（无需命令）", () => {
  test("模型指定识别 Kimi/DeepSeek/高级/快速，且不误伤文件名或包名", () => {
    expect(parseModelIntent("用 Kimi 重构这个模块", POLICY)).toMatchObject({ explicitModel: true, tier: "deep", modelId: "kimi-k3" });
    expect(parseModelIntent("换成 deepseek 来处理", POLICY)).toMatchObject({ explicitModel: true, tier: "fast", modelId: "deepseek-flash" });
    expect(parseModelIntent("用高级模型写", POLICY).tier).toBe("deep");
    expect(parseModelIntent("用快速模型跑一下", POLICY).tier).toBe("fast");
    expect(parseModelIntent("@model:custom-x 改", POLICY).modelId).toBe("custom-x");

    expect(parseModelIntent("修改 src/kimi/config.tsx 里的按钮", POLICY).explicitModel).toBe(false);
    expect(parseModelIntent("更新 kimi.md 文档", POLICY).explicitModel).toBe(false);
    expect(parseModelIntent("deepseek-v3 模型名写错了", POLICY).explicitModel).toBe(false);
  });

  test("协同与单模型优先级：直接改/指定模型 > 默认难度自动协同，明确协同强制", () => {
    expect(parseCollabIntent("不用协同，直接改")).toEqual({ noCollab: true, forceCollab: false });

    // 指定模型优先于默认协同（难度 5 也按用户指定模型单执行）
    const m = decideWorkflowMode({ text: "用 Kimi 重构鉴权模块", difficulty: 5, action: "create_new", policy: POLICY });
    expect(m.mode).toBe("single");
    expect(m.modelIntent.modelId).toBe("kimi-k3");

    // 明确不要协同
    expect(decideWorkflowMode({ text: "直接改这个函数", difficulty: 5, action: "create_new" }).mode).toBe("single");

    // 明确要求协同 → 即使指定了模型也走协同（Executor 用指定模型）
    const fc = decideWorkflowMode({ text: "用 Kimi 多模型协同改一下", difficulty: 3, action: "create_new", policy: POLICY });
    expect(fc.mode).toBe("collab");
    expect(fc.forcedByUser).toBe(true);
    expect(fc.modelIntent.modelId).toBe("kimi-k3");

    // 默认系统判断：难度 ≥4 新建走协同，难度 ≤3 新建走单模型，非新建跟进走单模型
    expect(decideWorkflowMode({ text: "重构支付模块", difficulty: 4, action: "create_new" }).mode).toBe("collab");
    expect(decideWorkflowMode({ text: "改个错别字", difficulty: 2, action: "create_new" }).mode).toBe("single");
    expect(decideWorkflowMode({ text: "再补充一个边界处理", difficulty: 5, action: "continue_active" }).mode).toBe("single");
    expect(hasExplicitModelCommand("帮我 /deep 改一下")).toBe(true);
    expect(hasExplicitModelCommand("用 Kimi 改一下")).toBe(false);
  });

  test("提交短指令精准识别，不误伤正常开发与否定句", () => {
    for (const ok of ["提交", "提交吧", "帮我提交一下", "提交代码", "提交并合并", "请提交所有改动。", "commit", "commit and merge", "Commit changes", "提交代码并合并"]) {
      expect(parseCommitIntent(ok), `should match: ${ok}`).toBe(true);
    }
    for (const no of ["不要提交", "先别提交", "未提交的改动先留着", "提交按钮点击报错", "帮我写一个 git commit 规范文档", "这个函数负责把用户表单提交到后端接口并处理超时重试逻辑"]) {
      expect(parseCommitIntent(no), `should NOT match: ${no}`).toBe(false);
    }
  });
});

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
      modelId: "kimi-k3",
      modelTier: "deep",
    })),
    recordExecution: vi.fn(async () => ({})),
    sendFeedback: vi.fn(async () => ({})),
    notify: () => {},
    ...overrides,
  };
}

describe("DispatchExecutor 自动协同与模型覆盖分流", () => {
  test("难度 4 新建需求在 autoCollab 开启时自动走协同、不建单任务、不弹确认", async () => {
    const autoCollab = vi.fn(async () => true);
    const deps = makeExecutorDeps({ autoCollab });
    const ex = new DispatchExecutor(deps, { sleep: async () => {}, schedule: (fn) => setTimeout(fn, 0), cancelScheduled: (id: unknown) => clearTimeout(id as number) });
    await ex.submitPrompt("帮我重构支付模块", "p1", "desktop");
    expect(autoCollab).toHaveBeenCalledTimes(1);
    expect(deps.createTask).not.toHaveBeenCalled();
    expect(deps.recordExecution).toHaveBeenCalledWith(
      expect.objectContaining({ requestId: "req-1", action: "create_new", result: "collab_started", targetProjectId: "p1" }),
    );
    expect(ex.getSnapshot().phase).toBe("idle");
    expect(ex.getSnapshot().lastMessage).toContain("多模型协同");
  });

  test("autoCollab 返回 runId 时落 collab_started 成功审计（不残留 decided 被误刷 superseded）并把 collabRunId 写入统一会话", async () => {
    const autoCollab = vi.fn(async () => "run_test_123");
    const recordExecution = vi.fn(async () => ({}));
    const onDispatchActivity = vi.fn();
    const deps = makeExecutorDeps({ autoCollab, recordExecution, onDispatchActivity });
    const ex = new DispatchExecutor(deps, { sleep: async () => {}, schedule: (fn) => setTimeout(fn, 0), cancelScheduled: (id: unknown) => clearTimeout(id as number) });
    await ex.submitPrompt("帮我重构支付模块", "p1", "desktop");

    expect(autoCollab).toHaveBeenCalledTimes(1);
    expect(deps.createTask).not.toHaveBeenCalled();
    expect(recordExecution).toHaveBeenCalledTimes(1);
    expect(recordExecution).toHaveBeenCalledWith(
      expect.objectContaining({
        requestId: "req-1",
        action: "create_new",
        result: "collab_started",
        targetProjectId: "p1",
      }),
    );
    expect(onDispatchActivity).toHaveBeenCalledWith(
      expect.objectContaining({
        kind: "auto_collab",
        requestId: "req-1",
        projectId: "p1",
        collabRunId: "run_test_123",
      }),
    );
  });

  test("autoCollab 未接管（返回 false）时不写 collab_started，继续走原单任务新建兜底", async () => {
    const autoCollab = vi.fn(async () => false);
    const recordExecution = vi.fn(async (_input: RecordExecutionInput) => ({}));
    const onDispatchActivity = vi.fn();
    const deps = makeExecutorDeps({ autoCollab, recordExecution, onDispatchActivity });
    const ex = new DispatchExecutor(deps, { sleep: async () => {}, schedule: (fn) => setTimeout(fn, 0), cancelScheduled: (id: unknown) => clearTimeout(id as number) });
    await ex.submitPrompt("帮我重构支付模块", "p1", "desktop");

    expect(autoCollab).toHaveBeenCalledTimes(1);
    expect(deps.createTask).toHaveBeenCalledTimes(1);
    expect(recordExecution).toHaveBeenCalledWith(expect.objectContaining({ result: "created", targetTaskId: "new-1" }));
    expect(recordExecution.mock.calls.some(([arg]) => arg.result === "collab_started")).toBe(false);
    expect(onDispatchActivity.mock.calls.some(([ev]) => (ev as { kind?: string }).kind === "auto_collab")).toBe(false);
  });

  test("用户说「用 DeepSeek 直接改」时覆盖默认协同并按 fast 档模型新建任务", async () => {
    const autoCollab = vi.fn(async (_a: { decision: RouteDecision; prompt: string; modelId?: string }) => true);
    const createTask = vi.fn(async (_input: DispatchCreateTaskInput) => "new-ds");
    const decide = vi.fn(async (): Promise<RouteDecision> => ({
      requestId: "req-2", action: "create_new", projectId: "p1", confidence: 0.95, reason: "新建",
      candidates: [], autoExecute: true, cleanPrompt: "用 DeepSeek 直接改一下支付逻辑", difficulty: 4, modelId: "kimi-k3", modelTier: "deep",
    }));
    const deps = makeExecutorDeps({ autoCollab, createTask, decide });
    const ex = new DispatchExecutor(deps);
    await ex.submitPrompt("用 DeepSeek 直接改一下支付逻辑", "p1", "desktop");
    expect(autoCollab).not.toHaveBeenCalled();
    expect(createTask).toHaveBeenCalledTimes(1);
    expect(createTask.mock.calls[0][0]).toMatchObject({ projectId: "p1", modelId: "deepseek-flash" });
  });

  test("用户说「用 Kimi 多模型协同改」时进协同且 Executor 用 Kimi；指定模型时活跃会话不硬切而新建", async () => {
    const autoCollab = vi.fn(async (_a: { decision: RouteDecision; prompt: string; modelId?: string }) => true);
    const deps1 = makeExecutorDeps({ autoCollab });
    const ex1 = new DispatchExecutor(deps1);
    await ex1.submitPrompt("用 Kimi 多模型协同改支付", "p1", "desktop");
    expect(autoCollab).toHaveBeenCalledTimes(1);
    expect(autoCollab.mock.calls[0][0].modelId).toBe("kimi-k3");

    // 活跃会话粘贴被指定模型改道新建（不硬切运行中 PTY）
    const createTask2 = vi.fn(async (_input: DispatchCreateTaskInput) => "new-kimi");
    const sendInput2 = vi.fn(async () => true);
    const decide2 = vi.fn(async (): Promise<RouteDecision> => ({
      requestId: "req-3", action: "continue_active", projectId: "p1", taskId: "t1", confidence: 0.95, reason: "继续",
      candidates: [], autoExecute: true, cleanPrompt: "继续改支付逻辑", difficulty: 2,
    }));
    const deps2 = makeExecutorDeps({ createTask: createTask2, sendInput: sendInput2, decide: decide2 });
    const ex2 = new DispatchExecutor(deps2);
    await ex2.submitPrompt("用 Kimi 继续改支付逻辑", "p1", "desktop");
    expect(sendInput2).not.toHaveBeenCalled();
    expect(createTask2).toHaveBeenCalledTimes(1);
    expect(createTask2.mock.calls[0][0]).toMatchObject({ modelId: "kimi-k3" });
  });
});

describe("驻留总控 commit_merge 动作与模型字段", () => {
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
      },
      "提交",
      { channel: "wechat", chatKey: "wx-1", userText: "提交", requestId: "req-wx" },
    );
    expect(remoteReports.some((r) => r.kind === "commit_merge" && String(r.message).includes("已提交 2 个文件"))).toBe(true);
  });

  test("驻留总控给出的 modelTier/modelId 与用户原话指定一致时，难度 5 需求按指定模型走单执行而不是自动协同", async () => {
    const autoCollab = vi.fn(async () => true);
    const createTask = vi.fn(async () => "new-model-1");
    const recordExecution = vi.fn(async () => ({}));
    const deps = makeExecutorDeps({
      autoCollab,
      createTask,
      recordExecution,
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
});
