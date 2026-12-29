import { beforeEach, describe, expect, test, vi } from "vitest";
import type { ModelPolicy, Project, RouteDecision, Task } from "../types";
import { DRAIN_LATCH_TIMEOUT_MS, PASTE_END, PASTE_START } from "../utils/dispatchExec";
import { DispatchExecutor, type DispatchCreateTaskInput, type DispatcherDeps, type ViewSnapshot } from "../utils/dispatchExecutor";

beforeEach(() => {
  localStorage.clear();
});

const flushMicrotasks = () => new Promise<void>((resolve) => setTimeout(resolve, 0));

async function settle() {
  for (let i = 0; i < 6; i++) await Promise.resolve();
  await flushMicrotasks();
}

class ManualClock {
  t = 1_000_000;
  private timers: Array<{ id: number; at: number; fn: () => void; done: boolean }> = [];
  private nextId = 1;

  now = () => this.t;
  sleep = (ms: number) =>
    new Promise<void>((resolve) => {
      this.timers.push({ id: this.nextId++, at: this.t + ms, fn: resolve, done: false });
    });
  schedule = (fn: () => void, ms: number) => {
    const id = this.nextId++;
    this.timers.push({ id, at: this.t + ms, fn, done: false });
    return id;
  };
  cancelScheduled = (id: unknown) => {
    const item = this.timers.find((x) => x.id === id);
    if (item) item.done = true;
  };
  async advance(ms: number) {
    // 先让微任务与已排队的 promise 链推进，确保 sleep/schedule 定时器已注册后再算窗口终点。
    await settle();
    const target = this.t + ms;
    for (let guard = 0; guard < 2000; guard++) {
      const due = this.timers.filter((x) => !x.done && x.at <= target).sort((a, b) => a.at - b.at)[0];
      if (!due) break;
      due.done = true;
      this.t = due.at;
      due.fn();
      await settle();
    }
    this.t = target;
    await settle();
  }
}

const PROJECTS: Project[] = [
  { id: "p1", name: "Nezha", path: "/tmp/p1", lastOpenedAt: 1 },
  { id: "p2", name: "量化", path: "/tmp/p2", lastOpenedAt: 2 },
];

const POLICY: ModelPolicy = {
  tiers: { fast: "ds-fast", standard: "ds-fast", deep: "kimi-deep" },
  roles: {},
  thresholds: { fastUpToDifficulty: 3, deepAtDifficulty: 4 },
  reviewCrossModel: true,
  maxDelegationDepth: 1,
  maxSubtasks: 4,
};

function makeTask(id: string, overrides: Partial<Task> = {}): Task {
  return {
    id,
    projectId: "p1",
    name: `会话-${id}`,
    prompt: `原始需求 ${id}`,
    agent: "claude",
    permissionMode: "full_access",
    status: "idle",
    createdAt: 1,
    claudeSessionId: `sid-${id}`,
    ...overrides,
  };
}

function makeDecision(overrides: Partial<RouteDecision> = {}): RouteDecision {
  return {
    requestId: "req-1",
    action: "continue_active",
    taskId: "t1",
    projectId: "p1",
    confidence: 0.95,
    reason: "相关会话",
    candidates: [],
    autoExecute: true,
    cleanPrompt: "干净的新需求",
    ...overrides,
  };
}

