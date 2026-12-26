import { describe, expect, test, vi, type Mock } from "vitest";
import type { CollabPlan, CollabReview, CollabRunRecord, Project, Task } from "../types";
import {
  buildFixPrompt,
  buildReviewerInvokeInput,
  buildSteerPromptForWorker,
  buildWorkerPrompt,
  collabStageLabel,
  computeEffectivePassForMode,
  makeInitialRunRecord,
  shouldSkipReviewForInstruction,
} from "../utils/collabLogic";
import { CollabRunner, type CollabRunnerCallbacks, type CollabRunnerClock, type CollabRunnerIO } from "../utils/collabRunner";

function makePlan(): CollabPlan {
  return {
    goal: "并行完成两个模块",
    acceptanceCriteria: ["模块 A 可用", "模块 B 可用"],
    steps: [{ title: "分工实现", detail: "d", filesHint: "" }],
    suggestedSubtasks: [
      { title: "清单模块", prompt: "负责 deploy/signal_manifest.py", filesHint: "deploy/signal_manifest.py" },
      { title: "验证模块", prompt: "负责 deploy/verify_signals.py", filesHint: "deploy/verify_signals.py" },
    ],
    risks: [],
  };
}

function mkReviewWith(sevs: string[], verdict = "changes_requested"): CollabReview {
  return {
    round: 1,
    verdict,
    effectivePass: verdict === "pass",
    summary: `审查结论（${sevs.join(",") || "无"}）`,
    findings: sevs.map((s, i) => ({
      severity: s,
      file: i % 2 === 0 ? "deploy/signal_manifest.py" : "deploy/verify_signals.py",
      issue: `问题 ${i + 1}（${s}）`,
      suggestion: "修复",
    })),
    checkedCriteria: [],
    durationMs: 50_000,
  };
}

function mkRun(overrides: Partial<CollabRunRecord> = {}): CollabRunRecord {
  return {
    ...makeInitialRunRecord(
      {
        runId: "run_abcd_t",
        projectId: "p1",
        objective: "把两个模块做完",
        originalPrompt: "把两个模块做完",
        difficulty: 4,
        limits: { maxSubtasks: 4, maxFixRounds: 10, maxDurationMinutes: 0, maxTotalTokens: 10000, maxEstimatedCostUsd: 5 },
        parallelWorkers: true,
        verifyCommand: null,
        allowVerify: false,
        modelId: "ccs-claude-ollama--deepseek-v4.1-flash",
        permissionMode: "full_access",
      },
      1_000,
    ),
    stage: "executing",
    plan: makePlan(),
    executorTaskId: "w1",
    workerTaskIds: ["w1", "w2"],
    ...overrides,
  };
}

function mkTask(id: string, status: Task["status"] = "idle"): Task {
  return {
    id,
    projectId: "p1",
    name: id === "w1" ? "清单模块" : "验证模块",
    prompt: `负责 ${id}`,
    agent: "claude",
    permissionMode: "full_access",
    status,
    worktreePath: `/repo/.nezha/worktrees/${id}`,
    claudeSessionPath: `/tmp/sess-${id}.jsonl`,
    createdAt: 1,
    updatedAt: 1,
    collabRole: "worker",
  } as unknown as Task;
}

async function waitFor(cond: () => boolean, timeoutMs = 4000): Promise<void> {
  const t0 = Date.now();
  while (!cond()) {
    if (Date.now() - t0 > timeoutMs) throw new Error("waitFor timeout");
    await new Promise((r) => setTimeout(r, 5));
  }
}

type MergeFn = NonNullable<CollabRunnerCallbacks["mergeWorktreesToWorkspace"]>;
type CompactFn = NonNullable<CollabRunnerCallbacks["compactTaskContext"]>;

