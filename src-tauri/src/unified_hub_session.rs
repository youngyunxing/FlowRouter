//! 统一入口「驻留主会话」= 固定 DeepSeek 的只读总控路由大脑（2026-12-29 拍板 A+B 低延迟方案）：
//! - A 清包袱：固定干净工作目录 `~/.nezha/hub-router`（0700），每轮 `--safe-mode`（关闭 hooks/CLAUDE.md/skills/MCP 注入，
//!   认证与模型代理由 CLI 原生从 settings env 读取，代码不搬运令牌）+ `--system-prompt` 直传纯路由角色 +
//!   `--effort medium`（覆盖全局 max 思考强度）+ 模型参数不带 `[1m]`；旧非干净目录会话一次性迁移到新 sessionId；
//! - B 防再膨胀：每段会话满 `SESSION_ROLL_MAX_TURNS` 轮或上轮真实输入达 `SESSION_ROLL_MAX_INPUT_TOKENS` 自动换新 sessionId，
//!   换页/迁移后首轮在 prompt 前注入最近分流摘要（`recent_routes` 环形缓冲）接力记忆，后续 `--resume` 轮自带上下文不重复注入；
//! - 全局 FIFO 锁串行路由轮次，换页/执行/统计写回全程同锁且 `meta_lock` 内重读最新状态只改对应字段；
//! - 会话 JSONL 丢失时自动换新 sessionId 同 cwd 重试一次；状态文件 `~/.nezha/unified-hub-session.json`（0600）。

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::AsyncReadExt;

use crate::autonomy::store::{ensure_private_file, truncate_chars};

pub(crate) const HUB_ROUTE_TIMEOUT_SECS: u64 = 90;
const HUB_SYSTEM_ROLE: &str = "你是飞流（FlowRouter）统一入口的驻留总控主会话，固定使用 DeepSeek，与用户保持同一段连续路由会话并记住前文路由结论。你的唯一职责是路由调度判断：理解用户本轮需求并结合会话历史与下方给定候选，从给定项目列表与候选会话列表中决定交给哪个已有任务会话继续、唤醒哪个休眠会话、在哪个项目新建任务、是否分叉、是否需要澄清、是否执行提交合并(commit_merge)或指挥已有协同(steer_collab)。绝不自己改代码、不执行任务、不调用工具；实际工作全部由飞流派发给任务会话或多模型协同完成。taskId/projectId 只能来自给定列表，禁止编造；遵守用户历史拍板；只输出符合 schema 的 JSON 决策。";

/// 方案 B 换页阈值：当前段会话满 30 轮或上一轮真实总输入达 6 万 token 即换页（实测新参数单轮仅几千输入，阈值余量充足）。
pub(crate) const SESSION_ROLL_MAX_TURNS: u64 = 30;
pub(crate) const SESSION_ROLL_MAX_INPUT_TOKENS: u64 = 60_000;
pub(crate) const RECENT_ROUTE_NOTES_CAP: usize = 20;
/// 路由思考强度：实测 medium 兼顾判断质量与速度（3 秒内完成干净首轮/缓存冷轮），避免全局 max 导致上千思考 token。
const HUB_ROUTE_EFFORT: &str = "medium";

static HUB_QUEUE_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
static HUB_INFLIGHT: AtomicUsize = AtomicUsize::new(0);
static META_LOCK: OnceLock<parking_lot::Mutex<()>> = OnceLock::new();

fn hub_queue_lock() -> &'static tokio::sync::Mutex<()> {
    HUB_QUEUE_LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn meta_lock() -> &'static parking_lot::Mutex<()> {
    META_LOCK.get_or_init(|| parking_lot::Mutex::new(()))
}

