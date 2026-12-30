use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io::{Cursor, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use base64::Engine;
use image::ImageFormat;
use tokio::sync::mpsc;

use crate::config::{CliOverrides, DragCommand, executable_on_path};
use crate::drop::paths_to_uri_list;
use crate::fs_entry::{FileKind, format_size};
use crate::remote::SshSession;

pub fn private_tempdir_in(parent: impl AsRef<Path>) -> std::io::Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .prefix("fex-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)
}

const LOCAL_COPY_BUF_BYTES: usize = 256 * 1024;
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferKind {
    Copy,
    Move,
    Upload,
    Download,
    RemoteCopy,
    RemoteMove,
    CrossHost,
    Delete,
    Trash,
    Symlink,
    Rename,
    Create,
    Rsync,
}

impl TransferKind {
    pub fn verb(self) -> &'static str {
        match self {
            Self::Copy | Self::RemoteCopy => "Copying",
            Self::Move | Self::RemoteMove => "Moving",
            Self::Upload => "Uploading",
            Self::Download => "Downloading",
            Self::CrossHost => "Transferring",
            Self::Delete => "Deleting",
            Self::Trash => "Trashing",
            Self::Symlink => "Linking",
            Self::Rename => "Renaming",
            Self::Create => "Creating",
            Self::Rsync => "Syncing",
        }
    }

    pub fn lua_name(self) -> &'static str {
        match self {
            Self::Copy => "copy",
            Self::Move => "move",
            Self::Upload => "upload",
            Self::Download => "download",
            Self::RemoteCopy => "remote_copy",
            Self::RemoteMove => "remote_move",
            Self::CrossHost => "cross_host",
            Self::Delete => "delete",
            Self::Trash => "trash",
            Self::Symlink => "symlink",
            Self::Rename => "rename",
            Self::Create => "create",
            Self::Rsync => "rsync",
        }
    }
}

#[derive(Debug, Clone)]
pub struct TransferProgress {
    pub kind: TransferKind,
    pub transport: String,
    pub is_ssh: bool,
    pub scanning: bool,
    pub current_item: String,
    pub files_done: usize,
    pub files_total: usize,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub percent_override: Option<u8>,
    pub speed_override: Option<String>,
    pub excluded_count: usize,
    pub dry_run: bool,
    pub started_at: Instant,
}

impl TransferProgress {
    pub fn new(kind: TransferKind, transport: impl Into<String>, is_ssh: bool) -> Self {
        Self {
            kind,
            transport: transport.into(),
            is_ssh,
            scanning: false,
            current_item: String::new(),
            files_done: 0,
            files_total: 0,
            bytes_done: 0,
            bytes_total: 0,
            percent_override: None,
            speed_override: None,
            excluded_count: 0,
            dry_run: false,
            started_at: Instant::now(),
        }
    }

    pub fn percent(&self) -> Option<u8> {
        if let Some(pct) = self.percent_override {
            return Some(pct.min(100));
        }
        if self.scanning {
            return None;
        }
        if self.bytes_total > 0 {
            let pct = (self.bytes_done.min(self.bytes_total) as f64 / self.bytes_total as f64)
                * 100.0;
            Some(pct.round().clamp(0.0, 100.0) as u8)
        } else if self.files_total > 0 {
            let pct = (self.files_done.min(self.files_total) as f64 / self.files_total as f64)
                * 100.0;
            Some(pct.round().clamp(0.0, 100.0) as u8)
        } else {
            None
        }
    }

    pub fn bytes_per_sec(&self) -> Option<u64> {
        let secs = self.started_at.elapsed().as_secs_f64();
        if secs >= 0.2 && self.bytes_done > 0 {
            Some((self.bytes_done as f64 / secs) as u64)
        } else {
            None
        }
    }

    pub fn speed_label(&self) -> Option<String> {
        if let Some(ref s) = self.speed_override {
            return Some(s.clone());
        }
        self.bytes_per_sec().map(|bps| format!("{}/s", format_size(bps)))
    }

    pub fn title(&self) -> String {
        let mut t = if self.dry_run {
            format!(" {} dry-run ({})", self.kind.verb(), self.transport)
        } else {
            format!(" {} ({})", self.kind.verb(), self.transport)
        };
        if self.excluded_count > 0 {
            t.push_str(&format!(" · {} excl", self.excluded_count));
        }
        t.push(' ');
        t
    }

    pub fn compact_status(&self) -> String {
        let head = if self.dry_run {
            format!("{} dry-run ({})", self.kind.verb(), self.transport)
        } else {
            format!("{} ({})", self.kind.verb(), self.transport)
        };
        if self.scanning {
            if self.files_total > 0 || self.bytes_total > 0 {
                return format!(
                    "{head}: scanning... ({} files, {})",
                    self.files_total,
                    format_size(self.bytes_total)
                );
            }
            return format!("{head}: scanning...");
        }

        let mut parts = vec![head];
        if let Some(pct) = self.percent() {
            parts.push(format!("{pct}%"));
        }
        if self.bytes_total > 0 {
            parts.push(format!(
                "{}/{}",
                format_size(self.bytes_done.min(self.bytes_total)),
                format_size(self.bytes_total)
            ));
        } else if self.bytes_done > 0 {
            parts.push(format_size(self.bytes_done));
        }
        if let Some(speed) = self.speed_label() {
            parts.push(format!("({speed})"));
        }
        if self.files_total > 1 {
            parts.push(format!(
                "[{}/{}]",
                self.files_done.min(self.files_total),
                self.files_total
            ));
        }
        if self.excluded_count > 0 {
            parts.push(format!("({} excl)", self.excluded_count));
        }
        let mut line = parts.join(" ");
        if !self.current_item.is_empty() {
            line.push_str(" · ");
            line.push_str(&self.current_item);
        }
        line
    }
}

