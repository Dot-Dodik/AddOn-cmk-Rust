use crate::perfdata::{
    enrich_hosts_with_telemetry, is_discovery_comm_error, is_down_eligible_health_service,
    parse_perf_data,
};
use crate::types::{
    AlertItem, CmkHost, CmkService, ConnectionInfo, DashboardSnapshot, FleetSummary, HostState,
    ServiceState,
};
use chrono::Utc;
use dashmap::DashSet;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

static MOCK_ACKS: OnceLock<DashSet<String>> = OnceLock::new();

fn ack_set() -> &'static DashSet<String> {
    MOCK_ACKS.get_or_init(DashSet::new)
}

pub fn acknowledge_mock_target(id: &str) {
    ack_set().insert(id.to_string());
}

pub fn build_alerts_and_summary(
    hosts: &[CmkHost],
    services: &[CmkService],
) -> (Vec<AlertItem>, FleetSummary) {
    let mut alerts = Vec::new();
    let mut host_map: HashMap<&str, &CmkHost> = HashMap::new();

    let mut summary = FleetSummary {
        hosts_total: hosts.len() as u32,
        ..Default::default()
    };

    let mut cpu_sum = 0.0;
    let mut cpu_cnt = 0u32;
    let mut ram_sum = 0.0;
    let mut ram_cnt = 0u32;
    let mut disk_sum = 0.0;
    let mut disk_cnt = 0u32;

    for h in hosts {
        host_map.insert(h.name.as_str(), h);
        let is_infra = h.device_category == "INFRA";
        if is_infra {
            summary.infra_total += 1;
        } else {
            summary.endpoint_total += 1;
        }

        match h.state {
            HostState::UP => {
                summary.hosts_up += 1;
                if is_infra {
                    summary.infra_up += 1;
                    if h.services_crit > 0 {
                        summary.infra_crit_up += 1;
                    }
                } else {
                    summary.endpoint_up += 1;
                }
            }
            HostState::DOWN => {
                summary.hosts_down += 1;
                if is_infra {
                    summary.infra_down += 1;
                } else {
                    summary.endpoint_down += 1;
                }
            }
            HostState::UNREACH => {
                summary.hosts_unreach += 1;
                if is_infra {
                    summary.infra_down += 1;
                } else {
                    summary.endpoint_down += 1;
                }
            }
        }

        if h.state != HostState::UP {
            // Only count DOWN as an unhandled NOC problem when it is 24x7 INFRA (MikroTik/Router/AP/Switch),
            // NOT when client PC/Laptop/PDA is powered off!
            if is_infra && !h.acknowledged && !h.in_downtime {
                summary.unhandled_problems += 1;
            }
            alerts.push(AlertItem {
                id: format!("HOST::{}", h.name),
                kind: "HOST".to_string(),
                severity: "DOWN".to_string(),
                host_name: h.name.clone(),
                host_address: h.address.clone(),
                folder: h.folder.clone(),
                service_description: None,
                output: h.output.clone(),
                duration_seconds: h.state_age_seconds,
                acknowledged: h.acknowledged,
                in_downtime: h.in_downtime,
                device_category: h.device_category.clone(),
            });
        }

        // Compute live averages primarily from active UP hosts (or all hosts with disk health)
        if h.state == HostState::UP {
            if let Some(c) = h.cpu_percent {
                cpu_sum += c;
                cpu_cnt += 1;
            }
            if let Some(r) = h.ram_percent {
                ram_sum += r;
                ram_cnt += 1;
            }
        }
        if let Some(d) = h.disk_health_percent {
            disk_sum += d;
            disk_cnt += 1;
            if d <= 80.0 {
                summary.degraded_disks_count += 1;
            }
        }
    }

    summary.services_total = services.len() as u32;
    let mut gh_svcs_total = 0u32;
    let mut gh_svcs_ok = 0u32;
    let mut gh_svcs_warn = 0u32;
    let mut down_crit_host_set: HashSet<&str> = HashSet::new();

    for s in services {
        match s.state {
            ServiceState::OK => summary.services_ok += 1,
            ServiceState::WARN => summary.services_warn += 1,
            ServiceState::CRIT => summary.services_crit += 1,
            ServiceState::UNKNOWN => summary.services_unknown += 1,
        }
        let parent = host_map.get(s.host_name.as_str()).copied();
        let parent_is_up = parent.map(|h| h.state == HostState::UP).unwrap_or(true);
        let parent_cat = parent
            .map(|h| h.device_category.clone())
            .unwrap_or_else(|| "ENDPOINT".to_string());
        let is_down_hw_service = !parent_is_up && is_down_eligible_health_service(&s.description);
        let ignore_stale_disc = parent_cat != "INFRA" && is_discovery_comm_error(s);

        // Global Health Service Pool:
        // 1. All services on UP hosts (excluding stale Check_MK Discovery comm errors on endpoints)
        // 2. Strictly ONLY `Health_Battery` and `Storage_Health` (`Health_Storage`) on DOWN hosts!
        if !ignore_stale_disc && (parent_is_up || is_down_hw_service) {
            gh_svcs_total += 1;
            match s.state {
                ServiceState::OK => gh_svcs_ok += 1,
                ServiceState::WARN => gh_svcs_warn += 1,
                _ => {}
            }
        }

        // Alert & Critical Evaluation:
        // - On UP hosts: CRITICAL & WARNING services are active alerts (except stale discovery comm errors on endpoints).
        // - On DOWN hosts: ONLY CRITICAL on `Health_Battery` or `Storage_Health` is read as Critical!
        let emit_service_alert = if ignore_stale_disc {
            false
        } else if parent_is_up {
            s.state == ServiceState::CRIT || s.state == ServiceState::WARN
        } else {
            is_down_hw_service && s.state == ServiceState::CRIT
        };

        if emit_service_alert {
            if !parent_is_up {
                summary.down_hw_crit_services += 1;
                down_crit_host_set.insert(s.host_name.as_str());
            }
            if !s.acknowledged && !s.in_downtime {
                summary.unhandled_problems += 1;
            }
            alerts.push(AlertItem {
                id: s.id.clone(),
                kind: "SERVICE".to_string(),
                severity: if s.state == ServiceState::CRIT {
                    "CRITICAL".to_string()
                } else {
                    "WARNING".to_string()
                },
                host_name: s.host_name.clone(),
                host_address: parent.map(|p| p.address.clone()).unwrap_or_default(),
                folder: parent
                    .map(|p| p.folder.clone())
                    .unwrap_or_else(|| "/".to_string()),
                service_description: Some(s.description.clone()),
                output: if parent_is_up {
                    s.output.clone()
                } else {
                    format!("[Device Down] {}", s.output)
                },
                duration_seconds: s.state_age_seconds,
                acknowledged: s.acknowledged,
                in_downtime: s.in_downtime,
                device_category: parent_cat,
            });
        }
    }
    summary.down_hw_crit_hosts = down_crit_host_set.len() as u32;

    // Sort alerts: unhandled first, then INFRA DOWN > INFRA CRIT > ENDPOINT CRIT (incl. Down Battery/Storage) > WARNING > ENDPOINT OFFLINE
    alerts.sort_by(|a, b| {
        let rank = |item: &AlertItem| match (item.device_category.as_str(), item.severity.as_str())
        {
            ("INFRA", "DOWN") => 0,
            ("INFRA", "CRITICAL") => 1,
            (_, "CRITICAL") => 2,
            ("INFRA", "WARNING") => 3,
            (_, "WARNING") => 4,
            _ => 5, // ENDPOINT (PC/Laptop/PDA) DOWN / Offline
        };
        a.acknowledged
            .cmp(&b.acknowledged)
            .then_with(|| rank(a).cmp(&rank(b)))
            .then_with(|| b.duration_seconds.cmp(&a.duration_seconds))
    });

    // Global Health Score:
    // - Powered-off ENDPOINT devices (PC, Laptop, PDA) do NOT penalize Global Health EXCEPT via `Health_Battery` & `Storage_Health`.
    // - When 24x7 INFRA devices exist (MikroTik, Ruijie, UniFi, Switch, Router), blend 65% Infra Availability + 35% Eligible Services.
    // - When no INFRA devices are registered yet, base 100% on Eligible Services (UP services + Down Health_Battery/Storage_Health).
    if summary.hosts_total > 0 {
        let eligible_svc_ratio = if gh_svcs_total > 0 {
            (gh_svcs_ok as f64 + gh_svcs_warn as f64 * 0.5) / gh_svcs_total as f64
        } else {
            1.0
        };
        let raw_score = if summary.infra_total > 0 {
            let infra_ratio = summary.infra_up as f64 / summary.infra_total as f64;
            infra_ratio * 0.65 + eligible_svc_ratio * 0.35
        } else {
            eligible_svc_ratio
        };
        summary.health_score = ((raw_score * 1000.0).round() / 10.0).clamp(0.0, 100.0);
    } else {
        summary.health_score = 100.0;
    }

    if cpu_cnt > 0 {
        summary.avg_cpu_percent = Some(((cpu_sum / cpu_cnt as f64) * 10.0).round() / 10.0);
    }
    if ram_cnt > 0 {
        summary.avg_ram_percent = Some(((ram_sum / ram_cnt as f64) * 10.0).round() / 10.0);
    }
    if disk_cnt > 0 {
        summary.avg_disk_health_percent =
            Some(((disk_sum / disk_cnt as f64) * 10.0).round() / 10.0);
    }

    (alerts, summary)
}

