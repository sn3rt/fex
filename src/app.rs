use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::SystemTime;

use anyhow::{Context, Result};
use ratatui::layout::Rect;
use ratatui::widgets::ListState;

use crate::config::{Config, DirSizeMode, PaneKind};
use crate::dir_size::{DirSizeRequest, DirSizeUpdate, DirSizeValue};
use crate::editor::{EditorMode, EditorState, RemoteBufferTarget};
use crate::fs_entry::{FileEntry, FileKind, SortMode, read_dir_entries, sort_entries};
use crate::lsp::EditorDiagnostic;
use crate::ops::{Clipboard, TransferProgress};
use crate::preview::video_player::{VideoCommand, VideoFrame, VideoFrameContent, pack_size};
use crate::preview::{PreviewContent, PreviewRequest, PreviewResult};
use crate::prompt::PromptState;
use crate::remote::SshSession;
use crate::rsync::RsyncModalState;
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SshPickerEntry {
    Disconnect(String),
    Host(String),
}

#[derive(Debug)]
pub struct SshPickerState {
    pub prompt: PromptState,
    pub all_hosts: Vec<String>,
    pub connected_label: Option<String>,
    pub items: Vec<SshPickerEntry>,
    pub selected: usize,
}

impl SshPickerState {
    pub fn new(hosts: Vec<String>, connected_label: Option<String>) -> Self {
        let mut s = Self {
            prompt: PromptState::empty(),
            all_hosts: hosts,
            connected_label,
            items: Vec::new(),
            selected: 0,
        };
        s.recompute();
        s
    }

