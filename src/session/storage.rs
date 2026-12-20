use super::Session;
use aes_gcm::{
    aead::{rand_core::RngCore, Aead, AeadCore, KeyInit, OsRng},
    Aes256Gcm, Nonce,
};
use base64::Engine;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const MAX_BACKUP_FILES: usize = 5;

fn default_version() -> String {
    "1.3".to_string()
}

fn default_ui_scale() -> f32 {
    1.0
}

fn default_font_size() -> f32 {
    14.0
}

fn default_terminal_font_family() -> String {
    "noto_sans_mono".to_string()
}

fn default_theme_name() -> String {
    "RustyBox Dark (Default)".to_string()
}

fn default_true() -> bool {
    true
}

pub fn default_quick_macros() -> Vec<(String, String)> {
    vec![
        ("htop".into(), "htop\n".into()),
        ("docker ps".into(), "docker ps\n".into()),
        ("df -h".into(), "df -h\n".into()),
        ("free -m".into(), "free -m\n".into()),
        ("netstat".into(), "netstat -tlpn\n".into()),
        ("systemctl".into(), "systemctl status\n".into()),
        ("uptime".into(), "uptime\n".into()),
        ("clear".into(), "clear\n".into()),
    ]
}

pub fn default_sessions_list() -> Vec<Session> {
    vec![
        Session::new_local("Local Terminal", "Default"),
        Session::new_ssh("Demo SSH (Testnet)", "Servers", "test.rebex.net", 22, "demo"),
        Session::new_ssh("Production Web", "Servers", "192.168.1.100", 22, "root"),
    ]
}

pub const ENC_PREFIX: &str = "enc:v1:";
const VAULT_CHECK_PLAINTEXT: &str = "rustybox-vault-ok";

/// Stored in RustyBox.json: salt for Argon2id + an encrypted check value used to verify the master password.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VaultMeta {
    pub salt: String,
    pub check: String,
}

pub fn is_encrypted(s: &str) -> bool {
    s.starts_with(ENC_PREFIX)
}

pub fn derive_key(master: &str, salt: &[u8]) -> Result<[u8; 32], String> {
    let mut key = [0u8; 32];
    argon2::Argon2::default()
        .hash_password_into(master.as_bytes(), salt, &mut key)
        .map_err(|e| e.to_string())?;
    Ok(key)
}

/// Random nonce per call. Output: `enc:v1:<nonce_b64>:<ciphertext_b64>`
pub fn encrypt_str(key: &[u8; 32], plaintext: &str) -> Result<String, String> {
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| e.to_string())?;
    let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
    let ct = cipher.encrypt(&nonce, plaintext.as_bytes()).map_err(|e| e.to_string())?;
    let b = &base64::engine::general_purpose::STANDARD;
    Ok(format!("{}{}:{}", ENC_PREFIX, b.encode(nonce), b.encode(ct)))
}

pub fn decrypt_str(key: &[u8; 32], enc: &str) -> Result<String, String> {
    let rest = enc.strip_prefix(ENC_PREFIX).ok_or("not an encrypted value")?;
    let (n, c) = rest.split_once(':').ok_or("malformed encrypted value")?;
    let b = &base64::engine::general_purpose::STANDARD;
    let nonce_bytes = b.decode(n).map_err(|e| e.to_string())?;
    let ct = b.decode(c).map_err(|e| e.to_string())?;
    if nonce_bytes.len() != 12 {
        return Err("bad nonce".into());
    }
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| e.to_string())?;
    let pt = cipher
        .decrypt(Nonce::from_slice(&nonce_bytes), ct.as_ref())
        .map_err(|_| "Wrong master password or corrupted data".to_string())?;
    String::from_utf8(pt).map_err(|e| e.to_string())
}

/// Creates new vault metadata + key for a master password (fresh random salt).
pub fn create_vault(master: &str) -> Result<(VaultMeta, [u8; 32]), String> {
    let mut salt = [0u8; 16];
    OsRng.fill_bytes(&mut salt);
    let key = derive_key(master, &salt)?;
    let check = encrypt_str(&key, VAULT_CHECK_PLAINTEXT)?;
    let meta = VaultMeta {
        salt: base64::engine::general_purpose::STANDARD.encode(salt),
        check,
    };
    Ok((meta, key))
}

