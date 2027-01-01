//! 远程统一入口中枢（`docs/dispatcher-prd.md` §9.0）：飞书直连统一入口「只对接这一个地方」（微信通道已于 2027-01-01 按用户拍板移除）。
//! - 入站统一走 `handle_incoming` → `dispatcher_decide`（统一入口）→ emit `remote-hub:execute` 给前端 `DispatchExecutor`；
//! - 执行结果经 `remote_hub_execution_result` 回报，按 `taskId` FIFO 登记期望回复；目标会话 `Stop` 后把回复发回原渠道；
//! - 纯文字远程权限审批（Allow `\r` / AllowAll `\x1b[B\r` / Deny ESC 温和取消），仅对「当前聊天推过权限提醒、且权限框此刻仍在屏幕上」的任务写 PTY；
//! - 全部状态与附件 0700/0600 私有存储，`parking_lot::MutexGuard` 绝不跨 `.await`。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager};

use crate::autonomy::store::{ensure_private_dir, ensure_private_file, read_json_from, truncate_chars, write_json_atomic};
use crate::dispatcher::types::DispatchRequest;

const MAX_PENDING_REPLIES: usize = 200;
const PENDING_REPLY_SLOW_MS: i64 = 15 * 60 * 1000;
const PENDING_REPLY_HARD_TIMEOUT_MS: i64 = 2 * 60 * 60 * 1000;
/// 绝对上限 6 小时：无论中途如何活跃，总时长超过 6h 仍未完成的期望一律清理，防无限延期。
const PENDING_REPLY_ABSOLUTE_TIMEOUT_MS: i64 = 6 * 60 * 60 * 1000;
const PENDING_ACTIVITY_TOUCH_THROTTLE_MS: i64 = 60 * 1000;
/// 启动后会话恢复（--resume 拉起 PTY、落暂态 idle、等待首条 UserPromptSubmit）需要数秒到数十秒：
/// 宽限期内只做 2h 硬超时与 15min 慢任务提醒，不做「非运行态满 15min」孤儿清理与僵尸审批结算，
/// 防止恢复窗口误删 pendingReplies 并关掉统一会话卡片，导致后续真正完成时回复无处可发。
const STARTUP_ORPHAN_GRACE_SECS: u64 = 60;
static BOOT_INSTANT: OnceLock<std::time::Instant> = OnceLock::new();

