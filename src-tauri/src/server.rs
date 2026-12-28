use crate::local_guard;
use crate::state::{AppState, KeyImagesConfig, KeyStyleConfig, TargetConfig};
use crate::style_guard;
use crate::window_info;
use axum::{
    body::Body,
    extract::{
        ws::{Message, WebSocket},
        Query, State as AxumState, WebSocketUpgrade,
    },
    http::{header, HeaderMap, StatusCode},
    middleware,
    response::{IntoResponse, Json, Response},
    routing::get,
    Router,
};
use parking_lot::RwLock;
use serde_json::json;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::sleep;

// Embed UI files at compile time
const OVERLAY_HTML: &str = include_str!("../../ui/overlay.html");
const OVERLAY_CSS: &str = include_str!("../../ui/overlay.css");
const CONTROL_HTML: &str = include_str!("../../ui/control.html");
const CONTROL_CSS: &str = include_str!("../../ui/control.css");
const LAUNCHER_CSS: &str = include_str!("../../ui/launcher.css");
const CHIP_CSS: &str = include_str!("../../ui/chip.css");
const FAVICON: &[u8] = include_bytes!("../../ui/favicon.ico");

// JavaScript modules
const JS_UTILS: &str = include_str!("../../ui/js/utils.js");
const JS_GRADIENT_EDITOR: &str = include_str!("../../ui/js/gradient-editor.js");
const JS_CHIP_PREVIEW: &str = include_str!("../../ui/js/chip-preview.js");
const JS_CLOUD_AUTH: &str = include_str!("../../ui/js/cloud-auth.js");

type SharedState = Arc<RwLock<AppState>>;

// Server controller for start/stop
pub struct ServerController {
    runtime: tokio::runtime::Runtime,
    handle: Option<tokio::task::AbortHandle>,
    running: Arc<parking_lot::Mutex<bool>>,
    state_ref: Option<SharedState>,
    shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
}

impl ServerController {
    pub fn new() -> Self {
        Self {
            runtime: tokio::runtime::Runtime::new().unwrap(),
            handle: None,
            running: Arc::new(parking_lot::Mutex::new(false)),
            state_ref: None,
            shutdown_tx: None,
        }
    }

    pub fn start(&mut self, state: SharedState, port: u16) -> Result<(), String> {
        let mut running = self.running.lock();
        if *running {
            return Err("서버가 이미 실행 중입니다".to_string());
        }

        // Check if port is available before starting
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        match std::net::TcpListener::bind(addr) {
            Ok(_) => {
                // Port is available, proceed
            }
            Err(e) => {
                // Port is in use or other bind error
                let error_msg = if e.kind() == std::io::ErrorKind::AddrInUse {
                    format!("포트 {}가 이미 사용 중입니다. 다른 프로그램이 해당 포트를 사용하고 있는지 확인해주세요.", port)
                } else if e.kind() == std::io::ErrorKind::PermissionDenied {
                    format!("포트 {}에 대한 접근 권한이 없습니다. 관리자 권한으로 실행하거나 1024 이상의 포트를 사용해주세요.", port)
                } else {
                    format!("포트 {}를 바인드할 수 없습니다: {}", port, e)
                };
                return Err(error_msg);
            }
        }

        let running_clone = self.running.clone();
        // Keep a reference for stop()
        self.state_ref = Some(state.clone());

        // Create shutdown channel
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        self.shutdown_tx = Some(shutdown_tx);

        let handle = self.runtime.spawn(async move {
            // Mark server alive in shared state and bump cache buster
            {
                let mut s = state.write();
                s.app_config.port = port;
                s.server_alive = true;
                s.bump_cache_buster();
            }
            // Initialize watch channel for immediate key updates
            {
                let (tx, _rx) = watch::channel::<Vec<String>>(Vec::new());
                let mut s = state.write();
                s.set_event_tx(tx);
            }
            let app = create_router(state.clone());
            let addr = SocketAddr::from(([127, 0, 0, 1], port));

            println!("Server listening on http://{}", addr);
            *running_clone.lock() = true;

            match tokio::net::TcpListener::bind(addr).await {
                Ok(listener) => {
                    // Use graceful shutdown
                    let server = axum::serve(listener, app).with_graceful_shutdown(async move {
                        let _ = shutdown_rx.await;
                        println!("Server shutdown signal received");
                    });

                    if let Err(e) = server.await {
                        eprintln!("Server error: {}", e);
                    }
                }
                Err(e) => {
                    eprintln!("Failed to bind to port {}: {}", port, e);
                }
            }

            // Mark server stopped
            {
                let mut s = state.write();
                s.server_alive = false;
            }
            *running_clone.lock() = false;
            println!("Server fully stopped");
        });

        self.handle = Some(handle.abort_handle());
        *running = true;
        Ok(())
    }

    pub fn stop(&mut self) -> Result<(), String> {
        let mut running = self.running.lock();
        if !*running {
            return Err("서버가 실행 중이 아닙니다".to_string());
        }

        // Flip server_alive and poke watchers to wake waiting tasks
        if let Some(st) = &self.state_ref {
            let mut s = st.write();
            s.server_alive = false;
            s.clear_keys();
            if let Some(tx) = &s.event_tx {
                let _ = tx.send(Vec::new());
            }
        }

        // Send shutdown signal to gracefully stop the server
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
            println!("Shutdown signal sent to server");
        }

        // Also abort the handle as a fallback
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }

        *running = false;
        Ok(())
    }

    pub fn is_running(&self) -> bool {
        *self.running.lock()
    }

    /// Shares the running flag so watchers can poll the state without taking the
    /// controller lock.
    pub fn running_flag(&self) -> Arc<parking_lot::Mutex<bool>> {
        self.running.clone()
    }
}

