use std::path::{Path, PathBuf};

use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::mpsc;

pub struct DirWatcher {
    watcher: Option<RecommendedWatcher>,
    watched_dir: Option<PathBuf>,
}

impl DirWatcher {
    pub fn new(tx: mpsc::UnboundedSender<()>) -> Self {
        let watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            if let Ok(event) = res {
                // Ignore read-only access events so opening files for preview
                // never triggers an infinite reload loop.
                if matches!(event.kind, EventKind::Access(_)) {
                    return;
                }
                let _ = tx.send(());
            }
        })
        .ok();

        Self {
            watcher,
            watched_dir: None,
        }
    }

    pub fn watch(&mut self, dir: &Path) {
        if self.watched_dir.as_deref() == Some(dir) {
            return;
        }
        let Some(ref mut watcher) = self.watcher else {
            return;
        };
        if let Some(prev) = self.watched_dir.take() {
            let _ = watcher.unwatch(&prev);
        }
        if watcher.watch(dir, RecursiveMode::NonRecursive).is_ok() {
            self.watched_dir = Some(dir.to_path_buf());
        }
    }
}