function setup(initialTasks: Task[], decideImpl: (n: number) => RouteDecision | Promise<RouteDecision>, opts: { autoJump?: boolean } = {}) {
  const state = {
    tasks: initialTasks.map((t) => ({ ...t })),
    autoJump: opts.autoJump ?? true,
    userEpoch: 0,
    windowVisible: true,
    view: {
      projectId: "p1",
      selectedTaskId: initialTasks[0]?.id ?? null,
      isNewTask: false,
      localSession: null,
    } as ViewSnapshot,
  };
  const sentInputs: Array<{ taskId: string; data: string }> = [];
  const records: Array<Record<string, unknown>> = [];
  const feedbacks: Array<{ requestId: string; correction: string }> = [];
  const resumeCalls: Array<{ id: string; initialPrompt: string; modelId?: string }> = [];
  const createCalls: DispatchCreateTaskInput[] = [];
  const forkCalls: Array<{ id: string; name: string }> = [];
  const resumeResult = { ok: true };
  const activities: Array<{ kind: string; requestId: string; replyText?: string | null }> = [];
  const sendBehavior: { onFirstInput?: () => void } = {};
  const clock = new ManualClock();
  let decideCount = 0;

  const deps: DispatcherDeps = {
    getTasks: () => state.tasks,
    getProjects: () => PROJECTS,
    getModelPolicy: () => POLICY,
    isAutoJumpEnabled: () => state.autoJump,
    getUserNavEpoch: () => state.userEpoch,
    isWindowVisible: () => state.windowVisible,
    getCurrentView: () => ({ ...state.view }),
    navigateToTask: vi.fn((projectId: string, taskId: string) => {
      state.view = { projectId, selectedTaskId: taskId, isNewTask: false, localSession: null };
    }),
    restoreView: vi.fn((snap: ViewSnapshot) => {
      state.view = { ...snap };
    }),
    markTaskRead: vi.fn(),
    sendInput: vi.fn(async (taskId: string, data: string) => {
      sentInputs.push({ taskId, data });
      if (sentInputs.length === 1 && sendBehavior.onFirstInput) sendBehavior.onFirstInput();
      return true;
    }),
    resumeWithPrompt: vi.fn(async (task: Task, initialPrompt: string, modelId?: string) => {
      resumeCalls.push({ id: task.id, initialPrompt, modelId });
      if (resumeResult.ok) state.tasks = state.tasks.map((t) => (t.id === task.id ? { ...t, status: "running" } : t));
      return resumeResult.ok;
    }),
    createTask: vi.fn(async (input: DispatchCreateTaskInput) => {
      createCalls.push(input);
      const id = `created-${createCalls.length}`;
      state.tasks = [makeTask(id, { projectId: input.projectId, prompt: input.prompt, status: "pending" }), ...state.tasks];
      state.view = { projectId: input.projectId, selectedTaskId: id, isNewTask: false, localSession: null };
      return id;
    }),
    forkTask: vi.fn(async (id: string, name: string) => {
      forkCalls.push({ id, name });
      const fid = `fork-${forkCalls.length}`;
      state.tasks = [makeTask(fid, { name, status: "pending" }), ...state.tasks];
      return fid;
    }),
    decide: vi.fn(async () => {
      decideCount += 1;
      return decideImpl(decideCount);
    }),
    recordExecution: vi.fn(async (input) => {
      records.push(input as unknown as Record<string, unknown>);
      return { ok: true };
    }),
    sendFeedback: vi.fn(async (requestId: string, correction: string) => {
      feedbacks.push({ requestId, correction });
    }),
    notify: vi.fn(),
    onDispatchActivity: (ev) => {
      activities.push({ kind: ev.kind, requestId: ev.requestId, replyText: ev.replyText });
    },
  };

  const executor = new DispatchExecutor(deps, clock);
  return { executor, state, clock, deps, sentInputs, records, feedbacks, resumeCalls, createCalls, forkCalls, resumeResult, sendBehavior, activities };
}

function setStatus(s: ReturnType<typeof setup>["state"], id: string, status: Task["status"], processAlive?: boolean) {
  s.tasks = s.tasks.map((t) => (t.id === id ? { ...t, status, ...(processAlive !== undefined ? { processAlive } : {}) } : t));
}

