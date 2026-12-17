//! 兼容代理：把 codex 的 OpenAI Responses 请求翻译成 Chat Completions 请求并转发到
//! 任意 OpenAI 兼容上游（默认无上游，由设置页指定）；响应反向翻译回 Responses 格式。
//!
//! 协议转换全部交给 `openai_compat` crate（`prepare_responses` / `chat_to_responses` /
//! `ResponsesStream`）；本模块只负责 HTTP 入口、上游转发、内容诊断日志，以及
//! 「上游指名拒绝某个可选字段时摘掉该字段重试一次」这一层通用降级。
//!
//! - `/responses` **固定**翻译成上游 `chat/completions`，不做 Responses 直通，也不记忆模型协议。
//! - 其余路径/方法按原样透传（如 `GET /models`）。
//! - API Key 不固定：读取入站请求的 `Authorization` 头原样转发。
//! - 仅绑定回环地址，专供 codex-ui 自身使用，无额外鉴权。

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::{OriginalUri, State};
use axum::http::{header, HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use axum::Router;
use futures_util::stream::{self, StreamExt};
use openai_compat::responses::{
    chat_to_responses, prepare_responses, ResponsesStream, ToolShape, TranslationOptions,
};
use serde_json::{json, Value};
use tokio::task::AbortHandle;

use crate::codex::compat_trace::{TraceCall, TraceSink};
use crate::codex::session_log::SessionLog;

/// 兼容代理默认端口（可在设置页修改）。
pub(crate) const DEFAULT_COMPAT_PROXY_PORT: u16 = 18080;
/// 通用兼容代理没有默认上游；新安装必须显式填写 base URL。
pub(crate) const DEFAULT_COMPAT_BASE_URL: &str = "";
/// 反向代理时不应转发的逐跳请求/响应头。
const HOP_BY_HOP_HEADERS: [&str; 8] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];
/// 上游随流下发 `error`、或读取中断时写进 `response.failed` 的错误码。
const CODE_UPSTREAM_STREAM_ERROR: &str = "upstream_stream_error";
/// `finish_reason` 之后等待尾部分片（usage 等）的宽限；超时按现状收尾，避免挂住回合。
const USAGE_GRACE: Duration = Duration::from_secs(3);
/// 翻译分支的请求体上限：长会话实测已近 1MB，axum 默认 2MB 会撞 413。
const RESPONSES_BODY_LIMIT: usize = 64 * 1024 * 1024;
/// 端口刚被上一实例释放时的绑定重试次数与间隔（同端口换上游会立即重启代理）。
const BIND_RETRY: u32 = 20;
const BIND_RETRY_INTERVAL: Duration = Duration::from_millis(50);
/// 一次转发最多发出的上游请求数（可选字段降级时逐轮摘除）。
const FORWARD_MAX_ATTEMPTS: usize = 3;

/// 运行中的代理句柄；`stop()` 终止监听任务。
pub struct CompatProxyHandle {
    pub port: u16,
    /// 生效中的启动配置（已归一化，用于判断是否需要重启）。
    config: CompatProxyConfig,
    abort: AbortHandle,
}

/// 代理启动配置：端口与上游地址。任一项变化都要重启代理，因此整体作为
/// [`CompatProxyHandle`] 的比对基准。
#[derive(Debug, Clone)]
pub(crate) struct CompatProxyConfig {
    pub port: u16,
    /// 上游 base_url（已归一化：去空白与末尾 `/`）。
    pub base_url: String,
}

impl CompatProxyConfig {
    /// 归一化构造：base_url 去空白与末尾 `/`。
    pub(crate) fn new(port: u16, base_url: &str) -> Self {
        Self {
            port,
            base_url: normalize_base_url(base_url),
        }
    }

    /// 是否与运行中的实例等价（用于「要不要重启代理」的判定）。
    fn matches(&self, other: &Self) -> bool {
        self.port == other.port && self.base_url == other.base_url
    }
}

/// 兼容代理的诊断日志句柄（复用应用会话日志；None 时不落盘）。
pub(crate) type ZenLog = Option<Arc<SessionLog>>;

impl CompatProxyHandle {
    pub fn stop(&self) {
        self.abort.abort();
    }
}

/// 代理状态（供设置页与 `compat_proxy_status` 命令展示）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct CompatProxyStatus {
    pub running: bool,
    pub port: u16,
    pub error: Option<String>,
}

impl CompatProxyStatus {
    pub fn stopped() -> Self {
        Self {
            running: false,
            port: DEFAULT_COMPAT_PROXY_PORT,
            error: None,
        }
    }
}

/// 归一化上游 base_url：去首尾空白并去掉末尾所有 `/`；空值保持为空。
/// `https://a/` 与 `https://a`、`https://a/zen/v2/` 与 `https://a/zen/v2` 因此等价，
/// 既影响翻译路由的派生，也影响「上游地址是否变化」的重启判定。
fn normalize_base_url(base_url: &str) -> String {
    base_url.trim().trim_end_matches('/').to_string()
}

/// 翻译入口路径 = 上游 base_url 的路径 + `/responses`（base_url 无路径时为 `/responses`）。
/// codex 对 provider 的 base_url 追加 `/responses`，因此本地 provider 的路径需与提供方一致。
fn responses_path(base_url: &str) -> String {
    let base = normalize_base_url(base_url);
    let path = reqwest::Url::parse(&base)
        .map(|url| url.path().trim_end_matches('/').to_string())
        .unwrap_or_default();
    format!("{path}/responses")
}

