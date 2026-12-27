//! 统一入口「驻留主会话」（2026-12-27 用户拍板：统一入口单独就是一个一直驻留的 Claude Code 会话，主会话固定使用 DeepSeek）：
//! - 逻辑上固定一个 `session_id` 与固定 `cwd`（Claude `--resume` 依赖 cwd 定位会话 JSONL，cwd 初始化后绝不漂移）；
//! - 每轮以 `claude -p --model <DeepSeek> --output-format json --permission-mode bypassPermissions --resume <sessionId>`（首轮 `--session-id`）执行，
//!   **开启会话持久化**（绝不传 `--no-session-persistence`），流程、工具与上下文记忆完全交给 Claude Code 自己管理；
//! - 全局 FIFO 队列互斥锁串行执行轮次：桌面统一入口、微信、飞书同时发多条消息自动按到达顺序排队依次跑，每条消息对应一张统一会话记录卡回填真实回复；
//! - 远程渠道（`channel`/`chat_key`）执行完直接调用 `remote_hub::send_remote_text` 把回复推回原聊天（在哪问在哪答）。

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::AppHandle;
use tokio::io::AsyncReadExt;

use crate::autonomy::store::{ensure_private_file, truncate_chars};
use crate::unified_session::{upsert_hub_record, UnifiedSessionRecord};

pub(crate) const HUB_TURN_TIMEOUT_SECS: u64 = 1800; // 30 分钟（驻留主会话会做完整任务/部署，不能按意图分析 3 分钟掐断）
const HUB_REMOTE_REPLY_MAX_CHARS: usize = 6_000;
const HUB_RECORD_USER_MAX_CHARS: usize = 4_000;
const HUB_RECORD_REPLY_MAX_CHARS: usize = 20_000;
const HUB_RECORD_TITLE: &str = "驻留主会话";
const HUB_SOURCE: &str = "unified_hub";

const HUB_SYSTEM_ROLE: &str = "你是飞流（FlowRouter）统一入口的驻留主助手，固定使用 DeepSeek，与用户保持同一个连续会话，拥有完整上下文记忆。总目标：用户只负责说需求，后面的事你直接用工具自动做完（读写文件、执行命令、跑测试、git 分支/commit/合并、清理不用的 worktree、部署等），不要只给口头承诺或让用户自己复制命令执行。规则：1) 遵守当前项目 CLAUDE.md 与用户历史拍板口径；2) 删除任何 worktree 或分支前，必须先确认其中的代码已经合入并 commit 到主分支、主工作区已同步干净，绝不丢代码；3) 未经用户明确要求不要 push 到远程；4) 只有真正需要用户拍板/选择方向时才停下，并用简短中文说清楚需要你决定什么。";

static HUB_QUEUE_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
static HUB_INFLIGHT: AtomicUsize = AtomicUsize::new(0);
static META_LOCK: OnceLock<parking_lot::Mutex<()>> = OnceLock::new();

fn hub_queue_lock() -> &'static tokio::sync::Mutex<()> {
    HUB_QUEUE_LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn meta_lock() -> &'static parking_lot::Mutex<()> {
    META_LOCK.get_or_init(|| parking_lot::Mutex::new(()))
}

fn default_true() -> bool {
    true
}

