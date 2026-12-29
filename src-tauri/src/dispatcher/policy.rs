//! Dispatcher 置信门控与真实状态映射（纯函数；门控规则只在这一处实现，显式/Sticky/LLM 共用同一内核）。

use std::collections::HashSet;

use serde_json::Value;

use super::index::{sanitize_snippet, ScoredCard, SessionCard};
use super::router::LlmRouteOut;
use super::types::{
    RouteCandidate, RouteDecision, ACT_CLARIFY, ACT_COMMIT, ACT_CONTINUE, ACT_FORK, ACT_NEW, ACT_RESUME,
    ACT_STEER_COLLAB,
};

pub(crate) const AUTO_CONFIDENCE: f64 = 0.85;

pub(crate) struct GateParams<'a> {
    /// 仅 fork 动作需要确认语义（由 gate_llm ACT_FORK 分支临时置 true）
    pub fork_requested: bool,
    pub context_project_id: Option<String>,
    pub candidates: &'a [ScoredCard],
    pub all_cards: &'a [SessionCard],
    pub known_project_ids: &'a HashSet<String>,
    pub trusted_project_ids: &'a HashSet<String>,
    /// 新建默认兜底项目（由 `dispatcher_decide` 预计算：已信任优先、`last_opened_at` 降序、`id` 字典序）
    pub default_project_id: Option<String>,
}

/// 根据真实 `status` 与 `processAlive` 决定可执行动作（不信任 LLM 动作名与状态不符的判断）。
/// 返回 `None` 表示不可自动触发：`interrupted` 但 `process_alive=true`（需重连防双进程）或 `cancelled`。
pub(crate) fn action_for_status(status: &str, process_alive: bool) -> Option<&'static str> {
    match status {
        "idle" | "awaiting_review" | "running" | "pending" | "input_required" => Some(ACT_CONTINUE),
        "interrupted" if process_alive => None,
        "interrupted" => Some(ACT_RESUME),
        "done" | "failed" => Some(ACT_RESUME),
        _ => None,
    }
}

/// 只读解析 `~/.claude.json` 内容提取已通过信任确认的目录路径集合（只取布尔字段）。
pub(crate) fn trusted_paths_from_claude_json(raw: &str) -> HashSet<String> {
    let Ok(root) = serde_json::from_str::<Value>(raw) else {
        return HashSet::new();
    };
    let mut out = HashSet::new();
    if let Some(projects) = root.get("projects").and_then(Value::as_object) {
        for (path, entry) in projects {
            if entry.get("hasTrustDialogAccepted").and_then(Value::as_bool) == Some(true) {
                out.insert(path.clone());
            }
        }
    }
    out
}

fn top_session_candidates(candidates: &[ScoredCard], limit: usize) -> Vec<RouteCandidate> {
    candidates
        .iter()
        .take(limit)
        .map(|sc| RouteCandidate {
            task_id: Some(sc.card.task_id.clone()),
            project_id: Some(sc.card.project_id.clone()),
            score: sc.score,
            reason: Some(sc.reason.clone()),
        })
        .collect()
}

fn project_candidates(known_project_ids: &HashSet<String>, limit: usize) -> Vec<RouteCandidate> {
    let mut ids: Vec<String> = known_project_ids.iter().cloned().collect();
    ids.sort();
    ids.into_iter()
        .take(limit)
        .map(|pid| RouteCandidate {
            task_id: None,
            project_id: Some(pid),
            score: 1.0,
            reason: Some("可选项目".to_string()),
        })
        .collect()
}

fn base_decision(
    request_id: &str,
    action: &str,
    confidence: f64,
    reason: &str,
    candidates: Vec<RouteCandidate>,
    _p: &GateParams<'_>,
) -> RouteDecision {
    RouteDecision {
        request_id: request_id.to_string(),
        action: action.to_string(),
        task_id: None,
        project_id: None,
        confidence: (confidence * 1000.0).round() / 1000.0,
        reason: sanitize_snippet(reason, 200),
        candidates,
        task_name: None,
        model_tier: None,
        model_id: None,
        difficulty: None,
        risk: None,
        auto_execute: false,
        block_reason: None,
        clean_prompt: None,
        workflow: None,
        explicit_model: None,
        collab_run_id: None,
    }
}

