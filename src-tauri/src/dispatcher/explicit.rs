//! 旧显式路由指令已移除（路由意图全部交给驻留总控主会话判断）；
//! 这里只保留纯文本清洗函数：剥离 `/new` `/fork` `/fast` `/deep` `/standard`、`@model:<...>`、
//! 已知 `@项目名`、`#会话关键词` 等控制标记，避免它们被写入任务会话 PTY 当成斜杠命令执行。
//!
//! 安全细节：邮箱 `a@b.com` 不触发 `@`；URL `#fragment` 不触发 `#`；路径 `/tmp/foo` 不触发 `/`；
//! 只有完整命中已知项目名的 `@项目名` 才剥离，未知 `@xxx` 保留原需求文字。

fn is_cjk(c: char) -> bool {
    ('\u{4e00}'..='\u{9fff}').contains(&c)
}

fn is_word_like(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || is_cjk(c)
}

fn prev_char(s: &str, byte_pos: usize) -> Option<char> {
    if byte_pos == 0 {
        return None;
    }
    s[..byte_pos].chars().next_back()
}

fn allowed_at_boundary(s: &str, at_pos: usize) -> bool {
    match prev_char(s, at_pos) {
        None => true,
        Some(c) => {
            c.is_whitespace()
                || matches!(
                    c,
                    '，' | '。' | '：' | '；' | '（' | '(' | '【' | '「' | '、' | '！' | '？' | ',' | ':' | ';'
                )
        }
    }
}

fn token_spans(s: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut start: Option<usize> = None;
    for (idx, ch) in s.char_indices() {
        if ch.is_whitespace() {
            if let Some(st) = start.take() {
                spans.push((st, idx));
            }
        } else if start.is_none() {
            start = Some(idx);
        }
    }
    if let Some(st) = start {
        spans.push((st, s.len()));
    }
    spans
}

