//! 飞书 WebSocket 远程入口 Adapter（纯文本收发 → 统一入口 `remote_hub`）。
//! 边界：
//! - Adapter 只负责长连接收发、白名单、幂等与首次本人绑定；入站消息统一交 `crate::remote_hub::handle_feishu_inbound`；
//! - 凭证只落 `~/.nezha/channels/feishu/config.json`（0600），不进 `AppSettings`/telemetry/日志；长连接只在飞流 App 运行期间响应（B5）；
//! - `parking_lot::MutexGuard` 绝不跨 `.await` 持有；WS 读循环内后台处理用 `tokio::spawn` 离开读循环，ACK 立即发出；
//! - supervisor 启动统一用 `tauri::async_runtime::spawn`（`spawn_supervisor`），支持从 Tauri `setup` 同步主线程无 Tokio 上下文调用。

pub(crate) mod config;
pub(crate) mod media;
pub(crate) mod model;
pub(crate) mod pb;
pub(crate) mod ws;

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use parking_lot::Mutex;
use serde::Deserialize;
use tauri::AppHandle;

use crate::autonomy::store::ensure_private_dir;

use config::DedupSet;
use model::{
    check_sender_allowed, clean_id_list, clean_text, is_offline_backlog_message, FeishuConfig, FeishuStatusView,
};

struct RuntimeState {
    status: FeishuStatusView,
    config_cache: FeishuConfig,
    dedup: DedupSet,
    shutdown_tx: Option<tokio::sync::watch::Sender<bool>>,
}

impl Default for RuntimeState {
    fn default() -> Self {
        Self {
            status: FeishuStatusView::default(),
            config_cache: FeishuConfig::default(),
            dedup: DedupSet::new(2000),
            shutdown_tx: None,
        }
    }
}

static RT: OnceLock<Mutex<RuntimeState>> = OnceLock::new();
static TOKEN_CACHE: OnceLock<Mutex<Option<(String, i64)>>> = OnceLock::new();

fn rt() -> &'static Mutex<RuntimeState> {
    RT.get_or_init(|| Mutex::new(RuntimeState::default()))
}

fn now_ms() -> i64 {
    chrono::Local::now().timestamp_millis()
}

// ── token 内存缓存（绝不落盘） ────────────────────────────────────────────────

pub(crate) async fn get_cached_token(cfg: &FeishuConfig, force_refresh: bool) -> Result<String, String> {
    let cache = TOKEN_CACHE.get_or_init(|| Mutex::new(None));
    if !force_refresh {
        let cur = cache.lock().clone();
        if let Some((tok, expires_at)) = cur {
            if now_ms() < expires_at {
                return Ok(tok);
            }
        }
    }
    let fresh = ws::fetch_tenant_token(cfg).await?;
    let expires_at = now_ms() + (fresh.expire_sec.saturating_sub(300).max(30) as i64) * 1000;
    *cache.lock() = Some((fresh.token.clone(), expires_at));
    Ok(fresh.token)
}

// ── 后台处理入站消息 ──────────────────────────────────────────────────────────

/// 首次本人绑定（TOFU）：仅当白名单为空、处于 10 分钟绑定窗口内且为 p2p 单聊时，
/// 原子消费窗口一次并把该发送者 open_id 落盘进 allowedUserOpenIds（0600）后更新内存缓存。
async fn try_claim_feishu_owner_for_first_message(m: &model::InboundMessage) {
    if !crate::remote_hub::consume_owner_bind_window("feishu") {
        return;
    }
    let open_id = m.sender_open_id.trim().to_string();
    if open_id.is_empty() {
        return;
    }
    let saved = tokio::task::spawn_blocking(move || -> Result<FeishuConfig, String> {
        let dir = config::feishu_dir_prod()?;
        let mut cfg = config::load_config_in(&dir);
        if !cfg.allowed_user_open_ids.iter().any(|u| u == &open_id) {
            cfg.allowed_user_open_ids.push(open_id);
        }
        config::save_config_in(&dir, &cfg)?;
        Ok(cfg)
    })
    .await;
    if let Ok(Ok(new_cfg)) = saved {
        {
            let mut g = rt().lock();
            g.config_cache = new_cfg.clone();
        }
        let _ = ws::send_text_message(
            &new_cfg,
            &m.chat_id,
            "✅ 已自动将你的飞书账号锁定为本机器人的唯一授权用户（白名单仅你 1 人），现在直接发需求或图片即可。",
        )
        .await;
    }
}

