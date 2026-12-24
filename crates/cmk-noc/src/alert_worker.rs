use crate::cmk_client::CmkClientManager;
use crate::notifier::{dispatch_incident, dispatch_scheduled_digest, IncidentPayload};
use crate::perfdata::is_discovery_comm_error;
use crate::store::SettingsStore;
use crate::types::{AlertItem, AlertRulesConfig, DashboardSnapshot, HostState, ServiceState};
use chrono::{Datelike, FixedOffset, Utc, Weekday};
use dashmap::{DashMap, DashSet};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tracing::{error, info, warn};

const DISCOVERY_BOOT_DELAY: Duration = Duration::from_secs(60);
const DISCOVERY_COOLDOWN: Duration = Duration::from_secs(300);
const DISCOVERY_MAX_PER_CYCLE: usize = 5;

#[derive(Debug, Default)]
struct DiscoveryTracker {
    prev_states: HashMap<String, HostState>,
    pending_since: HashMap<String, Instant>,
    last_triggered: HashMap<String, Instant>,
}

impl DiscoveryTracker {
    fn observe_and_collect_due(&mut self, snapshot: &DashboardSnapshot, now: Instant) -> Vec<String> {
        let mut active_hosts = HashSet::with_capacity(snapshot.hosts.len());
        let mut stale_disc_hosts = HashSet::new();
        let mut agent_ok_hosts = HashSet::new();

        for svc in &snapshot.services {
            if is_discovery_comm_error(svc) {
                stale_disc_hosts.insert(svc.host_name.as_str());
            } else if svc.description.eq_ignore_ascii_case("Check_MK")
                && svc.state == ServiceState::OK
            {
                agent_ok_hosts.insert(svc.host_name.as_str());
            }
        }

        for host in &snapshot.hosts {
            active_hosts.insert(host.name.clone());
            let prev = self.prev_states.insert(host.name.clone(), host.state);
            match host.state {
                HostState::UP => {
                    let came_back_up = matches!(prev, Some(HostState::DOWN | HostState::UNREACH));
                    if stale_disc_hosts.contains(host.name.as_str()) {
                        if !came_back_up || agent_ok_hosts.contains(host.name.as_str()) {
                            // Host sudah UP (atau agen Check_MK sudah OK): antrekan segera (tetap kena cooldown).
                            self.pending_since
                                .insert(host.name.clone(), now - DISCOVERY_BOOT_DELAY);
                        } else {
                            self.pending_since.entry(host.name.clone()).or_insert(now);
                        }
                    } else if came_back_up {
                        self.pending_since.entry(host.name.clone()).or_insert(now);
                    }
                }
                HostState::DOWN | HostState::UNREACH => {
                    self.pending_since.remove(&host.name);
                }
            }
        }

        self.prev_states.retain(|k, _| active_hosts.contains(k));
        self.pending_since.retain(|k, _| active_hosts.contains(k));
        self.last_triggered.retain(|k, t| {
            active_hosts.contains(k) && now.saturating_duration_since(*t) < DISCOVERY_COOLDOWN
        });

        let mut due = Vec::new();
        let ready: Vec<String> = self
            .pending_since
            .iter()
            .filter(|(host, since)| {
                now.saturating_duration_since(**since) >= DISCOVERY_BOOT_DELAY
                    && self
                        .last_triggered
                        .get(*host)
                        .map(|t| now.saturating_duration_since(*t) >= DISCOVERY_COOLDOWN)
                        .unwrap_or(true)
            })
            .map(|(host, _)| host.clone())
            .collect();

        for host in ready.into_iter().take(DISCOVERY_MAX_PER_CYCLE) {
            self.pending_since.remove(&host);
            self.last_triggered.insert(host.clone(), now);
            due.push(host);
        }
        due
    }
}

#[derive(Debug, Clone)]
struct CooldownEntry {
    main_sent_at: Option<Instant>,
    supervisor_sent_at: Option<Instant>,
}

