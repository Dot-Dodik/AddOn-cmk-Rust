use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone)]
pub struct RrdSeries {
    pub host: String,
    pub service: String,
    pub metric_display: String,
    pub label: String,
    pub kind: String, // "loss" | "latency" | "general"
    pub unit: String,
    pub min: f64,
    pub avg: f64,
    pub max: f64,
    pub last: f64,
    pub sample_count: usize,
    pub points: BTreeMap<i64, f64>,
}

#[derive(Debug, Clone)]
pub struct LossEvent {
    pub timestamp: i64,
    pub host: String,
    pub series_name: String,
    pub avg_loss: f64,
    pub peak_loss: f64,
    pub severity: String,
}

#[derive(Debug, Clone, Default)]
pub struct RrdMatrixResult {
    pub timestamps: Vec<i64>,
    pub series: Vec<RrdSeries>,
    pub loss_events: Vec<LossEvent>,
    /// Jumlah target RRD yang dilihat sebelum batas max_series (EXP-03).
    pub series_targets_seen: usize,
    /// True bila ada target yang tidak diproses karena mencapai max_series.
    pub series_truncated: bool,
}

pub fn sanitize_host_dir_name(name: &str) -> Option<String> {
    let clean = name.trim();
    if clean.is_empty() || clean.contains("..") || clean.contains('/') || clean.contains('\\') {
        return None;
    }
    Some(clean.to_string())
}

pub fn classify_metric(metric_name: &str, label: &str, unit: &str) -> &'static str {
    let combined = format!("{metric_name} {label}").to_ascii_lowercase();
    let tokens: Vec<&str> = combined
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect();
    if tokens.contains(&"pl")
        || tokens.contains(&"loss")
        || combined.contains("packet_loss")
        || combined.contains("pkt_loss")
        || (unit == "%" && combined.contains("ping"))
    {
        "loss"
    } else if tokens.contains(&"rta")
        || tokens.contains(&"rtt")
        || tokens.contains(&"rtmin")
        || tokens.contains(&"rtmax")
        || tokens.contains(&"latency")
        || tokens.contains(&"jitter")
    {
        "latency"
    } else {
        "general"
    }
}

/// Choose bucket step so 7-day queries keep native 5-min (~300s, ~1000-2000 rows) precision,
/// while multi-month/year queries stay bounded around ~1,200 rows.
pub fn choose_bucket_step(span_sec: i64) -> i64 {
    if span_sec <= 6 * 3_600 {
        60
    } else if span_sec <= 14 * 86_400 {
        300
    } else if span_sec <= 45 * 86_400 {
        1_800
    } else if span_sec <= 190 * 86_400 {
        7_200
    } else {
        43_200
    }
}

/// Wrapper publik agar main.rs bisa menampilkan bucket step di sheet Cara Baca (EXP-03).
pub fn bucket_step_for_span(span_sec: i64) -> i64 {
    choose_bucket_step(span_sec)
}

/// Label manusiawi untuk bucket step, mis. 300 -> "5 menit (300 detik)".
pub fn bucket_step_label(step_sec: i64) -> String {
    match step_sec {
        60 => "1 menit (60 detik)".to_string(),
        300 => "5 menit (300 detik)".to_string(),
        1_800 => "30 menit (1800 detik)".to_string(),
        7_200 => "2 jam (7200 detik)".to_string(),
        43_200 => "12 jam (43200 detik)".to_string(),
        s if s < 60 => format!("{s} detik"),
        s if s < 3_600 => format!("{} menit ({} detik)", s / 60, s),
        s if s < 86_400 => format!("{} jam ({} detik)", s / 3_600, s),
        s => format!("{} hari ({} detik)", s / 86_400, s),
    }
}

fn to_alnum_slug(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_us = false;
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_us = false;
        } else if !prev_us && !out.is_empty() {
            out.push('_');
            prev_us = true;
        }
    }
    out.trim_matches('_').to_string()
}

