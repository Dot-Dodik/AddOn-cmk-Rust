use crate::store::SettingsStore;
use crate::types::{
    AlertItem, NocSettings, NotificationLogEntry, SmtpConfig, TelegramConfig, WhatsAppConfig,
};
use chrono::{FixedOffset, Utc};
use lettre::message::{header::ContentType, Mailbox, Message};
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Tokio1Executor};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct IncidentPayload {
    pub host_name: String,
    pub host_address: String,
    pub folder: String,
    pub service_description: Option<String>,
    pub severity: String,
    pub output: String,
    pub duration_seconds: u64,
    pub is_test: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendAttemptResult {
    pub channel: String,
    pub role: String,
    pub recipient: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn format_duration(sec: u64) -> String {
    if sec < 60 {
        format!("{sec} dtk")
    } else if sec < 3600 {
        format!("{} mnt", sec / 60)
    } else {
        let h = sec / 3600;
        let m = (sec % 3600) / 60;
        if m > 0 {
            format!("{h} jam {m} mnt")
        } else {
            format!("{h} jam")
        }
    }
}

fn build_plain_body(inc: &IncidentPayload, role: &str, contact_name: &str) -> String {
    let header = if inc.is_test {
        "=== UJI COBA NOTIFIKASI CHECKMK NOC (RUST) ==="
    } else {
        "=== CHECKMK NOC ALERT NOTIFICATION ==="
    };
    let mut lines = vec![
        header.to_string(),
        format!(
            "Tujuan   : {}",
            if contact_name.is_empty() {
                role.to_string()
            } else {
                format!("{contact_name} ({role})")
            }
        ),
        format!("Severity : {}", inc.severity),
        format!("Host     : {} ({})", inc.host_name, inc.host_address),
        format!("Folder   : {}", inc.folder),
    ];
    if let Some(svc) = &inc.service_description {
        lines.push(format!("Service  : {svc}"));
    }
    lines.push(format!(
        "Durasi   : {}",
        format_duration(inc.duration_seconds)
    ));
    lines.push(format!("Detail   : {}", inc.output));
    lines.push(format!(
        "Waktu    : {}",
        Utc::now().format("%Y-%m-%d %H:%M:%S UTC")
    ));
    lines.join("\n")
}

fn build_telegram_html(inc: &IncidentPayload, role: &str, contact_name: &str) -> String {
    let badge = match inc.severity.as_str() {
        "CRITICAL" => "CRITICAL",
        "WARNING" => "WARNING",
        _ => "HOST DOWN",
    };
    let prefix = if inc.is_test {
        "[TEST ALERT] "
    } else {
        "[NOC ALERT] "
    };
    let mut lines = vec![
        format!("<b>{}{}</b>", escape_html(prefix), escape_html(badge)),
        format!(
            "<b>Tujuan:</b> {}",
            if contact_name.is_empty() {
                escape_html(role)
            } else {
                format!("{} ({})", escape_html(contact_name), escape_html(role))
            }
        ),
        format!(
            "<b>Host:</b> <code>{}</code> ({})",
            escape_html(&inc.host_name),
            escape_html(&inc.host_address)
        ),
    ];
    if let Some(svc) = &inc.service_description {
        lines.push(format!("<b>Service:</b> <code>{}</code>", escape_html(svc)));
    }
    lines.push(format!(
        "<b>Durasi:</b> {}",
        escape_html(&format_duration(inc.duration_seconds))
    ));
    lines.push(format!("<b>Output:</b> {}", escape_html(&inc.output)));
    lines.join("\n")
}

pub async fn send_smtp_email(
    cfg: &SmtpConfig,
    to_addr: &str,
    subject: &str,
    body: &str,
) -> Result<(), String> {
    if cfg.host.trim().is_empty() || to_addr.trim().is_empty() {
        return Err("Host SMTP atau alamat tujuan kosong.".to_string());
    }
    let effective_from = {
        let fh = cfg.from_header.trim();
        let user = cfg.username.trim();
        if (fh.is_empty() || fh.contains("company.local")) && user.contains('@') {
            format!("Checkmk NOC <{user}>")
        } else if !fh.is_empty() {
            fh.to_string()
        } else {
            "Checkmk NOC <noc@localhost>".to_string()
        }
    };
    let from_mb: Mailbox = effective_from
        .parse()
        .or_else(|_| cfg.username.trim().parse())
        .or_else(|_| "Checkmk NOC <noc@localhost>".parse())
        .map_err(|e| format!("Format From Header tidak valid: {e}"))?;
    let to_mb: Mailbox = to_addr
        .trim()
        .parse()
        .map_err(|e| format!("Alamat email tujuan tidak valid ({to_addr}): {e}"))?;

    let email = Message::builder()
        .from(from_mb)
        .to(to_mb)
        .subject(subject)
        .header(ContentType::TEXT_PLAIN)
        .body(body.to_string())
        .map_err(|e| format!("Gagal menyusun pesan email: {e}"))?;

    let mut builder = if cfg.port == 465 {
        AsyncSmtpTransport::<Tokio1Executor>::relay(&cfg.host)
            .map_err(|e| format!("Relay TLS SMTP gagal: {e}"))?
    } else if cfg.starttls {
        AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&cfg.host)
            .map_err(|e| format!("STARTTLS SMTP gagal: {e}"))?
    } else {
        AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&cfg.host)
    };

    builder = builder
        .port(cfg.port)
        .timeout(Some(Duration::from_secs(12)));
    if !cfg.username.is_empty() {
        builder = builder.credentials(Credentials::new(cfg.username.clone(), cfg.password.clone()));
    }

    let mailer = builder.build();
    mailer
        .send(email)
        .await
        .map(|_| ())
        .map_err(|e| format!("Pengiriman SMTP gagal: {e}"))
}

