//! 统一入口「驻留主会话」= 固定 DeepSeek 的只读总控路由大脑（2026-12-27 用户纠正口径：
//! 主会话作用与以前的总控一样，负责判断「找已有会话 / 唤醒休眠 / 新建任务 / 分叉 / 协同 / 澄清 / 提交合并」，
//! 不直接改代码或执行任务；真正干活全部交给飞流 dispatcher 派发到任务会话 / 多模型协同）：
//! - 同一 `session_id` + 固定 `cwd` 持久化连续记忆；每轮 `claude -p --model <DeepSeek> --output-format json
//!   --permission-mode plan --tools "" --json-schema <决策 schema> --resume/--session-id <uuid>`，绝不给文件/命令工具；
//! - 全局 FIFO 锁串行路由轮次（桌面/微信/飞书共用同一驻留会话，绝不并发写同一 session JSONL）；
//! - 会话 JSONL 丢失时自动换新固定 sessionId 重试一次；状态文件 `~/.nezha/unified-hub-session.json`（0600）。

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
const HUB_SYSTEM_ROLE: &str = "你是飞流（FlowRouter）统一入口的驻留总控主会话，固定使用 DeepSeek，与用户保持同一个连续会话，拥有完整历史记忆。你的唯一职责是路由调度判断：理解用户本轮需求并结合会话历史，从给定项目列表与候选会话列表中决定交给哪个已有任务会话继续、唤醒哪个休眠会话、在哪个项目新建任务、是否分叉、是否需要澄清，或是否执行提交合并(commit_merge)。绝不自己改代码、不执行任务、不调用工具；实际工作全部由飞流派发给任务会话或多模型协同完成。taskId/projectId 只能来自给定列表，禁止编造；遵守项目 CLAUDE.md 与用户历史拍板；只输出符合 schema 的 JSON 决策。";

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

#[derive(Debug, Clone)]
pub(crate) struct HubRouteTurn {
    pub ok: bool,
    pub text: String,
    pub structured: Option<Value>,
}