/// 在当前 tokio runtime 上启动本地代理；端口被占用时返回 Err。
pub(crate) async fn start(
    config: CompatProxyConfig,
    log: ZenLog,
    trace: TraceSink,
) -> Result<CompatProxyHandle, String> {
    let port = config.port;
    let base_url = config.base_url.clone();
    if base_url.trim().is_empty() {
        return Err("兼容代理未配置上游 base_url，无法启动".to_string());
    }
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    log_at(
        &log,
        "info",
        "compat_proxy.transport",
        &[
            ("transport", "reqwest".to_string()),
            (
                "proxy",
                if proxy_env_configured() { "on" } else { "off" }.to_string(),
            ),
        ],
    );
    let mut attempt = 0;
    let listener = loop {
        match tokio::net::TcpListener::bind(addr).await {
            Ok(listener) => break listener,
            // 同端口换上游会先停旧实例再立即绑定，旧监听可能尚未释放，短暂重试。
            Err(e) => {
                if attempt >= BIND_RETRY {
                    return Err(format!("代理端口 {port} 启动失败（可能被占用）：{e}"));
                }
                attempt += 1;
                tokio::time::sleep(BIND_RETRY_INTERVAL).await;
            }
        }
    };
    let app = Router::new().fallback(handle_any).with_state(ProxyState {
        base_url: base_url.clone(),
        client: reqwest::Client::new(),
        log,
        trace,
    });
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok(CompatProxyHandle {
        port,
        config,
        abort: task.abort_handle(),
    })
}

/// 进程是否配置了 HTTP(S) 代理环境变量（只用于日志，便于解释「为什么走了代理」）。
fn proxy_env_configured() -> bool {
    [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ]
    .iter()
    .any(|name| {
        std::env::var(name)
            .ok()
            .is_some_and(|value| !value.trim().is_empty())
    })
}

/// 按需启停代理；端口或上游地址变化时重启。
pub(crate) async fn apply(
    handle: &mut Option<CompatProxyHandle>,
    enabled: bool,
    config: CompatProxyConfig,
    log: ZenLog,
    trace: TraceSink,
) -> CompatProxyStatus {
    let port = config.port;
    // 端口与上游地址都没变（含 `https://a/` 与 `https://a` 这类等价写法）才复用现有实例。
    let unchanged = handle.as_ref().is_some_and(|h| h.config.matches(&config));
    let need_start = enabled && !unchanged;
    if !enabled || !unchanged {
        if let Some(h) = handle.take() {
            h.stop();
        }
    }
    if need_start {
        match start(config, log, trace).await {
            Ok(h) => {
                *handle = Some(h);
                CompatProxyStatus {
                    running: true,
                    port,
                    error: None,
                }
            }
            Err(e) => CompatProxyStatus {
                running: false,
                port,
                error: Some(e),
            },
        }
    } else if enabled {
        CompatProxyStatus {
            running: true,
            port,
            error: None,
        }
    } else {
        CompatProxyStatus::stopped()
    }
}

// ---------------------------------------------------------------------------
// HTTP 入口
// ---------------------------------------------------------------------------

/// 代理运行期共享状态。
#[derive(Clone)]
struct ProxyState {
    base_url: String,
    /// 复用连接池的通用上游 HTTP 客户端。
    client: reqwest::Client,
    log: ZenLog,
    /// 内容诊断日志（常开）：每次上游尝试的请求体/响应原文/收尾事件。
    trace: TraceSink,
}

/// 写一条 compat_proxy 诊断日志；句柄为 None 或写盘失败时静默忽略。
fn log_at(log: &Option<Arc<SessionLog>>, level: &str, event: &str, kv: &[(&str, String)]) {
    let Some(log) = log else { return };
    let kv: Vec<(String, String)> = kv.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
    log.write(level, None, event, &kv);
}

/// 统一入口：`POST {上游 base_url 路径}/responses` 走 Responses→Chat 翻译，其余路径/方法透传。
async fn handle_any(
    State(state): State<ProxyState>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let expected = responses_path(&state.base_url);
    if method == Method::POST && uri.path() == expected {
        return handle_translated_responses(&state, &headers, body).await;
    }
    // 客户端把 `/responses` 打到了别的路径：本地 provider 的 base_url 路径与上游不一致。
    if uri.path().ends_with("/responses") {
        log_at(
            &state.log,
            "warn",
            "compat_proxy.path_unmatched",
            &[
                ("method", method.to_string()),
                ("path", uri.path().to_string()),
                ("expected", expected),
            ],
        );
    }
    forward_passthrough(&state, method, &uri, &headers, body).await
}