fn create_router(state: SharedState) -> Router {
    Router::new()
        .route("/", get(root_redirect))
        .route("/overlay", get(get_overlay))
        .route("/overlay.html", get(get_overlay))
        .route("/control", get(get_control))
        .route("/control.html", get(get_control))
        .route("/static/overlay.css", get(get_overlay_css))
        .route("/static/control.css", get(get_control_css))
        .route("/static/launcher.css", get(get_launcher_css))
        .route("/static/chip.css", get(get_chip_css))
        .route("/static/favicon.ico", get(get_favicon))
        .route("/js/utils.js", get(get_js_utils))
        .route("/js/gradient-editor.js", get(get_js_gradient_editor))
        .route("/js/chip-preview.js", get(get_js_chip_preview))
        .route("/js/cloud-auth.js", get(get_js_cloud_auth))
        .route("/ws", get(websocket_handler))
        .route("/api/windows", get(api_windows))
        .route("/api/foreground", get(api_foreground))
        .route("/api/target", get(api_get_target))
        .route("/api/target", axum::routing::post(api_set_target))
        .route("/api/config", get(api_get_config))
        .route("/api/config", axum::routing::post(api_set_config))
        .route("/api/overlay-config", get(api_get_overlay_config))
        .route(
            "/api/overlay-config",
            axum::routing::post(api_set_overlay_config),
        )
        .route("/api/launcher-language", get(api_get_launcher_language))
        .route("/api/focus", axum::routing::post(api_focus_window))
        .route("/api/key-images", get(api_get_key_images))
        .route("/api/key-images", axum::routing::post(api_set_key_images))
        .route("/api/key-style", get(api_get_key_style))
        .route("/api/key-style", axum::routing::post(api_set_key_style))
        .route("/obs-local-file", get(get_obs_local_file))
        // No CORS headers on purpose: other sites must not read anything from here.
        .layer(middleware::from_fn_with_state(
            state.clone(),
            local_guard::guard,
        ))
        .with_state(state)
}

async fn root_redirect() -> impl IntoResponse {
    (StatusCode::FOUND, [(header::LOCATION, "/control")])
}

#[derive(serde::Deserialize, Default)]
struct ObsLocalFileQuery {
    #[serde(rename = "hideKeyText")]
    hide_key_text: Option<String>,
    #[serde(rename = "targetMode")]
    target_mode: Option<String>,
    #[serde(rename = "targetValue")]
    target_value: Option<String>,
}

#[derive(Clone)]
enum WsTargetPolicy {
    Inherit,
    Fixed(TargetConfig),
}

#[derive(serde::Deserialize, Default)]
struct WsTargetQuery {
    #[serde(rename = "targetMode")]
    target_mode: Option<String>,
    #[serde(rename = "targetValue")]
    target_value: Option<String>,
}

impl WsTargetQuery {
    fn into_policy(self) -> WsTargetPolicy {
        query_target_to_policy(self.target_mode, self.target_value)
    }
}

fn query_target_to_policy(
    target_mode: Option<String>,
    target_value: Option<String>,
) -> WsTargetPolicy {
    let Some(mode) = target_mode.map(|mode| mode.trim().to_string()) else {
        return WsTargetPolicy::Inherit;
    };
    if mode.is_empty() || mode == "inherit" {
        return WsTargetPolicy::Inherit;
    }

    let value = target_value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());

    WsTargetPolicy::Fixed(TargetConfig { mode, value })
}

fn percent_encode_query_value(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char)
            }
            _ => encoded.push_str(&format!("%{:02X}", byte)),
        }
    }
    encoded
}

fn append_target_query(ws_url: &mut String, policy: WsTargetPolicy) {
    if let WsTargetPolicy::Fixed(target) = policy {
        ws_url.push_str("&targetMode=");
        ws_url.push_str(&percent_encode_query_value(&target.mode));
        if let Some(value) = target.value {
            ws_url.push_str("&targetValue=");
            ws_url.push_str(&percent_encode_query_value(&value));
        }
    }
}

fn get_keys_for_socket_target(state: &SharedState, policy: &WsTargetPolicy) -> Vec<String> {
    let target = match policy {
        WsTargetPolicy::Inherit => {
            let s = state.read();
            s.target_config.clone()
        }
        WsTargetPolicy::Fixed(target) => target.clone(),
    };
    let foreground_window = if AppState::target_requires_window(&target) {
        window_info::get_foreground_window()
    } else {
        None
    };

    let s = state.read();
    s.get_keys_for_target(&target, foreground_window.as_ref())
}

/// Makes JSON safe inside a `<script>` element: `</script>` or `<!--` in a group name
/// must not end the script early.
fn escape_json_for_script(json: &str) -> String {
    let mut escaped = String::with_capacity(json.len());
    for c in json.chars() {
        match c {
            '<' | '>' | '&' | '\u{2028}' | '\u{2029}' => {
                escaped.push_str(&format!("\\u{:04x}", c as u32))
            }
            _ => escaped.push(c),
        }
    }
    escaped
}

fn json_for_script<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string(value)
        .map(|json| escape_json_for_script(&json))
        .unwrap_or_else(|_| "null".to_string())
}

/// Replaces every placeholder in one pass, so text that was just inserted is never
/// searched for the next placeholder.
fn fill_template(template: &str, replacements: &[(&str, String)]) -> String {
    let mut output = String::with_capacity(template.len());
    let mut rest = template;
    while let Some((at, from, to)) = replacements
        .iter()
        .filter_map(|(from, to)| rest.find(from).map(|at| (at, *from, to)))
        .min_by_key(|(at, _, _)| *at)
    {
        output.push_str(&rest[..at]);
        output.push_str(to);
        rest = &rest[at + from.len()..];
    }
    output.push_str(rest);
    output
}

