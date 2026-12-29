//! Dispatcher 审计：只写 telemetry `routing.*` 事件流（旧 `recent.json` 环形快照已删除）。

use super::types::RouteDecision;

fn insert_opt(map: &mut serde_json::Map<String, serde_json::Value>, key: &str, v: Option<&str>) {
    if let Some(s) = v.filter(|s| !s.is_empty()) {
        map.insert(key.to_string(), serde_json::Value::String(s.to_string()));
    }
}

fn build_decision_telemetry_map(
    decision: &RouteDecision,
    candidate_count: usize,
    explicit_rule: Option<&str>,
    router_model: Option<&str>,
    latency_ms: u64,
    channel: &str,
    input_tokens: Option<u64>,
) -> serde_json::Map<String, serde_json::Value> {
    let mut map = serde_json::Map::new();
    map.insert("requestId".into(), serde_json::Value::String(decision.request_id.clone()));
    map.insert("channel".into(), serde_json::Value::String(if channel.trim().is_empty() { "desktop" } else { channel }.into()));
    map.insert("candidateCount".into(), serde_json::json!(candidate_count));
    map.insert("chosenAction".into(), serde_json::Value::String(decision.action.clone()));
    map.insert("confidence".into(), serde_json::json!(decision.confidence));
    map.insert(
        "outcome".into(),
        serde_json::Value::String(if decision.auto_execute { "auto".into() } else { "confirm".into() }),
    );
    insert_opt(&mut map, "targetTaskId", decision.task_id.as_deref());
    insert_opt(&mut map, "targetProjectId", decision.project_id.as_deref());
    insert_opt(&mut map, "modelTier", decision.model_tier.as_deref());
    insert_opt(&mut map, "modelId", decision.model_id.as_deref());
    insert_opt(&mut map, "routerModel", router_model);
    insert_opt(&mut map, "explicitRule", explicit_rule);
    insert_opt(&mut map, "blockReason", decision.block_reason.as_deref());
    if let Some(d) = decision.difficulty {
        map.insert("difficulty".into(), serde_json::json!(d));
    }
    insert_opt(&mut map, "risk", decision.risk.as_deref());
    insert_opt(&mut map, "workflow", decision.workflow.as_deref());
    insert_opt(&mut map, "collabRunId", decision.collab_run_id.as_deref());
    if let Some(it) = input_tokens {
        map.insert("inputTokens".into(), serde_json::json!(it));
    }
    map.insert("latencyMs".into(), serde_json::json!(latency_ms));
    map
}

pub(crate) fn emit_decision_telemetry(
    decision: &RouteDecision,
    candidate_count: usize,
    explicit_rule: Option<&str>,
    router_model: Option<&str>,
    latency_ms: u64,
    channel: &str,
    input_tokens: Option<u64>,
) {
    let map = build_decision_telemetry_map(
        decision,
        candidate_count,
        explicit_rule,
        router_model,
        latency_ms,
        channel,
        input_tokens,
    );
    crate::telemetry::emit(
        "routing.decision",
        decision.task_id.as_deref(),
        decision.project_id.as_deref(),
        None,
        "dispatcher",
        serde_json::Value::Object(map),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatcher::types::RouteCandidate;

    #[test]
    fn decision_serde_camelcase_matches_ts_interface_fields() {
        let full = RouteDecision {
            request_id: "r".into(),
            action: "continue_active".into(),
            task_id: Some("t".into()),
            project_id: Some("p".into()),
            confidence: 0.9,
            reason: "r".into(),
            candidates: vec![RouteCandidate {
                task_id: Some("t".into()),
                project_id: Some("p".into()),
                score: 1.0,
                reason: Some("c".into()),
            }],
            task_name: Some("n".into()),
            model_tier: Some("fast".into()),
            model_id: Some("m".into()),
            difficulty: Some(2),
            risk: Some("low".into()),
            auto_execute: true,
            block_reason: Some("b".into()),
            clean_prompt: Some("干净需求".into()),
            workflow: Some("single".into()),
            explicit_model: Some(false),
            collab_run_id: Some("run_1".into()),
        };
        let v = serde_json::to_value(&full).unwrap();
        let mut rust_keys: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
        rust_keys.sort();
        assert!(v.get("autoExecute").is_some() && v.get("blockReason").is_some());
        assert!(!v.to_string().contains("auto_execute"));

        let ts_src = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../src/types.ts"));
        let start = ts_src.find("export interface RouteDecision {").expect("TS RouteDecision");
        let block = &ts_src[start..];
        let end = block.find("\n}").expect("TS RouteDecision closing brace");
        let mut ts_fields: Vec<String> = block[..end]
            .lines()
            .filter_map(|line| {
                let t = line.trim();
                let name: String = t.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
                if name.is_empty() || t.starts_with("//") || t.starts_with('*') {
                    return None;
                }
                let rest = t[name.len()..].trim_start();
                let rest = rest.strip_prefix('?').unwrap_or(rest).trim_start();
                rest.starts_with(':').then_some(name)
            })
            .collect();
        ts_fields.sort();
        assert_eq!(rust_keys, ts_fields, "RouteDecision Rust JSON keys must equal TS interface fields");

        let map_with_tokens = build_decision_telemetry_map(&full, 12, Some("resident_hub"), Some("deepseek"), 2500, "wechat", Some(4560));
        assert_eq!(map_with_tokens.get("inputTokens").and_then(|v| v.as_u64()), Some(4560));
        assert_eq!(map_with_tokens.get("explicitRule").and_then(|v| v.as_str()), Some("resident_hub"));
        let map_local = build_decision_telemetry_map(&full, 0, Some("casual"), None, 1, "desktop", None);
        assert!(map_local.get("inputTokens").is_none(), "本地硬门无模型输入时不写 inputTokens");
    }
}