pub async fn send_telegram_message(
    cfg: &TelegramConfig,
    chat_id: &str,
    html_text: &str,
) -> Result<(), String> {
    if cfg.bot_token.trim().is_empty() || chat_id.trim().is_empty() {
        return Err("Bot Token atau Chat ID Telegram kosong.".to_string());
    }
    let client = Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;
    let url = format!(
        "https://api.telegram.org/bot{}/sendMessage",
        cfg.bot_token.trim()
    );
    let mut payload = json!({
        "chat_id": chat_id.trim(),
        "text": html_text,
        "parse_mode": "HTML",
        "disable_web_page_preview": true
    });
    if let Ok(tid) = cfg.default_thread_id.trim().parse::<i64>() {
        if tid > 0 {
            payload["message_thread_id"] = json!(tid);
        }
    }

    let resp = client
        .post(&url)
        .json(&payload)
        .send()
        .await
        .map_err(|e| format!("Koneksi Telegram API gagal: {e}"))?;
    if !resp.status().is_success() {
        let code = resp.status();
        let txt = resp.text().await.unwrap_or_default();
        return Err(format!("Telegram API menolak pesan (HTTP {code}): {txt}"));
    }
    Ok(())
}

pub async fn send_whatsapp_webhook(
    cfg: &WhatsAppConfig,
    target: &str,
    plain_text: &str,
) -> Result<(), String> {
    if cfg.webhook_url.trim().is_empty() || target.trim().is_empty() {
        return Err("Webhook URL atau nomor tujuan WhatsApp kosong.".to_string());
    }
    let client = Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;
    let mut req = client.post(cfg.webhook_url.trim()).json(&json!({
        "target": target.trim(),
        "to": target.trim(),
        "message": plain_text,
        "text": plain_text,
    }));
    if !cfg.bearer_token.trim().is_empty() {
        req = req.bearer_auth(cfg.bearer_token.trim());
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("Koneksi Webhook WhatsApp gagal: {e}"))?;
    if !resp.status().is_success() {
        let code = resp.status();
        let txt = resp.text().await.unwrap_or_default();
        return Err(format!("Webhook WhatsApp gagal (HTTP {code}): {txt}"));
    }
    Ok(())
}

pub async fn dispatch_incident(
    store: &SettingsStore,
    settings: &NocSettings,
    inc: &IncidentPayload,
    send_main: bool,
    send_supervisor: bool,
) -> Vec<SendAttemptResult> {
    let mut results = Vec::new();
    let profile = settings.contacts.get(&inc.host_name);

    let mut roles: Vec<(&str, String, String, String, String)> = Vec::new();
    if send_main {
        if let Some(p) = profile {
            if !p.pic.email.is_empty()
                || !p.pic.telegram_chat_id.is_empty()
                || !p.pic.whatsapp_number.is_empty()
            {
                roles.push((
                    "PIC",
                    p.pic.name.clone(),
                    p.pic.email.clone(),
                    p.pic.telegram_chat_id.clone(),
                    p.pic.whatsapp_number.clone(),
                ));
            }
            if !p.it_ops.email.is_empty()
                || !p.it_ops.telegram_chat_id.is_empty()
                || !p.it_ops.whatsapp_number.is_empty()
            {
                roles.push((
                    "IT_OPS",
                    p.it_ops.name.clone(),
                    p.it_ops.email.clone(),
                    p.it_ops.telegram_chat_id.clone(),
                    p.it_ops.whatsapp_number.clone(),
                ));
            }
        }
        if roles.is_empty() {
            roles.push((
                "IT_OPS",
                "Default IT Ops".to_string(),
                settings.smtp.default_to.clone(),
                settings.telegram.default_chat_id.clone(),
                settings.whatsapp.default_target.clone(),
            ));
        }
    }

    if send_supervisor {
        let mut added_sup = false;
        if let Some(p) = profile {
            if !p.supervisor.email.is_empty()
                || !p.supervisor.telegram_chat_id.is_empty()
                || !p.supervisor.whatsapp_number.is_empty()
            {
                roles.push((
                    "ATASAN",
                    p.supervisor.name.clone(),
                    p.supervisor.email.clone(),
                    p.supervisor.telegram_chat_id.clone(),
                    p.supervisor.whatsapp_number.clone(),
                ));
                added_sup = true;
            }
        }
        if !added_sup
            && (!settings.smtp.default_supervisor_to.is_empty()
                || !settings.telegram.default_supervisor_chat_id.is_empty()
                || !settings.whatsapp.default_supervisor_target.is_empty())
        {
            roles.push((
                "ATASAN",
                "Atasan / Supervisor".to_string(),
                settings.smtp.default_supervisor_to.clone(),
                settings.telegram.default_supervisor_chat_id.clone(),
                settings.whatsapp.default_supervisor_target.clone(),
            ));
        }
    }

    for (role, name, email, tg_chat, wa_num) in roles {
        let subject = format!(
            "[NOC ALERT] {} — {}{}",
            inc.severity,
            inc.host_name,
            inc.service_description
                .as_ref()
                .map(|s| format!(" / {s}"))
                .unwrap_or_default()
        );
        let plain = build_plain_body(inc, role, &name);
        let html = build_telegram_html(inc, role, &name);

        if settings.smtp.enabled && !email.is_empty() {
            let outcome = send_smtp_email(&settings.smtp, &email, &subject, &plain).await;
            record_attempt(
                store,
                &mut results,
                "EMAIL",
                role,
                &inc.host_name,
                &email,
                outcome,
            )
            .await;
        }
        if settings.telegram.enabled && !tg_chat.is_empty() {
            let outcome = send_telegram_message(&settings.telegram, &tg_chat, &html).await;
            record_attempt(
                store,
                &mut results,
                "TELEGRAM",
                role,
                &inc.host_name,
                &tg_chat,
                outcome,
            )
            .await;
        }
        if settings.whatsapp.enabled && !wa_num.is_empty() {
            let outcome = send_whatsapp_webhook(&settings.whatsapp, &wa_num, &plain).await;
            record_attempt(
                store,
                &mut results,
                "WHATSAPP",
                role,
                &inc.host_name,
                &wa_num,
                outcome,
            )
            .await;
        }
    }

    results
}