/// 翻译入口：读请求体 → Responses→Chat 翻译 → 转发上游 → 回译 Responses。
async fn handle_translated_responses(
    state: &ProxyState,
    headers: &HeaderMap,
    body: Body,
) -> Response {
    let bytes = match axum::body::to_bytes(body, RESPONSES_BODY_LIMIT).await {
        Ok(bytes) => bytes,
        Err(e) => {
            return error_json(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("请求体过大或读取失败：{e}"),
            );
        }
    };
    let req: Value = match serde_json::from_slice(&bytes) {
        Ok(req) => req,
        Err(e) => {
            return error_json(StatusCode::BAD_REQUEST, format!("请求体不是合法 JSON：{e}"));
        }
    };
    // 本次入站请求的稳定标识：贯穿内容日志文件名与 session 日志行。
    let call_id = gen_id("req");
    let want_stream = req.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let model = req
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    log_at(
        &state.log,
        "info",
        "compat_proxy.request",
        &request_log_fields(&req, want_stream),
    );

    let started = Instant::now();
    let base_url = state.base_url.clone();
    let forwarded = match forward(&req, headers, want_stream, state, &call_id).await {
        Ok(forwarded) => forwarded,
        Err((status, msg)) => {
            log_at(
                &state.log,
                "warn",
                "compat_proxy.forward_error",
                &[("url", base_url), ("error", msg.clone())],
            );
            return error_json(status, msg);
        }
    };
    let status = forwarded.status;
    log_at(
        &state.log,
        "info",
        "compat_proxy.forward",
        &[
            ("url", base_url),
            ("status", status.as_u16().to_string()),
            ("elapsed_ms", started.elapsed().as_millis().to_string()),
            (
                "dropped_fields",
                if forwarded.dropped_fields.is_empty() {
                    "-".to_string()
                } else {
                    forwarded.dropped_fields.join(",")
                },
            ),
        ],
    );
    if !forwarded.dropped_fields.is_empty() {
        log_at(
            &state.log,
            "warn",
            "compat_proxy.optional_fields_dropped",
            &[
                ("fields", forwarded.dropped_fields.join(",")),
                (
                    "detail",
                    "上游指名拒绝这些可选字段，已摘除后重试一次".to_string(),
                ),
            ],
        );
    }
    match forwarded.payload {
        ForwardPayload::Text(text) => proxy_error_text(status, &text, &state.log, forwarded.trace),
        ForwardPayload::Live(resp) => {
            if !status.is_success() {
                let text = resp.text().await.unwrap_or_default();
                return proxy_error_text(status, &text, &state.log, forwarded.trace);
            }
            if want_stream {
                proxy_stream_response(state.clone(), model, resp, forwarded.shape, forwarded.trace)
                    .await
            } else {
                proxy_json_response(model, resp, forwarded.shape, &state.log, forwarded.trace).await
            }
        }
    }
}

/// `compat_proxy.request` 的诊断列（纯函数，便于单测）：体积（提示词 / 历史字符数）
/// 用于判断是否逼近上游窗口；`reasoning_effort` 记录 codex 本次实际请求的推理强度
/// （`-` 表示没请求推理），排查「思考过程为空」时先看这一格。
fn request_log_fields(req: &Value, want_stream: bool) -> Vec<(&'static str, String)> {
    let model = req
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let input_items = req
        .get("input")
        .and_then(Value::as_array)
        .map(|items| items.len())
        .unwrap_or(0);
    let tool_count = req
        .get("tools")
        .and_then(Value::as_array)
        .map(|tools| tools.len())
        .unwrap_or(0);
    let instructions_chars = req
        .get("instructions")
        .and_then(Value::as_str)
        .map(|text| text.chars().count())
        .unwrap_or(0);
    let input_chars = req
        .get("input")
        .map(|input| input.to_string().chars().count())
        .unwrap_or(0);
    let reasoning_effort = req
        .pointer("/reasoning/effort")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("-")
        .to_string();
    vec![
        ("model", model),
        ("stream", want_stream.to_string()),
        ("input_items", input_items.to_string()),
        ("instructions_chars", instructions_chars.to_string()),
        ("input_chars", input_chars.to_string()),
        ("reasoning_effort", reasoning_effort),
        ("tool_count", tool_count.to_string()),
    ]
}

// ---------------------------------------------------------------------------
// 请求侧：翻译 + 转发
// ---------------------------------------------------------------------------

/// 上游响应载体：2xx 保留可流式读取的响应；4xx 为判定可选字段兼容性
/// 读出错误体时直接携带文本，避免二次读取。
enum ForwardPayload {
    Live(reqwest::Response),
    Text(String),
}

/// 一次转发的成果。
struct Forwarded {
    status: StatusCode,
    payload: ForwardPayload,
    /// 已摘除的可选字段名（降级重试过的字段）。
    dropped_fields: Vec<&'static str>,
    /// 本次请求的工具形态（响应回译要用）。
    shape: ToolShape,
    /// 内容诊断日志句柄。
    trace: TraceCall,
}

/// 可选请求字段：取到值才加入请求体；上游指名拒绝时按需摘除后重试一次。
struct OptionalField {
    /// 写入 chat 请求体的字段名。
    key: &'static str,
    /// 上游错误体里指认该字段的关键词（小写比较）。
    needles: &'static [&'static str],
    value: Value,
}

/// 本次请求要带上的可选字段。库只翻译 Responses 的核心字段，下面这些扩展键由宿主补上，
/// 并允许上游拒绝时逐个摘除。
fn optional_fields(req: &Value) -> Vec<OptionalField> {
    let mut out: Vec<OptionalField> = Vec::new();
    if let Some(effort) = req
        .pointer("/reasoning/effort")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|effort| !effort.is_empty())
    {
        out.push(OptionalField {
            key: "reasoning_effort",
            needles: &["reasoning_effort", "reasoning effort"],
            value: json!(effort),
        });
    }
    if let Some(v) = req.get("parallel_tool_calls").filter(|v| v.is_boolean()) {
        out.push(OptionalField {
            key: "parallel_tool_calls",
            needles: &["parallel_tool_calls"],
            value: v.clone(),
        });
    }
    // 以下三个字段库会原样带出，这里只补「上游拒绝时可摘除」的重试额度。
    if let Some(v) = req
        .get("prompt_cache_key")
        .and_then(Value::as_str)
        .filter(|v| !v.trim().is_empty())
    {
        out.push(OptionalField {
            key: "prompt_cache_key",
            needles: &["prompt_cache_key"],
            value: json!(v),
        });
    }
    if let Some(v) = req
        .get("service_tier")
        .and_then(Value::as_str)
        .filter(|v| !v.trim().is_empty())
    {
        out.push(OptionalField {
            key: "service_tier",
            needles: &["service_tier"],
            value: json!(v),
        });
    }
    if let Some(choice) = tool_choice_needles(req.get("tool_choice")) {
        out.push(OptionalField {
            key: "tool_choice",
            needles: &["tool_choice"],
            value: choice,
        });
    }
    out
}

