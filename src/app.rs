use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::SystemTime;

use anyhow::{Context, Result};
use ratatui::layout::Rect;
use ratatui::widgets::ListState;
use ratatui_image::protocol::Protocol;

use crate::config::{Config, DirSizeMode, PaneKind};
use crate::dir_size::{DirSizeRequest, DirSizeUpdate, DirSizeValue};
use crate::fs_entry::{FileEntry, FileKind, SortMode, read_dir_entries, sort_entries};
use crate::ops::Clipboard;
use crate::preview::video_player::{VideoCommand, VideoFrame, pack_size};
use crate::preview::{PreviewContent, PreviewRequest, PreviewResult};
use crate::prompt::PromptState;
use crate::search::{FuzzyBatch, FuzzyCandidate, FuzzyMatch, filter_entries, score_candidates};

const MAX_FUZZY_RESULTS: usize = 200;

#[derive(Debug, Clone)]
pub enum PromptKind {
    Rename(PathBuf),
    NewFile,
    NewDir,
}

impl PromptKind {
    pub fn title(&self) -> &'static str {
        match self {
            Self::Rename(_) => "Rename",
            Self::NewFile => "New File",
            Self::NewDir => "New Directory",
        }
    }
}

#[derive(Debug)]
pub struct FuzzyState {
    pub generation: u64,
    pub prompt: PromptState,
    pub candidates: Vec<FuzzyCandidate>,
    pub matches: Vec<FuzzyMatch>,
    pub selected: usize,
    pub scanning: bool,
    pub cancel: Arc<AtomicBool>,
}

impl FuzzyState {
    pub fn new(generation: u64, cancel: Arc<AtomicBool>) -> Self {
        Self {
            generation,
            prompt: PromptState::empty(),
            candidates: Vec::new(),
            matches: Vec::new(),
            selected: 0,
            scanning: true,
            cancel,
        }
    }

    pub fn recompute_matches(&mut self) {
        self.matches = score_candidates(&self.candidates, self.prompt.as_str(), MAX_FUZZY_RESULTS);
        if self.matches.is_empty() {
            self.selected = 0;
        } else {
            self.selected = self.selected.min(self.matches.len() - 1);
        }
    }

    pub fn move_selection(&mut self, delta: isize) {
        if self.matches.is_empty() {
            self.selected = 0;
            return;
        }
        let max_idx = (self.matches.len() - 1) as isize;
        self.selected = (self.selected as isize + delta).clamp(0, max_idx) as usize;
    }

    pub fn selected_match(&self) -> Option<&FuzzyMatch> {
        self.matches.get(self.selected)
    }
}

#[derive(Debug)]
pub enum InputMode {
    Normal,
    ConfirmDelete {
        targets: Vec<PathBuf>,
        allow_trash: bool,
    },
    ConfirmDrop(Vec<PathBuf>),
    Prompt {
        kind: PromptKind,
        prompt: PromptState,
    },
    Filter(PromptState),
    FuzzyFind(Box<FuzzyState>),
    Help,
}

#[derive(Debug, Clone)]
pub struct StatusMessage {
    pub text: String,
    pub is_error: bool,
}

pub enum PreviewState {
    Empty,
    Loading,
    Ready(Box<PreviewContent>),
}

#[derive(Debug)]
pub enum TaskResult {
    Ok {
        message: String,
        select_path: Option<PathBuf>,
        clear_clipboard: bool,
    },
    Err(String),
}