// Generate and serve the OBS local-file HTML.
// Built by transforming overlay.html:
//   1. CSS files are inlined
//   2. Current overlay/key images/key style snapshots are baked in
//   3. WS URL becomes absolute (ws://127.0.0.1:PORT/...) and carries the access token
//   4. boot_id reload check is disabled (local file is always fresh)
//   5. Config API refreshes are disabled so style/images stay fixed at export time
fn build_obs_local_file(
    state: &AppState,
    hide_key_text: &serde_json::Value,
    policy: WsTargetPolicy,
) -> String {
    // The file has no origin the server could recognise, so it identifies itself with
    // the token.
    let mut ws_url = format!(
        "ws://127.0.0.1:{}/ws?token={}",
        state.app_config.port,
        percent_encode_query_value(&state.overlay_token)
    );
    append_target_query(&mut ws_url, policy);

    fill_template(
        OVERLAY_HTML,
        &obs_local_file_replacements(state, hide_key_text, &ws_url),
    )
}

fn obs_local_file_replacements(
    state: &AppState,
    hide_key_text: &serde_json::Value,
    ws_url: &str,
) -> Vec<(&'static str, String)> {
    let config = &state.app_config;
    vec![
        // Remove favicon (not needed, avoids a failed request)
        (
            r#"<link rel="icon" href="/static/favicon.ico" type="image/x-icon" />"#,
            String::new(),
        ),
        // Inline the stylesheets
        (
            r#"<link rel="stylesheet" href="/static/overlay.css">"#,
            format!("<style>\n{}\n</style>", OVERLAY_CSS),
        ),
        (
            r#"<link rel="stylesheet" href="/static/chip.css">"#,
            format!("<style>\n{}\n</style>", CHIP_CSS),
        ),
        // Mark as local file (boot_id placeholder → sentinel string)
        ("__BOOT_ID__", "\"__KV_LOCAL__\"".to_string()),
        // Bake the current config into the downloaded file so it renders with the
        // current overlay/keyviewer layout before the server replies.
        (
            "let ws; let lastKeys = []; let overlayCfg = null; let didShutdown = false;",
            format!(
                "let ws; let lastKeys = []; let overlayCfg = {}; let didShutdown = false;",
                json_for_script(&config.overlay)
            ),
        ),
        (
            "let keyImagesConfig = null;",
            format!("let keyImagesConfig = {};", json_for_script(&config.key_images)),
        ),
        (
            "let keyStyleConfig = null;",
            format!("let keyStyleConfig = {};", json_for_script(&config.key_style)),
        ),
        (
            "const BAKED_HIDE_KEY_TEXT = {};",
            format!("const BAKED_HIDE_KEY_TEXT = {};", json_for_script(hide_key_text)),
        ),
        // Make WS URL absolute
        (
            "const url = (location.protocol === 'https:' ? 'wss://' : 'ws://') + location.host + '/ws';",
            format!("const url = '{}'; // [local file] absolute URL", ws_url),
        ),
    ]
}

async fn get_obs_local_file(
    Query(query): Query<ObsLocalFileQuery>,
    AxumState(state): AxumState<SharedState>,
) -> impl IntoResponse {
    let hide_key_text = query
        .hide_key_text
        .as_deref()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
        .unwrap_or_else(|| json!({}));
    let policy = query_target_to_policy(query.target_mode.clone(), query.target_value.clone());
    let html = build_obs_local_file(&state.read(), &hide_key_text, policy);

    Response::builder()
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(
            header::CONTENT_DISPOSITION,
            "attachment; filename=\"keyviewer-obs-overlay.html\"",
        )
        .header(header::CACHE_CONTROL, "no-cache, no-store")
        .body(Body::from(html))
        .unwrap()
}

// Serve overlay HTML with the server's boot_id baked in.
// The JS in overlay.html compares this value against the boot_id received over WebSocket;
// if they differ (OBS cached a stale page), the page reloads itself automatically.
async fn get_overlay(AxumState(state): AxumState<SharedState>) -> impl IntoResponse {
    let boot_id = {
        let s = state.read();
        s.cache_buster
    };
    let html = OVERLAY_HTML.replace("__BOOT_ID__", &boot_id.to_string());
    Response::builder()
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(
            header::CACHE_CONTROL,
            "no-cache, no-store, must-revalidate, max-age=0",
        )
        .header(header::PRAGMA, "no-cache")
        .header(header::EXPIRES, "0")
        .body(Body::from(html))
        .unwrap()
}

const CONTROL_INLINE_SCRIPT: &str = "<script>";

/// Hosts the control panel talks to for the optional GitHub/Google sync.
const CLOUD_HOSTS: &str = "https://api.github.com https://www.googleapis.com https://keyviewer-oauth.rudghrnt.workers.dev";
const AVATAR_HOSTS: &str = "https://*.githubusercontent.com https://*.googleusercontent.com";

/// Only the page's own scripts run. Markup that slips into the page through a window
/// title or a shared preset stays inert, and the login token has nowhere else to go.
fn control_csp(nonce: &str, host: &str) -> String {
    format!(
        "default-src 'none'; script-src 'self' 'nonce-{nonce}'; style-src 'self' 'unsafe-inline'; \
         img-src 'self' data: blob: {AVATAR_HOSTS}; font-src 'self' data:; \
         connect-src 'self' ws://{host} {CLOUD_HOSTS}; \
         base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
    )
}