pub fn tz_label(offset_hours: i32) -> &'static str {
    match offset_hours {
        7 => "WIB",
        8 => "WITA",
        9 => "WIT",
        0 => "UTC",
        _ => "LOCAL",
    }
}

/// Group active alerts by unique recipient for a specific role ("NOC" | "PIC" | "ATASAN")
/// and send 1 clean scheduled digest message per recipient.
pub async fn dispatch_scheduled_digest(
    store: &SettingsStore,
    settings: &NocSettings,
    target_role: &str,
    slot_hm: &str,
    alerts: &[AlertItem],
) -> Vec<SendAttemptResult> {
    let mut results = Vec::new();
    if alerts.is_empty() {
        return results;
    }

    let mut email_buckets: BTreeMap<String, (String, Vec<&AlertItem>)> = BTreeMap::new();
    let mut wa_buckets: BTreeMap<String, (String, Vec<&AlertItem>)> = BTreeMap::new();
    let mut tg_buckets: BTreeMap<String, (String, Vec<&AlertItem>)> = BTreeMap::new();

    for alert in alerts {
        let profile = settings.contacts.get(&alert.host_name);
        let (name, email, tg_chat, wa_num) = match target_role {
            "PIC" => {
                let Some(p) = profile else { continue };
                (
                    p.pic.name.clone(),
                    p.pic.email.trim().to_string(),
                    p.pic.telegram_chat_id.trim().to_string(),
                    p.pic.whatsapp_number.trim().to_string(),
                )
            }
            "ATASAN" => {
                if let Some(p) = profile {
                    let has_sup = !p.supervisor.email.trim().is_empty()
                        || !p.supervisor.telegram_chat_id.trim().is_empty()
                        || !p.supervisor.whatsapp_number.trim().is_empty();
                    if has_sup {
                        (
                            p.supervisor.name.clone(),
                            p.supervisor.email.trim().to_string(),
                            p.supervisor.telegram_chat_id.trim().to_string(),
                            p.supervisor.whatsapp_number.trim().to_string(),
                        )
                    } else {
                        (
                            "Atasan / Supervisor".to_string(),
                            settings.smtp.default_supervisor_to.trim().to_string(),
                            settings
                                .telegram
                                .default_supervisor_chat_id
                                .trim()
                                .to_string(),
                            settings
                                .whatsapp
                                .default_supervisor_target
                                .trim()
                                .to_string(),
                        )
                    }
                } else {
                    (
                        "Atasan / Supervisor".to_string(),
                        settings.smtp.default_supervisor_to.trim().to_string(),
                        settings
                            .telegram
                            .default_supervisor_chat_id
                            .trim()
                            .to_string(),
                        settings
                            .whatsapp
                            .default_supervisor_target
                            .trim()
                            .to_string(),
                    )
                }
            }
            _ => {
                // "NOC" / IT Ops
                if let Some(p) = profile {
                    let has_ops = !p.it_ops.email.trim().is_empty()
                        || !p.it_ops.telegram_chat_id.trim().is_empty()
                        || !p.it_ops.whatsapp_number.trim().is_empty();
                    if has_ops {
                        (
                            p.it_ops.name.clone(),
                            p.it_ops.email.trim().to_string(),
                            p.it_ops.telegram_chat_id.trim().to_string(),
                            p.it_ops.whatsapp_number.trim().to_string(),
                        )
                    } else {
                        (
                            "Tim NOC / IT Ops".to_string(),
                            settings.smtp.default_to.trim().to_string(),
                            settings.telegram.default_chat_id.trim().to_string(),
                            settings.whatsapp.default_target.trim().to_string(),
                        )
                    }
                } else {
                    (
                        "Tim NOC / IT Ops".to_string(),
                        settings.smtp.default_to.trim().to_string(),
                        settings.telegram.default_chat_id.trim().to_string(),
                        settings.whatsapp.default_target.trim().to_string(),
                    )
                }
            }
        };

        if !email.is_empty() {
            email_buckets
                .entry(email)
                .or_insert_with(|| (name.clone(), Vec::new()))
                .1
                .push(alert);
        }
        if !wa_num.is_empty() {
            wa_buckets
                .entry(wa_num)
                .or_insert_with(|| (name.clone(), Vec::new()))
                .1
                .push(alert);
        }
        if !tg_chat.is_empty() {
            tg_buckets
                .entry(tg_chat)
                .or_insert_with(|| (name.clone(), Vec::new()))
                .1
                .push(alert);
        }
    }

    let offset_sec = settings.alert_rules.timezone_offset_hours * 3600;
    let tz = FixedOffset::east_opt(offset_sec)
        .unwrap_or_else(|| FixedOffset::east_opt(7 * 3600).unwrap());
    let local_now = Utc::now().with_timezone(&tz);
    let tz_name = tz_label(settings.alert_rules.timezone_offset_hours);
    let time_display = local_now.format("%d-%m-%Y, %H:%M").to_string();
    let signature = if settings.alert_rules.signature_title.trim().is_empty() {
        "Monitoring Center"
    } else {
        settings.alert_rules.signature_title.trim()
    };
    let role_title = match target_role {
        "PIC" => "User / PIC",
        "ATASAN" => "Atasan / Supervisor",
        _ => "NOC / IT Ops",
    };

    if settings.smtp.enabled {
        for (email, (name, items)) in email_buckets {
            let (subject, plain, _) = build_digest_content(
                role_title,
                &name,
                slot_hm,
                tz_name,
                &time_display,
                signature,
                &items,
            );
            let outcome = send_smtp_email(&settings.smtp, &email, &subject, &plain).await;
            let host_tag = format!("JADWAL {slot_hm} ({} item)", items.len());
            record_attempt(
                store,
                &mut results,
                "EMAIL",
                target_role,
                &host_tag,
                &email,
                outcome,
            )
            .await;
        }
    }

    if settings.whatsapp.enabled {
        for (wa_num, (name, items)) in wa_buckets {
            let (_, plain, _) = build_digest_content(
                role_title,
                &name,
                slot_hm,
                tz_name,
                &time_display,
                signature,
                &items,
            );
            let outcome = send_whatsapp_webhook(&settings.whatsapp, &wa_num, &plain).await;
            let host_tag = format!("JADWAL {slot_hm} ({} item)", items.len());
            record_attempt(
                store,
                &mut results,
                "WHATSAPP",
                target_role,
                &host_tag,
                &wa_num,
                outcome,
            )
            .await;
        }
    }

    if settings.telegram.enabled {
        for (tg_chat, (name, items)) in tg_buckets {
            let (_, _, html) = build_digest_content(
                role_title,
                &name,
                slot_hm,
                tz_name,
                &time_display,
                signature,
                &items,
            );
            let outcome = send_telegram_message(&settings.telegram, &tg_chat, &html).await;
            let host_tag = format!("JADWAL {slot_hm} ({} item)", items.len());
            record_attempt(
                store,
                &mut results,
                "TELEGRAM",
                target_role,
                &host_tag,
                &tg_chat,
                outcome,
            )
            .await;
        }
    }

    results
}