pub struct App {
    pub config: Config,
    pub cwd: PathBuf,
    pub all_entries: Vec<FileEntry>,
    pub entries: Vec<FileEntry>,
    pub parent_entries: Vec<FileEntry>,
    pub parent_list_state: ListState,
    pub filter: Option<String>,
    pub list_state: ListState,
    pub dir_history: HashMap<PathBuf, PathBuf>,
    pub dir_size_cache: HashMap<PathBuf, (Option<SystemTime>, DirSizeValue)>,
    pub dir_size_generation: u64,
    pub fuzzy_generation: u64,
    pub marked: HashSet<PathBuf>,
    pub clipboard: Option<Clipboard>,
    pub show_hidden: bool,
    pub sort_mode: SortMode,
    pub mode: InputMode,
    pub preview: PreviewState,
    pub preview_scroll: u16,
    pub preview_generation: u64,
    pub preview_render_size: Arc<AtomicU32>,
    pub video_frame: Option<Protocol>,
    pub video_playing: bool,
    pub status: Option<StatusMessage>,
    pub should_quit: bool,
    pub op_in_progress: bool,
    /// Where the file list and the preview were last drawn, so the mouse
    /// wheel scrolls whichever it is over.
    pub list_area: Rect,
    pub preview_area: Rect,
}

impl App {
    pub fn new(start_dir: PathBuf, config: Config) -> Result<Self> {
        let cwd = fs::canonicalize(&start_dir).unwrap_or(start_dir);
        let show_hidden = config.show_hidden;
        let sort_mode = config.sort_mode;
        let mut app = Self {
            config,
            cwd,
            all_entries: Vec::new(),
            entries: Vec::new(),
            parent_entries: Vec::new(),
            parent_list_state: ListState::default(),
            filter: None,
            list_state: ListState::default(),
            dir_history: HashMap::new(),
            dir_size_cache: HashMap::new(),
            dir_size_generation: 0,
            fuzzy_generation: 0,
            marked: HashSet::new(),
            clipboard: None,
            show_hidden,
            sort_mode,
            mode: InputMode::Normal,
            preview: PreviewState::Empty,
            preview_scroll: 0,
            preview_generation: 0,
            preview_render_size: Arc::new(AtomicU32::new(pack_size(60, 24))),
            video_frame: None,
            video_playing: false,
            status: None,
            should_quit: false,
            op_in_progress: false,
            list_area: Rect::default(),
            preview_area: Rect::default(),
        };
        app.reload_dir(None)?;
        Ok(app)
    }

    pub fn selected_index(&self) -> Option<usize> {
        self.list_state.selected()
    }

    pub fn selected_entry(&self) -> Option<&FileEntry> {
        self.selected_index().and_then(|i| self.entries.get(i))
    }

    pub fn set_info(&mut self, text: impl Into<String>) {
        self.status = Some(StatusMessage {
            text: text.into(),
            is_error: false,
        });
    }

    pub fn set_error(&mut self, text: impl Into<String>) {
        self.status = Some(StatusMessage {
            text: text.into(),
            is_error: true,
        });
    }

    pub fn clear_status(&mut self) {
        self.status = None;
    }

    pub fn reload_dir(&mut self, preferred_selection: Option<&Path>) -> Result<()> {
        let prev_selected_path = preferred_selection
            .map(Path::to_path_buf)
            .or_else(|| self.selected_entry().map(|e| e.path.clone()))
            .or_else(|| self.dir_history.get(&self.cwd).cloned());

        let prev_index = self.list_state.selected().unwrap_or(0);
        self.all_entries = read_dir_entries(&self.cwd, self.show_hidden, self.sort_mode)?;

        // Hydrate cached directory sizes immediately so revisiting folders is instant.
        let mut hydrated_any = false;
        for entry in &mut self.all_entries {
            if entry.is_dir
                && let Some((cached_mtime, val)) = self.dir_size_cache.get(&entry.path)
                && *cached_mtime == entry.modified
            {
                entry.dir_size = Some(*val);
                entry.size = val.bytes;
                hydrated_any = true;
            }
        }
        if hydrated_any && self.sort_mode == SortMode::Size {
            sort_entries(&mut self.all_entries, self.sort_mode);
        }

        self.rebuild_visible_entries(prev_selected_path.as_deref(), prev_index);

        // Drop stale marks for files that no longer exist on disk.
        self.marked
            .retain(|p| p.exists() || fs::symlink_metadata(p).is_ok());
        self.refresh_parent_entries();
        Ok(())
    }