pub(crate) fn strip_control_directives(raw: &str, project_names: &[String]) -> String {
    let mut remove_spans: Vec<(usize, usize)> = Vec::new();

    // 1. 整词斜杠指令、@model: 指令、独立 --workflow
    for (st, end) in token_spans(raw) {
        let tok = &raw[st..end];
        match tok {
            "/new" | "/fork" | "/fast" | "/deep" | "/standard" | "--workflow" => {
                remove_spans.push((st, end));
            }
            _ if tok.starts_with("@model:") => {
                let val = tok.trim_start_matches("@model:").trim();
                if !val.is_empty() && val.chars().count() <= 120 && !val.starts_with('-') {
                    remove_spans.push((st, end));
                }
            }
            _ => {}
        }
    }

    // 2. 已知项目 @项目名（按名字长度从长到短优先匹配）
    let mut names: Vec<&String> = project_names.iter().filter(|n| !n.trim().is_empty()).collect();
    names.sort_by_key(|n| std::cmp::Reverse(n.chars().count()));
    for name in names {
        let needle = format!("@{name}");
        let mut found_span: Option<usize> = None;
        for (pos, _) in raw.match_indices(&needle) {
            let after_pos = pos + needle.len();
            let after_ok = raw[after_pos..]
                .chars()
                .next()
                .map(|c| !is_word_like(c))
                .unwrap_or(true);
            if allowed_at_boundary(raw, pos) && after_ok {
                found_span = Some(pos);
                break;
            }
        }
        if let Some(st) = found_span {
            remove_spans.push((st, st + needle.len()));
            break;
        }
    }

    // 3. #会话关键词（仅在空白/行首边界后）
    for (st, end) in token_spans(raw) {
        if raw[st..end].starts_with('#') && end - st > 1 && allowed_at_boundary(raw, st) {
            let hint = raw[st + 1..end].trim();
            if !hint.is_empty() && hint.chars().count() <= 80 {
                remove_spans.push((st, end));
                break;
            }
        }
    }

    remove_spans.sort_by_key(|(s, _)| *s);
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (s, e) in remove_spans {
        if let Some(last) = merged.last_mut() {
            if s <= last.1 {
                last.1 = last.1.max(e);
                continue;
            }
        }
        merged.push((s, e));
    }
    let mut chars_kept = raw.to_string();
    for (s, e) in merged.into_iter().rev() {
        if chars_kept.is_char_boundary(s) && chars_kept.is_char_boundary(e) {
            chars_kept.replace_range(s..e, " ");
        }
    }
    chars_kept.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 用户写死的硬指令解析（纯函数、0ms、不调模型），仅用于本地显式快路径；
/// 普通自然语言不解析为硬指令，仍交驻留总控结合会话记忆判断。
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct HardDirectives {
    pub force_new: bool,
    pub force_fork: bool,
    pub session_hint: Option<String>,
    pub project_name: Option<String>,
    pub model_tier: Option<String>,
    pub model_ref: Option<String>,
}

pub(crate) fn parse_hard_directives(raw: &str, project_names: &[String]) -> HardDirectives {
    let mut out = HardDirectives::default();
    for (st, end) in token_spans(raw) {
        let tok = &raw[st..end];
        match tok {
            "/new" => out.force_new = true,
            "/fork" => out.force_fork = true,
            "/fast" | "/deep" | "/standard" => {
                out.model_tier = Some(tok.trim_start_matches('/').to_string());
            }
            _ if tok.starts_with("@model:") => {
                let val = tok.trim_start_matches("@model:").trim();
                if matches!(val, "fast" | "deep" | "standard") {
                    out.model_tier = Some(val.to_string());
                } else if !val.is_empty() && val.chars().count() <= 120 && !val.starts_with('-') {
                    out.model_ref = Some(val.to_string());
                }
            }
            _ if tok.starts_with('#') && tok.len() > 1 && allowed_at_boundary(raw, st) => {
                let hint = raw[st + 1..end].trim();
                if !hint.is_empty() && hint.chars().count() <= 80 && out.session_hint.is_none() {
                    out.session_hint = Some(hint.to_string());
                }
            }
            _ => {}
        }
    }

    let mut names: Vec<&String> = project_names.iter().filter(|n| !n.trim().is_empty()).collect();
    names.sort_by_key(|n| std::cmp::Reverse(n.chars().count()));
    for name in names {
        let needle = format!("@{name}");
        for (pos, _) in raw.match_indices(&needle) {
            let after_ok = raw[pos + needle.len()..].chars().next().map(|c| !is_word_like(c)).unwrap_or(true);
            if allowed_at_boundary(raw, pos) && after_ok {
                out.project_name = Some(name.clone());
                break;
            }
        }
        if out.project_name.is_some() {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names() -> Vec<String> {
        vec!["nezha".to_string(), "回测系统".to_string()]
    }

    #[test]
    fn strips_control_directives_and_keeps_demand() {
        let out = strip_control_directives("/fast @nezha #PTY读取 把缓冲区改大一点", &names());
        assert_eq!(out, "把缓冲区改大一点");
        assert_eq!(strip_control_directives("/new 写个统计脚本", &names()), "写个统计脚本");
        assert_eq!(strip_control_directives("@回测系统 加 ETF 动量过滤", &names()), "加 ETF 动量过滤");
        assert_eq!(strip_control_directives("@model:deep 分析架构", &names()), "分析架构");
        assert_eq!(strip_control_directives("重构模块 --workflow", &names()), "重构模块");
    }

    #[test]
    fn keeps_email_url_path_and_unknown_at() {
        let raw = "把联系邮箱改成 a@b.com，看 https://example.com/#frag 和 /tmp/foo，以及 @不存在 的内容";
        let out = strip_control_directives(raw, &names());
        assert!(out.contains("a@b.com"));
        assert!(out.contains("/tmp/foo"));
        assert!(out.contains("@不存在"));
        assert!(out.contains("#frag"));
    }

    #[test]
    fn hard_directives_parse_explicit_markers_and_ignore_email_url() {
        let h = parse_hard_directives("/new /fast @回测系统 写个回测脚本", &names());
        assert!(h.force_new);
        assert_eq!(h.model_tier.as_deref(), Some("fast"));
        assert_eq!(h.project_name.as_deref(), Some("回测系统"));

        let h2 = parse_hard_directives("帮我看看 #期权面板 进度，发邮件 a@b.com", &names());
        assert!(!h2.force_new);
        assert_eq!(h2.session_hint.as_deref(), Some("期权面板"));

        let h3 = parse_hard_directives("参考 https://x.com/#frag 和 @model:ccs-test-id 的实现", &names());
        assert_eq!(h3.session_hint, None, "URL fragment 不触发 # 指令");
        assert_eq!(h3.model_ref.as_deref(), Some("ccs-test-id"));
    }
}