async fn get_control(headers: HeaderMap) -> Response {
    let nonce = match local_guard::random_hex(16) {
        Ok(nonce) => nonce,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    };
    // The guard has already limited Host to loopback names.
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let html = CONTROL_HTML.replacen(
        CONTROL_INLINE_SCRIPT,
        &format!("<script nonce=\"{nonce}\">"),
        1,
    );
    Response::builder()
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CONTENT_SECURITY_POLICY, control_csp(&nonce, host))
        .header(header::X_FRAME_OPTIONS, "DENY")
        .header(header::REFERRER_POLICY, "no-referrer")
        .header(
            header::CACHE_CONTROL,
            "no-cache, no-store, must-revalidate, max-age=0",
        )
        .header(header::PRAGMA, "no-cache")
        .header(header::EXPIRES, "0")
        .body(Body::from(html))
        .unwrap()
}

// Serve embedded CSS files with no-cache headers for OBS browser source
async fn get_overlay_css() -> impl IntoResponse {
    Response::builder()
        .header(header::CONTENT_TYPE, "text/css; charset=utf-8")
        .header(
            header::CACHE_CONTROL,
            "no-cache, no-store, must-revalidate, max-age=0",
        )
        .header(header::PRAGMA, "no-cache")
        .header(header::EXPIRES, "0")
        .body(Body::from(OVERLAY_CSS))
        .unwrap()
}

async fn get_chip_css() -> impl IntoResponse {
    Response::builder()
        .header(header::CONTENT_TYPE, "text/css; charset=utf-8")
        .header(
            header::CACHE_CONTROL,
            "no-cache, no-store, must-revalidate, max-age=0",
        )
        .header(header::PRAGMA, "no-cache")
        .header(header::EXPIRES, "0")
        .body(Body::from(CHIP_CSS))
        .unwrap()
}

// JavaScript module handlers
async fn get_js_utils() -> impl IntoResponse {
    Response::builder()
        .header(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )
        .header(
            header::CACHE_CONTROL,
            "no-cache, no-store, must-revalidate, max-age=0",
        )
        .body(Body::from(JS_UTILS))
        .unwrap()
}

async fn get_js_gradient_editor() -> impl IntoResponse {
    Response::builder()
        .header(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )
        .header(
            header::CACHE_CONTROL,
            "no-cache, no-store, must-revalidate, max-age=0",
        )
        .body(Body::from(JS_GRADIENT_EDITOR))
        .unwrap()
}

async fn get_js_chip_preview() -> impl IntoResponse {
    Response::builder()
        .header(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )
        .header(
            header::CACHE_CONTROL,
            "no-cache, no-store, must-revalidate, max-age=0",
        )
        .body(Body::from(JS_CHIP_PREVIEW))
        .unwrap()
}

async fn get_js_cloud_auth() -> impl IntoResponse {
    Response::builder()
        .header(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )
        .header(
            header::CACHE_CONTROL,
            "no-cache, no-store, must-revalidate, max-age=0",
        )
        .body(Body::from(JS_CLOUD_AUTH))
        .unwrap()
}

async fn get_control_css() -> impl IntoResponse {
    Response::builder()
        .header(header::CONTENT_TYPE, "text/css; charset=utf-8")
        .header(
            header::CACHE_CONTROL,
            "no-cache, no-store, must-revalidate, max-age=0",
        )
        .header(header::PRAGMA, "no-cache")
        .header(header::EXPIRES, "0")
        .body(Body::from(CONTROL_CSS))
        .unwrap()
}

async fn get_launcher_css() -> impl IntoResponse {
    Response::builder()
        .header(header::CONTENT_TYPE, "text/css; charset=utf-8")
        .header(
            header::CACHE_CONTROL,
            "no-cache, no-store, must-revalidate, max-age=0",
        )
        .header(header::PRAGMA, "no-cache")
        .header(header::EXPIRES, "0")
        .body(Body::from(LAUNCHER_CSS))
        .unwrap()
}

// Serve embedded favicon with no-cache headers
async fn get_favicon() -> impl IntoResponse {
    Response::builder()
        .header(header::CONTENT_TYPE, "image/x-icon")
        .header(header::CACHE_CONTROL, "no-cache, no-store, must-revalidate")
        .header(header::PRAGMA, "no-cache")
        .header(header::EXPIRES, "0")
        .body(Body::from(FAVICON.to_vec()))
        .unwrap()
}

async fn websocket_handler(
    ws: WebSocketUpgrade,
    Query(query): Query<WsTargetQuery>,
    AxumState(state): AxumState<SharedState>,
) -> impl IntoResponse {
    ws.on_upgrade(|socket| handle_socket(socket, state, query.into_policy()))
}

async fn handle_socket(mut socket: WebSocket, state: SharedState, target_policy: WsTargetPolicy) {
    // Send hello with boot_id so the client can detect stale cached pages
    let boot_id = {
        let state_lock = state.read();
        state_lock.cache_buster
    };
    let keys = get_keys_for_socket_target(&state, &target_policy);
    let initial_msg = json!({ "type": "hello", "boot_id": boot_id, "keys": keys });
    if socket
        .send(Message::Text(initial_msg.to_string()))
        .await
        .is_err()
    {
        return;
    }

    // Keep connection alive and send updates but exit if server is stopping
    // Subscribe to immediate updates
    let mut rx_opt: Option<watch::Receiver<Vec<String>>> = {
        let s = state.read();
        s.event_tx.as_ref().map(|tx| tx.subscribe())
    };

    let mut last_sent = String::new();
    loop {
        // Prefer event-driven; fall back to small sleep if no channel yet
        if let Some(rx) = rx_opt.as_mut() {
            tokio::select! {
                _ = rx.changed() => {},
                _ = sleep(Duration::from_millis(50)) => {},
            }
        } else {
            sleep(Duration::from_millis(50)).await;
        }

        let alive = {
            let s = state.read();
            s.server_alive
        };

        if !alive {
            // Inform client and close
            let _ = socket
                .send(Message::Text(json!({"type":"shutdown"}).to_string()))
                .await;
            let _ = socket.send(Message::Close(None)).await;
            break;
        }

        let keys = get_keys_for_socket_target(&state, &target_policy);
        let msg_str = json!({ "keys": keys }).to_string();
        if msg_str == last_sent {
            continue;
        }
        last_sent = msg_str.clone();
        if socket.send(Message::Text(msg_str)).await.is_err() {
            break;
        }
    }
}

