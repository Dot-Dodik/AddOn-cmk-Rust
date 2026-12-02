use crate::mock_data::{acknowledge_mock_target, build_alerts_and_summary, generate_mock_snapshot};
use crate::perfdata::{enrich_hosts_with_telemetry, extract_rtt_ms, parse_perf_data};
use crate::store::SettingsStore;
use crate::types::{
    CmkHost, CmkService, ConnectionInfo, DashboardSnapshot, HostState, RuntimeConnectionConfig,
    ServiceState,
};
use chrono::{TimeZone, Utc};
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use tracing::warn;

const SNAPSHOT_TTL: Duration = Duration::from_secs(4);

pub struct CmkClientManager {
    data_dir: PathBuf,
    store: Arc<SettingsStore>,
    client_secure: Client,
    client_insecure: Client,
    cache: RwLock<Option<(String, Instant, DashboardSnapshot)>>,
}

impl CmkClientManager {
    pub fn new(data_dir: impl AsRef<Path>, store: Arc<SettingsStore>) -> Self {
        let client_secure = build_pooled_http_client(false)
            .expect("Gagal menginisialisasi HTTP connection pool standar");
        let client_insecure = build_pooled_http_client(true)
            .expect("Gagal menginisialisasi HTTP connection pool TLS LAN");
        Self {
            data_dir: data_dir.as_ref().to_path_buf(),
            store,
            client_secure,
            client_insecure,
            cache: RwLock::new(None),
        }
    }

    fn http_client(&self, insecure_tls: bool) -> &Client {
        if insecure_tls {
            &self.client_insecure
        } else {
            &self.client_secure
        }
    }

    async fn load_custom_device_types(&self) -> HashMap<String, String> {
        let settings = self.store.load_raw().await;
        settings
            .contacts
            .into_iter()
            .filter(|(_, p)| !p.device_type.trim().is_empty())
            .map(|(k, p)| (k, p.device_type))
            .collect()
    }

    fn config_path(&self) -> PathBuf {
        self.data_dir.join("cmk-connection.json")
    }

    pub async fn get_effective_config(&self) -> RuntimeConnectionConfig {
        let saved: Option<RuntimeConnectionConfig> =
            match tokio::fs::read_to_string(self.config_path()).await {
                Ok(raw) => serde_json::from_str(&raw).ok(),
                Err(_) => None,
            };

        let env_mode = std::env::var("CMK_MODE")
            .unwrap_or_else(|_| "auto".to_string())
            .to_ascii_lowercase();
        let default_mode = match env_mode.as_str() {
            "live" | "mock" => env_mode,
            _ => "auto".to_string(),
        };

        if let Some(mut cfg) = saved {
            cfg.base_url = normalize_base_url(&cfg.base_url);
            if cfg.site.trim().is_empty() {
                cfg.site = "cmk".to_string();
            }
            if cfg.username.trim().is_empty() {
                cfg.username = "automation".to_string();
            }
            return cfg;
        }

        RuntimeConnectionConfig {
            mode: default_mode,
            base_url: normalize_base_url(&std::env::var("CMK_BASE_URL").unwrap_or_default()),
            site: std::env::var("CMK_SITE")
                .unwrap_or_else(|_| "cmk".to_string())
                .trim()
                .to_string(),
            username: std::env::var("CMK_USERNAME")
                .unwrap_or_else(|_| "automation".to_string())
                .trim()
                .to_string(),
            secret: std::env::var("CMK_SECRET")
                .unwrap_or_default()
                .trim()
                .to_string(),
            insecure_tls: std::env::var("CMK_INSECURE_TLS")
                .unwrap_or_else(|_| "true".to_string())
                .eq_ignore_ascii_case("true"),
        }
    }

