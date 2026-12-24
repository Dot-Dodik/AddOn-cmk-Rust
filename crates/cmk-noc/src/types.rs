use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[allow(clippy::upper_case_acronyms)]
pub enum HostState {
    UP,
    DOWN,
    UNREACH,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[allow(clippy::upper_case_acronyms)]
pub enum ServiceState {
    OK,
    WARN,
    CRIT,
    UNKNOWN,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PerfMetric {
    pub label: String,
    pub value: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warn: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crit: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CmkHost {
    pub name: String,
    pub alias: String,
    pub address: String,
    pub folder: String,
    pub state: HostState,
    pub acknowledged: bool,
    pub in_downtime: bool,
    pub output: String,
    pub last_check: String,
    pub state_age_seconds: u64,
    pub services_ok: u32,
    pub services_warn: u32,
    pub services_crit: u32,
    pub services_unknown: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ram_percent: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_health_percent: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_type_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<f64>,
    /// "INFRA" (Router/MikroTik/Ruijie/AP/Switch/Server 24x7) or "ENDPOINT" (PC/Laptop/PDA)
    pub device_category: String,
    /// Count of CRITICAL services on DOWN endpoint restricted strictly to Health_Battery & Storage_Health
    #[serde(default)]
    pub down_hw_crit: u32,
    /// Count of WARNING services on DOWN endpoint restricted strictly to Health_Battery & Storage_Health
    #[serde(default)]
    pub down_hw_warn: u32,
    /// Per-device Global Health score (0.0 - 100.0).
    /// Online: all services. Offline ENDPOINT (PC/Laptop/PDA): only Health_Battery & Storage_Health. Offline INFRA: 0.0.
    #[serde(default)]
    pub health_score: f64,
    /// "SEHAT" | "WASPADA" | "KRITIS" | "OFFLINE"
    #[serde(default)]
    pub health_status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CmkService {
    pub id: String,
    pub host_name: String,
    pub description: String,
    pub state: ServiceState,
    pub acknowledged: bool,
    pub in_downtime: bool,
    pub output: String,
    pub perf_data: String,
    pub metrics: Vec<PerfMetric>,
    pub last_check: String,
    pub state_age_seconds: u64,
    pub check_command: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlertItem {
    pub id: String,
    pub kind: String,     // "HOST" | "SERVICE"
    pub severity: String, // "DOWN" | "CRITICAL" | "WARNING"
    pub host_name: String,
    pub host_address: String,
    pub folder: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_description: Option<String>,
    pub output: String,
    pub duration_seconds: u64,
    pub acknowledged: bool,
    pub in_downtime: bool,
    pub device_category: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FleetSummary {
    pub hosts_total: u32,
    pub hosts_up: u32,
    pub hosts_down: u32,
    pub hosts_unreach: u32,
    pub services_total: u32,
    pub services_ok: u32,
    pub services_warn: u32,
    pub services_crit: u32,
    pub services_unknown: u32,
    pub unhandled_problems: u32,
    pub health_score: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avg_cpu_percent: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avg_ram_percent: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avg_disk_health_percent: Option<f64>,
    pub degraded_disks_count: u32,
    pub infra_total: u32,
    pub infra_up: u32,
    pub infra_down: u32,
    pub infra_crit_up: u32,
    pub endpoint_total: u32,
    pub endpoint_up: u32,
    pub endpoint_down: u32,
    pub down_hw_crit_hosts: u32,
    pub down_hw_crit_services: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionInfo {
    pub mode: String,            // "live" | "mock"
    pub configured_mode: String, // "auto" | "live" | "mock"
    pub base_url: String,
    pub site: String,
    pub connected: bool,
    pub latency_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>, // "livestatus" | "rest"
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub has_secret: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DashboardSnapshot {
    pub timestamp: String,
    pub connection: ConnectionInfo,
    pub summary: FleetSummary,
    pub hosts: Vec<CmkHost>,
    pub services: Vec<CmkService>,
    pub alerts: Vec<AlertItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeConnectionConfig {
    pub mode: String,
    pub base_url: String,
    pub site: String,
    pub username: String,
    pub secret: String,
    pub insecure_tls: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SmtpConfig {
    pub enabled: bool,
    pub host: String,
    pub port: u16,
    pub username: String,
    #[serde(default)]
    pub password: String,
    pub from_header: String,
    pub starttls: bool,
    pub default_to: String,
    #[serde(default)]
    pub default_supervisor_to: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramConfig {
    pub enabled: bool,
    #[serde(default)]
    pub bot_token: String,
    pub default_chat_id: String,
    pub default_thread_id: String,
    #[serde(default)]
    pub default_supervisor_chat_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WhatsAppConfig {
    pub enabled: bool,
    pub webhook_url: String,
    #[serde(default)]
    pub bearer_token: String,
    pub default_target: String,
    #[serde(default)]
    pub default_supervisor_target: String,
}

fn default_schedule_mode() -> String {
    "daily_schedule".to_string()
}

fn default_tz_offset() -> i32 {
    7
}

fn default_noc_times() -> Vec<String> {
    vec!["08:00".to_string(), "13:00".to_string()]
}

fn default_user_times() -> Vec<String> {
    vec!["09:00".to_string(), "14:00".to_string()]
}

fn default_sup_times() -> Vec<String> {
    vec!["16:00".to_string()]
}

fn default_signature_title() -> String {
    "Monitoring Center".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlertRulesConfig {
    pub auto_dispatch_enabled: bool,
    pub poll_interval_sec: u64,
    pub cooldown_minutes: u64,
    pub escalate_to_supervisor_after_min: u64,
    pub notify_up_critical: bool,
    pub notify_up_warning: bool,
    pub notify_host_down: bool,
    /// "daily_schedule" | "interval" | "both"
    #[serde(default = "default_schedule_mode")]
    pub schedule_mode: String,
    /// UTC offset in hours (default 7 for WIB / Asia/Jakarta)
    #[serde(default = "default_tz_offset")]
    pub timezone_offset_hours: i32,
    #[serde(default)]
    pub schedule_weekdays_only: bool,
    #[serde(default = "default_noc_times")]
    pub noc_schedule_times: Vec<String>,
    #[serde(default = "default_user_times")]
    pub user_schedule_times: Vec<String>,
    #[serde(default = "default_sup_times")]
    pub supervisor_schedule_times: Vec<String>,
    #[serde(default = "default_signature_title")]
    pub signature_title: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContactPerson {
    pub name: String,
    pub email: String,
    pub telegram_chat_id: String,
    pub whatsapp_number: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostContactProfile {
    pub host_name: String,
    pub device_type: String,
    pub pic: ContactPerson,
    pub it_ops: ContactPerson,
    pub supervisor: ContactPerson,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationLogEntry {
    pub timestamp: String,
    pub channel: String,
    pub role: String,
    pub host_name: String,
    pub recipient: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NocSettings {
    pub smtp: SmtpConfig,
    pub telegram: TelegramConfig,
    pub whatsapp: WhatsAppConfig,
    pub alert_rules: AlertRulesConfig,
    pub contacts: HashMap<String, HostContactProfile>,
    pub logs: Vec<NotificationLogEntry>,
}

impl Default for NocSettings {
    fn default() -> Self {
        Self {
            smtp: SmtpConfig {
                enabled: false,
                host: String::new(),
                port: 587,
                username: String::new(),
                password: String::new(),
                from_header: "Checkmk NOC Alert <alert@company.local>".to_string(),
                starttls: true,
                default_to: String::new(),
                default_supervisor_to: String::new(),
            },
            telegram: TelegramConfig {
                enabled: false,
                bot_token: String::new(),
                default_chat_id: String::new(),
                default_thread_id: String::new(),
                default_supervisor_chat_id: String::new(),
            },
            whatsapp: WhatsAppConfig {
                enabled: false,
                webhook_url: String::new(),
                bearer_token: String::new(),
                default_target: String::new(),
                default_supervisor_target: String::new(),
            },
            alert_rules: AlertRulesConfig {
                auto_dispatch_enabled: false,
                poll_interval_sec: 30,
                cooldown_minutes: 15,
                escalate_to_supervisor_after_min: 15,
                notify_up_critical: true,
                notify_up_warning: false,
                notify_host_down: true,
                schedule_mode: default_schedule_mode(),
                timezone_offset_hours: default_tz_offset(),
                schedule_weekdays_only: false,
                noc_schedule_times: default_noc_times(),
                user_schedule_times: default_user_times(),
                supervisor_schedule_times: default_sup_times(),
                signature_title: default_signature_title(),
            },
            contacts: HashMap::new(),
            logs: Vec::new(),
        }
    }
}
