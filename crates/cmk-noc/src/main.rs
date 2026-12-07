mod alert_worker;
mod cmk_client;
mod mock_data;
mod notifier;
mod perfdata;
mod store;
mod types;

use crate::alert_worker::spawn_alert_worker;
use crate::cmk_client::{normalize_base_url, CmkClientManager};
use crate::notifier::{
    dispatch_incident, dispatch_scheduled_digest, send_smtp_email, send_telegram_message,
    send_whatsapp_webhook, IncidentPayload,
};
use crate::store::SettingsStore;
use crate::types::{HostContactProfile, RuntimeConnectionConfig};
use axum::{
    extract::{ConnectInfo, Query, State},
    http::{header, HeaderValue, Method, Request, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use dashmap::DashMap;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::watch;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tracing::{info, warn};

const EMBEDDED_UI_HTML: &str = include_str!("ui.html");

#[derive(Clone)]
struct AppState {
    cmk: Arc<CmkClientManager>,
    store: Arc<SettingsStore>,
    started_at: Instant,
    rate_limits: Arc<DashMap<String, (Instant, u32)>>,
    frame_ancestors: String,
    api_token: Option<Arc<String>>,
}

impl AppState {
    fn check_rate_limit(&self, key: &str, max_per_min: u32) -> bool {
        if self.rate_limits.len() > 1024 {
            self.rate_limits
                .retain(|_, (started, _)| started.elapsed() < Duration::from_secs(60));
        }
        let now = Instant::now();
        let mut entry = self.rate_limits.entry(key.to_string()).or_insert((now, 0));
        if entry.value().0.elapsed() >= Duration::from_secs(60) {
            *entry.value_mut() = (now, 1);
            true
        } else if entry.value().1 < max_per_min {
            entry.value_mut().1 += 1;
            true
        } else {
            false
        }
    }
}

fn read_port_from_env() -> u16 {
    std::env::var("PORT")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("NOC_PORT")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(3010)
}

fn read_frame_ancestors_from_env() -> String {
    std::env::var("CSP_FRAME_ANCESTORS")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "'self'".to_string())
}

fn build_cors_layer() -> CorsLayer {
    let raw = std::env::var("CORS_ALLOWED_ORIGINS").unwrap_or_default();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return CorsLayer::new();
    }
    let parts: Vec<&str> = trimmed
        .split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if parts.contains(&"*") {
        return CorsLayer::permissive();
    }
    let origins: Vec<HeaderValue> = parts
        .into_iter()
        .filter_map(|o| HeaderValue::from_str(o).ok())
        .collect();
    if origins.is_empty() {
        return CorsLayer::new();
    }
    CorsLayer::new()
        .allow_origin(AllowOrigin::list(origins))
        .allow_methods([Method::GET, Method::POST, Method::DELETE, Method::OPTIONS])
        .allow_headers([header::CONTENT_TYPE, header::AUTHORIZATION, header::ACCEPT])
}