    pub fn refresh_parent_entries(&mut self) {
        if !self.config.ui.panes.contains(&PaneKind::Parent) {
            self.parent_entries.clear();
            self.parent_list_state.select(None);
            return;
        }
        let Some(parent_dir) = self.cwd.parent() else {
            self.parent_entries.clear();
            self.parent_list_state.select(None);
            return;
        };
        match read_dir_entries(parent_dir, self.show_hidden, self.sort_mode) {
            Ok(entries) => {
                let selected = entries.iter().position(|e| e.path == self.cwd);
                self.parent_entries = entries;
                self.parent_list_state.select(selected);
            }
            Err(_) => {
                self.parent_entries.clear();
                self.parent_list_state.select(None);
            }
        }
    }

    fn rebuild_visible_entries(
        &mut self,
        preferred_selection: Option<&Path>,
        fallback_index: usize,
    ) {
        self.entries = match self.filter.as_deref() {
            Some(query) if !query.trim().is_empty() => {
                let indices = filter_entries(&self.all_entries, query);
                indices
                    .into_iter()
                    .map(|i| self.all_entries[i].clone())
                    .collect()
            }
            _ => self.all_entries.clone(),
        };

        if self.entries.is_empty() {
            self.list_state.select(None);
        } else if let Some(target) = preferred_selection
            && let Some(pos) = self.entries.iter().position(|e| e.path == target)
        {
            self.list_state.select(Some(pos));
        } else {
            let clamped = fallback_index.min(self.entries.len().saturating_sub(1));
            self.list_state.select(Some(clamped));
        }
    }

    pub fn set_filter_query(&mut self, query: Option<String>) {
        let prev_selected = self.selected_entry().map(|e| e.path.clone());
        let normalized = query.filter(|q| !q.is_empty());
        self.filter = normalized;
        self.rebuild_visible_entries(prev_selected.as_deref(), 0);
    }

    pub fn clear_filter(&mut self) -> bool {
        if self.filter.is_some() {
            self.set_filter_query(None);
            true
        } else {
            false
        }
    }

    fn record_history(&mut self) {
        if let Some(entry) = self.selected_entry() {
            self.dir_history
                .insert(self.cwd.clone(), entry.path.clone());
        }
    }

    pub fn move_cursor(&mut self, delta: isize) -> bool {
        if self.entries.is_empty() {
            return false;
        }
        let current = self.list_state.selected().unwrap_or(0) as isize;
        let max_idx = (self.entries.len() - 1) as isize;
        let next = (current + delta).clamp(0, max_idx) as usize;
        if Some(next) != self.list_state.selected() {
            self.list_state.select(Some(next));
            self.record_history();
            true
        } else {
            false
        }
    }

    pub fn jump_top(&mut self) -> bool {
        if self.entries.is_empty() || self.list_state.selected() == Some(0) {
            return false;
        }
        self.list_state.select(Some(0));
        self.record_history();
        true
    }

    pub fn jump_bottom(&mut self) -> bool {
        if self.entries.is_empty() {
            return false;
        }
        let last = self.entries.len() - 1;
        if self.list_state.selected() == Some(last) {
            return false;
        }
        self.list_state.select(Some(last));
        self.record_history();
        true
    }

    pub fn change_dir(&mut self, new_dir: PathBuf, select_target: Option<&Path>) -> Result<()> {
        self.record_history();
        let resolved = fs::canonicalize(&new_dir).unwrap_or(new_dir);
        let prev_cwd = std::mem::replace(&mut self.cwd, resolved);
        let prev_filter = self.filter.take();
        if let Err(err) = self.reload_dir(select_target) {
            self.cwd = prev_cwd;
            self.filter = prev_filter;
            return Err(err);
        }
        Ok(())
    }