pub fn spawn_alert_worker(
    cmk: Arc<CmkClientManager>,
    store: Arc<SettingsStore>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let cooldowns: DashMap<String, CooldownEntry> = DashMap::new();
        let fired_slots: DashSet<String> = DashSet::new();
        let mut discovery = DiscoveryTracker::default();
        let mut last_interval_poll: Option<Instant> = None;
        let mut last_discovery_poll: Option<Instant> = None;

        info!("Background Alert Escalation & Scheduled Digest Worker started");

        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        info!("Background Alert Escalation Worker shutting down gracefully");
                        break;
                    }
                }
                _ = tokio::time::sleep(Duration::from_secs(10)) => {
                    if last_discovery_poll
                        .map(|t| t.elapsed() >= Duration::from_secs(30))
                        .unwrap_or(true)
                    {
                        last_discovery_poll = Some(Instant::now());
                        run_auto_discovery_cycle(&cmk, &mut discovery).await;
                    }
                    if let Err(err) = run_cycle(&cmk, &store, &cooldowns, &fired_slots, &mut last_interval_poll).await {
                        error!(error = %err, "Alert monitor cycle encountered error");
                    }
                }
            }
        }
    });
}

async fn run_auto_discovery_cycle(cmk: &CmkClientManager, tracker: &mut DiscoveryTracker) {
    let snapshot = cmk.get_snapshot(false).await;
    let has_livestatus_cmd = std::env::var("CMK_LIVESTATUS_ADDR")
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    if snapshot.connection.mode != "live" || (!snapshot.connection.has_secret && !has_livestatus_cmd) {
        return;
    }
    let due_hosts = tracker.observe_and_collect_due(&snapshot, Instant::now());
    for host in due_hosts {
        match cmk.trigger_service_discovery(&host).await {
            Ok(true) => info!(%host, "Triggered Checkmk service discovery refresh"),
            Ok(false) => {}
            Err(err) => warn!(%host, error = %err, "Auto service discovery refresh failed"),
        }
    }
}

fn is_alert_eligible(alert: &AlertItem, rules: &AlertRulesConfig) -> bool {
    if alert.acknowledged || alert.in_downtime {
        return false;
    }
    if alert.kind == "SERVICE" {
        // Hindari spam alert saat Check_MK Discovery baru timeout sementara pada endpoint yang baru hidup.
        if alert.device_category == "ENDPOINT"
            && alert
                .service_description
                .as_deref()
                .map(|s| s.eq_ignore_ascii_case("Check_MK Discovery"))
                .unwrap_or(false)
            && alert.output.to_ascii_lowercase().contains("timed out")
            && alert.duration_seconds < 300
        {
            return false;
        }
        match alert.severity.as_str() {
            "CRITICAL" => rules.notify_up_critical,
            "WARNING" => rules.notify_up_warning,
            _ => false,
        }
    } else {
        // Only notify HOST DOWN for 24x7 Network/Infra devices (MikroTik, Ruijie, AP, Switch, Server)
        rules.notify_host_down && alert.device_category == "INFRA"
    }
}

