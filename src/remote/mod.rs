pub mod sftp;

use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};

use crate::fs_entry::{FileEntry, FileKind, SortMode, sort_entries};
use crate::ops::{ProgressReporter, TransferKind, TransferProgress, private_tempdir_in};
use crate::remote::sftp::{SftpClient, SftpStatusError, join_remote_path};

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshTarget {
    pub user: Option<String>,
    pub host: String,
    pub port: Option<u16>,
    pub initial_path: Option<String>,
}

impl SshTarget {
    /// Parses `ssh://[user@]host[:port][/path]`, `[user@]host:/path`, or a bare host alias
    /// (e.g. from `~/.ssh/config`) when `allow_bare` is true.
    pub fn parse(raw: &str, allow_bare: bool) -> Option<Self> {
        let target = Self::parse_inner(raw, allow_bare)?;
        let valid = |part: &str| {
            !part.is_empty()
                && !part.starts_with('-')
                && !part.chars().any(|c| {
                    c.is_control()
                        || c.is_whitespace()
                        || matches!(
                            c,
                            '/' | '\\' | '@' | '"' | '\'' | '`' | '$' | ';' | '&' | '|' | '<' | '>'
                        )
                })
        };
        (valid(&target.host) && target.user.as_deref().is_none_or(valid)).then_some(target)
    }

    fn parse_inner(raw: &str, allow_bare: bool) -> Option<Self> {
        let s = raw.trim();
        if s.is_empty() {
            return None;
        }

        if let Some(rest) = s.strip_prefix("ssh://") {
            let (authority, path_part) = match rest.find('/') {
                Some(idx) => (&rest[..idx], Some(&rest[idx..])),
                None => (rest, None),
            };
            let (user, host_port) = split_user(authority);
            let (host, port) = split_host_port(host_port)?;
            let initial_path = path_part
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(|p| p.to_string());
            return Some(Self {
                user,
                host,
                port,
                initial_path,
            });
        }

        // `[user@]host:/path` or `[::1]:/path`
        if let Some((host_spec, path_part)) = split_scp_target(s) {
            if !allow_bare && Path::new(s).exists() {
                return None;
            }
            let (user, host) = split_user(host_spec);
            let host = host.trim_start_matches('[').trim_end_matches(']');
            if host.is_empty() || host.contains('/') {
                return None;
            }
            let initial_path = if path_part.is_empty() {
                None
            } else {
                Some(path_part.to_string())
            };
            return Some(Self {
                user,
                host: host.to_string(),
                port: None,
                initial_path,
            });
        }

        if !allow_bare {
            return None;
        }

        // Bare `[user@]host[:port]` (only when explicitly invoked via `--ssh` or SSH modal).
        if s.contains('/') || s.contains(' ') {
            return None;
        }
        let (user, host_port) = split_user(s);
        let (host, port) = split_host_port(host_port)?;
        Some(Self {
            user,
            host,
            port,
            initial_path: None,
        })
    }

    /// The `user@host` (or bare `host`) destination passed to OpenSSH.
    pub fn ssh_destination(&self) -> String {
        match &self.user {
            Some(u) => format!("{u}@{}", self.host),
            None => self.host.clone(),
        }
    }

    /// Compact display label shown in headers/bars (e.g. `mybox` or `pi@10.0.0.5`).
    pub fn display_label(&self) -> String {
        self.ssh_destination()
    }

    fn push_port_args(&self, cmd: &mut Command) {
        if let Some(port) = self.port {
            cmd.arg("-p").arg(port.to_string());
        }
    }

    fn push_port_args_std(&self, cmd: &mut std::process::Command) {
        if let Some(port) = self.port {
            cmd.arg("-p").arg(port.to_string());
        }
    }
}

fn split_user(s: &str) -> (Option<String>, &str) {
    match s.rsplit_once('@') {
        Some((u, h)) if !u.is_empty() && !h.is_empty() => (Some(u.to_string()), h),
        _ => (None, s),
    }
}

fn split_host_port(s: &str) -> Option<(String, Option<u16>)> {
    if let Some(rest) = s.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = &rest[..end];
        if host.is_empty() {
            return None;
        }
        let tail = &rest[end + 1..];
        let port = if let Some(p) = tail.strip_prefix(':') {
            Some(p.parse::<u16>().ok()?)
        } else if tail.is_empty() {
            None
        } else {
            return None;
        };
        return Some((host.to_string(), port));
    }

    if let Some((h, p)) = s.rsplit_once(':')
        && !h.is_empty()
        && let Ok(port) = p.parse::<u16>()
    {
        return Some((h.to_string(), Some(port)));
    }

    if s.is_empty() || s.contains(':') {
        return None;
    }
    Some((s.to_string(), None))
}

fn split_scp_target(s: &str) -> Option<(&str, &str)> {
    // Handle bracketed IPv6 `[::1]:/path`
    if let Some(rest) = s.strip_prefix('[') {
        let close = rest.find(']')?;
        let after = &s[close + 2..];
        let path = after.strip_prefix(':')?;
        return Some((&s[..close + 2], path));
    }

    let colon = s.find(':')?;
    let host_part = &s[..colon];
    let path_part = &s[colon + 1..];
    // Reject Windows-style single-letter drive or paths starting with `/`, `.`, `~`.
    if host_part.len() <= 1
        || host_part.starts_with('/')
        || host_part.starts_with('.')
        || host_part.starts_with('~')
        || host_part.contains('/')
        || host_part.contains(' ')
    {
        return None;
    }
    Some((host_part, path_part))
}

/// Parses concrete `Host` aliases from `~/.ssh/config` (and any `Include`d files),
/// skipping wildcard patterns (`*`, `?`, `!`).
pub fn discover_ssh_config_hosts() -> Vec<String> {
    let Ok(home) = std::env::var("HOME") else {
        return Vec::new();
    };
    let ssh_dir = PathBuf::from(&home).join(".ssh");
    let config_path = ssh_dir.join("config");
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut visited_files = HashSet::new();
    parse_ssh_config_file(
        &config_path,
        &ssh_dir,
        &mut out,
        &mut seen,
        &mut visited_files,
    );
    out
}

fn parse_ssh_config_file(
    path: &Path,
    ssh_dir: &Path,
    out: &mut Vec<String>,
    seen: &mut HashSet<String>,
    visited_files: &mut HashSet<PathBuf>,
) {
    let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if !visited_files.insert(canon) {
        return;
    }
    let Ok(text) = fs::read_to_string(path) else {
        return;
    };
    parse_ssh_config_text(&text, ssh_dir, out, seen, visited_files);
}

pub fn parse_ssh_config_text(
    text: &str,
    ssh_dir: &Path,
    out: &mut Vec<String>,
    seen: &mut HashSet<String>,
    visited_files: &mut HashSet<PathBuf>,
) {
    for raw_line in text.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let mut tokens = line.split_whitespace();
        let Some(keyword) = tokens.next() else {
            continue;
        };
        if keyword.eq_ignore_ascii_case("Host") {
            for pat in tokens {
                if pat.contains('*') || pat.contains('?') || pat.starts_with('!') {
                    continue;
                }
                if seen.insert(pat.to_string()) {
                    out.push(pat.to_string());
                }
            }
        } else if keyword.eq_ignore_ascii_case("Include") {
            for inc in tokens {
                let inc_path = if inc.starts_with('/') {
                    PathBuf::from(inc)
                } else if let Some(rest) = inc.strip_prefix("~/") {
                    if let Ok(home) = std::env::var("HOME") {
                        PathBuf::from(home).join(rest)
                    } else {
                        ssh_dir.join(inc)
                    }
                } else {
                    ssh_dir.join(inc)
                };

                // Support simple `dir/*` or `dir/*.conf` globs without extra crates.
                if let Some(file_name) = inc_path.file_name().and_then(|n| n.to_str())
                    && file_name.contains('*')
                    && let Some(parent) = inc_path.parent()
                    && let Ok(rd) = fs::read_dir(parent)
                {
                    let (prefix, suffix) = file_name.split_once('*').unwrap_or(("", ""));
                    let mut matches: Vec<PathBuf> = rd
                        .flatten()
                        .map(|e| e.path())
                        .filter(|p| {
                            p.is_file()
                                && p.file_name()
                                    .and_then(|n| n.to_str())
                                    .is_some_and(|n| n.starts_with(prefix) && n.ends_with(suffix))
                        })
                        .collect();
                    matches.sort();
                    for m in matches {
                        parse_ssh_config_file(&m, ssh_dir, out, seen, visited_files);
                    }
                } else if inc_path.is_file() {
                    parse_ssh_config_file(&inc_path, ssh_dir, out, seen, visited_files);
                }
            }
        }
    }
}

