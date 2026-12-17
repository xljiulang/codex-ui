//! `compat_proxy` 的集成测试：起本地 mock 上游，跑完整的 HTTP 入口与流式泵送。

use super::test_support::*;
use super::*;
use axum::http::HeaderValue;
use axum::Json;

use std::sync::Arc;
use tokio::sync::Mutex as AsyncMutex;

/// 记录一次上游收到的请求。
#[derive(Debug, Default, Clone)]
struct Received {
    body: Value,
    authorization: Option<String>,
    user_agent: Option<String>,
    headers: Vec<(String, String)>,
}

/// 起一个本地 mock 上游（`POST /chat/completions`），返回监听地址与接收记录。
async fn spawn_mock_zen(rec: Arc<AsyncMutex<Option<Received>>>) -> String {
    let app = Router::new().route(
        "/chat/completions",
        axum::routing::post(
            move |headers: HeaderMap, Json(body): Json<Value>| async move {
                *rec.lock().await = Some(Received {
                    body,
                    headers: headers
                        .iter()
                        .map(|(name, value)| {
                            (
                                name.as_str().to_string(),
                                value.to_str().unwrap_or("<non-ascii>").to_string(),
                            )
                        })
                        .collect(),
                    authorization: headers
                        .get(header::AUTHORIZATION)
                        .and_then(|h| h.to_str().ok())
                        .map(str::to_string),
                    user_agent: headers
                        .get(header::USER_AGENT)
                        .and_then(|h| h.to_str().ok())
                        .map(str::to_string),
                });
                Json(json!({
                    "id": "chatcmpl-mock",
                    "object": "chat.completion",
                    "created": 0,
                    "model": "m",
                    "choices": [{
                        "index": 0,
                        "message": { "role": "assistant", "content": "mock 回复" },
                        "finish_reason": "stop"
                    }],
                    "usage": { "prompt_tokens": 1, "completion_tokens": 2, "total_tokens": 3 }
                }))
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

/// 记录透传请求的字段。
#[derive(Debug, Default, Clone)]
struct PassthroughReceived {
    method: String,
    path: String,
    query: Option<String>,
    body: Value,
    authorization: Option<String>,
    user_agent: Option<String>,
}

/// 起一个本地 mock 透传端点，返回带 `/v1` 前缀的 base URL。
async fn spawn_mock_passthrough(rec: Arc<AsyncMutex<Option<PassthroughReceived>>>) -> String {
    let rec_get = rec.clone();
    let rec_post = rec.clone();
    let app = Router::new()
        .route(
            "/v1/models",
            axum::routing::get(move |headers: HeaderMap, uri: Uri| {
                let rec = rec_get.clone();
                async move {
                    *rec.lock().await = Some(PassthroughReceived {
                        method: "GET".into(),
                        path: uri.path().to_string(),
                        query: uri.query().map(str::to_string),
                        body: Value::Null,
                        authorization: headers
                            .get(header::AUTHORIZATION)
                            .and_then(|h| h.to_str().ok())
                            .map(str::to_string),
                        user_agent: headers
                            .get(header::USER_AGENT)
                            .and_then(|h| h.to_str().ok())
                            .map(str::to_string),
                    });
                    Json(json!({
                        "object": "list",
                        "data": [{ "id": "mock-model" }]
                    }))
                }
            }),
        )
        .route(
            "/v1/echo",
            axum::routing::post(
                move |headers: HeaderMap, uri: Uri, Json(body): Json<Value>| {
                    let rec = rec_post.clone();
                    async move {
                        *rec.lock().await = Some(PassthroughReceived {
                            method: "POST".into(),
                            path: uri.path().to_string(),
                            query: uri.query().map(str::to_string),
                            body: body.clone(),
                            authorization: headers
                                .get(header::AUTHORIZATION)
                                .and_then(|h| h.to_str().ok())
                                .map(str::to_string),
                            user_agent: headers
                                .get(header::USER_AGENT)
                                .and_then(|h| h.to_str().ok())
                                .map(str::to_string),
                        });
                        Json(body)
                    }
                },
            ),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}/v1")
}

async fn body_text(resp: Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// 取一个当前空闲的回环端口（测试用；绑定后立即释放）。
fn free_loopback_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forwards_chat_with_auth_and_client_user_agent() {
    let rec: Arc<AsyncMutex<Option<Received>>> = Arc::new(AsyncMutex::new(None));
    let base_url = spawn_mock_zen(rec.clone()).await;

    let req = json!({
        "model": "zen/gpt-5-mini",
        "input": "你好",
        "instructions": "你是助手",
        "stream": false
    });
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        axum::http::HeaderValue::from_static("Bearer public"),
    );
    headers.insert(
        header::USER_AGENT,
        axum::http::HeaderValue::from_static("codex-ui-test/1.0"),
    );
    let state = test_proxy_state(&base_url, None, TraceSink::disabled());
    let resp = handle_any(
        State(state),
        Method::POST,
        OriginalUri("/responses".parse().unwrap()),
        headers,
        Body::from(req.to_string()),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    // 非流式响应已被回译成 Responses 对象
    let out: Value = serde_json::from_str(&body_text(resp).await).unwrap();
    assert_eq!(out["object"], "response");
    assert_eq!(out["status"], "completed");
    assert_eq!(out["output"][0]["content"][0]["text"], "mock 回复");

    let got = rec.lock().await.clone().expect("mock 应已收到请求");
    assert_eq!(got.authorization.as_deref(), Some("Bearer public"));
    assert_eq!(got.user_agent.as_deref(), Some("codex-ui-test/1.0"));
    assert_eq!(got.body["model"], "zen/gpt-5-mini");
    assert_eq!(got.body["messages"][0]["role"], "system");
    assert_eq!(got.body["messages"][1]["role"], "user");
    assert_eq!(got.body["messages"][1]["content"], "你好");
    assert_eq!(got.body["stream"], false);
    assert!(got.body.get("max_tokens").is_none());
    assert!(got.body.get("tools").is_none());
    assert!(
        !got.headers
            .iter()
            .any(|(name, _)| name.starts_with("x-opencode-")
                || matches!(
                    name.as_str(),
                    "x-session-affinity" | "x-session-id" | "b3" | "traceparent"
                )),
        "通用代理不应生成第三方客户端身份头：{:?}",
        got.headers
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forwards_without_auth_when_client_sends_none() {
    let rec: Arc<AsyncMutex<Option<Received>>> = Arc::new(AsyncMutex::new(None));
    let base_url = spawn_mock_zen(rec.clone()).await;
    let req = json!({ "model": "m", "input": "hi", "stream": false });
    let headers = HeaderMap::new();
    let state = test_proxy_state(&base_url, None, TraceSink::disabled());
    let resp = forward(&req, &headers, false, &state, "req_test")
        .await
        .expect("forward 应成功");
    assert!(resp.status.is_success());
    let got = rec.lock().await.clone().expect("mock 应已收到请求");
    assert_eq!(got.authorization, None);
    assert_eq!(got.user_agent, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn passthrough_forwards_models_and_post_body() {
    let rec: Arc<AsyncMutex<Option<PassthroughReceived>>> = Arc::new(AsyncMutex::new(None));
    let base_url = spawn_mock_passthrough(rec.clone()).await;
    let state = test_proxy_state(&base_url, None, TraceSink::disabled());
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer public"),
    );
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(
        header::USER_AGENT,
        HeaderValue::from_static("codex-ui-test"),
    );

    let uri: Uri = "/v1/models?foo=bar".parse().unwrap();
    let resp = forward_passthrough(&state, Method::GET, &uri, &headers, Body::empty()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(body_text(resp).await.contains("mock-model"));
    let got = rec.lock().await.clone().expect("mock 应已收到 GET 请求");
    assert_eq!(got.method, "GET");
    assert_eq!(got.path, "/v1/models");
    assert_eq!(got.query.as_deref(), Some("foo=bar"));
    assert_eq!(got.authorization.as_deref(), Some("Bearer public"));
    assert_eq!(got.user_agent.as_deref(), Some("codex-ui-test"));

    let uri: Uri = "/v1/echo".parse().unwrap();
    let resp = forward_passthrough(
        &state,
        Method::POST,
        &uri,
        &headers,
        Body::from(r#"{"a":1}"#),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let got = rec.lock().await.clone().expect("mock 应已收到 POST 请求");
    assert_eq!(got.method, "POST");
    assert_eq!(got.path, "/v1/echo");
    assert_eq!(got.body["a"], 1);
}

/// 起一个"任何方法/路径都记录一行并回 chat.completion JSON"的上游，
/// 用于分辨请求走的是翻译分支还是透传分支。
async fn spawn_mock_record_all(rec: Arc<AsyncMutex<Vec<String>>>) -> String {
    let app = Router::new()
        .fallback(
            move |method: Method, uri: Uri, _headers: HeaderMap, _body: axum::body::Bytes| {
                let rec = rec.clone();
                async move {
                    rec.lock()
                        .await
                        .push(format!("{} {}", method.as_str(), uri.path()));
                    Json(json!({
                        "id": "chatcmpl-mock",
                        "object": "chat.completion",
                        "created": 0,
                        "model": "m",
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": "mock 回复" },
                            "finish_reason": "stop"
                        }]
                    }))
                }
            },
        )
        // 大请求体用例要能读完整 body（axum 默认上限 2MB）
        .layer(axum::extract::DefaultBodyLimit::max(RESPONSES_BODY_LIMIT));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

async fn last_row(rec: &Arc<AsyncMutex<Vec<String>>>) -> Option<String> {
    rec.lock().await.last().cloned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dispatches_translation_on_base_url_path_plus_responses() {
    let rec: Arc<AsyncMutex<Vec<String>>> = Arc::new(AsyncMutex::new(Vec::new()));
    let upstream = spawn_mock_record_all(rec.clone()).await;
    let state = test_proxy_state(&format!("{upstream}/v1"), None, TraceSink::disabled());
    let req = json!({ "model": "m", "input": "hi", "stream": false });

    // 命中派生路径 → 翻译成 chat/completions
    let resp = handle_any(
        State(state.clone()),
        Method::POST,
        OriginalUri("/v1/responses".parse().unwrap()),
        HeaderMap::new(),
        Body::from(req.to_string()),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        last_row(&rec).await.as_deref(),
        Some("POST /v1/chat/completions")
    );

    // 路径不匹配 → 原样透传（并记 path_unmatched 日志）
    let resp = handle_any(
        State(state),
        Method::POST,
        OriginalUri("/responses".parse().unwrap()),
        HeaderMap::new(),
        Body::from(req.to_string()),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(last_row(&rec).await.as_deref(), Some("POST /responses"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_post_on_responses_path_passes_through() {
    let rec: Arc<AsyncMutex<Vec<String>>> = Arc::new(AsyncMutex::new(Vec::new()));
    let upstream = spawn_mock_record_all(rec.clone()).await;
    let state = test_proxy_state(&upstream, None, TraceSink::disabled());

    let resp = handle_any(
        State(state),
        Method::GET,
        OriginalUri("/responses".parse().unwrap()),
        HeaderMap::new(),
        Body::empty(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(last_row(&rec).await.as_deref(), Some("GET /responses"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oversized_body_still_reaches_translation() {
    let rec: Arc<AsyncMutex<Vec<String>>> = Arc::new(AsyncMutex::new(Vec::new()));
    let upstream = spawn_mock_record_all(rec.clone()).await;
    let state = test_proxy_state(&upstream, None, TraceSink::disabled());
    // 3MB 输入：超过 axum 默认 2MB 上限，应在代理层（64MB）放行
    let req = json!({
        "model": "m",
        "input": "x".repeat(3 * 1024 * 1024),
        "stream": false
    });
    let resp = handle_any(
        State(state),
        Method::POST,
        OriginalUri("/responses".parse().unwrap()),
        HeaderMap::new(),
        Body::from(req.to_string()),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        last_row(&rec).await.as_deref(),
        Some("POST /chat/completions")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn started_proxy_translates_path_derived_from_upstream() {
    let rec: Arc<AsyncMutex<Vec<String>>> = Arc::new(AsyncMutex::new(Vec::new()));
    let upstream = spawn_mock_record_all(rec.clone()).await;
    let port = free_loopback_port();
    let handle = start(
        CompatProxyConfig::new(port, &format!("{upstream}/zen/v1")),
        None,
        TraceSink::disabled(),
    )
    .await
    .expect("代理应能启动");

    let req = json!({ "model": "m", "input": "hi", "stream": false });
    let resp = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/zen/v1/responses"))
        .json(&req)
        .send()
        .await
        .expect("本地代理应可连接");
    assert_eq!(resp.status(), 200);
    assert_eq!(
        last_row(&rec).await.as_deref(),
        Some("POST /zen/v1/chat/completions")
    );
    handle.stop();
}

#[test]
fn apply_restarts_only_when_port_or_upstream_changes() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let rec: Arc<AsyncMutex<Vec<String>>> = Arc::new(AsyncMutex::new(Vec::new()));
    let upstream_a = rt.block_on(spawn_mock_record_all(rec.clone()));
    let upstream_b = rt.block_on(spawn_mock_record_all(rec.clone()));
    let port = free_loopback_port();
    let other_port = free_loopback_port();
    rt.block_on(async {
        let mut handle: Option<CompatProxyHandle> = None;
        let base = CompatProxyConfig::new(port, &format!("{upstream_a}/v1"));
        let status = apply(&mut handle, true, base, None, TraceSink::disabled()).await;
        assert!(status.running);
        assert_eq!(status.port, port);
        let first = handle.as_ref().map(|h| h.port);
        assert_eq!(first, Some(port));

        // 等价写法（末尾斜杠）不重启
        let status = apply(
            &mut handle,
            true,
            CompatProxyConfig::new(port, &format!("{upstream_a}/v1/")),
            None,
            TraceSink::disabled(),
        )
        .await;
        assert!(status.running);
        assert_eq!(handle.as_ref().map(|h| h.port), first);

        // 换上游 → 重启（句柄换新）
        let status = apply(
            &mut handle,
            true,
            CompatProxyConfig::new(port, &upstream_b),
            None,
            TraceSink::disabled(),
        )
        .await;
        assert!(status.running);

        // 关掉 → 停止
        let status = apply(
            &mut handle,
            false,
            CompatProxyConfig::new(port, &upstream_b),
            None,
            TraceSink::disabled(),
        )
        .await;
        assert!(!status.running);
        assert!(handle.is_none());

        // 空上游地址无法启动
        let status = apply(
            &mut handle,
            true,
            CompatProxyConfig::new(other_port, ""),
            None,
            TraceSink::disabled(),
        )
        .await;
        assert!(!status.running);
        assert!(status.error.is_some());
    });
}

// ---------------------------------------------------------------------------
// 流式翻译
// ---------------------------------------------------------------------------

/// 起一个返回固定 SSE 原文的 mock 上游（POST /chat/completions）。
async fn spawn_mock_zen_sse(chunks: Vec<String>) -> String {
    let app = Router::new().route(
        "/chat/completions",
        axum::routing::post(move |Json(_body): Json<Value>| {
            let chunks = chunks.clone();
            async move {
                let stream = futures_util::stream::iter(
                    chunks
                        .into_iter()
                        .map(|chunk| Ok::<_, std::io::Error>(axum::body::Bytes::from(chunk))),
                );
                axum::response::Response::builder()
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from_stream(stream))
                    .unwrap()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

/// 同上，但记录发往上游的 chat/completions 请求体。
async fn spawn_mock_zen_sse_recording(
    chunks: Vec<String>,
    rec: Arc<AsyncMutex<Option<Value>>>,
) -> String {
    let app = Router::new().route(
        "/chat/completions",
        axum::routing::post(move |Json(body): Json<Value>| {
            let chunks = chunks.clone();
            let rec = rec.clone();
            async move {
                *rec.lock().await = Some(body);
                let stream = futures_util::stream::iter(
                    chunks
                        .into_iter()
                        .map(|chunk| Ok::<_, std::io::Error>(axum::body::Bytes::from(chunk))),
                );
                axum::response::Response::builder()
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from_stream(stream))
                    .unwrap()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

/// SSE `data:` 行。
fn sse(payload: Value) -> String {
    format!("data: {payload}\n\n")
}

/// 一段「纯文本回复」的流式分片。
fn sse_text_reply(text: &str) -> Vec<String> {
    vec![
        sse(
            json!({ "choices": [{ "index": 0, "delta": { "content": text }, "finish_reason": null }] }),
        ),
        sse(json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }] })),
        "data: [DONE]\n\n".to_string(),
    ]
}

/// 一段「工具调用」的流式分片。
fn sse_tool_call_reply(name: &str, arguments: &str) -> Vec<String> {
    vec![
        sse(
            json!({ "choices": [{ "index": 0, "delta": { "tool_calls": [{
            "index": 0, "id": "call_1",
            "function": { "name": name, "arguments": arguments }
        }] }, "finish_reason": null }] }),
        ),
        sse(json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }] })),
        "data: [DONE]\n\n".to_string(),
    ]
}

/// 跑一次流式翻译入口，返回发回 codex 的完整 SSE 文本。
async fn run_stream_probe(upstream: &str, req: Value, trace: TraceSink) -> String {
    let state = test_proxy_state(upstream, None, trace);
    let resp = handle_any(
        State(state),
        Method::POST,
        OriginalUri("/responses".parse().unwrap()),
        HeaderMap::new(),
        Body::from(req.to_string()),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    body_text(resp).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stream_text_chunks_produce_responses_events() {
    let upstream = spawn_mock_zen_sse(sse_text_reply("你好，世界")).await;
    let req = json!({ "model": "m", "input": "hi", "stream": true });
    let out = run_stream_probe(&upstream, req, TraceSink::disabled()).await;
    assert!(out.contains("event: response.created"), "{out}");
    assert!(out.contains("event: response.output_text.delta"), "{out}");
    assert!(out.contains("你好，世界"), "{out}");
    assert!(out.contains("event: response.completed"), "{out}");
    assert!(!out.contains("event: response.failed"), "{out}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stream_request_does_not_inject_stream_options_by_default() {
    let rec: Arc<AsyncMutex<Option<Value>>> = Arc::new(AsyncMutex::new(None));
    let upstream = spawn_mock_zen_sse_recording(sse_text_reply("ok"), rec.clone()).await;
    let req = json!({ "model": "m", "input": "hi", "stream": true });
    let _ = run_stream_probe(&upstream, req, TraceSink::disabled()).await;

    let body = rec.lock().await.clone().expect("mock 应已收到请求");
    assert!(
        body.get("stream_options").is_none(),
        "宿主显式关闭后不应自动注入 stream_options：{body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stream_request_preserves_explicit_stream_options() {
    let rec: Arc<AsyncMutex<Option<Value>>> = Arc::new(AsyncMutex::new(None));
    let upstream = spawn_mock_zen_sse_recording(sse_text_reply("ok"), rec.clone()).await;
    let req = json!({
        "model": "m",
        "input": "hi",
        "stream": true,
        "stream_options": { "include_usage": false }
    });
    let _ = run_stream_probe(&upstream, req, TraceSink::disabled()).await;

    let body = rec.lock().await.clone().expect("mock 应已收到请求");
    assert_eq!(
        body["stream_options"],
        json!({ "include_usage": false }),
        "下游显式传入的 stream_options 应原样透传"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stream_tool_calls_produce_function_call_events() {
    let upstream = spawn_mock_zen_sse(sse_tool_call_reply("exec_command", r#"{"cmd":"ls"}"#)).await;
    let req = json!({
        "model": "m",
        "input": "hi",
        "stream": true,
        "tools": [{
            "type": "function",
            "name": "exec_command",
            "parameters": { "type": "object", "properties": {} }
        }]
    });
    let out = run_stream_probe(&upstream, req, TraceSink::disabled()).await;
    assert!(out.contains("event: response.output_item.added"), "{out}");
    assert!(
        out.contains("event: response.function_call_arguments.delta"),
        "{out}"
    );
    assert!(out.contains("\"name\":\"exec_command\""), "{out}");
    assert!(out.contains("event: response.completed"), "{out}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn custom_tool_call_streams_custom_events() {
    let upstream = spawn_mock_zen_sse(sse_tool_call_reply(
        "apply_patch",
        r#"{"input":"*** Begin Patch"}"#,
    ))
    .await;
    let req = json!({
        "model": "m",
        "input": "hi",
        "stream": true,
        "tools": [{
            "type": "custom",
            "name": "apply_patch",
            "description": "The `apply_patch` tool can be used to edit files."
        }]
    });
    let out = run_stream_probe(&upstream, req, TraceSink::disabled()).await;
    assert!(out.contains("\"type\":\"custom_tool_call\""), "{out}");
    assert!(
        out.contains("event: response.custom_tool_call_input.delta"),
        "{out}"
    );
    assert!(out.contains("*** Begin Patch"), "{out}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn namespace_tools_are_flattened_upstream_and_restored_back() {
    let rec: Arc<AsyncMutex<Option<Received>>> = Arc::new(AsyncMutex::new(None));
    let base_url = {
        // 自定义 mock：回一条 namespace 子工具的调用
        let rec = rec.clone();
        let app = Router::new().route(
            "/chat/completions",
            axum::routing::post(move |Json(body): Json<Value>| {
                let rec = rec.clone();
                async move {
                    *rec.lock().await = Some(Received {
                        body,
                        ..Received::default()
                    });
                    let chunks = sse_tool_call_reply("codexui__get_usage", "{}");
                    let stream = futures_util::stream::iter(
                        chunks
                            .into_iter()
                            .map(|c| Ok::<_, std::io::Error>(axum::body::Bytes::from(c))),
                    );
                    axum::response::Response::builder()
                        .header(header::CONTENT_TYPE, "text/event-stream")
                        .body(Body::from_stream(stream))
                        .unwrap()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    };
    let req = json!({
        "model": "m",
        "input": "hi",
        "stream": true,
        "tools": [{
            "type": "namespace",
            "name": "codexui",
            "tools": [{
                "type": "function",
                "name": "get_usage",
                "parameters": { "type": "object" }
            }]
        }]
    });
    let out = run_stream_probe(&base_url, req, TraceSink::disabled()).await;
    // 上游看到的是扁平名
    let sent = rec.lock().await.clone().expect("mock 应已收到请求");
    assert_eq!(
        sent.body["tools"][0]["function"]["name"],
        "codexui__get_usage"
    );
    // 回译给 codex 时还原成 name + namespace
    assert!(out.contains("\"namespace\":\"codexui\""), "{out}");
    assert!(out.contains("\"name\":\"get_usage\""), "{out}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn image_parts_become_chat_content_parts() {
    let rec: Arc<AsyncMutex<Option<Received>>> = Arc::new(AsyncMutex::new(None));
    let base_url = spawn_mock_zen(rec.clone()).await;
    let req = json!({
        "model": "m",
        "stream": false,
        "input": [{
            "type": "message",
            "role": "user",
            "content": [
                { "type": "input_text", "text": "看图" },
                { "type": "input_image", "image_url": "data:image/png;base64,AAA", "detail": "high" }
            ]
        }]
    });
    let state = test_proxy_state(&base_url, None, TraceSink::disabled());
    let resp = handle_any(
        State(state),
        Method::POST,
        OriginalUri("/responses".parse().unwrap()),
        HeaderMap::new(),
        Body::from(req.to_string()),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let got = rec.lock().await.clone().expect("mock 应已收到请求");
    let content = &got.body["messages"][0]["content"];
    assert_eq!(content[0]["type"], "text");
    assert_eq!(content[1]["type"], "image_url");
    assert_eq!(content[1]["image_url"]["detail"], "high");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stream_usage_is_mapped_into_completed() {
    let upstream = spawn_mock_zen_sse(vec![
        sse(json!({ "choices": [{ "index": 0, "delta": { "content": "你好" }, "finish_reason": null }] })),
        sse(json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }] })),
        sse(json!({ "choices": [], "usage": { "prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5 } })),
        "data: [DONE]\n\n".to_string(),
    ])
    .await;
    let req = json!({ "model": "m", "input": "hi", "stream": true });
    let out = run_stream_probe(&upstream, req, TraceSink::disabled()).await;
    assert!(out.contains("\"input_tokens\":3"), "{out}");
    assert!(out.contains("\"output_tokens\":2"), "{out}");
    assert!(out.contains("\"total_tokens\":5"), "{out}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stream_error_payload_fails_the_turn() {
    let upstream = spawn_mock_zen_sse(vec![
        sse(json!({ "error": { "message": "upstream exploded", "type": "server_error" } })),
        "data: [DONE]\n\n".to_string(),
    ])
    .await;
    let req = json!({ "model": "m", "input": "hi", "stream": true });
    let out = run_stream_probe(&upstream, req, TraceSink::disabled()).await;
    assert!(out.contains("event: response.failed"), "{out}");
    assert_eq!(
        out.matches("event: response.failed").count(),
        1,
        "失败收尾事件应只发一次：{out}"
    );
    assert!(!out.contains("event: response.completed"), "{out}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_tool_arguments_fail_the_stream() {
    let upstream = spawn_mock_zen_sse(vec![
        sse(
            json!({ "choices": [{ "index": 0, "delta": { "tool_calls": [{
            "index": 0, "id": "call_1",
            "function": { "name": "exec_command", "arguments": "{\"cmd\": " }
        }] }, "finish_reason": null }] }),
        ),
        sse(json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }] })),
        "data: [DONE]\n\n".to_string(),
    ])
    .await;
    let req = json!({
        "model": "m",
        "input": "hi",
        "stream": true,
        "tools": [{
            "type": "function",
            "name": "exec_command",
            "parameters": { "type": "object" }
        }]
    });
    let out = run_stream_probe(&upstream, req, TraceSink::disabled()).await;
    assert!(out.contains("event: response.failed"), "{out}");
    assert!(out.contains("malformed_tool_call_arguments"), "{out}");
    assert!(
        !out.contains("event: response.function_call_arguments.done"),
        "畸形调用不应下发给 codex：{out}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_done_marker_still_completes() {
    // 上游没发 [DONE] 就关流：按现状收尾（completed）
    let upstream = spawn_mock_zen_sse(vec![
        sse(json!({ "choices": [{ "index": 0, "delta": { "content": "hi" }, "finish_reason": null }] })),
        sse(json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }] })),
    ])
    .await;
    let req = json!({ "model": "m", "input": "hi", "stream": true });
    let out = run_stream_probe(&upstream, req, TraceSink::disabled()).await;
    assert!(out.contains("event: response.completed"), "{out}");
}

/// 起一个"发一片 finish_reason 后就保持连接不关"的 mock 上游。
async fn spawn_mock_upstream_holding_open() -> String {
    let app = Router::new().route(
        "/stream",
        axum::routing::get(|| async {
            let first = futures_util::stream::once(async {
                Ok::<_, std::io::Error>(axum::body::Bytes::from_static(
                    b"data: {\"choices\":[{\"delta\":{\"content\":\"half\"},\"finish_reason\":\"stop\"}]}\n\n",
                ))
            });
            let rest = futures_util::stream::pending::<
                Result<axum::body::Bytes, std::io::Error>,
            >();
            axum::response::Response::builder()
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from_stream(first.chain(rest)))
                .unwrap()
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn finish_without_more_chunks_times_out_and_completes() {
    let dir = tempfile::TempDir::new().unwrap();
    let log = Some(Arc::new(SessionLog::new(dir.path().to_path_buf())));
    let base_url = spawn_mock_upstream_holding_open().await;
    let resp = reqwest::Client::new()
        .get(format!("{base_url}/stream"))
        .send()
        .await
        .expect("mock 上游应可连接");

    let started = std::time::Instant::now();
    let state = test_proxy_state(&base_url, log.clone(), TraceSink::disabled());
    let out = proxy_stream_response(
        state,
        "m".to_string(),
        resp,
        ToolShape::default(),
        TraceCall::disabled(),
    )
    .await;
    let body = tokio::time::timeout(
        std::time::Duration::from_secs(8),
        axum::body::to_bytes(out.into_body(), usize::MAX),
    )
    .await
    .expect("宽限超时后应已收尾，不能挂住回合")
    .unwrap();
    let text = String::from_utf8_lossy(&body);
    assert!(
        text.contains("event: response.completed"),
        "应正常收尾：{text}"
    );
    assert!(
        started.elapsed() >= USAGE_GRACE,
        "应先等满宽限期再收尾，实际 {:?}",
        started.elapsed()
    );

    let joined = std::fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default())
        .collect::<String>();
    assert!(
        joined.contains("event=compat_proxy.usage_timeout"),
        "应记 usage 宽限超时：{joined}"
    );
}

// ---------------------------------------------------------------------------
// 可选字段降级重试
// ---------------------------------------------------------------------------

/// 起一个"第一次 400 指名拒绝某字段、之后再正常返回"的 mock 上游。
async fn spawn_mock_rejecting_field(
    needle: &'static str,
    count: Arc<AsyncMutex<usize>>,
) -> (String, Arc<AsyncMutex<Option<Value>>>) {
    let last: Arc<AsyncMutex<Option<Value>>> = Arc::new(AsyncMutex::new(None));
    let last_for_route = last.clone();
    let app = Router::new().route(
        "/chat/completions",
        axum::routing::post(move |Json(body): Json<Value>| {
            let count = count.clone();
            let last = last_for_route.clone();
            async move {
                *last.lock().await = Some(body);
                let mut seen = count.lock().await;
                *seen += 1;
                if *seen == 1 {
                    drop(seen);
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({ "error": { "message": format!("Unknown parameter: '{needle}'") } })),
                    )
                        .into_response();
                }
                drop(seen);
                Json(json!({
                    "id": "chatcmpl-mock",
                    "object": "chat.completion",
                    "created": 0,
                    "model": "m",
                    "choices": [{
                        "index": 0,
                        "message": { "role": "assistant", "content": "ok" },
                        "finish_reason": "stop"
                    }]
                }))
                .into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), last)
}

/// `IntoResponse` 便捷导入（mock 里混用两种返回形态）。
trait IntoResponseExt {
    fn into_response(self) -> Response;
}

impl IntoResponseExt for (StatusCode, Json<Value>) {
    fn into_response(self) -> Response {
        let body = serde_json::to_string(&self.1 .0).unwrap();
        Response::builder()
            .status(self.0)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .unwrap()
    }
}

impl IntoResponseExt for Json<Value> {
    fn into_response(self) -> Response {
        let body = serde_json::to_string(&self.0).unwrap();
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .unwrap()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_optional_field_is_dropped_and_retried() {
    let count: Arc<AsyncMutex<usize>> = Arc::new(AsyncMutex::new(0));
    let (base_url, last) = spawn_mock_rejecting_field("reasoning_effort", count.clone()).await;

    let req = json!({
        "model": "m",
        "input": "hi",
        "stream": false,
        "reasoning": { "effort": "xhigh" }
    });
    let state = test_proxy_state(&base_url, None, TraceSink::disabled());
    let resp = forward(&req, &HeaderMap::new(), false, &state, "req_test")
        .await
        .expect("forward 应成功");
    assert!(resp.status.is_success());
    assert_eq!(resp.dropped_fields, vec!["reasoning_effort"]);
    assert_eq!(*count.lock().await, 2, "应恰好重试一次");

    let got = last.lock().await.clone().expect("mock 应已收到请求");
    assert!(
        got.get("reasoning_effort").is_none(),
        "重试不应再带被拒字段"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unrelated_4xx_is_not_retried() {
    let count: Arc<AsyncMutex<usize>> = Arc::new(AsyncMutex::new(0));
    let (base_url, _last) = spawn_mock_rejecting_field("nonsense", count.clone()).await;

    let req = json!({ "model": "m", "input": "hi", "stream": false });
    let state = test_proxy_state(&base_url, None, TraceSink::disabled());
    let resp = forward(&req, &HeaderMap::new(), false, &state, "req_test")
        .await
        .expect("forward 应成功");
    assert!(!resp.status.is_success());
    assert!(resp.dropped_fields.is_empty(), "未指名可选字段时不应摘字段");
    assert_eq!(*count.lock().await, 1, "不应重试");
    match resp.payload {
        ForwardPayload::Text(text) => {
            assert!(text.contains("nonsense"), "错误体应原样带回：{text}")
        }
        ForwardPayload::Live(_) => panic!("4xx 应携带已读出的错误体"),
    }
}

// ---------------------------------------------------------------------------
// 内容诊断日志
// ---------------------------------------------------------------------------

fn trace_files(dir: &std::path::Path) -> Vec<(String, String)> {
    let mut files: Vec<(String, String)> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|entry| {
            (
                entry.file_name().to_string_lossy().into_owned(),
                std::fs::read_to_string(entry.path()).unwrap_or_default(),
            )
        })
        .collect();
    files.sort();
    files
}

fn trace_file_with(dir: &std::path::Path, suffix: &str) -> (String, String) {
    trace_files(dir)
        .into_iter()
        .find(|(name, _)| name.ends_with(suffix))
        .unwrap_or_else(|| panic!("应存在 {suffix} 文件"))
}

fn traced_sink(dir: &std::path::Path) -> TraceSink {
    TraceSink::new(Arc::new(crate::codex::compat_trace::CompatTrace::new(
        dir.to_path_buf(),
    )))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trace_records_stream_request_response_and_summary() {
    let dir = tempfile::TempDir::new().unwrap();
    let upstream = spawn_mock_zen_sse(vec![
        sse(json!({ "choices": [{ "index": 0, "delta": { "content": "你好" }, "finish_reason": null }] })),
        sse(json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }] })),
        sse(json!({ "choices": [], "usage": { "prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5 } })),
        "data: [DONE]\n\n".to_string(),
    ])
    .await;
    let req = json!({ "model": "m", "input": "hi", "stream": true });
    let _out = run_stream_probe(&upstream, req, traced_sink(dir.path())).await;

    let (request_name, request_body) = trace_file_with(dir.path(), "-a1.request.json");
    assert!(request_name.contains("req_"), "{request_name}");
    assert!(request_body.contains("\"messages\""), "{request_body}");
    let (_, response_sse) = trace_file_with(dir.path(), "-a1.response.sse");
    assert!(
        response_sse.contains("\"content\":\"你好\""),
        "{response_sse}"
    );
    let (_, summary) = trace_file_with(dir.path(), "-a1.summary.txt");
    assert!(summary.contains("finish_reason"), "{summary}");
    assert!(summary.contains("suspicious"), "{summary}");
    assert!(
        !request_body.contains("Authorization"),
        "请求体文件不应含鉴权头：{request_body}"
    );
}