fn gate_target(
    request_id: &str,
    target_task_id: Option<&str>,
    confidence: f64,
    reason: &str,
    p: &GateParams<'_>,
) -> RouteDecision {
    let cands = top_session_candidates(p.candidates, 5);

    if p.fork_requested {
        if let Some(target) = target_task_id.and_then(|tid| p.all_cards.iter().find(|c| c.task_id == tid)) {
            let mut d = base_decision(request_id, ACT_FORK, 1.0, reason, cands, p);
            d.task_id = Some(target.task_id.clone());
            d.project_id = Some(target.project_id.clone());
            d.auto_execute = false;
            d.block_reason = Some("fork_confirm".to_string());
            return d;
        }
        let mut d = base_decision(request_id, ACT_CLARIFY, 1.0, "请选择要分叉的会话", cands, p);
        d.block_reason = Some("target_missing".to_string());
        return d;
    }

    let Some(target) = target_task_id.and_then(|tid| p.all_cards.iter().find(|c| c.task_id == tid)) else {
        let mut d = base_decision(request_id, ACT_CLARIFY, confidence, "目标会话不存在或已删除，请选择其他会话或新建", cands, p);
        d.block_reason = Some("target_missing".to_string());
        return d;
    };

    // 目标当前真实状态优先于 LLM 给的动作名（避免对 done 会话误判 continue 或对活会话误 resume）
    let Some(real_act) = action_for_status(&target.status, target.process_alive) else {
        let reason_txt = if target.process_alive {
            "目标进程仍在运行但连接已断开，请先在界面「重连」后再发送"
        } else {
            "目标会话已取消，请选择其他会话或新建"
        };
        let mut d = base_decision(request_id, ACT_CLARIFY, confidence, reason_txt, cands, p);
        d.block_reason = Some(if target.process_alive { "process_alive" } else { "target_cancelled" }.to_string());
        return d;
    };

    let mut d = base_decision(request_id, real_act, confidence, reason, cands, p);
    d.task_id = Some(target.task_id.clone());
    d.project_id = Some(target.project_id.clone());

    let block = if target.status == "input_required" {
        Some("target_input_required")
    } else if !p.trusted_project_ids.contains(&target.project_id) {
        Some("untrusted_dir")
    } else if confidence < AUTO_CONFIDENCE {
        Some("low_confidence")
    } else {
        None
    };
    match block {
        None => {
            d.auto_execute = true;
        }
        Some(b) => {
            d.auto_execute = false;
            d.block_reason = Some(b.to_string());
            if b == "target_input_required" {
                d.reason = format!("{}（目标正在等待权限/提问确认，跳转后请先处理）", d.reason);
            }
        }
    }
    d
}

/// 新建项目解析（确定性顺序）：
/// 1. 驻留总控明确给出的已知项目（仅在已通过 Claude 信任确认时采纳）；
/// 2. 入口上下文 `context_project_id`（仅在已信任时采纳，避免卡信任弹窗）；
/// 3. `default_project_id`（预计算的已信任最近活跃项目；若全员未信任则用它触发 `untrusted_dir` 明示）。
fn resolve_new_project_id(p: &GateParams<'_>, llm_project_id: Option<&str>) -> Option<String> {
    let non_explicit_candidates = [
        llm_project_id.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
        p.context_project_id.clone(),
        p.default_project_id.clone(),
    ];
    for cand in non_explicit_candidates.into_iter().flatten() {
        if p.known_project_ids.contains(&cand) && p.trusted_project_ids.contains(&cand) {
            return Some(cand);
        }
    }
    // 全部非显式候选均不存在或未信任时，若仍有已知项目则返回默认项（交由下方触发 untrusted_dir 明示原因）
    non_explicit_fallback(p, llm_project_id)
}

fn non_explicit_fallback(p: &GateParams<'_>, llm_project_id: Option<&str>) -> Option<String> {
    llm_project_id
        .map(str::trim)
        .filter(|s| !s.is_empty() && p.known_project_ids.contains(*s))
        .map(str::to_string)
        .or_else(|| p.default_project_id.clone().filter(|pid| p.known_project_ids.contains(pid)))
}