    pub async fn save_config(&self, incoming: Value) -> Result<RuntimeConnectionConfig, String> {
        let cur = self.get_effective_config().await;
        let mode = incoming
            .get("mode")
            .and_then(|v| v.as_str())
            .unwrap_or(&cur.mode)
            .to_string();
        let base_url = incoming
            .get("baseUrl")
            .and_then(|v| v.as_str())
            .map(normalize_base_url)
            .unwrap_or(cur.base_url);
        let site = incoming
            .get("site")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .unwrap_or(cur.site);
        let username = incoming
            .get("username")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .unwrap_or(cur.username);
        let secret = match incoming.get("secret").and_then(|v| v.as_str()) {
            Some(s) if !s.is_empty() && s != "••••••••" => s.trim().to_string(),
            _ => cur.secret,
        };
        let insecure_tls = incoming
            .get("insecureTls")
            .and_then(|v| v.as_bool())
            .unwrap_or(cur.insecure_tls);

        let merged = RuntimeConnectionConfig {
            mode,
            base_url,
            site,
            username,
            secret,
            insecure_tls,
        };

        tokio::fs::create_dir_all(&self.data_dir)
            .await
            .map_err(|e| format!("Gagal membuat direktori data: {e}"))?;
        let final_path = self.config_path();
        let tmp_path = self.data_dir.join("cmk-connection.json.tmp");
        let serialized = serde_json::to_string_pretty(&merged)
            .map_err(|e| format!("Gagal serialisasi konfigurasi: {e}"))?;
        tokio::fs::write(&tmp_path, serialized)
            .await
            .map_err(|e| format!("Gagal menulis konfigurasi sementara: {e}"))?;
        tokio::fs::rename(&tmp_path, &final_path)
            .await
            .map_err(|e| format!("Gagal menyimpan konfigurasi: {e}"))?;

        self.invalidate_cache().await;
        Ok(merged)
    }

    pub async fn invalidate_cache(&self) {
        let mut guard = self.cache.write().await;
        *guard = None;
    }

    pub async fn get_snapshot(&self, force_refresh: bool) -> DashboardSnapshot {
        let cfg = self.get_effective_config().await;
        let cache_key = format!("{}|{}|{}|{}", cfg.mode, cfg.base_url, cfg.site, cfg.username);

        if !force_refresh {
            let guard = self.cache.read().await;
            if let Some((k, at, snap)) = guard.as_ref() {
                if k == &cache_key && at.elapsed() < SNAPSHOT_TTL {
                    return snap.clone();
                }
            }
        }

        let has_secret = !cfg.secret.is_empty();
        if cfg.mode == "mock" || (cfg.mode == "auto" && cfg.base_url.is_empty()) {
            return generate_mock_snapshot(&cfg.mode, &cfg.base_url, &cfg.site, has_secret, None);
        }

        let custom_types = self.load_custom_device_types().await;
        let client = self.http_client(cfg.insecure_tls);
        match fetch_live_snapshot(client, &cfg, &custom_types, false).await {
            Ok(snap) => {
                let mut guard = self.cache.write().await;
                *guard = Some((cache_key, Instant::now(), snap.clone()));
                snap
            }
            Err(err) => {
                warn!(error = %err, base_url = %cfg.base_url, "Live Checkmk fetch failed");
                generate_mock_snapshot(
                    &cfg.mode,
                    &cfg.base_url,
                    &cfg.site,
                    has_secret,
                    Some(err),
                )
            }
        }
    }

    pub async fn test_connection(&self, candidate: &RuntimeConnectionConfig) -> Result<DashboardSnapshot, String> {
        let custom_types = self.load_custom_device_types().await;
        let client = self.http_client(candidate.insecure_tls);
        fetch_live_snapshot(client, candidate, &custom_types, true).await
    }