fn collect_due_roles(
    rules: &AlertRulesConfig,
    today: &str,
    hm: &str,
    fired_slots: &DashSet<String>,
) -> Vec<(&'static str, String)> {
    let mut due = Vec::new();
    let checks: [(&'static str, &[String]); 3] = [
        ("NOC", &rules.noc_schedule_times),
        ("PIC", &rules.user_schedule_times),
        ("ATASAN", &rules.supervisor_schedule_times),
    ];
    for (role, times) in checks {
        if times.iter().any(|t| t == hm) {
            let slot_key = format!("{today}|{role}|{hm}");
            if !fired_slots.contains(&slot_key) {
                due.push((role, slot_key));
            }
        }
    }
    due
}

async fn run_cycle(
    cmk: &CmkClientManager,
    store: &SettingsStore,
    cooldowns: &DashMap<String, CooldownEntry>,
    fired_slots: &DashSet<String>,
    last_interval_poll: &mut Option<Instant>,
) -> Result<(), String> {
    let settings = store.load_raw().await;
    if !settings.alert_rules.auto_dispatch_enabled {
        return Ok(());
    }

    let mode = settings.alert_rules.schedule_mode.as_str();
    let run_daily = mode == "daily_schedule" || mode == "both";
    let run_interval = mode == "interval" || mode == "both";

    // 1. Scheduled Daily Clock Delivery per Role (NOC / User PIC / Atasan)
    if run_daily {
        let offset_sec = settings.alert_rules.timezone_offset_hours * 3600;
        let tz = FixedOffset::east_opt(offset_sec)
            .unwrap_or_else(|| FixedOffset::east_opt(7 * 3600).unwrap());
        let local_now = Utc::now().with_timezone(&tz);
        let is_weekend = matches!(local_now.weekday(), Weekday::Sat | Weekday::Sun);

        if !(settings.alert_rules.schedule_weekdays_only && is_weekend) {
            let today = local_now.format("%Y-%m-%d").to_string();
            let hm = local_now.format("%H:%M").to_string();

            // Prune yesterday's fired schedule slot keys
            fired_slots.retain(|k| k.starts_with(&today));

            let due_roles = collect_due_roles(&settings.alert_rules, &today, &hm, fired_slots);
            if !due_roles.is_empty() {
                let snapshot = cmk.get_snapshot(false).await;
                if snapshot.connection.mode == "live" {
                    let eligible_alerts: Vec<AlertItem> = snapshot
                        .alerts
                        .iter()
                        .filter(|a| is_alert_eligible(a, &settings.alert_rules))
                        .cloned()
                        .collect();

                    for (role, slot_key) in due_roles {
                        fired_slots.insert(slot_key);
                        if !eligible_alerts.is_empty() {
                            info!(%role, %hm, count = eligible_alerts.len(), "Dispatching scheduled digest alert");
                            let _ = dispatch_scheduled_digest(
                                store,
                                &settings,
                                role,
                                &hm,
                                &eligible_alerts,
                            )
                            .await;
                        }
                    }
                }
            }
        }
    }

    // 2. Real-Time Cooldown / Interval Delivery (if mode is "interval" or "both")
    if !run_interval {
        return Ok(());
    }

    let poll_interval = Duration::from_secs(settings.alert_rules.poll_interval_sec.max(10));
    if let Some(prev) = last_interval_poll {
        if prev.elapsed() < poll_interval {
            return Ok(());
        }
    }
    *last_interval_poll = Some(Instant::now());

    let snapshot = cmk.get_snapshot(false).await;
    if snapshot.connection.mode != "live" {
        return Ok(());
    }

    let cooldown_dur = Duration::from_secs(settings.alert_rules.cooldown_minutes.max(1) * 60);
    let esc_min = settings.alert_rules.escalate_to_supervisor_after_min;

    let mut active_ids = HashSet::new();
    for alert in &snapshot.alerts {
        active_ids.insert(alert.id.clone());
    }
    cooldowns.retain(|k, _| active_ids.contains(k));

    for alert in &snapshot.alerts {
        if !is_alert_eligible(alert, &settings.alert_rules) {
            continue;
        }

        let prev = cooldowns
            .get(&alert.id)
            .map(|r| r.value().clone())
            .unwrap_or(CooldownEntry {
                main_sent_at: None,
                supervisor_sent_at: None,
            });

        let duration_min = alert.duration_seconds / 60;
        let sup_eligible = esc_min == 0 || duration_min >= esc_min;

        let need_main = prev
            .main_sent_at
            .map(|t| t.elapsed() >= cooldown_dur)
            .unwrap_or(true);
        let need_sup = sup_eligible
            && prev
                .supervisor_sent_at
                .map(|t| t.elapsed() >= cooldown_dur)
                .unwrap_or(true);

        if !need_main && !need_sup {
            continue;
        }

        let payload = IncidentPayload {
            host_name: alert.host_name.clone(),
            host_address: alert.host_address.clone(),
            folder: alert.folder.clone(),
            service_description: alert.service_description.clone(),
            severity: alert.severity.clone(),
            output: alert.output.clone(),
            duration_seconds: alert.duration_seconds,
            is_test: false,
        };

        let _ = dispatch_incident(store, &settings, &payload, need_main, need_sup).await;
        let now = Instant::now();
        cooldowns.insert(
            alert.id.clone(),
            CooldownEntry {
                main_sent_at: if need_main {
                    Some(now)
                } else {
                    prev.main_sent_at
                },
                supervisor_sent_at: if need_sup {
                    Some(now)
                } else {
                    prev.supervisor_sent_at
                },
            },
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::NocSettings;

    #[test]
    fn collects_due_roles_once_per_slot() {
        let mut rules = NocSettings::default().alert_rules;
        rules.noc_schedule_times = vec!["08:00".into(), "13:00".into()];
        rules.user_schedule_times = vec!["09:00".into()];
        rules.supervisor_schedule_times = vec!["16:00".into()];

        let fired = DashSet::new();
        let due_08 = collect_due_roles(&rules, "2026-12-04", "08:00", &fired);
        assert_eq!(due_08.len(), 1);
        assert_eq!(due_08[0].0, "NOC");

        fired.insert(due_08[0].1.clone());
        // Same minute must NOT fire again
        assert!(collect_due_roles(&rules, "2026-12-04", "08:00", &fired).is_empty());

        let due_09 = collect_due_roles(&rules, "2026-12-04", "09:00", &fired);
        assert_eq!(due_09.len(), 1);
        assert_eq!(due_09[0].0, "PIC");

        let due_16 = collect_due_roles(&rules, "2026-12-04", "16:00", &fired);
        assert_eq!(due_16.len(), 1);
        assert_eq!(due_16[0].0, "ATASAN");
    }

    #[test]
    fn discovery_tracker_triggers_on_boot_and_timeout_with_cooldown() {
        use crate::types::{CmkHost, CmkService, ConnectionInfo, FleetSummary};

        let make_snap = |host_state: HostState, disc_state: ServiceState, disc_out: &str| {
            DashboardSnapshot {
                timestamp: String::new(),
                connection: ConnectionInfo {
                    mode: "live".into(),
                    configured_mode: "live".into(),
                    base_url: "http://127.0.0.1".into(),
                    site: "cmk".into(),
                    connected: true,
                    latency_ms: 1,
                    source: Some("rest".into()),
                    error: None,
                    has_secret: true,
                },
                summary: FleetSummary::default(),
                hosts: vec![CmkHost {
                    name: "PC-1".into(),
                    alias: "PC-1".into(),
                    address: "192.168.1.10".into(),
                    folder: "/".into(),
                    state: host_state,
                    acknowledged: false,
                    in_downtime: false,
                    output: String::new(),
                    last_check: String::new(),
                    state_age_seconds: 0,
                    services_ok: 0,
                    services_warn: 0,
                    services_crit: 0,
                    services_unknown: 0,
                    cpu_percent: None,
                    ram_percent: None,
                    disk_health_percent: None,
                    disk_type_label: None,
                    latency_ms: None,
                    device_category: "ENDPOINT".into(),
                    down_hw_crit: 0,
                    down_hw_warn: 0,
                    health_score: 100.0,
                    health_status: "SEHAT".into(),
                }],
                services: vec![CmkService {
                    id: "SVC::PC-1::Check_MK Discovery".into(),
                    host_name: "PC-1".into(),
                    description: "Check_MK Discovery".into(),
                    state: disc_state,
                    acknowledged: false,
                    in_downtime: false,
                    output: disc_out.into(),
                    perf_data: String::new(),
                    metrics: Vec::new(),
                    last_check: String::new(),
                    state_age_seconds: 60,
                    check_command: String::new(),
                }],
                alerts: Vec::new(),
            }
        };

        let mut tracker = DiscoveryTracker::default();
        let t0 = Instant::now();

        // DOWN -> UP queues discovery and waits DISCOVERY_BOOT_DELAY (60s)
        assert!(tracker
            .observe_and_collect_due(&make_snap(HostState::DOWN, ServiceState::OK, "OK"), t0)
            .is_empty());
        assert!(tracker
            .observe_and_collect_due(&make_snap(HostState::UP, ServiceState::OK, "OK"), t0 + Duration::from_secs(10))
            .is_empty());
        let due = tracker.observe_and_collect_due(
            &make_snap(HostState::UP, ServiceState::OK, "OK"),
            t0 + Duration::from_secs(75),
        );
        assert_eq!(due, vec!["PC-1"]);

        // Still suppressed by 5-minute cooldown even if Discovery shows No route to host
        assert!(tracker
            .observe_and_collect_due(
                &make_snap(
                    HostState::UP,
                    ServiceState::CRIT,
                    "Services vanished: 22 (checkmk_agent: 1, local: 17), [Errno 113] No route to host(!!)",
                ),
                t0 + Duration::from_secs(200),
            )
            .is_empty());

        // Triggers again after cooldown expires when still showing stale comm error
        let due_after_cd = tracker.observe_and_collect_due(
            &make_snap(
                HostState::UP,
                ServiceState::CRIT,
                "Services vanished: 22 (checkmk_agent: 1, local: 17), [Errno 113] No route to host(!!)",
            ),
            t0 + Duration::from_secs(380),
        );
        assert_eq!(due_after_cd, vec!["PC-1"]);
    }
}
