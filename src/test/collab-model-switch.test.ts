import { describe, expect, test, vi } from "vitest";
import type { CollabPlan, CollabReview, CollabRunRecord, Project, Task } from "../types";
import {
  STALLED_RUNNING_NO_OUTPUT_MS,
  parseModelSwitchIntent,
  pickProfileModelIdForKey,
} from "../utils/collabLogic";
import { CollabRunner, type CollabRunnerCallbacks, type CollabRunnerClock, type CollabRunnerIO } from "../utils/collabRunner";
import {
  clearStartupResumeGuard,
  markExternalSessionRestart,
  shouldSkipStartupResume,
} from "../utils/startupResumeGuard";

const DEEPSEEK_MODEL_ID = "ccs-claude-ollama--deepseek-v4.1-flash";
const KIMI_MODEL_ID = "ccs-claude-kimi--k3.2-flash";

function makePlan2(): CollabPlan {
  return {
    goal: "完成两个模块",
    acceptanceCriteria: ["功能可用"],
    steps: [{ title: "并行", detail: "分工", filesHint: "" }],
    suggestedSubtasks: [
      { title: "QMT 数据源接入", prompt: "负责 QMT 行情与融资数据拉取", filesHint: "src/qmt/" },
      { title: "策略回测与展示", prompt: "负责策略回测与报告展示", filesHint: "src/backtest/" },
    ],
    risks: [],
  };
}

function mkReviewPass(): CollabReview {
  return { verdict: "pass", effectivePass: true, summary: "审查通过", findings: [], checkedCriteria: [], round: 1, durationMs: 10 };
}

function mkRun(overrides: Partial<CollabRunRecord> = {}): CollabRunRecord {
  return {
    runId: "run_model_sw",
    projectId: "p1",
    objective: "完成行情与策略两个模块",
    originalPrompt: "完成行情与策略两个模块",
    difficulty: 4,
    stage: "executing",
    statusNote: "执行中",
    limits: { maxSubtasks: 4, maxFixRounds: 10, maxDurationMinutes: 0, maxTotalTokens: 10000, maxEstimatedCostUsd: 5 },
    parallelWorkers: true,
    verifyCommand: null,
    allowVerify: false,
    permissionMode: "full_access",
    modelId: KIMI_MODEL_ID,
    plan: makePlan2(),
    executorTaskId: "w1",
    workerTaskIds: ["w1", "w2"],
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
    activeTargetTaskIds: ["w1", "w2"],
    ...overrides,
  };
}