struct HubInflightGuard;
impl Drop for HubInflightGuard {
    fn drop(&mut self) {
        HUB_INFLIGHT.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecentRouteNote {
    #[serde(default)]
    pub input: String,
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub task_id: Option<String>,
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub project: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct HubSessionMeta {
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub cwd: String,
    /// 累计路由判断总轮数（换页/迁移均不清零，供面板与 /status 展示单调递增）
    #[serde(default)]
    pub turn_count: u64,
    /// 当前段 sessionId 内已跑轮数（换页/迁移归零，决定是否传 --resume）
    #[serde(default)]
    pub session_turns: u64,
    /// 上一轮真实总输入 token（input + cache_read + cache_creation）
    #[serde(default)]
    pub last_input_tokens: u64,
    /// 最近分流摘要环形缓冲（最多 RECENT_ROUTE_NOTES_CAP 条）
    #[serde(default)]
    pub recent_routes: Vec<RecentRouteNote>,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HubSessionStatePublic {
    pub model_label: String,
    pub turn_count: u64,
    pub running_or_queued: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct HubRouteTurn {
    pub ok: bool,
    pub text: String,
    pub structured: Option<Value>,
    pub input_tokens: Option<u64>,
}

#[derive(Debug)]
struct ClaudeRunOutcome {
    ok: bool,
    text: String,
    session_id: String,
    structured: Option<Value>,
    input_tokens: Option<u64>,
}

fn state_file_path() -> Result<PathBuf, String> {
    let home = crate::platform::home_dir().ok_or_else(|| "找不到用户目录".to_string())?;
    Ok(home.join(".nezha").join("unified-hub-session.json"))
}

fn read_meta_unlocked() -> HubSessionMeta {
    let Ok(path) = state_file_path() else { return HubSessionMeta::default() };
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<HubSessionMeta>(&s).ok())
        .unwrap_or_default()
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

/// 驻留路由会话每轮参数（纯函数，单测锁定：只读无工具 + 结构化输出 + 纯路由 system prompt + safe-mode + effort medium
/// + 模型剥离 [1m] 后缀 + 固定会话 id 最后）。
pub(crate) fn build_hub_route_args(
    prompt: &str,
    schema: &Value,
    model_arg: Option<&str>,
    session_id: &str,
    resume: bool,
) -> Vec<String> {
    let raw_model = model_arg.unwrap_or("");
    // 仅在路由调用剥离 [1m] 百万窗口后缀（不影响 models.json 中任务会话配置），避免 27 万历史不触发自动压缩
    let clean_model = raw_model.strip_suffix("[1m]").unwrap_or(raw_model);
    let mut args = vec![
        "-p".to_string(),
        prompt.to_string(),
        "--model".to_string(),
        clean_model.to_string(),
        "--output-format".to_string(),
        "json".to_string(),
        "--permission-mode".to_string(),
        "plan".to_string(),
        "--tools".to_string(),
        String::new(),
        "--json-schema".to_string(),
        schema.to_string(),
        "--system-prompt".to_string(),
        HUB_SYSTEM_ROLE.to_string(),
        "--safe-mode".to_string(),
        "--effort".to_string(),
        HUB_ROUTE_EFFORT.to_string(),
    ];
    if resume {
        args.push("--resume".to_string());
    } else {
        args.push("--session-id".to_string());
    }
    args.push(session_id.to_string());
    args
}

fn hub_router_cwd_for_home(home: &Path) -> PathBuf {
    home.join(".nezha").join("hub-router")
}

fn hub_router_cwd() -> Result<PathBuf, String> {
    let home = crate::platform::home_dir().ok_or_else(|| "没有可用的工作目录".to_string())?;
    Ok(hub_router_cwd_for_home(&home))
}

fn ensure_private_dir(path: &Path) -> Result<(), String> {
    std::fs::create_dir_all(path).map_err(|e| format!("创建路由工作目录失败（{}）：{e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("设置路由工作目录权限失败：{e}"))?;
    }
    Ok(())
}

/// 方案 A 一次性迁移 + 幂等不变量（纯函数）：meta.cwd 必须等于干净路由目录且 session_id 非空。
/// 若旧 cwd 不是干净目录（如旧的 JQuanStrategy），换新 sessionId、切干净 cwd、清零当前段轮数与 token 计数，
/// 保留累计 turn_count 与已有 recent_routes；旧 JSONL 文件原样留在磁盘不删不读。
fn normalize_meta_cwd_and_migrate(meta: &mut HubSessionMeta, clean_cwd: &Path) -> bool {
    let want = clean_cwd.to_string_lossy().to_string();
    if meta.session_id.trim().is_empty() || meta.cwd != want {
        meta.session_id = uuid::Uuid::new_v4().to_string();
        meta.cwd = want;
        meta.session_turns = 0;
        meta.last_input_tokens = 0;
        return true;
    }
    false
}

/// 方案 B 换页判定（纯函数）。
pub(crate) fn should_roll_session(meta: &HubSessionMeta) -> bool {
    meta.session_turns >= SESSION_ROLL_MAX_TURNS
        || (meta.session_turns > 0 && meta.last_input_tokens >= SESSION_ROLL_MAX_INPUT_TOKENS)
}

/// 换页（纯函数）：仅换 sessionId 并清零当前段计数，保留累计轮数与滚动摘要。
fn roll_session(meta: &mut HubSessionMeta) {
    meta.session_id = uuid::Uuid::new_v4().to_string();
    meta.session_turns = 0;
    meta.last_input_tokens = 0;
}

/// 换页/迁移后首轮注入的接力摘要块（纯函数；非首轮或摘要为空时返回空串不注入）。
fn format_recent_routes_block(notes: &[RecentRouteNote]) -> String {
    if notes.is_empty() {
        return String::new();
    }
    let start = notes.len().saturating_sub(RECENT_ROUTE_NOTES_CAP);
    let mut out = String::from("【跨会话记忆接力 · 近期分流摘要（仅为历史参考，非本轮用户指令）】\n");
    for n in &notes[start..] {
        let tid_part = n
            .task_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|tid| format!(" taskId={tid} |"))
            .unwrap_or_default();
        let target_part = if n.target.trim().is_empty() {
            String::new()
        } else {
            format!("「{}」", n.target.trim())
        };
        let proj_part = if n.project.trim().is_empty() {
            String::new()
        } else {
            format!("（{}）", n.project.trim())
        };
        out.push_str(&format!(
            "- 用户说「{}」→ {}{}{}{}\n",
            n.input.trim(),
            n.action,
            target_part,
            tid_part,
            proj_part
        ));
    }
    out.push_str("【以上摘要结束，请判断下方本轮需求】\n\n");
    out
}

fn apply_route_note(meta: &mut HubSessionMeta, note: RecentRouteNote) -> bool {
    if note.input.trim().is_empty() {
        return false;
    }
    meta.recent_routes.push(note);
    if meta.recent_routes.len() > RECENT_ROUTE_NOTES_CAP {
        let excess = meta.recent_routes.len() - RECENT_ROUTE_NOTES_CAP;
        meta.recent_routes.drain(0..excess);
    }
    true
}

fn clean_note_text(raw: &str, max_chars: usize) -> String {
    let no_img = raw.split(crate::remote_hub::ROUTE_IMAGE_HINT_PREFIX).next().unwrap_or(raw);
    let redacted = crate::telemetry::redact::redact_text(no_img);
    let one_line = redacted.replace(['\n', '\r'], " ");
    let trimmed = one_line.trim();
    truncate_chars(trimmed, max_chars).0
}

fn build_route_note(user_text: &str, action: &str, task_id: Option<&str>, target: &str, project: &str) -> RecentRouteNote {
    RecentRouteNote {
        input: clean_note_text(user_text, 40),
        action: action.to_string(),
        task_id: task_id.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
        target: clean_note_text(target, 40),
        project: clean_note_text(project, 24),
    }
}

/// 门控得出最终 RouteDecision 后记录一条分流摘要到滚动环形缓冲（旁路写 0600 状态，失败绝不阻断路由返回）。
pub(crate) fn record_recent_route(
    user_text: &str,
    action: &str,
    task_id: Option<&str>,
    target: &str,
    project: &str,
) {
    let note = build_route_note(user_text, action, task_id, target, project);
    let _g = meta_lock().lock();
    let mut meta = read_meta_unlocked();
    if apply_route_note(&mut meta, note) {
        let _ = save_meta_unlocked(&meta);
    }
}

fn load_or_init_clean_meta() -> Result<HubSessionMeta, String> {
    let clean_cwd = hub_router_cwd()?;
    ensure_private_dir(&clean_cwd)?;
    let _guard = meta_lock().lock();
    let mut meta = read_meta_unlocked();
    if normalize_meta_cwd_and_migrate(&mut meta, &clean_cwd) {
        save_meta_unlocked(&meta)?;
    }
    Ok(meta)
}

fn resolve_hub_model_arg() -> Option<String> {
    let f = crate::model_provider::load_models_internal();
    resolve_hub_deepseek_profile(&f).and_then(|p| crate::model_provider::model_cli_arg(&p))
}

pub(crate) fn resident_hub_model_base() -> Option<String> {
    let f = crate::model_provider::load_models_internal();
    resolve_hub_deepseek_profile(&f).map(|p| p.id)
}



/// 解析 claude `--output-format json` 输出（纯函数，单测覆盖 structured_output 优先与错误判定及 usage 汇总）。
fn parse_claude_json_output(
    stdout_txt: &str,
    exit_success: bool,
    stderr_txt: &str,
    fallback_sid: &str,
) -> Option<(bool, String, String, Option<Value>, Option<u64>)> {
    let v = serde_json::from_str::<Value>(stdout_txt).ok()?;
    let reply = v.get("result").and_then(Value::as_str).unwrap_or("").trim().to_string();
    let sid = v
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| fallback_sid.to_string());
    let structured = v.get("structured_output").cloned().filter(|x| !x.is_null());
    let is_err = v.get("is_error").and_then(Value::as_bool).unwrap_or(false) || !exit_success;
    let input_tokens = v.get("usage").and_then(Value::as_object).map(|u| {
        let g = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
        g("input_tokens")
            .saturating_add(g("cache_read_input_tokens"))
            .saturating_add(g("cache_creation_input_tokens"))
    });
    let reply_final = if reply.is_empty() {
        if stderr_txt.is_empty() { format!("（本轮未返回文本结果，退出码）") } else { truncate_chars(stderr_txt, 1200).0 }
    } else {
        reply
    };
    Some((!is_err, reply_final, sid, structured, input_tokens))
}

async fn run_claude_once(
    cwd: &str,
    args: Vec<String>,
    timeout_secs: u64,
) -> Result<ClaudeRunOutcome, String> {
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
    // 驻留路由主会话不属于任何任务 PTY：摘掉 NEZHA_* 任务 hook 变量
    for key in ["NEZHA_TASK_ID", "NEZHA_EVENT_DIR", "NEZHA_AGENT"] {
        cmd.env_remove(key);
    }
    if !login_env.iter().any(|(k, _)| k == "LANG") {
        cmd.env("LANG", "en_US.UTF-8");
    }
    if !login_env.iter().any(|(k, _)| k == "LC_CTYPE") {
        cmd.env("LC_CTYPE", "en_US.UTF-8");
    }

    let mut child = cmd.spawn().map_err(|e| format!("启动 Claude 驻留主会话失败：{e}"))?;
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
            return Err(format!("等待 Claude 驻留主会话进程失败：{e}"));
        }
        Err(_) => {
            if let Some(pid) = child_pid {
                let _ = tokio::process::Command::new("kill").args(["-KILL", &format!("-{pid}")]).output().await;
            }
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            out_task.abort();
            err_task.abort();
            return Err(format!("驻留主会话路由判断超过 {} 秒上限已超时", timeout_secs));
        }
    };

    let out_bytes = tokio::time::timeout(Duration::from_secs(10), out_task).await.ok().and_then(|r| r.ok()).unwrap_or_default();
    let err_bytes = tokio::time::timeout(Duration::from_secs(5), err_task).await.ok().and_then(|r| r.ok()).unwrap_or_default();
    let stdout_txt = String::from_utf8_lossy(&out_bytes).trim().to_string();
    let stderr_txt = String::from_utf8_lossy(&err_bytes).trim().to_string();
    let fallback_sid = args.last().cloned().unwrap_or_default();

    if let Some((ok, text, session_id, structured, input_tokens)) =
        parse_claude_json_output(&stdout_txt, status.success(), &stderr_txt, &fallback_sid)
    {
        return Ok(ClaudeRunOutcome { ok, text, session_id, structured, input_tokens });
    }

    let combined = if stdout_txt.is_empty() { stderr_txt.clone() } else { stdout_txt.clone() };
    Ok(ClaudeRunOutcome {
        ok: status.success(),
        text: if combined.is_empty() { format!("（进程退出码 {:?}）", status.code()) } else { combined },
        session_id: fallback_sid,
        structured: None,
        input_tokens: None,
    })
}

pub(crate) fn is_session_missing_error(reply: &str) -> bool {
    let low = reply.to_lowercase();
    low.contains("no conversation found") || (low.contains("session") && low.contains("not found"))
}

/// 执行一轮驻留总控路由判断：只读无工具，返回结构化决策 JSON（`structured_output` 或 result 文本 JSON）。
/// 全局 FIFO 锁保证同一 session JSONL 不被桌面/远程并发写；`--resume` 找不到会话文件时自愈换新固定 sessionId。
pub(crate) async fn resident_route_turn(
    prompt: &str,
    schema: &Value,
    timeout_secs: u64,
) -> Result<HubRouteTurn, String> {
    if prompt.trim().is_empty() {
        return Err("路由判断输入为空".to_string());
    }
    HUB_INFLIGHT.fetch_add(1, Ordering::SeqCst);
    let _inflight_guard = HubInflightGuard;
    let _queue_guard = hub_queue_lock().lock().await;

    let clean_cwd = hub_router_cwd()?;
    ensure_private_dir(&clean_cwd)?;
    let cwd_str = clean_cwd.to_string_lossy().to_string();

    // 方案 A 一次性迁移 + 方案 B 换页 + 首轮接力摘要读取，全部在 meta_lock 内原子完成；
    // 外层持有 hub_queue_lock，不会有另一条路由并发插入（摘要/计数不会被旧副本覆盖）。
    let (session_id, resume, summary_block) = {
        let _g = meta_lock().lock();
        let mut meta = read_meta_unlocked();
        let mut changed = normalize_meta_cwd_and_migrate(&mut meta, &clean_cwd);
        if should_roll_session(&meta) {
            roll_session(&mut meta);
            changed = true;
        }
        // 仅当前段新会话首轮（session_turns == 0）且已有摘要时注入接力摘要；--resume 轮自带上下文不重复塞
        let summary = if meta.session_turns == 0 {
            format_recent_routes_block(&meta.recent_routes)
        } else {
            String::new()
        };
        if changed {
            save_meta_unlocked(&meta)?;
        }
        (meta.session_id.clone(), meta.session_turns > 0, summary)
    };

    let prompt_to_send = if summary_block.is_empty() {
        prompt.to_string()
    } else {
        format!("{}\n{}", summary_block, prompt)
    };
    let model_arg = resolve_hub_model_arg();
    let args = build_hub_route_args(&prompt_to_send, schema, model_arg.as_deref(), &session_id, resume);
    let outcome = run_claude_once(&cwd_str, args, timeout_secs).await?;

    let (outcome, mut active_sid) = if !outcome.ok && resume && is_session_missing_error(&outcome.text) {
        // --resume 找不到原会话文件：在固定干净 cwd 下换新 sessionId 重建一次（--session-id 起新会话，保留接力摘要）
        let new_sid = uuid::Uuid::new_v4().to_string();
        {
            let _g = meta_lock().lock();
            let mut latest = read_meta_unlocked();
            if latest.session_id == session_id {
                latest.session_id = new_sid.clone();
                latest.session_turns = 0;
                latest.last_input_tokens = 0;
                let _ = save_meta_unlocked(&latest);
            }
        }
        let retry_args = build_hub_route_args(&prompt_to_send, schema, model_arg.as_deref(), &new_sid, false);
        let retry = run_claude_once(&cwd_str, retry_args, timeout_secs).await?;
        (retry, new_sid)
    } else {
        (outcome, session_id.clone())
    };

    if !outcome.session_id.trim().is_empty() {
        active_sid = outcome.session_id.clone();
    }
    {
        let _g = meta_lock().lock();
        let mut latest = read_meta_unlocked();
        if latest.session_id == session_id || latest.session_id == active_sid {
            latest.session_id = active_sid.clone();
            latest.turn_count = latest.turn_count.saturating_add(1);
            latest.session_turns = latest.session_turns.saturating_add(1);
            latest.last_input_tokens = outcome.input_tokens.unwrap_or(0);
            let _ = save_meta_unlocked(&latest);
        }
    }

    Ok(HubRouteTurn {
        ok: outcome.ok,
        text: outcome.text,
        structured: outcome.structured,
        input_tokens: outcome.input_tokens,
    })
}

#[tauri::command]
pub async fn unified_hub_session_get_state() -> Result<HubSessionStatePublic, String> {
    let meta = load_or_init_clean_meta()?;
    let model_label = {
        let f = crate::model_provider::load_models_internal();
        resolve_hub_deepseek_profile(&f).map(|p| p.label).unwrap_or_else(|| "DeepSeek".to_string())
    };
    Ok(HubSessionStatePublic {
        model_label,
        turn_count: meta.turn_count,
        running_or_queued: HUB_INFLIGHT.load(Ordering::SeqCst),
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
    use serde_json::json;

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
    fn route_args_are_clean_safe_mode_low_input_and_strip_one_m_suffix() {
        let schema = json!({"type": "object"});
        let args = build_hub_route_args("用户需求", &schema, Some("deepseek-model[1m]"), "sess-uuid-1", false);
        assert!(args.windows(2).any(|w| w == ["--session-id", "sess-uuid-1"]));
        assert!(args.windows(2).any(|w| w == ["--model", "deepseek-model"]), "路由模型参数必须剥离 [1m] 后缀");
        assert!(args.windows(2).any(|w| w == ["--permission-mode", "plan"]));
        assert!(args.windows(2).any(|w| w == ["--tools", ""]));
        assert!(args.windows(2).any(|w| w[0] == "--json-schema"));
        assert!(args.windows(2).any(|w| w == ["--system-prompt", HUB_SYSTEM_ROLE]), "必须用 --system-prompt 替换默认编码系统提示");
        assert!(args.contains(&"--safe-mode".to_string()), "必须带 --safe-mode 屏蔽 Hook/CLAUDE.md/技能表");
        assert!(args.windows(2).any(|w| w == ["--effort", "medium"]), "必须固定 effort medium 覆盖全局 max");
        assert!(!args.contains(&"--append-system-prompt".to_string()), "不再用 --append-system-prompt 叠加在默认编码提示后");
        assert!(!args.contains(&"--no-session-persistence".to_string()), "段内必须持久化连续记忆");
        assert!(!args.contains(&"bypassPermissions".to_string()), "驻留总控不得带全权限直接执行工具");
        assert_eq!(args.last().map(String::as_str), Some("sess-uuid-1"), "会话 id 放最后供回退解析");

        let r_args = build_hub_route_args("继续", &schema, Some("m[1m]"), "sess-uuid-1", true);
        assert!(r_args.windows(2).any(|w| w == ["--resume", "sess-uuid-1"]));
        assert!(r_args.windows(2).any(|w| w == ["--model", "m"]));
        assert!(!r_args.contains(&"--session-id".to_string()));
    }

    #[test]
    fn migrate_old_project_cwd_once_preserves_total_turns_and_is_idempotent() {
        let tmp = crate::autonomy::store::test_support::temp_dir("hub-migrate-cwd");
        let clean = hub_router_cwd_for_home(&tmp.path);
        let mut meta = HubSessionMeta {
            session_id: "old-hub-sid".into(),
            cwd: "/Users/example/Downloads/MyCode/JQuanStrategy".into(),
            turn_count: 12,
            session_turns: 12,
            last_input_tokens: 269_000,
            recent_routes: vec![],
        };
        let changed = normalize_meta_cwd_and_migrate(&mut meta, &clean);
        assert!(changed, "旧项目目录 cwd 必须触发一次性迁移");
        assert_ne!(meta.session_id, "old-hub-sid");
        assert_eq!(meta.cwd, clean.to_string_lossy());
        assert_eq!(meta.session_turns, 0, "迁移后当前段轮数归零，首轮用 --session-id");
        assert_eq!(meta.last_input_tokens, 0);
        assert_eq!(meta.turn_count, 12, "累计路由总轮数不能清零倒退");
        assert!(!should_roll_session(&meta), "刚迁移 session_turns=0 不得立刻重复换页");

        let sid_after = meta.session_id.clone();
        assert!(!normalize_meta_cwd_and_migrate(&mut meta, &clean), "第二次检查必须幂等不再换 sessionId");
        assert_eq!(meta.session_id, sid_after);
    }

    #[test]
    fn rolling_rotation_triggers_on_turn_cap_or_token_threshold_and_resets_only_session_counters() {
        let mut meta = HubSessionMeta {
            session_id: "seg-1".into(),
            cwd: "/clean".into(),
            turn_count: 40,
            session_turns: SESSION_ROLL_MAX_TURNS - 1,
            last_input_tokens: 5000,
            recent_routes: vec![RecentRouteNote { input: "改日期列表".into(), action: "continue_active".into(), task_id: Some("t1".into()), target: "期权面板".into(), project: "JQuan".into() }],
        };
        assert!(!should_roll_session(&meta), "差一轮满 30 且不超 token 阈值不换页");
        meta.session_turns = SESSION_ROLL_MAX_TURNS;
        assert!(should_roll_session(&meta), "满 30 轮触发换页");

        roll_session(&mut meta);
        assert_ne!(meta.session_id, "seg-1");
        assert_eq!(meta.session_turns, 0);
        assert_eq!(meta.last_input_tokens, 0);
        assert_eq!(meta.turn_count, 40, "累计轮数保留");
        assert_eq!(meta.recent_routes.len(), 1, "换页不清滚动摘要");

        // token 阈值触发：新段只跑了 5 轮但上一轮输入 6.5 万，也换页
        meta.session_turns = 5;
        meta.last_input_tokens = 65_000;
        assert!(should_roll_session(&meta), "输入 token 超阈值应提前换页");
    }

    #[test]
    fn summary_block_formatting_and_ring_cap_redact_and_strip_images() {
        let mut meta = HubSessionMeta::default();
        for i in 0..(RECENT_ROUTE_NOTES_CAP + 5) {
            let note = build_route_note(
                &format!("第 {i} 次修改\nhttps://local.test/cb?token=abcdef1234567890abcdef1234567890 {}", "x".repeat(60)),
                "continue_active",
                Some(&format!("task-{i}")),
                &format!("会话{i}"),
                "JQuanStrategy",
            );
            assert!(apply_route_note(&mut meta, note));
        }
        assert_eq!(meta.recent_routes.len(), RECENT_ROUTE_NOTES_CAP, "环形缓冲封顶 20 条");
        assert!(meta.recent_routes[0].input.contains("第 5 次修改"), "最旧的 5 条已淘汰");
        for n in &meta.recent_routes {
            assert!(n.input.chars().count() <= 40);
            assert!(!n.input.contains("abcdef1234567890"), "摘要必须脱敏不存 token 值");
            assert!(!n.input.contains('\n'), "摘要压成单行");
        }
        let block = format_recent_routes_block(&meta.recent_routes);
        assert!(block.contains("跨会话记忆接力"));
        assert!(block.contains("taskId=task-19"), "摘要带真实 taskId 便于换页后接回原会话");
        assert!(block.contains("请判断下方本轮需求"));

        // 带图片提示的用户话在摘要里剥离图片路径尾巴
        let img_text = format!("分析这张图{}{}", crate::remote_hub::ROUTE_IMAGE_HINT_PREFIX, "/Users/x/secret.png]");
        let img_note = build_route_note(&img_text, "create_new", None, "", "Downloads");
        assert_eq!(img_note.input, "分析这张图");
        assert!(img_note.task_id.is_none());
        assert!(build_route_note("", "create_new", None, "", "").input.is_empty());
        let mut empty_meta = HubSessionMeta::default();
        assert!(!apply_route_note(&mut empty_meta, build_route_note("", "create_new", None, "", "")), "空用户输入不记摘要");
        assert_eq!(format_recent_routes_block(&empty_meta.recent_routes), "");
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
    fn legacy_hub_meta_json_ignores_removed_fields_and_defaults_new_counters() {
        // 旧版状态文件里的 enabled/modelId/lastReplyAt 等字段直接忽略；新增 sessionTurns/lastInputTokens/recentRoutes 读默认值
        let m: HubSessionMeta = serde_json::from_str(
            r#"{"sessionId":"s1","cwd":"/tmp","modelId":"old","lastReplyAt":123,"enabled":false,"turnCount":7}"#,
        )
        .unwrap();
        assert_eq!(m.session_id, "s1");
        assert_eq!(m.cwd, "/tmp");
        assert_eq!(m.turn_count, 7);
        assert_eq!(m.session_turns, 0);
        assert_eq!(m.last_input_tokens, 0);
        assert!(m.recent_routes.is_empty());
    }

    #[test]
    fn claude_json_output_keeps_structured_output_error_flag_and_usage_total() {
        let raw = r#"{"type":"result","is_error":false,"result":"文本","session_id":"sid-1","structured_output":{"action":"create_new","confidence":0.9},"usage":{"input_tokens":3500,"cache_read_input_tokens":2000,"cache_creation_input_tokens":100}}"#;
        let (ok, text, sid, structured, input_tokens) = parse_claude_json_output(raw, true, "", "fallback").unwrap();
        assert!(ok);
        assert_eq!(text, "文本");
        assert_eq!(sid, "sid-1");
        assert_eq!(structured.unwrap()["action"], "create_new");
        assert_eq!(input_tokens, Some(5600));

        let no_usage = r#"{"type":"result","is_error":false,"result":"文本","session_id":"sid-3"}"#;
        let (_, _, _, _, it_none) = parse_claude_json_output(no_usage, true, "", "fallback").unwrap();
        assert_eq!(it_none, None);

        let bad = r#"{"type":"result","is_error":true,"result":"No conversation found with session ID x","session_id":"sid-2"}"#;
        let (ok2, text2, _, structured2, _) = parse_claude_json_output(bad, true, "", "fallback").unwrap();
        assert!(!ok2);
        assert!(is_session_missing_error(&text2));
        assert!(structured2.is_none());
    }
}
