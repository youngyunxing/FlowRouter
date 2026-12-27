//! Router LLM prompt、JSON Schema 与输出解析防编造（解析为纯函数，不调模型也能全量单测）。

use std::collections::HashSet;

use serde_json::{json, Value};

use crate::autonomy::store::truncate_chars;

use super::index::{sanitize_snippet, ScoredCard};
use super::types::{DispatchFollowupContext, VALID_ACTIONS};

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LlmRouteOut {
    pub action: String,
    pub task_id: Option<String>,
    pub project_id: Option<String>,
    pub confidence: f64,
    pub reason: String,
    pub task_name: Option<String>,
    pub difficulty: Option<u32>,
    pub risk: Option<String>,
}

pub(crate) fn route_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "action": { "type": "string", "enum": VALID_ACTIONS },
            "taskId": { "type": "string" },
            "projectId": { "type": "string" },
            "confidence": { "type": "number", "minimum": 0, "maximum": 1 },
            "reason": { "type": "string" },
            "taskName": { "type": "string" },
            "difficulty": { "type": "integer", "minimum": 1, "maximum": 5 },
            "risk": { "type": "string", "enum": ["low", "medium", "high"] }
        },
        "required": ["action", "confidence", "reason", "difficulty", "taskName"]
    })
}

/// 构造紧凑 Router prompt：候选编号 + 真实状态 + 意图摘要，项目列表供 create_new 选 projectId。
pub(crate) fn build_router_prompt(
    user_input: &str,
    candidates: &[ScoredCard],
    projects: &[(String, String)],
    context_project_id: Option<&str>,
    followup: Option<&DispatchFollowupContext>,
) -> String {
    let (input_short, _) = truncate_chars(user_input, 2000);
    let mut prompt = String::from(
        "你是飞流的会话路由判断器（只判断路由，不执行任何操作、不调用工具）。\n\
         判断用户的新需求应该：\n\
         - continue_active：交给一个已活着的相关会话继续（taskId 必须来自候选）；\n\
         - resume_inactive：唤醒一个休眠但主题相关的会话继续做（taskId 必须来自候选）；\n\
         - fork：仅当用户明确想从某个已有会话分叉出新分支时（taskId 必须来自候选，执行前仍需用户确认）；\n\
         - create_new：没有合适的已有会话，新建任务（projectId 必须来自下方项目列表）；\n\
         - clarify：有 2 个及以上可能目标分不清，或缺少关键信息，需要用户确认。\n\
         注意：不要编造 taskId / projectId，不要输出任何模型名称字段；confidence 填 0~1 的小数表示你对目标判断的把握；\
         reason 用一句简短中文解释理由；difficulty 必填 1~5 整数（1 极简命令/问答，2 小改，3 常规功能或排查，4 复杂跨模块/方案设计，5 架构级重构；评估需求实现难度，选已有会话时也要给）；\
         taskName 必填字符串（仅 create_new 给 8~20 字概括短标题，其余动作统一填空字符串 \"\"）。\n\n",
    );
    // 静态指令在前、动态候选居中、用户输入放末尾：保持前缀稳定以命中服务端 KV cache 降延迟。
    prompt.push_str("【项目列表（id → 名称）】\n");
    for (id, name) in projects.iter().take(20) {
        prompt.push_str(&format!("- {id}：{}\n", sanitize_snippet(name, 40)));
    }
    if let Some(cpid) = context_project_id {
        if let Some((id, name)) = projects.iter().find(|(id, _)| id == cpid) {
            prompt.push_str(&format!(
                "（用户当前正在项目「{}」（id={}）中输入；需求没指明其他项目时可优先选它，需求明确属于其他项目时必须选其他项目的 id）\n",
                sanitize_snippet(name, 40),
                id
            ));
        }
    }
    prompt.push_str("\n【候选已有会话（按相关度排序，最多列前 8 个）】\n");
    if candidates.is_empty() {
        prompt.push_str("（无相关已有会话候选）\n");
    }
    // 只把 top 8 最相关候选送给 LLM（实测 20 条×3 意图会造成约 10KB 中文输入，直接拉高 prefill 延迟）；
    // 策略层 GateParams.candidates 仍保留完整召回集，parse/gate 防编造校验不受影响。
    let mut budget_left = 4500usize;
    for (idx, sc) in candidates.iter().take(8).enumerate() {
        let c = &sc.card;
        let intents = c
            .recent_user_intents
            .iter()
            .take(2)
            .map(|s| sanitize_snippet(s, 40))
            .collect::<Vec<_>>()
            .join(" / ");
        let line = format!(
            "{}. taskId={} | projectId={} | 标题={} | 状态={} processAlive={} | 最近意图={}\n",
            idx + 1,
            c.task_id,
            c.project_id,
            sanitize_snippet(&c.title, 36),
            c.status,
            c.process_alive,
            intents
        );
        if budget_left < line.len() {
            break;
        }
        budget_left -= line.len();
        prompt.push_str(&line);
    }
    if let Some(f) = followup.filter(|f| !f.last_prompt.trim().is_empty()) {
        let mins = (f.elapsed_ms.max(0) / 60_000).max(1);
        let lp = sanitize_snippet(&f.last_prompt, 160);
        prompt.push_str(&format!("\n【本聊天上一条上下文（仅用于判断是否承接上一条）】\n- 用户上一条输入：「{lp}」（约 {mins} 分钟前）\n"));
        if let Some(ltid) = f.last_task_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let lt = sanitize_snippet(&f.last_task_title, 40);
            prompt.push_str(&format!("- 上一条目标会话：「{lt}」，taskId={ltid}\n"));
            prompt.push_str(
                "关联判断规则：若【用户本次需求】是对上面上一条的**追问、补充、修改意见、解释要求或继续**（哪怕很短、带指代如「那个」「那…呢」「为什么」「改成…」「再…」），且属于同一件事：请选 continue_active 或 resume_inactive（按该会话 processAlive），taskId 用上面的上一条 taskId，confidence 给 0.92~0.98；若【用户本次需求】是**新话题、独立新需求、明确指定别的会话/项目/新建**，或与上一条**没有实质关联**：不要勉强粘上一条，正常选择其他目标或 create_new。\n",
            );
        }
    }
    prompt.push_str(&format!("\n【用户本次需求】\n{input_short}\n"));
    prompt
}

