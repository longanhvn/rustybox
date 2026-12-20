use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

use super::FileEntry;

pub const OS_SAFETY_BUFFER_BYTES: u64 = 1024 * 1024 * 1024; // 1 GB reserve for OS safety

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[derive(Default)]
pub enum RemoteOsKind {
    #[default]
    Posix,
    Windows,
}


#[derive(Clone, Debug, PartialEq)]
pub struct SftpTargetConfig {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: Option<String>,
    pub key_path: Option<String>,
    pub sudo_mode: bool,
    pub sudo_password: Option<String>,
}

#[derive(Debug)]
pub enum SftpCommand {
    Connect(SftpTargetConfig),
    ForceReconnect(SftpTargetConfig),
    Disconnect,
    ListDir(String),
    ReadFile(String),
    WriteFile(String, String),
    CreateDir(String),
    CreateFile(String),
    Delete(String, bool), // (remote_path, is_dir)
    DeleteMany(Vec<(String, bool)>),
    Rename(String, String), // (old_path, new_path)
    Chmod(String, u32),
    Upload(PathBuf, String),   // (local_path, remote_path)
    Download(String, PathBuf), // (remote_path, local_path)
    CancelTransfer,
    FetchTelemetry,
    SetSudoMode {
        enabled: bool,
        password: Option<String>,
    },
}

#[derive(Clone, Debug)]
pub struct TransferProgressInfo {
    pub file_name: String,
    pub is_upload: bool,
    pub transferred_bytes: u64,
    pub total_bytes: u64,
    pub bytes_per_sec: f64,
    pub percent: f32,
}

#[derive(Debug)]
pub enum SftpEvent {
    Connected {
        initial_dir: String,
        remote_os: RemoteOsKind,
    },
    ConnectionFailed(String),
    DirListed {
        dir: String,
        entries: Vec<FileEntry>,
    },
    FileRead {
        path: String,
        content: String,
    },
    FileWritten,
    TransferProgress(TransferProgressInfo),
    TransferFinished(String),
    OperationSuccess(String),
    OperationError(String),
    DiskUsage {
        used: u64,
        total: u64,
        pct: f32,
    },
    Telemetry(crate::telemetry::RemoteSystemMetrics),
}

pub struct RemoteSftpClient {
    cmd_tx: Sender<SftpCommand>,
    event_rx: Receiver<SftpEvent>,
    pub cancel_flag: Arc<AtomicBool>,
    telemetry_in_flight: Arc<AtomicBool>,
    pub active_target: Option<String>,
    pub is_connected: bool,
    pub is_busy: bool,
}

impl Default for RemoteSftpClient {
    fn default() -> Self {
        Self::new()
    }
}

impl RemoteSftpClient {
    pub fn new() -> Self {
        let (cmd_tx, cmd_rx) = channel::<SftpCommand>();
        let (event_tx, event_rx) = channel::<SftpEvent>();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_flag_worker = Arc::clone(&cancel_flag);
        let telemetry_in_flight = Arc::new(AtomicBool::new(false));
        let telemetry_in_flight_worker = Arc::clone(&telemetry_in_flight);

        thread::Builder::new()
            .name("rustybox-sftp-worker".to_string())
            .spawn(move || {
                run_sftp_worker(cmd_rx, event_tx, cancel_flag_worker, telemetry_in_flight_worker);
            })
            .expect("Failed to spawn SFTP worker thread");

        Self {
            cmd_tx,
            event_rx,
            cancel_flag,
            telemetry_in_flight,
            active_target: None,
            is_connected: false,
            is_busy: false,
        }
    }

    #[cfg(test)]
    pub fn new_mock(cmd_tx: Sender<SftpCommand>, event_rx: Receiver<SftpEvent>) -> Self {
        Self {
            cmd_tx,
            event_rx,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            telemetry_in_flight: Arc::new(AtomicBool::new(false)),
            active_target: None,
            is_connected: true,
            is_busy: false,
        }
    }

    pub fn cancel_transfer(&mut self) {
        self.cancel_flag.store(true, Ordering::SeqCst);
        let _ = self.cmd_tx.send(SftpCommand::CancelTransfer);
    }

    pub fn connect(&mut self, config: SftpTargetConfig) {
        self.is_busy = true;
        self.active_target = Some(format!("{}@{}:{}", config.user, config.host, config.port));
        let _ = self.cmd_tx.send(SftpCommand::Connect(config));
    }

    pub fn force_reconnect(&mut self, config: SftpTargetConfig) {
        self.is_busy = true;
        self.is_connected = false;
        self.active_target = Some(format!("{}@{}:{}", config.user, config.host, config.port));
        let _ = self.cmd_tx.send(SftpCommand::ForceReconnect(config));
    }

    pub fn disconnect(&mut self) {
        self.is_connected = false;
        self.is_busy = false;
        self.active_target = None;
        let _ = self.cmd_tx.send(SftpCommand::Disconnect);
    }

    pub fn list_dir(&mut self, path: &str) {
        self.is_busy = true;
        let _ = self.cmd_tx.send(SftpCommand::ListDir(path.to_string()));
    }

    pub fn read_file(&mut self, path: &str) {
        self.is_busy = true;
        let _ = self.cmd_tx.send(SftpCommand::ReadFile(path.to_string()));
    }

    pub fn write_file(&mut self, path: &str, content: &str) {
        self.is_busy = true;
        let _ = self.cmd_tx.send(SftpCommand::WriteFile(path.to_string(), content.to_string()));
    }

    pub fn create_dir(&mut self, path: &str) {
        self.is_busy = true;
        let _ = self.cmd_tx.send(SftpCommand::CreateDir(path.to_string()));
    }

    pub fn create_file(&mut self, path: &str) {
        self.is_busy = true;
        let _ = self.cmd_tx.send(SftpCommand::CreateFile(path.to_string()));
    }

    pub fn delete(&mut self, path: &str, is_dir: bool) {
        self.is_busy = true;
        let _ = self.cmd_tx.send(SftpCommand::Delete(path.to_string(), is_dir));
    }

    pub fn delete_many(&mut self, items: Vec<(String, bool)>) {
        self.is_busy = true;
        let _ = self.cmd_tx.send(SftpCommand::DeleteMany(items));
    }

    pub fn rename(&mut self, from_path: String, to_path: String) {
        self.is_busy = true;
        let _ = self.cmd_tx.send(SftpCommand::Rename(from_path, to_path));
    }

    pub fn chmod(&mut self, path: &str, mode: u32) {
        self.is_busy = true;
        let _ = self.cmd_tx.send(SftpCommand::Chmod(path.to_string(), mode));
    }

    pub fn upload(&mut self, local_path: PathBuf, remote_path: String) {
        self.is_busy = true;
        let _ = self.cmd_tx.send(SftpCommand::Upload(local_path, remote_path));
    }

    pub fn download(&mut self, remote_path: String, local_path: PathBuf) {
        self.is_busy = true;
        let _ = self.cmd_tx.send(SftpCommand::Download(remote_path, local_path));
    }

    pub fn fetch_telemetry(&mut self) {
        // Prevent unbounded queue pile-ups over multi-hour runs if a remote server lags or stalls
        if self.is_busy || self.telemetry_in_flight.swap(true, Ordering::AcqRel) {
            return;
        }
        if self.cmd_tx.send(SftpCommand::FetchTelemetry).is_err() {
            self.telemetry_in_flight.store(false, Ordering::Release);
        }
    }

    pub fn set_sudo_mode(&mut self, enabled: bool, password: Option<String>) {
        let _ = self.cmd_tx.send(SftpCommand::SetSudoMode { enabled, password });
    }

    pub fn try_recv(&self) -> Option<SftpEvent> {
        self.event_rx.try_recv().ok()
    }

    pub fn try_recv_result(&self) -> Result<SftpEvent, std::sync::mpsc::TryRecvError> {
        self.event_rx.try_recv()
    }
}

pub fn is_fatal_ssh_error(err: &str) -> bool {
    let lower = err.to_lowercase();
    err.contains("Session(-43)")
        || err.contains("Session(-37)")
        || err.contains("FXP_OPEN")
        || lower.contains("unable to send")
        || lower.contains("broken pipe")
        || lower.contains("connection reset")
        || lower.contains("socket disconnect")
        || lower.contains("channel closed")
        || lower.contains("not connected")
        || lower.contains("transport read")
}

type ActiveSftpSession = (
    ssh2::Session,
    ssh2::Sftp,
    SftpTargetConfig,
    HashMap<u32, String>,
    HashMap<u32, String>,
    RemoteOsKind,
);