pub struct ProgressReporter {
    tx: Option<mpsc::UnboundedSender<TransferProgress>>,
    pub progress: TransferProgress,
    last_emit: Instant,
}

impl ProgressReporter {
    pub fn new(
        tx: Option<mpsc::UnboundedSender<TransferProgress>>,
        progress: TransferProgress,
    ) -> Self {
        let now = Instant::now();
        let reporter = Self {
            tx,
            progress,
            last_emit: now.checked_sub(PROGRESS_EMIT_INTERVAL).unwrap_or(now),
        };
        if let Some(ref sender) = reporter.tx {
            let _ = sender.send(reporter.progress.clone());
        }
        reporter
    }

    pub fn emit_now(&mut self) {
        self.last_emit = Instant::now();
        if let Some(ref sender) = self.tx {
            let _ = sender.send(self.progress.clone());
        }
    }

    pub fn emit_throttled(&mut self) {
        let now = Instant::now();
        if now.duration_since(self.last_emit) >= PROGRESS_EMIT_INTERVAL {
            self.last_emit = now;
            if let Some(ref sender) = self.tx {
                let _ = sender.send(self.progress.clone());
            }
        }
    }

    pub fn set_current_item(&mut self, name: impl Into<String>) {
        self.progress.current_item = name.into();
        self.emit_now();
    }

    pub fn add_bytes(&mut self, delta: u64) {
        self.progress.bytes_done = self.progress.bytes_done.saturating_add(delta);
        self.emit_throttled();
    }

    pub fn finish_file(&mut self) {
        self.progress.files_done = self.progress.files_done.saturating_add(1);
        self.emit_throttled();
    }
}

#[derive(Clone)]
pub enum ClipboardOrigin {
    Local,
    Remote(Arc<SshSession>),
}

impl ClipboardOrigin {
    pub fn remote_id(&self) -> Option<u64> {
        match self {
            Self::Local => None,
            Self::Remote(s) => Some(s.id),
        }
    }
}

#[derive(Clone)]
pub struct Clipboard {
    pub is_cut: bool,
    pub origin: ClipboardOrigin,
    pub paths: Vec<PathBuf>,
}

impl Clipboard {
    pub fn copy_local(paths: Vec<PathBuf>) -> Self {
        Self {
            is_cut: false,
            origin: ClipboardOrigin::Local,
            paths,
        }
    }

    pub fn cut_local(paths: Vec<PathBuf>) -> Self {
        Self {
            is_cut: true,
            origin: ClipboardOrigin::Local,
            paths,
        }
    }

    pub fn copy_remote(session: Arc<SshSession>, paths: Vec<PathBuf>) -> Self {
        Self {
            is_cut: false,
            origin: ClipboardOrigin::Remote(session),
            paths,
        }
    }

    pub fn cut_remote(session: Arc<SshSession>, paths: Vec<PathBuf>) -> Self {
        Self {
            is_cut: true,
            origin: ClipboardOrigin::Remote(session),
            paths,
        }
    }

    pub fn len(&self) -> usize {
        self.paths.len()
    }

    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    pub fn contains_in_scope(&self, path: &Path, current_remote_id: Option<u64>) -> bool {
        self.origin.remote_id() == current_remote_id && self.paths.iter().any(|p| p == path)
    }

    pub fn is_cut(&self) -> bool {
        self.is_cut
    }
}

// A name chosen by unique_dest_path is only a suggestion until the OS
// atomically reserves it. Never replace a racing file or dangling symlink.
pub fn rename_noreplace(src: impl AsRef<Path>, dst: impl AsRef<Path>) -> std::io::Result<()> {
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        target_os = "redox"
    ))]
    {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        renameat_with(CWD, src.as_ref(), CWD, dst.as_ref(), RenameFlags::NOREPLACE)?;
        Ok(())
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        target_os = "redox"
    )))]
    {
        Err(std::io::Error::other(
            "atomic no-replace rename unavailable on this platform",
        ))
    }
}

pub fn unique_dest_path(dest_dir: &Path, name: &OsStr) -> PathBuf {
    let candidate = dest_dir.join(name);
    if !candidate.exists() && fs::symlink_metadata(&candidate).is_err() {
        return candidate;
    }

    let name_str = name.to_string_lossy();
    let (stem, ext) = split_stem_ext(&name_str);

    for idx in 1..10_000 {
        let numbered = match ext {
            Some(e) => format!("{stem} ({idx}).{e}"),
            None => format!("{stem} ({idx})"),
        };
        let next = dest_dir.join(numbered);
        if !next.exists() && fs::symlink_metadata(&next).is_err() {
            return next;
        }
    }

    dest_dir.join(format!("{name_str}.copy"))
}

fn split_stem_ext(name: &str) -> (&str, Option<&str>) {
    if let Some(dot) = name.rfind('.') {
        // Treat leading dot (e.g. ".gitignore") as having no extension.
        if dot > 0 && dot < name.len() - 1 {
            return (&name[..dot], Some(&name[dot + 1..]));
        }
    }
    (name, None)
}

fn is_descendant_or_same(src: &Path, dest: &Path) -> bool {
    let Ok(canon_src) = fs::canonicalize(src) else {
        return false;
    };
    let Ok(canon_dest) = fs::canonicalize(dest) else {
        return false;
    };
    canon_dest == canon_src || canon_dest.starts_with(&canon_src)
}

