//! Dispatcher 后端纯决策入口（绝不执行 PTY、绝不写 tasks.json）。
//! 路由大脑是固定 DeepSeek 的驻留总控主会话（`unified_hub_session::resident_route_turn`），
//! 产出 `RouteDecision` 由前端 `useDispatcher` 复用手动任务编排函数执行。
//! 例外：用户写死的显式硬指令（`/new`、唯一命中的 `#会话关键词`）走本地零模型快路径直接产出决策（仍过同一 `policy` 门控）。

pub(crate) mod audit;
pub(crate) mod explicit;
pub(crate) mod index;
pub(crate) mod policy;
pub(crate) mod router;
pub(crate) mod types;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::time::Instant;

use chrono::Local;
use serde::{Deserialize, Serialize};
use tauri::Manager;

use crate::autonomy::store::validate_id_component;
use crate::model_provider::load_models_internal;
use crate::storage::{load_project_tasks, load_projects, Project, Task};
use crate::TaskManager;

use self::explicit::{parse_hard_directives, strip_control_directives};
use self::index::{
    card_from_task, coarse_candidate_task_ids, is_indexable_task, load_facts_for_task,
    recall_candidates, ScoredCard, SessionCard,
};
use self::policy::{
    decide_clarify_manual, gate_llm, gate_new, gate_target, is_casual_greeting,
    trusted_paths_from_claude_json, GateParams,
};
use self::router::{
    build_resident_route_prompt, extract_route_value, parse_llm_route_json,
    parse_resident_route_extras, resident_route_schema, CollabRunBrief, ResidentRouteExtras,
    PROMPT_MAX_CANDIDATES,
};
use self::types::{
    DispatchFollowupContext, DispatchRequest, RouteDecision, ACT_CLARIFY, ACT_NEW, ACT_STEER_COLLAB,
    VALID_ACTIONS,
};

pub(crate) const FOLLOWUP_CONTEXT_WINDOW_MS: i64 = 15 * 60 * 1000;
const MAX_ROUTER_CARDS: usize = 20;
const COARSE_READ_LIMIT: usize = 30;

struct LoadedDecisionData {
    projects: Vec<Project>,
    all_tasks: Vec<Task>,
    trusted_paths: HashSet<String>,
    models_file: crate::model_provider::ModelsFile,
    collab_runs: Vec<CollabRunBrief>,
}

fn load_decision_data_sync() -> LoadedDecisionData {
    let projects = load_projects().unwrap_or_default();
    let mut all_tasks: Vec<Task> = Vec::new();
    for p in &projects {
        if let Ok(tasks) = load_project_tasks(p.id.clone()) {
            for t in tasks {
                if is_indexable_task(&t) {
                    all_tasks.push(t);
                }
            }
        }
    }
    let trusted_paths = fs::read_to_string(
        crate::platform::home_dir()
            .map(|h| h.join(".claude.json"))
            .unwrap_or_default(),
    )
    .map(|raw| trusted_paths_from_claude_json(&raw))
    .unwrap_or_default();
    let models_file = load_models_internal();
    let collab_runs: Vec<CollabRunBrief> = crate::collab::store::runs_root()
        .map(|dir| crate::collab::store::list_runs_in(&dir, 12))
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.stage != "cancelled")
        .take(8)
        .map(|r| CollabRunBrief {
            run_id: r.run_id,
            project_id: r.project_id,
            objective: r.objective,
            stage: r.stage,
            status_note: r.status_note,
        })
        .collect();
    LoadedDecisionData { projects, all_tasks, trusted_paths, models_file, collab_runs }
}

fn is_project_trusted(project_path: &str, trusted_paths: &HashSet<String>) -> bool {
    if trusted_paths.contains(project_path) {
        return true;
    }
    let p = std::path::Path::new(project_path);
    let Ok(canon) = p.canonicalize() else { return false };
    let canon_s = canon.to_string_lossy().to_string();
    if trusted_paths.contains(&canon_s) {
        return true;
    }
    trusted_paths.iter().any(|tp| {
        std::path::Path::new(tp)
            .canonicalize()
            .map(|c| c == canon)
            .unwrap_or(false)
    })
}