interface HarnessOpts {
  run: CollabRunRecord;
  tasks: Task[];
  reviews?: CollabReview[];
  syncImpl?: CollabRunnerIO["syncIntegrationWorktree"];
  steerDecide?: CollabRunnerIO["steerDecide"];
  contextTokens?: number;
  mergeSpy?: Mock<MergeFn>;
  compactSpy?: Mock<CompactFn>;
}

function makeHarness(opts: HarnessOpts) {
  let nowMs = 10_000_000;
  const tasks = opts.tasks;
  const clock: CollabRunnerClock = {
    now: () => nowMs,
    sleep: async (ms) => {
      nowMs += ms;
      await new Promise((r) => setTimeout(r, 0));
    },
  };
  const queue = [...(opts.reviews ?? [])];
  const sentPrompts: Array<{ taskId: string; prompt: string }> = [];
  const events: string[] = [];
  const mergeSpy = opts.mergeSpy ?? vi.fn<MergeFn>(async () => ({ summary: "已合入主工作区（模拟）" }));
  const compactSpy =
    opts.compactSpy ??
    vi.fn<CompactFn>(async (t: Task) => {
      events.push(`compact:${t.id}`);
      return true;
    });
  const io: CollabRunnerIO = {
    runPlanner: vi.fn(async () => makePlan()),
    runReviewer: vi.fn(async (a) => {
      const r = queue.length > 1 ? queue.shift()! : queue[0]!;
      return { ...r, round: Number((a.input as { round?: number })?.round ?? r.round) };
    }),
    getSessionUsage: vi.fn(async () => ({ totalTokens: opts.contextTokens ?? 50_000, contextTokens: opts.contextTokens ?? 50_000, durationSecs: 1 })),
    syncIntegrationWorktree: opts.syncImpl,
    steerDecide: opts.steerDecide,
    saveRun: vi.fn(async () => {}),
  };
  const callbacks: CollabRunnerCallbacks = {
    getTasks: () => tasks,
    getProjects: () => [{ id: "p1", name: "Proj", path: "/repo", lastOpenedAt: 1 } as Project],
    submitNewTask: vi.fn(async () => null),
    resumeTaskWithPrompt: vi.fn(async (task, prompt) => {
      events.push(`send:${task.id}`);
      sentPrompts.push({ taskId: task.id, prompt });
      task.status = "running";
      return true;
    }),
    sendFollowUpToExecutor: vi.fn(async (task, prompt) => {
      events.push(`send:${task.id}`);
      sentPrompts.push({ taskId: task.id, prompt });
      task.status = "running";
      return true;
    }),
    compactTaskContext: compactSpy,
    mergeWorktreesToWorkspace: mergeSpy,
    cancelTask: vi.fn(async (task) => {
      task.status = "cancelled";
    }),
  };
  const runner = new CollabRunner(io, callbacks, clock);
  (runner as unknown as { emit: (runs: CollabRunRecord[]) => void }).emit([opts.run]);
  return { runner, io, tasks, sentPrompts, events, mergeSpy, compactSpy };
}

const INTeg = "/repo/.nezha/worktrees/integ-runabcdt";

