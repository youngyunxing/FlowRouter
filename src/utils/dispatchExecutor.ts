import type {
  DispatchRequest,
  ExecutionOrigin,
  LocalClaudeSession,
  ModelPolicy,
  ModelTier,
  Project,
  RecordExecutionInput,
  RouteCandidate,
  RouteDecision,
  Task,
} from "../types";
import {
  buildBracketedPaste,
  classifyTargetForContinue,
  describeBlockReason,
  DRAIN_LATCH_TIMEOUT_MS,
  evaluateAutoJump,
  isValidModelTier,
  PASTE_ENTER_DELAY_MS,
  resolveModelIdForDispatch,
} from "./dispatchExec";
import { collabShortTitle } from "./collabLogic";

export interface ViewSnapshot {
  projectId: string | null;
  selectedTaskId: string | null;
  isNewTask: boolean;
  localSession: LocalClaudeSession | null;
}

export interface DispatchCreateTaskInput {
  projectId: string;
  prompt: string;
  name?: string;
  modelId?: string;
  modelTier?: ModelTier;
}

export interface QueuedDispatchItem {
  id: string;
  requestId: string;
  prompt: string;
  taskId: string;
  projectId: string;
  queuedAt: number;
  label: string;
  /** 派发来源通道（默认 desktop；feishu 排队排空也不清未读/不弹桌面提示） */
  channel?: string;
  /** 远程来源上下文：排队项直到真正下发到 PTY / resume 成功时才用其回报 status=sent 登记期望回复 */
  remote?: RemoteExecContext;
  /** 排空写入被权限框/终端拒写拦截的累计次数（达到上限后明确关单告警，绝不无限转圈或静默丢弃） */
  attempts?: number;
}

export type DispatcherBanner =
  | { kind: "jumped"; requestId: string; projectId: string; taskId: string; title: string; prevView: ViewSnapshot }
  | { kind: "goTo"; requestId: string; projectId: string; taskId: string; title: string; note?: string };

export interface PendingPromptItem {
  id: string;
  requestId: string;
  prompt: string;
  status: "queued" | "routing" | "needs_confirm";
  createdAt: number;
}

export interface DispatchSnapshot {
  phase: "idle" | "routing" | "confirm" | "executing" | "done" | "error";
  decision: RouteDecision | null;
  lastSubmittedPrompt: string;
  lastMessage: string;
  lastTone: "info" | "success" | "warning" | "error";
  queue: QueuedDispatchItem[];
  queueNote: string | null;
  /** 已提交、尚未完成路由判断（或等待用户确认）的输入：后台按 FIFO 逐条判断，但输入不再被阻塞 */
  pendingPrompts: PendingPromptItem[];
  banner: DispatcherBanner | null;
  executionCount: number;
}

export interface DispatchTiming {
  now: () => number;
  sleep: (ms: number) => Promise<void>;
  schedule: (fn: () => void, ms: number) => unknown;
  cancelScheduled: (id: unknown) => void;
}


export interface RemoteExecContext {
  channel: string;
  chatKey: string;
  userText: string;
  requestId: string;
}

export interface RemoteExecReport {
  channel: string;
  chatKey: string;
  userText: string;
  status: "sent" | "queued" | "immediate";
  targetTaskId?: string;
  projectId?: string;
  queuePosition?: number;
  kind?: string;
  message?: string;
}

type RouteCtx = {
  startEpoch: number;
  prevView: ViewSnapshot;
  userConfirmed: boolean;
  channel: string;
  origin: ExecutionOrigin;
  remote?: RemoteExecContext;
  /** 静默定向续聊（统一会话记录「回复继续处理」）：不跳屏、不弹跳转浮条/确认卡、不弹 toast，结果写回时间线记录 */
  quiet?: boolean;
  /** 每次调用独立的错误输出容器（避免并发追问共享状态互相覆盖） */
  errorOut?: { error?: string };
};

export interface DispatcherDeps {
  getTasks: () => Task[];
  getProjects: () => Project[];
  getModelPolicy: () => ModelPolicy | null;
  isAutoJumpEnabled: () => boolean;
  getUserNavEpoch: () => number;
  isWindowVisible: () => boolean;
  getCurrentView: () => ViewSnapshot;
  navigateToTask: (projectId: string, taskId: string) => void;
  restoreView: (snap: ViewSnapshot) => void;
  markTaskRead: (taskId: string) => void;
  sendInput: (taskId: string, data: string) => Promise<boolean>;
  resumeWithPrompt: (task: Task, initialPrompt: string, modelId?: string, channel?: string) => Promise<boolean>;
  /** 超长会话恢复前自动「总结并开新会话」（保留原任务与旧 JSONL 档）：返回新任务 id 接管本轮 prompt；null 表示未超阈值/不满足安全条件，走原 resume 兜底 */
  handoffOversizedTask?: (task: Task, prompt: string) => Promise<{ newTaskId: string; sizeBytes: number } | null>;
  createTask: (input: DispatchCreateTaskInput) => Promise<string | null>;
  forkTask: (sourceTaskId: string, name: string) => Promise<string | null> | string | null;
  decide: (req: DispatchRequest) => Promise<RouteDecision>;
  recordExecution: (input: RecordExecutionInput) => Promise<unknown>;
  sendFeedback: (requestId: string, correction: string) => Promise<unknown>;
  notify: (message: string, tone: "success" | "warning" | "error" | "info") => void;
  /** 默认开启的自动多模型协同入口：返回 true 或协同 runId（非空字符串）表示已由协同接管该需求，不再走单会话派发 */
  autoCollab?: (args: { decision: RouteDecision; prompt: string; modelId?: string }) => Promise<boolean | string>;
  /** 驻留总控判断为 commit_merge 时执行既有自动提交合并（返回真实结果文案，桌面 toast / 远程回推共用） */
  commitAndMerge?: (text: string, opts?: { projectId?: string | null }) => Promise<{ ok: boolean; message: string }>;
  /** 驻留总控判断为 steer_collab 时把指令交给对应协同总控（写入统一会话卡并返回总控回复文案） */
  steerCollab?: (
    runId: string,
    instruction: string,
    opts?: { displayPrompt?: string; replyToRecordId?: string | null },
  ) => Promise<{ ok: boolean; error?: string; replyText?: string }>;
  /** 远程统一入口（微信/飞书）执行结果回报（由后端 remote_hub 回执与跟踪回复） */
  reportRemoteResult?: (report: RemoteExecReport) => void;
  /** 统一会话记录活动（排队 / 已发送 / 等待回复 / 自动协同），旁路写后端持久化时间线 */
  onDispatchActivity?: (ev: {
    kind: "queued" | "delivered" | "waiting_reply" | "auto_collab" | "close_reply_record";
    requestId: string;
    prompt: string;
    taskId?: string;
    projectId?: string;
    taskLabel?: string;
    replyText?: string | null;
    replyToRecordId?: string;
    collabRunId?: string;
  }) => void;
}

const QUEUE_RESCUE_RETRY_MS = 5000;
const QUEUE_DRAIN_MAX_ATTEMPTS = 3;
const DISPATCH_QUEUE_STORAGE_KEY = "nezha:dispatch-queue";

function loadPersistedQueue(): QueuedDispatchItem[] {
  try {
    if (typeof localStorage === "undefined") return [];
    const raw = localStorage.getItem(DISPATCH_QUEUE_STORAGE_KEY);
    if (!raw) return [];
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];
    const out: QueuedDispatchItem[] = [];
    for (const entry of parsed) {
      if (!entry || typeof entry !== "object") continue;
      const q = entry as Partial<QueuedDispatchItem>;
      if (
        typeof q.id !== "string" ||
        typeof q.requestId !== "string" ||
        typeof q.prompt !== "string" ||
        typeof q.taskId !== "string" ||
        typeof q.projectId !== "string" ||
        typeof q.queuedAt !== "number"
      ) {
        continue;
      }
      out.push({
        id: q.id,
        requestId: q.requestId,
        prompt: q.prompt,
        taskId: q.taskId,
        projectId: q.projectId,
        queuedAt: q.queuedAt,
        label: typeof q.label === "string" ? q.label : "目标会话",
        ...(typeof q.attempts === "number" && Number.isFinite(q.attempts) && q.attempts >= 0 ? { attempts: q.attempts } : {}),
        ...(typeof q.channel === "string" ? { channel: q.channel } : {}),
        ...(q.remote && typeof q.remote === "object"
          ? {
              remote: {
                channel: String((q.remote as RemoteExecContext).channel ?? "desktop"),
                chatKey: String((q.remote as RemoteExecContext).chatKey ?? ""),
                userText: String((q.remote as RemoteExecContext).userText ?? q.prompt),
                requestId: String((q.remote as RemoteExecContext).requestId ?? q.requestId),
              },
            }
          : {}),
      });
    }
    return out;
  } catch {
    return [];
  }
}