    pub fn recompute(&mut self) {
        let q = self.prompt.as_str().trim().to_ascii_lowercase();
        let mut items = Vec::new();
        if let Some(ref label) = self.connected_label
            && (q.is_empty() || "disconnect".contains(&q) || "local".contains(&q))
        {
            items.push(SshPickerEntry::Disconnect(label.clone()));
        }
        for host in &self.all_hosts {
            if q.is_empty() || host.to_ascii_lowercase().contains(&q) {
                items.push(SshPickerEntry::Host(host.clone()));
            }
        }
        self.items = items;
        if self.items.is_empty() {
            self.selected = 0;
        } else {
            self.selected = self.selected.min(self.items.len() - 1);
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

    pub fn selected_item(&self) -> Option<&SshPickerEntry> {
        self.items.get(self.selected)
    }
}

pub struct RemoteDirResult {
    pub generation: u64,
    pub cwd: PathBuf,
    pub select_target: Option<PathBuf>,
    pub entries: std::result::Result<Vec<FileEntry>, String>,
    pub parent_entries: Option<(Vec<FileEntry>, Option<usize>)>,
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
    SshConnect(Box<SshPickerState>),
    Rsync(Box<RsyncModalState>),
    Hover {
        title: String,
        content: String,
    },
    Help,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceMode {
    Explorer,
    Project,
}

impl WorkspaceMode {
    pub fn lua_name(self) -> &'static str {
        match self {
            Self::Explorer => "explorer",
            Self::Project => "project",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectFocus {
    Main,
    Sidebar,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MainPaneKind {
    Editor,
    Preview,
}

#[derive(Debug, Clone)]
pub struct StatusMessage {
    pub text: String,
    pub is_error: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreviewPos {
    pub line: usize,
    /// 0-indexed display cell column within `line`.
    pub col: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreviewSelection {
    pub anchor: PreviewPos,
    pub cursor: PreviewPos,
}

impl PreviewSelection {
    pub fn ordered(self) -> (PreviewPos, PreviewPos) {
        if (self.anchor.line, self.anchor.col) <= (self.cursor.line, self.cursor.col) {
            (self.anchor, self.cursor)
        } else {
            (self.cursor, self.anchor)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseDragOrigin {
    Preview(PreviewPos),
    Editor(crate::editor::motion::Pos),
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
    pub remote: Option<Arc<SshSession>>,
    pub local_return_cwd: Option<PathBuf>,
    pub remote_dir_generation: u64,
    pub remote_loading: bool,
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
    pub rsync_generation: u64,
    pub marked: HashSet<PathBuf>,
    pub clipboard: Option<Clipboard>,
    pub show_hidden: bool,
    pub sort_mode: SortMode,
    pub mode: InputMode,
    pub preview: PreviewState,
    pub preview_scroll: u16,
    pub preview_scroll_x: u16,
    pub preview_selection: Option<PreviewSelection>,
    pub preview_generation: u64,
    pub preview_render_size: Arc<AtomicU32>,
    pub video_frame: Option<VideoFrameContent>,
    pub video_playing: bool,
    pub status: Option<StatusMessage>,
    pub should_quit: bool,
    pub op_in_progress: bool,
    pub remote_fetch_in_progress: bool,
    pub transfer: Option<TransferProgress>,
    /// Dual-mode workspace state (Explorer vs Project / Edit Mode).
    pub workspace: WorkspaceMode,
    pub project_focus: ProjectFocus,
    pub main_pane: MainPaneKind,
    pub project_root: Option<PathBuf>,
    pub sidebar_visible: bool,
    pub editor: EditorState,
    pub syntax_theme: Arc<syntect::highlighting::Theme>,
    pub syntax_theme_rev: u64,
    pub lsp_diagnostics: HashMap<PathBuf, Vec<EditorDiagnostic>>,
    /// Where the file list, preview, and editor were last drawn, so the mouse
    /// can click-to-focus and scroll whichever pane it is over.
    pub list_area: Rect,
    pub list_inner_area: Rect,
    pub parent_inner_area: Rect,
    pub preview_area: Rect,
    pub preview_inner_area: Rect,
    pub editor_area: Rect,
    pub editor_text_area: Rect,
    pub editor_tab_hits: Vec<(Rect, usize)>,
    pub last_list_click: Option<(std::time::Instant, usize)>,
    pub mouse_drag: Option<MouseDragOrigin>,
}

impl App {
    pub fn new(start_dir: PathBuf, config: Config) -> Result<Self> {
        let cwd = fs::canonicalize(&start_dir).unwrap_or(start_dir);
        let show_hidden = config.show_hidden;
        let sort_mode = config.sort_mode;
        let sidebar_visible = config.project.show_sidebar;
        let syntax_theme = Arc::new(crate::preview::text::resolve_syntax_theme(
            &config.preview.syntax_theme,
            &config.theme,
            &config.syntax,
        ));
        let mut app = Self {
            config,
            cwd,
            remote: None,
            local_return_cwd: None,
            remote_dir_generation: 0,
            remote_loading: false,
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
            rsync_generation: 0,
            marked: HashSet::new(),
            clipboard: None,
            show_hidden,
            sort_mode,
            mode: InputMode::Normal,
            preview: PreviewState::Empty,
            preview_scroll: 0,
            preview_scroll_x: 0,
            preview_selection: None,
            preview_generation: 0,
            preview_render_size: Arc::new(AtomicU32::new(pack_size(60, 24))),
            video_frame: None,
            video_playing: false,
            status: None,
            should_quit: false,
            op_in_progress: false,
            remote_fetch_in_progress: false,
            transfer: None,
            workspace: WorkspaceMode::Explorer,
            project_focus: ProjectFocus::Sidebar,
            main_pane: MainPaneKind::Preview,
            project_root: None,
            sidebar_visible,
            editor: EditorState::new(),
            syntax_theme,
            syntax_theme_rev: 1,
            lsp_diagnostics: HashMap::new(),
            list_area: Rect::default(),
            list_inner_area: Rect::default(),
            parent_inner_area: Rect::default(),
            preview_area: Rect::default(),
            preview_inner_area: Rect::default(),
            editor_area: Rect::default(),
            editor_text_area: Rect::default(),
            editor_tab_hits: Vec::new(),
            last_list_click: None,
            mouse_drag: None,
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

    pub fn is_remote(&self) -> bool {
        self.remote.is_some()
    }

    pub fn is_editor_focused(&self) -> bool {
        self.workspace == WorkspaceMode::Project
            && self.project_focus == ProjectFocus::Main
            && self.main_pane == MainPaneKind::Editor
            && matches!(self.mode, InputMode::Normal)
    }

    pub fn is_editor_prompt_active(&self) -> bool {
        self.is_editor_focused()
            && matches!(
                self.editor.mode,
                EditorMode::Command(_) | EditorMode::Search { .. }
            )
    }

    pub fn enter_project_mode(&mut self, root_dir: Option<PathBuf>) {
        let root = root_dir.unwrap_or_else(|| self.cwd.clone());
        self.project_root = Some(root);
        self.workspace = WorkspaceMode::Project;
        self.sidebar_visible = self.config.project.show_sidebar;
        if self.editor.has_buffers() {
            self.main_pane = MainPaneKind::Editor;
            self.project_focus = ProjectFocus::Main;
        } else {
            self.main_pane = MainPaneKind::Preview;
            self.project_focus = ProjectFocus::Sidebar;
        }
    }

    pub fn exit_project_mode(&mut self) {
        self.workspace = WorkspaceMode::Explorer;
        self.project_root = None;
        self.editor.mode = EditorMode::Normal;
        self.editor.pending = None;
        self.editor.count_prefix = None;
    }

    pub fn toggle_project_mode(&mut self) {
        match self.workspace {
            WorkspaceMode::Explorer => self.enter_project_mode(None),
            WorkspaceMode::Project => self.exit_project_mode(),
        }
    }

    pub fn refresh_syntax_theme(&mut self) {
        self.syntax_theme = Arc::new(crate::preview::text::resolve_syntax_theme(
            &self.config.preview.syntax_theme,
            &self.config.theme,
            &self.config.syntax,
        ));
        self.syntax_theme_rev = self.syntax_theme_rev.wrapping_add(1);
        self.editor.invalidate_all_highlights();
    }

    pub fn diagnostics_for_active_buffer(&self) -> &[EditorDiagnostic] {
        let Some(path) = self.editor.active_buffer().and_then(|b| b.path.as_deref()) else {
            return &[];
        };
        let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        self.lsp_diagnostics
            .get(&canon)
            .or_else(|| self.lsp_diagnostics.get(path))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn open_file_in_editor(
        &mut self,
        local_path: PathBuf,
        remote: Option<RemoteBufferTarget>,
    ) -> Result<()> {
        self.editor.open_file(local_path.clone(), remote)?;
        if self.workspace == WorkspaceMode::Explorer {
            let root = local_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(Path::to_path_buf)
                .unwrap_or_else(|| self.cwd.clone());
            // When opening via remote cache path, keep current remote cwd as project root.
            let effective_root = if self.remote.is_some() {
                self.cwd.clone()
            } else {
                root
            };
            self.project_root = Some(effective_root);
            self.workspace = WorkspaceMode::Project;
            self.sidebar_visible = self.config.project.show_sidebar;
        } else if self.project_root.is_none() {
            self.project_root = Some(self.cwd.clone());
        }
        self.main_pane = MainPaneKind::Editor;
        self.project_focus = ProjectFocus::Main;
        Ok(())
    }

    pub fn sidebar_project_title(&self) -> String {
        if let Some(ref root) = self.project_root {
            let root_name = root
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| root.display().to_string());
            if let Ok(rel) = self.cwd.strip_prefix(root)
                && !rel.as_os_str().is_empty()
            {
                return format!(" {root_name}/{}/ ", rel.display());
            }
            return format!(" {root_name}/ ");
        }
        format!(" Files ({}) ", self.entries.len())
    }

    pub fn can_go_parent(&self) -> bool {
        if self.workspace == WorkspaceMode::Project
            && let Some(ref root) = self.project_root
        {
            if &self.cwd == root {
                return false;
            }
            if let Some(parent) = self.cwd.parent()
                && !parent.starts_with(root)
            {
                return false;
            }
        }
        true
    }

    pub fn current_remote_id(&self) -> Option<u64> {
        self.remote.as_ref().map(|s| s.id)
    }

    pub fn display_cwd(&self) -> String {
        match &self.remote {
            Some(sess) => sess.abbreviate_remote_path(&self.cwd),
            None => crate::fs_entry::abbreviate_home(&self.cwd),
        }
    }

    pub fn next_remote_dir_gen(&mut self) -> u64 {
        self.remote_dir_generation = self.remote_dir_generation.wrapping_add(1);
        self.remote_loading = true;
        self.remote_dir_generation
    }

    pub fn apply_remote_dir_result(&mut self, res: RemoteDirResult) -> bool {
        if res.generation != self.remote_dir_generation || self.remote.is_none() {
            return false;
        }
        self.remote_loading = false;
        match res.entries {
            Ok(mut entries) => {
                let prev_selected = res.select_target.or_else(|| {
                    if res.cwd == self.cwd {
                        self.selected_entry().map(|e| e.path.clone())
                    } else {
                        self.dir_history.get(&res.cwd).cloned()
                    }
                });
                let prev_idx = if res.cwd == self.cwd {
                    self.list_state.selected().unwrap_or(0)
                } else {
                    0
                };
                if res.cwd != self.cwd {
                    self.record_history();
                    self.cwd = res.cwd;
                    self.filter = None;
                }
                for entry in &mut entries {
                    if entry.is_dir
                        && let Some((cached_mtime, val)) = self.dir_size_cache.get(&entry.path)
                        && *cached_mtime == entry.modified
                    {
                        entry.dir_size = Some(*val);
                        entry.size = val.bytes;
                    }
                }
                if self.sort_mode == SortMode::Size {
                    sort_entries(&mut entries, self.sort_mode);
                }
                self.all_entries = entries;
                self.rebuild_visible_entries(prev_selected.as_deref(), prev_idx);
                if let Some((p_entries, p_sel)) = res.parent_entries {
                    self.parent_entries = p_entries;
                    self.parent_list_state.select(p_sel);
                } else {
                    self.parent_entries.clear();
                    self.parent_list_state.select(None);
                }
                true
            }
            Err(err) => {
                self.set_error(format!("Remote: {err}"));
                false
            }
        }
    }

    pub fn enter_remote_session(&mut self, session: Arc<SshSession>, initial_dir: PathBuf) {
        if self.remote.is_none() {
            self.local_return_cwd = Some(self.cwd.clone());
        }
        self.record_history();
        self.remote = Some(session);
        self.cwd = initial_dir;
        self.filter = None;
        self.marked.clear();
        self.all_entries.clear();
        self.entries.clear();
        self.parent_entries.clear();
        self.list_state.select(None);
        self.parent_list_state.select(None);
        self.preview = PreviewState::Empty;
        self.video_frame = None;
        self.video_playing = false;
    }

    pub fn disconnect_remote(&mut self) -> Result<bool> {
        let Some(sess) = self.remote.take() else {
            return Ok(false);
        };
        let label = sess.display_label();
        self.remote_dir_generation = self.remote_dir_generation.wrapping_add(1);
        self.remote_loading = false;
        self.filter = None;
        self.marked.clear();
        self.video_frame = None;
        self.video_playing = false;
        let return_dir = self
            .local_return_cwd
            .take()
            .filter(|p| p.is_dir())
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("/"));
        self.cwd = return_dir;
        self.reload_dir(None)?;
        self.set_info(format!("Disconnected from {label}"));
        Ok(true)
    }

    pub fn reload_dir(&mut self, preferred_selection: Option<&Path>) -> Result<()> {
        if self.remote.is_some() {
            return Ok(());
        }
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
        if self.remote.is_some() {
            return;
        }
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

    pub fn select_index(&mut self, idx: usize) -> bool {
        if idx >= self.entries.len() {
            return false;
        }
        if self.list_state.selected() != Some(idx) {
            self.list_state.select(Some(idx));
            self.record_history();
            true
        } else {
            false
        }
    }

    /// Records a click on list row `idx` and returns `true` when it completes a
    /// double-click on the same row within 450 ms.
    pub fn register_list_click(&mut self, idx: usize) -> bool {
        const DOUBLE_CLICK_MS: u128 = 450;
        let now = std::time::Instant::now();
        if let Some((prev_at, prev_idx)) = self.last_list_click
            && prev_idx == idx
            && now.duration_since(prev_at).as_millis() <= DOUBLE_CLICK_MS
        {
            self.last_list_click = None;
            return true;
        }
        self.last_list_click = Some((now, idx));
        false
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
        if !self.can_go_parent() {
            self.set_info("At project root");
            return Ok(false);
        }
        let Some(parent) = self.cwd.parent().map(Path::to_path_buf) else {
            return Ok(false);
        };
        let child = self.cwd.clone();
        self.change_dir(parent, Some(&child))?;
        Ok(true)
    }

    pub fn go_home(&mut self) -> Result<bool> {
        if self.workspace == WorkspaceMode::Project
            && let Some(root) = self.project_root.clone()
        {
            if root == self.cwd {
                return Ok(false);
            }
            self.change_dir(root, None)?;
            return Ok(true);
        }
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
        self.clipboard = Some(match &self.remote {
            Some(sess) => Clipboard::copy_remote(Arc::clone(sess), targets),
            None => Clipboard::copy_local(targets),
        });
        self.marked.clear();
        self.set_info(format!("Yanked {n} item(s) to copy"));
    }

    pub fn yank_cut(&mut self) {
        let targets = self.active_targets();
        if targets.is_empty() {
            return;
        }
        let n = targets.len();
        self.clipboard = Some(match &self.remote {
            Some(sess) => Clipboard::cut_remote(Arc::clone(sess), targets),
            None => Clipboard::cut_local(targets),
        });
        self.marked.clear();
        self.set_info(format!("Marked {n} item(s) to move"));
    }

    pub fn make_preview_request(&mut self) -> Option<PreviewRequest> {
        self.preview_generation = self.preview_generation.wrapping_add(1);
        self.preview_scroll = 0;
        self.preview_scroll_x = 0;
        self.preview_selection = None;
        if matches!(self.mouse_drag, Some(MouseDragOrigin::Preview(_))) {
            self.mouse_drag = None;
        }
        self.video_frame = None;
        self.video_playing = false;

        let Some(entry) = self.selected_entry() else {
            self.preview = PreviewState::Empty;
            return None;
        };

        let path = entry.path.clone();
        let kind = entry.kind;
        let size = entry.size;
        let modified = entry.modified;
        self.preview = PreviewState::Loading;

        Some(PreviewRequest {
            generation: self.preview_generation,
            path,
            kind,
            size,
            modified,
            show_hidden: self.show_hidden,
            sort_mode: self.sort_mode,
            remote: self.remote.clone(),
            remote_max_preview_bytes: self.config.ssh.max_preview_bytes,
        })
    }

    pub fn video_command_for_selection(&mut self) -> VideoCommand {
        let autoplay = if self.remote.is_some() {
            self.config.ssh.video_autoplay
        } else {
            self.config.preview.video_autoplay
        };
        if !autoplay {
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
                remote: self.remote.clone(),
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
                remote: self.remote.clone(),
            })
        }
    }

    pub fn apply_video_frame(&mut self, frame: VideoFrame) {
        if frame.generation != self.preview_generation || !self.video_playing {
            return;
        }
        self.video_frame = Some(frame.content);
    }

    pub fn take_pending_video_transmit(&mut self) -> Option<String> {
        self.video_frame
            .as_mut()
            .and_then(VideoFrameContent::take_transmit_seq)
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

    pub fn scroll_preview_horizontal(&mut self, delta: i32) {
        if delta == 0 {
            return;
        }
        let PreviewState::Ready(content) = &self.preview else {
            return;
        };
        let viewport_w = self.preview_inner_area.width as usize;
        let viewport_h = self.preview_inner_area.height as usize;
        let start = self.preview_scroll as usize;

        let max_line_width = match content.as_ref() {
            PreviewContent::Text(tp) => {
                let lines = &tp.text.lines;
                let slice = if viewport_h > 0 && start < lines.len() {
                    let end = (start + viewport_h).min(lines.len());
                    &lines[start..end]
                } else {
                    lines.as_slice()
                };
                slice.iter().map(|l| l.width()).max().unwrap_or(0)
            }
            PreviewContent::Archive(ar) => {
                let slice = if viewport_h > 0 && start < ar.entries.len() {
                    let end = (start + viewport_h).min(ar.entries.len());
                    &ar.entries[start..end]
                } else {
                    ar.entries.as_slice()
                };
                slice
                    .iter()
                    .map(|item| {
                        let size_w = item
                            .size
                            .map(|s| 4 + crate::fs_entry::format_size(s).len())
                            .unwrap_or(0);
                        1 + unicode_width::UnicodeWidthStr::width(item.name.as_str()) + size_w
                    })
                    .max()
                    .unwrap_or(0)
            }
            _ => return,
        };

        let max_scroll = if viewport_w == 0 {
            max_line_width.saturating_sub(1)
        } else {
            max_line_width.saturating_sub(viewport_w)
        };

        let cur = self.preview_scroll_x as usize;
        let next = if delta > 0 {
            cur.saturating_add(delta as usize)
                .min(max_scroll.max(cur))
        } else {
            cur.saturating_sub(delta.unsigned_abs() as usize)
        };
        self.preview_scroll_x = next.min(u16::MAX as usize) as u16;
    }

    /// Plain text of line `idx` in a selectable preview (Text or Archive).
    fn preview_line_plain(&self, idx: usize) -> Option<String> {
        let PreviewState::Ready(content) = &self.preview else {
            return None;
        };
        match content.as_ref() {
            PreviewContent::Text(tp) => tp.text.lines.get(idx).map(|line| {
                let mut s = String::new();
                for span in &line.spans {
                    s.push_str(&span.content);
                }
                s
            }),
            PreviewContent::Archive(ar) => ar.entries.get(idx).map(|item| {
                let size_part = item
                    .size
                    .map(|s| format!("  ({})", crate::fs_entry::format_size(s)))
                    .unwrap_or_default();
                format!(" {}{}", item.name, size_part)
            }),
            _ => None,
        }
    }

    fn preview_selectable_line_count(&self) -> usize {
        let PreviewState::Ready(content) = &self.preview else {
            return 0;
        };
        match content.as_ref() {
            PreviewContent::Text(tp) => tp.text.lines.len(),
            PreviewContent::Archive(ar) => ar.entries.len(),
            _ => 0,
        }
    }

    /// Converts a viewport-relative cell inside `preview_inner_area` into a clamped
    /// document `PreviewPos` for text/archive previews.
    pub fn preview_pos_from_rel(&self, rel_row: usize, rel_col: usize) -> Option<PreviewPos> {
        let total = self.preview_selectable_line_count();
        if total == 0 {
            return None;
        }
        let line = (self.preview_scroll as usize + rel_row).min(total - 1);
        let plain = self.preview_line_plain(line)?;
        let line_w = unicode_width::UnicodeWidthStr::width(plain.as_str());
        let target_cell = self.preview_scroll_x as usize + rel_col;
        let col = if line_w == 0 {
            0
        } else {
            target_cell.min(line_w.saturating_sub(1))
        };
        Some(PreviewPos { line, col })
    }

    /// Extracts the currently selected text inside the preview pane, if any.
    pub fn preview_selection_text(&self) -> Option<String> {
        let sel = self.preview_selection?;
        let total = self.preview_selectable_line_count();
        if total == 0 {
            return None;
        }
        let (start, end) = sel.ordered();
        let start_line = start.line.min(total - 1);
        let end_line = end.line.min(total - 1);

        let mut parts: Vec<String> = Vec::with_capacity(end_line - start_line + 1);
        for line_idx in start_line..=end_line {
            let plain = self.preview_line_plain(line_idx).unwrap_or_default();
            if start_line == end_line {
                parts.push(slice_str_by_cells(&plain, start.col, Some(end.col)));
            } else if line_idx == start_line {
                parts.push(slice_str_by_cells(&plain, start.col, None));
            } else if line_idx == end_line {
                parts.push(slice_str_by_cells(&plain, 0, Some(end.col)));
            } else {
                parts.push(plain);
            }
        }
        let joined = parts.join("\n");
        if joined.is_empty() {
            None
        } else {
            Some(joined)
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

        let dirs = if self.remote.is_some()
            || (!force_uncapped && self.config.dir_size != DirSizeMode::Auto)
        {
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

    pub fn apply_transfer_progress(&mut self, progress: TransferProgress) {
        if self.op_in_progress || self.remote_fetch_in_progress {
            self.transfer = Some(progress);
        }
    }

    pub fn finish_remote_fetch(&mut self) {
        self.remote_fetch_in_progress = false;
        if !self.op_in_progress {
            self.transfer = None;
        }
    }

    pub fn apply_task_result(&mut self, res: TaskResult) -> bool {
        self.op_in_progress = false;
        if !self.remote_fetch_in_progress {
            self.transfer = None;
        }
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

/// Extracts characters from `s` whose display cells fall within `[start_cell, end_cell_inclusive]`
/// (or to the end of the string when `end_cell_inclusive` is `None`).
fn slice_str_by_cells(s: &str, start_cell: usize, end_cell_inclusive: Option<usize>) -> String {
    let mut out = String::new();
    let mut cell = 0usize;
    let mut prev_included = false;
    for ch in s.chars() {
        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(1);
        if w == 0 {
            if prev_included {
                out.push(ch);
            }
            continue;
        }
        let after_start = cell + w > start_cell;
        let before_end = match end_cell_inclusive {
            Some(end_c) => cell <= end_c,
            None => true,
        };
        if after_start && before_end {
            out.push(ch);
            prev_included = true;
        } else {
            prev_included = false;
        }
        cell += w;
    }
    out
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

    #[test]
    fn project_mode_scopes_navigation_to_project_root() {
        let outer = TempDir::new().unwrap();
        let proj = outer.path().join("myproj");
        let sub = proj.join("src");
        fs::create_dir_all(&sub).unwrap();
        let main_rs = sub.join("main.rs");
        fs::write(&main_rs, "fn main() {}\n").unwrap();
        fs::write(proj.join("Cargo.toml"), "[package]\n").unwrap();

        let mut app = App::new(proj.clone(), Config::default()).unwrap();
        let canon_proj = app.cwd.clone();

        // Ctrl-e inside `myproj` sets `myproj` as project_root.
        app.toggle_project_mode();
        assert_eq!(app.workspace, WorkspaceMode::Project);
        assert_eq!(app.project_root.as_deref(), Some(canon_proj.as_path()));

        // Climbing upward from project_root is blocked.
        assert!(!app.can_go_parent());
        assert!(!app.go_parent().unwrap());
        assert_eq!(app.cwd, canon_proj);

        // Navigating deeper into `src` is allowed, and returning up to `myproj` works.
        app.change_dir(sub.clone(), None).unwrap();
        assert!(app.can_go_parent());
        assert_eq!(app.sidebar_project_title(), " myproj/src/ ");
        assert!(app.go_parent().unwrap());
        assert_eq!(app.cwd, canon_proj);
        assert!(!app.can_go_parent());

        // `~` inside Project Mode jumps to project_root rather than $HOME.
        app.change_dir(sub.clone(), None).unwrap();
        assert!(app.go_home().unwrap());
        assert_eq!(app.cwd, canon_proj);

        // Exiting Project Mode lifts the boundary so Explorer can climb above `myproj`.
        app.toggle_project_mode();
        assert_eq!(app.workspace, WorkspaceMode::Explorer);
        assert!(app.project_root.is_none());
        assert!(app.can_go_parent());

        // Opening a file directly from Explorer Mode sets its parent dir as project_root.
        app.change_dir(sub.clone(), None).unwrap();
        let canon_sub = app.cwd.clone();
        app.open_file_in_editor(canon_sub.join("main.rs"), None)
            .unwrap();
        assert_eq!(app.workspace, WorkspaceMode::Project);
        assert_eq!(app.project_root.as_deref(), Some(canon_sub.as_path()));
        assert_eq!(app.project_focus, ProjectFocus::Main);
        assert_eq!(app.main_pane, MainPaneKind::Editor);
        assert!(!app.can_go_parent());
    }

    #[test]
    fn preview_horizontal_scroll_clamps_to_longest_visible_line_and_resets_on_new_preview() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("wide.txt");
        fs::write(&file, "short\n").unwrap();

        let mut app = App::new(dir.path().to_path_buf(), Config::default()).unwrap();
        app.preview_inner_area = Rect::new(0, 0, 20, 5);
        app.preview = PreviewState::Ready(Box::new(PreviewContent::Text(
            crate::preview::text::TextPreview {
                text: ratatui::text::Text::from(vec![
                    ratatui::text::Line::from("short"),
                    ratatui::text::Line::from("0123456789012345678901234567890123456789"), // 40 cols
                ]),
                syntax_name: "Plain Text".to_string(),
                line_count: 2,
                truncated: false,
            },
        )));

        app.scroll_preview_horizontal(6);
        assert_eq!(app.preview_scroll_x, 6);

        // Clamps at 40 - 20 = 20 so the exact end of the line is reachable.
        app.scroll_preview_horizontal(100);
        assert_eq!(app.preview_scroll_x, 20);

        // Vertical scroll does not reset horizontal offset (important for diagonal trackpad swipes).
        app.scroll_preview(1);
        assert_eq!(app.preview_scroll_x, 20);

        // Swiping left scrolls back down to 0.
        app.scroll_preview_horizontal(-8);
        assert_eq!(app.preview_scroll_x, 12);
        app.scroll_preview_horizontal(-50);
        assert_eq!(app.preview_scroll_x, 0);

        // Selecting a new preview resets horizontal scroll to 0.
        app.scroll_preview_horizontal(10);
        assert_eq!(app.preview_scroll_x, 10);
        let _ = app.make_preview_request();
        assert_eq!(app.preview_scroll_x, 0);
    }

    #[test]
    fn preview_selection_extracts_single_and_multiline_ranges_with_scroll() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("doc.txt"), "hello\n").unwrap();

        let mut app = App::new(dir.path().to_path_buf(), Config::default()).unwrap();
        app.preview_inner_area = Rect::new(0, 0, 20, 5);
        app.preview = PreviewState::Ready(Box::new(PreviewContent::Text(
            crate::preview::text::TextPreview {
                text: ratatui::text::Text::from(vec![
                    ratatui::text::Line::from("alpha beta gamma"),
                    ratatui::text::Line::from(""),
                    ratatui::text::Line::from("delta epsilon zeta"),
                ]),
                syntax_name: "Plain Text".to_string(),
                line_count: 3,
                truncated: false,
            },
        )));

        // Single-line selection (even reversed anchor > cursor).
        app.preview_selection = Some(PreviewSelection {
            anchor: PreviewPos { line: 0, col: 9 },
            cursor: PreviewPos { line: 0, col: 6 },
        });
        assert_eq!(app.preview_selection_text().as_deref(), Some("beta"));

        // Multi-line selection spanning an empty middle line.
        app.preview_selection = Some(PreviewSelection {
            anchor: PreviewPos { line: 0, col: 11 },
            cursor: PreviewPos { line: 2, col: 4 },
        });
        assert_eq!(
            app.preview_selection_text().as_deref(),
            Some("gamma\n\ndelta")
        );

        // Position mapping accounts for horizontal and vertical scroll.
        app.preview_scroll = 2;
        app.preview_scroll_x = 6;
        assert_eq!(
            app.preview_pos_from_rel(0, 3),
            Some(PreviewPos { line: 2, col: 9 })
        );

        // Requesting a new preview clears the selection.
        let _ = app.make_preview_request();
        assert!(app.preview_selection.is_none());
    }
}