fn scan_local_totals(sources: &[PathBuf], reporter: Option<&mut ProgressReporter>) -> (usize, u64) {
    let mut files = 0usize;
    let mut bytes = 0u64;
    let mut stack: Vec<PathBuf> = sources.iter().rev().cloned().collect();
    let mut rep = reporter;
    if let Some(ref mut r) = rep {
        r.progress.scanning = true;
        r.emit_now();
    }

    while let Some(path) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            files += 1;
        } else if meta.is_dir() {
            if let Ok(rd) = fs::read_dir(&path) {
                for entry in rd.flatten() {
                    stack.push(entry.path());
                }
            }
        } else {
            files += 1;
            bytes = bytes.saturating_add(meta.len());
        }
        if let Some(ref mut r) = rep {
            r.progress.files_total = files;
            r.progress.bytes_total = bytes;
            r.emit_throttled();
        }
    }

    if let Some(ref mut r) = rep {
        r.progress.scanning = false;
        r.progress.files_total = files;
        r.progress.bytes_total = bytes;
        r.emit_now();
    }
    (files, bytes)
}

fn copy_file_chunked(
    src: &Path,
    dst: &Path,
    src_meta: &fs::Metadata,
    reporter: &mut Option<&mut ProgressReporter>,
) -> Result<()> {
    let mut reader =
        fs::File::open(src).with_context(|| format!("failed to open {}", src.display()))?;
    let mut writer = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dst)
        .with_context(|| format!("failed to create {}", dst.display()))?;
    let mut buf = vec![0u8; LOCAL_COPY_BUF_BYTES];

    let copy_res: Result<()> = (|| {
        loop {
            let n = reader
                .read(&mut buf)
                .with_context(|| format!("failed to read {}", src.display()))?;
            if n == 0 {
                break;
            }
            writer
                .write_all(&buf[..n])
                .with_context(|| format!("failed to write {}", dst.display()))?;
            if let Some(r) = reporter {
                r.add_bytes(n as u64);
            }
        }
        writer
            .flush()
            .with_context(|| format!("failed to flush {}", dst.display()))?;
        Ok(())
    })();

    if let Err(err) = copy_res {
        drop(writer);
        let _ = fs::remove_file(dst);
        return Err(err);
    }

    writer.set_permissions(fs::Permissions::from_mode(
        src_meta.permissions().mode() & 0o777,
    ))?;
    Ok(())
}

fn copy_into_new_destination(
    src: &Path,
    dst: &Path,
    reporter: &mut Option<&mut ProgressReporter>,
) -> Result<()> {
    let stage = private_tempdir_in(dst.parent().context("missing copy destination")?)?;
    let item = stage.path().join("item");
    copy_path_recursive_inner(src, &item, reporter)?;
    rename_noreplace(item, dst)
        .with_context(|| format!("failed to publish copy to {}", dst.display()))
}

fn copy_path_recursive_inner(
    src: &Path,
    dst: &Path,
    reporter: &mut Option<&mut ProgressReporter>,
) -> Result<()> {
    let meta = fs::symlink_metadata(src)
        .with_context(|| format!("failed to inspect {}", src.display()))?;

    if meta.file_type().is_symlink() {
        if let Some(r) = reporter
            && let Some(name) = src.file_name().map(|n| n.to_string_lossy().into_owned())
        {
            r.set_current_item(name);
        }
        let target = fs::read_link(src)
            .with_context(|| format!("failed to read symlink {}", src.display()))?;
        symlink(&target, dst)
            .with_context(|| format!("failed to create symlink {}", dst.display()))?;
        if let Some(r) = reporter {
            r.finish_file();
        }
        return Ok(());
    }

    if meta.is_dir() {
        fs::DirBuilder::new()
            .mode(0o700)
            .create(dst)
            .with_context(|| format!("failed to create directory {}", dst.display()))?;
        for entry in
            fs::read_dir(src).with_context(|| format!("failed to read {}", src.display()))?
        {
            let entry = entry?;
            let child_src = entry.path();
            let child_dst = dst.join(entry.file_name());
            copy_path_recursive_inner(&child_src, &child_dst, reporter)?;
        }
        fs::set_permissions(
            dst,
            fs::Permissions::from_mode(meta.permissions().mode() & 0o777),
        )?;
        return Ok(());
    }

    if let Some(r) = reporter
        && let Some(name) = src.file_name().map(|n| n.to_string_lossy().into_owned())
    {
        r.set_current_item(name);
    }
    copy_file_chunked(src, dst, &meta, reporter)?;
    if let Some(r) = reporter {
        r.finish_file();
    }
    Ok(())
}