pub enum ConnectOutcome {
    Connected(Arc<SshSession>),
    NeedsInteractiveAuth,
}

struct SftpChannel {
    client: SftpClient,
    _child: Child,
}

enum SftpCommand {
    ResolveInitialDir {
        expanded: String,
        fallback_home: PathBuf,
        reply: oneshot::Sender<Result<PathBuf>>,
    },
    ListEntries {
        dir: String,
        show_hidden: bool,
        sort_mode: SortMode,
        reply: oneshot::Sender<Result<Vec<FileEntry>>>,
    },
    StatEntry {
        path: PathBuf,
        reply: oneshot::Sender<Result<FileEntry>>,
    },
    ReadPrefix {
        path: String,
        max_bytes: usize,
        reply: oneshot::Sender<Result<(Vec<u8>, bool)>>,
    },
    DownloadFile {
        expected_size: u64,
        remote_path: String,
        local_path: PathBuf,
        progress: Option<(mpsc::UnboundedSender<TransferProgress>, String, String, u64)>,
        reply: oneshot::Sender<Result<u64>>,
    },
    UploadFile {
        local_path: PathBuf,
        remote_path: String,
        progress: Option<(mpsc::UnboundedSender<TransferProgress>, String)>,
        reply: oneshot::Sender<Result<u64>>,
    },
    DownloadBatch {
        items: Vec<(String, PathBuf)>,
        progress: Option<(mpsc::UnboundedSender<TransferProgress>, TransferKind, String)>,
        reply: oneshot::Sender<Result<()>>,
    },
    UploadBatch {
        items: Vec<(PathBuf, String)>,
        progress: Option<(mpsc::UnboundedSender<TransferProgress>, TransferKind, String)>,
        reply: oneshot::Sender<Result<()>>,
    },
    ReopenChannel {
        reply: oneshot::Sender<Result<()>>,
    },
    UniqueRemotePath {
        dest_dir: String,
        name: String,
        reply: oneshot::Sender<PathBuf>,
    },
    CreateFile {
        dir: String,
        name: String,
        reply: oneshot::Sender<Result<PathBuf>>,
    },
    CreateDir {
        dir: String,
        name: String,
        reply: oneshot::Sender<Result<PathBuf>>,
    },
    RenameEntry {
        src: PathBuf,
        new_name: String,
        reply: oneshot::Sender<Result<PathBuf>>,
    },
    DeleteEntries {
        targets: Vec<PathBuf>,
        progress: Option<(mpsc::UnboundedSender<TransferProgress>, String)>,
        reply: oneshot::Sender<Result<usize>>,
    },
    MoveEntries {
        sources: Vec<PathBuf>,
        dest_dir: PathBuf,
        reply: oneshot::Sender<Result<usize>>,
    },
}

impl SftpCommand {
    fn is_cancelled(&self) -> bool {
        match self {
            Self::ResolveInitialDir { reply, .. } => reply.is_closed(),
            Self::ListEntries { reply, .. } => reply.is_closed(),
            Self::StatEntry { reply, .. } => reply.is_closed(),
            Self::ReadPrefix { reply, .. } => reply.is_closed(),
            Self::DownloadFile { reply, .. } => reply.is_closed(),
            Self::UploadFile { reply, .. } => reply.is_closed(),
            Self::DownloadBatch { reply, .. } => reply.is_closed(),
            Self::UploadBatch { reply, .. } => reply.is_closed(),
            Self::ReopenChannel { reply } => reply.is_closed(),
            Self::UniqueRemotePath { reply, .. } => reply.is_closed(),
            Self::CreateFile { reply, .. } => reply.is_closed(),
            Self::CreateDir { reply, .. } => reply.is_closed(),
            Self::RenameEntry { reply, .. } => reply.is_closed(),
            Self::DeleteEntries { reply, .. } => reply.is_closed(),
            Self::MoveEntries { reply, .. } => reply.is_closed(),
        }
    }
}

/// Active multiplexed OpenSSH + SFTP v3 session.
///
/// All SFTP traffic runs inside a dedicated background actor task so aborting a
/// preview future never drops an in-flight SFTP read mid-packet or desynchronizes
/// the underlying stdio pipe.
pub struct SshSession {
    pub id: u64,
    pub target: SshTarget,
    pub remote_home: PathBuf,
    control_dir: tempfile::TempDir,
    cache_dir: tempfile::TempDir,
    sftp_tx: mpsc::UnboundedSender<SftpCommand>,
}

impl SshSession {
    fn make_control_dir() -> Result<tempfile::TempDir> {
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        private_tempdir_in(&base).context("failed to create private SSH socket directory")
    }

    fn control_socket(&self) -> PathBuf {
        self.control_dir.path().join("cm")
    }

    /// Tries non-interactive key/agent auth (`BatchMode=yes`). Returns
    /// `ConnectOutcome::NeedsInteractiveAuth` if OpenSSH needs a password,
    /// passphrase, host-key prompt, or 2FA.
    pub async fn connect_non_interactive(
        target: SshTarget,
        control_persist: u64,
    ) -> Result<ConnectOutcome> {
        let id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        let control_dir = Self::make_control_dir()?;
        let sock = control_dir.path().join("cm");

        let mut cmd = Command::new("ssh");
        cmd.args([
            "-M",
            "-N",
            "-f",
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=8",
            "-o",
            "ServerAliveInterval=15",
            "-o",
            "ServerAliveCountMax=3",
            "-o",
            "ControlMaster=yes",
            "-o",
            &format!("ControlPersist={control_persist}"),
            "-o",
            &format!("ControlPath={}", sock.display()),
        ]);
        target.push_port_args(&mut cmd);
        cmd.arg("--")
            .arg(target.ssh_destination())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        let output = cmd
            .output()
            .await
            .context("failed to launch ssh (is openssh installed?)")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr_needs_interactive_auth(&stderr) {
                return Ok(ConnectOutcome::NeedsInteractiveAuth);
            }
            let msg = stderr.trim();
            if msg.is_empty() {
                bail!("ssh failed with status {}", output.status);
            }
            bail!("ssh failed: {msg}");
        }