fn gate_new(
    request_id: &str,
    llm_project_id: Option<&str>,
    confidence: f64,
    reason: &str,
    task_name: Option<String>,
    difficulty: Option<u32>,
    risk: Option<String>,
    p: &GateParams<'_>,
) -> RouteDecision {
    let cands = top_session_candidates(p.candidates, 5);
    let Some(pid) = resolve_new_project_id(p, llm_project_id) else {
        let mut d = base_decision(
            request_id,
            ACT_CLARIFY,
            confidence,
            "还没有任何可用项目目录，请先在桌面添加项目后再新建会话",
            project_candidates(p.known_project_ids, 8),
            p,
        );
        d.block_reason = Some("project_unresolved".to_string());
        return d;
    };

    let mut d = base_decision(request_id, ACT_NEW, confidence, reason, cands, p);
    d.project_id = Some(pid.clone());
    d.task_name = task_name.map(|s| sanitize_snippet(&s, 120)).filter(|s| !s.is_empty());
    d.difficulty = difficulty;
    d.risk = risk;

    // 「默认新建」拍板（2026-12-25）：新建不污染任何现有会话，只要项目已解析且已信任就直接自动执行，
    // 不再因 confidence < 0.85 拦截让用户回「新建」。仅保留目录未信任硬门（防卡 Claude 首启信任弹窗）。
    if !p.trusted_project_ids.contains(&pid) {
        d.auto_execute = false;
        d.block_reason = Some("untrusted_dir".to_string());
    } else {
        d.auto_execute = true;
        d.block_reason = None;
    }
    d
}



pub(crate) fn decide_clarify_manual(
    request_id: &str,
    reason: &str,
    block_reason: &str,
    p: &GateParams<'_>,
) -> RouteDecision {
    let mut d = base_decision(
        request_id,
        ACT_CLARIFY,
        0.0,
        reason,
        top_session_candidates(p.candidates, 5),
        p,
    );
    if p.candidates.is_empty() && block_reason == "project_unresolved" {
        d.candidates = project_candidates(p.known_project_ids, 8);
    }
    d.block_reason = Some(block_reason.to_string());
    d
}

/// 默认新建策略收口（纯函数，用户 2026-12-25 拍板「路由不到合适会话就默认新建」）：
/// 无明确目标的低置信 / 路由异常超时 / 目标不存在才转 `create_new` 直接执行；LLM 已选中具体会话仅低置信时降置信续用该会话。新建落点只优先采信 LLM 明确给出且已信任的项目，
/// 不盲信低置信候选会话所属项目，避免「发 logo」类需求被塞到模糊命中的无关项目。
/// 保留 `input_required` / `process_alive` / `fork_confirm` / `untrusted_dir` / `project_unresolved` 等硬门不动。
pub(crate) fn apply_default_new_fallback(
    request_id: &str,
    d: RouteDecision,
    llm_project_hint: Option<&str>,
    p: &GateParams<'_>,
) -> RouteDecision {
    if d.auto_execute {
        return d;
    }
    // 用户本意「没找到合适会话才新建」（2026-12-25 二次拍板修正）：
    // 若 LLM 已经选中了一个具体现有会话（task_id 存在），只因自评置信 < 0.85 被拦，
    // 说明有明确候选上下文，绝不强转新建丢掉上下文——直接降置信交由该选中会话执行。
    // 能走到 low_confidence 分支说明 gate_target 已排除 input_required / untrusted_dir / process_alive 硬门。
    if d.block_reason.as_deref() == Some("low_confidence") && d.task_id.is_some() {
        let mut reuse = d;
        reuse.auto_execute = true;
        reuse.block_reason = None;
        return reuse;
    }
    let should_default_new = matches!(
        d.block_reason.as_deref(),
        Some("low_confidence") | Some("router_error") | Some("target_missing")
    );
    if !should_default_new {
        return d;
    }
    let reason = match d.block_reason.as_deref() {
        Some("router_error") => "路由判断暂时超时或不可用，已默认新建会话直接执行".to_string(),
        _ => format!("未匹配到合适的现有会话，默认新建会话直接执行（{}）", d.reason),
    };
    let preferred_llm_pid = llm_project_hint
        .map(str::trim)
        .filter(|pid| !pid.is_empty() && p.known_project_ids.contains(*pid) && p.trusted_project_ids.contains(*pid));
    let mut out = gate_new(
        request_id,
        preferred_llm_pid,
        d.confidence,
        &reason,
        d.task_name,
        d.difficulty,
        d.risk,
        p,
    );
    // 若恰好所有非显式项目都未信任，out 会是 untrusted_dir（不自动新建），这是预期安全保护。
    if out.auto_execute {
        out.block_reason = None;
    }
    out
}