    pub async fn acknowledge(
        &self,
        id: &str,
        kind: &str,
        host_name: &str,
        service_description: Option<&str>,
        comment: &str,
    ) -> Result<(), String> {
        let cfg = self.get_effective_config().await;
        if cfg.mode == "mock" || cfg.base_url.is_empty() || cfg.secret.is_empty() {
            acknowledge_mock_target(id);
            self.invalidate_cache().await;
            return Ok(());
        }

        let client = self.http_client(cfg.insecure_tls);
        let api_base = build_api_base_url(&cfg.base_url, &cfg.site);
        let auth = format!("Bearer {} {}", cfg.username, cfg.secret);

        let (endpoint, payload) = if kind.eq_ignore_ascii_case("HOST") {
            (
                format!("{api_base}/domain-types/acknowledge/collections/host"),
                json!({
                    "acknowledge_type": "host",
                    "host_name": host_name,
                    "comment": comment,
                    "sticky": true,
                    "persistent": false,
                    "notify": false
                }),
            )
        } else {
            (
                format!("{api_base}/domain-types/acknowledge/collections/service"),
                json!({
                    "acknowledge_type": "service",
                    "host_name": host_name,
                    "service_description": service_description.unwrap_or_default(),
                    "comment": comment,
                    "sticky": true,
                    "persistent": false,
                    "notify": false
                }),
            )
        };

        let resp = client
            .post(&endpoint)
            .header("Authorization", auth)
            .header("Accept", "application/json")
            .json(&payload)
            .send()
            .await
            .map_err(|e| format!("Gagal menghubungi REST API Checkmk: {e}"))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(format!("Acknowledge ditolak Checkmk (HTTP {status}): {body}"));
        }

        self.invalidate_cache().await;
        Ok(())
    }
}

pub fn normalize_base_url(raw: &str) -> String {
    let mut clean = raw.trim().to_string();
    if clean.is_empty() {
        return clean;
    }
    if !clean.starts_with("http://") && !clean.starts_with("https://") {
        let scheme = if clean.contains(":443") || clean.contains(":8443") {
            "https"
        } else {
            "http"
        };
        clean = format!("{scheme}://{clean}");
    }
    if let Some(idx) = clean.find(['?', '#']) {
        clean.truncate(idx);
    }
    clean = clean.trim_end_matches('/').to_string();
    for suffix in ["/check_mk/index.py", "/check_mk/login.py", "/check_mk/dashboard.py", "/check_mk"] {
        if clean.to_ascii_lowercase().ends_with(suffix) {
            let new_len = clean.len() - suffix.len();
            clean.truncate(new_len);
        }
    }
    clean.trim_end_matches('/').to_string()
}

pub fn build_api_base_url(base_url: &str, site: &str) -> String {
    let clean_base = normalize_base_url(base_url);
    if clean_base.ends_with("/check_mk/api/1.0") {
        return clean_base;
    }
    let clean_site = site.trim_matches('/');
    if !clean_site.is_empty() && clean_base.ends_with(&format!("/{clean_site}")) {
        return format!("{clean_base}/check_mk/api/1.0");
    }
    if clean_site.is_empty() {
        format!("{clean_base}/check_mk/api/1.0")
    } else {
        format!("{clean_base}/{clean_site}/check_mk/api/1.0")
    }
}

fn build_pooled_http_client(insecure_tls: bool) -> Result<Client, String> {
    Client::builder()
        .timeout(Duration::from_secs(15))
        .connect_timeout(Duration::from_secs(5))
        .pool_idle_timeout(Duration::from_secs(90))
        .pool_max_idle_per_host(12)
        .tcp_keepalive(Duration::from_secs(60))
        .tcp_nodelay(true)
        .danger_accept_invalid_certs(insecure_tls)
        .build()
        .map_err(|e| format!("Gagal menginisialisasi HTTP client: {e}"))
}

async fn verify_rest_auth(client: &Client, cfg: &RuntimeConnectionConfig) -> Result<(), String> {
    let api_base = build_api_base_url(&cfg.base_url, &cfg.site);
    let auth = format!("Bearer {} {}", cfg.username, cfg.secret);
    let url = format!("{api_base}/version");
    let resp = client
        .get(&url)
        .header("Authorization", auth)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|e| format!("Gagal memverifikasi REST API Checkmk: {e}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        return Err(format!(
            "Autentikasi Automation Secret ditolak Checkmk (HTTP {status}). Periksa Username & Secret."
        ));
    }
    Ok(())
}