function persistQueue(queue: QueuedDispatchItem[]) {
  try {
    if (typeof localStorage === "undefined") return;
    if (queue.length === 0) {
      localStorage.removeItem(DISPATCH_QUEUE_STORAGE_KEY);
      return;
    }
    localStorage.setItem(DISPATCH_QUEUE_STORAGE_KEY, JSON.stringify(queue));
  } catch {
    /* 写盘失败不影响派发 */
  }
}

const DEFAULT_TIMING: DispatchTiming = {
  now: () => Date.now(),
  sleep: (ms) => new Promise((resolve) => setTimeout(resolve, ms)),
  schedule: (fn, ms) => setTimeout(fn, ms),
  cancelScheduled: (id) => clearTimeout(id as ReturnType<typeof setTimeout>),
};

function uid(): string {
  const c = globalThis.crypto as Crypto | undefined;
  return c?.randomUUID ? c.randomUUID() : `dp-${Math.random().toString(36).slice(2)}-${Date.now()}`;
}

export class DispatchExecutor {
  private deps: DispatcherDeps;
  private timing: DispatchTiming;
  private snap: DispatchSnapshot = {
    phase: "idle",
    decision: null,
    lastSubmittedPrompt: "",
    lastMessage: "",
    lastTone: "info",
    queue: [],
    queueNote: null,
    pendingPrompts: [],
    banner: null,
    executionCount: 0,
  };
  private listeners = new Set<() => void>();
  private itemSeq = 0;
  private promptSeq = 0;
  private promptByRequestId = new Map<string, string>();
  private routeQueue: Array<{
    item: PendingPromptItem;
    projectIdHint?: string;
    channel: string;
    startEpoch: number;
    prevView: ViewSnapshot;
    rawPrompt: string;
    resolve: () => void;
  }> = [];
  private routeProcessing = false;
  private confirmQueue: Array<{
    decision: RouteDecision;
    prompt: string;
    lastMessage?: string;
    lastTone?: DispatchSnapshot["lastTone"];
  }> = [];
  /** requestId → 用户点击「回复继续处理」时被回复的那张时间线记录 id（供卡片展示「↩ 回复：…」引用脉络） */
  private replyToByRequestId = new Map<string, string>();
  private taskChains = new Map<string, Promise<unknown>>();
  private draining = new Set<string>();
  private latches = new Map<string, number>();
  private latchTimers = new Map<string, unknown>();
  private rescuingTargets = new Set<string>();
  private rescueRetryTimers = new Map<string, unknown>();
  private bannerTimer: unknown = null;
  private disposed = false;

  constructor(deps: DispatcherDeps, timing: Partial<DispatchTiming> = {}) {
    this.deps = deps;
    this.timing = { ...DEFAULT_TIMING, ...timing };
    // 重启恢复：从本地存储恢复上次未送达的排队消息（等启动任务就绪后由 onTasksChanged 继续派发）
    const restoredQueue = loadPersistedQueue();
    if (restoredQueue.length > 0) {
      this.snap = {
        ...this.snap,
        queue: restoredQueue,
        queueNote: `已恢复重启前未送达的排队消息（${restoredQueue.length} 条），正在继续发送…`,
      };
    }
  }

  subscribe = (fn: () => void): (() => void) => {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  };

  getSnapshot = (): DispatchSnapshot => this.snap;

  dispose() {
    this.disposed = true;
    this.listeners.clear();
    if (this.bannerTimer !== null) this.timing.cancelScheduled(this.bannerTimer);
    for (const id of this.latchTimers.values()) this.timing.cancelScheduled(id);
    this.latchTimers.clear();
    for (const id of this.rescueRetryTimers.values()) this.timing.cancelScheduled(id);
    this.rescueRetryTimers.clear();
  }

  private patch(partial: Partial<DispatchSnapshot>) {
    if (this.disposed) return;
    this.snap = { ...this.snap, ...partial };
    if (partial.queue !== undefined) persistQueue(partial.queue);
    for (const fn of this.listeners) fn();
  }

  clearBanner() {
    if (this.bannerTimer !== null) this.timing.cancelScheduled(this.bannerTimer);
    this.bannerTimer = null;
    if (this.snap.banner) this.patch({ banner: null });
  }

  private showBanner(banner: DispatcherBanner, ttlMs = 5000) {
    if (this.bannerTimer !== null) this.timing.cancelScheduled(this.bannerTimer);
    this.patch({ banner });
    this.bannerTimer = this.timing.schedule(() => {
      this.bannerTimer = null;
      if (this.snap.banner === banner) this.patch({ banner: null });
    }, ttlMs);
  }

  dismissConfirm() {
    const cur = this.snap.decision;
    if (cur) {
      this.removeConfirm(cur.requestId);
      this.removePendingPrompt(cur.requestId);
      this.promptByRequestId.delete(cur.requestId);
    }
    if (!this.showNextConfirm()) this.patch({ phase: "idle", decision: null });
  }

  private removeConfirm(requestId: string) {
    const idx = this.confirmQueue.findIndex((c) => c.decision.requestId === requestId);
    if (idx >= 0) this.confirmQueue.splice(idx, 1);
  }

  private showNextConfirm(): boolean {
    const head = this.confirmQueue[0];
    if (!head) return false;
    this.patch({
      phase: "confirm",
      decision: head.decision,
      lastSubmittedPrompt: head.prompt,
      lastMessage: head.lastMessage ?? "",
      lastTone: head.lastTone ?? "info",
    });
    return true;
  }

  private enqueueConfirm(
    decision: RouteDecision,
    prompt: string,
    lastMessage?: string,
    lastTone?: DispatchSnapshot["lastTone"],
  ) {
    if (this.confirmQueue.some((c) => c.decision.requestId === decision.requestId)) return;
    const wasEmpty = this.confirmQueue.length === 0;
    this.confirmQueue.push({ decision, prompt, lastMessage, lastTone });
    if (wasEmpty) this.showNextConfirm();
  }

  private updatePendingPrompt(requestId: string, patch: Partial<PendingPromptItem>) {
    if (!this.snap.pendingPrompts.some((p) => p.requestId === requestId)) return;
    const next = this.snap.pendingPrompts.map((p) => (p.requestId === requestId ? { ...p, ...patch } : p));
    this.patch({ pendingPrompts: next });
  }

  private removePendingPrompt(requestId: string) {
    if (!this.snap.pendingPrompts.some((p) => p.requestId === requestId)) return;
    this.patch({ pendingPrompts: this.snap.pendingPrompts.filter((p) => p.requestId !== requestId) });
  }

  private async safeRecord(input: RecordExecutionInput) {
    try {
      await this.deps.recordExecution({ channel: "desktop", ...input });
    } catch {
      /* telemetry 写失败绝不影响任务执行 */
    }
    this.patch({ executionCount: this.snap.executionCount + 1 });
  }

  private taskLabel(taskId: string): string {
    const t = this.deps.getTasks().find((x) => x.id === taskId);
    if (!t) return "目标会话";
    const p = this.deps.getProjects().find((x) => x.id === t.projectId);
    return `${p ? `${p.name} · ` : ""}${t.name || t.prompt.slice(0, 24) || "未命名会话"}`;
  }

  private runOnTaskChain<T>(taskId: string, fn: () => Promise<T>): Promise<T> {
    const prev = this.taskChains.get(taskId) ?? Promise.resolve();
    const next = prev.then(fn, fn);
    this.taskChains.set(
      taskId,
      next.then(() => undefined, () => undefined),
    );
    return next;
  }

  async submitPrompt(rawPrompt: string, projectIdHint?: string | null, channel = "desktop"): Promise<void> {
    const prompt = rawPrompt.trim();
    if (!prompt) {
      this.patch({ phase: "confirm", decision: null, lastSubmittedPrompt: "", lastMessage: "请先输入你的需求", lastTone: "warning" });
      return;
    }
    const requestId = uid();
    const item: PendingPromptItem = {
      id: `pr-${this.timing.now()}-${++this.promptSeq}`,
      requestId,
      prompt,
      status: "queued",
      createdAt: this.timing.now(),
    };
    const startEpoch = this.deps.getUserNavEpoch();
    const prevView = this.deps.getCurrentView();
    this.promptByRequestId.set(requestId, rawPrompt);
    this.patch({
      pendingPrompts: [...this.snap.pendingPrompts, item],
      ...(this.snap.phase === "confirm"
        ? {}
        : { phase: "routing" as const, decision: null, lastSubmittedPrompt: rawPrompt, lastMessage: "", lastTone: "info" as const }),
    });
    const done = new Promise<void>((resolve) => {
      this.routeQueue.push({ item, projectIdHint: projectIdHint ?? undefined, channel, startEpoch, prevView, rawPrompt, resolve });
    });
    void this.drainRouteQueue();
    await done;
  }