async fn process_inbound_message(app: AppHandle, m: model::InboundMessage) {
    let mut cfg = rt().lock().config_cache.clone();
    if cfg.allowed_user_open_ids.is_empty() && m.chat_type == "p2p" {
        try_claim_feishu_owner_for_first_message(&m).await;
        cfg = rt().lock().config_cache.clone();
    }

    if check_sender_allowed(&cfg, &m.sender_open_id, &m.chat_type, &m.chat_id).is_err() {
        let body = if m.chat_type == "p2p" {
            format!(
                "飞书入口已连接，但你的账号不在白名单内（默认 fail-closed）。\n\n你的 open_id 是：\n{}\n\n请在飞流桌面端 → 设置 → 飞书远程入口 →「用户白名单」中加入此 open_id 后重发消息。",
                m.sender_open_id
            )
        } else {
            "你的账号不在本机器人的飞书白名单内，本次消息已忽略。请联系管理员在飞流桌面端设置中添加。".to_string()
        };
        let _ = ws::send_text_message(&cfg, &m.chat_id, &body).await;
        return;
    }

    // 连接建立时刻用于离线积压判定
    let connected_at_ms = rt().lock().status.connected_at.unwrap_or(0);
    if is_offline_backlog_message(m.create_time_ms, connected_at_ms) {
        {
            let mut g = rt().lock();
            g.status.skipped_offline_count = g.status.skipped_offline_count.saturating_add(1);
        }
        let _ = ws::send_text_message(
            &cfg,
            &m.chat_id,
            "这条消息产生于飞流断连/离线窗口内（距本次上线超过 60 秒）。按安全边界不会离线补执行；如需处理请重新发送一次。",
        )
        .await;
        return;
    }

    // 幂等去重（原子插入 + 落盘放 spawn_blocking，不持锁跨 await）
    let dedup_snapshot = {
        let mut g = rt().lock();
        if !g.dedup.insert_if_new(&m.message_id) {
            g.status.deduped_count = g.status.deduped_count.saturating_add(1);
            return;
        }
        g.status.last_inbound_at = Some(now_ms());
        g.status.received_count = g.status.received_count.saturating_add(1);
        let ids = g.dedup.snapshot_ids();
        ids.into_iter().rev().take(1000).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>()
    };
    let _ = tokio::task::spawn_blocking(move || {
        if let Ok(dir) = config::feishu_dir_prod() {
            let _ = config::save_dedup_ids_in(&dir, &dedup_snapshot);
        }
    })
    .await;

    crate::remote_hub::handle_feishu_inbound(&app, &m, &cfg).await;
}

// ── 连接 supervisor（endpoint 拉取 → WS → 断线退避重连；`watch` 立即关停） ────

fn stop_connection_inner() {
    let tx = rt().lock().shutdown_tx.take();
    if let Some(tx) = tx {
        let _ = tx.send(true);
    }
}

/// 统一经 Tauri 全局 async runtime 启动后台任务：不依赖调用线程已处于 Tokio 上下文，
/// 因此从 Tauri `setup` 同步主线程（`feishu::init` 自动连接）调用也不会 panic（`there is no reactor running`）。
pub(crate) fn spawn_supervisor<F, T>(fut: F) -> tauri::async_runtime::JoinHandle<T>
where
    F: std::future::Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    tauri::async_runtime::spawn(fut)
}

