//! `compat_proxy` 的单元测试：宿主侧的纯函数（路由派生、可选字段降级、日志口径）。
//!
//! 协议翻译本身由 `openai_compat` crate 自带测试覆盖，这里只测宿主自己的逻辑。

use super::*;

#[test]
fn normalize_base_url_trims_whitespace_and_trailing_slashes() {
    assert_eq!(normalize_base_url(""), "");
    assert_eq!(normalize_base_url("  "), "");
    assert_eq!(normalize_base_url(" https://a/v1/ "), "https://a/v1");
    assert_eq!(
        normalize_base_url("https://a/v1///"),
        "https://a/v1",
        "末尾多个斜杠同样归一"
    );
}

#[test]
fn responses_path_follows_base_url_path() {
    assert_eq!(responses_path("https://a"), "/responses");
    assert_eq!(responses_path("https://a/"), "/responses");
    assert_eq!(responses_path("https://a/v1"), "/v1/responses");
    assert_eq!(responses_path("https://a/v1/"), "/v1/responses");
    assert_eq!(responses_path("https://a/zen/v2/"), "/zen/v2/responses");
    // 非 URL 的 base：退化为 `{空}/responses`，与旧实现一致
    assert_eq!(responses_path("not a url"), "/responses");
}

#[test]
fn compat_proxy_config_restarts_only_on_port_or_upstream_change() {
    let base = CompatProxyConfig::new(18080, "https://a/v1");
    assert!(base.matches(&CompatProxyConfig::new(18080, "https://a/v1")));
    assert!(
        base.matches(&CompatProxyConfig::new(18080, " https://a/v1/ ")),
        "末尾斜杠与空白属于等价写法"
    );
    assert!(!base.matches(&CompatProxyConfig::new(18081, "https://a/v1")));
    assert!(!base.matches(&CompatProxyConfig::new(18080, "https://b/v1")));
}

#[test]
fn passthrough_url_keeps_incoming_path_and_query_verbatim() {
    let uri: Uri = "/v1/models?foo=bar&x=1".parse().unwrap();
    let url = passthrough_url("https://up.example/v1", &uri).unwrap();
    assert_eq!(url.as_str(), "https://up.example/v1/models?foo=bar&x=1");

    // 入站路径整体替换 base_url 的路径（与旧实现一致：只换 host/scheme/port）
    let uri: Uri = "/other/path".parse().unwrap();
    let url = passthrough_url("https://up.example/v1", &uri).unwrap();
    assert_eq!(url.as_str(), "https://up.example/other/path");
}

#[test]
fn passthrough_url_rejects_invalid_base() {
    let uri: Uri = "/v1/models".parse().unwrap();
    assert!(passthrough_url("not a url", &uri).is_err());
    assert!(passthrough_url("", &uri).is_err());
}

#[test]
fn optional_fields_map_reasoning_and_passthrough_fields() {
    let req = json!({
        "model": "m",
        "reasoning": { "effort": " high " },
        "parallel_tool_calls": false,
        "prompt_cache_key": "cache-1",
        "service_tier": "default",
        "tool_choice": { "type": "function", "name": "exec_command" }
    });
    let fields = optional_fields(&req);
    let keys: Vec<&str> = fields.iter().map(|f| f.key).collect();
    assert_eq!(
        keys,
        vec![
            "reasoning_effort",
            "parallel_tool_calls",
            "prompt_cache_key",
            "service_tier",
            "tool_choice"
        ]
    );
    assert_eq!(fields[0].value, json!("high"), "推理强度应 trim");
    assert_eq!(fields[1].value, json!(false));

    // 空请求：不带任何可选字段
    assert!(optional_fields(&json!({ "model": "m" })).is_empty());
    // 空白/空串与非法类型都不带上
    let empty = json!({
        "reasoning": { "effort": "  " },
        "parallel_tool_calls": "yes",
        "prompt_cache_key": " ",
        "service_tier": "",
        "tool_choice": "auto"
    });
    assert!(optional_fields(&empty).is_empty());
}

#[test]
fn translation_options_disable_stream_injection_and_keep_system_normalization() {
    let options = translation_options();
    assert!(
        !options.inject_stream_options(),
        "不得重新引入 stream_options.include_usage 自动注入"
    );
    assert!(
        options.normalize_system_messages(),
        "system 消息整理应沿用库默认策略"
    );
}

#[test]
fn tool_choice_falls_back_only_for_object_choices() {
    assert_eq!(
        tool_choice_needles(Some(&json!({ "type": "custom", "name": "apply_patch" }))),
        Some(json!({ "type": "custom", "name": "apply_patch" }))
    );
    // "auto" / "none" / 未知对象形态：上游不会指名拒绝，无需进入降级名单
    assert!(tool_choice_needles(Some(&json!("auto"))).is_none());
    assert!(tool_choice_needles(Some(&json!({ "type": "allowed_tools" }))).is_none());
    assert!(tool_choice_needles(None).is_none());
    assert!(tool_choice_needles(Some(&Value::Null)).is_none());
}

