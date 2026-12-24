mod livestatus;
mod rrd;
mod xlsx;

use crate::livestatus::{
    clean_lql_val, is_safe_cmk_hostname, json_escape, parse_json_2d_table, query_livestatus_raw,
    send_livestatus_command,
};
use crate::rrd::{build_rrd_matrix, RrdSeries};
use crate::xlsx::{
    build_xlsx_bytes, col_index_to_letter, CellVal, ChartSeriesRef, NativeLineChartSpec, Worksheet,
};
use std::collections::HashMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const PORTAL_TEMPLATE: &str = include_str!("portal.html");

fn main() {
    if let Err(err) = run_cgi() {
        write_json_response(
            500,
            &format!(
                "{{\"status\":\"error\",\"error\":\"{}\"}}",
                json_escape(&err)
            ),
        );
    }
}

fn run_cgi() -> Result<(), String> {
    let site = std::env::var("OMD_SITE").unwrap_or_else(|_| "cmk".to_string());
    let omd_root =
        PathBuf::from(std::env::var("OMD_ROOT").unwrap_or_else(|_| format!("/omd/sites/{site}")));
    let live_socket = omd_root.join("tmp/run/live");
    let perfdata_dir = omd_root.join("var/pnp4nagios/perfdata");
    let rrdtool_cand = omd_root.join("bin/rrdtool");
    let rrdtool_bin = if rrdtool_cand.exists() {
        rrdtool_cand.to_string_lossy().into_owned()
    } else {
        "rrdtool".to_string()
    };

    let qs = std::env::var("QUERY_STRING").unwrap_or_default();
    let params = parse_query_string(&qs);
    let action = params.get("action").map(|s| s.as_str()).unwrap_or("portal");

    match action {
        "api_noc_live" => handle_api_noc_live(&site, &live_socket),
        "reschedule_discovery" => {
            handle_reschedule_discovery(&site, &omd_root, &live_socket, &params)
        }
        "catalog" => handle_catalog(&live_socket),
        "compare_json" => handle_compare_json(&rrdtool_bin, &perfdata_dir, &live_socket, &params),
        "download" => handle_download(&site, &live_socket, &rrdtool_bin, &perfdata_dir, &params),
        _ => {
            let initial_host = params.get("host").cloned().unwrap_or_default();
            let html = PORTAL_TEMPLATE
                .replace("__SITE__", &site.to_ascii_uppercase())
                .replace("__INITIAL_HOST__", &json_escape(&initial_host));
            write_bytes_response("text/html; charset=utf-8", None, html.as_bytes());
            Ok(())
        }
    }
}

fn handle_api_noc_live(site: &str, live_socket: &Path) -> Result<(), String> {
    let hosts_lql = "GET hosts\nColumns: name alias address state hard_state acknowledged scheduled_downtime_depth plugin_output perf_data last_check last_state_change filename num_services_ok num_services_warn num_services_crit num_services_unknown";
    let svcs_lql = "GET services\nColumns: host_name description state hard_state acknowledged scheduled_downtime_depth plugin_output perf_data last_check last_state_change check_command";

    let raw_hosts = query_livestatus_raw(live_socket, hosts_lql, 12)?;
    let raw_svcs = query_livestatus_raw(live_socket, svcs_lql, 15)?;
    let now = now_unix();

    let payload = format!(
        "{{\"status\":\"success\",\"engine\":\"rust-cgi\",\"site\":\"{}\",\"timestamp\":{},\"hosts\":{},\"services\":{}}}",
        json_escape(site),
        now,
        raw_hosts.trim(),
        raw_svcs.trim()
    );
    write_json_response(200, &payload);
    Ok(())
}

fn handle_reschedule_discovery(
    site: &str,
    omd_root: &Path,
    live_socket: &Path,
    params: &HashMap<String, String>,
) -> Result<(), String> {
    let method = std::env::var("REQUEST_METHOD").unwrap_or_default();
    if !method.eq_ignore_ascii_case("POST") {
        write_json_response(
            405,
            "{\"status\":\"error\",\"error\":\"Method POST required\"}",
        );
        return Ok(());
    }

    let cred = std::env::var("HTTP_X_CMK_AUTOMATION")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::env::var("HTTP_AUTHORIZATION").ok().and_then(|v| {
                let t = v.trim();
                t.strip_prefix("Bearer ")
                    .or_else(|| t.strip_prefix("bearer "))
                    .map(|s| s.trim().to_string())
            })
        })
        .unwrap_or_default();

    if cred.is_empty()
        || !cred.contains(' ')
        || cred.contains('\r')
        || cred.contains('\n')
    {
        write_json_response(
            401,
            "{\"status\":\"error\",\"error\":\"Missing automation credentials\"}",
        );
        return Ok(());
    }

    if !verify_local_cmk_automation_auth(site, omd_root, &cred) {
        write_json_response(
            401,
            "{\"status\":\"error\",\"error\":\"Invalid Checkmk automation credentials\"}",
        );
        return Ok(());
    }

    let host = params.get("host").map(|s| s.trim()).unwrap_or_default();
    if !is_safe_cmk_hostname(host) {
        write_json_response(
            400,
            "{\"status\":\"error\",\"error\":\"Invalid host parameter\"}",
        );
        return Ok(());
    }

    let host_check = query_livestatus_raw(
        live_socket,
        &format!("GET hosts\nFilter: name = {host}\nColumns: name"),
        5,
    )?;
    if parse_json_2d_table(&host_check).is_empty() {
        write_json_response(404, "{\"status\":\"error\",\"error\":\"Host not found\"}");
        return Ok(());
    }

    let now = now_unix().max(0);
    let cmds = format!(
        "COMMAND [{now}] SCHEDULE_FORCED_SVC_CHECK;{host};Check_MK;{now}\n\
         COMMAND [{now}] SCHEDULE_FORCED_SVC_CHECK;{host};Check_MK Discovery;{now}"
    );
    send_livestatus_command(live_socket, &cmds, 5)?;

    let body = format!(
        "{{\"status\":\"ok\",\"host\":\"{}\",\"rescheduled\":[\"Check_MK\",\"Check_MK Discovery\"]}}",
        json_escape(host)
    );
    write_json_response(200, &body);
    Ok(())
}