/// Verifies master password against metadata; returns the key on success.
pub fn unlock_vault(meta: &VaultMeta, master: &str) -> Result<[u8; 32], String> {
    let salt = base64::engine::general_purpose::STANDARD
        .decode(&meta.salt)
        .map_err(|e| e.to_string())?;
    let key = derive_key(master, &salt)?;
    match decrypt_str(&key, &meta.check) {
        Ok(v) if v == VAULT_CHECK_PLAINTEXT => Ok(key),
        _ => Err("Wrong master password".into()),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum AppLanguage {
    #[default]
    English,
    Vietnamese,
}

impl AppLanguage {
    pub fn short_code(self) -> &'static str {
        match self {
            Self::English => "EN",
            Self::Vietnamese => "VI",
        }
    }
}

#[inline]
pub fn tr(lang: AppLanguage, en: &'static str, vi: &'static str) -> &'static str {
    match lang {
        AppLanguage::English => en,
        AppLanguage::Vietnamese => vi,
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Credential {
    pub name: String,
    pub username: String,
    pub password: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RustyBoxConfig {
    #[serde(default)]
    pub language: AppLanguage,
    #[serde(default)]
    pub vault: Option<VaultMeta>,
    /// 0 = Always, 1 = Never, 2 = Ask
    #[serde(default)]
    pub password_save_mode: u8,
    #[serde(default)]
    pub save_key_passphrases: bool,
    #[serde(default)]
    pub credentials: Vec<Credential>,
    #[serde(default = "default_version")]
    pub version: String,
    #[serde(default = "default_ui_scale")]
    pub ui_scale: f32,
    #[serde(default = "default_font_size")]
    pub font_size: f32,
    #[serde(default = "default_terminal_font_family")]
    pub terminal_font_family: String,
    #[serde(default = "default_theme_name")]
    pub theme_name: String,
    #[serde(default = "default_true")]
    pub paste_protection_enabled: bool,
    #[serde(default = "default_true")]
    pub copy_on_select: bool,
    #[serde(default = "default_quick_macros")]
    pub quick_macros: Vec<(String, String)>,
    #[serde(default = "crate::snippets::default_snippets")]
    pub snippets: Vec<crate::snippets::Snippet>,
    #[serde(default = "crate::tunneling::default_tunnels")]
    pub tunnels: Vec<crate::tunneling::TunnelConfig>,
    #[serde(default = "default_true")]
    pub highlight_rules_enabled: bool,
    #[serde(default = "crate::terminal::highlight::default_highlight_rules")]
    pub highlight_rules: Vec<crate::terminal::HighlightRule>,
    #[serde(default = "default_true")]
    pub remote_monitoring_enabled: bool,
    #[serde(default)]
    pub follow_terminal_folder: bool,
    #[serde(default)]
    pub sftp_bookmarks: Vec<String>,
    #[serde(default)]
    pub auto_log_sessions: bool,
    #[serde(default = "default_log_directory")]
    pub default_log_directory: String,
    pub sessions: Vec<Session>,
}

fn default_log_directory() -> String {
    "./logs".to_string()
}

impl Default for RustyBoxConfig {
    fn default() -> Self {
        Self {
            language: AppLanguage::English,
            vault: None,
            password_save_mode: 0,
            save_key_passphrases: false,
            credentials: Vec::new(),
            version: default_version(),
            ui_scale: default_ui_scale(),
            font_size: default_font_size(),
            terminal_font_family: default_terminal_font_family(),
            theme_name: default_theme_name(),
            paste_protection_enabled: true,
            copy_on_select: true,
            quick_macros: default_quick_macros(),
            snippets: crate::snippets::default_snippets(),
            tunnels: crate::tunneling::default_tunnels(),
            highlight_rules_enabled: true,
            highlight_rules: crate::terminal::highlight::default_highlight_rules(),
            remote_monitoring_enabled: true,
            follow_terminal_folder: false,
            sftp_bookmarks: Vec::new(),
            auto_log_sessions: false,
            default_log_directory: default_log_directory(),
            sessions: default_sessions_list(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct BackupFileInfo {
    pub date: String,
    pub path: PathBuf,
}

#[derive(Clone, Debug)]
pub struct StorageManager {
    data_dir: PathBuf,
    file_path: PathBuf,
    vault_key: Option<[u8; 32]>,
    is_vault_configured: bool,
}

impl Default for StorageManager {
    fn default() -> Self {
        Self::new()
    }
}

impl StorageManager {
    pub fn new() -> Self {
        // Strictly relative to the application folder: ./data/RustyBox.json (never %TEMP% or %APPDATA%)
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .unwrap_or_else(|| PathBuf::from("."));

        #[cfg(target_os = "macos")]
        let data_dir = {
            let candidate = exe_dir.join("data");
            let exe_str = exe_dir.to_string_lossy();
            let is_readonly_bundle = exe_str.contains("/AppTranslocation/")
                || exe_str.starts_with("/Volumes/")
                || (exe_str.contains(".app/Contents/MacOS")
                    && std::fs::create_dir_all(&candidate).is_err());
            if is_readonly_bundle || std::fs::create_dir_all(&candidate).is_err() {
                dirs::data_local_dir()
                    .or_else(dirs::home_dir)
                    .unwrap_or_else(|| PathBuf::from("."))
                    .join("RustyBox")
                    .join("data")
            } else {
                candidate
            }
        };
        #[cfg(not(target_os = "macos"))]
        let data_dir = exe_dir.join("data");
        let file_path = data_dir.join("RustyBox.json");

        let is_vault_configured = if file_path.exists() {
            std::fs::read_to_string(&file_path)
                .ok()
                .and_then(|raw| serde_json::from_str::<RustyBoxConfig>(&raw).ok())
                .map(|cfg| cfg.vault.is_some())
                .unwrap_or(false)
        } else {
            false
        };

        Self {
            data_dir,
            file_path,
            vault_key: None,
            is_vault_configured,
        }
    }

    pub fn is_vault_configured(&self) -> bool {
        self.is_vault_configured
    }

    pub fn set_vault_configured(&mut self, configured: bool) {
        self.is_vault_configured = configured;
    }

    pub fn set_vault_key(&mut self, key: Option<[u8; 32]>) {
        self.vault_key = key;
    }

    pub fn is_vault_unlocked(&self) -> bool {
        self.vault_key.is_some()
    }

    pub fn vault_key(&self) -> Option<[u8; 32]> {
        self.vault_key
    }

    /// Builds the on-disk representation: passwords are encrypted with the vault key if configured.
    /// Already-encrypted values pass through unchanged (a locked vault keeps its data).
    pub fn prepare_for_disk(&self, config: &RustyBoxConfig) -> Result<RustyBoxConfig, String> {
        let mut out = config.clone();
        let conv = |p: &str| -> Result<Option<String>, String> {
            if p.is_empty() {
                return Ok(Some(String::new()));
            }
            if is_encrypted(p) {
                if out.vault.is_none()
                    && let Some(k) = &self.vault_key
                        && let Ok(dec) = decrypt_str(k, p) {
                            return Ok(Some(dec));
                        }
                return Ok(Some(p.to_string()));
            }
            match &self.vault_key {
                Some(k) => Ok(Some(encrypt_str(k, p)?)),
                None => Ok(Some(p.to_string())),
            }
        };
        for s in out.sessions.iter_mut() {
            if let Some(p) = s.password.clone() {
                s.password = conv(&p)?;
            }
        }
        for c in out.credentials.iter_mut() {
            c.password = conv(&c.password)?.unwrap_or_default();
        }
        Ok(out)
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn file_path(&self) -> &Path {
        &self.file_path
    }

    pub fn load_sessions(&self) -> Vec<Session> {
        self.load_config().sessions
    }

    pub fn save_sessions(&self, sessions: &[Session]) -> Result<(), String> {
        let mut cfg = self.load_config();
        cfg.sessions = sessions.to_vec();
        self.save_config(&cfg)
    }

    pub fn load_credentials(&self) -> Vec<Credential> {
        self.load_config().credentials
    }

    pub fn save_credentials(&self, credentials: &[Credential]) -> Result<(), String> {
        let mut cfg = self.load_config();
        cfg.credentials = credentials.to_vec();
        self.save_config(&cfg)
    }

    pub fn save_preferences(
        &self,
        ui_scale: f32,
        font_size: f32,
        terminal_font_family: &str,
        theme_name: &str,
        paste_protection: bool,
        copy_on_select: bool,
    ) -> Result<(), String> {
        let mut cfg = self.load_config();
        cfg.ui_scale = ui_scale;
        cfg.font_size = font_size;
        cfg.terminal_font_family = terminal_font_family.to_string();
        cfg.theme_name = theme_name.to_string();
        cfg.paste_protection_enabled = paste_protection;
        cfg.copy_on_select = copy_on_select;
        self.save_config(&cfg)
    }

    pub fn save_snippets(&self, snippets: &[crate::snippets::Snippet]) -> Result<(), String> {
        let mut cfg = self.load_config();
        cfg.snippets = snippets.to_vec();
        self.save_config(&cfg)
    }

    pub fn save_tunnels(&self, tunnels: &[crate::tunneling::TunnelConfig]) -> Result<(), String> {
        let mut cfg = self.load_config();
        cfg.tunnels = tunnels.to_vec();
        self.save_config(&cfg)
    }

    pub fn save_highlight_rules(&self, rules: &[crate::terminal::HighlightRule], enabled: bool) -> Result<(), String> {
        let mut cfg = self.load_config();
        cfg.highlight_rules = rules.to_vec();
        cfg.highlight_rules_enabled = enabled;
        self.save_config(&cfg)
    }

    pub fn save_quick_macros(&self, macros: &[(String, String)]) -> Result<(), String> {
        let mut cfg = self.load_config();
        cfg.quick_macros = macros.to_vec();
        self.save_config(&cfg)
    }

    pub fn save_password_settings(&self, mode: u8, save_ssh_keys: bool) -> Result<(), String> {
        let mut cfg = self.load_config();
        cfg.password_save_mode = mode;
        cfg.save_key_passphrases = save_ssh_keys;
        self.save_config(&cfg)
    }

    pub fn save_sftp_preferences(&self, remote_monitoring: bool, follow_terminal: bool) -> Result<(), String> {
        let mut cfg = self.load_config();
        cfg.remote_monitoring_enabled = remote_monitoring;
        cfg.follow_terminal_folder = follow_terminal;
        self.save_config(&cfg)
    }

    pub fn save_sftp_bookmarks(&self, bookmarks: &[String]) -> Result<(), String> {
        let mut cfg = self.load_config();
        cfg.sftp_bookmarks = bookmarks.to_vec();
        self.save_config(&cfg)
    }

    pub fn save_logging_settings(&self, auto_log: bool, default_dir: &str) -> Result<(), String> {
        let mut cfg = self.load_config();
        cfg.auto_log_sessions = auto_log;
        cfg.default_log_directory = default_dir.to_string();
        self.save_config(&cfg)
    }

    pub fn parse_config_str(content: &str) -> Option<RustyBoxConfig> {
        let trimmed = content.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Ok(cfg) = serde_json::from_str::<RustyBoxConfig>(trimmed) {
            return Some(cfg);
        }
        if let Ok(sessions) = serde_json::from_str::<Vec<Session>>(trimmed) {
            return Some(RustyBoxConfig {
                sessions,
                ..RustyBoxConfig::default()
            });
        }
        None
    }

    /// Parses a backup filename into `(local_date_yyyy_mm_dd, is_date_format, legacy_unix_ts)`.
    /// Supports primary `RustyBox.json.YYYY-MM-DD` and legacy `RustyBox.json.<unixtime>` files.
    fn parse_backup_filename(file_name: &str) -> Option<(String, bool, u64)> {
        use chrono::{Local, NaiveDate, TimeZone, Utc};
        let suffix = file_name.strip_prefix("RustyBox.json.")?;
        if suffix.len() == 10 && NaiveDate::parse_from_str(suffix, "%Y-%m-%d").is_ok() {
            return Some((suffix.to_string(), true, u64::MAX));
        }
        if !suffix.is_empty()
            && suffix.chars().all(|c| c.is_ascii_digit())
            && let Ok(unix_ts) = suffix.parse::<u64>()
        {
            let secs = i64::try_from(unix_ts).unwrap_or(i64::MAX);
            let date_str = if let Some(dt_utc) = Utc.timestamp_opt(secs, 0).single() {
                dt_utc.with_timezone(&Local).format("%Y-%m-%d").to_string()
            } else {
                format!("0000-00-{:02}", unix_ts % 100)
            };
            return Some((date_str, false, unix_ts));
        }
        None
    }

    /// Lists all `data/RustyBox.json.YYYY-MM-DD` (and legacy `<unixtime>`) backup files sorted newest-first.
    pub fn list_backups(&self) -> Vec<BackupFileInfo> {
        let mut raw = Vec::new();
        if let Ok(entries) = fs::read_dir(&self.data_dir) {
            for entry in entries.flatten() {
                let file_name = entry.file_name().to_string_lossy().to_string();
                if let Some((date, is_date_fmt, legacy_ts)) = Self::parse_backup_filename(&file_name) {
                    raw.push((date, is_date_fmt, legacy_ts, entry.path()));
                }
            }
        }
        raw.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| b.2.cmp(&a.2))
        });
        raw.into_iter()
            .map(|(date, _, _, path)| BackupFileInfo { date, path })
            .collect()
    }

    /// Retains at most `max_keep` backup files:
    /// 1. Per-day: keep only 1 newest backup per local calendar day (`YYYY-MM-DD`, preferring the new date format).
    /// 2. Across days: keep at most `max_keep` most recent days.
    pub fn prune_backups(&self, max_keep: usize) {
        let backups = self.list_backups();
        let mut kept_days = std::collections::HashSet::new();
        for bak in backups {
            let should_keep = kept_days.len() < max_keep && kept_days.insert(bak.date);
            if !should_keep {
                let _ = fs::remove_file(bak.path);
            }
        }
    }

    fn write_atomic_raw(&self, data: &str) -> Result<(), String> {
        fs::create_dir_all(&self.data_dir).map_err(|e| e.to_string())?;
        let part_path = self.data_dir.join("RustyBox.json.part");

        let write_part = (|| -> std::io::Result<()> {
            let mut f = File::create(&part_path)?;
            f.write_all(data.as_bytes())?;
            f.sync_all()?;
            Ok(())
        })();

        let res = if write_part.is_ok() {
            if fs::rename(&part_path, &self.file_path).is_ok() {
                Ok(())
            } else {
                let _ = fs::remove_file(&part_path);
                fs::write(&self.file_path, data).map_err(|e| e.to_string())
            }
        } else {
            fs::write(&self.file_path, data).map_err(|e| e.to_string())
        };

        #[cfg(unix)]
        if res.is_ok() {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.data_dir, fs::Permissions::from_mode(0o700));
            let _ = fs::set_permissions(&self.file_path, fs::Permissions::from_mode(0o600));
        }

        res
    }

    /// Startup check:
    /// 1. If `data/RustyBox.json` exists and is valid -> load and use it.
    /// 2. If `data/RustyBox.json` exists but is corrupted/malformed -> auto-recover from newest valid `data/RustyBox.json.YYYY-MM-DD` (or legacy `<unixtime>`) backup.
    /// 3. If `data/RustyBox.json` does not exist -> treat as brand-new configuration and create `data/RustyBox.json`.
    pub fn load_config(&self) -> RustyBoxConfig {
        if self.file_path.exists() {
            if let Ok(content) = fs::read_to_string(&self.file_path)
                && let Some(cfg) = Self::parse_config_str(&content) {
                    return cfg;
                }

            // Corrupted or malformed RustyBox.json: attempt automatic recovery from newest valid backup
            for bak in self.list_backups() {
                if let Ok(bak_content) = fs::read_to_string(&bak.path)
                    && let Some(recovered_cfg) = Self::parse_config_str(&bak_content) {
                        if let Ok(clean_json) = serde_json::to_string_pretty(&recovered_cfg) {
                            let _ = self.write_atomic_raw(&clean_json);
                        }
                        return recovered_cfg;
                    }
            }
        }

        let fresh = RustyBoxConfig::default();
        if let Ok(initial_json) = serde_json::to_string_pretty(&fresh) {
            let _ = self.write_atomic_raw(&initial_json);
        }
        fresh
    }

    /// Saves updated configuration to `data/RustyBox.json`.
    /// When `create_backup` is true and a valid `data/RustyBox.json` already exists with different content:
    /// 1. Backs up current `data/RustyBox.json` -> `data/RustyBox.json.YYYY-MM-DD` BEFORE updating.
    /// 2. Rotates backups to keep at most 1 backup per local calendar day for at most `MAX_BACKUP_FILES` (5) most recent days.
    /// 3. Atomically writes and replaces `data/RustyBox.json`.
    pub fn save_config_with_options(&self, config: &RustyBoxConfig, create_backup: bool) -> Result<(), String> {
        fs::create_dir_all(&self.data_dir).map_err(|e| e.to_string())?;
        let disk_cfg = self.prepare_for_disk(config)?;
        let new_data = serde_json::to_string_pretty(&disk_cfg).map_err(|e| e.to_string())?;

        if self.file_path.exists()
            && let Ok(old_content) = fs::read_to_string(&self.file_path) {
                if old_content == new_data {
                    return Ok(());
                }

                if create_backup && Self::parse_config_str(&old_content).is_some() {
                    let date_str = chrono::Local::now().format("%Y-%m-%d").to_string();
                    let backup_path = self.data_dir.join(format!("RustyBox.json.{}", date_str));
                    let backup_part = self.data_dir.join("RustyBox.json.bak.part");

                    // Must finish backup BEFORE updating RustyBox.json (atomic replace to avoid truncating existing daily backup)
                    let copy_res = fs::copy(&self.file_path, &backup_part)
                        .and_then(|_| fs::rename(&backup_part, &backup_path));
                    if copy_res.is_err() {
                        let _ = fs::remove_file(&backup_part);
                        fs::copy(&self.file_path, &backup_path)
                            .map_err(|e| format!("Backup failed before update: {}", e))?;
                    }
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = fs::set_permissions(&backup_path, fs::Permissions::from_mode(0o600));
                    }

                    self.prune_backups(MAX_BACKUP_FILES);
                }
            }

        self.write_atomic_raw(&new_data)
    }

    pub fn save_config(&self, config: &RustyBoxConfig) -> Result<(), String> {
        self.save_config_with_options(config, true)
    }

    pub fn export_to_file(&self, path: &Path, config: &RustyBoxConfig) -> Result<(), String> {
        let disk_cfg = self.prepare_for_disk(config)?;
        let data = serde_json::to_string_pretty(&disk_cfg).map_err(|e| e.to_string())?;
        fs::write(path, data).map_err(|e| e.to_string())
    }

    pub fn import_from_file(&self, path: &Path) -> Result<RustyBoxConfig, String> {
        let content = fs::read_to_string(path).map_err(|e| e.to_string())?;
        Self::parse_config_str(&content)
            .ok_or_else(|| "Invalid RustyBox JSON configuration format".to_string())
    }

    pub fn with_data_dir(data_dir: PathBuf) -> Self {
        let file_path = data_dir.join("RustyBox.json");
        Self {
            data_dir,
            file_path,
            vault_key: None,
            is_vault_configured: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_backup_before_update_max_5_and_corrupt_recovery() {
        let base = std::env::temp_dir()
            .join(format!("storage_unit_test_{}", uuid::Uuid::new_v4()));
        let data_dir = base.join("data");
        let storage = StorageManager::with_data_dir(data_dir.clone());

        // 1. Fresh launch: creates RustyBox.json with 3 default sessions and 0 backups
        let mut cfg = storage.load_config();
        assert!(storage.file_path().exists());
        assert_eq!(cfg.sessions.len(), 3);
        assert_eq!(storage.list_backups().len(), 0);

        // 2. Add 7 new accounts sequentially on the same day -> each save backs up old RustyBox.json
        //    to `RustyBox.json.YYYY-MM-DD`, overwriting today's backup with the latest snapshot.
        let start_date = chrono::Local::now().format("%Y-%m-%d").to_string();
        for i in 1..=7 {
            cfg.sessions.push(Session::new_ssh(
                &format!("Added Account #{}", i),
                "Production",
                &format!("10.0.0.{}", i),
                22,
                "admin",
            ));
            storage.save_config(&cfg).expect("save_config must succeed");

            let backups = storage.list_backups();
            assert!(!backups.is_empty() && backups.len() <= MAX_BACKUP_FILES);
        }
        let end_date = chrono::Local::now().format("%Y-%m-%d").to_string();

        // Verify current RustyBox.json has 3 + 7 = 10 accounts
        let reloaded = storage.load_config();
        assert_eq!(reloaded.sessions.len(), 10);

        // Verify only 1 backup remains for today (when test didn't cross local midnight),
        // named `RustyBox.json.YYYY-MM-DD`, holding the state right BEFORE the 7th addition (9 accounts).
        let backups = storage.list_backups();
        if start_date == end_date {
            assert_eq!(backups.len(), 1);
            assert_eq!(backups[0].date, end_date);
            assert_eq!(
                backups[0].path.file_name().and_then(|n| n.to_str()),
                Some(format!("RustyBox.json.{}", end_date).as_str())
            );
        }
        for w in backups.windows(2) {
            assert!(w[0].date > w[1].date);
        }

        let newest_bak_content = fs::read_to_string(&backups[0].path).unwrap();
        let newest_bak_cfg = StorageManager::parse_config_str(&newest_bak_content).unwrap();
        assert_eq!(newest_bak_cfg.sessions.len(), 9);

        // 3. Simulate file corruption / malformed JSON on RustyBox.json
        fs::write(storage.file_path(), "{{{ CORRUPTED MALFORMED JSON !!!").unwrap();

        // Reloading must auto-recover from newest valid RustyBox.json.YYYY-MM-DD backup (9 accounts)
        // and must NOT overwrite valid backups with the corrupted text!
        let bak_count_before = backups.len();
        let recovered = storage.load_config();
        assert_eq!(recovered.sessions.len(), 9);
        assert_eq!(storage.list_backups().len(), bak_count_before);

        // RustyBox.json on disk is repaired back to valid JSON
        let repaired_on_disk = fs::read_to_string(storage.file_path()).unwrap();
        assert!(StorageManager::parse_config_str(&repaired_on_disk).is_some());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_prune_backups_keeps_latest_per_day_for_5_most_recent_days() {
        use chrono::{Local, TimeZone};

        let base = std::env::temp_dir()
            .join(format!("storage_daily_backup_test_{}", uuid::Uuid::new_v4()));
        let data_dir = base.join("data");
        fs::create_dir_all(&data_dir).unwrap();
        let storage = StorageManager::with_data_dir(data_dir.clone());

        // Create 7 daily YYYY-MM-DD backups (2026-12-14 through 2026-12-20)
        for day in 14..=20 {
            let name = format!("RustyBox.json.2026-12-{:02}", day);
            fs::write(data_dir.join(name), format!("{{\"day\": {}}}", day)).unwrap();
        }

        // Also add legacy unix-timestamp backups on 2026-12-20 (should be superseded by YYYY-MM-DD)
        // and on 2026-12-13 (older than 5 days, should be pruned).
        let legacy_today = Local
            .from_local_datetime(
                &chrono::NaiveDate::from_ymd_opt(2026, 12, 20)
                    .unwrap()
                    .and_hms_opt(12, 0, 0)
                    .unwrap(),
            )
            .earliest()
            .unwrap()
            .timestamp() as u64;
        fs::write(
            data_dir.join(format!("RustyBox.json.{}", legacy_today)),
            "{\"legacy\": \"today\"}",
        )
        .unwrap();

        let legacy_old = Local
            .from_local_datetime(
                &chrono::NaiveDate::from_ymd_opt(2026, 12, 13)
                    .unwrap()
                    .and_hms_opt(12, 0, 0)
                    .unwrap(),
            )
            .earliest()
            .unwrap()
            .timestamp() as u64;
        fs::write(
            data_dir.join(format!("RustyBox.json.{}", legacy_old)),
            "{\"legacy\": \"old\"}",
        )
        .unwrap();

        storage.prune_backups(MAX_BACKUP_FILES);

        let remaining = storage.list_backups();
        let remaining_names: Vec<String> = remaining
            .iter()
            .map(|b| b.path.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(
            remaining_names,
            vec![
                "RustyBox.json.2026-12-20",
                "RustyBox.json.2026-12-19",
                "RustyBox.json.2026-12-18",
                "RustyBox.json.2026-12-17",
                "RustyBox.json.2026-12-16",
            ]
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_credentials_load_save() {
        let base = std::env::temp_dir()
            .join(format!("cred_unit_test_{}", uuid::Uuid::new_v4()));
        let storage = StorageManager::with_data_dir(base.clone());
        let creds = vec![
            Credential {
                name: "Vultr Trial".into(),
                username: "root".into(),
                password: "mR@6x?U(P$,hQ8RA".into(),
            }
        ];
        storage.save_credentials(&creds).unwrap();
        let loaded = storage.load_credentials();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].name, "Vultr Trial");
        assert_eq!(loaded[0].username, "root");
        assert_eq!(loaded[0].password, "mR@6x?U(P$,hQ8RA");
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn test_vault_encrypts_passwords_on_disk() {
        let base = std::env::temp_dir()
            .join(format!("vault_unit_test_{}", uuid::Uuid::new_v4()));
        let mut storage = StorageManager::with_data_dir(base.join("data"));
        let mut cfg = storage.load_config();
        cfg.sessions[1].password = Some("S3cret-Pass!".into());
        cfg.sessions[1].save_password = true;

        // Without key: plaintext is preserved so user credentials are not lost
        storage.save_config(&cfg).unwrap();
        let on_disk = fs::read_to_string(storage.file_path()).unwrap();
        assert!(on_disk.contains("S3cret-Pass!"));

        // With key: file contains only enc:v1 and no plaintext
        let (meta, key) = create_vault("master-1").unwrap();
        cfg.vault = Some(meta.clone());
        storage.set_vault_key(Some(key));
        storage.save_config(&cfg).unwrap();
        let on_disk = fs::read_to_string(storage.file_path()).unwrap();
        assert!(!on_disk.contains("S3cret-Pass!"));
        assert!(on_disk.contains("enc:v1:"));

        // Reload + unlock: wrong password fails, right one decrypts
        let loaded = storage.load_config();
        let enc = loaded.sessions[1].password.clone().unwrap();
        assert!(is_encrypted(&enc));
        assert!(unlock_vault(loaded.vault.as_ref().unwrap(), "wrong").is_err());
        let k2 = unlock_vault(loaded.vault.as_ref().unwrap(), "master-1").unwrap();
        assert_eq!(decrypt_str(&k2, &enc).unwrap(), "S3cret-Pass!");

        // Random nonce: same plaintext encrypts differently
        assert_ne!(encrypt_str(&k2, "x").unwrap(), encrypt_str(&k2, "x").unwrap());

        // Locked (no key) save keeps encrypted values intact
        let mut locked = StorageManager::with_data_dir(base.join("data"));
        locked.set_vault_key(None);
        locked.save_config(&loaded).unwrap();
        let again = locked.load_config();
        assert_eq!(again.sessions[1].password.as_deref(), Some(enc.as_str()));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_master_vault_credentials_and_sessions_disk_flow() {
        let base = std::env::temp_dir()
            .join(format!("master_vault_flow_{}", uuid::Uuid::new_v4()));
        let mut storage = StorageManager::with_data_dir(base.join("data"));
        let mut cfg = storage.load_config();

        // 1. Setup plaintext credentials & sessions
        cfg.credentials.push(Credential {
            name: "Vultr Trial".into(),
            username: "root".into(),
            password: "mR@6x?U(P$,hQ8RA".into(),
        });
        cfg.sessions[0].password = Some("MySuperSecret123!".into());
        cfg.sessions[0].save_password = true;

        // Plaintext save: both passwords visible in JSON on disk
        storage.save_config(&cfg).unwrap();
        let json_plain = fs::read_to_string(storage.file_path()).unwrap();
        assert!(json_plain.contains("mR@6x?U(P$,hQ8RA"));
        assert!(json_plain.contains("MySuperSecret123!"));
        assert!(json_plain.contains("\"vault\": null"));

        // 2. Enable Master Password Vault
        let (meta, key) = create_vault("LongSecretKey2026!").unwrap();
        cfg.vault = Some(meta);
        storage.set_vault_key(Some(key));
        storage.save_config(&cfg).unwrap();

        // 3. Verify JSON on disk is 100% encrypted
        let json_enc = fs::read_to_string(storage.file_path()).unwrap();
        assert!(!json_enc.contains("mR@6x?U(P$,hQ8RA"), "Plaintext credential leaked to disk!");
        assert!(!json_enc.contains("MySuperSecret123!"), "Plaintext session password leaked to disk!");
        assert!(json_enc.contains("enc:v1:"));
        assert!(json_enc.contains("\"salt\":"));
        assert!(json_enc.contains("\"check\":"));

        // 4. Simulate app restart (locked state)
        let mut restarted_storage = StorageManager::with_data_dir(base.join("data"));
        assert!(!restarted_storage.is_vault_unlocked());
        let loaded_locked = restarted_storage.load_config();
        assert!(loaded_locked.vault.is_some());
        assert!(is_encrypted(&loaded_locked.credentials[0].password));
        assert!(is_encrypted(loaded_locked.sessions[0].password.as_ref().unwrap()));

        // 5. Unlock vault with correct master password
        let unlocked_key = unlock_vault(loaded_locked.vault.as_ref().unwrap(), "LongSecretKey2026!").unwrap();
        restarted_storage.set_vault_key(Some(unlocked_key));
        assert!(restarted_storage.is_vault_unlocked());

        // Decrypt in memory
        let cred_dec = decrypt_str(&unlocked_key, &loaded_locked.credentials[0].password).unwrap();
        let sess_dec = decrypt_str(&unlocked_key, loaded_locked.sessions[0].password.as_ref().unwrap()).unwrap();
        assert_eq!(cred_dec, "mR@6x?U(P$,hQ8RA");
        assert_eq!(sess_dec, "MySuperSecret123!");

        // 6. Disable/Remove Master Password (store plaintext)
        let mut unlocked_cfg = loaded_locked.clone();
        unlocked_cfg.vault = None;
        unlocked_cfg.credentials[0].password = cred_dec;
        unlocked_cfg.sessions[0].password = Some(sess_dec);
        restarted_storage.set_vault_key(None);
        restarted_storage.save_config(&unlocked_cfg).unwrap();

        let json_reverted = fs::read_to_string(restarted_storage.file_path()).unwrap();
        assert!(json_reverted.contains("mR@6x?U(P$,hQ8RA"));
        assert!(json_reverted.contains("MySuperSecret123!"));
        assert!(json_reverted.contains("\"vault\": null"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_ui_scale_and_preferences_persistence() {
        let base = std::env::temp_dir().join(format!("test_prefs_{}", uuid::Uuid::new_v4()));
        let storage = StorageManager::with_data_dir(base.join("data"));

        // Default ui_scale should be 1.0
        let cfg = storage.load_config();
        assert_eq!(cfg.ui_scale, 1.0);
        assert_eq!(cfg.font_size, 14.0);
        assert_eq!(cfg.terminal_font_family, "noto_sans_mono");

        // Update preferences
        storage.save_preferences(1.25, 16.0, "ubuntu_mono", "Dracula", false, false).unwrap();
        storage.save_quick_macros(&[("my_top".into(), "htop -d 5\n".into())]).unwrap();
        storage.save_password_settings(2, true).unwrap();
        storage.save_sftp_preferences(false, false).unwrap();

        let loaded = storage.load_config();
        assert_eq!(loaded.ui_scale, 1.25);
        assert_eq!(loaded.font_size, 16.0);
        assert_eq!(loaded.terminal_font_family, "ubuntu_mono");
        assert_eq!(loaded.theme_name, "Dracula");
        assert!(!loaded.paste_protection_enabled);
        assert!(!loaded.copy_on_select);
        assert_eq!(loaded.quick_macros, vec![("my_top".into(), "htop -d 5\n".into())]);
        assert_eq!(loaded.password_save_mode, 2);
        assert!(loaded.save_key_passphrases);
        assert!(!loaded.remote_monitoring_enabled);
        assert!(!loaded.follow_terminal_folder);

        // Test bookmarks and logging persistence
        storage.save_sftp_bookmarks(&["/var/www/html".into(), "/etc/nginx".into()]).unwrap();
        storage.save_logging_settings(true, "D:\\RustyBoxLogs").unwrap();
        let updated = storage.load_config();
        assert_eq!(updated.sftp_bookmarks, vec!["/var/www/html", "/etc/nginx"]);
        assert!(updated.auto_log_sessions);
        assert_eq!(updated.default_log_directory, "D:\\RustyBoxLogs");

        let _ = fs::remove_dir_all(&base);
    }
}