  /**
   * 路由队列：驻留总控是单会话连续记忆，判断本身按 FIFO 串行（与后端锁一致，避免乱序）；
   * 但每条需求判断完成后立即异步派发（runRoute 不阻塞下一条判断），不同目标会话/项目/协同可并行执行，
   * 同一目标会话仍由 runOnTaskChain + 按 taskId 队列保证顺序与不交错写 PTY。
   */
  private async drainRouteQueue(): Promise<void> {
    if (this.routeProcessing) return;
    this.routeProcessing = true;
    try {
      while (this.routeQueue.length > 0) {
        const job = this.routeQueue.shift()!;
        if (this.disposed) {
          job.resolve();
          continue;
        }
        this.updatePendingPrompt(job.item.requestId, { status: "routing" });
        if (job.channel === "desktop" && this.snap.phase !== "confirm") {
          this.patch({ phase: "routing", decision: null, lastSubmittedPrompt: job.rawPrompt, lastMessage: "", lastTone: "info" });
        }
        let d: RouteDecision;
        try {
          d = await this.deps.decide({
            requestId: job.item.requestId,
            prompt: job.item.prompt,
            projectIdHint: job.projectIdHint,
          });
        } catch (err) {
          if (this.disposed) {
            job.resolve();
            continue;
          }
          this.removePendingPrompt(job.item.requestId);
          this.patch({
            phase: "error",
            lastMessage: err instanceof Error ? err.message : String(err),
            lastTone: "error",
          });
          job.resolve();
          continue;
        }
        if (this.disposed) {
          job.resolve();
          continue;
        }
        if (!d.autoExecute) {
          this.updatePendingPrompt(job.item.requestId, { status: "needs_confirm" });
          this.enqueueConfirm(d, job.rawPrompt);
          job.resolve();
          continue;
        }
        if (job.channel === "desktop" && this.snap.phase !== "confirm") {
          this.patch({ phase: "executing", decision: d });
        }
        const ctx: RouteCtx = {
          startEpoch: job.startEpoch,
          prevView: job.prevView,
          userConfirmed: false,
          channel: job.channel,
          origin: "route_llm",
        };
        // 异步派发：执行/新建/唤醒/排队不阻塞后续需求的路由判断
        void this.runRoute(d, job.item.prompt, ctx)
          .catch((err) => {
            if (!this.disposed) {
              this.patch({
                phase: "error",
                lastMessage: err instanceof Error ? err.message : String(err),
                lastTone: "error",
              });
            }
          })
          .finally(() => {
            this.removePendingPrompt(job.item.requestId);
            this.promptByRequestId.delete(job.item.requestId);
            job.resolve();
          });
      }
    } finally {
      this.routeProcessing = false;
      if (this.routeQueue.length > 0 && !this.disposed) void this.drainRouteQueue();
    }
  }

  /** 微信/飞书远程统一入口预决策执行：走同一 runRoute，不跳屏不改桌面状态，并把下发结果回报给 remote_hub */
  async executeRemotePrecomputedDecision(d: RouteDecision, rawPrompt: string, remote: RemoteExecContext): Promise<void> {
    if (this.disposed || !d?.requestId || !remote) return;
    const clean = (d.cleanPrompt ?? "").trim() || rawPrompt.trim();
    if (!clean) {
      this.reportRemote(remote, { status: "immediate", kind: "failed", message: "需求文本为空，请补充具体内容再发。" });
      return;
    }
    try {
      await this.runRoute(d, rawPrompt || clean, {
        startEpoch: this.deps.getUserNavEpoch(),
        prevView: this.deps.getCurrentView(),
        userConfirmed: true,
        channel: remote.channel === "wechat" ? "wechat" : "feishu",
        origin: "route_llm",
        remote,
      });
    } catch (err) {
      this.reportRemote(remote, {
        status: "immediate",
        kind: "failed",
        message: `远程需求下发异常：${err instanceof Error ? err.message : String(err)}`.slice(0, 200),
      });
    }
  }

  /**
   * 统一会话「回复继续处理」：用户锁定某条任务记录连续追问时定向发给该 taskId（绝不重新猜路由、不新建任务、不弹路由确认）。
   * 复用按 taskId 串行链 + 活 PTY 粘贴 / 忙碌 FIFO 排队 / 休眠 resume 唤醒 + unified-session 记录活动（Stop 后自动回填回复）；
   * quiet 模式不跳屏、不打断右侧输入框连续打字。
   */
  async followUpOnTask(
    taskId: string,
    prompt: string,
    opts?: { replyToRecordId?: string },
  ): Promise<{ ok: boolean; error?: string; recorded?: boolean }> {
    const clean = prompt.trim();
    if (!clean || !taskId) return { ok: false, recorded: false, error: "追问内容为空。" };
    const task = this.deps.getTasks().find((t) => t.id === taskId && !t.deleted);
    if (!task) return { ok: false, recorded: false, error: "该记录对应的会话已删除或不存在，无法直接追问。" };

    const kind = classifyTargetForContinue(task);
    if (kind === "input_required" || kind === "need_reconnect" || kind === "unavailable") {
      const reason =
        kind === "input_required"
          ? "未发送：该会话正在等你确认权限或回答提问，请先点这条卡片去处理完再发追问。"
          : kind === "need_reconnect"
            ? "未发送：该会话终端断开但进程仍在运行，请先在桌面「重连」后再发。"
            : "未发送：该会话当前状态已失效，无法接收输入。";
      return { ok: false, recorded: false, error: reason };
    }

    this.itemSeq += 1;
    const requestId = `fu_${this.timing.now().toString(36)}_${this.itemSeq.toString(36)}_${Math.random().toString(36).slice(2, 6)}`;
    if (opts?.replyToRecordId) {
      this.replyToByRequestId.set(requestId, opts.replyToRecordId);
      if (this.replyToByRequestId.size > 300) {
        const oldest = this.replyToByRequestId.keys().next().value;
        if (oldest) this.replyToByRequestId.delete(oldest);
      }
    }

    // 预写记录（立即在右侧时间线显示追问卡片）：之后 queued/delivered/waiting_reply 按同一 requestId 原地流转
    this.emitActivity({
      kind: "queued",
      requestId,
      prompt: clean,
      taskId: task.id,
      projectId: task.projectId,
      taskLabel: task.name || this.taskLabel(task.id),
      replyToRecordId: opts?.replyToRecordId,
    });

    const d: RouteDecision = {
      requestId,
      action: kind === "resume" ? "resume_inactive" : "continue_active",
      taskId: task.id,
      projectId: task.projectId,
      confidence: 1,
      reason: "用户在统一会话点击「回复继续处理」定向追问",
      candidates: [],
      autoExecute: true,
      cleanPrompt: clean,
    };
    const errorOut: { error?: string } = {};
    const ctx: RouteCtx = {
      startEpoch: this.deps.getUserNavEpoch(),
      prevView: this.deps.getCurrentView(),
      userConfirmed: true,
      channel: "desktop",
      origin: "followup_direct",
      quiet: true,
      errorOut,
    };
    await this.runOnTaskChain(task.id, () => this.execTarget(task.id, d, clean, ctx, undefined));
    if (errorOut.error) {
      this.emitActivity({
        kind: "close_reply_record",
        requestId,
        prompt: clean,
        taskId: task.id,
        projectId: task.projectId,
        taskLabel: task.name || this.taskLabel(task.id),
        replyText: errorOut.error,
      });
      return { ok: false, error: errorOut.error, recorded: true };
    }
    return { ok: true, recorded: true };
  }