#[tokio::main]
async fn main() {
    let _ = dotenvy::dotenv();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "cmk_noc=info,tower_http=warn".into()),
        )
        .json()
        .init();

    let data_dir = std::env::var("NOC_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("./data"));
    let _ = tokio::fs::create_dir_all(&data_dir).await;

    let port = read_port_from_env();
    let host = std::env::var("HOST").unwrap_or_else(|_| "0.0.0.0".to_string());
    let frame_ancestors = read_frame_ancestors_from_env();
    let api_token = std::env::var("NOC_API_TOKEN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(Arc::new);
    if api_token.is_none() {
        warn!(
            "NOC_API_TOKEN tidak diset; endpoint sensitif berjalan tanpa autentikasi Bearer token."
        );
    }

    let store = Arc::new(SettingsStore::new(&data_dir));
    let cmk = Arc::new(CmkClientManager::new(&data_dir, store.clone()));

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    spawn_alert_worker(cmk.clone(), store.clone(), shutdown_rx);

    let state = AppState {
        cmk,
        store,
        started_at: Instant::now(),
        rate_limits: Arc::new(DashMap::new()),
        frame_ancestors,
        api_token,
    };

    let protected_routes = Router::new()
        .route(
            "/api/checkmk/config",
            get(handle_get_config).post(handle_post_config),
        )
        .route("/api/checkmk/acknowledge", post(handle_acknowledge))
        .route(
            "/api/notifications/settings",
            get(handle_get_settings).post(handle_post_settings),
        )
        .route(
            "/api/notifications/contacts",
            post(handle_upsert_contact).delete(handle_delete_contact),
        )
        .route("/api/notifications/test", post(handle_test_notification))
        .route(
            "/api/notifications/send-host",
            post(handle_send_host_notification),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            bearer_auth_middleware,
        ));

    let app = Router::new()
        .route("/", get(handle_ui))
        .route("/api/healthz", get(handle_healthz))
        .route("/api/checkmk/overview", get(handle_overview))
        .route("/api/checkmk/export", get(handle_export))
        .merge(protected_routes)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            security_headers_middleware,
        ))
        .layer(build_cors_layer())
        .with_state(state);

    let bind_addr: SocketAddr = format!("{host}:{port}")
        .parse()
        .expect("Format HOST:PORT tidak valid");

    info!(%bind_addr, "Checkmk NOC Command Center (Rust Edition) listening");

    let listener = tokio::net::TcpListener::bind(bind_addr)
        .await
        .expect("Gagal melakukan bind port TCP");

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal(shutdown_tx))
    .await
    .expect("Server Axum berhenti dengan error");
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

async fn bearer_auth_middleware(
    State(state): State<AppState>,
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    if let Some(expected) = state.api_token.as_ref() {
        if req.method() != Method::OPTIONS {
            let provided = req
                .headers()
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.strip_prefix("Bearer "))
                .map(str::trim);
            let authorized = provided
                .map(|tok| constant_time_eq(tok.as_bytes(), expected.as_bytes()))
                .unwrap_or(false);
            if !authorized {
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({
                        "ok": false,
                        "error": "Unauthorized: header Authorization Bearer NOC_API_TOKEN tidak valid."
                    })),
                )
                    .into_response();
            }
        }
    }
    next.run(req).await
}

fn extract_origin(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let (scheme, rest) = trimmed.split_once("://")?;
    let host_port = rest.split(['/', '?', '#']).next()?.trim();
    if host_port.is_empty() {
        return None;
    }
    Some(format!("{scheme}://{host_port}"))
}

async fn security_headers_middleware(
    State(state): State<AppState>,
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let effective_ancestors = if state.frame_ancestors.contains("'self'") {
        let cfg = state.cmk.get_effective_config().await;
        if let Some(origin) = extract_origin(&cfg.base_url) {
            if state
                .frame_ancestors
                .split_whitespace()
                .any(|tok| tok == origin)
            {
                state.frame_ancestors.clone()
            } else {
                format!("{} {origin}", state.frame_ancestors)
            }
        } else {
            state.frame_ancestors.clone()
        }
    } else {
        state.frame_ancestors.clone()
    };

    let mut res = next.run(req).await;
    let headers = res.headers_mut();
    if let Ok(csp) = HeaderValue::from_str(&format!("frame-ancestors {effective_ancestors}")) {
        headers.insert(header::CONTENT_SECURITY_POLICY, csp);
    }
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("strict-origin-when-cross-origin"),
    );
    res
}

async fn handle_ui() -> impl IntoResponse {
    (
        [(header::CACHE_CONTROL, "no-cache")],
        Html(EMBEDDED_UI_HTML),
    )
}

async fn handle_healthz(State(state): State<AppState>) -> impl IntoResponse {
    let cfg = state.cmk.get_effective_config().await;
    (
        [(header::CACHE_CONTROL, "no-store, max-age=0")],
        Json(json!({
            "status": "ok",
            "service": "checkmk-noc-rust",
            "engine": "rust-axum",
            "mode": cfg.mode,
            "configuredBaseUrl": !cfg.base_url.is_empty(),
            "uptimeSec": state.started_at.elapsed().as_secs(),
            "timestamp": chrono::Utc::now().to_rfc3339(),
        })),
    )
}

