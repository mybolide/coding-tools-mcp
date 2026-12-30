use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use axum::extract::{Form, Query, State};
use axum::http::{
    header::{ACCEPT, ALLOW, CACHE_CONTROL},
    HeaderMap, HeaderName, HeaderValue, StatusCode,
};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use tokio::sync::oneshot;
use tower_http::cors::CorsLayer;

use crate::audit::request_context_from_headers;
use crate::auth::{
    authorization_server_metadata_for_mode, authorize_get, authorize_post, external_base_url,
    protected_resource_metadata, token_exchange, verify_bearer_header, verify_oauth_bearer_header,
    AuthorizeForm, AuthorizeParams, OAuthRuntime, OAuthTokenAuthMode, TokenForm,
};
use crate::mcp::server::{handle_request_with_context, new_state, SharedState};
use crate::mcp::upstream::UpstreamMcpManager;
use crate::secret::SecretStore;
use crate::tools::policy::PolicySettings;
use crate::tools::Workspace;
use crate::tunnel::append_profile_log;
use crate::workspace::{AuthConfig, RuntimeConfig};

pub type ShutdownSender = oneshot::Sender<()>;

#[derive(Clone)]
struct ListenerState {
    mcp: SharedState,
    auth: AuthConfig,
    workspace_id: String,
    workspace_path: String,
    bind_port: u16,
    configured_public_url: String,
    bearer_token: Option<String>,
    oauth: Option<Arc<OAuthRuntime>>,
    oauth_client_secret: Option<String>,
    http_session_id: String,
}

#[allow(clippy::too_many_arguments)]
pub fn spawn_listener(
    port: u16,
    workspace_path: PathBuf,
    workspace_id: String,
    auth: AuthConfig,
    public_base_url: String,
    oauth_client_secret: Option<String>,
    oauth_password: Option<String>,
    oauth_token_secret: Option<String>,
    runtime: RuntimeConfig,
    upstream: Arc<UpstreamMcpManager>,
) -> Result<(ShutdownSender, tauri::async_runtime::JoinHandle<()>), String> {
    let workspace_display = workspace_path.display().to_string();
    let workspace = Workspace::new(workspace_path).map_err(|e| e.message())?;
    if crate::tools::registry::normalize_tool_profile(&runtime.tool_profile) == "read-only"
        && !upstream.public_tools().is_empty()
    {
        return Err(
            "只读工具档位不能公开本地 MCP 工具；请切换到核心或完整工具档位后再启动".to_string(),
        );
    }
    // Bind before starting local children. A port collision must not leave an
    // upstream process running after this MCP start attempt failed.
    let listener = bind_listener(port)?;
    let policy = PolicySettings::from_runtime(&runtime);
    // 监听器创建 SharedState 时注入稳定 workspace_id；服务端后续只持有共享 Context，无法再从
    // 单条 JSON-RPC 请求可靠恢复工作区归属。
    let mcp = new_state(
        workspace,
        workspace_id.clone(),
        auth.clone(),
        policy,
        runtime.tool_profile.clone(),
        runtime.permission_mode.clone(),
        upstream,
    );
    let bearer_token = if auth.bearer_enabled() {
        let key = "bearer_token";
        if auth.use_shared_secrets {
            SecretStore::get_shared(key).map_err(|e| e.to_string())?
        } else {
            SecretStore::get(&workspace_id, key).map_err(|e| e.to_string())?
        }
    } else {
        None
    };
    let configured_public_url = public_base_url.trim().to_string();
    let oauth = if auth.oauth_enabled() {
        let password = oauth_password.unwrap_or_default();
        let token_secret = oauth_token_secret.unwrap_or_default();
        let oauth_base = external_base_url(&HeaderMap::new(), port, &configured_public_url);
        let token_auth_mode = OAuthTokenAuthMode::from_config(&auth.oauth_token_auth_method);
        Some(Arc::new(
            OAuthRuntime::new(
                oauth_base,
                auth.oauth_client_id.clone(),
                oauth_client_secret.clone(),
                password,
                token_secret,
            )
            .with_token_auth_mode(token_auth_mode),
        ))
    } else {
        None
    };
    let state = ListenerState {
        mcp,
        auth,
        workspace_id,
        workspace_path: workspace_display,
        bind_port: port,
        configured_public_url,
        bearer_token,
        oauth,
        oauth_client_secret,
        http_session_id: uuid::Uuid::new_v4().simple().to_string(),
    };
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let profile_id = state.workspace_id.clone();
    let handle = tauri::async_runtime::spawn(async move {
        let result = serve(listener, port, state, shutdown_rx).await;
        if let Err(err) = &result {
            append_profile_log(
                &profile_id,
                "stderr.log",
                &format!("[mcp] listener stopped: {err}"),
            );
            eprintln!("mcp listener stopped: {err}");
        } else {
            append_profile_log(&profile_id, "stderr.log", "[mcp] listener stopped");
        }
    });
    Ok((shutdown_tx, handle))
}

