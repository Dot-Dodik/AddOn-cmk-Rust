use crate::types::{CmkHost, CmkService, PerfMetric, ServiceState};
use std::collections::HashMap;

/// Parse Checkmk/Nagios perf_data supporting both space-separated and pipe `|` local-check formats.
pub fn parse_perf_data(raw: &str) -> Vec<PerfMetric> {
    let normalized = raw.replace('|', " ");
    let mut metrics = Vec::new();
    let mut chars = normalized.chars().peekable();

    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            continue;
        }

        // Parse label (quoted or unquoted up to '=')
        let mut label = String::new();
        if ch == '\'' || ch == '"' {
            let quote = ch;
            chars.next();
            for c in chars.by_ref() {
                if c == quote {
                    break;
                }
                label.push(c);
            }
            if chars.peek() == Some(&'=') {
                chars.next();
            } else {
                while let Some(&c) = chars.peek() {
                    if c.is_whitespace() {
                        break;
                    }
                    chars.next();
                }
                continue;
            }
        } else {
            let mut found_eq = false;
            for c in chars.by_ref() {
                if c == '=' {
                    found_eq = true;
                    break;
                }
                if c.is_whitespace() {
                    break;
                }
                label.push(c);
            }
            if !found_eq {
                continue;
            }
        }

        let mut rhs = String::new();
        while let Some(&c) = chars.peek() {
            if c.is_whitespace() {
                break;
            }
            rhs.push(c);
            chars.next();
        }

        let label = label.trim().to_string();
        if label.is_empty() || rhs.is_empty() {
            continue;
        }

        let parts: Vec<&str> = rhs.split(';').collect();
        let (value, unit) = match parse_value_and_unit(parts[0]) {
            Some(vu) => vu,
            None => continue,
        };

        metrics.push(PerfMetric {
            label,
            value,
            unit,
            warn: parts.get(1).and_then(|s| parse_optional_f64(s)),
            crit: parts.get(2).and_then(|s| parse_optional_f64(s)),
            min: parts.get(3).and_then(|s| parse_optional_f64(s)),
            max: parts.get(4).and_then(|s| parse_optional_f64(s)),
        });
    }

    metrics
}

fn parse_value_and_unit(token: &str) -> Option<(f64, Option<String>)> {
    let s = token.trim();
    if s.is_empty() {
        return None;
    }
    let mut end_num = 0;
    for (idx, c) in s.char_indices() {
        if c.is_ascii_digit() || c == '.' || (idx == 0 && (c == '-' || c == '+')) {
            end_num = idx + c.len_utf8();
        } else {
            break;
        }
    }
    if end_num == 0 {
        return None;
    }
    let val: f64 = s[..end_num].parse().ok()?;
    if !val.is_finite() {
        return None;
    }
    let unit_str = s[end_num..].trim();
    let unit = if unit_str.is_empty() {
        None
    } else {
        Some(unit_str.to_string())
    };
    Some((val, unit))
}

fn parse_optional_f64(token: &str) -> Option<f64> {
    parse_value_and_unit(token).map(|(v, _)| v)
}

fn extract_percent_after_keyword(text: &str, keyword_lower: &str) -> Option<f64> {
    let lower = text.to_ascii_lowercase();
    let idx = lower.find(keyword_lower)?;
    let tail = &lower[idx + keyword_lower.len()..];
    let mut num = String::new();
    let mut started = false;
    for c in tail.chars().take(32) {
        if c.is_ascii_digit() || (started && c == '.') {
            started = true;
            num.push(c);
        } else if started {
            if c == '%' {
                return num.parse::<f64>().ok().map(|v| v.clamp(0.0, 100.0));
            }
            num.clear();
            started = false;
        }
    }
    None
}