async fn api_windows() -> impl IntoResponse {
    let windows = window_info::get_all_windows();
    Json(windows)
}

async fn api_foreground() -> impl IntoResponse {
    if let Some(window) = window_info::get_foreground_window() {
        Json(json!({
            "hwnd": window.hwnd,
            "title": window.title,
            "process_name": window.process,
            "class": window.class,
        }))
    } else {
        Json(json!({
            "hwnd": null,
            "title": null,
            "process_name": null,
            "class": null,
        }))
    }
}

async fn api_get_target(AxumState(state): AxumState<SharedState>) -> impl IntoResponse {
    let state_lock = state.read();
    Json(json!({
        "mode": state_lock.target_config.mode,
        "value": state_lock.target_config.value,
    }))
}

async fn api_set_target(
    AxumState(state): AxumState<SharedState>,
    Json(payload): Json<TargetConfig>,
) -> impl IntoResponse {
    let mut state_lock = state.write();
    state_lock.target_config = payload.clone();
    state_lock.publish_keys();

    // Save to registry
    let _ = crate::settings::save_target_config(&payload.mode, payload.value.as_deref());

    Json(json!({
        "mode": payload.mode,
        "value": payload.value,
    }))
}

async fn api_get_config(AxumState(state): AxumState<SharedState>) -> impl IntoResponse {
    let state_lock = state.read();
    Json(json!({
        "port": state_lock.app_config.port,
    }))
}

async fn api_set_config(
    AxumState(state): AxumState<SharedState>,
    Json(payload): Json<serde_json::Value>,
) -> impl IntoResponse {
    if let Some(port) = payload.get("port").and_then(|p| p.as_u64()) {
        let port = port as u16;
        if (1000..=65535).contains(&port) {
            let mut state_lock = state.write();
            state_lock.app_config.port = port;
            return Json(json!({
                "ok": true,
                "message": "Saved. Restart server to apply.",
                "port": port,
            }));
        }
    }
    Json(json!({
        "ok": false,
        "message": "Port must be between 1000-65535",
    }))
}

async fn api_get_overlay_config(AxumState(state): AxumState<SharedState>) -> impl IntoResponse {
    let state_lock = state.read();
    Json(state_lock.app_config.overlay.clone())
}

async fn api_set_overlay_config(
    AxumState(state): AxumState<SharedState>,
    Json(payload): Json<serde_json::Value>,
) -> impl IntoResponse {
    let mut payload = payload;
    style_guard::clean_value(&mut payload);
    let mut state_lock = state.write();
    let overlay = &mut state_lock.app_config.overlay;

    if let Some(v) = payload.get("fade_in_ms").and_then(|x| x.as_u64()) {
        overlay.fade_in_ms = v as u32;
    }
    if let Some(v) = payload.get("fade_out_ms").and_then(|x| x.as_u64()) {
        overlay.fade_out_ms = v as u32;
    }
    if let Some(v) = payload.get("chip_bg").and_then(|x| x.as_str()) {
        overlay.chip_bg = v.to_string();
    }
    if let Some(v) = payload.get("chip_fg").and_then(|x| x.as_str()) {
        overlay.chip_fg = v.to_string();
    }
    if let Some(v) = payload.get("chip_gap").and_then(|x| x.as_u64()) {
        overlay.chip_gap = v as u32;
    }
    if let Some(v) = payload.get("chip_pad_v").and_then(|x| x.as_u64()) {
        overlay.chip_pad_v = v as u32;
    }
    if let Some(v) = payload.get("chip_pad_h").and_then(|x| x.as_u64()) {
        overlay.chip_pad_h = v as u32;
    }
    if let Some(v) = payload.get("chip_radius").and_then(|x| x.as_u64()) {
        overlay.chip_radius = v as u32;
    }
    if let Some(v) = payload.get("chip_font_px").and_then(|x| x.as_u64()) {
        overlay.chip_font_px = v as u32;
    }
    if let Some(v) = payload.get("chip_font_weight").and_then(|x| x.as_u64()) {
        overlay.chip_font_weight = v as u32;
    }
    if let Some(v) = payload.get("background").and_then(|x| x.as_str()) {
        overlay.background = v.to_string();
    }
    if let Some(v) = payload.get("cols").and_then(|x| x.as_u64()) {
        overlay.cols = v as u32;
    }
    if let Some(v) = payload.get("rows").and_then(|x| x.as_u64()) {
        overlay.rows = v as u32;
    }
    if let Some(v) = payload.get("align").and_then(|x| x.as_str()) {
        overlay.align = v.to_string();
    }
    if let Some(v) = payload.get("direction").and_then(|x| x.as_str()) {
        overlay.direction = v.to_string();
    }
    if let Some(v) = payload.get("color_mode").and_then(|x| x.as_str()) {
        overlay.color_mode = v.to_string();
    }
    if let Some(v) = payload.get("grad_color1").and_then(|x| x.as_str()) {
        overlay.grad_color1 = v.to_string();
    }
    if let Some(v) = payload.get("grad_color2").and_then(|x| x.as_str()) {
        overlay.grad_color2 = v.to_string();
    }
    if let Some(v) = payload.get("grad_dir").and_then(|x| x.as_str()) {
        overlay.grad_dir = v.to_string();
    }
    if let Some(v) = payload.get("overlay_mode").and_then(|x| x.as_str()) {
        overlay.overlay_mode = v.to_string();
    }

    // Save overlay config to registry
    let _ = crate::settings::save_overlay_config(
        overlay.fade_in_ms,
        overlay.fade_out_ms,
        &overlay.chip_bg,
        &overlay.chip_fg,
        overlay.chip_gap,
        overlay.chip_pad_v,
        overlay.chip_pad_h,
        overlay.chip_radius,
        overlay.chip_font_px,
        overlay.chip_font_weight,
        &overlay.background,
        overlay.cols,
        overlay.rows,
        &overlay.align,
        &overlay.direction,
        &overlay.color_mode,
        &overlay.grad_color1,
        &overlay.grad_color2,
        &overlay.grad_dir,
        &overlay.overlay_mode,
    );

    Json(json!({ "ok": true }))
}

