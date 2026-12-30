//! 统一会话历史记录（`docs/dispatcher-prd.md` §5.1 FR-3b）：
//! - 落盘 `~/.nezha/unified-session/records.json`（0700/0600 原子写，最多 200 条）；
//! - 前端统一入口派发经 `unified_session_record_activity` 写入排队/等待回复记录（按 `requestId` 幂等）；
//! - 会话一轮结束（`Stop` 输出安静后 emit `awaiting_review`）由 `record_stopped_turn` 用 `extract_task_facts`
//!   提取本轮原始用户输入（引用原话）与最终回复，回填给该任务最早匹配待回复记录（FIFO 一一对应）；
//!   **只记录统一入口产生的对话**：用户直接在左侧/终端输入的轮次不新建记录；旧 `source="terminal"` 记录读取过滤、写盘清理；
//! - 每次变更 emit `unified-session:changed` 通知前端刷新。

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};

use crate::autonomy::store::{hash16_hex, read_json_from, truncate_chars, write_json_atomic};

const MAX_RECORDS: usize = 200;
const MAX_USER_CHARS: usize = 600;
const MAX_REPLY_CHARS: usize = 3000;
const DUP_REPLY_WINDOW_MS: i64 = 120_000;
/// 孤儿 `queued` 记录收口宽限期：保护 `followUpOnTask` 预写 `queued` 卡后到 `enqueueItem` 入队之间的在途窗口。
const ORPHAN_QUEUED_GRACE_MS: i64 = 120_000;
/// 任务终态 `waiting_reply` 对账宽限期：仅对超 90s 未更新且任务已终态、当前无活 PTY 的卡片自愈，
/// 保护退出前最后一刻正在落盘的 Stop 回填与立即 resume 拉起新 PTY 的窗口。
const ORPHAN_WAITING_TERMINAL_GRACE_MS: i64 = 90_000;
const NOTE_EXIT_NO_REPLY: &str =
    "会话已退出，本轮未收到完成回调（可能已手动中断或拒绝工具调用后退出）；可点「回复继续处理」继续。";
const NOTE_EXIT_LEFT_OVER: &str =
    "会话进程已退出，该条未获得单独回复；可点「回复继续处理」继续。";
const NOTE_CANCELLED_WAITING: &str =
    "任务已取消，结束该轮等待；可点「回复继续处理」重新发送。";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UnifiedSessionRecord {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default)]
    pub task_title: String,
    pub user_text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_path: Option<String>,
    pub status: String,
    pub source: String,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collab_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to_record_id: Option<String>,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct UnifiedActivityInput {
    pub kind: String,
    #[serde(default)]
    pub request_id: Option<String>,
    pub prompt: String,
    #[serde(default)]
    pub task_id: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub task_label: Option<String>,
    #[serde(default)]
    pub reply_text: Option<String>,
    #[serde(default)]
    pub collab_run_id: Option<String>,
    #[serde(default)]
    pub reply_to_record_id: Option<String>,
}

pub(crate) struct TurnReplyInput {
    task_id: String,
    project_id: Option<String>,
    session_id: Option<String>,
    session_path: Option<String>,
    orig_user: String,
    reply_text: String,
}

fn store_lock() -> &'static Mutex<()> {
    static L: OnceLock<Mutex<()>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(()))
}

fn records_file_path() -> Result<PathBuf, String> {
    let home = crate::platform::home_dir().ok_or_else(|| "no home dir".to_string())?;
    let dir = home.join(".nezha").join("unified-session");
    crate::autonomy::store::ensure_private_dir(&dir)?;
    Ok(dir.join("records.json"))
}

fn sort_newest_first(list: &mut Vec<UnifiedSessionRecord>) {
    list.sort_by(|a, b| b.created_at.cmp(&a.created_at).then_with(|| b.id.cmp(&a.id)));
}

fn prune_and_save(path: &Path, list: &mut Vec<UnifiedSessionRecord>) -> Result<(), String> {
    sort_newest_first(list);
    if list.len() > MAX_RECORDS {
        list.truncate(MAX_RECORDS);
    }
    write_json_atomic(path, list)
}

/// 规范化 prompt 用于跨「前端派发文本」与「JSONL 用户消息」匹配：剥离 `[from: ...]` 前缀、压缩空白。
pub(crate) fn normalize_prompt_match(s: &str) -> String {
    let mut t = s.trim();
    for _ in 0..2 {
        if t.starts_with("[from: ") {
            if let Some(nl) = t.find('\n') {
                t = t[nl + 1..].trim();
            } else {
                break;
            }
        }
    }
    t.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) fn prompt_texts_match(a: &str, b: &str) -> bool {
    let na = normalize_prompt_match(a);
    let nb = normalize_prompt_match(b);
    if na.is_empty() || nb.is_empty() {
        return false;
    }
    if na == nb {
        return true;
    }
    let ca: String = na.chars().take(120).collect();
    let cb: String = nb.chars().take(120).collect();
    ca == cb
}

fn clean_user_text(raw: &str) -> String {
    let clean = crate::telemetry::redact::redact_text(raw);
    truncate_chars(clean.trim(), MAX_USER_CHARS).0
}

fn clean_reply_text(raw: &str) -> String {
    truncate_chars(raw.trim(), MAX_REPLY_CHARS).0
}

fn fallback_title(project_id: Option<&str>) -> String {
    project_id
        .and_then(|pid| {
            crate::storage::load_projects()
                .ok()?
                .into_iter()
                .find(|p| p.id == pid)
                .map(|p| p.name)
        })
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| "新会话".to_string())
}

/// 纯函数：应用前端派发活动（queued / delivered / waiting_reply / auto_collab），返回是否有记录变更。
pub(crate) fn apply_activity_in(list: &mut Vec<UnifiedSessionRecord>, a: &UnifiedActivityInput, now: i64) -> bool {
    let req_id = a.request_id.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    let user_text = clean_user_text(&a.prompt);
    let label_opt = a.task_label.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let title = label_opt
        .map(|s| truncate_chars(s, 40).0)
        .unwrap_or_else(|| {
            if !user_text.is_empty() {
                truncate_chars(&user_text, 24).0
            } else {
                fallback_title(a.project_id.as_deref())
            }
        });

    match a.kind.as_str() {
        "queued" => {
            if let Some(rid) = req_id.as_deref() {
                if list.iter().any(|r| r.request_id.as_deref() == Some(rid)) {
                    return false;
                }
            }
            list.push(UnifiedSessionRecord {
                id: format!("us_{}", &hash16_hex(&format!("{req_id:?}:{now}"))[..12]),
                request_id: req_id,
                task_id: a.task_id.clone(),
                project_id: a.project_id.clone(),
                task_title: title,
                user_text,
                reply_text: None,
                session_id: None,
                session_path: None,
                status: "queued".into(),
                source: "unified".into(),
                created_at: now,
                updated_at: now,
                finished_at: None,
                collab_run_id: a.collab_run_id.clone(), reply_to_record_id: a.reply_to_record_id.clone(),
            });
            true
        }
        "delivered" | "waiting_reply" => {
            // 先按 requestId 精确找到 queued 记录原地更新（保证 3 条排队各自对应自己的记录）
            let mut found_idx = req_id.as_deref().and_then(|rid| list.iter().position(|r| r.request_id.as_deref() == Some(rid)));
            if found_idx.is_none() {
                // 兜底：该 task 下最老的匹配 prompt 的 queued 记录
                found_idx = list
                    .iter()
                    .enumerate()
                    .filter(|(_, r)| {
                        r.status == "queued"
                            && a.task_id.is_some()
                            && r.task_id.as_deref() == a.task_id.as_deref()
                            && prompt_texts_match(&r.user_text, &user_text)
                    })
                    .map(|(i, _)| i)
                    .min_by_key(|i| list[*i].created_at);
            }
            if let Some(idx) = found_idx {
                let r = &mut list[idx];
                r.status = "waiting_reply".into();
                r.updated_at = now;
                if a.task_id.is_some() {
                    r.task_id = a.task_id.clone();
                }
                if a.project_id.is_some() {
                    r.project_id = a.project_id.clone();
                }
                if !user_text.is_empty() {
                    r.user_text = user_text;
                }
                if a.reply_to_record_id.is_some() {
                    r.reply_to_record_id = a.reply_to_record_id.clone();
                }
                // 早期无 taskName 时落的占位标题（如旧版「会话 179066...」或「新会话」）在拿到真实标签后回填
                if let Some(lbl) = label_opt {
                    if r.task_title == "新会话" || r.task_title.starts_with("会话 ") {
                        r.task_title = truncate_chars(lbl, 40).0;
                    }
                }
                return true;
            }
            if !user_text.is_empty() {
                list.push(UnifiedSessionRecord {
                    id: format!("us_{}", &hash16_hex(&format!("d:{req_id:?}:{now}:{}", user_text.len()))[..12]),
                    request_id: req_id,
                    task_id: a.task_id.clone(),
                    project_id: a.project_id.clone(),
                    task_title: title,
                    user_text,
                    reply_text: None,
                    session_id: None,
                    session_path: None,
                    status: "waiting_reply".into(),
                    source: "unified".into(),
                    created_at: now,
                    updated_at: now,
                    finished_at: None,
                    collab_run_id: a.collab_run_id.clone(), reply_to_record_id: a.reply_to_record_id.clone(),
                });
                return true;
            }
            false
        }
        "auto_collab" => {
            if let Some(rid) = req_id.as_deref() {
                if list.iter().any(|r| r.request_id.as_deref() == Some(rid)) {
                    return false;
                }
            }
            list.push(UnifiedSessionRecord {
                id: format!("us_{}", &hash16_hex(&format!("c:{req_id:?}:{now}"))[..12]),
                request_id: req_id,
                task_id: None,
                project_id: a.project_id.clone(),
                task_title: if title.starts_with("会话 ") { "多模型协同".into() } else { title },
                user_text,
                reply_text: Some("已自动进入多模型协同（Planner → Executor → 交叉 Reviewer），进度见底部协同进度卡；点此条可打开目标项目。".into()),
                session_id: None,
                session_path: None,
                status: "collab".into(),
                source: "unified".into(),
                created_at: now,
                updated_at: now,
                finished_at: Some(now),
                collab_run_id: a.collab_run_id.clone(), reply_to_record_id: a.reply_to_record_id.clone(),
            });
            true
        }
        "collab_steer_turn" => {
            // 右侧统一输入框被分拣到协同总控的一轮对话：先落「正在回复」，总控回复后按同一 requestId 原地回填
            let reply_clean = a.reply_text.as_deref().map(clean_reply_text).filter(|s| !s.is_empty());
            let has_reply = reply_clean.is_some();
            let next_status = if has_reply { "completed" } else { "waiting_reply" }.to_string();
            if let Some(rid) = req_id.as_deref() {
                if let Some(idx) = list.iter().position(|r| r.request_id.as_deref() == Some(rid)) {
                    let r = &mut list[idx];
                    r.status = next_status;
                    r.updated_at = now;
                    if has_reply {
                        r.finished_at = Some(now);
                        r.reply_text = reply_clean;
                    }
                    if let Some(lbl) = label_opt {
                        r.task_title = truncate_chars(lbl, 40).0;
                    }
                    if let Some(cr) = a.collab_run_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                        r.collab_run_id = Some(cr.to_string());
                    }
                    if a.reply_to_record_id.is_some() {
                        r.reply_to_record_id = a.reply_to_record_id.clone();
                    }
                    return true;
                }
            }
            if user_text.is_empty() {
                return false;
            }
            list.push(UnifiedSessionRecord {
                id: format!("us_{}", &hash16_hex(&format!("st:{req_id:?}:{now}:{}", user_text.len()))[..12]),
                request_id: req_id,
                task_id: None,
                project_id: a.project_id.clone(),
                task_title: title,
                user_text,
                reply_text: reply_clean,
                session_id: None,
                session_path: None,
                status: next_status,
                source: "unified".into(),
                created_at: now,
                updated_at: now,
                finished_at: if has_reply { Some(now) } else { None },
                collab_run_id: a.collab_run_id.clone(), reply_to_record_id: a.reply_to_record_id.clone(),
            });
            true
        }
        "close_reply_record" => {
            // 定向追问因目标卡在 input_required / 唤醒失败未能发出：立即把 pending 卡关成「已完成」并写明原因，防永远转圈
            let Some(rid) = req_id.as_deref() else { return false; };
            let Some(idx) = list.iter().position(|r| r.request_id.as_deref() == Some(rid)) else { return false; };
            let msg = a
                .reply_text
                .as_deref()
                .map(clean_reply_text)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "本条追问未能送达，请打开原会话后重试。".into());
            let r = &mut list[idx];
            r.status = "completed".into();
            r.reply_text = Some(msg);
            r.finished_at = Some(now);
            r.updated_at = now;
            true
        }
        _ => false,
    }
}

