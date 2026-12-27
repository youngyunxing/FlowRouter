import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { ArrowUpRight, Check, Copy, Loader2, MessageSquare, Reply, Send, X } from "lucide-react";
import type { CollabRunRecord, Project, Task, UnifiedSessionRecord } from "../../types";
import { shouldSubmitUnifiedSessionKey } from "../../shortcuts";
import { collabShortTitle, collabStageLabel, matchCollabRunForUnifiedRecord } from "../../utils/collabLogic";
import type { useDispatcher } from "../../hooks/useDispatcher";
import { DispatcherCandidates } from "../dispatcher/DispatcherCandidates";
import { CollabMarkdown } from "../collab/CollabMarkdown";
import { writeClipboardText } from "../file-explorer/clipboard";
import { formatTurnPairText } from "../../sessionText";
import { pickCopyTextForContainer, selectionIntersectsElement } from "../../utils/selectionCopy";
import { useAutoCopyOnSelect } from "../../hooks/useAutoCopyOnSelect";

type DispatcherApi = ReturnType<typeof useDispatcher>;

export interface UnifiedSessionOpenTarget {
  projectId?: string | null;
  taskId?: string | null;
  collabRunId?: string | null;
  sessionId?: string | null;
  sessionPath?: string | null;
  userText: string;
  updatedAt: number;
}

interface TimelineRow {
  key: string;
  recordId?: string;
  replyToExcerpt?: string | null;
  queueId?: string;
  queueSeq: number;
  taskId?: string | null;
  collabRunId?: string | null;
  collabStageText?: string | null;
  collabStageOk?: boolean;
  isCollabReply?: boolean;
  isHubRow?: boolean;
  projectId?: string | null;
  sessionId?: string | null;
  sessionPath?: string | null;
  title: string;
  userText: string;
  replyText?: string | null;
  status: string;
  queuePos?: number;
  createdAt: number;
}

function formatClock(ts: number): string {
  if (!Number.isFinite(ts) || ts <= 0) return "";
  const d = new Date(ts);
  const hh = String(d.getHours()).padStart(2, "0");
  const mm = String(d.getMinutes()).padStart(2, "0");
  return `${hh}:${mm}`;
}

export interface ResidentHubState {
  enabled: boolean;
  sessionId: string;
  sessionPath?: string | null;
  cwd: string;
  modelId: string;
  modelLabel: string;
  turnCount: number;
  runningOrQueued: number;
  lastReplyAt: number;
}

function normalizeDirPath(p: string): string {
  const t = p.trim().replace(/\/+$/, "");
  return t.startsWith("/private/") ? t.slice("/private".length) : t;
}

/**
 * 右侧「统一会话」面板（聊天式布局）：
 * 上方为会话记录时间线（正序、最新在底部输入框上方），底部固定统一会话输入框（进入默认聚焦）。
 */