struct HubInflightGuard;
impl Drop for HubInflightGuard {
    fn drop(&mut self) {
        HUB_INFLIGHT.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct HubSessionMeta {
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub model_id: String,
    #[serde(default)]
    pub turn_count: u64,
    #[serde(default)]
    pub last_reply_at: i64,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HubSessionStatePublic {
    pub enabled: bool,
    pub session_id: String,
    pub session_path: Option<String>,
    pub cwd: String,
    pub model_id: String,
    pub model_label: String,
    pub turn_count: u64,
    pub running_or_queued: usize,
    pub last_reply_at: i64,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct HubTurnInput {
    #[serde(default)]
    pub request_id: Option<String>,
    pub prompt: String,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub project_name: Option<String>,
    #[serde(default)]
    pub cwd_hint: Option<String>,
    #[serde(default)]
    pub channel: Option<String>,
    #[serde(default)]
    pub chat_key: Option<String>,
    #[serde(default)]
    pub reply_to_record_id: Option<String>,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HubTurnOutput {
    pub ok: bool,
    pub reply_text: String,
    pub session_id: String,
    pub session_path: Option<String>,
    pub duration_ms: u64,
}

fn state_file_path() -> Result<PathBuf, String> {
    let home = crate::platform::home_dir().ok_or_else(|| "找不到用户目录".to_string())?;
    Ok(home.join(".nezha").join("unified-hub-session.json"))
}

fn read_meta_unlocked() -> HubSessionMeta {
    let Ok(path) = state_file_path() else { return HubSessionMeta { enabled: true, ..HubSessionMeta::default() } };
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<HubSessionMeta>(&s).ok())
        .unwrap_or(HubSessionMeta { enabled: true, ..HubSessionMeta::default() })
}

pub(crate) fn is_resident_hub_enabled() -> bool {
    let _g = meta_lock().lock();
    read_meta_unlocked().enabled
}

fn save_meta_unlocked(meta: &HubSessionMeta) -> Result<(), String> {
    let path = state_file_path()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建目录失败：{e}"))?;
    }
    crate::autonomy::store::write_json_atomic(&path, meta)?;
    ensure_private_file(&path)?;
    Ok(())
}

/// 固定使用 DeepSeek：优先 `tiers.fast` 若本身是 DeepSeek，其次任一 id/label 含 deepseek 的 profile，再退回 fast 档。
pub(crate) fn resolve_hub_deepseek_profile(file: &crate::model_provider::ModelsFile) -> Option<crate::model_provider::ModelProfile> {
    let fast_id = file.policy.tiers.fast.trim();
    if !fast_id.is_empty() && fast_id.to_lowercase().contains("deepseek") {
        if let Some(p) = file.profiles.iter().find(|p| p.id == fast_id) {
            return Some(p.clone());
        }
    }
    if let Some(p) = file.profiles.iter().find(|p| {
        let hay = format!("{} {}", p.id, p.label).to_lowercase();
        hay.contains("deepseek")
    }) {
        return Some(p.clone());
    }
    file.profiles.iter().find(|p| p.id == fast_id).cloned().or_else(|| file.profiles.first().cloned())
}

pub(crate) fn build_hub_turn_args(
    prompt: &str,
    model_arg: Option<&str>,
    session_id: &str,
    resume: bool,
) -> Vec<String> {
    let mut args = vec![
        "-p".to_string(),
        prompt.to_string(),
        "--model".to_string(),
        model_arg.unwrap_or("").to_string(),
        "--output-format".to_string(),
        "json".to_string(),
        "--permission-mode".to_string(),
        "bypassPermissions".to_string(),
        "--append-system-prompt".to_string(),
        HUB_SYSTEM_ROLE.to_string(),
    ];
    if resume {
        args.push("--resume".to_string());
    } else {
        args.push("--session-id".to_string());
    }
    args.push(session_id.to_string());
    args
}

/// 在用户原话前加一小段「当前桌面聚焦项目」上下文，避免驻留会话 cwd 固定而用户切换到别的项目时找错目录。
/// 写入统一会话卡片的 `user_text` 仍是用户原话，只有发给 Claude 的 prompt 带这段头。
pub(crate) fn build_hub_turn_prompt(user_prompt: &str, project_name: Option<&str>, project_path: Option<&str>, hub_cwd: &str) -> String {
    let name = project_name.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("");
    let path = project_path.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("");
    if path.is_empty() {
        return user_prompt.to_string();
    }
    let same_cwd = Path::new(path).canonicalize().ok() == Path::new(hub_cwd).canonicalize().ok();
    format!(
        "[飞流上下文] 用户当前在桌面「{}」项目视图发消息（目录：{}{}）。若本条是在延续上文对话请结合上文连续处理；若涉及其他目录可直接用绝对路径跨目录操作。\n\n{}",
        if name.is_empty() { path } else { name },
        path,
        if same_cwd { "，与当前工作目录一致" } else { "" },
        user_prompt
    )
}

fn clean_prompt(raw: &str) -> String {
    raw.chars()
        .filter(|c| *c == '\n' || *c == '\t' || !c.is_control())
        .collect::<String>()
        .trim()
        .to_string()
}

fn resolve_cwd_from_hint(cwd_hint: Option<&str>, project_id: Option<&str>) -> Result<String, String> {
    if let Some(h) = cwd_hint.map(str::trim).filter(|s| !s.is_empty()) {
        if Path::new(h).is_dir() {
            // 保留与项目配置一致的原始路径字符串（不 canonicalize），保证项目会话目录编码与前端按 path 匹配均一致
            let trimmed = h.trim_end_matches('/');
            return Ok(if trimmed.is_empty() { h.to_string() } else { trimmed.to_string() });
        }
    }
    if let Ok(projects) = crate::storage::load_projects() {
        if let Some(pid) = project_id.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(p) = projects.iter().find(|p| p.id == pid && Path::new(&p.path).is_dir()) {
                return Ok(p.path.clone());
            }
        }
        if let Some(p) = projects.iter().find(|p| Path::new(&p.path).is_dir()) {
            return Ok(p.path.clone());
        }
    }
    crate::platform::home_dir()
        .map(|p| p.to_string_lossy().to_string())
        .ok_or_else(|| "没有可用的工作目录".to_string())
}

fn load_or_init_meta(cwd_hint: Option<&str>, project_id: Option<&str>) -> Result<HubSessionMeta, String> {
    let _guard = meta_lock().lock();
    let mut meta = read_meta_unlocked();
    let mut changed = false;
    if meta.session_id.trim().is_empty() {
        meta.session_id = uuid::Uuid::new_v4().to_string();
        changed = true;
    }
    // cwd 一旦初始化绝不因后续 cwd_hint 变化而漂移：Claude --resume 按 cwd 定位会话 JSONL
    if meta.cwd.trim().is_empty() {
        meta.cwd = resolve_cwd_from_hint(cwd_hint, project_id)?;
        changed = true;
    }
    if meta.model_id.trim().is_empty() {
        let f = crate::model_provider::load_models_internal();
        meta.model_id = resolve_hub_deepseek_profile(&f).map(|p| p.id).unwrap_or_else(|| "deepseek".to_string());
        changed = true;
    }
    if changed {
        save_meta_unlocked(&meta)?;
    }
    Ok(meta)
}

fn resolve_hub_model_arg() -> Option<String> {
    let f = crate::model_provider::load_models_internal();
    resolve_hub_deepseek_profile(&f).and_then(|p| crate::model_provider::model_cli_arg(&p))
}

fn find_session_jsonl_by_id(session_id: &str) -> Option<String> {
    if session_id.trim().is_empty() {
        return None;
    }
    let home = crate::platform::home_dir()?;
    let projects_dir = home.join(".claude").join("projects");
    let rd = std::fs::read_dir(projects_dir).ok()?;
    let target_name = format!("{session_id}.jsonl");
    for entry in rd.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let cand = dir.join(&target_name);
        if cand.is_file() {
            return Some(cand.to_string_lossy().to_string());
        }
    }
    None
}

fn now_ms() -> i64 {
    chrono::Local::now().timestamp_millis()
}

fn make_record(meta: &HubSessionMeta, request_id: &str, prompt: &str, project_id: Option<String>, status: &str, reply: Option<String>, created_at: i64, reply_to_record_id: Option<String>) -> UnifiedSessionRecord {
    let sid = if meta.session_id.is_empty() { None } else { Some(meta.session_id.clone()) };
    let sp = find_session_jsonl_by_id(&meta.session_id);
    let clean_req: String = request_id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-').take(48).collect();
    let suffix = if clean_req.is_empty() { uuid::Uuid::new_v4().simple().to_string() } else { clean_req };
    UnifiedSessionRecord {
        id: format!("us_hub_{suffix}"),
        request_id: Some(request_id.to_string()),
        task_id: None,
        project_id,
        task_title: HUB_RECORD_TITLE.to_string(),
        user_text: truncate_chars(prompt.trim(), HUB_RECORD_USER_MAX_CHARS).0,
        reply_text: reply.map(|r| truncate_chars(&r, HUB_RECORD_REPLY_MAX_CHARS).0),
        session_id: sid,
        session_path: sp,
        status: status.to_string(),
        source: HUB_SOURCE.to_string(),
        created_at,
        updated_at: now_ms(),
        finished_at: if status == "completed" || status == "failed" { Some(now_ms()) } else { None },
        collab_run_id: None,
        reply_to_record_id,
    }
}

async fn run_claude_once(
    cwd: &str,
    args: Vec<String>,
    timeout_secs: u64,
) -> Result<(bool, String, String, String, u64), String> {
    let started = std::time::Instant::now();
    let launch = crate::app_settings::get_agent_launch_spec("claude");
    let login_env: Vec<(String, String)> = crate::app_settings::get_login_shell_env().to_vec();

    let mut cmd = tokio::process::Command::new(&launch.program);
    cmd.args(&args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    for key in crate::platform::SESSION_SCOPED_AGENT_ENV {
        cmd.env_remove(key);
    }
    for (k, v) in &login_env {
        cmd.env(k, v);
    }
    for (k, v) in &launch.extra_env {
        cmd.env(k, v);
    }
    // 驻留主会话不属于任何任务 PTY：必须摘掉 NEZHA_* 任务 hook 变量（放在 login_env 之后以防 shell 快照里带进来），
    // 避免其内部工具调用触发 event_watcher 把无关任务误判为 working/completed。
    for key in ["NEZHA_TASK_ID", "NEZHA_EVENT_DIR", "NEZHA_AGENT"] {
        cmd.env_remove(key);
    }
    if !login_env.iter().any(|(k, _)| k == "LANG") {
        cmd.env("LANG", "en_US.UTF-8");
    }
    if !login_env.iter().any(|(k, _)| k == "LC_CTYPE") {
        cmd.env("LC_CTYPE", "en_US.UTF-8");
    }

    let mut child = cmd.spawn().map_err(|e| format!("启动 Claude 主会话失败：{e}"))?;
    let child_pid = child.id();
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    let out_task = tokio::spawn(async move {
        let mut b = Vec::new();
        if let Some(mut p) = stdout_pipe.take() {
            let _ = p.read_to_end(&mut b).await;
        }
        b
    });
    let err_task = tokio::spawn(async move {
        let mut b = Vec::new();
        if let Some(mut p) = stderr_pipe.take() {
            let _ = p.read_to_end(&mut b).await;
        }
        b
    });

    let wait_res = tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait()).await;
    let status = match wait_res {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            out_task.abort();
            err_task.abort();
            return Err(format!("等待 Claude 主会话进程失败：{e}"));
        }
        Err(_) => {
            // 超时：先杀整个进程组（含它拉起的子进程），再 kill 直接子进程，防止后台子进程残留
            if let Some(pid) = child_pid {
                let _ = tokio::process::Command::new("kill").args(["-KILL", &format!("-{pid}")]).output().await;
            }
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            out_task.abort();
            err_task.abort();
            return Err(format!("本轮执行超过 {} 分钟上限已停止等待（会话上下文已保留，可继续发消息让它接着处理）", timeout_secs / 60));
        }
    };