pub fn remove_path(target: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(target)
        .with_context(|| format!("failed to inspect {}", target.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        fs::remove_file(target)
            .with_context(|| format!("failed to remove {}", target.display()))?;
    } else {
        fs::remove_dir_all(target)
            .with_context(|| format!("failed to remove directory {}", target.display()))?;
    }
    Ok(())
}

#[cfg(test)]
pub fn copy_entries(sources: &[PathBuf], dest_dir: &Path) -> Result<usize> {
    copy_entries_with_progress(sources, dest_dir, None)
}

pub fn copy_entries_with_progress(
    sources: &[PathBuf],
    dest_dir: &Path,
    progress_tx: Option<mpsc::UnboundedSender<TransferProgress>>,
) -> Result<usize> {
    for src in sources {
        if src.is_dir() && is_descendant_or_same(src, dest_dir) {
            bail!("cannot copy directory '{}' into itself", src.display());
        }
    }

    let mut reporter_owner = progress_tx.map(|tx| {
        ProgressReporter::new(
            Some(tx),
            TransferProgress::new(TransferKind::Copy, "Local", false),
        )
    });
    if let Some(ref mut r) = reporter_owner {
        scan_local_totals(sources, Some(r));
    }

    let mut count = 0;
    for src in sources {
        let Some(name) = src.file_name() else {
            continue;
        };
        let dst = unique_dest_path(dest_dir, name);
        let mut rep = reporter_owner.as_mut();
        copy_into_new_destination(src, &dst, &mut rep)?;
        count += 1;
    }
    if let Some(ref mut r) = reporter_owner {
        r.emit_now();
    }
    Ok(count)
}

#[cfg(test)]
pub fn move_entries(sources: &[PathBuf], dest_dir: &Path) -> Result<usize> {
    move_entries_with_progress(sources, dest_dir, None)
}

pub fn move_entries_with_progress(
    sources: &[PathBuf],
    dest_dir: &Path,
    progress_tx: Option<mpsc::UnboundedSender<TransferProgress>>,
) -> Result<usize> {
    let mut reporter_owner = progress_tx.map(|tx| {
        let mut p = TransferProgress::new(TransferKind::Move, "Local", false);
        p.files_total = sources.len();
        ProgressReporter::new(Some(tx), p)
    });

    let mut count = 0;
    for src in sources {
        if src.parent() == Some(dest_dir) {
            if let Some(ref mut r) = reporter_owner {
                r.finish_file();
            }
            continue;
        }
        if src.is_dir() && is_descendant_or_same(src, dest_dir) {
            bail!("cannot move directory '{}' into itself", src.display());
        }
        let Some(name) = src.file_name() else {
            continue;
        };
        if let Some(ref mut r) = reporter_owner {
            r.set_current_item(name.to_string_lossy().into_owned());
        }
        let dst = unique_dest_path(dest_dir, name);
        match rename_noreplace(src, &dst) {
            Ok(()) => {
                if let Some(ref mut r) = reporter_owner {
                    r.finish_file();
                }
            }
            Err(err) if err.raw_os_error() == Some(18) => {
                // EXDEV: cross-filesystem move fallback with full chunked byte progress.
                if let Some(ref mut r) = reporter_owner {
                    let prev_files = r.progress.files_done;
                    let (sub_files, sub_bytes) =
                        scan_local_totals(std::slice::from_ref(src), None);
                    r.progress.files_total = r.progress.files_total.max(prev_files + sub_files);
                    r.progress.bytes_total = r.progress.bytes_total.saturating_add(sub_bytes);
                    r.emit_now();
                }
                let mut rep = reporter_owner.as_mut();
                copy_into_new_destination(src, &dst, &mut rep)?;
                remove_path(src)?;
            }
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("failed to move {} to {}", src.display(), dst.display())
                });
            }
        }
        count += 1;
    }
    if let Some(ref mut r) = reporter_owner {
        r.emit_now();
    }
    Ok(count)
}

#[cfg(test)]
pub fn symlink_entries(sources: &[PathBuf], dest_dir: &Path) -> Result<usize> {
    symlink_entries_with_progress(sources, dest_dir, None)
}

pub fn symlink_entries_with_progress(
    sources: &[PathBuf],
    dest_dir: &Path,
    progress_tx: Option<mpsc::UnboundedSender<TransferProgress>>,
) -> Result<usize> {
    let mut reporter = progress_tx.map(|tx| {
        let mut p = TransferProgress::new(TransferKind::Symlink, "Local", false);
        p.files_total = sources.len();
        ProgressReporter::new(Some(tx), p)
    });
    let mut count = 0;
    for src in sources {
        let Some(name) = src.file_name() else {
            continue;
        };
        if let Some(ref mut r) = reporter {
            r.set_current_item(name.to_string_lossy().into_owned());
        }
        let target = fs::canonicalize(src).unwrap_or_else(|_| src.clone());
        let dst = unique_dest_path(dest_dir, name);
        std::os::unix::fs::symlink(&target, &dst).with_context(|| {
            format!(
                "failed to create symlink {} -> {}",
                dst.display(),
                target.display()
            )
        })?;
        count += 1;
        if let Some(ref mut r) = reporter {
            r.finish_file();
        }
    }
    if let Some(ref mut r) = reporter {
        r.emit_now();
    }
    Ok(count)
}