describe("DispatchExecutor", () => {
  test("1. idle continue sends cleanPrompt via bracketed paste + delayed CR and auto-jumps with undo banner", async () => {
    const s = setup([makeTask("t1")], () => makeDecision({ cleanPrompt: "补一下单测" }));
    const p = s.executor.submitPrompt("/fast 原始输入补一下单测");
    await settle();
    expect(s.sentInputs).toEqual([{ taskId: "t1", data: `${PASTE_START}补一下单测${PASTE_END}` }]);
    await s.clock.advance(200);
    await p;
    expect(s.sentInputs[1]).toEqual({ taskId: "t1", data: "\r" });
    expect(s.records).toHaveLength(1);
    expect(s.records[0]).toMatchObject({ result: "sent", action: "continue_active", targetTaskId: "t1", navigated: true });
    expect(s.deps.navigateToTask).toHaveBeenCalledWith("p1", "t1");
    expect(s.executor.getSnapshot().banner?.kind).toBe("jumped");
  });

  test("2. awaiting_review marks task read on send", async () => {
    const s = setup([makeTask("t1", { status: "awaiting_review" })], () => makeDecision());
    const p = s.executor.submitPrompt("继续");
    await s.clock.advance(250);
    await p;
    expect(s.deps.markTaskRead).toHaveBeenCalledWith("t1");
  });

  test("3. CAS race between paste and Enter: if status turns input_required in 200ms, never sends Enter", async () => {
    const s = setup([makeTask("t1")], () => makeDecision());
    s.sendBehavior.onFirstInput = () => setStatus(s.state, "t1", "input_required");
    const p = s.executor.submitPrompt("继续");
    await s.clock.advance(250);
    await p;
    expect(s.sentInputs.some((x) => x.data === "\r")).toBe(false);
    expect(s.records[0]).toMatchObject({ result: "blocked_input_required" });
    expect(s.executor.getSnapshot().phase).toBe("confirm");
    expect(s.deps.navigateToTask).not.toHaveBeenCalled();
  });

  test("4. input_required target never writes PTY and reports blocked_input_required", async () => {
    const s = setup([makeTask("t1", { status: "input_required" })], () => makeDecision());
    await s.executor.submitPrompt("继续");
    await settle();
    expect(s.sentInputs).toHaveLength(0);
    expect(s.records[0]).toMatchObject({ result: "blocked_input_required" });
    expect(s.executor.getSnapshot().decision?.blockReason).toBe("target_input_required");
  });

  test("5. interrupted with processAlive=true never spawns resume nor writes PTY (need_reconnect)", async () => {
    const s = setup([makeTask("t1", { status: "interrupted", processAlive: true })], () =>
      makeDecision({ action: "resume_inactive" }),
    );
    await s.executor.submitPrompt("继续");
    await settle();
    expect(s.resumeCalls).toHaveLength(0);
    expect(s.sentInputs).toHaveLength(0);
    expect(s.records[0]).toMatchObject({ result: "need_reconnect" });
    expect(s.executor.getSnapshot().decision?.blockReason).toBe("process_alive");
  });

  test("6. FIFO queue: running queues, input_required pauses, idle drains once and latch holds until busy then awaiting_review drains next", async () => {
    const s = setup(
      [makeTask("t1", { status: "running" })],
      (n) => makeDecision({ requestId: `req-q${n}`, cleanPrompt: `第${n}条需求` }),
    );
    await s.executor.submitPrompt("第1条");
    await s.executor.submitPrompt("第2条");
    expect(s.executor.getSnapshot().queue).toHaveLength(2);
    const qRecs = s.records.filter((r) => r.result === "queued");
    expect(qRecs).toHaveLength(2);
    expect(qRecs[0]).toMatchObject({ result: "queued", queuePosition: 1, channel: "desktop" });
    expect(qRecs[1]).toMatchObject({ result: "queued", queuePosition: 2, channel: "desktop" });
    expect(s.records.every((r) => r.channel === "desktop")).toBe(true);

    // input_required 绝不排空
    setStatus(s.state, "t1", "input_required");
    s.executor.onTasksChanged(s.state.tasks);
    await settle();
    expect(s.sentInputs).toHaveLength(0);
    expect(s.executor.getSnapshot().queue).toHaveLength(2);
    expect(s.executor.getSnapshot().queueNote).toContain("权限");

    // 进入 idle → 排空第 1 条，latch 防止状态还没翻 running 就连发第 2 条
    setStatus(s.state, "t1", "idle");
    s.executor.onTasksChanged(s.state.tasks);
    await s.clock.advance(250);
    expect(s.sentInputs.map((x) => x.data)).toEqual([`${PASTE_START}第1条需求${PASTE_END}`, "\r"]);
    expect(s.executor.getSnapshot().queue).toHaveLength(1);

    // 仍在 idle 时重复 onTasksChanged 不会重发第 2 条（latch）
    s.executor.onTasksChanged(s.state.tasks);
    await s.clock.advance(200);
    expect(s.sentInputs).toHaveLength(2);

    // 观察到 running 释放 latch，然后本轮结束进入 awaiting_review（A2 也可排空）→ 排空第 2 条
    setStatus(s.state, "t1", "running");
    s.executor.onTasksChanged(s.state.tasks);
    setStatus(s.state, "t1", "awaiting_review");
    s.executor.onTasksChanged(s.state.tasks);
    await s.clock.advance(250);
    expect(s.sentInputs.map((x) => x.data)).toEqual([
      `${PASTE_START}第1条需求${PASTE_END}`,
      "\r",
      `${PASTE_START}第2条需求${PASTE_END}`,
      "\r",
    ]);
    expect(s.executor.getSnapshot().queue).toHaveLength(0);
    // 排队排空绝不自动跳屏
    expect(s.deps.navigateToTask).not.toHaveBeenCalled();
  });

  test("7. cancelQueued removes only the selected pending item and never sends it", async () => {
    const s = setup([makeTask("t1", { status: "running" })], (n) => makeDecision({ requestId: `rc${n}`, cleanPrompt: `item-${n}` }));
    await s.executor.submitPrompt("一");
    await s.executor.submitPrompt("二");
    const q = s.executor.getSnapshot().queue;
    expect(q).toHaveLength(2);
    s.executor.cancelQueued(q[0].id);
    expect(s.executor.getSnapshot().queue).toHaveLength(1);
    expect(s.executor.getSnapshot().queue[0].prompt).toBe("item-2");
    // 取消排队必须同步发 close_reply_record 关闭后端 queued 记录，防 8s 轮询后卡片复活成孤儿排队
    const closeEv = s.activities.filter((a) => a.kind === "close_reply_record" && a.requestId === q[0].requestId);
    expect(closeEv).toHaveLength(1);
    expect(closeEv[0].replyText).toContain("已手动取消");
    expect(s.activities.filter((a) => a.kind === "close_reply_record" && a.requestId === q[1].requestId)).toHaveLength(0);

    setStatus(s.state, "t1", "idle");
    s.executor.onTasksChanged(s.state.tasks);
    await s.clock.advance(300);
    expect(s.sentInputs.map((x) => x.data)).toEqual([`${PASTE_START}item-2${PASTE_END}`, "\r"]);
  });

  test("8. concurrent confirmActions to same task never interleave paste and CR bytes", async () => {
    const s = setup([makeTask("t1")], () =>
      makeDecision({ autoExecute: false, action: "clarify", taskId: undefined, candidates: [{ taskId: "t1", projectId: "p1", score: 1 }] }),
    );
    await s.executor.submitPrompt("原始需求");
    await settle();
    expect(s.executor.getSnapshot().phase).toBe("confirm");
    const c1 = s.executor.confirmAction({ mode: "target", targetTaskId: "t1", candidate: { taskId: "t1", projectId: "p1", score: 1 } });
    const c2 = s.executor.confirmAction({ mode: "target", targetTaskId: "t1", candidate: { taskId: "t1", projectId: "p1", score: 1 } });
    await s.clock.advance(600);
    await Promise.all([c1, c2]);
    expect(s.sentInputs.map((x) => x.data)).toEqual([
      `${PASTE_START}干净的新需求${PASTE_END}`,
      "\r",
      `${PASTE_START}干净的新需求${PASTE_END}`,
      "\r",
    ]);
  });

  test("9. resume_inactive on inactive task passes initialPrompt and resolved tier model", async () => {
    const s = setup([makeTask("t1", { status: "done" })], () =>
      makeDecision({ action: "resume_inactive", modelTier: "deep", cleanPrompt: "接着改样式" }),
    );
    await s.executor.submitPrompt("继续");
    await settle();
    expect(s.resumeCalls).toEqual([{ id: "t1", initialPrompt: "接着改样式", modelId: "kimi-deep" }]);
    expect(s.sentInputs).toHaveLength(0);
    expect(s.records[0]).toMatchObject({ result: "resumed_with_prompt", action: "resume_inactive" });
    expect(s.deps.navigateToTask).toHaveBeenCalledWith("p1", "t1");
  });

  test("10. CAS: resume_inactive on already-idle-alive task falls back to PTY paste instead of double spawn", async () => {
    const s = setup([makeTask("t1", { status: "idle", processAlive: true })], () =>
      makeDecision({ action: "resume_inactive", cleanPrompt: "别重复拉起" }),
    );
    const p = s.executor.submitPrompt("继续");
    await s.clock.advance(250);
    await p;
    expect(s.resumeCalls).toHaveLength(0);
    expect(s.sentInputs[0].data).toBe(`${PASTE_START}别重复拉起${PASTE_END}`);
  });

  test("11. resume failure records failed and never jumps", async () => {
    const s = setup([makeTask("t1", { status: "failed" })], () => makeDecision({ action: "resume_inactive" }));
    s.resumeResult.ok = false;
    await s.executor.submitPrompt("继续");
    await settle();
    expect(s.records[0]).toMatchObject({ result: "failed" });
    expect(s.deps.navigateToTask).not.toHaveBeenCalled();
    expect(s.executor.getSnapshot().phase).toBe("error");
  });

  test("12. create_new uses cleanPrompt & taskName, writes once, and user_navigated prevents focus steal", async () => {
    const s = setup([], (n) => makeDecision({ requestId: `r-new-${n}`, action: "create_new", taskId: undefined, projectId: "p2", taskName: "股息脚本", cleanPrompt: "写股息脚本", autoExecute: true }));
    // 让 decide 延迟，期间用户手动切走
    let resolveD!: (d: RouteDecision) => void;
    (s.deps.decide as ReturnType<typeof vi.fn>).mockImplementationOnce(() => new Promise<RouteDecision>((r) => (resolveD = r)));
    const p = s.executor.submitPrompt("/new 去量化写股息脚本");
    await settle();
    s.state.userEpoch += 1; // 用户手动切项目/任务
    resolveD(makeDecision({ action: "create_new", taskId: undefined, projectId: "p2", taskName: "股息脚本", cleanPrompt: "写股息脚本", modelId: "kimi-deep", modelTier: "deep" }));
    await p;
    await settle();

    expect(s.createCalls).toHaveLength(1);
    expect(s.createCalls[0]).toMatchObject({ projectId: "p2", prompt: "写股息脚本", name: "股息脚本", modelId: "kimi-deep", modelTier: "deep" });
    // handleSubmitTask 模拟里切到了新项目，被 restoreView 恢复回用户手动视图
    expect(s.deps.restoreView).toHaveBeenCalled();
    expect(s.deps.navigateToTask).not.toHaveBeenCalled();
    expect(s.records.filter((r) => r.result === "created")).toHaveLength(1);
    expect(s.records[0]).toMatchObject({ result: "created", navigated: false, blockedReason: "user_navigated" });
    expect(s.executor.getSnapshot().banner?.kind).toBe("goTo");
  });

  test("13. dispatcher_auto_jump=false and window hidden block auto jump with proper reasons", async () => {
    const s1 = setup([makeTask("t1")], () => makeDecision(), { autoJump: false });
    const p1 = s1.executor.submitPrompt("继续");
    await s1.clock.advance(250);
    await p1;
    expect(s1.records[0]).toMatchObject({ navigated: false, blockedReason: "auto_jump_disabled" });

    const s2 = setup([makeTask("t1")], () => makeDecision());
    s2.state.windowVisible = false;
    const p2 = s2.executor.submitPrompt("继续");
    await s2.clock.advance(250);
    await p2;
    expect(s2.records[0]).toMatchObject({ navigated: false, blockedReason: "window_hidden" });
  });

  test("14. revert_jump restores previous view, sends feedback and clears banner", async () => {
    const prevView: ViewSnapshot = { projectId: "p1", selectedTaskId: "t1", isNewTask: false, localSession: null };
    const s = setup([makeTask("t1"), makeTask("t2", { name: "目标2" })], () => makeDecision({ taskId: "t2" }));
    expect(s.executor.getSnapshot()).toBeDefined();
    s.state.view = prevView;
    const p = s.executor.submitPrompt("转到t2");
    await s.clock.advance(250);
    await p;
    expect(s.state.view.selectedTaskId).toBe("t2");
    expect(s.executor.getSnapshot().banner?.kind).toBe("jumped");

    await s.executor.sendFeedback("revert_jump");
    expect(s.state.view).toEqual(prevView);
    expect(s.feedbacks).toEqual([{ requestId: "req-1", correction: "revert_jump" }]);
    expect(s.executor.getSnapshot().banner).toBeNull();

    // 5s 后自动消失验证：再制造一次跳转，推进 5.1s 后 banner 消失
    const p2 = s.executor.submitPrompt("再转一次");
    await s.clock.advance(250);
    await p2;
    expect(s.executor.getSnapshot().banner).not.toBeNull();
    await s.clock.advance(5100);
    expect(s.executor.getSnapshot().banner).toBeNull();
  });

  test("15. clarify / autoExecute=false never sends or jumps; candidate confirm works; feedback reassign/edit_prompt marks correction", async () => {
    const s = setup([makeTask("t1")], () =>
      makeDecision({
        action: "clarify",
        autoExecute: false,
        blockReason: "low_confidence",
        taskId: undefined,
        candidates: [{ taskId: "t1", projectId: "p1", score: 10, reason: "候选1" }],
      }),
    );
    await s.executor.submitPrompt("帮我弄一下那个");
    await settle();
    expect(s.executor.getSnapshot().phase).toBe("confirm");
    expect(s.sentInputs).toHaveLength(0);
    expect(s.deps.navigateToTask).not.toHaveBeenCalled();

    const cp = s.executor.confirmAction({ mode: "target", targetTaskId: "t1" });
    await s.clock.advance(250);
    await cp;
    expect(s.sentInputs).toHaveLength(2);

    await s.executor.sendFeedback("edit_prompt");
    expect(s.feedbacks).toEqual([{ requestId: "req-1", correction: "edit_prompt" }]);
    expect(s.executor.getSnapshot().phase).toBe("idle");
  });

  test("16. 排队消息绝不因目标会话结束/取消/失败/删除或超时而丢弃：会话还在就唤醒，否则自动新建会话送达", async () => {
    // A) 目标 cancelled 但仍有 session：自动 resume 唤醒续发
    const s = setup([makeTask("t1", { status: "running" })], () => makeDecision());
    await s.executor.submitPrompt("需求1");
    setStatus(s.state, "t1", "cancelled");
    s.executor.onTasksChanged(s.state.tasks);
    await settle();
    expect(s.executor.getSnapshot().queue).toHaveLength(0);
    expect(s.resumeCalls).toHaveLength(1);
    expect(s.resumeCalls[0]).toMatchObject({ id: "t1", initialPrompt: "干净的新需求" });
    expect(s.records.some((r) => r.result === "failed")).toBe(false);
    expect(s.records.some((r) => r.result === "resumed_with_prompt")).toBe(true);

    // B) 目标 failed 且无 session：自动在原项目新建会话发送，不丢消息
    const s2 = setup([makeTask("t1", { status: "running", claudeSessionId: undefined })], () => makeDecision());
    await s2.executor.submitPrompt("需求1");
    setStatus(s2.state, "t1", "failed");
    s2.executor.onTasksChanged(s2.state.tasks);
    await settle();
    expect(s2.executor.getSnapshot().queue).toHaveLength(0);
    expect(s2.createCalls).toHaveLength(1);
    expect(s2.createCalls[0]).toMatchObject({ projectId: "p1", prompt: "干净的新需求" });
    expect(s2.records.some((r) => r.result === "failed")).toBe(false);
    expect(s2.records.some((r) => r.result === "created")).toBe(true);

    // C) 目标被删除：同样自动新建会话兜底
    const s3 = setup([makeTask("t1", { status: "running" })], () => makeDecision());
    await s3.executor.submitPrompt("需求1");
    s3.state.tasks = s3.state.tasks.map((t) => (t.id === "t1" ? { ...t, deleted: true } : t));
    s3.executor.onTasksChanged(s3.state.tasks);
    await settle();
    expect(s3.createCalls).toHaveLength(1);
    expect(s3.executor.getSnapshot().queue).toHaveLength(0);

    // D) 不再因等待超时自动丢弃：长时间等待仍保留在队列里
    const s4 = setup([makeTask("t1", { status: "running" })], () => makeDecision());
    await s4.executor.submitPrompt("需求1");
    await s4.clock.advance(60 * 60 * 1000);
    s4.executor.onTasksChanged(s4.state.tasks);
    expect(s4.executor.getSnapshot().queue).toHaveLength(1);
  });

  test("17. latch timeout releases if task never enters running (avoids permanent stall)", async () => {
    const s = setup([makeTask("t1", { status: "running" })], (n) => makeDecision({ requestId: `rq${n}`, cleanPrompt: `msg-${n}` }));
    await s.executor.submitPrompt("a");
    await s.executor.submitPrompt("b");
    setStatus(s.state, "t1", "idle");
    s.executor.onTasksChanged(s.state.tasks);
    await s.clock.advance(250);
    expect(s.sentInputs.length).toBe(2);
    // 若一直没观察到 running（例如没触发 hook），超时 DRAIN_LATCH_TIMEOUT_MS 后仍会自动排下一条
    await s.clock.advance(DRAIN_LATCH_TIMEOUT_MS + 300);
    expect(s.sentInputs.length).toBe(4);
    expect(s.executor.getSnapshot().queue).toHaveLength(0);
  });

  test("18. create_new without valid project fails closed to project_unresolved and never creates", async () => {
    const s = setup([], () => makeDecision({ action: "create_new", projectId: "unknown-p", taskId: undefined }));
    await s.executor.submitPrompt("建个东西");
    await settle();
    expect(s.createCalls).toHaveLength(0);
    expect(s.executor.getSnapshot().decision?.blockReason).toBe("project_unresolved");
  });

  test("19. 两条无关需求：第一条派发慢不阻塞第二条判断与派发（不同会话并行，不互相等待）", async () => {
    const s = setup([makeTask("t1"), makeTask("t2")], () => makeDecision());
    (s.deps.decide as ReturnType<typeof vi.fn>).mockImplementation(async (req: { prompt: string; requestId: string }) =>
      req.prompt === "一"
        ? makeDecision({ requestId: req.requestId, taskId: "t1", cleanPrompt: "一" })
        : makeDecision({ requestId: req.requestId, taskId: "t2", cleanPrompt: "二" }),
    );
    let releaseT1!: () => void;
    const t1Gate = new Promise<void>((resolve) => (releaseT1 = resolve));
    const sent: Array<{ taskId: string; data: string }> = [];
    s.deps.sendInput = vi.fn(async (taskId: string, data: string) => {
      sent.push({ taskId, data });
      if (taskId === "t1" && data.startsWith(PASTE_START)) await t1Gate;
      return true;
    });

    // 连续提交两条无关需求（不等待第一条完成）
    const p1 = s.executor.submitPrompt("一", "p1", "desktop");
    const p2 = s.executor.submitPrompt("二", "p1", "desktop");
    await settle();

    // 第一条的执行还卡在慢速写入，但第二条已经被判断并派发到另一个会话
    expect((s.deps.decide as ReturnType<typeof vi.fn>).mock.calls).toHaveLength(2);
    expect(sent.some((x) => x.taskId === "t2" && x.data.startsWith(PASTE_START))).toBe(true);
    expect(s.executor.getSnapshot().pendingPrompts.some((p) => p.requestId && p.prompt === "一")).toBe(true);

    releaseT1();
    await s.clock.advance(300);
    await Promise.all([p1, p2]);
    expect(sent.some((x) => x.taskId === "t1" && x.data === "\r")).toBe(true);
    expect(sent.some((x) => x.taskId === "t2" && x.data === "\r")).toBe(true);
    expect(s.executor.getSnapshot().pendingPrompts).toHaveLength(0);
  });

  test("20. 待确认（clarify）不阻塞后续无关需求判断与派发；关闭确认后清掉对应待判断项", async () => {
    const s = setup([makeTask("t2")], () => makeDecision());
    (s.deps.decide as ReturnType<typeof vi.fn>).mockImplementation(async (req: { prompt: string; requestId: string }) =>
      req.prompt === "模糊需求"
        ? makeDecision({ requestId: req.requestId, action: "clarify", autoExecute: false, taskId: undefined, cleanPrompt: "模糊需求" })
        : makeDecision({ requestId: req.requestId, taskId: "t2", cleanPrompt: "明确需求" }),
    );
    const p1 = s.executor.submitPrompt("模糊需求");
    const p2 = s.executor.submitPrompt("明确需求");
    await s.clock.advance(300);
    await Promise.all([p1, p2]);

    expect(s.sentInputs.some((x) => x.taskId === "t2" && x.data.startsWith(PASTE_START))).toBe(true);
    expect(s.executor.getSnapshot().phase).toBe("confirm");
    expect(s.executor.getSnapshot().pendingPrompts).toHaveLength(1);
    expect(s.executor.getSnapshot().pendingPrompts[0]).toMatchObject({ prompt: "模糊需求", status: "needs_confirm" });

    s.executor.dismissConfirm();
    expect(s.executor.getSnapshot().pendingPrompts).toHaveLength(0);
    expect(s.executor.getSnapshot().phase).toBe("idle");
  });

  test("21. 重启恢复：排队消息持久化并在重启后继续往前送（有 session 自动唤醒；任务不存在自动新建会话）", async () => {
    const s = setup([makeTask("t1", { status: "running" })], () => makeDecision());
    await s.executor.submitPrompt("重启前排队需求");
    expect(s.executor.getSnapshot().queue).toHaveLength(1);
    const raw = localStorage.getItem("nezha:dispatch-queue");
    expect(raw).toBeTruthy();
    expect(JSON.parse(raw!)[0]).toMatchObject({ prompt: "干净的新需求", taskId: "t1" });

    // 模拟重启：新实例从本地存储恢复队列；目标任务已空闲休眠(done 有 session) → 自动唤醒续发
    const s2 = setup([makeTask("t1", { status: "done" })], () => makeDecision());
    const ex2 = new DispatchExecutor(s2.deps, s2.clock);
    expect(ex2.getSnapshot().queue).toHaveLength(1);
    expect(ex2.getSnapshot().queueNote).toContain("已恢复重启前未送达");
    ex2.onTasksChanged(s2.state.tasks);
    await settle();
    expect(s2.resumeCalls).toHaveLength(1);
    expect(s2.resumeCalls[0]).toMatchObject({ id: "t1", initialPrompt: "干净的新需求" });
    expect(ex2.getSnapshot().queue).toHaveLength(0);
    expect(localStorage.getItem("nezha:dispatch-queue")).toBeNull();

    // 再模拟：重启后目标任务已不存在 → 保留队列并自动在原项目新建会话送达
    const s3 = setup([makeTask("t1", { status: "running" })], () => makeDecision());
    await s3.executor.submitPrompt("重启前排队需求");
    const s4 = setup([], () => makeDecision());
    const ex4 = new DispatchExecutor(s4.deps, s4.clock);
    expect(ex4.getSnapshot().queue).toHaveLength(1);
    ex4.onTasksChanged(s4.state.tasks);
    await settle();
    expect(s4.createCalls).toHaveLength(1);
    expect(s4.createCalls[0]).toMatchObject({ projectId: "p1", prompt: "干净的新需求" });
    expect(ex4.getSnapshot().queue).toHaveLength(0);
  });

  test("22. 排队排空被权限确认拦截时绝不假置 delivered/waiting_reply：原位回队，权限解除后自动续发", async () => {
    const s = setup(
      [makeTask("t1", { status: "running" })],
      (n) => makeDecision({ requestId: `req-block${n}`, cleanPrompt: `第${n}条排队事` }),
    );
    await s.executor.submitPrompt("第1条");
    await s.executor.submitPrompt("第2条");
    const q0 = s.executor.getSnapshot().queue;
    expect(q0).toHaveLength(2);

    // 排空第 1 条时，粘贴与回车之间竞态弹出权限确认（绝不代按回车）
    setStatus(s.state, "t1", "idle");
    s.sendBehavior.onFirstInput = () => setStatus(s.state, "t1", "input_required");
    s.executor.onTasksChanged(s.state.tasks);
    await s.clock.advance(400);
    await settle();

    // 只发了 paste，没有发 "\r"，第 1 条被原位放回队列（attempts=1），第 2 条仍在后面
    expect(s.sentInputs.map((x) => x.data)).toEqual([`${PASTE_START}第1条排队事${PASTE_END}`]);
    const q1 = s.executor.getSnapshot().queue;
    expect(q1).toHaveLength(2);
    expect(q1[0].requestId).toBe(q0[0].requestId);
    expect(q1[0].attempts).toBe(1);
    expect(s.executor.getSnapshot().queueNote).toContain("权限");
    // 绝不发 delivered（后端会把记录置成 waiting_reply 永远等不到 Stop）
    expect(s.activities.filter((a) => a.kind === "delivered" && a.requestId === q0[0].requestId)).toHaveLength(0);
    expect(s.activities.filter((a) => a.kind === "close_reply_record" && a.requestId === q0[0].requestId)).toHaveLength(0);

    // 用户处理完权限回到 idle：latch 到期自动续发第 1 条（粘贴 + 回车），再 FIFO 排空第 2 条
    setStatus(s.state, "t1", "idle");
    s.executor.onTasksChanged(s.state.tasks);
    await s.clock.advance(6000);
    setStatus(s.state, "t1", "idle");
    s.executor.onTasksChanged(s.state.tasks);
    await s.clock.advance(6000);

    expect(s.sentInputs.map((x) => x.data)).toEqual([
      `${PASTE_START}第1条排队事${PASTE_END}`,
      `${PASTE_START}第1条排队事${PASTE_END}`,
      "\r",
      `${PASTE_START}第2条排队事${PASTE_END}`,
      "\r",
    ]);
    expect(s.activities.filter((a) => a.kind === "delivered" && a.requestId === q0[0].requestId)).toHaveLength(1);
    expect(s.activities.filter((a) => a.kind === "delivered" && a.requestId === q0[1].requestId)).toHaveLength(1);
    expect(s.executor.getSnapshot().queue).toHaveLength(0);
  });

  test("23. 排队排空连续 3 次被权限/终端拒写拦截：停止重试并 close_reply_record 写明原因，绝不永久转圈或假 delivered", async () => {
    const s = setup([makeTask("t1", { status: "running" })], () => makeDecision({ requestId: "req-hardblock", cleanPrompt: "一直受阻的追问" }));
    await s.executor.submitPrompt("受阻需求");
    const rid = s.executor.getSnapshot().queue[0].requestId;
    expect(rid).toBeTruthy();

    s.deps.sendInput = vi.fn(async (_taskId: string, data: string) => {
      s.sentInputs.push({ taskId: _taskId, data });
      if (data !== "\r") setStatus(s.state, "t1", "input_required");
      return true;
    });

    for (let i = 0; i < 4; i++) {
      setStatus(s.state, "t1", "idle");
      s.executor.onTasksChanged(s.state.tasks);
      await s.clock.advance(6000);
    }

    // 从未发 Enter（从未真正提交），队列清空，关单 1 次、delivered 0 次、failed 遥测已记录
    expect(s.sentInputs.every((x) => x.data !== "\r")).toBe(true);
    expect(s.executor.getSnapshot().queue).toHaveLength(0);
    expect(s.activities.filter((a) => a.kind === "delivered" && a.requestId === rid)).toHaveLength(0);
    const closeEv = s.activities.filter((a) => a.kind === "close_reply_record" && a.requestId === rid);
    expect(closeEv).toHaveLength(1);
    expect(closeEv[0].replyText).toContain("未自动送达");
    expect(s.records.some((r) => r.requestId === rid && r.result === "failed")).toBe(true);
  });
});

