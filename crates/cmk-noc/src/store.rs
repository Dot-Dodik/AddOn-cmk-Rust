use crate::types::{HostContactProfile, NocSettings, NotificationLogEntry};
use chrono::Utc;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use tokio::sync::Mutex;
use tracing::error;

const MAX_LOGS: usize = 200;

pub struct SettingsStore {
    data_dir: PathBuf,
    lock: Mutex<()>,
}

impl SettingsStore {
    pub fn new(data_dir: impl AsRef<Path>) -> Self {
        Self {
            data_dir: data_dir.as_ref().to_path_buf(),
            lock: Mutex::new(()),
        }
    }

    fn settings_path(&self) -> PathBuf {
        self.data_dir.join("noc-settings.json")
    }

    pub async fn load_raw(&self) -> NocSettings {
        let _guard = self.lock.lock().await;
        self.load_unlocked().await
    }

    async fn load_unlocked(&self) -> NocSettings {
        let path = self.settings_path();
        let raw = match tokio::fs::read_to_string(&path).await {
            Ok(s) => s,
            Err(_) => return NocSettings::default(),
        };
        match serde_json::from_str::<NocSettings>(&raw) {
            Ok(parsed) => parsed,
            Err(err) => {
                let ts = Utc::now().format("%Y%m%d_%H%M%S");
                let backup_path = self
                    .data_dir
                    .join(format!("noc-settings.corrupt.{ts}.json"));
                error!(
                    error = %err,
                    source = %path.display(),
                    backup = %backup_path.display(),
                    "File noc-settings.json korup; membuat cadangan sebelum menggunakan konfigurasi default"
                );
                let _ = tokio::fs::write(&backup_path, raw.as_bytes()).await;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = tokio::fs::set_permissions(
                        &backup_path,
                        std::fs::Permissions::from_mode(0o600),
                    )
                    .await;
                }
                NocSettings::default()
            }
        }
    }

    async fn save_unlocked(&self, settings: &NocSettings) -> Result<(), String> {
        tokio::fs::create_dir_all(&self.data_dir)
            .await
            .map_err(|e| format!("Gagal membuat direktori data: {e}"))?;
        let final_path = self.settings_path();
        let tmp_path = self.data_dir.join("noc-settings.json.tmp");
        let serialized = serde_json::to_string_pretty(settings)
            .map_err(|e| format!("Gagal serialisasi pengaturan: {e}"))?;
        tokio::fs::write(&tmp_path, serialized)
            .await
            .map_err(|e| format!("Gagal menulis file sementara: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600))
                .await
                .map_err(|e| format!("Gagal menyetel izin file 0600: {e}"))?;
        }
        tokio::fs::rename(&tmp_path, &final_path)
            .await
            .map_err(|e| format!("Gagal menyimpan pengaturan: {e}"))?;
        Ok(())
    }

    /// Return public settings with secret credentials masked via boolean flags.
    pub async fn load_public_json(&self) -> Value {
        let s = self.load_raw().await;
        to_public_json(&s)
    }

    pub async fn update_settings(&self, body: Value) -> Result<Value, String> {
        let _guard = self.lock.lock().await;
        let mut cur = self.load_unlocked().await;

        if let Some(smtp) = body.get("smtp") {
            if let Some(b) = smtp.get("enabled").and_then(|v| v.as_bool()) {
                cur.smtp.enabled = b;
            }
            if let Some(v) = smtp.get("host").and_then(|v| v.as_str()) {
                cur.smtp.host = v.trim().to_string();
            }
            if let Some(p) = smtp.get("port").and_then(|v| v.as_u64()) {
                cur.smtp.port = (p as u16).max(1);
            }
            if let Some(v) = smtp.get("username").and_then(|v| v.as_str()) {
                cur.smtp.username = v.trim().to_string();
            }
            if let Some(pw) = smtp.get("password").and_then(|v| v.as_str()) {
                if !pw.is_empty() && pw != "••••••••" {
                    cur.smtp.password = pw.to_string();
                }
            }
            if let Some(v) = smtp.get("fromHeader").and_then(|v| v.as_str()) {
                cur.smtp.from_header = v.trim().to_string();
            }
            if let Some(b) = smtp.get("starttls").and_then(|v| v.as_bool()) {
                cur.smtp.starttls = b;
            }
            if let Some(v) = smtp.get("defaultTo").and_then(|v| v.as_str()) {
                cur.smtp.default_to = v.trim().to_string();
            }
            if let Some(v) = smtp.get("defaultSupervisorTo").and_then(|v| v.as_str()) {
                cur.smtp.default_supervisor_to = v.trim().to_string();
            }
        }

        if let Some(tg) = body.get("telegram") {
            if let Some(b) = tg.get("enabled").and_then(|v| v.as_bool()) {
                cur.telegram.enabled = b;
            }
            if let Some(tok) = tg.get("botToken").and_then(|v| v.as_str()) {
                if !tok.is_empty() && tok != "••••••••" {
                    cur.telegram.bot_token = tok.trim().to_string();
                }
            }
            if let Some(v) = tg.get("defaultChatId").and_then(|v| v.as_str()) {
                cur.telegram.default_chat_id = v.trim().to_string();
            }
            if let Some(v) = tg.get("defaultThreadId").and_then(|v| v.as_str()) {
                cur.telegram.default_thread_id = v.trim().to_string();
            }
            if let Some(v) = tg.get("defaultSupervisorChatId").and_then(|v| v.as_str()) {
                cur.telegram.default_supervisor_chat_id = v.trim().to_string();
            }
        }

        if let Some(wa) = body.get("whatsapp") {
            if let Some(b) = wa.get("enabled").and_then(|v| v.as_bool()) {
                cur.whatsapp.enabled = b;
            }
            if let Some(v) = wa.get("webhookUrl").and_then(|v| v.as_str()) {
                cur.whatsapp.webhook_url = v.trim().to_string();
            }
            if let Some(tok) = wa.get("bearerToken").and_then(|v| v.as_str()) {
                if !tok.is_empty() && tok != "••••••••" {
                    cur.whatsapp.bearer_token = tok.trim().to_string();
                }
            }
            if let Some(v) = wa.get("defaultTarget").and_then(|v| v.as_str()) {
                cur.whatsapp.default_target = v.trim().to_string();
            }
            if let Some(v) = wa.get("defaultSupervisorTarget").and_then(|v| v.as_str()) {
                cur.whatsapp.default_supervisor_target = v.trim().to_string();
            }
        }

        if let Some(rules) = body.get("alertRules") {
            if let Some(b) = rules.get("autoDispatchEnabled").and_then(|v| v.as_bool()) {
                cur.alert_rules.auto_dispatch_enabled = b;
            }
            if let Some(n) = rules.get("pollIntervalSec").and_then(|v| v.as_u64()) {
                cur.alert_rules.poll_interval_sec = n.max(10);
            }
            if let Some(n) = rules.get("cooldownMinutes").and_then(|v| v.as_u64()) {
                cur.alert_rules.cooldown_minutes = n.max(1);
            }
            if let Some(n) = rules
                .get("escalateToSupervisorAfterMin")
                .and_then(|v| v.as_u64())
            {
                cur.alert_rules.escalate_to_supervisor_after_min = n;
            }
            if let Some(b) = rules.get("notifyUpCritical").and_then(|v| v.as_bool()) {
                cur.alert_rules.notify_up_critical = b;
            }
            if let Some(b) = rules.get("notifyUpWarning").and_then(|v| v.as_bool()) {
                cur.alert_rules.notify_up_warning = b;
            }
            if let Some(b) = rules.get("notifyHostDown").and_then(|v| v.as_bool()) {
                cur.alert_rules.notify_host_down = b;
            }
            if let Some(m) = rules.get("scheduleMode").and_then(|v| v.as_str()) {
                cur.alert_rules.schedule_mode = match m {
                    "interval" | "daily_schedule" | "both" => m.to_string(),
                    _ => "daily_schedule".to_string(),
                };
            }
            if let Some(tz) = rules.get("timezoneOffsetHours").and_then(|v| v.as_i64()) {
                cur.alert_rules.timezone_offset_hours = (tz as i32).clamp(-12, 14);
            }
            if let Some(b) = rules.get("scheduleWeekdaysOnly").and_then(|v| v.as_bool()) {
                cur.alert_rules.schedule_weekdays_only = b;
            }
            if let Some(arr) = rules.get("nocScheduleTimes").and_then(|v| v.as_array()) {
                cur.alert_rules.noc_schedule_times = sanitize_time_list(arr);
            }
            if let Some(arr) = rules.get("userScheduleTimes").and_then(|v| v.as_array()) {
                cur.alert_rules.user_schedule_times = sanitize_time_list(arr);
            }
            if let Some(arr) = rules
                .get("supervisorScheduleTimes")
                .and_then(|v| v.as_array())
            {
                cur.alert_rules.supervisor_schedule_times = sanitize_time_list(arr);
            }
            if let Some(sig) = rules.get("signatureTitle").and_then(|v| v.as_str()) {
                let trimmed = sig.trim();
                cur.alert_rules.signature_title = if trimmed.is_empty() {
                    "Monitoring Center".to_string()
                } else {
                    trimmed.to_string()
                };
            }
        }

        self.save_unlocked(&cur).await?;
        Ok(to_public_json(&cur))
    }

    pub async fn upsert_contact(&self, mut profile: HostContactProfile) -> Result<(), String> {
        let _guard = self.lock.lock().await;
        let mut cur = self.load_unlocked().await;
        if let Some(prev) = cur.contacts.get(&profile.host_name) {
            if profile.device_type == "__keep__" {
                profile.device_type = prev.device_type.clone();
            } else {
                let is_blank = |c: &crate::types::ContactPerson| {
                    c.name.is_empty()
                        && c.email.is_empty()
                        && c.telegram_chat_id.is_empty()
                        && c.whatsapp_number.is_empty()
                };
                if is_blank(&profile.pic)
                    && is_blank(&profile.it_ops)
                    && is_blank(&profile.supervisor)
                {
                    profile.pic = prev.pic.clone();
                    profile.it_ops = prev.it_ops.clone();
                    profile.supervisor = prev.supervisor.clone();
                }
            }
        } else if profile.device_type == "__keep__" {
            profile.device_type.clear();
        }
        cur.contacts.insert(profile.host_name.clone(), profile);
        self.save_unlocked(&cur).await
    }

    pub async fn delete_contact(&self, host_name: &str) -> Result<(), String> {
        let _guard = self.lock.lock().await;
        let mut cur = self.load_unlocked().await;
        cur.contacts.remove(host_name);
        self.save_unlocked(&cur).await
    }

    pub async fn append_log(&self, entry: NotificationLogEntry) {
        let _guard = self.lock.lock().await;
        let mut cur = self.load_unlocked().await;
        cur.logs.insert(0, entry);
        if cur.logs.len() > MAX_LOGS {
            cur.logs.truncate(MAX_LOGS);
        }
        let _ = self.save_unlocked(&cur).await;
    }
}