#[derive(Deserialize)]
struct OverviewQuery {
    force: Option<String>,
}

async fn handle_overview(
    State(state): State<AppState>,
    Query(q): Query<OverviewQuery>,
) -> impl IntoResponse {
    let force = q.force.as_deref() == Some("1") || q.force.as_deref() == Some("true");
    let snap = state.cmk.get_snapshot(force).await;
    ([(header::CACHE_CONTROL, "no-store")], Json(snap))
}

async fn handle_get_config(State(state): State<AppState>) -> impl IntoResponse {
    let cfg = state.cmk.get_effective_config().await;
    Json(json!({
        "mode": cfg.mode,
        "baseUrl": cfg.base_url,
        "site": cfg.site,
        "username": cfg.username,
        "hasSecret": !cfg.secret.is_empty(),
        "insecureTls": cfg.insecure_tls,
    }))
}

async fn handle_post_config(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    if !state.check_rate_limit(&format!("cfg:{}", peer.ip()), 30) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"ok": false, "error": "Terlalu banyak permintaan. Coba lagi sebentar."})),
        );
    }

    if body.get("action").and_then(|v| v.as_str()) == Some("test") {
        let cur = state.cmk.get_effective_config().await;
        let secret = match body.get("secret").and_then(|v| v.as_str()) {
            Some(s) if !s.is_empty() && s != "••••••••" => s.trim().to_string(),
            _ => cur.secret,
        };
        let candidate = RuntimeConnectionConfig {
            mode: "live".into(),
            base_url: body
                .get("baseUrl")
                .and_then(|v| v.as_str())
                .map(normalize_base_url)
                .unwrap_or(cur.base_url),
            site: body
                .get("site")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .unwrap_or(cur.site),
            username: body
                .get("username")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .unwrap_or(cur.username),
            secret,
            insecure_tls: body
                .get("insecureTls")
                .and_then(|v| v.as_bool())
                .unwrap_or(cur.insecure_tls),
        };
        if candidate.base_url.is_empty() {
            return (
                StatusCode::BAD_REQUEST,
                Json(
                    json!({"ok": false, "error": "Mohon isi Checkmk Server URL terlebih dahulu."}),
                ),
            );
        }
        return match state.cmk.test_connection(&candidate).await {
            Ok(snap) => (
                StatusCode::OK,
                Json(json!({
                    "ok": true,
                    "message": format!(
                        "Terhubung! Ditemukan {} host & {} service ({}ms).",
                        snap.summary.hosts_total, snap.summary.services_total, snap.connection.latency_ms
                    ),
                    "hostsTotal": snap.summary.hosts_total,
                    "servicesTotal": snap.summary.services_total,
                    "latencyMs": snap.connection.latency_ms
                })),
            ),
            Err(e) => (
                StatusCode::BAD_GATEWAY,
                Json(json!({"ok": false, "error": e})),
            ),
        };
    }

    match state.cmk.save_config(body).await {
        Ok(cfg) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "config": {
                    "mode": cfg.mode,
                    "baseUrl": cfg.base_url,
                    "site": cfg.site,
                    "username": cfg.username,
                    "hasSecret": !cfg.secret.is_empty(),
                    "insecureTls": cfg.insecure_tls,
                }
            })),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": e})),
        ),
    }
}

async fn handle_acknowledge(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    if !state.check_rate_limit(&format!("ack:{}", peer.ip()), 60) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"ok": false, "error": "Batas laju Acknowledge tercapai."})),
        );
    }

    let id = body.get("id").and_then(|v| v.as_str()).unwrap_or_default();
    let kind = body
        .get("kind")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let host_name = body
        .get("hostName")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let svc = body.get("serviceDescription").and_then(|v| v.as_str());
    let comment = body
        .get("comment")
        .and_then(|v| v.as_str())
        .unwrap_or("Acknowledged dari Checkmk NOC Rust");

    if id.is_empty() || kind.is_empty() || host_name.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "Parameter target alert tidak lengkap."})),
        );
    }

    match state
        .cmk
        .acknowledge(id, kind, host_name, svc, comment)
        .await
    {
        Ok(()) => (StatusCode::OK, Json(json!({"ok": true}))),
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"ok": false, "error": e})),
        ),
    }
}