function mkTask(id: string, name: string, status: Task["status"] = "running", modelId = KIMI_MODEL_ID): Task {
  return {
    id,
    projectId: "p1",
    name,
    prompt: `【分配给你的子任务：${name}】原分工内容`,
    agent: "claude",
    permissionMode: "full_access",
    status,
    modelId,
    claudeSessionId: `sess-${id}`,
    createdAt: 1,
    updatedAt: 1,
    worktreePath: `/tmp/wt-${id}`,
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

function makeSwitchHarness(opts?: {
  tasks?: Task[];
  run?: CollabRunRecord;
  steerDecide?: CollabRunnerIO["steerDecide"];
  progressMtimeOffsetMs?: number;
  restartOk?: boolean;
}) {
  let nowMs = 10_000_000;
  const tasks: Task[] = opts?.tasks ? [...opts.tasks] : [mkTask("w1", "QMT 数据源接入"), mkTask("w2", "策略回测与展示")];
  const restartCalls: Array<{ taskId: string; modelId?: string | null; prompt: string; at: number }> = [];
  const pasteCalls: Array<{ taskId: string; prompt: string }> = [];
  let progressOffsetMs = opts?.progressMtimeOffsetMs ?? 3 * 60 * 60_000;
  const clock: CollabRunnerClock = {
    now: () => nowMs,
    sleep: async (ms) => {
      nowMs += ms;
      await new Promise((r) => setTimeout(r, 0));
    },
  };
  const io: CollabRunnerIO = {
    runPlanner: vi.fn(async () => makePlan2()),
    runReviewer: vi.fn(async () => mkReviewPass()),
    getSessionUsage: vi.fn(async () => ({ totalTokens: 100, contextTokens: 10, durationSecs: 1 })),
    getTaskProgressSignals: vi.fn(async (ids: string[]) =>
      ids.map((id) => ({
        taskId: id,
        sessionBytes: 100_000,
        sessionMtimeMs: nowMs - progressOffsetMs,
      })),
    ),
    resolveModelIdForKey: vi.fn(async (key: string) => (key === "deepseek" ? DEEPSEEK_MODEL_ID : key === "kimi" ? KIMI_MODEL_ID : null)),
    steerDecide: opts?.steerDecide,
    saveRun: vi.fn(async () => {}),
  };
  const callbacks: CollabRunnerCallbacks = {
    getTasks: () => tasks,
    getProjects: () => [{ id: "p1", name: "Proj", path: "/tmp/proj", lastOpenedAt: 1 } as Project],
    submitNewTask: vi.fn(async () => null),
    resumeTaskWithPrompt: vi.fn(async (task, prompt) => {
      pasteCalls.push({ taskId: task.id, prompt });
      task.status = "running";
      return true;
    }),
    sendFollowUpToExecutor: vi.fn(async (task, prompt) => {
      pasteCalls.push({ taskId: task.id, prompt });
      task.status = "running";
      return true;
    }),
    restartTaskWithModel: vi.fn(async (task, prompt, targetModelId) => {
      restartCalls.push({ taskId: task.id, modelId: targetModelId, prompt, at: nowMs });
      const t = tasks.find((x) => x.id === task.id)!;
      if (targetModelId) t.modelId = targetModelId;
      t.status = opts?.restartOk === false ? "failed" : "running";
      return opts?.restartOk === false ? { ok: false, error: "模拟重启失败" } : { ok: true, modelId: t.modelId };
    }),
    cancelTask: vi.fn(async (task) => {
      task.status = "cancelled";
    }),
  };
  const runner = new CollabRunner(io, callbacks, clock);
  if (opts?.run) {
    runner.hydrate([opts.run]);
  }
  return { runner, io, callbacks, tasks, restartCalls, pasteCalls, setProgressOffsetMs: (ms: number) => { progressOffsetMs = ms; } };
}

describe("会话级切模型与僵尸 running 解卡", () => {
  test("parseModelSwitchIntent 识别口语与总控改写长句（同时出现停用 Kimi + 改用 DeepSeek 时目标是 DeepSeek），纯咨询不误触发", () => {
    expect(parseModelSwitchIntent("切换到 Deepseek。然后继续")).toEqual({ targetModelKey: "deepseek" });
    expect(
      parseModelSwitchIntent(
        "停用 Kimi（5 小时额度已达上限，持续报 429），请先将当前执行模型切换为 DeepSeek，然后基于当前已有改动继续完成你的子任务。",
      ),
    ).toEqual({ targetModelKey: "deepseek" });
    expect(parseModelSwitchIntent("Kimi 额度用完了，后续推理改用 deepseek-v4.1")).toEqual({ targetModelKey: "deepseek" });
    expect(parseModelSwitchIntent("切到 Kimi 继续")).toEqual({ targetModelKey: "kimi" });
    expect(parseModelSwitchIntent("停用 Kimi，后续推理改用当前 fast 档")).toBeNull();
    expect(parseModelSwitchIntent("DeepSeek 的额度还够吗？会不会也 429？")).toBeNull();
    expect(parseModelSwitchIntent("继续把剩下的功能做完")).toBeNull();
  });

  test("pickProfileModelIdForKey 去掉 [1m] 后缀、优先命中 tiers.fast/standard 对应 profile", () => {
    const profiles = [
      { id: "ccs-claude-other--deepseek-lite", label: "other · deepseek-lite", provider: "other" },
      { id: DEEPSEEK_MODEL_ID, label: "ollama · deepseek-v4.1-flash", provider: "ollama" },
      { id: KIMI_MODEL_ID, label: "kimi · k3.2-flash", provider: "kimi" },
    ];
    expect(pickProfileModelIdForKey(profiles, "deepseek")).toBe("ccs-claude-other--deepseek-lite");
    expect(pickProfileModelIdForKey(profiles, "deepseek", [DEEPSEEK_MODEL_ID + "[1m]"])).toBe(DEEPSEEK_MODEL_ID);
    expect(pickProfileModelIdForKey(profiles, "kimi")).toBe(KIMI_MODEL_ID);
    expect(pickProfileModelIdForKey(profiles, "nonexistent-model")).toBeNull();
  });

  test("用户直接说「切换到 Deepseek。然后继续」→ 编排器直接 --resume 切模型重启目标 worker、清空旧积压、不依赖 steerDecide、不发文字冒充切换", async () => {
    const steerDecide = vi.fn(async () => {
      throw new Error("429 quota exceeded"); // 即使总控模型本身也 429，明确切模型指令照样生效
    });
    const run2 = mkRun({
      runId: "run_direct_sw",
      pendingSteers: [{ taskId: "w1", instruction: "旧的总控换模型文字指令（积压未发）", urgency: "checkpoint", createdAt: 123 }],
    });
    // 手动注入干净 run（不走 hydrate 自动 resume）
    const h2 = makeSwitchHarness({ steerDecide });
    (h2.runner as unknown as { emit: (runs: CollabRunRecord[]) => void }).emit([run2]);

    const res = await h2.runner.steerFromUser("run_direct_sw", "切换到 Deepseek。然后继续");
    expect(res.ok).toBe(true);
    expect(steerDecide).not.toHaveBeenCalled();

    expect(h2.restartCalls).toHaveLength(2);
    expect(h2.restartCalls.map((c) => c.taskId)).toEqual(["w1", "w2"]);
    for (const c of h2.restartCalls) {
      expect(c.modelId).toBe(DEEPSEEK_MODEL_ID);
      expect(c.prompt).toContain("【编排器已完成会话级模型切换】");
      expect(c.prompt).toContain("当前运行的模型就是 DeepSeek");
      expect(c.prompt).toContain("切换到 Deepseek。然后继续");
    }
    const cur = h2.runner.getRun("run_direct_sw")!;
    expect(cur.stage).toBe("executing");
    expect(cur.pendingSteers ?? []).toEqual([]);
    expect(cur.activeTargetTaskIds).toEqual(["w1", "w2"]);
    expect(cur.steerMessages?.some((m) => m.role === "hub" && m.text.includes("已直接重启会话完成切模型") && m.text.includes("DeepSeek"))).toBe(true);
    expect(cur.workerAssignments?.find((a) => a.taskId === "w1")?.history.some((x) => x.kind === "steer" && x.ok)).toBe(true);

    await h2.runner.cancelRun("run_direct_sw");
  });

  test("模拟 App ⌘Q 重开自动断点恢复：落盘的 4 条 checkpoint 换 DeepSeek 指令即使 task 标 running，也被泵自动转成会话级 DeepSeek 重启并一路推进到 done", async () => {
    const realQueueInstruction =
      "请先将当前执行模型切换为 DeepSeek（当前 Kimi 模型 5 小时额度已耗尽持续报 429），然后基于当前已有改动继续完成你的子任务。若当前会话无法由你自行切换模型或仍持续报 429，不要反复重试空转，在回复里明确写出「需编排器以 DeepSeek 重启本会话」后结束本轮。";
    const persisted = mkRun({
      runId: "run_restart_pump",
      stage: "executing",
      pausedFromStage: null,
      statusNote: "正在按你的总入口指令驱动子 Agent 执行调整，完成后照常进入审查…",
      pendingSteers: [
        { taskId: "w1", instruction: realQueueInstruction, urgency: "checkpoint", createdAt: 101 },
        { taskId: "w2", instruction: realQueueInstruction, urgency: "checkpoint", createdAt: 102 },
        { taskId: "w1", instruction: realQueueInstruction + "（补充）", urgency: "checkpoint", createdAt: 103 },
        { taskId: "w2", instruction: realQueueInstruction + "（补充）", urgency: "checkpoint", createdAt: 104 },
      ],
    });
    const h = makeSwitchHarness({ run: persisted });
    expect(h.runner.getRun("run_restart_pump")?.pendingSteers?.length).toBe(4); // 落盘恢复后在泵执行前仍有 4 条

    // 等自动 resumeRun → stepRun executing → 立即泵队列；同一 worker 重复的 2 条合并为 1 次会话重启（共 2 次），4 条积压全部出队
    await waitFor(() => h.restartCalls.length === 2, 5000);
    await waitFor(() => (h.runner.getRun("run_restart_pump")?.pendingSteers ?? []).length === 0, 2000);
    expect(h.restartCalls.map((c) => c.taskId).sort()).toEqual(["w1", "w2"]);
    for (const c of h.restartCalls) {
      expect(c.modelId).toBe(DEEPSEEK_MODEL_ID);
      expect(c.prompt).toContain("当前运行的模型就是 DeepSeek");
    }
    expect(h.pasteCalls).toHaveLength(0); // 没有走「文字贴进 running 会话」的老路
    const mid = h.runner.getRun("run_restart_pump")!;
    expect(mid.stage).toBe("executing");
    expect(mid.steerMessages?.some((m) => m.text.includes("已在会话层面将子 Agent") && m.text.includes("DeepSeek"))).toBe(true);

    // 子 Agent 切到 DeepSeek 后开始干活并完成本轮 → 自动进入 Reviewer → pass → done
    for (const t of h.tasks) t.status = "awaiting_review";
    await waitFor(() => h.runner.getRun("run_restart_pump")?.stage === "done", 8000);
    expect(h.io.runReviewer).toHaveBeenCalledTimes(1);
  });

  test("input_required 权限/提问菜单绝不打断：只切非菜单 worker，其余如实告知未切换原因", async () => {
    const t1 = mkTask("w1", "QMT 数据源接入", "idle");
    const t2 = mkTask("w2", "策略回测与展示", "input_required");
    const h = makeSwitchHarness({ tasks: [t1, t2] });
    const run = mkRun({ stage: "paused_budget", pausedFromStage: "executing", budgetPauseReason: "需要确认：子 Agent 等待提问" });
    (h.runner as unknown as { emit: (runs: CollabRunRecord[]) => void }).emit([run]);

    const res = await h.runner.steerFromUser("run_model_sw", "切换到 DeepSeek 继续");
    expect(res.ok).toBe(true);
    expect(h.restartCalls).toHaveLength(1);
    expect(h.restartCalls[0].taskId).toBe("w1");
    expect(t2.status).toBe("input_required");
    expect(res.replyText).toContain("未切换项");
    expect(res.replyText).toContain("权限/提问");

    // 全部都在 input_required：如实返回 ok:false，绝不落 pendingSteers 假排队
    t1.status = "input_required";
    const res2 = await h.runner.steerFromUser("run_model_sw", "切到 Kimi 继续");
    expect(res2.ok).toBe(false);
    expect(h.restartCalls).toHaveLength(1);
    await h.runner.cancelRun("run_model_sw");
  });

  test("普通 checkpoint 队列区分真假 running：刚有落盘的 running 温和等待，超 8 分钟零输出的僵尸 running 自动重启恢复下发", async () => {
    const h = makeSwitchHarness({
      progressMtimeOffsetMs: 30_000, // 30 秒前刚写过 JSONL → 真在跑
    });
    const run = mkRun({
      runId: "run_ckpt_stall",
      stage: "paused_budget",
      pausedFromStage: "executing",
      budgetPauseReason: "用户手动暂停",
      activeTargetTaskIds: [],
      pendingSteers: [{ taskId: "w1", instruction: "把报告配色调成深色", urgency: "checkpoint", createdAt: 555 }],
    });
    (h.runner as unknown as { emit: (runs: CollabRunRecord[]) => void }).emit([run]);

    // 真在跑：普通纠偏不打扰
    const s1 = await (h.runner as unknown as { doPumpPendingSteers: (id: string) => Promise<{ waiting: string[]; delivered: string[] }> }).doPumpPendingSteers("run_ckpt_stall");
    expect(s1.delivered).toEqual([]);
    expect(s1.waiting).toContain("QMT 数据源接入");
    expect(h.restartCalls).toHaveLength(0);
    expect(h.pasteCalls).toHaveLength(0);

    // 会话 8 分钟以上无任何落盘 → 判为假 running → 自动重启会话补发该普通纠偏指令并出队
    h.setProgressOffsetMs(STALLED_RUNNING_NO_OUTPUT_MS + 60_000);
    const s2 = await (h.runner as unknown as { doPumpPendingSteers: (id: string) => Promise<{ waiting: string[]; delivered: string[] }> }).doPumpPendingSteers("run_ckpt_stall");
    expect(s2.delivered.length).toBe(1);
    expect(h.restartCalls).toHaveLength(1);
    expect(h.restartCalls[0].taskId).toBe("w1");
    expect(h.restartCalls[0].modelId).toBeNull(); // 普通解卡沿用原模型，不改模型
    expect(h.restartCalls[0].prompt).toContain("已重启会话恢复");
    expect(h.restartCalls[0].prompt).toContain("把报告配色调成深色");
    expect(h.runner.getRun("run_ckpt_stall")?.pendingSteers ?? []).toEqual([]);
    expect(h.runner.getRun("run_ckpt_stall")?.steerMessages?.some((m) => m.text.includes("已超 8 分钟无新输出"))).toBe(true);
    await h.runner.cancelRun("run_ckpt_stall");
  });

  test("启动互斥：hydrate autoResume:false 不自动恢复，外部重启标记会让启动恢复队列跳过该任务", async () => {
    clearStartupResumeGuard();
    expect(shouldSkipStartupResume("w1")).toBe(false);
    markExternalSessionRestart("w1");
    expect(shouldSkipStartupResume("w1")).toBe(true);
    expect(shouldSkipStartupResume("w2")).toBe(false);
    clearStartupResumeGuard();
    expect(shouldSkipStartupResume("w1")).toBe(false);

    const h = makeSwitchHarness();
    const recovered = h.runner.hydrate([mkRun({ runId: "run_deferred_gate", stage: "executing" })], { autoResume: false });
    expect(recovered[0].stage).toBe("paused_budget");
    await new Promise((r) => setTimeout(r, 30));
    // autoResume:false 时没有自动 resumeRun（恢复出来的 paused_budget 保持不动，切模型回调未被触发）
    expect(h.runner.getRun("run_deferred_gate")?.stage).toBe("paused_budget");
    expect(h.restartCalls).toHaveLength(0);

    // 模拟 App 启动恢复队列跑完后（autoResumeReady 变 true）手动触发 resumeRun → 立即泵队列/恢复执行
    expect(h.runner.resumeRun("run_deferred_gate", { auto: true })).toBe(true);
    await waitFor(() => h.runner.getRun("run_deferred_gate")?.stage === "executing", 2000);
    await h.runner.cancelRun("run_deferred_gate");
  });

  test("真实线上落盘 4 条指令回放（~/.nezha/collab/runs 原文）：全部识别为 DeepSeek，4 个卡 429 的 worker 切 DeepSeek 且已完成的前端 worker 不受打扰", async () => {
    const realStrings: Array<[string, string]> = [
      [
        "1798208661509",
        "用户已拍板：切换到 DeepSeek 后继续。请先将当前执行模型切换为 DeepSeek（停止继续用已触发额度限制的 Kimi 重试），再恢复你当前未完成的职责内工作。先只读检查当前 worktree 的改动与最近审查意见，不要重做已经完成的「同花顺收益截图口径」适配；继续完成卡片渲染、文案与配音视频合成（copywriter.py、render_cards.py、make_video.py、templates/）剩余的审查修复与自测，重点核对数字回校验、市场数据日期校验与缺失标注、OCR 对账差异如实标注、视频时长与口播匹配。严格限定在你的分工文件内，不改 run_daily.py、发布器、fetch_qmt.py、win_capture.py，不执行 git add/commit/push。完成后跑通自测并汇报补丁路径、SHA256、变更文件与测试结果。",
      ],
      [
        "1798208664101",
        "用户已拍板：切换到 DeepSeek 后继续。请先将当前执行模型切换为 DeepSeek（此前 Kimi 触发 5 小时额度限制且轻推无进展，不要再向 Kimi 空转重试），然后接着完成你职责内未收尾的审查修复与总链路闭环。先检查当前 worktree 已有改动，保留已完成的默认人工确认发布（auto_click_publish/allow_publish 均为 False）与不强杀/不终止浏览器进程的修复；重点继续处理第 28/29 轮审查中属于你的高、中优先级问题：对齐 scripts/qmt_daily_media/run_daily.py 的上游入口解析与 fetch_qmt.py 实际导出函数及返回结构，消费上游就绪/未就绪状态（非交易日、15:00 后数据未就绪或字段缺失时明确跳过并写原因，不编造数据），并核对 launchd 使用 /opt/homebrew/bin/python3、幂等去重与三种飞书通知闭环。只用模拟/干跑自测，不真实点击发布、不强杀浏览器、不改动他人分工文件、不执行 git add/commit/push。完成后汇报补丁路径、SHA256、变更清单与验证结果。",
      ],
      [
        "1798214497358",
        "用户指示：切换到 DeepSeek 模型，然后继续未完成的任务。你上一轮因 Kimi 触发 5 小时额度上限（429）中断。请按以下步骤继续：1）立即停用 Kimi，后续推理改用 DeepSeek（若当前会话无法由你自行切换模型或仍持续报 429，不要反复重试空转，在回复里明确写出「需编排器以 DeepSeek 重启本会话」后结束本轮）。2）切换成功后，先查看当前工作区 git status 与最近提交，核对第 11 轮审查修复（重点是 strategies/机器学习线上/signal_daily.py 线上每日更新缺少可执行的日更特征生产链路、本地 qlib 数据只到 2026-09 的时效硬阻塞问题）的实际落地情况，不要重复已完成的修改。3）继续完成尚未闭环的第 11 轮审查修复与自验（跨年份历史一致性比对、端到端与契约测试、仓库验证套件适用项），确认无误后在本工作区分支本地提交（不推送远程、不合并主分支、不部署，严守原有目录边界，不改 deploy/ 与 signals_common/）。",
      ],
      [
        "1798214498654",
        "用户指示：切换到 DeepSeek 模型，然后继续未完成的任务。你近期因 Kimi 触发 5 小时额度上限（429）及会话无进展被多次轻推。请按以下步骤继续：1）立即停用 Kimi，后续推理改用 DeepSeek（若当前会话无法自行切换模型或仍持续报 429，不要空转重试，在回复里明确写出「需编排器以 DeepSeek 重启本会话」后结束本轮）。2）切换成功后先核对当前工作区状态与提交记录：上一轮你已汇报跨模块入口落地等审查修复已提交（提交号 1656c7a），请先核实该提交实际包含哪些改动、跨模块集成补丁与 deploy/verify_signals.py 回归用例是否已闭环、第 11 轮审查是否还有未处理意见。3）只继续做尚未完成或审查新指出的问题，补齐后跑通账本单元测试与信号回归测试，在本工作区分支本地提交（不推送远程、不合并其他分支、不部署）。若核实所有审查项均已完成且无遗留，直接汇报完成结论与证据，不要重复空跑。",
      ],
    ];
    for (const [, text] of realStrings) {
      expect(parseModelSwitchIntent(text)).toEqual({ targetModelKey: "deepseek" });
    }

    const liveIds = ["1798208661509", "1798208664101", "1798214497358", "1798214498654"];
    const tasks = [...liveIds.map((id) => mkTask(id, `worker-${id}`, "running")), mkTask("1798214499819", "前端视图已完成", "awaiting_review")];
    const h = makeSwitchHarness({ tasks });
    const runA = mkRun({
      runId: "run_live_a",
      executorTaskId: liveIds[0],
      workerTaskIds: liveIds.slice(0, 2),
      activeTargetTaskIds: liveIds.slice(0, 2),
      pendingSteers: realStrings.slice(0, 2).map(([taskId, instruction], i) => ({ taskId, instruction, urgency: "checkpoint", createdAt: 1000 + i })),
    });
    const runB = mkRun({
      runId: "run_live_b",
      executorTaskId: liveIds[2],
      workerTaskIds: [liveIds[2], liveIds[3], "1798214499819"],
      activeTargetTaskIds: [liveIds[2], liveIds[3]],
      pendingSteers: realStrings.slice(2).map(([taskId, instruction], i) => ({ taskId, instruction, urgency: "checkpoint", createdAt: 2000 + i })),
    });
    (h.runner as unknown as { emit: (runs: CollabRunRecord[]) => void }).emit([runA, runB]);

    await Promise.all([
      (h.runner as unknown as { doPumpPendingSteers: (id: string) => Promise<unknown> }).doPumpPendingSteers("run_live_a"),
      (h.runner as unknown as { doPumpPendingSteers: (id: string) => Promise<unknown> }).doPumpPendingSteers("run_live_b"),
    ]);

    expect(h.restartCalls.map((c) => c.taskId).sort()).toEqual([...liveIds].sort());
    for (const c of h.restartCalls) expect(c.modelId).toBe(DEEPSEEK_MODEL_ID);
    expect(h.runner.getRun("run_live_a")?.pendingSteers).toEqual([]);
    expect(h.runner.getRun("run_live_b")?.pendingSteers).toEqual([]);
    expect(tasks.find((t) => t.id === "1798214499819")?.status).toBe("awaiting_review");
  });
});