fn connect_and_emit(
    cfg: &SftpTargetConfig,
    event_tx: &Sender<SftpEvent>,
    current_sess: &mut Option<ActiveSftpSession>,
    last_net_sample: &mut Option<(u64, u64, Instant)>,
) {
    *current_sess = None;
    match connect_sftp(cfg) {
        Ok((sess, sftp)) => {
            // Detect remote OS and resolve initial dir via realpath(".")
            let (remote_os, valid_dir) = match sftp.realpath(Path::new(".")) {
                Ok(real_p) => {
                    let p_str = real_p.to_string_lossy();
                    let norm = p_str.replace('\\', "/");
                    let is_win = (norm.len() >= 2 && norm.as_bytes()[1] == b':')
                        || (norm.starts_with('/') && norm.len() >= 3 && norm.as_bytes()[2] == b':');
                    if is_win {
                        let win_dir = if norm.starts_with('/') && norm.len() >= 3 && norm.as_bytes()[2] == b':' {
                            norm[1..].to_string()
                        } else {
                            norm
                        };
                        (RemoteOsKind::Windows, win_dir)
                    } else {
                        (RemoteOsKind::Posix, norm)
                    }
                }
                Err(_) => {
                    let initial_dir = if cfg.user == "root" {
                        "/root".to_string()
                    } else {
                        format!("/home/{}", cfg.user)
                    };
                    let v = if sftp.stat(Path::new(&initial_dir)).is_ok() {
                        initial_dir
                    } else if sftp.stat(Path::new("/")).is_ok() {
                        "/".to_string()
                    } else {
                        "C:/".to_string()
                    };
                    let os = if v.starts_with('/') { RemoteOsKind::Posix } else { RemoteOsKind::Windows };
                    (os, v)
                }
            };

            let _ = event_tx.send(SftpEvent::Connected {
                initial_dir: valid_dir.clone(),
                remote_os,
            });

            // Cache remote user and group mappings from /etc/passwd and /etc/group
            let (users, groups) = load_remote_id_cache(&sftp, &cfg.user);

            // Automatically fetch directory entries for the initial dir
            if let Ok(entries) = read_sftp_dir(&sftp, &valid_dir, &cfg.user, &users, &groups) {
                let _ = event_tx.send(SftpEvent::DirListed {
                    dir: valid_dir.clone(),
                    entries,
                });
            }

            // Also fetch remote disk stats
            if let Ok((used, total, pct)) = fetch_remote_disk(&sess, &valid_dir) {
                let _ = event_tx.send(SftpEvent::DiskUsage { used, total, pct });
            }

            // Also immediately fetch initial telemetry probe
            if let Ok(raw) = execute_remote_cmd(&sess, crate::telemetry::TELEMETRY_PROBE_CMD) {
                let (metrics, next_sample) = crate::telemetry::parse_remote_telemetry_output(&raw, *last_net_sample);
                *last_net_sample = next_sample;
                let _ = event_tx.send(SftpEvent::Telemetry(metrics));
            }

            *current_sess = Some((sess, sftp, cfg.clone(), users, groups, remote_os));
        }
        Err(e) => {
            let _ = event_tx.send(SftpEvent::ConnectionFailed(e));
        }
    }
}