describe("idle auto-sleep queue resume", () => {
  test("queued items targeting a task that auto-exited to done are NOT dropped; resume sends first then FIFO drains rest", async () => {
    const s = setup([makeTask("t1", { status: "running" })], (n) => makeDecision({ requestId: `rq-q${n}`, cleanPrompt: `排队事情${n}` }));
    await s.executor.submitPrompt("第一件事");
    await s.executor.submitPrompt("第二件事");
    expect(s.executor.getSnapshot().queue).toHaveLength(2);

    // 模拟第 1 件未开始时任务被空闲休眠停掉（done + 保留 claudeSessionId）：队列不能直接丢掉
    setStatus(s.state, "t1", "done");
    s.executor.onTasksChanged(s.state.tasks);
    await settle();

    expect(s.executor.getSnapshot().queue).toHaveLength(1);
    expect(s.sentInputs).toHaveLength(0);
    expect(s.resumeCalls).toHaveLength(1);
    expect(s.resumeCalls[0]).toMatchObject({ id: "t1", initialPrompt: "排队事情1" });

    // resume 后任务进入 running（释放 latch），随后回到 idle 时自动排空第 2 件事
    s.executor.onTasksChanged(s.state.tasks);
    setStatus(s.state, "t1", "idle");
    s.executor.onTasksChanged(s.state.tasks);
    await s.clock.advance(200);
    await settle();

    expect(s.executor.getSnapshot().queue).toHaveLength(0);
    expect(s.sentInputs.map((x) => x.data)).toEqual([`${PASTE_START}排队事情2${PASTE_END}`, "\r"]);
  });
});