fn sanitize_time_list(arr: &[Value]) -> Vec<String> {
    let mut out = Vec::new();
    for item in arr {
        if let Some(raw) = item.as_str() {
            let s = raw.trim();
            let parts: Vec<&str> = s.split(':').collect();
            if parts.len() == 2 {
                if let (Ok(h), Ok(m)) = (parts[0].parse::<u32>(), parts[1].parse::<u32>()) {
                    if h <= 23 && m <= 59 {
                        let norm = format!("{h:02}:{m:02}");
                        if !out.contains(&norm) {
                            out.push(norm);
                        }
                    }
                }
            }
        }
    }
    out.sort();
    out
}

fn to_public_json(s: &NocSettings) -> Value {
    json!({
        "smtp": {
            "enabled": s.smtp.enabled,
            "host": s.smtp.host,
            "port": s.smtp.port,
            "username": s.smtp.username,
            "hasPassword": !s.smtp.password.is_empty(),
            "fromHeader": s.smtp.from_header,
            "starttls": s.smtp.starttls,
            "defaultTo": s.smtp.default_to,
            "defaultSupervisorTo": s.smtp.default_supervisor_to,
        },
        "telegram": {
            "enabled": s.telegram.enabled,
            "hasBotToken": !s.telegram.bot_token.is_empty(),
            "defaultChatId": s.telegram.default_chat_id,
            "defaultThreadId": s.telegram.default_thread_id,
            "defaultSupervisorChatId": s.telegram.default_supervisor_chat_id,
        },
        "whatsapp": {
            "enabled": s.whatsapp.enabled,
            "webhookUrl": s.whatsapp.webhook_url,
            "hasBearerToken": !s.whatsapp.bearer_token.is_empty(),
            "defaultTarget": s.whatsapp.default_target,
            "defaultSupervisorTarget": s.whatsapp.default_supervisor_target,
        },
        "alertRules": s.alert_rules,
        "contacts": s.contacts,
        "logs": s.logs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn backs_up_corrupt_settings_json_instead_of_silent_reset() {
        let dir = std::env::temp_dir().join(format!("cmk_noc_store_test_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        tokio::fs::write(dir.join("noc-settings.json"), "{corrupt-json!!")
            .await
            .unwrap();

        let store = SettingsStore::new(&dir);
        let loaded = store.load_raw().await;
        assert!(!loaded.smtp.enabled);

        let mut backups = Vec::new();
        let mut rd = tokio::fs::read_dir(&dir).await.unwrap();
        while let Some(ent) = rd.next_entry().await.unwrap() {
            let name = ent.file_name().to_string_lossy().into_owned();
            if name.starts_with("noc-settings.corrupt.") && name.ends_with(".json") {
                backups.push(name);
            }
        }
        assert_eq!(backups.len(), 1);
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
