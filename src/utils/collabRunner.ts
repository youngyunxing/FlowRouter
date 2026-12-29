import type { SessionUsage, Task, CollabPlan, CollabReview, CollabRunRecord, CollabPendingSteer, Project } from "../types";
import { taskSessionPath } from "../types";
import {
  buildExecutorPrompt,
  buildFixPrompt,
  buildReviewerInvokeInput,
  buildUserFollowUpPrompt,
  buildSteerPromptForWorker,
  sanitizeSteerActionsJs,
  buildWorkerPrompt,
  computeEffectivePassForMode,
  decideAfterReview,
  shouldSkipReviewForInstruction,
  evaluateExecutorTurn,
  isUserManualPause,
  formatLiveTurnStatusNote,
  isCollabActiveStage,
  pickCollabRunForRemoteSteer,
  isProgressChanged,
  makeInitialRunRecord,
  recoverInterruptedRun,
  resolveParallelAllowedJs,
  resolveResumeStage,
  shouldResumeReviewIntoFixing,
  collectAutoResumeRunIds,
  sanitizeRunLimitsJs,
  STALL_NO_PROGRESS_MS,
  INPUT_REQUIRED_GRACE_MS,
  buildQuestionWaitReason,
  upsertCollabMergeStatusNote,
  isQuestionWaitPauseReason,
  parseCollabSessionControlIntent,
  reviewFindingsFingerprint,
  reconcileWorkerAssignments,
  appendWorkerAssignmentHistory,
  summarizeWorkerRecentInstructions,
  assignFixFindingsToWorkers,
  buildParallelWorkerFixPrompt,
  buildAutoContinuePromptForWorker,
  buildConflictValueScreenPrompt,
  detectPersistentReviewSpin,
  STALLED_RUNNING_NO_OUTPUT_MS,
  parseModelSwitchIntent,
  type ProgressSnapshot,
  type TurnEvalState,
} from "./collabLogic";
import type { CollabRunLimits, CollabAssignmentRecord, CollabWorkerAssignment } from "../types";

export interface CollabStartConfig {
  projectId: string;
  objective: string;
  originalPrompt: string;
  difficulty?: number | null;
  limits: Partial<CollabRunLimits>;
  parallelWorkers: boolean;
  verifyCommand?: string | null;
  allowVerify: boolean;
  modelId?: string | null;
  permissionMode: string;
}

export interface CollabRunnerIO {
  runPlanner(args: { runId: string; objective: string; projectRoot: string; maxSubtasks: number }): Promise<CollabPlan>;
  runReviewer(args: {
    runId: string;
    executorModelId: string | null;
    input: Record<string, unknown>;
  }): Promise<CollabReview>;
  getSessionUsage(sessionPath: string, projectPath: string): Promise<SessionUsage>;
  /** 可选：采样各执行器会话 JSONL 字节/mtime（实质进展看门狗信号；测试可不注入） */
  getTaskProgressSignals?(taskIds: string[]): Promise<Array<{ taskId: string; sessionBytes: number; sessionMtimeMs: number }>>;
  /** 可选：把「deepseek」「kimi」等目标关键字解析为 models.json 里的基础 modelId（供会话级切模型传 --model） */
  resolveModelIdForKey?(targetKey: string): Promise<string | null>;
  /** 可选：并行协同先合并到独立集成工作区（不动主目录），finalizeOnly=true 用于冲突解完后的收尾提交 */
  syncIntegrationWorktree?(args: {
    projectId: string;
    runId: string;
    taskIds: string[];
    finalizeOnly: boolean;
  }): Promise<{
    integrationPath: string;
    baseRef?: string;
    hasConflicts: boolean;
    conflictFiles: string[];
    summary: string;
  }>;
  /** 可选：终态剩余冲突三方合并到隔离冲突处理目录（先全量备份原始补丁）准备价值筛查解算 */
  prepareConflictResolve?(args: {
    projectId: string;
    runId: string;
    taskIds: string[];
    integrationPath?: string | null;
  }): Promise<{
    resolvePath: string;
    branch: string;
    baseCommit: string;
    conflictFiles: string[];
    backupDir: string;
    summary: string;
  }>;
  /** 可选：校验冲突处理目录无冲突标记与验证通过后落地主工作区（不 commit），失败绝不写主目录 */
  finalizeConflictResolve?(args: {
    projectId: string;
    runId: string;
    resolvePath: string;
    baseCommit: string;
    verifyCommand?: string | null;
    allowVerify: boolean;
  }): Promise<{
    ok: boolean;
    landedFiles: string[];
    summary: string;
    reason?: string | null;
  }>;
  steerDecide?(args: {
    runId: string;
    objective: string;
    instruction: string;
    planSummary: string;
    projectRoot: string;
    workers: Array<{
      taskId: string;
      name: string;
      status: string;
      latestReplyExcerpt: string;
      /** 该子 Agent 固定职责范围（分工说明 + 参考文件），供持续派工识人 */
      roleScope?: string;
      /** 最近下发给该子 Agent 的指令摘要（最多 5 条，旧→新） */
      recentInstructions?: string[];
    }>;
    allowedTaskIds: string[];
    /** 最近几轮用户与总控的对话记录文本（供理解指代） */
    recentDialog?: string;
  }): Promise<{ replyToUser: string; actions: Array<{ targetTaskId: string; instruction: string; urgency: string }> }>;
  saveRun(run: CollabRunRecord): Promise<void>;
}

export interface SteerPumpSummary {
  delivered: string[];
  waiting: string[];
  blocked: string[];
  failed: string[];
}

export interface CollabRunnerCallbacks {
  getTasks(): Task[];
  getProjects(): Project[];
  submitNewTask(input: {
    projectId: string;
    prompt: string;
    name?: string;
    modelId?: string | null;
    launchMode: "local" | "worktree";
    permissionMode: string;
    collabRunId?: string;
    collabRole?: "executor" | "worker";
  }): Promise<string | null>;
  resumeTaskWithPrompt(task: Task, prompt: string): Promise<boolean>;
  /** 可选：给用户追加要求用——活 PTY 安全粘贴、死进程 resume；未注入时回落 resumeTaskWithPrompt。 */
  sendFollowUpToExecutor?(task: Task, prompt: string): Promise<boolean>;
  /**
   * 可选：会话级重启/切模型恢复——先 reset_task_process 停掉旧 PTY（防卡 429 的旧进程叠双开），
   * 再以 targetModelId（缺省沿用 task.modelId）+ --resume 原 sessionId 启动并立即下发 prompt。
   */
  restartTaskWithModel?(
    task: Task,
    prompt: string,
    targetModelId?: string | null,
  ): Promise<{ ok: boolean; modelId?: string; error?: string }>;
  interruptTask?(task: Task): Promise<void>;
  getLatestReplyExcerpt?(task: Task): Promise<string>;
  /** 可选：真正需要本人确认/处理的例外（连续重试失败、自愈无效、等权限确认）主动通知（推送微信/飞书） */
  notifyHumanNeeded?(reason: string, objective: string): void;
  cancelTask(task: Task): Promise<void>;
  /** 可选：对上下文过大的空闲子 Agent 执行 /compact（由外部 Hook 实现，runner 内 best-effort 调用） */
  compactTaskContext?(task: Task): Promise<boolean>;
  /** 协同结束时把并行 worktree（或已通过审查的集成工作区 integrationPath）改动自动原子合入主工作区（不 commit、不动 HEAD） */
  mergeWorktreesToWorkspace?: (
    args: { projectId: string; taskIds: string[]; integrationPath?: string; runId?: string },
  ) => Promise<{ summary: string; conflictCount?: number }>;
  /** 可选：清理已合入或价值筛查判定为无用的 worker worktree（必须先全量备份补丁校验后再移除并打 worktreeDiscarded 标记） */
  cleanupUselessWorktrees?: (args: { projectId: string; taskIds: string[] }) => Promise<{ cleanedTaskIds: string[]; summary?: string }>;
}

export interface CollabRunnerClock {
  now(): number;
  sleep(ms: number): Promise<void>;
}

export function defaultCollabClock(): CollabRunnerClock {
  return {
    now: () => Date.now(),
    sleep: (ms) => new Promise<void>((resolve) => setTimeout(resolve, ms)),
  };
}

