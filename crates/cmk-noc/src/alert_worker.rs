use crate::cmk_client::CmkClientManager;
use crate::notifier::{dispatch_incident, dispatch_scheduled_digest, IncidentPayload};
use crate::store::SettingsStore;
use crate::types::{AlertItem, AlertRulesConfig};
use chrono::{Datelike, FixedOffset, Utc, Weekday};
use dashmap::{DashMap, DashSet};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tracing::{error, info};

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
        let mut last_interval_poll: Option<Instant> = None;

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
                    if let Err(err) = run_cycle(&cmk, &store, &cooldowns, &fired_slots, &mut last_interval_poll).await {
                        error!(error = %err, "Alert monitor cycle encountered error");
                    }
                }
            }
        }
    });
}

fn is_alert_eligible(alert: &AlertItem, rules: &AlertRulesConfig) -> bool {
    if alert.acknowledged || alert.in_downtime {
        return false;
    }
    if alert.kind == "SERVICE" {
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
}