fn verify_local_cmk_automation_auth(site: &str, omd_root: &Path, cred: &str) -> bool {
    use std::io::Read;
    use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
    use std::time::Duration;

    let mut addr = "127.0.0.1".to_string();
    let mut port: u16 = 5000;
    if let Ok(conf) = std::fs::read_to_string(omd_root.join("etc/omd/site.conf")) {
        for line in conf.lines() {
            let trimmed = line.trim();
            if let Some(val) = trimmed.strip_prefix("CONFIG_APACHE_TCP_ADDR=") {
                let clean = val.trim().trim_matches('\'').trim_matches('"');
                if !clean.is_empty() {
                    addr = clean.to_string();
                }
            } else if let Some(val) = trimmed.strip_prefix("CONFIG_APACHE_TCP_PORT=") {
                let clean = val.trim().trim_matches('\'').trim_matches('"');
                if let Ok(p) = clean.parse::<u16>() {
                    port = p;
                }
            }
        }
    }

    let connect_to = |h: &str, p: u16| -> Option<TcpStream> {
        let sock: SocketAddr = (h, p).to_socket_addrs().ok()?.next()?;
        TcpStream::connect_timeout(&sock, Duration::from_secs(3)).ok()
    };

    let Some(mut stream) = connect_to(&addr, port).or_else(|| connect_to("127.0.0.1", 80)) else {
        return false;
    };
    let timeout = Some(Duration::from_secs(4));
    let _ = stream.set_read_timeout(timeout);
    let _ = stream.set_write_timeout(timeout);

    let req = format!(
        "GET /{site}/check_mk/api/1.0/version HTTP/1.0\r\n\
         Host: 127.0.0.1\r\n\
         Authorization: Bearer {cred}\r\n\
         Accept: application/json\r\n\
         Connection: close\r\n\r\n"
    );
    if stream.write_all(req.as_bytes()).is_err() {
        return false;
    }

    let mut buf = [0u8; 512];
    let n = stream.read(&mut buf).unwrap_or(0);
    if n == 0 {
        return false;
    }
    let resp = String::from_utf8_lossy(&buf[..n]);
    let first_line = resp.lines().next().unwrap_or_default();
    first_line.starts_with("HTTP/1.1 200 ") || first_line.starts_with("HTTP/1.0 200 ")
}

fn handle_catalog(live_socket: &Path) -> Result<(), String> {
    let h_raw = query_livestatus_raw(
        live_socket,
        "GET hosts\nColumns: name alias address state num_services_ok num_services_warn num_services_crit",
        12,
    )?;
    let s_raw = query_livestatus_raw(
        live_socket,
        "GET services\nColumns: host_name description state",
        15,
    )?;

    let h_rows = parse_json_2d_table(&h_raw);
    let s_rows = parse_json_2d_table(&s_raw);

    let mut h_items = Vec::new();
    for r in h_rows {
        if r.len() < 7 {
            continue;
        }
        let st = match r[3].as_str() {
            "1" => "DOWN",
            "2" => "UNREACH",
            _ => "UP",
        };
        h_items.push(format!(
            "{{\"name\":\"{}\",\"alias\":\"{}\",\"address\":\"{}\",\"state\":\"{}\",\"ok\":{},\"warn\":{},\"crit\":{}}}",
            json_escape(&r[0]),
            json_escape(&r[1]),
            json_escape(&r[2]),
            st,
            r[4].parse::<u32>().unwrap_or(0),
            r[5].parse::<u32>().unwrap_or(0),
            r[6].parse::<u32>().unwrap_or(0),
        ));
    }

    let mut s_items = Vec::new();
    for r in s_rows {
        if r.len() < 2 {
            continue;
        }
        s_items.push(format!(
            "{{\"host\":\"{}\",\"desc\":\"{}\"}}",
            json_escape(&r[0]),
            json_escape(&r[1])
        ));
    }

    let out = format!(
        "{{\"hosts\":[{}],\"services\":[{}]}}",
        h_items.join(","),
        s_items.join(",")
    );
    write_json_response(200, &out);
    Ok(())
}