/// 兼容代理的翻译选项：保留库默认的 system 消息整理，同时关闭
/// `stream_options.include_usage` 自动注入，避免上游因不认识该字段而拒绝请求。
fn translation_options() -> TranslationOptions {
    TranslationOptions::default().with_inject_stream_options(false)
}

/// `tool_choice` 里出现（可被上游指认拒绝）时返回原值，供降级重试摘除。
fn tool_choice_needles(choice: Option<&Value>) -> Option<Value> {
    let choice = choice.filter(|v| !v.is_null())?;
    match choice {
        Value::Object(object)
            if matches!(
                object.get("type").and_then(Value::as_str),
                Some("function" | "custom" | "tool_search")
            ) =>
        {
            Some(choice.clone())
        }
        _ => None,
    }
}

/// 错误体是否指认了某个关键词（大小写不敏感）。
fn mentions_field(text: &str, needles: &[&str]) -> bool {
    let lower = text.to_ascii_lowercase();
    needles.iter().any(|needle| lower.contains(needle))
}

/// 内容日志的请求侧元信息：`Authorization` 只记 presence，任何情况下不落盘 API Key。
fn note_request_meta(
    call: &mut TraceCall,
    url: &str,
    headers: &HeaderMap,
    body: &Value,
    dropped: &[&'static str],
) {
    call.note("upstream_url", url.to_string());
    call.note(
        "authorization",
        if headers.contains_key(header::AUTHORIZATION) {
            "present"
        } else {
            "absent"
        },
    );
    call.note(
        "model",
        body.get("model")
            .and_then(Value::as_str)
            .unwrap_or("-")
            .to_string(),
    );
    call.note(
        "stream",
        body.get("stream")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            .to_string(),
    );
    call.note(
        "message_count",
        body.get("messages")
            .and_then(Value::as_array)
            .map(|m| m.len())
            .unwrap_or(0)
            .to_string(),
    );
    call.note(
        "tool_count",
        body.get("tools")
            .and_then(Value::as_array)
            .map(|t| t.len())
            .unwrap_or(0)
            .to_string(),
    );
    call.note(
        "dropped_fields",
        if dropped.is_empty() {
            "-".to_string()
        } else {
            dropped.join(",")
        },
    );
}

/// 翻译请求并转发到通用 Chat Completions 上游（含可选字段降级重试）。
/// `state` 提供上游地址、HTTP 客户端与日志；`call_id` 把本次入站请求的多次尝试
/// （内容日志）关联到同一条 session 日志。
async fn forward(
    req: &Value,
    headers: &HeaderMap,
    want_stream: bool,
    state: &ProxyState,
    call_id: &str,
) -> Result<Forwarded, (StatusCode, String)> {
    let url = format!("{}/chat/completions", state.base_url.trim_end_matches('/'));
    let optional = optional_fields(req);
    let mut dropped: Vec<&'static str> = Vec::new();
    let mut attempts = 0usize;
    // 上游尝试序号（从 1 开始，含重试），用于内容日志文件名与摘要。
    let mut attempt_no = 0usize;
    loop {
        attempt_no += 1;
        let prepared = prepare_responses(req, want_stream, translation_options())
            .map_err(|e| (StatusCode::BAD_REQUEST, format!("请求翻译失败：{e}")))?;
        if !prepared.ignored().is_empty() || !prepared.unsupported().is_empty() {
            log_at(
                &state.log,
                "info",
                "compat_proxy.degraded",
                &[
                    ("ignored", or_dash(&prepared.ignored().join(","))),
                    ("unsupported", or_dash(&prepared.unsupported().join(","))),
                ],
            );
        }
        let shape = prepared.shape().clone();
        let mut body = prepared.into_chat();
        for field in optional.iter() {
            if dropped.contains(&field.key) {
                // 库可能自己带上了同名字段（如 `reasoning.effort` → `reasoning_effort`），
                // 摘除必须落到最终请求体上，否则重试等于没改。
                if let Some(object) = body.as_object_mut() {
                    object.remove(field.key);
                }
                continue;
            }
            body[field.key] = field.value.clone();
        }
        // 内容诊断日志：先落盘本次尝试实际发出的请求体与关键元信息（不含 API Key）
        let mut call = state.trace.begin(call_id, attempt_no);
        note_request_meta(&mut call, &url, headers, &body, &dropped);
        call.write_request_json(&body);
        let resp = build_chat_request(&url, state, headers, &body)
            .send()
            .await
            .map_err(|e| (StatusCode::BAD_GATEWAY, format!("上游请求失败：{e}")))?;
        let status = resp.status();
        call.note("upstream_status", status.as_u16().to_string());
        // 4xx 且还有重试额度时按需修复后重发（最多 FORWARD_MAX_ATTEMPTS 次请求）：
        // 可选字段被指名拒绝 → 摘掉重试；没命中（如纯参数校验失败）则直接返回上游错误，
        // 避免反复发请求。
        if attempts + 1 < FORWARD_MAX_ATTEMPTS && status.is_client_error() {
            attempts += 1;
            let text = resp.text().await.unwrap_or_default();
            log_at(
                &state.log,
                "warn",
                "compat_proxy.forward_attempt",
                &[
                    ("attempt", attempts.to_string()),
                    ("status", status.as_u16().to_string()),
                    ("detail", truncate_chars(&text, 200)),
                ],
            );
            let hit: Vec<&'static str> = optional
                .iter()
                .filter(|field| {
                    !dropped.contains(&field.key) && mentions_field(&text, field.needles)
                })
                .map(|field| field.key)
                .collect();
            if hit.is_empty() {
                return Ok(Forwarded {
                    status,
                    payload: ForwardPayload::Text(text),
                    dropped_fields: Vec::new(),
                    shape,
                    trace: call,
                });
            }
            // 内容诊断日志：只对**确实会重试**的尝试落错误原文与重试标记
            // （不可重试时错误体由 proxy_error_text 落盘，避免同一份写两次）
            call.note("retried", "true");
            call.write_response_text("response.txt", &text);
            call.finish();
            dropped.extend(hit);
            continue;
        }
        return Ok(Forwarded {
            status,
            payload: ForwardPayload::Live(resp),
            dropped_fields: dropped,
            shape,
            trace: call,
        });
    }
}

/// 构造发往上游的 chat/completions 请求：透传入站 Authorization，不生成客户端身份头。
fn build_chat_request(
    url: &str,
    state: &ProxyState,
    headers: &HeaderMap,
    body: &Value,
) -> reqwest::RequestBuilder {
    let mut rq = state.client.post(url).json(body);
    for (name, value) in forwarded_request_headers(headers).iter() {
        rq = rq.header(name.clone(), value.clone());
    }
    rq
}

// ---------------------------------------------------------------------------
// 响应侧：Chat Completions → Responses
// ---------------------------------------------------------------------------

/// 非流式：把 chat.completion JSON 回译为 responses 对象。
async fn proxy_json_response(
    model: String,
    resp: reqwest::Response,
    shape: ToolShape,
    log: &ZenLog,
    mut call: TraceCall,
) -> Response {
    let status = resp.status();
    let text = match resp.text().await {
        Ok(t) => t,
        Err(e) => {
            call.note("read_error", e.to_string());
            call.note("suspicious", "upstream_read_error");
            call.finish();
            return error_json(StatusCode::BAD_GATEWAY, format!("读取上游响应失败：{e}"));
        }
    };
    // 内容诊断日志：上游整份响应原文
    call.write_response_text("response.json", &text);
    let Ok(chat) = serde_json::from_str::<Value>(&text) else {
        let detail = format!("上游响应不是合法 JSON：{}", truncate_chars(&text, 200));
        log_at(
            log,
            "warn",
            "compat_proxy.response_parse_error",
            &[("detail", detail.clone())],
        );
        call.note("suspicious", "response_parse_error");
        call.finish();
        return error_json(StatusCode::BAD_GATEWAY, detail);
    };
    let out = match chat_to_responses(&chat, &model, &shape) {
        Ok(out) => out,
        Err(e) => {
            log_at(
                log,
                "warn",
                "compat_proxy.malformed_tool_call",
                &[("reason", e.to_string())],
            );
            call.note("suspicious", "malformed_tool_call");
            call.note("failure_detail", e.to_string());
            call.finish();
            return error_json(StatusCode::BAD_GATEWAY, e.to_string());
        }
    };
    note_chat_result(&mut call, &chat);
    if let Some(usage) = chat.get("usage").filter(|v| !v.is_null()) {
        log_at(
            log,
            "info",
            "compat_proxy.usage",
            &[("detail", truncate_chars(&usage.to_string(), 300))],
        );
    }
    let body = serde_json::to_string(&out).unwrap_or_else(|_| "{}".into());
    log_at(
        log,
        "info",
        "compat_proxy.response",
        &[
            ("status", status.as_u16().to_string()),
            ("event_bytes", body.len().to_string()),
        ],
    );
    call.note("translated_response", body.clone());
    call.finish();
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap_or_else(|_| error_json(StatusCode::INTERNAL_SERVER_ERROR, "响应构造失败".into()))
}

/// 汇总非流式 chat 响应的关键事实，并写入可疑结束标记。
fn note_chat_result(call: &mut TraceCall, chat: &Value) {
    let choice = chat
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first());
    let finish_reason = choice
        .and_then(|c| c.get("finish_reason"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let message = choice.and_then(|c| c.get("message"));
    let text_chars = message
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)
        .map(|t| t.chars().count())
        .unwrap_or(0);
    let reasoning_chars = ["reasoning_content", "reasoning"]
        .iter()
        .find_map(|key| {
            message
                .and_then(|m| m.get(*key))
                .and_then(Value::as_str)
                .map(|t| t.chars().count())
        })
        .unwrap_or(0);
    let call_count = message
        .and_then(|m| m.get("tool_calls"))
        .and_then(Value::as_array)
        .map(|calls| calls.len())
        .unwrap_or(0);
    let usage = chat.get("usage").filter(|v| !v.is_null());
    call.note("finish_reason", finish_reason.clone().unwrap_or_default());
    call.note("text_chars", text_chars.to_string());
    call.note("reasoning_chars", reasoning_chars.to_string());
    call.note("call_count", call_count.to_string());
    call.note("usage", if usage.is_some() { "present" } else { "none" });
    if let Some(usage) = usage {
        call.note("usage_raw", truncate_chars(&usage.to_string(), 300));
    }
    let flags = suspicious_flags(&SuspiciousFacts {
        finish_reason: finish_reason.as_deref(),
        text_chars,
        reasoning_chars,
        call_count,
        failed: false,
        usage_present: usage.is_some(),
        usage_timeout: false,
        upstream_http_error: false,
    });
    call.note("suspicious", flags_field(&flags));
}

/// 流式：把上游 chat SSE 逐行喂给 [`ResponsesStream`]，把产出的事件原样下发给 codex。
async fn proxy_stream_response(
    state: ProxyState,
    model: String,
    resp: reqwest::Response,
    shape: ToolShape,
    call: TraceCall,
) -> Response {
    let (tx, rx) = tokio::sync::mpsc::channel::<Vec<u8>>(32);
    tokio::spawn(async move {
        run_stream_task(state, model, resp, shape, call, tx).await;
    });
    let body = stream::unfold(rx, |mut rx| async move {
        rx.recv()
            .await
            .map(|item| (Ok::<_, std::convert::Infallible>(item), rx))
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header("Cache-Control", "no-cache")
        .body(Body::from_stream(body))
        .unwrap_or_else(|_| error_json(StatusCode::INTERNAL_SERVER_ERROR, "响应构造失败".into()))
}

/// 读一轮上游 SSE → 翻译成 Responses 事件 → 统一收尾。
///
/// 上游 `error` / 读取中断 → `response.failed`；`finish_reason=length` → `response.incomplete`；
/// 其余正常结束（含缺 `[DONE]` 的兼容实现）→ `response.completed`。
async fn run_stream_task(
    state: ProxyState,
    model: String,
    resp: reqwest::Response,
    shape: ToolShape,
    mut call: TraceCall,
    tx: tokio::sync::mpsc::Sender<Vec<u8>>,
) {
    let log = state.log.clone();
    let mut st = ResponsesStream::with_shape(gen_id("resp"), model, shape);
    let mut bytes = resp.bytes_stream();
    let mut buf: Vec<u8> = Vec::new();
    let mut finish_deadline: Option<Instant> = None;
    let mut finish_reason: Option<String> = None;
    let mut usage: Option<Value> = None;
    let mut usage_timeout = false;
    let mut read_error: Option<String> = None;
    let mut failure: Option<StreamFailure> = None;
    let mut stats = StreamStats::default();
    let mut saw_done = false;

    loop {
        // finish_reason 之后还要再等尾部分片（usage 常放在最后一个独立分片里）；
        // 最多等 USAGE_GRACE，避免上游不关连接把回合挂住。
        let next = if finish_reason.is_some() {
            let deadline = *finish_deadline.get_or_insert_with(|| Instant::now() + USAGE_GRACE);
            match tokio::time::timeout(
                deadline.saturating_duration_since(Instant::now()),
                bytes.next(),
            )
            .await
            {
                Ok(item) => item,
                Err(_) => {
                    log_at(
                        &log,
                        "warn",
                        "compat_proxy.usage_timeout",
                        &[(
                            "detail",
                            "finish_reason 后未再收到分片，按现状收尾".to_string(),
                        )],
                    );
                    usage_timeout = true;
                    break;
                }
            }
        } else {
            bytes.next().await
        };
        match next {
            Some(Ok(chunk)) => {
                buf.extend_from_slice(&chunk);
                while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = buf.drain(..=pos).collect();
                    let line = String::from_utf8_lossy(&line);
                    let line = line.trim_end();
                    // 内容诊断日志：上游分行原样落盘（含非 data 行）
                    call.write_response_line(line);
                    if line.is_empty() || !line.starts_with("data:") {
                        continue;
                    }
                    let payload = line["data:".len()..].trim();
                    if payload == "[DONE]" {
                        log_at(&log, "info", "compat_proxy.stream_done", &[]);
                        saw_done = true;
                        break;
                    }
                    let Ok(chunk) = serde_json::from_str::<Value>(payload) else {
                        continue;
                    };
                    // 上游随流下发 error：立即停止读取，按失败收尾
                    if chunk.get("error").is_some_and(|v| !v.is_null()) {
                        failure = Some(StreamFailure {
                            code: CODE_UPSTREAM_STREAM_ERROR.to_string(),
                            message: "上游随流下发错误，本轮未正常结束；请重试".to_string(),
                            detail: truncate_chars(&chunk["error"].to_string(), 200),
                        });
                    }
                    if let Some(reason) = chunk
                        .pointer("/choices/0/finish_reason")
                        .and_then(Value::as_str)
                        .filter(|reason| !reason.is_empty())
                    {
                        finish_reason = Some(reason.to_string());
                    }
                    if let Some(value) = chunk.get("usage").filter(|v| !v.is_null()) {
                        usage = Some(value.clone());
                    }
                    stats.observe(&chunk);
                    let events = st.push(&chunk);
                    if !events.is_empty() && tx.send(concat(&events)).await.is_err() {
                        return;
                    }
                    if failure.is_some() {
                        break;
                    }
                }
                if saw_done || failure.is_some() {
                    break;
                }
            }
            Some(Err(e)) => {
                // 上游读取出错：按失败收尾（否则回合会静默结束）
                read_error = Some(e.to_string());
                failure.get_or_insert_with(|| StreamFailure {
                    code: CODE_UPSTREAM_STREAM_ERROR.to_string(),
                    message: "上游连接中断，本轮未正常结束；请重试".to_string(),
                    detail: "上游读取出错（连接中断或超时）".to_string(),
                });
                break;
            }
            None => {
                if !saw_done {
                    log_at(
                        &log,
                        "info",
                        "compat_proxy.stream_end",
                        &[("detail", "上游未发送 [DONE]，按现状收尾".to_string())],
                    );
                }
                break;
            }
        }
    }

    // 失败：让库按上游错误收尾（`response.failed`）
    let failed = failure.is_some();
    let terminal = match failure.take() {
        Some(f) => {
            log_at(
                &log,
                "warn",
                "compat_proxy.stream_error",
                &[("code", f.code.clone()), ("detail", f.detail.clone())],
            );
            call.note("failure_code", f.code.clone());
            call.note("failure_detail", f.detail);
            st.fail(f.code, f.message)
        }
        None => st.finish(),
    };
    if let Some(f) = read_error {
        call.note("read_error", f);
    }
    if !terminal.is_empty() && tx.send(concat(&terminal)).await.is_err() {
        return;
    }

    if let Some(usage) = usage.as_ref() {
        log_at(
            &log,
            "info",
            "compat_proxy.usage",
            &[("detail", truncate_chars(&usage.to_string(), 300))],
        );
    }
    let flags = suspicious_flags(&SuspiciousFacts {
        finish_reason: finish_reason.as_deref(),
        text_chars: stats.text_chars,
        reasoning_chars: stats.reasoning_chars,
        call_count: stats.call_count,
        failed,
        usage_present: usage.is_some(),
        usage_timeout,
        upstream_http_error: false,
    });
    let suspicious = flags_field(&flags);
    let finish = finish_reason.clone().unwrap_or_default();
    call.note("finish_reason", finish.clone());
    call.note("reasoning_chars", stats.reasoning_chars.to_string());
    call.note("text_chars", stats.text_chars.to_string());
    call.note("call_count", stats.call_count.to_string());
    call.note("failed", failed.to_string());
    if let Some(usage) = usage.as_ref() {
        call.note("usage_raw", truncate_chars(&usage.to_string(), 300));
    }
    call.note("usage", if usage.is_some() { "present" } else { "none" });
    call.note("suspicious", suspicious.clone());
    call.finish();

    log_at(
        &log,
        "info",
        "compat_proxy.stream_summary",
        &[
            ("finish_reason", finish),
            ("reasoning_chars", stats.reasoning_chars.to_string()),
            ("text_chars", stats.text_chars.to_string()),
            ("call_count", stats.call_count.to_string()),
            ("failed", failed.to_string()),
            (
                "usage",
                if usage.is_some() { "present" } else { "none" }.to_string(),
            ),
            ("suspicious", suspicious),
        ],
    );
}

/// 上游流式错误与失败原因（写进 `response.failed`）。
struct StreamFailure {
    code: String,
    message: String,
    detail: String,
}

/// 一次流式响应的累计事实（只服务日志与可疑标记）。
#[derive(Default)]
struct StreamStats {
    text_chars: usize,
    reasoning_chars: usize,
    call_count: usize,
}

impl StreamStats {
    /// 累加一个上游 chat 分片里的文本/推理/工具调用量。
    fn observe(&mut self, chunk: &Value) {
        let Some(delta) = chunk.pointer("/choices/0/delta") else {
            return;
        };
        self.text_chars += delta
            .get("content")
            .and_then(Value::as_str)
            .map(|text| text.chars().count())
            .unwrap_or(0);
        self.reasoning_chars += ["reasoning_content", "reasoning"]
            .iter()
            .find_map(|key| delta.get(*key).and_then(Value::as_str))
            .map(|text| text.chars().count())
            .unwrap_or(0);
        self.call_count += delta
            .get("tool_calls")
            .and_then(Value::as_array)
            .map(|calls| calls.len())
            .unwrap_or(0);
    }
}

/// 把库产出的事件拼接成一次下发（减少通道往返）。
fn concat(events: &[bytes::Bytes]) -> Vec<u8> {
    let mut out = Vec::new();
    for event in events {
        out.extend_from_slice(event);
    }
    out
}

// ---------------------------------------------------------------------------
// 可疑结束标记
// ---------------------------------------------------------------------------

/// 可疑结束判定的输入事实（纯数据结构，便于单测）。
#[derive(Default)]
struct SuspiciousFacts<'a> {
    finish_reason: Option<&'a str>,
    text_chars: usize,
    reasoning_chars: usize,
    call_count: usize,
    failed: bool,
    usage_present: bool,
    usage_timeout: bool,
    upstream_http_error: bool,
}

/// 启发式「可疑结束」标记（纯函数）：命中多项时按固定顺序返回，未命中返回空。
/// 目的只是让「回合提前结束（任务未完成）」这类偶发问题能一眼筛出来，
/// 判定本身不改变任何行为。
fn suspicious_flags(facts: &SuspiciousFacts<'_>) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    if facts.upstream_http_error {
        out.push("upstream_http_error");
    }
    if facts.failed {
        out.push("failed");
    }
    if facts.finish_reason == Some("length") {
        out.push("truncated");
    }
    if facts.finish_reason.is_none_or(|reason| reason.is_empty()) {
        out.push("finish_reason_missing");
    }
    if facts.finish_reason == Some("stop") && facts.call_count == 0 {
        if facts.text_chars == 0 && facts.reasoning_chars == 0 {
            out.push("stop_without_output");
        } else {
            out.push("stop_without_tool_call");
        }
    }
    if !facts.usage_present {
        out.push("usage_missing");
    }
    if facts.usage_timeout {
        out.push("usage_timeout");
    }
    out
}

