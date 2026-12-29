import type {
  CollabActiveStage,
  CollabAssignmentRecord,
  CollabPlan,
  CollabReview,
  CollabReviewFinding,
  CollabRunLimits,
  CollabRunRecord,
  CollabWorkerAssignment,
  Project,
  Task,
} from "../types";

/** 解析文本中 `@项目名` 指定的项目（大小写不敏感全名匹配），找不到返回 null。 */
export function matchProjectMention(text: string, projects: Project[]): Project | null {
  for (const m of text.matchAll(/@([^\s@#]+)/g)) {
    const name = m[1]?.toLowerCase();
    if (!name) continue;
    const hit = projects.find((p) => p.name.toLowerCase() === name);
    if (hit) return hit;
  }
  return null;
}

export function sanitizeRunLimitsJs(input: Partial<CollabRunLimits>): CollabRunLimits {
  const raw = typeof input.maxSubtasks === "number" && Number.isFinite(input.maxSubtasks) ? Math.round(input.maxSubtasks) : 4;
  return { maxSubtasks: Math.min(4, Math.max(1, raw)) };
}

export interface TurnEvalState {
  sawRunning: boolean;
  nonRunningSinceMs: number | null;
}

export interface TurnEvalResult extends TurnEvalState {
  finished: boolean;
  failed: boolean;
  reason?: string;
}

/**
 * 纯函数：评估单个 Executor/Worker 当前轮是否已跑完。
 * - 先观察到 running/pending（或距阶段开始超过 45s 宽限，兼容极快完成轮）后，连续非运行 ≥4s 才判完成；
 * - 刚启动 PTY 时 `run_task` 会先广播一次初始 `idle`，因此未到宽限/未见过 running 绝不误判完成；
 * - failed / 外部取消直接判失败。
 */
export function evaluateExecutorTurn(
  status: string | undefined,
  prev: TurnEvalState,
  stageStartedAt: number,
  nowMs: number,
  opts?: { idleSettleMs?: number; spawnGraceMs?: number },
): TurnEvalResult {
  const idleSettleMs = opts?.idleSettleMs ?? 4_000;
  const spawnGraceMs = opts?.spawnGraceMs ?? 45_000;

  if (status === "running" || status === "pending") {
    return { sawRunning: true, nonRunningSinceMs: null, finished: false, failed: false };
  }
  if (status === "failed") {
    return { sawRunning: prev.sawRunning, nonRunningSinceMs: null, finished: false, failed: true, reason: "执行器任务失败（failed）" };
  }
  if (status === "interrupted") {
    return { sawRunning: prev.sawRunning, nonRunningSinceMs: null, finished: false, failed: true, reason: "执行器进程中断（interrupted）" };
  }
  if (status === "idle" || status === "awaiting_review" || status === "done") {
    const pastGrace = nowMs - stageStartedAt >= spawnGraceMs;
    if (!prev.sawRunning && !pastGrace) {
      return { sawRunning: false, nonRunningSinceMs: null, finished: false, failed: false };
    }
    const since = prev.nonRunningSinceMs ?? nowMs;
    if (nowMs - since >= idleSettleMs) {
      return { sawRunning: prev.sawRunning, nonRunningSinceMs: since, finished: true, failed: false };
    }
    return { sawRunning: prev.sawRunning, nonRunningSinceMs: since, finished: false, failed: false };
  }
  // input_required（权限审批等）：任务还在等用户输入，继续等待不判完成
  return { sawRunning: prev.sawRunning, nonRunningSinceMs: null, finished: false, failed: false };
}

/** Reviewer 有效性硬复核（前端二次核对，与后端 `compute_effective_pass` 一致）。 */
export function computeEffectivePassJs(review: Pick<CollabReview, "verdict" | "findings">): boolean {
  return review.verdict === "pass" && review.findings.every((f) => f.severity === "low");
}

/** 审查档位硬复核：默认 pragmatic（0 条 high 阻断即过，medium/low 不卡交付）；strict 为旧严格规则。 */
export function computeEffectivePassForMode(
  review: Pick<CollabReview, "verdict" | "findings">,
  mode?: string | null,
): boolean {
  if ((mode ?? "pragmatic") === "strict") return computeEffectivePassJs(review);
  return review.findings.every((f) => f.severity !== "high");
}

/** 上下文防爆后缀：让所有协同子 Agent 养成「重定向日志只 tail、精简测试输出」的习惯，避免单会话膨胀到几十万 token。 */
export const OUTPUT_HYGIENE_SUFFIX =
  `\n\n【上下文与输出卫生（务必遵守）】运行测试/脚本请优先用精简输出参数（如 pytest -q --tb=short）或把完整输出重定向到日志文件后只读取末尾关键结果（每次 ≤60 行）；` +
  `不要把几百上千行日志、大 CSV 或多文件全量 diff 原文直接刷进会话；读文件按精确路径与小范围片段读取，减少无关上下文堆积。`;

/** 轻量执行/微调指令判定：命中「跑一遍看效果」类实跑演示或纯标题/叫法/文案微调时，本轮跑完不强制全套 Reviewer 大审查与自动合并。 */
export function shouldSkipReviewForInstruction(instruction: string): boolean {
  const t = (instruction || "").replace(/\s+/g, " ").trim();
  if (!t) return false;
  if (/重构|重新设计|从零|架构改造|重写模块/.test(t)) return false;
  if (/跑一遍|跑一下|跑一次|实跑|试跑|运行一遍|运行一次|执行一遍|走一遍|看一下效果|看看效果|演示一下|重新跑一遍|再跑一遍|重新生成一次/.test(t)) {
    return true;
  }
  if (t.length <= 60) {
    if (/^(名字|标题|名称)(叫做|叫|改成|改为)/.test(t)) return true;
    if (/(栏目名|署名|标题|名字|配色|颜色|字体|字号|措辞).{0,12}(改成|改为|换成|统一叫)/.test(t)) return true;
  }
  return false;
}

export function buildExecutorPrompt(objective: string, plan: CollabPlan): string {
  const criteria = plan.acceptanceCriteria.map((c, i) => `${i + 1}. ${c}`).join("\n");
  const steps = plan.steps
    .map((s, i) => `${i + 1}. ${s.title}${s.detail ? `：${s.detail}` : ""}${s.filesHint ? `（参考：${s.filesHint}）` : ""}`)
    .join("\n");
  return (
    `请按以下经过 Planner 规划的方案实施并验证。\n\n【原始需求】\n${objective}\n\n【目标】${plan.goal}\n\n` +
    `【实施步骤】\n${steps || "按验收标准直接实现"}\n\n【验收标准】\n${criteria}\n\n` +
    `要求：直接修改代码并运行相关测试验证；改动保留在工作区供独立 Reviewer 审查，**不要执行 git commit 或 git push**；完成后简要列出修改文件与测试命令及结果。`
  );
}

export function buildWorkerPrompt(
  sub: { title: string; prompt: string; filesHint?: string },
  objective: string,
): string {
  return (
    `你是并行 Worker 之一，当前位于独立 git worktree（你的任务工作目录）。\n【总体背景】\n${objective}\n\n` +
    `【分配给你的子任务：${sub.title}】\n${sub.prompt}\n${sub.filesHint ? `参考范围：${sub.filesHint}\n` : ""}\n` +
    `要求：只完成本子任务范围并运行相关验证；可在当前 worktree 分支本地 git commit 以便独立 Reviewer 审查（不要 push、不要合并其他分支）；主工作区合并由系统自动处理，是否提交主分支由用户决定。` +
    OUTPUT_HYGIENE_SUFFIX
  );
}

export function buildFixPrompt(objective: string, review: CollabReview): string {
  const list = review.findings
    .map((f, i) => `${i + 1}. [${f.severity.toUpperCase()}] ${f.file ? `${f.file} — ` : ""}${f.issue}${f.suggestion ? `（建议：${f.suggestion}）` : ""}`)
    .join("\n");
  return (
    `独立 Reviewer 审查了你上一轮的代码改动，发现以下需要修改的问题（审查结论：${review.summary || review.verdict}）。\n\n` +
    `【原始需求】\n${objective}\n\n【Reviewer findings】\n${list || review.summary}\n\n` +
    `请逐条核实并修复真实存在的问题（若某条误报请在最终说明理由），完成后重新运行相关测试；改动保留在工作区，**不要执行 git commit / git push**。` +
    OUTPUT_HYGIENE_SUFFIX
  );
}

export function collabStageLabel(run: Pick<CollabRunRecord, "stage" | "fixRoundsCompleted" | "parallelWorkers">): string {
  switch (run.stage) {
    case "planning":
      return "Planner 制定计划中";
    case "executing":
      return run.fixRoundsCompleted > 0
        ? `Executor 第 ${run.fixRoundsCompleted} 轮修复中`
        : run.parallelWorkers
          ? "并行 Worker 执行中"
          : "Executor 执行中";
    case "fixing":
      return "准备下发 Reviewer 修复意见";
    case "reviewing":
      return "Reviewer 独立审查中";
    case "paused":
      return "已暂停（等待你决策）";
    case "awaiting_instruction":
      return "待你指示（已完成本轮轻任务）";
    case "done":
      return "协同已完成";
    case "cancelled":
      return "协同已取消";
    case "failed":
      return "协同失败";
    default:
      return run.stage;
  }
}

export function isCollabActiveStage(stage: string): stage is CollabActiveStage {
  return stage === "planning" || stage === "executing" || stage === "fixing" || stage === "reviewing";
}

export function isUserManualPause(reason: string | null | undefined): boolean {
  return (reason ?? "").includes("用户手动暂停");
}

/** 子 Agent 进入 input_required（提问/确认菜单）后先给 60 秒缓冲（防抖动/远程秒回），持续未处理才升级找人。 */
export const INPUT_REQUIRED_GRACE_MS = 60_000;

/** 「子 Agent 在等提问」暂停的内部原因（不含「需要确认：」前缀，由 pauseForHumanConfirm 统一加前缀）。 */
export function buildQuestionWaitReason(names: readonly string[]): string {
  const list = names.filter(Boolean).map((n) => n.slice(0, 16)).join("、") || "子 Agent";
  return `子 Agent 在等你回答提问（${list}）：点上方带「待输入」的芯片去窗口回答它的提问，你答完后协同会自动接着跑，不需要点任何继续按钮。`;
}

export type CollabSessionControlIntent = "pause" | "finish_now" | "request_cancel" | "confirm_cancel";

/**
 * 纯函数：识别「直接在协同总入口里用说话操控整个协同」的明确短指令（全句锚定，绝不误吞「把视频那块先停停」这种单任务纠偏）。
 * 返回 null 表示普通对话，走原总控意图裁决流程。
 */
export function parseCollabSessionControlIntent(text: string): CollabSessionControlIntent | null {
  const s = (text ?? "").trim();
  if (!s || s.length > 30) return null;
  if (/^(?:确认取消|确认取消协同|确定取消|确定取消协同)[。!！\s]*$/.test(s)) return "confirm_cancel";
  if (/^(?:取消协同|取消这次协同|取消本次协同|取消整个协同|终止协同|终止这次协同|终止整个协同)[。!！\s]*$/.test(s)) {
    return "request_cancel";
  }
  if (/^(?:结束编排|结束协同|结束本次协同|结束这次协同|就到这里结束|到这里结束|到这里收尾|现在收尾吧|保留现场结束编排)[。!！\s]*$/.test(s)) {
    return "finish_now";
  }
  if (/^(?:暂停协同|暂停自动编排|暂停编排|暂停编排接管|暂停一下编排|暂停一下协同|暂停|暂停吧)[。!！\s]*$/.test(s)) {
    return "pause";
  }
  return null;
}

/** 判断一条 paused 的 pauseReason 是否属于「回答完提问即可自动继续」的类型。 */
export function isQuestionWaitPauseReason(reason: string | null | undefined): boolean {
  return (reason ?? "").startsWith("需要确认：子 Agent 在等你回答提问");
}

const SHORT_TITLE_FILLER_PREFIXES = [
  "之前应该是做了",
  "之前应该是",
  "请帮我",
  "帮我",
  "请你",
  "我想要",
  "我想让",
  "我想",
  "我要",
  "就是",
  "你看一下",
  "你看下",
  "麻烦你",
  "我有个需求",
  "我的需求是",
  "我的需求",
  "我有一个",
  "我有个",
];

/**
 * 协同需求的简短可区分标题：剥掉「我有个需求/就是/帮我/之前应该是做了」等口语前缀，取首个分句（过长按 maxLen 截断）。
 * 用于左侧协同主项、分组头、切换下拉与统一会话协同记录标题，避免两条需求长开头相似或口语前缀占满前 20 字看不出差别。
 */
export function collabShortTitle(objective: string, maxLen = 18): string {
  let s = (objective ?? "").replace(/\s+/g, " ").trim();
  for (let pass = 0; pass < 8; pass++) {
    const hit = SHORT_TITLE_FILLER_PREFIXES.find((p) => s.startsWith(p));
    if (!hit) break;
    s = s.slice(hit.length).replace(/^[，,：:、\s]+/, "");
  }
  s = s.replace(/[，,。；;\s]+$/, "");
  if (!s) return "协同任务";
  const segment = s.split(/[\s，,。；;：:]/).filter(Boolean)[0] ?? "";
  if (segment.length >= 4 && segment.length <= maxLen) return segment;
  if (segment.length > maxLen) return `${segment.slice(0, maxLen)}…`;
  return s.length > maxLen ? `${s.slice(0, maxLen)}…` : s;
}

/**
 * 把统一会话里的协同记录绑定回具体的 CollabRunRecord：
 * 优先显式 collabRunId；历史 auto_collab 记录没存 runId/taskId，按同项目 startedAt 与记录 createdAt 最近匹配（60s 内，
 * 实测两条历史记录只差 11ms / 12ms，而不同协同相差数小时，绝不会串到另一条协同）。
 */
export function matchCollabRunForUnifiedRecord(
  rec: { status: string; projectId?: string | null; createdAt: number; collabRunId?: string | null },
  runs: readonly CollabRunRecord[],
): CollabRunRecord | null {
  if (rec.collabRunId) {
    const hit = runs.find((r) => r.runId === rec.collabRunId);
    if (hit) return hit;
  }
  if (rec.status !== "collab") return null;
  const pool = runs.filter((r) => !rec.projectId || r.projectId === rec.projectId);
  if (pool.length === 0) return null;
  let best: CollabRunRecord | null = null;
  let bestDelta = Number.POSITIVE_INFINITY;
  for (const r of pool) {
    const d = Math.abs((r.startedAt || 0) - rec.createdAt);
    if (d < bestDelta) {
      bestDelta = d;
      best = r;
    }
  }
  return bestDelta <= 60_000 ? best : null;
}

/** 区分「真预算耗尽暂停」与「Planner/Reviewer 超时、手动暂停、无进展保护等非预算暂停」（共用 paused stage）。 */
export function isPauseReason(reason: string | null | undefined): boolean {
  const r = (reason ?? "").trim();
  if (!r) return false;
  return r.includes("Token 预算已耗尽") || r.includes("估算成本预算已达上限") || r.includes("时间预算已耗尽"); // 末项仅兼容旧历史文案
}

/** 用户在暂停/完成后追加的要求：包装为发给执行器的新一轮 prompt（不改原始 objective、不污染历史需求）。 */
export function buildUserFollowUpPrompt(objective: string, instruction: string): string {
  const ins = instruction.trim();
  return (
    `【用户追加要求（请优先响应本次新指示）】\n${ins}\n\n` +
    `（背景：这是协同目标「${objective.trim().slice(0, 300)}」的后续调整。请在当前已有工作区与已完成成果基础上继续修改，保留无冲突部分；` +
    `完成后运行相关测试/自测验证，改动保留在工作区供查看，**不要执行 git commit 或 git push**，最后用简洁中文说明本次改了什么与验证结果。）`
  );
}

/** 重启/中断自动恢复时的幂等续跑指令：做完了就汇报结果，没做完接着干，不重复做功。 */
export function buildAutoContinuePrompt(objective: string): string {
  return (
    `【协同自动续跑 · 无需等待确认】\n` +
    `此前自动编排因应用重启或连接中断暂停，现已自动恢复你的执行角色。请检查当前工作区进度：\n` +
    `- 如果当前阶段分配给你的工作已经完成，请直接运行必要的验证/测试并简要汇报结果与产物位置；\n` +
    `- 如果还没有完成，请接着未完成的进度继续实现并完成自测验证（背景目标：${objective.trim().slice(0, 200)}）。\n` +
    `所有改动保留在工作区，不要执行 git commit 或 git push。` +
    OUTPUT_HYGIENE_SUFFIX
  );
}

/** 协同总控下发的单条干预指令包装：明确这是总入口用户的新要求，保留原有隔离/不 commit 约束。 */
export function buildSteerPromptForWorker(objective: string, instruction: string): string {
  const ins = instruction.trim();
  return (
    `【协同总入口 · 用户调整指令（请优先响应）】\n${ins}\n\n` +
    `（背景：你正在参与协同目标「${objective.trim().slice(0, 260)}」。以上是用户在协同总入口给你的最新要求，请在当前工作区已有进展基础上按此调整：` +
    `若要求你暂停/待命某个方向，请只做最小必要收尾后停下等待后续通知，不要自行扩大范围；若要求继续或修改实现，完成后运行相关自测/测试验证。` +
    `所有改动保留在当前工作区，不要执行 git commit 或 git push；最后用简洁中文说明你做了什么、当前状态如何。）` +
    OUTPUT_HYGIENE_SUFFIX
  );
}

/** 纯函数：前端侧二次净化总控返回的动作（与后端白名单规则一致，防御模型幻觉 id 或跨 run 串台）。 */
export function sanitizeSteerActionsJs(
  actions: ReadonlyArray<{ targetTaskId: string; instruction: string; urgency: string }> | undefined,
  allowedTaskIds: readonly string[],
): Array<{ targetTaskId: string; instruction: string; urgency: "checkpoint" | "now" }> {
  const allowed = allowedTaskIds.filter((s) => typeof s === "string" && s.trim().length > 0);
  const out: Array<{ targetTaskId: string; instruction: string; urgency: "checkpoint" | "now" }> = [];
  for (const a of actions ?? []) {
    if (!a) continue;
    const rawId = String(a.targetTaskId ?? "").trim();
    const ins = String(a.instruction ?? "").trim();
    if (!rawId || !ins) continue;
    const urg: "checkpoint" | "now" = String(a.urgency).trim().toLowerCase() === "now" ? "now" : "checkpoint";
    const targets = rawId === "all" || rawId === "*" ? allowed : allowed.includes(rawId) ? [rawId] : [];
    for (const tid of targets) {
      const found = out.find((x) => x.targetTaskId === tid);
      if (found) {
        if (!found.instruction.includes(ins)) found.instruction = `${found.instruction}\n${ins}`.slice(0, 4000);
        if (urg === "now") found.urgency = "now";
      } else {
        out.push({ targetTaskId: tid, instruction: ins.slice(0, 4000), urgency: urg });
      }
    }
  }
  return out.slice(0, 8);
}

/** 协同终态（done / failed）超过 24h 且 worker worktree 已弃用后，worker 视为已脱离协同历史成员归属。 */
export const COLLAB_WORKER_DETACH_AFTER_MS = 24 * 60 * 60 * 1000;

/**
 * 纯函数：该任务是否属于「终态超 24h 且 worktree 已弃用」的已脱离 worker。
 * - 只针对 worker：协同主执行器（`executorTaskId`）保留归属入口，不篡改 `run.workerTaskIds` 历史台账；
 * - 脱离后：左侧任务列表不再把它收进协同子 Agent 分组、任务标签不再挂协同 worker、`migrateCollabTaskOwnership` 不再强补并清理残留标签。
 */
export function isDetachedCollabWorker(
  run: Pick<CollabRunRecord, "runId" | "stage" | "updatedAt" | "executorTaskId">,
  task: Pick<Task, "id" | "worktreeDiscarded">,
  nowMs: number = Date.now(),
): boolean {
  if (task.id === run.executorTaskId) return false;
  if (task.worktreeDiscarded !== true) return false;
  if (run.stage !== "done" && run.stage !== "failed") return false;
  const updated = run.updatedAt || 0;
  return updated > 0 && nowMs - updated > COLLAB_WORKER_DETACH_AFTER_MS;
}

/**
 * 幂等同步协同任务标签归属：
 * - 对未取消且成员未脱离的协同 run，按 `executorTaskId`/`workerTaskIds` 补齐 `collabRunId`/`collabRole`；
 * - 对「终态超 24h 且 worktreeDiscarded」的已脱离 worker（见 `isDetachedCollabWorker`），清理其挂在该 run 下的残留
 *   `collabRunId`/`collabRole` 且绝不再补回，让复用会话回到普通任务列表按自身状态展示。
 * - 不碰 `deleted === true` 的软删除任务；已是最新值的任务不新建对象（引用不变便于 React memo）。
 */
export function migrateCollabTaskOwnership(
  tasks: readonly Task[],
  runs: readonly CollabRunRecord[],
  nowMs: number = Date.now(),
): { nextTasks: Task[]; changedIds: string[] } {
  const taskById = new Map(tasks.map((t) => [t.id, t] as const));
  const runById = new Map(runs.map((r) => [r.runId, r] as const));
  const byTask = new Map<string, { runId: string; role: "executor" | "worker" }>();
  for (const r of runs) {
    if (r.stage === "cancelled") continue;
    const workerIds = (r.workerTaskIds ?? []).filter(Boolean);
    const execId = r.executorTaskId;
    const allIds = Array.from(new Set([...(execId ? [execId] : []), ...workerIds]));
    for (const id of allIds) {
      const t = taskById.get(id);
      if (t && isDetachedCollabWorker(r, t, nowMs)) continue;
      byTask.set(id, { runId: r.runId, role: id === execId ? "executor" : "worker" });
    }
  }
  if (byTask.size === 0 && !tasks.some((t) => t.collabRunId)) return { nextTasks: [...tasks], changedIds: [] };
  const changedIds: string[] = [];
  const nextTasks = tasks.map((t) => {
    if (t.deleted) return t;
    const target = byTask.get(t.id);
    if (target) {
      if (t.collabRunId === target.runId && t.collabRole === target.role) return t;
      changedIds.push(t.id);
      return { ...t, collabRunId: target.runId, collabRole: target.role };
    }
    // 无补齐目标但当前标签指向某个终态超 24h 且已弃用的协同 → 清理残留归属标签
    if (t.collabRunId) {
      const curRun = runById.get(t.collabRunId);
      if (curRun && isDetachedCollabWorker(curRun, t, nowMs)) {
        changedIds.push(t.id);
        return { ...t, collabRunId: undefined, collabRole: undefined };
      }
    }
    return t;
  });
  return { nextTasks, changedIds };
}

const MERGE_SUMMARY_MARKER = "主工作区成果核对（";

/**
 * 纯函数：把自动合并结果摘要幂等写入协同 `statusNote`（重复触发不会叠出一串「主工作区成果核对…」），
 * 并保留后续追加的「；已清理 N 个…」清理后缀。
 */
export function upsertCollabMergeStatusNote(statusNote: string, mergeSummary: string): string {
  const cleanSummary = mergeSummary.trim();
  if (!cleanSummary) return statusNote;
  const base = statusNote ?? "";
  const idx = base.indexOf(MERGE_SUMMARY_MARKER);
  if (idx === -1) {
    return base.trim() ? `${base.replace(/。+\s*$/, "")}。${cleanSummary}` : cleanSummary;
  }
  const before = base.slice(0, idx).replace(/[。；\s]+$/, "");
  const after = base.slice(idx);
  const cleanIdx = after.indexOf("；已清理");
  const tail = cleanIdx !== -1 ? after.slice(cleanIdx) : "";
  return before ? `${before}。${cleanSummary}${tail}` : `${cleanSummary}${tail}`;
}

/** 右侧统一会话输入框里的显式协同前缀：「给协同说…」「对协同说…」「给总控说…」（注意不抢 `/collab`，桌面 `/collab` 保留给「新建协同」）。 */
export function parseUnifiedCollabExplicitPrefix(text: string): string | null {
  const raw = text ?? "";
  // 不带「说」字时必须紧跟冒号，避免误吞「给协同项目加一个按钮」这类正常需求
  const m = raw.match(/^\s*(?:给协同说|对协同说|给总控说)\s*[:：]?\s*([\s\S]+)$/) ?? raw.match(/^\s*(?:给协同|给总控)\s*[:：]\s*([\s\S]+)$/);
  if (!m) return null;
  const ins = m[1].trim();
  return ins || null;
}

/** 显式「给协同说」未点名具体哪条协同时的目标 run：当前展开的协同卡优先，其次最近活跃未取消的协同。 */
export function pickCollabTargetForExplicitSteer(
  runsForProject: readonly CollabRunRecord[],
  expandedRunId?: string | null,
): CollabRunRecord | null {
  if (expandedRunId) {
    const hit = runsForProject.find((r) => r.runId === expandedRunId && r.stage !== "cancelled");
    if (hit) return hit;
  }
  return pickCollabRunForRemoteSteer(runsForProject);
}

/** 远程（微信/飞书）「给协同说…」要对话的协同 run：优先最近活跃的（活跃/暂停/失败），没有活跃则取最近一条未取消记录（done 也可继续指挥）。 */
export function pickCollabRunForRemoteSteer(runs: readonly CollabRunRecord[]): CollabRunRecord | null {
  const candidates = runs.filter((r) => r.stage !== "cancelled");
  if (candidates.length === 0) return null;
  const activeLike = candidates.filter((r) => isCollabActiveStage(r.stage) || r.stage === "paused" || r.stage === "failed" || r.stage === "awaiting_instruction");
  const pool = activeLike.length > 0 ? activeLike : candidates;
  return [...pool].sort((a, b) => b.updatedAt - a.updatedAt)[0];
}

/** 某项目内嵌进度区默认展示的协同 run：本项目未取消的 run 中优先挑活跃推进/暂停/失败最新一条，其次最新一条。 */
export function pickCollabRunForProject(runs: readonly CollabRunRecord[], projectId: string): CollabRunRecord | null {
  const own = runs
    .filter((r) => r.projectId === projectId && r.stage !== "cancelled")
    .sort((a, b) => b.updatedAt - a.updatedAt);
  if (own.length === 0) return null;
  const activeLike = own.find((r) => isCollabActiveStage(r.stage) || r.stage === "paused" || r.stage === "failed" || r.stage === "awaiting_instruction");
  return activeLike ?? own[0] ?? null;
}

/** 某项目可切换的全部未取消协同 run（按最近更新倒序，供总入口卡片下拉切换）。 */
export function listCollabRunsForProject(runs: readonly CollabRunRecord[], projectId: string): CollabRunRecord[] {
  return runs.filter((r) => r.projectId === projectId && r.stage !== "cancelled").sort((a, b) => b.updatedAt - a.updatedAt);
}


/** 防卡死看门狗阈值：连续 15 分钟无「会话 JSONL 字节/mtime、token、任务状态/updatedAt」任一实质变化才暂停（总时长不限）。 */
export const STALL_NO_PROGRESS_MS = 15 * 60 * 1000;

export interface ProgressSnapshot {
  bytesSum: number;
  mtimeSum: number;
  totalTokens: number;
  stateKey: string;
}

/** 纯函数：判断本轮实质进展快照是否发生变化（首次快照也视为一次基线变化）。不用 PTY spinner 字节，防 API 挂死假活跃。 */
export function isProgressChanged(prev: ProgressSnapshot | null, next: ProgressSnapshot): boolean {
  if (!prev) return true;
  return (
    prev.bytesSum !== next.bytesSum ||
    prev.mtimeSum !== next.mtimeSum ||
    prev.totalTokens !== next.totalTokens ||
    prev.stateKey !== next.stateKey
  );
}

/** 纯函数：执行中实时可见心跳文案（让用户看到本轮已跑多久、距上次实质变化多久，证明界面与模型都在推进）。 */
export function formatLiveTurnStatusNote(turnElapsedMs: number, sinceProgressMs: number): string {
  const fmt = (ms: number) => {
    const totalS = Math.max(0, Math.floor(ms / 1000));
    const m = Math.floor(totalS / 60);
    const s = totalS % 60;
    return m > 0 ? `${m} 分 ${s} 秒` : `${s} 秒`;
  };
  return `执行中（总时长不限）· 本轮已运行 ${fmt(turnElapsedMs)} · 最近实质变化于 ${fmt(sinceProgressMs)}前`;
}

/** 页面重载/应用重启恢复时：把处于自动编排阶段的记录转为暂停待确认，绝不盲目重复拉起 PTY。 */
export function recoverInterruptedRun(run: CollabRunRecord, nowMs: number): CollabRunRecord {
  if (!isCollabActiveStage(run.stage)) return run;
  return {
    ...run,
    stage: "paused",
    pausedFromStage: run.stage,
    pauseReason: "自动断点恢复中（无需确认）",
    statusNote: "正在自动从断点恢复协同（不需要手动点「继续」）",
    updatedAt: nowMs,
  };
}

/** 页面启动时哪些 run 需要自动断点恢复（活跃阶段或已被暂停、但非用户手动暂停）。 */
export function collectAutoResumeRunIds(records: ReadonlyArray<Pick<CollabRunRecord, "runId" | "stage" | "pauseReason">>): string[] {
  const ids: string[] = [];
  for (const r of records) {
    if (r.stage === "cancelled" || r.stage === "done") continue;
    if (r.stage === "paused" && isUserManualPause(r.pauseReason)) continue;
    if (isCollabActiveStage(r.stage) || r.stage === "paused") ids.push(r.runId);
  }
  return ids;
}

/**
 * 人工点「确认后继续尝试」从 review 暂停恢复时，是否应直接进入 fixing 派发修复而不是重审同一份代码：
 * 当上一次 pause 发生在 reviewing（如防打转拦停或人工暂停），且最新一条 review 未通过、有 high/medium 意见，
 * 且本轮 reviewing 开始后（stageStartedAt 之后）尚未向任何 worker 下发过成功 fix 记录 → 直接修这一轮，别再空审。
 */
export function shouldResumeReviewIntoFixing(run: CollabRunRecord): boolean {
  if (run.pausedFromStage !== "reviewing") return false;
  if (!run.reviews || run.reviews.length === 0) return false;
  const last = run.reviews[run.reviews.length - 1];
  if (!last || last.effectivePass) return false;
  const actionable = last.findings.filter((f) => f.severity === "high" || f.severity === "medium");
  if (actionable.length === 0) return false;
  let lastFixAt = 0;
  for (const wa of run.workerAssignments ?? []) {
    for (const h of wa.history ?? []) {
      if (h.kind === "fix" && h.ok && h.createdAt > lastFixAt) lastFixAt = h.createdAt;
    }
  }
  return lastFixAt === 0 || lastFixAt < run.stageStartedAt;
}

/** 给定断点 stage 与当前 run 上下文，计算恢复后下一步进入的合法阶段。 */
export function resolveResumeStage(run: CollabRunRecord): CollabActiveStage {
  const ps = run.pausedFromStage;
  if (ps === "planning" && !run.plan) return "planning";
  if (ps === "fixing") {
    return run.reviews.length > 0 ? "fixing" : "reviewing";
  }
  if (ps === "reviewing") {
    return run.executorTaskId || run.workerTaskIds.length > 0 ? "reviewing" : run.plan ? "executing" : "planning";
  }
  // executing 或无断点：已有执行器任务则回到 executing 继续观察，否则从头规划/执行
  if (run.executorTaskId || run.workerTaskIds.length > 0) return "executing";
  return run.plan ? "executing" : "planning";
}

export function resolveParallelAllowedJs(difficulty: number | null | undefined, requested: boolean): boolean {
  return requested && (difficulty == null || difficulty >= 3);
}

export function makeInitialRunRecord(
  input: {
    runId: string;
    projectId: string;
    objective: string;
    originalPrompt: string;
    difficulty?: number | null;
    limits: CollabRunLimits;
    parallelWorkers: boolean;
    verifyCommand?: string | null;
    allowVerify: boolean;
    modelId?: string | null;
    permissionMode: string;
  },
  nowMs: number,
): CollabRunRecord {
  const limits = sanitizeRunLimitsJs(input.limits);
  return {
    runId: input.runId,
    projectId: input.projectId,
    objective: input.objective,
    originalPrompt: input.originalPrompt,
    difficulty: input.difficulty ?? null,
    stage: "planning",
    statusNote: "Planner 准备中",
    limits,
    parallelWorkers: resolveParallelAllowedJs(input.difficulty, input.parallelWorkers),
    verifyCommand: input.verifyCommand ?? null,
    allowVerify: Boolean(input.allowVerify && input.verifyCommand && input.verifyCommand.trim().length > 0),
    permissionMode: input.permissionMode || "full_access",
    modelId: input.modelId ?? null,
    plan: null,
    executorTaskId: null,
    workerTaskIds: [],
    fixRoundsCompleted: 0,
    reviews: [],
    startedAt: nowMs,
    updatedAt: nowMs,
    stageStartedAt: nowMs,
    executorStartedAt: nowMs,
    pauseReason: null,
    pausedFromStage: null,
    error: null,
    usedTotalTokens: 0,
    steerEpoch: 0,
    steerMessages: [],
    pendingSteers: [],
    spinGuardGraceRemaining: 0,
    reviewMode: "pragmatic",
    deferredReviewNotes: [],
    skipReviewOnce: false,
  };
}

/** 纯函数：构造后端 `collab_run_reviewer` 所需的 camelCase input 载荷（严格五要素边界）。 */
export function buildReviewerInvokeInput(
  run: CollabRunRecord,
  project: Project,
  primaryTask: Task | undefined,
  workerTasks: Task[],
): Record<string, unknown> {
  const plan = run.plan ?? null;
  const isParallel = run.parallelWorkers && workerTasks.length > 0;
  const worktreeRoots: string[] = [];
  const pushWt = (w?: string | null) => {
    if (w && !worktreeRoots.includes(w)) worktreeRoots.push(w);
  };
  if (isParallel) {
    workerTasks.forEach((t) => pushWt(t.worktreePath));
  } else if (primaryTask) {
    pushWt(primaryTask.worktreePath);
  }

  const useInteg = Boolean(run.integrationWorktreePath) && isParallel;
  // sessionCwd 只用于校验 sessionPath 归属（必须仍是 primaryTask 自己的 cwd，否则后端归属校验会拒绝读取测试事实）
  const sessionCwd = primaryTask ? primaryTask.worktreePath ?? project.path : project.path;
  const projectRoot = useInteg ? run.integrationWorktreePath! : isParallel ? project.path : primaryTask?.worktreePath ?? project.path;
  const verifyCwd = useInteg ? run.integrationWorktreePath! : isParallel ? project.path : primaryTask?.worktreePath ?? project.path;
  const userRecentSteer = (run.steerMessages ?? [])
    .filter((m) => m.role === "user")
    .slice(-5)
    .map((m) => `• ${m.text.replace(/\s+/g, " ").slice(0, 300)}`)
    .join("\n")
    .slice(0, 1500);

  return {
    objective: run.objective,
    acceptanceCriteria: plan?.acceptanceCriteria ?? [],
    planTitles: plan ? plan.steps.map((s) => s.title) : [],
    projectRoot: useInteg ? run.integrationWorktreePath! : projectRoot,
    worktreeRoots: useInteg ? [] : worktreeRoots,
    sessionPath: primaryTask?.claudeSessionPath ?? null,
    sessionCwd,
    verifyCommand: run.allowVerify ? run.verifyCommand ?? null : null,
    allowVerify: Boolean(run.allowVerify && run.verifyCommand),
    verifyCwd,
    baseRef: useInteg ? run.integrationBaseRef ?? null : primaryTask?.baseBranch ?? null,
    round: run.reviews.length + 1,
    reviewMode: run.reviewMode ?? "pragmatic",
    deferredNotes: run.deferredReviewNotes ?? [],
    userRecentSteer,
    integrationRoot: useInteg,
  };
}

/** 纯函数：Reviewer 完成后的阶段去向——预算与修复轮次均不设停机上限，未通过一律继续自动迭代修复直到 effectivePass（原地打转由 Runner 防卡壳检测升级给人）。 */
export function decideAfterReview(
  run: Pick<CollabRunRecord, "reviews" | "fixRoundsCompleted"> & { limits: CollabRunLimits },
  review: CollabReview,
): { stage: "done" | "fixing"; note: string } {
  const effectivePass = review.effectivePass;
  if (effectivePass) {
    const crossNote =
      review.crossModelApplied === false
        ? "（提示：Reviewer 与 Executor 当前使用了同一模型）"
        : review.crossModelApplied === true
          ? "（交叉模型独立审查）"
          : "";
    return { stage: "done", note: `Reviewer 审查通过${crossNote}（第 ${run.reviews.length} 次审查）` };
  }
  const mediumHigh = review.findings.filter((f) => f.severity === "high" || f.severity === "medium").length;
  return {
    stage: "fixing",
    note: `Reviewer 提出 ${mediumHigh} 条需处理意见（共 ${review.findings.length} 条 findings），自动继续第 ${run.fixRoundsCompleted + 1} 轮迭代修复（验收通过前不停止）`,
  };
}

/** 纯函数：findings 稳定指纹（用于检测连续多轮自动修复后问题完全原地未变的「卡壳打转」情况）。 */
export function reviewFindingsFingerprint(review: Pick<CollabReview, "findings">): string {
  return review.findings
    .map((f) => `${f.severity}|${f.file ?? ""}|${(f.issue ?? "").replace(/\s+/g, "").slice(0, 60)}`)
    .sort()
    .join(";");
}


// ── 子 Agent 分工档案与派工台账（2026-12-26 拍板：持续派工先看分工与历史记录） ──

export const WORKER_ASSIGNMENT_HISTORY_LIMIT = 20;
export const WORKER_ASSIGNMENT_INSTRUCTION_MAX = 1200;

/**
 * 对账/回填 run.workerAssignments：
 * - 保留已有档案的 history 履历，补齐当前协同成员里还没有档案的 worker；
 * - worker 优先按 prompt 中嵌入的子任务标题匹配 plan.suggestedSubtasks（兼容旧 run 升级补档案）；
 * - 移除已不属于当前 run 成员的过期档案；返回顺序与当前 worker 顺序一致。
 */
export function reconcileWorkerAssignments(run: CollabRunRecord, tasks: readonly Task[]): CollabWorkerAssignment[] {
  const subs = run.plan?.suggestedSubtasks ?? [];
  const orderedIds: string[] = [];
  const roleOf = new Map<string, "executor" | "worker">();
  if (run.parallelWorkers) {
    for (const id of run.workerTaskIds) {
      if (id && !orderedIds.includes(id)) {
        orderedIds.push(id);
        roleOf.set(id, "worker");
      }
    }
  }
  if (run.executorTaskId && !orderedIds.includes(run.executorTaskId)) {
    orderedIds.push(run.executorTaskId);
    roleOf.set(run.executorTaskId, "executor");
  } else if (!run.parallelWorkers && run.executorTaskId) {
    roleOf.set(run.executorTaskId, "executor");
  }

  const prevById = new Map((run.workerAssignments ?? []).map((a) => [a.taskId, a]));
  const out: CollabWorkerAssignment[] = [];

  orderedIds.forEach((taskId, idx) => {
    const role = roleOf.get(taskId) ?? "worker";
    const t = tasks.find((x) => x.id === taskId);
    const prev = prevById.get(taskId);
    const isParallelWorker = role === "worker";

    let sub: { title: string; prompt: string; filesHint: string } | undefined;
    if (isParallelWorker && subs.length > 0) {
      sub = subs.find((s) => Boolean(s.title) && Boolean(t?.prompt.includes(s.title)));
      if (!sub && prev?.subtaskIndex !== undefined && subs[prev.subtaskIndex]) sub = subs[prev.subtaskIndex];
      if (!sub && subs[idx]) sub = subs[idx];
    }

    const title =
      (isParallelWorker && sub?.title) ||
      prev?.title ||
      (t?.name && !/^claude-\d+$/i.test(t.name) ? t.name : "") ||
      t?.prompt.slice(0, 20) ||
      `子 Agent ${idx + 1}`;
    const scopePrompt = isParallelWorker
      ? sub?.prompt || prev?.scopePrompt || t?.prompt || run.objective
      : prev?.scopePrompt ||
        (run.plan
          ? `目标：${run.plan.goal}\n实施步骤：${run.plan.steps.map((s) => s.title).join("；")}`
          : t?.prompt || run.objective);
    const filesHint = (isParallelWorker ? sub?.filesHint : undefined) || prev?.filesHint || undefined;
    const subtaskIndex = isParallelWorker
      ? (sub ? subs.indexOf(sub) : prev?.subtaskIndex)
      : prev?.subtaskIndex;

    out.push({
      taskId,
      role,
      ...(subtaskIndex !== undefined && subtaskIndex >= 0 ? { subtaskIndex } : {}),
      title,
      scopePrompt,
      ...(filesHint ? { filesHint } : {}),
      history: (prev?.history ?? []).slice(-WORKER_ASSIGNMENT_HISTORY_LIMIT),
    });
  });
  return out;
}

/** 往指定子 Agent 的履历追加记录（按 taskId 定位，保留最近 20 条，单条 instruction 截断上限） */
export function appendWorkerAssignmentHistory(
  assignments: readonly CollabWorkerAssignment[] | undefined,
  entries: ReadonlyArray<{
    taskId: string;
    kind: CollabAssignmentRecord["kind"];
    instruction: string;
    ok: boolean;
    statusNote?: string;
  }>,
  nowMs: number,
): CollabWorkerAssignment[] {
  const next = (assignments ?? []).map((a) => ({ ...a, history: [...a.history] }));
  entries.forEach((e, idx) => {
    const target = next.find((a) => a.taskId === e.taskId);
    if (!target) return;
    const instruction = e.instruction.trim().slice(0, WORKER_ASSIGNMENT_INSTRUCTION_MAX);
    target.history.push({
      id: `wa_${nowMs}_${idx}_${Math.random().toString(36).slice(2, 6)}`,
      kind: e.kind,
      instruction,
      createdAt: nowMs,
      ok: e.ok,
      ...(e.statusNote ? { statusNote: e.statusNote } : {}),
    });
    if (target.history.length > WORKER_ASSIGNMENT_HISTORY_LIMIT) {
      target.history = target.history.slice(-WORKER_ASSIGNMENT_HISTORY_LIMIT);
    }
  });
  return next;
}

export function assignmentKindLabel(kind: CollabAssignmentRecord["kind"]): string {
  switch (kind) {
    case "initial":
      return "初始派工";
    case "steer":
      return "总控纠偏";
    case "fix":
      return "审查修复";
    case "followup":
      return "用户追加";
    case "auto_continue":
      return "自动续跑";
    default:
      return "派工";
  }
}

/** 给总控派工模型看的「近期已派指令」摘要（最近 max 条，旧→新，带未送达标记） */
export function summarizeWorkerRecentInstructions(a: CollabWorkerAssignment | undefined, max = 5): string[] {
  if (!a || a.history.length === 0) return [];
  return a.history.slice(-max).map((h) => {
    const compact = h.instruction.replace(/\s+/g, " ").trim().slice(0, 140);
    const failTag = h.ok ? "" : "（未送达）";
    return `${assignmentKindLabel(h.kind)}${failTag}：${compact}`;
  });
}

const SCOPE_KW_STOP = new Set([
  "src", "test", "tests", "file", "files", "code", "page", "index", "app", "impl", "lib", "mod", "main",
  "utils", "components", "component", "tsx", "ts", "js", "jsx", "py", "rs", "md", "json", "css", "html",
]);

function extractScopeKeywords(text: string): Set<string> {
  const out = new Set<string>();
  for (const w of text.toLowerCase().match(/[a-z][a-z0-9_-]{2,}/g) ?? []) {
    if (!SCOPE_KW_STOP.has(w)) out.add(w);
  }
  for (const run of text.match(/[一-龥]{2,}/g) ?? []) {
    if (run.length === 2) {
      out.add(run);
    } else {
      const step = run.length > 14 ? 2 : 1;
      for (let i = 0; i + 2 <= run.length && out.size < 90; i += step) out.add(run.slice(i, i + 2));
    }
  }
  return out;
}

/**
 * 并行多 Worker 审查修复的确定性归属分配（按任务台账中的 filesHint / scopePrompt / worktree 路径 / 标题关键词打分）：
 * - 每个 finding 只分配给得分最高且达到阈值（≥8）的一个 worker，避免多人改同一处互相冲突；
 * - 匹配不到明确归属（分数 <8）的跨模块问题回落给主执行器（parallel 时的第一个 worker）兜底处理；
 * - 返回只包含「至少分到 1 条 finding」的 worker 列表（0 条问题的 worker 不唤起、也不加入本轮等待名单）；
 *   findings 为空时回落给主执行器一组。
 */
export function assignFixFindingsToWorkers(
  run: CollabRunRecord,
  tasks: readonly Task[],
  findings: readonly CollabReviewFinding[],
): Array<{ taskId: string; findings: CollabReviewFinding[] }> {
  const workerIds = run.parallelWorkers && run.workerTaskIds.length > 0
    ? run.workerTaskIds.filter(Boolean)
    : run.executorTaskId
      ? [run.executorTaskId]
      : [];
  if (workerIds.length === 0) return [];
  const primaryId = run.executorTaskId && workerIds.includes(run.executorTaskId) ? run.executorTaskId : workerIds[0];

  if (!run.parallelWorkers || workerIds.length === 1) {
    return [{ taskId: primaryId, findings: [...findings] }];
  }
  if (findings.length === 0) return [{ taskId: primaryId, findings: [] }];

  const profiles = reconcileWorkerAssignments(run, tasks);
  const byId = new Map(profiles.map((a) => [a.taskId, a]));
  const infos = workerIds.map((id) => {
    const a = byId.get(id);
    const t = tasks.find((x) => x.id === id);
    const title = a?.title || t?.name || id;
    const scope = a?.scopePrompt || t?.prompt || "";
    return {
      id,
      wt: (t?.worktreePath ?? "").toLowerCase().replace(/\\/g, "/").replace(/\/+$/, ""),
      fh: (a?.filesHint ?? "").toLowerCase().replace(/\\/g, "/"),
      scopeLower: scope.toLowerCase(),
      kws: extractScopeKeywords(`${title} ${scope}`),
    };
  });

  const buckets = new Map<string, CollabReviewFinding[]>(workerIds.map((id) => [id, []]));
  for (const f of findings) {
    const text = `${f.issue ?? ""} ${f.suggestion ?? ""}`.toLowerCase();
    const fp = (f.file ?? "").trim().toLowerCase().replace(/\\/g, "/");
    const base = fp ? (fp.split("/").pop() ?? fp) : "";
    const dirSegs = fp ? fp.split("/").slice(0, -1).filter((s) => s.length >= 3 && !SCOPE_KW_STOP.has(s)) : [];

    let bestId = primaryId;
    let bestScore = 0;
    for (const info of infos) {
      let score = 0;
      if (fp) {
        if (info.wt && fp.startsWith(`${info.wt}/`)) score += 2000;
        if (info.fh) {
          if (fp.length >= 4 && info.fh.includes(fp)) score += 300;
          else if (base.length >= 4 && info.fh.includes(base)) score += 160;
          if (dirSegs.length > 0) {
            const fhTokens = new Set(info.fh.split(/[^a-z0-9_-]+/));
            let segHits = 0;
            for (const seg of dirSegs) {
              if (segHits < 2 && fhTokens.has(seg)) {
                score += 35;
                segHits += 1;
              }
            }
          }
        }
        if (base.length >= 5 && info.scopeLower.includes(base)) score += 80;
      }
      let kwHits = 0;
      for (const kw of info.kws) {
        if (kwHits >= 30) break;
        if (text.includes(kw)) {
          score += kw.length >= 4 ? 6 : 4;
          kwHits += 1;
        }
      }
      if (score > bestScore) {
        bestScore = score;
        bestId = info.id;
      }
    }
    const chosen = bestScore >= 8 ? bestId : primaryId;
    buckets.get(chosen)!.push(f);
  }

  const groups = workerIds
    .map((id) => ({ taskId: id, findings: buckets.get(id) ?? [] }))
    .filter((g) => g.findings.length > 0);
  return groups.length > 0 ? groups : [{ taskId: primaryId, findings: [] }];
}

/** 并行 Worker 专属修复提示词：明确只负责分给自己的 findings，其他问题由其他子 Agent 并行处理 */
export function buildParallelWorkerFixPrompt(
  objective: string,
  workerTitle: string,
  assigned: readonly CollabReviewFinding[],
  totalFindings: number,
  round: number,
  siblingWorktrees?: ReadonlyArray<{ title: string; worktreePath?: string }>,
): string {
  const list = assigned
    .map(
      (f, i) =>
        `${i + 1}. [${f.severity.toUpperCase()}] ${f.file ? `${f.file} — ` : ""}${f.issue}${f.suggestion ? `（建议：${f.suggestion}）` : ""}`,
    )
    .join("\n");
  return (
    `【协同并行修复 · 第 ${round} 轮分给你的任务】\n` +
    `独立 Reviewer 本轮共提出 ${totalFindings} 条审查问题，总控已按模块分工把其中 ${assigned.length} 条分给你这个子 Agent，其余问题已交给其他对应子 Agent 同步处理。\n` +
    `你只负责修复下面分配给你的问题，**不要扩大范围去改其他子 Agent 负责的文件**，避免相互覆盖。\n\n` +
    `【你的固定分工】${workerTitle}\n\n` +
    `【总体需求背景】${objective.trim().slice(0, 400)}\n\n` +
    `【分配给你的 Reviewer findings】\n${list || "按审查结论核实并完善你的分工部分"}\n\n` +
    `请逐条核实并修复真实存在的问题（若某条误报请在最终说明理由），完成后运行与你改动相关的测试验证；改动保留在当前 worktree，不要执行 git push。\n` +
    `【项目规则优先级】若某条 Reviewer 意见与项目 CLAUDE.md 中用户已明确拍板的规则冲突（例如项目规则已明确指定截图来源），**以用户项目规则为准**、不要违背用户规则去迎合 Reviewer，并在最终说明中写明该条按项目既有规则保留的理由。` +
    (siblingWorktrees && siblingWorktrees.length > 0
      ? `\n【其他并行模块的 worktree（只读参考接口，勿直接改对方文件）】所有并行 worktree 在审查通过后合并回同一项目目录的对应相对路径下：\n${siblingWorktrees
          .map((w) => `- ${w.title}：${w.worktreePath ?? "（路径未记录）"}`)
          .join("\n")}\n若分配给你的问题包含统一主编排入口/跨模块整合（如新建 run_daily.py），请在你**自己的 worktree 对应相对路径**下新建该入口并引用合并后的同级模块相对路径；需要核对兄弟模块接口签名时可只读参考上面列出的路径。`
      : "") +
    OUTPUT_HYGIENE_SUFFIX
  );
}

const SPIN_GENERIC_ID_TOKENS = new Set([
  "default", "should", "would", "could", "there", "their", "where", "which", "result", "return", "returned",
  "string", "errors", "pytest", "python", "script", "scripts", "module", "review", "issues", "current",
  "expect", "expected", "assert", "config", "configs", "verify", "failed", "passing", "timeout",
]);

const FINDING_FILE_RE = /[A-Za-z0-9_-]+\.(?:py|ts|tsx|js|jsx|rs|md|toml|ya?ml|go|sh|java)\b/g;
const FINDING_ID_RE = /[a-z][a-z0-9_]{4,}/g;

/**
 * 语义簇防打转检测（2026-12-26 实证旧指纹按前 60 字比对被「换措辞/换文件名顺序」绕过导致连审 20 轮不停）：
 * - 只统计 high / medium（low 不阻断 effectivePass）；
 * - 每个 finding 提取「文件名 basename」+「snake_case 参数/函数标识符（如 auto_click_publish、ths_mac）」作为稳定锚点；
 * - 取最近 2 轮历史审查 + 本次共 3 轮，求三轮共同出现的关键锚点交集；若三轮高/中问题数均未减少，且每轮至少一半高/中问题
 *   都命中这些共同锚点（且至少 1 个参数/函数标识符或 ≥2 个具体文件名），判为原地打转 → 触发暂停与主动推送请人给方向。
 */
export function detectPersistentReviewSpin(
  prevReviews: readonly CollabReview[],
  current: CollabReview,
): { spinning: boolean; recurringLabels: string[]; counts: number[] } {
  const rounds = [...prevReviews.slice(-2), current];
  const empty = { spinning: false, recurringLabels: [], counts: [] as number[] };
  if (rounds.length < 3 || rounds.some((r) => r.effectivePass)) return empty;

  const analyze = (r: CollabReview) => {
    const hm = r.findings.filter((f) => {
      const s = String(f.severity ?? "").toLowerCase();
      return s === "high" || s === "medium";
    });
    const perFindingKeys: Set<string>[] = [];
    const labels = new Map<string, string>();
    for (const f of hm) {
      const keys = new Set<string>();
      const fileSrc = `${f.file ?? ""} ${f.issue ?? ""}`;
      const files = Array.from(new Set(fileSrc.match(FINDING_FILE_RE) ?? [])).slice(0, 6);
      for (const fn of files) {
        const key = `f:${fn.toLowerCase()}`;
        keys.add(key);
        if (!labels.has(key)) labels.set(key, fn);
      }
      const ids = Array.from(
        new Set(
          (`${f.issue ?? ""} ${f.suggestion ?? ""}`.toLowerCase().match(FINDING_ID_RE) ?? []).filter(
            (w) => (w.includes("_") || w.length >= 9) && !SPIN_GENERIC_ID_TOKENS.has(w),
          ),
        ),
      ).slice(0, 6);
      for (const id of ids) {
        const key = `id:${id}`;
        keys.add(key);
        if (!labels.has(key)) labels.set(key, id);
      }
      perFindingKeys.push(keys);
    }
    const unionKeys = new Set<string>();
    for (const ks of perFindingKeys) for (const k of ks) unionKeys.add(k);
    return { count: hm.length, perFindingKeys, unionKeys, labels };
  };

  const [a, b, c] = rounds.map(analyze);
  const counts = [a.count, b.count, c.count];
  if (c.count === 0) return { spinning: false, recurringLabels: [], counts };
  // 计数不降判据用「本轮未降到前两轮最小值以下」：兼容「10→12→11」这种围绕同一核心问题的平台期震荡，
  // 同时真正收敛（16→12→9，本轮降到前两轮最小值以下）绝不触发
  const notImproved = c.count >= Math.min(a.count, b.count);
  if (!notImproved) return { spinning: false, recurringLabels: [], counts };

  const commonKeys = [...a.unionKeys].filter((k) => b.unionKeys.has(k) && c.unionKeys.has(k));
  const commonIdCount = commonKeys.filter((k) => k.startsWith("id:")).length;
  const commonFileCount = commonKeys.filter((k) => k.startsWith("f:")).length;
  const strongAnchor = commonIdCount >= 1 || commonFileCount >= 2;
  if (!strongAnchor) return { spinning: false, recurringLabels: [], counts };

  const commonSet = new Set(commonKeys);
  const coveredRatio = (st: ReturnType<typeof analyze>) => {
    if (st.count === 0) return 0;
    const covered = st.perFindingKeys.filter((ks) => [...ks].some((k) => commonSet.has(k))).length;
    return covered / st.count;
  };
  const majorityRecurring = [a, b, c].every((st) => coveredRatio(st) >= 0.5);
  if (!majorityRecurring) return { spinning: false, recurringLabels: [], counts };

  // 展示标签优先放代码标识符（如 auto_click_publish），再放文件名，用户一眼看懂卡在哪
  const sortedCommon = [...commonKeys].sort((x, y) => (x.startsWith("id:") ? 0 : 1) - (y.startsWith("id:") ? 0 : 1));
  const recurringLabels = Array.from(new Set(sortedCommon.map((k) => c.labels.get(k) ?? b.labels.get(k) ?? a.labels.get(k) ?? k)));
  return { spinning: true, recurringLabels: recurringLabels.slice(0, 8), counts };
}

/** 自愈/轻推/中断续跑提示词：保留原通用续跑指令，并附上该子 Agent 自己的职责分工与最近调整（不只给主目标前 200 字） */
export function buildAutoContinuePromptForWorker(
  objective: string,
  assignment: CollabWorkerAssignment | undefined,
  taskPrompt?: string,
): string {
  const base = buildAutoContinuePrompt(objective);
  const roleTitle = assignment?.title?.trim() || "";
  const rawScope = (assignment?.scopePrompt || taskPrompt || "").trim().slice(0, 600);
  const recentSteers = (assignment?.history ?? [])
    .filter((h) => h.kind === "steer" || h.kind === "fix" || h.kind === "followup")
    .slice(-2)
    .map((h) => `• ${h.instruction.replace(/\s+/g, " ").slice(0, 120)}`)
    .join("\n");
  let extra = `\n\n【你的专属分工档案（按你的职责接着做，不要去做别人的模块）】`;
  if (roleTitle) extra += `\n分工名称：${roleTitle}`;
  if (rawScope) extra += `\n职责范围：${rawScope}`;
  if (recentSteers) extra += `\n最近收到的调整要求（若仍适用请继续遵循）：\n${recentSteers}`;
  return base + extra;
}


/** 假 running 判定阈值：会话 JSONL 超过 8 分钟无任何落盘/mtime 变化却标为 running，说明卡在 API 报错/假忙而非正在输出代码 */
export const STALLED_RUNNING_NO_OUTPUT_MS = 8 * 60 * 1000;

/**
 * 解析明确的模型切换意图（同时兼容用户口语「切换到 Deepseek。然后继续」与总控改写后队列里的
 * 「请先将当前执行模型切换为 DeepSeek…」/「停用 Kimi，后续推理改用 DeepSeek」）。
 * 注意优先检查 DeepSeek：当一句话里同时出现「停用 Kimi + 改用 DeepSeek」时目标是 DeepSeek 而不是 Kimi。
 * 单纯询问（如「deepseek 额度够吗」）不含切换动词时返回 null，不误触发模型重启。
 */
export function parseModelSwitchIntent(text: string): { targetModelKey: string } | null {
  const t = (text || "").replace(/\s+/g, " ").trim();
  if (!t) return null;
  const verb = /切换|切到|切至|改用|换成|替换为|换用|switch\s+to/i;
  if (/deep\s*seek/i.test(t) && verb.test(t)) return { targetModelKey: "deepseek" };
  if (/kimi/i.test(t) && verb.test(t)) {
    // 「停用 Kimi，后续推理用 X」且未指名 DeepSeek 时不误判为切回 Kimi
    if (/停用\s*Kimi/i.test(t) && !/切换[^。]{0,10}Kimi/i.test(t)) return null;
    return { targetModelKey: "kimi" };
  }
  return null;
}

/** 根据目标关键字从 models_get_state 的 profiles 中解析真实基础 modelId（去掉 [1m] 后缀，供 task.modelId 使用） */
export function pickProfileModelIdForKey(
  profiles: ReadonlyArray<{ id: string; label?: string; provider?: string }>,
  key: string,
  preferredIds?: ReadonlyArray<string | undefined | null>,
): string | null {
  const k = key.trim().toLowerCase();
  if (!k) return null;
  const matches = profiles.filter((p) => {
    const hay = `${p.id ?? ""} ${p.label ?? ""} ${p.provider ?? ""}`.toLowerCase();
    return hay.includes(k);
  });
  const prefs = (preferredIds ?? []).map((x) => (x ?? "").replace(/\[1m\]$/i, "").trim()).filter(Boolean);
  const matched =
    (prefs.length > 0 ? matches.find((p) => prefs.includes(p.id.replace(/\[1m\]$/i, ""))) : undefined) ?? matches[0];
  if (!matched?.id) return null;
  return matched.id.replace(/\[1m\]$/i, "");
}

/** 纯函数：构造「剩余冲突价值筛查解算」指令（2026-12-28 用户拍板：有用的融合保留，没用的直接舍弃删掉）。 */
export function buildConflictValueScreenPrompt(args: {
  resolvePath: string;
  round: number;
  maxRounds: number;
  conflictFiles: string[];
  workerSummaries: Array<{ title: string; scope?: string }>;
  verifyCommand?: string | null;
  lastFailureReason?: string | null;
}): string {
  const files = args.conflictFiles.length > 0 ? args.conflictFiles.slice(0, 20).map((f) => `- ${f}`).join("\n") : "（冲突文件清单见目录内 git status / 冲突标记）";
  const workers =
    args.workerSummaries.length > 0
      ? args.workerSummaries.slice(0, 8).map((w) => `- ${w.title}${w.scope ? `：${w.scope.slice(0, 80)}` : ""}`).join("\n")
      : "（未提供子任务分工摘要）";
  const failNote = args.lastFailureReason
    ? `\n【上一轮自动检查未通过原因（请针对它修正）】\n${args.lastFailureReason.slice(0, 400)}\n`
    : "";
  return (
    `【剩余合并冲突 · 价值筛查与自动解算（第 ${args.round}/${args.maxRounds} 轮）】\n` +
    `合并收尾时还剩少量冲突未合入主工作区。所有三方合并结果与冲突现场已放在独立临时目录：\n${args.resolvePath}\n` +
    `当前冲突文件：\n${files}\n\n` +
    `【各子任务背景（判断价值参考）】\n${workers}\n\n` +
    `【用户拍板的取舍规则（严格执行）】\n` +
    `请你逐个打开上述冲突文件，对比「<<<<<<< 上半段（主工作区当前内容）」与「======= 下半段（子任务改动）」，按价值判断而不是机械全留：\n` +
    `1. **有用的必须留下**：主工作区目前缺少的有效功能、必要修复、用户明确要的能力 → 融合保留（必要时与主工作区新代码做兼容改写）；\n` +
    `2. **没用的直接舍弃删掉**：已被主工作区新版本覆盖的旧改法、主工作区已有的重复实现、过时逻辑、无意义的删改或测试临时残留 → **直接删掉舍弃，以主工作区现有内容为准**，绝不要为了“合并进去”把主工作区改回旧版；\n` +
    `3. 纯粹多余/废弃的临时文件若只含无价值改动，可以直接在**这个临时目录内**删除。\n\n` +
    `【边界硬约束】\n` +
    `- 只允许编辑 ${args.resolvePath} 内的文件；**绝对不要修改主项目目录或其他 worktree 目录**，不要 git push；\n` +
    `- 完成后必须彻底删净所有 <<<<<<< / ======= / >>>>>>> 冲突标记，并运行相关的轻量检查（如语法编译 py_compile / tsc --noEmit 或相关小范围测试）；` +
    (args.verifyCommand ? `系统落地前还会自动执行验证命令「${args.verifyCommand}」，未通过不会写入主工作区；` : `系统会在你完成后检查冲突标记并落地到主工作区；`) +
    `\n- 最后简要列出：「保留了哪些有用改动」与「舍弃删除了哪些没用的改动」。\n` +
    failNote
  );
}