struct HumanAlert {
    headline: String,
    bullet: String,
    action: &'static str,
}

fn clean_cmk_markers(raw: &str) -> String {
    raw.replace("(!!)", "")
        .replace("(!)", "")
        .replace("  ", " ")
        .trim()
        .to_string()
}

fn to_id_decimal(raw: &str) -> String {
    raw.trim().replace('.', ",")
}

fn extract_after_ci(text: &str, needle: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let idx = lower.find(&needle.to_ascii_lowercase())?;
    let tail = text[idx + needle.len()..].trim_start();
    let end = tail.find(['|', ',', ';', '(', '\n']).unwrap_or(tail.len());
    let val = tail[..end].trim();
    if val.is_empty() {
        None
    } else {
        Some(clean_cmk_markers(val))
    }
}

fn extract_first_percent(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'%' && i > 0 {
            let mut start = i;
            while start > 0 {
                let c = bytes[start - 1] as char;
                if c.is_ascii_digit() || c == '.' || c == ',' {
                    start -= 1;
                } else {
                    break;
                }
            }
            if start < i {
                return Some(format!("{}%", to_id_decimal(&text[start..i])));
            }
        }
    }
    None
}

fn humanize_alert(a: &AlertItem) -> HumanAlert {
    let icon = match a.severity.as_str() {
        "DOWN" | "CRITICAL" => "🔴",
        _ => "🟠",
    };
    let is_crit = a.severity == "CRITICAL" || a.severity == "DOWN";
    let clean_out = clean_cmk_markers(&a.output);

    if a.kind == "HOST" || a.severity == "DOWN" {
        return HumanAlert {
            headline: format!("Perangkat jaringan {} terputus (DOWN)!", a.host_name),
            bullet: format!("{icon} {} ({}): tidak dapat dijangkau / mati", a.host_name, a.host_address),
            action: "Segera periksa pasokan listrik, kabel uplink, atau status perangkat jaringan tersebut dan koordinasikan dengan tim IT.",
        };
    }

    let svc = a.service_description.as_deref().unwrap_or("Service");
    let svc_l = svc.to_ascii_lowercase();

    // 1. Storage Usage / Filesystem (Disk C:, D:, /)
    if svc_l.starts_with("storage_usage") || svc_l.starts_with("filesystem") {
        let drive = extract_after_ci(&clean_out, "partition:")
            .or_else(|| {
                if svc_l.starts_with("storage_usage_") {
                    let suffix = svc[14..].trim();
                    if suffix.len() == 1 {
                        Some(format!("{}:", suffix.to_ascii_uppercase()))
                    } else {
                        Some(suffix.to_string())
                    }
                } else if svc_l.starts_with("filesystem ") {
                    Some(svc[11..].trim().trim_end_matches('/').to_string())
                } else {
                    None
                }
            })
            .unwrap_or_else(|| "Utama".to_string());
        let used = extract_after_ci(&clean_out, "used:")
            .and_then(|v| extract_first_percent(&v).or(Some(to_id_decimal(&v))))
            .or_else(|| extract_first_percent(&clean_out));
        let free = extract_after_ci(&clean_out, "free:").map(|v| to_id_decimal(&v));
        let total = extract_after_ci(&clean_out, "total:").map(|v| to_id_decimal(&v));

        let bullet = match (used, free, total) {
            (Some(u), Some(f), Some(t)) => {
                format!("{icon} Disk {drive} terpakai {u} (sisa {f} dari {t})")
            }
            (Some(u), Some(f), None) => format!("{icon} Disk {drive} terpakai {u} (sisa {f})"),
            (Some(u), None, _) => format!("{icon} Disk {drive} terpakai {u}"),
            _ => format!("{icon} Disk {drive}: {clean_out}"),
        };
        let headline = if is_crit {
            format!("Ruang penyimpanan {} sudah penuh / kritis!", a.host_name)
        } else {
            format!("Ruang penyimpanan {} hampir penuh!", a.host_name)
        };
        return HumanAlert {
            headline,
            bullet,
            action: "Mohon hari ini hapus file yang tidak diperlukan dan kosongkan Recycle Bin. Jika masih penuh, hubungi tim IT.",
        };
    }

    // 2. Battery Health
    if svc_l.contains("battery_health") || svc_l.contains("health_battery") {
        let health = extract_after_ci(&clean_out, "(health):")
            .or_else(|| extract_after_ci(&clean_out, "health:"))
            .or_else(|| extract_after_ci(&clean_out, "kesehatan:"))
            .and_then(|v| extract_first_percent(&v).or(Some(to_id_decimal(&v))));
        let bullet = match health {
            Some(h) => format!(
                "{icon} Kesehatan baterai tersisa {h} ({})",
                if is_crit {
                    "kritis / perlu diganti"
                } else {
                    "mulai menurun / lemah"
                }
            ),
            None => format!("{icon} Baterai: {clean_out}"),
        };
        let headline = if is_crit {
            format!("Baterai {} dalam kondisi kritis!", a.host_name)
        } else {
            format!("Kesehatan baterai {} mulai menurun!", a.host_name)
        };
        return HumanAlert {
            headline,
            bullet,
            action: "Mohon pantau daya tahan baterai perangkat dan hubungi tim IT untuk pemeriksaan atau penggantian baterai.",
        };
    }

    // 3. SSD / HDD / NVMe SMART Health
    if svc_l.contains("health_storage")
        || svc_l.contains("storage_health")
        || svc_l.starts_with("smart")
    {
        let health = extract_after_ci(&clean_out, "health:")
            .or_else(|| extract_after_ci(&clean_out, "kesehatan:"))
            .and_then(|v| extract_first_percent(&v).or(Some(to_id_decimal(&v))));
        let bullet = match health {
            Some(h) => format!("{icon} Kesehatan SSD/HDD ({svc}): tersisa {h}"),
            None => format!("{icon} Kesehatan SSD/HDD ({svc}): {clean_out}"),
        };
        let headline = if is_crit {
            format!("Kesehatan SSD/HDD {} kritis (berisiko rusak)!", a.host_name)
        } else {
            format!("Kesehatan SSD/HDD {} mulai menurun!", a.host_name)
        };
        return HumanAlert {
            headline,
            bullet,
            action: "Segera backup data penting hari ini dan hubungi tim IT untuk pemeriksaan atau penggantian SSD/HDD.",
        };
    }

    // 4. RAM / Memory Usage
    if !svc_l.contains("health_ram")
        && (svc_l == "info_ram_usage"
            || svc_l == "memory"
            || svc_l == "ram"
            || svc_l.starts_with("memory "))
    {
        let pct = extract_after_ci(&clean_out, "ram:")
            .or_else(|| extract_after_ci(&clean_out, "used:"))
            .and_then(|v| extract_first_percent(&v))
            .or_else(|| extract_first_percent(&clean_out));
        let bullet = match pct {
            Some(p) => format!("{icon} Memori (RAM) terpakai {p}"),
            None => format!("{icon} Memori (RAM): {clean_out}"),
        };
        return HumanAlert {
            headline: format!("Penggunaan memori (RAM) {} tinggi!", a.host_name),
            bullet,
            action: "Mohon tutup aplikasi atau tab browser yang tidak diperlukan lalu restart perangkat jika terasa lambat. Jika berlanjut, hubungi tim IT.",
        };
    }

    // 5. CPU Load / Utilization
    if svc_l == "info_cpu" || svc_l == "cpu_info" || svc_l.starts_with("cpu ") {
        let pct = extract_first_percent(&clean_out);
        let bullet = match pct {
            Some(p) => format!("{icon} Beban prosesor (CPU) mencapai {p}"),
            None => format!("{icon} Prosesor (CPU): {clean_out}"),
        };
        return HumanAlert {
            headline: format!("Beban prosesor (CPU) {} tinggi!", a.host_name),
            bullet,
            action: "Mohon tutup aplikasi berat yang tidak dipakai atau lakukan restart perangkat. Jika masih tinggi, hubungi tim IT.",
        };
    }

    // 6. Ping / Network Connectivity
    if svc_l == "ping" || svc_l.starts_with("ping_") || svc_l.starts_with("ping ") {
        return HumanAlert {
            headline: format!("Koneksi jaringan {} tidak stabil / lambat!", a.host_name),
            bullet: format!("{icon} Koneksi ({svc}): {clean_out}"),
            action: "Mohon periksa kabel LAN atau koneksi Wi-Fi perangkat Anda. Jika gangguan berlanjut, hubungi tim IT.",
        };
    }

    // 7. Network Interface (Wi-Fi / Ethernet)
    if svc_l.starts_with("interface ") {
        return HumanAlert {
            headline: format!("Adaptor jaringan {} perlu perhatian!", a.host_name),
            bullet: format!("{icon} Jaringan ({svc}): {clean_out}"),
            action: "Mohon periksa kabel LAN atau kestabilan sinyal Wi-Fi perangkat Anda dan hubungi tim IT jika koneksi terasa lambat.",
        };
    }

    // 8. System Time Sync
    if svc_l == "system time" {
        return HumanAlert {
            headline: format!("Jam sistem {} tidak sinkron!", a.host_name),
            bullet: format!("{icon} Jam Sistem: {clean_out}"),
            action: "Mohon sinkronisasi ulang jam perangkat (Date & Time -> Sync Now) atau hubungi tim IT agar aplikasi berjalan normal.",
        };
    }

    // 9. Event Log / System Log
    if svc_l.starts_with("log ") {
        return HumanAlert {
            headline: format!("Terdeteksi catatan error sistem pada {}!", a.host_name),
            bullet: format!("{icon} {svc}: {clean_out}"),
            action: "Mohon koordinasikan dengan tim IT untuk memeriksa Event Viewer / log error pada perangkat ini.",
        };
    }

    // 10. Generic Checkmk Service Fallback
    HumanAlert {
        headline: format!("Perangkat {} memerlukan perhatian!", a.host_name),
        bullet: format!("{icon} {svc}: {clean_out}"),
        action: "Mohon koordinasikan dengan tim IT untuk pemeriksaan lebih lanjut.",
    }
}

