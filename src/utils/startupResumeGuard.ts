/**
 * 启动串行恢复队列（App.tsx init 里的 resumeQueue）与会话级外部重启之间的互斥标记。
 * 协同编排器/其他通道对某任务做了外部重启后，启动恢复队列即使晚几分钟才轮到该任务，
 * 也绝不再用启动时的旧 modelId / 旧闭包 prompt 去 --resume 覆盖新会话（否则刚切到 DeepSeek 又被切回 Kimi 撞 429）。
 */
const externallyRestartedIds = new Set<string>();

export function markExternalSessionRestart(taskId: string): void {
  if (taskId) externallyRestartedIds.add(taskId);
}

export function shouldSkipStartupResume(taskId: string): boolean {
  return externallyRestartedIds.has(taskId);
}

/** 仅测试清理用 */
export function clearStartupResumeGuard(): void {
  externallyRestartedIds.clear();
}