    // 进程退出后读管道加超时封顶：防止模型拉起的后台进程继承了 stdout 管道导致 read_to_end 永远挂住
    let out_bytes = tokio::time::timeout(Duration::from_secs(10), out_task).await.ok().and_then(|r| r.ok()).unwrap_or_default();
    let err_bytes = tokio::time::timeout(Duration::from_secs(5), err_task).await.ok().and_then(|r| r.ok()).unwrap_or_default();

    let stdout_txt = String::from_utf8_lossy(&out_bytes).trim().to_string();
    let stderr_txt = String::from_utf8_lossy(&err_bytes).trim().to_string();
    let duration_ms = started.elapsed().as_millis() as u64;

    if let Ok(v) = serde_json::from_str::<Value>(&stdout_txt) {
        let reply = v.get("result").and_then(Value::as_str).unwrap_or("").trim().to_string();
        let sid = v
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| args.last().cloned().unwrap_or_default());
        let is_err = v.get("is_error").and_then(Value::as_bool).unwrap_or(false) || !status.success();
        let reply_final = if reply.is_empty() {
            if stderr_txt.is_empty() { format!("（本轮未返回文本结果，退出码 {:?}）", status.code()) } else { truncate_chars(&stderr_txt, 1200).0 }
        } else {
            reply
        };
        return Ok((!is_err, reply_final, sid, stderr_txt, duration_ms));
    }

    // 非 JSON 输出兜底（如 CLI 启动报错纯文本 stderr）
    let combined = if stdout_txt.is_empty() { stderr_txt.clone() } else { stdout_txt.clone() };
    Ok((status.success(), if combined.is_empty() { format!("（进程退出码 {:?}）", status.code()) } else { combined }, args.last().cloned().unwrap_or_default(), stderr_txt, duration_ms))
}