pub fn build_digest_content(
    role_title: &str,
    contact_name: &str,
    slot_hm: &str,
    tz_name: &str,
    timestamp_str: &str,
    signature: &str,
    items: &[&AlertItem],
) -> (String, String, String) {
    // Sort findings cleanly: DOWN / CRITICAL first, then WARNING, then by host name
    let mut sorted: Vec<&AlertItem> = items.to_vec();
    sorted.sort_by(|a, b| {
        let rank = |sev: &str| match sev {
            "DOWN" => 0,
            "CRITICAL" => 1,
            "WARNING" => 2,
            _ => 3,
        };
        rank(&a.severity)
            .cmp(&rank(&b.severity))
            .then_with(|| a.host_name.cmp(&b.host_name))
    });

    let down_cnt = sorted.iter().filter(|a| a.severity == "DOWN").count();
    let crit_cnt = sorted.iter().filter(|a| a.severity == "CRITICAL").count();
    let warn_cnt = sorted.iter().filter(|a| a.severity == "WARNING").count();

    let mut by_host: BTreeMap<&str, (&str, Vec<&AlertItem>)> = BTreeMap::new();
    for a in &sorted {
        by_host
            .entry(a.host_name.as_str())
            .or_insert_with(|| (a.host_address.as_str(), Vec::new()))
            .1
            .push(*a);
    }

    let greet = if contact_name.trim().is_empty() {
        format!("Halo {role_title},")
    } else {
        format!("Halo {},", contact_name.trim())
    };

    let mut plain: Vec<String> = vec![
        "=== LAPORAN TERJADWAL CHECKMK ===".to_string(),
        greet.clone(),
        String::new(),
    ];
    let mut html: Vec<String> = vec![
        "<b>=== LAPORAN TERJADWAL CHECKMK ===</b>".to_string(),
        escape_html(&greet),
        String::new(),
    ];

    let mut unique_actions: Vec<&'static str> = Vec::new();
    let mut push_action = |act: &'static str| {
        if !unique_actions.contains(&act) {
            unique_actions.push(act);
        }
    };

    let subject: String;

    if sorted.len() == 1 {
        let h = humanize_alert(sorted[0]);
        subject = format!("[Monitoring] {}", h.headline);
        plain.push(h.headline.clone());
        plain.push(String::new());
        plain.push(h.bullet.clone());
        plain.push(String::new());
        plain.push(format!("👉 {}", h.action));

        html.push(format!("<b>{}</b>", escape_html(&h.headline)));
        html.push(escape_html(&h.bullet));
        html.push(String::new());
        html.push(format!("👉 {}", escape_html(h.action)));
    } else if by_host.len() == 1 {
        let host_name = sorted[0].host_name.as_str();
        let mut badge_parts = Vec::new();
        if down_cnt > 0 {
            badge_parts.push(format!("{down_cnt} Down"));
        }
        if crit_cnt > 0 {
            badge_parts.push(format!("{crit_cnt} Critical"));
        }
        if warn_cnt > 0 {
            badge_parts.push(format!("{warn_cnt} Warning"));
        }
        let summary_tag = badge_parts.join(", ");
        let headline = format!(
            "Terdeteksi {} temuan pada {} ({})!",
            sorted.len(),
            host_name,
            summary_tag
        );
        subject = format!(
            "[Monitoring] {} Temuan pada {} ({})",
            sorted.len(),
            host_name,
            summary_tag
        );

        plain.push(headline.clone());
        plain.push(String::new());
        html.push(format!("<b>{}</b>", escape_html(&headline)));

        for a in sorted.iter().take(30) {
            let h = humanize_alert(a);
            plain.push(h.bullet.clone());
            html.push(escape_html(&h.bullet));
            push_action(h.action);
        }

        plain.push(String::new());
        if unique_actions.len() == 1 {
            plain.push(format!("👉 {}", unique_actions[0]));
            html.push(format!("\n👉 {}", escape_html(unique_actions[0])));
        } else {
            plain.push("👉 Saran tindakan hari ini:".to_string());
            html.push("\n<b>👉 Saran tindakan hari ini:</b>".to_string());
            for act in &unique_actions {
                plain.push(format!("- {act}"));
                html.push(format!("• {}", escape_html(act)));
            }
        }
    } else {
        // Multi-host unified report (NOC / IT Ops / Atasan)
        let mut badge_parts = Vec::new();
        if down_cnt > 0 {
            badge_parts.push(format!("{down_cnt} Jaringan Down"));
        }
        if crit_cnt > 0 {
            badge_parts.push(format!("{crit_cnt} Critical"));
        }
        if warn_cnt > 0 {
            badge_parts.push(format!("{warn_cnt} Warning"));
        }
        let summary_tag = badge_parts.join(", ");
        let headline = format!(
            "Ringkasan {} temuan pada {} perangkat ({})!",
            sorted.len(),
            by_host.len(),
            summary_tag
        );
        subject = format!(
            "[Monitoring {slot_hm} {tz_name}] Laporan {role_title} — {} Temuan di {} Perangkat ({})",
            sorted.len(),
            by_host.len(),
            summary_tag
        );

        plain.push(headline.clone());
        plain.push(String::new());
        html.push(format!("<b>{}</b>", escape_html(&headline)));

        let mut shown = 0usize;
        for (host_name, (ip, host_items)) in &by_host {
            if shown >= 45 {
                break;
            }
            plain.push(format!("📌 {host_name} ({ip})"));
            if shown < 18 {
                html.push(format!(
                    "\n<b>📌 {} ({})</b>",
                    escape_html(host_name),
                    escape_html(ip)
                ));
            }
            for a in host_items {
                if shown >= 45 {
                    break;
                }
                let h = humanize_alert(a);
                plain.push(format!("   {}", h.bullet));
                if shown < 18 {
                    html.push(escape_html(&h.bullet));
                }
                push_action(h.action);
                shown += 1;
            }
            plain.push(String::new());
        }
        if sorted.len() > shown {
            let rem = sorted.len() - shown;
            plain.push(format!(
                "... dan {rem} temuan lainnya dapat dilihat di Dashboard NOC."
            ));
            plain.push(String::new());
        }

        if unique_actions.len() == 1 {
            plain.push(format!("👉 {}", unique_actions[0]));
        } else if !unique_actions.is_empty() {
            plain.push("👉 Saran tindak lanjut:".to_string());
            for act in unique_actions.iter().take(5) {
                plain.push(format!("- {act}"));
            }
        }
    }

    plain.push(String::new());
    plain.push(signature.to_string());
    plain.push(format!("Dikirim otomatis: {timestamp_str} {tz_name}"));

    html.push(String::new());
    html.push(format!("<i>{}</i>", escape_html(signature)));
    html.push(format!(
        "<i>Dikirim otomatis: {} {}</i>",
        escape_html(timestamp_str),
        escape_html(tz_name)
    ));

    (subject, plain.join("\n"), html.join("\n"))
}

