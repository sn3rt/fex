pub mod sftp;

use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

use crate::fs_entry::{FileEntry, FileKind, SortMode, sort_entries};
use crate::remote::sftp::{SftpClient, join_remote_path};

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

/// Active multiplexed OpenSSH + SFTP v3 session.
pub struct SshSession {
    pub id: u64,
    pub target: SshTarget,
    pub remote_home: PathBuf,
    control_socket: PathBuf,
    cache_dir: PathBuf,
    sftp: Mutex<SftpChannel>,
}

impl SshSession {
    fn make_control_socket(target: &SshTarget, id: u64) -> Result<PathBuf> {
        // Keep socket path short (< 90 bytes) for Unix domain socket SUN_LEN limits.
        let base = std::env::var("XDG_RUNTIME_DIR")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("fex-ssh");
        fs::create_dir_all(&base)
            .with_context(|| format!("failed to create SSH socket dir {}", base.display()))?;
        let mut h = DefaultHasher::new();
        target.ssh_destination().hash(&mut h);
        target.port.hash(&mut h);
        std::process::id().hash(&mut h);
        id.hash(&mut h);
        Ok(base.join(format!("cm-{:012x}.sock", h.finish() & 0xFFFF_FFFF_FFFF)))
    }

    fn make_cache_dir(id: u64) -> Result<PathBuf> {
        let dir = std::env::temp_dir().join(format!("fex-remote-{}-{id}", std::process::id()));
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    /// Tries non-interactive key/agent auth (`BatchMode=yes`). Returns
    /// `ConnectOutcome::NeedsInteractiveAuth` if OpenSSH needs a password,
    /// passphrase, host-key prompt, or 2FA.
    pub async fn connect_non_interactive(
        target: SshTarget,
        control_persist: u64,
    ) -> Result<ConnectOutcome> {
        let id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        let sock = Self::make_control_socket(&target, id)?;
        let _ = fs::remove_file(&sock);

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
        cmd.arg(target.ssh_destination())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        let output = cmd
            .output()
            .await
            .context("failed to launch ssh (is openssh installed?)")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let lower = stderr.to_ascii_lowercase();
            let needs_prompt = lower.contains("permission denied")
                || lower.contains("host key verification failed")
                || lower.contains("passphrase")
                || lower.contains("keyboard-interactive")
                || lower.contains("authentication");
            if needs_prompt {
                return Ok(ConnectOutcome::NeedsInteractiveAuth);
            }
            let msg = stderr.trim();
            if msg.is_empty() {
                bail!("ssh failed with status {}", output.status);
            }
            bail!("ssh failed: {msg}");
        }

        let session = Self::open_on_existing_master(id, target, sock).await?;
        Ok(ConnectOutcome::Connected(Arc::new(session)))
    }

    /// Establishes the OpenSSH ControlMaster interactively (must be called while
    /// the TUI is suspended in cooked terminal mode).
    pub fn establish_master_interactive(
        target: &SshTarget,
        control_persist: u64,
    ) -> Result<(u64, PathBuf)> {
        let id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        let sock = Self::make_control_socket(target, id)?;
        let _ = fs::remove_file(&sock);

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
        cmd.arg(target.ssh_destination());

        let status = cmd
            .status()
            .context("failed to run interactive ssh authentication")?;
        if !status.success() {
            let _ = fs::remove_file(&sock);
            bail!("SSH authentication cancelled or failed ({status})");
        }
        Ok((id, sock))
    }