  async confirmAction(opts: {
    mode: "target" | "new" | "fork";
    targetTaskId?: string;
    targetProjectId?: string;
    candidate?: RouteCandidate;
  }): Promise<void> {
    const base = this.snap.decision;
    if (!base) return;
    let d: RouteDecision;
    if (opts.mode === "new") {
      d = { ...base, action: "create_new", taskId: undefined, projectId: opts.targetProjectId ?? base.projectId, autoExecute: true };
    } else if (opts.mode === "fork") {
      d = { ...base, action: "fork", taskId: opts.targetTaskId ?? base.taskId, projectId: opts.targetProjectId ?? base.projectId, autoExecute: true };
    } else {
      const tid = opts.targetTaskId ?? opts.candidate?.taskId ?? base.taskId;
      const t = this.deps.getTasks().find((x) => x.id === tid);
      const kind = classifyTargetForContinue(t);
      const action = kind === "resume" ? "resume_inactive" : "continue_active";
      d = { ...base, action, taskId: tid, projectId: t?.projectId ?? opts.candidate?.projectId ?? base.projectId, autoExecute: true };
    }
    const ctx: RouteCtx = {
      startEpoch: this.deps.getUserNavEpoch(),
      prevView: this.deps.getCurrentView(),
      userConfirmed: true,
      channel: "desktop",
      origin: "route_llm",
    };
    const promptForRun = this.promptByRequestId.get(base.requestId) ?? this.snap.lastSubmittedPrompt;
    this.removeConfirm(base.requestId);
    this.updatePendingPrompt(base.requestId, { status: "routing" });
    this.patch({ phase: "executing", decision: d });
    await this.runRoute(d, promptForRun, ctx);
    this.removePendingPrompt(base.requestId);
    this.promptByRequestId.delete(base.requestId);
    if (!this.showNextConfirm() && this.snap.phase === "confirm") {
      this.patch({ phase: "idle", decision: null });
    }
  }

  jumpToTaskOnly(projectId: string, taskId: string) {
    this.deps.navigateToTask(projectId, taskId);
  }

  async sendFeedback(correction: "reassign" | "new_session" | "edit_prompt" | "revert_jump"): Promise<void> {
    const banner = this.snap.banner;
    const reqId = this.snap.decision?.requestId ?? banner?.requestId ?? null;
    if (correction === "revert_jump" && banner && banner.kind === "jumped") {
      this.deps.restoreView(banner.prevView);
      this.clearBanner();
    }
    if (reqId) {
      try {
        await this.deps.sendFeedback(reqId, correction);
      } catch {
        /* ignore */
      }
    }
    if (correction !== "revert_jump") {
      if (reqId) {
        this.removeConfirm(reqId);
        this.removePendingPrompt(reqId);
        this.promptByRequestId.delete(reqId);
      }
      if (!this.showNextConfirm()) this.patch({ phase: "idle", decision: null });
    }
  }

  cancelQueued(itemId: string) {
    const next = this.snap.queue.filter((q) => q.id !== itemId);
    if (next.length !== this.snap.queue.length) {
      for (const item of this.snap.queue) {
        if (item.id === itemId) {
          // 必须同步关闭后端 records.json 里的 queued 记录，否则移出 snapshot.queue 后卡片会在下次轮询以孤儿 queued 复活
          this.emitActivity({
            kind: "close_reply_record",
            requestId: item.requestId,
            prompt: item.prompt,
            taskId: item.taskId,
            projectId: item.projectId,
            taskLabel: item.label,
            replyText: "已手动取消这条排队消息，未发送到会话。可点下方「回复继续处理」重新发送。",
          });
          this.reportRemote(item.remote, { status: "immediate", kind: "cancelled", targetTaskId: item.taskId, projectId: item.projectId, message: `排队消息「${item.prompt.slice(0, 24)}」已被取消，未发送。` });
        }
      }
      this.patch({ queue: next });
    }
  }

  private reportRemote(remote: RemoteExecContext | undefined, partial: Omit<RemoteExecReport, "channel" | "chatKey" | "userText">) {
    if (!remote) return;
    try {
      this.deps.reportRemoteResult?.({
        channel: remote.channel,
        chatKey: remote.chatKey,
        userText: remote.userText,
        ...partial,
      });
    } catch {
      // 远程回报失败不影响任务执行本身
    }
  }

  private emitActivity(ev: Parameters<NonNullable<DispatcherDeps["onDispatchActivity"]>>[0]) {
    try {
      const extraRid = ev.requestId ? this.replyToByRequestId.get(ev.requestId) : undefined;
      this.deps.onDispatchActivity?.(extraRid && !ev.replyToRecordId ? { ...ev, replyToRecordId: extraRid } : ev);
    } catch {
      // 统一会话记录是旁路记录，失败绝不影响派发执行
    }
  }

  private patchChannel(ctx: { channel: string; quiet?: boolean }, value: Partial<DispatchSnapshot>) {
    if (ctx.channel !== "desktop") return;
    if (ctx.quiet && (value.phase === "confirm" || value.phase === "done")) return;
    if (value.phase === "confirm" && value.decision) {
      const prompt =
        this.promptByRequestId.get(value.decision.requestId) ??
        this.snap.lastSubmittedPrompt;
      this.enqueueConfirm(value.decision, prompt, value.lastMessage, value.lastTone);
      return;
    }
    // 有确认卡待处理时，不让其他并发路由的收尾把确认卡/确认态冲掉
    if (this.confirmQueue.length > 0) {
      const { phase: _phase, decision: _decision, ...rest } = value;
      if (Object.keys(rest).length > 0) this.patch(rest);
      return;
    }
    this.patch(value);
  }

  private notifyChannel(ctx: { channel: string; quiet?: boolean }, message: string, tone: "success" | "warning" | "error" | "info") {
    if (ctx.channel === "desktop" && !ctx.quiet) this.deps.notify(message, tone);
  }

  private async runRoute(
    d: RouteDecision,
    rawPrompt: string,
    ctx: RouteCtx,
  ): Promise<void> {
    const clean = (d.cleanPrompt ?? "").trim() || rawPrompt.trim();
    if (!clean) {
      this.reportRemote(ctx.remote, { status: "immediate", kind: "failed", message: "请输入具体的需求内容（不能只写指令前缀）。" });
      this.patchChannel(ctx, { phase: "confirm", lastMessage: "请输入具体的需求内容（不能只写指令前缀）。", lastTone: "warning" });
      return;
    }
    // 驻留总控判断为用户要求提交/合并：执行既有 worktree_commit_and_merge，不派给任务会话
    if (d.action === "commit_merge") {
      const startedAt = this.timing.now();
      let ok = false;
      let message = "当前环境未开启自动提交。";
      try {
        if (this.deps.commitAndMerge) {
          const res = await this.deps.commitAndMerge(clean, { projectId: d.projectId ?? null });
          ok = res.ok;
          message = res.message;
        }
      } catch (err) {
        message = `自动提交失败：${String(err)}`;
      }
      this.reportRemote(ctx.remote, {
        status: "immediate",
        kind: "commit_merge",
        projectId: d.projectId ?? undefined,
        message,
      });
      await this.safeRecord({
        requestId: d.requestId,
        action: "commit_merge",
        result: ok ? "committed" : "failed",
        targetProjectId: d.projectId ?? undefined,
        durationMs: this.timing.now() - startedAt,
        ...(ok ? {} : { error: message }),
        channel: ctx.channel,
        origin: ctx.origin});
      if (ctx.channel === "desktop" && ctx.quiet) {
        // 静默追问模式下只回写状态，不打扰
      }
      this.notifyChannel(ctx, message, ok ? "success" : "warning");
      this.patchChannel(ctx, { phase: "done", decision: null, lastMessage: message, lastTone: ok ? "success" : "warning" });
      return;
    }

    // 指挥已有协同（驻留总控判断为 steer_collab：collabRunId 由后端按当前协同列表校验）
    if (d.action === "steer_collab") {
      const startedAt = this.timing.now();
      const runId = d.collabRunId;
      let ok = false;
      let replyText = "未能确定要指挥哪条协同团队，请补充协同名称或重新描述需求。";
      try {
        if (runId && this.deps.steerCollab) {
          const res = await this.deps.steerCollab(runId, clean, { displayPrompt: rawPrompt });
          ok = res.ok;
          replyText = res.ok ? (res.replyText ?? "总控已收到并处理。") : (res.error ?? "协同总控处理失败，请稍后再试。");
        }
      } catch (err) {
        replyText = `协同总控调用异常：${err instanceof Error ? err.message : String(err)}`;
      }
      this.reportRemote(ctx.remote, { status: "immediate", kind: "steer_collab", message: replyText });
      await this.safeRecord({
        requestId: d.requestId,
        action: "steer_collab",
        result: ok ? "sent" : "failed",
        durationMs: this.timing.now() - startedAt,
        ...(ok ? {} : { error: replyText }),
        channel: ctx.channel,
        origin: ctx.origin});
      this.notifyChannel(ctx, ok ? "已转给协同总控" : replyText, ok ? "info" : "warning");
      this.patchChannel(ctx, { phase: "done", decision: null, lastMessage: replyText, lastTone: ok ? "info" : "warning" });
      return;
    }

    // 模型指定与协同模式完全由驻留总控输出（explicitModel / modelTier / modelId / workflow）驱动
    const policy = this.deps.getModelPolicy();
    const decisionModelId =
      d.modelId ?? (d.modelTier ? resolveModelIdForDispatch({ modelTier: d.modelTier }, policy) : undefined);
    const modelIdOverride = d.explicitModel ? decisionModelId : undefined;

    if (this.deps.autoCollab && d.workflow === "collab") {
      {
        const collabPid = d.projectId && this.deps.getProjects().some((p) => p.id === d.projectId) ? d.projectId : null;
        if (collabPid) {
          const collabStartedAt = this.timing.now();
          const acceptedVal = await this.deps
            .autoCollab({
              decision: { ...d, projectId: collabPid },
              prompt: clean,
              modelId: modelIdOverride,
            })
            .then((v) => v, () => false as const);
          if (acceptedVal) {
            const collabRunId = typeof acceptedVal === "string" && acceptedVal.trim() ? acceptedVal.trim() : undefined;
            // 协同接管同样是「已执行成功」：必须写 routing.executed 并把 recent.json 从 decided 收敛为 executed_ok，
            // 否则会被后续同渠道决策刷成 superseded（或被 30min TTL 刷成 expired），造成「需求被取代」假象。
            await this.safeRecord({
              requestId: d.requestId,
              action: d.action,
              result: "collab_started",
              targetProjectId: collabPid,
              durationMs: this.timing.now() - collabStartedAt,
              channel: ctx.channel,
              origin: ctx.origin});
            this.reportRemote(ctx.remote, { status: "immediate", kind: "collab", message: "已自动进入多模型协同（Planner → 执行 → 交叉 Reviewer），结果与进度可在右侧统一会话记录和底部协同卡查看。" });
            this.emitActivity({
              kind: "auto_collab",
              requestId: d.requestId,
              prompt: clean,
              projectId: collabPid,
              taskLabel: `协同：${collabShortTitle(clean, 16)}`,
              ...(collabRunId ? { collabRunId } : {}),
            });
            this.patchChannel(ctx, {
              phase: "idle",
              decision: null,
              lastMessage: "已自动进入多模型协同（Planner 规划中，预算内自动执行与交叉审查，完成后自动合入主工作区）",
              lastTone: "info",
            });
            this.notifyChannel(ctx, "已自动进入多模型协同（预算内自动跑，不弹确认框）", "info");
            return;
          }
        }
      }
    }

    if (d.action === "create_new") {
      await this.execCreateNew(d, clean, ctx, modelIdOverride);
      return;
    }
    if (d.action === "fork") {
      await this.execFork(d, clean, ctx);
      return;
    }
    const tid = d.taskId;
    if (!tid) {
      this.reportRemote(ctx.remote, { status: "immediate", kind: "failed", message: "未能确定要交给哪条会话，请在消息里带上项目名或会话关键词后重发，或发「/new 需求」新建会话。" });
      this.patchChannel(ctx, { phase: "confirm", decision: { ...d, action: "clarify", autoExecute: false, blockReason: "target_missing" } });
      return;
    }
    await this.runOnTaskChain(tid, () => this.execTarget(tid, d, clean, ctx, modelIdOverride));
  }