#[tauri::command]
pub async fn dispatcher_decide(
    app: tauri::AppHandle,
    request: DispatchRequest,
) -> Result<RouteDecision, String> {
    let started = Instant::now();
    let now_ms = Local::now().timestamp_millis();
    let request_id = request
        .request_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && validate_id_component(s).is_ok())
        .map(str::to_string)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    let prompt_trim = request.prompt.trim().to_string();
    let project_hint = request.project_id_hint.clone().filter(|s| !s.is_empty());
    let source_channel = request
        .channel
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("desktop")
        .to_string();

    let data = tokio::task::spawn_blocking(load_decision_data_sync)
        .await
        .map_err(|e| format!("load decision data failed: {e}"))?;

    let project_names: Vec<String> = data.projects.iter().map(|p| p.name.clone()).collect();
    let project_id_to_path: HashMap<String, String> =
        data.projects.iter().map(|p| (p.id.clone(), p.path.clone())).collect();
    let known_project_ids: HashSet<String> = data.projects.iter().map(|p| p.id.clone()).collect();
    let projects_id_name: Vec<(String, String)> =
        data.projects.iter().map(|p| (p.id.clone(), p.name.clone())).collect();

    let context_project_id: Option<String> = project_hint
        .as_ref()
        .filter(|pid| known_project_ids.contains(*pid))
        .cloned();

    let valid_profile_ids: Vec<String> = data.models_file.profiles.iter().map(|p| p.id.clone()).collect();

    let trusted_project_ids: HashSet<String> = data
        .projects
        .iter()
        .filter(|p| is_project_trusted(&p.path, &data.trusted_paths))
        .map(|p| p.id.clone())
        .collect();

    // 只读拿当前存活子进程 taskId 集合（只锁 child_handles 一次即释放）
    let alive_ids: HashSet<String> = app
        .state::<TaskManager>()
        .child_handles
        .lock()
        .keys()
        .cloned()
        .collect();

    // 默认新建兜底项目：已信任项目优先 → last_opened_at 降序（最近活跃）→ id 字典序保证确定性
    let default_project_id = {
        let mut pool: Vec<&crate::storage::Project> = data.projects.iter().collect();
        pool.sort_by(|a, b| {
            let ta = trusted_project_ids.contains(&a.id);
            let tb = trusted_project_ids.contains(&b.id);
            tb.cmp(&ta)
                .then_with(|| b.last_opened_at.cmp(&a.last_opened_at))
                .then_with(|| a.id.cmp(&b.id))
        });
        pool.first().map(|p| p.id.clone())
    };
    // 远程（微信/飞书）若配置了固定默认落点项目，优先于「最近活跃 lastOpenedAt」自动猜测
    let default_project_id = if matches!(source_channel.as_str(), "wechat" | "feishu") {
        match crate::remote_hub::configured_default_project_id() {
            Some(custom) if known_project_ids.contains(&custom) && trusted_project_ids.contains(&custom) => Some(custom),
            _ => default_project_id,
        }
    } else {
        default_project_id
    };

    // 空输入不调用驻留主会话
    if prompt_trim.is_empty() {
        let params = GateParams {
            fork_requested: false,
            context_project_id: context_project_id.clone(),
            candidates: &[],
            all_cards: &[],
            known_project_ids: &known_project_ids,
            trusted_project_ids: &trusted_project_ids,
            default_project_id: default_project_id.clone(),
        };
        let mut d = decide_clarify_manual(&request_id, "请先输入你的需求", "empty_prompt", &params);
        d.clean_prompt = None;
        d.workflow = Some("single".to_string());
        audit::emit_decision_telemetry(&d, 0, None, None, started.elapsed().as_millis() as u64, &source_channel);
        return Ok(d);
    }

    let stripped_query = strip_control_directives(&prompt_trim, &project_names);
    let query_text = if stripped_query.is_empty() { prompt_trim.clone() } else { stripped_query };

    // 第一阶段：纯元数据粗筛决定哪些任务值得读 JSONL（限制 ≤30 个文件）
    let project_paths_for_cards = project_id_to_path.clone();
    let (light_cards, detail_cards) = {
        let tasks = data.all_tasks;
        let query_for_coarse = query_text.clone();
        tokio::task::spawn_blocking(move || {
            let coarse_ids = coarse_candidate_task_ids(
                &tasks,
                &query_for_coarse,
                None,
                None,
                &alive_ids,
                COARSE_READ_LIMIT,
            );
            let project_path_of = |pid: &str| {
                project_paths_for_cards.get(pid).map(String::as_str).unwrap_or("")
            };
            let mut light: Vec<SessionCard> = tasks
                .iter()
                .map(|t| card_from_task(t, None, alive_ids.contains(&t.id), project_path_of(&t.project_id)))
                .collect();
            let coarse_set: HashSet<&str> = coarse_ids.iter().map(String::as_str).collect();
            let detail: Vec<SessionCard> = tasks
                .iter()
                .filter(|t| coarse_set.contains(t.id.as_str()))
                .map(|t| {
                    card_from_task(
                        t,
                        load_facts_for_task(t),
                        alive_ids.contains(&t.id),
                        project_path_of(&t.project_id),
                    )
                })
                .collect();
            light.sort_by(|a, b| b.last_active_at.cmp(&a.last_active_at));
            (light, detail)
        })
        .await
        .map_err(|e| format!("build session cards failed: {e}"))?
    };
    let light_cards = light_cards;
    let detail_cards = detail_cards;

    let mut scored: Vec<ScoredCard> = recall_candidates(
        &query_text,
        None,
        &detail_cards,
        None,
        now_ms,
        MAX_ROUTER_CARDS,
    );

    // 本聊天「上一条」关联上下文（由 remote_hub 按 channel+chatKey 隔离传入）
    let followup: Option<DispatchFollowupContext> = request.followup_context.clone().and_then(|mut f| {
        if f.last_prompt.trim().is_empty() || f.elapsed_ms < 0 || f.elapsed_ms > FOLLOWUP_CONTEXT_WINDOW_MS {
            return None;
        }
        if let Some(tid) = f.last_task_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            if !light_cards.iter().any(|c| c.task_id == tid) {
                f.last_task_id = None;
            } else if f.last_task_title.trim().is_empty() {
                if let Some(c) = light_cards.iter().find(|c| c.task_id == tid) {
                    f.last_task_title = c.title.clone();
                }
            }
        }
        Some(f)
    });

    // 上一条目标会话一定放进候选（防短代词召不回）
    if let Some(ftid) = followup.as_ref().and_then(|f| f.last_task_id.as_deref()) {
        if !scored.iter().any(|sc| sc.card.task_id == ftid) {
            if let Some(lc) = light_cards.iter().find(|c| c.task_id == ftid).cloned() {
                scored.insert(
                    0,
                    ScoredCard { card: lc, score: 99.0, reason: "本聊天上一条目标会话".to_string() },
                );
            }
        }
    }

    // 候选 = 关键词召回结果 + 最近 30 个任务会话（让驻留总控能按记忆/显式指令找到旧会话）
    let route_candidates: Vec<ScoredCard> = {
        let mut v = scored;
        let mut recent_sorted = light_cards.clone();
        recent_sorted.sort_by(|a, b| b.last_active_at.cmp(&a.last_active_at));
        let mut seen: HashSet<String> = v.iter().map(|s| s.card.task_id.clone()).collect();
        for c in recent_sorted {
            if v.len() >= PROMPT_MAX_CANDIDATES {
                break;
            }
            if seen.insert(c.task_id.clone()) {
                v.push(ScoredCard { card: c, score: 0.0, reason: "最近会话".to_string() });
            }
        }
        v.truncate(PROMPT_MAX_CANDIDATES);
        v
    };

    let params = GateParams {
        fork_requested: false,
        context_project_id: context_project_id.clone(),
        candidates: &route_candidates,
        all_cards: &light_cards,
        known_project_ids: &known_project_ids,
        trusted_project_ids: &trusted_project_ids,
        default_project_id: default_project_id.clone(),
    };

    // 本地显式硬指令快路径（零模型等待）：`/new` 或唯一命中 `#会话关键词` 时直接本地分流（同一 policy 安全门控）；
    // 普通自然语言继续走驻留 DeepSeek 总控保留会话记忆判断。
    if let Some((mut decision, rule_tag)) = try_local_hard_directive_decision(
        &request_id,
        &prompt_trim,
        &projects_id_name,
        &valid_profile_ids,
        &light_cards,
        &params,
    ) {
        if decision.action == ACT_NEW && decision.model_id.is_none() && decision.model_tier.is_none() {
            let diff_for_telemetry =
                apply_auto_tier_to_new_decision(&mut decision, &prompt_trim, false, &data.models_file.policy);
            crate::telemetry::emit(
                "model.routed",
                None,
                decision.project_id.as_deref(),
                None,
                "dispatcher",
                serde_json::json!({
                    "reason": "explicit_new_auto_tier",
                    "modelId": decision.model_id,
                    "modelTier": decision.model_tier,
                    "difficulty": diff_for_telemetry,
                }),
            );
        }
        audit::emit_decision_telemetry(
            &decision,
            route_candidates.len(),
            Some(rule_tag),
            None,
            started.elapsed().as_millis() as u64,
            &source_channel,
        );
        return Ok(decision);
    }

    let mut resident_extras = ResidentRouteExtras::default();
    let (mut decision, router_model_base, explicit_rule, from_resident): (
        RouteDecision,
        Option<String>,
        Option<&'static str>,
        bool,
    ) = if is_casual_greeting(&prompt_trim) {
        (
            decide_clarify_manual(
                &request_id,
                "你好！我在线～直接说要做什么就行，我会帮你转给对应会话或新建处理。",
                "casual_greeting",
                &params,
            ),
            None,
            Some("casual"),
            false,
        )
    } else {
        let resident_prompt = build_resident_route_prompt(
            &prompt_trim,
            &route_candidates,
            &projects_id_name,
            context_project_id.as_deref(),
            followup.as_ref(),
            &valid_profile_ids,
            &data.collab_runs,
        );
        let schema = resident_route_schema();
        let turn_res = crate::unified_hub_session::resident_route_turn(
            &resident_prompt,
            &schema,
            crate::unified_hub_session::HUB_ROUTE_TIMEOUT_SECS,
        )
        .await;
        let parsed = match turn_res {
            Ok(turn) if turn.ok => {
                if let Some(val) = extract_route_value(turn.structured.as_ref(), &turn.text) {
                    resident_extras = parse_resident_route_extras(&val);
                }
                parse_llm_route_json(turn.structured.as_ref(), &turn.text, &route_candidates, &known_project_ids)
            }
            Ok(turn) => Err(format!(
                "resident router error: {}",
                turn.text.chars().take(120).collect::<String>()
            )),
            Err(e) => Err(e),
        };
        (
            gate_llm(&request_id, parsed, &params),
            crate::unified_hub_session::resident_hub_model_base(),
            Some("resident_hub"),
            true,
        )
    };

    if from_resident {
        if decision.model_tier.is_none() {
            decision.model_tier = resident_extras.model_tier.clone();
        }
        if decision.model_id.is_none() {
            decision.model_id = resident_extras.model_id.clone();
        }
        if let Some(mid) = decision.model_id.clone() {
            if !valid_profile_ids.iter().any(|id| id == &mid) {
                decision.model_id = None;
            }
        }
        decision.explicit_model = Some(resident_extras.explicit_model);
        decision.workflow = Some(resident_extras.workflow.clone().unwrap_or_else(|| "single".to_string()));
        if decision.action == ACT_STEER_COLLAB {
            let valid_id = resident_extras
                .collab_run_id
                .clone()
                .filter(|rid| data.collab_runs.iter().any(|r| &r.run_id == rid));
            if let Some(rid) = valid_id {
                decision.collab_run_id = Some(rid);
            } else {
                // 选中了 steer_collab 但 runId 无效：硬门澄清，不误发新任务
                decision.action = ACT_CLARIFY.to_string();
                decision.auto_execute = false;
                decision.block_reason = Some("collab_missing".to_string());
                decision.project_id = None;
                decision.task_id = None;
                decision.collab_run_id = None;
            }
        } else {
            decision.collab_run_id = None;
        }
    } else {
        decision.workflow = Some("single".to_string());
        decision.explicit_model = None;
        decision.collab_run_id = None;
    }

    let fallback_clean = {
        let s = strip_control_directives(&prompt_trim, &project_names);
        if s.is_empty() { prompt_trim.clone() } else { s }
    };
    let chosen_clean = if from_resident {
        resident_extras
            .clean_prompt
            .clone()
            .filter(|s| !s.trim().is_empty())
            .map(|s| {
                let stripped = strip_control_directives(&s, &project_names);
                if stripped.is_empty() { s.trim().to_string() } else { stripped }
            })
            .unwrap_or(fallback_clean)
    } else {
        fallback_clean
    };
    decision.clean_prompt = Some(chosen_clean);

    // 新建会话且用户/总控未显式指定模型时按难度自动选两档模型
    if decision.action == ACT_NEW && decision.model_id.is_none() && decision.model_tier.is_none() {
        let diff_for_telemetry = apply_auto_tier_to_new_decision(
            &mut decision,
            &prompt_trim,
            from_resident,
            &data.models_file.policy,
        );
        crate::telemetry::emit(
            "model.routed",
            None,
            decision.project_id.as_deref(),
            None,
            "dispatcher",
            serde_json::json!({
                "reason": "difficulty_auto",
                "modelId": decision.model_id,
                "modelTier": decision.model_tier,
                "difficulty": diff_for_telemetry,
            }),
        );
    }
    audit::emit_decision_telemetry(
        &decision,
        route_candidates.len(),
        explicit_rule,
        router_model_base.as_deref(),
        started.elapsed().as_millis() as u64,
        &source_channel,
    );

    Ok(decision)
}