fn handle_compare_json(
    rrdtool_bin: &str,
    perfdata_dir: &Path,
    live_socket: &Path,
    params: &HashMap<String, String>,
) -> Result<(), String> {
    let tz_off = detect_local_tz_offset_sec();
    let now = now_unix();
    let start = params
        .get("start")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(now - 86_400);
    let end = params
        .get("end")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(now)
        .max(start + 60);
    let host_param = params.get("host").map(|s| s.trim()).unwrap_or_default();
    let svc_filter = params.get("service").map(|s| s.trim()).unwrap_or("ping");
    let multi_svcs: Vec<String> = params
        .get("services")
        .map(|s| {
            s.split("||")
                .map(|x| x.trim().to_string())
                .filter(|x| !x.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let primary_only = params.get("primary").map(|s| s != "0").unwrap_or(true);

    let target_hosts = resolve_target_hosts(live_socket, host_param, "")?;
    let mut matrix = build_rrd_matrix(
        rrdtool_bin,
        perfdata_dir,
        &target_hosts,
        "",
        if multi_svcs.is_empty() {
            svc_filter
        } else {
            ""
        },
        start,
        end,
        48,
    );

    if !multi_svcs.is_empty() {
        matrix.series.retain(|s| {
            multi_svcs
                .iter()
                .any(|sel| s.service.eq_ignore_ascii_case(sel) || s.service.contains(sel))
        });
    }
    if primary_only {
        matrix.series.retain(|s| {
            let lbl = s.label.to_ascii_lowercase();
            let md = s.metric_display.to_ascii_lowercase();
            !lbl.contains("rtmin")
                && !lbl.contains("rtmax")
                && !md.ends_with("rtmin")
                && !md.ends_with("rtmax")
        });
    }

    let ts_json: Vec<String> = matrix
        .timestamps
        .iter()
        .map(|t| format!("\"{}\"", format_ts_hm(*t, tz_off)))
        .collect();

    let mut ser_json = Vec::new();
    for s in &matrix.series {
        let vals: Vec<String> = matrix
            .timestamps
            .iter()
            .map(|t| match s.points.get(t) {
                Some(v) => format!("{v:.3}"),
                None => "null".to_string(),
            })
            .collect();
        ser_json.push(format!(
            "{{\"name\":\"{} - {}\",\"kind\":\"{}\",\"unit\":\"{}\",\"min\":{:.2},\"avg\":{:.2},\"max\":{:.2},\"last\":{:.2},\"values\":[{}]}}",
            json_escape(&s.host),
            json_escape(&s.metric_display),
            json_escape(&s.kind),
            json_escape(&s.unit),
            s.min,
            s.avg,
            s.max,
            s.last,
            vals.join(",")
        ));
    }

    let mut ev_json = Vec::new();
    for ev in matrix.loss_events.iter().take(500) {
        ev_json.push(format!(
            "{{\"time\":\"{}\",\"host\":\"{}\",\"series\":\"{}\",\"avg\":{:.3},\"peak\":{:.3},\"severity\":\"{}\"}}",
            format_ts_hm(ev.timestamp, tz_off),
            json_escape(&ev.host),
            json_escape(&ev.series_name),
            ev.avg_loss,
            ev.peak_loss,
            json_escape(&ev.severity)
        ));
    }

    let body = format!(
        "{{\"timestamps\":[{}],\"series\":[{}],\"lossEvents\":[{}]}}",
        ts_json.join(","),
        ser_json.join(","),
        ev_json.join(",")
    );
    write_json_response(200, &body);
    Ok(())
}

fn handle_download(
    site: &str,
    live_socket: &Path,
    rrdtool_bin: &str,
    perfdata_dir: &Path,
    params: &HashMap<String, String>,
) -> Result<(), String> {
    let tz_off = detect_local_tz_offset_sec();
    let now = now_unix();
    let start = params
        .get("start")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(now - 30 * 86_400);
    let end = params
        .get("end")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(now)
        .max(start + 60);

    let exact_host = clean_lql_val(params.get("host").map(|s| s.as_str()).unwrap_or_default());
    let host_regex = if exact_host.is_empty() {
        clean_lql_val(
            params
                .get("host_regex")
                .map(|s| s.as_str())
                .unwrap_or_default(),
        )
    } else {
        String::new()
    };
    let exact_service = clean_lql_val(
        params
            .get("exact_service")
            .map(|s| s.as_str())
            .unwrap_or_default(),
    );
    let service_filter = if exact_service.is_empty() {
        clean_lql_val(
            params
                .get("service_filter")
                .or_else(|| params.get("service"))
                .map(|s| s.as_str())
                .unwrap_or_default(),
        )
    } else {
        String::new()
    };

    let fmt = params.get("format").map(|s| s.as_str()).unwrap_or("xlsx");
    let scope = params.get("scope").map(|s| s.as_str()).unwrap_or("full");
    let include_rrd = params.get("rrd").map(|s| s != "0").unwrap_or(true);

    let start_label = format_ts_hm(start, tz_off);
    let end_label = format_ts_hm(end, tz_off);
    let duration_label = human_duration_label(end - start);

    // 1. Live Services (8 columns matching exact Checkmk enterprise report)
    let mut live_svc_rows: Vec<Vec<CellVal>> = Vec::new();
    if matches!(scope, "full" | "live_services") {
        let mut lql = String::from(
            "GET services\nColumns: host_name description state plugin_output perf_data last_check last_state_change check_command",
        );
        append_host_service_lql_filters(
            &mut lql,
            &exact_host,
            &host_regex,
            &exact_service,
            &service_filter,
            "description",
        );
        let mut raw_rows = parse_json_2d_table(&query_livestatus_raw(live_socket, &lql, 25)?);
        raw_rows.sort_by(|a, b| {
            let rank = |code: &str| match code {
                "2" => 0,
                "1" => 1,
                "3" => 2,
                _ => 3,
            };
            let ra = a.get(2).map(|s| rank(s)).unwrap_or(4);
            let rb = b.get(2).map(|s| rank(s)).unwrap_or(4);
            ra.cmp(&rb)
                .then_with(|| a.first().cmp(&b.first()))
                .then_with(|| a.get(1).cmp(&b.get(1)))
        });
        for r in raw_rows {
            if r.len() < 8 {
                continue;
            }
            let (st_txt, st_style) = service_state_label(&r[2]);
            let lc = r[5]
                .parse::<i64>()
                .ok()
                .filter(|&t| t > 0)
                .map(|t| format_ts_hms(t, tz_off))
                .unwrap_or_else(|| "-".into());
            let lsc = r[6]
                .parse::<i64>()
                .ok()
                .filter(|&t| t > 0)
                .map(|t| format_ts_hms(t, tz_off))
                .unwrap_or_else(|| "-".into());
            live_svc_rows.push(vec![
                CellVal::Text(r[0].clone()),
                CellVal::Text(r[1].clone()),
                CellVal::StyledText(st_txt.into(), st_style),
                CellVal::Text(r[3].clone()),
                CellVal::Text(r[4].clone()),
                CellVal::Text(lc),
                CellVal::Text(lsc),
                CellVal::Text(r[7].clone()),
            ]);
        }
    }

    // 2. SLA Host (8 columns via GET statehist)
    let mut host_sla_rows: Vec<(f64, Vec<CellVal>)> = Vec::new();
    if matches!(scope, "full" | "host_sla") {
        let mut lql = format!(
            "GET statehist\nColumns: host_name\nFilter: time >= {start}\nFilter: time < {end}\nFilter: service_description ="
        );
        if !exact_host.is_empty() {
            lql.push_str(&format!("\nFilter: host_name = {exact_host}"));
        } else if !host_regex.is_empty() {
            lql.push_str(&format!("\nFilter: host_name ~~ {host_regex}"));
        }
        lql.push_str(
            "\nStats: sum duration_ok\nStats: sum duration_warning\nStats: sum duration_critical\nStats: sum duration_unmonitored\nStats: sum duration_part_ok\nStats: sum duration_part_warning\nStats: sum duration_part_critical",
        );
        if let Ok(raw) = query_livestatus_raw(live_socket, &lql, 40) {
            for r in parse_json_2d_table(&raw) {
                if r.len() < 8 {
                    continue;
                }
                let dur_up: f64 = r[1].parse().unwrap_or(0.0);
                let dur_down: f64 = r[2].parse().unwrap_or(0.0);
                let dur_unreach: f64 = r[3].parse().unwrap_or(0.0);
                let dur_unmon: f64 = r[4].parse().unwrap_or(0.0);
                let monitored = dur_up + dur_down + dur_unreach;
                let (up_pct, down_pct, unreach_pct) = if monitored > 0.0 {
                    (
                        round3((dur_up / monitored) * 100.0),
                        round3((dur_down / monitored) * 100.0),
                        round3((dur_unreach / monitored) * 100.0),
                    )
                } else {
                    (
                        round3(r[5].parse::<f64>().unwrap_or(0.0) * 100.0),
                        round3(r[6].parse::<f64>().unwrap_or(0.0) * 100.0),
                        round3(r[7].parse::<f64>().unwrap_or(0.0) * 100.0),
                    )
                };
                let st = if up_pct >= 99.5 {
                    2
                } else if up_pct >= 98.0 {
                    3
                } else {
                    4
                };
                host_sla_rows.push((
                    up_pct,
                    vec![
                        CellVal::Text(r[0].clone()),
                        CellVal::StyledNum(up_pct, st),
                        if down_pct > 0.0 {
                            CellVal::StyledNum(down_pct, 4)
                        } else {
                            CellVal::Num(0.0)
                        },
                        CellVal::Num(unreach_pct),
                        CellVal::Num(round2(dur_up / 3600.0)),
                        CellVal::Num(round2(dur_down / 3600.0)),
                        CellVal::Num(round2(dur_unreach / 3600.0)),
                        CellVal::Num(round2(dur_unmon / 3600.0)),
                    ],
                ));
            }
            host_sla_rows
                .sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        }
    }

    // 3. SLA Service (9 columns via GET statehist)
    let mut svc_sla_rows: Vec<(f64, Vec<CellVal>)> = Vec::new();
    if matches!(scope, "full" | "service_sla") {
        let mut lql = format!(
            "GET statehist\nColumns: host_name service_description\nFilter: time >= {start}\nFilter: time < {end}\nFilter: service_description !="
        );
        append_host_service_lql_filters(
            &mut lql,
            &exact_host,
            &host_regex,
            &exact_service,
            &service_filter,
            "service_description",
        );
        lql.push_str(
            "\nStats: sum duration_ok\nStats: sum duration_warning\nStats: sum duration_critical\nStats: sum duration_unknown\nStats: sum duration_unmonitored",
        );
        if let Ok(raw) = query_livestatus_raw(live_socket, &lql, 45) {
            for r in parse_json_2d_table(&raw) {
                if r.len() < 7 {
                    continue;
                }
                let d_ok: f64 = r[2].parse().unwrap_or(0.0);
                let d_warn: f64 = r[3].parse().unwrap_or(0.0);
                let d_crit: f64 = r[4].parse().unwrap_or(0.0);
                let d_unkn: f64 = r[5].parse().unwrap_or(0.0);
                let d_unmon: f64 = r[6].parse().unwrap_or(0.0);
                let monitored = d_ok + d_warn + d_crit + d_unkn;
                if monitored <= 0.0 {
                    continue;
                }
                let ok_pct = round3((d_ok / monitored) * 100.0);
                let warn_pct = round3((d_warn / monitored) * 100.0);
                let crit_pct = round3((d_crit / monitored) * 100.0);
                let unkn_pct = round3((d_unkn / monitored) * 100.0);
                let st = if ok_pct >= 99.0 {
                    2
                } else if ok_pct >= 95.0 {
                    3
                } else {
                    4
                };
                svc_sla_rows.push((
                    ok_pct,
                    vec![
                        CellVal::Text(r[0].clone()),
                        CellVal::Text(r[1].clone()),
                        CellVal::StyledNum(ok_pct, st),
                        if warn_pct > 0.0 {
                            CellVal::StyledNum(warn_pct, 3)
                        } else {
                            CellVal::Num(0.0)
                        },
                        if crit_pct > 0.0 {
                            CellVal::StyledNum(crit_pct, 4)
                        } else {
                            CellVal::Num(0.0)
                        },
                        CellVal::Num(unkn_pct),
                        CellVal::Num(round2(d_ok / 3600.0)),
                        CellVal::Num(round2(d_crit / 3600.0)),
                        CellVal::Num(round2(d_unmon / 3600.0)),
                    ],
                ));
            }
            svc_sla_rows.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        }
    }

    // 4. Riwayat Alert HARD Events (7 columns via GET log)
    let mut alert_rows: Vec<Vec<CellVal>> = Vec::new();
    if matches!(scope, "full" | "alerts") {
        let mut lql = format!(
            "GET log\nColumns: time type host_name service_description state state_type plugin_output\nFilter: time >= {start}\nFilter: time < {end}\nFilter: class = 1\nFilter: state_type = HARD"
        );
        append_host_service_lql_filters(
            &mut lql,
            &exact_host,
            &host_regex,
            &exact_service,
            &service_filter,
            "service_description",
        );
        lql.push_str("\nLimit: 15000");
        if let Ok(raw) = query_livestatus_raw(live_socket, &lql, 45) {
            for r in parse_json_2d_table(&raw) {
                if r.len() < 7 {
                    continue;
                }
                let ts = r[0].parse::<i64>().unwrap_or(0);
                let ev_type = &r[1];
                let svc_desc = &r[3];
                let is_host = svc_desc.is_empty() || ev_type.to_ascii_uppercase().contains("HOST");
                let (st_lbl, st_idx) = if is_host {
                    match r[4].as_str() {
                        "0" => ("UP", 2),
                        "1" => ("DOWN", 4),
                        _ => ("UNREACH", 3),
                    }
                } else {
                    service_state_label(&r[4])
                };
                alert_rows.push(vec![
                    CellVal::Text(format_ts_hms(ts, tz_off)),
                    CellVal::Text(ev_type.clone()),
                    CellVal::StyledText(st_lbl.into(), st_idx),
                    CellVal::Text(r[2].clone()),
                    CellVal::Text(if svc_desc.is_empty() {
                        "(Host Check)".into()
                    } else {
                        svc_desc.clone()
                    }),
                    CellVal::Text(r[5].clone()),
                    CellVal::Text(r[6].clone()),
                ]);
            }
        }
    }

    // 5. RRD Summary, Time-Series Matrix, Loss Log & Multi-Charts
    let need_rrd = matches!(scope, "full" | "rrd" | "rrd_matrix") || (fmt == "xlsx" && include_rrd);
    let multi_svcs: Vec<String> = params
        .get("services")
        .map(|s| {
            s.split("||")
                .map(|x| x.trim().to_string())
                .filter(|x| !x.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let mut rrd_matrix = if need_rrd {
        let target_hosts = resolve_target_hosts(live_socket, &exact_host, &host_regex)?;
        build_rrd_matrix(
            rrdtool_bin,
            perfdata_dir,
            &target_hosts,
            if multi_svcs.is_empty() {
                &exact_service
            } else {
                ""
            },
            if multi_svcs.is_empty() {
                &service_filter
            } else {
                ""
            },
            start,
            end,
            45,
        )
    } else {
        Default::default()
    };
    if !multi_svcs.is_empty() {
        rrd_matrix.series.retain(|s| {
            multi_svcs
                .iter()
                .any(|sel| s.service.eq_ignore_ascii_case(sel) || s.service.contains(sel))
        });
    }

    let matrix_series_limit = 30usize.min(rrd_matrix.series.len());
    let matrix_series = &rrd_matrix.series[..matrix_series_limit];
    let chart_specs = if fmt == "xlsx"
        && include_rrd
        && rrd_matrix.timestamps.len() >= 2
        && !matrix_series.is_empty()
    {
        build_multi_charts(matrix_series, rrd_matrix.timestamps.len() + 1)
    } else {
        Vec::new()
    };

    let target_host_label = if !exact_host.is_empty() {
        exact_host.clone()
    } else if !host_regex.is_empty() {
        format!("Regex: {host_regex}")
    } else {
        "Semua Host".into()
    };
    let target_svc_label = if !exact_service.is_empty() {
        exact_service.clone()
    } else if !service_filter.is_empty() {
        format!("Mengandung: {service_filter}")
    } else {
        "Semua Service".into()
    };

    let mut sheets: Vec<Worksheet> = Vec::new();

    // Sheet 1: Ringkasan SLA
    if scope == "full" {
        let avg_host_sla = if host_sla_rows.is_empty() {
            0.0
        } else {
            round3(host_sla_rows.iter().map(|x| x.0).sum::<f64>() / host_sla_rows.len() as f64)
        };
        let avg_svc_sla = if svc_sla_rows.is_empty() {
            0.0
        } else {
            round3(svc_sla_rows.iter().map(|x| x.0).sum::<f64>() / svc_sla_rows.len() as f64)
        };
        sheets.push(Worksheet {
            name: "Ringkasan SLA".into(),
            rows: vec![
                vec![
                    CellVal::Text("Parameter Laporan".into()),
                    CellVal::Text("Nilai".into()),
                    CellVal::Text("Keterangan".into()),
                ],
                vec![
                    CellVal::Text("Checkmk Site".into()),
                    CellVal::Text(site.into()),
                    CellVal::Text("Diekspor langsung dari server Checkmk".into()),
                ],
                vec![
                    CellVal::Text("Target Host".into()),
                    CellVal::Text(target_host_label.clone()),
                    CellVal::Text("Cakupan host pada laporan".into()),
                ],
                vec![
                    CellVal::Text("Target Service".into()),
                    CellVal::Text(target_svc_label.clone()),
                    CellVal::Text("Cakupan service pada laporan".into()),
                ],
                vec![
                    CellVal::Text("Periode Histori".into()),
                    CellVal::Text(format!("{start_label} s/d {end_label}")),
                    CellVal::Text(duration_label),
                ],
                vec![
                    CellVal::Text("Waktu Generate".into()),
                    CellVal::Text(format_ts_hms(now, tz_off)),
                    CellVal::Text("Waktu lokal server".into()),
                ],
                vec![
                    CellVal::Text("Service Terkini".into()),
                    CellVal::Num(live_svc_rows.len() as f64),
                    CellVal::Text("Snapshot status service live".into()),
                ],
                vec![
                    CellVal::Text("Jumlah Host (SLA)".into()),
                    CellVal::Num(host_sla_rows.len() as f64),
                    CellVal::Text("Dari Livestatus statehist".into()),
                ],
                vec![
                    CellVal::Text("Rata-rata SLA Host (%)".into()),
                    CellVal::StyledNum(avg_host_sla, if avg_host_sla >= 99.0 { 2 } else { 3 }),
                    CellVal::Text("Persentase UP rata-rata".into()),
                ],
                vec![
                    CellVal::Text("Jumlah Service (SLA)".into()),
                    CellVal::Num(svc_sla_rows.len() as f64),
                    CellVal::Text("Dari Livestatus statehist".into()),
                ],
                vec![
                    CellVal::Text("Rata-rata SLA Service (%)".into()),
                    CellVal::StyledNum(avg_svc_sla, if avg_svc_sla >= 99.0 { 2 } else { 3 }),
                    CellVal::Text("Persentase OK rata-rata".into()),
                ],
                vec![
                    CellVal::Text("Total Kejadian HARD Alert".into()),
                    CellVal::Num(alert_rows.len() as f64),
                    CellVal::Text("HOST ALERT & SERVICE ALERT".into()),
                ],
                vec![
                    CellVal::Text("Total Seri Metrik RRD".into()),
                    CellVal::Num(rrd_matrix.series.len() as f64),
                    CellVal::Text("Ringkasan Min / Avg / Peak / Last".into()),
                ],
                vec![
                    CellVal::Text("Titik Data Matrix RRD".into()),
                    CellVal::Num(rrd_matrix.timestamps.len() as f64),
                    CellVal::Text(
                        "Baris angka pasti per timestamp di sheet Data Grafik RRD".into(),
                    ),
                ],
                vec![
                    CellVal::Text("Grafik Native Excel".into()),
                    CellVal::Num(chart_specs.len() as f64),
                    CellVal::Text("Jumlah chart otomatis di sheet Grafik Metrik".into()),
                ],
            ],
        });
    }

    // Sheet 2: Status Service Live
    if matches!(scope, "full" | "live_services") {
        let mut rows = vec![vec![
            CellVal::Text("Host Name".into()),
            CellVal::Text("Service Description".into()),
            CellVal::Text("State".into()),
            CellVal::Text("Plugin Output".into()),
            CellVal::Text("PerfData".into()),
            CellVal::Text("Last Check".into()),
            CellVal::Text("Last State Change".into()),
            CellVal::Text("Check Command".into()),
        ]];
        rows.extend(live_svc_rows);
        sheets.push(Worksheet {
            name: "Status Service Live".into(),
            rows,
        });
    }

    // Sheet 3: SLA Host
    if matches!(scope, "full" | "host_sla") {
        let mut rows = vec![vec![
            CellVal::Text("Host Name".into()),
            CellVal::Text("UP (%)".into()),
            CellVal::Text("DOWN (%)".into()),
            CellVal::Text("UNREACH (%)".into()),
            CellVal::Text("Durasi UP (Jam)".into()),
            CellVal::Text("Durasi DOWN (Jam)".into()),
            CellVal::Text("Durasi UNREACH (Jam)".into()),
            CellVal::Text("Unmonitored (Jam)".into()),
        ]];
        rows.extend(host_sla_rows.into_iter().map(|x| x.1));
        sheets.push(Worksheet {
            name: "SLA Host".into(),
            rows,
        });
    }

    // Sheet 4: SLA Service
    if matches!(scope, "full" | "service_sla") {
        let mut rows = vec![vec![
            CellVal::Text("Host Name".into()),
            CellVal::Text("Service Description".into()),
            CellVal::Text("OK (%)".into()),
            CellVal::Text("WARN (%)".into()),
            CellVal::Text("CRIT (%)".into()),
            CellVal::Text("UNKNOWN (%)".into()),
            CellVal::Text("Durasi OK (Jam)".into()),
            CellVal::Text("Durasi CRIT (Jam)".into()),
            CellVal::Text("Unmonitored (Jam)".into()),
        ]];
        rows.extend(svc_sla_rows.into_iter().map(|x| x.1));
        sheets.push(Worksheet {
            name: "SLA Service".into(),
            rows,
        });
    }

    // Sheet 5: Riwayat Alert
    if matches!(scope, "full" | "alerts") {
        let mut rows = vec![vec![
            CellVal::Text("Waktu".into()),
            CellVal::Text("Tipe Event".into()),
            CellVal::Text("State".into()),
            CellVal::Text("Host Name".into()),
            CellVal::Text("Service".into()),
            CellVal::Text("State Type".into()),
            CellVal::Text("Plugin Output".into()),
        ]];
        rows.extend(alert_rows);
        sheets.push(Worksheet {
            name: "Riwayat Alert".into(),
            rows,
        });
    }

    // Sheet 6: Histori Metrik RRD (Min / Avg / Peak / Last / Sample Count)
    if matches!(scope, "full" | "rrd") || (scope == "rrd_matrix" && fmt == "xlsx") {
        let mut rows = vec![vec![
            CellVal::Text("Host Name".into()),
            CellVal::Text("Nama Metrik RRD".into()),
            CellVal::Text("Satuan".into()),
            CellVal::Text("Minimum".into()),
            CellVal::Text("Rata-rata (Avg)".into()),
            CellVal::Text("Maximum (Peak)".into()),
            CellVal::Text("Terakhir (Last)".into()),
            CellVal::Text("Jumlah Sampel".into()),
        ]];
        for s in &rrd_matrix.series {
            rows.push(vec![
                CellVal::Text(s.host.clone()),
                CellVal::Text(s.metric_display.clone()),
                CellVal::Text(if s.unit.is_empty() {
                    "-".into()
                } else {
                    s.unit.clone()
                }),
                CellVal::Num(s.min),
                CellVal::Num(s.avg),
                CellVal::Num(s.max),
                CellVal::Num(s.last),
                CellVal::Num(s.sample_count as f64),
            ]);
        }
        sheets.push(Worksheet {
            name: "Histori Metrik RRD".into(),
            rows,
        });
    }

    // Sheet 7: Data Grafik RRD (Genuine Empty Cells when offline!)
    if !rrd_matrix.timestamps.is_empty()
        && !matrix_series.is_empty()
        && (matches!(scope, "full" | "rrd" | "rrd_matrix") || include_rrd)
    {
        let multi_host = {
            let first = &matrix_series[0].host;
            matrix_series.iter().any(|s| &s.host != first)
        };
        let mut hdr = vec![CellVal::Text("Waktu".into())];
        for s in matrix_series {
            let u = if s.unit.is_empty() {
                String::new()
            } else {
                format!(" ({})", s.unit)
            };
            let col_title = if multi_host {
                format!("{} - {}{}", s.host, s.metric_display, u)
            } else {
                format!("{}{}", s.metric_display, u)
            };
            hdr.push(CellVal::Text(col_title));
        }
        let mut rrd_rows = vec![hdr];
        for ts in &rrd_matrix.timestamps {
            let mut row = vec![CellVal::Text(format_ts_hm(*ts, tz_off))];
            for s in matrix_series {
                match s.points.get(ts) {
                    Some(&v) => row.push(CellVal::Num(v)),
                    None => row.push(CellVal::Empty),
                }
            }
            rrd_rows.push(row);
        }
        sheets.push(Worksheet {
            name: "Data Grafik RRD".into(),
            rows: rrd_rows,
        });
    } else if scope == "rrd_matrix" {
        sheets.push(Worksheet {
            name: "Data Grafik RRD".into(),
            rows: vec![
                vec![
                    CellVal::Text("Waktu".into()),
                    CellVal::Text("Informasi".into()),
                ],
                vec![
                    CellVal::Text("-".into()),
                    CellVal::Text(
                        "Tidak ditemukan data RRD pada filter host/service & periode yang dipilih."
                            .into(),
                    ),
                ],
            ],
        });
    }

    // Sheet 8: Log Packet Loss
    if !rrd_matrix.loss_events.is_empty() && (fmt == "xlsx" || scope == "full") {
        let mut loss_rows = vec![vec![
            CellVal::Text("Waktu (Jam)".into()),
            CellVal::Text("Host Name".into()),
            CellVal::Text("Target / Koneksi".into()),
            CellVal::Text("Loss Rata-rata (%)".into()),
            CellVal::Text("Peak Loss (%)".into()),
            CellVal::Text("Status".into()),
        ]];
        for ev in rrd_matrix.loss_events.iter().take(5000) {
            let st = if ev.severity == "LOSS TINGGI" { 4 } else { 3 };
            loss_rows.push(vec![
                CellVal::Text(format_ts_hm(ev.timestamp, tz_off)),
                CellVal::Text(ev.host.clone()),
                CellVal::Text(ev.series_name.clone()),
                CellVal::Num(ev.avg_loss),
                CellVal::Num(ev.peak_loss),
                CellVal::StyledText(ev.severity.clone(), st),
            ]);
        }
        sheets.push(Worksheet {
            name: "Log Packet Loss".into(),
            rows: loss_rows,
        });
    }

    // Sheet 9 Metadata: Grafik Metrik
    let chart_ws_meta = Worksheet {
        name: "Grafik Metrik".into(),
        rows: vec![
            vec![
                CellVal::Text("Target Host".into()),
                CellVal::Text("Target Service".into()),
                CellVal::Text("Periode Histori".into()),
                CellVal::Text("Jumlah Titik Data".into()),
                CellVal::Text("Sumber Data Grafik".into()),
            ],
            vec![
                CellVal::Text(target_host_label),
                CellVal::Text(target_svc_label),
                CellVal::Text(format!("{start_label} s/d {end_label}")),
                CellVal::Num(rrd_matrix.timestamps.len() as f64),
                CellVal::Text("Sheet 'Data Grafik RRD' (angka pasti per timestamp)".into()),
            ],
        ],
    };

    let host_slug = sanitize_fn_slug(if exact_host.is_empty() {
        "all"
    } else {
        &exact_host
    });
    let filename_base = format!(
        "checkmk-{site}-{host_slug}-{scope}-{}_to_{}",
        sanitize_fn_slug(&start_label),
        sanitize_fn_slug(&end_label)
    );

    // CSV output (supports all scopes!)
    if fmt == "csv" || fmt == "csv_id" {
        let sep = if fmt == "csv_id" { ';' } else { ',' };
        let mut csv = String::from("\u{FEFF}");
        if scope == "full" {
            for sh in &sheets {
                append_sheet_to_csv(&mut csv, sh, sep);
            }
            if !chart_specs.is_empty() {
                append_sheet_to_csv(&mut csv, &chart_ws_meta, sep);
            }
        } else if let Some(target_sh) = sheets
            .iter()
            .find(|s| scope == "rrd_matrix" && s.name == "Data Grafik RRD")
            .or_else(|| sheets.first())
        {
            append_sheet_to_csv(&mut csv, target_sh, sep);
        }
        write_bytes_response(
            "text/csv; charset=utf-8",
            Some(&format!("{filename_base}.csv")),
            csv.as_bytes(),
        );
        return Ok(());
    }

    let chart_arg = if chart_specs.is_empty() {
        None
    } else {
        Some((&chart_ws_meta, chart_specs.as_slice()))
    };
    let xlsx_bytes = build_xlsx_bytes(&sheets, chart_arg);
    write_bytes_response(
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        Some(&format!("{filename_base}.xlsx")),
        &xlsx_bytes,
    );
    Ok(())
}

fn build_multi_charts(matrix_series: &[RrdSeries], last_row: usize) -> Vec<NativeLineChartSpec> {
    let palette = [
        "10B981", "2563EB", "F59E0B", "EF4444", "8B5CF6", "06B6D4", "EC4899", "84CC16",
    ];
    let mut charts = Vec::new();

    let mut loss_refs = Vec::new();
    let mut lat_refs = Vec::new();
    let mut general_groups: Vec<(String, Vec<(usize, &RrdSeries)>)> = Vec::new();

    for (idx, s) in matrix_series.iter().enumerate() {
        let col_letter = col_index_to_letter(idx + 1);
        if s.kind == "loss" && loss_refs.len() < 8 {
            loss_refs.push(ChartSeriesRef {
                title: s.metric_display.clone(),
                sheet_name: "Data Grafik RRD".into(),
                col_letter,
                row_start: 2,
                row_end: last_row,
                color_hex: palette[loss_refs.len() % palette.len()].into(),
            });
        } else if s.kind == "latency"
            && !s.metric_display.ends_with("rtmax")
            && !s.metric_display.ends_with("rtmin")
            && lat_refs.len() < 8
        {
            lat_refs.push(ChartSeriesRef {
                title: s.metric_display.clone(),
                sheet_name: "Data Grafik RRD".into(),
                col_letter,
                row_start: 2,
                row_end: last_row,
                color_hex: palette[lat_refs.len() % palette.len()].into(),
            });
        } else if s.kind == "general" {
            let prefix = s
                .service
                .split_whitespace()
                .take(2)
                .collect::<Vec<_>>()
                .join(" ");
            let gkey = format!(
                "{} — {}",
                s.host,
                if prefix.is_empty() { "Metrik" } else { &prefix }
            );
            if let Some(g) = general_groups.iter_mut().find(|(k, _)| k == &gkey) {
                if g.1.len() < 6 {
                    g.1.push((idx, s));
                }
            } else {
                general_groups.push((gkey, vec![(idx, s)]));
            }
        }
    }

    if !loss_refs.is_empty() {
        charts.push(NativeLineChartSpec {
            chart_title: "Perbandingan Packet Loss (%) — Semua Koneksi".into(),
            category_sheet: "Data Grafik RRD".into(),
            category_col: "A".into(),
            row_start: 2,
            row_end: last_row,
            series: loss_refs,
        });
    }
    if !lat_refs.is_empty() {
        charts.push(NativeLineChartSpec {
            chart_title: "Perbandingan Latency / Response Time (ms) — Semua Koneksi".into(),
            category_sheet: "Data Grafik RRD".into(),
            category_col: "A".into(),
            row_start: 2,
            row_end: last_row,
            series: lat_refs,
        });
    }
    for (title, items) in general_groups {
        if charts.len() >= 8 {
            break;
        }
        let refs = items
            .iter()
            .enumerate()
            .map(|(ci, (col_idx, s))| ChartSeriesRef {
                title: s.metric_display.clone(),
                sheet_name: "Data Grafik RRD".into(),
                col_letter: col_index_to_letter(*col_idx + 1),
                row_start: 2,
                row_end: last_row,
                color_hex: palette[ci % palette.len()].into(),
            })
            .collect();
        charts.push(NativeLineChartSpec {
            chart_title: title,
            category_sheet: "Data Grafik RRD".into(),
            category_col: "A".into(),
            row_start: 2,
            row_end: last_row,
            series: refs,
        });
    }

    charts
}

fn append_sheet_to_csv(csv: &mut String, sh: &Worksheet, sep: char) {
    let sep_s = sep.to_string();
    for row in &sh.rows {
        let cells: Vec<String> = row
            .iter()
            .map(|c| match c {
                CellVal::Empty => String::new(),
                CellVal::Text(s) | CellVal::StyledText(s, _) => csv_esc(s, sep),
                CellVal::Num(n) | CellVal::StyledNum(n, _) => {
                    let s = format!("{n:.3}");
                    s.trim_end_matches('0').trim_end_matches('.').to_string()
                }
            })
            .collect();
        csv.push_str(&cells.join(&sep_s));
        csv.push_str("\r\n");
    }
}

fn append_host_service_lql_filters(
    lql: &mut String,
    exact_host: &str,
    host_regex: &str,
    exact_service: &str,
    service_filter: &str,
    svc_col: &str,
) {
    if !exact_host.is_empty() {
        lql.push_str(&format!("\nFilter: host_name = {exact_host}"));
    } else if !host_regex.is_empty() {
        lql.push_str(&format!("\nFilter: host_name ~~ {host_regex}"));
    }
    if !exact_service.is_empty() {
        lql.push_str(&format!("\nFilter: {svc_col} = {exact_service}"));
    } else if !service_filter.is_empty() {
        lql.push_str(&format!("\nFilter: {svc_col} ~~ {service_filter}"));
    }
}

fn resolve_target_hosts(
    live_socket: &Path,
    exact_host: &str,
    host_regex: &str,
) -> Result<Vec<String>, String> {
    if !exact_host.trim().is_empty() {
        return Ok(vec![exact_host.trim().to_string()]);
    }
    let mut lql = String::from("GET hosts\nColumns: name");
    if !host_regex.trim().is_empty() {
        lql.push_str(&format!("\nFilter: name ~~ {}", clean_lql_val(host_regex)));
    }
    let raw = query_livestatus_raw(live_socket, &lql, 12)?;
    let rows = parse_json_2d_table(&raw);
    Ok(rows
        .into_iter()
        .filter_map(|r| r.into_iter().next())
        .take(25)
        .collect())
}

fn service_state_label(code: &str) -> (&'static str, u32) {
    match code {
        "0" => ("OK", 2),
        "1" => ("WARN", 3),
        "2" => ("CRIT", 4),
        _ => ("UNKNOWN", 3),
    }
}

fn parse_query_string(qs: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in qs.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        map.insert(percent_decode(k), percent_decode(v));
    }
    map
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
            out.push(bytes[i]);
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn detect_local_tz_offset_sec() -> i64 {
    if let Ok(out) = Command::new("date").arg("+%z").output() {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if s.len() >= 5 && (s.starts_with('+') || s.starts_with('-')) {
                let sign = if s.starts_with('-') { -1i64 } else { 1i64 };
                if let (Ok(hh), Ok(mm)) = (s[1..3].parse::<i64>(), s[3..5].parse::<i64>()) {
                    return sign * (hh * 3600 + mm * 60);
                }
            }
        }
    }
    7 * 3600 // Default WIB (+07:00)
}

fn civil_parts(ts: i64, tz_offset_sec: i64) -> (i64, u64, u64, i64, i64, i64) {
    let local = ts + tz_offset_sec;
    let days = local.div_euclid(86_400);
    let secs_of_day = local.rem_euclid(86_400);
    let hour = secs_of_day / 3_600;
    let min = (secs_of_day % 3_600) / 60;
    let sec = secs_of_day % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m, d, hour, min, sec)
}

fn format_ts_hms(ts: i64, tz_off: i64) -> String {
    let (y, m, d, hh, mm, ss) = civil_parts(ts, tz_off);
    format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02}")
}

fn format_ts_hm(ts: i64, tz_off: i64) -> String {
    let (y, m, d, hh, mm, _) = civil_parts(ts, tz_off);
    format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}")
}

fn human_duration_label(sec: i64) -> String {
    if sec < 3600 {
        format!("Total {} menit", (sec / 60).max(1))
    } else if sec < 86_400 {
        format!("Total {} jam", sec / 3600)
    } else {
        format!("Total {} hari", sec / 86_400)
    }
}

fn sanitize_fn_slug(s: &str) -> String {
    let out: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(36)
        .collect();
    out.trim_matches('_').to_string()
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn csv_esc(s: &str, sep: char) -> String {
    let clean = s.replace(['\r', '\n'], " ");
    if clean.contains(sep) || clean.contains('"') {
        format!("\"{}\"", clean.replace('"', "\"\""))
    } else {
        clean
    }
}

fn write_json_response(status: u16, json_body: &str) {
    let mut stdout = io::stdout().lock();
    if status >= 400 {
        let _ = write!(stdout, "Status: {status} Error\r\n");
    }
    let bytes = json_body.as_bytes();
    let _ = write!(
        stdout,
        "Content-Type: application/json; charset=utf-8\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Cache-Control: no-store, max-age=0\r\n\
         Content-Length: {}\r\n\r\n",
        bytes.len()
    );
    let _ = stdout.write_all(bytes);
    let _ = stdout.flush();
}

fn write_bytes_response(content_type: &str, attachment_name: Option<&str>, body: &[u8]) {
    let mut stdout = io::stdout().lock();
    let _ = write!(stdout, "Content-Type: {content_type}\r\n");
    if let Some(fname) = attachment_name {
        let _ = write!(
            stdout,
            "Content-Disposition: attachment; filename=\"{fname}\"\r\n"
        );
    }
    let _ = write!(
        stdout,
        "Cache-Control: no-store, max-age=0\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    let _ = stdout.write_all(body);
    let _ = stdout.flush();
}