async fn fetch_live_snapshot(
    client: &Client,
    cfg: &RuntimeConnectionConfig,
    custom_types: &HashMap<String, String>,
    validate_secret: bool,
) -> Result<DashboardSnapshot, String> {
    if cfg.base_url.is_empty() {
        return Err("Base URL Checkmk belum diisi.".to_string());
    }

    // When clicking "Tes Koneksi API" with a secret filled in, verify the REST credentials explicitly
    if validate_secret && !cfg.secret.is_empty() {
        verify_rest_auth(client, cfg).await?;
    }

    // Fast Path (~15-35ms): Direct Rust CGI Livestatus Socket Bridge (`/<site>/cmk_excel?action=api_noc_live`).
    // Bypasses Python WSGI REST API HATEOAS serialization overhead while keeping REST API for Acknowledge!
    let bridge_started = Instant::now();
    match fetch_via_cgi_bridge(client, cfg, bridge_started, custom_types).await {
        Ok(snap) => return Ok(snap),
        Err(bridge_err) => {
            if cfg.secret.is_empty() {
                return Err(bridge_err);
            }
        }
    }

    // Fallback Path: Standard Checkmk REST API v1.0 (used when connecting to external Checkmk without Rust CGI add-on)
    let rest_started = Instant::now();
    fetch_via_rest_api(client, cfg, rest_started, custom_types).await
}