fn remove_path_with_progress(
    target: &Path,
    reporter: &mut Option<&mut ProgressReporter>,
) -> Result<()> {
    let meta = fs::symlink_metadata(target)
        .with_context(|| format!("failed to inspect {}", target.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        let size = if meta.file_type().is_symlink() {
            0
        } else {
            meta.len()
        };
        if let Some(r) = reporter
            && let Some(name) = target.file_name().map(|n| n.to_string_lossy().into_owned())
        {
            r.set_current_item(name);
        }
        fs::remove_file(target)
            .with_context(|| format!("failed to remove {}", target.display()))?;
        if let Some(r) = reporter {
            r.add_bytes(size);
            r.finish_file();
        }
        return Ok(());
    }

    // Iterative post-order directory removal so progress updates per file without stack overflow.
    let mut stack: Vec<(PathBuf, bool)> = vec![(target.to_path_buf(), false)];
    while let Some((dir, expanded)) = stack.pop() {
        if expanded {
            fs::remove_dir(&dir)
                .with_context(|| format!("failed to remove directory {}", dir.display()))?;
            continue;
        }
        stack.push((dir.clone(), true));
        for entry in
            fs::read_dir(&dir).with_context(|| format!("failed to read {}", dir.display()))?
        {
            let entry = entry?;
            let child = entry.path();
            let cmeta = fs::symlink_metadata(&child)
                .with_context(|| format!("failed to inspect {}", child.display()))?;
            if cmeta.is_dir() && !cmeta.file_type().is_symlink() {
                stack.push((child, false));
            } else {
                let size = if cmeta.file_type().is_symlink() {
                    0
                } else {
                    cmeta.len()
                };
                if let Some(r) = reporter {
                    r.set_current_item(entry.file_name().to_string_lossy().into_owned());
                }
                fs::remove_file(&child)
                    .with_context(|| format!("failed to remove {}", child.display()))?;
                if let Some(r) = reporter {
                    r.add_bytes(size);
                    r.finish_file();
                }
            }
        }
    }
    Ok(())
}

pub fn delete_entries(targets: &[PathBuf]) -> Result<usize> {
    delete_entries_with_progress(targets, None)
}

pub fn delete_entries_with_progress(
    targets: &[PathBuf],
    progress_tx: Option<mpsc::UnboundedSender<TransferProgress>>,
) -> Result<usize> {
    let mut reporter_owner = progress_tx.map(|tx| {
        ProgressReporter::new(
            Some(tx),
            TransferProgress::new(TransferKind::Delete, "Local", false),
        )
    });
    if let Some(ref mut r) = reporter_owner {
        scan_local_totals(targets, Some(r));
    }

    let mut count = 0;
    for target in targets {
        let mut rep = reporter_owner.as_mut();
        remove_path_with_progress(target, &mut rep)?;
        count += 1;
    }
    if let Some(ref mut r) = reporter_owner {
        r.emit_now();
    }
    Ok(count)
}

pub fn trash_entries_with_progress(
    targets: &[PathBuf],
    progress_tx: Option<mpsc::UnboundedSender<TransferProgress>>,
) -> Result<usize> {
    if targets.is_empty() {
        return Ok(0);
    }
    let mut reporter = progress_tx.map(|tx| {
        let mut p = TransferProgress::new(TransferKind::Trash, "Local", false);
        p.files_total = targets.len();
        ProgressReporter::new(Some(tx), p)
    });
    let mut count = 0;
    for target in targets {
        if let Some(ref mut r) = reporter {
            let name = target
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| target.display().to_string());
            r.set_current_item(name);
        }
        trash::delete(target)
            .with_context(|| format!("failed to move {} to Trash", target.display()))?;
        count += 1;
        if let Some(ref mut r) = reporter {
            r.finish_file();
        }
    }
    if let Some(ref mut r) = reporter {
        r.emit_now();
    }
    Ok(count)
}

pub fn apply_bulk_rename(originals: &[PathBuf], new_names: &[String]) -> Result<usize> {
    if originals.len() != new_names.len() {
        bail!(
            "line count mismatch: expected {} name(s), got {}",
            originals.len(),
            new_names.len()
        );
    }

    let mut pairs: Vec<(PathBuf, PathBuf)> = Vec::with_capacity(originals.len());
    let mut seen_dests: HashSet<PathBuf> = HashSet::new();

    for (src, raw_name) in originals.iter().zip(new_names.iter()) {
        let valid = validate_entry_name(raw_name)?;
        let parent = src.parent().context("cannot rename root path")?;
        let dst = parent.join(valid);
        if !seen_dests.insert(dst.clone()) {
            bail!("duplicate target name '{}'", valid);
        }
        pairs.push((src.clone(), dst));
    }

    // Filter out entries whose name did not change.
    let moving: Vec<(PathBuf, PathBuf)> =
        pairs.into_iter().filter(|(src, dst)| src != dst).collect();
    if moving.is_empty() {
        return Ok(0);
    }

    let moving_sources: HashSet<&PathBuf> = moving.iter().map(|(src, _)| src).collect();
    for (_, dst) in &moving {
        if !moving_sources.contains(dst) && (dst.exists() || fs::symlink_metadata(dst).is_ok()) {
            bail!("target '{}' already exists", dst.display());
        }
    }

    // Phase 1: stage all moving files to temporary sibling paths so cycles (a <-> b) succeed.
    let pid = std::process::id();
    let mut staged: Vec<(PathBuf, PathBuf, PathBuf)> = Vec::with_capacity(moving.len());
    for (idx, (src, dst)) in moving.into_iter().enumerate() {
        let parent = src.parent().context("cannot rename root path")?;
        let mut attempt = 0u32;
        let tmp = loop {
            let candidate = parent.join(format!(".fex-bulk-rename-{pid}-{idx}-{attempt}"));
            if !candidate.exists() && fs::symlink_metadata(&candidate).is_err() {
                break candidate;
            }
            attempt += 1;
        };
        if let Err(err) = rename_noreplace(&src, &tmp) {
            // Roll back any already-staged entries.
            for (orig_src, orig_tmp, _) in staged.into_iter().rev() {
                let _ = rename_noreplace(orig_tmp, orig_src);
            }
            return Err(err)
                .with_context(|| format!("failed to stage rename for {}", src.display()));
        }
        staged.push((src, tmp, dst));
    }

    // Phase 2: move staged entries to their final destinations.
    let count = staged.len();
    for (_, tmp, dst) in staged {
        rename_noreplace(&tmp, &dst)
            .with_context(|| format!("failed to finalize rename to {}", dst.display()))?;
    }

    Ok(count)
}