async fn handle_export(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let snap = state.cmk.get_snapshot(false).await;
    let fmt = q.get("format").map(|s| s.as_str()).unwrap_or("csv");
    let sep = if fmt == "csv_semi" { ';' } else { ',' };
    let stamp = chrono::Utc::now().format("%Y%m%d_%H%M%S");

    if fmt == "xls" {
        let mut html = String::from(
            "<html><head><meta charset=\"utf-8\"></head><body><table border=\"1\">\
            <tr style=\"background:#0f172a;color:#ffffff;font-weight:bold\">\
            <th>Host</th><th>IP Address</th><th>Folder</th><th>Status</th>\
            <th>CPU (%)</th><th>RAM (%)</th><th>SSD/HDD Tipe</th><th>SSD/HDD Health (%)</th>\
            <th>RTT (ms)</th><th>Service OK</th><th>WARN</th><th>CRIT</th><th>Output</th></tr>",
        );
        for h in &snap.hosts {
            html.push_str(&format!(
                "<tr><td>{}</td><td>{}</td><td>{}</td><td>{:?}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                xml_esc(&h.name),
                xml_esc(&h.address),
                xml_esc(&h.folder),
                h.state,
                opt_num(h.cpu_percent),
                opt_num(h.ram_percent),
                xml_esc(h.disk_type_label.as_deref().unwrap_or("-")),
                opt_num(h.disk_health_percent),
                opt_num(h.latency_ms),
                h.services_ok,
                h.services_warn,
                h.services_crit,
                xml_esc(&h.output),
            ));
        }
        html.push_str("</table></body></html>");
        return (
            [
                (
                    header::CONTENT_TYPE,
                    "application/vnd.ms-excel; charset=utf-8",
                ),
                (
                    header::CONTENT_DISPOSITION,
                    &format!("attachment; filename=\"checkmk_noc_hosts_{stamp}.xls\""),
                ),
            ],
            html,
        )
            .into_response();
    }

    let mut csv = String::from("\u{FEFF}");
    csv.push_str(&format!(
        "Host{sep}IP Address{sep}Folder{sep}Status{sep}CPU (%){sep}RAM (%){sep}Disk Type{sep}Disk Health (%){sep}RTT (ms){sep}OK{sep}WARN{sep}CRIT{sep}Output\r\n"
    ));
    for h in &snap.hosts {
        let fields = [
            csv_cell(&h.name, sep),
            csv_cell(&h.address, sep),
            csv_cell(&h.folder, sep),
            format!("{:?}", h.state),
            opt_num(h.cpu_percent),
            opt_num(h.ram_percent),
            csv_cell(h.disk_type_label.as_deref().unwrap_or("-"), sep),
            opt_num(h.disk_health_percent),
            opt_num(h.latency_ms),
            h.services_ok.to_string(),
            h.services_warn.to_string(),
            h.services_crit.to_string(),
            csv_cell(&h.output, sep),
        ];
        csv.push_str(&fields.join(&sep.to_string()));
        csv.push_str("\r\n");
    }

    (
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8"),
            (
                header::CONTENT_DISPOSITION,
                &format!("attachment; filename=\"checkmk_noc_hosts_{stamp}.csv\""),
            ),
        ],
        csv,
    )
        .into_response()
}

async fn handle_get_settings(State(state): State<AppState>) -> impl IntoResponse {
    Json(state.store.load_public_json().await)
}