async fn serve(
    listener: tokio::net::TcpListener,
    port: u16,
    state: ListenerState,
    shutdown: oneshot::Receiver<()>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let profile_id = state.workspace_id.clone();
    let upstream = state.mcp.upstream.clone();
    // access 中间件包在完整 MCP Router 外层，统一记录协议、OAuth、discovery 与 404；"mcp"
    // 分区避免和同工作区 Actions 日志混写。
    let access_log_state =
        crate::access_log::AccessLogState::new(profile_id.clone(), "mcp", state.mcp.audit_store());
    let app = Router::new()
        .route("/mcp", get(mcp_get).post(mcp_post))
        .route("/.well-known/mcp.json", get(mcp_well_known_discovery))
        .route(
            "/.well-known/mcp/server-card.json",
            get(mcp_well_known_discovery),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(oauth_authorization_server_metadata),
        )
        .route(
            "/.well-known/oauth-protected-resource",
            get(oauth_protected_resource_metadata),
        )
        .route(
            "/oauth/authorize",
            get(oauth_authorize_get).post(oauth_authorize_post),
        )
        .route("/oauth/token", post(oauth_token_post))
        .with_state(state)
        .layer(CorsLayer::permissive())
        .layer(middleware::from_fn_with_state(
            access_log_state,
            crate::access_log::middleware,
        ));

    append_profile_log(
        &profile_id,
        "stdout.log",
        &format!("[mcp] listening on http://127.0.0.1:{port}/mcp"),
    );
    let result = axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = shutdown.await;
        })
        .await;
    upstream.shutdown().await;
    result?;
    Ok(())
}

fn bind_listener(port: u16) -> Result<tokio::net::TcpListener, String> {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let listener = std::net::TcpListener::bind(addr)
        .map_err(|err| format!("MCP 本地端口 {port} 绑定失败: {err}"))?;
    listener
        .set_nonblocking(true)
        .map_err(|err| format!("MCP 本地端口 {port} 设置非阻塞失败: {err}"))?;
    tokio::net::TcpListener::from_std(listener)
        .map_err(|err| format!("MCP 本地监听器初始化失败: {err}"))
}

fn attach_mcp_session_header(mut response: Response, session_id: &str) -> Response {
    if let Ok(value) = HeaderValue::from_str(session_id) {
        response
            .headers_mut()
            .insert(HeaderName::from_static("mcp-session-id"), value);
    }
    response
}

fn accepts_only_event_stream(headers: &HeaderMap) -> bool {
    let Some(raw) = headers.get(ACCEPT).and_then(|value| value.to_str().ok()) else {
        return false;
    };
    let lower = raw.to_ascii_lowercase();
    lower.contains("text/event-stream")
        && !lower.contains("application/json")
        && !lower.contains("*/*")
}

async fn mcp_get(State(state): State<ListenerState>, headers: HeaderMap) -> Response {
    if accepts_only_event_stream(&headers) {
        if let Some(response) = require_mcp_auth(&state, &headers) {
            return attach_mcp_session_header(response, &state.http_session_id);
        }
        let response = (
            StatusCode::METHOD_NOT_ALLOWED,
            [(ALLOW, "GET, POST, OPTIONS"), (CACHE_CONTROL, "no-store")],
        )
            .into_response();
        return attach_mcp_session_header(response, &state.http_session_id);
    }
    attach_mcp_session_header(mcp_discovery().await, &state.http_session_id)
}

async fn mcp_well_known_discovery(State(state): State<ListenerState>) -> Response {
    attach_mcp_session_header(mcp_discovery().await, &state.http_session_id)
}

async fn mcp_discovery() -> Response {
    ([(CACHE_CONTROL, "no-store")], Json(mcp_discovery_payload())).into_response()
}