describe("routing.executed origin 与空壳任务拦截前端契约", () => {
  test("本轮 LLM 路由派发：executed 带 origin=route_llm", async () => {
    const s = setup([makeTask("t1")], () => makeDecision({ cleanPrompt: "补一下单测" }));
    const p = s.executor.submitPrompt("帮我补一下单测");
    await s.clock.advance(300);
    await p;
    expect(s.records).toHaveLength(1);
    expect(s.records[0]).toMatchObject({ action: "continue_active", result: "sent", origin: "route_llm", channel: "desktop" });
  });

  test("定向追问入队后由队列排空：初始 queued 为 route_llm，排空送达为 queue_drain 且共用同一 requestId", async () => {
    const s = setup([makeTask("t1", { status: "running" })], () => makeDecision({ cleanPrompt: "排队的需求" }));
    const p = s.executor.submitPrompt("排队的需求");
    await s.clock.advance(200);
    await p;
    expect(s.records).toHaveLength(1);
    expect(s.records[0]).toMatchObject({ result: "queued", origin: "route_llm" });
    const rid = s.records[0].requestId as string;

    setStatus(s.state, "t1", "idle");
    s.executor.onTasksChanged(s.state.tasks);
    await s.clock.advance(500);
    await settle();

    expect(s.records.length).toBeGreaterThanOrEqual(2);
    const drained = s.records.find((r) => r.origin === "queue_drain");
    expect(drained).toBeDefined();
    expect(drained).toMatchObject({ result: "sent", action: "continue_active", requestId: rid });
  });

  test("定向追问在会话忙碌入队（不经过 decide）：初始入队 executed 带 origin=followup_direct", async () => {
    const s = setup([makeTask("t1", { status: "running" })], () => makeDecision());
    const res = await s.executor.followUpOnTask("t1", "补充一句");
    expect(res.ok).toBe(true);
    expect(s.deps.decide).not.toHaveBeenCalled();
    expect(s.records).toHaveLength(1);
    expect(s.records[0]).toMatchObject({ result: "queued", origin: "followup_direct" });
  });

  test("ambiguous_tiny_input 澄清决策不建任务、不写 executed、桌面进入确认态并展示友好提示", async () => {
    const s = setup(
      [makeTask("t1")],
      () => makeDecision({ action: "clarify", taskId: undefined, projectId: undefined, autoExecute: false, confidence: 0, blockReason: "ambiguous_tiny_input", reason: "你只发了一个简短字符", cleanPrompt: "1" }),
    );
    const p = s.executor.submitPrompt("1");
    await s.clock.advance(100);
    await p;

    expect(s.deps.createTask).not.toHaveBeenCalled();
    expect(s.createCalls).toHaveLength(0);
    expect(s.sentInputs).toHaveLength(0);
    expect(s.records).toHaveLength(0);
    const snap = s.executor.getSnapshot();
    expect(snap.phase).toBe("confirm");
    expect(snap.decision?.blockReason).toBe("ambiguous_tiny_input");
  });
});