    pub async fn open_on_existing_master(
        id: u64,
        target: SshTarget,
        control_socket: PathBuf,
    ) -> Result<Self> {
        let cache_dir = Self::make_cache_dir(id)?;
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
            .arg(target.ssh_destination())
            .args(["-s", "sftp"])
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
        let remote_home = PathBuf::from(client.realpath(".").await.unwrap_or_else(|_| "/".into()));

        Ok(Self {
            id,
            target,
            remote_home,
            control_socket,
            cache_dir,
            sftp: Mutex::new(SftpChannel {
                client,
                _child: proc,
            }),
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
        let mut guard = self.sftp.lock().await;
        let resolved = guard.client.realpath(&expanded).await?;
        let attrs = guard.client.stat(&resolved).await?;
        if attrs.is_dir() {
            Ok(PathBuf::from(resolved))
        } else {
            let p = PathBuf::from(&resolved);
            Ok(p.parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| self.remote_home.clone()))
        }
    }

    pub async fn list_entries(
        &self,
        dir: &Path,
        show_hidden: bool,
        sort_mode: SortMode,
    ) -> Result<Vec<FileEntry>> {
        let dir_str = dir.to_string_lossy().into_owned();
        let mut guard = self.sftp.lock().await;
        let raw_entries = guard
            .client
            .readdir(&dir_str)
            .await
            .with_context(|| format!("failed to list remote directory {dir_str}"))?;

        let mut entries = Vec::with_capacity(raw_entries.len());
        for item in raw_entries {
            if !show_hidden && item.name.starts_with('.') {
                continue;
            }
            let full_str = join_remote_path(&dir_str, &item.name);
            let is_symlink = item.attrs.is_symlink();
            let (symlink_target, effective_attrs) = if is_symlink {
                let target = guard
                    .client
                    .readlink(&full_str)
                    .await
                    .ok()
                    .map(PathBuf::from);
                let eff = guard.client.stat(&full_str).await.unwrap_or(item.attrs);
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

    pub async fn stat_entry(&self, remote_path: &Path) -> Result<FileEntry> {
        let path_str = remote_path.to_string_lossy().into_owned();
        let mut guard = self.sftp.lock().await;
        let lattrs = guard.client.lstat(&path_str).await?;
        let is_symlink = lattrs.is_symlink();
        let (symlink_target, eff) = if is_symlink {
            let target = guard
                .client
                .readlink(&path_str)
                .await
                .ok()
                .map(PathBuf::from);
            let s = guard.client.stat(&path_str).await.unwrap_or(lattrs);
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

    pub async fn read_prefix(
        &self,
        remote_path: &Path,
        max_bytes: usize,
    ) -> Result<(Vec<u8>, bool)> {
        let path_str = remote_path.to_string_lossy().into_owned();
        let mut guard = self.sftp.lock().await;
        guard.client.read_prefix(&path_str, max_bytes).await
    }

    /// Downloads a remote file into the per-session cache directory (keyed by path, size, mtime)
    /// so repeated previews or opens are instant.
    pub async fn fetch_to_cache(
        &self,
        remote_path: &Path,
        size: u64,
        mtime: Option<SystemTime>,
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
        let cached = self.cache_dir.join(format!("{:016x}-{name}", h.finish()));
        if let Ok(meta) = fs::metadata(&cached)
            && meta.len() == size
        {
            return Ok(cached);
        }
        let tmp = cached.with_extension(format!("part-{}", std::process::id()));
        let path_str = remote_path.to_string_lossy().into_owned();
        let mut guard = self.sftp.lock().await;
        guard.client.download_file(&path_str, &tmp).await?;
        drop(guard);
        fs::rename(&tmp, &cached)?;
        Ok(cached)
    }

    pub async fn upload_file(&self, local_path: &Path, remote_path: &Path) -> Result<u64> {
        let path_str = remote_path.to_string_lossy().into_owned();
        let mut guard = self.sftp.lock().await;
        guard.client.upload_file(local_path, &path_str).await
    }

    pub async fn download_recursive(&self, remote_path: &Path, local_dest: &Path) -> Result<()> {
        let path_str = remote_path.to_string_lossy().into_owned();
        let mut guard = self.sftp.lock().await;
        guard.client.download_recursive(&path_str, local_dest).await
    }

    pub async fn upload_recursive(&self, local_path: &Path, remote_dest: &Path) -> Result<()> {
        let path_str = remote_dest.to_string_lossy().into_owned();
        let mut guard = self.sftp.lock().await;
        guard.client.upload_recursive(local_path, &path_str).await
    }

    pub async fn unique_remote_path(&self, dest_dir: &Path, name: &str) -> PathBuf {
        let dir_str = dest_dir.to_string_lossy().into_owned();
        let mut guard = self.sftp.lock().await;
        let first = join_remote_path(&dir_str, name);
        if !guard.client.exists(&first).await {
            return PathBuf::from(first);
        }
        let (stem, ext) = split_stem_ext(name);
        for idx in 1..10_000u32 {
            let candidate_name = match ext {
                Some(e) => format!("{stem} ({idx}).{e}"),
                None => format!("{stem} ({idx})"),
            };
            let candidate = join_remote_path(&dir_str, &candidate_name);
            if !guard.client.exists(&candidate).await {
                return PathBuf::from(candidate);
            }
        }
        PathBuf::from(first)
    }

    pub async fn create_file(&self, dir: &Path, name: &str) -> Result<PathBuf> {
        let valid = validate_remote_name(name)?;
        let dst = join_remote_path(&dir.to_string_lossy(), valid);
        let mut guard = self.sftp.lock().await;
        if guard.client.exists(&dst).await {
            bail!("'{valid}' already exists");
        }
        guard.client.touch_empty(&dst).await?;
        Ok(PathBuf::from(dst))
    }

    pub async fn create_dir(&self, dir: &Path, name: &str) -> Result<PathBuf> {
        let valid = validate_remote_name(name)?;
        let dst = join_remote_path(&dir.to_string_lossy(), valid);
        let mut guard = self.sftp.lock().await;
        if guard.client.exists(&dst).await {
            bail!("'{valid}' already exists");
        }
        guard.client.mkdir(&dst).await?;
        Ok(PathBuf::from(dst))
    }

    pub async fn rename_entry(&self, src: &Path, new_name: &str) -> Result<PathBuf> {
        let valid = validate_remote_name(new_name)?;
        let parent = src.parent().context("cannot rename root path")?;
        let dst = join_remote_path(&parent.to_string_lossy(), valid);
        let src_str = src.to_string_lossy().into_owned();
        if dst == src_str {
            return Ok(PathBuf::from(dst));
        }
        let mut guard = self.sftp.lock().await;
        if guard.client.exists(&dst).await {
            bail!("'{valid}' already exists");
        }
        guard.client.rename(&src_str, &dst).await?;
        Ok(PathBuf::from(dst))
    }

    pub async fn delete_entries(&self, targets: &[PathBuf]) -> Result<usize> {
        let mut guard = self.sftp.lock().await;
        let mut count = 0;
        for t in targets {
            guard.client.remove_recursive(&t.to_string_lossy()).await?;
            count += 1;
        }
        Ok(count)
    }

    pub async fn move_remote_entries(&self, sources: &[PathBuf], dest_dir: &Path) -> Result<usize> {
        let mut count = 0;
        for src in sources {
            if src.parent() == Some(dest_dir) {
                continue;
            }
            let Some(name) = src.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let dst = self.unique_remote_path(dest_dir, name).await;
            let mut guard = self.sftp.lock().await;
            guard
                .client
                .rename(&src.to_string_lossy(), &dst.to_string_lossy())
                .await?;
            count += 1;
        }
        Ok(count)
    }

    pub async fn copy_remote_entries(&self, sources: &[PathBuf], dest_dir: &Path) -> Result<usize> {
        let mut count = 0;
        for src in sources {
            let Some(name) = src.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let dst = self.unique_remote_path(dest_dir, name).await;
            let remote_cmd = format!(
                "cp -a -- {} {}",
                shell_quote(&src.to_string_lossy()),
                shell_quote(&dst.to_string_lossy())
            );
            let out = self.run_remote_command(&remote_cmd).await?;
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr);
                bail!("remote copy failed: {}", err.trim());
            }
            count += 1;
        }
        Ok(count)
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
            &format!("ControlPath={}", self.control_socket.display()),
        ]);
        self.target.push_port_args(&mut cmd);
        cmd.arg(self.target.ssh_destination())
            .arg("--")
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
            &format!("ControlPath={}", self.control_socket.display()),
        ]);
        self.target.push_port_args(&mut cmd);
        cmd.arg(self.target.ssh_destination())
            .arg("--")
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
            &format!("ControlPath={}", self.control_socket.display()),
        ]);
        self.target.push_port_args_std(&mut cmd);
        let remote_cmd = format!(
            "cd -- {} && exec \"${{SHELL:-/bin/sh}}\" -l",
            shell_quote(&remote_cwd.to_string_lossy())
        );
        cmd.arg(self.target.ssh_destination())
            .arg("--")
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
            &format!("ControlPath={}", self.control_socket.display()),
        ]);
        self.target.push_port_args_std(&mut cmd);
        let remote_cmd = format!(
            "{} -- {}",
            editor,
            shell_quote(&remote_file.to_string_lossy())
        );
        cmd.arg(self.target.ssh_destination())
            .arg("--")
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
            &format!("ControlPath={}", self.control_socket.display()),
        ]);
        self.target.push_port_args_std(&mut cmd);
        let _ = cmd
            .arg(self.target.ssh_destination())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = fs::remove_file(&self.control_socket);
        let _ = fs::remove_dir_all(&self.cache_dir);
    }
}

impl Drop for SshSession {
    fn drop(&mut self) {
        self.shutdown();
    }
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
}