async fn record_attempt(
    store: &SettingsStore,
    out: &mut Vec<SendAttemptResult>,
    channel: &str,
    role: &str,
    host_name: &str,
    recipient: &str,
    outcome: Result<(), String>,
) {
    let (status, error) = match outcome {
        Ok(()) => ("OK".to_string(), None),
        Err(e) => ("ERROR".to_string(), Some(e)),
    };
    let entry = NotificationLogEntry {
        timestamp: Utc::now().to_rfc3339(),
        channel: channel.to_string(),
        role: role.to_string(),
        host_name: host_name.to_string(),
        recipient: recipient.to_string(),
        status: status.clone(),
        error: error.clone(),
    };
    store.append_log(entry).await;
    out.push(SendAttemptResult {
        channel: channel.to_string(),
        role: role.to_string(),
        recipient: recipient.to_string(),
        status,
        error,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_single_storage_warning_in_friendly_indonesian() {
        let a = AlertItem {
            id: "SVC::AGEN-TESTRUN::Storage_Usage_C".into(),
            kind: "SERVICE".into(),
            severity: "WARNING".into(),
            host_name: "AGEN-TESTRUN".into(),
            host_address: "10.10.1.212".into(),
            folder: "/cabang".into(),
            service_description: Some("Storage_Usage_C".into()),
            output: "Status : Warning | Partition: C: (Local Disk) | Used: 88% | Free: 27.32 GB | Total: 231.92 GB(!)".into(),
            duration_seconds: 153_900,
            acknowledged: false,
            in_downtime: false,
            device_category: "ENDPOINT".into(),
        };
        let (subj, body, _) = build_digest_content(
            "User / PIC",
            "DODIK",
            "10:46",
            "WIB",
            "04-12-2026, 10:46",
            "Monitoring Center",
            &[&a],
        );
        assert!(subj.contains("Ruang penyimpanan AGEN-TESTRUN hampir penuh!"));
        assert!(body.contains("=== LAPORAN TERJADWAL CHECKMK ==="));
        assert!(body.contains("Halo DODIK,"));
        assert!(body.contains("Ruang penyimpanan AGEN-TESTRUN hampir penuh!"));
        assert!(body.contains("🟠 Disk C: terpakai 88% (sisa 27,32 GB dari 231,92 GB)"));
        assert!(body.contains(
            "👉 Mohon hari ini hapus file yang tidak diperlukan dan kosongkan Recycle Bin."
        ));
        assert!(body.contains("Dikirim otomatis: 04-12-2026, 10:46 WIB"));
    }

    #[test]
    fn merges_multiple_warning_and_critical_findings_into_one_message() {
        let a1 = AlertItem {
            id: "1".into(),
            kind: "SERVICE".into(),
            severity: "WARNING".into(),
            host_name: "AGEN-TESTRUN".into(),
            host_address: "10.10.1.212".into(),
            folder: "/cabang".into(),
            service_description: Some("Storage_Usage_C".into()),
            output: "Status : Warning | Partition: C: (Local Disk) | Used: 88% | Free: 27.32 GB | Total: 231.92 GB(!)".into(),
            duration_seconds: 3600,
            acknowledged: false,
            in_downtime: false,
            device_category: "ENDPOINT".into(),
        };
        let a2 = AlertItem {
            id: "2".into(),
            kind: "SERVICE".into(),
            severity: "CRITICAL".into(),
            host_name: "AGEN-TESTRUN".into(),
            host_address: "10.10.1.212".into(),
            folder: "/cabang".into(),
            service_description: Some("Battery_Health".into()),
            output: "[KRITIS] Kesehatan Baterai (Health): 38%".into(),
            duration_seconds: 7200,
            acknowledged: false,
            in_downtime: false,
            device_category: "ENDPOINT".into(),
        };
        let (subj, body, _) = build_digest_content(
            "User / PIC",
            "DODIK",
            "10:46",
            "WIB",
            "04-12-2026, 10:46",
            "Monitoring Center",
            &[&a1, &a2],
        );
        assert!(subj.contains("2 Temuan pada AGEN-TESTRUN (1 Critical, 1 Warning)"));
        assert!(body.contains("🔴 Kesehatan baterai tersisa 38%"));
        assert!(body.contains("🟠 Disk C: terpakai 88% (sisa 27,32 GB dari 231,92 GB)"));
        // Critical appears before Warning
        assert!(body.find("🔴").unwrap() < body.find("🟠").unwrap());
    }
}