async fn fetch_via_rest_api(
    client: &Client,
    cfg: &RuntimeConnectionConfig,
    started: Instant,
    custom_types: &HashMap<String, String>,
) -> Result<DashboardSnapshot, String> {
    let api_base = build_api_base_url(&cfg.base_url, &cfg.site);
    let auth = format!("Bearer {} {}", cfg.username, cfg.secret);

    let host_cols = [
        "name",
        "alias",
        "address",
        "filename",
        "state",
        "acknowledged",
        "scheduled_downtime_depth",
        "plugin_output",
        "last_check",
        "last_state_change",
        "num_services_ok",
        "num_services_warn",
        "num_services_crit",
        "num_services_unknown",
    ];
    let svc_cols = [
        "host_name",
        "description",
        "state",
        "acknowledged",
        "scheduled_downtime_depth",
        "plugin_output",
        "perf_data",
        "last_check",
        "last_state_change",
        "check_command",
    ];

    let mut host_url = format!("{api_base}/domain-types/host/collections/all?");
    for (i, c) in host_cols.iter().enumerate() {
        if i > 0 {
            host_url.push('&');
        }
        host_url.push_str("columns=");
        host_url.push_str(c);
    }

    let mut svc_url = format!("{api_base}/domain-types/service/collections/all?");
    for (i, c) in svc_cols.iter().enumerate() {
        if i > 0 {
            svc_url.push('&');
        }
        svc_url.push_str("columns=");
        svc_url.push_str(c);
    }

    let (host_res, svc_res) = tokio::try_join!(
        client
            .get(&host_url)
            .header("Authorization", &auth)
            .header("Accept", "application/json")
            .send(),
        client
            .get(&svc_url)
            .header("Authorization", &auth)
            .header("Accept", "application/json")
            .send()
    )
    .map_err(|e| format!("Koneksi ke REST API Checkmk gagal: {e}"))?;

    if !host_res.status().is_success() {
        let code = host_res.status();
        let txt = host_res.text().await.unwrap_or_default();
        return Err(format!("REST API Host gagal (HTTP {code}): {}", truncate_str(&txt, 220)));
    }
    if !svc_res.status().is_success() {
        let code = svc_res.status();
        let txt = svc_res.text().await.unwrap_or_default();
        return Err(format!("REST API Service gagal (HTTP {code}): {}", truncate_str(&txt, 220)));
    }

    let host_json: Value = host_res
        .json()
        .await
        .map_err(|e| format!("JSON Host Checkmk tidak valid: {e}"))?;
    let svc_json: Value = svc_res
        .json()
        .await
        .map_err(|e| format!("JSON Service Checkmk tidak valid: {e}"))?;

    let now_epoch = Utc::now().timestamp().max(0) as u64;
    let mut hosts = Vec::new();
    if let Some(items) = host_json.get("value").and_then(|v| v.as_array()) {
        for item in items {
            let ext = item.get("extensions").unwrap_or(item);
            let name = ext
                .get("name")
                .or_else(|| item.get("id"))
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            if name.is_empty() {
                continue;
            }
            let state_num = ext.get("state").and_then(|v| v.as_i64()).unwrap_or(0);
            let state = match state_num {
                1 => HostState::DOWN,
                2 => HostState::UNREACH,
                _ => HostState::UP,
            };
            let last_change = ext
                .get("last_state_change")
                .and_then(|v| v.as_u64())
                .unwrap_or(now_epoch);
            let last_check_ts = ext
                .get("last_check")
                .and_then(|v| v.as_i64())
                .unwrap_or(now_epoch as i64);

            hosts.push(CmkHost {
                alias: ext
                    .get("alias")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&name)
                    .to_string(),
                address: ext
                    .get("address")
                    .and_then(|v| v.as_str())
                    .unwrap_or("-")
                    .to_string(),
                folder: clean_folder_path(
                    ext.get("filename").and_then(|v| v.as_str()).unwrap_or("/"),
                ),
                state,
                acknowledged: as_bool_num(ext.get("acknowledged")),
                in_downtime: ext
                    .get("scheduled_downtime_depth")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0)
                    > 0,
                output: ext
                    .get("plugin_output")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                last_check: epoch_to_iso(last_check_ts),
                state_age_seconds: now_epoch.saturating_sub(last_change),
                services_ok: ext.get("num_services_ok").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
                services_warn: ext.get("num_services_warn").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
                services_crit: ext.get("num_services_crit").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
                services_unknown: ext.get("num_services_unknown").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
                name,
                cpu_percent: None,
                ram_percent: None,
                disk_health_percent: None,
                disk_type_label: None,
                latency_ms: None,
                device_category: "ENDPOINT".to_string(),
                down_hw_crit: 0,
                down_hw_warn: 0,
            });
        }
    }

    let mut services = Vec::new();
    if let Some(items) = svc_json.get("value").and_then(|v| v.as_array()) {
        for item in items {
            let ext = item.get("extensions").unwrap_or(item);
            let host_name = ext
                .get("host_name")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let description = ext
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            if host_name.is_empty() || description.is_empty() {
                continue;
            }
            let state = match ext.get("state").and_then(|v| v.as_i64()).unwrap_or(0) {
                1 => ServiceState::WARN,
                2 => ServiceState::CRIT,
                3 => ServiceState::UNKNOWN,
                _ => ServiceState::OK,
            };
            let perf_data = ext
                .get("perf_data")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let metrics = parse_perf_data(&perf_data);
            let last_change = ext
                .get("last_state_change")
                .and_then(|v| v.as_u64())
                .unwrap_or(now_epoch);
            let last_check_ts = ext
                .get("last_check")
                .and_then(|v| v.as_i64())
                .unwrap_or(now_epoch as i64);

            services.push(CmkService {
                id: format!("SVC::{host_name}::{description}"),
                host_name,
                description,
                state,
                acknowledged: as_bool_num(ext.get("acknowledged")),
                in_downtime: ext
                    .get("scheduled_downtime_depth")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0)
                    > 0,
                output: ext
                    .get("plugin_output")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                perf_data,
                metrics,
                last_check: epoch_to_iso(last_check_ts),
                state_age_seconds: now_epoch.saturating_sub(last_change),
                check_command: ext
                    .get("check_command")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
            });
        }
    }

    enrich_hosts_with_telemetry(&mut hosts, &services, Some(custom_types));
    let (alerts, summary) = build_alerts_and_summary(&hosts, &services);

    Ok(DashboardSnapshot {
        timestamp: Utc::now().to_rfc3339(),
        connection: ConnectionInfo {
            mode: "live".into(),
            configured_mode: cfg.mode.clone(),
            base_url: cfg.base_url.clone(),
            site: cfg.site.clone(),
            connected: true,
            latency_ms: started.elapsed().as_millis() as u64,
            source: Some("rest".into()),
            error: None,
            has_secret: !cfg.secret.is_empty(),
        },
        summary,
        hosts,
        services,
        alerts,
    })
}

