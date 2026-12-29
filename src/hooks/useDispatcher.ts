import { useCallback, useEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type {
  ModelPolicy,
  ModelsState,
  Project,
  RouteDecision,
  Task,
} from "../types";
import { isDispatcherToggleShortcut } from "../shortcuts";
import {
  DispatchExecutor,
  type DispatchCreateTaskInput,
  type DispatchSnapshot,
  type DispatcherDeps,
  type ViewSnapshot,
} from "../utils/dispatchExecutor";

export interface UseDispatcherArgs {
  tasks: Task[];
  projects: Project[];
  /** 启动初始化（projects/tasks 加载）是否就绪；就绪后才继续派发重启恢复的排队消息，避免任务列表尚未加载时误判目标不存在 */
  startupReady?: boolean;
  activeProjectId: string | null;
  userNavEpochRef: { current: number };
  getCurrentView: () => ViewSnapshot;
  navigateToTask: (projectId: string, taskId: string) => void;
  restoreView: (snap: ViewSnapshot) => void;
  markTaskRead: (taskId: string) => void;
  resumeWithPrompt: (task: Task, initialPrompt: string, modelId?: string, allowHiddenWindow?: boolean) => Promise<boolean>;
  /** 超长会话恢复前自动总结交接并切到新任务会话继续（null 走原 resume 兜底） */
  handoffOversizedTask?: (task: Task, prompt: string) => Promise<{ newTaskId: string; sizeBytes: number } | null>;
  createTask: (input: DispatchCreateTaskInput) => Promise<string | null>;
  forkTask: (sourceTaskId: string, name: string) => Promise<string | null>;
  notify: (message: string, tone: "success" | "warning" | "error" | "info") => void;
  /** 多模型协同默认开启：自然语言/复杂需求自动进入协同（返回 true 或协同 runId 表示已接管） */
  autoCollab?: (args: { decision: RouteDecision; prompt: string; modelId?: string }) => Promise<boolean | string>;
  /** 驻留总控判断为 commit_merge 时执行自动 commit + 合并收尾 */
  commitAndMerge?: (text: string, opts?: { projectId?: string | null }) => Promise<{ ok: boolean; message: string }>;
  /** 驻留总控判断为 steer_collab 时把指令交给对应协同总控 */
  steerCollab?: (
    runId: string,
    instruction: string,
    opts?: { displayPrompt?: string; replyToRecordId?: string | null },
  ) => Promise<{ ok: boolean; error?: string; replyText?: string }>;
}

export interface UseDispatcherResult {
  open: boolean;
  setOpen: React.Dispatch<React.SetStateAction<boolean>>;
  draft: string;
  setDraft: React.Dispatch<React.SetStateAction<string>>;
  snapshot: DispatchSnapshot;
  /** 恒为 true（自动跳转默认开且无开关） */
  autoJump: boolean;
  submit: (text?: string) => Promise<void>;
  /** 定向追问某条已有任务会话（统一会话「回复继续处理」锁定模式）：不重猜路由、不跳屏、支持忙碌排队与休眠唤醒 */
  submitTargetedFollowUp: (taskId: string, text: string, opts?: { replyToRecordId?: string }) => Promise<{ ok: boolean; error?: string; recorded?: boolean }>;
  confirm: (opts: Parameters<DispatchExecutor["confirmAction"]>[0]) => Promise<void>;
  feedback: (correction: Parameters<DispatchExecutor["sendFeedback"]>[0]) => Promise<void>;
  cancelQueued: (id: string) => void;
  dismissConfirm: () => void;
  clearBanner: () => void;
  jumpToTaskOnly: (projectId: string, taskId: string) => void;
}

export function useDispatcher(args: UseDispatcherArgs): UseDispatcherResult {
  const [open, setOpen] = useState(false);
  const [draft, setDraft] = useState("");
  const autoJump = true;

  const argsRef = useRef(args);
  argsRef.current = args;
  const policyRef = useRef<ModelPolicy | null>(null);

  const deps = useMemo<DispatcherDeps>(
    () => ({
      getTasks: () => argsRef.current.tasks,
      getProjects: () => argsRef.current.projects,
      getModelPolicy: () => policyRef.current,
      isAutoJumpEnabled: () => true,
      getUserNavEpoch: () => argsRef.current.userNavEpochRef.current,
      isWindowVisible: () => (typeof document === "undefined" ? true : document.visibilityState !== "hidden"),
      getCurrentView: () => argsRef.current.getCurrentView(),
      navigateToTask: (projectId, taskId) => argsRef.current.navigateToTask(projectId, taskId),
      restoreView: (snap) => argsRef.current.restoreView(snap),
      markTaskRead: (taskId) => argsRef.current.markTaskRead(taskId),
      sendInput: (taskId, data) =>
        invoke("send_input", { taskId, data })
          .then(() => true)
          .catch(() => false),
      resumeWithPrompt: (task, initialPrompt, modelId, channel) =>
        argsRef.current.resumeWithPrompt(task, initialPrompt, modelId, channel === "feishu"),
      handoffOversizedTask: async (task, prompt) => {
        if (!argsRef.current.handoffOversizedTask) return null;
        try {
          return await argsRef.current.handoffOversizedTask(task, prompt);
        } catch {
          return null;
        }
      },
      createTask: (input) => argsRef.current.createTask(input),
      forkTask: (sourceTaskId, name) => argsRef.current.forkTask(sourceTaskId, name),
      decide: (request) => invoke("dispatcher_decide", { request }),
      recordExecution: (input) => invoke("dispatcher_record_execution", { input }).then(() => {}),
      sendFeedback: (requestId, correction) =>
        invoke("dispatcher_feedback", { requestId, correction }),
      notify: (message, tone) => argsRef.current.notify(message, tone),
      reportRemoteResult: (report) => {
        void invoke("remote_hub_execution_result", { report }).catch(() => {});
      },
      onDispatchActivity: (ev) => {
        void invoke("unified_session_record_activity", { activity: ev }).catch(() => {});
      },
      autoCollab: async (a) => {
        if (!argsRef.current.autoCollab) return false;
        try {
          return await argsRef.current.autoCollab(a);
        } catch {
          return false;
        }
      },
      commitAndMerge: async (text, opts) => {
        if (!argsRef.current.commitAndMerge) return { ok: false, message: "当前环境未开启自动提交。" };
        return argsRef.current.commitAndMerge(text, opts);
      },
      steerCollab: async (runId, instruction, opts) => {
        if (!argsRef.current.steerCollab) return { ok: false, error: "协同总控暂不可用。" };
        return argsRef.current.steerCollab(runId, instruction, opts);
      },
    }),
    [],
  );

  const executor = useMemo(() => new DispatchExecutor(deps), [deps]);
  const snapshot = useSyncExternalStore(executor.subscribe, executor.getSnapshot);

  // 外部入口（飞书 Step14 直连事件 / 微信+飞书 remote_hub 统一入口）由同一个 DispatchExecutor 单例执行，不重复路由、不跳屏
  useEffect(() => {
    let disposed = false;
    const unlisteners: Array<() => void> = [];
    try {
      const attach = (p: Promise<() => void>) => {
        void p
          .then((fn) => {
            if (disposed) fn();
            else unlisteners.push(fn);
          })
          .catch(() => {});
      };
      attach(
        listen<{ decision?: RouteDecision; remote?: { channel: string; chatKey: string; userText: string; requestId: string } }>("remote-hub:execute", (ev) => {
          if (disposed) return;
          const d = ev.payload?.decision;
          const r = ev.payload?.remote;
          if (d && d.requestId && r) {
            void executor.executeRemotePrecomputedDecision(d, r.userText || d.cleanPrompt || "", r);
          }
        }),
      );
    } catch {
      /* 测试环境未 mock listen 时忽略 */
    }
    return () => {
      disposed = true;
      for (const fn of unlisteners) fn();
    };
  }, [executor]);

  const refreshSettings = useCallback(async () => {
    try {
      const m = await invoke<ModelsState>("models_get_state");
      policyRef.current = m?.policy ?? null;
    } catch {
      policyRef.current = null;
    }
  }, []);

  useEffect(() => {
    void refreshSettings();
    window.addEventListener("nezha:app-settings-changed", refreshSettings);
    return () => {
      window.removeEventListener("nezha:app-settings-changed", refreshSettings);
    };
  }, [refreshSettings]);

  useEffect(() => {
    return () => executor.dispose();
  }, [executor]);

  // 队列排空由任务状态事件驱动（tasks 引用随 task-status 更新而变化）；启动就绪后才处理（含重启恢复的排队消息）。
  const startupReady = args.startupReady !== false;
  useEffect(() => {
    if (!startupReady) return;
    executor.onTasksChanged(args.tasks);
  }, [args.tasks, executor, startupReady]);

  // 启动就绪后与派发队列变化时，收口已不在当前队列中的历史孤儿 queued 记录（后端含 120s 宽限保护在途预写卡）。
  const queueSnapshot = snapshot.queue;
  useEffect(() => {
    if (!startupReady) return;
    const timer = setTimeout(() => {
      const activeRequestIds = executor.getSnapshot().queue.map((q) => q.requestId);
      void invoke("unified_session_reconcile_queue", { activeRequestIds }).catch(() => {});
    }, 1500);
    return () => clearTimeout(timer);
  }, [startupReady, queueSnapshot, executor]);

  // 全局 ⌘K：window capture 阶段监听，优先于 xterm 内部按键处理；展开右侧「统一会话」面板并聚焦输入框，不弹模态窗。
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (!isDispatcherToggleShortcut(e)) return;
      e.preventDefault();
      e.stopPropagation();
      window.dispatchEvent(new CustomEvent("nezha:open-unified-session"));
      window.dispatchEvent(new CustomEvent("nezha:focus-dispatch-input"));
    };
    window.addEventListener("keydown", onKeyDown, true);
    return () => window.removeEventListener("keydown", onKeyDown, true);
  }, []);

  const submit = useCallback(
    async (text?: string) => {
      const content = (text ?? draft).trim();
      if (!content) return;

      const hint = argsRef.current.activeProjectId;
      setDraft("");
      await executor.submitPrompt(content, hint, "desktop");
      const after = executor.getSnapshot();
      if (after.phase === "error") {
        setDraft((prev) => (prev ? prev : content));
      }
    },
    [draft, executor],
  );

  const confirm = useCallback(
    async (opts: Parameters<DispatchExecutor["confirmAction"]>[0]) => {
      await executor.confirmAction(opts);
    },
    [executor],
  );

  const feedback = useCallback(
    async (correction: Parameters<DispatchExecutor["sendFeedback"]>[0]) => {
      if (correction === "edit_prompt" || correction === "reassign") {
        setDraft(executor.getSnapshot().lastSubmittedPrompt);
      }
      await executor.sendFeedback(correction);
    },
    [executor],
  );

  const cancelQueued = useCallback(
    (id: string) => {
      executor.cancelQueued(id);
    },
    [executor],
  );

  const dismissConfirm = useCallback(() => executor.dismissConfirm(), [executor]);
  const clearBanner = useCallback(() => executor.clearBanner(), [executor]);

  const jumpToTaskOnly = useCallback(
    (projectId: string, taskId: string) => {
      executor.jumpToTaskOnly(projectId, taskId);
      setOpen(false);
    },
    [executor],
  );

  const submitTargetedFollowUp = useCallback(
    async (taskId: string, text: string, opts?: { replyToRecordId?: string }) => {
      const content = text.trim();
      if (!content) return { ok: false, error: "请先输入要追问的内容。" };
      return executor.followUpOnTask(taskId, content, opts);
    },
    [executor],
  );

  return {
    open,
    setOpen,
    draft,
    setDraft,
    snapshot,
    autoJump,
    submit,
    submitTargetedFollowUp,
    confirm,
    feedback,
    cancelQueued,
    dismissConfirm,
    clearBanner,
    jumpToTaskOnly,
  };
}