#[test]
fn optional_field_rejection_is_detected_by_parameter_name() {
    let fields = optional_fields(&json!({
        "reasoning": { "effort": "high" },
        "prompt_cache_key": "k"
    }));
    let hit = |text: &str| -> Vec<&'static str> {
        fields
            .iter()
            .filter(|field| mentions_field(text, field.needles))
            .map(|field| field.key)
            .collect()
    };
    assert_eq!(
        hit(r#"{"error":{"message":"Unknown parameter: 'reasoning_effort'"}}"#),
        vec!["reasoning_effort"]
    );
    assert_eq!(
        hit(r#"{"error":{"message":"prompt_cache_key is not supported"}}"#),
        vec!["prompt_cache_key"]
    );
    assert!(hit(r#"{"error":{"message":"invalid model"}}"#).is_empty());
    // 大小写不敏感
    assert_eq!(
        hit(r#"{"error":{"message":"Unknown parameter: 'Reasoning_Effort'"}}"#),
        vec!["reasoning_effort"]
    );
}

#[test]
fn request_log_records_reasoning_effort() {
    let req = json!({
        "model": "m",
        "stream": true,
        "instructions": "sys",
        "input": [
            { "type": "message", "role": "user", "content": "hi" },
            { "type": "message", "role": "user", "content": "again" }
        ],
        "tools": [{ "type": "function", "name": "f" }],
        "reasoning": { "effort": "high" }
    });
    let kv: Vec<(String, String)> = request_log_fields(&req, true)
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
    let get = |key: &str| {
        kv.iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    assert_eq!(get("model"), "m");
    assert_eq!(get("stream"), "true");
    assert_eq!(get("input_items"), "2");
    assert_eq!(get("tool_count"), "1");
    assert_eq!(get("reasoning_effort"), "high");
    assert_eq!(get("instructions_chars"), "3");

    // 没请求推理时记 `-`
    let plain: Vec<(String, String)> = request_log_fields(&json!({ "model": "m" }), false)
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
    assert_eq!(
        plain
            .iter()
            .find(|(k, _)| k == "reasoning_effort")
            .map(|(_, v)| v.as_str()),
        Some("-")
    );
}

#[test]
fn suspicious_flags_cover_each_branch() {
    let flags = |facts: SuspiciousFacts<'_>| flags_field(&suspicious_flags(&facts));
    // 正常收尾：带工具调用 + 有 usage → 无标记
    assert_eq!(
        flags(SuspiciousFacts {
            finish_reason: Some("tool_calls"),
            call_count: 2,
            usage_present: true,
            ..Default::default()
        }),
        "-"
    );
    assert_eq!(
        flags(SuspiciousFacts {
            finish_reason: Some("length"),
            usage_present: true,
            ..Default::default()
        }),
        "truncated"
    );
    assert_eq!(
        flags(SuspiciousFacts {
            finish_reason: Some("stop"),
            text_chars: 12,
            usage_present: true,
            ..Default::default()
        }),
        "stop_without_tool_call"
    );
    assert_eq!(
        flags(SuspiciousFacts {
            finish_reason: Some("stop"),
            usage_present: true,
            ..Default::default()
        }),
        "stop_without_output"
    );
    assert_eq!(
        flags(SuspiciousFacts {
            failed: true,
            usage_timeout: true,
            ..Default::default()
        }),
        "failed,finish_reason_missing,usage_missing,usage_timeout"
    );
    assert_eq!(
        flags(SuspiciousFacts {
            upstream_http_error: true,
            ..Default::default()
        }),
        "upstream_http_error,finish_reason_missing,usage_missing"
    );
}

#[test]
fn log_at_writes_safe_events_to_session_log() {
    let dir = tempfile::TempDir::new().unwrap();
    let log = Some(Arc::new(SessionLog::new(dir.path().to_path_buf())));
    log_at(
        &log,
        "info",
        "compat_proxy.request",
        &[("model", "m".to_string())],
    );
    log_at(
        &log,
        "warn",
        "compat_proxy.forward_error",
        &[("error", "boom".to_string())],
    );
    // 目录不存在/无句柄时静默
    log_at(&None, "info", "compat_proxy.request", &[]);

    let joined = std::fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("session-"))
        .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default())
        .collect::<String>();
    assert!(joined.contains("event=compat_proxy.request"), "{joined}");
    assert!(
        joined.contains("event=compat_proxy.forward_error"),
        "{joined}"
    );
    assert!(joined.contains("model=m"), "{joined}");
}

#[test]
fn stream_stats_accumulate_text_reasoning_and_calls() {
    let mut stats = StreamStats::default();
    stats.observe(&json!({
        "choices": [{ "delta": { "content": "你好" } }]
    }));
    stats.observe(&json!({
        "choices": [{ "delta": { "reasoning_content": "想" } }]
    }));
    stats.observe(&json!({
        "choices": [{ "delta": { "tool_calls": [{ "index": 0 }, { "index": 1 }] } }]
    }));
    // 没有 choices / delta 的分片不影响统计
    stats.observe(&json!({ "usage": { "total_tokens": 1 } }));
    assert_eq!(stats.text_chars, 2);
    assert_eq!(stats.reasoning_chars, 1);
    assert_eq!(stats.call_count, 2);
}

#[test]
fn forwarded_headers_drop_hop_by_hop_and_length() {
    let mut headers = HeaderMap::new();
    headers.insert(header::AUTHORIZATION, "Bearer k".parse().unwrap());
    headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
    headers.insert(header::HOST, "127.0.0.1".parse().unwrap());
    headers.insert(header::CONTENT_LENGTH, "12".parse().unwrap());
    headers.insert(header::CONNECTION, "keep-alive".parse().unwrap());

    let out = forwarded_request_headers(&headers);
    assert!(out.contains_key(header::AUTHORIZATION));
    assert!(out.contains_key(header::CONTENT_TYPE));
    assert!(!out.contains_key(header::HOST));
    assert!(!out.contains_key(header::CONTENT_LENGTH));
    assert!(!out.contains_key(header::CONNECTION));
}

#[test]
fn truncate_and_or_dash_helpers() {
    assert_eq!(truncate_chars("abc", 5), "abc");
    assert_eq!(truncate_chars("abcdef", 3), "abc…");
    assert_eq!(or_dash(""), "-");
    assert_eq!(or_dash("x,y"), "x,y");
}