/// 纯函数：显式硬指令本地快路径。只在 `/new` 或 `#关键词` 唯一命中一个会话且带正文时触发；其余返回 `None` 交驻留总控。
pub(crate) fn try_local_hard_directive_decision(
    request_id: &str,
    prompt_trim: &str,
    projects_id_name: &[(String, String)],
    valid_profile_ids: &[String],
    light_cards: &[SessionCard],
    params: &GateParams<'_>,
) -> Option<(RouteDecision, &'static str)> {
    let hard = parse_hard_directives(prompt_trim, &projects_id_name.iter().map(|(_, n)| n.clone()).collect::<Vec<_>>());
    let clean = strip_control_directives(prompt_trim, &projects_id_name.iter().map(|(_, n)| n.clone()).collect::<Vec<_>>());
    let explicit_pid = hard
        .project_name
        .as_deref()
        .and_then(|name| projects_id_name.iter().find(|(_, n)| n == name).map(|(id, _)| id.clone()));

    let (mut d, tag): (RouteDecision, &'static str) = if hard.force_new {
        if clean.trim().is_empty() {
            let mut c = decide_clarify_manual(request_id, "请输入新建会话要做的需求（例如：/new 写一个统计脚本）", "empty_prompt", params);
            c.clean_prompt = None;
            c.workflow = Some("single".to_string());
            return Some((c, "explicit_new"));
        }
        let mut g = gate_new(request_id, explicit_pid.as_deref(), 1.0, "显式 /new 本地直接新建（零模型等待）", None, None, None, params);
        g.clean_prompt = Some(clean.clone());
        (g, "explicit_new")
    } else if let Some(hint) = hard.session_hint.as_deref() {
        if clean.trim().is_empty() {
            return None;
        }
        let needle = hint.to_lowercase();
        let mut matched: Vec<&SessionCard> = light_cards
            .iter()
            .filter(|c| c.title.to_lowercase().contains(&needle))
            .collect();
        matched.sort_by(|a, b| b.last_active_at.cmp(&a.last_active_at));
        matched.dedup_by(|a, b| a.task_id == b.task_id);
        if matched.len() != 1 {
            return None;
        }
        let target = matched[0];
        let fp = GateParams {
            fork_requested: hard.force_fork,
            context_project_id: params.context_project_id.clone(),
            candidates: params.candidates,
            all_cards: params.all_cards,
            known_project_ids: params.known_project_ids,
            trusted_project_ids: params.trusted_project_ids,
            default_project_id: params.default_project_id.clone(),
        };
        let mut g = gate_target(request_id, Some(&target.task_id), 1.0, &format!("#{hint} 唯一命中目标会话，本地直接分流（零模型等待）"), &fp);
        g.clean_prompt = Some(clean.clone());
        (g, "explicit_session")
    } else {
        return None;
    };

    d.workflow = Some("single".to_string());
    d.explicit_model = Some(false);
    if let Some(tier) = hard.model_tier.as_deref() {
        d.model_tier = Some(tier.to_string());
        d.explicit_model = Some(true);
    }
    if let Some(mref) = hard.model_ref.as_deref() {
        if valid_profile_ids.iter().any(|id| id == mref) {
            d.model_id = Some(mref.to_string());
            d.explicit_model = Some(true);
        }
    }
    Some((d, tag))
}