fn start_connection_inner(app: AppHandle, cfg: FeishuConfig) {
    stop_connection_inner();
    let (tx, mut rx) = tokio::sync::watch::channel(false);
    rt().lock().shutdown_tx = Some(tx);
    {
        let mut g = rt().lock();
        g.status.state = "connecting".to_string();
        g.status.detail = "正在请求飞书接入点…".to_string();
        g.status.last_error = None;
        g.status.connected_at = None;
    }

    spawn_supervisor(async move {
        let mut backoff_ms: u64 = 3_000;
        loop {
            if *rx.borrow() {
                break;
            }
            {
                let mut g = rt().lock();
                g.status.state = "connecting".to_string();
                g.status.detail = "正在获取飞书 WS 接入点与鉴权…".to_string();
            }

            let endpoint = match ws::fetch_ws_endpoint(&cfg).await {
                Ok(ep) => ep,
                Err(e) => {
                    {
                        let mut g = rt().lock();
                        g.status.state = "error".to_string();
                        g.status.last_error = Some(clean_text(&e, 200));
                        g.status.detail = format!("接入点请求失败，{backoff_ms}ms 后重试");
                    }
                    if wait_shutdown_or_timeout(&mut rx, backoff_ms).await {
                        break;
                    }
                    backoff_ms = (backoff_ms * 2).min(60_000);
                    continue;
                }
            };

            {
                let mut g = rt().lock();
                g.status.detail = "正在建立 WSS 长连接…".to_string();
            }

            let connect_fut = tokio_tungstenite::connect_async(&endpoint.url);
            let conn_res = tokio::select! {
                chg = rx.changed() => {
                    if chg.is_err() || *rx.borrow() { break; }
                    continue;
                }
                r = tokio::time::timeout(Duration::from_secs(20), connect_fut) => r,
            };
            let stream = match conn_res {
                Ok(Ok((s, _))) => s,
                Ok(Err(e)) => {
                    {
                        let mut g = rt().lock();
                        g.status.state = "error".to_string();
                        g.status.last_error = Some(clean_text(&e.to_string(), 160));
                        g.status.detail = format!("WSS 连接失败，{backoff_ms}ms 后重试");
                    }
                    if wait_shutdown_or_timeout(&mut rx, backoff_ms).await {
                        break;
                    }
                    backoff_ms = (backoff_ms * 2).min(60_000);
                    continue;
                }
                Err(_) => {
                    {
                        let mut g = rt().lock();
                        g.status.state = "error".to_string();
                        g.status.last_error = Some("WSS 握手超时（20s）".to_string());
                    }
                    if wait_shutdown_or_timeout(&mut rx, backoff_ms).await {
                        break;
                    }
                    backoff_ms = (backoff_ms * 2).min(60_000);
                    continue;
                }
            };

            let now = now_ms();
            {
                let mut g = rt().lock();
                g.status.state = "connected".to_string();
                g.status.connected_at = Some(now);
                g.status.last_error = None;
                g.status.detail = "长连接在线（仅 飞流 App 运行期间有效）".to_string();
            }
            backoff_ms = (endpoint.reconnect_interval_sec * 1000).clamp(3_000, 120_000);

            let app_msg = app.clone();
            let cb = ws::WsLoopCallbacks {
                on_inbound_message: Arc::new(move |wrap| {
                    let app2 = app_msg.clone();
                    tokio::spawn(process_inbound_message(app2, wrap.message));
                }),
            };

            let session_res = ws::run_ws_session(stream, &endpoint, cb, rx.clone(), now).await;
            if *rx.borrow() {
                // 正常手动关停/退出：写离线时刻
                let dir_res = tokio::task::spawn_blocking(|| {
                    if let Ok(dir) = config::feishu_dir_prod() {
                        let mut st = config::load_local_state_in(&dir);
                        st.last_offline_ts = Some(now_ms());
                        let _ = config::save_local_state_in(&dir, &st);
                    }
                })
                .await;
                let _ = dir_res;
                break;
            }

            {
                let mut g = rt().lock();
                if let Some(err_s) = session_res.err() {
                    g.status.last_error = Some(clean_text(&err_s, 160));
                }
                g.status.reconnect_count = g.status.reconnect_count.saturating_add(1);
                g.status.state = "connecting".to_string();
                g.status.detail = "连接断开，准备自动重连（App 完全退出后不再响应）…".to_string();
                g.status.connected_at = None;
            }

            // 抖动 + 退避间隔，期间可被关停立即唤醒
            let jitter_ms = (now_ms() % (endpoint.reconnect_nonce_sec.max(1) as i64 * 1000)) as u64;
            let wait_ms = endpoint.reconnect_interval_sec * 1000;
            if wait_shutdown_or_timeout(&mut rx, (wait_ms + jitter_ms).min(60_000)).await {
                break;
            }
        }

        let mut g = rt().lock();
        g.status.connected_at = None;
        g.status.state = if g.config_cache.enabled { "disconnected".to_string() } else { "disabled".to_string() };
        g.status.detail = "长连接未运行（App 退出后不会响应飞书）".to_string();
    });
}

async fn wait_shutdown_or_timeout(rx: &mut tokio::sync::watch::Receiver<bool>, ms: u64) -> bool {
    if *rx.borrow() {
        return true;
    }
    tokio::select! {
        _ = tokio::time::sleep(Duration::from_millis(ms)) => false,
        _ = rx.changed() => *rx.borrow(),
    }
}

pub(crate) fn init(app: AppHandle) {
    let home = crate::platform::home_dir();
    let cfg = home.as_ref().map(|h| config::load_config_in(&config::feishu_dir_in(h))).unwrap_or_default();
    let dedup_ids = home.as_ref().map(|h| config::load_dedup_ids_in(&config::feishu_dir_in(h))).unwrap_or_default();
    {
        let mut g = rt().lock();
        g.status.state = if cfg.enabled { "disconnected".into() } else { "disabled".into() };
        g.status.detail = if cfg.enabled { "已启用，准备自动连接" } else { "未启用（在设置中开启后连接）" }.to_string();
        g.config_cache = cfg.clone();
        g.dedup = DedupSet::from_ids(dedup_ids, 2000);
    }
    if cfg.enabled && !cfg.app_id.trim().is_empty() && !cfg.app_secret.trim().is_empty() {
        start_connection_inner(app, cfg);
    }
}