fn detect_disk_type(desc: &str, output: &str) -> String {
    let combined = format!("{desc} {output}").to_ascii_lowercase();
    if combined.contains("nvme") {
        "NVMe".to_string()
    } else if combined.contains("ssd") {
        "SSD".to_string()
    } else if combined.contains("hdd")
        || combined.contains("bad sector")
        || combined.contains("bad_sectors")
    {
        "HDD".to_string()
    } else {
        "SSD/HDD".to_string()
    }
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// Returns true ONLY for persistent hardware health checks (`Health_Battery` and `Storage_Health` / `Health_Storage`)
/// that must still be evaluated in Global Health even when a client device (PC/Laptop/PDA) is DOWN.
pub fn is_down_eligible_health_service(description: &str) -> bool {
    let d = description.trim().to_ascii_lowercase();
    d.contains("health_battery")
        || d.contains("battery_health")
        || d.contains("storage_health")
        || d.contains("health_storage")
}

/// Extract `X ms` from plugin output such as `Avg RTT : 0.5 ms` or `rta 1.24ms`.
fn extract_ms_from_output(output: &str) -> Option<f64> {
    let lower = output.to_ascii_lowercase();
    for marker in ["avg rtt", "rtt :", "rtt:", "rta ", "rta=", "time="] {
        if let Some(idx) = lower.find(marker) {
            let tail = &lower[idx + marker.len()..];
            let mut num = String::new();
            let mut started = false;
            for c in tail.chars().take(28) {
                if c.is_ascii_digit() || (started && c == '.') {
                    started = true;
                    num.push(c);
                } else if started {
                    let rest = tail[tail.find(&num).unwrap_or(0) + num.len()..].trim_start();
                    if let Ok(val) = num.parse::<f64>() {
                        if val > 0.0 {
                            if rest.starts_with("ms") {
                                return Some(round2(val));
                            } else if rest.starts_with("us") {
                                return Some(round2(val / 1000.0));
                            } else if rest.starts_with('s') && !rest.starts_with("sec") {
                                return Some(round2(val * 1000.0));
                            }
                        }
                    }
                    break;
                }
            }
        }
    }
    None
}

/// Convert a parsed RTT/RTA metric + plugin output into milliseconds (`ms`).
/// Handles Checkmk's `s` (`0.00042s`), `us`, `ms`, and unitless local-check seconds (`rta=0.0005;;;0;`).
pub fn extract_rtt_ms(metrics: &[PerfMetric], output: &str) -> Option<f64> {
    if let Some(out_ms) = extract_ms_from_output(output) {
        if out_ms > 0.0 {
            return Some(out_ms);
        }
    }

    let rta = metrics.iter().find(|m| {
        let l = m.label.to_ascii_lowercase();
        (l == "rta" || l == "rtt" || l == "latency" || l == "time" || l == "avg_rtt")
            && m.unit.as_deref() != Some("%")
    })?;

    if rta.value <= 0.0 || !rta.value.is_finite() {
        return None;
    }

    let ms = match rta.unit.as_deref() {
        Some("s") | Some("sec") => rta.value * 1000.0,
        Some("us") => rta.value / 1000.0,
        Some("ms") => rta.value,
        _ => {
            // Checkmk local check Ping_* often outputs `rta=0.0005;;;0;` in seconds without unit suffix
            if rta.value < 1.0 {
                rta.value * 1000.0
            } else {
                rta.value
            }
        }
    };

    if ms > 0.0 {
        Some(round2(ms))
    } else {
        None
    }
}

/// Classify a Checkmk host as `"INFRA"` (Network/24x7 Infrastructure: MikroTik, Router Ruijie,
/// AP UniFi/Ruijie, Switch Manage, Switch PoE, Firewall, Core Server) vs `"ENDPOINT"` (PC, Laptop, PDA).
pub fn classify_device_category(
    host: &CmkHost,
    host_svcs: &[&CmkService],
    custom_device_type: Option<&str>,
) -> String {
    if let Some(dt) = custom_device_type.map(|s| s.trim().to_ascii_lowercase()) {
        if !dt.is_empty() && dt != "auto" {
            if [
                "infra",
                "jaringan",
                "network",
                "mikrotik",
                "router",
                "ruijie",
                "ap",
                "access point",
                "unifi",
                "switch",
                "switch manage",
                "switch poe",
                "poe",
                "firewall",
                "server",
            ]
            .iter()
            .any(|k| dt.contains(k))
            {
                return "INFRA".to_string();
            }
            if [
                "endpoint",
                "client",
                "pc",
                "laptop",
                "pda",
                "android",
                "workstation",
                "kasir",
            ]
            .iter()
            .any(|k| dt.contains(k))
            {
                return "ENDPOINT".to_string();
            }
        }
    }

    let folder_l = host.folder.to_ascii_lowercase();
    let name_l = host.name.to_ascii_lowercase();
    let alias_l = host.alias.to_ascii_lowercase();
    let combined = format!("{name_l} {alias_l}");

    // Explicit client/endpoint folders & naming patterns (PDA, Android, Kasir, Laptop, PC)
    if folder_l.contains("/android")
        || folder_l.contains("/pda")
        || folder_l.contains("/laptop")
        || folder_l.contains("/pc")
        || name_l.starts_with("pda-")
        || name_l.starts_with("pda_")
        || name_l.starts_with("pc-")
        || name_l.starts_with("pc_")
        || name_l.starts_with("nb-")
        || name_l.starts_with("laptop-")
    {
        return "ENDPOINT".to_string();
    }

    // Network / Infrastructure WATO folder patterns
    let infra_folders = [
        "/jaringan",
        "/network",
        "/net",
        "/router",
        "/mikrotik",
        "/ruijie",
        "/reyee",
        "/unifi",
        "/ubnt",
        "/ap",
        "/access_point",
        "/wifi",
        "/switch",
        "/poe",
        "/firewall",
        "/core",
        "/backbone",
        "/wan",
        "/datacenter",
        "/infra",
    ];
    if infra_folders.iter().any(|f| {
        folder_l == *f
            || folder_l.starts_with(&format!("{f}/"))
            || folder_l.starts_with(&format!("{f}_"))
    }) {
        return "INFRA".to_string();
    }

    // Network / Infrastructure vendor & role keywords (MikroTik, Ruijie, UniFi, Switch Manage/PoE, Router, Firewall)
    let infra_keywords = [
        "mikrotik",
        "routeros",
        "ruijie",
        "reyee",
        "rg-eg",
        "rg-es",
        "rg-nbs",
        "rg-rap",
        "rg-ew",
        "unifi",
        "ubnt",
        "ubiquiti",
        "uap-",
        "usw-",
        "omada",
        "cisco",
        "catalyst",
        "fortigate",
        "fortiwifi",
        "pfsense",
        "opnsense",
        "sophos",
        "router",
        "rtr-",
        "rtr_",
        "switch",
        "sw-",
        "sw_",
        "poe",
        "access point",
        "ap-",
        "ap_",
        "wifi-",
        "firewall",
        "fw-",
        "core-",
        "srv-",
        "rb750",
        "rb450",
        "rb3011",
        "rb4011",
        "rb5009",
        "ccr1",
        "ccr2",
        "crs1",
        "crs3",
    ];
    if infra_keywords.iter().any(|k| combined.contains(k)) {
        return "INFRA".to_string();
    }

    // SNMP & Network hardware check plugins (Interfaces, SNMP Info, OSPF/BGP, PoE, WLAN controller)
    let has_network_service = host_svcs.iter().any(|s| {
        let cmd = s.check_command.to_ascii_lowercase();
        let desc = s.description.to_ascii_lowercase();
        cmd.contains("snmp")
            || cmd.contains("mikrotik")
            || cmd.contains("ruijie")
            || cmd.contains("unifi")
            || cmd.contains("ubnt")
            || cmd.contains("cisco")
            || cmd.contains("fortigate")
            || cmd.contains("ospf")
            || cmd.contains("bgp")
            || desc == "snmp info"
            || desc.starts_with("poe ")
            || desc.starts_with("ospf ")
            || desc.starts_with("bgp ")
            || desc.starts_with("uplink")
    });
    if has_network_service {
        return "INFRA".to_string();
    }

    "ENDPOINT".to_string()
}

/// Enrich every host with CPU %, RAM %, SSD/HDD Health %, Disk Type Label, Ping RTT (ms), and Device Category.
pub fn enrich_hosts_with_telemetry(
    hosts: &mut [CmkHost],
    services: &[CmkService],
    custom_types: Option<&HashMap<String, String>>,
) {
    let mut by_host: HashMap<&str, Vec<&CmkService>> = HashMap::new();
    for svc in services {
        by_host.entry(svc.host_name.as_str()).or_default().push(svc);
    }

    for host in hosts.iter_mut() {
        let empty_svcs: Vec<&CmkService> = Vec::new();
        let host_svcs = by_host.get(host.name.as_str()).unwrap_or(&empty_svcs);
        let custom_dt = custom_types
            .and_then(|m| m.get(&host.name))
            .map(|s| s.as_str());
        host.device_category = classify_device_category(host, host_svcs, custom_dt);
        host.down_hw_crit = 0;
        host.down_hw_warn = 0;

        if host_svcs.is_empty() {
            let (h_score, h_status) = compute_device_health(host, host_svcs);
            host.health_score = h_score;
            host.health_status = h_status.to_string();
            continue;
        }

        let mut worst_disk_health: Option<(f64, String)> = None;
        let mut best_ping_rtt: Option<(u8, f64)> = None;

        for svc in host_svcs {
            if host.state != crate::types::HostState::UP
                && is_down_eligible_health_service(&svc.description)
            {
                match svc.state {
                    ServiceState::CRIT => host.down_hw_crit += 1,
                    ServiceState::WARN => host.down_hw_warn += 1,
                    _ => {}
                }
            }
            let desc_l = svc.description.to_ascii_lowercase();

            // 1. CPU Utilization / Info_CPU / SNMP CPU
            if host.cpu_percent.is_none()
                && (desc_l == "info_cpu"
                    || desc_l == "cpu_info"
                    || desc_l.starts_with("cpu utilization")
                    || desc_l == "cpu load")
            {
                let cpu_val = extract_percent_after_keyword(&svc.output, "cpu load")
                    .or_else(|| extract_percent_after_keyword(&svc.output, "total cpu"))
                    .or_else(|| extract_percent_after_keyword(&svc.output, "utilization:"))
                    .or_else(|| {
                        svc.metrics
                            .iter()
                            .find(|m| {
                                let l = m.label.to_ascii_lowercase();
                                l == "util"
                                    || l == "load"
                                    || l == "cpu_load"
                                    || l == "user"
                                    || m.unit.as_deref() == Some("%")
                            })
                            .map(|m| m.value.clamp(0.0, 100.0))
                    });
                if let Some(v) = cpu_val {
                    host.cpu_percent = Some(round1(v));
                }
            }

            // 2. RAM Usage (exclude Health_RAM memtest)
            if host.ram_percent.is_none()
                && !desc_l.contains("health_ram")
                && (desc_l == "info_ram_usage"
                    || desc_l == "memory"
                    || desc_l == "ram"
                    || desc_l.starts_with("memory and pagefile")
                    || desc_l.starts_with("memory used"))
            {
                let ram_val = svc
                    .metrics
                    .iter()
                    .find(|m| {
                        let l = m.label.to_ascii_lowercase();
                        l == "ram_percent" || l == "mem_used_percent"
                    })
                    .map(|m| m.value)
                    .or_else(|| {
                        svc.metrics.iter().find_map(|m| {
                            let l = m.label.to_ascii_lowercase();
                            if (l == "mem_used" || l == "ram_used") && m.max.unwrap_or(0.0) > 0.0 {
                                Some((m.value / m.max.unwrap_or(1.0)) * 100.0)
                            } else {
                                None
                            }
                        })
                    })
                    .or_else(|| extract_percent_after_keyword(&svc.output, "used:"))
                    .or_else(|| extract_percent_after_keyword(&svc.output, "ram"))
                    .or_else(|| extract_percent_after_keyword(&svc.output, "memory:"));

                if let Some(v) = ram_val {
                    host.ram_percent = Some(round1(v.clamp(0.0, 100.0)));
                }
            }

            // 3. SSD / HDD / NVMe Health %
            if desc_l.starts_with("health_storage")
                || desc_l.starts_with("storage_health")
                || desc_l.starts_with("disk_health")
                || desc_l.starts_with("smart")
            {
                let dtype = detect_disk_type(&svc.description, &svc.output);
                let health_opt = svc
                    .metrics
                    .iter()
                    .find(|m| {
                        let l = m.label.to_ascii_lowercase();
                        l == "health" || l == "disk_health" || l == "life_remaining" || l == "wear"
                    })
                    .map(|m| m.value.clamp(0.0, 100.0))
                    .or_else(|| extract_percent_after_keyword(&svc.output, "health"))
                    .or_else(|| extract_percent_after_keyword(&svc.output, "kesehatan"))
                    .or_else(|| {
                        if let Some(bs) = svc
                            .metrics
                            .iter()
                            .find(|m| m.label.eq_ignore_ascii_case("bad_sectors"))
                        {
                            let sectors = bs.value.max(0.0);
                            if sectors == 0.0 {
                                Some(100.0)
                            } else {
                                Some((100.0 - sectors * 5.0).clamp(10.0, 95.0))
                            }
                        } else {
                            let out_l = svc.output.to_ascii_lowercase();
                            if out_l.contains("smart: passed") || out_l.contains("kesehatan: sehat")
                            {
                                Some(100.0)
                            } else if out_l.contains("smart: failed")
                                || svc.state == ServiceState::CRIT
                            {
                                Some(25.0)
                            } else if svc.state == ServiceState::WARN {
                                Some(75.0)
                            } else {
                                None
                            }
                        }
                    });

                if let Some(h) = health_opt {
                    let h = round1(h);
                    match &worst_disk_health {
                        Some((prev, _)) if h >= *prev => {}
                        _ => worst_disk_health = Some((h, dtype)),
                    }
                }
            }

            // 4. Ping / Latency RTT (prioritize Ping / Ping_Gateway over external Ping_8.8.8.8)
            if desc_l == "ping" || desc_l.starts_with("ping ") || desc_l.starts_with("ping_") {
                if let Some(ms) = extract_rtt_ms(&svc.metrics, &svc.output) {
                    let prio = if desc_l == "ping" {
                        0
                    } else if desc_l.contains("gateway")
                        || desc_l.contains("192.168.")
                        || desc_l.contains("10.")
                    {
                        1
                    } else {
                        2
                    };
                    match best_ping_rtt {
                        Some((prev_prio, _)) if prio >= prev_prio => {}
                        _ => best_ping_rtt = Some((prio, ms)),
                    }
                }
            }
        }

        if let Some((h, label)) = worst_disk_health {
            host.disk_health_percent = Some(h);
            host.disk_type_label = Some(label);
        }
        if host.latency_ms.unwrap_or(0.0) <= 0.0 {
            if let Some((_, ms)) = best_ping_rtt {
                host.latency_ms = Some(ms);
            } else {
                host.latency_ms = None;
            }
        }

        let (h_score, h_status) = compute_device_health(host, host_svcs);
        host.health_score = h_score;
        host.health_status = h_status.to_string();
    }
}

/// Returns true for physical hardware health checks whose failure must heavily impact device health.
pub fn is_critical_hardware_service(description: &str) -> bool {
    let d = description.trim().to_ascii_lowercase();
    is_down_eligible_health_service(&d)
        || d.starts_with("disk_health")
        || d.starts_with("smart")
        || d.contains("health_ram")
        || d.contains("ram_health")
        || d.contains("memtest")
        || d.contains("fan_health")
        || d.contains("health_fan")
        || d.contains("cpu_temp")
        || d.contains("thermal")
        || d == "cpu_info"
        || d == "info_cpu"
}

fn status_from_score(score: f64) -> &'static str {
    if score < 65.0 {
        "KRITIS"
    } else if score < 85.0 {
        "WASPADA"
    } else {
        "SEHAT"
    }
}