    pub fn go_parent(&mut self) -> Result<bool> {
        let Some(parent) = self.cwd.parent().map(Path::to_path_buf) else {
            return Ok(false);
        };
        let child = self.cwd.clone();
        self.change_dir(parent, Some(&child))?;
        Ok(true)
    }

    pub fn go_home(&mut self) -> Result<bool> {
        let home = std::env::var("HOME").context("HOME environment variable is not set")?;
        let home_path = PathBuf::from(home);
        if home_path == self.cwd {
            return Ok(false);
        }
        self.change_dir(home_path, None)?;
        Ok(true)
    }

    pub fn toggle_hidden(&mut self) -> Result<()> {
        self.show_hidden = !self.show_hidden;
        self.reload_dir(None)?;
        self.set_info(if self.show_hidden {
            "Showing hidden files"
        } else {
            "Hiding dotfiles"
        });
        Ok(())
    }

    pub fn cycle_sort(&mut self) -> Result<()> {
        self.sort_mode = self.sort_mode.next();
        self.reload_dir(None)?;
        self.set_info(format!("Sorted by {}", self.sort_mode.label()));
        Ok(())
    }

    pub fn toggle_mark(&mut self) -> bool {
        let Some(path) = self.selected_entry().map(|e| e.path.clone()) else {
            return false;
        };
        if !self.marked.remove(&path) {
            self.marked.insert(path);
        }
        self.move_cursor(1)
    }

    pub fn clear_marks(&mut self) {
        if !self.marked.is_empty() {
            let count = self.marked.len();
            self.marked.clear();
            self.set_info(format!("Cleared {count} mark(s)"));
        }
    }

    pub fn active_targets(&self) -> Vec<PathBuf> {
        if !self.marked.is_empty() {
            let mut items: Vec<PathBuf> = self.marked.iter().cloned().collect();
            items.sort();
            items
        } else {
            self.selected_entry()
                .map(|e| vec![e.path.clone()])
                .unwrap_or_default()
        }
    }

    pub fn yank_copy(&mut self) {
        let targets = self.active_targets();
        if targets.is_empty() {
            return;
        }
        let n = targets.len();
        self.clipboard = Some(Clipboard::Copy(targets));
        self.marked.clear();
        self.set_info(format!("Yanked {n} item(s) to copy"));
    }

    pub fn yank_cut(&mut self) {
        let targets = self.active_targets();
        if targets.is_empty() {
            return;
        }
        let n = targets.len();
        self.clipboard = Some(Clipboard::Cut(targets));
        self.marked.clear();
        self.set_info(format!("Marked {n} item(s) to move"));
    }

    pub fn make_preview_request(&mut self) -> Option<PreviewRequest> {
        self.preview_generation = self.preview_generation.wrapping_add(1);
        self.preview_scroll = 0;
        self.video_frame = None;
        self.video_playing = false;

        let Some(entry) = self.selected_entry() else {
            self.preview = PreviewState::Empty;
            return None;
        };

        let path = entry.path.clone();
        let kind = entry.kind;
        self.preview = PreviewState::Loading;

        Some(PreviewRequest {
            generation: self.preview_generation,
            path,
            kind,
            show_hidden: self.show_hidden,
            sort_mode: self.sort_mode,
        })
    }

    pub fn video_command_for_selection(&mut self) -> VideoCommand {
        if !self.config.preview.video_autoplay {
            self.video_playing = false;
            return VideoCommand::Stop;
        }
        let video_path = self
            .selected_entry()
            .filter(|e| e.kind == FileKind::Video)
            .map(|e| e.path.clone());
        if let Some(path) = video_path {
            self.video_playing = true;
            return VideoCommand::Start {
                generation: self.preview_generation,
                path,
            };
        }
        self.video_playing = false;
        VideoCommand::Stop
    }

    pub fn toggle_video_playback(&mut self) -> Option<VideoCommand> {
        let video_path = self
            .selected_entry()
            .filter(|e| e.kind == FileKind::Video)
            .map(|e| e.path.clone())?;
        if self.video_playing {
            self.video_playing = false;
            Some(VideoCommand::Stop)
        } else {
            self.video_playing = true;
            Some(VideoCommand::Start {
                generation: self.preview_generation,
                path: video_path,
            })
        }
    }