pub(crate) fn is_session_missing_error(reply: &str) -> bool {
    let low = reply.to_lowercase();
    low.contains("no conversation found") || (low.contains("session") && low.contains("not found"))
}

#[tauri::command]
pub async fn unified_hub_session_get_state() -> Result<HubSessionStatePublic, String> {
    let meta = load_or_init_meta(None, None)?;
    let model_label = {
        let f = crate::model_provider::load_models_internal();
        resolve_hub_deepseek_profile(&f).map(|p| p.label).unwrap_or_else(|| "DeepSeek".to_string())
    };
    let sp = find_session_jsonl_by_id(&meta.session_id);
    Ok(HubSessionStatePublic {
        enabled: meta.enabled,
        session_id: meta.session_id,
        session_path: sp,
        cwd: meta.cwd,
        model_id: meta.model_id,
        model_label,
        turn_count: meta.turn_count,
        running_or_queued: HUB_INFLIGHT.load(Ordering::SeqCst),
        last_reply_at: meta.last_reply_at,
    })
}

#[tauri::command]
pub async fn unified_hub_session_set_enabled(enabled: bool) -> Result<(), String> {
    let _g = meta_lock().lock();
    let mut meta = read_meta_unlocked();
    meta.enabled = enabled;
    save_meta_unlocked(&meta)
}