  private async execCreateNew(
    d: RouteDecision,
    clean: string,
    ctx: RouteCtx,
    modelIdOverride?: string,
  ) {
    const startedAt = this.timing.now();
    const pid = d.projectId && this.deps.getProjects().some((p) => p.id === d.projectId) ? d.projectId : null;
    if (!pid) {
      this.reportRemote(ctx.remote, { status: "immediate", kind: "project_unresolved", message: "还没确定放到哪个项目执行，请在消息里带上项目名（例如「项目名 + 需求」）后重发。" });
      this.patchChannel(ctx, { phase: "confirm", decision: { ...d, action: "clarify", autoExecute: false, blockReason: "project_unresolved" } });
      return;
    }
    const modelId = modelIdOverride ?? resolveModelIdForDispatch(d, this.deps.getModelPolicy());
    let newTaskId: string | null = null;
    let errorMsg: string | undefined;
    try {
      newTaskId = await this.deps.createTask({
        projectId: pid,
        prompt: clean,
        name: d.taskName,
        modelId,
        modelTier: modelIdOverride ? undefined : isValidModelTier(d.modelTier) ? d.modelTier : undefined,
      });
    } catch (err) {
      errorMsg = String(err).slice(0, 200);
    }
    if (!newTaskId) {
      this.reportRemote(ctx.remote, { status: "immediate", kind: "failed", projectId: pid, message: "新建会话失败：目标目录可能还没通过 Claude Code 信任确认，请先在桌面打开该项目确认信任后重发。" });
      await this.safeRecord({ requestId: d.requestId, action: "create_new", result: "failed", targetProjectId: pid, durationMs: this.timing.now() - startedAt, error: errorMsg ?? "创建任务失败", channel: ctx.channel, origin: ctx.origin });
      this.patchChannel(ctx, { phase: "error", lastMessage: "新建会话失败，请检查项目目录或权限设置。", lastTone: "error" });
      this.notifyChannel(ctx, "新建会话失败，请检查项目目录或权限设置。", "error");
      return;
    }
    this.reportRemote(ctx.remote, { status: "sent", targetTaskId: newTaskId, projectId: pid, message: "已新建会话并开始处理" });
    this.emitActivity({ kind: "waiting_reply", requestId: d.requestId, prompt: clean, taskId: newTaskId, projectId: pid, taskLabel: d.taskName || (this.taskLabel(newTaskId) !== "目标会话" ? this.taskLabel(newTaskId) : undefined) });
    this.afterSuccess({ requestId: d.requestId, action: "create_new", result: "created", durationMs: this.timing.now() - startedAt, projectId: pid, taskId: newTaskId, ctx });
  }

  private async execFork(
    d: RouteDecision,
    clean: string,
    ctx: RouteCtx,
  ) {
    const tid = d.taskId;
    if (!tid || !this.deps.getTasks().some((t) => t.id === tid && !t.deleted)) {
      this.reportRemote(ctx.remote, { status: "immediate", kind: "failed", message: "目标会话不存在，无法分叉，请换一条会话或直接说需求新建。" });
      this.patchChannel(ctx, { phase: "confirm", decision: { ...d, action: "clarify", autoExecute: false, blockReason: "target_missing" } });
      return;
    }
    const name = d.taskName || `${clean.slice(0, 24)}（分叉）`;
    let forkedId: string | null;
    try {
      forkedId = await this.deps.forkTask(tid, name);
    } catch (err) {
      this.reportRemote(ctx.remote, { status: "immediate", kind: "failed", targetTaskId: tid, message: `分叉会话异常：${String(err)}`.slice(0, 180) });
      this.patchChannel(ctx, { phase: "error", lastMessage: String(err), lastTone: "error" });
      return;
    }
    if (!forkedId) {
      this.reportRemote(ctx.remote, { status: "immediate", kind: "failed", targetTaskId: tid, message: "分叉会话失败（worktree 或无会话 id 的任务不支持直接分叉），可直接重发需求走普通会话。" });
      this.patchChannel(ctx, { phase: "error", lastMessage: "分叉会话失败（worktree 或无会话 id 的任务不支持直接分叉）。", lastTone: "error" });
      return;
    }
    this.afterSuccess({ requestId: d.requestId, action: "fork", result: "created", projectId: d.projectId ?? "", taskId: forkedId, ctx });
    if (clean) {
      const pid = d.projectId ?? this.deps.getProjects()[0]?.id ?? "";
      const pos = this.enqueueItem({ requestId: d.requestId, prompt: clean, taskId: forkedId, projectId: pid, channel: ctx.channel, remote: ctx.remote });
      this.reportRemote(ctx.remote, { status: "queued", targetTaskId: forkedId, projectId: pid, queuePosition: pos, message: "已分叉新会话并排队等待就绪" });
      this.notifyChannel(ctx, "已分叉新会话，需求将在会话就绪后自动发送。", "info");
    }
  }