fn startup_orphan_grace_elapsed() -> bool {
    BOOT_INSTANT
        .get()
        .map(|t| t.elapsed() >= std::time::Duration::from_secs(STARTUP_ORPHAN_GRACE_SECS))
        .unwrap_or(false)
}
const CLARIFY_TTL_MS: i64 = 10 * 60 * 1000;
const OWNER_BIND_TTL_MS: i64 = 10 * 60 * 1000;
const PERM_PEER_RECENT_MS: i64 = 30 * 60 * 1000;
const PERM_NOTIFY_DEDUP_MS: i64 = 10 * 60 * 1000;
const PERM_PUSH_TTL_MS: i64 = 2 * 60 * 60 * 1000;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RemotePeer {
    pub channel: String,
    pub chat_key: String,
    pub updated_at: i64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PendingReply {
    pub id: String,
    pub channel: String,
    pub chat_key: String,
    pub task_id: String,
    pub project_id: String,
    pub user_text: String,
    pub created_at: i64,
    #[serde(default)]
    pub slow_notified: bool,
    /// 最近一次用户提交输入或工具执行成功的时间（无活动超时的计龄基准）；旧记录缺省回落 `created_at`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_activity_at: Option<i64>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PendingClarify {
    pub channel: String,
    pub chat_key: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    pub created_at: i64,
    /// 澄清/硬门暂存期间保留已下载的图片本地路径，用户补充或回「新建」时自动随新指令一起带给 Claude
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub image_paths: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RemoteHubState {
    #[serde(default)]
    pub peers: Vec<RemotePeer>,
    #[serde(default)]
    pub pending_replies: Vec<PendingReply>,
    #[serde(default)]
    pub perm_notified: BTreeMap<String, i64>,
    #[serde(default)]
    pub pending_clarifies: Vec<PendingClarify>,
    /// 首次配置本人白名单绑定窗口：channel（"feishu"）→ 过期时间戳(ms)；窗口内首条私聊/本人消息自动写入白名单并消费一次
    #[serde(default)]
    pub owner_bind_windows: BTreeMap<String, i64>,
    /// 持久化每个任务的 attention kind（permission_prompt / elicitation_dialog），重启后仍不丢「提问不能批」信息
    #[serde(default)]
    pub attention_kinds: BTreeMap<String, String>,
    /// 给具体 (channel, chatKey) 推送过的权限审批记录：远程「允许/拒绝」只允许操作绑定的任务，绝不跨聊天/跨会话乱写
    #[serde(default)]
    pub perm_pushes: Vec<PermPushEntry>,
    /// 每个 (channel, chatKey) 最近一次成功交互上下文（key 见 last_turn_key）：远程无按钮「连续追问 vs 新需求」自动判断依据
    #[serde(default)]
    pub last_turns: BTreeMap<String, RemoteLastTurn>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RemoteLastTurn {
    pub prompt: String,
    #[serde(default)]
    pub task_id: Option<String>,
    #[serde(default)]
    pub collab_run_id: Option<String>,
    pub ts: i64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PermPushEntry {
    pub task_id: String,
    pub channel: String,
    pub chat_key: String,
    pub kind: String,
    pub notified_at: i64,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct RemoteExecutionReport {
    pub channel: String,
    pub chat_key: String,
    #[serde(default)]
    pub user_text: String,
    pub status: String,
    #[serde(default)]
    pub target_task_id: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub queue_position: Option<usize>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PermIntent {
    Allow,
    AllowAll,
    Deny,
}

pub(crate) fn parse_perm_intent(text: &str) -> Option<PermIntent> {
    let mut s = text.trim().to_lowercase();
    // 去掉开头群聊 @提及 片段
    while s.starts_with('@') {
        if let Some(sp) = s.find(char::is_whitespace) {
            s = s[sp..].trim().to_string();
        } else {
            return None;
        }
    }
    let trimmed: String = s.chars().filter(|c| !c.is_whitespace() && !matches!(c, '。' | '.' | '!' | '！' | '?' | '？' | ',' | '，' | '~')).collect();
    if trimmed.is_empty() {
        return None;
    }
    if matches!(trimmed.as_str(), "全部允许" | "允许所有" | "允许全部" | "所有允许" | "全部同意" | "allowall") {
        return Some(PermIntent::AllowAll);
    }
    // 收紧为无歧义审批动词：去掉「好/好的/是/可以/n/no/取消」等日常口语，避免有任务挂起时随口一句「好」被吞去按终端
    if matches!(trimmed.as_str(), "拒绝" | "不允许" | "不同意" | "拒绝本次" | "拒绝执行" | "deny" | "reject") {
        return Some(PermIntent::Deny);
    }
    if matches!(trimmed.as_str(), "允许" | "允许执行" | "允许本次" | "同意" | "批准" | "批准本次" | "allow" | "approve" | "yes") {
        return Some(PermIntent::Allow);
    }
    None
}

/// 纯函数：识别微信/飞书发给「协同总入口」的显式指令前缀（`给协同说 …` / `/collab …` / `/c …`）。
/// 普通编程需求、`/clear` 等非匹配词一律返回 None，绝不误抢正常路由。
pub(crate) fn parse_collab_steer_input(text: &str) -> Option<String> {
    let t = text.trim();
    for prefix in ["/collab", "/c"] {
        if t == prefix {
            return Some(String::new());
        }
        if let Some(rest) = t.strip_prefix(prefix) {
            if rest.chars().next().map(|c| c.is_whitespace()).unwrap_or(false) {
                return Some(rest.trim().to_string());
            }
        }
    }
    if let Some(rest) = t.strip_prefix("给协同说") {
        return Some(rest.trim_start_matches([' ', '：', ':']).trim().to_string());
    }
    None
}

pub(crate) fn build_image_note(_channel: &str, image_paths: &[String]) -> String {
    if image_paths.is_empty() {
        return String::new();
    }
    let src = "飞书";
    format!(
        "\n\n[用户从{src}发来的图片已保存为本地文件，请用 Read 工具查看图片内容后再回答：{}]",
        image_paths.join(", ")
    )
}

pub(crate) const ROUTE_IMAGE_HINT_PREFIX: &str = "\n[附本地图片：";

/// 纯函数：合并新旧图片路径（保持顺序去重，最多 8 张），澄清合并时不丢先发的图。
pub(crate) fn merge_image_paths(existing: &[String], new_paths: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for p in existing.iter().chain(new_paths.iter()) {
        let t = p.trim();
        if !t.is_empty() && !out.iter().any(|x| x == t) {
            out.push(t.to_string());
        }
    }
    out.truncate(8);
    out
}

/// 纯函数：从路由 clean_prompt 中去掉仅给路由看的 `[附本地图片：...]` 提示行，避免与正式执行图片说明重复。
pub(crate) fn strip_route_image_hint(clean: &str) -> String {
    match clean.find(ROUTE_IMAGE_HINT_PREFIX) {
        Some(idx) => clean[..idx].trim_end().to_string(),
        None => clean.to_string(),
    }
}

/// 纯函数：按 taskId FIFO 取出最早一条期望回复（绝不把先完成的会话回复错配给后排需求）。
pub(crate) fn pop_fifo_pending_for_task(pending: &mut Vec<PendingReply>, task_id: &str) -> Option<PendingReply> {
    let idx = pending
        .iter()
        .enumerate()
        .filter(|(_, p)| p.task_id == task_id)
        .map(|(i, _)| i)
        .min_by_key(|i| (pending[*i].created_at, pending[*i].id.clone()))?;
    Some(pending.remove(idx))
}

/// 纯函数：仅在 prompt 真正下发到 PTY / resume 启动成功（`status == "sent"`）且带 taskId 时登记期望回复。
/// `queued` 只是前端队列排队中，此时登记会把前一条正在跑的轮次回复错发给后排需求。
fn last_turn_key(channel: &str, chat_key: &str) -> String {
    format!("{channel}\n{chat_key}")
}

/// 纯函数：写入/滚动本聊天的最近一次任务会话交互（供下一条无按钮追问判关联；24h 清理、最多 500 聊天防膨胀）。
pub(crate) fn record_task_turn_in(st: &mut RemoteHubState, channel: &str, chat_key: &str, prompt: &str, task_id: &str, now: i64) {
    let p = prompt.trim();
    if p.is_empty() || task_id.trim().is_empty() || channel.trim().is_empty() || chat_key.trim().is_empty() {
        return;
    }
    st.last_turns.insert(
        last_turn_key(channel, chat_key),
        RemoteLastTurn {
            prompt: truncate_chars(p, 500).0,
            task_id: Some(task_id.trim().to_string()),
            collab_run_id: None,
            ts: now,
        },
    );
    prune_last_turns(st, now);
}

/// 纯函数：写入本聊天的协同总控交互上下文（显式 `给协同说` 或自动分拣到协同追问后调用）。
pub(crate) fn record_collab_turn_in(st: &mut RemoteHubState, channel: &str, chat_key: &str, prompt: &str, collab_run_id: Option<&str>, now: i64) {
    let p = prompt.trim();
    if p.is_empty() || channel.trim().is_empty() || chat_key.trim().is_empty() {
        return;
    }
    st.last_turns.insert(
        last_turn_key(channel, chat_key),
        RemoteLastTurn {
            prompt: truncate_chars(p, 500).0,
            task_id: None,
            collab_run_id: collab_run_id.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
            ts: now,
        },
    );
    prune_last_turns(st, now);
}

fn prune_last_turns(st: &mut RemoteHubState, now: i64) {
    st.last_turns.retain(|_, v| now.saturating_sub(v.ts) <= 86_400_000);
    if st.last_turns.len() >= 500 {
        let mut by_ts: Vec<(String, i64)> = st.last_turns.iter().map(|(k, v)| (k.clone(), v.ts)).collect();
        by_ts.sort_by_key(|(_, ts)| *ts);
        let remove_n = by_ts.len().saturating_sub(499);
        for (k, _) in by_ts.into_iter().take(remove_n) {
            st.last_turns.remove(&k);
        }
    }
}

pub(crate) fn apply_report_to_state(st: &mut RemoteHubState, report: &RemoteExecutionReport, now: i64) -> Option<PendingReply> {
    if report.status == "sent" || report.status == "queued" {
        if let Some(tid) = report.target_task_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            record_task_turn_in(st, &report.channel, &report.chat_key, &report.user_text, tid, now);
        }
    }
    if report.status != "sent" {
        return None;
    }
    let task_id = report.target_task_id.as_deref().map(str::trim).filter(|s| !s.is_empty())?.to_string();
    let item = PendingReply {
        id: format!("rp_{}", uuid::Uuid::new_v4().simple()),
        channel: report.channel.clone(),
        chat_key: report.chat_key.clone(),
        task_id,
        project_id: report.project_id.clone().unwrap_or_default(),
        user_text: report.user_text.clone(),
        created_at: now,
        slow_notified: false,
        last_activity_at: Some(now),
    };
    st.pending_replies.push(item.clone());
    Some(item)
}

/// 纯函数：按 `(channel, chat_key)` 取走本聊天的待澄清项并清理过期项，绝不误清其他聊天。
pub(crate) fn take_peer_clarify(st: &mut RemoteHubState, channel: &str, chat_key: &str, now: i64) -> Option<PendingClarify> {
    let found = st
        .pending_clarifies
        .iter()
        .find(|pc| pc.channel == channel && pc.chat_key == chat_key && now.saturating_sub(pc.created_at) < CLARIFY_TTL_MS)
        .cloned();
    st.pending_clarifies.retain(|pc| pc.channel != channel || pc.chat_key != chat_key);
    found
}

pub(crate) fn upsert_peer_clarify(st: &mut RemoteHubState, pc: PendingClarify) {
    st.pending_clarifies.retain(|x| x.channel != pc.channel || x.chat_key != pc.chat_key);
    st.pending_clarifies.push(pc);
}

/// 纯函数：未自动下发时是否把该条 prompt 暂存为 `pending_clarifies` 供下一条合并。
/// `ambiguous_tiny_input`（如单发 `"1"`）在无附带图片时不暂存——否则用户下一条真实需求会被拼成
/// `"1\n用户补充说明：<真实需求>"`，污染路由输入；有附带图片时仍暂存以保住图片路径。
pub(crate) fn should_save_pending_clarify(block_reason: Option<&str>, has_images: bool) -> bool {
    !(block_reason == Some("ambiguous_tiny_input") && !has_images)
}

/// 纯函数：给某 (channel, chatKey) 登记一次权限推送（仅 permission_prompt 调用方会调用）。
pub(crate) fn record_perm_push_in(st: &mut RemoteHubState, task_id: &str, channel: &str, chat_key: &str, kind: &str, now: i64) {
    st.perm_pushes.retain(|e| now.saturating_sub(e.notified_at) <= PERM_PUSH_TTL_MS);
    if let Some(e) = st.perm_pushes.iter_mut().find(|e| e.task_id == task_id && e.channel == channel && e.chat_key == chat_key) {
        e.notified_at = now;
        e.kind = kind.to_string();
    } else {
        st.perm_pushes.push(PermPushEntry {
            task_id: task_id.to_string(),
            channel: channel.to_string(),
            chat_key: chat_key.to_string(),
            kind: kind.to_string(),
            notified_at: now,
        });
    }
    if st.perm_pushes.len() > 100 {
        let excess = st.perm_pushes.len() - 100;
        st.perm_pushes.drain(0..excess);
    }
}

/// 纯函数：取当前聊天最近收到过权限推送的候选 taskId（按推送时间从新到旧，去重）。
pub(crate) fn peer_perm_candidate_tasks_in(st: &RemoteHubState, channel: &str, chat_key: &str, now: i64) -> Vec<String> {
    let mut items: Vec<&PermPushEntry> = st
        .perm_pushes
        .iter()
        .filter(|e| e.channel == channel && e.chat_key == chat_key && e.kind == "permission_prompt" && now.saturating_sub(e.notified_at) <= PERM_PUSH_TTL_MS)
        .collect();
    items.sort_by_key(|e| std::cmp::Reverse(e.notified_at));
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for e in items {
        if seen.insert(e.task_id.clone()) {
            out.push(e.task_id.clone());
        }
    }
    out
}

/// 纯函数：刷新某任务未完成期望的 `last_activity_at`（距上次刷新未满 `throttle_ms` 的不动），返回是否有变更。
pub(crate) fn touch_pending_reply_activity_in(
    st: &mut RemoteHubState,
    task_id: &str,
    now: i64,
    throttle_ms: i64,
) -> bool {
    if task_id.trim().is_empty() {
        return false;
    }
    let mut changed = false;
    for p in st.pending_replies.iter_mut().filter(|p| p.task_id == task_id) {
        let last = p.last_activity_at.unwrap_or(p.created_at);
        if now.saturating_sub(last) >= throttle_ms {
            p.last_activity_at = Some(now);
            changed = true;
        }
    }
    changed
}

/// 供 `event_watcher` 在 `UserPromptSubmit`/`PostToolUse` 调用：先只读预检，命中可刷新项才拿锁写盘（平时零写盘）。
pub(crate) fn touch_pending_reply_activity(task_id: &str) {
    if task_id.trim().is_empty() {
        return;
    }
    let now = chrono::Local::now().timestamp_millis();
    let needs_write = read_state().pending_replies.iter().any(|p| {
        p.task_id == task_id
            && now.saturating_sub(p.last_activity_at.unwrap_or(p.created_at)) >= PENDING_ACTIVITY_TOUCH_THROTTLE_MS
    });
    if !needs_write {
        return;
    }
    let _ = mutate_state(|st| touch_pending_reply_activity_in(st, task_id, now, PENDING_ACTIVITY_TOUCH_THROTTLE_MS));
}

/// 纯函数：超时治理（无活动时长 `idle_age` 按 `last_activity_at.unwrap_or(created_at)` 计；绝对时长 `abs_age` 按 `created_at` 计）。
/// - 双硬上限：`idle_age` 超 2h（2h 无任何输入/工具活动）或 `abs_age` 超 6h（绝对总时长上限）：一律过期清理并通知；
/// - 无活动满 15 分钟：若任务正在等你批权限（`input_required`）或处于回复在途（`awaiting_review`，Stop 已触发、
///   卡片回填与远程回传即将执行）则安静保留不打扰；若仍在 running 只推一次进度；
///   仅当宽限期结束（`allow_orphan_expire` 为 true）且已离开上述活跃/在途状态（如 `interrupted`/`done`）才清理孤儿期望并通知。
pub(crate) fn apply_timeout_rules(
    st: &mut RemoteHubState,
    now: i64,
    is_task_running: &dyn Fn(&str) -> bool,
    is_task_waiting_user: &dyn Fn(&str) -> bool,
    is_task_delivering_reply: &dyn Fn(&str) -> bool,
    allow_orphan_expire: bool,
) -> (Vec<PendingReply>, Vec<PendingReply>) {
    let mut expired = Vec::new();
    let mut slow = Vec::new();
    st.pending_replies.retain_mut(|p| {
        let idle_age = now.saturating_sub(p.last_activity_at.unwrap_or(p.created_at));
        let abs_age = now.saturating_sub(p.created_at);
        if idle_age > PENDING_REPLY_HARD_TIMEOUT_MS || abs_age > PENDING_REPLY_ABSOLUTE_TIMEOUT_MS {
            expired.push(p.clone());
            return false;
        }
        if idle_age > PENDING_REPLY_SLOW_MS {
            if is_task_waiting_user(&p.task_id) || is_task_delivering_reply(&p.task_id) {
                return true;
            }
            if is_task_running(&p.task_id) {
                if !p.slow_notified {
                    p.slow_notified = true;
                    slow.push(p.clone());
                }
                return true;
            }
            if !allow_orphan_expire {
                return true;
            }
            expired.push(p.clone());
            return false;
        }
        true
    });
    (expired, slow)
}

// ── 首次本人白名单绑定窗口（TOFU：首次使用锁定第一个私聊用户，窗口 10min、只可消费一次） ──

pub(crate) fn open_bind_window_in(st: &mut RemoteHubState, channel: &str, now: i64) {
    st.owner_bind_windows.retain(|_, exp| *exp > now);
    st.owner_bind_windows.insert(channel.to_string(), now.saturating_add(OWNER_BIND_TTL_MS));
}

pub(crate) fn clear_bind_window_in(st: &mut RemoteHubState, channel: &str) {
    st.owner_bind_windows.remove(channel);
}

pub(crate) fn consume_bind_window_in(st: &mut RemoteHubState, channel: &str, now: i64) -> bool {
    let valid = st.owner_bind_windows.get(channel).map(|exp| *exp > now).unwrap_or(false);
    st.owner_bind_windows.retain(|_, exp| *exp > now);
    if valid {
        st.owner_bind_windows.remove(channel);
    }
    valid
}

pub(crate) fn start_owner_bind_window(channel: &str) {
    let now = chrono::Local::now().timestamp_millis();
    let _ = mutate_state(|st| open_bind_window_in(st, channel, now));
}

pub(crate) fn clear_owner_bind_window(channel: &str) {
    let _ = mutate_state(|st| clear_bind_window_in(st, channel));
}

/// 原子消费一次绑定窗口（内部持短锁完成读+删+写，不跨 await；调用方不得在持有自身 rt 锁时调用）。
pub(crate) fn consume_owner_bind_window(channel: &str) -> bool {
    let now = chrono::Local::now().timestamp_millis();
    mutate_state(|st| consume_bind_window_in(st, channel, now)).unwrap_or(false)
}

fn state_lock() -> &'static Mutex<()> {
    static L: OnceLock<Mutex<()>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(()))
}

fn hub_dir() -> Result<PathBuf, String> {
    let home = crate::platform::home_dir().ok_or_else(|| "no home dir".to_string())?;
    let dir = home.join(".nezha").join("remote-hub");
    ensure_private_dir(&dir)?;
    Ok(dir)
}

// ── 任务 → 远程来源聊天映射（供会话内 `flow-tool` 按 NEZHA_TASK_ID 原路发图/文件回触发聊天） ──

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TaskOriginEntry {
    pub channel: String,
    pub chat_key: String,
    pub updated_at: i64,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
struct TaskOriginFile {
    #[serde(default = "one_v")]
    version: u32,
    #[serde(default)]
    items: BTreeMap<String, TaskOriginEntry>,
}

fn one_v() -> u32 {
    1
}

fn task_origin_lock() -> &'static Mutex<()> {
    static L: OnceLock<Mutex<()>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(()))
}

fn upsert_task_origin_in(items: &mut BTreeMap<String, TaskOriginEntry>, task_id: &str, entry: TaskOriginEntry) {
    items.insert(task_id.to_string(), entry);
    while items.len() > 500 {
        // 移除最旧的一条
        let oldest_key = items
            .iter()
            .min_by_key(|(_, v)| v.updated_at)
            .map(|(k, _)| k.clone());
        if let Some(k) = oldest_key {
            items.remove(&k);
        } else {
            break;
        }
    }
}

fn record_task_origin(task_id: &str, channel: &str, chat_key: &str) {
    if task_id.trim().is_empty() || channel.trim().is_empty() || chat_key.trim().is_empty() {
        return;
    }
    let _guard = task_origin_lock().lock();
    let Ok(dir) = hub_dir() else { return };
    let path = dir.join("task-origins.json");
    let mut f: TaskOriginFile = read_json_from(&path, TaskOriginFile { version: 1, items: BTreeMap::new() });
    upsert_task_origin_in(
        &mut f.items,
        task_id,
        TaskOriginEntry {
            channel: channel.to_string(),
            chat_key: chat_key.to_string(),
            updated_at: chrono::Local::now().timestamp_millis(),
        },
    );
    if write_json_atomic(&path, &f).is_ok() {
        let _ = ensure_private_file(&path);
    }
}

/// 供 `flow-tool` 查询：按环境变量 `NEZHA_TASK_ID` 找到该会话最近关联的远程来源 `(channel, chatKey)`。
pub(crate) fn lookup_task_origin_for_env(task_id: &str) -> Option<(String, String)> {
    if task_id.trim().is_empty() {
        return None;
    }
    let _guard = task_origin_lock().lock();
    let dir = hub_dir().ok()?;
    let f: TaskOriginFile = read_json_from(&dir.join("task-origins.json"), TaskOriginFile { version: 1, items: BTreeMap::new() });
    f.items.get(task_id).filter(|e| e.channel == "feishu").map(|e| (e.channel.clone(), e.chat_key.clone()))
}

fn mutate_state<T, F: FnOnce(&mut RemoteHubState) -> T>(f: F) -> Result<T, String> {
    let _guard = state_lock().lock();
    let dir = hub_dir()?;
    let path = dir.join("state.json");
    let mut st: RemoteHubState = read_json_from(&path, RemoteHubState::default());
    prune_retired_remote_channel_entries(&mut st);
    let out = f(&mut st);
    if st.pending_replies.len() > MAX_PENDING_REPLIES {
        let excess = st.pending_replies.len() - MAX_PENDING_REPLIES;
        st.pending_replies.drain(0..excess);
    }
    write_json_atomic(&path, &st)?;
    ensure_private_file(&path)?;
    Ok(out)
}

fn read_state() -> RemoteHubState {
    let mut st = hub_dir().map(|d| read_json_from(&d.join("state.json"), RemoteHubState::default())).unwrap_or_default();
    prune_retired_remote_channel_entries(&mut st);
    st
}

/// 清理已下线微信渠道遗留的绑定聊天、待回传回复、澄清暂存、权限推送与绑定窗口（一次性迁移，不落回磁盘）。
fn prune_retired_remote_channel_entries(st: &mut RemoteHubState) {
    st.peers.retain(|p| p.channel == "feishu");
    st.pending_replies.retain(|p| p.channel == "feishu");
    st.pending_clarifies.retain(|p| p.channel == "feishu");
    st.perm_pushes.retain(|p| p.channel == "feishu");
    st.last_turns.retain(|k, _| !k.starts_with("wechat\n"));
    st.owner_bind_windows.remove("wechat");
}

fn save_attachments_dir() -> Result<PathBuf, String> {
    let dir = hub_dir()?.join("attachments");
    ensure_private_dir(&dir)?;
    Ok(dir)
}

fn detect_image_ext(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "jpg"
    } else if bytes.starts_with(b"GIF8") {
        "gif"
    } else {
        "png"
    }
}

pub(crate) async fn send_remote_text(channel: &str, chat_key: &str, text: &str) -> Result<(), String> {
    if text.trim().is_empty() {
        return Ok(());
    }
    match channel {
        "feishu" => crate::feishu::send_feishu_text_for_hub(chat_key, text).await,
        _ => Err(format!("未知或不支持的远程渠道 {channel}")),
    }
}

fn upsert_peer(channel: &str, chat_key: &str, now: i64) {
    let _ = mutate_state(|st| {
        if let Some(p) = st.peers.iter_mut().find(|p| p.channel == channel && p.chat_key == chat_key) {
            p.updated_at = now;
        } else {
            st.peers.push(RemotePeer { channel: channel.to_string(), chat_key: chat_key.to_string(), updated_at: now });
        }
        st.peers.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        st.peers.truncate(50);
    });
}

/// 纯函数：去掉 ANSI CSI/OSC 控制序列与全部空白字符并转小写，适配 Claude TUI 省略空格的终端重绘文本。
pub(crate) fn strip_ansi_and_whitespace(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek().copied() == Some('\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }
        if ch.is_whitespace() || ch.is_control() {
            continue;
        }
        for lc in ch.to_lowercase() {
            out.push(lc);
        }
    }
    out
}

/// 纯函数：判断压缩尾帧里权限弹窗是否仍显示在屏幕上（排除其后已出现中断/完成/继续执行 spinner 的情况）。
pub(crate) fn compact_tail_has_permission_dialog(compact: &str) -> bool {
    let Some(pos) = compact.rfind("doyouwanttoproceed") else {
        return false;
    };
    let after = &compact[pos..];
    for closed in ["interrupted", "workedfor", "requestinterrupted", "esctointerrupt", "clauding"] {
        if after.contains(closed) {
            return false;
        }
    }
    after.contains("yes") && (after.contains("no") || after.contains("esctocancel") || after.contains("tabtoamend"))
}

pub(crate) fn screen_tail_has_permission_dialog(raw_tail: &str) -> bool {
    compact_tail_has_permission_dialog(&strip_ansi_and_whitespace(raw_tail))
}

/// 纯函数：远程审批写键前的屏幕硬门（优先可见屏幕网格文本）。
/// - 网格已记录（`Some`）：只看当前可见屏幕——即使屏幕是空的也不回退去翻旧原始尾帧（防把历史弹窗当在屏）；
/// - 网格从未记录（`None`，极端兼容场景）：才退回原始尾帧匹配。
pub(crate) fn screen_gate_has_permission_dialog(screen: Option<&str>, raw_tail: Option<&str>) -> bool {
    match screen {
        Some(s) if !s.trim().is_empty() => screen_tail_has_permission_dialog(s),
        Some(_) => false,
        None => match raw_tail {
            Some(t) if !t.trim().is_empty() => screen_tail_has_permission_dialog(t),
            _ => false,
        },
    }
}

/// 纯函数：判断压缩尾帧里 AskUserQuestion 选项菜单是否仍显示。
/// 真实菜单页脚为 `Enter to select · ↑/↓ to navigate · Esc to cancel`，但 TUI 在原始字节流里
/// 常用 `\x1b[<col>G` 光标跳转把 `Esc to cancel` 拆成 `Esc to ... ancel`（2027-01-01 实测 compact 为
/// `esctoancel`），因此以稳定的 `Enter to select` + `to navigate` / `Type something.` 组合识别。
pub(crate) fn compact_tail_has_question_dialog(compact: &str) -> bool {
    compact.contains("entertoselect")
        && (compact.contains("tonavigate") || compact.contains("typesomething"))
}

/// 纯函数：判断压缩尾帧末尾是否已回到空闲输入框（最后一个 `❯` 后不是数字序号——排除权限菜单里的 `❯1.Yes` 选项光标）。
pub(crate) fn compact_tail_shows_idle_prompt(compact: &str) -> bool {
    let chars: Vec<char> = compact.chars().collect();
    let total = chars.len();
    for i in (0..total).rev() {
        if total - i > 400 {
            break;
        }
        if chars[i] == '❯' {
            let next = chars.get(i + 1).copied();
            return !next.map(|c| c.is_ascii_digit()).unwrap_or(false);
        }
    }
    false
}

fn resolve_attention_kind_in(mem: &HashMap<String, String>, persisted: &BTreeMap<String, String>, task_id: &str) -> String {
    if let Some(k) = mem.get(task_id).map(|s| s.trim()).filter(|s| !s.is_empty()) {
        return k.to_string();
    }
    if let Some(k) = persisted.get(task_id).map(|s| s.trim()).filter(|s| !s.is_empty()) {
        return k.to_string();
    }
    // fail-closed：重启后无记录或未知来源绝不默认当权限框，防止往提问菜单写回车
    "unknown".to_string()
}

fn task_attention_kind(task_id: &str) -> String {
    {
        let mem = crate::event_watcher::attention_kind().lock();
        if let Some(k) = mem.get(task_id).map(|s| s.trim()).filter(|s| !s.is_empty()) {
            return k.to_string();
        }
    }
    let st = read_state();
    resolve_attention_kind_in(&HashMap::new(), &st.attention_kinds, task_id)
}

/// 收集当前所有 `input_required` 任务 `(task_id, label, attention_kind)`（按 task_id 排序保证确定性）。
fn collect_live_attention_tasks() -> Vec<(String, String, String)> {
    let live_map = crate::event_watcher::last_status().lock().clone();
    let kind_map = crate::event_watcher::attention_kind().lock().clone();
    let persisted_kinds = read_state().attention_kinds;
    let mut candidates: Vec<(String, String, String)> = Vec::new();
    if let Ok(projects) = crate::storage::load_projects() {
        for p in projects {
            if let Ok(tasks) = crate::storage::load_project_tasks(p.id) {
                for t in tasks {
                    if t.deleted.unwrap_or(false) {
                        continue;
                    }
                    if live_map.get(&t.id).map(String::as_str) == Some("input_required") || (t.status == "input_required" && !live_map.contains_key(&t.id)) {
                        let label = t.name.filter(|s| !s.trim().is_empty()).unwrap_or_else(|| truncate_chars(&t.prompt, 18).0);
                        let kind = resolve_attention_kind_in(&kind_map, &persisted_kinds, &t.id);
                        candidates.push((t.id, label, kind));
                    }
                }
            }
        }
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0));
    candidates
}