/// 标记列表 → 日志字段值（无标记记 `-`）。
fn flags_field(flags: &[&'static str]) -> String {
    if flags.is_empty() {
        "-".to_string()
    } else {
        flags.join(",")
    }
}

// ---------------------------------------------------------------------------
// 透传（`/responses` 之外的路径/方法）
// ---------------------------------------------------------------------------

/// 透传核心：构造上游 URL、转发请求并流式回传响应。
/// 只替换 host，路径与 query 原样发出——本地 provider 的 base_url 路径需与提供方一致。
async fn forward_passthrough(
    state: &ProxyState,
    method: Method,
    uri: &Uri,
    headers: &HeaderMap,
    body: Body,
) -> Response {
    let url = match passthrough_url(&state.base_url, uri) {
        Ok(url) => url,
        Err(e) => {
            log_passthrough(state, &method, uri.path(), "error");
            return error_json(StatusCode::BAD_GATEWAY, e);
        }
    };
    let mut rq = state
        .client
        .request(to_reqwest_method(&method), url)
        .headers(forwarded_request_headers(headers));
    if method_has_body(&method) {
        rq = rq.body(reqwest::Body::wrap_stream(body.into_data_stream()));
    }
    match rq.send().await {
        Ok(resp) => {
            let status = resp.status();
            log_passthrough(state, &method, uri.path(), &status.as_u16().to_string());
            passthrough_response(resp).await
        }
        Err(e) => {
            log_passthrough(state, &method, uri.path(), "error");
            error_json(StatusCode::BAD_GATEWAY, format!("上游请求失败：{e}"))
        }
    }
}

/// 透传日志：2xx 记 info、其余记 warn，配合 `compat_proxy.path_unmatched` 判断请求走了哪条分支。
fn log_passthrough(state: &ProxyState, method: &Method, path: &str, status: &str) {
    let level = if status.starts_with('2') {
        "info"
    } else {
        "warn"
    };
    log_at(
        &state.log,
        level,
        "compat_proxy.passthrough",
        &[
            ("method", method.to_string()),
            ("path", path.to_string()),
            ("status", status.to_string()),
        ],
    );
}

/// 透传目标 URL：scheme/host/port 取自 base_url，入站 path 与 query 原样发出（零路径转换）。
fn passthrough_url(base_url: &str, uri: &Uri) -> Result<reqwest::Url, String> {
    let mut url = reqwest::Url::parse(&normalize_base_url(base_url))
        .map_err(|e| format!("兼容代理转发地址无效: {e}"))?;
    url.set_path(uri.path());
    url.set_query(uri.query());
    url.set_fragment(None);
    Ok(url)
}

/// 构造转发给上游的请求头：保留入站头并剔除逐跳头。
fn forwarded_request_headers(headers: &HeaderMap) -> HeaderMap {
    let mut out = headers.clone();
    for name in HOP_BY_HOP_HEADERS {
        out.remove(name);
    }
    out.remove(header::HOST);
    out.remove(header::CONTENT_LENGTH);
    out
}

/// 构造回传给客户端的响应头：剔除逐跳头与长度头，保留内容类型/缓存等。
fn forwarded_response_headers(headers: &HeaderMap) -> HeaderMap {
    let mut out = headers.clone();
    for name in HOP_BY_HOP_HEADERS {
        out.remove(name);
    }
    out.remove(header::CONTENT_LENGTH);
    out
}

fn method_has_body(method: &Method) -> bool {
    method != Method::GET && method != Method::HEAD && method != Method::OPTIONS
}

fn to_reqwest_method(method: &Method) -> reqwest::Method {
    reqwest::Method::from_bytes(method.as_str().as_bytes()).unwrap_or(reqwest::Method::GET)
}

async fn passthrough_response(resp: reqwest::Response) -> Response {
    let status = resp.status();
    let headers = forwarded_response_headers(resp.headers());
    let stream = resp
        .bytes_stream()
        .map(|chunk| chunk.map_err(std::io::Error::other));
    let mut builder = Response::builder().status(status);
    for (name, value) in headers.iter() {
        builder = builder.header(name.clone(), value.clone());
    }
    builder
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| error_json(StatusCode::INTERNAL_SERVER_ERROR, "响应构造失败".into()))
}

