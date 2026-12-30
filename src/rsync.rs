use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

use crate::config::executable_on_path;
use crate::fs_entry::abbreviate_home;
use crate::ops::{Clipboard, ClipboardOrigin, ProgressReporter, TransferKind, TransferProgress};
use crate::prompt::PromptState;
use crate::remote::{SshSession, shell_quote};

#[derive(Debug, Clone)]
pub struct RsyncOptions {
    pub excludes: Vec<String>,
    pub compress: bool,
    pub delete_extraneous: bool,
    pub dry_run: bool,
    pub respect_gitignore: bool,
    pub remove_source_files: bool,
}

#[derive(Debug, Clone)]
pub struct RsyncExcludeItem {
    pub name: String,
    /// Exact rsync `--exclude` rule (e.g. `"/myproj/target/"` or `"*.log"`).
    pub rule: String,
    /// Full source path on local or remote host (`None` for custom user patterns).
    pub source_path: Option<PathBuf>,
    pub is_dir: bool,
    pub is_custom: bool,
    pub excluded: bool,
    pub depth: usize,
    pub expanded: bool,
}

pub struct RsyncScanResult {
    pub generation: u64,
    /// `None` for initial root population, `Some(rule)` when expanding a nested directory.
    pub parent_rule: Option<String>,
    pub items: std::result::Result<Vec<RsyncExcludeItem>, String>,
}

pub struct RsyncModalState {
    pub generation: u64,
    pub clip: Clipboard,
    pub dest_dir: PathBuf,
    pub dst_remote: Option<Arc<SshSession>>,
    pub route_label: String,
    pub is_ssh: bool,
    pub items: Vec<RsyncExcludeItem>,
    pub selected: usize,
    pub loading: bool,
    pub compress: bool,
    pub delete_extraneous: bool,
    pub dry_run: bool,
    pub respect_gitignore: bool,
    pub add_prompt: Option<PromptState>,
}

impl std::fmt::Debug for RsyncModalState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RsyncModalState")
            .field("route_label", &self.route_label)
            .field("items", &self.items.len())
            .field("excluded", &self.excluded_count())
            .field("compress", &self.compress)
            .field("delete_extraneous", &self.delete_extraneous)
            .field("dry_run", &self.dry_run)
            .field("respect_gitignore", &self.respect_gitignore)
            .finish()
    }
}

impl RsyncModalState {
    pub fn new(
        generation: u64,
        clip: Clipboard,
        dest_dir: PathBuf,
        dst_remote: Option<Arc<SshSession>>,
    ) -> Self {
        let src_count = clip.paths.len();
        let src_label = match &clip.origin {
            ClipboardOrigin::Local => format!("Local ({src_count} item(s))"),
            ClipboardOrigin::Remote(s) => format!("SSH {} ({src_count})", s.display_label()),
        };
        let dst_label = match &dst_remote {
            Some(s) => format!("SSH {}", s.abbreviate_remote_path(&dest_dir)),
            None => format!("Local {}", abbreviate_home(&dest_dir)),
        };
        let is_ssh = matches!(clip.origin, ClipboardOrigin::Remote(_)) || dst_remote.is_some();
        let route_label = format!("{src_label} → {dst_label}");

        let (items, loading) = match &clip.origin {
            ClipboardOrigin::Local => (build_initial_local_items(&clip.paths), false),
            ClipboardOrigin::Remote(_) => (Vec::new(), true),
        };

        Self {
            generation,
            clip,
            dest_dir,
            dst_remote,
            route_label,
            is_ssh,
            items,
            selected: 0,
            loading,
            compress: is_ssh,
            delete_extraneous: false,
            dry_run: false,
            respect_gitignore: false,
            add_prompt: None,
        }
    }

    pub fn move_selection(&mut self, delta: isize) {
        if self.items.is_empty() {
            self.selected = 0;
            return;
        }
        let max_idx = (self.items.len() - 1) as isize;
        self.selected = (self.selected as isize + delta).clamp(0, max_idx) as usize;
    }

    pub fn toggle_selected_exclude(&mut self) {
        if let Some(item) = self.items.get_mut(self.selected) {
            item.excluded = !item.excluded;
        }
    }