/// 只允许审批「本会话（channel + chat_key）最近收到过权限推送、且此刻屏幕尾帧里权限框确实还在」的任务。
fn find_peer_live_permission_task(channel: &str, chat_key: &str) -> Option<(String, String)> {
    let now = chrono::Local::now().timestamp_millis();
    let st = read_state();
    let cands = peer_perm_candidate_tasks_in(&st, channel, chat_key, now);
    for tid in cands {
        if task_is_still_permission_prompt(&tid) {
            let label = resolve_task_label(&tid, None);
            return Some((tid, label));
        }
    }
    None
}

fn find_live_non_permission_attention_task() -> Option<(String, String)> {
    collect_live_attention_tasks()
        .into_iter()
        .find(|(_, _, k)| k != "permission_prompt")
        .map(|(id, label, _)| (id, label))
}

/// 实时仍是 `input_required` 且属于权限审批（`permission_prompt`），而非提问（`elicitation_dialog`）。
fn task_is_still_permission_prompt(task_id: &str) -> bool {
    let live = crate::event_watcher::last_status().lock().get(task_id).cloned();
    let still_ir = match live {
        Some(s) => s == "input_required",
        None => crate::storage::load_projects().ok().map(|ps| {
            ps.iter().any(|p| crate::storage::load_project_tasks(p.id.clone()).ok().map(|ts| ts.iter().any(|t| t.id == task_id && t.status == "input_required")).unwrap_or(false))
        }).unwrap_or(false),
    };
    if !still_ir || task_attention_kind(task_id) != "permission_prompt" {
        return false;
    }
    // 屏幕硬门：后端 VT100 可见屏幕网格必须仍含权限确认框（僵尸 input_required / 桌面已处理绝不写审批键）
    let screen = crate::pty::recent_pty_screen_text(task_id);
    let raw_tail = crate::pty::recent_pty_tail_text(task_id);
    screen_gate_has_permission_dialog(screen.as_deref(), raw_tail.as_deref())
}

fn write_pty_approval_bytes(app: &AppHandle, task_id: &str, bytes: &[u8]) -> bool {
    use tauri::Manager;
    // 写前最后一道硬门：非 input_required 或非权限审批（如提问菜单）绝不往终端写审批按键
    if !task_is_still_permission_prompt(task_id) {
        return false;
    }
    let tm = app.state::<crate::TaskManager>();
    let mut writers = tm.pty_writers.lock();
    if let Some(w) = writers.get_mut(task_id) {
        return w.write_all(bytes).is_ok() && w.flush().is_ok();
    }
    false
}

fn resolve_task_label(task_id: &str, project_id_hint: Option<&str>) -> String {
    if let Ok(projects) = crate::storage::load_projects() {
        for p in &projects {
            if let Ok(tasks) = crate::storage::load_project_tasks(p.id.clone()) {
                if let Some(t) = tasks.into_iter().find(|t| t.id == task_id) {
                    let pname = if project_id_hint == Some(p.id.as_str()) { p.name.clone() } else { p.name.clone() };
                    let tname = t.name.filter(|s| !s.trim().is_empty()).unwrap_or_else(|| truncate_chars(&t.prompt, 14).0);
                    return format!("{pname} · {tname}");
                }
            }
        }
    }
    "目标会话".to_string()
}

fn last_tool_target_hint(task_id: &str) -> Option<String> {
    let path = crate::storage::load_projects().ok()?.into_iter().find_map(|p| {
        crate::storage::load_project_tasks(p.id).ok().and_then(|ts| ts.into_iter().find(|t| t.id == task_id).and_then(|t| t.claude_session_path))
    })?;
    let facts = crate::session::extract_task_facts(&path).ok()?;
    let last = facts.tool_calls.last()?;
    let s = format!("{} {}", last.name, last.target).trim().to_string();
    if s.is_empty() { None } else { Some(truncate_chars(&s, 120).0) }
}

/// 只从 transcript 末尾读这么多字节提取未答提问（防止 100MB+ 大会话整读撑爆内存/阻塞）。
const QUESTION_SUMMARY_READ_BYTES: u64 = 2 * 1024 * 1024;

fn clean_question_fragment(raw: &str, max_chars: usize) -> String {
    static TOKEN_RE: OnceLock<regex::Regex> = OnceLock::new();
    static KV_RE: OnceLock<regex::Regex> = OnceLock::new();
    let token_re = TOKEN_RE.get_or_init(|| regex::Regex::new(r"[A-Za-z0-9_-]{32,}").expect("valid token regex"));
    let kv_re = KV_RE.get_or_init(|| {
        regex::Regex::new(r"(?i)(token|secret|password)\s*=\s*[^\s&]+").expect("valid kv redact regex")
    });
    let collapsed: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let no_kv = kv_re.replace_all(&collapsed, "$1=<已省略>").into_owned();
    let no_token = token_re.replace_all(&no_kv, "<长串已省略>").into_owned();
    truncate_chars(&no_token, max_chars).0
}

/// 纯函数：从 Claude 会话 JSONL 文本里找**最新一个尚无 `tool_result` 收尾**的 `AskUserQuestion`，
/// 渲染「题干 + 选项 label 摘要」（只读展示，绝不生成按键输入或代选）。无未答提问返回 None。
pub(crate) fn extract_pending_question_summary_from_jsonl(jsonl: &str) -> Option<String> {
    let mut pending: Vec<(String, Value)> = Vec::new();
    for line in jsonl.lines() {
        if line.is_empty() || line.len() > 1024 * 1024 {
            continue;
        }
        // 快速预筛：与提问 tool_use 无关的行不解析 JSON
        if !line.contains("AskUserQuestion") && !line.contains("tool_result") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let Some(items) = v.get("message").and_then(|m| m.get("content")).and_then(Value::as_array) else { continue };
        for item in items {
            let Some(obj) = item.as_object() else { continue };
            match obj.get("type").and_then(Value::as_str) {
                Some("tool_result") => {
                    if let Some(tid) = obj.get("tool_use_id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        pending.retain(|(id, _)| id != tid);
                    }
                }
                Some("tool_use") if obj.get("name").and_then(Value::as_str) == Some("AskUserQuestion") => {
                    if let Some(id) = obj.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        pending.retain(|(pid, _)| pid != id);
                        let input = obj.get("input").cloned().unwrap_or(Value::Null);
                        pending.push((id.to_string(), input));
                    }
                }
                _ => {}
            }
        }
    }
    let (_, input) = pending.last()?;
    let questions = input.get("questions").and_then(Value::as_array)?;
    if questions.is_empty() {
        return None;
    }
    let total_q = questions.len();
    let mut out_lines: Vec<String> = Vec::new();
    for (idx, q) in questions.iter().take(3).enumerate() {
        let q_raw = q
            .get("question")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .or_else(|| q.get("header").and_then(Value::as_str))
            .unwrap_or("（未提供题干）");
        let q_text = clean_question_fragment(q_raw, 90);
        let mut labels: Vec<String> = Vec::new();
        if let Some(opts) = q.get("options").and_then(Value::as_array) {
            for o in opts {
                if let Some(lbl) = o.get("label").and_then(Value::as_str) {
                    let c = clean_question_fragment(lbl, 28);
                    if !c.is_empty() {
                        labels.push(c);
                    }
                }
            }
        }
        let opt_total = labels.len();
        let shown: Vec<String> = labels.into_iter().take(4).collect();
        let mut opt_line = if shown.is_empty() { "（选项请见桌面窗口）".to_string() } else { shown.join(" / ") };
        if opt_total > 4 {
            opt_line.push_str(&format!(" 等 {opt_total} 项"));
        }
        out_lines.push(format!("{}）{q_text}\n   选项：{opt_line}", idx + 1));
    }
    if total_q > 3 {
        out_lines.push(format!("（另有 {} 道题未在摘要中列出）", total_q - 3));
    }
    Some(truncate_chars(&out_lines.join("\n"), 700).0)
}

fn pending_question_summary_for_task(task_id: &str) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let path = find_task_record(task_id).and_then(|(_, t)| t.claude_session_path)?;
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let start = len.saturating_sub(QUESTION_SUMMARY_READ_BYTES);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    let cap = (QUESTION_SUMMARY_READ_BYTES * 2) as usize;
    let slice = if buf.len() > cap { &buf[buf.len() - cap..] } else { &buf[..] };
    let text = String::from_utf8_lossy(slice);
    // 从文件中部截读时，第一行大概率是半行 JSON：丢掉首个换行之前的内容
    let body = if start > 0 {
        match text.find('\n') {
            Some(pos) => &text[pos + 1..],
            None => "",
        }
    } else {
        &text[..]
    };
    extract_pending_question_summary_from_jsonl(body)
}

/// 纯函数：按 attention kind 选择提醒接收目标（供 `on_task_input_required` 调用并单测）。
/// - `permission_prompt`：保持仅推近 30 分钟活跃飞书聊天（防权限请求广撒网）；
/// - `elicitation_dialog`（提问）：不按 30 分钟截断，复用跨天告警目标 `select_human_notify_targets`
///   （只推已绑定飞书聊天、去重、跳过空 key、封顶 50）。
pub(crate) fn select_attention_notify_targets_in(st: &RemoteHubState, kind: &str, now_ms: i64) -> Vec<RemotePeer> {
    if kind == "elicitation_dialog" {
        select_human_notify_targets(&st.peers)
    } else {
        st.peers
            .iter()
            .filter(|p| p.channel == "feishu" && !p.chat_key.trim().is_empty())
            .filter(|p| now_ms.saturating_sub(p.updated_at) < PERM_PEER_RECENT_MS)
            .cloned()
            .collect()
    }
}