async fn handle_post_settings(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    match state.store.update_settings(body).await {
        Ok(pub_cfg) => (
            StatusCode::OK,
            Json(json!({"ok": true, "settings": pub_cfg})),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": e})),
        ),
    }
}

async fn handle_upsert_contact(
    State(state): State<AppState>,
    Json(profile): Json<HostContactProfile>,
) -> impl IntoResponse {
    if profile.host_name.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "Nama host wajib diisi."})),
        );
    }
    match state.store.upsert_contact(profile).await {
        Ok(()) => {
            state.cmk.invalidate_cache().await;
            (StatusCode::OK, Json(json!({"ok": true})))
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": e})),
        ),
    }
}

async fn handle_delete_contact(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let host_name = q.get("hostName").map(|s| s.as_str()).unwrap_or_default();
    if host_name.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "Parameter hostName kosong."})),
        );
    }
    match state.store.delete_contact(host_name).await {
        Ok(()) => {
            state.cmk.invalidate_cache().await;
            (StatusCode::OK, Json(json!({"ok": true})))
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": e})),
        ),
    }
}

async fn handle_test_notification(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    if !state.check_rate_limit(&format!("notify_test:{}", peer.ip()), 15) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"ok": false, "error": "Terlalu banyak percobaan tes notifikasi."})),
        );
    }

    let channel = body
        .get("channel")
        .and_then(|v| v.as_str())
        .unwrap_or("TELEGRAM")
        .to_ascii_uppercase();
    let raw = state.store.load_raw().await;
    let inc = IncidentPayload {
        host_name: "NOC-TEST-HOST".into(),
        host_address: "127.0.0.1".into(),
        folder: "/noc_test".into(),
        service_description: Some("Connectivity_Check".into()),
        severity: "CRITICAL".into(),
        output: "Pesan uji coba dari Checkmk NOC Command Center (Rust Edition).".into(),
        duration_seconds: 120,
        is_test: true,
    };

    let res = match channel.as_str() {
        "EMAIL" => {
            let to = body
                .get("target")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(&raw.smtp.default_to);
            send_smtp_email(
                &raw.smtp,
                to,
                "[TEST ALERT] Checkmk NOC Command Center (Rust)",
                "Uji coba pengiriman notifikasi SMTP dari Checkmk NOC Rust berhasil.",
            )
            .await
        }
        "WHATSAPP" => {
            let to = body
                .get("target")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(&raw.whatsapp.default_target);
            send_whatsapp_webhook(
                &raw.whatsapp,
                to,
                &format!(
                    "[TEST ALERT] Checkmk NOC Rust — Host {} berhasil menguji kanal WhatsApp.",
                    inc.host_name
                ),
            )
            .await
        }
        _ => {
            let chat = body
                .get("target")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(&raw.telegram.default_chat_id);
            send_telegram_message(
                &raw.telegram,
                chat,
                "<b>[TEST ALERT] Checkmk NOC Command Center (Rust)</b>\nKanal Telegram terhubung dengan baik.",
            )
            .await
        }
    };

    match res {
        Ok(()) => (
            StatusCode::OK,
            Json(
                json!({"ok": true, "message": format!("Tes notifikasi {channel} berhasil dikirim!")}),
            ),
        ),
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"ok": false, "error": e})),
        ),
    }
}