    pub fn apply_video_frame(&mut self, frame: VideoFrame) {
        if frame.generation != self.preview_generation || !self.video_playing {
            return;
        }
        self.video_frame = Some(frame.protocol);
    }

    pub fn apply_preview_result(&mut self, result: PreviewResult) {
        if result.generation != self.preview_generation {
            return;
        }
        self.preview = PreviewState::Ready(Box::new(result.content));
    }

    pub fn scroll_preview(&mut self, delta: i32) {
        if let PreviewState::Ready(content) = &self.preview {
            let max_scroll = match content.as_ref() {
                PreviewContent::Text(tp) => tp.line_count.saturating_sub(1) as i32,
                PreviewContent::Archive(ar) => ar.entries.len().saturating_sub(1) as i32,
                PreviewContent::Pdf {
                    text_fallback: Some(txt),
                    ..
                } => txt.lines().count().saturating_sub(1) as i32,
                _ => return,
            };
            let next = (self.preview_scroll as i32 + delta).clamp(0, max_scroll);
            self.preview_scroll = next as u16;
        }
    }

    pub fn invalidate_dir_size_cache(&mut self) {
        let cwd = self.cwd.clone();
        self.dir_size_cache
            .retain(|path, _| !path.starts_with(&cwd) && !cwd.starts_with(path));
    }

    pub fn make_dir_size_request(&mut self, force_uncapped: bool) -> DirSizeRequest {
        self.dir_size_generation = self.dir_size_generation.wrapping_add(1);

        if force_uncapped {
            for entry in &mut self.all_entries {
                if entry.is_dir {
                    self.dir_size_cache.remove(&entry.path);
                }
            }
        }

        let dirs = if !force_uncapped && self.config.dir_size != DirSizeMode::Auto {
            Vec::new()
        } else {
            self.all_entries
                .iter()
                .filter(|e| e.is_dir && (force_uncapped || e.dir_size.is_none()))
                .map(|e| e.path.clone())
                .collect()
        };

        DirSizeRequest {
            generation: self.dir_size_generation,
            dirs,
            uncapped: force_uncapped,
        }
    }

    pub fn apply_dir_size_update(&mut self, update: DirSizeUpdate) {
        if update.generation != self.dir_size_generation {
            return;
        }
        let mut updated = false;
        for entry in &mut self.all_entries {
            if entry.path == update.path && entry.is_dir {
                entry.dir_size = Some(update.value);
                entry.size = update.value.bytes;
                self.dir_size_cache
                    .insert(entry.path.clone(), (entry.modified, update.value));
                updated = true;
                break;
            }
        }

        if updated {
            if self.sort_mode == SortMode::Size {
                sort_entries(&mut self.all_entries, self.sort_mode);
            }
            let selected_path = self.selected_entry().map(|e| e.path.clone());
            let fallback_idx = self.list_state.selected().unwrap_or(0);
            self.rebuild_visible_entries(selected_path.as_deref(), fallback_idx);
        }
    }

    pub fn apply_fuzzy_batch(&mut self, batch: FuzzyBatch) {
        if let InputMode::FuzzyFind(ref mut state) = self.mode
            && state.generation == batch.generation
        {
            state.candidates.extend(batch.items);
            if batch.done {
                state.scanning = false;
            }
            state.recompute_matches();
        }
    }

    pub fn close_fuzzy(&mut self) {
        if let InputMode::FuzzyFind(state) = std::mem::replace(&mut self.mode, InputMode::Normal) {
            state.cancel.store(true, Ordering::Relaxed);
        }
    }