pub(crate) async fn handle_incoming(
    app: &AppHandle,
    channel: &str,
    chat_key: &str,
    user_text: &str,
    image_paths: Vec<String>,
) {
    let now = chrono::Local::now().timestamp_millis();
    upsert_peer(channel, chat_key, now);
    let text_trim = user_text.trim();

    // 1) 纯文字远程权限审批：只对「本聊天收到过推送 + 屏幕尾帧仍有权限框 + 类型为 permission_prompt」的任务生效。
    //    找不到已验证弹窗时绝不写任何 PTY，也不静默吞掉消息（明确回执告知没有写终端）。
    if !text_trim.is_empty() && image_paths.is_empty() {
        if let Some(intent) = parse_perm_intent(text_trim) {
            if let Some((task_id, label)) = find_peer_live_permission_task(channel, chat_key) {
                let bytes: &[u8] = match intent {
                    PermIntent::Allow => b"\r",
                    PermIntent::AllowAll => b"\x1b[B\r",
                    // Deny 用 ESC：在「Yes / Yes, don't ask again / No」或两项菜单里都绝不会误选成允许
                    PermIntent::Deny => b"\x1b",
                };
                if write_pty_approval_bytes(app, &task_id, bytes) {
                    let _ = mutate_state(|st| st.perm_notified.remove(&task_id));
                    let reply_msg = match intent {
                        PermIntent::Allow => format!("✅ 已向会话「{label}」发送「允许」，通过后它会继续执行，回复好了自动发回这里。"),
                        PermIntent::AllowAll => format!("✅ 已向会话「{label}」发送「全部允许」，它会继续执行，回复好了自动发回这里。"),
                        PermIntent::Deny => format!("✅ 已向会话「{label}」发送「拒绝」（取消本次操作）。它停下后你可以直接回复补充要求让它换个方式继续。"),
                    };
                    let _ = send_remote_text(channel, chat_key, &reply_msg).await;
                    if intent == PermIntent::Deny {
                        schedule_post_deny_reconcile(app, &task_id);
                    }
                    return;
                }
                let _ = send_remote_text(channel, chat_key, &format!("未能向会话「{label}」发送审批按键（权限框可能已在桌面处理或终端未就绪）。本次未写入终端；你可以重试或直接发补充要求。")).await;
                return;
            }
            // 没有本聊天绑定的、屏幕上仍存在的权限框：不把「允许/拒绝」当新需求乱塞进会话，也不往别的终端写
            let extra = if let Some((_qid, qlabel)) = find_live_non_permission_attention_task() {
                format!("（另注：会话「{qlabel}」正在向你提问/等你选选项，那类提问请到桌面选择，不支持远程「允许」代选。）")
            } else {
                String::new()
            };
            let msg = format!(
                "当前没有你这条聊天对应的、仍在屏幕上等待的权限确认框（可能已处理、已拒绝停下或已超时重置）。本条「{text_trim}」未写入任何终端。\n                 • 想继续之前停下的任务：直接回复具体补充要求（例如「别删文件，换个目录继续测试」）或回「继续」；\n                 • 新需求直接描述要做什么即可。{extra}"
            );
            let _ = send_remote_text(channel, chat_key, &msg).await;
            return;
        }
    }

    // 2) 基础帮助与状态指令（纯文本，不用卡片按钮）
    if image_paths.is_empty() {
        if text_trim == "/help" || text_trim == "帮助" {
            let help = "你好！我是飞流统一入口的驻留总控主会话（固定 DeepSeek，同一个会话连续记忆）。\n\n你直接说需求即可：我负责判断该交给已有会话继续、唤醒休眠会话、新建任务会话还是启动协同，实际工作在对应任务会话里执行，完成后回复自动发回这里（在哪问在哪答）。\n小技巧：\n• 连续追问：直接接着说，我记得上文并帮你接续对应会话\n• 显式指令：/new 新建、@项目名 指定项目、#会话关键词 指定会话、说「用 Kimi / 用 DeepSeek」指定模型、单独说「提交」合并收尾\n• 查状态：发「状态」或 /status\n• 指挥协同：发「给协同说 要调整的事」";
            let _ = send_remote_text(channel, chat_key, help).await;
            return;
        }
        if text_trim == "/status" || text_trim == "状态" {
            let st = read_state();
            let input_count = crate::event_watcher::last_status().lock().values().filter(|s| s.as_str() == "input_required").count();
            let mut body = format!("统一入口状态：正常在线。\n• 等待发送的目标会话回复：{} 个\n• 正在等你批权限/回答的会话：{} 个\n• 最近 30 分钟活跃的远程会话：{} 个", st.pending_replies.len(), input_count, st.peers.iter().filter(|p| now.saturating_sub(p.updated_at) < PERM_PEER_RECENT_MS).count());
            if let Ok(hs) = crate::unified_hub_session::unified_hub_session_get_state().await {
                body.push_str(&format!("\n• 驻留总控主会话（{}）：累计路由决策 {} 轮，当前判断中/排队 {} 条", hs.model_label, hs.turn_count, hs.running_or_queued));
            }
            let _ = send_remote_text(channel, chat_key, &body).await;
            return;
        }
        if text_trim == "/project" || text_trim == "默认项目" || text_trim.starts_with("/project ") || text_trim.starts_with("默认项目 ") || text_trim.starts_with("默认项目：") || text_trim.starts_with("默认项目:") {
            let reply = default_project_command_reply(text_trim);
            let _ = send_remote_text(channel, chat_key, &reply).await;
            return;
        }
        if let Some(ins) = parse_collab_steer_input(text_trim) {
            if ins.is_empty() {
                let usage = "用法：给协同说 <你对协同总入口说的话>\n例如：\n• 给协同说 先别做视频，这周只做图文\n• 给协同说 图文那个立刻停下改白底\n• 给协同说 现在进度怎么样了\n（也支持 /collab 或 /c 前缀；协同运行中、多 Worker 并行时都能直接说。）";
                let _ = send_remote_text(channel, chat_key, usage).await;
                return;
            }
            let req_id = format!("cs_{}", uuid::Uuid::new_v4().simple());
            let payload = json!({
                "requestId": req_id,
                "instruction": ins,
                "channel": channel,
                "chatKey": chat_key,
            });
            let _ = mutate_state(|st| record_collab_turn_in(st, channel, chat_key, &ins, None, chrono::Local::now().timestamp_millis()));
            if let Err(e) = app.emit("remote-hub:collab-steer", payload) {
                let _ = send_remote_text(channel, chat_key, &format!("协同总入口暂时不可用（{}），请打开飞流桌面窗口后重试。", truncate_chars(&e.to_string(), 80).0)).await;
                return;
            }
            let _ = send_remote_text(channel, chat_key, "已转给协同总入口分析处理，调整结果马上回你（默认温和纠偏，急话才打断当前手活）。").await;
            return;
        }
    }

    // 3) 低置信澄清后的回复合并（连同之前暂存的图片一起合并，绝不丢图）
    let mut route_prompt = text_trim.to_string();
    let mut project_hint: Option<String> = None;
    let mut all_image_paths = merge_image_paths(&[], &image_paths);
    let pending_c = mutate_state(|st| take_peer_clarify(st, channel, chat_key, now)).ok().flatten();
    if let Some(pc) = pending_c {
        all_image_paths = merge_image_paths(&pc.image_paths, &all_image_paths);
        let t = text_trim;
        if matches!(t, "新建" | "新建会话" | "新会话" | "开新会话") {
            route_prompt = format!("/new {}", pc.prompt);
        } else if t.is_empty() {
            route_prompt = pc.prompt.clone();
        } else {
            route_prompt = format!("{}\n用户补充说明：{}", pc.prompt, t);
        }
        project_hint = pc.project_id;
    }

    if route_prompt.trim().is_empty() && all_image_paths.is_empty() {
        return;
    }
    let route_base = if route_prompt.trim().is_empty() { "请查看并分析我发给你的图片".to_string() } else { route_prompt.clone() };
    // 路由输入附带本地图片路径：LLM 路由能据此判断图片主题归属哪个项目/会话（关键词快路径会忽略中括号内细节但仍走正常候选）
    let route_input = if all_image_paths.is_empty() {
        route_base
    } else {
        format!("{}{}[{}]", route_base, ROUTE_IMAGE_HINT_PREFIX, all_image_paths.join(", "))
    };

    // 4) 进入统一入口决策 dispatcher_decide（附上本聊天上一次任务交互上下文，供驻留总控判断关联续上一条还是新需求）
    let now_ts = chrono::Local::now().timestamp_millis();
    let last_turn = read_state().last_turns.get(&last_turn_key(channel, chat_key)).cloned();
    let followup_context = last_turn
        .as_ref()
        .filter(|l| l.task_id.is_some() && now_ts.saturating_sub(l.ts) >= 0 && now_ts.saturating_sub(l.ts) <= crate::dispatcher::FOLLOWUP_CONTEXT_WINDOW_MS)
        .map(|l| crate::dispatcher::types::DispatchFollowupContext {
            last_prompt: l.prompt.clone(),
            last_task_id: l.task_id.clone(),
            last_task_title: l.task_id.as_deref().map(|tid| resolve_task_label(tid, None)).unwrap_or_default(),
            elapsed_ms: now_ts - l.ts,
        });
    let req_id = uuid::Uuid::new_v4().to_string();
    let req = DispatchRequest { request_id: Some(req_id.clone()), prompt: route_input, project_id_hint: project_hint, channel: Some(channel.to_string()), followup_context };
    let decided = crate::dispatcher::dispatcher_decide(app.clone(), req).await;
    let mut d = match decided {
        Ok(d) => d,
        Err(e) => {
            // 路由异常也暂存图片与需求，允许用户直接重发/回「新建」而不丢图
            let _ = mutate_state(|st| {
                upsert_peer_clarify(st, PendingClarify {
                    channel: channel.to_string(),
                    chat_key: chat_key.to_string(),
                    prompt: user_text.trim().to_string(),
                    project_id: None,
                    created_at: now,
                    image_paths: all_image_paths.clone(),
                });
            });
            let _ = send_remote_text(channel, chat_key, &format!("统一入口路由失败：{}\n请稍后重发，或在句子里加「@项目名」指定项目（你附的图片已暂存，重发文字即可）。", truncate_chars(&e, 160).0)).await;
            return;
        }
    };

    // 附加图片路径提示到执行 prompt：放在 !auto_execute 分支之前算好，任何下发/排队都带完整图片说明
    if !all_image_paths.is_empty() {
        let raw_base = d.clean_prompt.clone().unwrap_or_else(|| route_input_for_clean(user_text, &all_image_paths));
        let stripped = strip_route_image_hint(&raw_base);
        let base = if stripped.trim().is_empty() { route_input_for_clean(user_text, &all_image_paths) } else { stripped };
        d.clean_prompt = Some(format!("{base}{}", build_image_note(channel, &all_image_paths)));
    }

    if !d.auto_execute {
        // 自「默认新建」规则后，走到这里只剩安全/状态硬门与寒暄/极短输入澄清；暂存合并后的需求与图片路径供后续补充/「新建」继续用
        // （极短无实义输入无图片时不暂存文本前缀，避免污染下一条真实需求）
        if should_save_pending_clarify(d.block_reason.as_deref(), !all_image_paths.is_empty()) {
            let saved_prompt = if route_prompt.trim().is_empty() { user_text.trim().to_string() } else { route_prompt.clone() };
            let _ = mutate_state(|st| {
                upsert_peer_clarify(st, PendingClarify {
                    channel: channel.to_string(),
                    chat_key: chat_key.to_string(),
                    prompt: saved_prompt,
                    project_id: d.project_id.clone(),
                    created_at: now,
                    image_paths: all_image_paths.clone(),
                });
            });
        }
        let mut msg = match d.block_reason.as_deref() {
            Some("target_input_required") => {
                let label = d.task_id.as_deref().map(|tid| resolve_task_label(tid, d.project_id.as_deref())).unwrap_or_else(|| "目标会话".to_string());
                format!("会话「{label}」正在等你确认权限或回答问题，为避免误按没有自动写入。\n• 若屏幕上确有权限确认框：回「允许」「拒绝」可远程处理；\n• 想另开新会话并行干：回「新建」或发「/new 需求」。")
            }
            Some("process_alive") => "目标会话进程仍在运行但连接已断开（为避免重复起进程暂未发送）。请先在飞流桌面点「重连」，或回「新建」另开会话执行。".to_string(),
            Some("untrusted_dir") => "目标项目目录还没通过 Claude Code 的信任确认（首次进入会弹信任确认框），请先在飞流桌面打开该项目确认信任后重发，或换一个已信任的项目。".to_string(),
            Some("fork_confirm") => "分叉会话需要你在桌面确认一下：可点右侧面板确认，或直接回复「新建」以普通新会话执行。".to_string(),
            Some("project_unresolved") => "目前还没有可用的项目目录，请先在飞流桌面添加一个项目目录后再发。".to_string(),
            Some("casual_greeting") => "你好！我在线～直接告诉我你想做什么就行（比如「查一下期权面板…」或「把飞流 logo 发我」），寒暄不会给你新建空任务。".to_string(),
            Some("ambiguous_tiny_input") => "这条消息太短（像单个数字或语气词），我还不知道要做什么，已拦下没有新建任务。\n请直接补一句完整需求（比如「继续刚才的期权面板把第 1 点做了」或「帮我整理今天的操作记录」）。".to_string(),
            _ => format!("这条消息暂未自动下发（{}）。你可以补充具体项目名后重发，或回「新建」直接开新会话执行。", d.reason),
        };
        if !all_image_paths.is_empty() {
            msg.push_str("\n（你附的图片已保存并暂存，处理完后回「新建」或补充一句即可带着原图继续，无需重发图片。）");
        }
        let _ = send_remote_text(channel, chat_key, &msg).await;
        return;
    }

    let remote_meta = json!({
        "channel": channel,
        "chatKey": chat_key,
        "userText": user_text.trim(),
        "requestId": d.request_id,
    });
    if let Err(e) = app.emit("remote-hub:execute", json!({ "decision": d, "remote": remote_meta })) {
        let _ = send_remote_text(channel, chat_key, &format!("桌面执行器未就绪（{}），请打开飞流窗口后重发一次。", truncate_chars(&e.to_string(), 80).0)).await;
    }
}

fn route_input_for_clean(user_text: &str, image_paths: &[String]) -> String {
    if user_text.trim().is_empty() { format!("请查看图片（{} 张）", image_paths.len()) } else { user_text.trim().to_string() }
}

pub(crate) async fn handle_feishu_inbound(app: &AppHandle, m: &crate::feishu::model::InboundMessage, _cfg: &crate::feishu::model::FeishuConfig) {
    let mut image_paths: Vec<String> = Vec::new();
    if !m.image_keys.is_empty() {
        let keys: HashSet<&str> = m.image_keys.iter().map(String::as_str).collect();
        let mut unique_keys: Vec<&str> = keys.into_iter().collect();
        unique_keys.sort();
        for key in unique_keys.into_iter().take(4) {
            if let Ok(bytes) = crate::feishu::download_feishu_image_for_hub(&m.message_id, key).await {
                let ext = detect_image_ext(&bytes);
                if let Ok(dir) = save_attachments_dir() {
                    let p = dir.join(format!("fs-{}.{}", uuid::Uuid::new_v4().simple(), ext));
                    if std::fs::write(&p, &bytes).is_ok() {
                        let _ = ensure_private_file(&p);
                        image_paths.push(p.to_string_lossy().into_owned());
                    }
                }
            }
        }
    }
    let text = if m.text.trim().is_empty() { String::new() } else { m.text.clone() };
    handle_incoming(app, "feishu", &m.chat_id, &text, image_paths).await;
}

#[tauri::command]
pub async fn remote_hub_execution_result(app: AppHandle, report: RemoteExecutionReport) -> Result<(), String> {
    let now = chrono::Local::now().timestamp_millis();
    let registered = mutate_state(|st| apply_report_to_state(st, &report, now))?;
    if report.status == "sent" {
        if let Some(item) = registered {
            record_task_origin(&item.task_id, &item.channel, &item.chat_key);
            let _ = app.emit("unified-session:changed", ());
            let label = resolve_task_label(&item.task_id, Some(&item.project_id));
            let ack = format!("已转给「{label}」，正在处理，回复好了自动发给你。");
            let _ = send_remote_text(&item.channel, &item.chat_key, &ack).await;
            return Ok(());
        }
    }
    if report.status == "queued" {
        if let Some(tid) = report.target_task_id.as_deref().filter(|s| !s.is_empty()) {
            let label = resolve_task_label(tid, report.project_id.as_deref());
            let ack = format!("已转给「{label}」排队中（第 {} 位，前面的回复完自动执行），开始处理后会把回复自动发给你。", report.queue_position.unwrap_or(1));
            let _ = send_remote_text(&report.channel, &report.chat_key, &ack).await;
            return Ok(());
        }
    }

    let mut msg = report.message.unwrap_or_else(|| "这条消息暂时无法自动下发，请在桌面查看目标会话。".to_string());
    if report.kind.as_deref() == Some("input_required") {
        let is_perm = report.target_task_id.as_deref().map(task_attention_kind).as_deref().unwrap_or("permission_prompt") == "permission_prompt";
        if is_perm {
            msg.push_str("\n\n你可以直接回复「允许」「全部允许」或「拒绝」远程处理敏感权限。");
        } else {
            msg.push_str("\n\n该会话正在等你选择提问/选项（非权限审批），请打开飞流桌面选择后重发本条消息。");
        }
        if let Some(tid) = report.target_task_id.as_deref() {
            let _ = mutate_state(|st| st.perm_notified.insert(tid.to_string(), now));
        }
    }
    let _ = send_remote_text(&report.channel, &report.chat_key, &msg).await;
    Ok(())
}

/// 目标会话一轮结束（Stop 输出安静）后由 event_watcher 调用：FIFO 取出最早一条期望并把回复发回原渠道。
pub(crate) fn on_task_turn_completed(task_id: &str, transcript_path_hint: &str) {
    let popped = mutate_state(|st| pop_fifo_pending_for_task(&mut st.pending_replies, task_id)).ok().flatten();
    let Some(item) = popped else { return };
    let task_id_owned = task_id.to_string();
    let hint = transcript_path_hint.to_string();
    tauri::async_runtime::spawn(async move {
        let text = tokio::task::spawn_blocking(move || -> Option<String> {
            let path = if !hint.is_empty() && std::path::Path::new(&hint).is_file() {
                Some(hint)
            } else {
                crate::storage::load_projects().ok()?.into_iter().find_map(|p| {
                    crate::storage::load_project_tasks(p.id).ok().and_then(|ts| ts.into_iter().find(|t| t.id == task_id_owned).and_then(|t| t.claude_session_path))
                })
            }?;
            let facts = crate::session::extract_task_facts(&path).ok()?;
            Some(facts.final_assistant_text)
        })
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
        let body = if text.trim().is_empty() { "（这一轮已经结束，详细输出请打开桌面会话查看）".to_string() } else { text };
        if send_remote_text(&item.channel, &item.chat_key, &body).await.is_err() {
            // 发送失败时插回（保留原 created_at，FIFO 仍排最前）以便重试，避免静默丢失
            let _ = mutate_state(|st| {
                st.pending_replies.insert(0, item);
            });
        }
    });
}

/// PTY 已退出且非 App 正常退出时，结算仍挂在该任务上的远程期望回复（`pending_replies`）。
/// 若退出前最后一轮已干净完成（`final_reply` 非空）：把真实回复发给最早一个期望回复（FIFO），其余仍挂着的期望回复单独说明收尾；
/// 若本轮未生成完成回复（手动中断/拒绝工具后退出）：把所有期望回复收口并主动通知对应聊天，避免挂到数小时超时。
/// 若调用方在落盘前已拉起新 PTY（`child_handles` 含该 task）则完全不动，防误清新一轮的期望回复。
pub(crate) fn on_task_exit_settle_pending(app: &AppHandle, task_id: &str, final_reply: Option<String>) {
    {
        let tm = app.state::<crate::TaskManager>();
        if tm.child_handles.lock().contains_key(task_id) {
            return;
        }
    }
    let (reply_item, leftover) = mutate_state(|st| {
        let reply_item = final_reply
            .as_ref()
            .filter(|s| !s.trim().is_empty())
            .and_then(|_| pop_fifo_pending_for_task(&mut st.pending_replies, task_id));
        let mut taken = Vec::new();
        st.pending_replies.retain(|p| {
            if p.task_id == task_id {
                taken.push(p.clone());
                false
            } else {
                true
            }
        });
        (reply_item, taken)
    })
    .unwrap_or((None, Vec::new()));
    if reply_item.is_none() && leftover.is_empty() {
        return;
    }
    let task_id_owned = task_id.to_string();
    tauri::async_runtime::spawn(async move {
        let mut sent_pairs: HashSet<(String, String)> = HashSet::new();
        if let (Some(item), Some(reply)) = (reply_item, final_reply) {
            let pair = (item.channel.clone(), item.chat_key.clone());
            sent_pairs.insert(pair);
            let body = reply.trim().to_string();
            if send_remote_text(&item.channel, &item.chat_key, &body).await.is_err() {
                // 发送失败时插回（保留原 created_at，FIFO 仍排最前）以便重试，避免静默丢失
                let _ = mutate_state(|st| {
                    st.pending_replies.insert(0, item);
                });
            }
        }
        if leftover.is_empty() {
            return;
        }
        let label = resolve_task_label(&task_id_owned, None);
        let note = if sent_pairs.is_empty() {
            format!("「{label}」会话已退出，本轮未生成完成回复（可能已手动中断或退出终端）；如需继续请直接回复「继续」或补充要求。")
        } else {
            format!("「{label}」会话已退出，部分后续消息未单独回复；如需继续请直接回复「继续」或补充要求。")
        };
        for p in leftover {
            let pair = (p.channel.clone(), p.chat_key.clone());
            if !sent_pairs.insert(pair) {
                continue;
            }
            let _ = send_remote_text(&p.channel, &p.chat_key, &note).await;
        }
    });
}