  private async execTarget(
    tid: string,
    d: RouteDecision,
    clean: string,
    ctx: RouteCtx,
    modelIdOverride?: string,
  ): Promise<void> {
    const startedAt = this.timing.now();
    const fresh = this.deps.getTasks().find((t) => t.id === tid);
    const kind = classifyTargetForContinue(fresh);

    // 用户显式指定模型时，不在运行中 PTY 硬切模型（也不往 input_required 会话强贴）：改用指定模型新建任务执行
    if (modelIdOverride && kind !== "resume" && kind !== "unavailable") {
      await this.execCreateNew({ ...d, action: "create_new", taskId: undefined }, clean, ctx, modelIdOverride);
      return;
    }

    if (kind === "resume") {
      if (!fresh) return;
      if (this.deps.handoffOversizedTask) {
        const ho = await this.deps.handoffOversizedTask(fresh, clean).catch(() => null);
        if (ho && ho.newTaskId && ho.newTaskId !== tid) {
          // 新轻量会话接管本轮需求：waiting_reply 与执行记录都写 newTaskId（若用户走「回复继续处理」预写了同 requestId 的 queued 卡，后端按 requestId 原地更新 task_id，回复绝不串卡）。
          this.reportRemote(ctx.remote, { status: "sent", targetTaskId: ho.newTaskId, projectId: fresh.projectId, message: "原会话记录较大，已自动总结交接并开启轻量新会话继续处理" });
          this.emitActivity({ kind: "waiting_reply", requestId: d.requestId, prompt: clean, taskId: ho.newTaskId, projectId: fresh.projectId, taskLabel: fresh.name || this.taskLabel(ho.newTaskId) });
          this.notifyChannel(ctx, "原会话记录较大，已自动总结交接到新会话继续处理（原会话完整保留）。", "info");
          this.afterSuccess({ requestId: d.requestId, action: "resume_inactive", result: "created", durationMs: this.timing.now() - startedAt, projectId: fresh.projectId, taskId: ho.newTaskId, ctx });
          return;
        }
      }
      const modelId = modelIdOverride ?? resolveModelIdForDispatch(d, this.deps.getModelPolicy());
      let ok: boolean;
      try {
        ok = await this.deps.resumeWithPrompt(fresh, clean, modelId, ctx.channel);
      } catch {
        ok = false;
      }
      if (!ok) {
        if (ctx.errorOut) ctx.errorOut.error = "未发送：唤醒该会话失败（窗口隐藏或终端未就绪），请打开该会话后重发。";
        this.reportRemote(ctx.remote, { status: "immediate", kind: "failed", targetTaskId: tid, projectId: fresh.projectId, message: "唤醒旧会话失败，请在桌面打开该会话手动点「恢复」后重试。" });
        await this.safeRecord({ requestId: d.requestId, action: "resume_inactive", result: "failed", targetTaskId: tid, targetProjectId: fresh.projectId, durationMs: this.timing.now() - startedAt, error: "恢复会话失败" , channel: ctx.channel, origin: ctx.origin });
        this.patchChannel(ctx, { phase: "error", lastMessage: "唤醒会话失败，请打开该会话后手动点「恢复」。", lastTone: "error" });
        this.notifyChannel(ctx, "唤醒会话失败，请手动恢复重试。", "error");
        return;
      }
      this.reportRemote(ctx.remote, { status: "sent", targetTaskId: tid, projectId: fresh.projectId, message: "已唤醒会话并开始处理" });
      this.emitActivity({ kind: "waiting_reply", requestId: d.requestId, prompt: clean, taskId: tid, projectId: fresh.projectId, taskLabel: fresh.name || this.taskLabel(tid) });
      this.afterSuccess({ requestId: d.requestId, action: "resume_inactive", result: "resumed_with_prompt", durationMs: this.timing.now() - startedAt, projectId: fresh.projectId, taskId: tid, ctx });
      return;
    }

    if (kind === "send") {
      const r = await this.deliverPasteNow(fresh!, clean, ctx.channel);
      if (r.result !== "sent") {
        if (ctx.errorOut) ctx.errorOut.error = "未发送：写入前该会话弹出权限/提问菜单，为避免误选未写入终端，请处理后再发。";
        this.reportRemote(ctx.remote, { status: "immediate", kind: "input_required", targetTaskId: tid, projectId: fresh!.projectId, message: `目标会话「${this.taskLabel(tid)}」正在等待权限确认或回答，为避免误选菜单本条暂未写入。` });
        await this.safeRecord({ requestId: d.requestId, action: "continue_active", result: r.result, targetTaskId: tid, targetProjectId: fresh!.projectId, durationMs: this.timing.now() - startedAt , channel: ctx.channel, origin: ctx.origin });
        this.patchChannel(ctx, {
          phase: "confirm",
          decision: { ...d, action: "continue_active", taskId: tid, autoExecute: false, blockReason: "target_input_required" },
          lastMessage: describeBlockReason("target_input_required"),
          lastTone: "warning",
        });
        this.notifyChannel(ctx, "目标会话正在等待权限确认，未自动提交。", "warning");
        return;
      }
      this.reportRemote(ctx.remote, { status: "sent", targetTaskId: tid, projectId: fresh!.projectId, message: "已发送到会话" });
      this.emitActivity({ kind: "delivered", requestId: d.requestId, prompt: clean, taskId: tid, projectId: fresh!.projectId, taskLabel: fresh!.name || this.taskLabel(tid) });
      this.afterSuccess({ requestId: d.requestId, action: "continue_active", result: "sent", durationMs: this.timing.now() - startedAt, projectId: fresh!.projectId, taskId: tid, ctx });
      return;
    }

    if (kind === "queue") {
      const pos = this.enqueueItem({ requestId: d.requestId, prompt: clean, taskId: tid, projectId: fresh!.projectId, channel: ctx.channel, remote: ctx.remote });
      await this.safeRecord({ requestId: d.requestId, action: "continue_active", result: "queued", targetTaskId: tid, targetProjectId: fresh!.projectId, queuePosition: pos, durationMs: this.timing.now() - startedAt , channel: ctx.channel, origin: ctx.origin });
      const title = this.taskLabel(tid);
      this.patchChannel(ctx, { phase: "done", lastMessage: `已加入排队（第 ${pos} 位），目标会话空闲后自动发送。`, lastTone: "info" });
      if (ctx.channel === "desktop") {
        this.showBanner({ kind: "goTo", requestId: d.requestId, projectId: fresh!.projectId, taskId: tid, title, note: `已排队（第 ${pos} 位）` }, 8000);
      }
      this.reportRemote(ctx.remote, { status: "queued", targetTaskId: tid, projectId: fresh!.projectId, queuePosition: pos, message: "已加入排队" });
      this.notifyChannel(ctx, `已加入排队（第 ${pos} 位），会话空闲后自动发送。`, "info");
      return;
    }

    if (kind === "input_required" || kind === "need_reconnect") {
      if (ctx.errorOut) {
        ctx.errorOut.error =
          kind === "input_required"
            ? "未发送：目标会话正在等你确认权限或回答问题，处理后再发即可。"
            : "未发送：目标会话终端断开但进程仍在运行，请先重连后再发。";
      }
      this.reportRemote(ctx.remote, {
        status: "immediate",
        kind: kind === "input_required" ? "input_required" : "need_reconnect",
        targetTaskId: tid,
        projectId: fresh?.projectId,
        message: kind === "input_required"
          ? `目标会话「${this.taskLabel(tid)}」正在等你确认权限或回答问题，未自动写入。`
          : `目标会话「${this.taskLabel(tid)}」终端断开但进程仍在运行，请先在桌面重连后再发。`,
      });
      const result = kind === "input_required" ? "blocked_input_required" : "need_reconnect";
      const block = kind === "input_required" ? "target_input_required" : "process_alive";
      await this.safeRecord({ requestId: d.requestId, action: "continue_active", result, targetTaskId: tid, targetProjectId: fresh?.projectId , channel: ctx.channel, origin: ctx.origin });
      this.patchChannel(ctx, {
        phase: "confirm",
        decision: { ...d, action: "continue_active", taskId: tid, autoExecute: false, blockReason: block },
        lastMessage: describeBlockReason(block),
        lastTone: "warning",
      });
      this.notifyChannel(ctx, describeBlockReason(block), "warning");
      return;
    }

    if (ctx.errorOut) ctx.errorOut.error = "未发送：目标会话不存在或已取消。";
    this.reportRemote(ctx.remote, { status: "immediate", kind: "failed", targetTaskId: tid, message: "目标会话不存在或已取消，未能发送，请换会话或重发需求。" });
    await this.safeRecord({ requestId: d.requestId, action: "continue_active", result: "failed", targetTaskId: tid, error: "目标会话不存在或已取消" , channel: ctx.channel, origin: ctx.origin });
    this.patchChannel(ctx, { phase: "confirm", decision: { ...d, action: "clarify", autoExecute: false, blockReason: "target_missing" }, lastMessage: "目标会话不存在或已取消。", lastTone: "warning" });
  }

