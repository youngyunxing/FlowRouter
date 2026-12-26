import { describe, expect, test, vi } from "vitest";
import type { CollabPlan, CollabReview, CollabReviewFinding, CollabRunRecord, Project, Task } from "../types";
import {
  reconcileWorkerAssignments,
  appendWorkerAssignmentHistory,
  summarizeWorkerRecentInstructions,
  assignFixFindingsToWorkers,
  buildAutoContinuePromptForWorker,
  detectPersistentReviewSpin,
  WORKER_ASSIGNMENT_HISTORY_LIMIT,
  WORKER_ASSIGNMENT_INSTRUCTION_MAX,
} from "../utils/collabLogic";
import { CollabRunner, type CollabRunnerCallbacks, type CollabRunnerClock, type CollabRunnerIO } from "../utils/collabRunner";

function makePlan3(): CollabPlan {
  return {
    goal: "做收益内容自动生产",
    acceptanceCriteria: ["内容准确", "按时产出"],
    steps: [{ title: "三步并行", detail: "分工", filesHint: "" }],
    suggestedSubtasks: [
      { title: "封面卡片渲染", prompt: "负责封面卡片渲染与配色", filesHint: "src/cover/" },
      { title: "视频配音合成", prompt: "负责口播音频与配音合成", filesHint: "src/audio/" },
      { title: "外部平台发布", prompt: "负责小红书网页发布对接", filesHint: "src/publish/" },
    ],
    risks: [],
  };
}


function mkReviewBase(pass: boolean): CollabReview {
  return { verdict: pass ? "pass" : "changes_requested", effectivePass: pass, summary: "", findings: [], checkedCriteria: [], round: 1, durationMs: 10 };
}

function mkRun(overrides: Partial<CollabRunRecord> = {}): CollabRunRecord {
  return {
    runId: "run_ledger_t",
    projectId: "p1",
    objective: "做收益内容自动生产",
    originalPrompt: "做收益内容自动生产",
    difficulty: 4,
    stage: "executing",
    statusNote: "执行中",
    limits: { maxSubtasks: 4, maxFixRounds: 10, maxDurationMinutes: 0, maxTotalTokens: 10000, maxEstimatedCostUsd: 5 },
    parallelWorkers: true,
    verifyCommand: null,
    allowVerify: false,
    permissionMode: "full_access",
    modelId: null,
    plan: makePlan3(),
    executorTaskId: "w1",
    workerTaskIds: ["w1", "w2", "w3"],
    fixRoundsCompleted: 0,
    reviews: [],
    startedAt: 1,
    updatedAt: 1,
    stageStartedAt: 1,
    executorStartedAt: 1,
    budgetWindowStartedAt: 1,
    budgetPauseReason: null,
    pausedFromStage: null,
    error: null,
    usedTotalTokens: 0,
    ...overrides,
  };
}

function mkTask(id: string, name: string, prompt: string, status: Task["status"] = "running"): Task {
  return {
    id,
    projectId: "p1",
    name,
    prompt,
    agent: "claude",
    permissionMode: "full_access",
    status,
    createdAt: 1,
    updatedAt: 1,
    worktreePath: `/tmp/wt-${id}`,
    collabRole: "worker",
  } as Task;
}