    pub fn apply_task_result(&mut self, res: TaskResult) -> bool {
        self.op_in_progress = false;
        match res {
            TaskResult::Ok {
                message,
                select_path,
                clear_clipboard,
            } => {
                if clear_clipboard {
                    self.clipboard = None;
                }
                self.marked.clear();
                self.invalidate_dir_size_cache();
                if let Err(err) = self.reload_dir(select_path.as_deref()) {
                    self.set_error(format!("Reload failed: {err}"));
                } else {
                    self.set_info(message);
                }
                true
            }
            TaskResult::Err(err) => {
                self.set_error(err);
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn navigation_remembers_cursor_and_discards_stale_previews() {
        let root = TempDir::new().unwrap();
        let sub = root.path().join("alpha");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("inside.txt"), "hello").unwrap();
        fs::write(root.path().join("beta.txt"), "world").unwrap();

        let mut app = App::new(root.path().to_path_buf(), Config::default()).unwrap();
        assert_eq!(app.selected_entry().unwrap().name, "alpha");

        app.change_dir(sub.clone(), None).unwrap();
        assert_eq!(app.selected_entry().unwrap().name, "inside.txt");
        assert!(app.go_parent().unwrap());
        assert_eq!(app.selected_entry().unwrap().name, "alpha");

        assert!(app.move_cursor(1));
        assert_eq!(app.selected_entry().unwrap().name, "beta.txt");
        let req = app.make_preview_request().unwrap();
        app.apply_preview_result(PreviewResult {
            generation: req.generation - 1,
            content: PreviewContent::Error("stale".into()),
        });
        assert!(matches!(app.preview, PreviewState::Loading));

        app.apply_preview_result(PreviewResult {
            generation: req.generation,
            content: PreviewContent::Error("fresh".into()),
        });
        assert!(matches!(
            app.preview,
            PreviewState::Ready(ref content) if matches!(content.as_ref(), PreviewContent::Error(_))
        ));
    }

    #[test]
    fn dir_size_updates_cache_and_resorts_without_losing_selection() {
        let root = TempDir::new().unwrap();
        let small = root.path().join("a_small");
        let big = root.path().join("b_big");
        fs::create_dir(&small).unwrap();
        fs::create_dir(&big).unwrap();

        let cfg = Config {
            sort_mode: SortMode::Size,
            ..Default::default()
        };
        let mut app = App::new(root.path().to_path_buf(), cfg).unwrap();
        assert_eq!(app.selected_entry().unwrap().name, "a_small");

        let req = app.make_dir_size_request(false);
        assert_eq!(req.dirs.len(), 2);

        app.apply_dir_size_update(DirSizeUpdate {
            generation: req.generation,
            path: small.clone(),
            value: DirSizeValue {
                bytes: 100,
                partial: false,
            },
        });
        app.apply_dir_size_update(DirSizeUpdate {
            generation: req.generation,
            path: big.clone(),
            value: DirSizeValue {
                bytes: 50_000,
                partial: false,
            },
        });

        assert_eq!(app.entries[0].name, "b_big");
        assert_eq!(app.entries[0].display_size(), "48.8 KiB");
        assert_eq!(app.selected_entry().unwrap().name, "a_small");

        app.reload_dir(None).unwrap();
        let next_req = app.make_dir_size_request(false);
        assert!(next_req.dirs.is_empty());
    }

    #[test]
    fn live_filter_narrows_and_clears_entries() {
        let root = TempDir::new().unwrap();
        fs::write(root.path().join("alpha.rs"), "").unwrap();
        fs::write(root.path().join("beta.md"), "").unwrap();
        fs::write(root.path().join("gamma.rs"), "").unwrap();

        let mut app = App::new(root.path().to_path_buf(), Config::default()).unwrap();
        assert_eq!(app.entries.len(), 3);

        app.set_filter_query(Some(".rs".to_string()));
        assert_eq!(app.entries.len(), 2);
        assert!(app.entries.iter().all(|e| e.name.ends_with(".rs")));

        assert!(app.clear_filter());
        assert_eq!(app.entries.len(), 3);
    }
}