#[allow(clippy::too_many_arguments)]
/// 纯逻辑：为未显式指定模型的 `create_new` 决策按难度选档并回写模型字段。
/// 非 `router_error` 时即使总控漏给 `difficulty`（走了本地启发式难度兜底），也把算出的 `choice.difficulty`
/// 写回 `decision.difficulty`，保证 `routing.decision` 遥测看到的是实际生效难度。
/// 返回用于 `model.routed` 遥测的 `difficulty` 值。
fn apply_auto_tier_to_new_decision(
    decision: &mut RouteDecision,
    prompt_trim: &str,
    from_resident: bool,
    policy: &crate::model_provider::ModelPolicy,
) -> Option<u32> {
    let llm_failed = decision.block_reason.as_deref() == Some("router_error");
    let diff_input: Option<u32> = if llm_failed {
        None
    } else if decision.difficulty.is_some() {
        decision.difficulty
    } else if !from_resident {
        Some(crate::model_provider::heuristic_difficulty(
            decision.clean_prompt.as_deref().unwrap_or(prompt_trim),
        ))
    } else {
        None
    };
    let fallback_prompt = if llm_failed {
        None
    } else {
        decision.clean_prompt.as_deref().or(Some(prompt_trim))
    };
    let choice = crate::model_provider::resolve_difficulty_choice(diff_input, fallback_prompt, policy);
    decision.model_tier = Some(choice.tier.clone());
    decision.model_id = choice.model_id.clone();
    if !llm_failed {
        decision.difficulty = choice.difficulty;
    }
    decision.reason =
        crate::dispatcher::index::sanitize_snippet(&format!("{}；{}", decision.reason, choice.reason), 200);
    choice.difficulty
}