  private async deliverPasteNow(task: Task, clean: string, channel = "desktop"): Promise<{ result: "sent" | "blocked_input_required" }> {
    const okPaste = await this.deps.sendInput(task.id, buildBracketedPaste(clean));
    if (!okPaste) return { result: "blocked_input_required" };
    await this.timing.sleep(PASTE_ENTER_DELAY_MS);
    const nowTask = this.deps.getTasks().find((t) => t.id === task.id);
    if (!nowTask || nowTask.status === "input_required") {
      // 粘贴与回车之间目标弹出权限确认：绝不代按回车！
      return { result: "blocked_input_required" };
    }
    await this.deps.sendInput(task.id, "\r");
    if (channel === "desktop" && task.status === "awaiting_review") this.deps.markTaskRead(task.id);
    return { result: "sent" };
  }

  private afterSuccess(opts: {
    requestId: string;
    action: RouteDecision["action"];
    result: string;
    durationMs?: number;
    projectId: string;
    taskId: string;
    ctx: RouteCtx;
  }) {
    const { ctx, projectId, taskId } = opts;
    const gate = ctx.quiet
      ? { jump: false, blockedReason: undefined }
      : ctx.userConfirmed
      ? { jump: ctx.channel === "desktop", blockedReason: ctx.channel === "desktop" ? undefined : "auto_jump_disabled" as const }
      : evaluateAutoJump({
          enabled: this.deps.isAutoJumpEnabled(),
          startUserEpoch: ctx.startEpoch,
          currentUserEpoch: this.deps.getUserNavEpoch(),
          windowVisible: this.deps.isWindowVisible(),
          channel: ctx.channel,
        });
    void this.safeRecord({
      requestId: opts.requestId,
      action: opts.action,
      result: opts.result,
      targetTaskId: taskId,
      targetProjectId: projectId,
      durationMs: opts.durationMs,
      navigated: gate.jump,
      ...(gate.jump || ctx.quiet ? {} : { blockedReason: gate.blockedReason ?? "auto_jump_disabled" }),
      channel: ctx.channel,
      origin: ctx.origin});
    if (ctx.quiet) {
      if (ctx.channel === "desktop") {
        this.patch({ phase: "idle", decision: null, lastMessage: `已交给「${this.taskLabel(taskId)}」继续处理`, lastTone: "info" });
      }
      return;
    }
    if (ctx.channel !== "desktop") {
      // 非桌面通道（如飞书）：不跳屏、不 restoreView、不弹 goTo banner、不改桌面弹窗状态
      return;
    }
    const title = this.taskLabel(taskId);
    if (gate.jump) {
      this.deps.navigateToTask(projectId, taskId);
      this.patchChannel(ctx, { phase: "done", lastMessage: `已跳转到「${title}」` });
      this.showBanner({ kind: "jumped", requestId: opts.requestId, projectId, taskId, title, prevView: ctx.prevView });
    } else {
      this.deps.restoreView(ctx.prevView);
      this.patchChannel(ctx, { phase: "done", lastMessage: `已派发到「${title}」（未自动跳转，点下方「前往」查看）` });
      this.showBanner({ kind: "goTo", requestId: opts.requestId, projectId, taskId, title }, 8000);
    }
  }

  private enqueueItem(input: { requestId: string; prompt: string; taskId: string; projectId: string; channel?: string; remote?: RemoteExecContext }): number {
    this.itemSeq += 1;
    const item: QueuedDispatchItem = {
      id: `q-${this.timing.now()}-${this.itemSeq}-${Math.random().toString(36).slice(2, 6)}`,
      requestId: input.requestId,
      prompt: input.prompt,
      taskId: input.taskId,
      projectId: input.projectId,
      queuedAt: this.timing.now(),
      label: this.taskLabel(input.taskId),
      channel: input.channel ?? "desktop",
      ...(input.remote ? { remote: input.remote } : {}),
    };
    this.patch({ queue: [...this.snap.queue, item] });
    this.emitActivity({ kind: "queued", requestId: input.requestId, prompt: input.prompt, taskId: input.taskId, projectId: input.projectId, taskLabel: item.label });
    return this.snap.queue.filter((q) => q.taskId === input.taskId).length;
  }

  onTasksChanged(tasks: Task[]) {
    if (this.disposed) return;
    const now = this.timing.now();

    // 「排队消息必须送达」：目标会话结束/取消/失败/被删或无会话可唤醒时绝不丢弃，统一走自动兜底：
    // 原会话仍有 session 的交给 startResumeDrainOne 唤醒续发；无可唤醒会话的在原项目自动新建会话并发送，
    // 同目标其余排队项顺延到新会话继续按序排空（createTask 失败则保留队列并定时重试）。
    const rescueTaskIds = new Set<string>();
    for (const item of this.snap.queue) {
      const t = tasks.find((x) => x.id === item.taskId);
      const hasSession = Boolean(t && !t.deleted && (t.claudeSessionId || t.claudeSessionPath));
      const ended = Boolean(t && !t.deleted && (
        t.status === "done" ||
        t.status === "cancelled" ||
        t.status === "failed" ||
        (t.status === "interrupted" && !t.processAlive)
      ));
      if (!t || t.deleted) {
        rescueTaskIds.add(item.taskId);
      } else if (ended && !hasSession) {
        rescueTaskIds.add(item.taskId);
      }
    }
    for (const tid of rescueTaskIds) this.rescueQueuedItemsForTarget(tid);

    const taskIds = [...new Set(this.snap.queue.map((q) => q.taskId))];
    for (const tid of taskIds) {
      if (this.rescuingTargets.has(tid)) continue;
      const t = tasks.find((x) => x.id === tid);
      if (!t || t.deleted) continue;
      if (t.status === "input_required") {
        if (
          this.snap.queueNote !== "目标会话正在等待权限/提问确认，排队已暂停，处理后会继续。" &&
          this.snap.queueNote !== "原会话已结束，正在自动新建会话重试发送排队消息…"
        ) {
          this.patch({ queueNote: "目标会话正在等待权限/提问确认，排队已暂停，处理后会继续。" });
        }
        continue;
      }
      if (t.status === "interrupted" && t.processAlive) continue;
      const latchAt = this.latches.get(tid);
      if (latchAt !== undefined) {
        const sawBusy = t.status === "running" || t.status === "pending";
        if (sawBusy || now - latchAt > DRAIN_LATCH_TIMEOUT_MS) {
          this.releaseLatch(tid);
        } else {
          continue;
        }
      }
      if (this.draining.has(tid)) continue;
      // 已有 session 的终态任务（done 自动休眠 / cancelled / failed / 已退出的 interrupted）：自动唤醒续发队首消息
      if (
        (t.status === "done" || t.status === "cancelled" || t.status === "failed" || (t.status === "interrupted" && !t.processAlive)) &&
        (t.claudeSessionId || t.claudeSessionPath)
      ) {
        this.startResumeDrainOne(tid);
        continue;
      }
      if (t.status !== "idle" && t.status !== "awaiting_review") continue;
      this.startDrainOne(tid);
    }
    if (this.snap.queue.length === 0 && this.snap.queueNote) {
      this.patch({ queueNote: null });
    }
  }

  private scheduleQueueRescueRetry(oldTaskId: string) {
    if (this.disposed) return;
    if (this.rescueRetryTimers.has(oldTaskId)) return;
    const timer = this.timing.schedule(() => {
      this.rescueRetryTimers.delete(oldTaskId);
      if (!this.disposed) this.rescueQueuedItemsForTarget(oldTaskId);
    }, QUEUE_RESCUE_RETRY_MS);
    this.rescueRetryTimers.set(oldTaskId, timer);
  }

  private rescueQueuedItemsForTarget(oldTaskId: string) {
    if (this.disposed || this.rescuingTargets.has(oldTaskId)) return;
    const first = this.snap.queue.find((q) => q.taskId === oldTaskId);
    if (!first) return;
    this.rescuingTargets.add(oldTaskId);
    void (async () => {
      const ok = await this.deliverQueuedItemViaNewTask(first, oldTaskId);
      if (!ok) {
        this.patch({ queueNote: "原会话已结束，正在自动新建会话重试发送排队消息…" });
        this.scheduleQueueRescueRetry(oldTaskId);
      }
    })().finally(() => {
      this.rescuingTargets.delete(oldTaskId);
    });
  }