pub(crate) fn on_task_input_required(task_id: &str) {
    let now = chrono::Local::now().timestamp_millis();
    let kind = task_attention_kind(task_id);
    // 持久化 attention kind + 给 30 分钟内活跃聊天的权限推送建立「聊天→任务」绑定（即便本次文案在 10min 去重期内不重发也要登记绑定）
    let (should_notify, peers) = mutate_state(|st| {
        st.attention_kinds.insert(task_id.to_string(), kind.clone());
        // 权限提醒只对近 30min 活跃聊天建 permPushes；提问提醒（elicitation_dialog）不按 30min 截断且绝不记 permPushes。
        let targets = select_attention_notify_targets_in(st, &kind, now);
        if kind == "permission_prompt" {
            for p in &targets {
                record_perm_push_in(st, task_id, &p.channel, &p.chat_key, "permission_prompt", now);
            }
        }
        let dedup = st.perm_notified.get(task_id).map(|prev| now.saturating_sub(*prev) < PERM_NOTIFY_DEDUP_MS).unwrap_or(false);
        if !dedup {
            st.perm_notified.insert(task_id.to_string(), now);
        }
        (!dedup, targets)
    })
    .unwrap_or((false, Vec::new()));
    if !should_notify {
        return;
    }
    let task_id = task_id.to_string();
    tauri::async_runtime::spawn(async move {
        if peers.is_empty() {
            return;
        }
        let label = resolve_task_label(&task_id, None);
        let msg = if kind == "permission_prompt" {
            let hint = tokio::task::spawn_blocking({
                let tid = task_id.clone();
                move || last_tool_target_hint(&tid)
            })
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| "需确认的命令或操作".to_string());
            format!(
                "🔒 权限确认请求（完全授权下普通权限与 rm 入废纸篓已由 Hook 放行；本弹窗来自未开完全授权的会话或原生交互确认）。\n「{label}」待处理：{hint}\n\n\
                 直接回复文字即可远程审批：\n• 允许（批准本次）\n• 全部允许（后续同类放行）\n• 拒绝（取消本次操作）"
            )
        } else if kind == "elicitation_dialog" {
            let summary = tokio::task::spawn_blocking({
                let tid = task_id.clone();
                move || pending_question_summary_for_task(&tid)
            })
            .await
            .ok()
            .flatten();
            match summary {
                Some(s) => format!(
                    "❓ 提问待回答（非权限审批）\n「{label}」正在等你选择：\n{s}\n\n\
                     为避免远程误选菜单，请打开飞流桌面窗口选择选项；选择后任务会继续执行（若你已在桌面作答可忽略本条）。"
                ),
                None => format!("❓ 提问待回答（非权限审批）\n「{label}」正在向你提问/等你选择选项。\n为避免远程误选菜单，请打开飞流桌面窗口选择选项；选择后任务会继续执行。"),
            }
        } else {
            format!("ℹ️ 会话「{label}」等待输入确认。回复「允许」仅在屏幕上存在权限确认框时生效；提问/选项请到桌面窗口选择。")
        };
        for p in peers {
            let _ = send_remote_text(&p.channel, &p.chat_key, &msg).await;
        }
    });
}

pub(crate) fn on_task_left_input_required(task_id: &str) {
    let _ = mutate_state(|st| {
        st.perm_notified.remove(task_id);
        st.attention_kinds.remove(task_id);
        st.perm_pushes.retain(|e| e.task_id != task_id);
    });
}

pub(crate) fn on_task_failed(app: &AppHandle, task_id: &str, reason: &str) {
    on_task_left_input_required(task_id);
    let drained = mutate_state(|st| {
        let mut taken = Vec::new();
        st.pending_replies.retain(|p| {
            if p.task_id == task_id {
                taken.push(p.clone());
                false
            } else {
                true
            }
        });
        taken
    })
    .unwrap_or_default();
    let r = truncate_chars(reason, 120).0;
    let note = format!("本轮执行未正常完成（{r}），没有生成可回传的回复，请在桌面查看。");
    // 不论是否有远程期望回复，统一会话里对应的等待卡片都要一并关掉，绝不永久 waiting_reply
    crate::unified_session::close_task_waiting_records(app, task_id, &note);
    if drained.is_empty() {
        return;
    }
    let label = resolve_task_label(task_id, None);
    tauri::async_runtime::spawn(async move {
        let mut sent_pairs: HashSet<(String, String)> = HashSet::new();
        for item in drained {
            let pair = (item.channel.clone(), item.chat_key.clone());
            if !sent_pairs.insert(pair) {
                continue;
            }
            let _ = send_remote_text(&item.channel, &item.chat_key, &format!("「{label}」{note}")).await;
        }
    });
}

fn collect_task_ids_with_status(wanted: &dyn Fn(&str) -> bool) -> HashSet<String> {
    let live = crate::event_watcher::last_status().lock().clone();
    let mut out: HashSet<String> = live
        .iter()
        .filter(|(_, s)| wanted(s.as_str()))
        .map(|(k, _)| k.clone())
        .collect();
    if let Ok(projects) = crate::storage::load_projects() {
        for p in projects {
            if let Ok(tasks) = crate::storage::load_project_tasks(p.id) {
                for t in tasks {
                    if !live.contains_key(&t.id) && wanted(&t.status) {
                        out.insert(t.id);
                    }
                }
            }
        }
    }
    out
}

fn timeout_cleanup_once(app: &AppHandle) -> (Vec<(String, String, String)>, Vec<(String, String, String)>) {
    let now = chrono::Local::now().timestamp_millis();
    let running_ids = collect_task_ids_with_status(&|s| matches!(s, "running" | "pending"));
    let waiting_ids = collect_task_ids_with_status(&|s| s == "input_required");
    let delivering_ids = collect_task_ids_with_status(&|s| s == "awaiting_review");
    let allow_orphan_expire = startup_orphan_grace_elapsed();
    let (expired, slow) = mutate_state(|st| {
        let (expired, slow) = apply_timeout_rules(
            st,
            now,
            &|tid| running_ids.contains(tid),
            &|tid| waiting_ids.contains(tid),
            &|tid| delivering_ids.contains(tid),
            allow_orphan_expire,
        );
        st.pending_clarifies.retain(|c| now.saturating_sub(c.created_at) <= CLARIFY_TTL_MS);
        (expired, slow)
    })
    .unwrap_or_default();
    // 超时清理期望时同步关闭统一会话未完成卡片，避免桌面卡片永远转圈
    let note = "处理超时未收到完成回复，已停止自动等待。可在桌面查看进度，或稍后重发。";
    let mut closed: HashSet<String> = HashSet::new();
    for p in &expired {
        if closed.insert(p.task_id.clone()) {
            crate::unified_session::close_task_waiting_records(app, &p.task_id, note);
        }
    }
    let map_one = |p: PendingReply| (p.channel, p.chat_key, p.task_id);
    (expired.into_iter().map(map_one).collect(), slow.into_iter().map(map_one).collect())
}

fn find_task_record(task_id: &str) -> Option<(String, crate::storage::Task)> {
    let projects = crate::storage::load_projects().ok()?;
    for p in projects {
        if let Ok(tasks) = crate::storage::load_project_tasks(p.id.clone()) {
            if let Some(t) = tasks.into_iter().find(|t| t.id == task_id) {
                return Some((p.id, t));
            }
        }
    }
    None
}

/// 纯函数：判断 `input_required` 是否属于可复位的僵尸状态（供 `reconcile_stale_attention_task` 调用并单测）。
/// 红线：活 PTY 上的提问菜单绝不按超时或 `❯` 光标猜测复位——提问合法等待可达数小时（实测 2h26m），
/// 误清成 `awaiting_review` 会解除 Dispatcher `input_required` 禁写门（后续消息可能写进菜单）、让 24h 空闲休眠 `/exit`
/// 掉仍在提问的会话，并 drain `pendingReplies`、关闭统一会话等待卡。用户作答会由 `PostToolUse` / `UserPromptSubmit`
/// 自然切回 `running`；进程不在本进程存活时仍按宽限期复位为 `interrupted` 以便 `--resume`。
pub(crate) fn stale_attention_should_clear(
    kind: &str,
    live_terminal: bool,
    aggressive: bool,
    age_ms: i64,
    quiet_ok: bool,
    compact: &str,
) -> bool {
    if !live_terminal {
        // 本进程已不持有该终端/子进程（如重启前残留的 input_required）：标为 interrupted，后续飞书一句话即可 --resume 唤醒
        return age_ms > if aggressive { 2_000 } else { 30_000 };
    }
    if compact_tail_has_permission_dialog(compact) || compact_tail_has_question_dialog(compact) {
        // 权限框或提问菜单仍在尾帧中：绝不清理（即便 kind 因旧持久化/重启恢复被标成 permission_prompt）
        return false;
    }
    if kind == "elicitation_dialog" {
        // 提问非权限框，活进程上只随真实 hook（PostToolUse / UserPromptSubmit）离开，不做超时强清
        return false;
    }
    let min_age = if aggressive { 2_000 } else { 20_000 };
    // 权限类也不再用 `age_ms > 120_000` 纯时长兜底，必须看到真实空闲输入框或中断标记
    age_ms > min_age
        && quiet_ok
        && (compact_tail_shows_idle_prompt(compact) || compact.contains("interrupted"))
}

/// 定时/手动对账核心：检测「标记为 input_required，但屏幕上权限框早已不在、且终端已安静回到输入框（或被中断停下）」的僵尸状态并复位，
/// 同时结算挂在该任务上的远程期望回复与统一会话等待卡片。
pub(crate) fn reconcile_stale_attention_task(app: &AppHandle, task_id: &str, aggressive: bool) -> bool {
    let live_status = crate::event_watcher::last_status().lock().get(task_id).cloned();
    let found = find_task_record(task_id);
    let current_status = live_status.clone().or_else(|| found.as_ref().map(|(_, t)| t.status.clone()));
    if current_status.as_deref() != Some("input_required") {
        return false;
    }

    let now = chrono::Local::now().timestamp_millis();
    let since_ms = found
        .as_ref()
        .and_then(|(_, t)| t.attention_requested_at.or(t.updated_at))
        .unwrap_or(now);
    let age_ms = now.saturating_sub(since_ms);

    let tm = app.state::<crate::TaskManager>();
    let live_terminal = tm.child_handles.lock().contains_key(task_id) || tm.pty_writers.lock().contains_key(task_id);

    let kind = task_attention_kind(task_id);
    // 优先使用 VT100 可见屏幕网格（按视觉行列还原，无历史 scrollback/跳列拼接噪声）；
    // 网格从未记录（None）才退回原始 32KB 尾帧；网格已记录且为空屏时 compact 为空串，绝不回翻旧字节。
    let screen_text = crate::pty::recent_pty_screen_text(task_id);
    let raw_tail = crate::pty::recent_pty_tail_text(task_id).unwrap_or_default();
    let compact = match &screen_text {
        Some(s) => strip_ansi_and_whitespace(s),
        None => strip_ansi_and_whitespace(&raw_tail),
    };
    let quiet_req_ms = if aggressive { 1500_u128 } else { 8000_u128 };
    let quiet_ok = crate::pty::pty_output_quiet_for(task_id)
        .map(|d| d.as_millis() >= quiet_req_ms)
        .unwrap_or(age_ms > 60_000 && !raw_tail.is_empty());
    let is_stale = stale_attention_should_clear(
        &kind,
        live_terminal,
        aggressive,
        age_ms,
        quiet_ok,
        &compact,
    );

    if !is_stale {
        return false;
    }

    let next_status = if live_terminal { "awaiting_review" } else { "interrupted" };
    crate::event_watcher::reconcile_clear_input_required(app, task_id, next_status);
    let label = resolve_task_label(task_id, None);
    let notice = if live_terminal {
        format!(
            "「{label}」刚才的操作已停下（可能被拒绝/取消或手动中断，当前已不在权限确认状态，不用再回「允许」）。\n\
             • 想换个方式继续：直接回复具体补充要求（例如「换一个新目录重跑测试」）或发「继续」；\n\
             • 想另开新会话：发「/new 你的需求」。"
        )
    } else {
        format!(
            "「{label}」之前卡在权限确认但进程已不在运行，我已帮你重置状态。\n直接回复「继续」或重发刚才的需求，即可自动唤醒该会话接着处理。"
        )
    };

    // 取出该任务所有未回期望回复，并关闭统一会话里对应等待卡片（保证桌面和手机都不留死循环状态）
    let drained = mutate_state(|st| {
        let mut taken = Vec::new();
        st.pending_replies.retain(|p| {
            if p.task_id == task_id {
                taken.push(p.clone());
                false
            } else {
                true
            }
        });
        taken
    })
    .unwrap_or_default();

    let card_note = if live_terminal {
        format!("该轮操作在中途停下（可能已拒绝/取消权限或中断），未生成完成回复。可打开会话补充要求让它继续。")
    } else {
        format!("该会话在权限确认阶段已停止运行，状态已重置为可恢复。可重新发送需求唤醒继续。")
    };
    crate::unified_session::close_task_waiting_records(app, task_id, &card_note);

    if !drained.is_empty() {
        let app_for_send = app.clone();
        let _ = app_for_send; // 消息发送只用 channel/chat_key 全局客户端
        tauri::async_runtime::spawn(async move {
            let mut by_pair: Vec<((String, String), Vec<String>)> = Vec::new();
            for p in drained {
                let key = (p.channel, p.chat_key);
                if let Some(entry) = by_pair.iter_mut().find(|(k, _)| *k == key) {
                    entry.1.push(p.user_text);
                } else {
                    by_pair.push((key, vec![p.user_text]));
                }
            }
            for ((ch, ck), texts) in by_pair {
                let first = texts.first().cloned().unwrap_or_default();
                let first_short = truncate_chars(&first, 40).0;
                let mut body = notice.clone();
                if !first_short.trim().is_empty() {
                    body.push_str(&format!("\n（涉及消息：「{first_short}」{}）", if texts.len() > 1 { format!(" 等 {} 条一并结束等待", texts.len()) } else { String::new() }));
                }
                let _ = send_remote_text(&ch, &ck, &body).await;
            }
        });
    }
    true
}

fn reconcile_stale_input_required_pass(app: &AppHandle) {
    let ids = collect_task_ids_with_status(&|s| s == "input_required");
    for tid in ids {
        reconcile_stale_attention_task(app, &tid, false);
    }
}

fn schedule_post_deny_reconcile(app: &AppHandle, task_id: &str) {
    let app = app.clone();
    let tid = task_id.to_string();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(4000)).await;
        let _ = tokio::task::spawn_blocking(move || reconcile_stale_attention_task(&app, &tid, true)).await;
    });
}

async fn run_housekeeping_once(app: &AppHandle) {
    let app_for_block = app.clone();
    let (expired, slow) = tokio::task::spawn_blocking(move || {
        // 启动宽限期内不跑僵尸审批结算（其内部会 drain pendingReplies 并关闭等待卡片，与恢复拉起 PTY 抢跑）
        if startup_orphan_grace_elapsed() {
            // 先对账僵尸审批，再跑超时清理（对账清理掉的期望不会再触发误报超时文案）
            reconcile_stale_input_required_pass(&app_for_block);
        }
        timeout_cleanup_once(&app_for_block)
    })
    .await
    .unwrap_or_default();
    for (channel, chat_key, task_id) in expired {
        let label = resolve_task_label(&task_id, None);
        let _ = send_remote_text(&channel, &chat_key, &format!("「{label}」处理异常超时未收到完成回复，已停止自动等待。可在桌面查看进度，或稍后重发。")).await;
    }
    for (channel, chat_key, task_id) in slow {
        let label = resolve_task_label(&task_id, None);
        let _ = send_remote_text(&channel, &chat_key, &format!("「{label}」已处理超过 15 分钟仍在运行中，我会继续等它完成后把回复发给你（无需重发）。")).await;
    }
}

