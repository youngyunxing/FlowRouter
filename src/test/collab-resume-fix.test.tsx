import { describe, expect, test, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
import { I18nProvider } from "../i18n";
import type { CollabAssignmentRecord, CollabPlan, CollabReview, CollabRunRecord, Project, Task } from "../types";
import { shouldResumeReviewIntoFixing } from "../utils/collabLogic";
import { CollabRunner, type CollabRunnerCallbacks, type CollabRunnerClock, type CollabRunnerIO } from "../utils/collabRunner";
import { CollabStatusBanner } from "../components/collab/CollabStatusBanner";

function makePlan(): CollabPlan {
  return {
    goal: "完成模型线上部署",
    acceptanceCriteria: ["信号登记", "验证脚本通过"],
    steps: [{ title: "实现与集成", detail: "分工", filesHint: "" }],
    suggestedSubtasks: [
      { title: "信号清单与部署配置", prompt: "负责 deploy/signal_manifest.py 信号清单", filesHint: "deploy/signal_manifest.py" },
      { title: "部署回归验证脚本", prompt: "负责 deploy/verify_signals.py 回归验证", filesHint: "deploy/verify_signals.py" },
    ],
    risks: [],
  };
}

function mkSpinReview(round: number): CollabReview {
  return {
    round,
    verdict: "changes_requested",
    effectivePass: false,
    summary: `第 ${round} 次审查暂未通过`,
    findings: [
      { severity: "high", file: "deploy/signal_manifest.py", issue: "signal_manifest.py 定时任务未按规则渲染", suggestion: "补齐渲染" },
      { severity: "high", file: "deploy/signal_manifest.py", issue: "signal_manifest 信号清单存在重复来源", suggestion: "去重" },
      { severity: "medium", file: "deploy/verify_signals.py", issue: "verify_signals.py 缺少固定用例覆盖", suggestion: "补用例" },
      { severity: "medium", file: "deploy/verify_signals.py", issue: "verify_signals 健康检查顺序不对", suggestion: "调顺序" },
    ],
    checkedCriteria: [],
    durationMs: 90_000,
  };
}

function mkPassReview(round: number): CollabReview {
  return { round, verdict: "pass", effectivePass: true, summary: "全部验收标准通过", findings: [], checkedCriteria: [], durationMs: 60_000 };
}

function mkRunWithReviews(overrides: Partial<CollabRunRecord> = {}): CollabRunRecord {
  const reviews = [mkSpinReview(13), mkSpinReview(14), mkSpinReview(15)];
  const oldFixHistory: CollabAssignmentRecord[] = [
    { id: "hf1", kind: "fix", instruction: "第 12 轮旧修复", createdAt: 500_000, ok: true, statusNote: "已下发" },
  ];
  return {
    runId: "run_resume_fix",
    projectId: "p1",
    objective: "两个模型部署上线",
    originalPrompt: "两个模型部署上线",
    difficulty: 4,
    stage: "paused_budget",
    statusNote: "需要你确认",
    limits: { maxSubtasks: 4, maxFixRounds: 10, maxDurationMinutes: 0, maxTotalTokens: 10000, maxEstimatedCostUsd: 5 },
    parallelWorkers: true,
    verifyCommand: null,
    allowVerify: false,
    permissionMode: "full_access",
    modelId: "ccs-claude-ollama--deepseek-v4.1-flash",
    plan: makePlan(),
    executorTaskId: "w1",
    workerTaskIds: ["w1", "w2"],
    fixRoundsCompleted: 12,
    reviews,
    startedAt: 1,
    updatedAt: 1,
    stageStartedAt: 900_000,
    executorStartedAt: 800_000,
    budgetWindowStartedAt: 1,
    budgetPauseReason: "需要确认：已自动迭代修复 12 轮，但连续 3 次审查高/中问题数未减少（原地打转），可点「确认后继续尝试」",
    pausedFromStage: "reviewing",
    error: null,
    usedTotalTokens: 0,
    steerEpoch: 3,
    steerMessages: [{ id: "m_init", role: "hub", text: "🔔 需要你拍板/确认：测试暂停原因", createdAt: 1 }],
    activeTargetTaskIds: ["w2"],
    spinGuardGraceRemaining: 0,
    workerAssignments: [
      {
        taskId: "w1",
        role: "worker",
        subtaskIndex: 0,
        title: "信号清单与部署配置",
        scopePrompt: "负责 deploy/signal_manifest.py 信号清单",
        filesHint: "deploy/signal_manifest.py",
        history: oldFixHistory,
      },
      {
        taskId: "w2",
        role: "worker",
        subtaskIndex: 1,
        title: "部署回归验证脚本",
        scopePrompt: "负责 deploy/verify_signals.py 回归验证",
        filesHint: "deploy/verify_signals.py",
        history: oldFixHistory,
      },
    ],
    ...overrides,
  };
}

function mkTask(id: string, name: string): Task {
  return {
    id,
    projectId: "p1",
    name,
    prompt: `【分配给你的子任务：${name}】`,
    agent: "claude",
    permissionMode: "full_access",
    status: "idle",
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

function makeRunnerWithQueue(queue: CollabReview[], runOverrides: Partial<CollabRunRecord> = {}) {
  let nowMs = 1_000_000;
  const tasks = [mkTask("w1", "信号清单与部署配置"), mkTask("w2", "部署回归验证脚本")];
  const fixBatches: Array<string[]> = [];
  const clock: CollabRunnerClock = {
    now: () => nowMs,
    sleep: async (ms) => {
      nowMs += ms;
      await new Promise((r) => setTimeout(r, 0));
    },
  };
  let seq = 0;
  const io: CollabRunnerIO = {
    runPlanner: vi.fn(async () => makePlan()),
    runReviewer: vi.fn(async (a) => {
      const next = queue.length > 1 ? queue.shift()! : queue[0];
      const round = Number((a.input as { round?: number })?.round ?? next.round);
      return { ...next, round };
    }),
    getSessionUsage: vi.fn(async () => ({ totalTokens: 10, contextTokens: 5, durationSecs: 1 })),
    saveRun: vi.fn(async () => {}),
  };
  const callbacks: CollabRunnerCallbacks = {
    getTasks: () => tasks,
    getProjects: () => [{ id: "p1", name: "P", path: "/tmp/p", lastOpenedAt: 1 } as Project],
    submitNewTask: vi.fn(async () => null),
    resumeTaskWithPrompt: vi.fn(async (task, prompt) => {
      seq += 1;
      void seq;
      fixBatches.push([task.id, prompt.slice(0, 60)]);
      task.status = "running";
      return true;
    }),
    sendFollowUpToExecutor: vi.fn(async (task, prompt) => {
      seq += 1;
      fixBatches.push([task.id, prompt.slice(0, 60)]);
      task.status = "running";
      return true;
    }),
    cancelTask: vi.fn(async (task) => {
      task.status = "cancelled";
    }),
  };
  const runner = new CollabRunner(io, callbacks, clock);
  (runner as unknown as { emit: (runs: CollabRunRecord[]) => void }).emit([mkRunWithReviews(runOverrides)]);
  return { runner, io, tasks, fixBatches, advanceAllTargetsToReview: () => {
    const cur = runner.getRun("run_resume_fix");
    for (const id of cur?.activeTargetTaskIds ?? []) {
      const t = tasks.find((x) => x.id === id);
      if (t) t.status = "awaiting_review";
    }
  } };
}

describe("「确认后继续尝试」按钮从空转重审改为真派修 + 宽限保护", () => {
  test("shouldResumeReviewIntoFixing 纯函数：停在 review 暂停、最新审查未下发过修复且有高/中意见时成立", () => {
    expect(shouldResumeReviewIntoFixing(mkRunWithReviews())).toBe(true);
    // 已在 stageStartedAt 之后下发过 fix → 不重复派，回原逻辑
    const already = mkRunWithReviews();
    already.workerAssignments![0].history.push({ id: "hf2", kind: "fix", instruction: "本轮已派", createdAt: 950_000, ok: true });
    expect(shouldResumeReviewIntoFixing(already)).toBe(false);
    expect(shouldResumeReviewIntoFixing(mkRunWithReviews({ pausedFromStage: "executing" }))).toBe(false);
    expect(shouldResumeReviewIntoFixing(mkRunWithReviews({ reviews: [mkPassReview(15)] }))).toBe(false);
  });

  test("点「确认后继续尝试」→ 立即直接派修复（不重审同一份代码）、写对话回执、给 2 轮防打转宽限修完再审到 done", async () => {
    const q = [mkSpinReview(4), mkSpinReview(5), mkPassReview(6)];
    const h = makeRunnerWithQueue(q);
    const ok = h.runner.resumeRun("run_resume_fix"); // 模拟点击按钮（非 auto）
    expect(ok).toBe(true);

    const r0 = h.runner.getRun("run_resume_fix")!;
    expect(r0.stage).toBe("fixing");
    expect(r0.budgetPauseReason).toBeNull();
    expect(r0.spinGuardGraceRemaining).toBe(2);
    expect(r0.steerMessages?.some((m) => m.role === "hub" && m.text.includes("已收到你的确认") && m.text.includes("不再拿同一份没改动的代码重复审查"))).toBe(true);

    // 第 1 轮修复：确实给 w1、w2 下发了修复（而不是空等重审）
    await waitFor(() => h.fixBatches.length >= 2 && h.runner.getRun("run_resume_fix")?.stage === "executing");
    expect(h.io.runReviewer).toHaveBeenCalledTimes(0); // 进审查前一次审查都没先跑
    h.advanceAllTargetsToReview();

    // 第 1 次重审结果非 pass（且与旧审查同锚点）：因宽限 2 → 不暂停，继续派第 2 轮修复，宽限降到 1
    await waitFor(() => (h.io.runReviewer as ReturnType<typeof vi.fn>).mock.calls.length === 1 && h.runner.getRun("run_resume_fix")?.spinGuardGraceRemaining === 1);
    expect(h.runner.getRun("run_resume_fix")?.stage).not.toBe("paused_budget");
    await waitFor(() => h.fixBatches.length >= 4);
    h.advanceAllTargetsToReview();

    // 第 2 次重审仍非 pass：宽限 1 → 0 继续不暂停（且轮次播报文案已修正为「第 5 轮」，与实际 reviews 第 5 条一致）
    await waitFor(() => (h.io.runReviewer as ReturnType<typeof vi.fn>).mock.calls.length === 2 && h.runner.getRun("run_resume_fix")?.spinGuardGraceRemaining === 0);
    expect(h.runner.getRun("run_resume_fix")?.stage).not.toBe("paused_budget");
    const msgs = h.runner.getRun("run_resume_fix")?.steerMessages ?? [];
    expect(msgs.some((m) => m.text.includes("第 4 轮独立审查结果"))).toBe(true);
    expect(msgs.some((m) => m.text.includes("第 5 轮独立审查结果"))).toBe(true);
    expect(msgs.some((m) => m.text.startsWith("🛡️"))).toBe(true);
    await waitFor(() => h.fixBatches.length >= 6);
    h.advanceAllTargetsToReview();

    // 宽限内完成修复后第 3 次审查 pass → 一路正常完成
    await waitFor(() => h.runner.getRun("run_resume_fix")?.stage === "done");
    expect(h.io.runReviewer).toHaveBeenCalledTimes(3);
  });

  test("2 轮宽限用完后若仍连续同样问题，防打转护栏会自动恢复生效（不会无限放行打转）", async () => {
    const q = [mkSpinReview(4), mkSpinReview(5), mkSpinReview(6), mkPassReview(7)];
    const h = makeRunnerWithQueue(q);
    h.runner.resumeRun("run_resume_fix");

    await waitFor(() => h.runner.getRun("run_resume_fix")?.stage === "executing" && h.fixBatches.length >= 2);
    h.advanceAllTargetsToReview();
    await waitFor(() => h.runner.getRun("run_resume_fix")?.spinGuardGraceRemaining === 1 && h.fixBatches.length >= 4);
    h.advanceAllTargetsToReview();
    await waitFor(() => h.runner.getRun("run_resume_fix")?.spinGuardGraceRemaining === 0 && h.fixBatches.length >= 6);
    h.advanceAllTargetsToReview();

    // 宽限耗尽后第 3 次重审仍是同一批问题 → 正常触发防打转暂停喊人
    await waitFor(() => h.runner.getRun("run_resume_fix")?.stage === "paused_budget");
    expect(h.runner.getRun("run_resume_fix")?.budgetPauseReason).toContain("需要确认");
    await h.runner.cancelRun("run_resume_fix");
  });

  test("UI：恢复按钮点击无结果返回 false 时给出可见错误提示；发送消息时即使向上翻历史也强制滚到底部露出新气泡", async () => {
    const paused = mkRunWithReviews();
    const view = render(
      <I18nProvider>
        <CollabStatusBanner
          run={paused}
          visible
          sessionView
          tasks={[mkTask("w1", "w1"), mkTask("w2", "w2")]}
          onClose={vi.fn()}
          onJumpTask={vi.fn()}
          onCancel={vi.fn()}
          onResume={vi.fn(() => false)}
          onFinishNow={vi.fn()}
          onSteer={vi.fn(async () => ({ ok: true }))}
        />
      </I18nProvider>,
    );
    const btn = screen.getByTestId("collab-resume-btn");
    expect(btn.textContent).toContain("确认后继续尝试");
    fireEvent.click(btn);
    await waitFor(() => Boolean(screen.queryByTestId("collab-steer-error")?.textContent?.includes("暂时没能从该状态恢复")));

    // 模拟用户往上翻历史（距底部很远）
    const thread = screen.getByTestId("collab-steer-thread") as HTMLDivElement;
    Object.defineProperty(thread, "scrollHeight", { value: 2000, configurable: true });
    Object.defineProperty(thread, "clientHeight", { value: 300, configurable: true });
    thread.scrollTop = 0;
    fireEvent.scroll(thread);

    const input = screen.getByTestId("collab-steer-input") as HTMLTextAreaElement;
    fireEvent.change(input, { target: { value: "按你的建议收口继续" } });
    thread.scrollTop = 0; // 再确保发送前不在底部
    fireEvent.keyDown(input, { key: "Enter" });
    expect(thread.scrollTop).toBe(2000); // 强制滚到底部看到自己的新气泡和思考气泡
    expect(input.value).toBe("");
    view.unmount();
  });
});