    pub fn add_custom_pattern(&mut self, raw: &str) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        if let Some(pos) = self.items.iter().position(|it| it.rule == trimmed) {
            self.items[pos].excluded = true;
            self.selected = pos;
            return;
        }
        let item = RsyncExcludeItem {
            name: trimmed.to_string(),
            rule: trimmed.to_string(),
            source_path: None,
            is_dir: trimmed.ends_with('/'),
            is_custom: true,
            excluded: true,
            depth: 0,
            expanded: false,
        };
        self.items.insert(0, item);
        self.selected = 0;
    }

    pub fn remove_selected_custom(&mut self) {
        if self.items.get(self.selected).is_some_and(|it| it.is_custom) {
            self.items.remove(self.selected);
            if self.items.is_empty() {
                self.selected = 0;
            } else {
                self.selected = self.selected.min(self.items.len() - 1);
            }
        }
    }

    pub fn excluded_rules(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for item in &self.items {
            if item.excluded && seen.insert(item.rule.clone()) {
                out.push(item.rule.clone());
            }
        }
        out
    }

    pub fn excluded_count(&self) -> usize {
        self.items.iter().filter(|it| it.excluded).count()
    }

    pub fn selected_expandable_dir(&self) -> Option<(String, PathBuf, usize)> {
        let item = self.items.get(self.selected)?;
        if !item.is_dir || item.expanded || item.is_custom {
            return None;
        }
        let path = item.source_path.clone()?;
        Some((item.rule.clone(), path, item.depth))
    }

    pub fn expand_selected_local(&mut self) {
        let Some((parent_rule, path, parent_depth)) = self.selected_expandable_dir() else {
            return;
        };
        let children = read_local_children_items(&path, &parent_rule, parent_depth + 1);
        self.insert_children_under_rule(&parent_rule, children);
    }

    pub fn collapse_selected(&mut self) {
        let Some(item) = self.items.get(self.selected) else {
            return;
        };
        if item.is_dir && item.expanded {
            let parent_depth = item.depth;
            self.items[self.selected].expanded = false;
            let start = self.selected + 1;
            let mut end = start;
            while end < self.items.len() && self.items[end].depth > parent_depth {
                end += 1;
            }
            if end > start {
                self.items.drain(start..end);
            }
        } else if item.depth > 0 {
            let target_depth = item.depth - 1;
            for i in (0..self.selected).rev() {
                if self.items[i].depth == target_depth {
                    self.selected = i;
                    break;
                }
            }
        }
    }

    pub fn insert_children_under_rule(
        &mut self,
        parent_rule: &str,
        children: Vec<RsyncExcludeItem>,
    ) {
        let Some(pos) = self.items.iter().position(|it| it.rule == parent_rule) else {
            return;
        };
        if self.items[pos].expanded {
            return;
        }
        self.items[pos].expanded = true;
        let insert_at = pos + 1;
        for (offset, child) in children.into_iter().enumerate() {
            self.items.insert(insert_at + offset, child);
        }
    }

    pub fn apply_scan_result(&mut self, res: RsyncScanResult) {
        if res.generation != self.generation {
            return;
        }
        self.loading = false;
        let Ok(mut new_items) = res.items else {
            return;
        };
        match res.parent_rule {
            None => {
                // Keep any custom patterns the user added while loading.
                let custom: Vec<RsyncExcludeItem> = self
                    .items
                    .iter()
                    .filter(|it| it.is_custom)
                    .cloned()
                    .collect();
                let mut combined = custom;
                combined.append(&mut new_items);
                self.items = combined;
                if self.items.is_empty() {
                    self.selected = 0;
                } else {
                    self.selected = self.selected.min(self.items.len() - 1);
                }
            }
            Some(parent_rule) => {
                self.insert_children_under_rule(&parent_rule, new_items);
            }
        }
    }

    pub fn to_options(&self) -> RsyncOptions {
        let excludes = self.excluded_rules();
        // Let rsync remove only files whose transfer it has confirmed.
        let remove_source_files = self.clip.is_cut && !self.dry_run;
        RsyncOptions {
            excludes,
            compress: self.compress,
            delete_extraneous: self.delete_extraneous,
            dry_run: self.dry_run,
            respect_gitignore: self.respect_gitignore,
            remove_source_files,
        }
    }
}