pub(crate) fn gate_llm(
    request_id: &str,
    llm_res: Result<LlmRouteOut, String>,
    p: &GateParams<'_>,
) -> RouteDecision {
    let Ok(out) = llm_res else {
        let d = decide_clarify_manual(request_id, "路由模型暂时不可用或超时", "router_error", p);
        return apply_default_new_fallback(request_id, d, None, p);
    };
    let llm_task_name = out.task_name.clone();
    let llm_difficulty = out.difficulty;
    let llm_risk = out.risk.clone();
    let mut d = match out.action.as_str() {
        ACT_CLARIFY => {
            let mut d = base_decision(
                request_id,
                ACT_CLARIFY,
                out.confidence,
                &out.reason,
                top_session_candidates(p.candidates, 5),
                p,
            );
            d.block_reason = Some("low_confidence".to_string());
            d
        }
        ACT_CONTINUE | ACT_RESUME => gate_target(
            request_id,
            out.task_id.as_deref(),
            out.confidence,
            &out.reason,
            p,
        ),
        ACT_FORK => {
            // fork 仍需用户确认（fork_confirm 硬门）；非自动执行
            let p2 = GateParams {
                fork_requested: true,
                context_project_id: p.context_project_id.clone(),
                candidates: p.candidates,
                all_cards: p.all_cards,
                known_project_ids: p.known_project_ids,
                trusted_project_ids: p.trusted_project_ids,
                default_project_id: p.default_project_id.clone(),
            };
            gate_target(request_id, out.task_id.as_deref(), out.confidence, &out.reason, &p2)
        }
        ACT_NEW => gate_new(
            request_id,
            out.project_id.as_deref(),
            out.confidence,
            &out.reason,
            out.task_name.clone(),
            out.difficulty,
            out.risk,
            p,
        ),
        ACT_COMMIT => {
            // 提交/合并：不落到具体任务会话，由前端执行既有 worktree_commit_and_merge；项目须已知，缺失时回退当前聚焦/默认项目
            let known_pid = out
                .project_id
                .as_deref()
                .map(str::trim)
                .filter(|pid| !pid.is_empty() && p.known_project_ids.contains(*pid))
                .map(str::to_string);
            let pid = known_pid.or_else(|| p.context_project_id.clone()).or_else(|| p.default_project_id.clone());
            let mut d = base_decision(request_id, ACT_COMMIT, out.confidence, &out.reason, Vec::new(), p);
            d.project_id = pid.clone();
            if pid.is_some() {
                d.auto_execute = true;
                d.block_reason = None;
            } else {
                d.block_reason = Some("project_unresolved".to_string());
            }
            d
        }
        ACT_STEER_COLLAB => {
            // 指挥已有协同：不派给任务会话，由前端把 cleanPrompt 交给对应协同总控（runId 由 dispatcher 校验后填入）
            let mut d = base_decision(request_id, ACT_STEER_COLLAB, out.confidence, &out.reason, top_session_candidates(p.candidates, 5), p);
            d.auto_execute = true;
            d.block_reason = None;
            d
        }
        _ => decide_clarify_manual(request_id, &out.reason, "low_confidence", p),
    };
    // 透传 LLM 给出的任务名/难度/风险（gate_target 只给 base_decision 未填这些字段），
    // 供默认新建兜底、卡片标题与两档模型难度选档使用，避免兜底新建全部丢 difficulty 落 standard。
    if d.task_name.is_none() {
        d.task_name = llm_task_name;
    }
    if d.difficulty.is_none() {
        d.difficulty = llm_difficulty;
    }
    if d.risk.is_none() {
        d.risk = llm_risk;
    }
    apply_default_new_fallback(request_id, d, out.project_id.as_deref(), p)
}

/// 纯函数：纯寒暄/打招呼短句（你好、在吗、hi 等），不应触发「0 候选直接新建编程会话」快路径。
pub(crate) fn is_casual_greeting(prompt: &str) -> bool {
    let s = prompt.trim().to_lowercase();
    let cleaned: String = s
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '。' | '.' | '!' | '！' | '?' | '？' | ',' | '，' | '~' | '～'))
        .collect();
    matches!(
        cleaned.as_str(),
        "你好" | "您好" | "你好呀" | "在吗" | "在不在" | "在么" | "hi" | "hello" | "hey" | "嗨" | "哈喽" | "早上好" | "早安" | "中午好" | "晚上好" | "晚安"
    )
}

