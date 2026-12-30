pub mod edit;
pub mod highlight;
pub mod motion;

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ropey::Rope;

use crate::config::ProjectConfig;
use crate::editor::edit::{EditSnapshot, SearchMatch};
use crate::editor::highlight::BufferHighlighter;
use crate::editor::motion::{
    CharRange, Pos, char_col_from_display_col, char_idx_to_pos, clamp_pos, ensure_cursor_visible,
    line_char_len, line_range, pos_to_char_idx, resolve_text_object,
};
use crate::ops;
use crate::prompt::PromptState;
use crate::remote::SshSession;

const BINARY_SNIFF_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorMode {
    Normal,
    Insert,
    Visual {
        linewise: bool,
        anchor: Pos,
    },
    Command(PromptState),
    Search {
        prompt: PromptState,
        forward: bool,
        origin: Pos,
    },
}

impl EditorMode {
    pub fn keymap_mode_bucket(&self) -> Option<&'static str> {
        match self {
            Self::Normal => Some("normal"),
            Self::Insert => Some("insert"),
            Self::Visual { .. } => Some("visual"),
            Self::Command(_) | Self::Search { .. } => None,
        }
    }

    pub fn lua_name(&self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Insert => "insert",
            Self::Visual { linewise: false, .. } => "visual",
            Self::Visual { linewise: true, .. } => "v-line",
            Self::Command(_) => "command",
            Self::Search { .. } => "search",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operator {
    Delete,
    Change,
    Yank,
    Indent,
    Dedent,
}

impl Operator {
    fn symbol(self) -> &'static str {
        match self {
            Self::Delete => "d",
            Self::Change => "c",
            Self::Yank => "y",
            Self::Indent => ">",
            Self::Dedent => "<",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingState {
    Operator(Operator),
    PrefixG(Option<Operator>),
    PrefixZ,
    Bracket { forward: bool },
    TextObject {
        op: Option<Operator>,
        inner: bool,
    },
    FindChar {
        op: Option<Operator>,
        forward: bool,
        till: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorAction {
    None,
    Status(String),
    Error(String),
    YankOsc52(String),
    SaveCurrent(Option<PathBuf>),
    SaveAndClose(Option<PathBuf>),
    OpenPath(PathBuf),
    OpenExternal(PathBuf),
    CloseBuffer { force: bool },
    ToggleProjectMode,
    ToggleSidebar,
    FocusSidebar,
    GotoDefinition,
    Hover,
    NextDiagnostic,
    PrevDiagnostic,
    QuitApp { force: bool },
}

#[derive(Clone)]
pub struct RemoteBufferTarget {
    pub session: Arc<SshSession>,
    pub remote_path: PathBuf,
}

pub struct Buffer {
    pub path: Option<PathBuf>,
    pub remote: Option<RemoteBufferTarget>,
    pub rope: Rope,
    pub cursor: Pos,
    pub desired_col: usize,
    pub scroll_y: usize,
    pub scroll_x: usize,
    pub manual_scroll_x: bool,
    pub dirty: bool,
    pub undo_stack: Vec<EditSnapshot>,
    pub redo_stack: Vec<EditSnapshot>,
    pub highlighter: BufferHighlighter,
    insert_undo_pushed: bool,
}

impl Buffer {
    pub fn from_file(path: PathBuf, remote: Option<RemoteBufferTarget>) -> Result<Self> {
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound && remote.is_none() => {
                Vec::new()
            }
            Err(err) => {
                return Err(err).with_context(|| format!("failed to read {}", path.display()));
            }
        };
        let sniff_len = bytes.len().min(BINARY_SNIFF_BYTES);
        if bytes[..sniff_len].contains(&0) {
            return Err(anyhow!("cannot open binary file in editor"));
        }

        let content = match String::from_utf8(bytes) {
            Ok(s) => s,
            Err(err) => {
                let raw = err.into_bytes();
                let lossy = String::from_utf8_lossy(&raw);
                let total = lossy.chars().count().max(1);
                let bad = lossy.chars().filter(|&c| c == '\u{FFFD}').count();
                if bad * 10 > total {
                    return Err(anyhow!("cannot open binary/non-UTF-8 file in editor"));
                }
                lossy.into_owned()
            }
        };

        let rope = Rope::from_str(&content);
        let first_line = content.lines().next();
        let syntax_path = remote
            .as_ref()
            .map(|r| r.remote_path.as_path())
            .unwrap_or(path.as_path());
        let highlighter = BufferHighlighter::new(Some(syntax_path), first_line);

        Ok(Self {
            path: Some(path),
            remote,
            rope,
            cursor: Pos::default(),
            desired_col: 0,
            scroll_y: 0,
            scroll_x: 0,
            manual_scroll_x: false,
            dirty: false,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            highlighter,
            insert_undo_pushed: false,
        })
    }

    pub fn display_name(&self) -> String {
        if let Some(ref rem) = self.remote {
            return rem
                .remote_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| rem.remote_path.display().to_string());
        }
        self.path
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "[No Name]".to_string())
    }

    pub fn line_count(&self) -> usize {
        self.rope.len_lines()
    }

    pub fn syntax_name(&self) -> &str {
        self.highlighter.syntax_name()
    }

    pub fn sync_cursor_visible(
        &mut self,
        viewport_rows: usize,
        viewport_cols: usize,
        tab_width: usize,
    ) {
        self.manual_scroll_x = false;
        ensure_cursor_visible(
            &self.rope,
            self.cursor,
            &mut self.scroll_y,
            &mut self.scroll_x,
            viewport_rows,
            viewport_cols,
            tab_width,
        );
    }

    fn begin_insert_undo_if_needed(&mut self) {
        if !self.insert_undo_pushed {
            edit::push_undo(
                &mut self.undo_stack,
                &mut self.redo_stack,
                &self.rope,
                self.cursor,
                self.dirty,
            );
            self.insert_undo_pushed = true;
        }
    }
}

pub struct EditorState {
    pub buffers: Vec<Buffer>,
    pub active: usize,
    pub mode: EditorMode,
    pub pending: Option<PendingState>,
    pub count_prefix: Option<usize>,
    pub last_find_char: Option<(char, bool, bool)>,
    pub register: String,
    pub register_linewise: bool,
    pub os_clipboard_sync: bool,
    pub search_query: String,
    pub search_forward: bool,
    pub search_matches: Vec<SearchMatch>,
    pub viewport_rows: usize,
    pub viewport_cols: usize,
}

impl Default for EditorState {
    fn default() -> Self {
        Self::new()
    }
}

impl EditorState {
    pub fn new() -> Self {
        Self {
            buffers: Vec::new(),
            active: 0,
            mode: EditorMode::Normal,
            pending: None,
            count_prefix: None,
            last_find_char: None,
            register: String::new(),
            register_linewise: false,
            os_clipboard_sync: true,
            search_query: String::new(),
            search_forward: true,
            search_matches: Vec::new(),
            viewport_rows: 24,
            viewport_cols: 80,
        }
    }

    pub fn active_buffer(&self) -> Option<&Buffer> {
        self.buffers.get(self.active)
    }

    pub fn active_buffer_mut(&mut self) -> Option<&mut Buffer> {
        self.buffers.get_mut(self.active)
    }

    pub fn has_buffers(&self) -> bool {
        !self.buffers.is_empty()
    }

    pub fn has_dirty_buffers(&self) -> bool {
        self.buffers.iter().any(|b| b.dirty)
    }

    pub fn pending_display(&self) -> String {
        let mut out = String::new();
        if let Some(c) = self.count_prefix {
            out.push_str(&c.to_string());
        }
        if let Some(p) = self.pending {
            match p {
                PendingState::Operator(op) => out.push_str(op.symbol()),
                PendingState::PrefixG(op) => {
                    if let Some(o) = op {
                        out.push_str(o.symbol());
                    }
                    out.push('g');
                }
                PendingState::PrefixZ => out.push('z'),
                PendingState::Bracket { forward } => {
                    out.push(if forward { ']' } else { '[' });
                }
                PendingState::TextObject { op, inner } => {
                    if let Some(o) = op {
                        out.push_str(o.symbol());
                    }
                    out.push(if inner { 'i' } else { 'a' });
                }
                PendingState::FindChar { op, forward, till } => {
                    if let Some(o) = op {
                        out.push_str(o.symbol());
                    }
                    out.push(match (forward, till) {
                        (true, false) => 'f',
                        (false, false) => 'F',
                        (true, true) => 't',
                        (false, true) => 'T',
                    });
                }
            }
        }
        out
    }

    /// Returns ordered `(start, end, linewise)` for an active Visual selection.
    pub fn visual_selection(&self) -> Option<(Pos, Pos, bool)> {
        let EditorMode::Visual { linewise, anchor } = self.mode else {
            return None;
        };
        let cursor = self.active_buffer()?.cursor;
        let (a, b) = if (anchor.line, anchor.col) <= (cursor.line, cursor.col) {
            (anchor, cursor)
        } else {
            (cursor, anchor)
        };
        Some((a, b, linewise))
    }

    pub fn active_search_match_index(&self) -> Option<usize> {
        if self.search_matches.is_empty() {
            return None;
        }
        let cursor = self.active_buffer()?.cursor;
        self.search_matches
            .iter()
            .position(|m| m.line == cursor.line && cursor.col >= m.start_col && cursor.col < m.end_col)
    }

    pub fn recompute_search_matches(&mut self) {
        if self.search_query.is_empty() {
            self.search_matches.clear();
            return;
        }
        if let Some(buf) = self.active_buffer() {
            self.search_matches = edit::find_matches(&buf.rope, &self.search_query);
        } else {
            self.search_matches.clear();
        }
    }

    pub fn open_file(&mut self, path: PathBuf, remote: Option<RemoteBufferTarget>) -> Result<()> {
        if let Some(existing_idx) = self.buffers.iter().position(|b| match (&b.remote, &remote) {
            (Some(a), Some(c)) => a.session.id == c.session.id && a.remote_path == c.remote_path,
            (None, None) => b.path.as_deref() == Some(path.as_path()),
            _ => false,
        }) {
            self.active = existing_idx;
            self.mode = EditorMode::Normal;
            self.pending = None;
            self.count_prefix = None;
            self.recompute_search_matches();
            return Ok(());
        }

        let buf = Buffer::from_file(path, remote)?;
        self.buffers.push(buf);
        self.active = self.buffers.len() - 1;
        self.mode = EditorMode::Normal;
        self.pending = None;
        self.count_prefix = None;
        self.recompute_search_matches();
        Ok(())
    }

    pub fn next_buffer(&mut self) {
        if self.buffers.len() > 1 {
            self.active = (self.active + 1) % self.buffers.len();
            self.mode = EditorMode::Normal;
            self.pending = None;
            self.count_prefix = None;
            self.recompute_search_matches();
        }
    }

    pub fn prev_buffer(&mut self) {
        if self.buffers.len() > 1 {
            self.active = if self.active == 0 {
                self.buffers.len() - 1
            } else {
                self.active - 1
            };
            self.mode = EditorMode::Normal;
            self.pending = None;
            self.count_prefix = None;
            self.recompute_search_matches();
        }
    }

    pub fn select_buffer(&mut self, idx: usize) -> bool {
        if idx < self.buffers.len() {
            if self.active != idx {
                self.active = idx;
                self.mode = EditorMode::Normal;
                self.pending = None;
                self.count_prefix = None;
                self.recompute_search_matches();
            }
            true
        } else {
            false
        }
    }

    pub fn close_active(&mut self, force: bool) -> std::result::Result<bool, String> {
        let Some(buf) = self.buffers.get(self.active) else {
            return Ok(false);
        };
        if buf.dirty && !force {
            return Err("No write since last change (use :q! or :bd! to override)".to_string());
        }
        self.buffers.remove(self.active);
        if self.active >= self.buffers.len() && !self.buffers.is_empty() {
            self.active = self.buffers.len() - 1;
        }
        self.mode = EditorMode::Normal;
        self.pending = None;
        self.count_prefix = None;
        self.recompute_search_matches();
        Ok(self.buffers.is_empty())
    }

    pub fn invalidate_all_highlights(&mut self) {
        for buf in &mut self.buffers {
            buf.highlighter.invalidate_all();
        }
    }

    pub fn scroll_viewport(&mut self, delta: i32) {
        let insert_mode = matches!(self.mode, EditorMode::Insert);
        let viewport_rows = self.viewport_rows.max(1);
        let Some(buf) = self.active_buffer_mut() else {
            return;
        };
        let last_line = buf.rope.len_lines().saturating_sub(1);
        let max_scroll = last_line.saturating_sub(viewport_rows.saturating_sub(1));
        let next_scroll =
            (buf.scroll_y as i64 + i64::from(delta)).clamp(0, max_scroll as i64) as usize;

        if next_scroll != buf.scroll_y {
            buf.scroll_y = next_scroll;
            let visible_bottom = (buf.scroll_y + viewport_rows.saturating_sub(1)).min(last_line);
            buf.cursor.line = buf.cursor.line.clamp(buf.scroll_y, visible_bottom);
        } else {
            buf.cursor.line =
                (buf.cursor.line as i64 + i64::from(delta)).clamp(0, last_line as i64) as usize;
        }
        let col_limit = motion::max_col(&buf.rope, buf.cursor.line, insert_mode);
        buf.cursor.col = buf.desired_col.min(col_limit);
    }

    pub fn scroll_viewport_x(&mut self, delta: i32, tab_width: usize) {
        if delta == 0 {
            return;
        }
        let viewport_rows = self.viewport_rows.max(1);
        let viewport_cols = self.viewport_cols;
        let Some(buf) = self.active_buffer_mut() else {
            return;
        };

        let start_line = buf.scroll_y;
        let end_line = (start_line + viewport_rows).min(buf.rope.len_lines());
        let mut max_line_cells = 0usize;
        for line_idx in start_line..end_line {
            let len = line_char_len(&buf.rope, line_idx);
            let cells = motion::display_col(&buf.rope, line_idx, len, tab_width);
            if cells > max_line_cells {
                max_line_cells = cells;
            }
        }

        let max_scroll = if viewport_cols == 0 {
            max_line_cells.saturating_sub(1)
        } else {
            max_line_cells.saturating_sub(viewport_cols)
        };

        let next_scroll = if delta > 0 {
            buf.scroll_x
                .saturating_add(delta as usize)
                .min(max_scroll.max(buf.scroll_x))
        } else {
            buf.scroll_x.saturating_sub(delta.unsigned_abs() as usize)
        };

        if next_scroll != buf.scroll_x {
            buf.scroll_x = next_scroll;
            buf.manual_scroll_x = true;
        }
    }

    pub fn click_text_cell(&mut self, rel_row: usize, rel_col: usize, tab_width: usize) {
        let insert_mode = matches!(self.mode, EditorMode::Insert);
        let Some(buf) = self.active_buffer_mut() else {
            return;
        };
        let target_line = (buf.scroll_y + rel_row).min(buf.rope.len_lines().saturating_sub(1));
        let target_col = char_col_from_display_col(
            &buf.rope,
            target_line,
            buf.scroll_x + rel_col,
            tab_width,
            insert_mode,
        );
        buf.cursor = Pos {
            line: target_line,
            col: target_col,
        };
        buf.desired_col = target_col;
        buf.manual_scroll_x = false;
    }

    pub fn drag_select_text_cell(
        &mut self,
        anchor: Pos,
        rel_row: usize,
        rel_col: usize,
        tab_width: usize,
    ) {
        let Some(buf) = self.active_buffer_mut() else {
            return;
        };
        let target_line = (buf.scroll_y + rel_row).min(buf.rope.len_lines().saturating_sub(1));
        let target_col = char_col_from_display_col(
            &buf.rope,
            target_line,
            buf.scroll_x + rel_col,
            tab_width,
            false,
        );
        let clamped_anchor = clamp_pos(&buf.rope, anchor, false);
        let target = Pos {
            line: target_line,
            col: target_col,
        };
        buf.cursor = target;
        buf.desired_col = target_col;
        if target != clamped_anchor || matches!(self.mode, EditorMode::Visual { .. }) {
            self.pending = None;
            self.count_prefix = None;
            self.mode = EditorMode::Visual {
                linewise: false,
                anchor: clamped_anchor,
            };
        }
    }

    pub fn goto_position(&mut self, line: usize, col: usize, tab_width: usize) {
        let rows = self.viewport_rows;
        let cols = self.viewport_cols;
        if let Some(buf) = self.active_buffer_mut() {
            buf.cursor = clamp_pos(&buf.rope, Pos { line, col }, false);
            buf.desired_col = buf.cursor.col;
            buf.sync_cursor_visible(rows, cols, tab_width);
        }
    }

    pub fn handle_paste(&mut self, text: &str, cfg: &ProjectConfig) {
        if text.is_empty() {
            return;
        }
        match self.mode {
            EditorMode::Insert => {
                let rows = self.viewport_rows;
                let cols = self.viewport_cols;
                if let Some(buf) = self.active_buffer_mut() {
                    buf.begin_insert_undo_if_needed();
                    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
                    let start_line = buf.cursor.line;
                    let idx = pos_to_char_idx(&buf.rope, buf.cursor);
                    buf.rope.insert(idx, &normalized);
                    let end_idx = idx + normalized.chars().count();
                    let new_line = buf.rope.char_to_line(end_idx.min(buf.rope.len_chars()));
                    let new_col = end_idx.saturating_sub(buf.rope.line_to_char(new_line));
                    buf.cursor = Pos {
                        line: new_line,
                        col: new_col,
                    };
                    buf.desired_col = new_col;
                    buf.dirty = true;
                    buf.highlighter.invalidate_from(start_line);
                    buf.sync_cursor_visible(rows, cols, cfg.tab_width);
                }
                self.recompute_search_matches();
            }
            EditorMode::Command(ref mut prompt) => {
                let sanitized = text.replace(['\r', '\n'], " ");
                for ch in sanitized.chars() {
                    prompt.insert(ch);
                }
            }
            EditorMode::Search { ref mut prompt, .. } => {
                let sanitized = text.replace(['\r', '\n'], " ");
                for ch in sanitized.chars() {
                    prompt.insert(ch);
                }
                let q = prompt.as_str().to_string();
                self.search_query = q;
                self.recompute_search_matches();
            }
            EditorMode::Normal => {
                let rows = self.viewport_rows;
                let cols = self.viewport_cols;
                if let Some(buf) = self.active_buffer_mut() {
                    edit::push_undo(
                        &mut buf.undo_stack,
                        &mut buf.redo_stack,
                        &buf.rope,
                        buf.cursor,
                        buf.dirty,
                    );
                    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
                    let start_line = buf.cursor.line;
                    let idx = pos_to_char_idx(&buf.rope, buf.cursor);
                    buf.rope.insert(idx, &normalized);
                    let end_idx = idx + normalized.chars().count().saturating_sub(1);
                    buf.cursor = char_idx_to_pos(&buf.rope, end_idx);
                    buf.desired_col = buf.cursor.col;
                    buf.dirty = true;
                    buf.highlighter.invalidate_from(start_line);
                    buf.sync_cursor_visible(rows, cols, cfg.tab_width);
                }
                self.recompute_search_matches();
            }
            EditorMode::Visual { linewise, anchor } => {
                let rows = self.viewport_rows;
                let cols = self.viewport_cols;
                let range = self.active_buffer().map(|buf| {
                    if linewise {
                        line_range(&buf.rope, anchor.line, buf.cursor.line)
                    } else {
                        let a = pos_to_char_idx(&buf.rope, anchor);
                        let b = pos_to_char_idx(&buf.rope, buf.cursor);
                        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                        CharRange {
                            start: lo,
                            end: (hi + 1).min(buf.rope.len_chars()),
                            linewise: false,
                        }
                    }
                });
                self.mode = EditorMode::Normal;
                if let Some(range) = range
                    && let Some(buf) = self.active_buffer_mut()
                {
                    edit::push_undo(
                        &mut buf.undo_stack,
                        &mut buf.redo_stack,
                        &buf.rope,
                        buf.cursor,
                        buf.dirty,
                    );
                    let (_deleted, inv1) =
                        edit::delete_range(&mut buf.rope, &mut buf.cursor, range, true);
                    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
                    let idx = pos_to_char_idx(&buf.rope, buf.cursor);
                    buf.rope.insert(idx, &normalized);
                    let end_idx = idx + normalized.chars().count().saturating_sub(1);
                    buf.cursor = char_idx_to_pos(&buf.rope, end_idx);
                    buf.desired_col = buf.cursor.col;
                    buf.dirty = true;
                    buf.highlighter.invalidate_from(inv1);
                    buf.sync_cursor_visible(rows, cols, cfg.tab_width);
                }
                self.recompute_search_matches();
            }
        }
    }

    pub fn run_command(&mut self, raw: &str) -> EditorAction {
        self.parse_command(raw.trim())
    }

    pub fn run_named_action(&mut self, name: &str, cfg: &ProjectConfig) -> EditorAction {
        match name.trim().to_ascii_lowercase().as_str() {
            "save" | "write" => EditorAction::SaveCurrent(None),
            "close" | "close_buffer" => EditorAction::CloseBuffer { force: false },
            "close_force" | "close_buffer_force" => EditorAction::CloseBuffer { force: true },
            "next_tab" | "next_buffer" => {
                self.next_buffer();
                EditorAction::None
            }
            "prev_tab" | "prev_buffer" => {
                self.prev_buffer();
                EditorAction::None
            }
            "toggle_sidebar" => EditorAction::ToggleSidebar,
            "focus_sidebar" => EditorAction::FocusSidebar,
            "toggle_project_mode" | "project_mode" => EditorAction::ToggleProjectMode,
            "open_external" => match self.active_buffer().and_then(|b| b.path.clone()) {
                Some(p) => EditorAction::OpenExternal(p),
                None => EditorAction::Error("Current buffer has no path on disk".to_string()),
            },
            "clear_search" | "noh" | "nohlsearch" => {
                self.search_matches.clear();
                EditorAction::None
            }
            "undo" => {
                let rows = self.viewport_rows;
                let cols = self.viewport_cols;
                let mut undone = false;
                if let Some(buf) = self.active_buffer_mut()
                    && let Some(inv) = edit::undo(
                        &mut buf.undo_stack,
                        &mut buf.redo_stack,
                        &mut buf.rope,
                        &mut buf.cursor,
                        &mut buf.dirty,
                    )
                {
                    buf.desired_col = buf.cursor.col;
                    buf.highlighter.invalidate_from(inv);
                    buf.sync_cursor_visible(rows, cols, cfg.tab_width);
                    undone = true;
                }
                if undone {
                    self.recompute_search_matches();
                    EditorAction::Status("Undone".to_string())
                } else {
                    EditorAction::Status("Already at oldest change".to_string())
                }
            }
            "redo" => {
                let rows = self.viewport_rows;
                let cols = self.viewport_cols;
                let mut redone = false;
                if let Some(buf) = self.active_buffer_mut()
                    && let Some(inv) = edit::redo(
                        &mut buf.undo_stack,
                        &mut buf.redo_stack,
                        &mut buf.rope,
                        &mut buf.cursor,
                        &mut buf.dirty,
                    )
                {
                    buf.desired_col = buf.cursor.col;
                    buf.highlighter.invalidate_from(inv);
                    buf.sync_cursor_visible(rows, cols, cfg.tab_width);
                    redone = true;
                }
                if redone {
                    self.recompute_search_matches();
                    EditorAction::Status("Redone".to_string())
                } else {
                    EditorAction::Status("Already at newest change".to_string())
                }
            }
            "quit" => EditorAction::QuitApp { force: false },
            "quit_force" => EditorAction::QuitApp { force: true },
            "goto_definition" | "definition" => EditorAction::GotoDefinition,
            "hover" => EditorAction::Hover,
            "next_diagnostic" => EditorAction::NextDiagnostic,
            "prev_diagnostic" => EditorAction::PrevDiagnostic,
            "scroll_left" => {
                self.scroll_viewport_x(-4, cfg.tab_width);
                EditorAction::None
            }
            "scroll_right" => {
                self.scroll_viewport_x(4, cfg.tab_width);
                EditorAction::None
            }
            other => EditorAction::Error(format!("unknown editor action: '{other}'")),
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent, cfg: &ProjectConfig) -> EditorAction {
        if key.kind == KeyEventKind::Release {
            return EditorAction::None;
        }

        // Ctrl+Shift+C copies current Visual selection (or current line) to OS clipboard.
        if crate::input::is_ctrl_shift_char(key, 'c')
            && !matches!(self.mode, EditorMode::Command(_) | EditorMode::Search { .. })
        {
            self.pending = None;
            self.count_prefix = None;
            return self.copy_selection_or_line();
        }

        // Ctrl+Shift+V pastes from OS clipboard (works in Insert, Normal, Visual, Command, Search).
        if crate::input::is_ctrl_shift_char(key, 'v') {
            self.pending = None;
            self.count_prefix = None;
            let pasted = if self.os_clipboard_sync {
                ops::paste_from_system_clipboard().unwrap_or_else(|| self.register.clone())
            } else {
                self.register.clone()
            };
            if pasted.is_empty() {
                return EditorAction::Status("Clipboard is empty".to_string());
            }
            self.handle_paste(&pasted, cfg);
            return EditorAction::None;
        }

        // Ctrl-s quick save works in Normal, Insert, and Visual modes.
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('s') {
            self.pending = None;
            self.count_prefix = None;
            return EditorAction::SaveCurrent(None);
        }

        // Global tab switching shortcuts (not while typing in Command/Search prompt).
        if !matches!(self.mode, EditorMode::Command(_) | EditorMode::Search { .. }) {
            if key.modifiers.contains(KeyModifiers::ALT) {
                match key.code {
                    KeyCode::Char(d @ '1'..='9') => {
                        let idx = (d as u8 - b'1') as usize;
                        self.select_buffer(idx);
                        return EditorAction::None;
                    }
                    KeyCode::Right => {
                        self.next_buffer();
                        return EditorAction::None;
                    }
                    KeyCode::Left => {
                        self.prev_buffer();
                        return EditorAction::None;
                    }
                    _ => {}
                }
            }
            if key.modifiers.contains(KeyModifiers::CONTROL) {
                match key.code {
                    KeyCode::PageDown => {
                        self.next_buffer();
                        return EditorAction::None;
                    }
                    KeyCode::PageUp => {
                        self.prev_buffer();
                        return EditorAction::None;
                    }
                    _ => {}
                }
            }
        }

        match self.mode {
            EditorMode::Normal => self.handle_normal_key(key, cfg),
            EditorMode::Insert => self.handle_insert_key(key, cfg),
            EditorMode::Visual { .. } => self.handle_visual_key(key, cfg),
            EditorMode::Command(_) => self.handle_command_key(key),
            EditorMode::Search { .. } => self.handle_search_key(key, cfg),
        }
    }

    fn copy_selection_or_line(&mut self) -> EditorAction {
        let Some(buf) = self.active_buffer() else {
            return EditorAction::None;
        };
        let (range, label) = match self.mode {
            EditorMode::Visual { linewise, anchor } => {
                let r = if linewise {
                    line_range(&buf.rope, anchor.line, buf.cursor.line)
                } else {
                    let a = pos_to_char_idx(&buf.rope, anchor);
                    let b = pos_to_char_idx(&buf.rope, buf.cursor);
                    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                    CharRange {
                        start: lo,
                        end: (hi + 1).min(buf.rope.len_chars()),
                        linewise: false,
                    }
                };
                (r, "selection")
            }
            _ => (line_range(&buf.rope, buf.cursor.line, buf.cursor.line), "line"),
        };
        let text = edit::extract_range(&buf.rope, range);
        if text.is_empty() {
            return EditorAction::Status("Nothing to copy".to_string());
        }
        let char_count = text.chars().count();
        let osc = self.sync_yank(text, range.linewise);
        if !matches!(osc, EditorAction::None) {
            return osc;
        }
        EditorAction::Status(format!("Copied {label} ({char_count} chars)"))
    }

    fn sync_yank(&mut self, text: String, linewise: bool) -> EditorAction {
        self.register = text.clone();
        self.register_linewise = linewise;
        if !self.os_clipboard_sync || text.is_empty() {
            return EditorAction::None;
        }
        if ops::copy_to_system_clipboard(&text).is_some() {
            EditorAction::None
        } else {
            EditorAction::YankOsc52(text)
        }
    }

    fn resolve_paste_text(&mut self) -> (String, bool) {
        if self.os_clipboard_sync
            && let Some(raw) = ops::paste_from_system_clipboard()
            && !raw.is_empty()
        {
            let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
            let matches_internal = normalized == self.register
                || (self.register_linewise
                    && self.register.strip_suffix('\n') == Some(normalized.as_str()));
            if matches_internal {
                return (self.register.clone(), self.register_linewise);
            }
            self.register = normalized.clone();
            self.register_linewise = false;
            return (normalized, false);
        }
        (self.register.clone(), self.register_linewise)
    }

    fn apply_operator_range(
        &mut self,
        op: Operator,
        range: CharRange,
        cfg: &ProjectConfig,
    ) -> EditorAction {
        let rows = self.viewport_rows;
        let cols = self.viewport_cols;

        match op {
            Operator::Yank => {
                let yanked = self.active_buffer_mut().map(|buf| {
                    let text = edit::extract_range(&buf.rope, range);
                    buf.cursor = char_idx_to_pos(&buf.rope, range.start);
                    buf.desired_col = buf.cursor.col;
                    buf.sync_cursor_visible(rows, cols, cfg.tab_width);
                    text
                });
                if let Some(text) = yanked {
                    let osc = self.sync_yank(text, range.linewise);
                    if !matches!(osc, EditorAction::None) {
                        return osc;
                    }
                    return EditorAction::Status("Yanked".to_string());
                }
                EditorAction::None
            }
            Operator::Delete => {
                let deleted = self.active_buffer_mut().map(|buf| {
                    edit::push_undo(
                        &mut buf.undo_stack,
                        &mut buf.redo_stack,
                        &buf.rope,
                        buf.cursor,
                        buf.dirty,
                    );
                    let (text, inv) = edit::delete_range(&mut buf.rope, &mut buf.cursor, range, false);
                    buf.desired_col = buf.cursor.col;
                    buf.dirty = true;
                    buf.highlighter.invalidate_from(inv);
                    buf.sync_cursor_visible(rows, cols, cfg.tab_width);
                    text
                });
                self.recompute_search_matches();
                if let Some(text) = deleted {
                    return self.sync_yank(text, range.linewise);
                }
                EditorAction::None
            }
            Operator::Change => {
                let deleted = self.active_buffer_mut().map(|buf| {
                    edit::push_undo(
                        &mut buf.undo_stack,
                        &mut buf.redo_stack,
                        &buf.rope,
                        buf.cursor,
                        buf.dirty,
                    );
                    buf.insert_undo_pushed = true;
                    let (text, inv) = edit::delete_range(&mut buf.rope, &mut buf.cursor, range, true);
                    buf.desired_col = buf.cursor.col;
                    buf.dirty = true;
                    buf.highlighter.invalidate_from(inv);
                    buf.sync_cursor_visible(rows, cols, cfg.tab_width);
                    text
                });
                self.mode = EditorMode::Insert;
                self.recompute_search_matches();
                if let Some(text) = deleted {
                    return self.sync_yank(text, range.linewise);
                }
                EditorAction::None
            }
            Operator::Indent | Operator::Dedent => {
                if let Some(buf) = self.active_buffer_mut() {
                    let start_line = buf.rope.char_to_line(range.start.min(buf.rope.len_chars()));
                    let end_idx = range.end.saturating_sub(1).min(buf.rope.len_chars());
                    let end_line = buf.rope.char_to_line(end_idx);
                    edit::push_undo(
                        &mut buf.undo_stack,
                        &mut buf.redo_stack,
                        &buf.rope,
                        buf.cursor,
                        buf.dirty,
                    );
                    let inv = if matches!(op, Operator::Indent) {
                        edit::indent_lines(
                            &mut buf.rope,
                            start_line,
                            end_line,
                            cfg.tab_width,
                            cfg.expand_tabs,
                        )
                    } else {
                        edit::dedent_lines(&mut buf.rope, start_line, end_line, cfg.tab_width)
                    };
                    buf.cursor = Pos {
                        line: start_line,
                        col: 0,
                    };
                    motion::move_first_non_blank(&buf.rope, &mut buf.cursor, &mut buf.desired_col);
                    buf.dirty = true;
                    buf.highlighter.invalidate_from(inv);
                    buf.sync_cursor_visible(rows, cols, cfg.tab_width);
                }
                self.recompute_search_matches();
                EditorAction::None
            }
        }
    }

    fn compute_motion_range(
        &self,
        op: Operator,
        key: KeyCode,
        count: usize,
        find_char: Option<(char, bool, bool)>,
    ) -> Option<CharRange> {
        let buf = self.active_buffer()?;
        let start_pos = buf.cursor;
        let start_idx = pos_to_char_idx(&buf.rope, start_pos);

        if let Some((ch, forward, till)) = find_char {
            let mut end_pos = start_pos;
            let mut desired = buf.desired_col;
            if !motion::find_char_on_line(&buf.rope, &mut end_pos, &mut desired, ch, forward, till, count) {
                return None;
            }
            let end_idx = pos_to_char_idx(&buf.rope, end_pos);
            let (lo, hi) = if start_idx <= end_idx {
                (start_idx, (end_idx + 1).min(buf.rope.len_chars()))
            } else {
                (end_idx, start_idx)
            };
            return Some(CharRange {
                start: lo,
                end: hi,
                linewise: false,
            });
        }

        let mut end_pos = start_pos;
        let mut desired = buf.desired_col;
        let mut inclusive = false;
        let mut linewise = false;

        match key {
            KeyCode::Char('h') | KeyCode::Left => {
                motion::move_left(&buf.rope, &mut end_pos, &mut desired, count);
            }
            KeyCode::Char('l') | KeyCode::Right => {
                let len = line_char_len(&buf.rope, start_pos.line);
                let end_col = (start_pos.col + count).min(len);
                let end_idx = buf.rope.line_to_char(start_pos.line) + end_col;
                return Some(CharRange {
                    start: start_idx,
                    end: end_idx,
                    linewise: false,
                });
            }
            KeyCode::Char('j') | KeyCode::Down => {
                motion::move_down(&buf.rope, &mut end_pos, &mut desired, count, false);
                linewise = true;
            }
            KeyCode::Char('k') | KeyCode::Up => {
                motion::move_up(&buf.rope, &mut end_pos, &mut desired, count, false);
                linewise = true;
            }
            KeyCode::Char('0') | KeyCode::Home => {
                motion::move_line_start(&mut end_pos, &mut desired);
            }
            KeyCode::Char('^') => {
                motion::move_first_non_blank(&buf.rope, &mut end_pos, &mut desired);
            }
            KeyCode::Char('$') | KeyCode::End => {
                let len = line_char_len(&buf.rope, start_pos.line);
                let end_idx = buf.rope.line_to_char(start_pos.line) + len;
                return Some(CharRange {
                    start: start_idx,
                    end: end_idx,
                    linewise: false,
                });
            }
            KeyCode::Char('w') => {
                // Vim convention: `cw` acts like `ce` (doesn't delete trailing space).
                if matches!(op, Operator::Change) {
                    motion::move_word_end(&buf.rope, &mut end_pos, &mut desired, count);
                    inclusive = true;
                } else {
                    let prev = end_pos;
                    motion::move_word_forward(&buf.rope, &mut end_pos, &mut desired, count);
                    if end_pos == prev {
                        let len = line_char_len(&buf.rope, start_pos.line);
                        return Some(CharRange {
                            start: start_idx,
                            end: buf.rope.line_to_char(start_pos.line) + len,
                            linewise: false,
                        });
                    }
                }
            }
            KeyCode::Char('b') => {
                motion::move_word_backward(&buf.rope, &mut end_pos, &mut desired, count);
            }
            KeyCode::Char('e') => {
                motion::move_word_end(&buf.rope, &mut end_pos, &mut desired, count);
                inclusive = true;
            }
            KeyCode::Char('G') => {
                motion::move_doc_end(&buf.rope, &mut end_pos, &mut desired);
                linewise = true;
            }
            KeyCode::Char('%') => {
                if !motion::move_matching_bracket(&buf.rope, &mut end_pos, &mut desired) {
                    return None;
                }
                inclusive = true;
            }
            _ => return None,
        }

        if linewise {
            return Some(line_range(&buf.rope, start_pos.line, end_pos.line));
        }

        let end_idx = pos_to_char_idx(&buf.rope, end_pos);
        let (lo, hi) = if start_idx <= end_idx {
            let hi = if inclusive {
                (end_idx + 1).min(buf.rope.len_chars())
            } else {
                end_idx
            };
            (start_idx, hi)
        } else {
            let hi = if inclusive {
                (start_idx + 1).min(buf.rope.len_chars())
            } else {
                start_idx
            };
            (end_idx, hi)
        };

        Some(CharRange {
            start: lo,
            end: hi,
            linewise: false,
        })
    }

    fn jump_search_match(&mut self, forward: bool, tab_width: usize) -> EditorAction {
        if self.search_query.is_empty() {
            return EditorAction::Status("No previous search pattern".to_string());
        }
        if self.search_matches.is_empty() {
            self.recompute_search_matches();
        }
        if self.search_matches.is_empty() {
            return EditorAction::Error(format!("Pattern not found: {}", self.search_query));
        }

        let rows = self.viewport_rows;
        let cols = self.viewport_cols;
        let matches = &self.search_matches;
        let Some(buf) = self.buffers.get_mut(self.active) else {
            return EditorAction::None;
        };
        let cur_char = pos_to_char_idx(&buf.rope, buf.cursor);

        let (chosen_idx, wrapped) = if forward {
            if let Some(i) = matches.iter().position(|m| m.start_char > cur_char) {
                (i, false)
            } else {
                (0, true)
            }
        } else if let Some(i) = matches.iter().rposition(|m| m.start_char < cur_char) {
            (i, false)
        } else {
            (matches.len() - 1, true)
        };

        let m = matches[chosen_idx];
        buf.cursor = Pos {
            line: m.line,
            col: m.start_col,
        };
        buf.desired_col = m.start_col;
        buf.sync_cursor_visible(rows, cols, tab_width);
        let wrap_note = if wrapped { " (wrapped)" } else { "" };
        EditorAction::Status(format!(
            "/{} [{}/{}]{wrap_note}",
            self.search_query,
            chosen_idx + 1,
            matches.len()
        ))
    }

    fn handle_normal_key(&mut self, key: KeyEvent, cfg: &ProjectConfig) -> EditorAction {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            self.pending = None;
            let count = self.count_prefix.take().unwrap_or(1);
            return match key.code {
                KeyCode::Char('e') => EditorAction::ToggleProjectMode,
                KeyCode::Char('b') => EditorAction::ToggleSidebar,
                KeyCode::Char('w') => EditorAction::FocusSidebar,
                KeyCode::Char('c') => EditorAction::QuitApp { force: false },
                KeyCode::Char('d') => {
                    let half = (self.viewport_rows / 2).max(1) * count;
                    self.move_active(
                        |buf| {
                            motion::move_down(
                                &buf.rope,
                                &mut buf.cursor,
                                &mut buf.desired_col,
                                half,
                                false,
                            );
                        },
                        cfg.tab_width,
                    );
                    EditorAction::None
                }
                KeyCode::Char('u') => {
                    let half = (self.viewport_rows / 2).max(1) * count;
                    self.move_active(
                        |buf| {
                            motion::move_up(
                                &buf.rope,
                                &mut buf.cursor,
                                &mut buf.desired_col,
                                half,
                                false,
                            );
                        },
                        cfg.tab_width,
                    );
                    EditorAction::None
                }
                KeyCode::Char('r') => {
                    let rows = self.viewport_rows;
                    let cols = self.viewport_cols;
                    let mut redone = false;
                    if let Some(buf) = self.active_buffer_mut()
                        && let Some(inv) = edit::redo(
                            &mut buf.undo_stack,
                            &mut buf.redo_stack,
                            &mut buf.rope,
                            &mut buf.cursor,
                            &mut buf.dirty,
                        )
                    {
                        buf.desired_col = buf.cursor.col;
                        buf.highlighter.invalidate_from(inv);
                        buf.sync_cursor_visible(rows, cols, cfg.tab_width);
                        redone = true;
                    }
                    if redone {
                        self.recompute_search_matches();
                        EditorAction::Status("Redone".to_string())
                    } else {
                        EditorAction::Status("Already at newest change".to_string())
                    }
                }
                _ => EditorAction::None,
            };
        }

        if key.code == KeyCode::Esc {
            if self.pending.is_some() || self.count_prefix.is_some() {
                self.pending = None;
                self.count_prefix = None;
            } else if !self.search_matches.is_empty() {
                self.search_matches.clear();
            }
            return EditorAction::None;
        }

        // Handle pending multi-key states first.
        if let Some(pending) = self.pending.take() {
            return self.handle_pending_normal(pending, key, cfg);
        }

        // Numeric count prefix (1-9, or 0 once count started).
        if let KeyCode::Char(d @ '0'..='9') = key.code
            && (d != '0' || self.count_prefix.is_some())
        {
            let digit = (d as u8 - b'0') as usize;
            let next = self
                .count_prefix
                .unwrap_or(0)
                .saturating_mul(10)
                .saturating_add(digit)
                .min(99_999);
            self.count_prefix = Some(next);
            return EditorAction::None;
        }

        match key.code {
            KeyCode::Tab => {
                self.count_prefix = None;
                EditorAction::FocusSidebar
            }
            KeyCode::Char(':') => {
                self.count_prefix = None;
                self.mode = EditorMode::Command(PromptState::empty());
                EditorAction::None
            }
            KeyCode::Char('/') => {
                self.count_prefix = None;
                let origin = self.active_buffer().map(|b| b.cursor).unwrap_or_default();
                self.mode = EditorMode::Search {
                    prompt: PromptState::empty(),
                    forward: true,
                    origin,
                };
                EditorAction::None
            }
            KeyCode::Char('?') => {
                self.count_prefix = None;
                let origin = self.active_buffer().map(|b| b.cursor).unwrap_or_default();
                self.mode = EditorMode::Search {
                    prompt: PromptState::empty(),
                    forward: false,
                    origin,
                };
                EditorAction::None
            }
            KeyCode::Char('n') => {
                self.count_prefix = None;
                self.jump_search_match(self.search_forward, cfg.tab_width)
            }
            KeyCode::Char('N') => {
                self.count_prefix = None;
                self.jump_search_match(!self.search_forward, cfg.tab_width)
            }
            KeyCode::Char('*') => {
                self.count_prefix = None;
                if let Some(buf) = self.active_buffer()
                    && let Some(word) = motion::word_under_cursor(&buf.rope, buf.cursor)
                {
                    self.search_query = word;
                    self.search_forward = true;
                    self.recompute_search_matches();
                    return self.jump_search_match(true, cfg.tab_width);
                }
                EditorAction::Status("No word under cursor".to_string())
            }
            KeyCode::Char('v') => {
                self.count_prefix = None;
                if let Some(buf) = self.active_buffer() {
                    self.mode = EditorMode::Visual {
                        linewise: false,
                        anchor: buf.cursor,
                    };
                }
                EditorAction::None
            }
            KeyCode::Char('V') => {
                self.count_prefix = None;
                if let Some(buf) = self.active_buffer() {
                    self.mode = EditorMode::Visual {
                        linewise: true,
                        anchor: buf.cursor,
                    };
                }
                EditorAction::None
            }
            // Operators waiting for a motion / text object.
            KeyCode::Char('d') => {
                self.pending = Some(PendingState::Operator(Operator::Delete));
                EditorAction::None
            }
            KeyCode::Char('c') => {
                self.pending = Some(PendingState::Operator(Operator::Change));
                EditorAction::None
            }
            KeyCode::Char('y') => {
                self.pending = Some(PendingState::Operator(Operator::Yank));
                EditorAction::None
            }
            KeyCode::Char('>') => {
                self.pending = Some(PendingState::Operator(Operator::Indent));
                EditorAction::None
            }
            KeyCode::Char('<') => {
                self.pending = Some(PendingState::Operator(Operator::Dedent));
                EditorAction::None
            }
            // Shorthand operators: D (d$), C (c$), Y (yy), s (cl), S (cc).
            KeyCode::Char('D') => {
                self.count_prefix = None;
                if let Some(range) =
                    self.compute_motion_range(Operator::Delete, KeyCode::Char('$'), 1, None)
                {
                    return self.apply_operator_range(Operator::Delete, range, cfg);
                }
                EditorAction::None
            }
            KeyCode::Char('C') => {
                self.count_prefix = None;
                if let Some(range) =
                    self.compute_motion_range(Operator::Change, KeyCode::Char('$'), 1, None)
                {
                    return self.apply_operator_range(Operator::Change, range, cfg);
                }
                EditorAction::None
            }
            KeyCode::Char('Y') => {
                let count = self.count_prefix.take().unwrap_or(1);
                if let Some(buf) = self.active_buffer() {
                    let end_line = buf.cursor.line + count.saturating_sub(1);
                    let range = line_range(&buf.rope, buf.cursor.line, end_line);
                    return self.apply_operator_range(Operator::Yank, range, cfg);
                }
                EditorAction::None
            }
            KeyCode::Char('s') => {
                let count = self.count_prefix.take().unwrap_or(1);
                if let Some(range) =
                    self.compute_motion_range(Operator::Change, KeyCode::Char('l'), count, None)
                {
                    return self.apply_operator_range(Operator::Change, range, cfg);
                }
                EditorAction::None
            }
            KeyCode::Char('S') => {
                let count = self.count_prefix.take().unwrap_or(1);
                if let Some(buf) = self.active_buffer() {
                    let end_line = buf.cursor.line + count.saturating_sub(1);
                    let range = line_range(&buf.rope, buf.cursor.line, end_line);
                    return self.apply_operator_range(Operator::Change, range, cfg);
                }
                EditorAction::None
            }
            KeyCode::Char('J') => {
                let count = self.count_prefix.take().unwrap_or(1);
                let rows = self.viewport_rows;
                let cols = self.viewport_cols;
                let mut changed = false;
                if let Some(buf) = self.active_buffer_mut() {
                    edit::push_undo(
                        &mut buf.undo_stack,
                        &mut buf.redo_stack,
                        &buf.rope,
                        buf.cursor,
                        buf.dirty,
                    );
                    if let Some(inv) = edit::join_lines(&mut buf.rope, &mut buf.cursor, count) {
                        buf.desired_col = buf.cursor.col;
                        buf.dirty = true;
                        buf.highlighter.invalidate_from(inv);
                        buf.sync_cursor_visible(rows, cols, cfg.tab_width);
                        changed = true;
                    } else {
                        buf.undo_stack.pop();
                    }
                }
                if changed {
                    self.recompute_search_matches();
                }
                EditorAction::None
            }
            // Prefixes (`g`, `z`, `f`/`F`/`t`/`T`).
            KeyCode::Char('g') => {
                self.pending = Some(PendingState::PrefixG(None));
                EditorAction::None
            }
            KeyCode::Char('z') => {
                self.pending = Some(PendingState::PrefixZ);
                EditorAction::None
            }
            KeyCode::Char('K') => {
                self.count_prefix = None;
                EditorAction::Hover
            }
            KeyCode::Char('[') => {
                self.pending = Some(PendingState::Bracket { forward: false });
                EditorAction::None
            }
            KeyCode::Char(']') => {
                self.pending = Some(PendingState::Bracket { forward: true });
                EditorAction::None
            }
            KeyCode::Char('f') => {
                self.pending = Some(PendingState::FindChar {
                    op: None,
                    forward: true,
                    till: false,
                });
                EditorAction::None
            }
            KeyCode::Char('F') => {
                self.pending = Some(PendingState::FindChar {
                    op: None,
                    forward: false,
                    till: false,
                });
                EditorAction::None
            }
            KeyCode::Char('t') => {
                self.pending = Some(PendingState::FindChar {
                    op: None,
                    forward: true,
                    till: true,
                });
                EditorAction::None
            }
            KeyCode::Char('T') => {
                self.pending = Some(PendingState::FindChar {
                    op: None,
                    forward: false,
                    till: true,
                });
                EditorAction::None
            }
            KeyCode::Char(';') => {
                let count = self.count_prefix.take().unwrap_or(1);
                if let Some((ch, fwd, till)) = self.last_find_char {
                    self.move_active(
                        |buf| {
                            motion::find_char_on_line(
                                &buf.rope,
                                &mut buf.cursor,
                                &mut buf.desired_col,
                                ch,
                                fwd,
                                till,
                                count,
                            );
                        },
                        cfg.tab_width,
                    );
                }
                EditorAction::None
            }
            KeyCode::Char(',') => {
                let count = self.count_prefix.take().unwrap_or(1);
                if let Some((ch, fwd, till)) = self.last_find_char {
                    self.move_active(
                        |buf| {
                            motion::find_char_on_line(
                                &buf.rope,
                                &mut buf.cursor,
                                &mut buf.desired_col,
                                ch,
                                !fwd,
                                till,
                                count,
                            );
                        },
                        cfg.tab_width,
                    );
                }
                EditorAction::None
            }
            KeyCode::Char('%') => {
                self.count_prefix = None;
                self.move_active(
                    |buf| {
                        motion::move_matching_bracket(
                            &buf.rope,
                            &mut buf.cursor,
                            &mut buf.desired_col,
                        );
                    },
                    cfg.tab_width,
                );
                EditorAction::None
            }
            // Horizontal viewport scrolling with Shift+Left / Shift+Right.
            KeyCode::Left if key.modifiers.contains(KeyModifiers::SHIFT) => {
                let count = self.count_prefix.take().unwrap_or(1);
                let step = 4usize.saturating_mul(count).min(i32::MAX as usize) as i32;
                self.scroll_viewport_x(-step, cfg.tab_width);
                EditorAction::None
            }
            KeyCode::Right if key.modifiers.contains(KeyModifiers::SHIFT) => {
                let count = self.count_prefix.take().unwrap_or(1);
                let step = 4usize.saturating_mul(count).min(i32::MAX as usize) as i32;
                self.scroll_viewport_x(step, cfg.tab_width);
                EditorAction::None
            }
            // Basic motions.
            KeyCode::Char('h') | KeyCode::Left => {
                let count = self.count_prefix.take().unwrap_or(1);
                self.move_active(
                    |buf| {
                        motion::move_left(&buf.rope, &mut buf.cursor, &mut buf.desired_col, count);
                    },
                    cfg.tab_width,
                );
                EditorAction::None
            }
            KeyCode::Char('l') | KeyCode::Right => {
                let count = self.count_prefix.take().unwrap_or(1);
                self.move_active(
                    |buf| {
                        motion::move_right(
                            &buf.rope,
                            &mut buf.cursor,
                            &mut buf.desired_col,
                            count,
                            false,
                        );
                    },
                    cfg.tab_width,
                );
                EditorAction::None
            }
            KeyCode::Char('j') | KeyCode::Down => {
                let count = self.count_prefix.take().unwrap_or(1);
                self.move_active(
                    |buf| {
                        motion::move_down(
                            &buf.rope,
                            &mut buf.cursor,
                            &mut buf.desired_col,
                            count,
                            false,
                        );
                    },
                    cfg.tab_width,
                );
                EditorAction::None
            }
            KeyCode::Char('k') | KeyCode::Up => {
                let count = self.count_prefix.take().unwrap_or(1);
                self.move_active(
                    |buf| {
                        motion::move_up(
                            &buf.rope,
                            &mut buf.cursor,
                            &mut buf.desired_col,
                            count,
                            false,
                        );
                    },
                    cfg.tab_width,
                );
                EditorAction::None
            }
            KeyCode::Char('0') | KeyCode::Home => {
                self.count_prefix = None;
                self.move_active(
                    |buf| {
                        motion::move_line_start(&mut buf.cursor, &mut buf.desired_col);
                    },
                    cfg.tab_width,
                );
                EditorAction::None
            }
            KeyCode::Char('^') => {
                self.count_prefix = None;
                self.move_active(
                    |buf| {
                        motion::move_first_non_blank(
                            &buf.rope,
                            &mut buf.cursor,
                            &mut buf.desired_col,
                        );
                    },
                    cfg.tab_width,
                );
                EditorAction::None
            }
            KeyCode::Char('$') | KeyCode::End => {
                self.count_prefix = None;
                self.move_active(
                    |buf| {
                        motion::move_line_end(
                            &buf.rope,
                            &mut buf.cursor,
                            &mut buf.desired_col,
                            false,
                        );
                    },
                    cfg.tab_width,
                );
                EditorAction::None
            }
            KeyCode::Char('G') => {
                let explicit = self.count_prefix.take();
                self.move_active(
                    |buf| match explicit {
                        Some(n) => {
                            motion::goto_line(&buf.rope, &mut buf.cursor, &mut buf.desired_col, n)
                        }
                        None => {
                            motion::move_doc_end(&buf.rope, &mut buf.cursor, &mut buf.desired_col)
                        }
                    },
                    cfg.tab_width,
                );
                EditorAction::None
            }
            KeyCode::Char('w') => {
                let count = self.count_prefix.take().unwrap_or(1);
                self.move_active(
                    |buf| {
                        motion::move_word_forward(
                            &buf.rope,
                            &mut buf.cursor,
                            &mut buf.desired_col,
                            count,
                        );
                    },
                    cfg.tab_width,
                );
                EditorAction::None
            }
            KeyCode::Char('b') => {
                let count = self.count_prefix.take().unwrap_or(1);
                self.move_active(
                    |buf| {
                        motion::move_word_backward(
                            &buf.rope,
                            &mut buf.cursor,
                            &mut buf.desired_col,
                            count,
                        );
                    },
                    cfg.tab_width,
                );
                EditorAction::None
            }
            KeyCode::Char('e') => {
                let count = self.count_prefix.take().unwrap_or(1);
                self.move_active(
                    |buf| {
                        motion::move_word_end(
                            &buf.rope,
                            &mut buf.cursor,
                            &mut buf.desired_col,
                            count,
                        );
                    },
                    cfg.tab_width,
                );
                EditorAction::None
            }
            KeyCode::PageDown => {
                let page = self.viewport_rows.saturating_sub(2).max(1);
                self.count_prefix = None;
                self.move_active(
                    |buf| {
                        motion::move_down(
                            &buf.rope,
                            &mut buf.cursor,
                            &mut buf.desired_col,
                            page,
                            false,
                        );
                    },
                    cfg.tab_width,
                );
                EditorAction::None
            }
            KeyCode::PageUp => {
                let page = self.viewport_rows.saturating_sub(2).max(1);
                self.count_prefix = None;
                self.move_active(
                    |buf| {
                        motion::move_up(
                            &buf.rope,
                            &mut buf.cursor,
                            &mut buf.desired_col,
                            page,
                            false,
                        );
                    },
                    cfg.tab_width,
                );
                EditorAction::None
            }
            // Insert entries.
            KeyCode::Char('i') => {
                self.count_prefix = None;
                let rows = self.viewport_rows;
                let cols = self.viewport_cols;
                if let Some(buf) = self.active_buffer_mut() {
                    buf.insert_undo_pushed = false;
                    buf.sync_cursor_visible(rows, cols, cfg.tab_width);
                    self.mode = EditorMode::Insert;
                }
                EditorAction::None
            }
            KeyCode::Char('I') => {
                self.count_prefix = None;
                let rows = self.viewport_rows;
                let cols = self.viewport_cols;
                if let Some(buf) = self.active_buffer_mut() {
                    motion::move_first_non_blank(&buf.rope, &mut buf.cursor, &mut buf.desired_col);
                    buf.insert_undo_pushed = false;
                    buf.sync_cursor_visible(rows, cols, cfg.tab_width);
                    self.mode = EditorMode::Insert;
                }
                EditorAction::None
            }
            KeyCode::Char('a') => {
                self.count_prefix = None;
                let rows = self.viewport_rows;
                let cols = self.viewport_cols;
                if let Some(buf) = self.active_buffer_mut() {
                    let len = line_char_len(&buf.rope, buf.cursor.line);
                    if len > 0 {
                        buf.cursor.col = (buf.cursor.col + 1).min(len);
                        buf.desired_col = buf.cursor.col;
                    }
                    buf.insert_undo_pushed = false;
                    buf.sync_cursor_visible(rows, cols, cfg.tab_width);
                    self.mode = EditorMode::Insert;
                }
                EditorAction::None
            }
            KeyCode::Char('A') => {
                self.count_prefix = None;
                let rows = self.viewport_rows;
                let cols = self.viewport_cols;
                if let Some(buf) = self.active_buffer_mut() {
                    motion::move_line_end(&buf.rope, &mut buf.cursor, &mut buf.desired_col, true);
                    buf.insert_undo_pushed = false;
                    buf.sync_cursor_visible(rows, cols, cfg.tab_width);
                    self.mode = EditorMode::Insert;
                }
                EditorAction::None
            }
            KeyCode::Char('o') => {
                self.count_prefix = None;
                let rows = self.viewport_rows;
                let cols = self.viewport_cols;
                if let Some(buf) = self.active_buffer_mut() {
                    edit::push_undo(
                        &mut buf.undo_stack,
                        &mut buf.redo_stack,
                        &buf.rope,
                        buf.cursor,
                        buf.dirty,
                    );
                    buf.insert_undo_pushed = true;
                    let inv = edit::open_line_below(&mut buf.rope, &mut buf.cursor);
                    buf.desired_col = buf.cursor.col;
                    buf.dirty = true;
                    buf.highlighter.invalidate_from(inv);
                    buf.sync_cursor_visible(rows, cols, cfg.tab_width);
                    self.mode = EditorMode::Insert;
                }
                self.recompute_search_matches();
                EditorAction::None
            }
            KeyCode::Char('O') => {
                self.count_prefix = None;
                let rows = self.viewport_rows;
                let cols = self.viewport_cols;
                if let Some(buf) = self.active_buffer_mut() {
                    edit::push_undo(
                        &mut buf.undo_stack,
                        &mut buf.redo_stack,
                        &buf.rope,
                        buf.cursor,
                        buf.dirty,
                    );
                    buf.insert_undo_pushed = true;
                    let inv = edit::open_line_above(&mut buf.rope, &mut buf.cursor);
                    buf.desired_col = buf.cursor.col;
                    buf.dirty = true;
                    buf.highlighter.invalidate_from(inv);
                    buf.sync_cursor_visible(rows, cols, cfg.tab_width);
                    self.mode = EditorMode::Insert;
                }
                self.recompute_search_matches();
                EditorAction::None
            }
            KeyCode::Char('x') | KeyCode::Delete => {
                let count = self.count_prefix.take().unwrap_or(1);
                if let Some(range) =
                    self.compute_motion_range(Operator::Delete, KeyCode::Char('l'), count, None)
                    && range.start < range.end
                {
                    return self.apply_operator_range(Operator::Delete, range, cfg);
                }
                EditorAction::None
            }
            KeyCode::Char('p') | KeyCode::Char('P') => {
                let after = matches!(key.code, KeyCode::Char('p'));
                self.count_prefix = None;
                let (reg, linewise) = self.resolve_paste_text();
                let rows = self.viewport_rows;
                let cols = self.viewport_cols;
                let mut pasted = false;
                if !reg.is_empty()
                    && let Some(buf) = self.active_buffer_mut()
                {
                    edit::push_undo(
                        &mut buf.undo_stack,
                        &mut buf.redo_stack,
                        &buf.rope,
                        buf.cursor,
                        buf.dirty,
                    );
                    if let Some(inv) = edit::paste(&mut buf.rope, &mut buf.cursor, &reg, linewise, after) {
                        buf.dirty = true;
                        buf.desired_col = buf.cursor.col;
                        buf.highlighter.invalidate_from(inv);
                        buf.sync_cursor_visible(rows, cols, cfg.tab_width);
                        pasted = true;
                    }
                }
                if pasted {
                    self.recompute_search_matches();
                }
                EditorAction::None
            }
            KeyCode::Char('u') => {
                self.count_prefix = None;
                let rows = self.viewport_rows;
                let cols = self.viewport_cols;
                let mut undone = false;
                if let Some(buf) = self.active_buffer_mut()
                    && let Some(inv) = edit::undo(
                        &mut buf.undo_stack,
                        &mut buf.redo_stack,
                        &mut buf.rope,
                        &mut buf.cursor,
                        &mut buf.dirty,
                    )
                {
                    buf.desired_col = buf.cursor.col;
                    buf.highlighter.invalidate_from(inv);
                    buf.sync_cursor_visible(rows, cols, cfg.tab_width);
                    undone = true;
                }
                if undone {
                    self.recompute_search_matches();
                    EditorAction::Status("Undone".to_string())
                } else {
                    EditorAction::Status("Already at oldest change".to_string())
                }
            }
            _ => {
                self.count_prefix = None;
                EditorAction::None
            }
        }
    }

    fn handle_pending_normal(
        &mut self,
        pending: PendingState,
        key: KeyEvent,
        cfg: &ProjectConfig,
    ) -> EditorAction {
        match pending {
            PendingState::PrefixG(op_opt) => {
                let count = self.count_prefix.take().unwrap_or(1);
                match (op_opt, key.code) {
                    (None, KeyCode::Char('g')) => {
                        self.move_active(
                            |buf| {
                                if count > 1 {
                                    motion::goto_line(
                                        &buf.rope,
                                        &mut buf.cursor,
                                        &mut buf.desired_col,
                                        count,
                                    );
                                } else {
                                    motion::move_doc_start(
                                        &buf.rope,
                                        &mut buf.cursor,
                                        &mut buf.desired_col,
                                    );
                                }
                            },
                            cfg.tab_width,
                        );
                        EditorAction::None
                    }
                    (Some(op), KeyCode::Char('g')) => {
                        if let Some(buf) = self.active_buffer() {
                            let target_line = count.saturating_sub(1);
                            let range = line_range(&buf.rope, buf.cursor.line, target_line);
                            return self.apply_operator_range(op, range, cfg);
                        }
                        EditorAction::None
                    }
                    (None, KeyCode::Char('d')) => EditorAction::GotoDefinition,
                    (None, KeyCode::Char('t')) => {
                        self.next_buffer();
                        EditorAction::None
                    }
                    (None, KeyCode::Char('T')) => {
                        self.prev_buffer();
                        EditorAction::None
                    }
                    _ => EditorAction::None,
                }
            }
            PendingState::PrefixZ => {
                let count = self.count_prefix.take().unwrap_or(1);
                match key.code {
                    KeyCode::Char('h') | KeyCode::Left => {
                        let step = count.min(i32::MAX as usize) as i32;
                        self.scroll_viewport_x(-step, cfg.tab_width);
                    }
                    KeyCode::Char('l') | KeyCode::Right => {
                        let step = count.min(i32::MAX as usize) as i32;
                        self.scroll_viewport_x(step, cfg.tab_width);
                    }
                    KeyCode::Char('H') => {
                        let half = (self.viewport_cols / 2)
                            .max(1)
                            .saturating_mul(count)
                            .min(i32::MAX as usize) as i32;
                        self.scroll_viewport_x(-half, cfg.tab_width);
                    }
                    KeyCode::Char('L') => {
                        let half = (self.viewport_cols / 2)
                            .max(1)
                            .saturating_mul(count)
                            .min(i32::MAX as usize) as i32;
                        self.scroll_viewport_x(half, cfg.tab_width);
                    }
                    _ => {}
                }
                EditorAction::None
            }
            PendingState::Bracket { forward } => {
                self.count_prefix = None;
                if key.code == KeyCode::Char('d') {
                    if forward {
                        EditorAction::NextDiagnostic
                    } else {
                        EditorAction::PrevDiagnostic
                    }
                } else {
                    EditorAction::None
                }
            }
            PendingState::FindChar { op, forward, till } => {
                let count = self.count_prefix.take().unwrap_or(1);
                let KeyCode::Char(target) = key.code else {
                    return EditorAction::None;
                };
                self.last_find_char = Some((target, forward, till));
                match op {
                    None => {
                        self.move_active(
                            |buf| {
                                motion::find_char_on_line(
                                    &buf.rope,
                                    &mut buf.cursor,
                                    &mut buf.desired_col,
                                    target,
                                    forward,
                                    till,
                                    count,
                                );
                            },
                            cfg.tab_width,
                        );
                        EditorAction::None
                    }
                    Some(op) => {
                        if let Some(range) = self.compute_motion_range(
                            op,
                            KeyCode::Null,
                            count,
                            Some((target, forward, till)),
                        ) {
                            return self.apply_operator_range(op, range, cfg);
                        }
                        EditorAction::None
                    }
                }
            }
            PendingState::TextObject { op, inner } => {
                self.count_prefix = None;
                let (Some(op), KeyCode::Char(obj)) = (op, key.code) else {
                    return EditorAction::None;
                };
                let range = self
                    .active_buffer()
                    .and_then(|buf| resolve_text_object(&buf.rope, buf.cursor, inner, obj));
                if let Some(range) = range {
                    return self.apply_operator_range(op, range, cfg);
                }
                EditorAction::None
            }
            PendingState::Operator(op) => {
                // Allow digits after operator: e.g. `d2w`, `y3j`.
                if let KeyCode::Char(d @ '1'..='9') = key.code {
                    let digit = (d as u8 - b'0') as usize;
                    let next = self
                        .count_prefix
                        .unwrap_or(0)
                        .saturating_mul(10)
                        .saturating_add(digit)
                        .min(99_999);
                    self.count_prefix = Some(next);
                    self.pending = Some(PendingState::Operator(op));
                    return EditorAction::None;
                }
                if key.code == KeyCode::Char('0') && self.count_prefix.is_some() {
                    self.count_prefix = self.count_prefix.map(|c| c.saturating_mul(10).min(99_999));
                    self.pending = Some(PendingState::Operator(op));
                    return EditorAction::None;
                }

                // Linewise double-operator (`dd`, `cc`, `yy`, `>>`, `<<`).
                let is_double = matches!(
                    (op, key.code),
                    (Operator::Delete, KeyCode::Char('d'))
                        | (Operator::Change, KeyCode::Char('c'))
                        | (Operator::Yank, KeyCode::Char('y'))
                        | (Operator::Indent, KeyCode::Char('>'))
                        | (Operator::Dedent, KeyCode::Char('<'))
                );
                if is_double {
                    let count = self.count_prefix.take().unwrap_or(1);
                    if let Some(buf) = self.active_buffer() {
                        let end_line = buf.cursor.line + count.saturating_sub(1);
                        let range = line_range(&buf.rope, buf.cursor.line, end_line);
                        return self.apply_operator_range(op, range, cfg);
                    }
                    return EditorAction::None;
                }

                match key.code {
                    KeyCode::Char('i') => {
                        self.pending = Some(PendingState::TextObject {
                            op: Some(op),
                            inner: true,
                        });
                        EditorAction::None
                    }
                    KeyCode::Char('a') => {
                        self.pending = Some(PendingState::TextObject {
                            op: Some(op),
                            inner: false,
                        });
                        EditorAction::None
                    }
                    KeyCode::Char('g') => {
                        self.pending = Some(PendingState::PrefixG(Some(op)));
                        EditorAction::None
                    }
                    KeyCode::Char('f') => {
                        self.pending = Some(PendingState::FindChar {
                            op: Some(op),
                            forward: true,
                            till: false,
                        });
                        EditorAction::None
                    }
                    KeyCode::Char('F') => {
                        self.pending = Some(PendingState::FindChar {
                            op: Some(op),
                            forward: false,
                            till: false,
                        });
                        EditorAction::None
                    }
                    KeyCode::Char('t') => {
                        self.pending = Some(PendingState::FindChar {
                            op: Some(op),
                            forward: true,
                            till: true,
                        });
                        EditorAction::None
                    }
                    KeyCode::Char('T') => {
                        self.pending = Some(PendingState::FindChar {
                            op: Some(op),
                            forward: false,
                            till: true,
                        });
                        EditorAction::None
                    }
                    code => {
                        let count = self.count_prefix.take().unwrap_or(1);
                        if let Some(range) = self.compute_motion_range(op, code, count, None) {
                            return self.apply_operator_range(op, range, cfg);
                        }
                        EditorAction::None
                    }
                }
            }
        }
    }

    fn handle_visual_key(&mut self, key: KeyEvent, cfg: &ProjectConfig) -> EditorAction {
        let EditorMode::Visual { linewise, anchor } = self.mode else {
            return EditorAction::None;
        };

        if key.modifiers.contains(KeyModifiers::CONTROL) {
            self.pending = None;
            let count = self.count_prefix.take().unwrap_or(1);
            return match key.code {
                KeyCode::Char('c') => {
                    self.mode = EditorMode::Normal;
                    EditorAction::None
                }
                KeyCode::Char('e') => {
                    self.mode = EditorMode::Normal;
                    EditorAction::ToggleProjectMode
                }
                KeyCode::Char('b') => EditorAction::ToggleSidebar,
                KeyCode::Char('w') => {
                    self.mode = EditorMode::Normal;
                    EditorAction::FocusSidebar
                }
                KeyCode::Char('d') => {
                    let half = (self.viewport_rows / 2).max(1) * count;
                    self.move_active(
                        |buf| {
                            motion::move_down(
                                &buf.rope,
                                &mut buf.cursor,
                                &mut buf.desired_col,
                                half,
                                false,
                            );
                        },
                        cfg.tab_width,
                    );
                    EditorAction::None
                }
                KeyCode::Char('u') => {
                    let half = (self.viewport_rows / 2).max(1) * count;
                    self.move_active(
                        |buf| {
                            motion::move_up(
                                &buf.rope,
                                &mut buf.cursor,
                                &mut buf.desired_col,
                                half,
                                false,
                            );
                        },
                        cfg.tab_width,
                    );
                    EditorAction::None
                }
                _ => EditorAction::None,
            };
        }

        if key.code == KeyCode::Esc {
            self.pending = None;
            self.count_prefix = None;
            self.mode = EditorMode::Normal;
            return EditorAction::None;
        }

        // Pending text object / find-char / gg inside Visual mode.
        if let Some(pending) = self.pending.take() {
            let count = self.count_prefix.take().unwrap_or(1);
            match pending {
                PendingState::PrefixG(_) if key.code == KeyCode::Char('g') => {
                    self.move_active(
                        |buf| {
                            if count > 1 {
                                motion::goto_line(
                                    &buf.rope,
                                    &mut buf.cursor,
                                    &mut buf.desired_col,
                                    count,
                                );
                            } else {
                                motion::move_doc_start(
                                    &buf.rope,
                                    &mut buf.cursor,
                                    &mut buf.desired_col,
                                );
                            }
                        },
                        cfg.tab_width,
                    );
                }
                PendingState::FindChar { forward, till, .. } => {
                    if let KeyCode::Char(target) = key.code {
                        self.last_find_char = Some((target, forward, till));
                        self.move_active(
                            |buf| {
                                motion::find_char_on_line(
                                    &buf.rope,
                                    &mut buf.cursor,
                                    &mut buf.desired_col,
                                    target,
                                    forward,
                                    till,
                                    count,
                                );
                            },
                            cfg.tab_width,
                        );
                    }
                }
                PendingState::TextObject { inner, .. } => {
                    if let KeyCode::Char(obj) = key.code
                        && let Some(buf) = self.active_buffer_mut()
                        && let Some(range) = resolve_text_object(&buf.rope, buf.cursor, inner, obj)
                        && range.start < range.end
                    {
                        let new_anchor = char_idx_to_pos(&buf.rope, range.start);
                        let new_cursor = char_idx_to_pos(&buf.rope, range.end.saturating_sub(1));
                        buf.cursor = new_cursor;
                        buf.desired_col = new_cursor.col;
                        buf.manual_scroll_x = false;
                        self.mode = EditorMode::Visual {
                            linewise: false,
                            anchor: new_anchor,
                        };
                    }
                }
                _ => {}
            }
            return EditorAction::None;
        }

        // Compute current Visual CharRange for operators.
        let visual_range = self.active_buffer().map(|buf| {
            if linewise {
                line_range(&buf.rope, anchor.line, buf.cursor.line)
            } else {
                let a = pos_to_char_idx(&buf.rope, anchor);
                let b = pos_to_char_idx(&buf.rope, buf.cursor);
                let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                CharRange {
                    start: lo,
                    end: (hi + 1).min(buf.rope.len_chars()),
                    linewise: false,
                }
            }
        });

        match key.code {
            KeyCode::Char('v') => {
                self.mode = if linewise {
                    EditorMode::Visual {
                        linewise: false,
                        anchor,
                    }
                } else {
                    EditorMode::Normal
                };
                EditorAction::None
            }
            KeyCode::Char('V') => {
                self.mode = if linewise {
                    EditorMode::Normal
                } else {
                    EditorMode::Visual {
                        linewise: true,
                        anchor,
                    }
                };
                EditorAction::None
            }
            KeyCode::Char('o') => {
                if let Some(buf) = self.active_buffer_mut() {
                    let old_cursor = buf.cursor;
                    buf.cursor = clamp_pos(&buf.rope, anchor, false);
                    buf.desired_col = buf.cursor.col;
                    buf.manual_scroll_x = false;
                    self.mode = EditorMode::Visual {
                        linewise,
                        anchor: old_cursor,
                    };
                }
                EditorAction::None
            }
            KeyCode::Char('d' | 'x') | KeyCode::Delete => {
                self.mode = EditorMode::Normal;
                if let Some(range) = visual_range {
                    return self.apply_operator_range(Operator::Delete, range, cfg);
                }
                EditorAction::None
            }
            KeyCode::Char('c' | 's') => {
                if let Some(range) = visual_range {
                    return self.apply_operator_range(Operator::Change, range, cfg);
                }
                self.mode = EditorMode::Normal;
                EditorAction::None
            }
            KeyCode::Char('y') => {
                self.mode = EditorMode::Normal;
                if let Some(range) = visual_range {
                    return self.apply_operator_range(Operator::Yank, range, cfg);
                }
                EditorAction::None
            }
            KeyCode::Char('>') => {
                self.mode = EditorMode::Normal;
                if let Some(range) = visual_range {
                    return self.apply_operator_range(Operator::Indent, range, cfg);
                }
                EditorAction::None
            }
            KeyCode::Char('<') => {
                self.mode = EditorMode::Normal;
                if let Some(range) = visual_range {
                    return self.apply_operator_range(Operator::Dedent, range, cfg);
                }
                EditorAction::None
            }
            KeyCode::Char('p' | 'P') => {
                self.mode = EditorMode::Normal;
                let (paste_text, paste_linewise) = self.resolve_paste_text();
                let rows = self.viewport_rows;
                let cols = self.viewport_cols;
                if let Some(range) = visual_range
                    && !paste_text.is_empty()
                    && let Some(buf) = self.active_buffer_mut()
                {
                    edit::push_undo(
                        &mut buf.undo_stack,
                        &mut buf.redo_stack,
                        &buf.rope,
                        buf.cursor,
                        buf.dirty,
                    );
                    let (_deleted, inv1) =
                        edit::delete_range(&mut buf.rope, &mut buf.cursor, range, true);
                    let idx = pos_to_char_idx(&buf.rope, buf.cursor);
                    let to_insert = if paste_linewise && !paste_text.ends_with('\n') {
                        format!("{paste_text}\n")
                    } else {
                        paste_text
                    };
                    buf.rope.insert(idx, &to_insert);
                    buf.cursor = char_idx_to_pos(
                        &buf.rope,
                        idx + to_insert.chars().count().saturating_sub(1),
                    );
                    buf.desired_col = buf.cursor.col;
                    buf.dirty = true;
                    buf.highlighter.invalidate_from(inv1);
                    buf.sync_cursor_visible(rows, cols, cfg.tab_width);
                }
                self.recompute_search_matches();
                EditorAction::None
            }
            // Text object prefixes inside Visual mode (`viw`, `va"`, `vi(`).
            KeyCode::Char('i') => {
                self.pending = Some(PendingState::TextObject {
                    op: None,
                    inner: true,
                });
                EditorAction::None
            }
            KeyCode::Char('a') => {
                self.pending = Some(PendingState::TextObject {
                    op: None,
                    inner: false,
                });
                EditorAction::None
            }
            KeyCode::Char('g') => {
                self.pending = Some(PendingState::PrefixG(None));
                EditorAction::None
            }
            KeyCode::Char('K') => {
                self.count_prefix = None;
                EditorAction::Hover
            }
            KeyCode::Char('[') => {
                self.pending = Some(PendingState::Bracket { forward: false });
                EditorAction::None
            }
            KeyCode::Char(']') => {
                self.pending = Some(PendingState::Bracket { forward: true });
                EditorAction::None
            }
            KeyCode::Char('f') => {
                self.pending = Some(PendingState::FindChar {
                    op: None,
                    forward: true,
                    till: false,
                });
                EditorAction::None
            }
            KeyCode::Char('F') => {
                self.pending = Some(PendingState::FindChar {
                    op: None,
                    forward: false,
                    till: false,
                });
                EditorAction::None
            }
            KeyCode::Char('t') => {
                self.pending = Some(PendingState::FindChar {
                    op: None,
                    forward: true,
                    till: true,
                });
                EditorAction::None
            }
            KeyCode::Char('T') => {
                self.pending = Some(PendingState::FindChar {
                    op: None,
                    forward: false,
                    till: true,
                });
                EditorAction::None
            }
            KeyCode::Char(';') => {
                if let Some((ch, fwd, till)) = self.last_find_char {
                    self.move_active(
                        |buf| {
                            motion::find_char_on_line(
                                &buf.rope,
                                &mut buf.cursor,
                                &mut buf.desired_col,
                                ch,
                                fwd,
                                till,
                                1,
                            );
                        },
                        cfg.tab_width,
                    );
                }
                EditorAction::None
            }
            KeyCode::Char(',') => {
                if let Some((ch, fwd, till)) = self.last_find_char {
                    self.move_active(
                        |buf| {
                            motion::find_char_on_line(
                                &buf.rope,
                                &mut buf.cursor,
                                &mut buf.desired_col,
                                ch,
                                !fwd,
                                till,
                                1,
                            );
                        },
                        cfg.tab_width,
                    );
                }
                EditorAction::None
            }
            KeyCode::Char('%') => {
                self.move_active(
                    |buf| {
                        motion::move_matching_bracket(
                            &buf.rope,
                            &mut buf.cursor,
                            &mut buf.desired_col,
                        );
                    },
                    cfg.tab_width,
                );
                EditorAction::None
            }
            KeyCode::Char('h') | KeyCode::Left => {
                self.move_active(
                    |buf| motion::move_left(&buf.rope, &mut buf.cursor, &mut buf.desired_col, 1),
                    cfg.tab_width,
                );
                EditorAction::None
            }
            KeyCode::Char('l') | KeyCode::Right => {
                self.move_active(
                    |buf| {
                        motion::move_right(
                            &buf.rope,
                            &mut buf.cursor,
                            &mut buf.desired_col,
                            1,
                            false,
                        );
                    },
                    cfg.tab_width,
                );
                EditorAction::None
            }
            KeyCode::Char('j') | KeyCode::Down => {
                self.move_active(
                    |buf| {
                        motion::move_down(
                            &buf.rope,
                            &mut buf.cursor,
                            &mut buf.desired_col,
                            1,
                            false,
                        );
                    },
                    cfg.tab_width,
                );
                EditorAction::None
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.move_active(
                    |buf| {
                        motion::move_up(
                            &buf.rope,
                            &mut buf.cursor,
                            &mut buf.desired_col,
                            1,
                            false,
                        );
                    },
                    cfg.tab_width,
                );
                EditorAction::None
            }
            KeyCode::Char('w') => {
                self.move_active(
                    |buf| {
                        motion::move_word_forward(
                            &buf.rope,
                            &mut buf.cursor,
                            &mut buf.desired_col,
                            1,
                        );
                    },
                    cfg.tab_width,
                );
                EditorAction::None
            }
            KeyCode::Char('b') => {
                self.move_active(
                    |buf| {
                        motion::move_word_backward(
                            &buf.rope,
                            &mut buf.cursor,
                            &mut buf.desired_col,
                            1,
                        );
                    },
                    cfg.tab_width,
                );
                EditorAction::None
            }
            KeyCode::Char('e') => {
                self.move_active(
                    |buf| {
                        motion::move_word_end(&buf.rope, &mut buf.cursor, &mut buf.desired_col, 1);
                    },
                    cfg.tab_width,
                );
                EditorAction::None
            }
            KeyCode::Char('0') | KeyCode::Home => {
                self.move_active(
                    |buf| motion::move_line_start(&mut buf.cursor, &mut buf.desired_col),
                    cfg.tab_width,
                );
                EditorAction::None
            }
            KeyCode::Char('^') => {
                self.move_active(
                    |buf| {
                        motion::move_first_non_blank(
                            &buf.rope,
                            &mut buf.cursor,
                            &mut buf.desired_col,
                        );
                    },
                    cfg.tab_width,
                );
                EditorAction::None
            }
            KeyCode::Char('$') | KeyCode::End => {
                self.move_active(
                    |buf| {
                        motion::move_line_end(
                            &buf.rope,
                            &mut buf.cursor,
                            &mut buf.desired_col,
                            false,
                        );
                    },
                    cfg.tab_width,
                );
                EditorAction::None
            }
            KeyCode::Char('G') => {
                self.move_active(
                    |buf| motion::move_doc_end(&buf.rope, &mut buf.cursor, &mut buf.desired_col),
                    cfg.tab_width,
                );
                EditorAction::None
            }
            _ => EditorAction::None,
        }
    }

    fn handle_insert_key(&mut self, key: KeyEvent, cfg: &ProjectConfig) -> EditorAction {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return match key.code {
                KeyCode::Char('c') => {
                    self.exit_insert_mode(cfg.tab_width);
                    EditorAction::None
                }
                KeyCode::Char('e') => {
                    self.exit_insert_mode(cfg.tab_width);
                    EditorAction::ToggleProjectMode
                }
                KeyCode::Char('b') => EditorAction::ToggleSidebar,
                KeyCode::Char('w') => {
                    self.exit_insert_mode(cfg.tab_width);
                    EditorAction::FocusSidebar
                }
                _ => EditorAction::None,
            };
        }

        let rows = self.viewport_rows;
        let cols = self.viewport_cols;

        match key.code {
            KeyCode::Esc => {
                self.exit_insert_mode(cfg.tab_width);
                EditorAction::None
            }
            KeyCode::Enter => {
                if let Some(buf) = self.active_buffer_mut() {
                    buf.begin_insert_undo_if_needed();
                    let inv = edit::insert_newline(&mut buf.rope, &mut buf.cursor);
                    buf.desired_col = buf.cursor.col;
                    buf.dirty = true;
                    buf.highlighter.invalidate_from(inv);
                    buf.sync_cursor_visible(rows, cols, cfg.tab_width);
                }
                self.recompute_search_matches();
                EditorAction::None
            }
            KeyCode::Tab => {
                if let Some(buf) = self.active_buffer_mut() {
                    buf.begin_insert_undo_if_needed();
                    let inv = edit::insert_tab(
                        &mut buf.rope,
                        &mut buf.cursor,
                        cfg.tab_width,
                        cfg.expand_tabs,
                    );
                    buf.desired_col = buf.cursor.col;
                    buf.dirty = true;
                    buf.highlighter.invalidate_from(inv);
                    buf.sync_cursor_visible(rows, cols, cfg.tab_width);
                }
                self.recompute_search_matches();
                EditorAction::None
            }
            KeyCode::Backspace => {
                let mut changed = false;
                if let Some(buf) = self.active_buffer_mut() {
                    buf.begin_insert_undo_if_needed();
                    if let Some(inv) = edit::backspace(&mut buf.rope, &mut buf.cursor) {
                        buf.desired_col = buf.cursor.col;
                        buf.dirty = true;
                        buf.highlighter.invalidate_from(inv);
                        buf.sync_cursor_visible(rows, cols, cfg.tab_width);
                        changed = true;
                    }
                }
                if changed {
                    self.recompute_search_matches();
                }
                EditorAction::None
            }
            KeyCode::Delete => {
                let mut changed = false;
                if let Some(buf) = self.active_buffer_mut() {
                    buf.begin_insert_undo_if_needed();
                    if let Some(inv) = edit::delete_at_cursor(&mut buf.rope, &mut buf.cursor, true)
                    {
                        buf.desired_col = buf.cursor.col;
                        buf.dirty = true;
                        buf.highlighter.invalidate_from(inv);
                        buf.sync_cursor_visible(rows, cols, cfg.tab_width);
                        changed = true;
                    }
                }
                if changed {
                    self.recompute_search_matches();
                }
                EditorAction::None
            }
            KeyCode::Left => {
                self.move_active(
                    |buf| motion::move_left(&buf.rope, &mut buf.cursor, &mut buf.desired_col, 1),
                    cfg.tab_width,
                );
                EditorAction::None
            }
            KeyCode::Right => {
                self.move_active(
                    |buf| {
                        motion::move_right(
                            &buf.rope,
                            &mut buf.cursor,
                            &mut buf.desired_col,
                            1,
                            true,
                        );
                    },
                    cfg.tab_width,
                );
                EditorAction::None
            }
            KeyCode::Up => {
                self.move_active(
                    |buf| {
                        motion::move_up(
                            &buf.rope,
                            &mut buf.cursor,
                            &mut buf.desired_col,
                            1,
                            true,
                        );
                    },
                    cfg.tab_width,
                );
                EditorAction::None
            }
            KeyCode::Down => {
                self.move_active(
                    |buf| {
                        motion::move_down(
                            &buf.rope,
                            &mut buf.cursor,
                            &mut buf.desired_col,
                            1,
                            true,
                        );
                    },
                    cfg.tab_width,
                );
                EditorAction::None
            }
            KeyCode::Home => {
                self.move_active(
                    |buf| motion::move_line_start(&mut buf.cursor, &mut buf.desired_col),
                    cfg.tab_width,
                );
                EditorAction::None
            }
            KeyCode::End => {
                self.move_active(
                    |buf| {
                        motion::move_line_end(
                            &buf.rope,
                            &mut buf.cursor,
                            &mut buf.desired_col,
                            true,
                        );
                    },
                    cfg.tab_width,
                );
                EditorAction::None
            }
            KeyCode::Char(c) => {
                if let Some(buf) = self.active_buffer_mut() {
                    buf.begin_insert_undo_if_needed();
                    let inv = edit::insert_char(&mut buf.rope, &mut buf.cursor, c);
                    buf.desired_col = buf.cursor.col;
                    buf.dirty = true;
                    buf.highlighter.invalidate_from(inv);
                    buf.sync_cursor_visible(rows, cols, cfg.tab_width);
                }
                self.recompute_search_matches();
                EditorAction::None
            }
            _ => EditorAction::None,
        }
    }

    fn handle_search_key(&mut self, key: KeyEvent, cfg: &ProjectConfig) -> EditorAction {
        let EditorMode::Search {
            ref mut prompt,
            forward,
            origin,
        } = self.mode
        else {
            return EditorAction::None;
        };

        if key.modifiers.contains(KeyModifiers::CONTROL) {
            let mut changed = false;
            match key.code {
                KeyCode::Char('a') => prompt.move_home(),
                KeyCode::Char('e') => prompt.move_end(),
                KeyCode::Char('u') => {
                    prompt.clear_to_start();
                    changed = true;
                }
                KeyCode::Char('w') => {
                    prompt.delete_word();
                    changed = true;
                }
                KeyCode::Char('c') => {
                    self.mode = EditorMode::Normal;
                    if let Some(buf) = self.active_buffer_mut() {
                        buf.cursor = origin;
                        buf.desired_col = origin.col;
                        buf.manual_scroll_x = false;
                    }
                    self.search_matches.clear();
                    return EditorAction::None;
                }
                _ => {}
            }
            if changed {
                let q = prompt.as_str().to_string();
                self.live_update_search(q, forward, origin, cfg.tab_width);
            }
            return EditorAction::None;
        }

        match key.code {
            KeyCode::Esc => {
                self.mode = EditorMode::Normal;
                let rows = self.viewport_rows;
                let cols = self.viewport_cols;
                if let Some(buf) = self.active_buffer_mut() {
                    buf.cursor = origin;
                    buf.desired_col = origin.col;
                    buf.sync_cursor_visible(rows, cols, cfg.tab_width);
                }
                self.search_matches.clear();
                EditorAction::None
            }
            KeyCode::Enter => {
                let query = prompt.as_str().to_string();
                self.mode = EditorMode::Normal;
                if query.is_empty() {
                    self.search_matches.clear();
                    return EditorAction::None;
                }
                self.search_query = query;
                self.search_forward = forward;
                self.recompute_search_matches();
                if self.search_matches.is_empty() {
                    EditorAction::Error(format!("Pattern not found: {}", self.search_query))
                } else {
                    let idx = self.active_search_match_index().unwrap_or(0);
                    EditorAction::Status(format!(
                        "{}{} [{}/{}]",
                        if forward { "/" } else { "?" },
                        self.search_query,
                        idx + 1,
                        self.search_matches.len()
                    ))
                }
            }
            KeyCode::Backspace => {
                if prompt.as_str().is_empty() {
                    self.mode = EditorMode::Normal;
                    self.search_matches.clear();
                } else {
                    prompt.backspace();
                    let q = prompt.as_str().to_string();
                    self.live_update_search(q, forward, origin, cfg.tab_width);
                }
                EditorAction::None
            }
            KeyCode::Delete => {
                prompt.delete();
                let q = prompt.as_str().to_string();
                self.live_update_search(q, forward, origin, cfg.tab_width);
                EditorAction::None
            }
            KeyCode::Left => {
                prompt.move_left();
                EditorAction::None
            }
            KeyCode::Right => {
                prompt.move_right();
                EditorAction::None
            }
            KeyCode::Home => {
                prompt.move_home();
                EditorAction::None
            }
            KeyCode::End => {
                prompt.move_end();
                EditorAction::None
            }
            KeyCode::Char(c) => {
                prompt.insert(c);
                let q = prompt.as_str().to_string();
                self.live_update_search(q, forward, origin, cfg.tab_width);
                EditorAction::None
            }
            _ => EditorAction::None,
        }
    }

    fn live_update_search(
        &mut self,
        query: String,
        forward: bool,
        origin: Pos,
        tab_width: usize,
    ) {
        self.search_query = query;
        self.search_forward = forward;
        self.recompute_search_matches();

        let rows = self.viewport_rows;
        let cols = self.viewport_cols;
        let matches = &self.search_matches;
        let Some(buf) = self.buffers.get_mut(self.active) else {
            return;
        };
        if matches.is_empty() {
            buf.cursor = origin;
            buf.desired_col = origin.col;
        } else {
            let origin_char = pos_to_char_idx(&buf.rope, origin);
            let m = if forward {
                matches
                    .iter()
                    .find(|m| m.start_char >= origin_char)
                    .unwrap_or(&matches[0])
            } else {
                matches
                    .iter()
                    .rev()
                    .find(|m| m.start_char <= origin_char)
                    .unwrap_or(&matches[matches.len() - 1])
            };
            buf.cursor = Pos {
                line: m.line,
                col: m.start_col,
            };
            buf.desired_col = m.start_col;
        }
        buf.sync_cursor_visible(rows, cols, tab_width);
    }

    fn handle_command_key(&mut self, key: KeyEvent) -> EditorAction {
        let EditorMode::Command(ref mut prompt) = self.mode else {
            return EditorAction::None;
        };

        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('a') => prompt.move_home(),
                KeyCode::Char('e') => prompt.move_end(),
                KeyCode::Char('u') => prompt.clear_to_start(),
                KeyCode::Char('w') => prompt.delete_word(),
                KeyCode::Char('c') => {
                    self.mode = EditorMode::Normal;
                }
                _ => {}
            }
            return EditorAction::None;
        }

        match key.code {
            KeyCode::Esc => {
                self.mode = EditorMode::Normal;
                EditorAction::None
            }
            KeyCode::Enter => {
                let raw = prompt.as_str().trim().to_string();
                self.mode = EditorMode::Normal;
                self.parse_command(&raw)
            }
            KeyCode::Backspace => {
                if prompt.as_str().is_empty() {
                    self.mode = EditorMode::Normal;
                } else {
                    prompt.backspace();
                }
                EditorAction::None
            }
            KeyCode::Delete => {
                prompt.delete();
                EditorAction::None
            }
            KeyCode::Left => {
                prompt.move_left();
                EditorAction::None
            }
            KeyCode::Right => {
                prompt.move_right();
                EditorAction::None
            }
            KeyCode::Home => {
                prompt.move_home();
                EditorAction::None
            }
            KeyCode::End => {
                prompt.move_end();
                EditorAction::None
            }
            KeyCode::Char(c) => {
                prompt.insert(c);
                EditorAction::None
            }
            _ => EditorAction::None,
        }
    }

    fn parse_command(&mut self, raw: &str) -> EditorAction {
        if raw.is_empty() {
            return EditorAction::None;
        }

        if let Ok(line_num) = raw.parse::<usize>() {
            let rows = self.viewport_rows;
            let cols = self.viewport_cols;
            if let Some(buf) = self.active_buffer_mut() {
                motion::goto_line(&buf.rope, &mut buf.cursor, &mut buf.desired_col, line_num);
                buf.sync_cursor_visible(rows, cols, 4);
            }
            return EditorAction::None;
        }

        let mut parts = raw.splitn(2, char::is_whitespace);
        let cmd = parts.next().unwrap_or("");
        let arg = parts.next().map(str::trim).filter(|s| !s.is_empty());

        match cmd {
            "w" | "write" => EditorAction::SaveCurrent(arg.map(PathBuf::from)),
            "q" | "quit" => EditorAction::CloseBuffer { force: false },
            "q!" => EditorAction::CloseBuffer { force: true },
            "wq" | "x" => EditorAction::SaveAndClose(arg.map(PathBuf::from)),
            "qa" => EditorAction::QuitApp { force: false },
            "qa!" => EditorAction::QuitApp { force: true },
            "bn" | "bnext" => {
                self.next_buffer();
                EditorAction::None
            }
            "bp" | "bprev" => {
                self.prev_buffer();
                EditorAction::None
            }
            "bd" | "bdelete" => EditorAction::CloseBuffer { force: false },
            "bd!" => EditorAction::CloseBuffer { force: true },
            "noh" | "nohlsearch" => {
                self.search_matches.clear();
                EditorAction::None
            }
            "e" | "edit" => match arg {
                Some(p) => EditorAction::OpenPath(PathBuf::from(p)),
                None => EditorAction::Error("Usage: :e <path>".to_string()),
            },
            "ext" => match self.active_buffer().and_then(|b| b.path.clone()) {
                Some(p) => EditorAction::OpenExternal(p),
                None => EditorAction::Error("Current buffer has no path on disk".to_string()),
            },
            _ => EditorAction::Error(format!("Unknown editor command: :{cmd}")),
        }
    }

    fn exit_insert_mode(&mut self, tab_width: usize) {
        self.mode = EditorMode::Normal;
        let rows = self.viewport_rows;
        let cols = self.viewport_cols;
        if let Some(buf) = self.active_buffer_mut() {
            buf.insert_undo_pushed = false;
            if buf.cursor.col > 0 {
                buf.cursor.col = buf.cursor.col.saturating_sub(1);
            }
            buf.cursor = clamp_pos(&buf.rope, buf.cursor, false);
            buf.desired_col = buf.cursor.col;
            buf.sync_cursor_visible(rows, cols, tab_width);
        }
    }

    fn move_active(&mut self, f: impl FnOnce(&mut Buffer), tab_width: usize) {
        let rows = self.viewport_rows;
        let cols = self.viewport_cols;
        if let Some(buf) = self.active_buffer_mut() {
            f(buf);
            buf.sync_cursor_visible(rows, cols, tab_width);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn send_keys(ed: &mut EditorState, s: &str, cfg: &ProjectConfig) {
        for ch in s.chars() {
            ed.handle_key(key(KeyCode::Char(ch)), cfg);
        }
    }

    fn new_test_editor() -> EditorState {
        let mut ed = EditorState::new();
        ed.os_clipboard_sync = false;
        ed
    }

    #[test]
    fn opens_edits_saves_and_guards_dirty_close() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("notes.txt");
        fs::write(&file, "hello\n").unwrap();

        let cfg = ProjectConfig::default();
        let mut ed = new_test_editor();
        ed.open_file(file.clone(), None).unwrap();
        assert_eq!(ed.mode, EditorMode::Normal);

        ed.handle_key(key(KeyCode::Char('A')), &cfg);
        assert_eq!(ed.mode, EditorMode::Insert);
        send_keys(&mut ed, " world", &cfg);
        ed.handle_key(key(KeyCode::Esc), &cfg);
        assert_eq!(ed.mode, EditorMode::Normal);
        assert!(ed.active_buffer().unwrap().dirty);
        assert_eq!(ed.active_buffer().unwrap().rope.to_string(), "hello world\n");

        assert!(ed.close_active(false).is_err());

        send_keys(&mut ed, ":wq", &cfg);
        let act = ed.handle_key(key(KeyCode::Enter), &cfg);
        assert_eq!(act, EditorAction::SaveAndClose(None));
    }

    #[test]
    fn rejects_binary_files_cleanly() {
        let dir = TempDir::new().unwrap();
        let bin = dir.path().join("data.bin");
        fs::write(&bin, b"\x7fELF\x00\x01\x02").unwrap();

        let mut ed = new_test_editor();
        assert!(ed.open_file(bin, None).is_err());
    }

    #[test]
    fn switches_between_multiple_open_tabs_via_shortcuts() {
        let dir = TempDir::new().unwrap();
        let a = dir.path().join("a.rs");
        let b = dir.path().join("b.rs");
        let c = dir.path().join("c.rs");
        fs::write(&a, "a\n").unwrap();
        fs::write(&b, "b\n").unwrap();
        fs::write(&c, "c\n").unwrap();

        let cfg = ProjectConfig::default();
        let mut ed = new_test_editor();
        ed.open_file(a, None).unwrap();
        ed.open_file(b, None).unwrap();
        ed.open_file(c, None).unwrap();
        assert_eq!(ed.active, 2);

        ed.handle_key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::ALT), &cfg);
        assert_eq!(ed.active, 0);
        ed.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::ALT), &cfg);
        assert_eq!(ed.active, 1);
        ed.handle_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::CONTROL), &cfg);
        assert_eq!(ed.active, 2);
        ed.handle_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::CONTROL), &cfg);
        assert_eq!(ed.active, 1);

        send_keys(&mut ed, "gt", &cfg);
        assert_eq!(ed.active, 2);
        send_keys(&mut ed, "gT", &cfg);
        assert_eq!(ed.active, 1);
    }

    #[test]
    fn mouse_wheel_scrolls_viewport_and_keeps_cursor_moving_over_lines() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("long.txt");
        let content: String = (0..50).map(|i| format!("line {i}\n")).collect();
        fs::write(&file, content).unwrap();

        let mut ed = new_test_editor();
        ed.viewport_rows = 10;
        ed.open_file(file, None).unwrap();

        ed.scroll_viewport(3);
        let buf = ed.active_buffer().unwrap();
        assert_eq!(buf.scroll_y, 3);
        assert_eq!(buf.cursor.line, 3);

        let mut sy = buf.scroll_y;
        let mut sx = buf.scroll_x;
        ensure_cursor_visible(&buf.rope, buf.cursor, &mut sy, &mut sx, 10, 40, 4);
        assert_eq!(sy, 3);

        for _ in 0..25 {
            ed.scroll_viewport(3);
        }
        let buf = ed.active_buffer().unwrap();
        assert_eq!(buf.cursor.line, buf.rope.len_lines() - 1);
    }

    #[test]
    fn horizontal_scroll_reaches_line_end_and_survives_vertical_scroll() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("wide.rs");
        let long_line = "x".repeat(80);
        fs::write(&file, format!("short\n{long_line}\nanother\n")).unwrap();

        let cfg = ProjectConfig::default();
        let mut ed = new_test_editor();
        ed.viewport_rows = 5;
        ed.viewport_cols = 20;
        ed.open_file(file, None).unwrap();

        // Cursor is on line 0 ("short"), yet swiping right scrolls to reveal line 1's end.
        ed.scroll_viewport_x(4, cfg.tab_width);
        let buf = ed.active_buffer().unwrap();
        assert_eq!(buf.scroll_x, 4);
        assert!(buf.manual_scroll_x);

        // Clamps at 80 - 20 = 60.
        ed.scroll_viewport_x(200, cfg.tab_width);
        assert_eq!(ed.active_buffer().unwrap().scroll_x, 60);

        // Vertical scroll preserves manual horizontal scroll (diagonal touchpad swipe).
        ed.scroll_viewport(1);
        assert_eq!(ed.active_buffer().unwrap().scroll_x, 60);
        assert!(ed.active_buffer().unwrap().manual_scroll_x);

        // Clicking a cell on the scrolled long line maps through scroll_x and clears manual_scroll_x.
        ed.click_text_cell(1, 5, cfg.tab_width);
        let buf = ed.active_buffer().unwrap();
        assert_eq!(buf.cursor, Pos { line: 1, col: 65 });
        assert!(!buf.manual_scroll_x);

        // Swiping left all the way to 0 while cursor is at col 65 keeps manual_scroll_x active.
        ed.scroll_viewport_x(-100, cfg.tab_width);
        let buf = ed.active_buffer().unwrap();
        assert_eq!(buf.scroll_x, 0);
        assert!(buf.manual_scroll_x);

        // Moving the cursor via keyboard snaps the viewport back to the cursor.
        ed.handle_key(key(KeyCode::Char('l')), &cfg);
        let buf = ed.active_buffer().unwrap();
        assert!(!buf.manual_scroll_x);
        assert!(buf.scroll_x > 0);

        // Vim horizontal viewport keys (`zh`, `zl`, `zH`, `zL`) and Shift+Left/Right.
        ed.handle_key(key(KeyCode::Char('0')), &cfg);
        assert_eq!(ed.active_buffer().unwrap().scroll_x, 0);
        send_keys(&mut ed, "5zl", &cfg);
        assert_eq!(ed.active_buffer().unwrap().scroll_x, 5);
        send_keys(&mut ed, "2zh", &cfg);
        assert_eq!(ed.active_buffer().unwrap().scroll_x, 3);
        send_keys(&mut ed, "zL", &cfg);
        assert_eq!(ed.active_buffer().unwrap().scroll_x, 13);
        send_keys(&mut ed, "zH", &cfg);
        assert_eq!(ed.active_buffer().unwrap().scroll_x, 3);
        ed.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT), &cfg);
        assert_eq!(ed.active_buffer().unwrap().scroll_x, 7);
        ed.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT), &cfg);
        assert_eq!(ed.active_buffer().unwrap().scroll_x, 3);
    }

    #[test]
    fn mouse_drag_selects_visual_range_for_yank_and_ctrl_shift_copy_paste() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("sel.txt");
        fs::write(&file, "hello world\nsecond line\n").unwrap();

        let cfg = ProjectConfig::default();
        let mut ed = new_test_editor();
        ed.viewport_rows = 10;
        ed.viewport_cols = 40;
        ed.open_file(file, None).unwrap();

        // Click at (0, 6) -> 'w', drag to (0, 10) -> 'd' ("world").
        ed.click_text_cell(0, 6, cfg.tab_width);
        let anchor = ed.active_buffer().unwrap().cursor;
        ed.drag_select_text_cell(anchor, 0, 10, cfg.tab_width);
        assert_eq!(
            ed.mode,
            EditorMode::Visual {
                linewise: false,
                anchor: Pos { line: 0, col: 6 }
            }
        );

        // Ctrl+Shift+C copies selection into register and keeps Visual selection active.
        let act = ed.handle_key(
            KeyEvent::new(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ),
            &cfg,
        );
        assert!(matches!(act, EditorAction::Status(_)));
        assert_eq!(ed.register, "world");
        assert!(matches!(ed.mode, EditorMode::Visual { .. }));

        // Pressing `y` also yanks the drag selection and returns to Normal mode.
        ed.handle_key(key(KeyCode::Char('y')), &cfg);
        assert_eq!(ed.mode, EditorMode::Normal);
        assert_eq!(ed.register, "world");

        // Drag-select "hello" and replace via Ctrl+Shift+V (or bracketed paste).
        ed.click_text_cell(0, 0, cfg.tab_width);
        let a2 = ed.active_buffer().unwrap().cursor;
        ed.drag_select_text_cell(a2, 0, 4, cfg.tab_width);
        ed.handle_key(
            KeyEvent::new(
                KeyCode::Char('v'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ),
            &cfg,
        );
        assert_eq!(ed.mode, EditorMode::Normal);
        assert_eq!(
            ed.active_buffer().unwrap().rope.line(0).to_string(),
            "world world\n"
        );

        // Bracketed paste (`handle_paste`) also works directly in Normal mode.
        ed.click_text_cell(1, 0, cfg.tab_width);
        ed.handle_paste("PREFIX ", &cfg);
        assert_eq!(
            ed.active_buffer().unwrap().rope.line(1).to_string(),
            "PREFIX second line\n"
        );
    }

    #[test]
    fn composable_operators_motions_and_text_objects() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("code.rs");
        fs::write(&file, "let msg = \"hello world\";\nfn foo(a, b) {}\n").unwrap();

        let cfg = ProjectConfig::default();
        let mut ed = new_test_editor();
        ed.open_file(file, None).unwrap();

        // `ci"` replaces inside quotes cleanly.
        send_keys(&mut ed, "ci\"", &cfg);
        assert_eq!(ed.mode, EditorMode::Insert);
        send_keys(&mut ed, "hi", &cfg);
        ed.handle_key(key(KeyCode::Esc), &cfg);
        assert_eq!(
            ed.active_buffer().unwrap().rope.line(0).to_string(),
            "let msg = \"hi\";\n"
        );

        // One `u` undoes the entire `ci"` + typed text.
        send_keys(&mut ed, "u", &cfg);
        assert_eq!(
            ed.active_buffer().unwrap().rope.line(0).to_string(),
            "let msg = \"hello world\";\n"
        );

        // Move to line 2, jump to `(`, and delete inside parens `di(`.
        send_keys(&mut ed, "jf(di(", &cfg);
        assert_eq!(
            ed.active_buffer().unwrap().rope.line(1).to_string(),
            "fn foo() {}\n"
        );
        assert_eq!(ed.register, "a, b");

        // Indent and dedent line (`>>`, `<<`).
        send_keys(&mut ed, ">>", &cfg);
        assert_eq!(
            ed.active_buffer().unwrap().rope.line(1).to_string(),
            "    fn foo() {}\n"
        );
        send_keys(&mut ed, "<<", &cfg);
        assert_eq!(
            ed.active_buffer().unwrap().rope.line(1).to_string(),
            "fn foo() {}\n"
        );
    }

    #[test]
    fn visual_mode_yank_delete_and_search_work() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("sample.txt");
        fs::write(&file, "alpha beta gamma\nBeta delta alpha\n").unwrap();

        let cfg = ProjectConfig::default();
        let mut ed = new_test_editor();
        ed.open_file(file, None).unwrap();

        // Incremental smartcase search `/beta` matches both `beta` and `Beta`.
        send_keys(&mut ed, "/beta", &cfg);
        ed.handle_key(key(KeyCode::Enter), &cfg);
        assert_eq!(ed.search_matches.len(), 2);
        assert_eq!(ed.active_buffer().unwrap().cursor, Pos { line: 0, col: 6 });

        // `n` jumps to second match on line 1.
        send_keys(&mut ed, "n", &cfg);
        assert_eq!(ed.active_buffer().unwrap().cursor, Pos { line: 1, col: 0 });

        // `viw` selects `Beta` in Visual mode, `y` yanks it.
        send_keys(&mut ed, "viwy", &cfg);
        assert_eq!(ed.mode, EditorMode::Normal);
        assert_eq!(ed.register, "Beta");

        // Linewise visual `V` + `d` deletes line 1.
        send_keys(&mut ed, "Vd", &cfg);
        assert_eq!(
            ed.active_buffer().unwrap().rope.to_string(),
            "alpha beta gamma\n"
        );
    }
}