/// 兼容 LLM 偶发把整数难度写成 `2.0` 或 `"2"` 的情况（越界与非整数一律 None 交给本地启发式兜底）。
fn parse_difficulty_value(v: &Value) -> Option<u32> {
    let raw: Option<u64> = if let Some(n) = v.as_u64() {
        Some(n)
    } else if let Some(f) = v.as_f64().filter(|f| f.is_finite() && f.fract() == 0.0 && *f >= 1.0 && *f <= 5.0) {
        Some(f as u64)
    } else if let Some(s) = v.as_str() {
        s.trim().parse::<u64>().ok()
    } else {
        None
    };
    raw.filter(|d| (1..=5).contains(d)).map(|d| d as u32)
}

fn extract_tagged_json(text: &str) -> Option<Value> {
    const OPEN: &str = "<ROUTE>";
    const CLOSE: &str = "</ROUTE>";
    let close_pos = text.rfind(CLOSE)?;
    let open_pos = text[..close_pos].rfind(OPEN)? + OPEN.len();
    serde_json::from_str::<Value>(text[open_pos..close_pos].trim()).ok()
}

/// 解析并清洗 LLM 输出（纯函数）：
/// - action 必须白名单；taskId 必须在候选内（编造的一律置 None）；projectId 以候选归属项目为准或须在已知项目列表；
/// - 只提取白名单字段（schema 中根本没有模型字段，即使 LLM 多输出 modelId 也会被忽略）；
/// - 支持 structured_output、result 文本 JSON 与 `<ROUTE>` 标签三种形态。
/// 从结构化输出 / result JSON / `<ROUTE>` 标签提取路由 JSON 对象（旧路由与驻留路由共用）。
pub(crate) fn extract_route_value(structured: Option<&Value>, text: &str) -> Option<Value> {
    structured
        .cloned()
        .filter(Value::is_object)
        .or_else(|| serde_json::from_str::<Value>(text.trim()).ok().filter(Value::is_object))
        .or_else(|| extract_tagged_json(text))
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ResidentRouteExtras {
    pub clean_prompt: Option<String>,
    pub model_tier: Option<String>,
    pub model_id: Option<String>,
}

/// 驻留总控额外字段（`cleanPrompt` / `modelTier` / `modelId`）清洗：只收白名单值，越界/非法一律丢弃。
pub(crate) fn parse_resident_route_extras(val: &Value) -> ResidentRouteExtras {
    let clean_prompt = val
        .get("cleanPrompt")
        .and_then(Value::as_str)
        .map(|s| {
            s.chars()
                .filter(|c| *c == '\n' || *c == '\t' || !c.is_control())
                .collect::<String>()
                .trim()
                .to_string()
        })
        .filter(|s| !s.is_empty())
        .map(|s| truncate_chars(&s, 32_000).0);
    let model_tier = val
        .get("modelTier")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|t| matches!(*t, "fast" | "standard" | "deep"))
        .map(str::to_string);
    let model_id = val
        .get("modelId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|t| {
            !t.is_empty()
                && t.chars().count() <= 120
                && !t.starts_with('-')
                && !t.chars().any(|c| c.is_whitespace() || c.is_control())
        })
        .map(str::to_string);
    ResidentRouteExtras { clean_prompt, model_tier, model_id }
}