        let session = Self::open_on_existing_master(id, target, control_dir).await?;
        Ok(ConnectOutcome::Connected(Arc::new(session)))
    }

    /// Establishes the OpenSSH ControlMaster interactively (must be called while
    /// the TUI is suspended in cooked terminal mode).
    pub fn establish_master_interactive(
        target: &SshTarget,
        control_persist: u64,
    ) -> Result<(u64, tempfile::TempDir)> {
        let id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        let control_dir = Self::make_control_dir()?;
        let sock = control_dir.path().join("cm");
        Self::establish_master_interactive_at(target, &sock, control_persist)?;
        Ok((id, control_dir))
    }

    fn establish_master_interactive_at(
        target: &SshTarget,
        sock: &Path,
        control_persist: u64,
    ) -> Result<()> {
        let _ = fs::remove_file(sock);
        eprintln!("SSH authentication for {}...", target.display_label());

        let mut cmd = std::process::Command::new("ssh");
        cmd.args([
            "-M",
            "-N",
            "-f",
            "-o",
            "ConnectTimeout=15",
            "-o",
            "ServerAliveInterval=15",
            "-o",
            "ServerAliveCountMax=3",
            "-o",
            "ControlMaster=yes",
            "-o",
            &format!("ControlPersist={control_persist}"),
            "-o",
            &format!("ControlPath={}", sock.display()),
        ]);
        target.push_port_args_std(&mut cmd);
        cmd.arg("--").arg(target.ssh_destination());

        let status = cmd
            .status()
            .context("failed to run interactive ssh authentication")?;
        if !status.success() {
            let _ = fs::remove_file(sock);
            bail!("SSH authentication cancelled or failed ({status})");
        }
        Ok(())
    }

    /// Checks via local Unix control socket whether the OpenSSH ControlMaster is still alive.
    pub async fn check_master_alive(&self) -> bool {
        let mut cmd = Command::new("ssh");
        cmd.args([
            "-O",
            "check",
            "-o",
            &format!("ControlPath={}", self.control_socket().display()),
        ]);
        self.target.push_port_args(&mut cmd);
        cmd.arg("--")
            .arg(self.target.ssh_destination())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd.status().await.is_ok_and(|s| s.success())
    }

    /// Attempts to re-establish a dead ControlMaster non-interactively (keys / ssh-agent).
    /// Returns `Ok(true)` if reconnected, `Ok(false)` if interactive password/2FA auth is needed.
    pub async fn reconnect_master_non_interactive(&self, control_persist: u64) -> Result<bool> {
        let _ = fs::remove_file(self.control_socket());
        let mut cmd = Command::new("ssh");
        cmd.args([
            "-M",
            "-N",
            "-f",
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=8",
            "-o",
            "ServerAliveInterval=15",
            "-o",
            "ServerAliveCountMax=3",
            "-o",
            "ControlMaster=yes",
            "-o",
            &format!("ControlPersist={control_persist}"),
            "-o",
            &format!("ControlPath={}", self.control_socket().display()),
        ]);
        self.target.push_port_args(&mut cmd);
        cmd.arg("--")
            .arg(self.target.ssh_destination())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        let output = cmd
            .output()
            .await
            .context("failed to launch ssh to reconnect")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr_needs_interactive_auth(&stderr) {
                return Ok(false);
            }
            let msg = stderr.trim();
            if msg.is_empty() {
                bail!("ssh reconnect failed with status {}", output.status);
            }
            bail!("ssh reconnect failed: {msg}");
        }

        self.reopen_sftp_channel().await?;
        Ok(true)
    }

    /// Re-establishes this session's ControlMaster interactively (must be called while
    /// the TUI is suspended in cooked terminal mode).
    pub fn reestablish_master_interactive(&self, control_persist: u64) -> Result<()> {
        Self::establish_master_interactive_at(&self.target, &self.control_socket(), control_persist)
    }

    pub async fn reopen_sftp_channel(&self) -> Result<()> {
        let (reply, rx) = oneshot::channel();
        self.sftp_tx
            .send(SftpCommand::ReopenChannel { reply })
            .map_err(|_| anyhow!("SFTP session closed"))?;
        rx.await.map_err(|_| anyhow!("SFTP session closed"))?
    }

    async fn spawn_sftp_channel(target: &SshTarget, control_socket: &Path) -> Result<SftpChannel> {
        let mut child = Command::new("ssh");
        child.args([
            "-T",
            "-o",
            "BatchMode=yes",
            "-o",
            "ControlMaster=no",
            "-o",
            &format!("ControlPath={}", control_socket.display()),
        ]);
        target.push_port_args(&mut child);
        child
            .arg("-s")
            .arg("--")
            .arg(target.ssh_destination())
            .arg("sftp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let mut proc = child
            .spawn()
            .context("failed to spawn ssh sftp subsystem")?;
        let stdout = proc
            .stdout
            .take()
            .context("failed to capture sftp stdout")?;
        let stdin = proc.stdin.take().context("failed to capture sftp stdin")?;

        let mut client = SftpClient::new(stdout, stdin);
        client
            .init()
            .await
            .context("SFTP handshake failed on remote host")?;
        Ok(SftpChannel {
            client,
            _child: proc,
        })
    }

    pub async fn open_on_existing_master(
        id: u64,
        target: SshTarget,
        control_dir: tempfile::TempDir,
    ) -> Result<Self> {
        let control_socket = control_dir.path().join("cm");
        let cache_dir = private_tempdir_in(std::env::temp_dir())?;
        let mut channel = Self::spawn_sftp_channel(&target, &control_socket).await?;
        let remote_home = PathBuf::from(
            channel
                .client
                .realpath(".")
                .await
                .unwrap_or_else(|_| "/".into()),
        );

        let (sftp_tx, sftp_rx) = mpsc::unbounded_channel();
        let actor_target = target.clone();
        let actor_sock = control_socket.clone();
        tokio::spawn(async move {
            run_sftp_actor(channel, Some((actor_target, actor_sock)), sftp_rx).await;
        });

        Ok(Self {
            id,
            target,
            remote_home,
            control_dir,
            cache_dir,
            sftp_tx,
        })
    }

    pub fn display_label(&self) -> String {
        self.target.display_label()
    }

    pub fn abbreviate_remote_path(&self, path: &Path) -> String {
        let label = self.display_label();
        let home = self.remote_home.to_string_lossy();
        let raw = path.to_string_lossy();
        let short = if raw == home {
            "~".to_string()
        } else if let Some(rest) = raw.strip_prefix(home.as_ref())
            && rest.starts_with('/')
        {
            format!("~{rest}")
        } else {
            raw.into_owned()
        };
        format!("{label}:{short}")
    }

    pub async fn resolve_initial_dir(&self) -> Result<PathBuf> {
        let Some(ref raw) = self.target.initial_path else {
            return Ok(self.remote_home.clone());
        };
        let expanded = if raw == "~" {
            self.remote_home.to_string_lossy().into_owned()
        } else if let Some(rest) = raw.strip_prefix("~/") {
            join_remote_path(&self.remote_home.to_string_lossy(), rest)
        } else {
            raw.clone()
        };
        let (reply, rx) = oneshot::channel();
        self.sftp_tx
            .send(SftpCommand::ResolveInitialDir {
                expanded,
                fallback_home: self.remote_home.clone(),
                reply,
            })
            .map_err(|_| anyhow!("SFTP session closed"))?;
        rx.await.map_err(|_| anyhow!("SFTP session closed"))?
    }

    pub async fn list_entries(
        &self,
        dir: &Path,
        show_hidden: bool,
        sort_mode: SortMode,
    ) -> Result<Vec<FileEntry>> {
        let (reply, rx) = oneshot::channel();
        self.sftp_tx
            .send(SftpCommand::ListEntries {
                dir: dir.to_string_lossy().into_owned(),
                show_hidden,
                sort_mode,
                reply,
            })
            .map_err(|_| anyhow!("SFTP session closed"))?;
        rx.await.map_err(|_| anyhow!("SFTP session closed"))?
    }

    pub async fn stat_entry(&self, remote_path: &Path) -> Result<FileEntry> {
        let (reply, rx) = oneshot::channel();
        self.sftp_tx
            .send(SftpCommand::StatEntry {
                path: remote_path.to_path_buf(),
                reply,
            })
            .map_err(|_| anyhow!("SFTP session closed"))?;
        rx.await.map_err(|_| anyhow!("SFTP session closed"))?
    }

    pub async fn read_prefix(
        &self,
        remote_path: &Path,
        max_bytes: usize,
    ) -> Result<(Vec<u8>, bool)> {
        let (reply, rx) = oneshot::channel();
        self.sftp_tx
            .send(SftpCommand::ReadPrefix {
                path: remote_path.to_string_lossy().into_owned(),
                max_bytes,
                reply,
            })
            .map_err(|_| anyhow!("SFTP session closed"))?;
        rx.await.map_err(|_| anyhow!("SFTP session closed"))?
    }

    /// Downloads a remote file into the per-session cache directory (keyed by path, size, mtime)
    /// so repeated previews or opens are instant.
    pub async fn fetch_to_cache(
        &self,
        remote_path: &Path,
        size: u64,
        mtime: Option<SystemTime>,
    ) -> Result<PathBuf> {
        self.fetch_to_cache_with_progress(remote_path, size, mtime, None)
            .await
    }

    pub async fn fetch_to_cache_with_progress(
        &self,
        remote_path: &Path,
        size: u64,
        mtime: Option<SystemTime>,
        progress_tx: Option<mpsc::UnboundedSender<TransferProgress>>,
    ) -> Result<PathBuf> {
        let mut h = DefaultHasher::new();
        remote_path.hash(&mut h);
        size.hash(&mut h);
        if let Some(t) = mtime
            && let Ok(d) = t.duration_since(UNIX_EPOCH)
        {
            d.as_secs().hash(&mut h);
        }
        let name = remote_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".to_string());
        let cached = self
            .cache_dir
            .path()
            .join(format!("{:016x}-{name}", h.finish()));
        if let Ok(meta) = fs::metadata(&cached)
            && meta.len() == size
        {
            return Ok(cached);
        }
        let tmp = cached.with_extension(format!(
            "part-{}-{:x}",
            std::process::id(),
            NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let (reply, rx) = oneshot::channel();
        let transport = format!("SSH ← {}", self.display_label());
        self.sftp_tx
            .send(SftpCommand::DownloadFile {
                expected_size: size,
                remote_path: remote_path.to_string_lossy().into_owned(),
                local_path: tmp.clone(),
                progress: progress_tx.map(|tx| (tx, transport, name, size)),
                reply,
            })
            .map_err(|_| anyhow!("SFTP session closed"))?;
        rx.await.map_err(|_| anyhow!("SFTP session closed"))??;
        fs::rename(&tmp, &cached)?;
        Ok(cached)
    }

    pub async fn upload_file_with_progress(
        &self,
        local_path: &Path,
        remote_path: &Path,
        progress_tx: Option<mpsc::UnboundedSender<TransferProgress>>,
    ) -> Result<u64> {
        let (reply, rx) = oneshot::channel();
        let transport = format!("SSH → {}", self.display_label());
        self.sftp_tx
            .send(SftpCommand::UploadFile {
                local_path: local_path.to_path_buf(),
                remote_path: remote_path.to_string_lossy().into_owned(),
                progress: progress_tx.map(|tx| (tx, transport)),
                reply,
            })
            .map_err(|_| anyhow!("SFTP session closed"))?;
        rx.await.map_err(|_| anyhow!("SFTP session closed"))?
    }

    pub async fn download_batch_with_progress(
        &self,
        items: Vec<(String, PathBuf)>,
        kind: TransferKind,
        transport: String,
        progress_tx: Option<mpsc::UnboundedSender<TransferProgress>>,
    ) -> Result<()> {
        let (reply, rx) = oneshot::channel();
        self.sftp_tx
            .send(SftpCommand::DownloadBatch {
                items,
                progress: progress_tx.map(|tx| (tx, kind, transport)),
                reply,
            })
            .map_err(|_| anyhow!("SFTP session closed"))?;
        rx.await.map_err(|_| anyhow!("SFTP session closed"))?
    }

    pub async fn upload_batch_with_progress(
        &self,
        items: Vec<(PathBuf, String)>,
        kind: TransferKind,
        transport: String,
        progress_tx: Option<mpsc::UnboundedSender<TransferProgress>>,
    ) -> Result<()> {
        let (reply, rx) = oneshot::channel();
        self.sftp_tx
            .send(SftpCommand::UploadBatch {
                items,
                progress: progress_tx.map(|tx| (tx, kind, transport)),
                reply,
            })
            .map_err(|_| anyhow!("SFTP session closed"))?;
        rx.await.map_err(|_| anyhow!("SFTP session closed"))?
    }

    pub async fn unique_remote_path(&self, dest_dir: &Path, name: &str) -> PathBuf {
        let (reply, rx) = oneshot::channel();
        if self
            .sftp_tx
            .send(SftpCommand::UniqueRemotePath {
                dest_dir: dest_dir.to_string_lossy().into_owned(),
                name: name.to_string(),
                reply,
            })
            .is_err()
        {
            return PathBuf::from(join_remote_path(&dest_dir.to_string_lossy(), name));
        }
        rx.await
            .unwrap_or_else(|_| PathBuf::from(join_remote_path(&dest_dir.to_string_lossy(), name)))
    }

    pub async fn create_file(&self, dir: &Path, name: &str) -> Result<PathBuf> {
        let valid = validate_remote_name(name)?.to_string();
        let (reply, rx) = oneshot::channel();
        self.sftp_tx
            .send(SftpCommand::CreateFile {
                dir: dir.to_string_lossy().into_owned(),
                name: valid,
                reply,
            })
            .map_err(|_| anyhow!("SFTP session closed"))?;
        rx.await.map_err(|_| anyhow!("SFTP session closed"))?
    }

    pub async fn create_dir(&self, dir: &Path, name: &str) -> Result<PathBuf> {
        let valid = validate_remote_name(name)?.to_string();
        let (reply, rx) = oneshot::channel();
        self.sftp_tx
            .send(SftpCommand::CreateDir {
                dir: dir.to_string_lossy().into_owned(),
                name: valid,
                reply,
            })
            .map_err(|_| anyhow!("SFTP session closed"))?;
        rx.await.map_err(|_| anyhow!("SFTP session closed"))?
    }

    pub async fn rename_entry(&self, src: &Path, new_name: &str) -> Result<PathBuf> {
        let valid = validate_remote_name(new_name)?.to_string();
        let (reply, rx) = oneshot::channel();
        self.sftp_tx
            .send(SftpCommand::RenameEntry {
                src: src.to_path_buf(),
                new_name: valid,
                reply,
            })
            .map_err(|_| anyhow!("SFTP session closed"))?;
        rx.await.map_err(|_| anyhow!("SFTP session closed"))?
    }

    pub async fn delete_entries(&self, targets: &[PathBuf]) -> Result<usize> {
        self.delete_entries_with_progress(targets, None).await
    }

    pub async fn delete_entries_with_progress(
        &self,
        targets: &[PathBuf],
        progress_tx: Option<mpsc::UnboundedSender<TransferProgress>>,
    ) -> Result<usize> {
        let (reply, rx) = oneshot::channel();
        let transport = format!("SSH {}", self.display_label());
        self.sftp_tx
            .send(SftpCommand::DeleteEntries {
                targets: targets.to_vec(),
                progress: progress_tx.map(|tx| (tx, transport)),
                reply,
            })
            .map_err(|_| anyhow!("SFTP session closed"))?;
        rx.await.map_err(|_| anyhow!("SFTP session closed"))?
    }

    pub async fn move_remote_entries(&self, sources: &[PathBuf], dest_dir: &Path) -> Result<usize> {
        let (reply, rx) = oneshot::channel();
        self.sftp_tx
            .send(SftpCommand::MoveEntries {
                sources: sources.to_vec(),
                dest_dir: dest_dir.to_path_buf(),
                reply,
            })
            .map_err(|_| anyhow!("SFTP session closed"))?;
        rx.await.map_err(|_| anyhow!("SFTP session closed"))?
    }

    pub async fn copy_remote_entries_with_progress(
        &self,
        sources: &[PathBuf],
        dest_dir: &Path,
        progress_tx: Option<mpsc::UnboundedSender<TransferProgress>>,
    ) -> Result<usize> {
        let transport = format!("SSH {}", self.display_label());
        let mut reporter = progress_tx.map(|tx| {
            let mut p = TransferProgress::new(TransferKind::RemoteCopy, transport, true);
            p.scanning = true;
            p.files_total = sources.len();
            ProgressReporter::new(Some(tx), p)
        });

        let mut planned: Vec<(PathBuf, String, u64)> = Vec::with_capacity(sources.len());
        let mut bytes_total = 0u64;
        for src in sources {
            let Some(name) = src.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let src_bytes = match self.stat_entry(src).await {
                Ok(entry) if !entry.is_dir => entry.size,
                Ok(_) => self.remote_du_bytes(src).await.unwrap_or(0),
                Err(_) => 0,
            };
            bytes_total = bytes_total.saturating_add(src_bytes);
            planned.push((src.clone(), name.to_string(), src_bytes));
            if let Some(ref mut r) = reporter {
                r.progress.files_total = planned.len();
                r.progress.bytes_total = bytes_total;
                r.emit_throttled();
            }
        }

        if let Some(ref mut r) = reporter {
            r.progress.scanning = false;
            r.progress.files_total = planned.len();
            r.progress.bytes_total = bytes_total;
            r.emit_now();
        }

        let mut count = 0usize;
        let mut completed_bytes = 0u64;
        for (src, name, src_bytes) in planned {
            let dst = self.unique_remote_path(dest_dir, &name).await;
            if let Some(ref mut r) = reporter {
                r.set_current_item(name.clone());
            }
            let remote_cmd = format!(
                "cp -a -n -- {} {}",
                shell_quote(&src.to_string_lossy()),
                shell_quote(&dst.to_string_lossy())
            );
            let mut child = self.spawn_remote_command(&remote_cmd)?;
            let mut stderr_pipe = child.stderr.take();
            let mut poll = tokio::time::interval_at(
                tokio::time::Instant::now() + Duration::from_millis(400),
                Duration::from_millis(400),
            );
            poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            let status = loop {
                tokio::select! {
                    st = child.wait() => break st?,
                    _ = poll.tick(), if src_bytes > 0 && reporter.is_some() => {
                        if let Some(dst_bytes) = self.remote_du_bytes(&dst).await
                            && let Some(ref mut r) = reporter
                        {
                            r.progress.bytes_done = completed_bytes.saturating_add(dst_bytes.min(src_bytes));
                            r.emit_now();
                        }
                    }
                }
            };

            if !status.success() {
                let mut err_buf = Vec::new();
                if let Some(ref mut pipe) = stderr_pipe {
                    let _ = pipe.read_to_end(&mut err_buf).await;
                }
                let err = String::from_utf8_lossy(&err_buf);
                bail!("remote copy failed: {}", err.trim());
            }

            completed_bytes = completed_bytes.saturating_add(src_bytes);
            count += 1;
            if let Some(ref mut r) = reporter {
                r.progress.bytes_done = completed_bytes;
                r.progress.files_done = count;
                r.emit_now();
            }
        }
        Ok(count)
    }

    fn spawn_remote_command(&self, shell_cmd: &str) -> Result<Child> {
        self.spawn_remote_command_with_stdio(shell_cmd, Stdio::null())
    }

    /// Spawns a remote shell command with both stdout and stderr piped (used for
    /// streaming progress from remote `rsync` runs).
    pub fn spawn_remote_command_piped(&self, shell_cmd: &str) -> Result<Child> {
        self.spawn_remote_command_with_stdio(shell_cmd, Stdio::piped())
    }

    fn spawn_remote_command_with_stdio(&self, shell_cmd: &str, stdout: Stdio) -> Result<Child> {
        let mut cmd = Command::new("ssh");
        cmd.args([
            "-T",
            "-o",
            "BatchMode=yes",
            "-o",
            "ControlMaster=no",
            "-o",
            &format!("ControlPath={}", self.control_socket().display()),
        ]);
        self.target.push_port_args(&mut cmd);
        cmd.arg("--")
            .arg(self.target.ssh_destination())
            .arg(shell_cmd)
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        Ok(cmd.spawn()?)
    }

    /// Builds the `-e` SSH transport command passed to `rsync` so transfers reuse
    /// this session's authenticated OpenSSH ControlMaster socket.
    pub fn rsync_rsh_command(&self) -> String {
        let socket = self.control_socket();
        let sock = socket.to_string_lossy();
        let cp_arg = if sock.contains(' ') {
            shell_quote(&format!("ControlPath={sock}"))
        } else {
            format!("ControlPath={sock}")
        };
        let mut parts = vec![
            "ssh".to_string(),
            "-o".to_string(),
            "BatchMode=yes".to_string(),
            "-o".to_string(),
            "ControlMaster=no".to_string(),
            "-o".to_string(),
            cp_arg,
        ];
        if let Some(port) = self.target.port {
            parts.push("-p".to_string());
            parts.push(port.to_string());
        }
        parts.join(" ")
    }

    pub async fn run_remote_command(&self, shell_cmd: &str) -> Result<std::process::Output> {
        let mut cmd = Command::new("ssh");
        cmd.args([
            "-T",
            "-o",
            "BatchMode=yes",
            "-o",
            "ControlMaster=no",
            "-o",
            &format!("ControlPath={}", self.control_socket().display()),
        ]);
        self.target.push_port_args(&mut cmd);
        cmd.arg("--")
            .arg(self.target.ssh_destination())
            .arg(shell_cmd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        Ok(cmd.output().await?)
    }

    /// Spawns `ssh ... cat <remote_file>` so local `ffmpeg` can stream video directly over SSH.
    pub fn spawn_cat_stream(&self, remote_path: &Path) -> Result<Child> {
        let mut cmd = Command::new("ssh");
        cmd.args([
            "-T",
            "-o",
            "BatchMode=yes",
            "-o",
            "ControlMaster=no",
            "-o",
            &format!("ControlPath={}", self.control_socket().display()),
        ]);
        self.target.push_port_args(&mut cmd);
        cmd.arg("--")
            .arg(self.target.ssh_destination())
            .arg(format!(
                "cat -- {}",
                shell_quote(&remote_path.to_string_lossy())
            ))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        Ok(cmd.spawn()?)
    }

    /// Builds a foreground interactive `ssh -t` command for `$` remote subshell.
    pub fn build_subshell_command(&self, remote_cwd: &Path) -> std::process::Command {
        let mut cmd = std::process::Command::new("ssh");
        cmd.args([
            "-t",
            "-o",
            "ControlMaster=no",
            "-o",
            &format!("ControlPath={}", self.control_socket().display()),
        ]);
        self.target.push_port_args_std(&mut cmd);
        let remote_cmd = format!(
            "cd -- {} && exec \"${{SHELL:-/bin/sh}}\" -l",
            shell_quote(&remote_cwd.to_string_lossy())
        );
        cmd.arg("--")
            .arg(self.target.ssh_destination())
            .arg(remote_cmd);
        cmd
    }

    /// Builds a foreground interactive `ssh -t` command for `edit_mode = "remote"`.
    pub fn build_remote_editor_command(
        &self,
        editor: &str,
        remote_file: &Path,
    ) -> std::process::Command {
        let mut cmd = std::process::Command::new("ssh");
        cmd.args([
            "-t",
            "-o",
            "ControlMaster=no",
            "-o",
            &format!("ControlPath={}", self.control_socket().display()),
        ]);
        self.target.push_port_args_std(&mut cmd);
        let remote_cmd = format!(
            "{} -- {}",
            editor,
            shell_quote(&remote_file.to_string_lossy())
        );
        cmd.arg("--")
            .arg(self.target.ssh_destination())
            .arg(remote_cmd);
        cmd
    }

    pub async fn remote_du_bytes(&self, remote_dir: &Path) -> Option<u64> {
        let q = shell_quote(&remote_dir.to_string_lossy());
        // GNU `du -sb` returns bytes; BSD/macOS fallback `du -sk` returns KiB.
        let cmd = format!(
            "du -sb -- {q} 2>/dev/null || du -sk -- {q} 2>/dev/null | awk '{{print $1 * 1024}}'"
        );
        let out = self.run_remote_command(&cmd).await.ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        text.split_whitespace().next()?.parse::<u64>().ok()
    }

    pub async fn remote_find_entries(
        &self,
        remote_cwd: &Path,
        show_hidden: bool,
    ) -> Result<Vec<(String, PathBuf, bool)>> {
        let q = shell_quote(&remote_cwd.to_string_lossy());
        let prune = if show_hidden {
            ""
        } else {
            "-not -path '*/.*' "
        };
        // Output `d\t<rel>` or `f\t<rel>` up to 5000 entries for fast fuzzy search.
        let cmd = format!(
            "cd -- {q} && find . -maxdepth 5 {prune}-mindepth 1 \\( -type d -printf 'd\\t%P\\n' -o -printf 'f\\t%P\\n' \\) 2>/dev/null | head -n 5000"
        );
        let out = self.run_remote_command(&cmd).await?;
        let text = String::from_utf8_lossy(&out.stdout);
        let cwd_str = remote_cwd.to_string_lossy();
        let mut results = Vec::new();
        for line in text.lines() {
            let Some((kind, rel)) = line.split_once('\t') else {
                continue;
            };
            if rel.is_empty() {
                continue;
            }
            let is_dir = kind == "d";
            let full = PathBuf::from(join_remote_path(&cwd_str, rel));
            results.push((rel.to_string(), full, is_dir));
        }
        Ok(results)
    }

    /// Gracefully closes the multiplexed OpenSSH ControlMaster and removes temp cache files.
    pub fn shutdown(&self) {
        let mut cmd = std::process::Command::new("ssh");
        cmd.args([
            "-O",
            "exit",
            "-o",
            &format!("ControlPath={}", self.control_socket().display()),
        ]);
        self.target.push_port_args_std(&mut cmd);
        let _ = cmd
            .arg("--")
            .arg(self.target.ssh_destination())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = fs::remove_file(self.control_socket());
    }
}

impl Drop for SshSession {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn stderr_needs_interactive_auth(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("permission denied")
        || lower.contains("host key verification failed")
        || lower.contains("passphrase")
        || lower.contains("password")
        || lower.contains("keyboard-interactive")
        || lower.contains("authentication")
        || lower.contains("verification")
        || lower.contains("publickey")
        || lower.contains("user presence")
        || lower.contains("enter pin")
}

fn is_transport_error(err: &anyhow::Error) -> bool {
    if err.downcast_ref::<SftpStatusError>().is_some() {
        return false;
    }
    let msg = format!("{err:#}").to_ascii_lowercase();
    msg.contains("closed")
        || msg.contains("eof")
        || msg.contains("broken pipe")
        || msg.contains("reset by peer")
        || msg.contains("mismatch")
        || msg.contains("invalid sftp packet")
}

async fn run_sftp_actor(
    mut channel: SftpChannel,
    reconnect_info: Option<(SshTarget, PathBuf)>,
    mut rx: mpsc::UnboundedReceiver<SftpCommand>,
) {
    while let Some(cmd) = rx.recv().await {
        if cmd.is_cancelled() {
            continue;
        }
        match cmd {
            SftpCommand::ResolveInitialDir {
                expanded,
                fallback_home,
                reply,
            } => {
                let mut res =
                    resolve_dir_on_client(&mut channel.client, &expanded, &fallback_home).await;
                if let Err(ref e) = res
                    && is_transport_error(e)
                    && try_reopen_channel(&mut channel, &reconnect_info).await
                {
                    res =
                        resolve_dir_on_client(&mut channel.client, &expanded, &fallback_home).await;
                }
                let _ = reply.send(res);
            }
            SftpCommand::ListEntries {
                dir,
                show_hidden,
                sort_mode,
                reply,
            } => {
                let mut res = list_entries_on_client(
                    &mut channel.client,
                    &dir,
                    show_hidden,
                    sort_mode,
                    || reply.is_closed(),
                )
                .await;
                if let Err(ref e) = res
                    && !reply.is_closed()
                    && is_transport_error(e)
                    && try_reopen_channel(&mut channel, &reconnect_info).await
                {
                    res = list_entries_on_client(
                        &mut channel.client,
                        &dir,
                        show_hidden,
                        sort_mode,
                        || reply.is_closed(),
                    )
                    .await;
                }
                let _ = reply.send(res);
            }
            SftpCommand::StatEntry { path, reply } => {
                let mut res = stat_entry_on_client(&mut channel.client, &path).await;
                if let Err(ref e) = res
                    && !reply.is_closed()
                    && is_transport_error(e)
                    && try_reopen_channel(&mut channel, &reconnect_info).await
                {
                    res = stat_entry_on_client(&mut channel.client, &path).await;
                }
                let _ = reply.send(res);
            }
            SftpCommand::ReadPrefix {
                path,
                max_bytes,
                reply,
            } => {
                let mut res = channel
                    .client
                    .read_prefix_cancellable(&path, max_bytes, || reply.is_closed())
                    .await;
                if let Err(ref e) = res
                    && !reply.is_closed()
                    && is_transport_error(e)
                    && try_reopen_channel(&mut channel, &reconnect_info).await
                {
                    res = channel
                        .client
                        .read_prefix_cancellable(&path, max_bytes, || reply.is_closed())
                        .await;
                }
                let _ = reply.send(res);
            }
            SftpCommand::DownloadFile {
                expected_size,
                remote_path,
                local_path,
                progress,
                reply,
            } => {
                let mut reporter = progress.map(|(tx, transport, name, size)| {
                    let mut p = TransferProgress::new(TransferKind::Download, transport, true);
                    p.files_total = 1;
                    p.bytes_total = size;
                    p.current_item = name;
                    ProgressReporter::new(Some(tx), p)
                });
                let mut res = channel
                    .client
                    .download_file_with_progress(
                        &remote_path,
                        &local_path,
                        Some(expected_size),
                        || reply.is_closed(),
                        |delta| {
                            if let Some(ref mut r) = reporter {
                                r.add_bytes(delta);
                            }
                        },
                    )
                    .await;
                if let Err(ref e) = res
                    && !reply.is_closed()
                    && is_transport_error(e)
                    && try_reopen_channel(&mut channel, &reconnect_info).await
                {
                    if let Some(ref mut r) = reporter {
                        r.progress.bytes_done = 0;
                        r.emit_now();
                    }
                    res = channel
                        .client
                        .download_file_with_progress(
                            &remote_path,
                            &local_path,
                            Some(expected_size),
                            || reply.is_closed(),
                            |delta| {
                                if let Some(ref mut r) = reporter {
                                    r.add_bytes(delta);
                                }
                            },
                        )
                        .await;
                }
                if res.is_ok()
                    && let Some(ref mut r) = reporter
                {
                    r.finish_file();
                    r.emit_now();
                }
                let _ = reply.send(res);
            }
            SftpCommand::UploadFile {
                local_path,
                remote_path,
                progress,
                reply,
            } => {
                let mut reporter = progress.map(|(tx, transport)| {
                    let mut p = TransferProgress::new(TransferKind::Upload, transport, true);
                    p.files_total = 1;
                    p.bytes_total = std::fs::metadata(&local_path).map(|m| m.len()).unwrap_or(0);
                    p.current_item = local_path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    ProgressReporter::new(Some(tx), p)
                });
                let res = channel
                    .client
                    .upload_file_with_progress(&local_path, &remote_path, true, |delta| {
                        if let Some(ref mut r) = reporter {
                            r.add_bytes(delta);
                        }
                    })
                    .await;
                if res.is_ok()
                    && let Some(ref mut r) = reporter
                {
                    r.finish_file();
                    r.emit_now();
                }
                if let Err(ref e) = res
                    && is_transport_error(e)
                {
                    let _ = try_reopen_channel(&mut channel, &reconnect_info).await;
                }
                let _ = reply.send(res);
            }
            SftpCommand::DownloadBatch {
                items,
                progress,
                reply,
            } => {
                let mut reporter = progress.map(|(tx, kind, transport)| {
                    ProgressReporter::new(Some(tx), TransferProgress::new(kind, transport, true))
                });
                let res = channel
                    .client
                    .download_batch_with_progress(&items, reporter.as_mut())
                    .await;
                if let Err(ref e) = res
                    && is_transport_error(e)
                {
                    let _ = try_reopen_channel(&mut channel, &reconnect_info).await;
                }
                let _ = reply.send(res);
            }
            SftpCommand::UploadBatch {
                items,
                progress,
                reply,
            } => {
                let mut reporter = progress.map(|(tx, kind, transport)| {
                    ProgressReporter::new(Some(tx), TransferProgress::new(kind, transport, true))
                });
                let res = channel
                    .client
                    .upload_batch_with_progress(&items, reporter.as_mut())
                    .await;
                if let Err(ref e) = res
                    && is_transport_error(e)
                {
                    let _ = try_reopen_channel(&mut channel, &reconnect_info).await;
                }
                let _ = reply.send(res);
            }
            SftpCommand::ReopenChannel { reply } => {
                let res = match reconnect_info {
                    Some((ref target, ref sock)) => {
                        match SshSession::spawn_sftp_channel(target, sock).await {
                            Ok(fresh) => {
                                channel = fresh;
                                Ok(())
                            }
                            Err(e) => Err(e),
                        }
                    }
                    None => Ok(()),
                };
                let _ = reply.send(res);
            }
            SftpCommand::UniqueRemotePath {
                dest_dir,
                name,
                reply,
            } => {
                let path =
                    unique_remote_path_on_client(&mut channel.client, &dest_dir, &name).await;
                let _ = reply.send(path);
            }
            SftpCommand::CreateFile { dir, name, reply } => {
                let res = async {
                    let dst = join_remote_path(&dir, &name);
                    if channel.client.exists(&dst).await {
                        bail!("'{name}' already exists");
                    }
                    channel.client.touch_empty(&dst).await?;
                    Ok(PathBuf::from(dst))
                }
                .await;
                let _ = reply.send(res);
            }
            SftpCommand::CreateDir { dir, name, reply } => {
                let res = async {
                    let dst = join_remote_path(&dir, &name);
                    if channel.client.exists(&dst).await {
                        bail!("'{name}' already exists");
                    }
                    channel.client.mkdir(&dst).await?;
                    Ok(PathBuf::from(dst))
                }
                .await;
                let _ = reply.send(res);
            }
            SftpCommand::RenameEntry {
                src,
                new_name,
                reply,
            } => {
                let res = async {
                    let parent = src.parent().context("cannot rename root path")?;
                    let dst = join_remote_path(&parent.to_string_lossy(), &new_name);
                    let src_str = src.to_string_lossy().into_owned();
                    if dst == src_str {
                        return Ok(PathBuf::from(dst));
                    }
                    if channel.client.exists(&dst).await {
                        bail!("'{new_name}' already exists");
                    }
                    channel.client.rename(&src_str, &dst).await?;
                    Ok(PathBuf::from(dst))
                }
                .await;
                let _ = reply.send(res);
            }
            SftpCommand::DeleteEntries {
                targets,
                progress,
                reply,
            } => {
                let mut reporter = progress.map(|(tx, transport)| {
                    ProgressReporter::new(
                        Some(tx),
                        TransferProgress::new(TransferKind::Delete, transport, true),
                    )
                });
                let roots: Vec<String> = targets
                    .iter()
                    .map(|t| t.to_string_lossy().into_owned())
                    .collect();
                let res = channel
                    .client
                    .remove_batch_with_progress(&roots, reporter.as_mut())
                    .await;
                if let Err(ref e) = res
                    && is_transport_error(e)
                {
                    let _ = try_reopen_channel(&mut channel, &reconnect_info).await;
                }
                let _ = reply.send(res);
            }
            SftpCommand::MoveEntries {
                sources,
                dest_dir,
                reply,
            } => {
                let res = async {
                    let mut count = 0;
                    let dest_str = dest_dir.to_string_lossy().into_owned();
                    for src in &sources {
                        if src.parent() == Some(dest_dir.as_path()) {
                            continue;
                        }
                        let Some(name) = src.file_name().and_then(|n| n.to_str()) else {
                            continue;
                        };
                        let dst =
                            unique_remote_path_on_client(&mut channel.client, &dest_str, name)
                                .await;
                        channel
                            .client
                            .rename(&src.to_string_lossy(), &dst.to_string_lossy())
                            .await?;
                        count += 1;
                    }
                    Ok(count)
                }
                .await;
                let _ = reply.send(res);
            }
        }
    }
}

async fn try_reopen_channel(
    channel: &mut SftpChannel,
    reconnect_info: &Option<(SshTarget, PathBuf)>,
) -> bool {
    let Some((target, sock)) = reconnect_info else {
        return false;
    };
    if let Ok(fresh) = SshSession::spawn_sftp_channel(target, sock).await {
        *channel = fresh;
        true
    } else {
        false
    }
}

async fn resolve_dir_on_client(
    client: &mut SftpClient,
    expanded: &str,
    fallback_home: &Path,
) -> Result<PathBuf> {
    let resolved = client.realpath(expanded).await?;
    let attrs = client.stat(&resolved).await?;
    if attrs.is_dir() {
        Ok(PathBuf::from(resolved))
    } else {
        let p = PathBuf::from(&resolved);
        Ok(p.parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| fallback_home.to_path_buf()))
    }
}

async fn list_entries_on_client<F>(
    client: &mut SftpClient,
    dir_str: &str,
    show_hidden: bool,
    sort_mode: SortMode,
    is_cancelled: F,
) -> Result<Vec<FileEntry>>
where
    F: Fn() -> bool,
{
    let raw_entries = client
        .readdir(dir_str)
        .await
        .with_context(|| format!("failed to list remote directory {dir_str}"))?;

    let mut entries = Vec::with_capacity(raw_entries.len());
    for item in raw_entries {
        if is_cancelled() {
            bail!("cancelled");
        }
        if !show_hidden && item.name.starts_with('.') {
            continue;
        }
        let full_str = join_remote_path(dir_str, &item.name);
        let is_symlink = item.attrs.is_symlink();
        let (symlink_target, effective_attrs) = if is_symlink {
            let target = client.readlink(&full_str).await.ok().map(PathBuf::from);
            let eff = client.stat(&full_str).await.unwrap_or(item.attrs);
            (target, eff)
        } else {
            (None, item.attrs)
        };

        let path = PathBuf::from(&full_str);
        let is_dir = effective_attrs.is_dir();
        let kind = FileKind::classify(&path, is_dir);
        entries.push(FileEntry {
            path,
            name: item.name,
            is_dir,
            is_symlink,
            symlink_target,
            size: effective_attrs.size.unwrap_or(0),
            dir_size: None,
            modified: effective_attrs.modified_time(),
            mode: effective_attrs.permissions.unwrap_or(0o644),
            kind,
        });
    }

    sort_entries(&mut entries, sort_mode);
    Ok(entries)
}

async fn stat_entry_on_client(client: &mut SftpClient, remote_path: &Path) -> Result<FileEntry> {
    let path_str = remote_path.to_string_lossy().into_owned();
    let lattrs = client.lstat(&path_str).await?;
    let is_symlink = lattrs.is_symlink();
    let (symlink_target, eff) = if is_symlink {
        let target = client.readlink(&path_str).await.ok().map(PathBuf::from);
        let s = client.stat(&path_str).await.unwrap_or(lattrs);
        (target, s)
    } else {
        (None, lattrs)
    };
    let is_dir = eff.is_dir();
    let name = remote_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path_str.clone());
    Ok(FileEntry {
        path: remote_path.to_path_buf(),
        name,
        is_dir,
        is_symlink,
        symlink_target,
        size: eff.size.unwrap_or(0),
        dir_size: None,
        modified: eff.modified_time(),
        mode: eff.permissions.unwrap_or(0o644),
        kind: FileKind::classify(remote_path, is_dir),
    })
}

async fn unique_remote_path_on_client(
    client: &mut SftpClient,
    dir_str: &str,
    name: &str,
) -> PathBuf {
    let first = join_remote_path(dir_str, name);
    if !client.exists(&first).await {
        return PathBuf::from(first);
    }
    let (stem, ext) = split_stem_ext(name);
    for idx in 1..10_000u32 {
        let candidate_name = match ext {
            Some(e) => format!("{stem} ({idx}).{e}"),
            None => format!("{stem} ({idx})"),
        };
        let candidate = join_remote_path(dir_str, &candidate_name);
        if !client.exists(&candidate).await {
            return PathBuf::from(candidate);
        }
    }
    PathBuf::from(first)
}

pub fn shell_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn validate_remote_name(name: &str) -> Result<&str> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        bail!("name cannot be empty");
    }
    if trimmed == "." || trimmed == ".." {
        bail!("invalid name '{trimmed}'");
    }
    if trimmed.contains('/') || trimmed.contains('\0') {
        bail!("name cannot contain path separators");
    }
    Ok(trimmed)
}