pub fn generate_mock_snapshot(
    configured_mode: &str,
    base_url: &str,
    site: &str,
    has_secret: bool,
    error_msg: Option<String>,
) -> DashboardSnapshot {
    let now = Utc::now().to_rfc3339();
    let acks = ack_set();

    let mut hosts = vec![
        CmkHost {
            name: "core-fw-pusat-01".into(),
            alias: "Core Firewall Pusat".into(),
            address: "10.10.0.1".into(),
            folder: "/core_network".into(),
            state: HostState::UP,
            acknowledged: false,
            in_downtime: false,
            output: "OK - rta 0.4ms, lost 0%".into(),
            last_check: now.clone(),
            state_age_seconds: 86_400 * 14,
            services_ok: 18,
            services_warn: 0,
            services_crit: 0,
            services_unknown: 0,
            cpu_percent: Some(24.5),
            ram_percent: Some(41.2),
            disk_health_percent: Some(99.0),
            disk_type_label: Some("NVMe".into()),
            latency_ms: Some(0.4),
            device_category: "INFRA".into(),
            down_hw_crit: 0,
            down_hw_warn: 0,
            health_score: 0.0,
            health_status: String::new(),
        },
        CmkHost {
            name: "srv-db-primary-01".into(),
            alias: "MariaDB Cluster Primary".into(),
            address: "10.10.1.10".into(),
            folder: "/datacenter".into(),
            state: HostState::UP,
            acknowledged: false,
            in_downtime: false,
            output: "OK - rta 0.6ms, lost 0%".into(),
            last_check: now.clone(),
            state_age_seconds: 86_400 * 9,
            services_ok: 22,
            services_warn: 1,
            services_crit: 1,
            services_unknown: 0,
            cpu_percent: Some(68.4),
            ram_percent: Some(79.5),
            disk_health_percent: Some(94.0),
            disk_type_label: Some("NVMe".into()),
            latency_ms: Some(0.6),
            device_category: "INFRA".into(),
            down_hw_crit: 0,
            down_hw_warn: 0,
            health_score: 0.0,
            health_status: String::new(),
        },
        CmkHost {
            name: "pc-cabang-kediri-01".into(),
            alias: "Workstation Kasir Kediri".into(),
            address: "10.20.5.14".into(),
            folder: "/cabang_kediri".into(),
            state: HostState::UP,
            acknowledged: false,
            in_downtime: false,
            output: "OK - rta 3.2ms, lost 0%".into(),
            last_check: now.clone(),
            state_age_seconds: 43_200,
            services_ok: 19,
            services_warn: 1,
            services_crit: 0,
            services_unknown: 0,
            cpu_percent: Some(31.0),
            ram_percent: Some(58.3),
            disk_health_percent: Some(76.0),
            disk_type_label: Some("SSD".into()),
            latency_ms: Some(3.2),
            device_category: "ENDPOINT".into(),
            down_hw_crit: 0,
            down_hw_warn: 0,
            health_score: 0.0,
            health_status: String::new(),
        },
        CmkHost {
            name: "pc-gudang-madiun-02".into(),
            alias: "PC Logistik Madiun".into(),
            address: "10.30.8.22".into(),
            folder: "/cabang_madiun".into(),
            state: HostState::UP,
            acknowledged: false,
            in_downtime: false,
            output: "OK - rta 4.8ms, lost 0%".into(),
            last_check: now.clone(),
            state_age_seconds: 28_000,
            services_ok: 17,
            services_warn: 0,
            services_crit: 0,
            services_unknown: 0,
            cpu_percent: Some(15.2),
            ram_percent: Some(46.0),
            disk_health_percent: Some(100.0),
            disk_type_label: Some("HDD".into()),
            latency_ms: Some(4.8),
            device_category: "ENDPOINT".into(),
            down_hw_crit: 0,
            down_hw_warn: 0,
            health_score: 0.0,
            health_status: String::new(),
        },
        CmkHost {
            name: "rtr-cabang-blitar-01".into(),
            alias: "MikroTik Router Blitar".into(),
            address: "10.40.1.1".into(),
            folder: "/cabang_blitar".into(),
            state: HostState::DOWN,
            acknowledged: acks.contains("HOST::rtr-cabang-blitar-01"),
            in_downtime: false,
            output: "CRITICAL - 10.40.1.1: rta nan, lost 100%".into(),
            last_check: now.clone(),
            state_age_seconds: 1_920,
            services_ok: 0,
            services_warn: 0,
            services_crit: 4,
            services_unknown: 0,
            cpu_percent: None,
            ram_percent: None,
            disk_health_percent: None,
            disk_type_label: None,
            latency_ms: None,
            device_category: "INFRA".into(),
            down_hw_crit: 0,
            down_hw_warn: 0,
            health_score: 0.0,
            health_status: String::new(),
        },
    ];

    let services = vec![
        CmkService {
            id: "SVC::srv-db-primary-01::Disk IO Latency".into(),
            host_name: "srv-db-primary-01".into(),
            description: "Disk IO Latency".into(),
            state: ServiceState::CRIT,
            acknowledged: acks.contains("SVC::srv-db-primary-01::Disk IO Latency"),
            in_downtime: false,
            output: "CRIT - Write latency 48.2ms (warn/crit at 20ms/40ms)".into(),
            perf_data: "write_latency=48.2ms;20;40".into(),
            metrics: parse_perf_data("write_latency=48.2ms;20;40"),
            last_check: now.clone(),
            state_age_seconds: 940,
            check_command: "check_mk-diskstat".into(),
        },
        CmkService {
            id: "SVC::srv-db-primary-01::Memory".into(),
            host_name: "srv-db-primary-01".into(),
            description: "Memory".into(),
            state: ServiceState::WARN,
            acknowledged: acks.contains("SVC::srv-db-primary-01::Memory"),
            in_downtime: false,
            output: "WARN - RAM used: 79.5% of 64.0 GiB".into(),
            perf_data: "mem_used_percent=79.5%;75;90".into(),
            metrics: parse_perf_data("mem_used_percent=79.5%;75;90"),
            last_check: now.clone(),
            state_age_seconds: 2_400,
            check_command: "check_mk-mem_linux".into(),
        },
        CmkService {
            id: "SVC::pc-cabang-kediri-01::Health_Storage (Kingston SSD 256GB)".into(),
            host_name: "pc-cabang-kediri-01".into(),
            description: "Health_Storage (Kingston SSD 256GB)".into(),
            state: ServiceState::WARN,
            acknowledged: acks
                .contains("SVC::pc-cabang-kediri-01::Health_Storage (Kingston SSD 256GB)"),
            in_downtime: false,
            output: "WARN - Health: 76% (Perlu pemantauan wear level SSD) | Temp: 41C".into(),
            perf_data: "health=76%;80;50|temp=41".into(),
            metrics: parse_perf_data("health=76%;80;50|temp=41"),
            last_check: now.clone(),
            state_age_seconds: 7_200,
            check_command: "local".into(),
        },
        CmkService {
            id: "SVC::core-fw-pusat-01::Info_CPU".into(),
            host_name: "core-fw-pusat-01".into(),
            description: "Info_CPU".into(),
            state: ServiceState::OK,
            acknowledged: false,
            in_downtime: false,
            output: "OK - CPU Load : 24.5%".into(),
            perf_data: "load=24.5%;80;90".into(),
            metrics: parse_perf_data("load=24.5%;80;90"),
            last_check: now.clone(),
            state_age_seconds: 86_400,
            check_command: "local".into(),
        },
    ];

    enrich_hosts_with_telemetry(&mut hosts, &services, None);
    let (alerts, summary) = build_alerts_and_summary(&hosts, &services);

    DashboardSnapshot {
        timestamp: now,
        connection: ConnectionInfo {
            mode: "mock".into(),
            configured_mode: configured_mode.into(),
            base_url: base_url.into(),
            site: site.into(),
            connected: false,
            latency_ms: 2,
            source: Some("mock".into()),
            error: error_msg,
            has_secret,
        },
        summary,
        hosts,
        services,
        alerts,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_down_never_penalizes_global_health_while_infra_down_does() {
        let hosts = vec![
            CmkHost {
                name: "WORKSTATION-CSR-01".into(),
                alias: "PC Kasir".into(),
                address: "10.20.1.10".into(),
                folder: "/cabang".into(),
                state: HostState::UP,
                acknowledged: false,
                in_downtime: false,
                output: "OK".into(),
                last_check: String::new(),
                state_age_seconds: 100,
                services_ok: 20,
                services_warn: 0,
                services_crit: 0,
                services_unknown: 0,
                cpu_percent: Some(15.0),
                ram_percent: Some(40.0),
                disk_health_percent: Some(98.0),
                disk_type_label: Some("NVMe".into()),
                latency_ms: Some(0.5),
                device_category: "ENDPOINT".into(),
                down_hw_crit: 0,
                down_hw_warn: 0,
                health_score: 0.0,
                health_status: String::new(),
            },
            CmkHost {
                name: "PDA-SALES-08".into(),
                alias: "PDA Sales".into(),
                address: "10.20.2.18".into(),
                folder: "/android".into(),
                state: HostState::DOWN,
                acknowledged: false,
                in_downtime: false,
                output: "Offline".into(),
                last_check: String::new(),
                state_age_seconds: 3600,
                services_ok: 0,
                services_warn: 0,
                services_crit: 2,
                services_unknown: 0,
                cpu_percent: None,
                ram_percent: None,
                disk_health_percent: None,
                disk_type_label: None,
                latency_ms: None,
                device_category: "ENDPOINT".into(),
                down_hw_crit: 0,
                down_hw_warn: 0,
                health_score: 0.0,
                health_status: String::new(),
            },
        ];
        let mut svcs = vec![
            CmkService {
                id: "s1".into(),
                host_name: "WORKSTATION-CSR-01".into(),
                description: "Info_CPU".into(),
                state: ServiceState::OK,
                acknowledged: false,
                in_downtime: false,
                output: "OK".into(),
                perf_data: String::new(),
                metrics: Vec::new(),
                last_check: String::new(),
                state_age_seconds: 60,
                check_command: "local".into(),
            },
            CmkService {
                id: "s2".into(),
                host_name: "PDA-SALES-08".into(),
                description: "Check_MK".into(),
                state: ServiceState::CRIT,
                acknowledged: false,
                in_downtime: false,
                output: "Agent unreachable".into(),
                perf_data: String::new(),
                metrics: Vec::new(),
                last_check: String::new(),
                state_age_seconds: 3600,
                check_command: "cmk".into(),
            },
        ];

        let (_, sum_no_infra) = build_alerts_and_summary(&hosts, &svcs);
        assert_eq!(sum_no_infra.infra_down, 0);
        assert_eq!(sum_no_infra.endpoint_down, 1);
        assert_eq!(sum_no_infra.down_hw_crit_services, 0);
        assert_eq!(sum_no_infra.unhandled_problems, 0);
        assert_eq!(sum_no_infra.health_score, 100.0);

        // When a DOWN laptop/PDA has CRITICAL on Health_Battery or Storage_Health, ONLY those 2 enter Global Health!
        svcs.push(CmkService {
            id: "s3".into(),
            host_name: "PDA-SALES-08".into(),
            description: "Health_Battery".into(),
            state: ServiceState::CRIT,
            acknowledged: false,
            in_downtime: false,
            output: "Battery health 38% (Replace soon)".into(),
            perf_data: String::new(),
            metrics: Vec::new(),
            last_check: String::new(),
            state_age_seconds: 3600,
            check_command: "local".into(),
        });
        svcs.push(CmkService {
            id: "s4".into(),
            host_name: "PDA-SALES-08".into(),
            description: "Storage_Health".into(),
            state: ServiceState::OK,
            acknowledged: false,
            in_downtime: false,
            output: "Storage healthy 99%".into(),
            perf_data: String::new(),
            metrics: Vec::new(),
            last_check: String::new(),
            state_age_seconds: 3600,
            check_command: "local".into(),
        });
        let (_, sum_down_hw) = build_alerts_and_summary(&hosts, &svcs);
        assert_eq!(sum_down_hw.down_hw_crit_services, 1);
        assert_eq!(sum_down_hw.down_hw_crit_hosts, 1);
        assert_eq!(sum_down_hw.unhandled_problems, 1);
        // 2 OK (Info_CPU on UP + Storage_Health on DOWN) out of 3 eligible services = 66.7% (Check_MK CRIT on DOWN is ignored!)
        assert!((sum_down_hw.health_score - 66.7).abs() < 0.2);

        // Now add a downed MikroTik router (INFRA)
        let mut hosts_with_infra = hosts.clone();
        hosts_with_infra.push(CmkHost {
            name: "MIKROTIK-CORE-01".into(),
            alias: "MikroTik CCR".into(),
            address: "10.10.0.1".into(),
            folder: "/jaringan".into(),
            state: HostState::DOWN,
            acknowledged: false,
            in_downtime: false,
            output: "Packet loss 100%".into(),
            last_check: String::new(),
            state_age_seconds: 120,
            services_ok: 0,
            services_warn: 0,
            services_crit: 1,
            services_unknown: 0,
            cpu_percent: None,
            ram_percent: None,
            disk_health_percent: None,
            disk_type_label: None,
            latency_ms: None,
            device_category: "INFRA".into(),
            down_hw_crit: 0,
            down_hw_warn: 0,
            health_score: 0.0,
            health_status: String::new(),
        });

        let (alerts_infra, sum_infra) = build_alerts_and_summary(&hosts_with_infra, &svcs);
        assert_eq!(sum_infra.infra_down, 1);
        assert_eq!(sum_infra.unhandled_problems, 2); // 1 INFRA DOWN + 1 Down Health_Battery CRIT
        assert!(sum_infra.health_score < 40.0);
        assert_eq!(alerts_infra[0].host_name, "MIKROTIK-CORE-01");
    }
}
