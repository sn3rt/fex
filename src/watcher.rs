use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use notify::{
    Config as NotifyConfig, Event, EventKind, PollWatcher, RecommendedWatcher, RecursiveMode,
    Watcher,
};
use tokio::sync::mpsc;

const POLL_FALLBACK_INTERVAL: Duration = Duration::from_millis(250);

enum WatcherBackend {
    Native(RecommendedWatcher),
    Poll(PollWatcher),
}

impl WatcherBackend {
    fn new<F>(handler: F, compare_contents: bool) -> Option<Self>
    where
        F: Fn(notify::Result<Event>) + Send + Sync + Clone + 'static,
    {
        if let Ok(native) = notify::recommended_watcher(handler.clone()) {
            return Some(Self::Native(native));
        }
        // Fallback when inotify instance limits (e.g. fs.inotify.max_user_instances=128)
        // are exhausted on the host.
        let cfg = NotifyConfig::default()
            .with_poll_interval(POLL_FALLBACK_INTERVAL)
            .with_compare_contents(compare_contents);
        PollWatcher::new(handler, cfg).ok().map(Self::Poll)
    }

    fn watch(&mut self, path: &Path, mode: RecursiveMode) -> notify::Result<()> {
        match self {
            Self::Native(w) => w.watch(path, mode),
            Self::Poll(w) => w.watch(path, mode),
        }
    }

    fn unwatch(&mut self, path: &Path) -> notify::Result<()> {
        match self {
            Self::Native(w) => w.unwatch(path),
            Self::Poll(w) => w.unwatch(path),
        }
    }
}

pub struct DirWatcher {
    watcher: Option<WatcherBackend>,
    watched_dir: Option<PathBuf>,
}

impl DirWatcher {
    pub fn new(tx: mpsc::UnboundedSender<()>) -> Self {
        let watcher = WatcherBackend::new(
            move |res: notify::Result<Event>| {
                if let Ok(event) = res {
                    // Ignore read-only access events so opening files for preview
                    // never triggers an infinite reload loop.
                    if matches!(event.kind, EventKind::Access(_)) {
                        return;
                    }
                    let _ = tx.send(());
                }
            },
            false,
        );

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

/// Watches config directories (never individual files) so atomic `mv` replacements
/// of `init.lua` or `lua/palette.lua` continue triggering reload notifications.
pub struct ConfigWatcher {
    watcher: Option<WatcherBackend>,
    watched_dirs: HashSet<PathBuf>,
}

impl ConfigWatcher {
    pub fn new(tx: mpsc::UnboundedSender<()>) -> Self {
        let watcher = WatcherBackend::new(
            move |res: notify::Result<Event>| {
                if let Ok(event) = res {
                    if matches!(event.kind, EventKind::Access(_)) {
                        return;
                    }
                    let relevant = event.paths.is_empty()
                        || event.paths.iter().any(|p| {
                            p.extension().and_then(|e| e.to_str()) == Some("lua") || p.is_dir()
                        });
                    if relevant {
                        let _ = tx.send(());
                    }
                }
            },
            true,
        );

        Self {
            watcher,
            watched_dirs: HashSet::new(),
        }
    }

    pub fn sync_dirs(&mut self, dirs: &[PathBuf]) {
        let Some(ref mut watcher) = self.watcher else {
            return;
        };

        let desired: HashSet<PathBuf> = dirs.iter().filter(|d| d.is_dir()).cloned().collect();

        let to_remove: Vec<PathBuf> = self
            .watched_dirs
            .iter()
            .filter(|d| !desired.contains(*d))
            .cloned()
            .collect();
        for dir in to_remove {
            let _ = watcher.unwatch(&dir);
            self.watched_dirs.remove(&dir);
        }

        for dir in desired {
            if !self.watched_dirs.contains(&dir)
                && watcher.watch(&dir, RecursiveMode::NonRecursive).is_ok()
            {
                self.watched_dirs.insert(dir);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[tokio::test]
    async fn config_watcher_survives_atomic_mv_replacement() {
        let dir = TempDir::new().unwrap();
        let lua_dir = dir.path().join("lua");
        fs::create_dir_all(&lua_dir).unwrap();
        let palette = lua_dir.join("palette.lua");
        fs::write(&palette, "return { dir = '#111111' }\n").unwrap();

        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut cw = ConfigWatcher::new(tx);
        cw.sync_dirs(&[dir.path().to_path_buf(), lua_dir.clone()]);

        // First atomic mv replacement
        let tmp1 = lua_dir.join("palette.lua.tmp");
        fs::write(&tmp1, "return { dir = '#222222' }\n").unwrap();
        fs::rename(&tmp1, &palette).unwrap();

        tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("expected watch event on first atomic mv")
            .expect("watch channel closed");

        // Drain any burst events before second mv
        tokio::time::sleep(Duration::from_millis(300)).await;
        while rx.try_recv().is_ok() {}

        // Second atomic mv replacement — proves directory watch did NOT lose track
        let tmp2 = lua_dir.join("palette.lua.tmp");
        fs::write(&tmp2, "return { dir = '#333333' }\n").unwrap();
        fs::rename(&tmp2, &palette).unwrap();

        tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("expected watch event on second atomic mv")
            .expect("watch channel closed");
    }
}