pub(crate) fn shutdown() {
    stop_connection_inner();
    if let Ok(dir) = config::feishu_dir_prod() {
        let mut st = config::load_local_state_in(&dir);
        st.last_offline_ts = Some(now_ms());
        let _ = config::save_local_state_in(&dir, &st);
    }
}

// ── Tauri 命令 ────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FeishuSaveInput {
    pub app_id: String,
    pub app_secret: Option<String>,
    pub clear_app_secret: Option<bool>,
    pub domain: Option<String>,
    pub enabled: bool,
    pub allow_all_users_in_dm: bool,
    pub allowed_user_open_ids: Vec<String>,
    pub allowed_chat_ids: Vec<String>,
}

impl Default for FeishuSaveInput {
    fn default() -> Self {
        Self {
            app_id: String::new(),
            app_secret: None,
            clear_app_secret: None,
            domain: None,
            enabled: false,
            allow_all_users_in_dm: false,
            allowed_user_open_ids: Vec::new(),
            allowed_chat_ids: Vec::new(),
        }
    }
}

fn current_view() -> model::FeishuConfigView {
    let g = rt().lock();
    g.config_cache.to_view(g.status.clone())
}

#[tauri::command]
pub async fn feishu_save_config(app: AppHandle, input: FeishuSaveInput) -> Result<model::FeishuConfigView, String> {
    if let Some(d) = input.domain.as_deref() {
        if !model::is_valid_domain_input(d) {
            return Err("飞书域名仅支持官方 https://open.feishu.cn 或 https://open.larksuite.com".to_string());
        }
    }
    let app_id_clean = input.app_id.trim().to_string();
    if app_id_clean.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("App ID 不能包含空白或控制字符".to_string());
    }
    if input.enabled && app_id_clean.is_empty() {
        return Err("开启连接前请填写 App ID".to_string());
    }

    let new_cfg = tokio::task::spawn_blocking(move || -> Result<FeishuConfig, String> {
        let dir = config::feishu_dir_prod()?;
        ensure_private_dir(&dir)?;
        let old = config::load_config_in(&dir);
        let secret = if input.clear_app_secret.unwrap_or(false) {
            String::new()
        } else {
            input
                .app_secret
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or(old.app_secret)
        };
        let cfg = FeishuConfig {
            app_id: app_id_clean,
            app_secret: secret,
            domain: model::normalize_feishu_domain(&input.domain.unwrap_or(old.domain)),
            enabled: input.enabled,
            allow_all_users_in_dm: input.allow_all_users_in_dm,
            allowed_user_open_ids: clean_id_list(&input.allowed_user_open_ids),
            allowed_chat_ids: clean_id_list(&input.allowed_chat_ids),
        };
        if cfg.enabled && cfg.app_secret.is_empty() {
            return Err("开启连接前请填写 App Secret（或已保存的密钥仍在，若清空请重填）".to_string());
        }
        config::save_config_in(&dir, &cfg)?;
        Ok(cfg)
    })
    .await
    .map_err(|e| e.to_string())??;

    {
        let mut g = rt().lock();
        g.config_cache = new_cfg.clone();
    }
    // 锁外维护首次本人绑定窗口（不持 rt 锁调用 remote_hub，避免锁顺序交叉）
    if new_cfg.allowed_user_open_ids.is_empty() {
        crate::remote_hub::start_owner_bind_window("feishu");
    } else {
        crate::remote_hub::clear_owner_bind_window("feishu");
    }
    if new_cfg.enabled {
        start_connection_inner(app, new_cfg);
    } else {
        stop_connection_inner();
        let mut g = rt().lock();
        g.status.state = "disabled".to_string();
        g.status.detail = "已关闭飞书远程入口".to_string();
        g.status.connected_at = None;
    }
    Ok(current_view())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supervisor_spawn_works_without_ambient_tokio_context_like_setup() {
        // 普通 #[test] 同步线程默认没有 Tokio reactor 上下文，等价于 Tauri setup 主线程：
        // 裸 tokio::spawn 在这里必 panic（2026-12-25 启动崩溃根因），spawn_supervisor 必须正常工作。
        assert!(tokio::runtime::Handle::try_current().is_err(), "测试前提：当前线程无 ambient Tokio 上下文");
        let h = spawn_supervisor(async { 40_u32 + 2 });
        assert_eq!(tauri::async_runtime::block_on(h).unwrap(), 42);
        // supervisor task 内部再调 tokio::spawn（ws.rs 的 writer 与入站任务）也必须有真实 Tokio runtime
        let h2 = spawn_supervisor(async {
            let inner = tokio::spawn(async { 7_u32 });
            inner.await.unwrap()
        });
        assert_eq!(tauri::async_runtime::block_on(h2).unwrap(), 7);
    }
}