fn run_sftp_worker(
    cmd_rx: Receiver<SftpCommand>,
    event_tx: Sender<SftpEvent>,
    cancel_flag: Arc<AtomicBool>,
    telemetry_in_flight: Arc<AtomicBool>,
) {
    let mut current_sess: Option<ActiveSftpSession> = None;
    let mut last_net_sample: Option<(u64, u64, Instant)> = None;

    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            SftpCommand::CancelTransfer => {
                cancel_flag.store(true, Ordering::SeqCst);
            }

            SftpCommand::Connect(cfg) => {
                // If already connected to the same config AND channel is actually healthy, keep it
                let is_alive = if let Some((_, ref sftp, ref active_cfg, _, _, _)) = current_sess {
                    *active_cfg == cfg && sftp.stat(Path::new(".")).is_ok()
                } else {
                    false
                };

                if is_alive
                    && let Some((_, _, _, _, _, active_os)) = current_sess {
                        let _ = event_tx.send(SftpEvent::Connected {
                            initial_dir: if cfg.user == "root" { "/root".into() } else { format!("/home/{}", cfg.user) },
                            remote_os: active_os,
                        });
                        continue;
                    }

                connect_and_emit(&cfg, &event_tx, &mut current_sess, &mut last_net_sample);
            }

            SftpCommand::ForceReconnect(cfg) => {
                connect_and_emit(&cfg, &event_tx, &mut current_sess, &mut last_net_sample);
            }

            SftpCommand::Disconnect => {
                current_sess = None;
                last_net_sample = None;
            }

            SftpCommand::ListDir(dir_path) => {
                let clean_dir = dir_path.replace('\\', "/");
                if let Some((ref sess, ref sftp, ref cfg, ref users, ref groups, ..)) = current_sess {
                    let mut list_res = read_sftp_dir(sftp, &clean_dir, &cfg.user, users, groups);
                    if list_res.is_err() && cfg.sudo_mode {
                        // Fallback to elevated sudo directory read
                        if let Ok(sudo_entries) = read_sudo_dir(sess, &clean_dir, cfg.sudo_password.as_deref().or(cfg.password.as_deref())) {
                            list_res = Ok(sudo_entries);
                        }
                    }
                    match list_res {
                        Ok(entries) => {
                            let _ = event_tx.send(SftpEvent::DirListed {
                                dir: clean_dir.clone(),
                                entries,
                            });
                            if let Ok((used, total, pct)) = fetch_remote_disk(sess, &clean_dir) {
                                let _ = event_tx.send(SftpEvent::DiskUsage { used, total, pct });
                            }
                        }
                        Err(e) => {
                            if is_fatal_ssh_error(&e) {
                                current_sess = None;
                                let _ = event_tx.send(SftpEvent::ConnectionFailed(format!("SFTP connection lost (server rebooted or disconnected): {}", e)));
                            } else {
                                let _ = event_tx.send(SftpEvent::OperationError(format!("Read dir error: {}", e)));
                            }
                        }
                    }
                } else {
                    let _ = event_tx.send(SftpEvent::OperationError("SFTP session is not connected".into()));
                }
            }

            SftpCommand::ReadFile(remote_path) => {
                let clean_remote = remote_path.replace('\\', "/");
                if let Some((ref sess, ref sftp, ref cfg, ..)) = current_sess {
                    const MAX_EDITOR_BYTES: u64 = 2 * 1024 * 1024;
                    let p = Path::new(&clean_remote);
                    let file_name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| clean_remote.clone());
                    if let Some(ext) = p.extension().and_then(|e| e.to_str())
                        && crate::editor::syntax::is_known_binary_extension(ext) {
                            let _ = event_tx.send(SftpEvent::OperationError(format!(
                                "⚠️ Cannot open binary/compressed file \"{}\". Quick Editor only supports text and code files.",
                                file_name
                            )));
                            continue;
                        }
                    let mut file_read_done = false;
                    if let Ok(stat) = sftp.stat(p) {
                        if stat.is_dir() {
                            let _ = event_tx.send(SftpEvent::OperationError("Cannot open directory in Quick Editor".into()));
                            continue;
                        }
                        if stat.size.unwrap_or(0) > MAX_EDITOR_BYTES {
                            let _ = event_tx.send(SftpEvent::OperationError(
                                "File is too large for Quick Editor (> 2 MB). Please download it instead.".into(),
                            ));
                            continue;
                        }
                    }
                    if let Ok(file) = sftp.open(p) {
                        let mut buf = Vec::new();
                        if file.take(MAX_EDITOR_BYTES + 1).read_to_end(&mut buf).is_ok() {
                            if buf.len() as u64 > MAX_EDITOR_BYTES {
                                let _ = event_tx.send(SftpEvent::OperationError(
                                    "File is too large for Quick Editor (> 2 MB). Please download it instead.".into(),
                                ));
                                continue;
                            }
                            if crate::editor::syntax::is_binary_buffer(&buf) {
                                let _ = event_tx.send(SftpEvent::OperationError(format!(
                                    "⚠️ Cannot open binary file \"{}\". Quick Editor only supports text and code files.",
                                    file_name
                                )));
                                continue;
                            }
                            let content = match String::from_utf8(buf) {
                                Ok(s) => s,
                                Err(_) => {
                                    let _ = event_tx.send(SftpEvent::OperationError(format!(
                                        "⚠️ Cannot open \"{}\": File contains non-UTF-8 characters or binary data.",
                                        file_name
                                    )));
                                    continue;
                                }
                            };
                            let _ = event_tx.send(SftpEvent::FileRead {
                                path: clean_remote.clone(),
                                content,
                            });
                            file_read_done = true;
                        }
                    }
                    if !file_read_done {
                        if cfg.sudo_mode {
                            // Try sudo base64 read
                            match read_sudo_file_base64(sess, &clean_remote, cfg.sudo_password.as_deref().or(cfg.password.as_deref())) {
                                Ok(content) => {
                                    let _ = event_tx.send(SftpEvent::FileRead {
                                        path: clean_remote,
                                        content,
                                    });
                                }
                                Err(e) => {
                                    let _ = event_tx.send(SftpEvent::OperationError(format!("Cannot open remote file (sudo): {}", e)));
                                }
                            }
                        } else {
                            let _ = event_tx.send(SftpEvent::OperationError("Cannot open remote file: Permission denied or I/O error".to_string()));
                        }
                    }
                }
            }

            SftpCommand::WriteFile(remote_path, content) => {
                let clean_remote = remote_path.replace('\\', "/");
                if let Some((ref sess, ref sftp, ref cfg, ..)) = current_sess {
                    let mut write_success = false;
                    if let Ok(mut file) = sftp.create(Path::new(&clean_remote))
                        && file.write_all(content.as_bytes()).is_ok()
                        && file.flush().is_ok()
                    {
                        write_success = true;
                        let _ = event_tx.send(SftpEvent::FileWritten);
                    }
                    if !write_success {
                        if cfg.sudo_mode {
                            match write_sudo_file_base64(sess, &clean_remote, &content, cfg.sudo_password.as_deref().or(cfg.password.as_deref())) {
                                Ok(_) => {
                                    let _ = event_tx.send(SftpEvent::FileWritten);
                                }
                                Err(e) => {
                                    let _ = event_tx.send(SftpEvent::OperationError(format!("Write remote file failed (sudo): {}", e)));
                                }
                            }
                        } else {
                            let _ = event_tx.send(SftpEvent::OperationError("Create/write remote file failed: Permission denied".to_string()));
                        }
                    }
                }
            }

            SftpCommand::CreateDir(remote_path) => {
                let clean_remote = remote_path.replace('\\', "/");
                if let Some((ref sess, ref sftp, ref cfg, ..)) = current_sess {
                    match sftp.mkdir(Path::new(&clean_remote), 0o755) {
                        Ok(_) => {
                            let _ = event_tx.send(SftpEvent::OperationSuccess("Folder created on VPS".into()));
                        }
                        Err(e) => {
                            if cfg.sudo_mode {
                                let mkdir_cmd = format!("mkdir -p -- '{}'", clean_remote.replace('\'', "'\\''"));
                                match execute_sudo_cmd(sess, &mkdir_cmd, cfg.sudo_password.as_deref().or(cfg.password.as_deref())) {
                                    Ok(_) => {
                                        let _ = event_tx.send(SftpEvent::OperationSuccess("Folder created on VPS (sudo)".into()));
                                    }
                                    Err(err) => {
                                        let _ = event_tx.send(SftpEvent::OperationError(format!("Mkdir failed (sudo): {}", err)));
                                    }
                                }
                            } else {
                                let _ = event_tx.send(SftpEvent::OperationError(format!("Mkdir failed: {}", e)));
                            }
                        }
                    }
                }
            }

            SftpCommand::CreateFile(remote_path) => {
                let clean_remote = remote_path.replace('\\', "/");
                if let Some((ref sess, ref sftp, ref cfg, ..)) = current_sess {
                    if sftp.stat(Path::new(&clean_remote)).is_ok() {
                        let _ = event_tx.send(SftpEvent::OperationError("File already exists".into()));
                        continue;
                    }
                    match sftp.create(Path::new(&clean_remote)) {
                        Ok(_) => {
                            let _ = event_tx.send(SftpEvent::OperationSuccess("File created on VPS".into()));
                        }
                        Err(e) => {
                            if cfg.sudo_mode {
                                let touch_cmd = format!("touch -- '{}'", clean_remote.replace('\'', "'\\''"));
                                match execute_sudo_cmd(sess, &touch_cmd, cfg.sudo_password.as_deref().or(cfg.password.as_deref())) {
                                    Ok(_) => {
                                        let _ = event_tx.send(SftpEvent::OperationSuccess("File created on VPS (sudo)".into()));
                                    }
                                    Err(err) => {
                                        let _ = event_tx.send(SftpEvent::OperationError(format!("Touch failed (sudo): {}", err)));
                                    }
                                }
                            } else {
                                let _ = event_tx.send(SftpEvent::OperationError(format!("Touch failed: {}", e)));
                            }
                        }
                    }
                }
            }

            SftpCommand::Delete(remote_path, is_dir) => {
                let clean_remote = remote_path.replace('\\', "/");
                if let Some((ref sess, ref sftp, ref cfg, ..)) = current_sess {
                    if is_unsafe_delete_path(&clean_remote) {
                        let _ = event_tx.send(SftpEvent::OperationError("Refusing to delete root or invalid path".into()));
                        continue;
                    }
                    if cfg.sudo_mode {
                        let rm_cmd = format!("rm -rf -- '{}'", clean_remote.replace('\'', "'\\''"));
                        match execute_sudo_cmd(sess, &rm_cmd, cfg.sudo_password.as_deref().or(cfg.password.as_deref())) {
                            Ok(_) => {
                                let _ = event_tx.send(SftpEvent::OperationSuccess("Deleted on VPS (sudo)".into()));
                            }
                            Err(err) => {
                                let _ = event_tx.send(SftpEvent::OperationError(format!("Delete failed (sudo): {}", err)));
                            }
                        }
                    } else {
                        let p = Path::new(&clean_remote);
                        let res: Result<(), String> = if is_dir {
                            remove_sftp_dir_recursive(sftp, p, 0)
                        } else {
                            sftp.unlink(p).map_err(|e| e.to_string())
                        };
                        match res {
                            Ok(_) => {
                                let _ = event_tx.send(SftpEvent::OperationSuccess("Deleted on VPS".into()));
                            }
                            Err(e) => {
                                let _ = event_tx.send(SftpEvent::OperationError(format!("Delete failed: {}", e)));
                            }
                        }
                    }
                }
            }

            SftpCommand::DeleteMany(items) => {
                if let Some((ref sess, ref sftp, ref cfg, ..)) = current_sess {
                    if items.is_empty() {
                        continue;
                    }
                    if cfg.sudo_mode {
                        let mut all_succeeded = true;
                        let mut last_err = String::new();
                        for chunk in items.chunks(50) {
                            let mut args = String::new();
                            for (p_str, _) in chunk {
                                let clean = p_str.replace('\\', "/");
                                if is_unsafe_delete_path(&clean) {
                                    continue;
                                }
                                args.push_str(&format!(" '{}'", clean.replace('\'', "'\\''")));
                            }
                            if args.is_empty() {
                                continue;
                            }
                            let rm_cmd = format!("rm -rf --{}", args);
                            if let Err(err) = execute_sudo_cmd(sess, &rm_cmd, cfg.sudo_password.as_deref().or(cfg.password.as_deref())) {
                                all_succeeded = false;
                                last_err = err;
                                break;
                            }
                        }
                        if all_succeeded {
                            let _ = event_tx.send(SftpEvent::OperationSuccess(format!("Deleted {} items on VPS (sudo)", items.len())));
                        } else {
                            let _ = event_tx.send(SftpEvent::OperationError(format!("Delete batch failed (sudo): {}", last_err)));
                        }
                    } else {
                        let mut deleted_count = 0;
                        let mut last_err = String::new();
                        for (p_str, is_dir) in &items {
                            let clean = p_str.replace('\\', "/");
                            if is_unsafe_delete_path(&clean) {
                                last_err = "Refusing to delete root or invalid path".to_string();
                                continue;
                            }
                            let p = Path::new(&clean);
                            let res = if *is_dir {
                                remove_sftp_dir_recursive(sftp, p, 0)
                            } else {
                                sftp.unlink(p).map_err(|e| e.to_string())
                            };
                            match res {
                                Ok(_) => deleted_count += 1,
                                Err(e) => {
                                    last_err = e;
                                }
                            }
                        }
                        if deleted_count == items.len() {
                            let _ = event_tx.send(SftpEvent::OperationSuccess(format!("Deleted {} items on VPS", deleted_count)));
                        } else if deleted_count > 0 {
                            let _ = event_tx.send(SftpEvent::OperationSuccess(format!("Deleted {}/{} items (some failed: {})", deleted_count, items.len(), last_err)));
                        } else {
                            let _ = event_tx.send(SftpEvent::OperationError(format!("Delete batch failed: {}", last_err)));
                        }
                    }
                }
            }

            SftpCommand::Rename(from_path, to_path) => {
                let clean_from = from_path.replace('\\', "/");
                let clean_to = to_path.replace('\\', "/");
                if let Some((ref sess, ref sftp, ref cfg, ..)) = current_sess {
                    let from = Path::new(&clean_from);
                    let to = Path::new(&clean_to);
                    match sftp.rename(from, to, None) {
                        Ok(_) => {
                            let _ = event_tx.send(SftpEvent::OperationSuccess("Renamed on VPS".into()));
                        }
                        Err(e) => {
                            if cfg.sudo_mode {
                                let mv_cmd = format!("mv -- '{}' '{}'", clean_from.replace('\'', "'\\''"), clean_to.replace('\'', "'\\''"));
                                match execute_sudo_cmd(sess, &mv_cmd, cfg.sudo_password.as_deref().or(cfg.password.as_deref())) {
                                    Ok(_) => {
                                        let _ = event_tx.send(SftpEvent::OperationSuccess("Renamed on VPS (sudo)".into()));
                                    }
                                    Err(err) => {
                                        let _ = event_tx.send(SftpEvent::OperationError(format!("Rename failed (sudo): {}", err)));
                                    }
                                }
                            } else {
                                let _ = event_tx.send(SftpEvent::OperationError(format!("Rename failed: {}", e)));
                            }
                        }
                    }
                }
            }

            SftpCommand::Chmod(remote_path, mode) => {
                let clean_remote = remote_path.replace('\\', "/");
                if let Some((ref sess, ref sftp, ref cfg, ..)) = current_sess {
                    let p = Path::new(&clean_remote);
                    let stat = ssh2::FileStat {
                        size: None,
                        uid: None,
                        gid: None,
                        perm: Some(mode),
                        atime: None,
                        mtime: None,
                    };
                    match sftp.setstat(p, stat) {
                        Ok(_) => {
                            let _ = event_tx.send(SftpEvent::OperationSuccess("Permissions updated on VPS".into()));
                        }
                        Err(e) => {
                            if cfg.sudo_mode {
                                let chmod_cmd = format!("chmod {:o} '{}'", mode, clean_remote.replace('\'', "'\\''"));
                                match execute_sudo_cmd(sess, &chmod_cmd, cfg.sudo_password.as_deref().or(cfg.password.as_deref())) {
                                    Ok(_) => {
                                        let _ = event_tx.send(SftpEvent::OperationSuccess("Permissions updated on VPS (sudo)".into()));
                                    }
                                    Err(err) => {
                                        let _ = event_tx.send(SftpEvent::OperationError(format!("Chmod failed (sudo): {}", err)));
                                    }
                                }
                            } else {
                                let _ = event_tx.send(SftpEvent::OperationError(format!("Chmod failed: {}", e)));
                            }
                        }
                    }
                }
            }

            SftpCommand::Upload(local_path, remote_path) => {
                cancel_flag.store(false, Ordering::SeqCst);
                if let Some((ref sess, ref sftp, ..)) = current_sess {
                    if local_path.is_dir() {
                        match upload_dir_recursive(sftp, &local_path, &remote_path, &cancel_flag, &event_tx) {
                            Ok(count) => {
                                let folder_name = local_path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "folder".to_string());
                                let _ = event_tx.send(SftpEvent::TransferFinished(format!("Uploaded folder '{}' ({} files) to VPS", folder_name, count)));
                            }
                            Err(e) => {
                                let _ = event_tx.send(SftpEvent::OperationError(e));
                            }
                        }
                        continue;
                    }

                    let total_bytes = match std::fs::metadata(&local_path) {
                        Ok(m) => m.len(),
                        Err(e) => {
                            let _ = event_tx.send(SftpEvent::OperationError(format!("Cannot read local file: {}", e)));
                            continue;
                        }
                    };

                    let file_name = local_path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| "file".to_string());

                    // Pre-check remote available disk space with 1 GB safety buffer
                    let remote_parent = Path::new(&remote_path)
                        .parent()
                        .and_then(|p| p.to_str())
                        .unwrap_or("/");
                    if let Ok((used, total, _)) = fetch_remote_disk(sess, remote_parent) {
                        let avail = total.saturating_sub(used);
                        let needed_with_reserve = total_bytes.saturating_add(OS_SAFETY_BUFFER_BYTES);
                        if avail < needed_with_reserve {
                            let avail_mb = avail as f64 / (1024.0 * 1024.0);
                            let needed_mb = total_bytes as f64 / (1024.0 * 1024.0);
                            let _ = event_tx.send(SftpEvent::OperationError(format!(
                                "Insufficient remote disk space! Need {:.1} MB + 1GB safety reserve, but only {:.1} MB available on VPS.",
                                needed_mb, avail_mb
                            )));
                            continue;
                        }
                    }

                    let remote_part = format!("{}.rustybox.part", remote_path);
                    match std::fs::File::open(&local_path) {
                        Ok(lf) => match sftp.create(Path::new(&remote_part)) {
                            Ok(mut rf) => {
                                let mut lf = std::io::BufReader::with_capacity(512 * 1024, lf);
                                let mut buffer = vec![0u8; 512 * 1024];
                                let mut transferred = 0u64;
                                let start_time = Instant::now();
                                let mut last_report = Instant::now();
                                let mut transfer_error = None;
                                let mut cancelled = false;

                                loop {
                                    if cancel_flag.load(Ordering::Relaxed) {
                                        cancelled = true;
                                        break;
                                    }

                                    let n = match lf.read(&mut buffer) {
                                        Ok(0) => break,
                                        Ok(n) => n,
                                        Err(e) => {
                                            transfer_error = Some(format!("Local read error: {}", e));
                                            break;
                                        }
                                    };

                                    if let Err(e) = rf.write_all(&buffer[..n]) {
                                        transfer_error = Some(format!("Remote write error: {}", e));
                                        break;
                                    }

                                    transferred += n as u64;

                                    if last_report.elapsed() >= Duration::from_millis(150) || transferred == total_bytes {
                                        last_report = Instant::now();
                                        let elapsed_sec = start_time.elapsed().as_secs_f64().max(0.001);
                                        let speed = transferred as f64 / elapsed_sec;
                                        let pct = if total_bytes > 0 {
                                            (transferred as f32 / total_bytes as f32) * 100.0
                                        } else {
                                            100.0
                                        };

                                        let _ = event_tx.send(SftpEvent::TransferProgress(TransferProgressInfo {
                                            file_name: file_name.clone(),
                                            is_upload: true,
                                            transferred_bytes: transferred,
                                            total_bytes,
                                            bytes_per_sec: speed,
                                            percent: pct,
                                        }));
                                    }
                                }

                                if cancelled {
                                    drop(rf);
                                    let _ = sftp.unlink(Path::new(&remote_part));
                                    let _ = event_tx.send(SftpEvent::TransferFinished("Upload cancelled by user.".into()));
                                } else if let Some(err) = transfer_error {
                                    drop(rf);
                                    let _ = sftp.unlink(Path::new(&remote_part));
                                    let _ = event_tx.send(SftpEvent::OperationError(err));
                                } else if let Err(e) = rf.flush() {
                                    drop(rf);
                                    let _ = sftp.unlink(Path::new(&remote_part));
                                    let _ = event_tx.send(SftpEvent::OperationError(format!("Remote flush error: {}", e)));
                                } else {
                                    drop(rf);
                                    let rename_res = sftp
                                        .rename(
                                            Path::new(&remote_part),
                                            Path::new(&remote_path),
                                            Some(ssh2::RenameFlags::OVERWRITE),
                                        )
                                        .or_else(|_| {
                                            let _ = sftp.unlink(Path::new(&remote_path));
                                            sftp.rename(Path::new(&remote_part), Path::new(&remote_path), None)
                                        });
                                    match rename_res {
                                        Ok(_) => {
                                            let _ = event_tx.send(SftpEvent::TransferFinished(format!("Uploaded '{}' to VPS", file_name)));
                                        }
                                        Err(e) => {
                                            let _ = sftp.unlink(Path::new(&remote_part));
                                            let _ = event_tx.send(SftpEvent::OperationError(format!("Remote rename error: {}", e)));
                                        }
                                    }
                                }
                            }
                            Err(e) => {
                                let _ = event_tx.send(SftpEvent::OperationError(format!("Cannot create remote file: {}", e)));
                            }
                        },
                        Err(e) => {
                            let _ = event_tx.send(SftpEvent::OperationError(format!("Cannot read local file: {}", e)));
                        }
                    }
                }
            }

            SftpCommand::Download(remote_path, local_path) => {
                cancel_flag.store(false, Ordering::SeqCst);
                if let Some((_, ref sftp, ..)) = current_sess {
                    let p = Path::new(&remote_path);
                    let stat = sftp.stat(p).ok();
                    let is_remote_dir = stat.as_ref().map(|s| s.is_dir()).unwrap_or(false);

                    if is_remote_dir {
                        match download_dir_recursive(sftp, p, &local_path, &cancel_flag, &event_tx) {
                            Ok(count) => {
                                let folder_name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "folder".to_string());
                                let _ = event_tx.send(SftpEvent::TransferFinished(format!("Downloaded folder '{}' ({} files)", folder_name, count)));
                            }
                            Err(e) => {
                                let _ = event_tx.send(SftpEvent::OperationError(e));
                            }
                        }
                        continue;
                    }

                    let total_bytes = stat.and_then(|s| s.size).unwrap_or(0);
                    let file_name = p
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| "file".to_string());

                    // Pre-check local available disk space with 1 GB safety buffer
                    let local_parent = local_path.parent().unwrap_or_else(|| Path::new("."));
                    if let Ok(avail) = get_local_available_space(local_parent) {
                        let needed_with_reserve = total_bytes.saturating_add(OS_SAFETY_BUFFER_BYTES);
                        if avail < needed_with_reserve {
                            let avail_mb = avail as f64 / (1024.0 * 1024.0);
                            let needed_mb = total_bytes as f64 / (1024.0 * 1024.0);
                            let _ = event_tx.send(SftpEvent::OperationError(format!(
                                "Insufficient local disk space! Need {:.1} MB + 1GB safety reserve, but only {:.1} MB free on disk.",
                                needed_mb, avail_mb
                            )));
                            continue;
                        }
                    }

                    let local_part = PathBuf::from(format!("{}.rustybox.part", local_path.display()));
                    match sftp.open(p) {
                        Ok(mut rf) => match std::fs::File::create(&local_part) {
                            Ok(lf) => {
                                let mut lf = std::io::BufWriter::with_capacity(512 * 1024, lf);
                                let mut buffer = vec![0u8; 512 * 1024];
                                let mut transferred = 0u64;
                                let start_time = Instant::now();
                                let mut last_report = Instant::now();
                                let mut transfer_error = None;
                                let mut cancelled = false;

                                loop {
                                    if cancel_flag.load(Ordering::Relaxed) {
                                        cancelled = true;
                                        break;
                                    }

                                    let n = match rf.read(&mut buffer) {
                                        Ok(0) => break,
                                        Ok(n) => n,
                                        Err(e) => {
                                            transfer_error = Some(format!("Remote read error: {}", e));
                                            break;
                                        }
                                    };

                                    if let Err(e) = lf.write_all(&buffer[..n]) {
                                        transfer_error = Some(format!("Local write error: {}", e));
                                        break;
                                    }

                                    transferred += n as u64;

                                    if last_report.elapsed() >= Duration::from_millis(150) || transferred == total_bytes {
                                        last_report = Instant::now();
                                        let elapsed_sec = start_time.elapsed().as_secs_f64().max(0.001);
                                        let speed = transferred as f64 / elapsed_sec;
                                        let pct = if total_bytes > 0 {
                                            (transferred as f32 / total_bytes as f32) * 100.0
                                        } else {
                                            100.0
                                        };

                                        let _ = event_tx.send(SftpEvent::TransferProgress(TransferProgressInfo {
                                            file_name: file_name.clone(),
                                            is_upload: false,
                                            transferred_bytes: transferred,
                                            total_bytes,
                                            bytes_per_sec: speed,
                                            percent: pct,
                                        }));
                                    }
                                }

                                if cancelled {
                                    drop(lf);
                                    let _ = std::fs::remove_file(&local_part);
                                    let _ = event_tx.send(SftpEvent::TransferFinished("Download cancelled by user.".into()));
                                } else if let Some(err) = transfer_error {
                                    drop(lf);
                                    let _ = std::fs::remove_file(&local_part);
                                    let _ = event_tx.send(SftpEvent::OperationError(err));
                                } else if let Err(e) = lf.flush() {
                                    drop(lf);
                                    let _ = std::fs::remove_file(&local_part);
                                    let _ = event_tx.send(SftpEvent::OperationError(format!("Local flush error: {}", e)));
                                } else {
                                    drop(lf);
                                    let rename_res = std::fs::rename(&local_part, &local_path).or_else(|e| {
                                        if local_path.exists() {
                                            let _ = std::fs::remove_file(&local_path);
                                            std::fs::rename(&local_part, &local_path)
                                        } else {
                                            Err(e)
                                        }
                                    });
                                    match rename_res {
                                        Ok(_) => {
                                            let _ = event_tx.send(SftpEvent::TransferFinished(format!("Downloaded to '{}'", local_path.display())));
                                        }
                                        Err(e) => {
                                            let _ = std::fs::remove_file(&local_part);
                                            let _ = event_tx.send(SftpEvent::OperationError(format!("Local rename error: {}", e)));
                                        }
                                    }
                                }
                            }
                            Err(e) => {
                                let _ = event_tx.send(SftpEvent::OperationError(format!("Cannot write local file: {}", e)));
                            }
                        },
                        Err(e) => {
                            let _ = event_tx.send(SftpEvent::OperationError(format!("Cannot open remote file: {}", e)));
                        }
                    }
                }
            }

            SftpCommand::FetchTelemetry => {
                if let Some((ref sess, ..)) = current_sess {
                    match execute_remote_cmd(sess, crate::telemetry::TELEMETRY_PROBE_CMD) {
                        Ok(raw) => {
                            let (metrics, next_sample) =
                                crate::telemetry::parse_remote_telemetry_output(&raw, last_net_sample);
                            last_net_sample = next_sample;
                            let _ = event_tx.send(SftpEvent::Telemetry(metrics));
                        }
                        Err(e) => {
                            if is_fatal_ssh_error(&e) {
                                current_sess = None;
                                let _ = event_tx.send(SftpEvent::ConnectionFailed(format!(
                                    "SFTP connection lost (server rebooted or disconnected): {}",
                                    e
                                )));
                            }
                        }
                    }
                }
                telemetry_in_flight.store(false, Ordering::Release);
            }

            SftpCommand::SetSudoMode { enabled, password } => {
                if let Some((_, _, ref mut cfg, ..)) = current_sess {
                    cfg.sudo_mode = enabled;
                    if password.is_some() {
                        cfg.sudo_password = password;
                    }
                    let _ = event_tx.send(SftpEvent::OperationSuccess(if enabled {
                        "🛡️ Sudo SFTP Mode activated".to_string()
                    } else {
                        "Sudo SFTP Mode deactivated".to_string()
                    }));
                }
            }
        }
        crate::request_ui_repaint();
    }
}