/// 纯函数：某会话一轮结束回填回复。FIFO 严格配对：优先找 prompt 匹配的最早未完成记录，其次最早的 `waiting_reply`；
/// 无匹配统一入口待回复记录时返回 false、不新建记录（用户直接在左侧/终端聊的轮次不进统一会话时间线）。
pub(crate) fn record_turn_reply_in(list: &mut Vec<UnifiedSessionRecord>, t: &TurnReplyInput, now: i64) -> bool {
    let orig = clean_user_text(&t.orig_user);
    if orig.is_empty() {
        return false;
    }
    let reply = clean_reply_text(&t.reply_text);
    let reply_final = if reply.is_empty() { "（本轮已结束，详细输出请点击查看会话窗口。）".to_string() } else { reply };

    // 去重：同任务、同原话、同回复，且刚完成（120s 内）→ 同一轮重复 Stop，跳过
    let dup = list.iter().any(|r| {
        r.status == "completed"
            && r.task_id.as_deref() == Some(t.task_id.as_str())
            && r.finished_at.map(|ft| now.saturating_sub(ft) < DUP_REPLY_WINDOW_MS).unwrap_or(false)
            && prompt_texts_match(&r.user_text, &orig)
            && r.reply_text.as_deref() == Some(reply_final.as_str())
    });
    if dup {
        return false;
    }

    // 1) prompt 文本匹配的最早未完成记录（queued 或 waiting_reply）
    let mut target_idx: Option<usize> = list
        .iter()
        .enumerate()
        .filter(|(_, r)| {
            (r.status == "queued" || r.status == "waiting_reply")
                && r.task_id.as_deref() == Some(t.task_id.as_str())
                && prompt_texts_match(&r.user_text, &orig)
        })
        .map(|(i, _)| i)
        .min_by_key(|i| list[*i].created_at);

    // 2) 兜底：该任务最早的 waiting_reply（覆盖 bracketed paste / 微差前缀情况）
    if target_idx.is_none() {
        target_idx = list
            .iter()
            .enumerate()
            .filter(|(_, r)| r.status == "waiting_reply" && r.task_id.as_deref() == Some(t.task_id.as_str()))
            .map(|(i, _)| i)
            .min_by_key(|i| list[*i].created_at);
    }

    if let Some(idx) = target_idx {
        let r = &mut list[idx];
        r.reply_text = Some(reply_final);
        r.status = "completed".into();
        r.finished_at = Some(now);
        r.updated_at = now;
        if !t.session_id.as_deref().unwrap_or("").is_empty() {
            r.session_id = t.session_id.clone();
        }
        if !t.session_path.as_deref().unwrap_or("").is_empty() {
            r.session_path = t.session_path.clone();
        }
        if r.project_id.is_none() {
            r.project_id = t.project_id.clone();
        }
        return true;
    }

    false
}

/// 纯函数：把某任务仍处于 `queued` / `waiting_reply` 的记录统一关闭为 `completed` 并写入说明，
/// 用于超时、失败、被中断/拒绝后停下等不会再触发正常 Stop 回填的场景，避免卡片永久转圈。
pub(crate) fn close_waiting_records_for_task_in(
    list: &mut Vec<UnifiedSessionRecord>,
    task_id: &str,
    note: &str,
    now: i64,
) -> bool {
    let mut changed = false;
    for r in list.iter_mut() {
        if r.task_id.as_deref() == Some(task_id) && (r.status == "queued" || r.status == "waiting_reply") {
            r.status = "completed".into();
            r.reply_text = Some(note.to_string());
            r.finished_at = Some(now);
            r.updated_at = now;
            changed = true;
        }
    }
    changed
}