#[derive(Debug)]
struct ClaudeRunOutcome {
    ok: bool,
    text: String,
    session_id: String,
    structured: Option<Value>,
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

/// 驻留路由会话每轮参数（纯函数，单测锁定：只读无工具 + 结构化输出 + 持久会话 + 固定会话 id 最后）。
pub(crate) fn build_hub_route_args(
    prompt: &str,
    schema: &Value,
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
        "plan".to_string(),
        "--tools".to_string(),
        String::new(),
        "--json-schema".to_string(),
        schema.to_string(),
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

pub(crate) fn resident_hub_model_base() -> Option<String> {
    let f = crate::model_provider::load_models_internal();
    resolve_hub_deepseek_profile(&f).map(|p| p.id)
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

/// 解析 claude `--output-format json` 输出（纯函数，单测覆盖 structured_output 优先与错误判定）。
fn parse_claude_json_output(
    stdout_txt: &str,
    exit_success: bool,
    stderr_txt: &str,
    fallback_sid: &str,
) -> Option<(bool, String, String, Option<Value>)> {
    let v = serde_json::from_str::<Value>(stdout_txt).ok()?;
    let reply = v.get("result").and_then(Value::as_str).unwrap_or("").trim().to_string();
    let sid = v
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| fallback_sid.to_string());
    let structured = v.get("structured_output").cloned().filter(|x| !x.is_null());
    let is_err = v.get("is_error").and_then(Value::as_bool).unwrap_or(false) || !exit_success;
    let reply_final = if reply.is_empty() {
        if stderr_txt.is_empty() { format!("（本轮未返回文本结果，退出码）") } else { truncate_chars(stderr_txt, 1200).0 }
    } else {
        reply
    };
    Some((!is_err, reply_final, sid, structured))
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

    if let Some((ok, text, session_id, structured)) =
        parse_claude_json_output(&stdout_txt, status.success(), &stderr_txt, &fallback_sid)
    {
        return Ok(ClaudeRunOutcome { ok, text, session_id, structured });
    }

    let combined = if stdout_txt.is_empty() { stderr_txt.clone() } else { stdout_txt.clone() };
    Ok(ClaudeRunOutcome {
        ok: status.success(),
        text: if combined.is_empty() { format!("（进程退出码 {:?}）", status.code()) } else { combined },
        session_id: fallback_sid,
        structured: None,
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

    let mut meta = load_or_init_meta(None, None)?;
    if !Path::new(&meta.cwd).is_dir() {
        // cwd 暂不可用时不漂移目录（--resume 依赖固定 cwd），若从未初始化成功则退回 home
        let home = crate::platform::home_dir()
            .map(|p| p.to_string_lossy().to_string())
            .ok_or_else(|| "没有可用的工作目录".to_string())?;
        meta.cwd = home;
    }
    let model_arg = resolve_hub_model_arg();
    let resume = meta.turn_count > 0;
    let args = build_hub_route_args(prompt, schema, model_arg.as_deref(), &meta.session_id, resume);
    let outcome = run_claude_once(&meta.cwd, args, timeout_secs).await?;

    let (outcome, mut active_sid) = if !outcome.ok && resume && is_session_missing_error(&outcome.text) {
        // resume 找不到原会话文件：换新固定 sessionId 同 cwd 重建一次（保留固定 DeepSeek）
        let new_sid = uuid::Uuid::new_v4().to_string();
        meta.session_id = new_sid.clone();
        meta.turn_count = 0;
        {
            let _g = meta_lock().lock();
            let _ = save_meta_unlocked(&meta);
        }
        let retry_args = build_hub_route_args(prompt, schema, model_arg.as_deref(), &new_sid, false);
        let retry = run_claude_once(&meta.cwd, retry_args, timeout_secs).await?;
        (retry, new_sid)
    } else {
        (outcome, meta.session_id.clone())
    };

    if !outcome.session_id.trim().is_empty() {
        active_sid = outcome.session_id.clone();
    }
    meta.turn_count = meta.turn_count.saturating_add(1);
    meta.last_reply_at = now_ms();
    if !active_sid.trim().is_empty() {
        meta.session_id = active_sid.clone();
    }
    {
        let _g = meta_lock().lock();
        let _ = save_meta_unlocked(&meta);
    }

    Ok(HubRouteTurn {
        ok: outcome.ok,
        text: outcome.text,
        structured: outcome.structured,
    })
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
    fn route_args_are_readonly_structured_persistent_and_deepseek() {
        let schema = json!({"type": "object"});
        let args = build_hub_route_args("用户需求", &schema, Some("deepseek-model[1m]"), "sess-uuid-1", false);
        assert!(args.windows(2).any(|w| w == ["--session-id", "sess-uuid-1"]));
        assert!(args.windows(2).any(|w| w == ["--model", "deepseek-model[1m]"]));
        assert!(args.windows(2).any(|w| w == ["--permission-mode", "plan"]));
        assert!(args.windows(2).any(|w| w == ["--tools", ""]));
        assert!(args.windows(2).any(|w| w[0] == "--json-schema"));
        assert!(args.windows(2).any(|w| w[0] == "--append-system-prompt"));
        assert!(!args.contains(&"--no-session-persistence".to_string()), "驻留总控必须持久化连续记忆");
        assert!(!args.contains(&"bypassPermissions".to_string()), "驻留总控不得带全权限直接执行工具");
        assert_eq!(args.last().map(String::as_str), Some("sess-uuid-1"), "会话 id 放最后供回退解析");

        let r_args = build_hub_route_args("继续", &schema, Some("m"), "sess-uuid-1", true);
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
    fn hub_meta_enabled_defaults_to_true_when_field_absent() {
        let m: HubSessionMeta = serde_json::from_str(r#"{"sessionId":"s1","cwd":"/tmp"}"#).unwrap();
        assert!(m.enabled);
    }

    #[test]
    fn claude_json_output_keeps_structured_output_and_error_flag() {
        let raw = r#"{"type":"result","is_error":false,"result":"文本","session_id":"sid-1","structured_output":{"action":"create_new","confidence":0.9}}"#;
        let (ok, text, sid, structured) = parse_claude_json_output(raw, true, "", "fallback").unwrap();
        assert!(ok);
        assert_eq!(text, "文本");
        assert_eq!(sid, "sid-1");
        assert_eq!(structured.unwrap()["action"], "create_new");

        let bad = r#"{"type":"result","is_error":true,"result":"No conversation found with session ID x","session_id":"sid-2"}"#;
        let (ok2, text2, _, structured2) = parse_claude_json_output(bad, true, "", "fallback").unwrap();
        assert!(!ok2);
        assert!(is_session_missing_error(&text2));
        assert!(structured2.is_none());
    }
}