fn upload_dir_recursive(
    sftp: &ssh2::Sftp,
    local_dir: &Path,
    remote_base: &str,
    cancel_flag: &Arc<AtomicBool>,
    event_tx: &Sender<SftpEvent>,
) -> Result<usize, String> {
    let root_name = local_dir
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "folder".to_string());

    let mut all_dirs = Vec::new();
    let mut all_files = Vec::new();
    let mut total_bytes = 0u64;

    const MAX_RECURSION_DEPTH: usize = 64;

    fn collect_dir_entries(
        base: &Path,
        dir: &Path,
        depth: usize,
        all_dirs: &mut Vec<PathBuf>,
        all_files: &mut Vec<(PathBuf, PathBuf, u64)>,
        total_bytes: &mut u64,
    ) -> Result<(), String> {
        if depth > MAX_RECURSION_DEPTH {
            return Err("Directory nesting exceeds maximum depth (64)".to_string());
        }
        let entries = std::fs::read_dir(dir)
            .map_err(|e| format!("Cannot read local dir '{}': {}", dir.display(), e))?;
        for entry_res in entries {
            let entry = entry_res
                .map_err(|e| format!("Error reading entry in '{}': {}", dir.display(), e))?;
            let p = entry.path();
            let Ok(rel) = p.strip_prefix(base).map(|r| r.to_path_buf()) else {
                continue;
            };
            if rel.as_os_str().is_empty() {
                continue;
            }
            let ft = entry
                .file_type()
                .map_err(|e| format!("Cannot inspect '{}': {}", p.display(), e))?;
            if ft.is_dir() {
                all_dirs.push(rel);
                collect_dir_entries(base, &p, depth + 1, all_dirs, all_files, total_bytes)?;
            } else if ft.is_file() {
                let len = entry.metadata().map(|m| m.len()).unwrap_or(0);
                *total_bytes += len;
                all_files.push((p, rel, len));
            }
        }
        Ok(())
    }

    collect_dir_entries(local_dir, local_dir, 0, &mut all_dirs, &mut all_files, &mut total_bytes)?;

    let _ = sftp.mkdir(Path::new(remote_base), 0o755);
    for d in &all_dirs {
        let rem = Path::new(remote_base).join(d);
        let rem_str = rem.to_string_lossy().replace('\\', "/");
        let _ = sftp.mkdir(Path::new(&rem_str), 0o755);
    }

    let start_time = Instant::now();
    let mut last_report = Instant::now();
    let mut transferred = 0u64;
    let file_count = all_files.len();

    let mut buffer = vec![0u8; 512 * 1024];

    for (src, rel, _) in all_files {
        if cancel_flag.load(Ordering::Relaxed) {
            return Err("Upload cancelled by user.".to_string());
        }
        let dest = Path::new(remote_base).join(&rel);
        let dest_str = dest.to_string_lossy().replace('\\', "/");
        let display_name = format!("{}/{}", root_name, rel.display().to_string().replace('\\', "/"));

        let lf = std::fs::File::open(&src)
            .map_err(|e| format!("Cannot read local file '{}': {}", src.display(), e))?;
        let mut lf = std::io::BufReader::with_capacity(512 * 1024, lf);

        let mut rf = sftp
            .create(Path::new(&dest_str))
            .map_err(|e| format!("Cannot create remote file '{}': {}", dest_str, e))?;

        loop {
            if cancel_flag.load(Ordering::Relaxed) {
                drop(rf);
                let _ = sftp.unlink(Path::new(&dest_str));
                return Err("Upload cancelled by user.".to_string());
            }
            let n = lf
                .read(&mut buffer)
                .map_err(|e| format!("Error reading '{}': {}", src.display(), e))?;
            if n == 0 {
                break;
            }
            rf.write_all(&buffer[..n])
                .map_err(|e| format!("Error writing remote '{}': {}", dest_str, e))?;
            transferred += n as u64;

            if last_report.elapsed() >= Duration::from_millis(150) || transferred == total_bytes {
                last_report = Instant::now();
                let elapsed_sec = start_time.elapsed().as_secs_f64().max(0.001);
                let speed = transferred as f64 / elapsed_sec;
                let pct = if total_bytes > 0 {
                    (transferred as f32 / total_bytes as f32) * 100.0
                } else {
                    100.0
                };
                let _ = event_tx.send(SftpEvent::TransferProgress(TransferProgressInfo {
                    file_name: display_name.clone(),
                    is_upload: true,
                    transferred_bytes: transferred,
                    total_bytes,
                    bytes_per_sec: speed,
                    percent: pct,
                }));
            }
        }
        rf.flush()
            .map_err(|e| format!("Error flushing remote '{}': {}", dest_str, e))?;
    }

    Ok(file_count)
}