/// 供统一远程入口中枢（remote_hub）发送纯文本回复到指定 chat_id。
pub(crate) async fn send_feishu_text_for_hub(chat_id: &str, text: &str) -> Result<(), String> {
    let cfg = {
        let c = rt().lock().config_cache.clone();
        if c.app_id.trim().is_empty() {
            config::feishu_dir_prod().map(|d| config::load_config_in(&d)).unwrap_or_default()
        } else {
            c
        }
    };
    ws::send_text_message(&cfg, chat_id, text).await
}

/// 供 `flow-tool` CLI / 工具调用：把本地图片或文件上传到飞书并作为原生图片/文件消息发出。
/// `receive_id_type` 仅允许 `"chat_id"` 或 `"open_id"`（发给本人 `open_id` 会自动落到与该机器人的单聊）。
pub(crate) async fn send_feishu_media_for_tool(
    receive_id_type: &str,
    receive_id: &str,
    file_path: &str,
    caption: Option<&str>,
) -> Result<String, String> {
    let mut cfg = config::feishu_dir_prod().map(|d| config::load_config_in(&d)).unwrap_or_default();
    if cfg.app_id.trim().is_empty() {
        cfg = rt().lock().config_cache.clone();
    }
    if cfg.app_id.trim().is_empty() || cfg.app_secret.trim().is_empty() {
        return Err("飞书 App ID / App Secret 未配置（请在 设置 → 远程入口 配置飞书）".into());
    }
    media::send_media_to(&cfg, receive_id_type, receive_id, file_path, caption).await
}

/// 发文本给本人飞书私聊（兼容 App 内运行与 `flow-tool` 独立子进程两种运行环境加载配置）。
pub(crate) async fn send_feishu_self_text(text: &str) -> Result<(), String> {
    let mut cfg = config::feishu_dir_prod().map(|d| config::load_config_in(&d)).unwrap_or_default();
    if cfg.app_id.trim().is_empty() || cfg.app_secret.trim().is_empty() {
        cfg = rt().lock().config_cache.clone();
    }
    if cfg.app_id.trim().is_empty() || cfg.app_secret.trim().is_empty() {
        return Err("飞书 App ID / App Secret 未配置，无法发送兜底提醒".into());
    }
    let oid = default_self_feishu_open_id().ok_or_else(|| "未找到本人飞书 open_id（白名单为空）".to_string())?;
    ws::send_text_to_open_id(&cfg, &oid, text).await
}

/// 本人默认飞书 open_id（白名单锁定用户第一个，用于 `flow-tool` 默认发本人私聊）。
pub(crate) fn default_self_feishu_open_id() -> Option<String> {
    let cfg = config::feishu_dir_prod().map(|d| config::load_config_in(&d)).unwrap_or_default();
    cfg.allowed_user_open_ids.into_iter().find(|s| !s.trim().is_empty())
}

/// 供统一远程入口中枢下载飞书消息图片字节。
pub(crate) async fn download_feishu_image_for_hub(message_id: &str, file_key: &str) -> Result<Vec<u8>, String> {
    let cfg = config::feishu_dir_prod().map(|d| config::load_config_in(&d)).unwrap_or_default();
    ws::download_image_resource_bytes(&cfg, message_id, file_key).await
}

/// 返回内置飞书长连接状态快照（供统一远程状态视图展示，不含凭证）。
/// 非敏感配置标记：是否已填 App ID、用户白名单人数（供远程入口面板判断是否展示首次配置表单）。
pub(crate) fn feishu_hub_config_flags() -> (bool, usize) {
    let g = rt().lock();
    (!g.config_cache.app_id.trim().is_empty(), g.config_cache.allowed_user_open_ids.len())
}

pub(crate) fn feishu_connection_snapshot() -> (bool, String, String, Option<i64>, Option<i64>) {
    let g = rt().lock();
    let enabled = g.config_cache.enabled;
    let state = g.status.state.clone();
    (enabled, state, g.status.detail.clone(), g.status.last_inbound_at, g.status.connected_at)
}