pub fn copy_to_system_clipboard(text: &str) -> Option<&'static str> {
    let mut candidates: Vec<(&'static str, &[&str])> = Vec::new();
    if std::env::var_os("WAYLAND_DISPLAY").is_some() && executable_on_path("wl-copy") {
        candidates.push(("wl-copy", &[]));
    }
    if std::env::var_os("DISPLAY").is_some() {
        if executable_on_path("xclip") {
            candidates.push(("xclip", &["-selection", "clipboard"]));
        }
        if executable_on_path("xsel") {
            candidates.push(("xsel", &["--clipboard", "--input"]));
        }
    }
    if cfg!(target_os = "macos") && executable_on_path("pbcopy") {
        candidates.push(("pbcopy", &[]));
    }

    for (cmd, args) in candidates {
        if let Ok(mut child) = Command::new(cmd)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            if child.wait().is_ok_and(|s| s.success()) {
                return Some(cmd);
            }
        }
    }
    None
}

pub fn osc52_clipboard_sequence(text: &str) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(text);
    format!("\x1b]52;c;{encoded}\x07")
}

pub fn paste_from_system_clipboard() -> Option<String> {
    let mut candidates: Vec<(&'static str, &[&str])> = Vec::new();
    if std::env::var_os("WAYLAND_DISPLAY").is_some() && executable_on_path("wl-paste") {
        candidates.push(("wl-paste", &["--no-newline"]));
    }
    if std::env::var_os("DISPLAY").is_some() {
        if executable_on_path("xclip") {
            candidates.push(("xclip", &["-o", "-selection", "clipboard"]));
        }
        if executable_on_path("xsel") {
            candidates.push(("xsel", &["--clipboard", "--output"]));
        }
    }
    if cfg!(target_os = "macos") && executable_on_path("pbpaste") {
        candidates.push(("pbpaste", &[]));
    }

    for (cmd, args) in candidates {
        if let Ok(output) = Command::new(cmd)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            && output.status.success()
            && let Ok(text) = String::from_utf8(output.stdout)
        {
            return Some(text);
        }
    }
    None
}

pub(crate) fn encode_image_as_png(path: &Path) -> Result<Vec<u8>> {
    if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("png"))
    {
        return fs::read(path)
            .with_context(|| format!("failed to read PNG image {}", path.display()));
    }
    let img = image::ImageReader::open(path)
        .with_context(|| format!("failed to open image {}", path.display()))?
        .with_guessed_format()
        .with_context(|| format!("failed to detect image format for {}", path.display()))?
        .decode()
        .with_context(|| format!("failed to decode image {}", path.display()))?;
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, ImageFormat::Png)
        .context("failed to encode image as PNG")?;
    Ok(out.into_inner())
}

fn pipe_bytes_to_clipboard(mime: &str, bytes: &[u8]) -> Result<&'static str> {
    let mut candidates: Vec<(&'static str, Vec<&str>)> = Vec::new();
    if std::env::var_os("WAYLAND_DISPLAY").is_some() && executable_on_path("wl-copy") {
        candidates.push(("wl-copy", vec!["--type", mime]));
    }
    if std::env::var_os("DISPLAY").is_some() && executable_on_path("xclip") {
        candidates.push(("xclip", vec!["-selection", "clipboard", "-t", mime]));
    }

    if candidates.is_empty() {
        bail!("no clipboard tool found (install wl-clipboard or xclip)");
    }

    let mut last_err = String::new();
    for (cmd, args) in candidates {
        // Must use Stdio::null() for stdout/stderr (never piped) because `wl-copy`
        // forks a background clipboard daemon that inherits open fds; reading a
        // piped stderr to EOF would block until the clipboard is overwritten.
        match Command::new(cmd)
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(mut child) => {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(bytes);
                }
                match child.wait() {
                    Ok(status) if status.success() => return Ok(cmd),
                    Ok(status) => last_err = format!("{cmd} exited with {status}"),
                    Err(e) => last_err = format!("{cmd}: {e}"),
                }
            }
            Err(e) => last_err = format!("{cmd}: {e}"),
        }
    }

    bail!("clipboard copy failed ({last_err})")
}

/// Copies a single image as `image/png` (so `Ctrl-V` pastes directly into browsers,
/// Discord, Slack, and image editors) or copies other/multiple files as `text/uri-list`.
pub fn copy_files_to_clipboard(paths: &[PathBuf]) -> Result<String> {
    if paths.is_empty() {
        bail!("no files selected");
    }

    if paths.len() == 1
        && !paths[0].is_dir()
        && FileKind::classify(&paths[0], false) == FileKind::Image
    {
        let png_bytes = encode_image_as_png(&paths[0])?;
        let via = pipe_bytes_to_clipboard("image/png", &png_bytes)?;
        return Ok(format!("image/png via {via}"));
    }

    let uri_list = paths_to_uri_list(paths);
    let via = pipe_bytes_to_clipboard("text/uri-list", uri_list.as_bytes())?;
    Ok(format!("text/uri-list via {via}"))
}