/// 驻留总控路由 JSON Schema（比旧 router schema 多 cleanPrompt 与显式模型字段，并允许 commit_merge 动作）。
pub(crate) fn resident_route_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "action": { "type": "string", "enum": VALID_ACTIONS },
            "taskId": { "type": "string" },
            "projectId": { "type": "string" },
            "confidence": { "type": "number", "minimum": 0, "maximum": 1 },
            "reason": { "type": "string" },
            "taskName": { "type": "string" },
            "difficulty": { "type": "integer", "minimum": 1, "maximum": 5 },
            "risk": { "type": "string", "enum": ["low", "medium", "high"] },
            "cleanPrompt": { "type": "string" },
            "modelTier": { "type": "string", "enum": ["fast", "standard", "deep"] },
            "modelId": { "type": "string" }
        },
        "required": ["action", "confidence", "reason", "difficulty", "taskName", "cleanPrompt"]
    })
}

/// 构造驻留总控路由 prompt：把项目列表、可用模型、候选会话事实、上一条上下文与用户原话交给驻留会话，
/// 由它结合自身连续记忆输出结构化路由决策（不调用任何工具、不直接执行任务）。
pub(crate) fn build_resident_route_prompt(
    user_input: &str,
    candidates: &[ScoredCard],
    projects: &[(String, String)],
    context_project_id: Option<&str>,
    followup: Option<&DispatchFollowupContext>,
    valid_model_ids: &[String],
) -> String {
    let (input_short, _) = truncate_chars(user_input, 4000);
    let mut prompt = String::from(
        "你是飞流统一入口的「驻留总控主会话」（只做路由调度判断，不执行任务、不调用工具）。\n         请结合你会话里保存的历史记忆与下面的项目/候选会话事实，判断用户本轮需求该交给谁处理，输出符合 schema 的 JSON：\n         - continue_active：交给一个已存在且相关的任务会话继续（taskId 必须来自候选列表）；\n         - resume_inactive：唤醒一个休眠/已完成但相关的任务会话继续（taskId 必须来自候选列表）；\n         - fork：仅当用户明确要求分叉/另起分支时（taskId 必须来自候选列表）；\n         - create_new：没有合适的已有会话时，在 projectId 指定的项目里新建任务会话；\n         - clarify：确实存在无法判断的目标冲突且需要用户确认时；\n         - commit_merge：用户要求「提交」「合并」等把当前改动 commit/合并时，projectId 选对应项目（无需 taskId）。\n         字段规则：\n         - taskId/projectId 只能来自下方列表，禁止编造；任务归属项目以候选事实为准；\n         - confidence 为 0~1 小数；reason 用一句简短中文解释理由；\n         - difficulty 必填 1~5 整数（1 极简命令/问答，2 小改，3 常规功能或排查，4 复杂跨模块/方案设计，5 架构级重构；任何动作都要给）；\n         - risk 填 low/medium/high；\n         - taskName：create_new/fork 时给 8~20 字短标题，其余动作统一填空字符串 \"\"；\n         - cleanPrompt：真正发给任务会话的干净需求原文——去掉控制指令（/new、/fork、/fast、/deep、/standard、@model:...、@项目名、#会话关键词），保留正文原意与换行；\n         - modelTier：仅当用户明确指定模型时填 fast/standard/deep（说 DeepSeek/快速模型//fast → fast；说 Kimi/高级模型//deep → deep；/standard 或 @model:档位 → 对应档位），未指定时不要填；\n         - modelId：仅当用户用 @model:<具体模型id> 且该 id 在下方的可用模型 id 列表里时填该 id，否则不要填。\n         判断要求：必须先利用你会话历史记忆理解「刚才那个/继续/上一条/那个项目/它」等指代并优先接续相关会话，不要盲目新建；\n         只有确实没有相关已有会话时才 create_new；用户明确换项目/换新话题时不要硬塞旧会话；用户明确 /new 或 /fork 时必须遵守；用户明确 @项目名 或 #会话关键词时必须按该指定选择对应 projectId/taskId。\n\n",
    );
    prompt.push_str("【项目列表（projectId → 名称）】\n");
    for (id, name) in projects.iter().take(30) {
        prompt.push_str(&format!("- {}：{}\n", id, sanitize_snippet(name, 40)));
    }
    if let Some(cpid) = context_project_id {
        if let Some((id, name)) = projects.iter().find(|(id, _)| id == cpid) {
            prompt.push_str(&format!(
                "（用户当前正在桌面项目「{}」（projectId={}）中输入；需求没指明其他项目时可优先选它，明确属于其他项目时必须选其他项目）\n",
                sanitize_snippet(name, 40),
                id
            ));
        }
    }
    if !valid_model_ids.is_empty() {
        prompt.push_str("\n【可用模型 id（仅用于 @model:<id> 的 modelId 校验，不要臆造）】\n");
        let joined: Vec<String> = valid_model_ids.iter().take(30).map(|s| sanitize_snippet(s, 80)).collect();
        prompt.push_str(&joined.join("、"));
        prompt.push('\n');
    }
    prompt.push_str("\n【候选已有会话（taskId 只能从中选择，最多列最近 30 个）】\n");
    if candidates.is_empty() {
        prompt.push_str("（无已有会话候选）\n");
    }
    let mut budget_left = 9000usize;
    for (idx, sc) in candidates.iter().take(30).enumerate() {
        let c = &sc.card;
        let intents = c
            .recent_user_intents
            .iter()
            .take(2)
            .map(|s| sanitize_snippet(s, 40))
            .collect::<Vec<_>>()
            .join(" / ");
        let digest = c
            .last_assistant_digest
            .as_deref()
            .map(|d| sanitize_snippet(d, 60))
            .unwrap_or_default();
        let line = format!(
            "{}. taskId={} | projectId={} | 标题={} | 状态={} processAlive={} | 最近意图={} | 上次回复摘要={}\n",
            idx + 1,
            c.task_id,
            c.project_id,
            sanitize_snippet(&c.title, 36),
            c.status,
            c.process_alive,
            intents,
            digest
        );
        if budget_left < line.len() {
            break;
        }
        budget_left -= line.len();
        prompt.push_str(&line);
    }
    if let Some(f) = followup.filter(|f| !f.last_prompt.trim().is_empty()) {
        let mins = (f.elapsed_ms.max(0) / 60_000).max(1);
        let lp = sanitize_snippet(&f.last_prompt, 160);
        prompt.push_str(&format!("\n【本聊天上一条上下文（用于判断是否承接上一条）】\n- 用户上一条输入：「{lp}」（约 {mins} 分钟前）\n"));
        if let Some(ltid) = f.last_task_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let lt = sanitize_snippet(&f.last_task_title, 40);
            prompt.push_str(&format!("- 上一条目标会话：「{lt}」，taskId={ltid}\n"));
        }
    }
    prompt.push_str(&format!("\n【用户本轮原话】\n{input_short}\n"));
    prompt
}

