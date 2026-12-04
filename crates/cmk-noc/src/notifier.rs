use crate::store::SettingsStore;
use crate::types::{AlertItem, NocSettings, NotificationLogEntry, SmtpConfig, TelegramConfig, WhatsAppConfig};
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
    lines.push(format!("Durasi   : {}", format_duration(inc.duration_seconds)));
    lines.push(format!("Detail   : {}", inc.output));
    lines.push(format!("Waktu    : {}", Utc::now().format("%Y-%m-%d %H:%M:%S UTC")));
    lines.join("\n")
}

fn build_telegram_html(inc: &IncidentPayload, role: &str, contact_name: &str) -> String {
    let badge = match inc.severity.as_str() {
        "CRITICAL" => "CRITICAL",
        "WARNING" => "WARNING",
        _ => "HOST DOWN",
    };
    let prefix = if inc.is_test { "[TEST ALERT] " } else { "[NOC ALERT] " };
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

    builder = builder.port(cfg.port).timeout(Some(Duration::from_secs(12)));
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
    let url = format!("https://api.telegram.org/bot{}/sendMessage", cfg.bot_token.trim());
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
            record_attempt(store, &mut results, "EMAIL", role, &inc.host_name, &email, outcome).await;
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
                            settings.telegram.default_supervisor_chat_id.trim().to_string(),
                            settings.whatsapp.default_supervisor_target.trim().to_string(),
                        )
                    }
                } else {
                    (
                        "Atasan / Supervisor".to_string(),
                        settings.smtp.default_supervisor_to.trim().to_string(),
                        settings.telegram.default_supervisor_chat_id.trim().to_string(),
                        settings.whatsapp.default_supervisor_target.trim().to_string(),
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
    let tz = FixedOffset::east_opt(offset_sec).unwrap_or_else(|| FixedOffset::east_opt(7 * 3600).unwrap());
    let local_now = Utc::now().with_timezone(&tz);
    let tz_name = tz_label(settings.alert_rules.timezone_offset_hours);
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
                &local_now.format("%Y-%m-%d %H:%M").to_string(),
                &items,
            );
            let outcome = send_smtp_email(&settings.smtp, &email, &subject, &plain).await;
            let host_tag = format!("JADWAL {slot_hm} ({} item)", items.len());
            record_attempt(store, &mut results, "EMAIL", target_role, &host_tag, &email, outcome).await;
        }
    }

    if settings.whatsapp.enabled {
        for (wa_num, (name, items)) in wa_buckets {
            let (_, plain, _) = build_digest_content(
                role_title,
                &name,
                slot_hm,
                tz_name,
                &local_now.format("%Y-%m-%d %H:%M").to_string(),
                &items,
            );
            let outcome = send_whatsapp_webhook(&settings.whatsapp, &wa_num, &plain).await;
            let host_tag = format!("JADWAL {slot_hm} ({} item)", items.len());
            record_attempt(store, &mut results, "WHATSAPP", target_role, &host_tag, &wa_num, outcome).await;
        }
    }

    if settings.telegram.enabled {
        for (tg_chat, (name, items)) in tg_buckets {
            let (_, _, html) = build_digest_content(
                role_title,
                &name,
                slot_hm,
                tz_name,
                &local_now.format("%Y-%m-%d %H:%M").to_string(),
                &items,
            );
            let outcome = send_telegram_message(&settings.telegram, &tg_chat, &html).await;
            let host_tag = format!("JADWAL {slot_hm} ({} item)", items.len());
            record_attempt(store, &mut results, "TELEGRAM", target_role, &host_tag, &tg_chat, outcome).await;
        }
    }

    results
}

fn build_digest_content(
    role_title: &str,
    contact_name: &str,
    slot_hm: &str,
    tz_name: &str,
    timestamp_str: &str,
    items: &[&AlertItem],
) -> (String, String, String) {
    let down_cnt = items.iter().filter(|a| a.severity == "DOWN").count();
    let crit_cnt = items.iter().filter(|a| a.severity == "CRITICAL").count();
    let warn_cnt = items.iter().filter(|a| a.severity == "WARNING").count();

    let subject = format!(
        "[NOC JADWAL {slot_hm} {tz_name}] Laporan {role_title} — {} Temuan ({} Down, {} Crit, {} Warn)",
        items.len(),
        down_cnt,
        crit_cnt,
        warn_cnt
    );

    let greet = if contact_name.is_empty() {
        format!("Halo {role_title},")
    } else {
        format!("Halo {contact_name} ({role_title}),")
    };

    let mut plain = vec![
        format!("=== LAPORAN TERJADWAL CHECKMK NOC ({slot_hm} {tz_name}) ==="),
        greet.clone(),
        format!("Waktu Kirim : {timestamp_str} {tz_name}"),
        format!(
            "Ringkasan   : {} temuan aktif ({} Jaringan Down, {} Critical, {} Warning)",
            items.len(),
            down_cnt,
            crit_cnt,
            warn_cnt
        ),
        String::new(),
    ];

    let mut html = vec![
        format!(
            "<b>[NOC JADWAL {} {}] Laporan {}</b>",
            escape_html(slot_hm),
            escape_html(tz_name),
            escape_html(role_title)
        ),
        format!(
            "Ringkasan: <b>{}</b> temuan ({} Down, {} Crit, {} Warn)",
            items.len(),
            down_cnt,
            crit_cnt,
            warn_cnt
        ),
    ];

    for (idx, a) in items.iter().take(40).enumerate() {
        let svc = a.service_description.as_deref().unwrap_or("HOST STATUS");
        plain.push(format!(
            "{}. [{}] {} ({}) — {}\n   Detail: {} (Durasi: {})",
            idx + 1,
            a.severity,
            a.host_name,
            a.host_address,
            svc,
            a.output,
            format_duration(a.duration_seconds)
        ));
        if idx < 15 {
            html.push(format!(
                "• <b>[{}]</b> <code>{}</code> — {}: {}",
                escape_html(&a.severity),
                escape_html(&a.host_name),
                escape_html(svc),
                escape_html(&a.output)
            ));
        }
    }
    if items.len() > 40 {
        plain.push(format!("... dan {} temuan lainnya di Dashboard NOC.", items.len() - 40));
    }
    if items.len() > 15 {
        html.push(format!("<i>... dan {} temuan lainnya di Dashboard NOC.</i>", items.len() - 15));
    }
    plain.push(String::new());
    plain.push("Pesan ini dikirim otomatis sesuai jadwal Checkmk NOC Command Center.".to_string());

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