export function UnifiedSessionPanel({
  dispatcher,
  tasks,
  projects,
  onOpenTarget,
  onClosePanel,
  active = true,
  collabRuns = [],
  onCollabSteerSubmit,
  onCollabSteerToRun,
  residentHubEnabled = false,
  residentHubProjectId,
}: {
  dispatcher: DispatcherApi;
  tasks: Task[];
  projects: Project[];
  onOpenTarget: (target: UnifiedSessionOpenTarget) => void;
  onClosePanel?: () => void;
  active?: boolean;
  collabRuns?: CollabRunRecord[];
  /** 右侧统一输入框发送前分拣协同意图；返回 true 表示已转给协同总控并把问答展示在右侧时间线 */
  onCollabSteerSubmit?: (text: string) => Promise<boolean>;
  /** 卡片「回复继续处理」锁定协同后：直接对指定协同 runId 追问并把回复写回右侧时间线 */
  onCollabSteerToRun?: (runId: string, text: string, opts?: { replyToRecordId?: string }) => Promise<{ ok: boolean; error?: string }>;
  /** 开启后统一入口直连固定 DeepSeek 的驻留 Claude Code 主会话（连续记忆、后端 FIFO 排队、远程微信/飞书同会话） */
  residentHubEnabled?: boolean;
  /** 驻留会话发送时附带的当前项目上下文 id（用于让主会话知道用户在哪个项目视图说话） */
  residentHubProjectId?: string | null;
}) {
  const autoCopyRef = useAutoCopyOnSelect<HTMLDivElement>(active);
  const {
    draft,
    setDraft,
    snapshot,
    submit,
    confirm,
    feedback,
    cancelQueued,
    dismissConfirm,
    jumpToTaskOnly,
  } = dispatcher;
  const taRef = useRef<HTMLTextAreaElement | null>(null);
  const timelineRef = useRef<HTMLDivElement | null>(null);
  const stickToBottomRef = useRef(true);
  const aliveRef = useRef(true);
  const [records, setRecords] = useState<UnifiedSessionRecord[]>([]);
  const [expanded, setExpanded] = useState<Record<string, boolean>>({});
  const [copiedKey, setCopiedKey] = useState<string | null>(null);
  const [collabSteerBusy, setCollabSteerBusy] = useState(false);
  const [replyTarget, setReplyTarget] = useState<{
    kind: "task" | "collab" | "hub";
    targetId: string;
    label: string;
    quote: string;
    sourceRowKey: string;
    sourceRecordId?: string;
  } | null>(null);
  const [replyNotice, setReplyNotice] = useState<string | null>(null);
  const [hubState, setHubState] = useState<ResidentHubState | null>(null);
  const [hubSubmittingCount, setHubSubmittingCount] = useState(0);

  const initialFocusEnabledRef = useRef(active);

  useEffect(() => {
    aliveRef.current = true;
    if (initialFocusEnabledRef.current) {
      taRef.current?.focus();
    }
    return () => {
      aliveRef.current = false;
    };
  }, []);

  useEffect(() => {
    const onFocus = () => {
      const el = taRef.current;
      if (el) el.focus();
    };
    window.addEventListener("nezha:focus-dispatch-input", onFocus);
    window.addEventListener("nezha:open-unified-session", onFocus);
    return () => {
      window.removeEventListener("nezha:focus-dispatch-input", onFocus);
      window.removeEventListener("nezha:open-unified-session", onFocus);
    };
  }, []);

  const loadRecords = useCallback(async () => {
    try {
      const list = await invoke<UnifiedSessionRecord[]>("unified_session_list_records", { limit: 100 });
      // 双保险：只显示通过统一会话/统一入口产生的记录，直接终端聊的 terminal 记录不展示
      if (aliveRef.current) setRecords(Array.isArray(list) ? list.filter((r) => r.source !== "terminal") : []);
    } catch {
      // 读取失败保留旧列表
    }
  }, []);

  useEffect(() => {
    void loadRecords();

    let disposed = false;
    let unlisten: (() => void) | null = null;
    try {
      const p = listen("unified-session:changed", () => {
        if (!disposed) void loadRecords();
      });
      void Promise.resolve(p)
        .then((fn) => {
          if (disposed) fn();
          else unlisten = fn;
        })
        .catch(() => {});
    } catch {
      // 测试环境无事件桥时依赖兜底轮询
    }
    const timer = window.setInterval(() => void loadRecords(), 8000);
    return () => {
      disposed = true;
      if (unlisten) unlisten();
      window.clearInterval(timer);
    };
  }, [loadRecords]);

  const loadHubState = useCallback(async () => {
    if (!residentHubEnabled) return;
    try {
      const st = await invoke<ResidentHubState>("unified_hub_session_get_state");
      if (aliveRef.current && st && typeof st.sessionId === "string") setHubState(st);
    } catch {
      // 状态读取失败不影响发送
    }
  }, [residentHubEnabled]);

  useEffect(() => {
    if (!residentHubEnabled) return;
    void loadHubState();
    let disposed = false;
    let unlisten: (() => void) | null = null;
    try {
      const p = listen("unified-session:changed", () => {
        if (!disposed) void loadHubState();
      });
      void Promise.resolve(p)
        .then((fn) => {
          if (disposed) fn();
          else unlisten = fn;
        })
        .catch(() => {});
    } catch {
      // 测试环境无事件桥时依赖兜底轮询
    }
    const timer = window.setInterval(() => void loadHubState(), 8000);
    return () => {
      disposed = true;
      if (unlisten) unlisten();
      window.clearInterval(timer);
    };
  }, [residentHubEnabled, loadHubState]);

  const rows = useMemo<TimelineRow[]>(() => {
    const byReq = new Map<string, UnifiedSessionRecord>();
    for (const r of records) {
      if (r.requestId) byReq.set(r.requestId, r);
    }
    const queueSeqById = new Map<string, number>();
    snapshot.queue.forEach((q, idx) => queueSeqById.set(q.id, idx));
    const byRecordId = new Map<string, UnifiedSessionRecord>(records.map((r) => [r.id, r]));
    const queueReqIds = new Set(snapshot.queue.map((q) => q.requestId));
    const out: TimelineRow[] = [];

    for (const q of snapshot.queue) {
      const rec = byReq.get(q.requestId);
      const sameTaskList = snapshot.queue.filter((x) => x.taskId === q.taskId);
      const pos = sameTaskList.findIndex((x) => x.id === q.id) + 1;
      const t = tasks.find((x) => x.id === q.taskId);
      const pid = rec?.projectId ?? q.projectId;
      const pName = projects.find((p) => p.id === pid)?.name;
      const baseTitle = t?.name || rec?.taskTitle || q.label || "目标会话";
      out.push({
        key: `q:${q.id}`,
        queueId: q.id,
        queueSeq: queueSeqById.get(q.id) ?? 0,
        taskId: q.taskId,
        projectId: pid,
        sessionId: rec?.sessionId ?? t?.claudeSessionId,
        sessionPath: rec?.sessionPath ?? t?.claudeSessionPath,
        title: pName ? `${pName} · ${baseTitle}` : baseTitle,
        userText: rec?.userText || q.prompt,
        replyText: rec?.replyText,
        status: "queued",
        queuePos: pos,
        createdAt: q.queuedAt,
      });
    }

    for (const r of records) {
      if (r.requestId && queueReqIds.has(r.requestId)) continue;
      if (r.source === "unified_hub") {
        const hubProj = hubState?.cwd
          ? projects.find((p) => normalizeDirPath(p.path) === normalizeDirPath(hubState.cwd))
          : undefined;
        out.push({
          key: `r:${r.id}`,
          recordId: r.id,
          replyToExcerpt: r.replyToRecordId ? byRecordId.get(r.replyToRecordId)?.userText.slice(0, 32) ?? null : null,
          queueSeq: -1,
          taskId: null,
          projectId: hubProj?.id ?? r.projectId,
          sessionId: r.sessionId ?? hubState?.sessionId ?? null,
          sessionPath:
            r.sessionPath ??
            (hubState && (!r.sessionId || r.sessionId === hubState.sessionId) ? hubState.sessionPath ?? null : null),
          title: r.taskTitle || "驻留主会话",
          userText: r.userText,
          replyText: r.replyText,
          status: r.status,
          createdAt: r.createdAt,
          isHubRow: true,
        });
        continue;
      }
      const t = r.taskId ? tasks.find((x) => x.id === r.taskId) : undefined;
      const pName = projects.find((p) => p.id === r.projectId)?.name;
      const isCollabRow = r.status === "collab";
      const boundRun = isCollabRow ? matchCollabRunForUnifiedRecord(r, collabRuns) : null;
      const baseTitle = isCollabRow
        ? boundRun
          ? collabShortTitle(boundRun.objective, 22)
          : r.taskTitle && r.taskTitle !== "多模型协同"
            ? r.taskTitle
            : collabShortTitle(r.userText, 22)
        : t?.name || r.taskTitle || "会话";
      const liveCollabReply =
        isCollabRow && boundRun
          ? `这次协同当前状态：${collabStageLabel(boundRun)}${boundRun.statusNote ? ` · ${boundRun.statusNote}` : ""}。点此条打开这次协同的总入口（左侧会话列表里的协同对话卡展开，主区同步切到对应任务）。`
          : r.replyText;
      out.push({
        key: `r:${r.id}`,
        recordId: r.id,
        replyToExcerpt: r.replyToRecordId ? byRecordId.get(r.replyToRecordId)?.userText.slice(0, 32) ?? null : null,
        queueSeq: -1,
        taskId: r.taskId ?? t?.id,
        projectId: boundRun?.projectId ?? r.projectId ?? t?.projectId,
        sessionId: r.sessionId ?? t?.claudeSessionId,
        sessionPath: r.sessionPath ?? t?.claudeSessionPath,
        title: pName ? `${pName} · ${baseTitle}` : baseTitle,
        userText: r.userText,
        replyText: liveCollabReply,
        status: r.status,
        createdAt: r.createdAt,
        collabRunId: boundRun?.runId ?? r.collabRunId ?? undefined,
        collabStageText: boundRun ? collabStageLabel(boundRun) : null,
        collabStageOk: boundRun ? boundRun.stage === "done" : undefined,
        isCollabReply:
          !isCollabRow && !r.taskId && (Boolean(r.collabRunId) || r.taskTitle.startsWith("协同：") || r.taskTitle === "协同总入口"),
      });
    }

    // 正序（旧的在上、最新在底部输入框上方）；同毫秒的排队项按 FIFO 序号保持先排在前
    out.sort((a, b) => a.createdAt - b.createdAt || a.queueSeq - b.queueSeq || a.key.localeCompare(b.key));
    return out;
  }, [records, snapshot.queue, tasks, projects, collabRuns, hubState]);

  const tailRow = rows.length > 0 ? rows[rows.length - 1] : undefined;
  const tailSig = tailRow
    ? `${rows.length}:${tailRow.status}:${tailRow.replyText?.length ?? 0}:${tailRow.queuePos ?? 0}`
    : "empty";

  // 初始加载及新内容到达时，若用户原本就在底部附近则自动滚到底部（往上翻旧记录时不硬拽）
  useEffect(() => {
    const el = timelineRef.current;
    if (el && stickToBottomRef.current) {
      el.scrollTop = el.scrollHeight;
    }
  }, [tailSig]);

  // 实际生效的驻留模式 = App 传入启用 且 后端 unified-hub-session.json 的 enabled 未关闭（关掉后普通消息回落旧路由）
  const hubActive = residentHubEnabled && (hubState?.enabled ?? true);
  const busy = snapshot.phase === "routing" || snapshot.phase === "executing";
  const routing = snapshot.phase === "routing";
  const showConfirmPanel = snapshot.phase === "confirm";
  const hubActiveRowCount = useMemo(
    () => rows.filter((r) => r.isHubRow && (r.status === "running" || r.status === "queued")).length,
    [rows],
  );
  const hubBusyCount = Math.max(hubActiveRowCount, hubState?.runningOrQueued ?? 0, hubSubmittingCount);

  const sendToResidentHub = useCallback(
    (text: string, replyToRecordId?: string | null) => {
      const ctxPid = residentHubProjectId ?? null;
      const proj = ctxPid ? projects.find((p) => p.id === ctxPid) : undefined;
      const requestId =
        typeof crypto !== "undefined" && typeof crypto.randomUUID === "function"
          ? crypto.randomUUID()
          : `hub_${Date.now()}_${Math.random().toString(36).slice(2, 10)}`;
      setHubSubmittingCount((n) => n + 1);
      setReplyNotice(null);
      stickToBottomRef.current = true;
      void invoke("unified_hub_session_turn", {
        input: {
          requestId,
          prompt: text,
          projectId: ctxPid,
          projectName: proj?.name ?? null,
          cwdHint: proj?.path ?? null,
          replyToRecordId: replyToRecordId ?? null,
        },
      })
        .then(() => {
          void loadRecords();
          void loadHubState();
        })
        .catch((err) => {
          if (aliveRef.current) {
            setReplyNotice(`驻留主会话发送失败：${String(err)}`);
            setDraft((prev) => (prev.trim() ? prev : text));
          }
        })
        .finally(() => {
          if (aliveRef.current) setHubSubmittingCount((n) => Math.max(0, n - 1));
        });
    },
    [residentHubProjectId, projects, loadRecords, loadHubState, setDraft],
  );

  const handleSend = () => {
    const text = draft.trim();
    if (!text) return;

    // 显式「回复继续处理」锁定模式：连续追问一直发给锁定的任务/协同/主会话（不重新猜路由、不退出绑定，直到用户点 × 退出）
    if (replyTarget) {
      setDraft("");
      setReplyNotice(null);
      stickToBottomRef.current = true;
      if (replyTarget.kind === "hub") {
        sendToResidentHub(text, replyTarget.sourceRecordId ?? null);
        taRef.current?.focus();
        return;
      }
      if (replyTarget.kind === "task") {
        void dispatcher
          .submitTargetedFollowUp(replyTarget.targetId, text, { replyToRecordId: replyTarget.sourceRecordId })
          .then((res) => {
            if (!res.ok && !res.recorded) {
              // 未写卡就失败（如目标正在等权限）：草稿还给用户并明确提示
              setDraft((prev) => (prev.trim() ? prev : text));
              setReplyNotice(res.error ?? "追问未能发出，请稍后重试。");
            }
          })
          .catch(() => {})
          .finally(() => {
            taRef.current?.focus();
          });
        return;
      }
      if (onCollabSteerToRun) {
        void onCollabSteerToRun(replyTarget.targetId, text, { replyToRecordId: replyTarget.sourceRecordId })
          .then((res) => {
            if (!res.ok) setReplyNotice(res.error ?? "协同总控暂未处理成功，详情见上方记录卡。");
          })
          .catch(() => {})
          .finally(() => {
            taRef.current?.focus();
          });
        return;
      }
      setDraft(text);
      return;
    }

    // 驻留主会话模式（2026-12-27 用户拍板）：统一入口的普通消息全部直接发给固定 DeepSeek 驻留会话，
    // 不再走旧 TS 路由/协同分拣；后端按到达顺序 FIFO 排队，输入框不阻塞、可连续发多条。
    if (hubActive) {
      setDraft("");
      sendToResidentHub(text);
      taRef.current?.focus();
      return;
    }

    if (routing || collabSteerBusy) return;
    stickToBottomRef.current = true;
    // 先在右侧分拣「是否在对已有协同说话」：是则转给协同总控并把问答写进右侧时间线（在哪儿问就在哪儿回复）
    if (onCollabSteerSubmit) {
      setCollabSteerBusy(true);
      // 发送即清空输入框（分拣与总控处理在后台异步进行）；若判定不是协同内容，直接把捕获的 text 传给普通 submit 派发
      setDraft((prev) => (prev.trim() === text ? "" : prev));
      void onCollabSteerSubmit(text)
        .then((handled) => {
          if (!handled) {
            void submit(text);
          }
        })
        .catch(() => {
          void submit(text);
        })
        .finally(() => setCollabSteerBusy(false));
      return;
    }
    void submit();
  };

  return (
    <div ref={autoCopyRef} className="us-panel" data-testid="unified-session-panel">
      <div className="us-header">
        <div className="us-header-left">
          <span className="us-title">{hubActive ? "驻留主会话" : "统一会话"}</span>
          <span className="us-hint">
            {hubActive
              ? `DeepSeek · 连续记忆${hubState && hubState.turnCount > 0 ? ` · 已对话 ${hubState.turnCount} 轮` : ""}`
              : "引用原话 + 回复"}
          </span>
        </div>
        <div className="us-header-right">
          <span className="us-kbd">⌘K</span>
          {onClosePanel && (
            <button type="button" className="us-icon-btn" aria-label="收起统一会话面板" onClick={onClosePanel}>
              <X size={14} />
            </button>
          )}
        </div>
      </div>

      <div className="us-history-head">
        <span className="us-history-title">会话记录</span>
        <span className="us-hint">
          {hubActive ? `${rows.length} 条 · 点卡片打开主会话完整回放` : `${rows.length} 条 · 点卡片打开对应会话`}
        </span>
      </div>

      <div
        ref={timelineRef}
        className="us-timeline"
        data-testid="us-timeline"
        onScroll={() => {
          const el = timelineRef.current;
          if (el) stickToBottomRef.current = el.scrollHeight - el.scrollTop - el.clientHeight < 140;
        }}
      >
        {rows.length === 0 ? (
          <div className="us-empty">
            {hubActive
              ? "还没有对话。在下方直接说需求即可：固定 DeepSeek 驻留主会话带着连续记忆把事做完后在这里回复你；微信/飞书里发来的消息也会进同一个会话。"
              : "还没有记录。在下方输入第一句需求试试；之后每个会话回复完都会自动带回到这里。"}
          </div>
        ) : (
          rows.map((row) => {
            const liveTask = row.taskId ? tasks.find((t) => t.id === row.taskId) : undefined;
            const isQueued = row.status === "queued";
            const isWaiting = row.status === "waiting_reply";
            const isHubRunning = Boolean(row.isHubRow && row.status === "running");
            const badge = row.isHubRow
              ? isQueued
                ? "排队中"
                : isHubRunning
                  ? "主会话处理中…"
                  : row.status === "completed"
                    ? "主会话已回复"
                    : row.status === "failed"
                      ? "本轮未完成"
                      : "已发送"
              : row.isCollabReply
                ? row.status === "waiting_reply"
                  ? "协同回复中…"
                  : "协同总控回复"
                : isQueued
                  ? row.queuePos
                    ? `排队第 ${row.queuePos} 位`
                    : "排队待发"
                  : isWaiting
                    ? liveTask?.status === "input_required"
                      ? "等权限/提问确认"
                      : "正在回复…"
                    : row.status === "completed"
                      ? "已完成"
                      : row.status === "collab"
                        ? row.collabStageText ?? "多模型协同"
                        : "已派发";
            const tone = row.isHubRow
              ? isQueued || row.status === "failed"
                ? "warn"
                : isHubRunning
                  ? "info"
                  : row.status === "completed"
                    ? "ok"
                    : "muted"
              : row.isCollabReply
                ? "info"
                : isQueued
                  ? "warn"
                  : isWaiting
                    ? "info"
                    : row.status === "completed" || row.collabStageOk
                      ? "ok"
                      : row.collabStageText
                        ? "info"
                        : "muted";
            const needExpand = Boolean(row.replyText && row.replyText.length > 420);
            const shownReply = row.replyText && !expanded[row.key] ? row.replyText.slice(0, 420) : row.replyText;
            const testKey = row.key.replace(":", "-");

            return (
              <div
                key={row.key}
                className="us-card"
                role="button"
                tabIndex={0}
                data-testid={`us-card-${testKey}`}
                data-status={row.status}
                onClick={(e) => {
                  // 用户在卡片里拖选了文字时不触发跳转（拖选松手也会派发 click）
                  if (selectionIntersectsElement(e.currentTarget)) return;
                  onOpenTarget({
                    projectId: row.projectId,
                    taskId: row.taskId,
                    collabRunId: row.collabRunId,
                    sessionId: row.sessionId,
                    sessionPath: row.sessionPath,
                    userText: row.userText,
                    updatedAt: row.createdAt,
                  });
                }}
                onKeyDown={(e) => {
                  if (e.target !== e.currentTarget) return;
                  if (e.key === "Enter" || e.key === " ") {
                    e.preventDefault();
                    onOpenTarget({
                      projectId: row.projectId,
                      taskId: row.taskId,
                      collabRunId: row.collabRunId,
                      sessionId: row.sessionId,
                      sessionPath: row.sessionPath,
                      userText: row.userText,
                      updatedAt: row.createdAt,
                    });
                  }
                }}
              >
                <div className="us-card-head">
                  <span className="us-pill" data-tone={tone}>{badge}</span>
                  <span className="us-card-title" title={row.title}>{row.title}</span>
                  <span className="us-time">{formatClock(row.createdAt)}</span>
                  <button
                    type="button"
                    className="us-card-copy-btn"
                    data-testid={`us-copy-${testKey}`}
                    title="复制选中的文字（未选中则复制本轮问答）"
                    aria-label="复制选中文字或本轮问答"
                    onMouseDown={(e) => e.preventDefault()}
                    onClick={(e) => {
                      e.stopPropagation();
                      const cardEl = (e.currentTarget as HTMLElement).closest(".us-card") as HTMLElement | null;
                      const { text: toCopy } = pickCopyTextForContainer(
                        cardEl,
                        formatTurnPairText(row.userText, row.replyText),
                      );
                      void writeClipboardText(toCopy)
                        .then(() => {
                          setCopiedKey(row.key);
                          window.setTimeout(
                            () => setCopiedKey((cur) => (cur === row.key ? null : cur)),
                            1500,
                          );
                        })
                        .catch(() => {});
                    }}
                  >
                    {copiedKey === row.key ? <Check size={12} /> : <Copy size={12} />}
                  </button>
                  <ArrowUpRight size={12} className="us-open-ico" />
                </div>

                {row.replyToExcerpt && (
                  <div className="us-reply-to-line" data-testid={`us-reply-to-${testKey}`}>
                    ↩ 回复：{row.replyToExcerpt}{row.replyToExcerpt.length >= 32 ? "…" : ""}
                  </div>
                )}

                <div className="us-quote" data-testid={`us-quote-${testKey}`}>
                  <span className="us-quote-label">引用你的原话</span>
                  <div className="us-quote-text">{row.userText}</div>
                </div>

                {row.replyText ? (
                  <div className="us-reply">
                    <span className="us-reply-label">{row.isHubRow ? "驻留主会话回复" : "会话回复"}</span>
                    {row.isHubRow ? (
                      <div className="us-reply-text us-reply-markdown" onClick={(e) => e.stopPropagation()}>
                        <CollabMarkdown text={`${shownReply}${needExpand && !expanded[row.key] ? "…" : ""}`} />
                      </div>
                    ) : (
                      <div className="us-reply-text">{shownReply}{needExpand && !expanded[row.key] ? "…" : ""}</div>
                    )}
                    {needExpand && (
                      <button
                        type="button"
                        className="us-link-btn"
                        onClick={(e) => {
                          e.stopPropagation();
                          setExpanded((prev) => ({ ...prev, [row.key]: !prev[row.key] }));
                        }}
                      >
                        {expanded[row.key] ? "收起" : "展开全文"}
                      </button>
                    )}
                  </div>
                ) : (
                  <div className="us-reply-pending">
                    {row.isHubRow
                      ? isQueued
                        ? "已排队：前一条处理完后自动接着处理（同一个驻留会话，上下文连续）"
                        : "驻留主会话正在用工具处理，完成后自动回填到这里（可继续输入下一条，自动排队）…"
                      : isQueued
                        ? `正在排队：等前面的会话回复完自动按顺序发送（当前排第 ${row.queuePos ?? 1} 位）`
                        : liveTask?.status === "input_required"
                          ? "会话正等待权限或提问确认，处理完后继续回复（点这条可去处理）"
                          : "正在等待该会话回复，回复完成后自动回填到这里…"}
                  </div>
                )}

                {isQueued && row.queueId && (
                  <div className="us-card-actions">
                    <button
                      type="button"
                      className="us-cancel-btn"
                      aria-label="取消这条排队"
                      onClick={(e) => {
                        e.stopPropagation();
                        cancelQueued(row.queueId!);
                      }}
                    >
                      取消排队
                    </button>
                  </div>
                )}

                {(row.isHubRow || row.collabRunId || (row.taskId && !isQueued)) && (
                  <div className="us-card-reply-row">
                    <button
                      type="button"
                      className="us-reply-btn"
                      data-active={replyTarget?.sourceRowKey === row.key ? "true" : "false"}
                      data-testid={`us-reply-btn-${testKey}`}
                      title={row.isHubRow ? "标记回复这一条继续追问驻留主会话（同一连续会话上下文）" : "锁定这条会话/协同连续追问（回复显示在时间线里，不重新猜路由）"}
                      onMouseDown={(e) => e.preventDefault()}
                      onClick={(e) => {
                        e.stopPropagation();
                        const targetKind: "task" | "collab" | "hub" = row.isHubRow
                          ? "hub"
                          : row.collabRunId && (row.status === "collab" || row.isCollabReply || !row.taskId)
                            ? "collab"
                            : "task";
                        setReplyTarget({
                          kind: targetKind,
                          targetId: (targetKind === "collab" ? row.collabRunId : row.taskId) as string,
                          label: row.title,
                          quote: row.userText,
                          sourceRowKey: row.key,
                          sourceRecordId: row.recordId,
                        });
                        setReplyNotice(null);
                        taRef.current?.focus();
                      }}
                    >
                      <Reply size={11} /> {replyTarget?.sourceRowKey === row.key ? "继续回复此条中" : "回复继续处理"}
                    </button>
                  </div>
                )}
              </div>
            );
          })
        )}
      </div>

      <div className="us-bottom-dock">
        {hubActive && hubBusyCount > 0 && (
          <div className="us-note" data-tone="info" data-testid="us-hub-busy-note">
            <Loader2 size={12} className="us-spin" />
            <span>驻留主会话正在处理（含排队共 {hubBusyCount} 条），你可以继续发，按顺序自动接着做。</span>
          </div>
        )}
        {routing && !hubActive && (
          <div className="us-note" data-tone="info" data-testid="dispatcher-routing-indicator">
            <Loader2 size={12} className="us-spin" />
            <span>正在匹配相关会话…</span>
          </div>
        )}
        {snapshot.queueNote && (
          <div className="us-note" data-tone="warn" data-testid="us-queue-note">
            <MessageSquare size={12} />
            <span>{snapshot.queueNote}</span>
          </div>
        )}
        {snapshot.phase === "error" && snapshot.lastMessage && (
          <div className="us-note" data-tone="error" data-testid="dispatcher-last-message">
            <span>{snapshot.lastMessage}</span>
          </div>
        )}
        {showConfirmPanel && (
          <div className="us-confirm-box">
            <div className="us-confirm-head">
              <span>确认派往哪个会话</span>
              <button type="button" className="us-icon-btn" aria-label="收起确认卡片" onClick={dismissConfirm}>
                <X size={12} />
              </button>
            </div>
            <DispatcherCandidates
              decision={snapshot.decision}
              lastMessage={snapshot.lastMessage}
              lastTone={snapshot.lastTone}
              tasks={tasks}
              projects={projects}
              busy={busy}
              onConfirm={(opts) => void confirm(opts)}
              onJumpOnly={(pid, tid) => {
                jumpToTaskOnly(pid, tid);
                dismissConfirm();
              }}
              onFeedback={(c) => void feedback(c)}
            />
          </div>
        )}

        <div className="us-composer">
          {replyTarget && (
            <div className="us-reply-target-bar" data-testid="us-reply-target-bar">
              <div className="us-reply-target-info">
                <div className="us-reply-target-head">
                  <span className="us-reply-target-tag">
                    {replyTarget.kind === "collab" ? "回复协同总控" : replyTarget.kind === "hub" ? "追问这条主会话" : "回复继续处理"}
                  </span>
                  <span className="us-reply-target-name" title={replyTarget.label}>{replyTarget.label}</span>
                </div>
                <div className="us-reply-target-quote" title={replyTarget.quote}>「{replyTarget.quote.slice(0, 36)}{replyTarget.quote.length > 36 ? "…" : ""}」 · 连续追问都会发给它</div>
              </div>
              <button
                type="button"
                className="us-icon-btn"
                data-testid="us-cancel-reply-target"
                aria-label="退出回复模式"
                title="退出回复模式（恢复智能路由）"
                onClick={() => {
                  setReplyTarget(null);
                  setReplyNotice(null);
                  taRef.current?.focus();
                }}
              >
                <X size={13} />
              </button>
            </div>
          )}
          {replyNotice && (
            <div className="us-note" data-tone="warn" data-testid="us-reply-notice" role="status">
              {replyNotice}
            </div>
          )}
          <textarea
            ref={taRef}
            className="us-textarea"
            aria-label="统一会话需求输入"
            rows={3}
            placeholder={
              replyTarget
                ? `继续对「${replyTarget.label}」追问或追加需求…（连续发送都会给它，Enter 发送）`
                : hubActive
                  ? "直接说需求或追问（固定 DeepSeek 驻留主会话连续记忆、自动用工具做完，连发自动排队）…"
                  : "直接说需求（问协同可写「给协同说…」或直接提协同进展；也可说「用 Kimi」、「提交」）…"
            }
            value={draft}
            onChange={(e) => setDraft(e.target.value)}
            onKeyDown={(e) => {
              if (shouldSubmitUnifiedSessionKey(e.nativeEvent)) {
                e.preventDefault();
                handleSend();
              }
            }}
          />
          <div className="us-composer-footer">
            <span className="us-composer-foot-left">
              <span className="us-hint">
                {replyTarget
                  ? "回复模式锁定中 · 连发不打断 · 点上方 × 退出"
                  : hubActive
                    ? "Enter 发送 · Shift+Enter 换行 · 微信/飞书同一驻留会话"
                    : "Enter 发送 · Shift+Enter 换行 · 自动跳转"}
              </span>
            </span>
            <button
              type="button"
              className="us-send-btn"
              data-testid="us-send-btn"
              disabled={!draft.trim() || (!hubActive && !replyTarget && (routing || collabSteerBusy))}
              onClick={handleSend}
            >
              {!hubActive && !replyTarget && (routing || collabSteerBusy) ? <Loader2 size={12} className="us-spin" /> : <Send size={12} />}
              {replyTarget
                ? "发送"
                : hubActive
                  ? hubBusyCount > 0
                    ? "发送（排队）"
                    : "发送"
                  : collabSteerBusy
                    ? "总控处理中…"
                    : routing
                      ? "判断中…"
                      : "发送"}
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