fn collect_remote_entries(
    sftp: &ssh2::Sftp,
    remote_dir: &Path,
    base_dir: &Path,
    depth: usize,
    dirs: &mut Vec<PathBuf>,
    files: &mut Vec<(PathBuf, PathBuf, u64)>,
) -> Result<(), String> {
    if depth > 64 {
        return Err("Remote directory nesting exceeds maximum depth (64)".to_string());
    }
    let list = sftp.readdir(remote_dir).map_err(|e| e.to_string())?;
    for (p, stat) in list {
        let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        if name == "." || name == ".." {
            continue;
        }
        if let Ok(rel) = p.strip_prefix(base_dir) {
            let is_symlink = stat.perm.map(|perm| (perm & 0o170000) == 0o120000).unwrap_or(false);
            if is_symlink {
                continue;
            }
            if stat.is_dir() {
                dirs.push(rel.to_path_buf());
                collect_remote_entries(sftp, &p, base_dir, depth + 1, dirs, files)?;
            } else {
                let sz = stat.size.unwrap_or(0);
                files.push((p.clone(), rel.to_path_buf(), sz));
            }
        }
    }
    Ok(())
}

fn download_dir_recursive(
    sftp: &ssh2::Sftp,
    remote_dir: &Path,
    local_dest: &Path,
    cancel_flag: &Arc<AtomicBool>,
    event_tx: &Sender<SftpEvent>,
) -> Result<usize, String> {
    let root_name = remote_dir
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "folder".to_string());

    let mut dirs = Vec::new();
    let mut files = Vec::new();
    collect_remote_entries(sftp, remote_dir, remote_dir, 0, &mut dirs, &mut files)?;

    let total_bytes: u64 = files.iter().map(|f| f.2).sum();
    std::fs::create_dir_all(local_dest)
        .map_err(|e| format!("Cannot create local dir '{}': {}", local_dest.display(), e))?;

    for d in &dirs {
        let loc = local_dest.join(d);
        let _ = std::fs::create_dir_all(&loc);
    }

    let start_time = Instant::now();
    let mut last_report = Instant::now();
    let mut transferred = 0u64;
    let file_count = files.len();
    let mut buffer = vec![0u8; 512 * 1024];

    for (rem_f, rel_f, _) in files {
        if cancel_flag.load(Ordering::Relaxed) {
            return Err("Download cancelled by user.".to_string());
        }
        let loc_f = local_dest.join(&rel_f);
        let display_name = format!("{}/{}", root_name, rel_f.display().to_string().replace('\\', "/"));

        let mut rf = sftp
            .open(&rem_f)
            .map_err(|e| format!("Cannot open remote file '{}': {}", rem_f.display(), e))?;

        let lf = std::fs::File::create(&loc_f)
            .map_err(|e| format!("Cannot create local file '{}': {}", loc_f.display(), e))?;
        let mut lf = std::io::BufWriter::with_capacity(512 * 1024, lf);

        loop {
            if cancel_flag.load(Ordering::Relaxed) {
                drop(lf);
                let _ = std::fs::remove_file(&loc_f);
                return Err("Download cancelled by user.".to_string());
            }
            let n = rf
                .read(&mut buffer)
                .map_err(|e| format!("Error reading remote '{}': {}", rem_f.display(), e))?;
            if n == 0 {
                break;
            }
            lf.write_all(&buffer[..n])
                .map_err(|e| format!("Error writing local '{}': {}", loc_f.display(), e))?;
            transferred += n as u64;

            if last_report.elapsed() >= Duration::from_millis(150) || transferred == total_bytes {
                last_report = Instant::now();
                let elapsed_sec = start_time.elapsed().as_secs_f64().max(0.001);
                let speed = transferred as f64 / elapsed_sec;
                let pct = if total_bytes > 0 {
                    (transferred as f32 / total_bytes as f32) * 100.0
                } else {
                    100.0
                };
                let _ = event_tx.send(SftpEvent::TransferProgress(TransferProgressInfo {
                    file_name: display_name.clone(),
                    is_upload: false,
                    transferred_bytes: transferred,
                    total_bytes,
                    bytes_per_sec: speed,
                    percent: pct,
                }));
            }
        }
        lf.flush()
            .map_err(|e| format!("Error flushing local '{}': {}", loc_f.display(), e))?;
    }

    Ok(file_count)
}