pub fn build_initial_local_items(sources: &[PathBuf]) -> Vec<RsyncExcludeItem> {
    if sources.len() == 1
        && let Ok(meta) = fs::symlink_metadata(&sources[0])
        && meta.is_dir()
        && !meta.file_type().is_symlink()
    {
        let root_name = sources[0]
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let root_rule = format!("/{root_name}/");
        return read_local_children_items(&sources[0], &root_rule, 0);
    }

    let mut items = Vec::new();
    for src in sources {
        let Some(name) = src.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            continue;
        };
        let is_dir = fs::symlink_metadata(src)
            .map(|m| m.is_dir() && !m.file_type().is_symlink())
            .unwrap_or(false);
        let rule = if is_dir {
            format!("/{name}/")
        } else {
            format!("/{name}")
        };
        items.push(RsyncExcludeItem {
            name,
            rule,
            source_path: Some(src.clone()),
            is_dir,
            is_custom: false,
            excluded: false,
            depth: 0,
            expanded: false,
        });
    }
    sort_exclude_items(&mut items);
    items
}

fn read_local_children_items(
    dir: &Path,
    parent_rule: &str,
    depth: usize,
) -> Vec<RsyncExcludeItem> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut raw: Vec<(String, PathBuf, bool)> = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_dir = fs::symlink_metadata(&path)
            .map(|m| m.is_dir() && !m.file_type().is_symlink())
            .unwrap_or(false);
        raw.push((name, path, is_dir));
    }
    build_children_items(parent_rule, depth, raw)
}

pub fn build_children_items(
    parent_rule: &str,
    depth: usize,
    entries: Vec<(String, PathBuf, bool)>,
) -> Vec<RsyncExcludeItem> {
    let base = parent_rule.trim_end_matches('/');
    let mut items: Vec<RsyncExcludeItem> = entries
        .into_iter()
        .map(|(name, path, is_dir)| {
            let rule = if is_dir {
                format!("{base}/{name}/")
            } else {
                format!("{base}/{name}")
            };
            RsyncExcludeItem {
                name,
                rule,
                source_path: Some(path),
                is_dir,
                is_custom: false,
                excluded: false,
                depth,
                expanded: false,
            }
        })
        .collect();
    sort_exclude_items(&mut items);
    items
}