// ---------------------------------------------------------------------------
// 通用错误 / 工具函数
// ---------------------------------------------------------------------------

/// 把上游错误体原样回给客户端（非 JSON 时包成 `{"error":{…}}`），同时落诊断日志。
fn proxy_error_text(
    status: StatusCode,
    text: &str,
    log: &Option<Arc<SessionLog>>,
    mut call: TraceCall,
) -> Response {
    log_at(
        log,
        "warn",
        "compat_proxy.upstream_error",
        &[
            ("status", status.as_u16().to_string()),
            ("detail", truncate_chars(text, 200)),
        ],
    );
    // 内容诊断日志：非 2xx 原文全文 + 可疑标记
    call.note("upstream_status", status.as_u16().to_string());
    call.write_response_text("response.txt", text);
    let flags = suspicious_flags(&SuspiciousFacts {
        upstream_http_error: !status.is_success(),
        ..SuspiciousFacts::default()
    });
    call.note("suspicious", flags_field(&flags));
    call.finish();
    let body = serde_json::from_str::<Value>(text).unwrap_or_else(
        |_| json!({ "error": { "message": truncate_chars(text, 400), "type": "upstream_error" } }),
    );
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_string(&body).unwrap_or_else(|_| "{}".into()),
        ))
        .unwrap_or_else(|_| error_json(StatusCode::INTERNAL_SERVER_ERROR, "响应构造失败".into()))
}

fn error_json(status: StatusCode, msg: String) -> Response {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_string(
                &json!({ "error": { "message": msg, "type": "compat_proxy_error" } }),
            )
            .unwrap_or_else(|_| "{}".into()),
        ))
        .unwrap_or_else(|_| Response::new(Body::from("{}")))
}

/// 截断到 `max_chars` 个字符（超出追加省略号）。
fn truncate_chars(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_string();
    }
    value.chars().take(max_chars).collect::<String>() + "…"
}

/// 空串 → `-`（日志列取值）。
fn or_dash(value: &str) -> String {
    if value.is_empty() {
        "-".to_string()
    } else {
        value.to_string()
    }
}

/// 当前 Unix 纳秒时间戳（用于本地生成请求 id）。
fn unix_now_nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

/// 本地生成的请求/事件 id：时间戳 + 进程内自增，跨进程不重复、同进程稳定递增。
fn gen_id(prefix: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}_{}_{n:x}", unix_now_nanos())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod integration_tests;

#[cfg(test)]
mod test_support;