pub fn get_local_available_space(_path: &Path) -> Result<u64, String> {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::mem::MaybeUninit;
        use std::os::unix::ffi::OsStrExt;

        let c_path = CString::new(_path.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
        let mut stat = MaybeUninit::<libc::statvfs>::uninit();
        let ret = unsafe { libc::statvfs(c_path.as_ptr(), stat.as_mut_ptr()) };
        if ret == 0 {
            let stat = unsafe { stat.assume_init() };
            // f_bavail is free blocks available to unprivileged users
            #[allow(clippy::unnecessary_cast)]
            let avail = (stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64);
            return Ok(avail);
        }
    }
    // Fallback default: 50 GB
    Ok(50 * 1024 * 1024 * 1024)
}

pub fn expand_tilde_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        if let Some(home) = dirs::home_dir() {
            return home;
        }
    } else if let Some(rest) = trimmed.strip_prefix("~/").or_else(|| trimmed.strip_prefix("~\\"))
        && let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    PathBuf::from(trimmed)
}

pub fn candidate_ssh_key_paths(explicit_key: Option<&str>) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(k) = explicit_key {
        let trimmed = k.trim();
        if !trimmed.is_empty() {
            paths.push(expand_tilde_path(trimmed));
        }
    }
    if let Some(home) = dirs::home_dir() {
        let ssh_dir = home.join(".ssh");
        for default_name in ["id_ed25519", "id_ecdsa", "id_rsa", "id_dsa"] {
            let p = ssh_dir.join(default_name);
            if !paths.contains(&p) {
                paths.push(p);
            }
        }
    }
    paths
}

fn remove_sftp_dir_recursive(sftp: &ssh2::Sftp, dir_path: &Path, depth: u32) -> Result<(), String> {
    let raw = dir_path.to_string_lossy();
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "/" || trimmed == "." || trimmed == ".." {
        return Err("Refusing to recursively delete root or invalid directory".to_string());
    }
    if depth > 32 {
        return Err("Maximum directory recursion depth (32) exceeded".to_string());
    }
    let entries = sftp.readdir(dir_path).map_err(|e| e.to_string())?;
    for (entry_path, stat) in entries {
        let name = entry_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        if name == "." || name == ".." {
            continue;
        }
        let is_symlink = stat.perm.map(|p| (p & 0o170000) == 0o120000).unwrap_or(false);
        if stat.is_dir() && !is_symlink {
            remove_sftp_dir_recursive(sftp, &entry_path, depth + 1)?;
        } else {
            sftp.unlink(&entry_path).map_err(|e| e.to_string())?;
        }
    }
    sftp.rmdir(dir_path).map_err(|e| e.to_string())
}

fn connect_tcp_with_timeout(addr: &str, timeout: Duration) -> Result<TcpStream, String> {
    if let Ok(sock_addr) = addr.parse::<std::net::SocketAddr>() {
        return TcpStream::connect_timeout(&sock_addr, timeout)
            .map_err(|e| format!("Cannot connect TCP to {}: {}", addr, e));
    }

    use std::net::ToSocketAddrs;
    let resolved: Vec<std::net::SocketAddr> = addr
        .to_socket_addrs()
        .map_err(|e| format!("Invalid address '{}': DNS lookup failed: {}", addr, e))?
        .collect();
    if resolved.is_empty() {
        return Err(format!("Invalid address '{}': No IP resolved", addr));
    }

    let mut last_err = None;
    for sock_addr in resolved {
        match TcpStream::connect_timeout(&sock_addr, timeout) {
            Ok(stream) => return Ok(stream),
            Err(e) => last_err = Some(e),
        }
    }

    Err(format!(
        "Cannot connect TCP to {}: {}",
        addr,
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "connection failed".to_string())
    ))
}

fn format_host_port(host: &str, port: u16) -> String {
    let h = host.trim();
    if h.contains(':') && !h.starts_with('[') {
        format!("[{}]:{}", h, port)
    } else {
        format!("{}:{}", h, port)
    }
}

fn connect_sftp(cfg: &SftpTargetConfig) -> Result<(ssh2::Session, ssh2::Sftp), String> {
    let addr = format_host_port(&cfg.host, cfg.port);
    let tcp = connect_tcp_with_timeout(&addr, Duration::from_secs(8))?;

    let _ = tcp.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = tcp.set_write_timeout(Some(Duration::from_secs(15)));
    let _ = tcp.set_nodelay(true);
    let sock = socket2::SockRef::from(&tcp);
    let _ = sock.set_send_buffer_size(2 * 1024 * 1024);
    let _ = sock.set_recv_buffer_size(2 * 1024 * 1024);

    let mut sess = ssh2::Session::new().map_err(|e| format!("Failed to create SSH session: {}", e))?;
    sess.set_tcp_stream(tcp);
    sess.set_timeout(30_000);
    sess.handshake().map_err(|e| format!("SSH handshake failed: {}", e))?;

    // Try authentication
    let mut authenticated = false;

    // 1. Try explicit public key if provided (supporting `~/` expansion)
    if let Some(ref key_path) = cfg.key_path {
        let p = expand_tilde_path(key_path);
        if p.exists()
            && sess.userauth_pubkey_file(&cfg.user, None, &p, None).is_ok() && sess.authenticated() {
                authenticated = true;
            }
    }

    // 2. Try password
    if !authenticated
        && let Some(ref pwd) = cfg.password
            && !pwd.trim().is_empty()
                && sess.userauth_password(&cfg.user, pwd).is_ok() && sess.authenticated() {
                    authenticated = true;
                }

    // 3. Fallback: try SSH agent
    if !authenticated
        && sess.userauth_agent(&cfg.user).is_ok() && sess.authenticated() {
            authenticated = true;
        }

    // 4. Fallback: try default OpenSSH keys (~/.ssh/id_ed25519, id_ecdsa, id_rsa, id_dsa)
    if !authenticated {
        for p in candidate_ssh_key_paths(cfg.key_path.as_deref()) {
            if p.exists()
                && sess.userauth_pubkey_file(&cfg.user, None, &p, None).is_ok() && sess.authenticated() {
                    authenticated = true;
                    break;
                }
        }
    }

    if !authenticated {
        return Err("SSH authentication failed (invalid password or key)".to_string());
    }

    let sftp = sess.sftp().map_err(|e| format!("Failed to initialize SFTP subsystem: {}", e))?;
    Ok((sess, sftp))
}