/// 后台直接关闭某任务的统一会话未完成卡片并通知前端刷新（不阻塞主线程调用方时使用）。
pub(crate) fn close_task_waiting_records(app: &AppHandle, task_id: &str, note: &str) {
    let now = chrono::Local::now().timestamp_millis();
    if let Ok(true) = mutate_records(|list| close_waiting_records_for_task_in(list, task_id, note, now)) {
        notify_changed(app);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LastContentKind {
    Prompt,
    Text,
    ToolUse,
    ToolResult,
}

/// 纯函数：流式提取「最后一轮干净完成」的真实用户原话与助手回复。
/// 只有最后一条内容型消息（user/assistant，忽略 system/attachment/snapshot 等非内容行）是 assistant 纯文本、
/// 且该用户原话之后确实出现过 assistant 文本时才返回 `Some`。
/// 中途 Esc 中断（尾部是拒绝 tool_result 或中断提示）、assistant 停在 tool_use 等未完成轮一律返回 `None`，
/// 避免把上一轮的旧回复错填给本轮未答完的提问。
pub(crate) fn extract_clean_final_turn_reply_from_reader<R: BufRead>(reader: R) -> Option<(String, String)> {
    let mut last_prompt = String::new();
    let mut last_reply = String::new();
    let mut last_kind: Option<LastContentKind> = None;

    for line_res in reader.lines() {
        let Ok(line) = line_res else { continue };
        if line.trim().is_empty() || line.len() > 2 * 1024 * 1024 {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
        if value.get("isSidechain").and_then(serde_json::Value::as_bool).unwrap_or(false) {
            continue;
        }
        let is_meta = value.get("isMeta").and_then(serde_json::Value::as_bool).unwrap_or(false);
        match value.get("type").and_then(serde_json::Value::as_str).unwrap_or("") {
            "user" if !is_meta => {
                let Some(content) = value.get("message").and_then(|m| m.get("content")) else { continue };
                match content {
                    serde_json::Value::String(s) => {
                        let t = s.trim();
                        if t.is_empty() || crate::session::is_local_command_echo(t) {
                            continue;
                        }
                        last_prompt = crate::telemetry::redact::redact_text(t);
                        last_reply.clear();
                        last_kind = Some(LastContentKind::Prompt);
                    }
                    serde_json::Value::Array(blocks) => {
                        if blocks.iter().any(|b| b.get("type").and_then(serde_json::Value::as_str) == Some("tool_result")) {
                            last_kind = Some(LastContentKind::ToolResult);
                        }
                    }
                    _ => {}
                }
            }
            "assistant" => {
                let Some(blocks) = value.get("message").and_then(|m| m.get("content")).and_then(serde_json::Value::as_array) else {
                    continue;
                };
                let mut last_text_in_msg: Option<String> = None;
                let mut has_tool_use = false;
                for block in blocks {
                    match block.get("type").and_then(serde_json::Value::as_str) {
                        Some("text") => {
                            if let Some(t) = block.get("text").and_then(serde_json::Value::as_str).map(str::trim).filter(|t| !t.is_empty()) {
                                last_text_in_msg = Some(crate::telemetry::redact::redact_text(t));
                            }
                        }
                        Some("tool_use") => has_tool_use = true,
                        _ => {}
                    }
                }
                if let Some(t) = last_text_in_msg {
                    last_reply = t;
                }
                if has_tool_use {
                    last_kind = Some(LastContentKind::ToolUse);
                } else if !last_reply.is_empty() {
                    last_kind = Some(LastContentKind::Text);
                }
            }
            _ => {}
        }
    }

    if last_kind == Some(LastContentKind::Text) && !last_prompt.trim().is_empty() && !last_reply.trim().is_empty() {
        Some((last_prompt, last_reply))
    } else {
        None
    }
}

pub(crate) fn extract_clean_final_turn_reply(session_path: &str) -> Option<(String, String)> {
    if session_path.trim().is_empty() {
        return None;
    }
    let file = std::fs::File::open(session_path).ok()?;
    extract_clean_final_turn_reply_from_reader(BufReader::new(file))
}

/// 纯函数：只收口仍为 `waiting_reply` 的目标任务记录（绝不触碰 `queued` 排队项、`collab` 卡或已 `completed` 卡），
/// 并遵守 `min_age_ms` 宽限期，防止误伤刚写入或刚 resume 到的新一轮卡片。
pub(crate) fn close_terminal_waiting_only_in(
    list: &mut Vec<UnifiedSessionRecord>,
    task_notes: &HashMap<String, String>,
    now: i64,
    min_age_ms: i64,
) -> bool {
    let mut changed = false;
    for r in list.iter_mut() {
        if r.status != "waiting_reply" {
            continue;
        }
        let Some(tid) = r.task_id.as_deref() else { continue };
        let Some(note) = task_notes.get(tid) else { continue };
        if now.saturating_sub(r.updated_at) < min_age_ms {
            continue;
        }
        r.status = "completed".into();
        r.reply_text = Some(note.clone());
        r.finished_at = Some(now);
        r.updated_at = now;
        changed = true;
    }
    changed
}

/// PTY 退出时（非 App 正常退出）结算该任务遗留的 `waiting_reply` 卡：
/// - 若最后一轮在 JSONL 中干净完成（常见于 `/exit` 太快、Stop 还在等输出安静）：用真实回复回填；
/// - 若最后一轮被中断/未产生回复或有多余在等卡：写明原因关闭为 `completed`，保留「回复继续处理」入口；
/// - 全程以 `is_live()`（当前 `TaskManager` 是否又持有该 task 的活 PTY 子进程）做护栏，已拉起新进程则绝不动卡。
pub(crate) fn settle_task_exit_cards(
    app: &AppHandle,
    task_id: &str,
    session_id: Option<String>,
    session_path: Option<String>,
    final_turn: Option<(String, String)>,
    cancelled: bool,
) {
    if task_id.trim().is_empty() {
        return;
    }
    let is_live = || {
        let tm = app.state::<crate::TaskManager>();
        let live = tm.child_handles.lock().contains_key(task_id);
        live
    };
    let now = chrono::Local::now().timestamp_millis();
    let note = if cancelled {
        NOTE_CANCELLED_WAITING.to_string()
    } else if final_turn.is_some() {
        NOTE_EXIT_LEFT_OVER.to_string()
    } else {
        NOTE_EXIT_NO_REPLY.to_string()
    };
    let mut notes = HashMap::new();
    notes.insert(task_id.to_string(), note);

    if is_live() {
        return;
    }
    let changed = mutate_records(|list| {
        if is_live() {
            return false;
        }
        let mut changed = false;
        if let Some((orig_user, reply_text)) = final_turn.as_ref() {
            let input = TurnReplyInput {
                task_id: task_id.to_string(),
                project_id: None,
                session_id: session_id.clone(),
                session_path: session_path.clone(),
                orig_user: orig_user.clone(),
                reply_text: reply_text.clone(),
            };
            if record_turn_reply_in(list, &input, now) {
                changed = true;
            }
        }
        if close_terminal_waiting_only_in(list, &notes, now, 0) {
            changed = true;
        }
        changed
    });
    if let Ok(true) = changed {
        notify_changed(app);
    }
}

/// 读取时自愈：把「`waiting_reply` 超 90s 未更新、任务在 `tasks.json` 已是终态且当前无活 PTY」的历史遗留卡收口。
/// 平时没有候选卡直接返回 false、零磁盘 IO；只对候选卡所在项目读取 `tasks.json` 与必要的会话 JSONL 尾部事实。
pub(crate) fn reconcile_terminal_task_waiting_from_storage(
    list: &mut Vec<UnifiedSessionRecord>,
    live_pty_ids: &HashSet<String>,
    now: i64,
) -> bool {
    let last_live: HashMap<String, String> = crate::event_watcher::last_status().lock().clone();
    let is_busy = |tid: &str| {
        live_pty_ids.contains(tid)
            || last_live
                .get(tid)
                .map(|s| matches!(s.as_str(), "running" | "pending" | "input_required"))
                .unwrap_or(false)
    };
    let mut candidate_tasks: HashSet<String> = HashSet::new();
    let mut candidate_projects: HashSet<String> = HashSet::new();
    let mut has_unscoped = false;
    for r in list.iter().filter(|r| r.status == "waiting_reply") {
        if now.saturating_sub(r.updated_at) < ORPHAN_WAITING_TERMINAL_GRACE_MS {
            continue;
        }
        let Some(tid) = r.task_id.as_deref().filter(|s| !s.is_empty()) else { continue };
        if is_busy(tid) {
            continue;
        }
        candidate_tasks.insert(tid.to_string());
        match r.project_id.as_deref().filter(|s| !s.is_empty()) {
            Some(pid) => {
                candidate_projects.insert(pid.to_string());
            }
            None => has_unscoped = true,
        }
    }
    if candidate_tasks.is_empty() {
        return false;
    }

    let Ok(projects) = crate::storage::load_projects() else { return false };
    let mut status_by_task: HashMap<String, String> = HashMap::new();
    let mut meta_by_task: HashMap<String, (Option<String>, Option<String>)> = HashMap::new();
    for p in projects {
        if !has_unscoped && !candidate_projects.contains(&p.id) {
            continue;
        }
        let Ok(tasks) = crate::storage::load_project_tasks(p.id.clone()) else { continue };
        for t in tasks {
            if candidate_tasks.contains(&t.id)
                && matches!(t.status.as_str(), "done" | "cancelled" | "interrupted" | "failed")
                && !is_busy(&t.id)
            {
                status_by_task.insert(t.id.clone(), t.status.clone());
                meta_by_task.insert(t.id.clone(), (t.claude_session_id, t.claude_session_path));
            }
        }
    }
    if status_by_task.is_empty() {
        return false;
    }

    let mut changed = false;
    // 先在锁内做纯记录回填（不读 JSONL），随后统一收口仍处 waiting_reply 的卡
    let mut notes = HashMap::new();
    for (tid, st) in &status_by_task {
        let note = match st.as_str() {
            "cancelled" => NOTE_CANCELLED_WAITING.to_string(),
            "interrupted" => "会话已中断，结束该轮等待；可点「回复继续处理」唤醒继续。".to_string(),
            "failed" => "本轮执行未正常完成（任务已失败），结束等待；可在桌面查看或点「回复继续处理」。".to_string(),
            _ => NOTE_EXIT_LEFT_OVER.to_string(),
        };
        notes.insert(tid.clone(), note);
    }

    // 对 done 任务解析一次最后干净轮回复（只对仍有超宽限期 waiting_reply 卡的任务读文件，收口后不再触发）
    let mut done_turns: Vec<(String, Option<String>, Option<String>, Option<(String, String)>)> = Vec::new();
    for (tid, st) in &status_by_task {
        if st != "done" {
            continue;
        }
        let (sid, sp) = meta_by_task.get(tid).cloned().unwrap_or((None, None));
        let final_turn = sp.as_deref().and_then(extract_clean_final_turn_reply);
        done_turns.push((tid.clone(), sid, sp, final_turn));
    }

    for (tid, sid, sp, final_turn) in done_turns {
        if let Some((orig_user, reply_text)) = final_turn {
            let input = TurnReplyInput {
                task_id: tid,
                project_id: None,
                session_id: sid,
                session_path: sp,
                orig_user,
                reply_text,
            };
            if record_turn_reply_in(list, &input, now) {
                changed = true;
            }
        }
    }
    if close_terminal_waiting_only_in(list, &notes, now, ORPHAN_WAITING_TERMINAL_GRACE_MS) {
        changed = true;
    }
    changed
}

/// 纯函数：把超过宽限期仍停留在 `queued`、但其 `requestId` 已不在前端当前派发队列（`active_request_ids`）中的孤儿记录
/// 收口为 `completed` 并写明未自动送达原因（保留一键「回复继续处理」入口）。绝不触碰 `waiting_reply` / `collab` 或在队记录。
pub(crate) fn close_orphan_queued_records_in(
    list: &mut Vec<UnifiedSessionRecord>,
    active_request_ids: &std::collections::HashSet<String>,
    now: i64,
) -> bool {
    let mut changed = false;
    for r in list.iter_mut() {
        if r.status != "queued" {
            continue;
        }
        if now.saturating_sub(r.created_at) < ORPHAN_QUEUED_GRACE_MS {
            continue;
        }
        let in_queue = r
            .request_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|rid| active_request_ids.contains(rid))
            .unwrap_or(false);
        if in_queue {
            continue;
        }
        r.status = "completed".into();
        r.reply_text = Some(
            "这条排队消息未在当前派发队列中（旧版排队超时/取消或重启前未恢复遗留），未自动发送；可点下方「回复继续处理」重新发送。".into(),
        );
        r.finished_at = Some(now);
        r.updated_at = now;
        changed = true;
    }
    changed
}

/// 纯函数：剔除已退役来源（`terminal` 旧终端直聊、`unified_hub` 旧版驻留直连执行卡），
/// 统一会话只保留当前统一入口派发/协同记录；返回是否剔除了条目。
pub(crate) fn prune_retired_records(list: &mut Vec<UnifiedSessionRecord>) -> bool {
    let before = list.len();
    list.retain(|r| r.source != "terminal" && r.source != "unified_hub");
    list.len() != before
}

/// 仅匹配旧版占位标题「会话 <纯数字ID>」，不误伤「会话 超时怎么修」这类真实标题。
fn is_numeric_session_placeholder(title: &str) -> bool {
    let t = title.trim();
    let Some(rest) = t.strip_prefix("会话 ") else { return false };
    let r = rest.trim();
    !r.is_empty() && r.chars().all(|c| c.is_ascii_digit())
}

fn record_label_from_parts(
    project_name: Option<&str>,
    task_name: Option<&str>,
    task_prompt: &str,
    user_text: &str,
) -> String {
    let named = task_name.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    let prompt_sum = {
        let p = clean_user_text(task_prompt);
        if p.is_empty() { String::new() } else { truncate_chars(&p, 24).0 }
    };
    let base = named.or_else(|| if prompt_sum.is_empty() { None } else { Some(prompt_sum) }).unwrap_or_else(|| {
        let u = user_text.trim();
        if u.is_empty() { "新会话".to_string() } else { truncate_chars(u, 24).0 }
    });
    match project_name.map(str::trim).filter(|s| !s.is_empty()) {
        Some(pn) => format!("{pn} · {base}"),
        None => base,
    }
}

/// 纯函数：把历史遗留的数字占位 `task_title`（`会话 <纯数字ID>`）替换为真实可读标签；
/// 已完成/已关闭的旧记录同样回填（原逻辑只在新的 delivered/waiting_reply 事件里回填，存量完成记录永远不改）。
pub(crate) fn backfill_numeric_placeholder_titles_in(
    list: &mut Vec<UnifiedSessionRecord>,
    resolver: &dyn Fn(&UnifiedSessionRecord) -> String,
) -> bool {
    let mut changed = false;
    for r in list.iter_mut() {
        if !is_numeric_session_placeholder(&r.task_title) {
            continue;
        }
        let next = truncate_chars(resolver(r).trim(), 40).0;
        if !next.is_empty() && !is_numeric_session_placeholder(&next) && r.task_title != next {
            r.task_title = next;
            changed = true;
        }
    }
    changed
}

/// 有占位标题才读项目/任务元数据（平时零额外磁盘 IO）；只按记录所属 projectId 定向加载对应 tasks.json。
fn backfill_numeric_placeholder_titles_from_storage(list: &mut Vec<UnifiedSessionRecord>) -> bool {
    if !list.iter().any(|r| is_numeric_session_placeholder(&r.task_title)) {
        return false;
    }
    let projects = crate::storage::load_projects().unwrap_or_default();
    let mut tasks_by_project: std::collections::HashMap<String, Vec<crate::storage::Task>> = std::collections::HashMap::new();
    for r in list.iter().filter(|r| is_numeric_session_placeholder(&r.task_title)) {
        if let Some(pid) = r.project_id.as_deref().filter(|s| !s.trim().is_empty()) {
            if !tasks_by_project.contains_key(pid) {
                if let Ok(ts) = crate::storage::load_project_tasks(pid.to_string()) {
                    tasks_by_project.insert(pid.to_string(), ts);
                }
            }
        }
    }
    backfill_numeric_placeholder_titles_in(list, &|r| {
        let pid = r.project_id.as_deref().unwrap_or("");
        let tid = r.task_id.as_deref().unwrap_or("");
        let proj_name = projects.iter().find(|p| p.id == pid).map(|p| p.name.as_str());
        let task = tasks_by_project.get(pid).and_then(|ts| ts.iter().find(|t| t.id == tid));
        match task {
            Some(t) => record_label_from_parts(proj_name, t.name.as_deref(), &t.prompt, &r.user_text),
            None => {
                let u = r.user_text.trim();
                if !u.is_empty() {
                    truncate_chars(u, 24).0
                } else if let Some(pn) = proj_name.filter(|n| !n.trim().is_empty()) {
                    pn.to_string()
                } else {
                    fallback_title(r.project_id.as_deref())
                }
            }
        }
    })
}

fn mutate_records<F: FnOnce(&mut Vec<UnifiedSessionRecord>) -> bool>(f: F) -> Result<bool, String> {
    let _guard = store_lock().lock();
    let path = records_file_path()?;
    let mut list: Vec<UnifiedSessionRecord> = read_json_from(&path, Vec::new());
    let mut changed = f(&mut list);
    // 写盘顺手清理已退役来源记录与数字占位标题；即便本轮返回 false 只要清了旧数据也算有变更触发前端刷新
    if prune_retired_records(&mut list) {
        changed = true;
    }
    if backfill_numeric_placeholder_titles_from_storage(&mut list) {
        changed = true;
    }
    if reconcile_terminal_collab_cards_from_storage(&mut list) {
        changed = true;
    }
    if changed {
        prune_and_save(&path, &mut list)?;
    }
    Ok(changed)
}

pub(crate) fn notify_changed(app: &AppHandle) {
    let _ = app.emit("unified-session:changed", ());
}

/// 纯函数：协同进入终态（`done`/`paused`/`failed`/`cancelled`）时，把统一会话对应 `collab` 卡的
/// `reply_text` 从「已自动进入多模型协同…」更新为最终审查/合并结论，并持久绑定 `collab_run_id`。
/// 匹配优先级与前端 `matchCollabRunForUnifiedRecord` 一致：先按 `collab_run_id` / `request_id` 精确匹配，
/// 未命中再按同项目 `created_at` 与 `started_at` 最近（≤60s）匹配，兼容早期未写 `collab_run_id` 的旧卡。
fn terminal_collab_label(stage: &str) -> Option<&'static str> {
    match stage {
        "done" => Some("已完成"),
        "paused" => Some("已暂停"),
        "failed" => Some("失败"),
        "cancelled" => Some("已取消"),
        _ => None,
    }
}

fn collab_terminal_reply_text(stage: &str, status_note: &str) -> Option<String> {
    let label = terminal_collab_label(stage)?;
    let note_clean = clean_reply_text(status_note);
    let body = if note_clean.is_empty() {
        "详细进度与审查结论请点开协同总控视图查看。".to_string()
    } else {
        note_clean
    };
    Some(truncate_chars(&format!("协同{label}：{body}"), MAX_REPLY_CHARS).0)
}

fn apply_collab_terminal_to_record(r: &mut UnifiedSessionRecord, rid: &str, next_reply: &str, now: i64) -> bool {
    let reply_changed = r.reply_text.as_deref() != Some(next_reply);
    let bind_changed = r.collab_run_id.as_deref() != Some(rid);
    if !reply_changed && !bind_changed {
        return false;
    }
    r.reply_text = Some(next_reply.to_string());
    r.collab_run_id = Some(rid.to_string());
    r.updated_at = now;
    true
}

pub(crate) fn sync_collab_terminal_card_in(
    list: &mut Vec<UnifiedSessionRecord>,
    run_id: &str,
    project_id: &str,
    started_at: i64,
    stage: &str,
    status_note: &str,
    now: i64,
) -> bool {
    let Some(next_reply) = collab_terminal_reply_text(stage, status_note) else { return false; };
    let rid = run_id.trim();
    if rid.is_empty() {
        return false;
    }

    let exact_idx = list.iter().position(|r| {
        r.status == "collab"
            && (r.collab_run_id.as_deref() == Some(rid) || r.request_id.as_deref() == Some(rid))
    });
    // 时间邻近兜底只匹配尚未绑定 run 的卡：绝不抢走已绑定其它协同的卡片。
    let target_idx = exact_idx.or_else(|| {
        list.iter()
            .enumerate()
            .filter(|(_, r)| {
                r.status == "collab"
                    && r.collab_run_id.as_deref().map(|s| s.trim().is_empty()).unwrap_or(true)
                    && (project_id.is_empty()
                        || r.project_id.as_deref().map(|s| s.is_empty() || s == project_id).unwrap_or(true))
                    && (r.created_at - started_at).abs() <= 60_000
            })
            .min_by_key(|(_, r)| (r.created_at - started_at).abs())
            .map(|(i, _)| i)
    });

    let Some(idx) = target_idx else { return false; };
    apply_collab_terminal_to_record(&mut list[idx], rid, &next_reply, now)
}

/// 终态协同的最小事实快照（用于启动/读写统一会话时对账终态卡片，不依赖前端重存 run）。
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TerminalCollabRunFact {
    pub run_id: String,
    pub project_id: String,
    pub started_at: i64,
    pub stage: String,
    pub status_note: String,
}

/// 纯函数：把统一会话里仍是未绑定或仍是初始「已自动进入多模型协同…」文案的 `collab` 卡，
/// 与已经处于终态的协同 run 做 **1 对 1** 对账回填：
/// 1) 先按卡片已绑定的 `collab_run_id`（或 `request_id == run_id`）精确匹配；
/// 2) 剩余未绑定卡再按同项目 `|created_at - started_at| <= 60s` 最近匹配；
/// 绝不把已绑定其它 run 的卡改绑、绝不把两个未绑定卡绑到同一个 run；`status` 保持 `"collab"` 作为协同卡片类型标识。
pub(crate) fn reconcile_terminal_collab_cards_in(
    list: &mut Vec<UnifiedSessionRecord>,
    runs: &[TerminalCollabRunFact],
    now: i64,
) -> bool {
    let terminal_runs: Vec<&TerminalCollabRunFact> = runs
        .iter()
        .filter(|r| !r.run_id.trim().is_empty() && terminal_collab_label(&r.stage).is_some())
        .collect();
    if terminal_runs.is_empty() {
        return false;
    }

    let mut changed = false;
    let mut claimed_run_ids: std::collections::HashSet<String> = list
        .iter()
        .filter(|r| r.status == "collab")
        .filter_map(|r| r.collab_run_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();

    // 第一轮：精确匹配（含已绑定但 reply_text 还是初始文案或终态前旧文案的卡）
    for i in 0..list.len() {
        if list[i].status != "collab" {
            continue;
        }
        let bound = list[i].collab_run_id.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let req = list[i].request_id.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let hit = terminal_runs.iter().find(|run| {
            let rid = run.run_id.trim();
            bound.map(|b| b == rid).unwrap_or(false) || (bound.is_none() && req.map(|q| q == rid).unwrap_or(false))
        });
        let Some(run) = hit else { continue; };
        if let Some(next_reply) = collab_terminal_reply_text(&run.stage, &run.status_note) {
            let rid = run.run_id.trim();
            if apply_collab_terminal_to_record(&mut list[i], rid, &next_reply, now) {
                changed = true;
            }
            claimed_run_ids.insert(rid.to_string());
        }
    }

    // 第二轮：未绑定卡按同项目时间邻近做全局最小时间差优先配对（1 对 1）：
    // 时间差最小的（卡, run）对先配，避免先创建但离 run 较远的卡抢走更贴合的 run。
    let mut pairs: Vec<(i64, usize, usize)> = Vec::new();
    for i in 0..list.len() {
        if list[i].status != "collab"
            || !list[i].collab_run_id.as_deref().map(|s| s.trim().is_empty()).unwrap_or(true)
        {
            continue;
        }
        let r_created = list[i].created_at;
        let r_proj = list[i].project_id.as_deref().unwrap_or("");
        for (ri, run) in terminal_runs.iter().enumerate() {
            let rid = run.run_id.trim();
            if claimed_run_ids.contains(rid) {
                continue;
            }
            if !(run.project_id.trim().is_empty()
                || r_proj.is_empty()
                || run.project_id.as_str() == r_proj)
            {
                continue;
            }
            let delta = (r_created - run.started_at).abs();
            if delta <= 60_000 {
                pairs.push((delta, i, ri));
            }
        }
    }
    pairs.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| list[a.1].created_at.cmp(&list[b.1].created_at))
            .then_with(|| terminal_runs[a.2].run_id.cmp(&terminal_runs[b.2].run_id))
    });

    let mut matched_cards: std::collections::HashSet<usize> = std::collections::HashSet::new();
    for (_, i, ri) in pairs {
        if matched_cards.contains(&i) {
            continue;
        }
        let run = terminal_runs[ri];
        let rid = run.run_id.trim();
        if claimed_run_ids.contains(rid) {
            continue;
        }
        if let Some(next_reply) = collab_terminal_reply_text(&run.stage, &run.status_note) {
            if apply_collab_terminal_to_record(&mut list[i], rid, &next_reply, now) {
                changed = true;
            }
            matched_cards.insert(i);
            claimed_run_ids.insert(rid.to_string());
        }
    }

    changed
}

