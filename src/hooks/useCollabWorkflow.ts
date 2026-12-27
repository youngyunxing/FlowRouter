import { useCallback, useEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { CollabPlan, CollabReview, CollabRunRecord, Project, SessionUsage, Task } from "../types";
import { CollabRunner, dispatchRemoteCollabSteer, type CollabStartConfig } from "../utils/collabRunner";
import { buildBracketedPaste, PASTE_ENTER_DELAY_MS } from "../utils/dispatchExec";
import { collectAutoResumeRunIds, pickProfileModelIdForKey } from "../utils/collabLogic";
import { markExternalSessionRestart } from "../utils/startupResumeGuard";
import { taskSessionPath } from "../types";

export interface UseCollabWorkflowArgs {
  tasks: Task[];
  projects: Project[];
  submitNewTask: (input: {
    projectId: string;
    prompt: string;
    name?: string;
    modelId?: string | null;
    launchMode: "local" | "worktree";
    permissionMode: string;
    collabRunId?: string;
    collabRole?: "executor" | "worker";
  }) => Promise<string | null>;
  resumeTaskWithPrompt: (task: Task, prompt: string) => Promise<boolean>;
  jumpToTask: (projectId: string, taskId: string) => void;
  /** 协同结束自动把工作区改动合入主项目工作区（不 commit） */
  mergeWorktreesToWorkspace?: (args: { projectId: string; taskIds: string[]; integrationPath?: string; runId?: string }) => Promise<{ summary: string; conflictCount?: number }>;
  cleanupUselessWorktrees?: (args: { projectId: string; taskIds: string[] }) => Promise<{ cleanedTaskIds: string[]; summary?: string }>;
  /** App 启动串行恢复队列（resumeQueue）是否已跑完：未跑完时协同只先落状态、延迟自动 resumeRun，避免旧队列覆盖刚切的模型 */
  autoResumeReady?: boolean;
}

let fastModelIdCache: { value: string | null; expiresAt: number } | null = null;

/** 协同子 Agent 默认模型取 models.json 的 policy.tiers.fast（当前为 DeepSeek），带 60 秒缓存；取不到时返回 null 由原有默认处理。 */
async function resolveFastDefaultModelId(): Promise<string | null> {
  if (fastModelIdCache && fastModelIdCache.expiresAt > Date.now()) return fastModelIdCache.value;
  try {
    const state = await invoke<{
      profiles?: Array<{ id: string; label?: string; provider?: string }>;
      policy?: { tiers?: { fast?: string } };
    }>("models_get_state");
    const fastId = state?.policy?.tiers?.fast?.trim();
    const direct = fastId ? state?.profiles?.find((p) => p.id === fastId)?.id : undefined;
    const value = direct ?? pickProfileModelIdForKey(state?.profiles ?? [], "deepseek", [fastId]);
    fastModelIdCache = { value: value ?? null, expiresAt: Date.now() + 60_000 };
    return value ?? null;
  } catch {
    return null;
  }
}

export function useCollabWorkflow(args: UseCollabWorkflowArgs) {
  const argsRef = useRef(args);
  argsRef.current = args;

  const runner = useMemo(
    () =>
      new CollabRunner(
        {
          runPlanner: (a) =>
            invoke<CollabPlan>("collab_run_planner", {
              runId: a.runId,
              objective: a.objective,
              projectRoot: a.projectRoot,
              maxSubtasks: a.maxSubtasks,
            }),
          runReviewer: (a) =>
            invoke<CollabReview>("collab_run_reviewer", {
              runId: a.runId,
              executorModelId: a.executorModelId,
              input: a.input,
            }),
          steerDecide: (a) =>
            invoke("collab_steer_decide", {
              runId: a.runId,
              input: {
                objective: a.objective,
                instruction: a.instruction,
                planSummary: a.planSummary,
                projectRoot: a.projectRoot,
                workers: a.workers,
                allowedTaskIds: a.allowedTaskIds,
                recentDialog: a.recentDialog ?? "",
              },
            }),
          getSessionUsage: (sessionPath, projectPath) =>
            invoke<SessionUsage>("collab_get_session_usage", { sessionPath, projectPath }),
          syncIntegrationWorktree: async (a) => {
            const r = await invoke<{
              integrationPath: string;
              baseRef?: string;
              hasConflicts: boolean;
              conflictFiles?: string[];
              summary: string;
            }>("worktree_sync_integration", {
              projectId: a.projectId,
              runId: a.runId,
              taskIds: a.taskIds,
              finalizeOnly: a.finalizeOnly,
            });
            return {
              integrationPath: r.integrationPath,
              baseRef: r.baseRef,
              hasConflicts: r.hasConflicts,
              conflictFiles: r.conflictFiles ?? [],
              summary: r.summary,
            };
          },
          prepareConflictResolve: async (a) => {
            const r = await invoke<{
              resolvePath: string;
              branch: string;
              baseCommit: string;
              conflictFiles?: string[];
              backupDir: string;
              summary: string;
            }>("worktree_prepare_conflict_resolve", {
              projectId: a.projectId,
              runId: a.runId,
              taskIds: a.taskIds,
              integrationPath: a.integrationPath ?? null,
            });
            return {
              resolvePath: r.resolvePath,
              branch: r.branch,
              baseCommit: r.baseCommit,
              conflictFiles: r.conflictFiles ?? [],
              backupDir: r.backupDir,
              summary: r.summary,
            };
          },
          finalizeConflictResolve: async (a) => {
            const r = await invoke<{
              ok: boolean;
              landedFiles?: string[];
              summary: string;
              reason?: string | null;
            }>("worktree_finalize_conflict_resolve", {
              projectId: a.projectId,
              runId: a.runId,
              resolvePath: a.resolvePath,
              baseCommit: a.baseCommit,
              verifyCommand: a.verifyCommand ?? null,
              allowVerify: a.allowVerify,
            });
            return {
              ok: Boolean(r.ok),
              landedFiles: r.landedFiles ?? [],
              summary: r.summary,
              reason: r.reason ?? null,
            };
          },
          getTaskProgressSignals: (taskIds) =>
            invoke<Array<{ taskId: string; sessionBytes: number; sessionMtimeMs: number }>>("collab_task_progress_signals", {
              taskIds,
            }),
          resolveModelIdForKey: async (targetKey) => {
            try {
              const state = await invoke<{
                profiles?: Array<{ id: string; label?: string; provider?: string }>;
                policy?: { tiers?: { fast?: string; standard?: string; deep?: string } };
              }>("models_get_state");
              return pickProfileModelIdForKey(state?.profiles ?? [], targetKey, [
                state?.policy?.tiers?.fast,
                state?.policy?.tiers?.standard,
              ]);
            } catch {
              return null;
            }
          },
          saveRun: async (run) => {
            await invoke("collab_save_run", { run });
          },
        },
        {
          getTasks: () => argsRef.current.tasks,
          getProjects: () => argsRef.current.projects,
          submitNewTask: async (input) => {
            // C：协同子 Agent 默认走 fast 档（DeepSeek），仅当调用方/用户显式指定了 modelId 时才沿用指定模型
            const modelId = input.modelId ?? (await resolveFastDefaultModelId());
            return argsRef.current.submitNewTask({ ...input, modelId });
          },
          resumeTaskWithPrompt: (task, prompt) => argsRef.current.resumeTaskWithPrompt(task, prompt),
          sendFollowUpToExecutor: async (task, prompt) => {
            const latest = argsRef.current.tasks.find((t) => t.id === task.id) ?? task;
            if (latest.status === "input_required" || latest.status === "running" || latest.status === "pending") return false;
            // 活着且空闲/待查看的原 PTY：直接 bracketed paste 进原进程（保留上下文与终端缓冲，不重启会话）
            if (latest.status === "idle" || latest.status === "awaiting_review") {
              const activeIds = await invoke<string[]>("get_active_task_ids").then((v) => v, () => [] as string[]);
              if (activeIds.includes(task.id)) {
                const okPaste = await invoke("send_input", { taskId: task.id, data: buildBracketedPaste(prompt) }).then(
                  () => true,
                  () => false,
                );
                if (!okPaste) return false;
                await new Promise<void>((resolve) => setTimeout(resolve, PASTE_ENTER_DELAY_MS));
                const nowT = argsRef.current.tasks.find((t) => t.id === task.id);
                if (nowT?.status === "input_required" || nowT?.status === "running") return false; // 粘贴与回车之间状态变化：绝不代按回车
                await invoke("send_input", { taskId: task.id, data: "\r" });
                return true;
              }
            }
            // 进程已退出/休眠（done/interrupted 等）：走 --resume + initialPrompt 唤醒续聊
            return argsRef.current.resumeTaskWithPrompt(task, prompt);
          },
          restartTaskWithModel: async (task, prompt, targetModelId) => {
            const project = argsRef.current.projects.find((p) => p.id === task.projectId);
            if (!project) return { ok: false, error: "找不到任务所属项目" };
            markExternalSessionRestart(task.id);
            // 用 reset_task_process（而非 cancel_task）停旧 PTY：先摘句柄再 kill，不会触发 cancelled 状态事件或清附件，
            // 配合后端 spawn_exit_monitor 的 Arc::ptr_eq 校验，旧进程退出绝不会误清新会话句柄。
            try {
              await invoke("reset_task_process", { taskId: task.id });
            } catch {
              /* 无活进程时 reset 也安全，继续尝试 resume */
            }
            await new Promise<void>((resolve) => setTimeout(resolve, 600));
            const modelId = targetModelId?.trim() || task.modelId || undefined;
            const nextTask: Task = {
              ...task,
              modelId,
              modelTier: targetModelId && modelId !== task.modelId ? undefined : task.modelTier,
            };
            const ok = await argsRef.current.resumeTaskWithPrompt(nextTask, prompt);
            return { ok, modelId, ...(ok ? {} : { error: "新会话启动未就绪（15 秒超时或终端未挂载）" }) };
          },
          compactTaskContext: async (task) => {
            if (task.agent !== "claude") return false;
            const latest = argsRef.current.tasks.find((t) => t.id === task.id) ?? task;
            if (latest.status !== "idle" && latest.status !== "awaiting_review") return false;
            const activeIds = await invoke<string[]>("get_active_task_ids").then((v) => v, () => [] as string[]);
            if (!activeIds.includes(task.id)) return false;
            try {
              await invoke("send_input", { taskId: task.id, data: buildBracketedPaste("/compact") });
              await new Promise<void>((resolve) => setTimeout(resolve, PASTE_ENTER_DELAY_MS));
              const nowT = argsRef.current.tasks.find((t) => t.id === task.id);
              if (nowT?.status === "input_required" || nowT?.status === "running") return false;
              await invoke("send_input", { taskId: task.id, data: "\r" });
              // 等待 compact 完成：先给 3s 让 CLI 切到 running，之后每 1s 轮询回 idle/awaiting_review（最长约 45s 封顶）
              await new Promise<void>((resolve) => setTimeout(resolve, 3000));
              const deadline = Date.now() + 42_000;
              while (Date.now() < deadline) {
                const st = argsRef.current.tasks.find((t) => t.id === task.id)?.status;
                if (st !== "running" && st !== "pending") return true;
                await new Promise<void>((resolve) => setTimeout(resolve, 1000));
              }
              return true;
            } catch {
              return false;
            }
          },
          mergeWorktreesToWorkspace: (a) =>
            argsRef.current.mergeWorktreesToWorkspace
              ? argsRef.current.mergeWorktreesToWorkspace(a)
              : Promise.resolve({ summary: "" }),
          cleanupUselessWorktrees: (a) =>
            argsRef.current.cleanupUselessWorktrees
              ? argsRef.current.cleanupUselessWorktrees(a)
              : Promise.resolve({ cleanedTaskIds: [] }),
          interruptTask: async (task) => {
            await invoke("send_input", { taskId: task.id, data: "\x1b" });
          },
          getLatestReplyExcerpt: async (task) => {
            const sp = taskSessionPath(task);
            if (!sp) return "";
            try {
              const msgs = await invoke<Array<{ role: string; content: Array<{ type: string; text?: string }> }>>(
                "read_session_messages",
                { sessionPath: sp },
              );
              for (let i = msgs.length - 1; i >= 0; i--) {
                if (msgs[i].role !== "assistant") continue;
                const text = msgs[i].content
                  .filter((c) => c.type === "text" && c.text)
                  .map((c) => c.text)
                  .join(" ")
                  .trim();
                if (text) return text.slice(0, 450);
              }
            } catch {
              /* 摘要读取失败不阻断总控裁决 */
            }
            return "";
          },
          notifyHumanNeeded: (reason, objective) => {
            void invoke<number>("remote_hub_notify_peers", {
              text: `【协同需要你确认】\n目标：${objective.slice(0, 80)}\n原因：${reason}\n请在飞流桌面查看处理（或在协同卡直接对总入口说下一步指示）。`,
            })
              .then((sent) => {
                // 只记录数量，不打印 chat_key / contextToken 等隐私字段
                if (sent === 0) console.warn("[collab] human-needed remote notify delivered to 0 peers");
              })
              .catch(() => {});
          },
          cancelTask: async (task) => {
            const project = argsRef.current.projects.find((p) => p.id === task.projectId);
            await invoke("cancel_task", {
              taskId: task.id,
              projectPath: task.worktreePath ?? project?.path ?? "",
            });
          },
        },
      ),
    [],
  );

  // 远程（微信/飞书）「给协同说…」指令：交给同一个 runner 总入口，处理完把回执发回原聊天
  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | null = null;
    try {
      const p = listen<{ instruction?: string; channel?: string; chatKey?: string }>("remote-hub:collab-steer", (ev) => {
        void dispatchRemoteCollabSteer(runner, ev.payload ?? {}, async (ch, ck, text, opts) => {
          await invoke("remote_hub_collab_steer_reply", {
            channel: ch,
            chatKey: ck,
            text,
            runId: opts?.runId ?? null,
            instruction: opts?.instruction ?? null,
          });
        }).catch(() => {});
      });
      void Promise.resolve(p)
        .then((fn) => {
          if (disposed) fn();
          else unlisten = fn;
        })
        .catch(() => {});
    } catch {
      // 测试环境无事件桥时静默跳过
    }
    return () => {
      disposed = true;
      if (unlisten) unlisten();
    };
  }, [runner]);

  const runs = useSyncExternalStore(runner.subscribe, runner.getSnapshot);

  const [confirmOpen, setConfirmOpen] = useState(false);
  const [confirmPrefill, setConfirmPrefill] = useState<{ prompt: string; projectIdHint?: string | null }>({
    prompt: "",
  });
  // 内嵌模式：默认全部展开（重启后自动显示进行中/暂停协同），仅记录用户手动按 X 收起的 runId；收起后在原位缩成一行内嵌小条，绝不悬浮遮挡输入框
  const [collapsedIds, setCollapsedIds] = useState<string[]>([]);

  // 首次挂载加载落盘历史（活跃编排中断的会被标为暂停待确认，绝不自动重拉 PTY）
  const [hydrated, setHydrated] = useState(false);
  const deferredAutoIdsRef = useRef<string[]>([]);
  useEffect(() => {
    let alive = true;
    invoke<CollabRunRecord[]>("collab_list_runs", { limit: 30 })
      .then((list) => {
        if (!alive) return;
        const records = Array.isArray(list) ? list : [];
        const ready = argsRef.current.autoResumeReady !== false;
        deferredAutoIdsRef.current = ready ? [] : collectAutoResumeRunIds(records);
        runner.hydrate(records, { autoResume: ready });
      })
      .catch(() => {})
      .finally(() => {
        if (alive) setHydrated(true);
      });
    return () => {
      alive = false;
    };
  }, [runner]);

  // App 启动任务恢复队列（resumeQueue 串行 --resume + 等终端安静）跑完后，再触发协同断点自动恢复
  useEffect(() => {
    if (args.autoResumeReady === false) return;
    const ids = deferredAutoIdsRef.current;
    if (ids.length === 0) return;
    deferredAutoIdsRef.current = [];
    for (const id of ids) {
      const cur = runner.getRun(id);
      if (!cur || cur.stage !== "paused") continue;
      runner.resumeRun(id, { auto: true });
    }
  }, [args.autoResumeReady, runner]);

  const openConfirm = (prompt = "", projectIdHint?: string | null) => {
    setConfirmPrefill({ prompt, projectIdHint: projectIdHint ?? null });
    setConfirmOpen(true);
  };

  const expandRun = (runId: string) => {
    setCollapsedIds((prev) => prev.filter((id) => id !== runId));
  };
  const collapseRun = (runId: string) => {
    setCollapsedIds((prev) => (prev.includes(runId) ? prev : [...prev, runId]));
  };

  const steerFromUser = useCallback((runId: string, instruction: string) => runner.steerFromUser(runId, instruction), [runner]);

  const startFromConfirm = (cfg: CollabStartConfig): string => {
    const id = runner.startRun(cfg);
    expandRun(id);
    setConfirmOpen(false);
    return id;
  };

  return {
    runs,
    hydrated,
    collapsedIds,
    expandRun,
    collapseRun,
    confirmOpen,
    setConfirmOpen,
    confirmPrefill,
    openConfirm,
    closeConfirm: () => setConfirmOpen(false),
    startFromConfirm,
    resumeRun: (runId: string, opts?: { skipPlanner?: boolean }) => {
      expandRun(runId);
      return runner.resumeRun(runId, opts);
    },
    pauseForUser: (runId: string) => runner.pauseForUser(runId),
    submitFollowUp: (runId: string, instruction: string) => runner.submitUserFollowUp(runId, instruction),
    steerFromUser,
    cancelRun: (runId: string) => void runner.cancelRun(runId),
    finishRunNow: (runId: string) => runner.finishRunNow(runId),
    jumpToTask: (projectId: string, taskId: string) => argsRef.current.jumpToTask(projectId, taskId),
  };
}