static HOUSEKEEPING_STARTED: AtomicBool = AtomicBool::new(false);

pub(crate) fn init_remote_hub(app: AppHandle) {
    if HOUSEKEEPING_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    BOOT_INSTANT.get_or_init(std::time::Instant::now);
    // 启动 6 秒后立即做一次清理（上次退出遗留的 >2h 硬超时孤儿期望/慢任务提醒不再挂到下次超时；破坏性孤儿清理待宽限期后启用）
    let app_boot = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(6)).await;
        run_housekeeping_once(&app_boot).await;
    });
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(20)).await;
            run_housekeeping_once(&app).await;
        }
    });
}

#[tauri::command]
pub async fn remote_hub_get_status() -> Result<Value, String> {
    let now = chrono::Local::now().timestamp_millis();
    let st = read_state();
    let (feishu_enabled, feishu_state, feishu_detail, feishu_last_in, _conn_at) = crate::feishu::feishu_connection_snapshot();
    let (feishu_has_app_id, feishu_allowed_count) = crate::feishu::feishu_hub_config_flags();
    let input_count = crate::event_watcher::last_status().lock().values().filter(|s| s.as_str() == "input_required").count();
    Ok(json!({
        "mode": "unified-hub",
        "feishu": {
            "enabled": feishu_enabled,
            "state": feishu_state,
            "connected": feishu_state == "connected",
            "detail": feishu_detail,
            "lastInboundAt": feishu_last_in,
        },
        "setup": {
            "feishuHasAppId": feishu_has_app_id,
            "feishuAllowedUsersCount": feishu_allowed_count,
            "defaultProjectId": configured_default_project_id(),
            "feishuBindExpiresAt": st.owner_bind_windows.get("feishu").copied().filter(|exp| *exp > now),
        },
        "pendingReplies": st.pending_replies.len(),
        "inputRequiredCount": input_count,
        "activePeers30m": st.peers.iter().filter(|p| now.saturating_sub(p.updated_at) < PERM_PEER_RECENT_MS).count(),
    }))
}

/// 远程默认新建落点设置存独立文件 `~/.nezha/remote-hub/hub-settings.json`（0600）：
/// 与频繁变更的 state.json 解耦，升级期旧进程写 state.json 也不会把它冲掉。
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HubSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_project_id: Option<String>,
}

fn hub_settings_path() -> Result<PathBuf, String> {
    Ok(hub_dir()?.join("hub-settings.json"))
}

fn read_hub_settings() -> HubSettings {
    hub_settings_path()
        .map(|p| read_json_from(&p, HubSettings::default()))
        .unwrap_or_default()
}

fn set_configured_default_project_id(pid: Option<String>) {
    let clean = pid.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let _ = (|| -> Result<(), String> {
        let _guard = state_lock().lock();
        let path = hub_settings_path()?;
        let st = HubSettings { default_project_id: clean };
        write_json_atomic(&path, &st)?;
        ensure_private_file(&path)?;
        Ok(())
    })();
}

pub(crate) fn configured_default_project_id() -> Option<String> {
    read_hub_settings().default_project_id.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn default_project_command_reply(text: &str) -> String {
    let arg = text
        .trim()
        .strip_prefix("/project")
        .or_else(|| text.trim().strip_prefix("默认项目"))
        .unwrap_or("")
        .trim_start_matches([' ', '：', ':'])
        .trim();
    let projects = crate::storage::load_projects().unwrap_or_default();
    let list_text = || -> String {
        if projects.is_empty() {
            "（当前还没添加任何项目目录）".to_string()
        } else {
            projects.iter().map(|p| format!("• {}（{}）", p.name, p.path)).collect::<Vec<_>>().join("\n")
        }
    };
    if arg.is_empty() {
        let cur = match configured_default_project_id() {
            Some(pid) => projects.iter().find(|p| p.id == pid).map(|p| format!("{}（{}）", p.name, p.path)).unwrap_or_else(|| pid),
            None => "自动推断（未固定时按需求上下文推断，无上下文才落最近活跃项目）".to_string(),
        };
        return format!("当前远程默认新建落点：{cur}\n可选项目：\n{}\n\n发送「默认项目 项目名」固定落点，或发「默认项目 清除」恢复自动。", list_text());
    }
    if matches!(arg, "清除" | "自动" | "恢复自动" | "none" | "auto") {
        set_configured_default_project_id(None);
        return "✅ 已恢复自动选择默认落点项目。".to_string();
    }
    if let Some(p) = projects.iter().find(|p| p.id == arg || p.name == arg || p.name.eq_ignore_ascii_case(arg)) {
        let id = p.id.clone();
        let name = p.name.clone();
        let path = p.path.clone();
        set_configured_default_project_id(Some(id));
        return format!("✅ 远程默认新建落点已固定为「{name}」（{path}）。以后新建默认落在这里，句子里用 @项目名 仍可临时指定别的项目。");
    }
    format!("没找到叫「{arg}」的项目，未修改设置。可选项目：\n{}", list_text())
}

/// 纯函数：选取「需人确认 / 异常停机告警」推送目标（`remote_hub_notify_peers`）。
/// 仅推已绑定飞书远程聊天，按 (channel, chat_key) 去重，跳过空 chat_key，上限 50 个；不按最后入站时间过滤，防跨天未发言漏推。
pub(crate) fn select_human_notify_targets(peers: &[RemotePeer]) -> Vec<RemotePeer> {
    let mut out: Vec<RemotePeer> = Vec::new();
    for p in peers {
        let key = p.chat_key.trim();
        if key.is_empty() || p.channel != "feishu" {
            continue;
        }
        if out.iter().any(|x| x.channel == p.channel && x.chat_key == p.chat_key) {
            continue;
        }
        out.push(p.clone());
        if out.len() >= 50 {
            break;
        }
    }
    out
}

#[tauri::command]
pub async fn remote_hub_notify_peers(text: String) -> Result<u32, String> {
    let clean = truncate_chars(text.trim(), 1200).0;
    if clean.is_empty() {
        return Ok(0);
    }
    let peers = mutate_state(|st| select_human_notify_targets(&st.peers))
        .unwrap_or_else(|_| select_human_notify_targets(&read_state().peers));
    let mut sent = 0u32;
    for p in peers {
        if send_remote_text(&p.channel, &p.chat_key, &clean).await.is_ok() {
            sent += 1;
        }
    }
    Ok(sent)
}

#[tauri::command]
pub async fn remote_hub_collab_steer_reply(
    channel: String,
    chat_key: String,
    text: String,
    run_id: Option<String>,
    instruction: Option<String>,
) -> Result<(), String> {
    // 回填这次协同总控回执对应的 runId 到本聊天的 last_turn（供用户下一条不带前缀追问继续自动找到同一协同）
    if let Some(rid) = run_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let rid_owned = rid.to_string();
        let ins_clean = instruction.as_deref().map(|s| truncate_chars(s.trim(), 500).0);
        let now_ms = chrono::Local::now().timestamp_millis();
        let _ = mutate_state(|st| {
            if let Some(lt) = st.last_turns.get_mut(&last_turn_key(&channel, &chat_key)) {
                let prompt_matches = ins_clean.as_ref().map(|c| c == &lt.prompt).unwrap_or(false);
                let recent_collab_turn = lt.task_id.is_none() && now_ms.saturating_sub(lt.ts) < 600_000;
                if prompt_matches || recent_collab_turn {
                    lt.collab_run_id = Some(rid_owned);
                    lt.task_id = None;
                }
            }
        });
    }
    let clean = truncate_chars(text.trim(), 3500).0;
    if clean.is_empty() {
        return Err("协同回执内容为空".to_string());
    }
    send_remote_text(&channel, &chat_key, &clean).await
}