describe("子 Agent 分工台账与持续派工纯函数", () => {
  test("reconcileWorkerAssignments 兼容旧 run 回填分工并按 taskId 显式绑定 subtask，append 履历限 20 条/1200 字", () => {
    const run = mkRun(); // 无 workerAssignments（旧版落盘 run）
    const tasks = [
      mkTask("w1", "封面卡片渲染", "你是并行 Worker 之一。【分配给你的子任务：封面卡片渲染】负责封面卡片渲染与配色"),
      mkTask("w2", "视频配音合成", "你是并行 Worker 之一。【分配给你的子任务：视频配音合成】负责口播音频与配音合成"),
      mkTask("w3", "外部平台发布", "你是并行 Worker 之一。【分配给你的子任务：外部平台发布】负责小红书网页发布对接"),
    ];
    const rec = reconcileWorkerAssignments(run, tasks);
    expect(rec).toHaveLength(3);
    expect(rec[0]).toMatchObject({ taskId: "w1", subtaskIndex: 0, title: "封面卡片渲染", scopePrompt: "负责封面卡片渲染与配色", filesHint: "src/cover/" });
    expect(rec[2]).toMatchObject({ taskId: "w3", subtaskIndex: 2, scopePrompt: "负责小红书网页发布对接" });

    let wa = rec;
    const now = 1000;
    wa = appendWorkerAssignmentHistory(wa, [{ taskId: "w2", kind: "fix", instruction: "修配音语速", ok: true, statusNote: "第 1 轮修复" }], now);
    const big = "长".repeat(WORKER_ASSIGNMENT_INSTRUCTION_MAX + 200);
    wa = appendWorkerAssignmentHistory(wa, [{ taskId: "w2", kind: "steer", instruction: big, ok: false }], now + 1);
    for (let i = 0; i < 25; i++) {
      wa = appendWorkerAssignmentHistory(wa, [{ taskId: "w2", kind: "steer", instruction: `第${i}次调整`, ok: true }], now + 10 + i);
    }
    const w2 = wa.find((a) => a.taskId === "w2")!;
    expect(w2.history.length).toBe(WORKER_ASSIGNMENT_HISTORY_LIMIT);
    expect(w2.history.every((h) => h.instruction.length <= WORKER_ASSIGNMENT_INSTRUCTION_MAX)).toBe(true);
    expect(w2.history[w2.history.length - 1].instruction).toBe("第24次调整");

    const recent = summarizeWorkerRecentInstructions(w2, 5);
    expect(recent).toHaveLength(5);
    expect(recent[4]).toContain("总控纠偏：第24次调整");
  });

  test("assignFixFindingsToWorkers 按文件/职责精准分给对应 worker，没分到问题的 worker 不出现在分组里", () => {
    const run = mkRun({ workerTaskIds: ["w1", "w2", "w3"], executorTaskId: "w1" });
    const tasks = [
      mkTask("w1", "封面卡片渲染", ""),
      mkTask("w2", "视频配音合成", ""),
      mkTask("w3", "外部平台发布", ""),
    ];
    const findings: CollabReviewFinding[] = [
      { severity: "high", file: "src/cover/card.tsx", issue: "封面圆角样式错位", suggestion: "改卡片样式" },
      { severity: "medium", file: "src/audio/voice.py", issue: "配音语速过快导致口型不同步", suggestion: "调语速" },
      { severity: "low", file: "src/zzz-unknown/qxx.ts", issue: "qqqzzz无人认领通用问题", suggestion: "" },
    ];
    const groups = assignFixFindingsToWorkers(run, tasks, findings);
    const ids = groups.map((g) => g.taskId);
    // w3（外部平台发布）没分到问题 → 不在本轮下发/等待名单里
    expect(ids).not.toContain("w3");
    const w1Group = groups.find((g) => g.taskId === "w1")!;
    const w2Group = groups.find((g) => g.taskId === "w2")!;
    expect(w1Group.findings.some((f) => f.file === "src/cover/card.tsx")).toBe(true);
    expect(w1Group.findings.some((f) => f.file === "src/zzz-unknown/qxx.ts")).toBe(true); // 未知兜底给主执行器
    expect(w2Group.findings.map((f) => f.file)).toEqual(["src/audio/voice.py"]);
    // 每条 finding 恰好分给 1 个 worker，不重复下发
    const flat = groups.flatMap((g) => g.findings.map((f) => f.issue));
    expect(new Set(flat).size).toBe(findings.length);
  });

  test("buildAutoContinuePromptForWorker 带上该子 Agent 的专属分工与最近调整而非只给主目标", () => {
    const run = mkRun();
    const wa = reconcileWorkerAssignments(run, [mkTask("w2", "视频配音合成", "")])[1];
    const withHist = appendWorkerAssignmentHistory([wa], [{ taskId: "w2", kind: "steer", instruction: "语速降到 0.9 倍", ok: true }], 100);
    const prompt = buildAutoContinuePromptForWorker(run.objective, withHist[0], "");
    expect(prompt).toContain("如果当前阶段分配给你的工作已经完成");
    expect(prompt).toContain("语速降到 0.9 倍");
    expect(prompt).toContain("负责口播音频与配音合成");
  });

  test("detectPersistentReviewSpin 认出换说法但卡在相同标识符的死循环，不误伤真正收敛的不同问题", () => {
    const mk = (pass: boolean, fs: Array<[string, string, string]>) => ({
      ...mkReviewBase(pass),
      findings: fs.map(([sev, file, issue]) => ({ severity: sev, file, issue, suggestion: "" })),
    });
    // 同一核心 blocker（auto_click_publish）三轮换不同措辞，高/中数 2 -> 2 -> 3 未减少
    const r1 = mk(false, [["high", "publishers/base.py", "auto_click_publish 默认 True 会自动点击发布"], ["medium", "fetch_qmt.py", "ths_mac 默认截图源"], ["low", "a.py", "风格问题1"], ["low", "b.py", "风格问题2"]]);
    const r2 = mk(false, [["high", "publishers/xiaohongshu.py", "发布器把 allow_publish 与自动点击发布开启，存在误发风险"], ["medium", "src/fetch.py", "同花顺 ths_mac 与融资口径不一致"], ["low", "c.py", "命名建议"]]);
    const r3 = mk(false, [["high", "xiaohongshu.py（另见 CLAUDE.md）", "配置项 auto_click_publish 仍为 True 导致绕过人工确认"], ["medium", "fetch_qmt.py", "ths_mac 截图并非指定来源"], ["medium", "CLAUDE.md", "文档规则描述冲突"]]);
    // 覆盖一下 r2 也带 auto_click_publish 以便 id 锚点三轮交集稳定命中
    r2.findings[0].issue += "（auto_click_publish）";
    const det = detectPersistentReviewSpin([r1, r2], r3);
    expect(det.spinning).toBe(true);
    expect(det.recurringLabels.some((l) => l.includes("auto_click_publish"))).toBe(true);

    // 收敛中（5 -> 3 -> 1 高/中减少）→ 不算打转
    const i1 = mk(false, Array.from({ length: 5 }, (_, i) => ["high", `f${i}.py`, `bug_${i}_x 未修复`] as [string, string, string]));
    const i2 = mk(false, Array.from({ length: 3 }, (_, i) => ["high", `g${i}.py`, `other_bug_${i}_x 未修复`] as [string, string, string]));
    const i3 = mk(false, [["medium", "z.py", "最后一个小问题 last_z_bug"]]);
    expect(detectPersistentReviewSpin([i1, i2], i3).spinning).toBe(false);

    // 同一文件不同新 bug（每轮高/中不共享锚点过半）→ 不算打转
    const n1 = mk(false, [["high", "app.py", "error_alpha_xyz 崩溃"], ["medium", "app.py", "warn_beta_xyz 参数错"], ["medium", "u.py", "u1_unique 问题"]]);
    const n2 = mk(false, [["high", "app.py", "gamma_timeout_qq 超时"], ["medium", "app.py", "delta_null_ww 空值"], ["medium", "v.py", "v1_unique2 问题"]]);
    const n3 = mk(false, [["high", "app.py", "zeta_leak_rr 泄漏"], ["medium", "app.py", "eta_race_yy 竞态"], ["medium", "w.py", "w1_unique3 问题"]]);
    expect(detectPersistentReviewSpin([n1, n2], n3).spinning).toBe(false);
  });
});