  /** 目标会话不可用时的兜底：在原项目自动新建会话并把这条排队消息作为初始需求送达（同目标其余排队项顺延到新会话）。 */
  private async deliverQueuedItemViaNewTask(item: QueuedDispatchItem, oldTaskId: string): Promise<boolean> {
    const projects = this.deps.getProjects();
    const oldTask = this.deps.getTasks().find((t) => t.id === oldTaskId);
    const projectId = [item.projectId, oldTask?.projectId, projects[0]?.id].find(
      (pid): pid is string => Boolean(pid && projects.some((p) => p.id === pid)),
    );
    if (!projectId) return false;
    let newTaskId: string | null = null;
    try {
      newTaskId = await this.deps.createTask({ projectId, prompt: item.prompt });
    } catch {
      newTaskId = null;
    }
    if (!newTaskId) return false;
    const newLabel = this.taskLabel(newTaskId);
    const nextQueue = this.snap.queue
      .filter((q) => q.id !== item.id)
      .map((q) => (q.taskId === oldTaskId ? { ...q, taskId: newTaskId!, label: newLabel } : q));
    this.patch({ queue: nextQueue, queueNote: null });
    this.emitActivity({
      kind: "waiting_reply",
      requestId: item.requestId,
      prompt: item.prompt,
      taskId: newTaskId,
      projectId,
      taskLabel: newLabel,
    });
    void this.safeRecord({
      requestId: item.requestId,
      action: "create_new",
      result: "created",
      targetTaskId: newTaskId,
      targetProjectId: projectId,
      channel: item.channel ?? "desktop",
      origin: "queue_drain",
    });
    this.reportRemote(item.remote, {
      status: "sent",
      targetTaskId: newTaskId,
      projectId,
      message: "原会话已结束，已自动新建会话并发送这条排队消息",
    });
    if ((item.channel ?? "desktop") === "desktop") {
      this.deps.notify(`原会话已结束，已自动新建会话继续发送：「${item.label}」`, "info");
    }
    return true;
  }

  private releaseLatch(tid: string) {
    this.latches.delete(tid);
    const timer = this.latchTimers.get(tid);
    if (timer !== undefined) {
      this.timing.cancelScheduled(timer);
      this.latchTimers.delete(tid);
    }
  }

  private startResumeDrainOne(tid: string) {
    this.draining.add(tid);
    void (async () => {
      try {
        await this.runOnTaskChain(tid, async () => {
          const current = this.deps.getTasks().find((t) => t.id === tid);
          if (!current || current.deleted) return;
          if (!(current.claudeSessionId || current.claudeSessionPath)) return;
          const item = this.snap.queue.find((q) => q.taskId === tid);
          if (!item) return;
          this.patch({ queue: this.snap.queue.filter((q) => q.id !== item.id) });
          const startedAt = this.timing.now();
          const ok = await this.deps.resumeWithPrompt(current, item.prompt, undefined, item.channel ?? "desktop").then(Boolean, () => false);
          if (ok) {
            this.emitActivity({ kind: "waiting_reply", requestId: item.requestId, prompt: item.prompt, taskId: tid, projectId: item.projectId, taskLabel: item.label });
            this.reportRemote(item.remote, { status: "sent", targetTaskId: tid, projectId: item.projectId, message: "已唤醒休眠会话并继续处理" });
            this.latches.set(tid, this.timing.now());
            const timer = this.timing.schedule(() => {
              this.latchTimers.delete(tid);
              this.latches.delete(tid);
              this.onTasksChanged(this.deps.getTasks());
            }, DRAIN_LATCH_TIMEOUT_MS);
            this.latchTimers.set(tid, timer);
            await this.safeRecord({
              requestId: item.requestId,
              action: "resume_inactive",
              result: "resumed_with_prompt",
              targetTaskId: tid,
              targetProjectId: item.projectId,
              durationMs: this.timing.now() - startedAt,
              channel: item.channel ?? "desktop",
              origin: "queue_drain",
            });
            if ((item.channel ?? "desktop") === "desktop") {
              this.deps.notify(`会话已自动休眠退出，已唤醒并继续处理排队消息：「${item.label}」`, "success");
            }
            return;
          }
          // 唤醒失败也绝不丢这条已确认要送达的排队消息：自动新建会话兜底
          const rescued = await this.deliverQueuedItemViaNewTask(item, tid);
          if (!rescued) {
            this.patch({
              queue: [item, ...this.snap.queue],
              queueNote: "原会话唤醒失败，正在自动新建会话重试发送排队消息…",
            });
            this.scheduleQueueRescueRetry(tid);
          }
        });
      } finally {
        this.draining.delete(tid);
      }
    })();
  }

  private startDrainOne(tid: string) {
    this.draining.add(tid);
    void (async () => {
      try {
        await this.runOnTaskChain(tid, async () => {
          const current = this.deps.getTasks().find((t) => t.id === tid);
          if (!current || classifyTargetForContinue(current) !== "send") return;
          const itemIdx = this.snap.queue.findIndex((q) => q.taskId === tid);
          if (itemIdx < 0) return;
          const item = this.snap.queue[itemIdx];
          this.patch({ queue: this.snap.queue.filter((q) => q.id !== item.id) });
          const startedAt = this.timing.now();
          const r = await this.deliverPasteNow(current, item.prompt, item.channel ?? "desktop");

          const armDrainLatch = () => {
            this.latches.set(tid, this.timing.now());
            const prevTimer = this.latchTimers.get(tid);
            if (prevTimer !== undefined) this.timing.cancelScheduled(prevTimer);
            const timer = this.timing.schedule(() => {
              this.latchTimers.delete(tid);
              this.latches.delete(tid);
              this.onTasksChanged(this.deps.getTasks());
            }, DRAIN_LATCH_TIMEOUT_MS);
            this.latchTimers.set(tid, timer);
          };

          if (r.result === "sent") {
            this.emitActivity({ kind: "delivered", requestId: item.requestId, prompt: item.prompt, taskId: tid, projectId: item.projectId, taskLabel: item.label });
            this.reportRemote(item.remote, { status: "sent", targetTaskId: tid, projectId: item.projectId, message: "排队消息已发送到会话" });
            armDrainLatch();
            await this.safeRecord({ requestId: item.requestId, action: "continue_active", result: "sent", targetTaskId: tid, targetProjectId: item.projectId, durationMs: this.timing.now() - startedAt, channel: item.channel ?? "desktop", origin: "queue_drain" });
            // 排队排空不自动跳屏（避免几分钟后用户看别的东西时被拽走），只温和提示。
            if ((item.channel ?? "desktop") === "desktop") this.deps.notify(`排队消息已发送到「${item.label}」`, "success");
            return;
          }

          // 未真正提交到终端（竞态弹出 input_required 未按回车 / 终端拒写）：绝不发 delivered 假置 waiting_reply。
          // 原位放回队列有限重试（若用户在粘贴期间已手动取消该条，则尊重取消不再放回）。
          const attempts = (item.attempts ?? 0) + 1;
          if (attempts < QUEUE_DRAIN_MAX_ATTEMPTS) {
            const stillCancelled = this.snap.queue.some((q) => q.id === item.id || q.requestId === item.requestId);
            if (stillCancelled) return;
            const requeued = [...this.snap.queue];
            requeued.splice(Math.min(itemIdx, requeued.length), 0, { ...item, attempts });
            this.patch({
              queue: requeued,
              queueNote: "目标会话正等待权限/提问确认或终端未就绪，排队已暂停，处理后会自动继续。",
            });
            armDrainLatch();
            return;
          }

          // 达到重试上限：明确关单写明原因并告警，绝不静默丢弃或永久转圈
          this.emitActivity({
            kind: "close_reply_record",
            requestId: item.requestId,
            prompt: item.prompt,
            taskId: tid,
            projectId: item.projectId,
            taskLabel: item.label,
            replyText: "未自动送达：多次尝试仍被权限/提问确认或终端状态拦截，已停止自动重试。请处理确认后点下方「回复继续处理」重发。",
          });
          this.reportRemote(item.remote, { status: "immediate", kind: "input_required", targetTaskId: tid, projectId: item.projectId, message: `排队消息「${item.label}」因目标会话权限/提问确认未解除或终端未写入未能送达，已停止自动重试；请先处理确认后重发。` });
          await this.safeRecord({ requestId: item.requestId, action: "continue_active", result: "failed", targetTaskId: tid, targetProjectId: item.projectId, durationMs: this.timing.now() - startedAt, error: "排队写入未送达（目标权限确认未解除或终端拒写）", channel: item.channel ?? "desktop", origin: "queue_drain" });
          if ((item.channel ?? "desktop") === "desktop") this.deps.notify(`排队消息未能自动提交到「${item.label}」，请处理权限/提问确认后重发`, "warning");
        });
      } finally {
        this.draining.delete(tid);
      }
    })();
  }
}