fn mcp_discovery_payload() -> Value {
    json!({
        "name": "coding-tools-mcp",
        "version": env!("CARGO_PKG_VERSION"),
        "protocolVersion": "2025-06-18"
    })
}

fn resolve_oauth_base(state: &ListenerState, headers: &HeaderMap) -> String {
    external_base_url(headers, state.bind_port, &state.configured_public_url)
}

async fn mcp_post(
    State(state): State<ListenerState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Some(response) = require_mcp_auth(&state, &headers) {
        return attach_mcp_session_header(response, &state.http_session_id);
    }
    let method = body
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or(if body.is_array() { "batch" } else { "" })
        .to_string();
    let request_id = body.get("id").cloned().unwrap_or(Value::Null);
    let tool_name = body
        .get("params")
        .and_then(|params| params.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let is_upstream_tool = state.mcp.upstream.owns_tool(&tool_name);
    let started_at = Instant::now();
    // 在 body 移入 blocking 执行前提取 headers 与 JSON-RPC id，使服务端审计获得完整请求上下文；
    // id 只做协议关联，记录唯一性仍由审计 UUID 保证。
    let request_context = request_context_from_headers(
        &headers,
        "mcp",
        Some(method.clone()),
        body.get("id").and_then(crate::audit::request_id_from_value),
        Some("/mcp".into()),
    );
    append_profile_log(
        &state.workspace_id,
        "mcp-requests.log",
        &format!(
            "[rpc] request id={} method={} tool={}",
            request_id, method, tool_name
        ),
    );

    let mcp = state.mcp.clone();
    let profile_id = state.workspace_id.clone();
    let session_id = state.http_session_id.clone();
    let result = tokio::task::spawn_blocking(move || {
        handle_request_with_context(&mcp, &body, &request_context)
    })
    .await;
    match result {
        Ok(response) => {
            append_profile_log(
                &profile_id,
                "mcp-requests.log",
                &format!(
                    "[rpc] completed id={} method={} tool={}",
                    request_id, method, tool_name
                ),
            );
            if response.is_null() {
                let accepted =
                    (StatusCode::ACCEPTED, [(CACHE_CONTROL, "no-store")]).into_response();
                return attach_mcp_session_header(accepted, &session_id);
            }
            if tool_name == "exec_command" || tool_name == "exec_health_check" {
                let structured = response
                    .get("result")
                    .and_then(|result| result.get("structuredContent"));
                let status = structured
                    .and_then(|value| value.get("status"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let termination_reason = structured
                    .and_then(|value| value.get("termination_reason"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let exit_code = structured
                    .and_then(|value| value.get("exit_code"))
                    .map(Value::to_string)
                    .unwrap_or_default();
                let is_error = response
                    .get("result")
                    .and_then(|result| result.get("isError"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                append_profile_log(
                    &profile_id,
                    "mcp-requests.log",
                    &format!(
                        "[exec] id={} tool={} is_error={} status={} termination_reason={} exit_code={}",
                        request_id, tool_name, is_error, status, termination_reason, exit_code
                    ),
                );
            }
            if is_upstream_tool {
                let is_error = response
                    .get("result")
                    .and_then(|result| result.get("isError"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                append_profile_log(
                    &profile_id,
                    "mcp-requests.log",
                    &format!(
                        "[upstream] completed id={} tool={} is_error={} duration_ms={}",
                        request_id,
                        tool_name,
                        is_error,
                        started_at.elapsed().as_millis()
                    ),
                );
            }
            attach_mcp_session_header(Json(response).into_response(), &session_id)
        }
        Err(error) => {
            append_profile_log(
                &profile_id,
                "mcp-requests.log",
                &format!(
                    "[rpc] worker_failed id={} method={} tool={} error={error}",
                    request_id, method, tool_name
                ),
            );
            if is_upstream_tool {
                append_profile_log(
                    &profile_id,
                    "mcp-requests.log",
                    &format!(
                        "[upstream] failed id={} tool={} duration_ms={}",
                        request_id,
                        tool_name,
                        started_at.elapsed().as_millis()
                    ),
                );
            }
            let failed = Json(json!({
                "jsonrpc": "2.0",
                "id": request_id,
                "error": {
                    "code": -32603,
                    "message": "Exec RPC worker failed",
                    "data": {
                        "stage": "rpc_worker",
                        "reason": "worker_failed",
                        "retryable": true,
                        "suggestion": "重试请求或重启 MCP 运行时"
                    }
                }
            }))
            .into_response();
            attach_mcp_session_header(failed, &session_id)
        }
    }
}

fn require_mcp_auth(state: &ListenerState, headers: &HeaderMap) -> Option<Response> {
    if state.auth.bearer_enabled() {
        let expected = state.bearer_token.as_deref().unwrap_or("");
        return verify_bearer_header(headers, expected);
    }
    if state.auth.oauth_enabled() {
        if let Some(oauth) = state.oauth.as_ref() {
            let server_url = resolve_oauth_base(state, headers);
            return verify_oauth_bearer_header(headers, oauth, &server_url);
        }
    }
    None
}

async fn oauth_authorization_server_metadata(
    State(state): State<ListenerState>,
    headers: HeaderMap,
) -> Response {
    if !state.auth.oauth_enabled() {
        return oauth_not_configured();
    }
    let base = resolve_oauth_base(&state, &headers);
    let mode = OAuthTokenAuthMode::from_config(&state.auth.oauth_token_auth_method);
    Json(authorization_server_metadata_for_mode(
        &base,
        state.oauth_client_secret.as_deref(),
        mode,
    ))
    .into_response()
}

async fn oauth_protected_resource_metadata(
    State(state): State<ListenerState>,
    headers: HeaderMap,
) -> Response {
    if !state.auth.oauth_enabled() {
        return oauth_not_configured();
    }
    Json(protected_resource_metadata(&resolve_oauth_base(
        &state, &headers,
    )))
    .into_response()
}

async fn oauth_authorize_get(
    State(state): State<ListenerState>,
    Query(params): Query<AuthorizeParams>,
) -> Response {
    let Some(oauth) = state.oauth.as_ref() else {
        return oauth_not_configured();
    };
    authorize_get(oauth, params, Some(state.workspace_path.as_str()))
}

async fn oauth_authorize_post(
    State(state): State<ListenerState>,
    headers: HeaderMap,
    Form(form): Form<AuthorizeForm>,
) -> Response {
    let Some(oauth) = state.oauth.as_ref() else {
        return oauth_not_configured();
    };
    authorize_post(oauth, form, &resolve_oauth_base(&state, &headers))
}

async fn oauth_token_post(
    State(state): State<ListenerState>,
    headers: HeaderMap,
    Form(form): Form<TokenForm>,
) -> Response {
    let Some(oauth) = state.oauth.as_ref() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "unsupported_grant_type" })),
        )
            .into_response();
    };
    token_exchange(oauth, &headers, form, &resolve_oauth_base(&state, &headers))
}

fn oauth_not_configured() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "error": "OAuth not configured" })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use axum::http::{
        header::{ACCEPT, CACHE_CONTROL},
        HeaderMap,
    };
    use axum::response::IntoResponse;

    use super::{accepts_only_event_stream, bind_listener, mcp_discovery, mcp_discovery_payload};

    #[test]
    fn bind_listener_reports_port_conflict_synchronously() {
        let occupied = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("占用测试端口");
        let port = occupied.local_addr().expect("读取测试端口").port();

        assert!(bind_listener(port).is_err());
    }

    #[tokio::test]
    async fn discovery_reports_the_current_package_version() {
        let discovery = mcp_discovery_payload();

        assert_eq!(discovery["version"], env!("CARGO_PKG_VERSION"));
    }

    #[tokio::test]
    async fn discovery_prevents_stale_tool_catalog_caching() {
        let response = mcp_discovery().await.into_response();

        assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
    }

    #[test]
    fn event_stream_detection_distinguishes_sse_probe_from_discovery_get() {
        let mut sse_only = HeaderMap::new();
        sse_only.insert(ACCEPT, "text/event-stream".parse().unwrap());
        assert!(accepts_only_event_stream(&sse_only));

        let mut mixed = HeaderMap::new();
        mixed.insert(
            ACCEPT,
            "application/json, text/event-stream".parse().unwrap(),
        );
        assert!(!accepts_only_event_stream(&mixed));

        let mut wildcard = HeaderMap::new();
        wildcard.insert(ACCEPT, "*/*".parse().unwrap());
        assert!(!accepts_only_event_stream(&wildcard));

        assert!(!accepts_only_event_stream(&HeaderMap::new()));
    }
}