describe("A/B/C/D 提速与交付机制改造", () => {
  test("B 纯函数：pragmatic 默认 0 high 即过（medium 不卡交付）、strict 要求无 high/medium 且 verdict=pass；轻指令判定与输出卫生", () => {
    expect(computeEffectivePassForMode({ verdict: "changes_requested", findings: mkReviewWith(["medium", "low"]).findings })).toBe(true);
    expect(computeEffectivePassForMode({ verdict: "changes_requested", findings: mkReviewWith(["high"]).findings })).toBe(false);
    expect(computeEffectivePassForMode({ verdict: "pass", findings: mkReviewWith(["medium"]).findings }, "strict")).toBe(false);
    expect(computeEffectivePassForMode({ verdict: "pass", findings: mkReviewWith(["low"]).findings }, "strict")).toBe(true);

    expect(shouldSkipReviewForInstruction("跑一遍我看看效果")).toBe(true);
    expect(shouldSkipReviewForInstruction("名字叫做小市值理财")).toBe(true);
    expect(shouldSkipReviewForInstruction("把标题改成小市值理财")).toBe(true);
    expect(shouldSkipReviewForInstruction("重构发布模块架构")).toBe(false);
    expect(shouldSkipReviewForInstruction("修复账本精度问题并重新算收益")).toBe(false);

    expect(buildWorkerPrompt({ title: "t", prompt: "p" }, "obj")).toContain("上下文与输出卫生");
    expect(buildFixPrompt("obj", mkReviewWith(["high"]))).toContain("上下文与输出卫生");
    expect(buildSteerPromptForWorker("obj", "ins")).toContain("上下文与输出卫生");
  });

  test("A + B 集成先合再审与实用交付档：集成成功后 Reviewer 只收到唯一集成根，0 high 带 medium 直接过并把 medium 记入延期清单、落地集成结果", async () => {
    const syncMock = vi.fn(async () => ({
      integrationPath: INTeg,
      baseRef: "base_sha_123",
      hasConflicts: false,
      conflictFiles: [],
      summary: "已三方合并完成",
    }));
    const h = makeHarness({
      run: mkRun({ stage: "executing", stageStartedAt: 1_000_000, executorStartedAt: 1_000_000 }),
      tasks: [mkTask("w1", "idle"), mkTask("w2", "idle")],
      reviews: [mkReviewWith(["medium", "low"], "changes_requested")],
      syncImpl: syncMock,
    });
    // 触发 executing 循环（私有 stepRun 用当前 ctrl 驱动）
    (h.runner as unknown as { ctrlMap: Map<string, symbol> }).ctrlMap.set("run_abcd_t", Symbol("t"));
    (h.runner as unknown as { stepRun: (id: string, c: symbol) => Promise<void> }).stepRun(
      "run_abcd_t",
      (h.runner as unknown as { ctrlMap: Map<string, symbol> }).ctrlMap.get("run_abcd_t")!,
    );
    await waitFor(() => h.runner.getRun("run_abcd_t")?.stage === "done", 5000);

    expect(syncMock).toHaveBeenCalledWith(expect.objectContaining({ finalizeOnly: false, taskIds: ["w1", "w2"] }));
    expect(h.io.runReviewer).toHaveBeenCalledTimes(1);
    const invInput = (h.io.runReviewer as ReturnType<typeof vi.fn>).mock.calls[0][0].input as Record<string, unknown>;
    expect(invInput.projectRoot).toBe(INTeg);
    expect(invInput.worktreeRoots).toEqual([]);
    expect(invInput.integrationRoot).toBe(true);
    expect(invInput.baseRef).toBe("base_sha_123");
    expect(invInput.reviewMode).toBe("pragmatic");

    const run = h.runner.getRun("run_abcd_t")!;
    expect(run.fixRoundsCompleted).toBe(0); // medium 没有触发返工
    expect(run.deferredReviewNotes?.some((s) => s.includes("medium"))).toBe(true);
    expect(run.steerMessages?.some((m) => m.text.includes("另有 1 条非阻断 medium 已记入") && m.text.includes(INTeg))).toBe(true);
    await waitFor(() => h.mergeSpy.mock.calls.length === 1, 2000);
    expect(h.mergeSpy.mock.calls[0][0]).toEqual(expect.objectContaining({ projectId: "p1", integrationPath: INTeg }));
  });

  test("A + B 严格档对照：strict 模式下 medium 阻断继续派修，不提前放行到 done", async () => {
    const h = makeHarness({
      run: mkRun({ stage: "reviewing", reviewMode: "strict", reviews: [], stageStartedAt: 1_000_000 }),
      tasks: [mkTask("w1", "idle"), mkTask("w2", "idle")],
      reviews: [mkReviewWith(["medium"], "pass"), mkReviewWith([], "pass")],
    });
    const ctrl = Symbol("strict-test");
    (h.runner as unknown as { ctrlMap: Map<string, symbol> }).ctrlMap.set("run_abcd_t", ctrl);
    void (h.runner as unknown as { stepRun: (id: string, c: symbol) => Promise<void> }).stepRun("run_abcd_t", ctrl);
    await waitFor(() => (h.io.runReviewer as ReturnType<typeof vi.fn>).mock.calls.length >= 1 && h.sentPrompts.length > 0, 3000);
    expect(h.runner.getRun("run_abcd_t")?.fixRoundsCompleted).toBe(1); // medium 在 strict 下派修了一轮
  });

  test("A 集成有冲突：只派 1 个负责人到集成目录解冲突（不动其他 worker），finalize 干净后审集成唯一版本", async () => {
    const syncMock = vi.fn(async (args: { finalizeOnly: boolean }) => ({
      integrationPath: INTeg,
      baseRef: "base_sha_123",
      hasConflicts: !args.finalizeOnly,
      conflictFiles: args.finalizeOnly ? [] : ["CLAUDE.md", "deploy/signals.json"],
      summary: args.finalizeOnly ? "已收尾提交" : "有 2 个文件冲突",
    }));
    const h = makeHarness({
      run: mkRun({ stage: "executing", stageStartedAt: 1_000_000, executorStartedAt: 1_000_000 }),
      tasks: [mkTask("w1", "idle"), mkTask("w2", "idle")],
      reviews: [mkReviewWith([], "pass")],
      syncImpl: syncMock,
    });
    const ctrl = Symbol("integ-conflict");
    (h.runner as unknown as { ctrlMap: Map<string, symbol> }).ctrlMap.set("run_abcd_t", ctrl);
    void (h.runner as unknown as { stepRun: (id: string, c: symbol) => Promise<void> }).stepRun("run_abcd_t", ctrl);

    await waitFor(() => h.sentPrompts.some((p) => p.prompt.includes("集成工作区合并冲突专项处理")), 3000);
    const conflictSends = h.sentPrompts.filter((p) => p.prompt.includes("集成工作区合并冲突专项处理"));
    expect(conflictSends).toHaveLength(1);
    expect(conflictSends[0].taskId).toBe("w1"); // executorTaskId 作为唯一解冲突负责人
    expect(conflictSends[0].prompt).toContain(INTeg);
    expect(conflictSends[0].prompt).toContain("CLAUDE.md");
    expect(conflictSends[0].prompt).toContain("绝对不要改主项目目录");
    expect(h.sentPrompts.filter((p) => p.taskId === "w2")).toHaveLength(0); // 其他 worker 不被派活

    // 模拟负责人解完冲突（状态变 idle），触发 finalizeOnly
    await waitFor(() => h.runner.getRun("run_abcd_t")?.integrationConflictPending === true && h.runner.getRun("run_abcd_t")?.stage === "executing");
    h.tasks.find((t) => t.id === "w1")!.status = "idle";
    await waitFor(() => syncMock.mock.calls.some((c) => (c[0] as { finalizeOnly: boolean }).finalizeOnly === true) && h.runner.getRun("run_abcd_t")?.stage === "done", 6000);
    expect(h.io.runReviewer).toHaveBeenCalledTimes(1);
    expect(h.runner.getRun("run_abcd_t")?.integrationConflictPending).toBe(false);
    expect(h.runner.getRun("run_abcd_t")?.integrationConflictRounds).toBe(0);
  });

  test("A 冲突 3 次自动解仍清不掉时暂停找人给取舍口径（不无限空转）", async () => {
    const syncMock = vi.fn(async (args: { finalizeOnly: boolean }) => ({
      integrationPath: INTeg,
      baseRef: "base_sha_123",
      hasConflicts: true,
      conflictFiles: ["deploy/signals.json"],
      summary: args.finalizeOnly ? "仍有标记" : "冲突",
    }));
    const h = makeHarness({
      run: mkRun({ stage: "executing", stageStartedAt: 1_000_000, executorStartedAt: 1_000_000 }),
      tasks: [mkTask("w1", "idle"), mkTask("w2", "idle")],
      syncImpl: syncMock,
    });
    const ctrl = Symbol("integ-stuck");
    (h.runner as unknown as { ctrlMap: Map<string, symbol> }).ctrlMap.set("run_abcd_t", ctrl);
    void (h.runner as unknown as { stepRun: (id: string, c: symbol) => Promise<void> }).stepRun("run_abcd_t", ctrl);

    // 每次派给 w1 的冲突指令到达后立即模拟它解完但仍有标记（转 idle）
    for (let round = 1; round <= 4; round++) {
      await waitFor(
        () => h.sentPrompts.filter((p) => p.prompt.includes("集成工作区合并冲突专项处理")).length >= round || h.runner.getRun("run_abcd_t")?.stage === "paused_budget",
        5000,
      );
      const st = h.runner.getRun("run_abcd_t")?.stage;
      if (st === "paused_budget") break;
      h.tasks.find((t) => t.id === "w1")!.status = "idle";
      await new Promise((r) => setTimeout(r, 20));
    }
    await waitFor(() => h.runner.getRun("run_abcd_t")?.stage === "paused_budget", 5000);
    expect(h.runner.getRun("run_abcd_t")?.budgetPauseReason).toContain("连续 3 次自动处理仍未清干净");
    expect(h.io.runReviewer).not.toHaveBeenCalled(); // 冲突没解完绝不送去审查
  });

  test("buildReviewerInvokeInput 集成模式下 projectRoot 为集成目录、worktreeRoots 为空、sessionCwd 仍为 worker 原目录以通过会话归属校验", () => {
    const run = mkRun({
      integrationWorktreePath: INTeg,
      integrationBaseRef: "base_sha_x",
      deferredReviewNotes: ["medium：旧延期项"],
      steerMessages: [{ id: "u1", role: "user", text: "持仓不对外写", createdAt: 5 }],
    });
    const input = buildReviewerInvokeInput(run, { id: "p1", name: "P", path: "/repo", lastOpenedAt: 1 } as Project, mkTask("w1"), [mkTask("w1"), mkTask("w2")]) as Record<string, unknown>;
    expect(input.projectRoot).toBe(INTeg);
    expect(input.worktreeRoots).toEqual([]);
    expect(input.baseRef).toBe("base_sha_x");
    expect(input.sessionCwd).toBe("/repo/.nezha/worktrees/w1");
    expect(input.integrationRoot).toBe(true);
    expect(input.deferredNotes).toEqual(["medium：旧延期项"]);
    expect(input.userRecentSteer).toContain("持仓不对外写");
  });

  test("C 上下文减负：修前 contextTokens 超阈值（22 万）先调 compactTaskContext 再下发修复，低于阈值不 compact", async () => {
    const bigReview = mkReviewWith(["high"]);
    const h = makeHarness({
      run: mkRun({ stage: "paused_budget", pausedFromStage: "fixing", reviews: [bigReview], stageStartedAt: 1_000_000 }),
      tasks: [mkTask("w1", "idle"), mkTask("w2", "idle")],
      reviews: [mkReviewWith([], "pass")],
      contextTokens: 480_000,
    });
    const origResume = h.runner.resumeRun.bind(h.runner);
    // pausedFromStage fixing 恢复走 fixing
    expect(h.runner.resumeRun("run_abcd_t", { auto: true })).toBe(true);
    await waitFor(() => h.compactSpy.mock.calls.length >= 1 && h.sentPrompts.length >= 1, 4000);
    expect(h.compactSpy).toHaveBeenCalled();
    // compact 事件排在对应 worker send 之前
    const firstSendIdx = h.events.findIndex((e) => e.startsWith("send:"));
    const firstCompactIdx = h.events.findIndex((e) => e.startsWith("compact:"));
    expect(firstCompactIdx).toBeGreaterThanOrEqual(0);
    expect(firstCompactIdx).toBeLessThan(firstSendIdx);
    expect(h.runner.getRun("run_abcd_t")?.steerMessages?.some((m) => m.text.includes("🧹"))).toBe(true);
    await h.runner.cancelRun("run_abcd_t");
    void origResume;

    const h2 = makeHarness({
      run: mkRun({ stage: "paused_budget", pausedFromStage: "fixing", reviews: [bigReview], stageStartedAt: 1_000_000 }),
      tasks: [mkTask("w1", "idle")],
      reviews: [mkReviewWith([], "pass")],
      contextTokens: 60_000, // 小上下文不 compact
    });
    h2.runner.resumeRun("run_abcd_t", { auto: true });
    await waitFor(() => h2.sentPrompts.length >= 1, 3000);
    expect(h2.compactSpy).not.toHaveBeenCalled();
    await h2.runner.cancelRun("run_abcd_t");
  });

  test("D 轻指令「跑一遍看看效果」：跑完直接到 awaiting_instruction 汇报结果，不调 Reviewer、不合并；后续普通改动指令恢复完整复审", async () => {
    const steerDecide = vi.fn(async (a: { instruction: string; allowedTaskIds: string[] }) => ({
      replyToUser: "收到，安排执行。",
      actions: a.allowedTaskIds.map((id) => ({ targetTaskId: id, instruction: a.instruction, urgency: "checkpoint" })),
    }));
    const h = makeHarness({
      run: mkRun({ stage: "paused_budget", pausedFromStage: "executing", budgetPauseReason: "用户手动暂停编排", activeTargetTaskIds: [], workerTaskIds: ["w1"] }),
      tasks: [mkTask("w1", "idle")],
      reviews: [mkReviewWith([], "pass")],
      steerDecide,
      syncImpl: vi.fn(async () => ({ integrationPath: INTeg, hasConflicts: false, conflictFiles: [], summary: "ok" })),
    });
    const res = await h.runner.steerFromUser("run_abcd_t", "跑一遍我看看效果");
    expect(res.ok).toBe(true);
    expect(h.runner.getRun("run_abcd_t")?.skipReviewOnce).toBe(true);

    await waitFor(() => h.sentPrompts.some((p) => p.taskId === "w1"));
    // 模拟 worker 跑完当前轮（awaiting_review 且给足 idle settle 时间后自动完成）
    h.tasks.find((t) => t.id === "w1")!.status = "awaiting_review";
    await waitFor(() => h.runner.getRun("run_abcd_t")?.stage === "awaiting_instruction", 5000);

    expect(h.io.runReviewer).not.toHaveBeenCalled();
    expect(h.mergeSpy).not.toHaveBeenCalled();
    const r1 = h.runner.getRun("run_abcd_t")!;
    expect(r1.budgetPauseReason).toBeNull();
    expect(r1.skipReviewOnce).toBe(false);
    expect(r1.statusNote).toContain("跳过全套复审");
    expect(collabStageLabel(r1)).toContain("待你指示");
    expect(r1.steerMessages?.some((m) => m.text.includes("已按你的要求完成这轮实跑/微调") && m.text.includes("未合并进主目录"))).toBe(true);

    // 用户看完效果给下一步普通改动指令 → skipReviewOnce 清回 false，走完整流程
    const res2 = await h.runner.steerFromUser("run_abcd_t", "把模块清单逻辑改成按最新交易日过滤");
    expect(res2.ok).toBe(true);
    expect(h.runner.getRun("run_abcd_t")?.skipReviewOnce).toBe(false);
    expect(h.runner.getRun("run_abcd_t")?.stage).toBe("executing");
    await h.runner.cancelRun("run_abcd_t");
  });
});