/// 纯函数：极短无实义输入（纯数字、纯标点、低信息语气词），本身不含可执行动作。
/// 不识别「好 / 行 / ok / 继续」等可能承接上下文的词，也不拦截附带本地图片的消息（图片本身即上下文）。
pub(crate) fn is_ambiguous_tiny_input(prompt: &str) -> bool {
    let s = prompt.trim();
    if s.is_empty() || s.contains(crate::remote_hub::ROUTE_IMAGE_HINT_PREFIX) {
        return false;
    }
    let cleaned: String = s
        .chars()
        .filter(|c| {
            !c.is_whitespace()
                && !matches!(c, '。' | '.' | '!' | '！' | '?' | '？' | ',' | '，' | '~' | '～' | '、')
        })
        .collect();
    if cleaned.is_empty() {
        return true;
    }
    if cleaned.chars().all(|c| c.is_ascii_digit()) {
        return true;
    }
    matches!(cleaned.to_lowercase().as_str(), "嗯" | "嗯嗯" | "哦" | "噢" | "啊" | "呀" | "呃" | "欸")
}

/// 空壳任务拦截硬门（2026-12-29 用户拍板）：仅当输入为极短无实义字符**且当前聊天无有效 followup 上下文**时，
/// 本地直接改 `clarify` 而不交驻留总控新建空任务；有 followup 上下文时照常交驻留总控判断「接着上一条做第 1 点」。
/// 不影响 `create_new` 对真实需求的低置信直接执行总规则（本函数不放进 `gate_llm`/`apply_default_new_fallback`）。
pub(crate) fn should_clarify_ambiguous_tiny(prompt: &str, has_followup: bool) -> bool {
    !has_followup && is_ambiguous_tiny_input(prompt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatcher::types::ACT_CONTINUE;

    fn card(task_id: &str, project_id: &str, status: &str, alive: bool) -> SessionCard {
        SessionCard {
            task_id: task_id.into(),
            project_id: project_id.into(),
            title: format!("会话-{task_id}"),
            status: status.into(),
            process_alive: alive,
            last_active_at: 100,
            first_prompt: None,
            recent_user_intents: vec![],
            last_assistant_digest: None,
            keywords: vec![],
            touched_files: vec![],
            turn_count: 0,
            claude_session_id: None,
            claude_session_path: None,
        }
    }

    struct Fixture {
        candidates: Vec<ScoredCard>,
        all_cards: Vec<SessionCard>,
        known: HashSet<String>,
        trusted: HashSet<String>,
    }

    impl Fixture {
        fn params(&self) -> GateParams<'_> {
            GateParams {
                fork_requested: false,
                context_project_id: None,
                candidates: &self.candidates,
                all_cards: &self.all_cards,
                known_project_ids: &self.known,
                trusted_project_ids: &self.trusted,
                default_project_id: Some("p2".to_string()),
            }
        }
    }

    fn fixture(status: &str, alive: bool) -> Fixture {
        let sc = ScoredCard {
            card: card("t1", "p1", status, alive),
            score: 20.0,
            reason: "命中".into(),
        };
        Fixture {
            candidates: vec![sc.clone()],
            all_cards: vec![sc.card.clone(), card("t-input", "p1", "input_required", true), card("t-dead-link", "p1", "interrupted", true)],
            known: ["p1".to_string(), "p2".to_string()].into_iter().collect(),
            trusted: ["p1".to_string(), "p2".to_string()].into_iter().collect(),
        }
    }

    fn llm(action: &str, tid: Option<&str>, pid: Option<&str>, conf: f64) -> Result<LlmRouteOut, String> {
        Ok(LlmRouteOut {
            action: action.into(),
            task_id: tid.map(str::to_string),
            project_id: pid.map(str::to_string),
            confidence: conf,
            reason: "模型给出的理由".into(),
            task_name: None,
            difficulty: None,
            risk: None,
        })
    }

    #[test]
    fn high_confidence_continue_on_idle_autoxecutes_and_done_status_corrected() {
        let f = fixture("idle", true);
        let d = gate_llm("r1", llm(ACT_CONTINUE, Some("t1"), None, 0.92), &f.params());
        assert_eq!(d.action, ACT_CONTINUE);
        assert!(d.auto_execute);
        assert_eq!(d.task_id.as_deref(), Some("t1"));

        // LLM 对 done 任务说 continue_active，状态机纠正为 resume_inactive
        let f_done = fixture("done", false);
        let d2 = gate_llm("r2", llm(ACT_CONTINUE, Some("t1"), None, 0.92), &f_done.params());
        assert_eq!(d2.action, ACT_RESUME, "status machine corrects mismatched action");
        assert!(d2.auto_execute);
    }

    #[test]
    fn medium_confidence_selected_target_reuses_session_instead_of_creating_new() {
        let f = fixture("idle", true);
        let d = gate_llm("r", llm(ACT_CONTINUE, Some("t1"), None, 0.72), &f.params());
        assert_eq!(d.action, ACT_CONTINUE, "LLM 已选中具体会话仅低置信时续用该会话，不强转新建");
        assert!(d.auto_execute, "低置信选中会话直接自动执行，不卡确认");
        assert_eq!(d.task_id.as_deref(), Some("t1"));
        assert_eq!(d.block_reason, None);
        assert!(!d.reason.contains("默认新建"));
    }

    #[test]
    fn input_required_target_never_auto_sends() {
        let f = fixture("idle", true);
        let d = gate_llm("r", llm(ACT_CONTINUE, Some("t-input"), None, 0.99), &f.params());
        assert!(!d.auto_execute);
        assert_eq!(d.block_reason.as_deref(), Some("target_input_required"));
        assert_eq!(d.task_id.as_deref(), Some("t-input"));
    }

    #[test]
    fn interrupted_with_process_alive_becomes_clarify_process_alive() {
        let f = fixture("idle", true);
        let d = gate_llm("r", llm(ACT_RESUME, Some("t-dead-link"), None, 0.99), &f.params());
        assert_eq!(d.action, ACT_CLARIFY);
        assert!(!d.auto_execute);
        assert_eq!(d.block_reason.as_deref(), Some("process_alive"));
    }

    #[test]
    fn create_new_uses_deterministic_project_fallback_and_never_low_confidence_gate() {
        let f = fixture("idle", true);
        // context_project_id 为 None 时回落 default_project_id（fixture 里是 p2）
        let d = gate_llm("r", llm(ACT_NEW, None, None, 0.95), &f.params());
        assert_eq!(d.action, ACT_NEW);
        assert!(d.auto_execute);
        assert_eq!(d.project_id.as_deref(), Some("p2"));

        // 低置信 create_new 也不再被 0.85 拦
        let d3 = gate_llm("r3", llm(ACT_NEW, None, Some("p2"), 0.6), &f.params());
        assert_eq!(d3.action, ACT_NEW);
        assert!(d3.auto_execute, "新建不污染旧会话，低置信直接执行");

        // 连 default_project_id 也没有时才 project_unresolved（前端/远程提示先添加项目）
        let mut no_default = f.params();
        no_default.default_project_id = None;
        no_default.context_project_id = None;
        let d_none = gate_llm("r-none", llm(ACT_NEW, None, None, 0.95), &no_default);
        assert_eq!(d_none.action, ACT_CLARIFY);
        assert!(!d_none.auto_execute);
        assert_eq!(d_none.block_reason.as_deref(), Some("project_unresolved"));
    }

    #[test]
    fn llm_chosen_project_beats_context_hint() {
        let f = fixture("idle", true);
        // 场景：人在 p1 项目里输入「去 p2 项目新建…」，projectIdHint=p1，LLM 选 p2 → 必须落 p2
        let mut p = f.params();
        p.context_project_id = Some("p1".to_string());
        let d = gate_llm("r", llm(ACT_NEW, None, Some("p2"), 0.92), &p);
        assert_eq!(d.action, ACT_NEW);
        assert_eq!(d.project_id.as_deref(), Some("p2"), "LLM chosen project must not be overridden by context hint");
        assert!(d.auto_execute);

        // LLM 没给项目时，回落到入口上下文 hint p1
        let d_fallback = gate_llm("r2", llm(ACT_NEW, None, None, 0.92), &p);
        assert_eq!(d_fallback.project_id.as_deref(), Some("p1"), "context hint used as fallback when LLM gives none");
        assert!(d_fallback.auto_execute);
    }

    #[test]
    fn router_error_defaults_to_new_but_untrusted_dir_still_blocks() {
        let f = fixture("idle", true);
        let d = gate_llm("r", Err("辅助模型调用超时（20 秒）".to_string()), &f.params());
        assert_eq!(d.action, ACT_NEW, "路由超时/异常默认新建不卡住");
        assert!(d.auto_execute);

        // 硬门保留：目录未信任绝不自动新建或写入
        let mut untrusted = fixture("idle", true);
        untrusted.trusted.clear();
        let d2 = gate_llm("r2", llm(ACT_CONTINUE, Some("t1"), None, 0.99), &untrusted.params());
        assert!(!d2.auto_execute);
        assert_eq!(d2.block_reason.as_deref(), Some("untrusted_dir"));
    }

    #[test]
    fn default_new_only_creates_when_no_target_and_never_blindly_trusts_candidate_project() {
        let mut f = fixture("idle", true);
        f.candidates[0].card.project_id = "p1".into(); // 候选会话在 p1，default_project_id 是 p2
        let mut p = f.params();
        p.context_project_id = None;

        // 1) LLM 明确选了 t1 会话（在 p1），置信 0.72 → 续用 t1（保持上下文），不新建
        let d = gate_llm("r", llm(ACT_CONTINUE, Some("t1"), None, 0.72), &p);
        assert_eq!(d.action, ACT_CONTINUE);
        assert_eq!(d.task_id.as_deref(), Some("t1"));
        assert!(d.auto_execute);

        // 2) LLM 返回 clarify（没有目标 task_id）但给了已信任项目 p1 → 新建落 p1
        let d2 = gate_llm("r2", llm(ACT_CLARIFY, None, Some("p1"), 0.5), &p);
        assert_eq!(d2.action, ACT_NEW);
        assert_eq!(d2.project_id.as_deref(), Some("p1"));

        // 3) 无目标且未给项目 → 新建落 default_project_id p2，不盲信候选所属 p1
        let d_no_proj = gate_llm("r-np", llm(ACT_CLARIFY, None, None, 0.4), &p);
        assert_eq!(d_no_proj.action, ACT_NEW);
        assert_eq!(d_no_proj.project_id.as_deref(), Some("p2"), "无目标新建落默认项目而不盲信候选项目");

        // 4) 透传 difficulty / task_name：无目标新建不丢 LLM 的难度评估
        let mut out_with_diff = llm(ACT_CLARIFY, None, None, 0.4);
        if let Ok(ref mut o) = out_with_diff {
            o.task_name = Some("超跌飞书通知".to_string());
            o.difficulty = Some(4);
            o.risk = Some("medium".to_string());
        }
        let d_meta = gate_llm("r-meta", out_with_diff, &p);
        assert_eq!(d_meta.action, ACT_NEW);
        assert_eq!(d_meta.task_name.as_deref(), Some("超跌飞书通知"));
        assert_eq!(d_meta.difficulty, Some(4), "默认新建透传 LLM difficulty");
        assert_eq!(d_meta.risk.as_deref(), Some("medium"));
    }

    #[test]
    fn casual_greeting_detector_matches_only_pure_greetings() {
        for g in ["你好", "你好！", "在吗？", "Hi", "hello", " 早上好～ "] {
            assert!(is_casual_greeting(g), "应识别为寒暄：{g}");
        }
        for non in ["你好，帮我改下脚本", "查一下期权面板", "加一个二级超跌", ""] {
            assert!(!is_casual_greeting(non), "真实需求不误判寒暄：{non}");
        }
    }

    #[test]
    fn ambiguous_tiny_input_matches_only_bare_digits_punctuation_and_fillers() {
        for tiny in ["1", "2", "01", " 12。 ", "12345", "?", "？", "...", "嗯", "嗯嗯", "哦", "呃", "，"] {
            assert!(is_ambiguous_tiny_input(tiny), "应识别为极短无实义输入：{tiny:?}");
        }
        for meaningful in [
            "",
            "好", "好的", "ok", "行", "继续", "提交一下", "在吗",
            "1. 先改左侧日期列表", "选第1个方案", "查一下期权面板", "把 1 号任务跑完",
            "嗯，把前面说的同步做了", "帮我跑一下回测",
        ] {
            assert!(!is_ambiguous_tiny_input(meaningful), "真实需求或承接词不误判：{meaningful:?}");
        }
        // 附带图片路径提示时，即便文字只是 "1" 也按带图消息交给总控，不拦截
        let with_img = format!("1{}", crate::remote_hub::ROUTE_IMAGE_HINT_PREFIX);
        let with_img = format!("{with_img}/tmp/a.png]");
        assert!(!is_ambiguous_tiny_input(&with_img), "带图消息不走纯文本极短拦截");
    }

    #[test]
    fn ambiguous_tiny_clarify_only_without_followup_and_never_changes_default_new() {
        assert!(should_clarify_ambiguous_tiny("1", false), "无上下文单发数字应本地拦截澄清");
        assert!(should_clarify_ambiguous_tiny("嗯", false));
        assert!(!should_clarify_ambiguous_tiny("1", true), "有 followup 上下文时交驻留总控理解选项");

        // 总规则不变：有真实需求文本时 create_new 低置信仍直接执行；极短输入不经 gate_llm 默认新建
        let f = fixture("idle", true);
        let d_new = gate_llm("r-new", llm(ACT_NEW, None, Some("p1"), 0.42), &f.params());
        assert_eq!(d_new.action, crate::dispatcher::types::ACT_NEW);
        assert!(d_new.auto_execute, "真实需求 create_new 低置信直接执行总规则不得被改动");

        // 本地 clarify 硬门本身恒不自动执行、不转新建
        let params = GateParams { context_project_id: None, ..f.params() };
        let d_clarify = decide_clarify_manual("r-tiny", "请补充完整需求", "ambiguous_tiny_input", &params);
        assert_eq!(d_clarify.action, crate::dispatcher::types::ACT_CLARIFY);
        assert!(!d_clarify.auto_execute);
        assert_eq!(d_clarify.block_reason.as_deref(), Some("ambiguous_tiny_input"));
    }

    #[test]
    fn hard_gates_input_required_process_alive_and_fork_confirm_never_default_new() {
        // 低置信 + input_required：硬门 target_input_required 优先于 low_confidence，绝不自动发也不转新建绕过
        let f = fixture("idle", true);
        let d_in = gate_llm("r-in", llm(ACT_CONTINUE, Some("t-input"), None, 0.4), &f.params());
        assert_eq!(d_in.block_reason.as_deref(), Some("target_input_required"));
        assert!(!d_in.auto_execute);

        // 断连但进程仍存活：process_alive 硬门不转新建
        let d_dead = gate_llm("r-dead", llm(ACT_CONTINUE, Some("t-dead-link"), None, 0.4), &f.params());
        assert_eq!(d_dead.block_reason.as_deref(), Some("process_alive"));
        assert!(!d_dead.auto_execute);

        // 分叉确认：fork_confirm 保留确认不转普通新建
        let fx = f.all_cards.iter().find(|c| c.task_id == "t1").unwrap();
        let p_fx = GateParams {
            fork_requested: true,
            context_project_id: None,
            candidates: &f.candidates,
            all_cards: &f.all_cards,
            known_project_ids: &f.known,
            trusted_project_ids: &f.trusted,
            default_project_id: Some("p2".to_string()),
        };
        let d_fx = gate_target("r-fx", Some(&fx.task_id), 1.0, "fork", &p_fx);
        let after = apply_default_new_fallback("r-fx", d_fx, None, &p_fx);
        assert_eq!(after.block_reason.as_deref(), Some("fork_confirm"));
        assert!(!after.auto_execute);
    }

    #[test]
    fn trusted_paths_parser_only_checks_has_trust_accepted_bool() {
        let raw = r#"{"projects":{"/a/b":{"hasTrustDialogAccepted":true,"history":["x"]},"/c/d":{"hasTrustDialogAccepted":false},"/e/f":{}}}"#;
        let set = trusted_paths_from_claude_json(raw);
        assert_eq!(set.len(), 1);
        assert!(set.contains("/a/b"));
        assert!(trusted_paths_from_claude_json("bad").is_empty());
    }
}