async fn fetch_via_cgi_bridge(
    client: &Client,
    cfg: &RuntimeConnectionConfig,
    started: Instant,
    custom_types: &HashMap<String, String>,
) -> Result<DashboardSnapshot, String> {
    let clean_base = normalize_base_url(&cfg.base_url);
    let clean_site = cfg.site.trim_matches('/');
    let bridge_url = if clean_base.ends_with(&format!("/{clean_site}")) {
        format!("{clean_base}/cmk_excel?action=api_noc_live")
    } else {
        format!("{clean_base}/{clean_site}/cmk_excel?action=api_noc_live")
    };

    let resp = client
        .get(&bridge_url)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|e| format!("Bridge Livestatus gagal dihubungi ({bridge_url}): {e}"))?;

    if !resp.status().is_success() {
        return Err(format!(
            "Bridge Livestatus merespons HTTP {}",
            resp.status()
        ));
    }

    let payload: Value = resp
        .json()
        .await
        .map_err(|e| format!("Respons JSON Bridge tidak valid: {e}"))?;

    let now_epoch = Utc::now().timestamp().max(0) as u64;
    let mut hosts = Vec::new();
    if let Some(rows) = payload.get("hosts").and_then(|v| v.as_array()) {
        for row in rows {
            let Some(arr) = row.as_array() else { continue };
            let name = arr.first().and_then(|v| v.as_str()).unwrap_or_default().to_string();
            if name.is_empty() {
                continue;
            }
            let alias = arr.get(1).and_then(|v| v.as_str()).unwrap_or(&name).to_string();
            let address = arr.get(2).and_then(|v| v.as_str()).unwrap_or("-").to_string();
            let state = match arr.get(3).and_then(|v| v.as_i64()).unwrap_or(0) {
                1 => HostState::DOWN,
                2 => HostState::UNREACH,
                _ => HostState::UP,
            };
            let acknowledged = as_bool_num(arr.get(5));
            let in_downtime = arr.get(6).and_then(|v| v.as_i64()).unwrap_or(0) > 0;
            let output = arr.get(7).and_then(|v| v.as_str()).unwrap_or_default().to_string();
            let perf_raw = arr.get(8).and_then(|v| v.as_str()).unwrap_or_default();
            let host_metrics = parse_perf_data(perf_raw);
            let host_rta = if state == HostState::UP {
                extract_rtt_ms(&host_metrics, &output)
            } else {
                None
            };
            let last_check = arr.get(9).and_then(|v| v.as_i64()).unwrap_or(now_epoch as i64);
            let last_change = arr.get(10).and_then(|v| v.as_u64()).unwrap_or(now_epoch);
            let folder = clean_folder_path(arr.get(11).and_then(|v| v.as_str()).unwrap_or("/"));

            hosts.push(CmkHost {
                name,
                alias,
                address,
                folder,
                state,
                acknowledged,
                in_downtime,
                output,
                last_check: epoch_to_iso(last_check),
                state_age_seconds: now_epoch.saturating_sub(last_change),
                services_ok: arr.get(12).and_then(|v| v.as_u64()).unwrap_or(0) as u32,
                services_warn: arr.get(13).and_then(|v| v.as_u64()).unwrap_or(0) as u32,
                services_crit: arr.get(14).and_then(|v| v.as_u64()).unwrap_or(0) as u32,
                services_unknown: arr.get(15).and_then(|v| v.as_u64()).unwrap_or(0) as u32,
                cpu_percent: None,
                ram_percent: None,
                disk_health_percent: None,
                disk_type_label: None,
                latency_ms: host_rta,
                device_category: "ENDPOINT".to_string(),
                down_hw_crit: 0,
                down_hw_warn: 0,
            });
        }
    }

    let mut services = Vec::new();
    if let Some(rows) = payload.get("services").and_then(|v| v.as_array()) {
        for row in rows {
            let Some(arr) = row.as_array() else { continue };
            let host_name = arr.first().and_then(|v| v.as_str()).unwrap_or_default().to_string();
            let description = arr.get(1).and_then(|v| v.as_str()).unwrap_or_default().to_string();
            if host_name.is_empty() || description.is_empty() {
                continue;
            }
            let state = match arr.get(2).and_then(|v| v.as_i64()).unwrap_or(0) {
                1 => ServiceState::WARN,
                2 => ServiceState::CRIT,
                3 => ServiceState::UNKNOWN,
                _ => ServiceState::OK,
            };
            let acknowledged = as_bool_num(arr.get(4));
            let in_downtime = arr.get(5).and_then(|v| v.as_i64()).unwrap_or(0) > 0;
            let output = arr.get(6).and_then(|v| v.as_str()).unwrap_or_default().to_string();
            let perf_data = arr.get(7).and_then(|v| v.as_str()).unwrap_or_default().to_string();
            let metrics = parse_perf_data(&perf_data);
            let last_check = arr.get(8).and_then(|v| v.as_i64()).unwrap_or(now_epoch as i64);
            let last_change = arr.get(9).and_then(|v| v.as_u64()).unwrap_or(now_epoch);
            let check_command = arr.get(10).and_then(|v| v.as_str()).unwrap_or_default().to_string();

            services.push(CmkService {
                id: format!("SVC::{host_name}::{description}"),
                host_name,
                description,
                state,
                acknowledged,
                in_downtime,
                output,
                perf_data,
                metrics,
                last_check: epoch_to_iso(last_check),
                state_age_seconds: now_epoch.saturating_sub(last_change),
                check_command,
            });
        }
    }

    enrich_hosts_with_telemetry(&mut hosts, &services, Some(custom_types));
    let (alerts, summary) = build_alerts_and_summary(&hosts, &services);

    Ok(DashboardSnapshot {
        timestamp: Utc::now().to_rfc3339(),
        connection: ConnectionInfo {
            mode: "live".into(),
            configured_mode: cfg.mode.clone(),
            base_url: cfg.base_url.clone(),
            site: cfg.site.clone(),
            connected: true,
            latency_ms: started.elapsed().as_millis() as u64,
            source: Some("livestatus".into()),
            error: None,
            has_secret: !cfg.secret.is_empty(),
        },
        summary,
        hosts,
        services,
        alerts,
    })
}

fn clean_folder_path(raw: &str) -> String {
    let mut s = raw.trim().replace('\\', "/");
    if let Some(stripped) = s.strip_prefix("/wato") {
        s = stripped.to_string();
    }
    if let Some(stripped) = s.strip_suffix("/hosts.mk") {
        s = stripped.to_string();
    }
    if s.is_empty() {
        "/".to_string()
    } else if s.starts_with('/') {
        s
    } else {
        format!("/{s}")
    }
}

fn as_bool_num(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) > 0,
        _ => false,
    }
}

fn epoch_to_iso(epoch: i64) -> String {
    Utc.timestamp_opt(epoch, 0)
        .single()
        .unwrap_or_else(Utc::now)
        .to_rfc3339()
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}
