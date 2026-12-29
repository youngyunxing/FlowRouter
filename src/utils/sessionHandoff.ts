import type { Task } from "../types";
import { classifyTargetForContinue } from "./dispatchExec";

/** 会话 JSONL 超过 24MB（对应建议 >20MB 提前接管）且满足安全恢复条件时，续聊自动「总结并分叉新会话」。 */
export const SESSION_AUTO_HANDOFF_BYTES = 24 * 1024 * 1024;

/**
 * 纯函数：是否应在本次续聊时把超长会话自动总结并切到新任务会话继续。
 * 安全边界（任一不满足都不自动切）：
 * - 仅 Claude agent 且有 `claudeSessionId` 的非删除任务；
 * - 必须是「即将全新拉起进程」的 `resume` 分类（复用 `classifyTargetForContinue`：done/failed/interrupted 无活进程或 processAlive=false），
 *   绝不切仍在 `running`/`pending`/`input_required` 或活 PTY 正在复用的会话；
 * - 不在活跃隔离 worktree 里跨任务分叉（`worktreePath` 存在且 `worktreeDiscarded !== true` 时不切）；
 * - 会话文件体积 ≥ `SESSION_AUTO_HANDOFF_BYTES`。
 */
export function shouldAutoHandoffOversizedTask(task: Task, sessionBytes: number): boolean {
  if (task.agent !== "claude" || !task.claudeSessionId || task.deleted || task.status === "cancelled") return false;
  if (task.worktreePath && task.worktreeDiscarded !== true) return false;
  if (classifyTargetForContinue(task) !== "resume") return false;
  return sessionBytes >= SESSION_AUTO_HANDOFF_BYTES;
}

/** 自动交接说明（作为 `buildHandoffPrompt` 的 note，拼在 <上下文> 之后，指引新会话直接执行本轮新需求）。 */
export function buildOversizedHandoffNote(sessionBytes: number, userPrompt: string): string {
  const mb = (sessionBytes / (1024 * 1024)).toFixed(1);
  return [
    `原会话记录文件已达 ${mb}MB，为避免超长历史每次加载与压缩拖慢速度，已自动把旧会话上下文压缩为以上摘要并切到新会话继续（原任务与原始会话 JSONL 完整保留可查，未删一字）。`,
    "请先读懂以上交接摘要承接上下文，不要重复执行摘要中已经完成的工作，也不要只回复接手计划。",
    "",
    "【用户本轮新需求 — 请立即开始执行】",
    userPrompt,
  ].join("\n");
}