async fn api_get_launcher_language(AxumState(state): AxumState<SharedState>) -> impl IntoResponse {
    let state_lock = state.read();
    Json(json!({
        "language": state_lock.language,
    }))
}

#[derive(serde::Deserialize)]
struct FocusRequest {
    hwnd: String,
}

async fn api_focus_window(Json(payload): Json<FocusRequest>) -> impl IntoResponse {
    // Parse HWND from string
    #[allow(unused_variables)]
    if let Ok(hwnd_num) = payload.hwnd.parse::<usize>() {
        #[cfg(target_os = "windows")]
        {
            use windows::Win32::Foundation::HWND;
            use windows::Win32::UI::WindowsAndMessaging::{
                SetForegroundWindow, ShowWindow, SW_RESTORE,
            };

            let hwnd = HWND(hwnd_num as *mut _);
            unsafe {
                // Restore window if minimized
                let _ = ShowWindow(hwnd, SW_RESTORE);
                // Bring to foreground
                let _ = SetForegroundWindow(hwnd);
            }
        }
        Json(json!({ "ok": true }))
    } else {
        Json(json!({ "ok": false, "error": "Invalid HWND" }))
    }
}

async fn api_get_key_images(AxumState(state): AxumState<SharedState>) -> impl IntoResponse {
    let state_lock = state.read();
    Json(json!({
        "individual": state_lock.app_config.key_images.individual,
        "groups": state_lock.app_config.key_images.groups,
        "allKeys": state_lock.app_config.key_images.all_keys,
        "hideKeyText": state_lock.app_config.key_images.hide_key_text,
    }))
}

async fn api_set_key_images(
    AxumState(state): AxumState<SharedState>,
    Json(payload): Json<KeyImagesConfig>,
) -> impl IntoResponse {
    let payload = style_guard::clean(payload);
    let mut state_lock = state.write();
    state_lock.app_config.key_images = payload.clone();

    // Save to persistent storage
    let _ = crate::settings::save_key_images_config(&payload);

    Json(json!({ "ok": true }))
}

async fn api_get_key_style(AxumState(state): AxumState<SharedState>) -> impl IntoResponse {
    let state_lock = state.read();
    Json(serde_json::to_value(&state_lock.app_config.key_style).unwrap_or(json!({})))
}

