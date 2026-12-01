use crate::cmk_client::CmkClientManager;
use crate::notifier::{dispatch_incident, IncidentPayload};
use crate::store::SettingsStore;
use dashmap::DashMap;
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
        let mut last_poll: Option<Instant> = None;

        info!("Background Alert Escalation Worker started");

        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        info!("Background Alert Escalation Worker shutting down gracefully");
                        break;
                    }
                }
                _ = tokio::time::sleep(Duration::from_secs(10)) => {
                    if let Err(err) = run_cycle(&cmk, &store, &cooldowns, &mut last_poll).await {
                        error!(error = %err, "Alert monitor cycle encountered error");
                    }
                }
            }
        }
    });
}

async fn run_cycle(
    cmk: &CmkClientManager,
    store: &SettingsStore,
    cooldowns: &DashMap<String, CooldownEntry>,
    last_poll: &mut Option<Instant>,
) -> Result<(), String> {
    let settings = store.load_raw().await;
    if !settings.alert_rules.auto_dispatch_enabled {
        return Ok(());
    }

    let poll_interval = Duration::from_secs(settings.alert_rules.poll_interval_sec.max(10));
    if let Some(prev) = last_poll {
        if prev.elapsed() < poll_interval {
            return Ok(());
        }
    }
    *last_poll = Some(Instant::now());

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
        if alert.acknowledged || alert.in_downtime {
            continue;
        }
        let eligible = if alert.kind == "SERVICE" {
            match alert.severity.as_str() {
                "CRITICAL" => settings.alert_rules.notify_up_critical,
                "WARNING" => settings.alert_rules.notify_up_warning,
                _ => false,
            }
        } else {
            // Only notify HOST DOWN for 24x7 Network/Infra devices (MikroTik, Ruijie, AP, Switch, Server),
            // never spam PIC/Supervisor when client PC/Laptop/PDA is shut down!
            settings.alert_rules.notify_host_down && alert.device_category == "INFRA"
        };
        if !eligible {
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
                main_sent_at: if need_main { Some(now) } else { prev.main_sent_at },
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