/// Launches a floating drag-source popup detached for grabbing files out of the
/// terminal into browsers or other GUI apps:
/// 1. Custom `fex.drag_cmd` if explicitly configured in Lua.
/// 2. Built-in pure-Rust Wayland popup (`fex --drag`) when `WAYLAND_DISPLAY` is set.
/// 3. External fallback (`ripdrag`, `dragon-drop`, `dragon`, `blobdrop`) on X11.
pub fn spawn_drag_source(
    paths: &[PathBuf],
    custom_cmd: Option<&DragCommand>,
    cli: &CliOverrides,
) -> Result<String> {
    if paths.is_empty() {
        bail!("no files selected");
    }

    if let Some(custom) = custom_cmd {
        Command::new(&custom.program)
            .args(&custom.args)
            .args(paths)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("failed to launch '{}'", custom.program))?;
        return Ok(custom.program.clone());
    }

    if std::env::var_os("WAYLAND_DISPLAY").is_some()
        && let Ok(exe) = std::env::current_exe()
    {
        let mut cmd = Command::new(&exe);
        cmd.arg("--drag");
        if let Some(ref cfg_path) = cli.config_path {
            cmd.arg("--config").arg(cfg_path);
        }
        if cli.clean {
            cmd.arg("--clean");
        }
        if cli.noplugin {
            cmd.arg("--noplugin");
        }
        cmd.args(paths)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("failed to launch '{} --drag'", exe.display()))?;
        return Ok("fex-drag".to_string());
    }

    let defaults: &[(&str, &[&str])] = &[
        ("ripdrag", &["-a", "-x"]),
        ("dragon-drop", &["-a", "-x"]),
        ("dragon", &["-a", "-x"]),
        ("blobdrop", &["-x"]),
    ];

    for (prog, args) in defaults {
        if executable_on_path(prog) {
            Command::new(prog)
                .args(*args)
                .args(paths)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .with_context(|| format!("failed to launch '{prog}'"))?;
            return Ok((*prog).to_string());
        }
    }

    bail!("no drag backend available (requires Wayland, fex.drag_cmd, or ripdrag/dragon-drop)")
}