pub(crate) fn parse_llm_route_json(
    structured: Option<&Value>,
    text: &str,
    candidates: &[ScoredCard],
    known_project_ids: &HashSet<String>,
) -> Result<LlmRouteOut, String> {
    let val = extract_route_value(structured, text)
        .ok_or_else(|| "router output is not valid JSON object".to_string())?;

    let action = val
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if !VALID_ACTIONS.contains(&action.as_str()) {
        return Err(format!("router action not in whitelist: {action:?}"));
    }

    let raw_conf = val.get("confidence").and_then(Value::as_f64).unwrap_or(0.0);
    let confidence = if raw_conf.is_finite() { raw_conf.clamp(0.0, 1.0) } else { 0.0 };
    let reason_raw = val.get("reason").and_then(Value::as_str).unwrap_or("");
    let reason = if reason_raw.trim().is_empty() {
        "模型路由判断".to_string()
    } else {
        sanitize_snippet(reason_raw, 200)
    };

    let candidate_for_task = |tid: &str| candidates.iter().find(|c| c.card.task_id == tid);

    let task_id = val
        .get("taskId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && candidate_for_task(s).is_some())
        .map(str::to_string);

    let mut project_id: Option<String> = None;
    if let Some(tid) = task_id.as_deref() {
        if let Some(sc) = candidate_for_task(tid) {
            // 任务的归属项目以候选事实为准，纠正 LLM 可能的搭配错误
            project_id = Some(sc.card.project_id.clone());
        }
    } else if let Some(pid) = val.get("projectId").and_then(Value::as_str).map(str::trim) {
        if known_project_ids.contains(pid) {
            project_id = Some(pid.to_string());
        }
    }

    let task_name = val
        .get("taskName")
        .and_then(Value::as_str)
        .map(|s| sanitize_snippet(s, 120))
        .filter(|s| !s.is_empty());
    let difficulty = val.get("difficulty").and_then(parse_difficulty_value);
    let risk = val
        .get("risk")
        .and_then(Value::as_str)
        .filter(|r| matches!(*r, "low" | "medium" | "high"))
        .map(str::to_string);

    Ok(LlmRouteOut {
        action,
        task_id,
        project_id,
        confidence,
        reason,
        task_name,
        difficulty,
        risk,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatcher::index::SessionCard;

    fn card(task_id: &str, project_id: &str, title: &str) -> SessionCard {
        SessionCard {
            task_id: task_id.into(),
            project_id: project_id.into(),
            title: title.into(),
            status: "idle".into(),
            process_alive: true,
            last_active_at: 100,
            first_prompt: None,
            recent_user_intents: vec!["登录问题排查".into()],
            last_assistant_digest: None,
            keywords: vec!["登录".into()],
            touched_files: vec![],
            turn_count: 2,
            claude_session_id: Some("s1".into()),
            claude_session_path: Some("/tmp/s1.jsonl".into()),
        }
    }

    fn scored() -> Vec<ScoredCard> {
        vec![
            ScoredCard { card: card("t-login", "p1", "登录修复"), score: 20.0, reason: "命中标题".into() },
            ScoredCard { card: card("t-backtest", "p1", "ETF 回测"), score: 10.0, reason: "命中标题".into() },
        ]
    }

    #[test]
    fn router_prompt_contains_candidates_status_and_budgeted_input() {
        let projects = vec![("p1".to_string(), "nezha".to_string())];
        let prompt = build_router_prompt(&"需求内容".repeat(2000), &scored(), &projects, Some("p1"), None);
        assert!(prompt.contains("用户当前正在项目「nezha」"));
        assert!(prompt.contains("taskId=t-login") && prompt.contains("taskId=t-backtest"));
        assert!(prompt.contains("状态=idle") && prompt.contains("processAlive=true"));
        assert!(prompt.contains("p1：nezha"));
        assert!(prompt.chars().count() < 14000, "prompt bounded under budget, got {}", prompt.chars().count());
    }

    #[test]
    fn router_prompt_followup_block_appears_only_with_context_and_states_both_rules() {
        let projects = vec![("p1".to_string(), "JQuanStrategy".to_string())];
        let none_p = build_router_prompt("那二级呢", &scored(), &projects, Some("p1"), None);
        assert!(!none_p.contains("本聊天上一条上下文"));

        let fc = DispatchFollowupContext {
            last_prompt: "期权一级超跌会发飞书通知吗".into(),
            last_task_id: Some("t-login".into()),
            last_task_title: "期权辅助面板".into(),
            elapsed_ms: 120_000,
        };
        let p = build_router_prompt("那二级超跌呢？", &scored(), &projects, Some("p1"), Some(&fc));
        assert!(p.contains("本聊天上一条上下文") && p.contains("期权一级超跌会发飞书通知吗"));
        assert!(p.contains("taskId=t-login") && p.contains("上一条目标会话"));
        assert!(p.contains("没有实质关联") && p.contains("create_new"));
    }

    #[test]
    fn router_schema_requires_difficulty_and_task_name_and_prompt_caps_at_8_candidates() {
        let schema = route_schema();
        let required: Vec<&str> = schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        for k in ["action", "confidence", "reason", "difficulty", "taskName"] {
            assert!(required.contains(&k), "schema required missing {k}");
        }
        // 生成 20 个长意图候选：prompt 只出现前 8 个且整体更紧凑
        let many: Vec<ScoredCard> = (0..20)
            .map(|i| {
                let mut c = card(&format!("task-{i}"), "p1", &format!("标题{i}").repeat(10));
                c.recent_user_intents = vec!["意图甲".repeat(30), "意图乙".repeat(30), "意图丙".repeat(30)];
                ScoredCard { card: c, score: 20.0 - i as f64, reason: "召回".into() }
            })
            .collect();
        let projects = vec![("p1".to_string(), "JQuanStrategy".to_string())];
        let p = build_router_prompt("接着改二级超跌提醒", &many, &projects, Some("p1"), None);
        assert!(p.contains("taskId=task-0") && p.contains("taskId=task-7"));
        assert!(!p.contains("taskId=task-8"), "prompt 不应塞入第 9 个候选");
        assert!(!p.contains("意图丙"), "每条候选最多带 2 条意图");
        assert!(p.contains("difficulty 必填 1~5") && p.contains("taskName 必填字符串"));
        assert!(p.chars().count() < 4500, "压缩后 prompt 字符数应远小于旧版万字符，实际 {}", p.chars().count());
    }

    #[test]
    fn parse_difficulty_accepts_float_string_and_rejects_out_of_range() {
        let projects: HashSet<String> = ["p1".to_string()].into_iter().collect();
        for (raw, expect) in [
            (json!(4), Some(4)),
            (json!(3.0), Some(3)),
            (json!(" 2 "), Some(2)),
            (json!(0), None),
            (json!(7), None),
            (json!(2.5), None),
            (json!("abc"), None),
        ] {
            let out = parse_llm_route_json(
                Some(&json!({"action":"create_new","confidence":0.9,"reason":"r","difficulty":raw,"taskName":"短标题"})),
                "",
                &scored(),
                &projects,
            )
            .unwrap();
            assert_eq!(out.difficulty, expect, "difficulty input {raw}");
        }
        let empty_name = parse_llm_route_json(
            Some(&json!({"action":"continue_active","confidence":0.9,"reason":"r","difficulty":2,"taskName":"  "})),
            "",
            &scored(),
            &projects,
        )
        .unwrap();
        assert_eq!(empty_name.task_name, None, "空 taskName 归一为 None");
    }

    #[test]
    fn parse_valid_structured_json_and_tagged_fallback() {
        let projects: HashSet<String> = ["p1".to_string(), "p2".to_string()].into_iter().collect();
        let structured = json!({
            "action": "continue_active", "taskId": "t-login", "projectId": "p1",
            "confidence": 0.93, "reason": "就是刚才那个登录任务", "difficulty": 2, "risk": "low"
        });
        let out = parse_llm_route_json(Some(&structured), "", &scored(), &projects).unwrap();
        assert_eq!(out.action, "continue_active");
        assert_eq!(out.task_id.as_deref(), Some("t-login"));
        assert_eq!(out.confidence, 0.93);

        let tagged = "解释文字 <ROUTE>{\"action\":\"create_new\",\"projectId\":\"p2\",\"confidence\":0.88,\"reason\":\"全新话题\"}</ROUTE>";
        let out2 = parse_llm_route_json(None, tagged, &scored(), &projects).unwrap();
        assert_eq!(out2.action, "create_new");
        assert_eq!(out2.project_id.as_deref(), Some("p2"));
        assert_eq!(out2.task_id, None);
    }

    #[test]
    fn rejects_invalid_action_and_strips_fabricated_ids_and_model_fields() {
        let projects: HashSet<String> = ["p1".to_string()].into_iter().collect();
        assert!(parse_llm_route_json(
            Some(&json!({"action":"launch_nuke","confidence":1.0,"reason":"x"})),
            "",
            &scored(),
            &projects
        )
        .is_err());
        assert!(parse_llm_route_json(None, "not json at all", &scored(), &projects).is_err());

        let out = parse_llm_route_json(
            Some(&json!({
                "action": "continue_active", "taskId": "nonexistent-task-id", "projectId": "p999-unknown",
                "modelId": "evil-self-chosen-model", "model": "gpt-whatever",
                "confidence": 0.99, "reason": "test"
            })),
            "",
            &scored(),
            &projects,
        )
        .unwrap();
        assert_eq!(out.task_id, None, "fabricated taskId stripped");
        assert_eq!(out.project_id, None, "unknown projectId stripped");
        assert!(!format!("{out:?}").contains("evil-self-chosen-model"));

        // 候选里 taskId 与 projectId 搭配错时，以候选事实 project_id 为准
        let fixed = parse_llm_route_json(
            Some(&json!({"action":"continue_active","taskId":"t-login","projectId":"p2","confidence":0.9,"reason":"ok"})),
            "",
            &scored(),
            &HashSet::from(["p1".to_string(), "p2".to_string()]),
        )
        .unwrap();
        assert_eq!(fixed.project_id.as_deref(), Some("p1"));
    }
}

#[cfg(test)]
mod resident_route_tests {
    use super::*;
    use crate::dispatcher::index::{ScoredCard, SessionCard};
    use serde_json::json;

    fn sc(task_id: &str, project_id: &str, title: &str) -> ScoredCard {
        ScoredCard {
            card: SessionCard {
                task_id: task_id.into(),
                project_id: project_id.into(),
                title: title.into(),
                status: "idle".into(),
                process_alive: true,
                last_active_at: 100,
                first_prompt: Some("原始需求".into()),
                recent_user_intents: vec!["改登录过期".into()],
                last_assistant_digest: Some("已修复一半".into()),
                keywords: vec![],
                touched_files: vec![],
                turn_count: 2,
                claude_session_id: Some("s1".into()),
                claude_session_path: Some("/tmp/s1.jsonl".into()),
            },
            score: 10.0,
            reason: "命中".into(),
        }
    }

    #[test]
    fn resident_schema_and_prompt_cover_all_actions_models_and_session_facts() {
        let schema = resident_route_schema();
        let actions = schema["properties"]["action"]["enum"].as_array().unwrap();
        assert!(actions.iter().any(|v| v == "commit_merge"));
        assert!(schema["properties"]["cleanPrompt"].is_object());
        assert!(schema["properties"]["modelTier"].is_object());
        assert!(schema["properties"]["modelId"].is_object());
        assert!(schema["required"].as_array().unwrap().iter().any(|v| v == "cleanPrompt"));

        let projects = vec![("p1".to_string(), "项目甲".to_string())];
        let models = vec!["ccs-claude-ollama--deepseek-v4.1-flash".to_string()];
        let followup = DispatchFollowupContext {
            last_prompt: "上次那个登录问题".into(),
            last_task_id: Some("t-login".into()),
            last_task_title: "登录修复".into(),
            elapsed_ms: 120_000,
        };
        let prompt = build_resident_route_prompt(
            "/new @项目甲 写个脚本",
            &[sc("t-login", "p1", "登录修复"), sc("t-other", "p1", "别的会话")],
            &projects,
            Some("p1"),
            Some(&followup),
            &models,
        );
        assert!(prompt.contains("continue_active") && prompt.contains("commit_merge"));
        assert!(prompt.contains("cleanPrompt"));
        assert!(prompt.contains("t-login") && prompt.contains("t-other"));
        assert!(prompt.contains("项目甲"));
        assert!(prompt.contains("ccs-claude-ollama--deepseek-v4.1-flash"));
        assert!(prompt.contains("本聊天上一条上下文") && prompt.contains("上次那个登录问题"));
        assert!(prompt.contains("【用户本轮原话】") && prompt.contains("/new @项目甲 写个脚本"));
        assert!(prompt.contains("不执行任务、不调用工具"));
    }

    #[test]
    fn resident_extras_sanitize_clean_prompt_and_models() {
        let val = json!({
            "action": "create_new",
            "confidence": 0.9,
            "reason": "新建",
            "taskName": "脚本",
            "difficulty": 2,
            "cleanPrompt": "  帮我写个脚本\u{0007}\n第二行  ",
            "modelTier": "deep",
            "modelId": "kimi-k3"
        });
        let ex = parse_resident_route_extras(&val);
        assert_eq!(ex.clean_prompt.as_deref(), Some("帮我写个脚本\n第二行"));
        assert_eq!(ex.model_tier.as_deref(), Some("deep"));
        assert_eq!(ex.model_id.as_deref(), Some("kimi-k3"));

        let bad = json!({"cleanPrompt": "   ", "modelTier": "ultra", "modelId": "--evil"});
        let ex2 = parse_resident_route_extras(&bad);
        assert!(ex2.clean_prompt.is_none());
        assert!(ex2.model_tier.is_none());
        assert!(ex2.model_id.is_none());
    }

    #[test]
    fn parse_accepts_commit_merge_and_resident_fields_do_not_leak_into_old_parser() {
        let cands = vec![sc("t-login", "p1", "登录修复")];
        let known: HashSet<String> = ["p1".to_string()].into_iter().collect();
        let structured = json!({
            "action": "commit_merge",
            "projectId": "p1",
            "confidence": 0.95,
            "reason": "用户要求提交合并",
            "taskName": "",
            "difficulty": 1,
            "cleanPrompt": "提交",
            "modelTier": "fast"
        });
        let out = parse_llm_route_json(Some(&structured), "", &cands, &known).unwrap();
        assert_eq!(out.action, "commit_merge");
        assert_eq!(out.project_id.as_deref(), Some("p1"));
        assert_eq!(parse_resident_route_extras(&structured).clean_prompt.as_deref(), Some("提交"));
        // 旧 schema 不含 model 字段，但解析函数只取白名单字段——不产生额外结构
        let parsed_val = extract_route_value(Some(&structured), "").unwrap();
        assert_eq!(parsed_val["action"], "commit_merge");
    }
}