async fn handle_send_host_notification(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    if !state.check_rate_limit(&format!("notify_host:{}", peer.ip()), 20) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"ok": false, "error": "Terlalu banyak permintaan pengiriman alert."})),
        );
    }

    let host_name = body
        .get("hostName")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .trim();
    if host_name.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "Nama host tidak boleh kosong."})),
        );
    }

    let include_supervisor = body
        .get("includeSupervisor")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let custom_note = body
        .get("note")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .trim();

    let settings = state.store.load_raw().await;
    if !settings.smtp.enabled && !settings.telegram.enabled && !settings.whatsapp.enabled {
        return (
            StatusCode::BAD_REQUEST,
            Json(
                json!({"ok": false, "error": "Aktifkan minimal 1 kanal (SMTP Email / Telegram / WhatsApp) di menu Settings terlebih dahulu."}),
            ),
        );
    }

    let snap = state.cmk.get_snapshot(false).await;
    let host = snap.hosts.iter().find(|h| h.name == host_name);
    let host_alerts: Vec<crate::types::AlertItem> = snap
        .alerts
        .iter()
        .filter(|a| {
            a.host_name == host_name && (a.kind == "SERVICE" || a.device_category == "INFRA")
        })
        .cloned()
        .collect();

    let results = if !host_alerts.is_empty() {
        let mut all_res =
            dispatch_scheduled_digest(&state.store, &settings, "PIC", "MANUAL", &host_alerts).await;
        if all_res.is_empty() {
            all_res =
                dispatch_scheduled_digest(&state.store, &settings, "NOC", "MANUAL", &host_alerts)
                    .await;
        }
        if include_supervisor {
            let mut sup_res = dispatch_scheduled_digest(
                &state.store,
                &settings,
                "ATASAN",
                "MANUAL",
                &host_alerts,
            )
            .await;
            all_res.append(&mut sup_res);
        }
        all_res
    } else {
        let inc = IncidentPayload {
            host_name: host_name.to_string(),
            host_address: host
                .map(|h| h.address.clone())
                .unwrap_or_else(|| "-".to_string()),
            folder: host
                .map(|h| h.folder.clone())
                .unwrap_or_else(|| "/".to_string()),
            service_description: Some("Laporan Status Host".to_string()),
            severity: "INFO".to_string(),
            output: if custom_note.is_empty() {
                "Seluruh service perangkat ini saat ini terpantau normal.".to_string()
            } else {
                custom_note.to_string()
            },
            duration_seconds: host.map(|h| h.state_age_seconds).unwrap_or(0),
            is_test: false,
        };
        dispatch_incident(&state.store, &settings, &inc, true, include_supervisor).await
    };
    if results.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "ok": false,
                "error": "Belum ada alamat Email / No. WA / Telegram tujuan yang diisi untuk host ini (atau Default di Settings)."
            })),
        );
    }

    let ok_cnt = results.iter().filter(|r| r.status == "OK").count();
    let fail_cnt = results.len() - ok_cnt;
    let first_err = results.iter().find_map(|r| r.error.clone());

    if ok_cnt > 0 {
        (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "message": format!("Terkirim ke {ok_cnt} tujuan{}", if fail_cnt > 0 { format!(" ({fail_cnt} gagal)") } else { String::new() }),
                "results": results
            })),
        )
    } else {
        (
            StatusCode::BAD_GATEWAY,
            Json(json!({
                "ok": false,
                "error": first_err.unwrap_or_else(|| "Semua pengiriman notifikasi gagal.".to_string()),
                "results": results
            })),
        )
    }
}

fn opt_num(v: Option<f64>) -> String {
    v.map(|n| format!("{n:.1}")).unwrap_or_default()
}

fn csv_cell(s: &str, sep: char) -> String {
    let clean = s.replace(['\r', '\n'], " ");
    if clean.contains(sep) || clean.contains('"') {
        format!("\"{}\"", clean.replace('"', "\"\""))
    } else {
        clean
    }
}

fn xml_esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

async fn shutdown_signal(shutdown_tx: watch::Sender<bool>) {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }

    let _ = shutdown_tx.send(true);
    info!("Shutdown signal received, stopping HTTP server");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_origin_and_checks_constant_time_equality() {
        assert_eq!(
            extract_origin("http://192.168.55.112:8081/cmk/check_mk/").as_deref(),
            Some("http://192.168.55.112:8081")
        );
        assert_eq!(
            extract_origin("https://cmk.example.com/site").as_deref(),
            Some("https://cmk.example.com")
        );
        assert!(extract_origin("").is_none());

        assert!(constant_time_eq(b"secret-123", b"secret-123"));
        assert!(!constant_time_eq(b"secret-123", b"secret-124"));
        assert!(!constant_time_eq(b"short", b"longer-token"));
    }
}