function errText(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

function tProjectPath(task: Task, projects: Project[]): string {
  return task.worktreePath ?? projects.find((p) => p.id === task.projectId)?.path ?? "";
}

function isActiveStatus(status: string): boolean {
  return status === "pending" || status === "running" || status === "idle" || status === "input_required" || status === "awaiting_review";
}

/**
 * 有界协同状态机（纯 TS，不依赖 React 生命周期；通过注入 clock/IO 可在 Vitest 中确定性地模拟完整流程）。
 * 并发护栏：
 * - 每个活跃循环持有唯一 `ctrl` Symbol，每次 await 之后先校验 `ctrlMap.get(runId) === ctrl` 才写状态，旧循环绝不污染新循环；
 * - 落盘写按 runId 串行成 Promise 链，旧快照绝不会覆盖新快照；
 * - 只在用户显式「取消协同」时调 `cancelTask`，预算暂停与「按当前进度结束」绝不杀任务现场。
 */
export class CollabRunner {
  private runs: CollabRunRecord[] = [];
  private listeners = new Set<() => void>();
  private ctrlMap = new Map<string, symbol>();
  private tokensByTask = new Map<string, Map<string, number>>();
  private persistChains = new Map<string, Promise<void>>();
  private mergeTriggeredRuns = new Set<string>();
  private autoMergeRunningRuns = new Set<string>();
  private steerChains = new Map<string, Promise<unknown>>();
  private steerPumpChains = new Map<string, Promise<SteerPumpSummary>>();
  private steerSweepActive = new Set<string>();
  private steerDeliveryRetries = new Map<string, number>();
  private autoFailCounts = new Map<string, number>();
  private stallNudgeCounts = new Map<string, number>();
  private stalledResumeNotified = new Set<string>();
  private recentRestartedAt = new Map<string, number>();
  private humanNotifiedKeys = new Set<string>();
  private humanWatchActive = new Set<string>();
  /** 说话取消协同的内存二级确认（runId → 过期时间戳 ms，1 分钟内有效；发其他话或暂停/结束会自动作废） */
  private pendingCancelConfirm = new Map<string, number>();

  constructor(
    private io: CollabRunnerIO,
    private callbacks: CollabRunnerCallbacks,
    private clock: CollabRunnerClock = defaultCollabClock(),
  ) {}

  readonly subscribe = (fn: () => void): (() => void) => {
    this.listeners.add(fn);
    return () => {
      this.listeners.delete(fn);
    };
  };

  readonly getSnapshot = (): CollabRunRecord[] => this.runs;

  getRun(runId: string): CollabRunRecord | undefined {
    return this.runs.find((r) => r.runId === runId);
  }

  private emit(next: CollabRunRecord[]) {
    this.runs = next;
    for (const fn of this.listeners) fn();
  }

  private schedulePersist(run: CollabRunRecord) {
    const prev = this.persistChains.get(run.runId) ?? Promise.resolve();
    const next = prev
      .catch(() => {})
      .then(() => this.io.saveRun(run))
      .then(() => undefined)
      .catch(() => {});
    this.persistChains.set(run.runId, next);
  }

  async flushPersistence(): Promise<void> {
    await Promise.all(Array.from(this.persistChains.values()));
  }

  private isCurrent(runId: string, ctrl: symbol): boolean {
    return this.ctrlMap.get(runId) === ctrl;
  }

  private patch(runId: string, ctrl: symbol | null, updater: (r: CollabRunRecord) => CollabRunRecord): CollabRunRecord | null {
    if (ctrl !== null && !this.isCurrent(runId, ctrl)) return null;
    const idx = this.runs.findIndex((r) => r.runId === runId);
    if (idx < 0) return null;
    const updated: CollabRunRecord = { ...updater(this.runs[idx]), updatedAt: this.clock.now() };
    const next = this.runs.slice();
    next[idx] = updated;
    this.emit(next);
    this.schedulePersist(updated);
    return updated;
  }

  /** 仅内存实时刷新（如 1.5s 心跳文案）：触发 UI 刷新但不改 updatedAt 排序、不写盘，避免每秒刷磁盘。 */
  private patchLive(runId: string, ctrl: symbol | null, updater: (r: CollabRunRecord) => CollabRunRecord): void {
    if (ctrl !== null && !this.isCurrent(runId, ctrl)) return;
    const idx = this.runs.findIndex((r) => r.runId === runId);
    if (idx < 0) return;
    const next = this.runs.slice();
    next[idx] = updater(this.runs[idx]);
    this.emit(next);
  }

  /** 页面启动加载历史：原进行中或旧非手动暂停（预算/超时/看门狗）自动断点恢复（2026-12-26 拍板无需点「继续」）；仅用户手动暂停保持暂停。 */
  hydrate(records: CollabRunRecord[], opts?: { autoResume?: boolean }): CollabRunRecord[] {
    const now = this.clock.now();
    const recovered = records.map((r) => recoverInterruptedRun(r, now));
    this.emit([...recovered]);
    recovered.forEach((r, i) => {
      if (r !== records[i]) this.schedulePersist(r);
    });

    const autoIds = collectAutoResumeRunIds(records);
    if (autoIds.length > 0 && opts?.autoResume !== false) {
      void (async () => {
        await this.clock.sleep(300);
        for (const id of autoIds) {
          this.resumeRun(id, { auto: true });
        }
      })();
    }
    return recovered;
  }

  startRun(config: CollabStartConfig): string {
    const runId = `run_${Math.random().toString(16).slice(2, 12)}${Date.now().toString(36).slice(-4)}`;
    const limits = sanitizeRunLimitsJs(config.limits);
    const run = makeInitialRunRecord(
      {
        runId,
        projectId: config.projectId,
        objective: config.objective.trim(),
        originalPrompt: config.originalPrompt,
        difficulty: config.difficulty ?? null,
        limits,
        parallelWorkers: config.parallelWorkers,
        verifyCommand: config.verifyCommand ?? null,
        allowVerify: config.allowVerify,
        modelId: config.modelId ?? null,
        permissionMode: config.permissionMode,
      },
      this.clock.now(),
    );
    const ctrl = Symbol(runId);
    this.ctrlMap.set(runId, ctrl);
    this.tokensByTask.set(runId, new Map());
    this.emit([run, ...this.runs.filter((r) => r.runId !== runId)]);
    this.schedulePersist(run);
    this.appendSteerMessage(
      runId,
      "hub",
      `我是这条协同的总入口负责人，已接手你的需求：「${run.objective.slice(0, 80)}${run.objective.length > 80 ? "…" : ""}」。\n接下来我会自动完成规划、派活、执行、独立审查、修复迭代到合并收尾；子 Agent 谁做完了、交付了什么、谁卡住了需要你拍板，我都会在这里向你汇报，平时你不用盯着。`,
    );
    void this.stepRun(runId, ctrl).catch((e) => {
      this.failRun(runId, ctrl, `协同编排异常：${errText(e)}`);
    });
    return runId;
  }

  async cancelRun(runId: string): Promise<void> {
    this.ctrlMap.delete(runId);
    const run = this.getRun(runId);
    if (!run) return;
    const ids = new Set<string>([...run.workerTaskIds, ...(run.executorTaskId ? [run.executorTaskId] : [])]);
    const tasks = this.callbacks.getTasks().filter((t) => ids.has(t.id) && isActiveStatus(t.status));
    for (const t of tasks) {
      try {
        await this.callbacks.cancelTask(t);
      } catch {
        /* 单个取消失败不阻塞标记取消 */
      }
    }
    this.patch(runId, null, (cur) => ({
      ...cur,
      stage: "cancelled",
      statusNote: "用户已取消协同（已请求终止仍在运行的协同任务）",
      pauseReason: null,
    }));
  }

  /** 保留现场结束编排（不杀 Executor/Worker 任务）；并行 worktree 改动照常自动合入主工作区（不 commit）。 */
  finishRunNow(runId: string): void {
    this.ctrlMap.delete(runId);
    this.patch(runId, null, (cur) => ({
      ...cur,
      stage: "done",
      statusNote: "用户选择保留现场并结束编排；已有改动、计划与审查结果均保留",
      pauseReason: null,
    }));
    this.triggerAutoMerge(runId);
  }

  private triggerAutoMerge(runId: string): void {
    if (this.mergeTriggeredRuns.has(runId)) return;
    const cb = this.callbacks.mergeWorktreesToWorkspace;
    if (!cb) return;
    if (this.autoMergeRunningRuns.has(runId)) return;
    const run = this.getRun(runId);
    if (!run || !run.parallelWorkers || run.workerTaskIds.length === 0) return;
    this.mergeTriggeredRuns.add(runId);
    this.autoMergeRunningRuns.add(runId);
    const workerIds = [...run.workerTaskIds];
    const integrationPath = run.integrationWorktreePath || undefined;
    void (async () => {
      try {
        const res = await cb({
          projectId: run.projectId,
          runId: run.runId,
          taskIds: workerIds,
          ...(integrationPath ? { integrationPath } : {}),
        });
        if (res.summary) {
          this.patch(runId, null, (cur) =>
            cur.stage === "done" ? { ...cur, statusNote: upsertCollabMergeStatusNote(cur.statusNote, res.summary) } : cur,
          );
          this.appendSteerMessage(runId, "hub", `📦 代码合并结果汇报：${res.summary}`);
        }

        const conflictCount = res.conflictCount ?? 0;
        if (conflictCount > 0 && this.io.prepareConflictResolve && this.io.finalizeConflictResolve) {
          await this.runValueScreenConflictResolve(runId, workerIds, integrationPath, res.summary);
        } else if (conflictCount === 0) {
          // 干净落地后清理已无用的重复 worker worktree（先备份补丁校验再删）
          const cleanNote = await this.cleanupUselessAfterMerge(runId, workerIds);
          if (cleanNote) {
            this.patch(runId, null, (cur) => (cur.stage === "done" ? { ...cur, statusNote: `${cur.statusNote}；${cleanNote}` } : cur));
          }
        }
      } catch (e) {
        if (this.getRun(runId)?.stage !== "done") return;
        const err = errText(e).slice(0, 120);
        this.patch(runId, null, (cur) =>
          cur.stage === "done"
            ? { ...cur, statusNote: `${cur.statusNote}。自动合入主工作区未完成：${err}（原 worktree 已保留，可稍后说「提交」重试）` }
            : cur,
        );
      } finally {
        this.autoMergeRunningRuns.delete(runId);
      }
    })();
  }

  /** 价值筛查解算剩余冲突：隔离冲突目录准备（已先备份）→ Executor 判断有用留/没用删 → 验证干净后落地主工作区。 */
  private async runValueScreenConflictResolve(
    runId: string,
    workerIds: string[],
    integrationPath: string | undefined,
    baseMergeSummary: string,
  ): Promise<void> {
    const prepare = this.io.prepareConflictResolve;
    const finalize = this.io.finalizeConflictResolve;
    const run = this.getRun(runId);
    if (!run || !prepare || !finalize) return;

    const maxRounds = 3;
    let prep: Awaited<ReturnType<NonNullable<CollabRunnerIO["prepareConflictResolve"]>>> | null = null;
    let lastReason = "";
    let needPrepare = true;

    for (let round = 1; round <= maxRounds; round++) {
      if (!this.getRun(runId) || this.getRun(runId)?.stage !== "done") return;
      this.patch(runId, null, (cur) =>
        cur.stage === "done"
          ? { ...cur, statusNote: `${cur.statusNote}。正在自动解算剩余 ${round > 1 ? `（第 ${round}/3 轮）` : ""}冲突…` }
          : cur,
      );

      try {
        if (needPrepare || !prep) {
          prep = await prepare({
            projectId: run.projectId,
            runId,
            taskIds: workerIds,
            integrationPath: integrationPath ?? null,
          });
        }
      } catch (e) {
        lastReason = `准备冲突处理目录失败：${errText(e).slice(0, 160)}`;
        break;
      }

      if (prep.conflictFiles.length > 0) {
        const allTasks = this.callbacks.getTasks();
        const candidates = [run.executorTaskId, ...workerIds]
          .filter((x): x is string => Boolean(x))
          .filter((id, idx, arr) => arr.indexOf(id) === idx);
        const resolverTask =
          candidates
            .map((id) => allTasks.find((t) => t.id === id))
            .find((t) => t && !t.deleted && t.status !== "input_required" && t.status !== "cancelled") ??
          allTasks.find((t) => t.id === (run.executorTaskId ?? workerIds[0]));
        if (!resolverTask || resolverTask.status === "input_required") {
          lastReason = "负责解算冲突的会话正在等待权限/提问确认，无法自动解算（已暂停不强写）";
          break;
        }

        const prompt = buildConflictValueScreenPrompt({
          resolvePath: prep.resolvePath,
          round,
          maxRounds,
          conflictFiles: prep.conflictFiles,
          workerSummaries: (run.workerAssignments ?? []).map((w) => ({ title: w.title || w.taskId, scope: w.scopePrompt })),
          verifyCommand: run.verifyCommand,
          lastFailureReason: round > 1 ? lastReason : null,
        });

        const sender = this.callbacks.sendFollowUpToExecutor ?? this.callbacks.resumeTaskWithPrompt;
        const sentAt = this.clock.now();
        let delivered = false;
        for (let att = 1; att <= 3; att++) {
          try {
            delivered = await sender(resolverTask, prompt);
          } catch {
            delivered = false;
          }
          if (delivered) break;
          if (att < 3) await this.clock.sleep(3_000);
        }
        if (!delivered) {
          lastReason = `冲突解算指令未能送达到负责人「${this.assignmentTitleFor(run, resolverTask.id)}」（已重试 3 次）`;
          break;
        }

        const outcome = await this.waitForResolverTurn(resolverTask.id, sentAt, 12 * 60_000);
        if (outcome === "needs_input") {
          lastReason = `负责解算冲突的会话「${this.assignmentTitleFor(run, resolverTask.id)}」弹出权限/提问菜单，需要你先在桌面处理后再说「提交」或继续`;
          break;
        }
        if (outcome === "timeout") {
          needPrepare = false;
          // 超时也去检查一下当前目录是否已可落地（可能已经改完只是状态未刷新）
        }
      }

      try {
        const fin = await finalize({
          projectId: run.projectId,
          runId,
          resolvePath: prep.resolvePath,
          baseCommit: prep.baseCommit,
          verifyCommand: run.verifyCommand,
          allowVerify: run.allowVerify,
        });
        if (fin.ok) {
          const fullNote = `${fin.summary}（解算前原始补丁已备份在 ${prep.backupDir}）`;
          this.patch(runId, null, (cur) =>
            cur.stage === "done" ? { ...cur, statusNote: `${baseMergeSummary}。${fullNote}` } : cur,
          );
          this.appendSteerMessage(runId, "hub", `✅ 剩余冲突已自动解算：${fin.summary}`);
          const cleanNote = await this.cleanupUselessAfterMerge(runId, workerIds);
          if (cleanNote) {
            this.patch(runId, null, (cur) => (cur.stage === "done" ? { ...cur, statusNote: `${cur.statusNote}；${cleanNote}` } : cur));
          }
          return;
        }
        lastReason = fin.reason || "解算检查未通过";
        // 冲突标记/验证未过：保留同一目录让负责人接着改；主工作区并发变化：下一轮重新准备
        needPrepare = lastReason.includes("主工作区同期");
      } catch (e) {
        lastReason = `落地检查异常：${errText(e).slice(0, 160)}`;
      }
    }

    // 3 轮未通过：绝不强写主工作区，主动推送告知（微信失效时会自动转飞书）
    const finalReason = lastReason || "自动解算超过最大轮次";
    this.patch(runId, null, (cur) =>
      cur.stage === "done"
        ? { ...cur, statusNote: `${baseMergeSummary}。剩余冲突自动解算未完全通过（主工作区未被强改、原始 worktree 已全量备份）：${finalReason}` }
        : cur,
    );
    this.appendSteerMessage(
      runId,
      "hub",
      `⚠️ 剩余合并冲突自动解算了 3 轮仍未完全通过检查，**没有强行写入主工作区**，原始代码已全量备份。原因：${finalReason}。处理完对应卡点后可对我说「提交」或继续让我合并。`,
    );
    try {
      this.callbacks.notifyHumanNeeded?.(`协同剩余合并冲突自动解算未通过（主工作区未强改，原始代码已备份）：${finalReason}`, run.objective);
    } catch {
      /* 推送异常不阻断状态记录 */
    }
  }

  /** 清理已被合并或价值筛查舍弃的无用 worker worktree（要求会话不处于执行中，由回调先备份补丁再删）。 */
  private async cleanupUselessAfterMerge(runId: string, workerIds: string[]): Promise<string> {
    const cb = this.callbacks.cleanupUselessWorktrees;
    if (!cb) return "";
    const run = this.getRun(runId);
    if (!run) return "";
    const tasks = this.callbacks.getTasks();
    const candidates = workerIds.filter((id) => {
      const t = tasks.find((x) => x.id === id);
      return Boolean(
        t &&
          !t.deleted &&
          !t.worktreeDiscarded &&
          t.worktreePath &&
          t.worktreeBranch &&
          t.status !== "running" &&
          t.status !== "pending" &&
          t.status !== "input_required",
      );
    });
    if (candidates.length === 0) return "";
    try {
      const r = await cb({ projectId: run.projectId, taskIds: candidates });
      if (r.summary) return r.summary;
      if (r.cleanedTaskIds.length > 0) {
        return `已清理 ${r.cleanedTaskIds.length} 个无用/已合并残留 worktree（原补丁均已备份）`;
      }
    } catch {
      return "残留 worktree 清理未完成（原目录仍保留未删）";
    }
    return "";
  }

  /** 有界等待解算负责人本轮完成（用注入 clock，测试可确定性驱动；区分权限弹窗与超时）。 */
  private async waitForResolverTurn(
    taskId: string,
    startedAt: number,
    maxWaitMs: number,
  ): Promise<"finished" | "needs_input" | "timeout"> {
    const t0 = this.clock.now();
    await this.clock.sleep(3_000);
    let sawBusy = false;
    let idleTicks = 0;
    while (this.clock.now() - t0 < maxWaitMs) {
      const t = this.callbacks.getTasks().find((x) => x.id === taskId);
      if (!t || t.deleted) return "timeout";
      if (t.status === "running" || t.status === "pending") {
        sawBusy = true;
        idleTicks = 0;
      } else if (t.status === "input_required") {
        return "needs_input";
      } else {
        idleTicks += 1;
        const settledEnough = sawBusy ? idleTicks >= 2 : idleTicks >= 5 || (t.updatedAt ?? 0) >= startedAt;
        if (settledEnough) return "finished";
      }
      await this.clock.sleep(2_000);
    }
    return "timeout";
  }

  resumeRun(runId: string, opts?: { skipPlanner?: boolean; auto?: boolean }): boolean {
    const cur = this.getRun(runId);
    if (!cur) return false;
    if (opts?.auto && cur.stage === "paused" && isUserManualPause(cur.pauseReason)) return false;
    // 已有活跃执行循环则不重复起第二个循环（防双循环竞态）
    if (isCollabActiveStage(cur.stage) && this.ctrlMap.has(runId)) return true;
    if (cur.stage !== "paused" && cur.stage !== "failed" && cur.stage !== "done") return false;

    // 每次从暂停/失败恢复都重置该 run 的「需人工确认已推送」去重键与自愈计数：本次人工处理完再出新问题时仍能再次收到微信/飞书提醒，并重新获得完整自动恢复预算
    for (const k of Array.from(this.humanNotifiedKeys)) {
      if (k.startsWith(`${runId}:`)) this.humanNotifiedKeys.delete(k);
    }
    for (const k of Array.from(this.autoFailCounts.keys())) {
      if (k.startsWith(`${runId}:`)) this.autoFailCounts.delete(k);
    }
    this.stallNudgeCounts.delete(runId);

    const now = this.clock.now();
    const ctrl = Symbol(`${runId}-resume`);
    this.ctrlMap.set(runId, ctrl);

    // 人工确认继续：若停在 review 暂停且最近一条审查意见尚未派给子 Agent 修过，直接进入 fixing 派修复，不再原地重审同一份代码
    const resumeToFixing = !opts?.skipPlanner && shouldResumeReviewIntoFixing(cur);
    let nextStage = resolveResumeStage(cur);
    if (resumeToFixing) nextStage = "fixing";
    if (opts?.skipPlanner && !cur.plan) nextStage = "executing";
    const nextGrace = opts?.auto ? (cur.spinGuardGraceRemaining ?? 0) : Math.max(cur.spinGuardGraceRemaining ?? 0, 2);

    this.patch(
      runId,
      null,
      (r) => ({
        ...r,
        stage: nextStage,
        spinGuardGraceRemaining: nextGrace,
        pauseReason: null,
        pausedFromStage: null,
        error: null,
        statusNote: opts?.skipPlanner
          ? "跳过 Planner，直接进入 Executor 执行"
          : resumeToFixing
            ? "已确认继续：正在把最近一轮审查意见直接派给子 Agent 修复（不再原地重审）…"
            : opts?.auto
              ? "已自动从断点恢复（无需确认），持续执行中…"
              : "已确认继续：正在按你的确认恢复编排推进…",
        executorStartedAt: opts?.auto ? now : nextStage === "executing" ? now : r.executorStartedAt,
        stageStartedAt:
          opts?.auto
            ? now
            : nextStage === "executing" && cur.pausedFromStage === "executing" && cur.executorTaskId
              ? r.stageStartedAt
              : now,
      }),
    );
    if (!opts?.auto) {
      const msg = resumeToFixing
        ? `✅ 已收到你的确认，马上继续干：不再拿同一份没改动的代码重复审查，直接把上一轮 Reviewer 提的未通过问题按分工派给子 Agent 去修；修完自动再审（后续 2 轮审查内暂不触发「原地打转」暂停，给修复推进机会）。`
        : `✅ 已收到你的确认，已从断点恢复继续执行（后续 2 轮审查内暂不触发「原地打转」暂停）。若还有想强调的要求，直接在下面说即可。`;
      this.appendSteerMessage(runId, "hub", msg);
    }
    void this.stepRun(runId, ctrl).catch((e) => this.failRun(runId, ctrl, `恢复编排异常：${errText(e)}`));
    return true;
  }

  /**
   * 用户在非自动推进阶段（暂停/失败/完成/取消）追加一句话要求，发给 Executor 继续新一轮并照常走 Reviewer。
   * 保护：活跃推进中拒绝；input_required 权限菜单绝不写 PTY；并行多 worker 不做单点写入（让用户进对应窗口续聊）。
   */
  async submitUserFollowUp(runId: string, instruction: string): Promise<{ ok: boolean; error?: string }> {
    const cleanIns = instruction.trim();
    if (!cleanIns) return { ok: false, error: "请先填写要补充的要求。" };
    const cur = this.getRun(runId);
    if (!cur) return { ok: false, error: "找不到这条协同记录。" };
    if (parseModelSwitchIntent(cleanIns) && this.callbacks.restartTaskWithModel) {
      return this.steerFromUser(runId, cleanIns);
    }
    if (isCollabActiveStage(cur.stage)) {
      return { ok: false, error: "协同正在自动推进中；想调整方向请直接用「对协同总入口说」，总控会自动把指令下发给对应子 Agent。" };
    }
    if (cur.parallelWorkers && cur.workerTaskIds.length > 1) {
      // 2026-12-26 拍板：并行多 worker 追加不再拒绝单点写入，统一走总控按分工与台账分拣给相关子 Agent 并自动下发
      return this.steerFromUser(runId, cleanIns);
    }
    const targetId = cur.executorTaskId ?? cur.workerTaskIds[0] ?? null;
    const task = targetId ? this.callbacks.getTasks().find((t) => t.id === targetId) : undefined;
    if (!targetId || !task) {
      return { ok: false, error: "执行器会话尚未创建（可点上方继续/重试规划，或点「跳过 Planner 直接执行」先跑起来）。" };
    }
    if (task.status === "input_required") {
      return { ok: false, error: "执行器正在弹权限/提问菜单，请先点上方执行器卡片去窗口处理后再发追加要求。" };
    }
    if (task.status === "running" || task.status === "pending") {
      return { ok: false, error: "执行器当前这一轮模型输出还没停下（暂停只停了自动编排器）。请等本轮回答停下后再发追加，或到终端按 ESC 打断后再发。" };
    }

    const prompt = buildUserFollowUpPrompt(cur.objective, cleanIns);
    const sender = this.callbacks.sendFollowUpToExecutor
      ? this.callbacks.sendFollowUpToExecutor(task, prompt)
      : this.callbacks.resumeTaskWithPrompt(task, prompt);
    let ok: boolean;
    try {
      ok = await sender;
    } catch {
      ok = false;
    }
    if (!ok) {
      return { ok: false, error: "追加要求未能送达执行器（终端可能未就绪或刚弹出权限确认），请点上方执行器卡片到窗口确认后重试。" };
    }

    // 下发成功后才改状态与切新循环（下发失败保持原暂停/完成状态，绝不假跑）
    const now = this.clock.now();
    const ctrl = Symbol(`${runId}-user-followup`);
    this.ctrlMap.set(runId, ctrl);
    this.mergeTriggeredRuns.delete(runId); // 新一轮可能产生新改动；后端按 sha256 幂等跳过已合 patch
    this.patch(
      runId,
      null,
      (r) => ({
        ...r,
        skipReviewOnce: shouldSkipReviewForInstruction(cleanIns),
        stage: "executing",
        stageStartedAt: now,
        executorStartedAt: now,
        pauseReason: null,
        pausedFromStage: null,
        error: null,
        statusNote: "已收到你的追加要求并交给执行器，正在执行新一轮…",
        activeTargetTaskIds: [targetId],
      }),
    );
    this.recordLedger(runId, [{ taskId: targetId, kind: "followup", instruction: cleanIns, ok: true, statusNote: "追加要求已送达执行器" }]);
    void this.stepRun(runId, ctrl).catch((e) => this.failRun(runId, ctrl, `追加要求编排异常：${errText(e)}`));
    return { ok: true };
  }

  /** 手动暂停自动编排接管（active 阶段可用）：只停编排循环，绝不终止执行器进程或当前模型输出。 */
  pauseForUser(runId: string): boolean {
    const cur = this.getRun(runId);
    if (!cur || !isCollabActiveStage(cur.stage)) return false;
    const fromStage = cur.stage;
    this.ctrlMap.delete(runId); // 让正在 waitForTasksTurn 的旧 ctrl 下一轮判 stale 退出
    this.patch(runId, null, (r) => ({
      ...r,
      stage: "paused",
      pausedFromStage: fromStage,
      pauseReason: "用户手动暂停编排接管（只停了自动流程，模型/终端进程未终止；等当前输出停下后可在下方追加要求，或到窗口直接对话）",
      statusNote: "已暂停自动编排，等待你的下一步指示",
    }));
    return true;
  }

  // ── 协同总入口「对总控说话 → 总控调整子 Agent」 ──

  /** 用户向协同总入口说话：非取消阶段（含活跃推进、并行多 Worker）随时可发；同 run 串行解析。 */
  steerFromUser(runId: string, instruction: string): Promise<{ ok: boolean; error?: string; replyText?: string }> {
    const prev = (this.steerChains.get(runId) as Promise<unknown> | undefined) ?? Promise.resolve();
    const next = prev
      .catch(() => undefined)
      .then(() => this.doSteerFromUser(runId, instruction));
    this.steerChains.set(runId, next.catch(() => undefined));
    return next;
  }

  private async tryHandleSessionControlIntent(
    runId: string,
    instruction: string,
    cur: CollabRunRecord,
  ): Promise<{ ok: boolean; replyText?: string } | null> {
    const intent = parseCollabSessionControlIntent(instruction);
    if (!intent) {
      // 用户没确认取消而是继续发别的内容：自动作废待确认的取消，绝不留下隐患
      this.pendingCancelConfirm.delete(runId);
      return null;
    }

    const replyAndReturn = (replyText: string): { ok: true; replyText: string } => {
      this.appendSteerMessage(runId, "hub", replyText);
      return { ok: true, replyText };
    };

    if (intent === "request_cancel") {
      this.pendingCancelConfirm.set(runId, this.clock.now() + 60_000);
      return replyAndReturn(
        "⚠️ 取消会请求停止所有仍在运行的子 Agent 并终止本次协同（已写出的代码和文件改动不会删除）。\n确认取消请回复「确认取消」（1 分钟内有效）；想继续调整方向，直接说新要求即可。",
      );
    }

    if (intent === "confirm_cancel") {
      const exp = this.pendingCancelConfirm.get(runId);
      this.pendingCancelConfirm.delete(runId);
      if (exp === undefined || this.clock.now() > exp) {
        return replyAndReturn("当前没有待确认的取消操作，本次未执行取消。");
      }
      await this.cancelRun(runId);
      return replyAndReturn("已取消本次协同并请求停止仍在运行的子 Agent（文件与代码改动均保留未删）。");
    }

    this.pendingCancelConfirm.delete(runId);
    if (intent === "pause") {
      if (!isCollabActiveStage(cur.stage)) {
        return replyAndReturn("当前协同不在自动推进中（已暂停或已结束），无需再暂停；想继续调整直接发要求即可。");
      }
      this.pauseForUser(runId);
      return replyAndReturn("已暂停自动编排（子 Agent 进程与正在输出的内容未终止）。想继续时说「继续」或点下方「继续协同」即可。");
    }

    // finish_now：保留现场结束编排并照常触发 worktree 合入主工作区（不 commit）
    this.finishRunNow(runId);
    return replyAndReturn("已保留现场并结束自动编排，已有计划、审查记录与代码改动都保留。想继续调整随时直接跟我说。");
  }

  /** 带实时内存心跳（patchLive 只刷界面不落盘、不改 updatedAt）运行长 headless 调用，杜绝「独立审查中几分钟看着没变化」。 */
  private async runWithLiveHeartbeat<T>(
    runId: string,
    ctrl: symbol,
    expectedStage: CollabRunRecord["stage"],
    runFn: () => Promise<T>,
    makeNote: (elapsedMs: number) => string,
  ): Promise<T> {
    const startMs = this.clock.now();
    let stopped = false;
    void (async () => {
      while (!stopped && this.isCurrent(runId, ctrl)) {
        const elapsed = this.clock.now() - startMs;
        this.patchLive(runId, ctrl, (cur) => (cur.stage === expectedStage ? { ...cur, statusNote: makeNote(elapsed) } : cur));
        if (stopped) break;
        await this.clock.sleep(1_500);
      }
    })();
    try {
      return await runFn();
    } finally {
      stopped = true;
    }
  }

  private formatSecCn(ms: number): string {
    const s = Math.max(0, Math.floor(ms / 1000));
    const m = Math.floor(s / 60);
    return m > 0 ? `${m} 分 ${s % 60} 秒` : `${s} 秒`;
  }

  /**
   * 子 Agent 动态反馈进主总入口对话流（挂在 executing 现有 1.5s 轮询上，不新增 sleep 不改变时钟时序）：
   * 子 Agent 完成本轮（附成果摘要）/ 进入 input_required 需拍板 / 异常中断 三类事件按状态迁移去重播报，首轮只建基线不刷屏。
   */
  private async reportSubagentTransitions(
    runId: string,
    taskIds: readonly string[],
    allTasks: readonly Task[],
    seen: Map<string, string>,
  ): Promise<void> {
    const r0 = this.getRun(runId);
    if (!r0 || r0.stage === "cancelled") return;
    for (const id of taskIds) {
      const t = allTasks.find((x) => x.id === id);
      if (!t) continue;
      const prev = seen.get(id);
      seen.set(id, t.status);
      if (prev === undefined || prev === t.status) continue;
      const label = (t.name || t.prompt.slice(0, 12)).slice(0, 20);
      const cur = this.getRun(runId);
      if (!cur || cur.stage === "cancelled") return;

      if (t.status === "input_required") {
        let excerpt = "";
        if (this.callbacks.getLatestReplyExcerpt) {
          try {
            excerpt = (await this.callbacks.getLatestReplyExcerpt(t)).trim().slice(0, 280);
          } catch {
            excerpt = "";
          }
        }
        this.appendSteerMessage(
          runId,
          "hub",
          `🙋 子 Agent「${label}」遇到卡点需要你拍板/回答提问：${excerpt ? `\n${excerpt}` : "（点上方它的芯片可直达窗口看具体问题）"}\n我会尊重弹窗不乱按按键；你去窗口答完后我会自动接着推进（不用点继续按钮）。`,
        );
      } else if ((prev === "running" || prev === "pending") && (t.status === "awaiting_review" || t.status === "done" || t.status === "idle")) {
        let excerpt = "";
        if (this.callbacks.getLatestReplyExcerpt) {
          try {
            excerpt = (await this.callbacks.getLatestReplyExcerpt(t)).trim().slice(0, 300);
          } catch {
            excerpt = "";
          }
        }
        this.appendSteerMessage(
          runId,
          "hub",
          `✅ 子 Agent「${label}」完成了这一轮工作${excerpt ? `，它的汇报摘要：\n${excerpt}` : "（已完成本轮输出，接下来我会安排独立审查）"}`,
        );
      } else if (t.status === "failed") {
        this.appendSteerMessage(runId, "hub", `⚠️ 子 Agent「${label}」这轮执行异常中断，我正在自动恢复让它继续干（无需你操作，恢复结果会在这里反馈）。`);
      }
    }
  }

  /** 往 run.workerAssignments 台账写入派工/送达记录并持久化（内部先对账补齐缺失分工档案） */
  private recordLedger(
    runId: string,
    entries: ReadonlyArray<{
      taskId: string;
      kind: CollabAssignmentRecord["kind"];
      instruction: string;
      ok: boolean;
      statusNote?: string;
    }>,
    extraPatch?: Partial<CollabRunRecord>,
  ) {
    this.patch(runId, null, (r) => {
      const reconciled = reconcileWorkerAssignments(r, this.callbacks.getTasks());
      const workerAssignments = entries.length > 0 ? appendWorkerAssignmentHistory(reconciled, entries, this.clock.now()) : reconciled;
      return { ...r, ...extraPatch, workerAssignments };
    });
  }

  private ensureAssignmentsReady(runId: string): void {
    const cur = this.getRun(runId);
    if (!cur) return;
    if (cur.workerAssignments && cur.workerAssignments.length > 0) return;
    const tasks = this.callbacks.getTasks();
    const reconciled = reconcileWorkerAssignments(cur, tasks);
    if (reconciled.length > 0) {
      this.patch(runId, null, (r) => ({ ...r, workerAssignments: reconcileWorkerAssignments(r, this.callbacks.getTasks()) }));
    }
  }

  /** 子 Agent 上下文超过阈值（默认 22 万 token）且当前空闲时，先 best-effort 做一次 /compact 再派修复，防 50 万 token 越修越慢。 */
  private async compactWorkerIfHuge(run: CollabRunRecord, task: Task): Promise<void> {
    if (!this.callbacks.compactTaskContext) return;
    if (task.status !== "idle" && task.status !== "awaiting_review") return;
    const sp = taskSessionPath(task);
    if (!sp) return;
    const projects = this.callbacks.getProjects();
    let ctxTokens: number;
    try {
      const u = await this.io.getSessionUsage(sp, tProjectPath(task, projects));
      ctxTokens = u.contextTokens || 0;
    } catch {
      return;
    }
    if (ctxTokens < 220_000) return;
    try {
      const ok = await this.callbacks.compactTaskContext(task);
      if (ok) {
        this.appendSteerMessage(
          run.runId,
          "hub",
          `🧹 检测到子 Agent「${this.assignmentTitleFor(run, task.id)}」会话上下文已约 ${Math.round(ctxTokens / 1000)}K tokens，修前已自动做一次 /compact 瘦身，避免长上下文越修越慢。`,
        );
      }
    } catch {
      /* best-effort：compact 失败不阻塞修复下发 */
    }
  }

  private autoContinuePromptFor(run: CollabRunRecord, task: Task): string {
    const wa = reconcileWorkerAssignments(run, this.callbacks.getTasks()).find((a) => a.taskId === task.id);
    return buildAutoContinuePromptForWorker(run.objective, wa, task.prompt);
  }

  private assignmentTitleFor(run: CollabRunRecord, taskId: string): string {
    const wa = reconcileWorkerAssignments(run, this.callbacks.getTasks()).find((a) => a.taskId === taskId);
    return wa?.title || taskId;
  }

  private modelLabelForKey(key: string): string {
    const k = key.toLowerCase();
    if (k.includes("deepseek")) return "DeepSeek";
    if (k.includes("kimi")) return "Kimi";
    return key;
  }

  /** 会话 JSONL 超过 8 分钟零落盘变化却显示 running，判为卡在 API 报错/假忙的假 running。 */
  private async isTaskSessionStalled(taskId: string): Promise<boolean> {
    if (!this.io.getTaskProgressSignals) return false;
    try {
      const sigs = await this.io.getTaskProgressSignals([taskId]);
      const s = sigs.find((x) => x.taskId === taskId);
      if (!s || !s.sessionMtimeMs) return false;
      return this.clock.now() - s.sessionMtimeMs >= STALLED_RUNNING_NO_OUTPUT_MS;
    } catch {
      return false;
    }
  }

  /**
   * 编排器会话级切模型恢复：不靠子 Agent 在会话里自己换模型（--model 启动参数写死改不了），
   * 直接停止旧 PTY 并以目标模型 --resume 原 sessionId 重启下发任务。
   */
  private async executeModelSwitchForTask(
    runId: string,
    task: Task,
    instructionBody: string,
    targetModelKey: string,
  ): Promise<{ ok: boolean; modelLabel: string; modelId?: string; detail: string }> {
    const modelLabel = this.modelLabelForKey(targetModelKey);
    const liveTask = this.callbacks.getTasks().find((t) => t.id === task.id) ?? task;
    if (liveTask.status === "input_required") {
      return { ok: false, modelLabel, detail: "子 Agent 正在弹权限/提问菜单，未打扰（请先处理菜单）" };
    }
    if (!this.callbacks.restartTaskWithModel || !this.io.resolveModelIdForKey) {
      return { ok: false, modelLabel, detail: "会话级切模型通道未就绪" };
    }
    let modelId: string | null;
    try {
      modelId = await this.io.resolveModelIdForKey(targetModelKey);
    } catch (e) {
      return { ok: false, modelLabel, detail: `读取模型配置失败：${errText(e).slice(0, 80)}` };
    }
    if (!modelId) {
      return { ok: false, modelLabel, detail: `模型源配置中未找到 ${modelLabel} 模型（请检查模型设置）` };
    }
    const prompt =
      `【编排器已完成会话级模型切换】\n` +
      `本会话已由飞流编排器停止旧进程并以 ${modelLabel} 模型重新启动（--resume 恢复原会话，上下文与已改代码全部保留；你当前运行的模型就是 ${modelLabel}，无需再自行切换模型或回复「需编排器切模型」）。\n` +
      `请直接基于当前进度继续完成原任务，要求：\n${instructionBody}`;
    let res: { ok: boolean; modelId?: string; error?: string };
    try {
      res = await this.callbacks.restartTaskWithModel(liveTask, prompt, modelId);
    } catch (e) {
      res = { ok: false, error: errText(e) };
    }
    const ok = Boolean(res?.ok);
    const detail = ok ? `已以 ${modelLabel} --resume 重启继续` : (res?.error || "重启会话未就绪").slice(0, 120);
    if (ok) this.recentRestartedAt.set(liveTask.id, this.clock.now());
    this.recordLedger(runId, [
      {
        taskId: liveTask.id,
        kind: "steer",
        instruction: instructionBody,
        ok,
        statusNote: ok ? `编排器会话级切换为 ${modelLabel} 并恢复续做` : `切换 ${modelLabel} 未成功：${detail}`,
      },
    ]);
    return { ok, modelLabel, modelId, detail };
  }

  private appendSteerMessage(runId: string, role: "user" | "hub", text: string) {
    this.patch(runId, null, (r) => ({
      ...r,
      steerMessages: [...(r.steerMessages ?? []), { id: `sm_${Date.now()}_${Math.random().toString(36).slice(2, 7)}`, role, text, createdAt: this.clock.now() }].slice(-100),
    }));
  }

  private async doSteerFromUser(runId: string, rawInstruction: string): Promise<{ ok: boolean; error?: string; replyText?: string }> {
    const instruction = rawInstruction.trim();
    if (!instruction) return { ok: false, error: "请先输入要发给协同总入口的话。" };
    const cur = this.getRun(runId);
    if (!cur) return { ok: false, error: "找不到这条协同记录。" };
    if (cur.stage === "cancelled") {
      return { ok: false, error: "这条协同已取消，不能再下发总控指令；可在原会话窗口继续或新建协同。" };
    }
    this.appendSteerMessage(runId, "user", instruction);

    // 直接用自然语言操控整个协同（暂停编排 / 保留现场结束 / 取消协同带一句确认）：所有入口（会话视图、右侧回复、远程给协同说）统一生效
    const controlRes = await this.tryHandleSessionControlIntent(runId, instruction, cur);
    if (controlRes) return controlRes;

    const targetIds: string[] = [];
    for (const id of [cur.executorTaskId, ...cur.workerTaskIds]) {
      if (id && !targetIds.includes(id)) targetIds.push(id);
    }

    // 子 Agent 尚未启动：把补充要求并入协同目标重新规划
    if (targetIds.length === 0 || (cur.stage === "planning" && !cur.plan)) {
      const nextObjective = `${cur.objective}\n用户补充调整：${instruction}`;
      const ctrl = Symbol(`${runId}-steer-plan`);
      this.ctrlMap.set(runId, ctrl);
      this.patch(runId, ctrl, (r) => ({
        ...r,
        objective: nextObjective,
        stage: "planning",
        plan: null,
        stageStartedAt: this.clock.now(),
        error: null,
        pauseReason: null,
        pausedFromStage: null,
        statusNote: "已收到你的补充要求，Planner 正在按新要求调整计划…",
        workerAssignments: [],
        activeTargetTaskIds: [],
      }));
      const reply = "收到，已把你的补充要求并入协同目标，正在让 Planner 按新要求调整方案。";
      this.appendSteerMessage(runId, "hub", reply);
      void this.stepRun(runId, ctrl).catch((e) => this.failRun(runId, ctrl, `按总控要求重规划异常：${errText(e)}`));
      return { ok: true, replyText: reply };
    }

    // 明确换模型意图：由编排器直接做会话级切模型重启（--resume 保留上下文），不走「发文字让子 Agent 自己换模型」，
    // 也不依赖总控 steerDecide（总控模型本身可能同样因额度 429 失败）。input_required 权限菜单绝不碰。
    const modelSwitchIntent = parseModelSwitchIntent(instruction);
    if (modelSwitchIntent && this.callbacks.restartTaskWithModel && this.io.resolveModelIdForKey) {
      const memberSet = new Set(targetIds);
      const scopedActive = (cur.activeTargetTaskIds ?? []).filter((id) => memberSet.has(id));
      const allTasksNow = this.callbacks.getTasks();
      const preferredIds = (scopedActive.length > 0 ? scopedActive : targetIds).filter((id) => {
        const t = allTasksNow.find((x) => x.id === id);
        return t && t.status !== "done";
      });
      const finalIds = preferredIds.length > 0 ? preferredIds : targetIds;
      const okIds: string[] = [];
      const labelsOk: string[] = [];
      const problems: string[] = [];
      for (const id of finalIds) {
        const t = this.callbacks.getTasks().find((x) => x.id === id);
        if (!t) continue;
        const title = this.assignmentTitleFor(cur, id);
        const sw = await this.executeModelSwitchForTask(runId, t, instruction, modelSwitchIntent.targetModelKey);
        if (sw.ok) {
          okIds.push(id);
          labelsOk.push(`${title}（已切 ${sw.modelLabel}）`);
        } else {
          problems.push(`${title}：${sw.detail}`);
        }
      }
      if (okIds.length > 0) {
        const nowMs = this.clock.now();
        const ctrl = Symbol(`${runId}-model-switch`);
        this.ctrlMap.set(runId, ctrl);
        this.mergeTriggeredRuns.delete(runId);
        this.stallNudgeCounts.delete(runId);
        this.autoFailCounts.delete(`${runId}:executing-failed`);
        for (const k of Array.from(this.humanNotifiedKeys)) {
          if (k.startsWith(`${runId}:`)) this.humanNotifiedKeys.delete(k);
        }
        const modelLabel = this.modelLabelForKey(modelSwitchIntent.targetModelKey);
        this.patch(runId, ctrl, (r) => ({
          ...r,
          stage: "executing",
          spinGuardGraceRemaining: Math.max(r.spinGuardGraceRemaining ?? 0, 2),
          stageStartedAt: nowMs,
          executorStartedAt: nowMs,
          pauseReason: null,
          pausedFromStage: null,
          error: null,
          steerEpoch: (r.steerEpoch ?? 0) + 1,
          pendingSteers: (r.pendingSteers ?? []).filter((p) => !okIds.includes(p.taskId)),
          activeTargetTaskIds: okIds,
          statusNote: `已在会话层面切换为 ${modelLabel} 并恢复执行，完成后自动进入审查…`,
        }));
        const replyText =
          `✅ 已直接重启会话完成切模型：${labelsOk.join("、")} 已以 ${modelLabel} 重新启动（--resume 保留全部上下文与已写代码，当前运行模型已是 ${modelLabel}，不再受原模型额度限制），正在继续干活，完成后照常自动审查。` +
          (problems.length > 0 ? `\n⚠️ 未切换项：${problems.join("；")}` : "");
        this.appendSteerMessage(runId, "hub", replyText);
        void this.stepRun(runId, ctrl).catch((e) => this.failRun(runId, ctrl, `切模型后编排异常：${errText(e)}`));
        return { ok: true, replyText };
      }
      const failMsg = `⚠️ 这次没能在会话层面切换模型（未给任何子 Agent 下发文字冒充切换）：${problems.join("；") || "未找到可切换的执行任务"}。`;
      this.appendSteerMessage(runId, "hub", failMsg);
      return { ok: false, error: failMsg, replyText: failMsg };
    }

    const projects = this.callbacks.getProjects();
    const projectRoot = projects.find((p) => p.id === cur.projectId)?.path ?? "";
    this.ensureAssignmentsReady(runId);
    const curFresh = this.getRun(runId) ?? cur;
    const planSummary = curFresh.plan
      ? `目标：${curFresh.plan.goal}\n验收标准：${curFresh.plan.acceptanceCriteria.slice(0, 10).join("；")}\n子任务分工规划：${curFresh.plan.suggestedSubtasks.map((s) => `${s.title}（分工：${s.prompt.slice(0, 80)}${s.filesHint ? `，范围 ${s.filesHint}` : ""}）`).join("；")}`
      : "";
    const allTasks = this.callbacks.getTasks();
    const profiles = reconcileWorkerAssignments(curFresh, allTasks);
    const profileById = new Map(profiles.map((a) => [a.taskId, a]));
    const workers = await Promise.all(
      targetIds.map(async (taskId) => {
        const t = allTasks.find((x) => x.id === taskId);
        let excerpt = "";
        if (t && this.callbacks.getLatestReplyExcerpt) {
          try {
            excerpt = (await this.callbacks.getLatestReplyExcerpt(t)).slice(0, 450);
          } catch {
            excerpt = "";
          }
        }
        const prof = profileById.get(taskId);
        const roleScope = (prof
          ? `${prof.title}：${prof.scopePrompt}${prof.filesHint ? `（参考文件范围：${prof.filesHint}）` : ""}`
          : t?.prompt ?? ""
        ).slice(0, 600);
        return {
          taskId,
          name: prof?.title || t?.name || (t ? t.prompt.slice(0, 24) : "子任务"),
          status: t?.status ?? "unknown",
          latestReplyExcerpt: excerpt,
          roleScope,
          recentInstructions: summarizeWorkerRecentInstructions(prof, 5),
        };
      }),
    );
    // 最近几轮用户与总控的对话（不含刚刚追加的当前这条 user 消息，避免重复）
    const priorMsgs = (curFresh.steerMessages ?? []).slice(0, -1).slice(-8);
    const recentDialog = priorMsgs
      .map((m) => `${m.role === "user" ? "用户" : "总控"}：${m.text.replace(/\s+/g, " ").slice(0, 240)}`)
      .join("\n")
      .slice(0, 2000);

    const decideFn = this.io.steerDecide;
    if (!decideFn) {
      // 拍板红线：去 fallback 全员群发——未配置裁决器时绝不把原话丢给所有子 Agent
      const msg = "总控意图分析器当前未就绪，为避免误派或把主任务群发一遍，本次没有给任何子 Agent 写入指令；请稍后重试这句话。";
      this.appendSteerMessage(runId, "hub", msg);
      return { ok: false, error: msg, replyText: msg };
    }
    let rawDecision: { replyToUser: string; actions: Array<{ targetTaskId: string; instruction: string; urgency: string }> } | null = null;
    let lastDecideErr = "";
    const prevStatusNote = curFresh.statusNote;
    const steerThinkStart = this.clock.now();
    for (let attempt = 1; attempt <= 2; attempt++) {
      // 仅内存实时更新状态文案（不改 updatedAt、不触发落盘与侧边栏重排），让用户在顶部就能看到总控正在分析/重试，而不是旧的「需要你确认」
      this.patchLive(runId, null, (r) => ({
        ...r,
        statusNote:
          attempt === 1
            ? "总控正在理解你的话并安排子 Agent（思考分析中，马上回复）…"
            : "总控第一次分析未成功，正在自动重试第二次（完成后直接下发并在这里汇报）…",
      }));
      try {
        rawDecision = await decideFn({
          runId,
          objective: curFresh.objective,
          instruction,
          planSummary,
          projectRoot,
          workers,
          allowedTaskIds: targetIds,
          recentDialog,
        });
        break;
      } catch (e) {
        lastDecideErr = `${errText(e).slice(0, 90)}（本次耗时 ${Math.round((this.clock.now() - steerThinkStart) / 1000)} 秒）`;
      }
    }
    if (!rawDecision) {
      this.patchLive(runId, null, (r) => ({ ...r, statusNote: prevStatusNote }));
      const msg = `总控意图分析连续 2 次超时或失败（${lastDecideErr}），本次没有给任何子 Agent 写入指令，请稍后重发这句话（或直接说「切换到 DeepSeek 继续」）。`;
      this.appendSteerMessage(runId, "hub", msg);
      return { ok: false, error: msg, replyText: msg };
    }

    const latestRun = this.getRun(runId);
    const latestAllowed = latestRun
      ? Array.from(new Set([latestRun.executorTaskId, ...latestRun.workerTaskIds].filter((x): x is string => Boolean(x))))
      : targetIds;
    const actions = sanitizeSteerActionsJs(rawDecision.actions, latestAllowed);

    if (actions.length === 0) {
      this.patchLive(runId, null, (r) => ({ ...r, statusNote: prevStatusNote }));
      const reply = rawDecision.replyToUser?.trim() || "这是咨询类问题，未给子 Agent 下发新指令。";
      this.appendSteerMessage(runId, "hub", reply);
      return { ok: true, replyText: reply };
    }

    const now = this.clock.now();
    const items: CollabPendingSteer[] = actions.map((a, idx) => ({
      taskId: a.targetTaskId,
      instruction: a.instruction,
      urgency: a.urgency,
      createdAt: now + idx,
    }));
    const intendedIds = Array.from(new Set(items.map((i) => i.taskId)));
    this.patch(runId, null, (r) => ({
      ...r,
      steerEpoch: (r.steerEpoch ?? 0) + 1,
      skipReviewOnce: shouldSkipReviewForInstruction(instruction),
      pendingSteers: [...(r.pendingSteers ?? []), ...items].slice(-32),
      activeTargetTaskIds: intendedIds,
    }));

    const pump = await this.pumpPendingSteers(runId);
    const fmtList = (arr: string[]) => arr.join("；");
    const lines: string[] = [];
    const head = (rawDecision.replyToUser ?? "").trim();
    if (head && head !== "我已收到你的要求。") lines.push(head);
    if (pump.delivered.length > 0) lines.push(`✅ 已下发：${fmtList(pump.delivered)}`);
    if (pump.waiting.length > 0) lines.push(`⏳ 等待当前轮结束后自动下发（温和纠偏不打断手活）：${fmtList(pump.waiting)}`);
    if (pump.blocked.length > 0) lines.push(`⚠️ 待权限/提问处理后再下发（绝不误按菜单）：${fmtList(pump.blocked)}`);
    if (pump.failed.length > 0) lines.push(`❌ 暂未送达（队列按重试规则处理）：${fmtList(pump.failed)}`);
    const replyText = lines.length > 0 ? lines.join("\n") : rawDecision.replyToUser;
    this.appendSteerMessage(runId, "hub", replyText);

    this.ensureExecutingLoopForSteer(runId);
    this.scheduleSteerSweep(runId);

    return { ok: true, replyText };
  }

  private ensureExecutingLoopForSteer(runId: string) {
    const cur = this.getRun(runId);
    if (!cur || cur.stage === "cancelled") return;
    if (cur.stage === "executing" && this.ctrlMap.has(runId)) return;
    const now = this.clock.now();
    const ctrl = Symbol(`${runId}-steer-exec`);
    this.ctrlMap.set(runId, ctrl);
    this.mergeTriggeredRuns.delete(runId);
    this.patch(runId, ctrl, (r) => ({
      ...r,
      stage: "executing",
      spinGuardGraceRemaining: Math.max(r.spinGuardGraceRemaining ?? 0, 2),
      stageStartedAt: now,
      executorStartedAt: now,
      pauseReason: null,
      pausedFromStage: null,
      error: null,
      statusNote: "正在按你的总入口指令驱动子 Agent 执行调整，完成后照常进入审查…",
    }));
    void this.stepRun(runId, ctrl).catch((e) => this.failRun(runId, ctrl, `总控干预编排异常：${errText(e)}`));
  }

  private pumpPendingSteers(runId: string, emitHubReceipt = false): Promise<SteerPumpSummary> {
    const prev = this.steerPumpChains.get(runId) ?? Promise.resolve({ delivered: [], waiting: [], blocked: [], failed: [] } as SteerPumpSummary);
    const next = prev
      .catch(() => ({ delivered: [], waiting: [], blocked: [], failed: [] } as SteerPumpSummary))
      .then(async () => {
        const s = await this.doPumpPendingSteers(runId);
        if (emitHubReceipt && s.delivered.length > 0) {
          this.appendSteerMessage(runId, "hub", `✅ 已在目标子 Agent 当前轮结束后自动下发调整指令给：${s.delivered.join("、")}。`);
        }
        return s;
      });
    this.steerPumpChains.set(runId, next.catch(() => ({ delivered: [], waiting: [], blocked: [], failed: [] } as SteerPumpSummary)));
    return next;
  }

  /** 单趟扫描队列：能安全送达的立即送达并出队，忙碌的留在队列由轮询/补扫泵继续跟进；严格不碰 input_required。 */
  private async doPumpPendingSteers(runId: string): Promise<SteerPumpSummary> {
    const summary: SteerPumpSummary = { delivered: [], waiting: [], blocked: [], failed: [] };
    const cur0 = this.getRun(runId);
    const snapshot = [...(cur0?.pendingSteers ?? [])];
    const justSwitchedTaskIds = new Set<string>();
    for (const item of snapshot) {
      const cur = this.getRun(runId);
      if (!cur || cur.stage === "cancelled") return summary;
      const stillQueued = (cur.pendingSteers ?? []).some((x) => x.taskId === item.taskId && x.createdAt === item.createdAt);
      if (!stillQueued) continue;
      const task = this.callbacks.getTasks().find((t) => t.id === item.taskId);
      if (!task) {
        this.removePendingSteer(runId, item);
        this.patch(runId, null, (r) => ({
          ...r,
          activeTargetTaskIds: (r.activeTargetTaskIds ?? []).filter((id) => id !== item.taskId),
        }));
        summary.failed.push(`${item.taskId}（任务记录不存在）`);
        continue;
      }
      const label = `${task.name || task.prompt.slice(0, 12)}`;
      const rkey = `${item.taskId}:${item.createdAt}`;
      if (task.status === "input_required") {
        summary.blocked.push(label);
        continue;
      }

      // 队列里积压的换模型指令（含历史落盘的「请先将当前执行模型切换为 DeepSeek…」）：由编排器真正重启会话切模型，绝不只贴文字干等
      const queueSwitch = parseModelSwitchIntent(item.instruction);
      if (queueSwitch && this.callbacks.restartTaskWithModel && this.io.resolveModelIdForKey) {
        // 同一 worker 可能在暂停前重复发过多次「切 DeepSeek 继续」：合并为一次会话重启，
        // 避免同一 pass 里对同一 session 连续 --resume 两次互相杀进程、抢同一个会话 JSONL。
        if (justSwitchedTaskIds.has(item.taskId)) {
          this.steerDeliveryRetries.delete(rkey);
          this.removePendingSteer(runId, item);
          continue;
        }
        const sw = await this.executeModelSwitchForTask(runId, task, item.instruction, queueSwitch.targetModelKey);
        if (sw.ok) {
          justSwitchedTaskIds.add(item.taskId);
          this.steerDeliveryRetries.delete(rkey);
          // 同一任务其余重复「换同一目标模型」的队列项一并合并出队
          const extraSwitchDup = (this.getRun(runId)?.pendingSteers ?? []).filter(
            (x) => x.taskId === item.taskId && parseModelSwitchIntent(x.instruction)?.targetModelKey === queueSwitch.targetModelKey,
          );
          for (const dup of extraSwitchDup) {
            this.steerDeliveryRetries.delete(`${dup.taskId}:${dup.createdAt}`);
            this.removePendingSteer(runId, dup);
          }
          summary.delivered.push(`${label}（已切 ${sw.modelLabel} 重启续做）`);
          this.patch(runId, null, (r) => {
            const active = Array.from(new Set([...(r.activeTargetTaskIds ?? []), item.taskId]));
            return { ...r, steerEpoch: (r.steerEpoch ?? 0) + 1, activeTargetTaskIds: active };
          });
          this.appendSteerMessage(
            runId,
            "hub",
            `✅ 已在会话层面将子 Agent「${this.assignmentTitleFor(cur, item.taskId)}」切换为 ${sw.modelLabel}（已停掉卡住的旧进程并用 --resume 保留上下文继续干活），不再受原模型额度限制。`,
          );
        } else {
          const attempts = (this.steerDeliveryRetries.get(rkey) ?? 0) + 1;
          this.steerDeliveryRetries.set(rkey, attempts);
          if (attempts >= 4) {
            this.steerDeliveryRetries.delete(rkey);
            this.removePendingSteer(runId, item);
            summary.failed.push(`${label}（切换 ${sw.modelLabel} 连续 4 次未成功：${sw.detail}）`);
            this.appendSteerMessage(
              runId,
              "hub",
              `⚠️ 子 Agent「${this.assignmentTitleFor(cur, item.taskId)}」自动切换 ${sw.modelLabel} 连续未成功（${sw.detail}），已移出切换队列；检查模型源后对我说「切到 ${sw.modelLabel} 继续」即可重试。`,
            );
            this.patch(runId, null, (r) => {
              const stillQueued = (r.pendingSteers ?? []).some((x) => x.taskId === item.taskId);
              const active = (r.activeTargetTaskIds ?? []).filter((id) => id !== item.taskId || stillQueued);
              return { ...r, activeTargetTaskIds: active };
            });
          } else {
            summary.waiting.push(`${label}（切换 ${sw.modelLabel} 第 ${attempts}/4 次未就绪，稍后自动重试）`);
          }
        }
        continue;
      }

      if (item.urgency === "now" && (task.status === "running" || task.status === "pending")) {
        if (this.callbacks.interruptTask) {
          try {
            await this.callbacks.interruptTask(task);
          } catch {
            /* 打断失败继续按状态判断 */
          }
          await this.clock.sleep(600);
          if (task.status === "running" || task.status === "pending") {
            summary.waiting.push(`${label}（已发 ESC 打断，待终端确认停下后写入）`);
            continue;
          }
        } else {
          summary.waiting.push(`${label}（当前执行中，待停下后写入）`);
          continue;
        }
      }

      // 本趟刚为该 worker 完成切模型重启：旧普通队列文字别立刻贴进正在启动的 TUI，留给下一轮泵/补扫
      if (justSwitchedTaskIds.has(item.taskId)) {
        summary.waiting.push(`${label}（刚完成切模型重启，稍后自动下发）`);
        continue;
      }

      // 僵尸 running 解卡：状态是 running 但会话 JSONL 已超 8 分钟零变化（卡在 429/网络报错），不再无限「等本轮自然结束」
      const stalledRestart =
        task.status === "running" && item.urgency !== "now" && (await this.isTaskSessionStalled(task.id));

      if ((task.status === "running" || task.status === "pending") && !stalledRestart) {
        summary.waiting.push(label);
        continue;
      }

      const basePrompt = buildSteerPromptForWorker(cur.objective, item.instruction);
      const prompt = stalledRestart
        ? `【编排器提示：检测到本会话超过 8 分钟无新输出（疑似卡在模型额度/网络报错），已重启会话恢复】\n\n${basePrompt}`
        : basePrompt;
      const sender =
        stalledRestart && this.callbacks.restartTaskWithModel
          ? this.callbacks.restartTaskWithModel(task, prompt, null)
          : Promise.resolve(
              this.callbacks.sendFollowUpToExecutor
                ? this.callbacks.sendFollowUpToExecutor(task, prompt)
                : this.callbacks.resumeTaskWithPrompt(task, prompt),
            ).then((ok) => ({ ok }));
      let ok: boolean;
      try {
        ok = Boolean((await sender)?.ok);
      } catch {
        ok = false;
      }
      if (ok) {
        this.steerDeliveryRetries.delete(rkey);
        this.removePendingSteer(runId, item);
        if (stalledRestart) this.recentRestartedAt.set(item.taskId, this.clock.now());
        summary.delivered.push(stalledRestart ? `${label}（假 running 已重启恢复下发）` : label);
        if (stalledRestart && !this.stalledResumeNotified.has(rkey)) {
          this.stalledResumeNotified.add(rkey);
          this.appendSteerMessage(
            runId,
            "hub",
            `🔄 检测到子 Agent「${label}」虽显示运行中，但会话已超 8 分钟无新输出（多为模型额度/网络报错挂起），已自动重启会话并补发你的调整指令。`,
          );
        }
        this.recordLedger(
          runId,
          [
            {
              taskId: item.taskId,
              kind: "steer",
              instruction: item.instruction,
              ok: true,
              statusNote: stalledRestart ? "假 running 自动重启会话并送达指令" : "总控纠偏指令已送达",
            },
          ],
          undefined,
        );
        this.patch(runId, null, (r) => {
          const active = Array.from(new Set([...(r.activeTargetTaskIds ?? []), item.taskId]));
          return { ...r, steerEpoch: (r.steerEpoch ?? 0) + 1, activeTargetTaskIds: active };
        });
      } else {
        const attempts = (this.steerDeliveryRetries.get(rkey) ?? 0) + 1;
        this.steerDeliveryRetries.set(rkey, attempts);
        if (attempts >= 5) {
          this.steerDeliveryRetries.delete(rkey);
          this.removePendingSteer(runId, item);
          this.recordLedger(runId, [
            { taskId: item.taskId, kind: "steer", instruction: item.instruction, ok: false, statusNote: `连续 ${attempts} 次未送达，已放弃自动重试` },
          ]);
          this.patch(runId, null, (r) => {
            const stillQueued = (r.pendingSteers ?? []).some((x) => x.taskId === item.taskId);
            const active = (r.activeTargetTaskIds ?? []).filter((id) => id !== item.taskId || stillQueued);
            return { ...r, activeTargetTaskIds: active };
          });
          summary.failed.push(`${label}（连续 ${attempts} 次未送达，已放弃自动重试）`);
        } else {
          summary.waiting.push(`${label}（第 ${attempts} 次下发未就绪，稍后重试）`);
        }
      }
    }
    return summary;
  }

  private removePendingSteer(runId: string, item: CollabPendingSteer) {
    this.patch(runId, null, (r) => ({
      ...r,
      pendingSteers: (r.pendingSteers ?? []).filter((x) => !(x.taskId === item.taskId && x.createdAt === item.createdAt)),
    }));
  }

  private scheduleSteerSweep(runId: string) {
    if (this.steerSweepActive.has(runId)) return;
    this.steerSweepActive.add(runId);
    void (async () => {
      try {
        for (let i = 0; i < 90; i++) {
          const cur = this.getRun(runId);
          if (!cur || cur.stage === "cancelled" || (cur.pendingSteers ?? []).length === 0) return;
          await this.clock.sleep(2000);
          await this.pumpPendingSteers(runId, true);
        }
      } finally {
        this.steerSweepActive.delete(runId);
      }
    })();
  }

  /** 真正需要本人确认的例外：落暂停状态（不自动重试）并主动推送通知到微信/飞书提醒用户（同一阶段只通知一次）。 */
  private pauseForHumanConfirm(runId: string, ctrl: symbol, fromStage: string, reason: string) {
    const cur = this.getRun(runId);
    const fullReason = `需要确认：${reason}`;
    const updated = this.patch(runId, ctrl, (r) => ({
      ...r,
      stage: "paused",
      pausedFromStage: fromStage,
      pauseReason: fullReason,
      statusNote: `需要你确认：${reason}`,
      error: null,
    }));
    this.ctrlMap.delete(runId);
    const nkey = `${runId}:${fromStage}`;
    if (updated && !this.humanNotifiedKeys.has(nkey)) {
      this.humanNotifiedKeys.add(nkey);
      // 同步反馈到主协同总入口对话流：用户打开总入口能直接看到需要拍板的具体事项，而不只是顶部一行状态字
      this.appendSteerMessage(runId, "hub", `🔔 需要你拍板/确认：\n${reason}`);
      try {
        this.callbacks.notifyHumanNeeded?.(reason, cur?.objective ?? "");
      } catch {
        /* 推送失败不影响状态落盘 */
      }
    }
    // 「等子 Agent 提问」型暂停：只要用户去窗口/远程把提问答完（不再 input_required），无需点任何按钮自动恢复继续跑
    if (updated && isQuestionWaitPauseReason(fullReason)) {
      this.watchQuestionWaitResolve(runId);
    }
  }

  /** 有界监听「提问型」暂停：子 Agent 全部脱离 input_required 后自动 resumeRun（最多守 20 分钟自动退出，绝不挂死后台）。 */
  private watchQuestionWaitResolve(runId: string) {
    if (this.humanWatchActive.has(runId)) return;
    this.humanWatchActive.add(runId);
    void (async () => {
      try {
        for (let i = 0; i < 600; i++) {
          await this.clock.sleep(2_000);
          const r = this.getRun(runId);
          if (!r || r.stage !== "paused" || !isQuestionWaitPauseReason(r.pauseReason)) return;
          const ids = Array.from(new Set([r.executorTaskId, ...r.workerTaskIds].filter((x): x is string => Boolean(x))));
          if (ids.length === 0) return;
          const stillWaiting = this.callbacks.getTasks().some((t) => ids.includes(t.id) && t.status === "input_required");
          if (!stillWaiting) {
            this.appendSteerMessage(runId, "hub", "✅ 子 Agent 的提问已处理完，已自动恢复协同继续执行（无需你点任何按钮）。");
            this.resumeRun(runId, { auto: true });
            return;
          }
        }
      } finally {
        this.humanWatchActive.delete(runId);
      }
    })();
  }

  private failRun(runId: string, ctrl: symbol, reason: string) {
    // 全自动总纲红线：任何编排异常停机都绝不「静默标 failed 等人偶然发现」——统一转「需要确认」暂停并主动推送微信/飞书，error 详情同时保留
    const curBefore = this.getRun(runId);
    if (!curBefore) return;
    const fromStage = curBefore.stage === "failed" || curBefore.stage === "paused" ? "executing" : curBefore.stage;
    this.pauseForHumanConfirm(runId, ctrl, fromStage, `自动流程遇到异常已停下：${reason.slice(0, 160)}（可在下方直接给指示，或点「确认后继续尝试」从断点恢复）`);
    this.patch(runId, ctrl, (cur) => ({ ...cur, error: reason }));
  }

  private async refreshTokens(runId: string, ctrl: symbol): Promise<number> {
    const run = this.getRun(runId);
    if (!run || !this.isCurrent(runId, ctrl)) return run?.usedTotalTokens ?? 0;
    const ids = new Set<string>([...run.workerTaskIds, ...(run.executorTaskId ? [run.executorTaskId] : [])]);
    const tasks = this.callbacks.getTasks().filter((t) => ids.has(t.id));
    const projects = this.callbacks.getProjects();
    const perTask = this.tokensByTask.get(runId) ?? new Map<string, number>();
    this.tokensByTask.set(runId, perTask);

    for (const t of tasks) {
      const sp = taskSessionPath(t);
      if (!sp) continue;
      try {
        const usage: SessionUsage = await this.io.getSessionUsage(sp, t.worktreePath ?? projectPathOf(t, projects));
        if (!this.isCurrent(runId, ctrl)) return 0;
        perTask.set(t.id, Math.max(perTask.get(t.id) ?? 0, usage.totalTokens || 0));
      } catch {
        // 会话文件尚未生成时忽略本次采样
      }
    }
    let sum = 0;
    for (const v of perTask.values()) sum += v;
    // 仅在 token 真有增长时写盘更新；数值不变时零写入（配合实时心跳避免周期性磁盘抖动）
    if (sum > run.usedTotalTokens) {
      this.patch(runId, ctrl, (cur) => ({ ...cur, usedTotalTokens: Math.max(cur.usedTotalTokens, sum) }));
    }
    return sum;
  }

  private async stepRun(runId: string, ctrl: symbol): Promise<void> {
    if (!this.isCurrent(runId, ctrl)) return;
    const run = this.getRun(runId);
    if (!run) return;
    const projects = this.callbacks.getProjects();
    const project = projects.find((p) => p.id === run.projectId);
    if (!project) {
      this.failRun(runId, ctrl, "找不到协同所属项目");
      return;
    }

    // 预算不限（2026-12-26 用户拍板）：不设 Token/成本/时间预算暂停，自动持续执行

    switch (run.stage) {
      case "planning": {
        if (run.plan) {
          this.patch(runId, ctrl, (cur) => ({
            ...cur,
            stage: "executing",
            stageStartedAt: this.clock.now(),
            executorStartedAt: cur.executorStartedAt || this.clock.now(),
            statusNote: "Planner 计划已就绪，进入 Executor 执行",
          }));
          return this.stepRun(runId, ctrl);
        }
        this.patch(runId, ctrl, (cur) => ({ ...cur, statusNote: "Planner 正在只读制定实现计划…" }));
        let plan: CollabPlan;
        try {
          plan = await this.runWithLiveHeartbeat(
            runId,
            ctrl,
            "planning",
            () =>
              this.io.runPlanner({
                runId,
                objective: run.objective,
                projectRoot: project.path,
                maxSubtasks: run.limits.maxSubtasks,
              }),
            (ms) => `Planner 正在分析项目与代码制定方案 · 已等待 ${this.formatSecCn(ms)}（只读规划，完成后自动派工并在这里汇报）`,
          );
        } catch (e) {
          const key = `${runId}:planning`;
          const attempts = (this.autoFailCounts.get(key) ?? 0) + 1;
          this.autoFailCounts.set(key, attempts);
          if (attempts <= 5) {
            this.patch(runId, ctrl, (r) => ({ ...r, statusNote: `Planner 调用超时/失败，15 秒后自动重试（第 ${attempts}/5 次，无需你操作）…` }));
            await this.clock.sleep(15_000);
            if (!this.isCurrent(runId, ctrl)) return;
            return this.stepRun(runId, ctrl);
          }
          this.autoFailCounts.delete(key);
          this.pauseForHumanConfirm(runId, ctrl, "planning", `Planner 连续 5 次调用失败/超时：${errText(e).slice(0, 120)}（请检查模型源或配置）`);
          return;
        }
        if (!this.isCurrent(runId, ctrl)) return;
        this.autoFailCounts.delete(`${runId}:planning`);
        this.patch(runId, ctrl, (cur) => ({
          ...cur,
          plan,
          stage: "executing",
          stageStartedAt: this.clock.now(),
          executorStartedAt: this.clock.now(),
          statusNote: "Planner 计划已生成，进入 Executor 执行",
        }));
        const subList = plan.suggestedSubtasks.slice(0, 6).map((s, i) => `${i + 1}. ${s.title}`).join("\n");
        this.appendSteerMessage(
          runId,
          "hub",
          `📋 实施方案已制定好（${plan.steps.length} 个实施步骤），我会拆成 ${plan.suggestedSubtasks.length || 1} 个执行子任务派给子 Agent 开工${subList ? `：\n${subList}${plan.suggestedSubtasks.length > 6 ? "\n…" : ""}` : "（单执行器负责全部实施）"}。做完我会安排独立 Reviewer 交叉审查，有意见自动修到过。`,
        );
        return this.stepRun(runId, ctrl);
      }

      case "executing": {
        // 1. 确保 Executor 或并行 Worker 已启动
        const launched = await this.ensureExecutorsLaunched(runId, ctrl, project);
        if (!launched) return; // 内部已 failRun / pauseRun 或已切换 stage

        // 断点恢复进入 executing 时先立即泵一次队列：积压的换模型/纠偏指令在唤醒与等待前就先处理（不等 2 个 tick）
        if ((this.getRun(runId)?.pendingSteers ?? []).length > 0) {
          await this.pumpPendingSteers(runId, false);
          if (!this.isCurrent(runId, ctrl)) return;
        }

        // 2. 等待本轮全部执行器完成
        const fresh = this.getRun(runId);
        if (!fresh) return;
        const allMemberIds = fresh.workerTaskIds.length > 0 && fresh.parallelWorkers
          ? fresh.workerTaskIds
          : fresh.executorTaskId
            ? [fresh.executorTaskId]
            : [];
        if (allMemberIds.length === 0) {
          this.failRun(runId, ctrl, "没有可观察的执行任务");
          return;
        }
        // 本轮实际收到任务的 worker（由初始派工 / 总控分拣 / 修复分拣写入 activeTargetTaskIds）；未派活的子 Agent 不唤起也不参与本轮完成等待
        const scopedActive = (fresh.activeTargetTaskIds ?? []).filter((id) => allMemberIds.includes(id));
        const activeRoundIds = scopedActive.length > 0 ? Array.from(new Set(scopedActive)) : allMemberIds;
        const targetIds = activeRoundIds;
        // 自动唤醒进程已中断（interrupted）的执行子任务（如重启被杀）：发幂等续跑指令，做完汇报、未完接着做，绝不重复拉活进程
        const nowBeforeWake = this.clock.now();
        const interruptedTasks = this.callbacks
          .getTasks()
          .filter((t) =>
            targetIds.includes(t.id) &&
            t.status === "interrupted" &&
            nowBeforeWake - (this.recentRestartedAt.get(t.id) ?? 0) >= 60_000,
          );
        if (interruptedTasks.length > 0) {
          this.patch(runId, ctrl, (r) => ({ ...r, statusNote: `正在自动唤醒 ${interruptedTasks.length} 个已中断的子 Agent 继续执行（无需确认）…` }));
          let resumedAny = false;
          const ledgerEntries: Array<{ taskId: string; kind: "auto_continue"; instruction: string; ok: boolean; statusNote?: string }> = [];
          for (const t of interruptedTasks) {
            if (!this.isCurrent(runId, ctrl)) return;
            if (t.status !== "interrupted") continue;
            const ok = await this.callbacks.resumeTaskWithPrompt(t, this.autoContinuePromptFor(fresh, t));
            resumedAny = resumedAny || ok;
            ledgerEntries.push({
              taskId: t.id,
              kind: "auto_continue",
              instruction: `中断唤醒续跑分工「${this.assignmentTitleFor(fresh, t.id)}」的剩余工作`,
              ok,
              statusNote: ok ? "中断自动唤醒成功" : "中断唤醒未送达",
            });
          }
          if (ledgerEntries.length > 0) this.recordLedger(runId, ledgerEntries);
          if (resumedAny) {
            const nowR = this.clock.now();
            this.patch(runId, ctrl, (r) => ({ ...r, executorStartedAt: nowR, stageStartedAt: nowR }));
            await this.clock.sleep(1_500);
            if (!this.isCurrent(runId, ctrl)) return;
          }
        }

        const outcome = await this.waitForTasksTurn(runId, ctrl, targetIds, fresh.executorStartedAt || fresh.stageStartedAt);
        if (outcome.kind === "stale") return;
        if (outcome.kind === "needs_input") {
          this.pauseForHumanConfirm(runId, ctrl, "executing", outcome.reason);
          return;
        }
        if (outcome.kind === "failed") {
          // 先检查是否有子 Agent 在等权限/提问（真正需人审批）；有 interrupted 则下一轮唤醒；普通 failed（API 报错/异常退出）先自动恢复最多 5 次，绝不静默 failRun
          const tFailed = this.callbacks.getTasks().filter((t) => targetIds.includes(t.id));
          const waitingInputNow = tFailed.filter((t) => t.status === "input_required");
          if (waitingInputNow.length > 0) {
            this.pauseForHumanConfirm(
              runId,
              ctrl,
              "executing",
              buildQuestionWaitReason(waitingInputNow.map((t) => t.name || t.prompt.slice(0, 12))),
            );
            return;
          }
          const stillInterrupted = tFailed.some((t) => t.status === "interrupted");
          if (stillInterrupted) {
            await this.clock.sleep(5_000);
            if (!this.isCurrent(runId, ctrl)) return;
            return this.stepRun(runId, ctrl);
          }
          const fkey = `${runId}:executing-failed`;
          const attempts = (this.autoFailCounts.get(fkey) ?? 0) + 1;
          this.autoFailCounts.set(fkey, attempts);
          if (attempts <= 5) {
            this.patch(runId, ctrl, (r) => ({
              ...r,
              statusNote: `执行器异常中断（${outcome.reason.slice(0, 60)}），15 秒后自动恢复续跑（第 ${attempts}/5 次自愈，无需你操作）…`,
            }));
            await this.clock.sleep(15_000);
            if (!this.isCurrent(runId, ctrl)) return;
            const sender = this.callbacks.sendFollowUpToExecutor ?? this.callbacks.resumeTaskWithPrompt;
            const ledgerEntries: Array<{ taskId: string; kind: "auto_continue"; instruction: string; ok: boolean; statusNote?: string }> = [];
            for (const t of this.callbacks.getTasks()) {
              if (!this.isCurrent(runId, ctrl)) return;
              if (!targetIds.includes(t.id)) continue;
              if (t.status === "running" || t.status === "pending" || t.status === "input_required") continue;
              if (this.clock.now() - (this.recentRestartedAt.get(t.id) ?? 0) < 60_000) continue;
              try {
                const ok = await sender(t, this.autoContinuePromptFor(fresh, t));
                ledgerEntries.push({
                  taskId: t.id,
                  kind: "auto_continue",
                  instruction: `异常自愈第 ${attempts}/5 次续跑分工「${this.assignmentTitleFor(fresh, t.id)}」`,
                  ok,
                  statusNote: ok ? `异常自愈第 ${attempts} 次已送达` : "自愈指令未送达",
                });
              } catch {
                ledgerEntries.push({ taskId: t.id, kind: "auto_continue", instruction: `异常自愈第 ${attempts}/5 次续跑异常`, ok: false });
              }
            }
            if (ledgerEntries.length > 0) this.recordLedger(runId, ledgerEntries);
            if (!this.isCurrent(runId, ctrl)) return;
            const nowR = this.clock.now();
            this.patch(runId, ctrl, (r) => ({ ...r, executorStartedAt: nowR, stageStartedAt: nowR, error: null }));
            return this.stepRun(runId, ctrl);
          }
          this.autoFailCounts.delete(fkey);
          this.pauseForHumanConfirm(
            runId,
            ctrl,
            "executing",
            `执行器连续 5 次异常中断自动恢复后仍失败（最近原因：${outcome.reason.slice(0, 120)}），请查看子 Agent 终端或模型源后点「确认后继续尝试」`,
          );
          return;
        }
        if (outcome.kind === "stalled") {
          // 看门狗自愈（2026-12-26 拍板自动一直做）：先看有没有子 Agent 在等权限/提问（真正需人确认）；
          // 否则自动轻推未在跑的任务续跑（最多 2 次），仍 45 分钟零变化才停下来通知用户确认
          const tnow = this.callbacks.getTasks();
          const waitingNow = tnow.filter((t) => targetIds.includes(t.id) && t.status === "input_required");
          if (waitingNow.length > 0) {
            this.pauseForHumanConfirm(
              runId,
              ctrl,
              "executing",
              buildQuestionWaitReason(waitingNow.map((t) => t.name || t.prompt.slice(0, 12))),
            );
            return;
          }
          const nudges = this.stallNudgeCounts.get(runId) ?? 0;
          if (nudges >= 2) {
            this.stallNudgeCounts.delete(runId);
            this.pauseForHumanConfirm(runId, ctrl, "executing", "自动轻推 2 次后仍持续无实质进展（累计约 45 分钟），可能模型卡死，请查看子 Agent 终端");
            return;
          }
          this.stallNudgeCounts.set(runId, nudges + 1);
          this.patch(runId, ctrl, (r) => ({
            ...r,
            statusNote: `15 分钟无实质进展，已自动轻推续跑（第 ${nudges + 1}/2 次自愈，无需点继续）…`,
          }));
          const nudgeLedger: Array<{ taskId: string; kind: "auto_continue"; instruction: string; ok: boolean; statusNote?: string }> = [];
          for (const t of tnow) {
            if (!targetIds.includes(t.id)) continue;
            if (t.status === "input_required" || t.status === "running" || t.status === "pending") continue;
            const ok = await this.callbacks.resumeTaskWithPrompt(t, this.autoContinuePromptFor(fresh, t));
            nudgeLedger.push({
              taskId: t.id,
              kind: "auto_continue",
              instruction: `15 分钟零进展轻推第 ${nudges + 1}/2 次：继续分工「${this.assignmentTitleFor(fresh, t.id)}」`,
              ok,
              statusNote: ok ? "轻推续跑已送达" : "轻推指令未送达",
            });
          }
          if (nudgeLedger.length > 0) this.recordLedger(runId, nudgeLedger);
          await this.clock.sleep(10_000);
          if (!this.isCurrent(runId, ctrl)) return;
          const nowN = this.clock.now();
          this.patch(runId, ctrl, (r) => ({ ...r, executorStartedAt: nowN, stageStartedAt: nowN }));
          return this.stepRun(runId, ctrl);
        }

        // 3. 本轮正常完成（本轮跑稳了：清零执行器异常恢复计数，下次再出问题重新给满 5 次自愈机会）
        this.stallNudgeCounts.delete(runId);
        this.autoFailCounts.delete(`${runId}:executing-failed`);

        // D. 轻指令（「跑一遍看看效果」「改标题叫法」等）：完成即汇报实跑结果，跳过全套 Reviewer 复审与自动合并，等用户看效果拍板
        const afterTurn = this.getRun(runId) ?? fresh;
        if (afterTurn.skipReviewOnce) {
          const targetSet = afterTurn.activeTargetTaskIds?.length ? afterTurn.activeTargetTaskIds : targetIds;
          const parts: string[] = [];
          if (this.callbacks.getLatestReplyExcerpt) {
            for (const id of targetSet) {
              const t = this.callbacks.getTasks().find((x) => x.id === id);
              if (!t) continue;
              try {
                const ex = (await this.callbacks.getLatestReplyExcerpt(t)).trim().replace(/\s+/g, " ").slice(0, 240);
                parts.push(`• 「${t.name || t.prompt.slice(0, 16)}」：${ex || "本轮已执行完成（点开子 Agent 胶囊查看详细输出）"}`);
              } catch {
                parts.push(`• 「${t.name || t.prompt.slice(0, 16)}」：本轮已执行完成`);
              }
            }
          }
          if (!this.isCurrent(runId, ctrl)) return;
          this.patch(runId, ctrl, (cur) => ({
            ...cur,
            skipReviewOnce: false,
            stage: "awaiting_instruction",
            stageStartedAt: this.clock.now(),
            statusNote: "本轮轻任务（试跑/微调）已完成，已跳过全套复审且未合并主目录，等你验收效果后给下一步指示",
            activeTargetTaskIds: [],
          }));
          this.ctrlMap.delete(runId);
          this.appendSteerMessage(
            runId,
            "hub",
            `✅ 已按你的要求完成这轮实跑/微调（轻量指令不跑全套 Reviewer 大审查，也暂未合并进主目录）：\n${parts.length > 0 ? parts.join("\n") : "子 Agent 已完成本轮执行，可点上方子 Agent 胶囊看实时终端与产物。"}\n看完效果满意就说下一步（如「合入主目录」「提交上线」），不满意直接说哪里要改。`,
          );
          return;
        }

        // A. 并行多 worker：先把各 worker 最新代码三方合并到独立集成工作区（不动主目录），有冲突先派负责人解冲突，无冲突后只审唯一合并版
        if (afterTurn.parallelWorkers && afterTurn.workerTaskIds.length > 1 && this.io.syncIntegrationWorktree) {
          const wasConflictRound = Boolean(afterTurn.integrationConflictPending);
          let syncRes: Awaited<ReturnType<NonNullable<CollabRunnerIO["syncIntegrationWorktree"]>>> | null = null;
          try {
            syncRes = await this.io.syncIntegrationWorktree({
              projectId: afterTurn.projectId,
              runId,
              taskIds: afterTurn.workerTaskIds,
              finalizeOnly: wasConflictRound,
            });
          } catch {
            syncRes = null;
          }
          if (!this.isCurrent(runId, ctrl)) return;
          if (syncRes) {
            if (syncRes.hasConflicts) {
              const attempts = (afterTurn.integrationConflictRounds ?? 0) + 1;
              if (attempts > 3) {
                this.pauseForHumanConfirm(
                  runId,
                  ctrl,
                  "executing",
                  `集成工作区合并冲突连续 3 次自动处理仍未清干净（涉及文件：${syncRes.conflictFiles.slice(0, 6).join("、") || "未知"}），请给一句冲突取舍口径（例如「冲突文件以哪一方的改法为准」），你在下方说一句我就按你的口径继续`,
                );
                return;
              }
              // 选一个非 input_required 的负责人专门解集成目录里的冲突（优先 executorTaskId，不打扰弹菜单会话）
              const memberIds = [afterTurn.executorTaskId, ...afterTurn.workerTaskIds].filter((x): x is string => Boolean(x));
              const allTasks = this.callbacks.getTasks();
              const candidates = [afterTurn.executorTaskId, ...memberIds]
                .filter((x): x is string => Boolean(x))
                .filter((id, idx, arr) => arr.indexOf(id) === idx);
              const resolverId =
                candidates.find((id) => {
                  const t = allTasks.find((x) => x.id === id);
                  return t && t.status !== "input_required";
                }) ?? afterTurn.executorTaskId ?? afterTurn.workerTaskIds[0];
              const resolverTask = allTasks.find((t) => t.id === resolverId);
              if (!resolverTask || resolverTask.status === "input_required") {
                this.pauseForHumanConfirm(runId, ctrl, "executing", "所有子 Agent 都在等待权限/提问菜单处理，暂无法派负责人解集成合并冲突，请先处理菜单");
                return;
              }
              const conflictPrompt =
                `【集成工作区合并冲突专项处理（只解冲突、不扩大范围）】\n` +
                `系统已把各并行子任务的最新代码通过 git 三方合并汇总到独立集成工作区：\n${syncRes.integrationPath}\n` +
                `以下 ${syncRes.conflictFiles.length} 个文件存在冲突标记（<<<<<<< / ======= / >>>>>>>）：\n` +
                syncRes.conflictFiles.slice(0, 20).map((f) => `- ${f}`).join("\n") +
                `\n\n请你只在上述集成工作区目录内编辑并解决这些文件的冲突（融合各方有效改动、彻底删净冲突标记行），` +
                `**绝对不要改主项目目录，也不要改其他任何 worktree 目录的文件**；不要对主分支 git commit、不要 push。` +
                `解完后用检索确认这些文件已无 <<<<<<< 或 >>>>>>> 残留标记，跑一下与该文件相关的轻量检查，然后简要汇报即可结束本轮（系统会自动提交集成快照并安排 Reviewer 审唯一合并版本）。` +
                `\n【用户冲突取舍口径参考】若上方 Reviewer/总入口历史里有用户对这类冲突的明确拍板（比如重复模块只保留哪一套），优先按用户口径取舍。\n` +
                `\n最近用户相关拍板原话：\n` +
                (this.getRun(runId)?.steerMessages ?? [])
                  .filter((m) => m.role === "user")
                  .slice(-3)
                  .map((m) => `- ${m.text.slice(0, 200)}`)
                  .join("\n");
              const sender = this.callbacks.sendFollowUpToExecutor ?? this.callbacks.resumeTaskWithPrompt;
              let delivered = false;
              for (let att = 1; att <= 3; att++) {
                try {
                  delivered = await sender(resolverTask, conflictPrompt);
                } catch {
                  delivered = false;
                }
                if (delivered) break;
                if (att < 3) await this.clock.sleep(3_000);
              }
              if (!this.isCurrent(runId, ctrl)) return;
              if (!delivered) {
                this.pauseForHumanConfirm(runId, ctrl, "executing", `集成冲突解决指令未能送达到负责人「${this.assignmentTitleFor(afterTurn, resolverTask.id)}」（已重试 3 次），请检查子 Agent 终端状态后再试`);
                return;
              }
              const nowC = this.clock.now();
              this.patch(runId, ctrl, (cur) => ({
                ...cur,
                stage: "executing",
                integrationWorktreePath: syncRes!.integrationPath,
                integrationBaseRef: syncRes!.baseRef ?? cur.integrationBaseRef ?? null,
                integrationConflictPending: true,
                integrationConflictRounds: attempts,
                activeTargetTaskIds: [resolverTask.id],
                steerEpoch: (cur.steerEpoch ?? 0) + 1,
                stageStartedAt: nowC,
                executorStartedAt: nowC,
                statusNote: `代码已合到独立集成工作区，正在解合并冲突（第 ${attempts}/3 轮，涉及 ${syncRes!.conflictFiles.length} 个文件），解完自动审查唯一合并版本…`,
              }));
              this.recordLedger(runId, [
                {
                  taskId: resolverTask.id,
                  kind: "steer",
                  instruction: `解集成工作区合并冲突（${syncRes.conflictFiles.slice(0, 8).join("、")}）`,
                  ok: true,
                  statusNote: `第 ${attempts}/3 轮解集成冲突已送达`,
                },
              ]);
              if (attempts === 1) {
                this.appendSteerMessage(
                  runId,
                  "hub",
                  `🔀 已把各子 Agent 最新代码先三方合并到独立集成工作区（不动主目录，也不再拿三份分散碎片交叉审）。目前还有 ${syncRes.conflictFiles.length} 个文件有冲突，已派「${this.assignmentTitleFor(afterTurn, resolverTask.id)}」专门解冲突（最多 3 轮自动处理，解不掉再找你给取舍口径），解完直接审合并后的唯一完整版本。`,
                );
              }
              return this.stepRun(runId, ctrl);
            }

            // 集成合并干净（或冲突解算 finalize 完成）→ 只审集成工作区唯一合并版
            const firstTimeOrResolved = !afterTurn.integrationWorktreePath || wasConflictRound;
            this.patch(runId, ctrl, (cur) => ({
              ...cur,
              integrationWorktreePath: syncRes.integrationPath,
              integrationBaseRef: syncRes.baseRef ?? cur.integrationBaseRef ?? null,
              integrationConflictPending: false,
              integrationConflictRounds: 0,
              stage: "reviewing",
              stageStartedAt: this.clock.now(),
              statusNote: "代码已在独立集成工作区合并完成，Reviewer 正在审查合并后的唯一完整版本",
            }));
            if (firstTimeOrResolved) {
              this.appendSteerMessage(
                runId,
                "hub",
                wasConflictRound
                  ? "✅ 集成工作区的合并冲突已全部解决，接下来直接审查这份合并好的唯一完整版本（不再审三份分散 worktree 碎片）。"
                  : "🔗 各子 Agent 代码已在独立集成工作区三方合并完成（无冲突），下面直接审查合并后的唯一完整版本，不再拿三份分散碎片互相挑接口。",
              );
            }
            return this.stepRun(runId, ctrl);
          }
        }

        this.patch(runId, ctrl, (cur) => ({
          ...cur,
          stage: "reviewing",
          stageStartedAt: this.clock.now(),
          statusNote: "Executor 本轮结束，进入 Reviewer 独立审查",
        }));
        return this.stepRun(runId, ctrl);
      }

      case "fixing": {
        this.ensureAssignmentsReady(runId);
        const curFix = this.getRun(runId) ?? run;
        const lastReview = curFix.reviews[curFix.reviews.length - 1];
        if (!lastReview) {
          this.patch(runId, ctrl, (cur) => ({ ...cur, stage: "reviewing" }));
          return this.stepRun(runId, ctrl);
        }
        const sender = this.callbacks.sendFollowUpToExecutor ?? this.callbacks.resumeTaskWithPrompt;

        // 并行多 Worker：按 findings 的文件/职责归属分给对应子 Agent（而非全部只丢给 1 号 executor），只等实际收到修复活的 worker
        if (curFix.parallelWorkers && curFix.workerTaskIds.length > 0) {
          const groups = assignFixFindingsToWorkers(curFix, this.callbacks.getTasks(), lastReview.findings);
          const roundNum = curFix.fixRoundsCompleted + 1;
          const deliveredIds: string[] = [];
          const ledgerEntries: Array<{ taskId: string; kind: "fix"; instruction: string; ok: boolean; statusNote?: string }> = [];
          const profiles = reconcileWorkerAssignments(curFix, this.callbacks.getTasks());
          const titleById = new Map(profiles.map((a) => [a.taskId, a.title]));

          for (const group of groups) {
            if (!this.isCurrent(runId, ctrl)) return;
            const task = this.callbacks.getTasks().find((t) => t.id === group.taskId);
            const summaryText = (group.findings
              .map((f) => `[${f.severity}] ${f.file ? `${f.file}：` : ""}${f.issue}`)
              .join("；") || lastReview.summary || "按审查结论修复").slice(0, 1200);

            if (!task) {
              ledgerEntries.push({ taskId: group.taskId, kind: "fix", instruction: summaryText, ok: false, statusNote: "子 Agent 任务记录不存在，跳过下发" });
              continue;
            }
            const siblingWorktrees = curFix.workerTaskIds
              .filter((id) => id !== group.taskId)
              .map((id) => {
                const wtTask = this.callbacks.getTasks().find((t) => t.id === id);
                return { title: titleById.get(id) || id, worktreePath: wtTask?.worktreePath };
              });
            await this.compactWorkerIfHuge(curFix, task);
            if (!this.isCurrent(runId, ctrl)) return;
            const prompt = buildParallelWorkerFixPrompt(
              curFix.objective,
              titleById.get(group.taskId) || task.name || group.taskId,
              group.findings.length > 0 ? group.findings : [{ severity: "high", file: null, issue: lastReview.summary || "按审查总结修复", suggestion: "" }],
              lastReview.findings.length,
              roundNum,
              siblingWorktrees,
            );
            let delivered = false;
            for (let attempt = 1; attempt <= 5; attempt++) {
              if (!this.isCurrent(runId, ctrl)) return;
              this.patchLive(runId, ctrl, (cur) => ({
                ...cur,
                statusNote:
                  attempt === 1
                    ? `正在按分工向 ${groups.length} 个相关子 Agent 下发 Reviewer 修复意见…（正在下发：${titleById.get(group.taskId) || group.taskId}）`
                    : `子 Agent「${titleById.get(group.taskId) || group.taskId}」修复意见第 ${attempt}/5 次自动下发中…`,
              }));
              try {
                delivered = await (this.callbacks.sendFollowUpToExecutor
                  ? this.callbacks.sendFollowUpToExecutor(task, prompt)
                  : sender(task, prompt));
              } catch {
                delivered = false;
              }
              if (delivered) break;
              if (attempt < 5) await this.clock.sleep(10_000);
            }
            if (delivered) deliveredIds.push(group.taskId);
            ledgerEntries.push({
              taskId: group.taskId,
              kind: "fix",
              instruction: summaryText,
              ok: delivered,
              statusNote: delivered ? `第 ${roundNum} 轮分工修复已下发` : `第 ${roundNum} 轮分工修复连续 5 次下发失败`,
            });
          }
          this.recordLedger(runId, ledgerEntries);
          if (!this.isCurrent(runId, ctrl)) return;
          if (deliveredIds.length === 0) {
            this.pauseForHumanConfirm(
              runId,
              ctrl,
              "fixing",
              "并行子 Agent 修复意见均未送达（已按分工各自动重试 5 次仍不通），请查看子 Agent 终端状态后点「确认后继续尝试」",
            );
            return;
          }
          const now = this.clock.now();
          this.patch(runId, ctrl, (cur) => ({
            ...cur,
            fixRoundsCompleted: cur.fixRoundsCompleted + 1,
            stage: "executing",
            stageStartedAt: now,
            executorStartedAt: now,
            activeTargetTaskIds: deliveredIds,
            statusNote: `已向 ${deliveredIds.length} 个相关子 Agent 下发各自分工的修复意见（第 ${roundNum} 轮），正在并行修复（未分到问题的子 Agent 不空等）`,
          }));
          return this.stepRun(runId, ctrl);
        }

        // 单执行器路径：保持原有提示词与重试节奏，补台账记录与本轮目标
        const task = run.executorTaskId ? this.callbacks.getTasks().find((t) => t.id === run.executorTaskId) : undefined;
        if (!task) {
          this.failRun(runId, ctrl, "找不到 Executor 任务记录，无法下发修复");
          return;
        }
        await this.compactWorkerIfHuge(run, task);
        if (!this.isCurrent(runId, ctrl)) return;
        const fixPrompt =
          buildFixPrompt(run.objective, lastReview) +
          "\n\n【口径与边界提醒】若某条 Reviewer 意见与项目 CLAUDE.md 中用户已明确拍板的规则冲突（例如已指定截图/数据来源），**以用户项目规则为准**并在说明中写明理由，不要违背用户规则迎合 Reviewer；代码保留在工作区，不要执行 git commit（Reviewer 已被告知不因未 commit 判失败）。"
        const singleSummary = (lastReview.findings
          .map((f) => `[${f.severity}] ${f.file ? `${f.file}：` : ""}${f.issue}`)
          .join("；") || lastReview.summary || "按审查意见修复").slice(0, 1200);
        const roundNum = run.fixRoundsCompleted + 1;
        let delivered = false;
        for (let attempt = 1; attempt <= 5; attempt++) {
          if (!this.isCurrent(runId, ctrl)) return;
          this.patch(runId, ctrl, (cur) => ({
            ...cur,
            statusNote:
              attempt === 1
                ? "正在向 Executor 会话下发 Reviewer 修复意见…"
                : `修复意见第 ${attempt}/5 次自动下发中（无需点继续）…`,
          }));
          try {
            delivered = await (this.callbacks.sendFollowUpToExecutor
              ? this.callbacks.sendFollowUpToExecutor(task, fixPrompt)
              : sender(task, fixPrompt));
          } catch {
            delivered = false;
          }
          if (!this.isCurrent(runId, ctrl)) return;
          if (delivered) {
            break;
          }
          if (attempt < 5) {
            this.patch(runId, ctrl, (cur) => ({
              ...cur,
              statusNote: `Executor 修复意见暂未送达，10 秒后自动重试（第 ${attempt}/5 次未成功，无需你点继续）…`,
            }));
            await this.clock.sleep(10_000);
          }
        }
        if (!this.isCurrent(runId, ctrl)) return;
        if (!delivered) {
          this.recordLedger(runId, [
            { taskId: task.id, kind: "fix", instruction: singleSummary, ok: false, statusNote: `第 ${roundNum} 轮修复连续 5 次下发失败` },
          ]);
          this.pauseForHumanConfirm(
            runId,
            ctrl,
            "fixing",
            "Executor 修复意见连续 5 次自动下发失败（已自动重试仍不通），请查看 Executor 终端状态后点「确认后继续尝试」",
          );
          return;
        }
        this.recordLedger(runId, [
          { taskId: task.id, kind: "fix", instruction: singleSummary, ok: true, statusNote: `第 ${roundNum} 轮修复意见已送达` },
        ]);
        const now = this.clock.now();
        this.patch(runId, ctrl, (cur) => ({
          ...cur,
          fixRoundsCompleted: cur.fixRoundsCompleted + 1,
          stage: "executing",
          stageStartedAt: now,
          executorStartedAt: now,
          activeTargetTaskIds: [task.id],
          statusNote: `Reviewer 修复意见已下发，Executor 第 ${cur.fixRoundsCompleted + 1} 轮修复执行中`,
        }));
        return this.stepRun(runId, ctrl);
      }

      case "reviewing": {
        const freshTasks = this.callbacks.getTasks();
        const primaryId = run.executorTaskId ?? run.workerTaskIds[0] ?? null;
        const primaryTask = primaryId ? freshTasks.find((t) => t.id === primaryId) : undefined;
        const workerTasks = run.workerTaskIds
          .map((id) => freshTasks.find((t) => t.id === id))
          .filter((t): t is Task => Boolean(t));
        const reviewRound = run.reviews.length + 1;
        this.patch(runId, ctrl, (cur) => ({
          ...cur,
          statusNote: `Reviewer 正在独立审查（第 ${reviewRound} 次审查，只看 diff 与客观测试证据）…`,
        }));
        this.appendSteerMessage(
          runId,
          "hub",
          `🔍 开始第 ${reviewRound} 轮独立审查：Reviewer（独立新上下文，交叉模型）正在对照验收标准逐条核对代码 diff 与测试证据，不看执行者自我总结，审完我直接把结论汇报给你。`,
        );

        const inputPayload = buildReviewerInvokeInput(run, project, primaryTask, workerTasks);
        let review: CollabReview;
        try {
          review = await this.runWithLiveHeartbeat(
            runId,
            ctrl,
            "reviewing",
            () =>
              this.io.runReviewer({
                runId,
                executorModelId: run.modelId ?? null,
                input: inputPayload,
              }),
            (ms) => `Reviewer 独立审查中（第 ${reviewRound} 轮）· 已审查 ${this.formatSecCn(ms)} · 正在核对代码 diff 与验收标准，审完自动汇报（超时自动重试）`,
          );
        } catch (e) {
          const key = `${runId}:reviewing`;
          const attempts = (this.autoFailCounts.get(key) ?? 0) + 1;
          this.autoFailCounts.set(key, attempts);
          if (attempts <= 5) {
            this.patch(runId, ctrl, (r) => ({ ...r, statusNote: `Reviewer 调用超时/失败，15 秒后自动重试（第 ${attempts}/5 次，不跳过质量审查）…` }));
            await this.clock.sleep(15_000);
            if (!this.isCurrent(runId, ctrl)) return;
            return this.stepRun(runId, ctrl);
          }
          this.autoFailCounts.delete(key);
          this.pauseForHumanConfirm(runId, ctrl, "reviewing", `Reviewer 连续 5 次调用失败/超时：${errText(e).slice(0, 120)}（未自动放行，请确认模型源）`);
          return;
        }
        this.autoFailCounts.delete(`${runId}:reviewing`);
        if (!this.isCurrent(runId, ctrl)) return;

        const reviewMode = run.reviewMode ?? "pragmatic";
        const normalized: CollabReview = { ...review, effectivePass: computeEffectivePassForMode(review, reviewMode) };
        await this.refreshTokens(runId, ctrl);
        if (!this.isCurrent(runId, ctrl)) return;

        const withReview = (cur: CollabRunRecord) => ({ ...cur, reviews: [...cur.reviews, normalized] });
        const curSnapshot = this.getRun(runId) ?? run;
        const decision = decideAfterReview(
          { reviews: curSnapshot.reviews, fixRoundsCompleted: curSnapshot.fixRoundsCompleted, limits: curSnapshot.limits },
          normalized,
        );
        if (decision.stage === "done") {
          const newMediums =
            reviewMode === "strict"
              ? []
              : normalized.findings
                  .filter((f) => f.severity === "medium")
                  .map((f) => `medium${f.file ? `（${f.file}）` : ""}：${f.issue}`.slice(0, 300));
          const mergedDeferred = Array.from(new Set([...(curSnapshot.deferredReviewNotes ?? []), ...newMediums])).slice(-30);
          this.patch(runId, ctrl, (cur) => ({
            ...withReview(cur),
            deferredReviewNotes: mergedDeferred,
            stage: "done",
            stageStartedAt: this.clock.now(),
            statusNote: `Reviewer 审查通过${reviewMode === "strict" ? "" : "（实用交付档：0 条 high 阻断）"}${normalized.crossModelApplied === true ? "（交叉模型独立审查）" : normalized.crossModelApplied === false ? "（Reviewer 与 Executor 同模型，已注明）" : ""}（第 ${cur.reviews.length + 1} 次审查，累计自动修复 ${cur.fixRoundsCompleted} 轮）`,
            activeTargetTaskIds: [],
          }));
          this.ctrlMap.delete(runId);
          const mediumBacklogNote =
            newMediums.length > 0
              ? `\n\n📌 另有 ${newMediums.length} 条非阻断 medium 已记入「下轮优化清单」（不卡本轮交付与部署，后续优化时再处理、审查也不会反复拿它们挑事）：\n${newMediums.slice(0, 8).map((s) => `• ${s.slice(0, 110)}`).join("\n")}`
              : "";
          const integPathNote = curSnapshot.integrationWorktreePath
            ? `\n\n📂 审查通过的完整合并版本所在集成目录：\n${curSnapshot.integrationWorktreePath}`
            : "";
          this.appendSteerMessage(
            runId,
            "hub",
            `🎉 任务完成了！第 ${curSnapshot.reviews.length + 1} 轮独立审查已通过${normalized.crossModelApplied === true ? "（交叉模型独立审查）" : ""}（累计自动修复 ${curSnapshot.fixRoundsCompleted} 轮）${reviewMode === "strict" ? "，所有验收标准已核对通过" : "，无 high 阻断项"}。\n${normalized.summary ? `Reviewer 总结：${normalized.summary}\n` : ""}${curSnapshot.parallelWorkers ? "代码成果正在自动合入主工作区（不自动 git commit），合入结果我随后汇报给你。" : "代码改动已保留在工作区（不自动 git commit），你可以直接验收；想继续调整随时在下面跟我说。"}${mediumBacklogNote}${integPathNote}`,
          );
          this.triggerAutoMerge(runId);
          return;
        }

        // 自动迭代自动完成：未通过审查绝不因轮次到顶而标 done！
        // 但防「原地打转死循环」：若连续 3 次审查 findings 指纹完全相同（说明已连修 2 轮问题纹丝未变、模型卡住），
        // 这属于需要人给新思路的决策点 → 停下并主动推送微信/飞书（用户给句新思路或点按钮即可继续自动迭代）。
        const fp = reviewFindingsFingerprint(normalized);
        const lastTwo = curSnapshot.reviews.slice(-2);
        const spinningSameFindings =
          !normalized.effectivePass && lastTwo.length === 2 && lastTwo.every((prev) => !prev.effectivePass && reviewFindingsFingerprint(prev) === fp);
        const spinCluster = detectPersistentReviewSpin(lastTwo, normalized);
        const graceLeft = curSnapshot.spinGuardGraceRemaining ?? 0;
        if ((spinningSameFindings || spinCluster.spinning) && graceLeft <= 0) {
          this.patch(runId, ctrl, (cur) => ({ ...withReview(cur) }));
          const reason = spinningSameFindings
            ? `已自动迭代修复 ${curSnapshot.fixRoundsCompleted} 轮，但 Reviewer 指出的 ${normalized.findings.length} 条问题连续 3 次审查完全未改善（疑似原地打转）。请给一句新方向或口径取舍（直接在下方说思路即可自动接着跑，或点「确认后继续尝试」）`
            : `已自动迭代修复 ${curSnapshot.fixRoundsCompleted} 轮，但连续 3 次审查高/中问题数未减少（${spinCluster.counts.join(" → ")}）且持续卡在相同关键点：${spinCluster.recurringLabels.join("、")}（模型在换说法重复同一类问题，疑似原地打转）。请给一句拍板方向或口径（例如明确按哪条规则验收，直接在下方说即可自动接着跑，或点「确认后继续尝试」）`;
          this.pauseForHumanConfirm(runId, ctrl, "reviewing", reason);
          return;
        }

        this.patch(runId, ctrl, (cur) => ({
          ...withReview(cur),
          spinGuardGraceRemaining: graceLeft > 0 ? graceLeft - 1 : 0,
          stage: "fixing",
          stageStartedAt: this.clock.now(),
          statusNote: decision.note,
        }));
        const highMedCount = normalized.findings.filter((f) => f.severity === "high" || f.severity === "medium").length;
        const topIssues = normalized.findings
          .slice(0, 3)
          .map((f) => `• ${f.issue.slice(0, 90)}${f.file ? `（${f.file}）` : ""}`)
          .join("\n");
        this.appendSteerMessage(
          runId,
          "hub",
          `🔍 第 ${normalized.round || curSnapshot.reviews.length + 1} 轮独立审查结果：暂未通过（${highMedCount} 条高/中优先级问题，共 ${normalized.findings.length} 条 findings）。${topIssues ? `\n主要问题：\n${topIssues}${normalized.findings.length > 3 ? "\n• …（其余问题详情在下方审查记录中）" : ""}` : ""}\n我已自动整理修复意见下发给执行子 Agent 继续下一轮修复，修完再审，无需你操作。`,
        );
        if ((spinningSameFindings || spinCluster.spinning) && graceLeft > 0) {
          this.appendSteerMessage(
            runId,
            "hub",
            `🛡️ 按你确认继续的宽限保护（剩余宽限 ${graceLeft} 轮）：本轮与近期卡点仍有同名文件/标识符重合，但我不打断去问你，直接把这轮意见派给子 Agent 继续修代码，修好再审。`,
          );
        }
        return this.stepRun(runId, ctrl);
      }

      default:
        return;
    }
  }

  private async ensureExecutorsLaunched(runId: string, ctrl: symbol, project: Project): Promise<boolean> {
    const run = this.getRun(runId);
    if (!run || !this.isCurrent(runId, ctrl)) return false;

    const canParallel = resolveParallelAllowedJs(run.difficulty, run.parallelWorkers);
    const hasAnyLaunched = Boolean(run.executorTaskId) || run.workerTaskIds.length > 0;
    if (hasAnyLaunched) return true;

    if (canParallel) {
      const subs = (run.plan?.suggestedSubtasks ?? []).slice(0, run.limits.maxSubtasks);
      if (subs.length < 2) {
        this.patch(runId, ctrl, (cur) => ({
          ...cur,
          parallelWorkers: false,
          statusNote: "Planner 给出的可独立并行子任务不足 2 个，自动退回单 Executor 串行执行",
        }));
        return this.ensureExecutorsLaunched(runId, ctrl, project);
      }
      // 串行逐个创建 worktree 任务：避免同毫秒 Date.now() taskId 碰撞与 git worktree 锁竞争
      const createdIds: string[] = [];
      const createdMeta: Array<{ taskId: string; subtaskIndex: number; sub: { title: string; prompt: string; filesHint: string } }> = [];
      for (let subIdx = 0; subIdx < subs.length; subIdx++) {
        if (!this.isCurrent(runId, ctrl)) break;
        const sub = subs[subIdx];
        const prompt = buildWorkerPrompt(sub, run.objective);
        const id = await this.callbacks.submitNewTask({
          projectId: project.id,
          prompt,
          name: sub.title.slice(0, 28),
          modelId: run.modelId,
          launchMode: "worktree",
          permissionMode: run.permissionMode,
          collabRunId: runId,
          collabRole: "worker",
        });
        if (id) {
          createdIds.push(id);
          createdMeta.push({ taskId: id, subtaskIndex: subIdx, sub });
        }
      }
      const nowLaunch = this.clock.now();
      const initialAssignments: CollabWorkerAssignment[] = createdMeta.map((m) => ({
        taskId: m.taskId,
        role: "worker",
        subtaskIndex: m.subtaskIndex,
        title: m.sub.title,
        scopePrompt: m.sub.prompt,
        ...(m.sub.filesHint ? { filesHint: m.sub.filesHint } : {}),
        history: [
          {
            id: `wa_init_${m.taskId}_${nowLaunch}`,
            kind: "initial",
            instruction: m.sub.prompt.slice(0, 1200),
            createdAt: nowLaunch,
            ok: true,
            statusNote: `初始派工：${m.sub.title}`,
          },
        ],
      }));
      if (!this.isCurrent(runId, ctrl)) {
        // 用户在创建途中取消：清理刚创建出来的任务，不留孤儿后台 agent
        await this.cancelCreatedTasks(createdIds);
        return false;
      }
      if (createdIds.length === 0) {
        this.failRun(runId, ctrl, "所有并行 Worker 任务创建失败（检查目录 git 状态后重试）");
        return false;
      }
      if (createdIds.length === 1) {
        this.patch(runId, ctrl, (cur) => ({
          ...cur,
          parallelWorkers: false,
          executorTaskId: createdIds[0],
          workerTaskIds: [],
          stageStartedAt: this.clock.now(),
          executorStartedAt: this.clock.now(),
          statusNote: "仅 1 个并行子任务创建成功，已转为单任务执行",
          workerAssignments: initialAssignments,
          activeTargetTaskIds: [createdIds[0]],
        }));
        return true;
      }
      this.patch(runId, ctrl, (cur) => ({
        ...cur,
        workerTaskIds: createdIds,
        executorTaskId: createdIds[0],
        stageStartedAt: this.clock.now(),
        executorStartedAt: this.clock.now(),
        statusNote: `已自动创建 ${createdIds.length} 个并行 worktree 子任务，执行完成后交叉审查并自动合入主工作区（不自动 commit）`,
        workerAssignments: initialAssignments,
        activeTargetTaskIds: createdIds,
      }));
      return true;
    }

    const taskId = await this.callbacks.submitNewTask({
      projectId: project.id,
      prompt: run.plan ? buildExecutorPrompt(run.objective, run.plan) : run.objective,
      name: run.objective.slice(0, 24),
      modelId: run.modelId,
      launchMode: "local",
      permissionMode: run.permissionMode,
      collabRunId: runId,
      collabRole: "executor",
    });
    if (!this.isCurrent(runId, ctrl)) {
      if (taskId) await this.cancelCreatedTasks([taskId]);
      return false;
    }
    if (!taskId) {
      this.failRun(runId, ctrl, "Executor 任务创建失败（请查看主界面提示）");
      return false;
    }
    const execNow = this.clock.now();
    const execInitialPrompt = run.plan ? buildExecutorPrompt(run.objective, run.plan) : run.objective;
    this.patch(runId, ctrl, (cur) => ({
      ...cur,
      executorTaskId: taskId,
      workerTaskIds: [],
      stageStartedAt: execNow,
      executorStartedAt: execNow,
      statusNote: "Executor 已启动，正在按方案执行…",
      activeTargetTaskIds: [taskId],
      workerAssignments: [
        {
          taskId,
          role: "executor",
          title: run.plan?.goal ? run.plan.goal.slice(0, 24) : run.objective.slice(0, 24),
          scopePrompt: run.plan
            ? `目标：${run.plan.goal}\n实施步骤：${run.plan.steps.map((s) => s.title).join("；")}`
            : run.objective,
          history: [
            {
              id: `wa_init_${taskId}_${execNow}`,
              kind: "initial",
              instruction: execInitialPrompt.slice(0, 1200),
              createdAt: execNow,
              ok: true,
              statusNote: "初始派工：主执行器负责整体方案实施",
            },
          ],
        },
      ],
    }));
    return true;
  }

  private async cancelCreatedTasks(ids: string[]) {
    const tasks = this.callbacks.getTasks().filter((t) => ids.includes(t.id));
    for (const t of tasks) {
      try {
        await this.callbacks.cancelTask(t);
      } catch {
        /* ignore */
      }
    }
  }

  private async waitForTasksTurn(
    runId: string,
    ctrl: symbol,
    taskIds: string[],
    startedAt: number,
  ): Promise<
    | { kind: "finished" }
    | { kind: "failed"; reason: string }
    | { kind: "stalled"; reason: string }
    | { kind: "needs_input"; reason: string }
    | { kind: "stale" }
  > {
    const poolIds = (): string[] => {
      const r = this.getRun(runId);
      if (r) {
        if (r.workerTaskIds.length > 0 && r.parallelWorkers) return r.workerTaskIds;
        if (r.executorTaskId) return [r.executorTaskId];
      }
      return taskIds;
    };
    const roundIdsFor = (r: CollabRunRecord | null | undefined, pool: readonly string[]): string[] => {
      const scoped = (r?.activeTargetTaskIds ?? []).filter((id) => pool.includes(id));
      return scoped.length > 0 ? Array.from(new Set(scoped)) : [...pool];
    };
    const evalStates = new Map<string, TurnEvalState>();
    for (const id of poolIds()) evalStates.set(id, { sawRunning: false, nonRunningSinceMs: null });
    const seenFeedStatus = new Map<string, string>();
    let turnStartedAt = startedAt;
    let lastSteerEpoch = this.getRun(runId)?.steerEpoch ?? 0;
    let lastSteerPumpTick = -10;

    let tick = 0;
    let firstInputRequiredAt: number | null = null;
    let lastProgressAt = this.clock.now();
    let lastSnap: ProgressSnapshot | null = null;
    let liveTokens = 0;
    let fileBytesSum = 0;
    let fileMtimeSum = 0;

    for (;;) {
      if (!this.isCurrent(runId, ctrl)) return { kind: "stale" };
      tick += 1;
      const now = this.clock.now();

      // 每 4 次轮询（约 6s）采样一次真实会话 token 消耗
      if (tick === 1 || tick % 4 === 0) {
        liveTokens = await this.refreshTokens(runId, ctrl);
        if (!this.isCurrent(runId, ctrl)) return { kind: "stale" };
        if (!this.getRun(runId)) return { kind: "stale" };
      }

      // 每 2 次轮询（约 3s）采样一次会话 JSONL 文件字节/mtime（实质落盘进展，不受 spinner 假活跃干扰）
      if ((tick === 1 || tick % 2 === 0) && this.io.getTaskProgressSignals) {
        try {
          const sigs = await this.io.getTaskProgressSignals(poolIds());
          if (!this.isCurrent(runId, ctrl)) return { kind: "stale" };
          fileBytesSum = sigs.reduce((acc, s) => acc + (s.sessionBytes || 0), 0);
          fileMtimeSum = sigs.reduce((acc, s) => acc + (s.sessionMtimeMs || 0), 0);
        } catch {
          // 信号采样失败不阻断本轮，按既有 token/状态信号继续判断
        }
      }

      const allTasks = this.callbacks.getTasks();
      // 子 Agent 完成/需拍板/异常中断动态同步反馈到主协同总入口对话流（只读状态 + 异步摘要，不额外 sleep 不干扰时钟）
      await this.reportSubagentTransitions(runId, poolIds(), allTasks, seenFeedStatus);
      if (!this.isCurrent(runId, ctrl)) return { kind: "stale" };
      const poolNow = poolIds();
      const stateKey = poolNow
        .map((id) => {
          const t = allTasks.find((x) => x.id === id);
          return `${t?.status ?? "?"}:${t?.updatedAt ?? 0}`;
        })
        .join("|");
      const snap: ProgressSnapshot = { bytesSum: fileBytesSum, mtimeSum: fileMtimeSum, totalTokens: liveTokens, stateKey };
      if (isProgressChanged(lastSnap, snap)) {
        lastProgressAt = now;
        lastSnap = snap;
      }

      // 智能找人：任一目标子 Agent 连续 60s 处于 input_required（权限/提问菜单）才升级提醒；
      // 用户答完后由 watchQuestionWaitResolve 自动恢复，不用人点继续
      const waitingInputTasks = taskIds
        .map((id) => allTasks.find((t) => t.id === id))
        .filter((t): t is Task => Boolean(t && t.status === "input_required"));
      if (waitingInputTasks.length === 0) {
        firstInputRequiredAt = null;
      } else if (firstInputRequiredAt === null) {
        firstInputRequiredAt = now;
      }
      if (firstInputRequiredAt !== null && now - firstInputRequiredAt >= INPUT_REQUIRED_GRACE_MS) {
        return {
          kind: "needs_input",
          reason: buildQuestionWaitReason(waitingInputTasks.map((t) => t.name || t.prompt.slice(0, 12))),
        };
      }

      // 防卡死看门狗：只按「实质零变化时长」暂停保护，绝不按总时长暂停；暂停不杀进程
      if (now - lastProgressAt >= STALL_NO_PROGRESS_MS) {
        const mins = Math.round(STALL_NO_PROGRESS_MS / 60_000);
        return {
          kind: "stalled",
          reason: `连续 ${mins} 分钟未检测到新文件落盘、token 增长或状态变化（非时间限制，执行器进程仍在运行）。将先自动轻推续跑，无需你点击继续。`,
        };
      }

      // 协同总入口干预协调：steerEpoch 变化时重置轮次基线；只要还有待下发的干预指令就绝不提前收进 Review
      const curRunForSteer = this.getRun(runId);
      const curSteerEpoch = curRunForSteer?.steerEpoch ?? 0;
      if (curSteerEpoch !== lastSteerEpoch) {
        lastSteerEpoch = curSteerEpoch;
        turnStartedAt = now;
        lastProgressAt = now;
        firstInputRequiredAt = null;
        for (const id of poolIds()) evalStates.set(id, { sawRunning: false, nonRunningSinceMs: null });
      }
      const poolAfterPump = poolIds();
      const roundIds = roundIdsFor(this.getRun(runId), poolAfterPump);
      const hasPendingSteers = (this.getRun(runId)?.pendingSteers ?? []).some((p) => poolAfterPump.includes(p.taskId));
      if (hasPendingSteers && tick - lastSteerPumpTick >= 2) {
        lastSteerPumpTick = tick;
        await this.pumpPendingSteers(runId, true);
        if (!this.isCurrent(runId, ctrl)) return { kind: "stale" };
      }

      let allFinished = !hasPendingSteers;
      // 只评估「本轮实际派活到的子 Agent」——没被派活的子 Agent 即使一直空闲也不算未完成、不阻塞本轮进 Review
      for (const id of roundIds) {
        const task = this.callbacks.getTasks().find((t) => t.id === id);
        if (!task) continue; // 任务记录已被删除时不永久卡死本轮完成判定
        const prev = evalStates.get(id) ?? { sawRunning: false, nonRunningSinceMs: null };
        const next = evaluateExecutorTurn(task?.status, prev, turnStartedAt, now);
        evalStates.set(id, { sawRunning: next.sawRunning, nonRunningSinceMs: next.nonRunningSinceMs });
        if (next.failed) {
          return { kind: "failed", reason: `任务 ${id}：${next.reason ?? "执行失败"}` };
        }
        if (!next.finished) allFinished = false;
      }
      if (allFinished) return { kind: "finished" };

      // 仅内存刷新实时可见心跳（不改 updatedAt、不落盘），界面每 1.5s 有可见变化
      this.patchLive(runId, ctrl, (cur) =>
        cur.stage === "executing" ? { ...cur, statusNote: formatLiveTurnStatusNote(now - startedAt, now - lastProgressAt) } : cur,
      );
      await this.clock.sleep(1500);
    }
  }
}

function projectPathOf(task: Task, projects: Project[]): string {
  return projects.find((p) => p.id === task.projectId)?.path ?? "";
}

/** 纯 TS 远程协同总入口消息处理：挑目标协同 run → 走 steerFromUser → 把回执发回原聊天（channel/chatKey 原样带回）。 */
export async function dispatchRemoteCollabSteer(
  runner: CollabRunner,
  payload: { instruction?: string; channel?: string; chatKey?: string; targetRunId?: string },
  sendReply: (
    channel: string,
    chatKey: string,
    text: string,
    opts?: { runId?: string; instruction?: string },
  ) => Promise<void>,
): Promise<void> {
  const channel = String(payload.channel ?? "").trim();
  const chatKey = String(payload.chatKey ?? "").trim();
  if (!channel || !chatKey) return;
  const instruction = String(payload.instruction ?? "").trim();
  if (!instruction) {
    await sendReply(channel, chatKey, "请带上要对协同总入口说的话，例如：「给协同说 先别做视频，只做图文」。");
    return;
  }
  const runs = runner.getSnapshot();
  // 后端分拣/上下文已明确指定 targetRunId 时优先用它（如「小红书那个」追到视频协同而非默认活跃的另一条）；失效再回退最近活跃 run
  const wantedId = String(payload.targetRunId ?? "").trim();
  const run = (wantedId ? runs.find((r) => r.runId === wantedId && r.stage !== "cancelled") : undefined) ?? pickCollabRunForRemoteSteer(runs);
  if (!run) {
    await sendReply(
      channel,
      chatKey,
      "当前没有可对话的协同任务（没有进行中或未取消的协同记录）。可以先在飞流桌面发起一次协同，之后就能在这里对我说「给协同说 …」随时调整它。",
    );
    return;
  }
  const res = await runner.steerFromUser(run.runId, instruction);
  const shortObj = run.objective.trim().slice(0, 18);
  const body = res.ok ? (res.replyText ?? "已处理。") : (res.error ?? "处理失败，请稍后再试。");
  await sendReply(channel, chatKey, `协同「${shortObj}」总控回复：\n${body}`, { runId: run.runId, instruction });
}