const FEEDBACK_KINDS: [&str; 4] = ["reassign", "new_session", "edit_prompt", "revert_jump"];

#[tauri::command]
pub async fn dispatcher_feedback(request_id: String, correction: String) -> Result<(), String> {
    if !FEEDBACK_KINDS.contains(&correction.as_str()) {
        return Err(format!("invalid feedback correction: {correction}"));
    }
    validate_id_component(&request_id)?;
    tokio::task::spawn_blocking(move || {
        crate::telemetry::emit(
            "routing.feedback",
            None,
            None,
            None,
            "user",
            serde_json::json!({ "requestId": request_id, "correction": correction }),
        );
    })
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct RecordExecutionInput {
    pub request_id: String,
    pub action: String,
    pub result: String,
    #[serde(default)]
    pub target_task_id: Option<String>,
    #[serde(default)]
    pub target_project_id: Option<String>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub queue_position: Option<u32>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub navigated: Option<bool>,
    #[serde(default)]
    pub blocked_reason: Option<String>,
    #[serde(default)]
    pub elapsed_ms: Option<u64>,
    #[serde(default)]
    pub channel: Option<String>,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct RouteAck {
    pub ok: bool,
}

#[tauri::command]
pub async fn dispatcher_record_execution(
    input: RecordExecutionInput,
) -> Result<RouteAck, String> {
    validate_id_component(&input.request_id)?;
    if !VALID_ACTIONS.contains(&input.action.as_str()) {
        return Err(format!("invalid action in record_execution: {}", input.action));
    }
    if input.result.is_empty()
        || input.result.chars().count() > 40
        || !input.result.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Err("invalid result tag in record_execution".to_string());
    }

    tokio::task::spawn_blocking(move || {
        let channel = input
            .channel
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("desktop")
            .to_string();
        let mut exec_map = serde_json::Map::new();
        exec_map.insert("requestId".into(), serde_json::json!(input.request_id));
        exec_map.insert("action".into(), serde_json::json!(input.action));
        exec_map.insert("result".into(), serde_json::json!(input.result));
        exec_map.insert("channel".into(), serde_json::json!(channel));
        if let Some(ref t) = input.target_task_id {
            exec_map.insert("targetTaskId".into(), serde_json::json!(t));
        }
        if let Some(ref p) = input.target_project_id {
            exec_map.insert("targetProjectId".into(), serde_json::json!(p));
        }
        if let Some(d) = input.duration_ms {
            exec_map.insert("durationMs".into(), serde_json::json!(d));
        }
        if let Some(q) = input.queue_position {
            exec_map.insert("queuePosition".into(), serde_json::json!(q));
        }
        if let Some(ref e) = input.error {
            let clean = crate::telemetry::redact::redact_text(e);
            let (short, _) = crate::autonomy::store::truncate_chars(&clean, 300);
            exec_map.insert("error".into(), serde_json::json!(short));
        }
        crate::telemetry::emit(
            "routing.executed",
            input.target_task_id.as_deref(),
            input.target_project_id.as_deref(),
            None,
            "dispatcher",
            serde_json::Value::Object(exec_map),
        );

        if input.navigated.is_some() || input.blocked_reason.is_some() {
            let mut nav_map = serde_json::Map::new();
            nav_map.insert("requestId".into(), serde_json::json!(input.request_id));
            nav_map.insert("action".into(), serde_json::json!(input.action));
            nav_map.insert("channel".into(), serde_json::json!(channel));
            if let Some(ref t) = input.target_task_id {
                nav_map.insert("targetTaskId".into(), serde_json::json!(t));
            }
            if let Some(ref p) = input.target_project_id {
                nav_map.insert("targetProjectId".into(), serde_json::json!(p));
            }
            if let Some(ms) = input.elapsed_ms {
                nav_map.insert("elapsedMs".into(), serde_json::json!(ms));
            }
            if let Some(ref b) = input.blocked_reason {
                nav_map.insert("blockedReason".into(), serde_json::json!(b));
            }
            crate::telemetry::emit(
                "routing.navigated",
                input.target_task_id.as_deref(),
                input.target_project_id.as_deref(),
                None,
                "dispatcher",
                serde_json::Value::Object(nav_map),
            );
        }
    })
    .await
    .map_err(|e| e.to_string())?;

    Ok(RouteAck { ok: true })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_tier_backfills_heuristic_difficulty_and_keeps_router_error_standard() {
        let mut policy = crate::model_provider::ModelPolicy::default();
        policy.tiers.fast = "m-fast".into();
        policy.tiers.standard = "m-std".into();
        policy.tiers.deep = "m-deep".into();
        policy.thresholds.fast_up_to_difficulty = 3;
        policy.thresholds.deep_at_difficulty = 4;

        let mut d = RouteDecision {
            request_id: "r-diff".into(),
            action: crate::dispatcher::types::ACT_NEW.into(),
            task_id: None,
            project_id: Some("p1".into()),
            confidence: 0.55,
            reason: "总控新建但未给难度".into(),
            candidates: vec![],
            task_name: None,
            model_tier: None,
            model_id: None,
            difficulty: None,
            risk: None,
            auto_execute: true,
            block_reason: None,
            clean_prompt: Some("帮我写一个复杂的多模块量化回测与报告生成系统，包含并发调度和完整容错测试".into()),
            workflow: Some("single".into()),
            explicit_model: Some(false),
            collab_run_id: None,
        };
        let reported = apply_auto_tier_to_new_decision(&mut d, "fallback prompt", true, &policy);
        assert!(d.difficulty.is_some(), "启发式难度必须回写到 decision.difficulty");
        assert_eq!(d.difficulty, reported, "遥测与 decision 难度一致");
        assert!(d.reason.contains("难度"), "reason 附难度选档说明");

        // router_error 保守回 standard 且 difficulty 保持 None
        let mut err_d = RouteDecision { block_reason: Some("router_error".into()), ..d.clone() };
        err_d.model_id = None;
        err_d.model_tier = None;
        err_d.difficulty = None;
        apply_auto_tier_to_new_decision(&mut err_d, "任何 prompt", true, &policy);
        assert_eq!(err_d.model_tier.as_deref(), Some("standard"));
        assert_eq!(err_d.model_id.as_deref(), Some("m-std"));
        assert_eq!(err_d.difficulty, None);
    }

    #[test]
    fn project_trust_check_handles_canonical_paths() {
        let trusted: HashSet<String> = ["/Users/example/Downloads/GitCode/nezha".to_string()].into_iter().collect();
        assert!(is_project_trusted("/Users/example/Downloads/GitCode/nezha", &trusted));
        assert!(!is_project_trusted("/tmp/definitely-untrusted-nonexistent-xyz", &trusted));
    }

    #[test]
    fn record_execution_input_accepts_camel_case_and_queue_position() {
        let input: RecordExecutionInput = serde_json::from_value(serde_json::json!({
            "requestId": "req-1",
            "action": "continue_active",
            "result": "queued",
            "targetTaskId": "t1",
            "targetProjectId": "p1",
            "durationMs": 12,
            "queuePosition": 2
        }))
        .unwrap();
        assert_eq!(input.request_id, "req-1");
        assert_eq!(input.queue_position, Some(2));
        assert_eq!(input.duration_ms, Some(12));
        assert_eq!(input.channel, None, "未传 channel 时兼容反序列化，落遥测默认 desktop");
    }

    #[test]
    fn local_hard_directive_fastpath_handles_new_and_unique_hash_only() {
        fn card(task_id: &str, project_id: &str, title: &str, status: &str, last: i64) -> SessionCard {
            SessionCard {
                task_id: task_id.into(),
                project_id: project_id.into(),
                title: title.into(),
                status: status.into(),
                process_alive: status != "done",
                last_active_at: last,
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
        let all_cards = vec![
            card("t-login", "p1", "登录修复面板", "idle", 300),
            card("t-etf", "p2", "ETF 期权策略", "done", 200),
            card("t-other", "p1", "面板样式微调", "idle", 100),
        ];
        let candidates: Vec<ScoredCard> = all_cards.iter().cloned().map(|c| ScoredCard { card: c, score: 1.0, reason: String::new() }).collect();
        let known: HashSet<String> = ["p1", "p2"].into_iter().map(String::from).collect();
        let trusted = known.clone();
        let params = GateParams {
            fork_requested: false,
            context_project_id: Some("p1".into()),
            candidates: &candidates,
            all_cards: &all_cards,
            known_project_ids: &known,
            trusted_project_ids: &trusted,
            default_project_id: Some("p1".into()),
        };
        let projs = vec![("p1".into(), "项目甲".into()), ("p2".into(), "量化".into())];
        let models = vec!["m-deep".to_string()];

        // 1) /new @量化 /fast → 直接 create_new 到 p2（不受 context p1 干扰），剥离控制指令
        let (d1, tag1) = try_local_hard_directive_decision("r1", "/new /fast @量化 写一个监控脚本", &projs, &models, &all_cards, &params).unwrap();
        assert_eq!(d1.action, "create_new");
        assert_eq!(d1.project_id.as_deref(), Some("p2"));
        assert_eq!(d1.clean_prompt.as_deref(), Some("写一个监控脚本"));
        assert_eq!(d1.model_tier.as_deref(), Some("fast"));
        assert_eq!(d1.workflow.as_deref(), Some("single"));
        assert_eq!(tag1, "explicit_new");

        // 2) 裸 /new 无正文 → 本地 clarify 不空建任务
        let (d_empty, _) = try_local_hard_directive_decision("r2", "/new", &projs, &models, &all_cards, &params).unwrap();
        assert_eq!(d_empty.action, "clarify");
        assert_eq!(d_empty.block_reason.as_deref(), Some("empty_prompt"));

        // 3) 唯一 #ETF 命中 done 会话 → resume_inactive；#面板 命中 2 个会话 → 返回 None 交总控
        let (d3, tag3) = try_local_hard_directive_decision("r3", "#ETF 继续跑一遍日频", &projs, &models, &all_cards, &params).unwrap();
        assert_eq!(d3.action, "resume_inactive");
        assert_eq!(d3.task_id.as_deref(), Some("t-etf"));
        assert_eq!(d3.clean_prompt.as_deref(), Some("继续跑一遍日频"));
        assert!(d3.auto_execute);
        assert_eq!(tag3, "explicit_session");

        assert!(try_local_hard_directive_decision("r4", "#面板 改一下", &projs, &models, &all_cards, &params).is_none(), "多候选歧义交驻留总控");
        assert!(try_local_hard_directive_decision("r5", "继续改一下登录问题", &projs, &models, &all_cards, &params).is_none(), "普通自然语言保留驻留总控判断");
    }

    #[test]
    fn module_has_no_pty_or_storage_mutation_calls_in_dispatcher_sources() {
        let files = [
            include_str!("mod.rs"),
            include_str!("index.rs"),
            include_str!("router.rs"),
            include_str!("policy.rs"),
            include_str!("audit.rs"),
            include_str!("explicit.rs"),
            include_str!("types.rs"),
        ];
        for content in files {
            let non_comment: String = content
                .lines()
                .filter(|l| !l.trim_start().starts_with("//"))
                .filter(|l| !l.contains("forbidden in"))
                .collect::<Vec<_>>()
                .join("\n");
            for forbidden in [
                concat!("\"run_", "task\""),
                concat!("\"resume_", "task\""),
                concat!("\"send_", "input\""),
                concat!("\"save_project_", "tasks\""),
            ] {
                assert!(
                    !non_comment.contains(forbidden),
                    "dispatcher pure-decision file must not call {forbidden}"
                );
            }
        }
    }
}