#[tauri::command]
pub async fn remote_hub_set_default_project(project_id: Option<String>) -> Result<Value, String> {
    let clean = project_id.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    if let Some(pid) = clean.as_deref() {
        let projects = crate::storage::load_projects().map_err(|e| format!("读取项目列表失败：{e}"))?;
        if !projects.iter().any(|p| p.id == pid) {
            return Err(format!("项目 {pid} 不存在"));
        }
    }
    let _ = tokio::task::spawn_blocking(move || set_configured_default_project_id(clean))
        .await
        .map_err(|e| e.to_string())?;
    remote_hub_get_status().await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pr(id: &str, task: &str, ts: i64) -> PendingReply {
        PendingReply { id: id.into(), channel: "wechat".into(), chat_key: "u".into(), task_id: task.into(), project_id: "p1".into(), user_text: id.into(), created_at: ts, slow_notified: false, last_activity_at: Some(ts) }
    }

    fn report(status: &str, task_id: Option<&str>) -> RemoteExecutionReport {
        RemoteExecutionReport {
            channel: "wechat".into(),
            chat_key: "u1".into(),
            user_text: "需求".into(),
            status: status.into(),
            target_task_id: task_id.map(str::to_string),
            project_id: Some("p1".into()),
            queue_position: None,
            kind: None,
            message: None,
        }
    }

    #[test]
    fn last_turn_tracking_is_isolated_by_chat_and_updated_by_execution_reports() {
        let mut st = RemoteHubState::default();
        let now = 1_000_000i64;
        // A 聊天发了任务 1；B 聊天发任务 2 不污染 A 的 last_turn
        let mut rep_a = report("sent", Some("task-A"));
        rep_a.chat_key = "chatA".into();
        rep_a.user_text = "期权一级超跌会通知吗".into();
        apply_report_to_state(&mut st, &rep_a, now);

        let mut rep_b = report("sent", Some("task-B"));
        rep_b.chat_key = "chatB".into();
        rep_b.user_text = "B 的事".into();
        apply_report_to_state(&mut st, &rep_b, now + 1000);

        assert_eq!(st.last_turns.get(&last_turn_key("wechat", "chatA")).unwrap().task_id.as_deref(), Some("task-A"));
        assert_eq!(st.last_turns.get(&last_turn_key("wechat", "chatB")).unwrap().task_id.as_deref(), Some("task-B"));

        // queued 也滚动 last_turn（用户连续追问排进了同一任务）；failed 不更新
        let mut rep_q = report("queued", Some("task-A"));
        rep_q.chat_key = "chatA".into();
        rep_q.user_text = "那二级呢？".into();
        assert!(apply_report_to_state(&mut st, &rep_q, now + 2000).is_none());
        assert_eq!(st.last_turns.get(&last_turn_key("wechat", "chatA")).unwrap().prompt, "那二级呢？");

        let mut rep_fail = report("failed", Some("task-X"));
        rep_fail.chat_key = "chatA".into();
        apply_report_to_state(&mut st, &rep_fail, now + 3000);
        assert_eq!(st.last_turns.get(&last_turn_key("wechat", "chatA")).unwrap().task_id.as_deref(), Some("task-A"));

        // 协同总控记录覆盖 task_id（collab_run_id 由 reply command 回填）
        record_collab_turn_in(&mut st, "wechat", "chatA", "先别发视频", None, now + 4000);
        let clt = st.last_turns.get(&last_turn_key("wechat", "chatA")).unwrap();
        assert_eq!(clt.task_id, None);
        assert_eq!(clt.prompt, "先别发视频");

        // 超过 24h 的历史条目在下一次新交互清理时自动清除
        record_task_turn_in(&mut st, "wechat", "oldChat", "昨天的事", "task-old", now - 86_401_000);
        assert!(st.last_turns.get(&last_turn_key("wechat", "oldChat")).is_some());
        record_task_turn_in(&mut st, "wechat", "newChat", "现在的事", "task-new", now);
        assert!(st.last_turns.get(&last_turn_key("wechat", "oldChat")).is_none());
    }

    #[test]
    fn parse_collab_steer_prefix_matches_explicit_commands_only() {
        assert_eq!(parse_collab_steer_input("给协同说 先别做视频"), Some("先别做视频".to_string()));
        assert_eq!(parse_collab_steer_input("给协同说：只做图文"), Some("只做图文".to_string()));
        assert_eq!(parse_collab_steer_input("/collab 进度怎么样了"), Some("进度怎么样了".to_string()));
        assert_eq!(parse_collab_steer_input("/c 把封面改白底"), Some("把封面改白底".to_string()));
        assert_eq!(parse_collab_steer_input("给协同说"), Some(String::new()));
        assert_eq!(parse_collab_steer_input("/collab"), Some(String::new()));
        // 普通消息和 /clear 绝不误抢
        assert_eq!(parse_collab_steer_input("/clear"), None);
        assert_eq!(parse_collab_steer_input("把协同逻辑改一下"), None);
        assert_eq!(parse_collab_steer_input("给协同事务加个锁"), None);
        assert_eq!(parse_collab_steer_input("改一下代码"), None);
    }

    #[test]
    fn perm_intent_strict_approval_words_only_never_swallow_casual_replies() {
        assert_eq!(parse_perm_intent("允许"), Some(PermIntent::Allow));
        assert_eq!(parse_perm_intent("allow"), Some(PermIntent::Allow));
        assert_eq!(parse_perm_intent("允许。"), Some(PermIntent::Allow));
        assert_eq!(parse_perm_intent("批准"), Some(PermIntent::Allow));
        assert_eq!(parse_perm_intent("全部允许"), Some(PermIntent::AllowAll));
        assert_eq!(parse_perm_intent("允许所有"), Some(PermIntent::AllowAll));
        assert_eq!(parse_perm_intent("拒绝"), Some(PermIntent::Deny));
        assert_eq!(parse_perm_intent("deny"), Some(PermIntent::Deny));
        // 日常口语「好/是/可以/n/no/取消」不再当审批吞掉（哪怕有任务挂着 input_required）
        for casual in ["好", "好的", "是", "可以", "确认", "ok", "y", "n", "no", "no.", "取消", "不行", "嗯"] {
            assert_eq!(parse_perm_intent(casual), None, "日常口语必须进入正常路由：{casual}");
        }
        assert_eq!(parse_perm_intent("写一个权限判断函数，允许管理员访问"), None);
        assert_eq!(parse_perm_intent("不要允许默认放开所有端口"), None);
        assert_eq!(parse_perm_intent(""), None);
    }

    #[test]
    fn permission_dialog_screen_detection_handles_tui_spacing_and_post_interrupt() {
        // 来自真实 19:20 屏幕快照的 TUI 省略空格样式 + 标准带空格样式
        let active_compact_sample = "Bash command\ncat>/tmp/oa-test/bin/notify.py\nHookPreToolUse:Bashrequiresconfirmationforthiscommand:\n删除文件/目录属于敏感操作\nDo you want to proceed?\n\x1b[1A\x1b[K❯1.Yes\n2.No\nEsctocancel·Tabtoamend";
        assert!(screen_tail_has_permission_dialog(active_compact_sample));
        let spaced = "\x1b[32mDo you want to proceed?\x1b[0m\r\n  ❯ 1. Yes\r\n    2. Yes, and don't ask again\r\n    3. No\r\nEsc to cancel";
        assert!(screen_tail_has_permission_dialog(spaced));

        // 用户中断后同一屏幕：权限框文字仍在历史里，但后面已经出现 Interrupted / Worked for / 空闲输入框
        let after_esc = "…Do you want to proceed?\n❯1.Yes\n2.No\nEsctocancel·Tabtoamend\n\n⏺\nInterrupted · What should Claude do instead?\n✻ Worked for 55s · done 7:20 PM\n─────\n❯ \n─────\n⏸ manual mode on · ? for shortcuts";
        assert!(!screen_tail_has_permission_dialog(after_esc));
        let compact_after = strip_ansi_and_whitespace(after_esc);
        assert!(compact_tail_shows_idle_prompt(&compact_after), "中断后的 ❯ 空闲输入框可识别");
        // 权限弹窗打开时最后一个 ❯ 是 ❯1.yes，不能误判为空闲输入框
        assert!(!compact_tail_shows_idle_prompt(&strip_ansi_and_whitespace(active_compact_sample)));
        // 继续执行 spinner 在权限文字后面时也不是弹窗中
        let running_after = "Do you want to proceed?\n1.Yes\n2.No\nBash(rm ...)\n✶ Clauding… (54s · esc to interrupt)";
        assert!(!screen_tail_has_permission_dialog(running_after));
    }

    #[test]
    fn open_ask_user_question_with_broken_footer_and_option_cursor_is_never_stale_cleared() {
        // 复刻 2027-01-01 真实 AskUserQuestion 尾帧字节：
        // 1) 选项光标 `❯` 经 `\x1b[6G` 跳到第 6 列写文本 → compact 为 `❯剔除…`（非数字）会被旧 `compact_tail_shows_idle_prompt` 误判空闲；
        // 2) 页脚 `Esc to cancel` 被 `\x1b[45G` 拆成 `esctoancel` → 旧 `doyouwanttoproceed` 与 `esctocancel` 检查全落空；
        // 3) `Notification` 上报 `permission_prompt` → kind 为 permission_prompt，134s 时被 housekeeping 误清成 awaiting_review。
        let raw_tail = concat!(
            "  ☐ ST 处理\r\n是否现在启用 ST 剔除？\r\n",
            "\x1b[38;2;177;185;249m❯\x1b[6G剔除并立即清仓 ST\x1b[39m\r\n",
            "  5. Type something.\r\n",
            "Enter to select · ↑/↓ to navigate · Esc to \x1b[45Gancel\x1b[39m\x1b[K\r\n"
        );
        let compact = strip_ansi_and_whitespace(raw_tail);
        assert!(!compact.contains("esctocancel"), "fixture 必须复现 Esc to cancel 被光标跳转切碎");
        assert!(!compact_tail_has_permission_dialog(&compact), "提问框本就没有 Do you want to proceed");
        assert!(compact_tail_shows_idle_prompt(&compact), "fixture 必须复现旧启发式把 ❯选项 误判为空闲输入框");

        // 新判据：识别提问菜单且绝不强清（覆盖 permission_prompt / elicitation_dialog / aggressive 全组合）
        assert!(compact_tail_has_question_dialog(&compact));
        for kind in ["permission_prompt", "elicitation_dialog", "unknown"] {
            for aggressive in [false, true] {
                for age in [30_000_i64, 134_000, 600_000] {
                    assert!(
                        !stale_attention_should_clear(kind, true, aggressive, age, true, &compact),
                        "打开中的提问菜单绝不强清 kind={kind} aggressive={aggressive} age={age}"
                    );
                }
            }
        }

        // 即使提问页脚滚出 32KB 尾帧，只要 kind 已正确归为 elicitation_dialog 且活进程，也不按超时强清
        assert!(!stale_attention_should_clear(
            "elicitation_dialog",
            true,
            false,
            900_000,
            true,
            "quiet redraw without footer"
        ));

        // 去掉 `|| age_ms > 120_000` 纯时长兜底：无权限框、无 ❯、无 interrupted 但超 120s 仍不强清活权限任务
        assert!(!stale_attention_should_clear(
            "permission_prompt",
            true,
            false,
            180_000,
            true,
            "redrawingwithoutprompt"
        ));
    }

    #[test]
    fn stale_permission_reconcile_still_handles_esc_and_dead_terminal() {
        // 打开中的真实权限框：绝不清理
        let open_perm = strip_ansi_and_whitespace(
            "Do you want to proceed?\n❯ 1. Yes\n  2. No\nEsc to cancel · Tab to amend",
        );
        assert!(!stale_attention_should_clear("permission_prompt", true, false, 600_000, true, &open_perm));
        assert!(!compact_tail_has_question_dialog(&open_perm), "权限菜单不得误判为提问菜单");

        // ESC 中断后的权限任务：回到空闲输入框 → 复位 awaiting_review
        let after_esc = strip_ansi_and_whitespace(
            "Do you want to proceed?\n❯1.Yes\n2.No\nEsc to cancel\n\nInterrupted · What should Claude do instead?\n❯ \n",
        );
        assert!(stale_attention_should_clear("permission_prompt", true, false, 30_000, true, &after_esc));

        // 进程已不在本进程管理下（含提问菜单残留）：宽限期后复位 interrupted 供 --resume
        let question_compact = strip_ansi_and_whitespace("Enter to select · ↑/↓ to navigate · Type something.");
        assert!(compact_tail_has_question_dialog(&question_compact));
        assert!(stale_attention_should_clear("elicitation_dialog", false, false, 31_000, false, &question_compact));
        assert!(!stale_attention_should_clear("elicitation_dialog", false, false, 10_000, false, &question_compact));
        assert!(stale_attention_should_clear("permission_prompt", false, true, 3_000, false, ""));
    }

    #[test]
    fn attention_kind_fail_closed_and_perm_push_bound_per_peer() {
        let mem = HashMap::new();
        let mut persisted = BTreeMap::new();
        assert_eq!(resolve_attention_kind_in(&mem, &persisted, "t1"), "unknown", "重启后无记录 fail-closed 不当权限框");
        persisted.insert("t1".to_string(), "elicitation_dialog".to_string());
        assert_eq!(resolve_attention_kind_in(&mem, &persisted, "t1"), "elicitation_dialog", "持久化提问类型重启后仍保留");
        let mut mem2 = HashMap::new();
        mem2.insert("t1".to_string(), "permission_prompt".to_string());
        assert_eq!(resolve_attention_kind_in(&mem2, &persisted, "t1"), "permission_prompt", "内存实时类型优先");

        let mut st = RemoteHubState::default();
        record_perm_push_in(&mut st, "task-old", "wechat", "chatA", "permission_prompt", 1000);
        record_perm_push_in(&mut st, "task-new", "wechat", "chatA", "permission_prompt", 2000);
        record_perm_push_in(&mut st, "task-other-chat", "wechat", "chatB", "permission_prompt", 3000);
        assert_eq!(peer_perm_candidate_tasks_in(&st, "wechat", "chatA", 5000), vec!["task-new".to_string(), "task-old".to_string()], "只返回本聊天推送过的任务且最新优先");
        assert_eq!(peer_perm_candidate_tasks_in(&st, "feishu", "chatA", 5000), Vec::<String>::new(), "飞书侧同名 chat 不串");
    }

    #[test]
    fn fifo_pop_pairs_oldest_expectation_per_task_without_mixing() {
        let mut list = vec![
            pr("q1", "t1", 100),
            pr("q2", "t2", 200),
            pr("q3", "t1", 300),
        ];
        assert_eq!(pop_fifo_pending_for_task(&mut list, "t1").unwrap().id, "q1");
        assert_eq!(pop_fifo_pending_for_task(&mut list, "t2").unwrap().id, "q2");
        assert_eq!(pop_fifo_pending_for_task(&mut list, "t1").unwrap().id, "q3");
        assert!(pop_fifo_pending_for_task(&mut list, "t1").is_none());
        assert!(list.is_empty());
    }

    #[test]
    fn image_note_and_timeout_cleanup_pure_behavior() {
        assert!(build_image_note("feishu", &[]).is_empty());
        let note = build_image_note("feishu", &["/tmp/a.png".to_string()]);
        assert!(note.contains("飞书") && note.contains("/tmp/a.png") && note.contains("Read"));
        let merged = merge_image_paths(&["/tmp/old.png".into()], &["/tmp/new.png".into(), "/tmp/old.png".into()]);
        assert_eq!(merged, vec!["/tmp/old.png".to_string(), "/tmp/new.png".to_string()], "合并旧澄清与新图片去重保序");
        let route_in = format!("分析这张图{}{}", ROUTE_IMAGE_HINT_PREFIX, "/tmp/old.png]");
        assert_eq!(strip_route_image_hint(&route_in), "分析这张图", "路由提示行从执行 clean_prompt 中剥除防重复");
    }

    #[test]
    fn queued_report_never_registers_pending_reply_only_sent_does() {
        let mut st = RemoteHubState::default();
        assert!(apply_report_to_state(&mut st, &report("queued", Some("t1")), 100).is_none());
        assert!(st.pending_replies.is_empty(), "queued 阶段绝不登记 pending_replies");
        assert!(apply_report_to_state(&mut st, &report("immediate", None), 150).is_none());
        assert!(st.pending_replies.is_empty());
        let sent = apply_report_to_state(&mut st, &report("sent", Some("t1")), 200);
        assert!(sent.is_some());
        assert_eq!(st.pending_replies.len(), 1);
        // 无 targetTaskId 的 sent 不登记
        assert!(apply_report_to_state(&mut st, &report("sent", None), 300).is_none());
        assert_eq!(st.pending_replies.len(), 1);
    }

    #[test]
    fn tiny_input_clarify_not_saved_without_images_so_next_prompt_stays_clean() {
        assert!(!should_save_pending_clarify(Some("ambiguous_tiny_input"), false));
        assert!(should_save_pending_clarify(Some("ambiguous_tiny_input"), true), "有图仍需暂存图片路径");
        assert!(should_save_pending_clarify(Some("untrusted_dir"), false), "安全硬门仍按原逻辑暂存");
        assert!(should_save_pending_clarify(Some("casual_greeting"), false), "寒暄原有行为不变");
        assert!(should_save_pending_clarify(None, false));

        let mut st = RemoteHubState::default();
        // 模拟极短输入拦截后未写 pending_clarifies：下一条真实需求原样进入路由，不带 "1\n用户补充说明：" 前缀
        assert!(take_peer_clarify(&mut st, "wechat", "chat-a", 1000).is_none());
    }

    #[test]
    fn pending_clarify_is_isolated_per_channel_and_chat() {
        let mut st = RemoteHubState::default();
        upsert_peer_clarify(&mut st, PendingClarify { channel: "wechat".into(), chat_key: "u1".into(), prompt: "微信需求A".into(), project_id: None, created_at: 1000, image_paths: vec!["/tmp/a.png".into()] });
        upsert_peer_clarify(&mut st, PendingClarify { channel: "feishu".into(), chat_key: "oc_1".into(), prompt: "飞书需求B".into(), project_id: None, created_at: 1000, image_paths: Vec::new() });
        // 飞书聊天取走自己的澄清不影响微信
        assert_eq!(take_peer_clarify(&mut st, "feishu", "oc_1", 2000).unwrap().prompt, "飞书需求B");
        let taken = take_peer_clarify(&mut st, "wechat", "u1", 2100).unwrap();
        assert_eq!(taken.prompt, "微信需求A");
        assert_eq!(taken.image_paths, vec!["/tmp/a.png".to_string()], "澄清项持久化带回图片路径");
        assert!(st.pending_clarifies.is_empty());
        // 其他聊天新消息不会顺带清掉别人的 pending
        upsert_peer_clarify(&mut st, PendingClarify { channel: "wechat".into(), chat_key: "u1".into(), prompt: "A".into(), project_id: None, created_at: 1000, image_paths: Vec::new() });
        assert!(take_peer_clarify(&mut st, "wechat", "u2", 2000).is_none());
        assert_eq!(st.pending_clarifies.len(), 1);
    }

    #[test]
    fn long_running_task_keeps_pending_reply_and_notifies_once() {
        let mut st = RemoteHubState::default();
        st.pending_replies.push(pr("p1", "running-task", 0));
        st.pending_replies.push(pr("p2", "stuck-task", 0));
        st.pending_replies.push(pr("p3", "ancient-task", -PENDING_REPLY_HARD_TIMEOUT_MS - 1));
        st.pending_replies.push(pr("p4", "waiting-user-task", 0));
        let is_running = |tid: &str| tid == "running-task";
        let is_waiting_user = |tid: &str| tid == "waiting-user-task";
        let is_delivering = |_tid: &str| false;
        let (expired, slow) = apply_timeout_rules(&mut st, PENDING_REPLY_SLOW_MS + 10, &is_running, &is_waiting_user, &is_delivering, true);
        assert_eq!(expired.len(), 2); // stuck 满15min + ancient 超2h
        assert_eq!(slow.len(), 1);
        assert_eq!(slow[0].task_id, "running-task");
        assert!(st.pending_replies.iter().any(|p| p.task_id == "running-task"));
        assert!(st.pending_replies.iter().any(|p| p.task_id == "waiting-user-task"), "真正还在等权限审批的任务 15min 不误清");
        // 下一轮仍然活跃但 slow_notified 已置位 → 不重复推送也不丢
        let (expired2, slow2) = apply_timeout_rules(&mut st, PENDING_REPLY_SLOW_MS + 20_000, &is_running, &is_waiting_user, &is_delivering, true);
        assert!(expired2.is_empty() && slow2.is_empty());
        assert_eq!(st.pending_replies.len(), 2, "running 与 waiting-user 两个都保留");
    }

    #[test]
    fn pending_reply_activity_refresh_extends_2h_idle_cap_but_never_past_6h_absolute() {
        let now = 100_000_000i64;
        let mut st = RemoteHubState::default();
        // A：3h 前创建，但 20min 前刚有工具活动 → 不再按 created_at 误判超 2h；仍在 running 只推一次慢进度
        let mut pa = pr("pa", "active-task", now - 3 * 60 * 60 * 1000);
        pa.last_activity_at = Some(now - 20 * 60 * 1000);
        st.pending_replies.push(pa);
        // B：无活动已超 2h → 即便 running 也过期清理
        let mut pb = pr("pb", "idle-2h-task", now - 3 * 60 * 60 * 1000);
        pb.last_activity_at = Some(now - PENDING_REPLY_HARD_TIMEOUT_MS - 60_000);
        st.pending_replies.push(pb);
        // C：1min 前还在活跃，但总时长已超 6h 绝对上限 → 一律清理
        let mut pc = pr("pc", "absolute-6h-task", now - PENDING_REPLY_ABSOLUTE_TIMEOUT_MS - 60_000);
        pc.last_activity_at = Some(now - 60_000);
        st.pending_replies.push(pc);
        // D：旧记录无 last_activity_at（serde default None），回落 created_at 计龄
        let mut pd = pr("pd", "legacy-task", now - PENDING_REPLY_HARD_TIMEOUT_MS - 1);
        pd.last_activity_at = None;
        st.pending_replies.push(pd);

        let is_running = |t: &str| t == "active-task" || t == "idle-2h-task";
        let never = |_t: &str| false;
        let (expired, slow) = apply_timeout_rules(&mut st, now, &is_running, &never, &never, false);
        let expired_ids: Vec<&str> = expired.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(expired_ids.len(), 3);
        assert!(expired_ids.contains(&"pb") && expired_ids.contains(&"pc") && expired_ids.contains(&"pd"));
        assert_eq!(slow.len(), 1);
        assert_eq!(slow[0].id, "pa", "只有 20min 无活动的 active-task 收到一次慢进度提醒且保留期望");
        assert_eq!(st.pending_replies.len(), 1);

        // 纯节流刷新函数：60s 节流窗内不重复改，超过则更新 last_activity_at
        assert!(touch_pending_reply_activity_in(&mut st, "active-task", now + 60_000, PENDING_ACTIVITY_TOUCH_THROTTLE_MS));
        assert!(!touch_pending_reply_activity_in(&mut st, "active-task", now + 70_000, PENDING_ACTIVITY_TOUCH_THROTTLE_MS));
        assert!(!touch_pending_reply_activity_in(&mut st, "no-pending-task", now + 300_000, PENDING_ACTIVITY_TOUCH_THROTTLE_MS));

        // 新登记期望初始化 last_activity_at = created_at
        let mut fresh = RemoteHubState::default();
        let item = apply_report_to_state(&mut fresh, &report("sent", Some("t-new")), 12345).unwrap();
        assert_eq!(item.last_activity_at, Some(12345));
    }

    #[test]
    fn startup_grace_and_awaiting_review_protect_pending_reply_from_premature_expiry() {
        // 复现 2026-12-25 21:15:01 实机事故：19:19 登记的期望回复（age≈115min，未到 2h 硬上限），
        // 重启后任务短暂落 idle（随后用户发「继续」恢复 running），启动 6s 清理把孤儿期望删掉并关掉统一会话卡片，
        // 结果 21:18 真正跑完时 pendingReplies 与 waiting_reply 卡片均已不存在，微信与统一会话双双丢回复。
        let now = 100_000_000i64;
        let age_115min = 115 * 60 * 1000;
        let mut st = RemoteHubState::default();
        st.pending_replies.push(pr("p-restore", "restored-task", now - age_115min));
        st.pending_replies.push(pr("p-delivering", "delivering-task", now - age_115min));
        st.pending_replies.push(pr("p-stuck-idle", "stuck-idle-task", now - age_115min));
        st.pending_replies.push(pr("p-hard-cap", "delivering-task-2", now - PENDING_REPLY_HARD_TIMEOUT_MS - 1));

        let never_running = |_t: &str| false;
        let never_waiting = |_t: &str| false;
        let delivering = |t: &str| t == "delivering-task" || t == "delivering-task-2";

        // 1) 启动宽限期内：restored-task（暂态 idle）与 delivering-task（awaiting_review）都保留；
        //    但超 2h 硬上限的仍立即清理（安全网不放松）。
        let (expired_boot, slow_boot) = apply_timeout_rules(
            &mut st, now, &never_running, &never_waiting, &delivering, false,
        );
        assert_eq!(expired_boot.len(), 1);
        assert_eq!(expired_boot[0].id, "p-hard-cap", "2h 硬上限在宽限期内依然生效");
        assert!(slow_boot.is_empty());
        assert!(st.pending_replies.iter().any(|p| p.id == "p-restore"), "启动恢复暂态 idle 不得误删期望");
        assert!(st.pending_replies.iter().any(|p| p.id == "p-delivering"), "awaiting_review 回复在途不得误删期望");
        assert!(st.pending_replies.iter().any(|p| p.id == "p-stuck-idle"));

        // 2) 宽限期结束后：restored-task 已开始 running（只推一次慢进度不删），stuck-idle-task 确已停死按孤儿清理。
        let is_restored_running = |t: &str| t == "restored-task";
        let (expired_run, slow_run) = apply_timeout_rules(
            &mut st, now + 10_000, &is_restored_running, &never_waiting, &delivering, true,
        );
        assert_eq!(expired_run.len(), 1);
        assert_eq!(expired_run[0].id, "p-stuck-idle");
        assert_eq!(slow_run.iter().filter(|p| p.id == "p-restore").count(), 1);

        // 3) turn 完成切到 awaiting_review：进入回复在途保护不误删，直到 on_task_turn_completed 正常 FIFO 取走回传。
        let is_delivering_after_stop = |t: &str| t == "restored-task" || t == "delivering-task";
        let (expired_stop, slow_stop) = apply_timeout_rules(
            &mut st, now + 20_000, &never_running, &never_waiting, &is_delivering_after_stop, true,
        );
        assert!(expired_stop.is_empty(), "Stop 后切 awaiting_review 后回复正在发送途中绝不判孤儿");
        assert!(slow_stop.is_empty());
        let popped = pop_fifo_pending_for_task(&mut st.pending_replies, "restored-task");
        assert!(popped.is_some(), "正常 Stop 回传路径仍能拿到期望回复");

        // 4) 剩余等待项若随后真正离开回复在途/运行态（非 running、非 waiting、非 delivering），宽限期后仍按原设计判孤儿清理。
        let (expired_after_leave, _) = apply_timeout_rules(
            &mut st, now + 30_000, &never_running, &never_waiting, &never_running, true,
        );
        assert_eq!(expired_after_leave.len(), 1);
        assert_eq!(expired_after_leave[0].id, "p-delivering");
        assert!(st.pending_replies.is_empty());
    }

    #[test]
    fn owner_bind_window_consumed_once_and_expires_cleanly() {
        let mut st = RemoteHubState::default();
        assert!(!consume_bind_window_in(&mut st, "wechat", 1000));
        open_bind_window_in(&mut st, "wechat", 1000);
        assert_eq!(st.owner_bind_windows.get("wechat"), Some(&(1000 + OWNER_BIND_TTL_MS)));
        assert!(!consume_bind_window_in(&mut st, "feishu", 2000), "其他渠道窗口互不影响");
        assert!(consume_bind_window_in(&mut st, "wechat", 2000), "窗口内首次消费成功");
        assert!(!consume_bind_window_in(&mut st, "wechat", 2001), "消费一次后立即失效防抢绑");
        // 过期窗口不可消费且被清理
        open_bind_window_in(&mut st, "feishu", 1000);
        assert!(!consume_bind_window_in(&mut st, "feishu", 1000 + OWNER_BIND_TTL_MS + 1));
        assert!(st.owner_bind_windows.is_empty());
        // serde camelCase 字段名验证
        open_bind_window_in(&mut st, "wechat", 5000);
        let raw = serde_json::to_string(&st).unwrap();
        assert!(raw.contains("\"ownerBindWindows\""));
        let back: RemoteHubState = serde_json::from_str(&raw).unwrap();
        assert_eq!(back.owner_bind_windows.get("wechat"), Some(&(5000 + OWNER_BIND_TTL_MS)));
        let hs = HubSettings { default_project_id: Some("p-remote-default".to_string()) };
        let raw2 = serde_json::to_string(&hs).unwrap();
        assert_eq!(raw2, "{\"defaultProjectId\":\"p-remote-default\"}");
        let back2: HubSettings = serde_json::from_str(&raw2).unwrap();
        assert_eq!(back2.default_project_id.as_deref(), Some("p-remote-default"));
        let back_empty: HubSettings = serde_json::from_str("{}").unwrap();
        assert!(back_empty.default_project_id.is_none());
        clear_bind_window_in(&mut st, "wechat");
        assert!(st.owner_bind_windows.is_empty());
    }

    #[test]
    fn task_origin_map_caps_at_500_and_keeps_newest() {
        let mut items = BTreeMap::new();
        for i in 0..520_i64 {
            upsert_task_origin_in(
                &mut items,
                &format!("t{i}"),
                TaskOriginEntry { channel: "wechat".into(), chat_key: "u".into(), updated_at: i },
            );
        }
        assert_eq!(items.len(), 500);
        assert!(!items.contains_key("t0"), "oldest evicted");
        assert!(items.contains_key("t519"), "newest kept");
    }

    #[test]
    fn human_notify_targets_include_peers_silent_over_24h_and_dedup() {
        let now = 100_000_000i64;
        let peer = |ch: &str, key: &str, age_ms: i64| RemotePeer {
            channel: ch.into(),
            chat_key: key.into(),
            updated_at: now - age_ms,
        };
        let peers = vec![
            peer("feishu", "fs-self", 72 * 3600 * 1000), // 超 72h 未入站仍可推
            peer("feishu", "fs-self", 30 * 60 * 1000),   // 同聊天重复条目去重
            peer("feishu", "   ", 10_000),               // 空白 chat_key 跳过
            peer("desktop", "desk-1", 1_000),            // 非远程渠道跳过
            peer("wechat", "wx-old", 60_000),            // 已下线的微信渠道跳过
            peer("feishu", "fs-recent", 60_000),         // 最近活跃聊天同样包含
        ];
        let targets = select_human_notify_targets(&peers);
        let pairs: Vec<(&str, &str)> = targets.iter().map(|p| (p.channel.as_str(), p.chat_key.as_str())).collect();
        assert_eq!(pairs, vec![("feishu", "fs-self"), ("feishu", "fs-recent")]);


        // 超过 50 条同样封顶，且空输入返回空
        let many: Vec<RemotePeer> = (0..80).map(|i| peer("feishu", &format!("k{i}"), 10 * 24 * 3600 * 1000)).collect();
        assert_eq!(select_human_notify_targets(&many).len(), 50);
        assert!(select_human_notify_targets(&[]).is_empty());
    }


    #[test]
    fn prune_retired_remote_channel_entries_removes_wechat_only() {
        let mut st = RemoteHubState {
            peers: vec![
                RemotePeer { channel: "wechat".into(), chat_key: "wx".into(), updated_at: 1 },
                RemotePeer { channel: "feishu".into(), chat_key: "fs".into(), updated_at: 2 },
            ],
            pending_replies: vec![PendingReply { id: "w".into(), channel: "wechat".into(), chat_key: "wx".into(), task_id: "t1".into(), project_id: "p1".into(), user_text: "u".into(), created_at: 1, slow_notified: false, last_activity_at: None }],
            pending_clarifies: vec![PendingClarify { channel: "wechat".into(), chat_key: "wx".into(), prompt: "x".into(), project_id: None, created_at: 1, image_paths: vec![] }],
            perm_pushes: vec![PermPushEntry { task_id: "t1".into(), channel: "wechat".into(), chat_key: "wx".into(), kind: "permission_prompt".into(), notified_at: 1 }],
            owner_bind_windows: std::iter::once(("wechat".to_string(), 123)).collect(),
            last_turns: std::iter::once(("wechat\nwx".to_string(), RemoteLastTurn { prompt: "old".into(), task_id: None, collab_run_id: None, ts: 1 })).collect(),
            ..Default::default()
        };
        st.last_turns.insert("feishu\nfs".into(), RemoteLastTurn { prompt: "keep".into(), task_id: Some("t2".into()), collab_run_id: None, ts: 2 });
        prune_retired_remote_channel_entries(&mut st);
        assert_eq!(st.peers.len(), 1);
        assert_eq!(st.peers[0].channel, "feishu");
        assert!(st.pending_replies.is_empty());
        assert!(st.pending_clarifies.is_empty());
        assert!(st.perm_pushes.is_empty());
        assert!(st.owner_bind_windows.is_empty());
        assert_eq!(st.last_turns.len(), 1);
        assert!(st.last_turns.contains_key("feishu\nfs"));
    }

    #[test]
    fn permission_gate_prefers_visible_screen_grid_and_ignores_stale_raw_tail() {
        use crate::pty_screen::PtyScreenGrid;
        let mut g = PtyScreenGrid::new(100, 30);
        g.feed(b"\x1b[2J\x1b[1;1HDo you want to proceed?\r\n\xe2\x9d\xaf 1. Yes\r\n  2. No\r\nEsc to cancel \xc2\xb7 Tab to amend");
        let open_screen = g.text();
        let stale_raw = "Do you want to proceed? ❯1.Yes 2.No Esc to cancel";
        assert!(screen_gate_has_permission_dialog(Some(&open_screen), Some(stale_raw)));

        // 桌面已 ESC 处理：可见屏幕已是空闲输入框，而旧 32KB raw 尾帧仍残留权限字样 → 硬门必须放行返回 false（拒绝写键）
        g.feed("\x1b[2J\x1b[1;1H✻ Worked for 5s\r\n❯ \r\n⏵⏵ bypass permissions on".as_bytes());
        let idle_screen = g.text();
        assert!(!screen_gate_has_permission_dialog(Some(&idle_screen), Some(stale_raw)));
        assert!(!screen_gate_has_permission_dialog(Some(""), Some(stale_raw)), "已记录的空屏绝不回翻旧原始字节");
        assert!(screen_gate_has_permission_dialog(None, Some(stale_raw)), "网格未记录时才兼容回退原始尾帧");
    }

    #[test]
    fn question_summary_extracts_latest_unanswered_with_redaction_and_truncation() {
        let line = |v: Value| serde_json::to_string(&v).unwrap();
        let old_use = line(json!({
            "type": "assistant",
            "message": {"role": "assistant", "content": [{"type": "tool_use", "id": "t_old", "name": "AskUserQuestion", "input": {"questions": [{"question": "旧问题：是否继续？", "options": [{"label": "旧选项A"}]}]}}]}
        }));
        let old_result = line(json!({
            "type": "user",
            "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t_old", "content": "answered"}]}
        }));
        assert!(extract_pending_question_summary_from_jsonl(&format!("{old_use}\n{old_result}\n")).is_none(), "已作答提问不再提醒");

        let bash_only = line(json!({
            "type": "assistant",
            "message": {"role": "assistant", "content": [{"type": "tool_use", "id": "t_bash", "name": "Bash", "input": {"command": "ls"}}]}
        }));
        assert!(extract_pending_question_summary_from_jsonl(&bash_only).is_none(), "普通工具不是提问");

        let long_tok = "ab12".repeat(20); // 80 字符 token 形态字符串
        let new_use = line(json!({
            "type": "assistant",
            "message": {
                "role": "assistant",
                "content": [{
                    "type": "tool_use",
                    "id": "t_new",
                    "name": "AskUserQuestion",
                    "input": {
                        "questions": [
                            {
                                "question": "是否现在启用 ST 剔除？\n请选一项",
                                "options": [
                                    {"label": "剔除并立即清仓 ST"},
                                    {"label": long_tok},
                                    {"label": "只剔后续信号"},
                                    {"label": "保持现状"},
                                    {"label": "选项五"},
                                    {"label": "选项六"}
                                ]
                            },
                            {"question": "第二题：剔除顺序？", "options": [{"label": "先取 TopK 再剔 ST"}]}
                        ]
                    }
                }]
            }
        }));
        let jsonl = format!("{old_use}\n{old_result}\n{{broken line\n{bash_only}\n{new_use}\n");
        let summary = extract_pending_question_summary_from_jsonl(&jsonl).expect("有未答提问应给出摘要");
        assert!(summary.contains("是否现在启用 ST 剔除？ 请选一项"), "控制换行被压成空格：{summary}");
        assert!(summary.contains("剔除并立即清仓 ST"));
        assert!(summary.contains("等 6 项"), "超过 4 个选项提示总数：{summary}");
        assert!(summary.contains("2）第二题：剔除顺序？"), "实际摘要：{summary}");
        assert!(summary.contains("<长串已省略>"), "长 token 形态 label 必须脱敏：{summary}");
        assert!(!summary.contains("ab12ab12ab12ab12"), "不得泄露原始长 token");
        assert!(!summary.contains("旧问题") && !summary.contains("旧选项A"), "不展示已作答的旧问题：{summary}");

        // 新提问也已作答后返回 None
        let new_result = line(json!({
            "type": "user",
            "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t_new", "content": "done"}]}
        }));
        assert!(extract_pending_question_summary_from_jsonl(&format!("{jsonl}{new_result}\n")).is_none());
    }

    #[test]
    fn elicitation_dialog_notify_targets_skip_30min_filter_and_permission_keeps_it() {
        let now = 10_000_000_000i64;
        let peer = |ch: &str, key: &str, age_ms: i64| RemotePeer {
            channel: ch.into(),
            chat_key: key.into(),
            updated_at: now - age_ms,
        };
        let st = RemoteHubState {
            peers: vec![
                peer("feishu", "fs-old", 5 * 3600 * 1000), // 5h 未入站：权限不推，提问要推
                peer("feishu", "fs-recent", 60_000),
                peer("feishu", "fs-old", 3 * 3600 * 1000), // 重复 fs-old（仍超 30min），提问分支应去重
                peer("feishu", "   ", 1_000),
                peer("wechat", "wx", 1_000),
            ],
            ..Default::default()
        };
        let perm_targets = select_attention_notify_targets_in(&st, "permission_prompt", now);
        let perm_keys: Vec<&str> = perm_targets.iter().map(|p| p.chat_key.as_str()).collect();
        assert_eq!(perm_keys, vec!["fs-recent"], "权限审批提醒仍只推近 30 分钟活跃聊天");

        let ask_targets = select_attention_notify_targets_in(&st, "elicitation_dialog", now);
        let ask_keys: Vec<&str> = ask_targets.iter().map(|p| p.chat_key.as_str()).collect();
        assert_eq!(ask_keys, vec!["fs-old", "fs-recent"], "提问提醒不按 30 分钟截断、仅飞书且去重");
    }
}