fn load_remote_id_cache(
    sftp: &ssh2::Sftp,
    default_user: &str,
) -> (HashMap<u32, String>, HashMap<u32, String>) {
    let mut users = HashMap::new();
    let mut groups = HashMap::new();

    users.insert(0, "root".to_string());
    groups.insert(0, "root".to_string());

    if let Ok(mut f) = sftp.open(Path::new("/etc/passwd")) {
        let mut buf = Vec::new();
        if (&mut f).take(65536).read_to_end(&mut buf).is_ok() {
            let content = String::from_utf8_lossy(&buf);
            for line in content.lines() {
                let parts: Vec<&str> = line.split(':').collect();
                if parts.len() >= 4 {
                    let uname = parts[0].to_string();
                    if let Ok(uid) = parts[2].parse::<u32>() {
                        users.insert(uid, uname.clone());
                    }
                    if let Ok(gid) = parts[3].parse::<u32>() {
                        groups.entry(gid).or_insert(uname);
                    }
                }
            }
        }
    }

    if let Ok(mut f) = sftp.open(Path::new("/etc/group")) {
        let mut buf = Vec::new();
        if (&mut f).take(65536).read_to_end(&mut buf).is_ok() {
            let content = String::from_utf8_lossy(&buf);
            for line in content.lines() {
                let parts: Vec<&str> = line.split(':').collect();
                if parts.len() >= 3 {
                    let gname = parts[0].to_string();
                    if let Ok(gid) = parts[2].parse::<u32>() {
                        groups.insert(gid, gname);
                    }
                }
            }
        }
    }

    if !default_user.is_empty() {
        // Ensure default user name is present as a fallback
        if !users.values().any(|v| v == default_user) {
            users.insert(1000, default_user.to_string());
        }
    }

    (users, groups)
}

fn read_sftp_dir(
    sftp: &ssh2::Sftp,
    dir_path: &str,
    default_user: &str,
    users: &HashMap<u32, String>,
    groups: &HashMap<u32, String>,
) -> Result<Vec<FileEntry>, String> {
    let p = Path::new(dir_path);
    let list = sftp.readdir(p).map_err(|e| format!("Readdir error: {}", e))?;

    let mut dirs = Vec::new();
    let mut files = Vec::new();

    for (entry_path, stat) in list {
        let name = entry_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| entry_path.to_string_lossy().to_string());

        if name == "." || name == ".." {
            continue;
        }

        let is_dir = stat.is_dir();
        let is_hidden = name.starts_with('.');
        let size = stat.size.unwrap_or(0);
        let modified = stat
            .mtime
            .and_then(|t| UNIX_EPOCH.checked_add(Duration::from_secs(t)));

        let permissions = format_mode(stat.perm.unwrap_or(0), is_dir);

        let owner = match stat.uid {
            Some(0) => "root".to_string(),
            Some(u) => users.get(&u).cloned().unwrap_or_else(|| {
                if !default_user.is_empty() {
                    default_user.to_string()
                } else {
                    u.to_string()
                }
            }),
            None => {
                if !default_user.is_empty() {
                    default_user.to_string()
                } else {
                    "-".to_string()
                }
            }
        };

        let group = match stat.gid {
            Some(0) => "root".to_string(),
            Some(g) => groups.get(&g).cloned().unwrap_or_else(|| {
                if !default_user.is_empty() {
                    default_user.to_string()
                } else {
                    g.to_string()
                }
            }),
            None => {
                if !default_user.is_empty() {
                    default_user.to_string()
                } else {
                    "-".to_string()
                }
            }
        };

        let clean_dir_norm = dir_path.replace('\\', "/");
        let clean_dir_trimmed = clean_dir_norm.trim_end_matches('/');
        let clean_path = if clean_dir_trimmed.is_empty() {
            format!("/{}", name)
        } else {
            format!("{}/{}", clean_dir_trimmed, name)
        };
        let entry_path_clean = PathBuf::from(clean_path);

        let item = FileEntry {
            name,
            path: entry_path_clean,
            is_dir,
            is_hidden,
            size,
            modified,
            permissions,
            owner,
            group,
        };

        if is_dir {
            dirs.push(item);
        } else {
            files.push(item);
        }
    }

    dirs.sort_by_key(|a| a.name.to_lowercase());
    files.sort_by_key(|a| a.name.to_lowercase());

    dirs.extend(files);
    Ok(dirs)
}

fn format_mode(perm: u32, is_dir: bool) -> String {
    let mut s = String::with_capacity(10);
    s.push(if is_dir { 'd' } else { '-' });
    let flags = [
        (0o400, 'r'),
        (0o200, 'w'),
        (0o100, 'x'),
        (0o040, 'r'),
        (0o020, 'w'),
        (0o010, 'x'),
        (0o004, 'r'),
        (0o002, 'w'),
        (0o001, 'x'),
    ];
    for (bit, ch) in flags {
        s.push(if (perm & bit) != 0 { ch } else { '-' });
    }
    s
}

fn fetch_remote_disk(sess: &ssh2::Session, dir_path: &str) -> Result<(u64, u64, f32), String> {
    let mut ch = sess.channel_session().map_err(|e| format!("Channel error: {}", e))?;
    let cmd = format!("df -P -k '{}' 2>/dev/null | tail -1", dir_path.replace('\'', "'\\''"));
    ch.exec(&cmd).map_err(|e| format!("Exec error: {}", e))?;

    let mut out = String::new();
    let _ = ch.read_to_string(&mut out);
    let _ = ch.wait_close();

    // Parse POSIX df output: Filesystem 1024-blocks Used Available Capacity Mounted
    let parts: Vec<&str> = out.split_whitespace().collect();
    if parts.len() >= 5
        && let (Ok(total_k), Ok(used_k)) = (parts[1].parse::<u64>(), parts[2].parse::<u64>()) {
            let total = total_k.saturating_mul(1024);
            let used = used_k.saturating_mul(1024);
            let pct = if total > 0 {
                (used as f64 / total as f64 * 100.0) as f32
            } else {
                0.0
            };
            return Ok((used, total, pct));
        }

    Err("Failed to parse remote disk usage".into())
}

fn execute_remote_cmd(sess: &ssh2::Session, cmd: &str) -> Result<String, String> {
    let mut ch = sess.channel_session().map_err(|e| format!("Channel error: {}", e))?;
    ch.exec(cmd).map_err(|e| format!("Exec error: {}", e))?;
    let mut out_bytes = Vec::new();
    let _ = ch.read_to_end(&mut out_bytes);
    let _ = ch.wait_close();
    Ok(String::from_utf8_lossy(&out_bytes).to_string())
}

pub fn execute_sudo_cmd(sess: &ssh2::Session, cmd: &str, sudo_password: Option<&str>) -> Result<String, String> {
    let mut ch = sess.channel_session().map_err(|e| format!("Channel error: {}", e))?;
    if let Some(pwd) = sudo_password.filter(|p| !p.trim().is_empty()) {
        // Pass sudo password via SSH channel stdin instead of command-line args so it never leaks in `ps aux`
        let full_cmd = format!("sudo -S -k -p '' -- sh -c '{}'", cmd.replace('\'', "'\\''"));
        ch.exec(&full_cmd).map_err(|e| format!("Exec error: {}", e))?;
        let mut pwd_line = String::with_capacity(pwd.len() + 1);
        pwd_line.push_str(pwd);
        pwd_line.push('\n');
        ch.write_all(pwd_line.as_bytes())
            .map_err(|e| format!("Failed to send sudo password: {}", e))?;
        let _ = ch.flush();
        let _ = ch.send_eof();
    } else {
        let full_cmd = format!("sudo -n -- sh -c '{}'", cmd.replace('\'', "'\\''"));
        ch.exec(&full_cmd).map_err(|e| format!("Exec error: {}", e))?;
    }
    let mut out_bytes = Vec::new();
    let _ = ch.read_to_end(&mut out_bytes);
    let mut err_bytes = Vec::new();
    let _ = ch.stderr().read_to_end(&mut err_bytes);
    let _ = ch.wait_close();
    let exit_code = ch.exit_status().unwrap_or(0);
    let out = String::from_utf8_lossy(&out_bytes).to_string();
    let err = String::from_utf8_lossy(&err_bytes).to_string();
    if exit_code != 0 {
        let clean_err = err.trim();
        let clean_out = out.trim();
        let msg = if !clean_err.is_empty() {
            clean_err
        } else if !clean_out.is_empty() {
            clean_out
        } else {
            "Sudo command exited with non-zero status"
        };
        return Err(format!("Sudo failed (exit {}): {}", exit_code, msg));
    }
    Ok(out)
}