#[cfg(test)]
mod resident_commit_tests {
    use super::*;
    use crate::dispatcher::types::ACT_COMMIT;

    #[test]
    fn commit_merge_action_selects_known_or_context_project_and_autoxecutes() {
        let known: HashSet<String> = ["p1".to_string(), "p2".to_string()].into_iter().collect();
        let trusted = known.clone();
        let ctx: Option<String> = Some("p2".to_string());
        let p = GateParams {
            fork_requested: false,
            context_project_id: ctx.clone(),
            candidates: &[],
            all_cards: &[],
            known_project_ids: &known,
            trusted_project_ids: &trusted,
            default_project_id: Some("p1".to_string()),
        };
        let out = |pid: Option<&str>| LlmRouteOut {
            action: ACT_COMMIT.into(),
            task_id: None,
            project_id: pid.map(str::to_string),
            confidence: 0.9,
            reason: "用户要求提交合并".into(),
            task_name: Some("x".into()),
            difficulty: Some(1),
            risk: None,
        };
        let d = gate_llm("r-commit-known", Ok(out(Some("p1"))), &p);
        assert_eq!(d.action, ACT_COMMIT);
        assert_eq!(d.project_id.as_deref(), Some("p1"));
        assert!(d.auto_execute);

        // 模型没给项目/给了未知项目：回退当前聚焦项目
        let d2 = gate_llm("r-commit-ctx", Ok(out(Some("unknown"))), &p);
        assert_eq!(d2.action, ACT_COMMIT);
        assert_eq!(d2.project_id.as_deref(), Some("p2"));
        assert!(d2.auto_execute);
        assert_eq!(d2.task_id, None);
    }
}