// ── Runner 集成测试：手动控制任务状态 + 假时钟 sleep 快进 ──

async function waitFor(cond: () => boolean, timeoutMs = 2000): Promise<void> {
  const t0 = Date.now();
  while (!cond()) {
    if (Date.now() - t0 > timeoutMs) throw new Error("waitFor timeout");
    await new Promise((r) => setTimeout(r, 3));
  }
}

interface FlowHarnessOpts {
  plan?: CollabPlan;
  reviews?: CollabReview[];
  steerDecide?: NonNullable<CollabRunnerIO["steerDecide"]>;
}

function mkReviewResult(verdict: string, findings: CollabReviewFinding[]): CollabReview {
  return {
    verdict,
    effectivePass: verdict === "pass",
    summary: verdict === "pass" ? "审查通过" : "有需要修复的问题",
    findings,
    checkedCriteria: [],
    round: 1,
    durationMs: 10,
  };
}

function makeFlowHarness(opts?: FlowHarnessOpts) {
  let nowMs = 1_000_000;
  const tasks: Task[] = [];
  const sentPrompts: Array<{ taskId: string; prompt: string }> = [];
  const clock: CollabRunnerClock = {
    now: () => nowMs,
    sleep: async (ms) => {
      nowMs += ms;
      await new Promise((r) => setTimeout(r, 0));
    },
  };
  let seq = 0;
  const reviewQueue = [...(opts?.reviews ?? [])];
  const io: CollabRunnerIO = {
    runPlanner: vi.fn(async () => opts?.plan ?? makePlan3()),
    runReviewer: vi.fn(async () => reviewQueue.length > 1 ? reviewQueue.shift()! : reviewQueue[0]!),
    getSessionUsage: vi.fn(async () => ({ totalTokens: 100, contextTokens: 10, durationSecs: 1 })),
    steerDecide: opts?.steerDecide,
    saveRun: vi.fn(async () => {}),
  };
  const callbacks: CollabRunnerCallbacks = {
    getTasks: () => tasks,
    getProjects: () => [{ id: "p1", name: "JQuan", path: "/tmp/jq", lastOpenedAt: 1 } as Project],
    submitNewTask: vi.fn(async (input) => {
      seq += 1;
      const id = `w${seq}`;
      tasks.push({
        ...mkTask(id, input.name ?? `子${seq}`, input.prompt, "running"),
        collabRole: input.collabRole,
      });
      return id;
    }),
    sendFollowUpToExecutor: vi.fn(async (task, prompt) => {
      sentPrompts.push({ taskId: task.id, prompt });
      task.status = "running";
      return true;
    }),
    resumeTaskWithPrompt: vi.fn(async (task, prompt) => {
      sentPrompts.push({ taskId: task.id, prompt });
      task.status = "running";
      return true;
    }),
    getLatestReplyExcerpt: vi.fn(async (task) => `${task.name}的汇报摘要`),
    cancelTask: vi.fn(async (task) => {
      task.status = "cancelled";
    }),
  };
  const runner = new CollabRunner(io, callbacks, clock);
  return {
    runner,
    io,
    callbacks,
    tasks,
    sentPrompts,
    setTaskStatus: (id: string, s: Task["status"]) => {
      const t = tasks.find((x) => x.id === id);
      if (t) {
        t.status = s;
        t.updatedAt = nowMs;
      }
    },
  };
}