/// Read PNP4Nagios / Checkmk `.xml` metadata inside `<perfdata>/<host>/` to map `.rrd` files to service & metric labels.
fn collect_host_rrd_targets(
    perfdata_dir: &Path,
    host: &str,
    exact_service: &str,
    service_filter: &str,
) -> Vec<(PathBuf, String, String, String, String)> {
    let Some(safe_host) = sanitize_host_dir_name(host) else {
        return Vec::new();
    };
    let host_dir = perfdata_dir.join(safe_host);
    let Ok(entries) = fs::read_dir(&host_dir) else {
        return Vec::new();
    };

    let exact_svc_slug = to_alnum_slug(exact_service);
    let svc_flt = service_filter.trim().to_ascii_lowercase();
    let svc_slug = to_alnum_slug(service_filter);

    let mut xml_meta: HashMap<String, (String, String, String)> = HashMap::new();
    let mut rrd_files: Vec<PathBuf> = Vec::new();

    for entry in entries.flatten() {
        let path = entry.path();
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        if ext.eq_ignore_ascii_case("rrd") {
            rrd_files.push(path);
        } else if ext.eq_ignore_ascii_case("xml") {
            if let Ok(xml_txt) = fs::read_to_string(&path) {
                let svc_desc = extract_xml_tag(&xml_txt, "NAGIOS_DISP_SERVICEDESC")
                    .or_else(|| extract_xml_tag(&xml_txt, "NAGIOS_SERVICEDESC"))
                    .unwrap_or_else(|| {
                        path.file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("Service")
                            .replace('_', " ")
                    });
                for block in xml_txt.split("<DATASOURCE>").skip(1) {
                    let end = block.find("</DATASOURCE>").unwrap_or(block.len());
                    let ds = &block[..end];
                    if let Some(rrd_file) = extract_xml_tag(ds, "RRDFILE") {
                        let base = Path::new(&rrd_file)
                            .file_name_str_fallback(&rrd_file)
                            .to_string();
                        let label = extract_xml_tag(ds, "LABEL")
                            .or_else(|| extract_xml_tag(ds, "NAME"))
                            .unwrap_or_else(|| base.clone());
                        let unit = extract_xml_tag(ds, "UNIT").unwrap_or_default();
                        xml_meta.insert(base, (svc_desc.clone(), label, unit));
                    }
                }
            }
        }
    }

    rrd_files.sort();
    let mut out = Vec::new();
    for rrd_path in rrd_files {
        let fname = rrd_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();
        let stem_raw = rrd_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        let stem = stem_raw.replace('_', " ");

        let (svc_desc, label, unit) = xml_meta
            .get(&fname)
            .cloned()
            .unwrap_or_else(|| (stem.clone(), stem.clone(), String::new()));

        if !exact_service.trim().is_empty() {
            let svc_desc_slug = to_alnum_slug(&svc_desc);
            let stem_slug = to_alnum_slug(stem_raw);
            let matches_exact = svc_desc.eq_ignore_ascii_case(exact_service.trim())
                || (!exact_svc_slug.is_empty()
                    && (svc_desc_slug == exact_svc_slug || stem_slug.starts_with(&exact_svc_slug)));
            if !matches_exact {
                continue;
            }
        } else if !svc_flt.is_empty() {
            let cand_slug = to_alnum_slug(&format!("{stem_raw} {svc_desc} {label}"));
            let raw_match = svc_desc.to_ascii_lowercase().contains(&svc_flt)
                || label.to_ascii_lowercase().contains(&svc_flt)
                || stem_raw.to_ascii_lowercase().contains(&svc_flt);
            let slug_match = !svc_slug.is_empty() && cand_slug.contains(&svc_slug);
            if !raw_match && !slug_match {
                continue;
            }
        }

        let display_name = if label.eq_ignore_ascii_case(&svc_desc) || stem.contains(&label) {
            stem
        } else {
            format!("{stem} [{label}]")
        };

        out.push((rrd_path, svc_desc, display_name, label, unit));
    }
    out
}

