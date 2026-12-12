use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::fs_entry::format_size;

const AUTO_MAX_ENTRIES: usize = 25_000;
const AUTO_MAX_DURATION: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirSizeValue {
    pub bytes: u64,
    pub partial: bool,
}

impl DirSizeValue {
    pub fn format(self) -> String {
        if self.partial {
            format!(">{}", format_size(self.bytes))
        } else {
            format_size(self.bytes)
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct WalkBudget {
    pub max_entries: usize,
    pub max_duration: Duration,
}

impl Default for WalkBudget {
    fn default() -> Self {
        Self {
            max_entries: AUTO_MAX_ENTRIES,
            max_duration: AUTO_MAX_DURATION,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DirSizeRequest {
    pub generation: u64,
    pub dirs: Vec<PathBuf>,
    pub uncapped: bool,
}

#[derive(Debug, Clone)]
pub struct DirSizeUpdate {
    pub generation: u64,
    pub path: PathBuf,
    pub value: DirSizeValue,
}

pub fn spawn_dir_size_worker() -> (
    mpsc::UnboundedSender<DirSizeRequest>,
    mpsc::UnboundedReceiver<DirSizeUpdate>,
) {
    let (req_tx, mut req_rx) = mpsc::unbounded_channel::<DirSizeRequest>();
    let (res_tx, res_rx) = mpsc::unbounded_channel::<DirSizeUpdate>();

    tokio::spawn(async move {
        let mut active_cancel: Option<Arc<AtomicBool>> = None;
        let mut active_task: Option<JoinHandle<()>> = None;

        while let Some(req) = req_rx.recv().await {
            let mut latest = req;
            while let Ok(newer) = req_rx.try_recv() {
                latest = newer;
            }

            if let Some(cancel) = active_cancel.take() {
                cancel.store(true, Ordering::Relaxed);
            }
            if let Some(handle) = active_task.take() {
                handle.abort();
            }

            if latest.dirs.is_empty() {
                continue;
            }

            let cancel = Arc::new(AtomicBool::new(false));
            let cancel_worker = Arc::clone(&cancel);
            let tx = res_tx.clone();
            let generation = latest.generation;
            let dirs = latest.dirs;
            let budget = (!latest.uncapped).then(WalkBudget::default);

            active_cancel = Some(cancel);
            active_task = Some(tokio::task::spawn_blocking(move || {
                for dir in dirs {
                    if cancel_worker.load(Ordering::Relaxed) {
                        break;
                    }
                    if let Some(value) = compute_dir_size(&dir, &cancel_worker, budget)
                        && tx
                            .send(DirSizeUpdate {
                                generation,
                                path: dir,
                                value,
                            })
                            .is_err()
                    {
                        break;
                    }
                }
            }));
        }

        if let Some(cancel) = active_cancel {
            cancel.store(true, Ordering::Relaxed);
        }
        if let Some(handle) = active_task {
            handle.abort();
        }
    });

    (req_tx, res_rx)
}

fn is_virtual_fs_path(path: &Path) -> bool {
    matches!(path.to_str(), Some("/proc" | "/sys" | "/dev" | "/run"))
        || path.starts_with("/proc/")
        || path.starts_with("/sys/")
        || path.starts_with("/dev/")
}

pub fn compute_dir_size(
    root: &Path,
    cancel: &AtomicBool,
    budget: Option<WalkBudget>,
) -> Option<DirSizeValue> {
    if is_virtual_fs_path(root) {
        return None;
    }

    // Use symlink_metadata on the root itself; if root is a symlink to a dir,
    // follow once to inspect its target filesystem device.
    let root_meta = fs::metadata(root).ok()?;
    if !root_meta.is_dir() {
        return None;
    }
    let root_dev = root_meta.dev();

    let start = Instant::now();
    let mut stack = vec![root.to_path_buf()];
    let mut seen_hardlinks: HashSet<(u64, u64)> = HashSet::new();
    let mut total_bytes: u64 = 0;
    let mut visited: usize = 0;

    while let Some(dir) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }

        let Ok(read_dir) = fs::read_dir(&dir) else {
            continue;
        };

        for entry in read_dir {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            visited += 1;

            if let Some(b) = budget
                && (visited >= b.max_entries
                    || (visited.is_multiple_of(256) && start.elapsed() >= b.max_duration))
            {
                return Some(DirSizeValue {
                    bytes: total_bytes,
                    partial: true,
                });
            }

            let Ok(entry) = entry else {
                continue;
            };
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };

            // Stay on the same filesystem (du -x) and never follow symlinks.
            if meta.dev() != root_dev {
                continue;
            }

            if meta.file_type().is_symlink() {
                total_bytes = total_bytes.saturating_add(meta.len());
            } else if meta.is_dir() {
                if !is_virtual_fs_path(&path) {
                    stack.push(path);
                }
            } else {
                if meta.nlink() > 1 && !seen_hardlinks.insert((meta.dev(), meta.ino())) {
                    continue;
                }
                total_bytes = total_bytes.saturating_add(meta.len());
            }
        }
    }

    Some(DirSizeValue {
        bytes: total_bytes,
        partial: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn computes_recursive_dir_size_and_deduplicates_hardlinks() {
        let dir = TempDir::new().unwrap();
        let sub = dir.path().join("nested/deep");
        fs::create_dir_all(&sub).unwrap();

        let f1 = dir.path().join("a.bin");
        fs::write(&f1, vec![0u8; 1000]).unwrap();
        let f2 = sub.join("b.bin");
        fs::write(&f2, vec![1u8; 2500]).unwrap();
        // Hardlink to f1 must not be counted twice.
        fs::hard_link(&f1, sub.join("a_link.bin")).unwrap();

        let cancel = AtomicBool::new(false);
        let val = compute_dir_size(dir.path(), &cancel, None).unwrap();
        assert!(!val.partial);
        assert_eq!(val.bytes, 3500);
        assert_eq!(val.format(), "3.4 KiB");
    }

    #[test]
    fn caps_large_walk_and_marks_partial() {
        let dir = TempDir::new().unwrap();
        for i in 0..20 {
            fs::write(dir.path().join(format!("f{i}.txt")), vec![b'x'; 500]).unwrap();
        }

        let cancel = AtomicBool::new(false);
        let tiny_budget = WalkBudget {
            max_entries: 5,
            max_duration: Duration::from_secs(5),
        };
        let val = compute_dir_size(dir.path(), &cancel, Some(tiny_budget)).unwrap();
        assert!(val.partial);
        assert!(val.format().starts_with('>'));
    }

    #[test]
    fn respects_cancellation_flag() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("a.txt"), "hello").unwrap();

        let cancel = AtomicBool::new(true);
        assert!(compute_dir_size(dir.path(), &cancel, None).is_none());
    }
}