use base64::Engine;

fn read_sudo_file_base64(
    sess: &ssh2::Session,
    remote_path: &str,
    sudo_password: Option<&str>,
) -> Result<String, String> {
    const MAX_EDITOR_BYTES: u64 = 2 * 1024 * 1024;
    // Check file size first via stat
    let stat_cmd = format!("stat -c %s '{}' 2>/dev/null", remote_path.replace('\'', "'\\''"));
    if let Ok(size_str) = execute_sudo_cmd(sess, &stat_cmd, sudo_password)
        && let Ok(sz) = size_str.trim().parse::<u64>()
            && sz > MAX_EDITOR_BYTES {
                return Err("File is too large for Quick Editor (> 2 MB).".into());
            }

    let read_cmd = format!("base64 -w 0 '{}' 2>/dev/null || base64 '{}'", remote_path.replace('\'', "'\\''"), remote_path.replace('\'', "'\\''"));
    let b64_out = execute_sudo_cmd(sess, &read_cmd, sudo_password)?;
    let clean_b64: String = b64_out.chars().filter(|c| !c.is_whitespace()).collect();
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(clean_b64.as_bytes())
        .map_err(|e| format!("Base64 decode error: {}", e))?;
    if crate::editor::syntax::is_binary_buffer(&decoded) {
        return Err("⚠️ File is a binary/compressed format. Quick Editor only supports text and code files.".into());
    }
    match String::from_utf8(decoded) {
        Ok(s) => Ok(s),
        Err(_) => Err("⚠️ File contains non-UTF-8 characters or binary data.".into()),
    }
}

fn is_unsafe_delete_path(path: &str) -> bool {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return true;
    }
    let normalized = trimmed.replace('\\', "/");
    if normalized.chars().all(|c| c == '/') {
        return true;
    }
    let stripped = normalized.trim_end_matches('/');
    stripped.is_empty() || stripped == "." || stripped == ".." || stripped == "/." || stripped == "/.."
}

fn write_sudo_file_base64(
    sess: &ssh2::Session,
    remote_path: &str,
    content: &str,
    sudo_password: Option<&str>,
) -> Result<(), String> {
    const CHUNK_LEN: usize = 65_536; // Safe well below Linux MAX_ARG_STRLEN (128 KB)
    let clean_remote = remote_path.replace('\\', "/");
    let escaped_target = clean_remote.replace('\'', "'\\''");
    let b64_str = base64::engine::general_purpose::STANDARD.encode(content.as_bytes());

    let tmp_dec = format!("{}.rustybox.dec", clean_remote);
    let escaped_dec = tmp_dec.replace('\'', "'\\''");

    if b64_str.len() <= CHUNK_LEN {
        // Decode into a temp file first so target is never truncated if `base64 -d` fails;
        // then copy contents via `cat` to preserve target permissions/ownership.
        let write_cmd = format!(
            "printf '%s' '{}' | base64 -d > '{}' && cat '{}' > '{}' && rm -f -- '{}'",
            b64_str, escaped_dec, escaped_dec, escaped_target, escaped_dec
        );
        if let Err(err) = execute_sudo_cmd(sess, &write_cmd, sudo_password) {
            let _ = execute_sudo_cmd(sess, &format!("rm -f -- '{}'", escaped_dec), sudo_password);
            return Err(err);
        }
        return Ok(());
    }

    // Chunked transfer for files > ~48 KB so `sh -c` never hits Linux ARG_MAX / MAX_ARG_STRLEN.
    let tmp_b64 = format!("{}.rustybox.b64", clean_remote);
    let escaped_tmp = tmp_b64.replace('\'', "'\\''");
    for (idx, chunk) in b64_str.as_bytes().chunks(CHUNK_LEN).enumerate() {
        let chunk_str = std::str::from_utf8(chunk).unwrap_or("");
        let redir = if idx == 0 { ">" } else { ">>" };
        let chunk_cmd = format!("printf '%s' '{}' {} '{}'", chunk_str, redir, escaped_tmp);
        if let Err(err) = execute_sudo_cmd(sess, &chunk_cmd, sudo_password) {
            let _ = execute_sudo_cmd(sess, &format!("rm -f -- '{}'", escaped_tmp), sudo_password);
            return Err(err);
        }
    }
    let finalize_cmd = format!(
        "base64 -d '{}' > '{}' && cat '{}' > '{}' && rm -f -- '{}' '{}'",
        escaped_tmp, escaped_dec, escaped_dec, escaped_target, escaped_tmp, escaped_dec
    );
    if let Err(err) = execute_sudo_cmd(sess, &finalize_cmd, sudo_password) {
        let _ = execute_sudo_cmd(
            sess,
            &format!("rm -f -- '{}' '{}'", escaped_tmp, escaped_dec),
            sudo_password,
        );
        return Err(err);
    }
    Ok(())
}

pub fn read_sudo_dir(
    sess: &ssh2::Session,
    dir_path: &str,
    sudo_password: Option<&str>,
) -> Result<Vec<FileEntry>, String> {
    let clean_dir = dir_path.replace('\\', "/");
    let clean_dir_trimmed = clean_dir.trim_end_matches('/');
    // Uses `find` with printf for deterministic parsing:
    // %y = type ('d' for dir, 'f' for regular file, 'l' for symlink)
    // %s = size in bytes
    // %T@ = modification timestamp in epoch seconds
    // %m = octal permissions
    // %u = owner username
    // %g = group name
    // %f = filename
    let probe_cmd = format!(
        "find '{}' -mindepth 1 -maxdepth 1 -printf '%y\\t%s\\t%T@\\t%m\\t%u\\t%g\\t%f\\n' 2>/dev/null",
        clean_dir.replace('\'', "'\\''")
    );
    let output = execute_sudo_cmd(sess, &probe_cmd, sudo_password)?;
    let mut dirs = Vec::new();
    let mut files = Vec::new();

    for line in output.lines() {
        let parts: Vec<&str> = line.splitn(7, '\t').collect();
        if parts.len() < 7 {
            continue;
        }
        let ftype = parts[0];
        let size: u64 = parts[1].parse().unwrap_or(0);
        let mtime_secs: f64 = parts[2].parse().unwrap_or(0.0);
        let mode_octal = u32::from_str_radix(parts[3], 8).unwrap_or(0o644);
        let owner = parts[4].to_string();
        let group = parts[5].to_string();
        let name = parts[6].to_string();

        if name.is_empty() || name == "." || name == ".." {
            continue;
        }

        let is_dir = ftype == "d";
        let is_hidden = name.starts_with('.');
        let modified = if mtime_secs.is_finite() && mtime_secs > 0.0 && mtime_secs < (u64::MAX as f64) {
            UNIX_EPOCH.checked_add(Duration::from_secs(mtime_secs as u64))
        } else {
            None
        };
        let permissions = format_mode(mode_octal, is_dir);
        let full_path_str = if clean_dir_trimmed.is_empty() {
            format!("/{}", name)
        } else {
            format!("{}/{}", clean_dir_trimmed, name)
        };
        let full_path = PathBuf::from(full_path_str);

        let entry = FileEntry {
            name,
            path: full_path,
            is_dir,
            is_hidden,
            size,
            modified,
            permissions,
            owner,
            group,
        };

        if is_dir {
            dirs.push(entry);
        } else {
            files.push(entry);
        }
    }

    dirs.sort_by_key(|a| a.name.to_lowercase());
    files.sort_by_key(|a| a.name.to_lowercase());
    dirs.extend(files);
    Ok(dirs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fetch_telemetry_backpressure_prevents_unbounded_queue_pileup() {
        let (cmd_tx, cmd_rx) = channel::<SftpCommand>();
        let (_event_tx, event_rx) = channel::<SftpEvent>();
        let mut client = RemoteSftpClient::new_mock(cmd_tx, event_rx);

        // Simulate 100 rapid poll ticks while the worker has not yet finished the first probe
        for _ in 0..100 {
            client.fetch_telemetry();
        }

        let first = cmd_rx.try_recv();
        assert!(matches!(first, Ok(SftpCommand::FetchTelemetry)));
        assert!(
            cmd_rx.try_recv().is_err(),
            "Duplicate FetchTelemetry commands must not pile up while one is in flight"
        );

        // Once the worker clears telemetry_in_flight, the next poll is allowed again
        client.telemetry_in_flight.store(false, Ordering::Release);
        client.fetch_telemetry();
        assert!(matches!(cmd_rx.try_recv(), Ok(SftpCommand::FetchTelemetry)));
    }

    #[test]
    fn test_is_unsafe_delete_path_blocks_root_variants() {
        for bad in ["", "   ", "/", "//", "///", ".", "..", "/.", "/..", "/./", "\\"] {
            assert!(
                is_unsafe_delete_path(bad),
                "Expected '{}' to be rejected as unsafe delete path",
                bad
            );
        }
        for ok in ["/tmp/foo", "/var/log/app.log", "subdir/file.txt"] {
            assert!(
                !is_unsafe_delete_path(ok),
                "Expected '{}' to be allowed as delete path",
                ok
            );
        }
    }
}