fn sort_exclude_items(items: &mut [RsyncExcludeItem]) {
    items.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RsyncLineUpdate {
    Progress {
        bytes_done: u64,
        percent: u8,
        speed: Option<String>,
        files_done: Option<usize>,
        files_total: Option<usize>,
    },
    ItemName(String),
}

pub fn parse_rsync_progress_line(raw: &str) -> Option<RsyncLineUpdate> {
    let line = raw.trim();
    if line.is_empty() {
        return None;
    }

    // Check if this is an `--info=progress2` line:
    // e.g. `204,800B  40%  172MB/s  0:00:00 (xfr#1, to-chk=2/4)`
    // or   `204,800   40%  172.00MB/s  0:00:00 (xfr#1, ir-chk=2/4)`
    let tokens: Vec<&str> = line.split_whitespace().collect();
    if tokens.len() >= 3
        && let Some(pct_str) = tokens[1].strip_suffix('%')
        && let Ok(pct) = pct_str.parse::<u8>()
        && let Some(bytes_done) = parse_rsync_bytes(tokens[0])
    {
        let raw_speed = tokens[2];
        let speed = if raw_speed.ends_with("/s")
            && !raw_speed.starts_with("0B")
            && !raw_speed.starts_with("0.00")
        {
            Some(raw_speed.to_string())
        } else {
            None
        };
        let (files_done, files_total) = parse_to_chk(line);
        return Some(RsyncLineUpdate::Progress {
            bytes_done,
            percent: pct.min(100),
            speed,
            files_done,
            files_total,
        });
    }

    // Filter boilerplate status lines so only real transferred filenames show up.
    if line.starts_with("sending incremental file list")
        || line.starts_with("building file list")
        || line.starts_with("sent ")
        || line.starts_with("total size is ")
        || line.starts_with("created directory ")
        || line.ends_with("(DRY RUN)")
    {
        return None;
    }

    Some(RsyncLineUpdate::ItemName(line.to_string()))
}

fn parse_rsync_bytes(tok: &str) -> Option<u64> {
    let cleaned = tok.trim_end_matches('B').replace(',', "");
    cleaned.parse::<u64>().ok()
}

fn parse_to_chk(line: &str) -> (Option<usize>, Option<usize>) {
    let needle = if let Some(idx) = line.find("to-chk=") {
        &line[idx + 7..]
    } else if let Some(idx) = line.find("ir-chk=") {
        &line[idx + 7..]
    } else {
        return (None, None);
    };
    let end = needle
        .find(|c: char| !c.is_ascii_digit() && c != '/')
        .unwrap_or(needle.len());
    let frac = &needle[..end];
    let Some((rem_s, tot_s)) = frac.split_once('/') else {
        return (None, None);
    };
    let (Ok(rem), Ok(tot)) = (rem_s.parse::<usize>(), tot_s.parse::<usize>()) else {
        return (None, None);
    };
    (Some(tot.saturating_sub(rem)), Some(tot))
}

#[derive(Debug, Clone)]
pub struct RsyncOutcome {
    pub files_seen: usize,
    pub bytes_transferred: u64,
    pub dry_run: bool,
    pub excluded_count: usize,
}

fn append_common_rsync_flags(cmd: &mut Command, opts: &RsyncOptions, use_secluded: bool) {
    cmd.arg("-a")
        .arg("--no-inc-recursive")
        .arg("--no-human-readable")
        .arg("--info=progress2,name");
    if use_secluded {
        cmd.arg("-s");
    }
    if opts.compress {
        cmd.arg("-z");
    }
    if opts.delete_extraneous {
        cmd.arg("--delete");
    }
    if opts.dry_run {
        cmd.arg("--dry-run");
    }
    if opts.respect_gitignore {
        cmd.arg("--filter=:- .gitignore");
    }
    if opts.remove_source_files {
        cmd.args(["--checksum", "--remove-source-files"]);
    }
    for rule in &opts.excludes {
        cmd.arg(format!("--exclude={rule}"));
    }
}

async fn drive_rsync_child(
    mut child: Child,
    mut reporter: Option<ProgressReporter>,
    opts: &RsyncOptions,
) -> Result<RsyncOutcome> {
    let mut stdout = child.stdout.take().context("missing rsync stdout pipe")?;
    let stderr = child.stderr.take().context("missing rsync stderr pipe")?;

    let stderr_task = tokio::spawn(async move {
        let mut err_buf = Vec::new();
        let mut pipe = stderr;
        let _ = pipe.read_to_end(&mut err_buf).await;
        String::from_utf8_lossy(&err_buf).trim().to_string()
    });

    let mut buf = [0u8; 4096];
    let mut line_acc: Vec<u8> = Vec::with_capacity(256);
    let mut files_seen = 0usize;
    let mut bytes_transferred = 0u64;

    let mut handle_line = |seg: &[u8]| {
        let text = String::from_utf8_lossy(seg);
        let Some(upd) = parse_rsync_progress_line(&text) else {
            return;
        };
        match upd {
            RsyncLineUpdate::Progress {
                bytes_done,
                percent,
                speed,
                files_done,
                files_total,
            } => {
                bytes_transferred = bytes_done;
                if let Some(ref mut r) = reporter {
                    r.progress.scanning = false;
                    r.progress.bytes_done = bytes_done;
                    r.progress.percent_override = Some(percent);
                    if speed.is_some() {
                        r.progress.speed_override = speed;
                    }
                    if let Some(done) = files_done {
                        r.progress.files_done = done;
                    }
                    if let Some(tot) = files_total {
                        r.progress.files_total = tot;
                    }
                    r.emit_throttled();
                }
            }
            RsyncLineUpdate::ItemName(name) => {
                if !name.ends_with('/') {
                    files_seen += 1;
                }
                if let Some(ref mut r) = reporter {
                    r.progress.scanning = false;
                    r.set_current_item(name);
                }
            }
        }
    };

    loop {
        let n = stdout.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        for &b in &buf[..n] {
            if b == b'\r' || b == b'\n' {
                if !line_acc.is_empty() {
                    handle_line(&line_acc);
                    line_acc.clear();
                }
            } else {
                line_acc.push(b);
            }
        }
    }
    if !line_acc.is_empty() {
        handle_line(&line_acc);
    }

    let status = child.wait().await?;
    let stderr_text = stderr_task.await.unwrap_or_default();

    if !status.success() {
        if stderr_text.is_empty() {
            bail!("rsync exited with {status}");
        }
        let first_err = stderr_text.lines().next().unwrap_or(&stderr_text);
        bail!("rsync failed: {first_err}");
    }

    if let Some(ref mut r) = reporter {
        r.progress.scanning = false;
        r.progress.percent_override = Some(100);
        r.emit_now();
    }

    Ok(RsyncOutcome {
        files_seen,
        bytes_transferred,
        dry_run: opts.dry_run,
        excluded_count: opts.excludes.len(),
    })
}

fn make_rsync_reporter(
    transport: String,
    is_ssh: bool,
    opts: &RsyncOptions,
    progress_tx: Option<mpsc::UnboundedSender<TransferProgress>>,
) -> Option<ProgressReporter> {
    progress_tx.map(|tx| {
        let mut p = TransferProgress::new(TransferKind::Rsync, transport, is_ssh);
        p.scanning = true;
        p.excluded_count = opts.excludes.len();
        p.dry_run = opts.dry_run;
        ProgressReporter::new(Some(tx), p)
    })
}

fn ensure_local_rsync() -> Result<()> {
    if !executable_on_path("rsync") {
        bail!("rsync is not installed on PATH");
    }
    Ok(())
}

pub async fn run_rsync_local(
    sources: &[PathBuf],
    dest_dir: &Path,
    opts: &RsyncOptions,
    progress_tx: Option<mpsc::UnboundedSender<TransferProgress>>,
) -> Result<RsyncOutcome> {
    ensure_local_rsync()?;
    let mut cmd = Command::new("rsync");
    append_common_rsync_flags(&mut cmd, opts, false);
    cmd.arg("--");
    for src in sources {
        cmd.arg(src);
    }
    cmd.arg(format!("{}/", dest_dir.to_string_lossy().trim_end_matches('/')));
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let child = cmd.spawn().context("failed to launch rsync")?;
    let reporter = make_rsync_reporter("Local".to_string(), false, opts, progress_tx);
    drive_rsync_child(child, reporter, opts).await
}

pub async fn run_rsync_upload(
    sources: &[PathBuf],
    dst_sess: &SshSession,
    remote_dest_dir: &Path,
    opts: &RsyncOptions,
    progress_tx: Option<mpsc::UnboundedSender<TransferProgress>>,
) -> Result<RsyncOutcome> {
    ensure_local_rsync()?;
    let mut cmd = Command::new("rsync");
    append_common_rsync_flags(&mut cmd, opts, true);
    cmd.arg("-e").arg(dst_sess.rsync_rsh_command()).arg("--");
    for src in sources {
        cmd.arg(src);
    }
    let remote_dest = format!(
        "{}:{}/",
        dst_sess.target.ssh_destination(),
        remote_dest_dir.to_string_lossy().trim_end_matches('/')
    );
    cmd.arg(remote_dest)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let child = cmd.spawn().context("failed to launch rsync over SSH")?;
    let transport = format!("SSH → {}", dst_sess.display_label());
    let reporter = make_rsync_reporter(transport, true, opts, progress_tx);
    drive_rsync_child(child, reporter, opts).await
}

pub async fn run_rsync_download(
    src_sess: &SshSession,
    remote_sources: &[PathBuf],
    local_dest_dir: &Path,
    opts: &RsyncOptions,
    progress_tx: Option<mpsc::UnboundedSender<TransferProgress>>,
) -> Result<RsyncOutcome> {
    ensure_local_rsync()?;
    let mut cmd = Command::new("rsync");
    append_common_rsync_flags(&mut cmd, opts, true);
    cmd.arg("-e").arg(src_sess.rsync_rsh_command()).arg("--");
    let host_prefix = src_sess.target.ssh_destination();
    for src in remote_sources {
        cmd.arg(format!("{host_prefix}:{}", src.to_string_lossy()));
    }
    cmd.arg(format!(
        "{}/",
        local_dest_dir.to_string_lossy().trim_end_matches('/')
    ))
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);

    let child = cmd.spawn().context("failed to launch rsync over SSH")?;
    let transport = format!("SSH ← {}", src_sess.display_label());
    let reporter = make_rsync_reporter(transport, true, opts, progress_tx);
    drive_rsync_child(child, reporter, opts).await
}