async fn api_set_key_style(
    AxumState(state): AxumState<SharedState>,
    Json(payload): Json<KeyStyleConfig>,
) -> impl IntoResponse {
    let payload = style_guard::clean(payload);
    let mut state_lock = state.write();
    state_lock.app_config.key_style = payload.clone();

    // Save to persistent storage
    let _ = crate::settings::save_key_style_config(&payload);

    Json(json!({ "ok": true }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{Shutdown, TcpStream};

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";
    const EVIL: &str = "https://evil.example";

    /// The real router on a free port, so requests take the same path as in the app.
    struct TestServer {
        port: u16,
        _runtime: tokio::runtime::Runtime,
    }

    impl TestServer {
        fn start(configure: impl FnOnce(&mut AppState)) -> Self {
            let mut state = AppState::new();
            state.server_alive = true;
            state.overlay_token = TOKEN.to_string();
            configure(&mut state);
            let app = create_router(Arc::new(RwLock::new(state)));
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let listener = runtime
                .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
                .unwrap();
            let port = listener.local_addr().unwrap().port();
            runtime.spawn(async move { axum::serve(listener, app).await });
            Self {
                port,
                _runtime: runtime,
            }
        }

        fn host(&self) -> String {
            format!("localhost:{}", self.port)
        }

        fn own_origin(&self) -> String {
            format!("http://localhost:{}", self.port)
        }

        /// Returns the status and the whole answer.
        fn send(&self, method: &str, target: &str, headers: &[(&str, &str)]) -> (u16, String) {
            let mut request = format!("{method} {target} HTTP/1.1\r\nConnection: close\r\n");
            for (name, value) in headers {
                request.push_str(&format!("{name}: {value}\r\n"));
            }
            request.push_str("Content-Length: 0\r\n\r\n");
            self.exchange(&request)
        }

        fn open_socket(&self, target: &str, headers: &[(&str, &str)]) -> (u16, String) {
            let mut request = format!(
                "GET {target} HTTP/1.1\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
                 Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n"
            );
            for (name, value) in headers {
                request.push_str(&format!("{name}: {value}\r\n"));
            }
            request.push_str("\r\n");
            self.exchange(&request)
        }

        fn exchange(&self, request: &str) -> (u16, String) {
            let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream.write_all(request.as_bytes()).unwrap();
            let mut raw = Vec::new();
            let mut chunk = [0u8; 8192];
            while !is_complete(&raw) {
                let read = stream.read(&mut chunk).unwrap();
                if read == 0 {
                    break;
                }
                raw.extend_from_slice(&chunk[..read]);
            }
            let _ = stream.shutdown(Shutdown::Both);
            let text = String::from_utf8_lossy(&raw).into_owned();
            let status = text[9..12].parse().unwrap();
            (status, text)
        }
    }

    /// A normal answer ends after its body, an opened socket after the first message.
    fn is_complete(raw: &[u8]) -> bool {
        let text = String::from_utf8_lossy(raw);
        let Some((head, _)) = text.split_once("\r\n\r\n") else {
            return false;
        };
        if head.starts_with("HTTP/1.1 101") {
            return text.contains("\"hello\"");
        }
        let length = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "))
            .and_then(|length| length.parse::<usize>().ok());
        length.is_some_and(|length| raw.len() >= head.len() + 4 + length)
    }

    /// Every route in `create_router`, read from this file so that new routes are
    /// covered without touching the tests.
    fn routes() -> Vec<(&'static str, &'static str)> {
        let source = include_str!("server.rs");
        let start = source.find("fn create_router").unwrap();
        let body = &source[start..start + source[start..].find("\n}").unwrap()];
        body.split(".route(")
            .skip(1)
            .map(|route| {
                let path = route.split('"').nth(1).unwrap();
                let method = if route.contains("routing::post(") {
                    "POST"
                } else {
                    "GET"
                };
                (method, path)
            })
            .collect()
    }

    #[test]
    fn the_route_list_is_complete() {
        let routes = routes();
        assert!(routes.len() >= 28, "{routes:?}");
        for expected in [
            ("GET", "/ws"),
            ("GET", "/obs-local-file"),
            ("GET", "/api/windows"),
            ("POST", "/api/target"),
            ("POST", "/api/focus"),
        ] {
            assert!(routes.contains(&expected), "{expected:?}");
        }
    }

    #[test]
    fn no_route_gives_another_site_access() {
        let server = TestServer::start(|_| {});
        let host = server.host();
        for (method, path) in routes() {
            let mut foreign: Vec<Vec<(&str, &str)>> = vec![
                // Reached through a name the attacker controls
                vec![("Host", "evil.example")],
                vec![("Host", "evil.example"), ("Origin", "http://evil.example")],
            ];
            if !local_guard::is_page(path) {
                for origin in [EVIL, "null", "http://localhost:1", "http://absolute"] {
                    foreign.push(vec![("Host", &host), ("Origin", origin)]);
                }
                foreign.push(vec![("Host", &host), ("Sec-Fetch-Site", "cross-site")]);
                foreign.push(vec![("Host", &host), ("Sec-Fetch-Site", "same-site")]);
            }
            for headers in foreign {
                let (status, response) = if path == "/ws" {
                    server.open_socket(path, &headers)
                } else {
                    server.send(method, path, &headers)
                };
                assert_eq!(status, 403, "{method} {path} {headers:?}");
                assert!(!response.to_lowercase().contains("access-control-allow"));
            }
        }
    }

    #[test]
    fn no_route_sends_cors_headers() {
        let server = TestServer::start(|_| {});
        let host = server.host();
        for (_, path) in routes() {
            for origin in [EVIL, "null", &server.own_origin()] {
                let (_, response) = server.send(
                    "OPTIONS",
                    path,
                    &[
                        ("Host", &host),
                        ("Origin", origin),
                        ("Access-Control-Request-Method", "POST"),
                    ],
                );
                assert!(
                    !response.to_lowercase().contains("access-control-allow"),
                    "{path} {origin}"
                );
            }
        }
    }

    #[test]
    fn our_own_pages_reach_every_readable_route() {
        let server = TestServer::start(|_| {});
        let host = server.host();
        for (method, path) in routes() {
            // Reading the window list needs a desktop, which CI does not have.
            if method == "POST" || matches!(path, "/ws" | "/api/windows" | "/api/foreground") {
                continue;
            }
            let (status, response) = server.send(
                method,
                path,
                &[("Host", &host), ("Sec-Fetch-Site", "same-origin")],
            );
            let expected = if path == "/" { 302 } else { 200 };
            assert_eq!(status, expected, "{path}");
            assert!(response.contains("nosniff"), "{path}");
        }
        // The browser returns from the login page like this.
        let (status, _) = server.send(
            "GET",
            "/control",
            &[("Host", &host), ("Sec-Fetch-Site", "cross-site")],
        );
        assert_eq!(status, 200);
    }

    #[test]
    fn overlay_page_and_exported_files_get_the_key_stream() {
        let server = TestServer::start(|state| {
            state.target_config.mode = "all".to_string();
        });
        let host = server.host();
        let ip_host = format!("127.0.0.1:{}", server.port);
        let own = server.own_origin();
        let ip_origin = format!("http://{ip_host}");
        let exported = format!("/ws?token={TOKEN}&targetMode=all");
        let obs = "Mozilla/5.0 Chrome/138.0.0.0 Safari/537.36 OBS/33.0.3";
        for (target, headers) in [
            ("/ws", vec![("Host", &*host), ("Origin", &*own)]),
            ("/ws", vec![("Host", &*ip_host), ("Origin", &*ip_origin)]),
            // Exported file in OBS, and opened in a browser
            (
                &*exported,
                vec![("Host", &*ip_host), ("Origin", "http://absolute")],
            ),
            (&*exported, vec![("Host", &*ip_host), ("Origin", "null")]),
            // Exported by an older version, in OBS
            (
                "/ws?targetMode=all",
                vec![
                    ("Host", &*ip_host),
                    ("Origin", "http://absolute"),
                    ("User-Agent", obs),
                ],
            ),
        ] {
            let (status, response) = server.open_socket(target, &headers);
            assert_eq!(status, 101, "{target} {headers:?}");
            assert!(response.contains("\"type\":\"hello\""), "{response}");
        }
    }

    #[test]
    fn exported_file_cannot_be_broken_out_of() {
        let attack = "</script><script>alert(1)</script><!--\u{2028}";
        // Text that looks like the next placeholder must not be filled in.
        let nested = "let keyStyleConfig = null;";
        let mut state = AppState::new();
        state.overlay_token = TOKEN.to_string();
        state.app_config.overlay.align = format!("{attack}{nested}");
        state.app_config.key_images.hide_key_text =
            [(format!("{attack}{nested}"), true)].into_iter().collect();
        state.app_config.key_style.raw_style_groups =
            json!([{ "name": format!("{attack}__BOOT_ID__") }]);
        let hide = json!({ attack: true, "const BAKED_HIDE_KEY_TEXT = {};": 1 });
        let policy = query_target_to_policy(
            Some("title".to_string()),
            Some("'; alert(1); //</script>".to_string()),
        );

        let file = build_obs_local_file(&state, &hide, policy);

        assert_eq!(file.matches("<script").count(), 1);
        assert_eq!(file.matches("</script").count(), 1);
        assert!(!file.contains("alert(1)</script>"));
        assert!(!file.contains('\u{2028}'));
        assert!(file.contains(&format!(
            "const url = 'ws://127.0.0.1:8000/ws?token={TOKEN}&targetMode=title&targetValue=%27%3B%20alert%281%29%3B%20%2F%2F%3C%2Fscript%3E';"
        )));

        // What the page reads back is exactly what was stored.
        let baked = |start: &str| -> serde_json::Value {
            // The same words also occur inside the stored text, followed by "null" or "{}".
            let at = file.find(&format!("{start}{{\"")).unwrap();
            let rest = &file[at + start.len()..];
            serde_json::Deserializer::from_str(rest)
                .into_iter()
                .next()
                .unwrap()
                .unwrap()
        };
        assert_eq!(
            baked("let overlayCfg = ")["align"],
            format!("{attack}{nested}")
        );
        assert_eq!(
            baked("let keyStyleConfig = ")["rawStyleGroups"][0]["name"],
            format!("{attack}__BOOT_ID__")
        );
        assert_eq!(baked("const BAKED_HIDE_KEY_TEXT = "), hide);
    }

    #[test]
    fn exported_file_placeholders_all_exist_in_the_overlay_page() {
        let replacements =
            obs_local_file_replacements(&AppState::new(), &json!({}), "ws://127.0.0.1:1/ws");
        for (placeholder, _) in &replacements {
            assert_eq!(
                OVERLAY_HTML.matches(placeholder).count(),
                1,
                "{placeholder}"
            );
        }
    }

    #[test]
    fn control_page_runs_only_its_own_scripts() {
        let server = TestServer::start(|_| {});
        let host = server.host();
        let nonce_of = || {
            let (_, response) = server.send("GET", "/control", &[("Host", &host)]);
            let (head, page) = response.split_once("\r\n\r\n").unwrap();
            let csp = head
                .lines()
                .find_map(|line| line.strip_prefix("content-security-policy: "))
                .unwrap()
                .to_string();
            let nonce = csp.split("'nonce-").nth(1).unwrap().split('\'').next();
            let nonce = nonce.unwrap().to_string();
            assert!(page.contains(&format!("<script nonce=\"{nonce}\">")));
            let script_src = csp.split("script-src").nth(1).unwrap().split(';').next();
            assert!(!script_src.unwrap().contains("unsafe"), "{csp}");
            assert!(csp.contains("frame-ancestors 'none'"), "{csp}");
            assert!(csp.contains(&format!("ws://{host} ")), "{csp}");
            nonce
        };
        assert_ne!(nonce_of(), nonce_of());
    }

    const UI_SOURCES: &[(&str, &str)] = &[
        ("control.html", CONTROL_HTML),
        ("overlay.html", OVERLAY_HTML),
        ("utils.js", JS_UTILS),
        ("gradient-editor.js", JS_GRADIENT_EDITOR),
        ("chip-preview.js", JS_CHIP_PREVIEW),
        ("cloud-auth.js", JS_CLOUD_AUTH),
    ];

    #[test]
    fn pages_build_markup_only_with_the_escaping_template() {
        for (file, source) in UI_SOURCES {
            for (at, _) in source.match_indices(".innerHTML") {
                let assigned = source[at + ".innerHTML".len()..].trim_start();
                let value = assigned
                    .strip_prefix('=')
                    .unwrap_or_else(|| panic!("{file}: innerHTML may only be assigned with '='"));
                let value = value.trim_start();
                let line = value.lines().next().unwrap();
                let fixed_text = value.starts_with('\'')
                    && line.trim_end().ends_with("';")
                    && line.matches('\'').count() == 2
                    || value.starts_with("'';");
                assert!(
                    fixed_text || value.starts_with("html`"),
                    "{file}: use html`...` here: {line}"
                );
            }
            // An untagged template inside html`` would be shown as text, but these would
            // bypass it.
            for forbidden in [
                "insertAdjacentHTML",
                "outerHTML",
                "document.write",
                "new SafeHtml(value",
                "eval(",
                "new Function",
                "document.cookie = `kv",
            ] {
                assert!(!source.contains(forbidden), "{file}: {forbidden}");
            }
        }
    }

    #[test]
    fn pages_have_no_inline_handlers() {
        for (file, source) in UI_SOURCES {
            for (at, _) in source.match_indices(" on") {
                let rest = &source[at + 3..];
                let name = rest.bytes().take_while(u8::is_ascii_lowercase).count();
                assert!(
                    name == 0 || !rest[name..].starts_with("=\""),
                    "{file}: {}",
                    rest.lines().next().unwrap()
                );
            }
        }
    }
}