fn split_stem_ext(name: &str) -> (&str, Option<&str>) {
    if let Some((stem, ext)) = name.rsplit_once('.')
        && !stem.is_empty()
    {
        return (stem, Some(ext));
    }
    (name, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_option_like_ssh_targets() {
        for raw in [
            "-host",
            "user@-host",
            "ssh://-host/path",
            "-user@host:/path",
            "ssh://two hosts/file",
            "ssh://user@host\nother/path",
        ] {
            assert!(SshTarget::parse(raw, true).is_none(), "{raw}");
        }
        assert!(SshTarget::parse("ssh://user@[::1]:2222/a b", true).is_some());
    }

    #[test]
    fn parses_ssh_targets_in_url_scp_and_bare_forms() {
        let t1 = SshTarget::parse("ssh://alice@prod:2222/var/log", false).unwrap();
        assert_eq!(t1.user.as_deref(), Some("alice"));
        assert_eq!(t1.host, "prod");
        assert_eq!(t1.port, Some(2222));
        assert_eq!(t1.initial_path.as_deref(), Some("/var/log"));

        let t2 = SshTarget::parse("bob@10.0.0.5:/etc/nginx", false).unwrap();
        assert_eq!(t2.user.as_deref(), Some("bob"));
        assert_eq!(t2.host, "10.0.0.5");
        assert_eq!(t2.initial_path.as_deref(), Some("/etc/nginx"));

        let t3 = SshTarget::parse("mybox", false);
        assert!(t3.is_none());

        let t4 = SshTarget::parse("mybox", true).unwrap();
        assert_eq!(t4.host, "mybox");
        assert_eq!(t4.user, None);
        assert_eq!(t4.initial_path, None);

        let t5 = SshTarget::parse("[::1]:/tmp", false).unwrap();
        assert_eq!(t5.host, "::1");
        assert_eq!(t5.initial_path.as_deref(), Some("/tmp"));

        assert!(SshTarget::parse("/local/path/with:colon", false).is_none());
        assert!(SshTarget::parse("./rel:file", false).is_none());
    }

    #[test]
    fn parses_ssh_config_hosts_ignoring_wildcards() {
        let sample = r#"
# Comment
Host devbox staging
    User alice

Host *.internal !bastion
    ProxyJump jump

Host prod
    HostName 10.0.0.10
"#;
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut visited = HashSet::new();
        parse_ssh_config_text(
            sample,
            Path::new("/nonexistent"),
            &mut out,
            &mut seen,
            &mut visited,
        );
        assert_eq!(out, vec!["devbox", "staging", "prod"]);
    }

    #[test]
    fn shell_quote_escapes_single_quotes() {
        assert_eq!(shell_quote("hello world"), "'hello world'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
    }

    #[test]
    fn detects_interactive_ssh_auth_errors() {
        assert!(stderr_needs_interactive_auth(
            "alice@prod: Permission denied (publickey,password)."
        ));
        assert!(stderr_needs_interactive_auth(
            "Host key verification failed."
        ));
        assert!(stderr_needs_interactive_auth(
            "Enter passphrase for key '/home/alice/.ssh/id_ed25519':"
        ));
        assert!(stderr_needs_interactive_auth(
            "Confirm user presence for key ED25519-SK"
        ));
        assert!(!stderr_needs_interactive_auth(
            "ssh: Could not resolve hostname nope.invalid: Name or service not known"
        ));
        assert!(!stderr_needs_interactive_auth(
            "ssh: connect to host 10.0.0.5 port 22: Connection refused"
        ));
    }

    #[tokio::test]
    async fn aborting_in_flight_sftp_preview_never_desyncs_session() {
        let server_bin = [
            "/usr/lib/openssh/sftp-server",
            "/usr/libexec/openssh/sftp-server",
            "/usr/libexec/sftp-server",
            "/usr/lib/ssh/sftp-server",
        ]
        .into_iter()
        .find(|p| Path::new(p).is_file());
        let Some(server_bin) = server_bin else {
            return;
        };

        let mut proc = Command::new(server_bin)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdout = proc.stdout.take().unwrap();
        let stdin = proc.stdin.take().unwrap();
        let mut client = SftpClient::new(stdout, stdin);
        assert_eq!(client.init().await.unwrap(), 3);

        let dir = tempfile::TempDir::new().unwrap();
        let big = dir.path().join("big.txt");
        // Write 1 MiB file so read_prefix requires multiple 64 KiB SFTP chunks.
        std::fs::write(&big, vec![b'a'; 1024 * 1024]).unwrap();

        let (sftp_tx, sftp_rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            run_sftp_actor(
                SftpChannel {
                    client,
                    _child: proc,
                },
                None,
                sftp_rx,
            )
            .await;
        });

        let session = Arc::new(SshSession {
            id: 999,
            target: SshTarget {
                user: None,
                host: "local-test".to_string(),
                port: None,
                initial_path: None,
            },
            remote_home: dir.path().to_path_buf(),
            control_dir: private_tempdir_in(std::env::temp_dir()).unwrap(),
            cache_dir: private_tempdir_in(std::env::temp_dir()).unwrap(),
            sftp_tx,
        });

        // The size limit must also be enforced on the actor path without a progress reporter.
        assert!(session.fetch_to_cache(&big, 1024, None).await.is_err());
        assert_eq!(
            std::fs::read_dir(session.cache_dir.path()).unwrap().count(),
            0
        );

        // Rapidly start and abort 25 overlapping SFTP requests, simulating fast j/k preview scrolling.
        for _ in 0..25 {
            let s = Arc::clone(&session);
            let p = big.clone();
            let h = tokio::spawn(async move {
                let _ = s.read_prefix(&p, 512 * 1024).await;
            });
            tokio::task::yield_now().await;
            h.abort();
        }

        // Session MUST stay completely synchronized and list the directory cleanly afterward!
        let entries = session
            .list_entries(dir.path(), false, SortMode::Name)
            .await
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "big.txt");
    }
}