/// 供远程统一入口（微信/飞书 `handle_incoming`）直接调用：后台异步排队执行，绝不阻塞 webhook 接收后续消息。
pub(crate) fn spawn_remote_turn(app: AppHandle, channel: &str, chat_key: &str, prompt: String) {
    let ch = channel.to_string();
    let ck = chat_key.to_string();
    let req_id = uuid::Uuid::new_v4().to_string();
    tauri::async_runtime::spawn(async move {
        let res = unified_hub_session_turn(
            app.clone(),
            HubTurnInput {
                request_id: Some(req_id),
                prompt,
                project_id: None,
                project_name: None,
                cwd_hint: None,
                channel: Some(ch.clone()),
                chat_key: Some(ck.clone()),
                reply_to_record_id: None,
            },
        )
        .await;
        if let Err(e) = res {
            let _ = crate::remote_hub::send_remote_text(&ch, &ck, &format!("统一入口主会话处理失败：{}", truncate_chars(&e, 300).0)).await;
        }
    });
}

#[tauri::command]
pub async fn unified_hub_session_turn(app: AppHandle, input: HubTurnInput) -> Result<HubTurnOutput, String> {
    let prompt = clean_prompt(&input.prompt);
    if prompt.is_empty() {
        return Err("请输入要给主会话说的内容".to_string());
    }
    if prompt.chars().count() > 32_000 {
        return Err("单条消息过长（上限 32,000 字符）".to_string());
    }
    HUB_INFLIGHT.fetch_add(1, Ordering::SeqCst);
    let _inflight_guard = HubInflightGuard;

    let request_id = input
        .request_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let created_at = now_ms();
    let project_id = input.project_id.clone();
    let reply_to_record_id = input.reply_to_record_id.clone().filter(|s| !s.trim().is_empty());

    let meta0 = load_or_init_meta(input.cwd_hint.as_deref(), input.project_id.as_deref())?;
    let _ = upsert_hub_record(&app, make_record(&meta0, &request_id, &prompt, project_id.clone(), "queued", None, created_at, reply_to_record_id.clone()));

    // 全局 FIFO 互斥锁：多条消息（含桌面与微信/飞书并发）严格排队，一轮跑完再跑下一轮，绝不同时写同一个 session JSONL
    let _guard = hub_queue_lock().lock().await;

    let mut meta = load_or_init_meta(input.cwd_hint.as_deref(), input.project_id.as_deref())?;
    let _ = upsert_hub_record(&app, make_record(&meta, &request_id, &prompt, project_id.clone(), "running", None, created_at, reply_to_record_id.clone()));

    let is_remote = input.channel.as_deref().map(str::trim).filter(|s| !s.is_empty()).is_some()
        && input.chat_key.as_deref().map(str::trim).filter(|s| !s.is_empty()).is_some();
    if is_remote {
        let ch = input.channel.as_deref().unwrap_or("");
        let ck = input.chat_key.as_deref().unwrap_or("");
        let _ = crate::remote_hub::send_remote_text(ch, ck, "已收到，统一入口驻留主会话（DeepSeek，连续记忆）正在处理，回复好了自动发给你。").await;
    }

    if !Path::new(&meta.cwd).is_dir() {
        let msg = format!("驻留主会话工作目录暂时不存在（{}），未启动本轮以免会话错位，请确认目录恢复后再发。", meta.cwd);
        let _ = upsert_hub_record(&app, make_record(&meta, &request_id, &prompt, project_id, "failed", Some(msg.clone()), created_at, reply_to_record_id));
        return Ok(HubTurnOutput { ok: false, reply_text: msg, session_id: meta.session_id, session_path: None, duration_ms: 0 });
    }

    let model_arg = resolve_hub_model_arg();
    // 传给 Claude 的 prompt 附带当前聚焦项目上下文；卡片里展示的用户原话保持纯净
    let full_turn_prompt = build_hub_turn_prompt(&prompt, input.project_name.as_deref(), input.cwd_hint.as_deref(), &meta.cwd);
    let resume = meta.turn_count > 0;
    let args = build_hub_turn_args(&full_turn_prompt, model_arg.as_deref(), &meta.session_id, resume);
    let res = run_claude_once(&meta.cwd, args, HUB_TURN_TIMEOUT_SECS).await;

    let (ok, mut reply, mut sid, duration_ms) = match res {
        Ok((ok_flag, text, sid_out, _stderr_out, ms)) => {
            // resume 找不到原会话文件时自愈：保留固定 DeepSeek 模型，换一个新固定 sessionId 接着服务，绝不永久卡死
            if !ok_flag && resume && is_session_missing_error(&text) {
                let new_sid = uuid::Uuid::new_v4().to_string();
                meta.session_id = new_sid.clone();
                meta.turn_count = 0;
                {
                    let _g = meta_lock().lock();
                    let _ = save_meta_unlocked(&meta);
                }
                let retry_args = build_hub_turn_args(&full_turn_prompt, model_arg.as_deref(), &new_sid, false);
                match run_claude_once(&meta.cwd, retry_args, HUB_TURN_TIMEOUT_SECS).await {
                    Ok((ok2, text2, sid2, _, ms2)) => (ok2, format!("（原会话文件未找到，已自动开启新的驻留会话并继续）\n\n{text2}"), sid2, ms + ms2),
                    Err(e2) => (false, format!("{text}；自动重建会话也失败：{e2}"), new_sid, ms),
                }
            } else {
                (ok_flag, text, sid_out, ms)
            }
        }
        Err(e) => (false, format!("⚠️ 主会话本轮未完成：{e}"), meta.session_id.clone(), 0),
    };
    meta.turn_count = meta.turn_count.saturating_add(1);
    meta.last_reply_at = now_ms();
    if !sid.trim().is_empty() {
        meta.session_id = sid.clone();
    } else {
        sid = meta.session_id.clone();
    }
    {
        let _g = meta_lock().lock();
        let _ = save_meta_unlocked(&meta);
    }

    let sp = find_session_jsonl_by_id(&meta.session_id);
    let status_str = if ok { "completed" } else { "failed" };
    let _ = upsert_hub_record(&app, make_record(&meta, &request_id, &prompt, project_id, status_str, Some(reply.clone()), created_at, reply_to_record_id));

    if is_remote {
        let ch = input.channel.as_deref().unwrap_or("");
        let ck = input.chat_key.as_deref().unwrap_or("");
        let remote_txt = if reply.chars().count() > HUB_REMOTE_REPLY_MAX_CHARS {
            format!("{}\n\n（内容较长已截断，完整回复请在桌面统一会话查看）", truncate_chars(&reply, HUB_REMOTE_REPLY_MAX_CHARS).0)
        } else {
            reply.clone()
        };
        if let Err(e) = crate::remote_hub::send_remote_text(ch, ck, &remote_txt).await {
            reply.push_str(&format!("\n\n（远程回推失败：{e}）"));
        }
    }

    Ok(HubTurnOutput {
        ok,
        reply_text: reply,
        session_id: sid,
        session_path: sp,
        duration_ms,
    })
}

