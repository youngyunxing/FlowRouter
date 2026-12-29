//! Dispatcher 决策数据结构（serde camelCase 与 `src/types.ts` 一一对应）。

use serde::{Deserialize, Serialize};

pub(crate) const ACT_CONTINUE: &str = "continue_active";
pub(crate) const ACT_RESUME: &str = "resume_inactive";
pub(crate) const ACT_FORK: &str = "fork";
pub(crate) const ACT_NEW: &str = "create_new";
pub(crate) const ACT_CLARIFY: &str = "clarify";
pub(crate) const ACT_COMMIT: &str = "commit_merge";
pub(crate) const ACT_STEER_COLLAB: &str = "steer_collab";

pub(crate) const VALID_ACTIONS: [&str; 7] =
    [ACT_CONTINUE, ACT_RESUME, ACT_FORK, ACT_NEW, ACT_CLARIFY, ACT_COMMIT, ACT_STEER_COLLAB];

/// `routing.executed` 来源标签（与前端 `ExecutionOrigin` 联合类型一致，catalog 共用本表校验）：
/// - `route_llm`：本轮 `dispatcher_decide` 决策（含确认后执行、远程预决策）；
/// - `followup_direct`：统一会话「回复继续处理」`followUpOnTask` 绕过 LLM 的定向追问；
/// - `queue_drain`：排队项在排空阶段的投递/关单事件（同一 requestId 入队时可能已有一条 `queued`）。
pub(crate) const ORIGIN_ROUTE_LLM: &str = "route_llm";
pub(crate) const ORIGIN_FOLLOWUP_DIRECT: &str = "followup_direct";
pub(crate) const ORIGIN_QUEUE_DRAIN: &str = "queue_drain";
pub(crate) const VALID_EXECUTION_ORIGINS: [&str; 3] =
    [ORIGIN_ROUTE_LLM, ORIGIN_FOLLOWUP_DIRECT, ORIGIN_QUEUE_DRAIN];

#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct DispatchRequest {
    #[serde(default)]
    pub request_id: Option<String>,
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub project_id_hint: Option<String>,
    /// 来源渠道（"desktop" / "wechat" / "feishu"），缺省按桌面处理；用于路由审计遥测与远程默认落点项目
    #[serde(default)]
    pub channel: Option<String>,
    /// 本聊天「上一条」上下文（由调用方按聊天隔离提供，仅窗口期内用于 LLM 判断承接上一条还是新话题）
    #[serde(default)]
    pub followup_context: Option<DispatchFollowupContext>,
}

#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DispatchFollowupContext {
    #[serde(default)]
    pub last_prompt: String,
    #[serde(default)]
    pub last_task_id: Option<String>,
    #[serde(default)]
    pub last_task_title: String,
    #[serde(default)]
    pub elapsed_ms: i64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RouteCandidate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    pub score: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RouteDecision {
    pub request_id: String,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    pub confidence: f64,
    pub reason: String,
    pub candidates: Vec<RouteCandidate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub difficulty: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk: Option<String>,
    pub auto_execute: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_reason: Option<String>,
    /// 剥离 `/new`、`/fast`、`@项目`、`#会话` 等路由指令后的干净需求文本（前端执行时写入 PTY / 新建任务用，
    /// 避免 `/fast` 等被 Claude TUI 当成自身斜杠命令执行）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clean_prompt: Option<String>,
    /// 驻留总控判断的工作流模式："single" 单会话 / "collab" 多模型协同
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<String>,
    /// 用户是否明确指定了模型（驻留总控给出 modelTier/modelId 时为 true；策略自动选档为 false/None）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explicit_model: Option<bool>,
    /// action = steer_collab 时选中的协同 runId（必须是当前有效协同列表中的 id）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collab_run_id: Option<String>,
}