fn validate_entry_name(name: &str) -> Result<&str> {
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

pub fn rename_entry(src: &Path, new_name: &str) -> Result<PathBuf> {
    let valid = validate_entry_name(new_name)?;
    let parent = src.parent().context("cannot rename root path")?;
    let dst = parent.join(valid);
    if dst == src {
        return Ok(dst);
    }
    if dst.exists() || fs::symlink_metadata(&dst).is_ok() {
        bail!("'{}' already exists", valid);
    }
    rename_noreplace(src, &dst)
        .with_context(|| format!("failed to rename {} to {}", src.display(), dst.display()))?;
    Ok(dst)
}

pub fn create_file(dir: &Path, name: &str) -> Result<PathBuf> {
    let valid = validate_entry_name(name)?;
    let dst = dir.join(valid);
    if dst.exists() || fs::symlink_metadata(&dst).is_ok() {
        bail!("'{}' already exists", valid);
    }
    fs::File::create_new(&dst)
        .with_context(|| format!("failed to create file {}", dst.display()))?;
    Ok(dst)
}

pub fn create_dir(dir: &Path, name: &str) -> Result<PathBuf> {
    let valid = validate_entry_name(name)?;
    let dst = dir.join(valid);
    if dst.exists() || fs::symlink_metadata(&dst).is_ok() {
        bail!("'{}' already exists", valid);
    }
    fs::create_dir(&dst)
        .with_context(|| format!("failed to create directory {}", dst.display()))?;
    Ok(dst)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn temporary_workspaces_are_private_and_cleaned_up() {
        let root = TempDir::new().unwrap();
        let dir = private_tempdir_in(root.path()).unwrap();
        let path = dir.path().to_owned();
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
        drop(dir);
        assert!(!path.exists());
    }

    #[test]
    fn concurrent_destinations_are_never_replaced() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("src");
        let target = dir.path().join("target");
        let dst = dir.path().join("dst");
        fs::write(&src, "new").unwrap();
        fs::write(&target, "old").unwrap();
        symlink(&target, &dst).unwrap();
        assert!(copy_path_recursive_inner(&src, &dst, &mut None).is_err());
        assert!(rename_noreplace(&src, &dst).is_err());
        assert!(create_file(dir.path(), "dst").is_err());
        assert!(dst.is_symlink());
        assert_eq!(fs::read_to_string(&target).unwrap(), "old");
    }

    #[test]
    fn copy_handles_files_dirs_and_collisions() {
        let root = TempDir::new().unwrap();
        let src_file = root.path().join("hello.txt");
        fs::write(&src_file, "world").unwrap();

        // Copy into same directory triggers collision renaming.
        let count = copy_entries(std::slice::from_ref(&src_file), root.path()).unwrap();
        assert_eq!(count, 1);
        assert_eq!(
            fs::read_to_string(root.path().join("hello (1).txt")).unwrap(),
            "world"
        );

        // Copy recursive directory into destination.
        let nested = root.path().join("folder/sub");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("a.txt"), "nested").unwrap();
        let dest = root.path().join("dest");
        fs::create_dir(&dest).unwrap();

        copy_entries(&[root.path().join("folder")], &dest).unwrap();
        assert_eq!(
            fs::read_to_string(dest.join("folder/sub/a.txt")).unwrap(),
            "nested"
        );

        // Copying a directory into itself must error.
        assert!(copy_entries(&[root.path().join("folder")], &nested).is_err());
    }

    #[test]
    fn move_rename_create_and_delete_work() {
        let root = TempDir::new().unwrap();
        let created = create_file(root.path(), "note.md").unwrap();
        assert!(created.exists());

        let renamed = rename_entry(&created, "notes.md").unwrap();
        assert!(!created.exists());
        assert!(renamed.exists());

        let sub = create_dir(root.path(), "sub").unwrap();
        move_entries(&[renamed], &sub).unwrap();
        let moved = sub.join("notes.md");
        assert!(moved.exists());

        assert!(rename_entry(&moved, "bad/name").is_err());
        assert!(create_file(&sub, "notes.md").is_err());

        delete_entries(std::slice::from_ref(&sub)).unwrap();
        assert!(!sub.exists());
    }

    #[test]
    fn bulk_rename_handles_swaps_and_rejects_collisions() {
        let root = TempDir::new().unwrap();
        let a = root.path().join("a.txt");
        let b = root.path().join("b.txt");
        let untouched = root.path().join("keep.txt");
        fs::write(&a, "from-a").unwrap();
        fs::write(&b, "from-b").unwrap();
        fs::write(&untouched, "stay").unwrap();

        // Cyclic swap a.txt <-> b.txt must succeed cleanly.
        let moved = apply_bulk_rename(
            &[a.clone(), b.clone()],
            &["b.txt".to_string(), "a.txt".to_string()],
        )
        .unwrap();
        assert_eq!(moved, 2);
        assert_eq!(fs::read_to_string(&a).unwrap(), "from-b");
        assert_eq!(fs::read_to_string(&b).unwrap(), "from-a");

        // Reject collision with untouched file, duplicate targets, and mismatched counts.
        assert!(apply_bulk_rename(std::slice::from_ref(&a), &["keep.txt".to_string()]).is_err());
        assert!(
            apply_bulk_rename(
                &[a.clone(), b.clone()],
                &["same.txt".to_string(), "same.txt".to_string()]
            )
            .is_err()
        );
        assert!(apply_bulk_rename(&[a, b], &["only_one.txt".to_string()]).is_err());
    }

    #[test]
    fn encodes_non_png_image_as_png_bytes() {
        let dir = TempDir::new().unwrap();
        let jpg_path = dir.path().join("photo.jpg");
        let img = image::RgbImage::from_pixel(8, 8, image::Rgb([10, 20, 30]));
        img.save(&jpg_path).unwrap();

        let png_bytes = encode_image_as_png(&jpg_path).unwrap();
        assert_eq!(&png_bytes[..8], b"\x89PNG\r\n\x1a\n");
    }

    #[test]
    fn symlink_entries_creates_unique_symlinks() {
        let root = TempDir::new().unwrap();
        let src = root.path().join("note.txt");
        fs::write(&src, "hello").unwrap();
        let dest = root.path().join("links");
        fs::create_dir(&dest).unwrap();

        assert_eq!(
            symlink_entries(std::slice::from_ref(&src), &dest).unwrap(),
            1
        );
        let first = dest.join("note.txt");
        assert!(
            fs::symlink_metadata(&first)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&first).unwrap(), "hello");

        // Second symlink into the same directory avoids collision.
        assert_eq!(symlink_entries(&[src], &dest).unwrap(), 1);
        let second = dest.join("note (1).txt");
        assert!(
            fs::symlink_metadata(&second)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn copy_entries_with_progress_reports_files_bytes_and_transport() {
        let root = TempDir::new().unwrap();
        let folder = root.path().join("bundle");
        fs::create_dir_all(folder.join("sub")).unwrap();
        fs::write(folder.join("a.bin"), vec![1u8; 4096]).unwrap();
        fs::write(folder.join("sub/b.bin"), vec![2u8; 8192]).unwrap();
        let dest = root.path().join("out");
        fs::create_dir(&dest).unwrap();

        let (tx, mut rx) = mpsc::unbounded_channel();
        let count = copy_entries_with_progress(&[folder], &dest, Some(tx)).unwrap();
        assert_eq!(count, 1);

        let mut updates = Vec::new();
        while let Ok(p) = rx.try_recv() {
            updates.push(p);
        }
        assert!(!updates.is_empty());
        let last = updates.last().unwrap();
        assert!(!last.is_ssh);
        assert_eq!(last.transport, "Local");
        assert!(!last.scanning);
        assert_eq!(last.files_total, 2);
        assert_eq!(last.files_done, 2);
        assert_eq!(last.bytes_total, 4096 + 8192);
        assert_eq!(last.bytes_done, 4096 + 8192);
        assert_eq!(last.percent(), Some(100));
        assert!(last.compact_status().contains("Copying (Local)"));
        assert!(last.compact_status().contains("100%"));
    }

    #[test]
    fn delete_entries_with_progress_removes_tree_and_reports_progress() {
        let root = TempDir::new().unwrap();
        let folder = root.path().join("doomed");
        fs::create_dir_all(folder.join("nested")).unwrap();
        fs::write(folder.join("one.bin"), vec![1u8; 2048]).unwrap();
        fs::write(folder.join("nested/two.bin"), vec![2u8; 6144]).unwrap();

        let (tx, mut rx) = mpsc::unbounded_channel();
        let count =
            delete_entries_with_progress(std::slice::from_ref(&folder), Some(tx)).unwrap();
        assert_eq!(count, 1);
        assert!(!folder.exists());

        let mut updates = Vec::new();
        while let Ok(p) = rx.try_recv() {
            updates.push(p);
        }
        let last = updates.last().unwrap();
        assert_eq!(last.kind, TransferKind::Delete);
        assert_eq!(last.files_total, 2);
        assert_eq!(last.files_done, 2);
        assert_eq!(last.bytes_total, 2048 + 6144);
        assert_eq!(last.bytes_done, 2048 + 6144);
        assert_eq!(last.percent(), Some(100));
        assert!(last.compact_status().contains("Deleting (Local)"));
    }
}