pub async fn run_rsync_same_host_remote(
    sess: &SshSession,
    sources: &[PathBuf],
    dest_dir: &Path,
    opts: &RsyncOptions,
    progress_tx: Option<mpsc::UnboundedSender<TransferProgress>>,
) -> Result<RsyncOutcome> {
    let mut args = vec![
        "rsync".to_string(),
        "-a".to_string(),
        "--no-inc-recursive".to_string(),
        "--no-human-readable".to_string(),
        "--info=progress2,name".to_string(),
    ];
    if opts.delete_extraneous {
        args.push("--delete".to_string());
    }
    if opts.dry_run {
        args.push("--dry-run".to_string());
    }
    if opts.respect_gitignore {
        args.push(shell_quote("--filter=:- .gitignore"));
    }
    if opts.remove_source_files {
        args.push("--checksum".to_string());
        args.push("--remove-source-files".to_string());
    }
    for rule in &opts.excludes {
        args.push(shell_quote(&format!("--exclude={rule}")));
    }
    args.push("--".to_string());
    for src in sources {
        args.push(shell_quote(&src.to_string_lossy()));
    }
    args.push(shell_quote(&format!(
        "{}/",
        dest_dir.to_string_lossy().trim_end_matches('/')
    )));

    let shell_cmd = args.join(" ");
    let child = sess.spawn_remote_command_piped(&shell_cmd)?;
    let transport = format!("SSH {}", sess.display_label());
    let reporter = make_rsync_reporter(transport, true, opts, progress_tx);
    drive_rsync_child(child, reporter, opts).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn parses_rsync_progress2_and_filenames() {
        assert_eq!(
            parse_rsync_progress_line("        204,800B  40%  172MB/s    0:00:00 (xfr#1, to-chk=2/4)"),
            Some(RsyncLineUpdate::Progress {
                bytes_done: 204_800,
                percent: 40,
                speed: Some("172MB/s".to_string()),
                files_done: Some(2),
                files_total: Some(4),
            })
        );
        assert_eq!(
            parse_rsync_progress_line("         32,768   6%    0.00kB/s    0:00:00"),
            Some(RsyncLineUpdate::Progress {
                bytes_done: 32_768,
                percent: 6,
                speed: None,
                files_done: None,
                files_total: None,
            })
        );
        assert_eq!(
            parse_rsync_progress_line("src/main.rs"),
            Some(RsyncLineUpdate::ItemName("src/main.rs".to_string()))
        );
        assert_eq!(parse_rsync_progress_line("sending incremental file list"), None);
        assert_eq!(parse_rsync_progress_line("sent 123 bytes  received 45 bytes"), None);
    }

    #[test]
    fn local_exclude_picker_lists_expands_and_toggles() {
        let root = TempDir::new().unwrap();
        let proj = root.path().join("myproj");
        fs::create_dir_all(proj.join("target/debug")).unwrap();
        fs::create_dir_all(proj.join("src")).unwrap();
        fs::write(proj.join("src/main.rs"), "fn main() {}").unwrap();
        fs::write(proj.join("Cargo.toml"), "[package]").unwrap();

        let clip = Clipboard::copy_local(vec![proj.clone()]);
        let mut modal = RsyncModalState::new(1, clip, root.path().join("dst"), None);
        assert!(!modal.loading);
        assert!(!modal.is_ssh);
        assert!(!modal.compress);
        // Directories precede files: src, target, Cargo.toml
        assert_eq!(modal.items[0].name, "src");
        assert_eq!(modal.items[0].rule, "/myproj/src/");
        assert_eq!(modal.items[1].name, "target");
        assert_eq!(modal.items[1].rule, "/myproj/target/");

        // Expand `src` inline and toggle `main.rs`.
        modal.expand_selected_local();
        assert!(modal.items[0].expanded);
        assert_eq!(modal.items[1].name, "main.rs");
        assert_eq!(modal.items[1].depth, 1);
        assert_eq!(modal.items[1].rule, "/myproj/src/main.rs");

        modal.move_selection(1);
        modal.toggle_selected_exclude();
        assert_eq!(modal.excluded_rules(), vec!["/myproj/src/main.rs"]);

        // Add custom pattern and verify it is active.
        modal.add_custom_pattern("*.log");
        assert_eq!(modal.excluded_count(), 2);
        assert_eq!(modal.excluded_rules()[0], "*.log");
    }

    #[tokio::test]
    async fn cut_preserves_gitignored_files_and_dry_run_changes_nothing() {
        if !executable_on_path("rsync") {
            return;
        }
        let root = TempDir::new().unwrap();
        let src = root.path().join("project");
        let dst = root.path().join("dest");
        fs::create_dir(&src).unwrap();
        fs::create_dir(&dst).unwrap();
        fs::write(src.join(".gitignore"), "private.txt\n").unwrap();
        fs::write(src.join("private.txt"), "keep").unwrap();
        fs::write(src.join("public.txt"), "transfer").unwrap();
        let mut modal = RsyncModalState::new(
            1,
            Clipboard::cut_local(vec![src.clone()]),
            dst.clone(),
            None,
        );
        modal.respect_gitignore = true;
        modal.dry_run = true;
        assert!(!modal.to_options().remove_source_files);
        run_rsync_local(&modal.clip.paths, &dst, &modal.to_options(), None)
            .await
            .unwrap();
        assert!(src.join("public.txt").exists());
        assert!(!dst.join("project").exists());
        modal.dry_run = false;
        run_rsync_local(&modal.clip.paths, &dst, &modal.to_options(), None)
            .await
            .unwrap();
        assert!(!src.join("public.txt").exists());
        assert!(dst.join("project/public.txt").exists());
        assert_eq!(fs::read(src.join("private.txt")).unwrap(), b"keep");
        assert!(!dst.join("project/private.txt").exists());
    }

    #[tokio::test]
    async fn run_rsync_local_respects_excludes_and_emits_live_progress() {
        if !executable_on_path("rsync") {
            return;
        }
        let root = TempDir::new().unwrap();
        let src = root.path().join("project");
        let dst = root.path().join("dest");
        fs::create_dir_all(src.join("target")).unwrap();
        fs::create_dir_all(src.join("src")).unwrap();
        fs::create_dir_all(&dst).unwrap();
        fs::write(src.join("src/app.rs"), vec![b'a'; 128 * 1024]).unwrap();
        fs::write(src.join("target/heavy.bin"), vec![b'b'; 64 * 1024]).unwrap();
        fs::write(src.join("debug.log"), "skip me").unwrap();

        let opts = RsyncOptions {
            excludes: vec!["/project/target/".to_string(), "*.log".to_string()],
            compress: false,
            delete_extraneous: false,
            dry_run: false,
            respect_gitignore: false,
            remove_source_files: false,
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        let outcome = run_rsync_local(&[src], &dst, &opts, Some(tx)).await.unwrap();

        assert!(dst.join("project/src/app.rs").is_file());
        assert!(!dst.join("project/target").exists());
        assert!(!dst.join("project/debug.log").exists());
        assert_eq!(outcome.excluded_count, 2);

        let mut updates = Vec::new();
        while let Ok(p) = rx.try_recv() {
            updates.push(p);
        }
        let last = updates.last().unwrap();
        assert_eq!(last.kind, TransferKind::Rsync);
        assert_eq!(last.percent(), Some(100));
        assert_eq!(last.excluded_count, 2);
    }
}