/// Compute per-device Global Health score and status (Option A — score & label 100% aligned):
/// - Thresholds: `>= 85.0` = `SEHAT`, `65.0..85.0` = `WASPADA`, `< 65.0` = `KRITIS`.
/// - Hardware `CRIT` (`Storage_Health`, `Health_Battery`, `Health_RAM`, `Fan`, `CPU`) caps score `< 65%` (`KRITIS`).
/// - Hardware `WARN` caps score `<= 82%` (`WASPADA`).
/// - Single non-hardware `CRIT` on `ENDPOINT` (e.g. transient Ping/Discovery) lands in `66..78%` (`WASPADA`), while 3+ non-hw `CRIT` or any `INFRA` `CRIT` drops `< 65%` (`KRITIS`).
/// - Offline `ENDPOINT`: strictly evaluates ONLY `Health_Battery` & `Storage_Health` (`OFFLINE` 100% if neither exists).
pub fn compute_device_health(host: &CmkHost, host_svcs: &[&CmkService]) -> (f64, &'static str) {
    let is_infra = host.device_category == "INFRA";

    if host.state != crate::types::HostState::UP {
        if is_infra {
            return (0.0, "KRITIS");
        }
        let mut total = 0u32;
        let mut ok = 0u32;
        let mut hw_warn = 0u32;
        let mut hw_crit = 0u32;
        for svc in host_svcs {
            if is_down_eligible_health_service(&svc.description) {
                total += 1;
                match svc.state {
                    ServiceState::OK => ok += 1,
                    ServiceState::WARN => hw_warn += 1,
                    ServiceState::CRIT => hw_crit += 1,
                    ServiceState::UNKNOWN => {}
                }
            }
        }
        if total == 0 {
            return (100.0, "OFFLINE");
        }
        let mut score = (ok as f64 + hw_warn as f64 * 0.5) / total as f64 * 100.0;
        if hw_crit > 0 {
            let mut cap = (55.0 - ((hw_crit - 1) as f64) * 20.0).max(5.0);
            if let Some(d) = host.disk_health_percent {
                if d < 65.0 {
                    cap = cap.min(35.0 + d * 0.3);
                }
            }
            score = score.min(cap);
        } else if hw_warn > 0 {
            score = score.min(82.0 - ((hw_warn - 1) as f64) * 7.0);
        }
        let score = round1(score.clamp(0.0, 100.0));
        return (score, status_from_score(score));
    }

    let total = host_svcs.len() as u32;
    if total == 0 {
        return (100.0, "SEHAT");
    }

    let mut ok = 0u32;
    let mut hw_warn = 0u32;
    let mut other_warn = 0u32;
    let mut hw_crit = 0u32;
    let mut other_crit = 0u32;

    for svc in host_svcs {
        let is_hw = is_critical_hardware_service(&svc.description);
        match svc.state {
            ServiceState::OK => ok += 1,
            ServiceState::WARN => {
                if is_hw {
                    hw_warn += 1;
                } else {
                    other_warn += 1;
                }
            }
            ServiceState::CRIT => {
                if is_hw {
                    hw_crit += 1;
                } else {
                    other_crit += 1;
                }
            }
            ServiceState::UNKNOWN => {}
        }
    }

    let warn_total = hw_warn + other_warn;
    let base_ratio = (ok as f64 + warn_total as f64 * 0.5) / total as f64 * 100.0;
    let penalty_score = 100.0
        - (hw_crit as f64) * 45.0
        - (other_crit as f64) * (if is_infra { 40.0 } else { 20.0 })
        - (hw_warn as f64) * 18.0
        - (other_warn as f64) * 8.0;
    let mut score = base_ratio.min(penalty_score);

    if hw_crit > 0 {
        let mut cap = (55.0 - ((hw_crit - 1) as f64) * 15.0 - (other_crit as f64) * 5.0).max(5.0);
        if let Some(d) = host.disk_health_percent {
            if d < 65.0 {
                cap = cap.min(30.0 + d * 0.35);
            }
        }
        score = score.min(cap);
    } else if other_crit > 0 {
        if is_infra {
            let cap = (60.0 - ((other_crit - 1) as f64) * 12.0).max(10.0);
            score = score.min(cap);
        } else if other_crit == 1 {
            score = score.clamp(66.0, 78.0);
        } else if other_crit == 2 {
            score = score.clamp(65.0, 68.0);
        } else {
            let cap = (58.0 - ((other_crit - 3) as f64) * 10.0).max(15.0);
            score = score.min(cap);
        }
    } else if hw_warn > 0 {
        score = score.min(82.0);
    }

    let score = round1(score.clamp(0.0, 100.0));
    (score, status_from_score(score))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::HostState;

    #[test]
    fn parses_pipe_and_space_perfdata_accurately() {
        let m = parse_perf_data("health=98%|temp=36 pl=0%;80;100 rta=1.45ms;200;500");
        assert_eq!(m.len(), 4);
        assert_eq!(m[0].label, "health");
        assert_eq!(m[0].value, 98.0);
        assert_eq!(m[0].unit.as_deref(), Some("%"));
        assert_eq!(m[3].label, "rta");
        assert!((m[3].value - 1.45).abs() < 1e-6);
    }

    #[test]
    fn enriches_host_cpu_ram_disk_health_rtt_and_category() {
        let mut hosts = vec![
            CmkHost {
                name: "BCPKDR-CSR-01".into(),
                alias: "BCPKDR-CSR-01".into(),
                address: "10.10.1.25".into(),
                folder: "/kediri".into(),
                state: HostState::UP,
                acknowledged: false,
                in_downtime: false,
                output: "OK".into(),
                last_check: "2026-12-01T09:00:00Z".into(),
                state_age_seconds: 120,
                services_ok: 10,
                services_warn: 0,
                services_crit: 0,
                services_unknown: 0,
                cpu_percent: None,
                ram_percent: None,
                disk_health_percent: None,
                disk_type_label: None,
                latency_ms: Some(0.0),
                device_category: "ENDPOINT".into(),
                down_hw_crit: 0,
                down_hw_warn: 0,
                health_score: 0.0,
                health_status: String::new(),
            },
            CmkHost {
                name: "RTR-MIKROTIK-PUSAT".into(),
                alias: "Router Ruijie & MikroTik Core".into(),
                address: "10.10.0.1".into(),
                folder: "/jaringan".into(),
                state: HostState::DOWN,
                acknowledged: false,
                in_downtime: false,
                output: "DOWN".into(),
                last_check: "2026-12-01T09:00:00Z".into(),
                state_age_seconds: 60,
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

        let services = vec![
            CmkService {
                id: "1".into(),
                host_name: "BCPKDR-CSR-01".into(),
                description: "Info_CPU".into(),
                state: ServiceState::OK,
                acknowledged: false,
                in_downtime: false,
                output: "CPU Load : 18.5% | Temp: 46C".into(),
                perf_data: "load=18.5%;85;95;0;100|temp=46".into(),
                metrics: parse_perf_data("load=18.5%;85;95;0;100|temp=46"),
                last_check: String::new(),
                state_age_seconds: 60,
                check_command: "local".into(),
            },
            CmkService {
                id: "2".into(),
                host_name: "BCPKDR-CSR-01".into(),
                description: "Info_RAM_Usage".into(),
                state: ServiceState::OK,
                acknowledged: false,
                in_downtime: false,
                output: "RAM Used: 44.2%".into(),
                perf_data: "ram_percent=44.2%".into(),
                metrics: parse_perf_data("ram_percent=44.2%"),
                last_check: String::new(),
                state_age_seconds: 60,
                check_command: "local".into(),
            },
            CmkService {
                id: "3".into(),
                host_name: "BCPKDR-CSR-01".into(),
                description: "Health_Storage (Samsung NVMe 512GB)".into(),
                state: ServiceState::OK,
                acknowledged: false,
                in_downtime: false,
                output: "Health: 96% | Temp: 35C".into(),
                perf_data: "health=96%|temp=35".into(),
                metrics: parse_perf_data("health=96%|temp=35"),
                last_check: String::new(),
                state_age_seconds: 60,
                check_command: "local".into(),
            },
            CmkService {
                id: "4".into(),
                host_name: "BCPKDR-CSR-01".into(),
                description: "Ping_Gateway".into(),
                state: ServiceState::OK,
                acknowledged: false,
                in_downtime: false,
                output: "Avg RTT : 0.5 ms | Packet Loss : 0%".into(),
                perf_data: "rta=0.0005;;;0;|pl=0;20;50;0;100".into(),
                metrics: parse_perf_data("rta=0.0005;;;0;|pl=0;20;50;0;100"),
                last_check: String::new(),
                state_age_seconds: 60,
                check_command: "local".into(),
            },
        ];

        enrich_hosts_with_telemetry(&mut hosts, &services, None);
        assert_eq!(hosts[0].cpu_percent, Some(18.5));
        assert_eq!(hosts[0].ram_percent, Some(44.2));
        assert_eq!(hosts[0].disk_health_percent, Some(96.0));
        assert_eq!(hosts[0].disk_type_label.as_deref(), Some("NVMe"));
        assert_eq!(hosts[0].latency_ms, Some(0.5));
        assert_eq!(hosts[0].device_category, "ENDPOINT");
        assert_eq!(hosts[0].health_score, 100.0);
        assert_eq!(hosts[0].health_status, "SEHAT");
        assert_eq!(hosts[1].device_category, "INFRA");
        assert_eq!(hosts[1].health_score, 0.0);
        assert_eq!(hosts[1].health_status, "KRITIS");
    }

    #[test]
    fn computes_per_device_health_for_online_offline_endpoint_and_infra() {
        let mk_host = |name: &str, state: HostState, cat: &str| CmkHost {
            name: name.into(),
            alias: name.into(),
            address: "10.0.0.1".into(),
            folder: "/".into(),
            state,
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
            device_category: cat.into(),
            down_hw_crit: 0,
            down_hw_warn: 0,
            health_score: 0.0,
            health_status: String::new(),
        };
        let mk_svc = |host: &str, desc: &str, st: ServiceState| CmkService {
            id: format!("{host}:{desc}"),
            host_name: host.into(),
            description: desc.into(),
            state: st,
            acknowledged: false,
            in_downtime: false,
            output: String::new(),
            perf_data: String::new(),
            metrics: Vec::new(),
            last_check: String::new(),
            state_age_seconds: 0,
            check_command: String::new(),
        };

        let mut hosts = vec![
            mk_host("PC-UP-1WARN", HostState::UP, "ENDPOINT"),
            mk_host("PC-UP-2WARN", HostState::UP, "ENDPOINT"),
            mk_host("PC-UP-1NONHW-CRIT", HostState::UP, "ENDPOINT"),
            mk_host("PC-UP-HW-CRIT", HostState::UP, "ENDPOINT"),
            mk_host("PC-OFF-OK", HostState::DOWN, "ENDPOINT"),
            mk_host("PC-OFF-BADBAT", HostState::DOWN, "ENDPOINT"),
            mk_host("PC-OFF-NOHW", HostState::DOWN, "ENDPOINT"),
            mk_host("RTR-OFF", HostState::DOWN, "INFRA"),
        ];
        let svcs = vec![
            // PC-UP-1WARN: 9 OK + 1 non-hw WARN -> >= 85% SEHAT
            mk_svc("PC-UP-1WARN", "Info_CPU", ServiceState::OK),
            mk_svc("PC-UP-1WARN", "Info_RAM_Usage", ServiceState::OK),
            mk_svc("PC-UP-1WARN", "Storage_Health_NVME", ServiceState::OK),
            mk_svc("PC-UP-1WARN", "S4", ServiceState::OK),
            mk_svc("PC-UP-1WARN", "S5", ServiceState::OK),
            mk_svc("PC-UP-1WARN", "S6", ServiceState::OK),
            mk_svc("PC-UP-1WARN", "S7", ServiceState::OK),
            mk_svc("PC-UP-1WARN", "S8", ServiceState::OK),
            mk_svc("PC-UP-1WARN", "S9", ServiceState::OK),
            mk_svc("PC-UP-1WARN", "Check_MK Discovery", ServiceState::WARN),
            // PC-UP-2WARN: 8 OK + 2 non-hw WARN -> 65..84.9% WASPADA
            mk_svc("PC-UP-2WARN", "S1", ServiceState::OK),
            mk_svc("PC-UP-2WARN", "S2", ServiceState::OK),
            mk_svc("PC-UP-2WARN", "S3", ServiceState::OK),
            mk_svc("PC-UP-2WARN", "S4", ServiceState::OK),
            mk_svc("PC-UP-2WARN", "S5", ServiceState::OK),
            mk_svc("PC-UP-2WARN", "S6", ServiceState::OK),
            mk_svc("PC-UP-2WARN", "S7", ServiceState::OK),
            mk_svc("PC-UP-2WARN", "S8", ServiceState::OK),
            mk_svc("PC-UP-2WARN", "Ping_Gateway", ServiceState::WARN),
            mk_svc("PC-UP-2WARN", "Check_MK Discovery", ServiceState::WARN),
            // PC-UP-1NONHW-CRIT: 3 OK + 1 non-hw CRIT -> 65..84.9% WASPADA (never 96% KRITIS!)
            mk_svc("PC-UP-1NONHW-CRIT", "Storage_Health_NVME", ServiceState::OK),
            mk_svc("PC-UP-1NONHW-CRIT", "Info_CPU", ServiceState::OK),
            mk_svc("PC-UP-1NONHW-CRIT", "Info_RAM_Usage", ServiceState::OK),
            mk_svc("PC-UP-1NONHW-CRIT", "Ping_8.8.8.8", ServiceState::CRIT),
            // PC-UP-HW-CRIT: 2 OK + Storage_Health CRIT -> < 65% KRITIS
            mk_svc("PC-UP-HW-CRIT", "Info_CPU", ServiceState::OK),
            mk_svc("PC-UP-HW-CRIT", "Info_RAM_Usage", ServiceState::OK),
            mk_svc("PC-UP-HW-CRIT", "Storage_Health_HDD", ServiceState::CRIT),
            // PC-OFF-OK: CRIT non-hw ignored, Battery & Storage OK = 100.0% SEHAT
            mk_svc("PC-OFF-OK", "Check_MK", ServiceState::CRIT),
            mk_svc("PC-OFF-OK", "Health_Battery", ServiceState::OK),
            mk_svc("PC-OFF-OK", "Storage_Health_SSD", ServiceState::OK),
            // PC-OFF-BADBAT: Battery CRIT + Storage OK = < 65% KRITIS
            mk_svc("PC-OFF-BADBAT", "Health_Battery", ServiceState::CRIT),
            mk_svc("PC-OFF-BADBAT", "Storage_Health_SSD", ServiceState::OK),
            // PC-OFF-NOHW: only non-hw service = 100.0% OFFLINE
            mk_svc("PC-OFF-NOHW", "Check_MK", ServiceState::CRIT),
            // RTR-OFF: INFRA DOWN = 0.0% KRITIS
            mk_svc("RTR-OFF", "PING", ServiceState::CRIT),
        ];

        enrich_hosts_with_telemetry(&mut hosts, &svcs, None);
        assert!(hosts[0].health_score >= 85.0 && hosts[0].health_status == "SEHAT");
        assert!(hosts[1].health_score >= 65.0 && hosts[1].health_score < 85.0 && hosts[1].health_status == "WASPADA");
        assert!(hosts[2].health_score >= 65.0 && hosts[2].health_score < 85.0 && hosts[2].health_status == "WASPADA");
        assert!(hosts[3].health_score < 65.0 && hosts[3].health_status == "KRITIS");
        assert_eq!((hosts[4].health_score, hosts[4].health_status.as_str()), (100.0, "SEHAT"));
        assert!(hosts[5].health_score < 65.0 && hosts[5].health_status == "KRITIS");
        assert_eq!((hosts[6].health_score, hosts[6].health_status.as_str()), (100.0, "OFFLINE"));
        assert_eq!((hosts[7].health_score, hosts[7].health_status.as_str()), (0.0, "KRITIS"));
    }
}