#[tauri::command]
pub async fn check_paths_exist(paths: Vec<String>) -> Result<Vec<bool>, String> {
    tokio::task::spawn_blocking(move || {
        paths.into_iter().take(200).map(|p| {
            let t = p.trim();
            !t.is_empty() && Path::new(t).exists()
        }).collect::<Vec<bool>>()
    })
    .await
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_provider::{ModelPolicy, ModelProfile, ModelsFile, TierMap};

    fn prof(id: &str, label: &str, one_m: bool) -> ModelProfile {
        ModelProfile {
            id: id.to_string(),
            label: label.to_string(),
            provider: "ollama".to_string(),
            one_m,
            context_window: None,
            supports_tools: Some(true),
            supports_vision: None,
            cost_tier: None,
            source: "test".to_string(),
            verified_at: None,
            last_probe_error: None,
        }
    }

    #[test]
    fn hub_args_persist_session_and_keep_tools_with_deepseek_model() {
        let args = build_hub_turn_args("合并主分支", Some("deepseek-model[1m]"), "sess-uuid-1", false);
        assert!(args.windows(2).any(|w| w == ["--session-id", "sess-uuid-1"]));
        assert!(args.windows(2).any(|w| w == ["--model", "deepseek-model[1m]"]));
        assert!(args.windows(2).any(|w| w == ["--permission-mode", "bypassPermissions"]));
        assert!(!args.contains(&"--no-session-persistence".to_string()), "驻留会话必须持久化会话，绝不能 no-session-persistence");
        assert!(!args.contains(&"--tools".to_string()), "驻留会话必须有完整工具能力");
        assert!(args.windows(2).any(|w| w[0] == "--append-system-prompt"));

        let r_args = build_hub_turn_args("继续", Some("m"), "sess-uuid-1", true);
        assert!(r_args.windows(2).any(|w| w == ["--resume", "sess-uuid-1"]));
        assert!(!r_args.contains(&"--session-id".to_string()));
    }

    #[test]
    fn deepseek_profile_resolution_prefers_fast_deepseek_and_detects_missing_session() {
        let mut policy = ModelPolicy::default();
        policy.tiers = TierMap { fast: "kimi-fast".into(), standard: "ds-std".into(), deep: "kimi-deep".into() };
        let file = ModelsFile {
            profiles: vec![prof("kimi-fast", "kimi", true), prof("ccs-claude-ollama--deepseek-v4.1-flash", "deepseek", true)],
            policy,
        };
        assert_eq!(resolve_hub_deepseek_profile(&file).map(|p| p.id).as_deref(), Some("ccs-claude-ollama--deepseek-v4.1-flash"));

        let mut policy2 = ModelPolicy::default();
        policy2.tiers.fast = "ds-fast".into();
        let file2 = ModelsFile { profiles: vec![prof("ds-fast", "ds", false), prof("kimi-fast", "kimi", true)], policy: policy2 };
        assert_eq!(resolve_hub_deepseek_profile(&file2).map(|p| p.id).as_deref(), Some("ds-fast"));

        assert!(is_session_missing_error("No conversation found with session ID abc"));
        assert!(!is_session_missing_error("测试失败：assert 1 != 2"));
    }

    #[test]
    fn clean_prompt_strips_control_chars_but_keeps_newlines() {
        assert_eq!(clean_prompt("  第一行\r\n第二行\0  "), "第一行\n第二行");
    }

    #[test]
    fn hub_turn_prompt_carries_focus_project_context_and_keeps_original() {
        let p = build_hub_turn_prompt("把代码合入主分支", Some("策略项目"), Some("/tmp/some-proj"), "/tmp/hub-cwd");
        assert!(p.contains("策略项目"));
        assert!(p.contains("/tmp/some-proj"));
        assert!(p.ends_with("\n\n把代码合入主分支"));

        let no_path = build_hub_turn_prompt("继续", None, None, "/tmp/hub-cwd");
        assert_eq!(no_path, "继续");
    }

    #[test]
    fn hub_meta_enabled_defaults_to_true_when_field_absent() {
        let m: HubSessionMeta = serde_json::from_str(r#"{"sessionId":"s1","cwd":"/tmp"}"#).unwrap();
        assert!(m.enabled);
    }
}