fn needs_terminal_collab_reconcile(r: &UnifiedSessionRecord) -> bool {
    if r.status != "collab" {
        return false;
    }
    let unbound = r.collab_run_id.as_deref().map(|s| s.trim().is_empty()).unwrap_or(true);
    let still_initial = r.reply_text.as_deref().map(|s| s.starts_with("已自动进入多模型协同")).unwrap_or(true);
    unbound || still_initial
}

/// 存储侧对账：仅当存在「未绑定 runId 或回复仍是初始文案」的 `collab` 卡时才读取协同 run 目录
///（平时零额外磁盘 IO）；对账完成后再次调用返回 false，不会反复写盘或广播。
fn reconcile_terminal_collab_cards_from_storage(list: &mut Vec<UnifiedSessionRecord>) -> bool {
    if !list.iter().any(needs_terminal_collab_reconcile) {
        return false;
    }
    let Ok(dir) = crate::collab::store::runs_root() else { return false; };
    let facts: Vec<TerminalCollabRunFact> = crate::collab::store::list_runs_in(&dir, 100)
        .into_iter()
        .map(|r| TerminalCollabRunFact {
            run_id: r.run_id,
            project_id: r.project_id,
            started_at: r.started_at,
            stage: r.stage,
            status_note: r.status_note,
        })
        .collect();
    let now = chrono::Local::now().timestamp_millis();
    reconcile_terminal_collab_cards_in(list, &facts, now)
}