describe("子 Agent 持续派工与台账 Runner 集成", () => {
  test("并行 fixing 只给相关 worker 发各自修复意见、不碰无关 worker，且只等收到修复活的 worker 完成本轮（根因修复）", async () => {
    const failReview = mkReviewResult("fail", [
      { severity: "high", file: "src/cover/card.tsx", issue: "封面卡片圆角不对", suggestion: "改圆角" },
      { severity: "medium", file: "src/audio/voice.py", issue: "配音语速过快", suggestion: "降语速" },
    ]);
    const passReview = mkReviewResult("pass", []);
    const h = makeFlowHarness({ reviews: [failReview, passReview] });
    const runId = h.runner.startRun({
      projectId: "p1",
      objective: "做收益内容自动生产",
      originalPrompt: "做收益内容自动生产",
      difficulty: 4,
      limits: {},
      parallelWorkers: true,
      allowVerify: false,
      permissionMode: "full_access",
    });

    await waitFor(() => h.tasks.length === 3 && h.runner.getRun(runId)?.stage === "executing");
    const [t1, t2, t3] = h.tasks; // w1=封面, w2=配音, w3=发布
    expect(h.runner.getRun(runId)?.workerAssignments).toHaveLength(3); // 初始建档含分工与 initial 履历

    // 第一轮全部跑完 → 进入 Reviewer 第 1 次（fail）→ fixing 按归属分发
    for (const t of h.tasks) h.setTaskStatus(t.id, "awaiting_review");
    await waitFor(() => h.runner.getRun(runId)?.stage === "executing" && (h.runner.getRun(runId)?.fixRoundsCompleted ?? 0) === 1, 3000);

    const fixSends = h.sentPrompts.filter((p) => p.prompt.includes("协同并行修复"));
    expect(fixSends.map((s) => s.taskId).sort()).toEqual(["w1", "w2"]); // 只发给分到问题的 w1/w2，没发给发布 w3！
    expect(fixSends.find((s) => s.taskId === "w1")?.prompt).toContain("封面卡片圆角不对");
    expect(fixSends.find((s) => s.taskId === "w1")?.prompt).not.toContain("配音语速过快");
    expect(fixSends.find((s) => s.taskId === "w2")?.prompt).toContain("配音语速过快");

    const midRun = h.runner.getRun(runId)!;
    expect((midRun.activeTargetTaskIds ?? []).sort()).toEqual(["w1", "w2"]);
    // 台账记录了各自修复内容
    const wa1 = midRun.workerAssignments?.find((a) => a.taskId === "w1");
    expect(wa1?.history.some((x) => x.kind === "fix" && x.instruction.includes("封面卡片圆角不对"))).toBe(true);
    const wa3 = midRun.workerAssignments?.find((a) => a.taskId === "w3");
    expect(wa3?.history.some((x) => x.kind === "fix")).toBe(false);

    // 关键：w1/w2 完成本轮后，即使 w3 一直是 idle（从未收到本轮修复），本轮也不会干等 w3，直接进第 2 次 Reviewer 并通过收尾
    h.setTaskStatus(t1.id, "awaiting_review");
    h.setTaskStatus(t2.id, "awaiting_review");
    expect(t3.status).not.toBe("running"); // t3 本轮从未跑过
    await waitFor(() => h.runner.getRun(runId)?.stage === "done", 3000);
    expect(h.io.runReviewer).toHaveBeenCalledTimes(2);
    expect(h.runner.getRun(runId)?.activeTargetTaskIds ?? []).toHaveLength(0);
    await h.runner.cancelRun(runId);
  });

  test("总控首次裁决失败自动重试 1 次成功；部分 worker 纠偏只等目标 worker；下一轮裁决能看到职责与派工履历与最近对话", async () => {
    let call = 0;
    let decideArgsSeen: Parameters<NonNullable<CollabRunnerIO["steerDecide"]>>[0] | null = null;
    const steerDecide: NonNullable<CollabRunnerIO["steerDecide"]> = vi.fn(async (a) => {
      call += 1;
      decideArgsSeen = a;
      if (call === 1) throw new Error("planner transient timeout");
      if (call === 2) {
        return {
          replyToUser: "只安排封面卡片子 Agent 改白底",
          actions: [{ targetTaskId: "w1", instruction: "封面改成白底", urgency: "checkpoint" }],
        };
      }
      // 第 3 次纯咨询，不派活
      return { replyToUser: "封面正在改白底，其他没动", actions: [] };
    });
    const h = makeFlowHarness({ steerDecide, reviews: [mkReviewResult("pass", [])] });
    const runId = h.runner.startRun({
      projectId: "p1",
      objective: "做收益内容自动生产",
      originalPrompt: "做收益内容自动生产",
      difficulty: 4,
      limits: {},
      parallelWorkers: true,
      allowVerify: false,
      permissionMode: "full_access",
    });
    await waitFor(() => h.tasks.length === 3 && h.runner.getRun(runId)?.stage === "executing");

    // 先让三个 worker 都完成初始轮进入稳态 idle，隔离初始轮干扰
    for (const t of h.tasks) h.setTaskStatus(t.id, "idle");
    await new Promise((r) => setTimeout(r, 5));
    const reviewsBeforeSteer = (h.io.runReviewer as ReturnType<typeof vi.fn>).mock.calls.length;
    // 保持 running 的两个无关 worker 模拟还在干别的活
    const res = await h.runner.steerFromUser(runId, "封面改成白底");
    expect(res.ok).toBe(true); // 第 1 次抛错 → 自动重试第 2 次成功
    expect(steerDecide).toHaveBeenCalledTimes(2);
    expect(h.sentPrompts.map((s) => s.taskId)).toEqual(["w1"]); // 只发给 w1

    // 只把 w1 改为完成态（w2/w3 保持 running 在干别的活）→ 本轮只等 w1，照样能进入 Reviewer 并完成
    h.setTaskStatus("w1", "awaiting_review");
    await waitFor(() => h.runner.getRun(runId)?.stage === "done", 3000);
    expect((h.io.runReviewer as ReturnType<typeof vi.fn>).mock.calls.length).toBe(reviewsBeforeSteer + 1);

    // 接着再发一句咨询 → 裁决器收到的输入里带 w1 的固定职责、刚记的派工履历和之前用户对话
    const res2 = await h.runner.steerFromUser(runId, "刚才让谁改封面来着？进度如何");
    expect(res2.ok).toBe(true);
    const lastArgs = decideArgsSeen as unknown as Parameters<NonNullable<CollabRunnerIO["steerDecide"]>>[0];
    expect(lastArgs).not.toBeNull();
    expect(lastArgs!.recentDialog).toContain("封面改成白底");
    const w1Brief = lastArgs!.workers.find((w) => w.taskId === "w1")!;
    expect(w1Brief.roleScope).toContain("负责封面卡片渲染与配色");
    expect(w1Brief.recentInstructions?.some((s) => s.includes("封面改成白底"))).toBe(true);
    expect(h.sentPrompts.filter((s) => s.taskId !== "w1")).toHaveLength(0); // 全程没给 w2/w3 发过任何指令
    await h.runner.cancelRun(runId);
  });

  test("总控裁决连续 2 次失败或未配置 steerDecide 时：绝不 fallback 全员群发，也不写任何子 Agent", async () => {
    let n = 0;
    const alwaysFail: NonNullable<CollabRunnerIO["steerDecide"]> = vi.fn(async () => {
      n += 1;
      throw new Error("down");
    });
    const h = makeFlowHarness({ steerDecide: alwaysFail });
    const runId = h.runner.startRun({
      projectId: "p1",
      objective: "做收益内容自动生产",
      originalPrompt: "做收益内容自动生产",
      difficulty: 4,
      limits: {},
      parallelWorkers: true,
      allowVerify: false,
      permissionMode: "full_access",
    });
    await waitFor(() => h.tasks.length === 3 && h.runner.getRun(runId)?.stage === "executing");
    const res = await h.runner.steerFromUser(runId, "把封面改一下");
    expect(res.ok).toBe(false);
    expect(n).toBe(2); // 初次 + 自动重试 1 次 = 2 次
    expect(h.sentPrompts).toHaveLength(0);
    await h.runner.cancelRun(runId);
  });

  test("旧 run 无 workerAssignments 时总控 steer 自动回填分工档案并持久化改写后指令原文", async () => {
    const h = makeFlowHarness({
      steerDecide: vi.fn(async () => ({
        replyToUser: "已派给配音子 Agent",
        actions: [{ targetTaskId: "w2", instruction: "配音语速降到0.9倍", urgency: "checkpoint" }],
      })),
    });
    // 构造无台账的 legacy run 直接 hydrate（任务已存在于 getTasks）
    h.tasks.push(
      mkTask("w1", "封面卡片渲染", "封面分工原文"),
      mkTask("w2", "视频配音合成", "配音分工原文", "idle"),
      mkTask("w3", "外部平台发布", "发布分工原文"),
    );
    const legacy = mkRun({ runId: "run_legacy_steer", executorTaskId: "w1", workerTaskIds: ["w1", "w2", "w3"], steerDecide: undefined } as Partial<CollabRunRecord>);
    h.runner.hydrate([legacy]);
    // 裁决 mock 在 io 上
    (h.io as CollabRunnerIO).steerDecide = async () => ({
      replyToUser: "已派给配音子 Agent",
      actions: [{ targetTaskId: "w2", instruction: "配音语速降到0.9倍", urgency: "checkpoint" }],
    });
    const res = await h.runner.steerFromUser("run_legacy_steer", "配音语速慢一点");
    expect(res.ok).toBe(true);
    const r = h.runner.getRun("run_legacy_steer")!;
    expect(r.workerAssignments?.map((a) => a.taskId)).toEqual(["w1", "w2", "w3"]);
    const w2 = r.workerAssignments?.find((a) => a.taskId === "w2");
    expect(w2?.scopePrompt).toBeTruthy();
    expect(w2?.history.some((x) => x.kind === "steer" && x.instruction === "配音语速降到0.9倍" && x.ok)).toBe(true);
    expect((r.activeTargetTaskIds ?? [])).toContain("w2");
    await h.runner.cancelRun("run_legacy_steer");
  });


  test("Reviewer 连续 3 轮换措辞重复同一参数 blocker → 自动暂停、推微信通知并写🔔，用户回一句方向后自动继续到完成", async () => {
    const mkSpinReview = (issueText: string, extraCount: number) => ({
      ...mkReviewBase(false),
      findings: [
        { severity: "high", file: "publishers/xiaohongshu.py", issue: issueText, suggestion: "改默认值" },
        { severity: "medium", file: "run_daily.py", issue: `缺统一入口（${issueText.slice(0, 6)}）`, suggestion: "补入口" },
        ...Array.from({ length: extraCount }, (_, i) => ({ severity: "low", file: `style${i}.py`, issue: `风格${i}`, suggestion: "" })),
      ],
    });
    const reviews = [
      mkSpinReview("auto_click_publish 默认 True 会自动发布", 0),
      mkSpinReview("发布器默认开启自动发布（auto_click_publish=True）", 0),
      mkSpinReview("auto_click_publish 参数未改成 False 存在误发", 1),
      mkReviewBase(true), // 用户给方向恢复后的第 4 次审查通过
    ];
    const steerDecide = vi.fn(async () => ({
      replyToUser: "已按你的拍板把默认改为不自动发布",
      actions: [{ targetTaskId: "w1", instruction: "把 auto_click_publish 默认改为 False，并补齐 run_daily.py", urgency: "checkpoint" as const }],
    }));
    const h = makeFlowHarness({ reviews, steerDecide });
    const notifySpy = vi.fn();
    h.callbacks.notifyHumanNeeded = notifySpy;
    const runId = h.runner.startRun({
      projectId: "p1", objective: "做收益内容自动生产", originalPrompt: "做收益内容自动生产",
      difficulty: 4, limits: {}, parallelWorkers: true, allowVerify: false, permissionMode: "full_access",
    });
    // 手动驱动每一轮 executing 的派活目标完成本轮输出，让它依次走到 3 次审查
    let handledRound = -1;
    const t0 = Date.now();
    while (Date.now() - t0 < 8000) {
      const r = h.runner.getRun(runId)!;
      if (r.stage === "paused_budget") break;
      if (r.stage === "executing" && r.fixRoundsCompleted !== handledRound) {
        await new Promise((res) => setTimeout(res, 10));
        const cur = h.runner.getRun(runId)!;
        if (cur.stage === "executing" && cur.fixRoundsCompleted === r.fixRoundsCompleted) {
          handledRound = cur.fixRoundsCompleted;
          const ids = cur.activeTargetTaskIds?.length ? cur.activeTargetTaskIds : h.tasks.map((t) => t.id);
          for (const id of ids) h.setTaskStatus(id, "awaiting_review");
        }
      }
      await new Promise((res) => setTimeout(res, 3));
    }
    expect(h.runner.getRun(runId)?.stage).toBe("paused_budget");
    const pausedRun = h.runner.getRun(runId)!;
    expect(pausedRun.budgetPauseReason).toContain("连续 3 次审查");
    expect(pausedRun.budgetPauseReason).toContain("auto_click_publish");
    expect(notifySpy).toHaveBeenCalledTimes(1);
    expect(pausedRun.steerMessages?.some((m) => m.text.startsWith("🔔 需要你拍板"))).toBe(true);
    // 前 3 轮审查只让相关 worker 收到过修复，没有原地无限修到第 4/5 轮才停
    expect(reviews.length - 4).toBe(0);
    expect((h.io.runReviewer as ReturnType<typeof vi.fn>).mock.calls.length).toBe(3);

    // 用户在总入口直接给一句方向 → 自动驱动执行（走总控 steer）并审过完成，无需点恢复按钮
    h.sentPrompts.length = 0;
    for (const t of h.tasks) h.setTaskStatus(t.id, "idle");
    const steerRes = await h.runner.steerFromUser(runId, "就按用户安全规则改：默认不自动点发布");
    expect(steerRes.ok).toBe(true);
    await new Promise((res) => setTimeout(res, 12));
    for (const id of h.runner.getRun(runId)?.activeTargetTaskIds ?? []) h.setTaskStatus(id, "awaiting_review");
    for (const t of h.tasks) if (t.status === "running") h.setTaskStatus(t.id, "awaiting_review");
    await waitFor(() => h.runner.getRun(runId)?.stage === "done", 4000);
    await h.runner.cancelRun(runId);
  });

});