trait PathFileNameHelper {
    fn file_name_str_fallback<'a>(&'a self, raw: &'a str) -> &'a str;
}

impl PathFileNameHelper for Path {
    fn file_name_str_fallback<'a>(&'a self, raw: &'a str) -> &'a str {
        self.file_name().and_then(|s| s.to_str()).unwrap_or(raw)
    }
}

fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(xml[start..end].trim().to_string())
}

fn run_rrdtool_fetch(
    rrdtool_bin: &str,
    rrd_path: &Path,
    cf: &str,
    bucket_step: i64,
    start_ts: i64,
    end_ts: i64,
) -> (BTreeMap<i64, f64>, usize) {
    let output = Command::new(rrdtool_bin)
        .arg("fetch")
        .arg(rrd_path)
        .arg(cf)
        .arg("--start")
        .arg(start_ts.to_string())
        .arg("--end")
        .arg(end_ts.to_string())
        .output();

    let Ok(out) = output else {
        return (BTreeMap::new(), 0);
    };
    if !out.status.success() {
        return (BTreeMap::new(), 0);
    }

    let text = String::from_utf8_lossy(&out.stdout);
    let raw_map = parse_rrdtool_fetch_stdout(&text);
    let step = bucket_step.max(60);

    let mut raw_count = 0usize;
    let mut bucket_acc: BTreeMap<i64, (f64, usize)> = BTreeMap::new();
    for (ts, vals) in raw_map {
        if ts < start_ts || ts > end_ts {
            continue;
        }
        let Some(&v0) = vals.first() else { continue };
        raw_count += 1;
        let b_ts = (ts / step) * step;
        let entry = bucket_acc.entry(b_ts).or_insert((0.0, 0));
        if cf == "MAX" {
            entry.0 = if entry.1 == 0 { v0 } else { entry.0.max(v0) };
            entry.1 += 1;
        } else {
            entry.0 += v0;
            entry.1 += 1;
        }
    }

    let mut final_map = BTreeMap::new();
    for (b_ts, (sum_or_max, cnt)) in bucket_acc {
        if cnt > 0 {
            let val = if cf == "MAX" {
                sum_or_max
            } else {
                sum_or_max / cnt as f64
            };
            final_map.insert(b_ts, val);
        }
    }
    (final_map, raw_count)
}