/// 同步包装：供 `collab_save_run` 后台落盘时调用；返回是否有卡片变更（调用方据此广播刷新事件）。
pub(crate) fn sync_collab_terminal_card_sync(
    run_id: &str,
    project_id: &str,
    started_at: i64,
    stage: &str,
    status_note: &str,
) -> Result<bool, String> {
    if !matches!(stage, "done" | "paused" | "failed" | "cancelled") {
        return Ok(false);
    }
    let now = chrono::Local::now().timestamp_millis();
    mutate_records(|list| {
        sync_collab_terminal_card_in(list, run_id, project_id, started_at, stage, status_note, now)
    })
}

#[tauri::command]
pub async fn unified_session_list_records(app: AppHandle, limit: Option<usize>) -> Result<Vec<UnifiedSessionRecord>, String> {
    tokio::task::spawn_blocking(move || {
        let live_pty_ids: HashSet<String> = app
            .state::<crate::TaskManager>()
            .child_handles
            .lock()
            .keys()
            .cloned()
            .collect();
        let _guard = store_lock().lock();
        let path = records_file_path()?;
        let mut list: Vec<UnifiedSessionRecord> = read_json_from(&path, Vec::new());
        let mut changed = prune_retired_records(&mut list);
        if backfill_numeric_placeholder_titles_from_storage(&mut list) {
            changed = true;
        }
        if reconcile_terminal_collab_cards_from_storage(&mut list) {
            changed = true;
        }
        if reconcile_terminal_task_waiting_from_storage(&mut list, &live_pty_ids, chrono::Local::now().timestamp_millis()) {
            changed = true;
        }
        sort_newest_first(&mut list);
        if changed {
            // 持久化自愈结果（注意不能用调用方较小的 limit 截断落盘，prune_and_save 只按 MAX_RECORDS 封顶）
            prune_and_save(&path, &mut list)?;
        }
        let cap = limit.unwrap_or(100).min(MAX_RECORDS);
        list.truncate(cap);
        Ok(list)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn unified_session_record_activity(app: AppHandle, activity: UnifiedActivityInput) -> Result<(), String> {
    let now = chrono::Local::now().timestamp_millis();
    let changed = tokio::task::spawn_blocking(move || mutate_records(|list| apply_activity_in(list, &activity, now)))
        .await
        .map_err(|e| e.to_string())??;
    if changed {
        notify_changed(&app);
    }
    Ok(())
}

#[tauri::command]
pub async fn unified_session_reconcile_queue(app: AppHandle, active_request_ids: Vec<String>) -> Result<u32, String> {
    let now = chrono::Local::now().timestamp_millis();
    let ids: std::collections::HashSet<String> = active_request_ids
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let closed = tokio::task::spawn_blocking(move || {
        let mut closed_count = 0u32;
        mutate_records(|list| {
            let before = list.iter().filter(|r| r.status == "completed").count();
            let changed = close_orphan_queued_records_in(list, &ids, now);
            let after = list.iter().filter(|r| r.status == "completed").count();
            closed_count = after.saturating_sub(before) as u32;
            changed
        })?;
        Ok::<u32, String>(closed_count)
    })
    .await
    .map_err(|e| e.to_string())??;
    if closed > 0 {
        notify_changed(&app);
    }
    Ok(closed)
}

/// 在 `Stop` 输出安静、状态落为 `awaiting_review` 后调用（后台线程执行，绝不阻塞 event_watcher）。
pub(crate) fn record_stopped_turn(app: &AppHandle, task_id: &str, session_id_hint: &str, transcript_path_hint: &str) {
    if task_id.trim().is_empty() {
        return;
    }
    // 解析任务归属与 JSONL 路径
    let mut project_id: Option<String> = None;
    let mut task_session_id: Option<String> = None;
    let mut task_session_path: Option<String> = None;

    if let Ok(projects) = crate::storage::load_projects() {
        for p in &projects {
            if let Ok(tasks) = crate::storage::load_project_tasks(p.id.clone()) {
                if let Some(t) = tasks.into_iter().find(|t| t.id == task_id) {
                    project_id = Some(p.id.clone());
                    task_session_id = t.claude_session_id.clone();
                    task_session_path = t.claude_session_path.clone();
                    break;
                }
            }
        }
    }

    let path = if !transcript_path_hint.is_empty() && Path::new(transcript_path_hint).is_file() {
        transcript_path_hint.to_string()
    } else {
        task_session_path.clone().unwrap_or_default()
    };
    if path.is_empty() || !Path::new(&path).is_file() {
        return;
    }

    let Ok(facts) = crate::session::extract_task_facts(&path) else { return };
    let orig_user = facts.user_messages.last().cloned().unwrap_or_default();
    if orig_user.trim().is_empty() {
        return;
    }

    let sid = if session_id_hint.trim().is_empty() { task_session_id } else { Some(session_id_hint.to_string()) };
    let input = TurnReplyInput {
        task_id: task_id.to_string(),
        project_id: project_id.clone(),
        session_id: sid.filter(|s| !s.trim().is_empty()),
        session_path: Some(path),
        orig_user,
        reply_text: facts.final_assistant_text,
    };
    let now = chrono::Local::now().timestamp_millis();
    if let Ok(true) = mutate_records(|list| record_turn_reply_in(list, &input, now)) {
        notify_changed(app);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn act(kind: &str, rid: &str, task: &str, prompt: &str) -> UnifiedActivityInput {
        UnifiedActivityInput {
            kind: kind.into(),
            request_id: Some(rid.into()),
            prompt: prompt.into(),
            task_id: if task.is_empty() { None } else { Some(task.into()) },
            project_id: Some("p1".into()),
            task_label: Some("测试会话".into()),
            reply_text: None,
            collab_run_id: None, reply_to_record_id: None,
        }
    }

    fn by_rid<'a>(list: &'a [UnifiedSessionRecord], rid: &str) -> &'a UnifiedSessionRecord {
        list.iter().find(|r| r.request_id.as_deref() == Some(rid)).unwrap()
    }

    #[test]
    fn task_title_never_falls_back_to_raw_project_id_and_backfills_label() {
        let mut list: Vec<UnifiedSessionRecord> = Vec::new();
        let mut a = act("waiting_reply", "r-title-1", "t-title-1", "看一下期权辅助面板通知");
        a.task_label = None;
        assert!(apply_activity_in(&mut list, &a, 100));
        assert_eq!(list[0].task_title, "看一下期权辅助面板通知", "无标签时回落需求摘要，绝不拼 projectId");
        // 旧版遗留的数字占位标题在有真实标签后回填
        list[0].task_title = "会话 1790662975367".into();
        a.task_label = Some("JQuanStrategy · 期权辅助面板".into());
        assert!(apply_activity_in(&mut list, &a, 200));
        assert_eq!(list[0].task_title, "JQuanStrategy · 期权辅助面板");
    }

    #[test]
    fn numeric_placeholder_titles_backfill_completed_records_and_keep_real_titles() {
        let mut list = vec![
            UnifiedSessionRecord {
                id: "us_old_done".into(), request_id: Some("r-legacy".into()),
                task_id: Some("t-legacy".into()), project_id: Some("1790662975367".into()),
                task_title: "会话 1790662975367".into(),
                user_text: "嗯，加一个二级超跌吧，以中证全指为准".into(),
                reply_text: Some("已完成的真实回复".into()), session_id: None, session_path: None,
                status: "completed".into(), source: "unified".into(),
                created_at: 100, updated_at: 200, finished_at: Some(200), collab_run_id: None, reply_to_record_id: None,
            },
            UnifiedSessionRecord {
                id: "us_real_title".into(), request_id: None, task_id: None, project_id: None,
                task_title: "会话 超时怎么修".into(), user_text: "u".into(), reply_text: None,
                session_id: None, session_path: None, status: "waiting_reply".into(), source: "unified".into(),
                created_at: 90, updated_at: 90, finished_at: None, collab_run_id: None, reply_to_record_id: None,
            },
            UnifiedSessionRecord {
                id: "us_no_task".into(), request_id: None, task_id: Some("t-gone".into()), project_id: None,
                task_title: "会话 12345".into(), user_text: "已删除任务的原话需求".into(), reply_text: None,
                session_id: None, session_path: None, status: "completed".into(), source: "unified".into(),
                created_at: 80, updated_at: 80, finished_at: Some(80), collab_run_id: None, reply_to_record_id: None,
            },
        ];
        let resolver = |r: &UnifiedSessionRecord| match r.id.as_str() {
            "us_old_done" => record_label_from_parts(Some("JQuanStrategy"), None, "然后看一下期权辅助面板，一级超接和二级超接会通知我的飞书吗", &r.user_text),
            _ => r.user_text.clone(),
        };
        assert!(backfill_numeric_placeholder_titles_in(&mut list, &resolver));
        assert_eq!(list[0].task_title, "JQuanStrategy · 然后看一下期权辅助面板，一级超接和二级超接会通知");
        assert_eq!(list[0].status, "completed", "只改标题，绝不触碰已完成回复与状态");
        assert_eq!(list[0].reply_text.as_deref(), Some("已完成的真实回复"));
        assert_eq!(list[1].task_title, "会话 超时怎么修", "非数字的真实标题绝不被覆盖");
        assert!(!is_numeric_session_placeholder(&list[2].task_title));
        // 幂等：再次执行返回 false，不触发多余写盘
        assert!(!backfill_numeric_placeholder_titles_in(&mut list, &resolver));
        // 解析器异常返回仍是数字占位时不写入
        let mut bad = list.clone();
        bad[0].task_title = "会话 999".into();
        assert!(!backfill_numeric_placeholder_titles_in(&mut bad, &|_| "会话 888".to_string()));
        assert_eq!(bad[0].task_title, "会话 999");
    }

    #[test]
    fn close_waiting_records_for_task_closes_queued_and_waiting_only() {
        let mut list: Vec<UnifiedSessionRecord> = Vec::new();
        assert!(apply_activity_in(&mut list, &act("waiting_reply", "r1", "t1", "第一条"), 100));
        assert!(apply_activity_in(&mut list, &act("waiting_reply", "r2", "t1", "第二条"), 200));
        assert!(apply_activity_in(&mut list, &act("waiting_reply", "r3", "t2", "别的任务"), 300));
        assert!(close_waiting_records_for_task_in(&mut list, "t1", "中途已停下，可补充继续", 500));
        assert_eq!(by_rid(&list, "r1").status, "completed");
        assert_eq!(by_rid(&list, "r2").status, "completed");
        assert_eq!(by_rid(&list, "r2").reply_text.as_deref(), Some("中途已停下，可补充继续"));
        assert_eq!(by_rid(&list, "r3").status, "waiting_reply", "其他任务的等待不受影响");
        // 已关闭后再次关闭幂等返回 false
        assert!(!close_waiting_records_for_task_in(&mut list, "t1", "重复", 600));
    }

    #[test]
    fn three_queued_questions_pair_fifo_one_to_one_without_mixing() {
        let mut list: Vec<UnifiedSessionRecord> = Vec::new();
        // 用户连说 3 件事到同一个会话 t1：第 1 件先发（waiting_reply），第 2、3 件还在排队
        assert!(apply_activity_in(&mut list, &act("queued", "r1", "t1", "第一件事：改标题"), 100));
        assert!(apply_activity_in(&mut list, &act("delivered", "r1", "t1", "第一件事：改标题"), 200));
        assert!(apply_activity_in(&mut list, &act("queued", "r2", "t1", "第二件事：补单测"), 300));
        assert!(apply_activity_in(&mut list, &act("queued", "r3", "t1", "第三件事：更新文档"), 400));

        // 第 1 轮 Stop 回复回来：只能回填 r1，r2/r3 保持排队不动！
        let t1 = TurnReplyInput {
            task_id: "t1".into(), project_id: Some("p1".into()),
            session_id: Some("sid-1".into()), session_path: Some("/tmp/s1.jsonl".into()),
            orig_user: "第一件事：改标题".into(), reply_text: "标题已改好。".into(),
        };
        assert!(record_turn_reply_in(&mut list, &t1, 10_000));
        assert_eq!(by_rid(&list, "r1").status, "completed");
        assert_eq!(by_rid(&list, "r1").reply_text.as_deref(), Some("标题已改好。"));
        assert_eq!(by_rid(&list, "r2").status, "queued");
        assert!(by_rid(&list, "r2").reply_text.is_none());
        assert_eq!(by_rid(&list, "r3").status, "queued");

        // 队列排空第 2 件（delivered），随后第 2 轮 Stop 回复
        assert!(apply_activity_in(&mut list, &act("delivered", "r2", "t1", "第二件事：补单测"), 20_000));
        let t2 = TurnReplyInput { orig_user: "第二件事：补单测".into(), reply_text: "单测已补齐并通过。".into(), ..t1_clone(&t1) };
        assert!(record_turn_reply_in(&mut list, &t2, 30_000));
        assert_eq!(by_rid(&list, "r2").reply_text.as_deref(), Some("单测已补齐并通过。"));
        assert!(by_rid(&list, "r3").reply_text.is_none());

        // 第 3 件
        assert!(apply_activity_in(&mut list, &act("delivered", "r3", "t1", "第三件事：更新文档"), 40_000));
        let t3 = TurnReplyInput { orig_user: "第三件事：更新文档".into(), reply_text: "文档已更新。".into(), ..t1_clone(&t1) };
        assert!(record_turn_reply_in(&mut list, &t3, 50_000));
        assert_eq!(by_rid(&list, "r3").status, "completed");
        assert_eq!(list.len(), 3, "exactly 3 records for 3 questions, never duplicated");
    }

    fn t1_clone(t: &TurnReplyInput) -> TurnReplyInput {
        TurnReplyInput {
            task_id: t.task_id.clone(),
            project_id: t.project_id.clone(),
            session_id: t.session_id.clone(),
            session_path: t.session_path.clone(),
            orig_user: t.orig_user.clone(),
            reply_text: t.reply_text.clone(),
        }
    }

    #[test]
    fn direct_terminal_turn_creates_no_record_and_legacy_terminal_records_pruned() {
        let mut list: Vec<UnifiedSessionRecord> = Vec::new();
        let t = TurnReplyInput {
            task_id: "t9".into(), project_id: Some("p2".into()),
            session_id: Some("sid-9".into()), session_path: Some("/tmp/s9.jsonl".into()),
            orig_user: "[from: ou_123]\n直接帮我把这个 bug 修了".into(),
            reply_text: "已经修好并通过编译。".into(),
        };
        assert!(!record_turn_reply_in(&mut list, &t, 5_000));
        assert!(list.is_empty(), "直接在左侧/终端聊的轮次绝不新建记录");
        // 重复 Stop 也不新建
        assert!(!record_turn_reply_in(&mut list, &t, 6_000));
        assert!(list.is_empty());

        // 历史已落盘的 terminal 记录被清理，unified 记录完整保留且回填不受影响
        let mut legacy = UnifiedSessionRecord {
            id: "us_old_t".into(), request_id: None, task_id: Some("t9".into()), project_id: Some("p2".into()),
            task_title: "旧终端".into(), user_text: "以前直接在终端聊的".into(), reply_text: Some("旧回复".into()),
            session_id: None, session_path: None, status: "completed".into(), source: "terminal".into(),
            created_at: 100, updated_at: 200, finished_at: Some(200), collab_run_id: None, reply_to_record_id: None,
        };
        list.push(legacy.clone());
        legacy.id = "us_old_u".into();
        legacy.source = "unified".into();
        legacy.status = "waiting_reply".into();
        legacy.reply_text = None;
        legacy.finished_at = None;
        list.push(legacy);
        // 旧 unified_hub 直连执行卡也一并退役清理
        let mut legacy_hub = list[0].clone();
        legacy_hub.id = "us_old_hub".into();
        legacy_hub.source = "unified_hub".into();
        legacy_hub.status = "completed".into();
        list.push(legacy_hub);
        assert!(prune_retired_records(&mut list));
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "us_old_u");
        assert!(record_turn_reply_in(&mut list, &t, 10_000), "统一入口发出的记录仍正常 FIFO 回填回复");
        assert_eq!(list[0].status, "completed");
    }

    #[test]
    fn collab_steer_turn_upserts_pending_then_reply_and_is_not_stolen_by_pty_turns() {
        let mut list: Vec<UnifiedSessionRecord> = Vec::new();
        let base = UnifiedActivityInput {
            kind: "collab_steer_turn".into(),
            request_id: Some("req-steer-1".into()),
            prompt: "小红书那个先别发视频".into(),
            task_id: None,
            project_id: Some("p1".into()),
            task_label: Some("协同：小市值策略在QMT运行".into()),
            reply_text: None,
            collab_run_id: Some("run_video_1".into()),
            reply_to_record_id: None,
        };
        assert!(apply_activity_in(&mut list, &base, 1_000));
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].status, "waiting_reply");
        assert_eq!(list[0].collab_run_id.as_deref(), Some("run_video_1"));
        assert!(list[0].reply_text.is_none());

        // 其他后台 PTY 会话的 Stop 回填绝不会抢走这条无 taskId 的协同记录
        assert!(!record_turn_reply_in(
            &mut list,
            &TurnReplyInput {
                task_id: "some-other-task".into(),
                project_id: Some("p1".into()),
                session_id: None,
                session_path: None,
                orig_user: "小红书那个先别发视频".into(),
                reply_text: "无关会话回复".into(),
            },
            1_500,
        ));
        assert_eq!(list[0].status, "waiting_reply");

        // 同一 requestId 回填总控回复 → 原地变 completed，不新增第二条
        let done = UnifiedActivityInput { reply_text: Some("已通知图文子 Agent 完成收尾后先不发视频。".into()), ..base };
        assert!(apply_activity_in(&mut list, &done, 2_000));
        assert_eq!(list.len(), 1);
        let r = by_rid(&list, "req-steer-1");
        assert_eq!(r.status, "completed");
        assert_eq!(r.finished_at, Some(2_000));
        assert_eq!(r.reply_text.as_deref(), Some("已通知图文子 Agent 完成收尾后先不发视频。"));
        assert_eq!(r.task_id, None);
    }

    #[test]
    fn targeted_followup_keeps_reply_to_record_id_through_queue_deliver_reply_and_closes_on_block() {
        let mut list: Vec<UnifiedSessionRecord> = Vec::new();
        let queued = UnifiedActivityInput {
            reply_to_record_id: Some("us_parent_card".into()),
            ..act("queued", "req-fu-1", "t-exec", "阈值改成 5% 行不行")
        };
        assert!(apply_activity_in(&mut list, &queued, 1_000));
        // 模拟 DispatchExecutor 后续发出 delivered / waiting_reply（不带 replyToRecordId）也不丢引用关联
        assert!(apply_activity_in(&mut list, &act("delivered", "req-fu-1", "t-exec", "阈值改成 5% 行不行"), 1_200));
        assert_eq!(by_rid(&list, "req-fu-1").reply_to_record_id.as_deref(), Some("us_parent_card"));
        assert_eq!(by_rid(&list, "req-fu-1").status, "waiting_reply");

        // PTY Stop 正常回填回复，且保留 reply_to_record_id 便于卡片显示「↩ 回复：…」
        assert!(record_turn_reply_in(
            &mut list,
            &TurnReplyInput {
                task_id: "t-exec".into(),
                project_id: Some("p1".into()),
                session_id: None,
                session_path: None,
                orig_user: "阈值改成 5% 行不行".into(),
                reply_text: "可以，改成 5% 后已经跑通测试。".into(),
            },
            5_000,
        ));
        let done = by_rid(&list, "req-fu-1");
        assert_eq!(done.status, "completed");
        assert_eq!(done.reply_to_record_id.as_deref(), Some("us_parent_card"));
        assert_eq!(done.reply_text.as_deref(), Some("可以，改成 5% 后已经跑通测试。"));

        // 若追问因权限弹窗未发出：close_reply_record 立即落原因，不永久转圈
        assert!(apply_activity_in(&mut list, &act("queued", "req-fu-2", "t-exec", "再追加一条"), 6_000));
        assert!(apply_activity_in(
            &mut list,
            &UnifiedActivityInput { reply_text: Some("未发送：目标会话正在等你确认权限，处理后再发即可。".into()), ..act("close_reply_record", "req-fu-2", "t-exec", "再追加一条") },
            6_100,
        ));
        let closed = by_rid(&list, "req-fu-2");
        assert_eq!(closed.status, "completed");
        assert!(closed.reply_text.as_deref().unwrap().contains("未发送"));
        assert_eq!(closed.finished_at, Some(6_100));
    }

    #[test]
    fn prompt_match_strips_from_prefix_and_whitespace() {
        assert!(prompt_texts_match("[from: ou_abc]\n修复   登录 bug", "修复 登录 bug"));
        assert!(!prompt_texts_match("修 A", "修 B"));
        assert!(!prompt_texts_match("", "修 B"));
    }

    #[test]
    fn orphan_queued_records_close_with_reason_while_active_and_fresh_and_waiting_stay_untouched() {
        let now = 10_000_000i64;
        let mut list: Vec<UnifiedSessionRecord> = Vec::new();
        // 1) 8.4h 前的孤儿 queued（不在当前队列）→ 收口
        assert!(apply_activity_in(&mut list, &act("queued", "r-orphan", "t1", "参考 cc-connect 定时"), 1_000));
        // 2) 8.4h 前但仍真实在当前队列中的 queued → 不动
        assert!(apply_activity_in(&mut list, &act("queued", "r-in-queue", "t1", "仍在队列里"), 1_100));
        // 3) 宽限期内的刚预写追问（不在当前队列快照里）→ 不动
        assert!(apply_activity_in(&mut list, &act("queued", "r-fresh", "t1", "刚点发送的追问"), now - 5_000));
        // 4) waiting_reply 记录 → 绝不由本函数关闭
        assert!(apply_activity_in(&mut list, &act("waiting_reply", "r-waiting", "t1", "正在等回复"), 1_200));

        let active: std::collections::HashSet<String> = ["r-in-queue".to_string()].into_iter().collect();
        assert!(close_orphan_queued_records_in(&mut list, &active, now));

        let orphan = by_rid(&list, "r-orphan");
        assert_eq!(orphan.status, "completed");
        assert_eq!(orphan.finished_at, Some(now));
        assert!(orphan.reply_text.as_deref().unwrap().contains("回复继续处理"), "给出可重发指引");

        assert_eq!(by_rid(&list, "r-in-queue").status, "queued", "仍在队列中的记录不受影响");
        assert_eq!(by_rid(&list, "r-fresh").status, "queued", "宽限期内预写卡不误关");
        assert_eq!(by_rid(&list, "r-waiting").status, "waiting_reply", "等待回复卡不受影响");

        // 幂等：再次对账返回 false
        assert!(!close_orphan_queued_records_in(&mut list, &active, now + 1));
    }

    #[test]
    fn collab_terminal_card_backfills_reply_and_binds_run_id_idempotently() {
        let mut list = vec![
            // 模拟实机旧卡：request_id 是早期 requestId 而非 runId，collab_run_id 为空，created_at 与 started_at 差 11ms
            UnifiedSessionRecord {
                id: "us_c1".into(),
                request_id: Some("cb0c9dd4-022b".into()),
                task_id: None,
                project_id: Some("p1".into()),
                task_title: "多模型协同".into(),
                user_text: "做个小市值复盘链路".into(),
                reply_text: Some("已自动进入多模型协同（Planner → Executor → 交叉 Reviewer）…".into()),
                session_id: None,
                session_path: None,
                status: "collab".into(),
                source: "unified".into(),
                created_at: 1_000_000,
                updated_at: 1_000_000,
                finished_at: Some(1_000_000),
                collab_run_id: None,
                reply_to_record_id: None,
            },
            // 无关的其他项目 collab 卡不被误改
            UnifiedSessionRecord {
                id: "us_other".into(),
                request_id: Some("other".into()),
                task_id: None,
                project_id: Some("p2".into()),
                task_title: "多模型协同".into(),
                user_text: "别的项目".into(),
                reply_text: None,
                session_id: None,
                session_path: None,
                status: "collab".into(),
                source: "unified".into(),
                created_at: 1_000_005,
                updated_at: 1_000_005,
                finished_at: None,
                collab_run_id: Some("run_other".into()),
                reply_to_record_id: None,
            },
        ];

        // 非终态不动
        assert!(!sync_collab_terminal_card_in(&mut list, "run_abc", "p1", 1_000_011, "executing", "执行中", 1_010_000));
        // 终态 done 触发回填 + 精确绑定 collab_run_id
        assert!(sync_collab_terminal_card_in(&mut list, "run_abc", "p1", 1_000_011, "done", "Reviewer 审查通过。本次新合入 2 项", 1_020_000));
        assert_eq!(list[0].collab_run_id.as_deref(), Some("run_abc"));
        assert!(list[0].reply_text.as_deref().unwrap().contains("协同已完成：Reviewer 审查通过。本次新合入 2 项"));
        assert_eq!(list[1].collab_run_id.as_deref(), Some("run_other"));
        assert!(list[1].reply_text.is_none(), "其他项目卡片不被误改");

        // 幂等：相同结论再次调用返回 false（不触发多余写盘与事件）
        assert!(!sync_collab_terminal_card_in(&mut list, "run_abc", "p1", 1_000_011, "done", "Reviewer 审查通过。本次新合入 2 项", 1_030_000));
        // 异步自动合入随后追加 status_note 时同步刷新卡片
        assert!(sync_collab_terminal_card_in(&mut list, "run_abc", "p1", 1_000_011, "done", "Reviewer 审查通过。主工作区成果核对：本次新合入 1 项", 1_040_000));
        assert!(list[0].reply_text.as_deref().unwrap().contains("主工作区成果核对"));
    }

    fn collab_card(id: &str, req: Option<&str>, proj: &str, created: i64, bound_run: Option<&str>) -> UnifiedSessionRecord {
        UnifiedSessionRecord {
            id: id.into(),
            request_id: req.map(str::to_string),
            task_id: None,
            project_id: Some(proj.into()),
            task_title: "多模型协同".into(),
            user_text: "测试协同诉求".into(),
            reply_text: Some("已自动进入多模型协同（Planner → Executor → 交叉 Reviewer），进度见底部协同进度卡；点此条可打开目标项目。".into()),
            session_id: None,
            session_path: None,
            status: "collab".into(),
            source: "unified".into(),
            created_at: created,
            updated_at: created,
            finished_at: Some(created),
            collab_run_id: bound_run.map(str::to_string),
            reply_to_record_id: None,
        }
    }

    fn run_fact(run_id: &str, proj: &str, started: i64, stage: &str, note: &str) -> TerminalCollabRunFact {
        TerminalCollabRunFact {
            run_id: run_id.into(),
            project_id: proj.into(),
            started_at: started,
            stage: stage.into(),
            status_note: note.into(),
        }
    }

    #[test]
    fn reconcile_heals_terminal_card_left_behind_by_pre_backfill_run() {
        // 实机复现：run_de3b80220ef0rm 在 12-27 09:37 已进入 done，早于回填逻辑上线；
        // 之后该 run 再未被重存，records.json 卡片一直停留在「已自动进入多模型协同…」且 collab_run_id=None。
        let mut list = vec![collab_card(
            "us_08ba4fc88306",
            Some("cb0c9dd4-022b-4472-9d1c-b99611ba1c76"),
            "1790662975367",
            1_798_214_386_606,
            None,
        )];
        let runs = vec![run_fact(
            "run_de3b80220ef0rm",
            "1790662975367",
            1_798_214_386_594,
            "done",
            "Reviewer 审查通过（交叉模型独立审查）。已自动合入 0 项子任务改动到主工作区",
        )];

        assert!(needs_terminal_collab_reconcile(&list[0]));
        assert!(reconcile_terminal_collab_cards_in(&mut list, &runs, 1_800_000_000_000));
        assert_eq!(list[0].status, "collab", "status=collab 是卡片类型标识，不能改成 completed");
        assert_eq!(list[0].collab_run_id.as_deref(), Some("run_de3b80220ef0rm"));
        let reply = list[0].reply_text.as_deref().unwrap();
        assert!(reply.starts_with("协同已完成："), "实际 reply={reply}");
        assert!(reply.contains("Reviewer 审查通过"));
        assert_eq!(list[0].updated_at, 1_800_000_000_000);

        // 对账后不再需要重新对账 → 平时读取零额外磁盘 IO，且幂等返回 false
        assert!(!needs_terminal_collab_reconcile(&list[0]));
        assert!(!reconcile_terminal_collab_cards_in(&mut list, &runs, 1_800_000_001_000));
    }

    #[test]
    fn reconcile_never_steals_bound_cards_or_double_binds_one_run() {
        // 1) 单 run 保存路径：已绑定 run_A 的卡绝不能被 run_B 的时间邻近兜底抢走
        let mut list = vec![
            collab_card("cA", None, "p1", 1_000, Some("run_A")),
            collab_card("cB", None, "p1", 1_005, None),
        ];
        assert!(sync_collab_terminal_card_in(&mut list, "run_B", "p1", 1_010, "done", "B 结论", 5_000));
        assert_eq!(list[0].collab_run_id.as_deref(), Some("run_A"));
        assert_eq!(list[1].collab_run_id.as_deref(), Some("run_B"), "run_B 应匹配唯一未绑定卡 cB");
        // 只剩已绑定 run_A 的卡时，run_B 的时间邻近兜底直接返回 false，不改绑任何卡
        let mut only_bound = vec![collab_card("cA2", None, "p1", 1_000, Some("run_A"))];
        assert!(!sync_collab_terminal_card_in(&mut only_bound, "run_B", "p1", 1_010, "done", "B 结论", 6_000));
        assert_eq!(only_bound[0].collab_run_id.as_deref(), Some("run_A"));

        // 2) 批量对账：cB 离 run_A 仅 5ms、离 run_B 很远（但仍 <60s），run_A 已被 cA 绑定，cB 必须绑 run_B
        let mut list2 = vec![
            collab_card("cA", None, "p1", 1_000, Some("run_A")),
            collab_card("cB", None, "p1", 1_005, None),
        ];
        let runs2 = vec![
            run_fact("run_A", "p1", 1_010, "done", "A 最终结论"),
            run_fact("run_B", "p1", 1_030, "done", "B 最终结论"),
        ];
        assert!(reconcile_terminal_collab_cards_in(&mut list2, &runs2, 9_000));
        assert_eq!(list2[0].collab_run_id.as_deref(), Some("run_A"));
        assert!(list2[0].reply_text.as_deref().unwrap().contains("A 最终结论"));
        assert_eq!(list2[1].collab_run_id.as_deref(), Some("run_B"));
        assert!(list2[1].reply_text.as_deref().unwrap().contains("B 最终结论"));

        // 3) 两个未绑定卡竞争同一个 run：只绑定时间最近的一个，另一个保持未绑定不串台
        let mut list3 = vec![
            collab_card("cFar", None, "p1", 1_000, None),
            collab_card("cNear", None, "p1", 1_500, None),
        ];
        let runs3 = vec![run_fact("runOnly", "p1", 1_550, "done", "唯一结论")];
        assert!(reconcile_terminal_collab_cards_in(&mut list3, &runs3, 9_000));
        assert!(list3[0].collab_run_id.is_none(), "cFar 不抢已被更近卡片占用的 run");
        assert_eq!(list3[1].collab_run_id.as_deref(), Some("runOnly"));
    }

    #[test]
    fn reconcile_maps_all_terminal_stages_and_respects_project_and_window() {
        let mut list = vec![
            collab_card("cPause", None, "p1", 10_000, None),
            collab_card("cFail", None, "p1", 200_000, None),
            collab_card("cCancel", None, "p1", 400_000, None),
            collab_card("cExec", None, "p1", 600_000, None),
            collab_card("cOtherProj", None, "p2", 800_000, None),
            collab_card("cTooFar", None, "p1", 1_061_000, None),
        ];
        let runs = vec![
            run_fact("rP", "p1", 10_010, "paused", "手动暂停说明"),
            run_fact("rF", "p1", 200_020, "failed", "执行器失败说明"),
            run_fact("rC", "p1", 400_030, "cancelled", "用户取消说明"),
            run_fact("rE", "p1", 600_010, "executing", "仍在执行"),
            run_fact("rP2", "p2", 800_010, "paused", "p2 项目暂停"),
            run_fact("rFar", "p1", 1_000_000, "done", "距离 61 秒的 run"),
        ];
        assert!(reconcile_terminal_collab_cards_in(&mut list, &runs, 2_000_000));
        assert!(list[0].reply_text.as_deref().unwrap().starts_with("协同已暂停："));
        assert!(list[1].reply_text.as_deref().unwrap().starts_with("协同失败："));
        assert!(list[2].reply_text.as_deref().unwrap().starts_with("协同已取消："));
        assert_eq!(list[3].collab_run_id.as_deref(), None, "非终态 executing 不回填");
        assert_eq!(list[4].collab_run_id.as_deref(), Some("rP2"), "p2 同项目卡正常绑 p2 的 run");
        assert_eq!(list[5].collab_run_id.as_deref(), None, "超过 60s 窗口不兜底绑定");
    }

    fn jsonl_lines(objs: Vec<serde_json::Value>) -> std::io::Cursor<Vec<u8>> {
        let mut s = String::new();
        for o in objs {
            s.push_str(&serde_json::to_string(&o).unwrap());
            s.push('\n');
        }
        std::io::Cursor::new(s.into_bytes())
    }

    fn u_msg(content: serde_json::Value) -> serde_json::Value {
        serde_json::json!({ "type": "user", "timestamp": "2026-12-29T15:53:41Z", "message": { "role": "user", "content": content } })
    }

    fn a_msg(blocks: serde_json::Value) -> serde_json::Value {
        serde_json::json!({ "type": "assistant", "timestamp": "2026-12-29T15:53:50Z", "message": { "role": "assistant", "content": blocks } })
    }

    #[test]
    fn clean_final_turn_reply_extracts_only_completed_last_turn() {
        // 1) 用户 Esc 拒绝工具并中断、随后 /exit（真实 2026-12-29 rednote 卡片形态）：必须返回 None，不拿上一轮旧文案冒充
        let interrupted = jsonl_lines(vec![
            u_msg(serde_json::json!("https://www.rednote.com/zh/download 帮我把安卓apk下载下来")),
            a_msg(serde_json::json!([{"type":"text","text":"我先去找下载地址"},{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"curl x"}}])),
            u_msg(serde_json::json!([{"type":"tool_result","tool_use_id":"t1","is_error":true,"content":"The user doesn't want to proceed with this tool use."}])),
            u_msg(serde_json::json!([{"type":"text","text":"[Request interrupted by user for tool use]"}])),
            serde_json::json!({ "type": "file-history-snapshot" }),
            u_msg(serde_json::json!("<command-name>/exit</command-name>")),
            u_msg(serde_json::json!("<local-command-stdout>Goodbye!</local-command-stdout>")),
        ]);
        assert_eq!(extract_clean_final_turn_reply_from_reader(interrupted), None);

        // 2) 工具完成后模型给出最终文本，随后 /exit 本地命令回显与非内容行：返回真实最终回复与原 prompt
        let clean_after_tools = jsonl_lines(vec![
            u_msg(serde_json::json!("查一下收益")),
            a_msg(serde_json::json!([{"type":"tool_use","id":"t2","name":"Bash","input":{"command":"ls"}}])),
            u_msg(serde_json::json!([{"type":"tool_result","tool_use_id":"t2","content":"ok"}])),
            a_msg(serde_json::json!([{"type":"text","text":"今日收益 +1.2%，运行正常。"}])),
            serde_json::json!({ "type": "attachment" }),
            serde_json::json!({ "type": "system", "subtype": "turn_duration" }),
            u_msg(serde_json::json!("<command-name>/exit</command-name>")),
            u_msg(serde_json::json!("<local-command-caveat>Caveat: ...</local-command-caveat>")),
        ]);
        assert_eq!(
            extract_clean_final_turn_reply_from_reader(clean_after_tools),
            Some(("查一下收益".to_string(), "今日收益 +1.2%，运行正常。".to_string()))
        );

        // 3) assistant 停在 tool_use（进程在工具执行中被退出）：返回 None
        let mid_tool = jsonl_lines(vec![
            u_msg(serde_json::json!("跑一下测试")),
            a_msg(serde_json::json!([{"type":"text","text":"马上跑"},{"type":"tool_use","id":"t3","name":"Bash","input":{"command":"pytest"}}])),
        ]);
        assert_eq!(extract_clean_final_turn_reply_from_reader(mid_tool), None);

        // 4) 新一轮只有 prompt 尚未回复时不能取上一轮回复
        let new_turn_only = jsonl_lines(vec![
            u_msg(serde_json::json!("第一问")),
            a_msg(serde_json::json!([{"type":"text","text":"第一答"}])),
            u_msg(serde_json::json!("第二问")),
        ]);
        assert_eq!(extract_clean_final_turn_reply_from_reader(new_turn_only), None);
    }

    #[test]
    fn close_terminal_waiting_only_preserves_queued_collab_and_fresh_cards() {
        let base = UnifiedSessionRecord {
            id: "w1".into(),
            request_id: Some("r-old-wait".into()),
            task_id: Some("t1".into()),
            project_id: Some("p1".into()),
            task_title: "测试".into(),
            user_text: "第一轮".into(),
            reply_text: None,
            session_id: None,
            session_path: None,
            status: "waiting_reply".into(),
            source: "unified".into(),
            created_at: 1_000,
            updated_at: 1_000,
            finished_at: None,
            collab_run_id: None,
            reply_to_record_id: None,
        };
        let mut list = vec![base.clone()];
        let mut queued_t1 = list[0].clone();
        queued_t1.id = "q1".into();
        queued_t1.status = "queued".into();
        let mut other_task = list[0].clone();
        other_task.id = "w2".into();
        other_task.task_id = Some("t2".into());
        let mut collab_c = list[0].clone();
        collab_c.id = "c1".into();
        collab_c.status = "collab".into();
        let mut fresh_t1 = list[0].clone();
        fresh_t1.id = "fresh".into();
        fresh_t1.updated_at = 19_900;
        list.extend([queued_t1, other_task, collab_c, fresh_t1]);

        let mut notes = HashMap::new();
        notes.insert("t1".to_string(), NOTE_EXIT_NO_REPLY.to_string());
        assert!(close_terminal_waiting_only_in(&mut list, &notes, 20_000, 1_000));
        assert_eq!(list[0].status, "completed");
        assert_eq!(list[0].reply_text.as_deref(), Some(NOTE_EXIT_NO_REPLY));
        assert_eq!(list[0].finished_at, Some(20_000));
        assert_eq!(list[1].status, "queued", "queued 卡绝不因 PTY 退出直接收口，交给前端队列对账");
        assert_eq!(list[2].status, "waiting_reply", "其它任务卡不受影响");
        assert_eq!(list[3].status, "collab", "collab 卡不受影响");
        assert_eq!(list[4].status, "waiting_reply", "宽限期内的新卡不误关");
        assert!(!close_terminal_waiting_only_in(&mut list, &notes, 20_500, 1_000), "幂等：宽限期未过且无可关卡时不重复变更");
        assert!(close_terminal_waiting_only_in(&mut list, &notes, 21_000, 1_000), "原新卡过宽限期后若仍挂起则正常收口");
        assert_eq!(list[4].status, "completed");
    }

    #[test]
    fn record_reply_first_then_close_leftover_does_not_overwrite_real_reply() {
        let mut list = Vec::new();
        assert!(apply_activity_in(&mut list, &act("waiting_reply", "r1", "t1", "第一条"), 1_000));
        assert!(apply_activity_in(&mut list, &act("waiting_reply", "r2", "t1", "第二条"), 2_000));

        let input = TurnReplyInput {
            task_id: "t1".into(),
            project_id: None,
            session_id: Some("sid".into()),
            session_path: Some("/tmp/s.jsonl".into()),
            orig_user: "第一条".into(),
            reply_text: "第一条的真实回复".into(),
        };
        assert!(record_turn_reply_in(&mut list, &input, 5_000));
        let mut notes = HashMap::new();
        notes.insert("t1".to_string(), NOTE_EXIT_LEFT_OVER.to_string());
        assert!(close_terminal_waiting_only_in(&mut list, &notes, 5_001, 0));

        let r1 = by_rid(&list, "r1");
        let r2 = by_rid(&list, "r2");
        assert_eq!(r1.status, "completed");
        assert_eq!(r1.reply_text.as_deref(), Some("第一条的真实回复"), "真实回复绝不被退出收口说明覆盖");
        assert_eq!(r1.session_id.as_deref(), Some("sid"));
        assert_eq!(r2.status, "completed");
        assert_eq!(r2.reply_text.as_deref(), Some(NOTE_EXIT_LEFT_OVER));
    }
}