pub fn parse_rrdtool_fetch_stdout(stdout: &str) -> BTreeMap<i64, Vec<f64>> {
    let mut map = BTreeMap::new();
    for line in stdout.lines() {
        let Some((lhs, rhs)) = line.split_once(':') else {
            continue;
        };
        let Ok(ts) = lhs.trim().parse::<i64>() else {
            continue;
        };
        let mut vals = Vec::new();
        let mut any_valid = false;
        for tok in rhs.split_whitespace() {
            let lower = tok.to_ascii_lowercase();
            if lower.contains("nan") || lower == "-inf" || lower == "inf" {
                continue;
            }
            if let Ok(v) = tok.parse::<f64>() {
                if v.is_finite() {
                    vals.push(v);
                    any_valid = true;
                }
            }
        }
        if any_valid {
            map.insert(ts, vals);
        }
    }
    map
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

#[allow(clippy::too_many_arguments)]
pub fn build_rrd_matrix(
    rrdtool_bin: &str,
    perfdata_dir: &Path,
    hosts: &[String],
    exact_service: &str,
    service_filter: &str,
    start_ts: i64,
    end_ts: i64,
    max_series: usize,
) -> RrdMatrixResult {
    let span = (end_ts - start_ts).max(300);
    let step = choose_bucket_step(span);
    let mut all_ts = BTreeSet::new();
    let mut series_list = Vec::new();
    let mut loss_events = Vec::new();
    let mut series_targets_seen = 0usize;
    let mut series_truncated = false;

    'outer: for host in hosts {
        let targets = collect_host_rrd_targets(perfdata_dir, host, exact_service, service_filter);
        for (rrd_path, svc_desc, display_name, label, mut unit) in targets {
            series_targets_seen += 1;
            if series_list.len() >= max_series {
                series_truncated = true;
                break 'outer;
            }
            let (avg_rows, sample_count) =
                run_rrdtool_fetch(rrdtool_bin, &rrd_path, "AVERAGE", step, start_ts, end_ts);
            if avg_rows.is_empty() {
                continue;
            }
            let (max_rows, _) =
                run_rrdtool_fetch(rrdtool_bin, &rrd_path, "MAX", step, start_ts, end_ts);

            let kind = classify_metric(&display_name, &label, &unit).to_string();
            let raw_max_abs = avg_rows.values().fold(0.0f64, |acc, &x| acc.max(x.abs()));

            let scale = if kind == "latency"
                && (unit.eq_ignore_ascii_case("s")
                    || unit.eq_ignore_ascii_case("sec")
                    || (unit.trim().is_empty() && raw_max_abs > 0.0 && raw_max_abs < 2.0))
            {
                unit = "ms".to_string();
                1000.0
            } else if unit.trim().is_empty()
                && (kind == "loss"
                    || (raw_max_abs <= 105.0
                        && (display_name.to_ascii_lowercase().contains("percent")
                            || display_name.to_ascii_lowercase().contains("util"))))
            {
                unit = "%".to_string();
                1.0
            } else {
                1.0
            };

            let mut pts = BTreeMap::new();
            let mut min_v = f64::INFINITY;
            let mut max_peak_v = f64::NEG_INFINITY;
            let mut sum_v = 0.0;
            let mut last_v = 0.0;

            for (&ts, &raw_v) in &avg_rows {
                let v = round3(raw_v * scale);
                let peak = max_rows.get(&ts).map(|&pv| round3(pv * scale)).unwrap_or(v);

                pts.insert(ts, v);
                all_ts.insert(ts);
                min_v = min_v.min(v);
                max_peak_v = max_peak_v.max(peak.max(v));
                sum_v += v;
                last_v = v;

                if kind == "loss" && (v > 0.0 || peak > 0.0) {
                    let sev = if peak >= 10.0 || v >= 10.0 {
                        "LOSS TINGGI"
                    } else {
                        "PACKET LOSS"
                    };
                    loss_events.push(LossEvent {
                        timestamp: ts,
                        host: host.clone(),
                        series_name: display_name.clone(),
                        avg_loss: v,
                        peak_loss: peak,
                        severity: sev.to_string(),
                    });
                }
            }

            if pts.is_empty() {
                continue;
            }
            let avg_v = round3(sum_v / pts.len() as f64);

            series_list.push(RrdSeries {
                host: host.clone(),
                service: svc_desc,
                metric_display: display_name,
                label,
                kind,
                unit,
                min: min_v,
                avg: avg_v,
                max: max_peak_v,
                last: last_v,
                sample_count,
                points: pts,
            });
        }
    }

    loss_events.sort_by(|a, b| {
        a.timestamp
            .cmp(&b.timestamp)
            .then_with(|| a.host.cmp(&b.host))
    });
    RrdMatrixResult {
        timestamps: all_ts.into_iter().collect(),
        series: series_list,
        loss_events,
        series_targets_seen,
        series_truncated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rrdtool_fetch_scientific_and_nan_lines() {
        let sample = "                  ds0\n\n1700000000: -nan\n1700000300: 1.5000000000e+01\n1700000600: 2.5000000000e-03\n";
        let parsed = parse_rrdtool_fetch_stdout(sample);
        assert_eq!(parsed.len(), 2);
        assert!((parsed[&1700000300][0] - 15.0).abs() < 1e-6);
        assert!((parsed[&1700000600][0] - 0.0025).abs() < 1e-6);
    }

    #[test]
    fn blocks_path_traversal_host_names() {
        assert!(sanitize_host_dir_name("../etc").is_none());
        assert!(sanitize_host_dir_name("BCPKDR-CSR-01").is_some());
    }
}
