pub mod lua_runtime;

use std::collections::HashMap;
use std::path::PathBuf;

use ratatui::style::Color;

use crate::fs_entry::{FileKind, SortMode};

#[derive(Debug, Clone)]
pub struct PreviewConfig {
    pub max_lines: usize,
    pub max_bytes: usize,
    pub debounce_ms: u64,
    pub syntax_theme: String,
    pub video_autoplay: bool,
    pub video_fps: u32,
    pub video_max_width: u32,
}

impl Default for PreviewConfig {
    fn default() -> Self {
        Self {
            max_lines: 300,
            max_bytes: 256 * 1024,
            debounce_ms: 35,
            syntax_theme: "base16-ocean.dark".to_string(),
            video_autoplay: true,
            video_fps: 30,
            video_max_width: 1280,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ThemeConfig {
    pub bg: Option<Color>,
    pub fg: Color,
    pub muted: Color,
    pub accent: Color,
    pub border: Color,
    pub header_bg: Color,
    pub modal_bg: Color,
    pub selected_bg: Color,
    pub dir: Color,
    pub symlink: Color,
    pub image: Color,
    pub video: Color,
    pub audio: Color,
    pub archive: Color,
    pub pdf: Color,
    pub executable: Color,
    pub error: Color,
    pub success: Color,
    pub warning: Color,
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self {
            bg: None,
            fg: Color::White,
            muted: Color::DarkGray,
            accent: Color::Cyan,
            border: Color::Rgb(80, 95, 115),
            header_bg: Color::Rgb(24, 28, 36),
            modal_bg: Color::Rgb(22, 24, 30),
            selected_bg: Color::Rgb(42, 52, 68),
            dir: Color::LightBlue,
            symlink: Color::Cyan,
            image: Color::Magenta,
            video: Color::LightMagenta,
            audio: Color::LightCyan,
            archive: Color::Yellow,
            pdf: Color::LightRed,
            executable: Color::LightGreen,
            error: Color::LightRed,
            success: Color::LightGreen,
            warning: Color::Yellow,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirSizeMode {
    Auto,
    OnDemand,
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropAction {
    Ask,
    Copy,
    Move,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DragCommand {
    pub program: String,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneKind {
    Parent,
    List,
    Preview,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BorderStyle {
    Rounded,
    Plain,
    Thick,
    Double,
    Sides,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TitleAlignment {
    Left,
    Center,
    Right,
    Hidden,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListColumn {
    Mark,
    Icon,
    Name,
    Size,
    Perms,
    Mtime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListConfig {
    pub columns: Vec<ListColumn>,
    pub cursor: String,
    pub show_symlink_target: bool,
}

impl Default for ListConfig {
    fn default() -> Self {
        Self {
            columns: vec![
                ListColumn::Mark,
                ListColumn::Icon,
                ListColumn::Name,
                ListColumn::Size,
            ],
            cursor: String::new(),
            show_symlink_target: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IconConfig {
    pub dir: String,
    pub symlink: String,
    pub image: String,
    pub video: String,
    pub audio: String,
    pub archive: String,
    pub pdf: String,
    pub executable: String,
    pub binary: String,
    pub file: String,
}

impl Default for IconConfig {
    fn default() -> Self {
        Self {
            dir: "▸ ".to_string(),
            symlink: "@ ".to_string(),
            image: "~ ".to_string(),
            video: "▶ ".to_string(),
            audio: "♪ ".to_string(),
            archive: "# ".to_string(),
            pdf: "▤ ".to_string(),
            executable: "* ".to_string(),
            binary: "· ".to_string(),
            file: "  ".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiConfig {
    pub panes: Vec<PaneKind>,
    pub pane_ratios: Option<Vec<u16>>,
    pub pane_gap: u16,
    pub padding_x: u16,
    pub padding_y: u16,
    pub borders: BorderStyle,
    pub modal_borders: Option<BorderStyle>,
    pub titles: TitleAlignment,
    pub list: ListConfig,
    pub icons: IconConfig,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            panes: vec![PaneKind::List, PaneKind::Preview],
            pane_ratios: None,
            pane_gap: 0,
            padding_x: 0,
            padding_y: 0,
            borders: BorderStyle::Rounded,
            modal_borders: None,
            titles: TitleAlignment::Left,
            list: ListConfig::default(),
            icons: IconConfig::default(),
        }
    }
}

impl UiConfig {
    /// Returns the effective modal border style (inherits `borders`, falling back to
    /// `Rounded` when main panes are borderless or divider-only).
    pub fn effective_modal_borders(&self) -> BorderStyle {
        match self.modal_borders.unwrap_or(self.borders) {
            BorderStyle::None | BorderStyle::Sides => BorderStyle::Rounded,
            other => other,
        }
    }

    /// Computes normalized pane percentage weights matching `self.panes.len()`,
    /// falling back to `fallback_left_pct` for the default 2-pane layout.
    pub fn effective_pane_ratios(&self, fallback_left_pct: u16) -> Vec<u16> {
        let count = self.panes.len();
        if count == 0 {
            return Vec::new();
        }
        if count == 1 {
            return vec![100];
        }
        if let Some(ref ratios) = self.pane_ratios
            && ratios.len() == count
        {
            let sum: u32 = ratios.iter().map(|&r| u32::from(r.max(1))).sum();
            if sum > 0 {
                let mut out: Vec<u16> = ratios
                    .iter()
                    .map(|&r| ((u32::from(r.max(1)) * 100) / sum).max(5) as u16)
                    .collect();
                let cur_sum: u16 = out.iter().copied().sum();
                if let Some(last) = out.last_mut() {
                    if cur_sum < 100 {
                        *last = last.saturating_add(100 - cur_sum);
                    } else if cur_sum > 100 {
                        *last = last.saturating_sub(cur_sum - 100).max(5);
                    }
                }
                return out;
            }
        }
        match count {
            2 => {
                let left = fallback_left_pct.clamp(15, 85);
                vec![left, 100u16.saturating_sub(left)]
            }
            3 => vec![20, 35, 45],
            _ => {
                let each = (100 / count as u16).max(1);
                let mut out = vec![each; count];
                let rem = 100u16.saturating_sub(each * count as u16);
                if let Some(last) = out.last_mut() {
                    *last += rem;
                }
                out
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarPosition {
    Top,
    Bottom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BarSlotId {
    HeaderLeft,
    HeaderCenter,
    HeaderRight,
    StatusLeft,
    StatusCenter,
    StatusRight,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SemanticColor {
    Bg,
    Fg,
    Muted,
    Accent,
    Border,
    HeaderBg,
    ModalBg,
    SelectedBg,
    Dir,
    Symlink,
    Image,
    Video,
    Audio,
    Archive,
    Pdf,
    Executable,
    Error,
    Success,
    Warning,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeColorRef {
    Fixed(Color),
    Semantic(SemanticColor),
}

impl ThemeColorRef {
    pub fn resolve(self, theme: &ThemeConfig) -> Color {
        match self {
            Self::Fixed(c) => c,
            Self::Semantic(s) => match s {
                SemanticColor::Bg => theme.bg.unwrap_or(Color::Reset),
                SemanticColor::Fg => theme.fg,
                SemanticColor::Muted => theme.muted,
                SemanticColor::Accent => theme.accent,
                SemanticColor::Border => theme.border,
                SemanticColor::HeaderBg => theme.header_bg,
                SemanticColor::ModalBg => theme.modal_bg,
                SemanticColor::SelectedBg => theme.selected_bg,
                SemanticColor::Dir => theme.dir,
                SemanticColor::Symlink => theme.symlink,
                SemanticColor::Image => theme.image,
                SemanticColor::Video => theme.video,
                SemanticColor::Audio => theme.audio,
                SemanticColor::Archive => theme.archive,
                SemanticColor::Pdf => theme.pdf,
                SemanticColor::Executable => theme.executable,
                SemanticColor::Error => theme.error,
                SemanticColor::Success => theme.success,
                SemanticColor::Warning => theme.warning,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StyledSegment {
    pub text: String,
    pub fg: Option<ThemeColorRef>,
    pub bg: Option<ThemeColorRef>,
    pub bold: bool,
    pub italic: bool,
    pub dim: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyntaxColorConfig {
    pub fg: Option<ThemeColorRef>,
    pub comment: Option<ThemeColorRef>,
    pub keyword: Option<ThemeColorRef>,
    pub string: Option<ThemeColorRef>,
    pub number: Option<ThemeColorRef>,
    pub constant: Option<ThemeColorRef>,
    pub func: Option<ThemeColorRef>,
    pub type_name: Option<ThemeColorRef>,
    pub variable: Option<ThemeColorRef>,
    pub operator: Option<ThemeColorRef>,
    pub property: Option<ThemeColorRef>,
    pub macro_name: Option<ThemeColorRef>,
    pub punctuation: Option<ThemeColorRef>,
}

impl SyntaxColorConfig {
    pub fn is_empty(&self) -> bool {
        self.fg.is_none()
            && self.comment.is_none()
            && self.keyword.is_none()
            && self.string.is_none()
            && self.number.is_none()
            && self.constant.is_none()
            && self.func.is_none()
            && self.type_name.is_none()
            && self.variable.is_none()
            && self.operator.is_none()
            && self.property.is_none()
            && self.macro_name.is_none()
            && self.punctuation.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspServerConfig {
    pub cmd: Vec<String>,
    pub extensions: Vec<String>,
    pub root_markers: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarSide {
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineNumberMode {
    Off,
    Absolute,
    Relative,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectConfig {
    pub sidebar: SidebarSide,
    pub sidebar_ratio: u16,
    pub show_sidebar: bool,
    pub open_on_enter: bool,
    pub line_numbers: LineNumberMode,
    pub tab_width: usize,
    pub expand_tabs: bool,
}

impl Default for ProjectConfig {
    fn default() -> Self {
        Self {
            sidebar: SidebarSide::Left,
            sidebar_ratio: 25,
            show_sidebar: true,
            open_on_enter: true,
            line_numbers: LineNumberMode::Relative,
            tab_width: 4,
            expand_tabs: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SshEditMode {
    Local,
    Remote,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshConfig {
    pub hosts: Vec<String>,
    pub max_preview_bytes: u64,
    pub video_autoplay: bool,
    pub edit_mode: SshEditMode,
    pub control_persist: u64,
}

impl Default for SshConfig {
    fn default() -> Self {
        Self {
            hosts: Vec::new(),
            max_preview_bytes: 20 * 1024 * 1024,
            video_autoplay: false,
            edit_mode: SshEditMode::Local,
            control_persist: 60,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarWidget {
    Cwd,
    CwdFull,
    Remote,
    Filter,
    Clipboard,
    Hidden,
    Sort,
    Status,
    Perms,
    Size,
    Mtime,
    Marked,
    Index,
    Count,
    Hints,
    Name,
    Kind,
    SymlinkTarget,
    Space,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BarItem {
    Widget(BarWidget),
    Segment(StyledSegment),
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum BarSlot {
    #[default]
    Default,
    Empty,
    Items(Vec<BarItem>),
    LuaFn(BarSlotId),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BarConfig {
    pub show: bool,
    pub position: BarPosition,
    pub bg: Option<ThemeColorRef>,
    pub fg: Option<ThemeColorRef>,
    pub separator: String,
    pub left: BarSlot,
    pub center: BarSlot,
    pub right: BarSlot,
}

impl BarConfig {
    pub fn default_header() -> Self {
        Self {
            show: true,
            position: BarPosition::Top,
            bg: None,
            fg: None,
            separator: " ".to_string(),
            left: BarSlot::Default,
            center: BarSlot::Empty,
            right: BarSlot::Default,
        }
    }

    pub fn default_status() -> Self {
        Self {
            show: true,
            position: BarPosition::Bottom,
            bg: None,
            fg: None,
            separator: " ".to_string(),
            left: BarSlot::Default,
            center: BarSlot::Empty,
            right: BarSlot::Default,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub show_hidden: bool,
    pub sort_mode: SortMode,
    pub dir_size: DirSizeMode,
    pub trash: bool,
    pub drop_action: DropAction,
    pub drag_cmd: Option<DragCommand>,
    pub pane_ratio: u16,
    /// Ask the terminal for the mouse: the wheel scrolls the list or the
    /// preview, whichever it is over. Off leaves the terminal's own text
    /// selection alone. Read at startup.
    pub mouse: bool,
    pub editor: Option<String>,
    pub opener: Option<String>,
    pub preview: PreviewConfig,
    pub theme: ThemeConfig,
    pub ui: UiConfig,
    pub header: BarConfig,
    pub status: BarConfig,
    pub ssh: SshConfig,
    pub project: ProjectConfig,
    pub syntax: SyntaxColorConfig,
    pub lsp: HashMap<String, LspServerConfig>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            show_hidden: false,
            sort_mode: SortMode::Name,
            dir_size: DirSizeMode::Auto,
            trash: true,
            drop_action: DropAction::Ask,
            drag_cmd: None,
            pane_ratio: 45,
            mouse: true,
            editor: None,
            opener: None,
            preview: PreviewConfig::default(),
            theme: ThemeConfig::default(),
            ui: UiConfig::default(),
            header: BarConfig::default_header(),
            status: BarConfig::default_status(),
            ssh: SshConfig::default(),
            project: ProjectConfig::default(),
            syntax: SyntaxColorConfig::default(),
            lsp: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct CliOverrides {
    pub config_path: Option<PathBuf>,
    pub noplugin: bool,
    pub clean: bool,
    pub show_hidden: Option<bool>,
    pub sort_mode: Option<SortMode>,
}

impl Config {
    pub fn apply_cli_overrides(&mut self, cli: &CliOverrides) {
        if let Some(show_hidden) = cli.show_hidden {
            self.show_hidden = show_hidden;
        }
        if let Some(sort_mode) = cli.sort_mode {
            self.sort_mode = sort_mode;
        }
    }

    /// Swaps only theme and safe runtime settings on hot-reload without disturbing
    /// in-session user toggles (`show_hidden`, `sort_mode`) or registered keys/hooks.
    pub fn apply_safe_reload(&mut self, fresh: Config) {
        self.theme = fresh.theme;
        self.pane_ratio = fresh.pane_ratio;
        self.trash = fresh.trash;
        self.dir_size = fresh.dir_size;
        self.drop_action = fresh.drop_action;
        self.drag_cmd = fresh.drag_cmd;
        self.editor = fresh.editor;
        self.opener = fresh.opener;
        self.preview = fresh.preview;
        self.ui = fresh.ui;
        self.header = fresh.header;
        self.status = fresh.status;
        self.ssh = fresh.ssh;
        self.project = fresh.project;
        self.syntax = fresh.syntax;
        self.lsp = fresh.lsp;
    }
}

pub fn parse_drop_action(raw: &str) -> Option<DropAction> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "ask" | "prompt" => Some(DropAction::Ask),
        "copy" => Some(DropAction::Copy),
        "move" => Some(DropAction::Move),
        _ => None,
    }
}

pub fn parse_dir_size_mode(raw: &str) -> Option<DirSizeMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => Some(DirSizeMode::Auto),
        "on_demand" | "on-demand" | "manual" => Some(DirSizeMode::OnDemand),
        "off" | "none" | "false" => Some(DirSizeMode::Off),
        _ => None,
    }
}

pub fn parse_sort_mode(raw: &str) -> Option<SortMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "name" => Some(SortMode::Name),
        "size" => Some(SortMode::Size),
        "mtime" | "modified" => Some(SortMode::Modified),
        "ext" | "extension" => Some(SortMode::Extension),
        _ => None,
    }
}

pub fn parse_pane_kind(raw: &str) -> Option<PaneKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "parent" => Some(PaneKind::Parent),
        "list" | "files" | "current" => Some(PaneKind::List),
        "preview" => Some(PaneKind::Preview),
        _ => None,
    }
}

pub fn parse_border_style(raw: &str) -> Option<BorderStyle> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "rounded" | "round" => Some(BorderStyle::Rounded),
        "plain" | "single" | "sharp" => Some(BorderStyle::Plain),
        "thick" | "heavy" => Some(BorderStyle::Thick),
        "double" => Some(BorderStyle::Double),
        "sides" | "divider" | "vertical" => Some(BorderStyle::Sides),
        "none" | "off" | "borderless" => Some(BorderStyle::None),
        _ => None,
    }
}

pub fn parse_title_alignment(raw: &str) -> Option<TitleAlignment> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "left" => Some(TitleAlignment::Left),
        "center" | "centre" => Some(TitleAlignment::Center),
        "right" => Some(TitleAlignment::Right),
        "none" | "off" | "hidden" | "false" => Some(TitleAlignment::Hidden),
        _ => None,
    }
}

pub fn parse_list_column(raw: &str) -> Option<ListColumn> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "mark" | "marks" | "badge" => Some(ListColumn::Mark),
        "icon" | "glyph" => Some(ListColumn::Icon),
        "name" | "filename" => Some(ListColumn::Name),
        "size" => Some(ListColumn::Size),
        "perms" | "permissions" | "mode" => Some(ListColumn::Perms),
        "mtime" | "modified" | "date" => Some(ListColumn::Mtime),
        _ => None,
    }
}

pub fn parse_bar_position(raw: &str) -> Option<BarPosition> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "top" => Some(BarPosition::Top),
        "bottom" => Some(BarPosition::Bottom),
        _ => None,
    }
}

pub fn parse_ssh_edit_mode(raw: &str) -> Option<SshEditMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "local" => Some(SshEditMode::Local),
        "remote" => Some(SshEditMode::Remote),
        _ => None,
    }
}

pub fn parse_sidebar_side(raw: &str) -> Option<SidebarSide> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "left" => Some(SidebarSide::Left),
        "right" => Some(SidebarSide::Right),
        _ => None,
    }
}

pub fn parse_line_number_mode(raw: &str) -> Option<LineNumberMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" | "none" | "false" => Some(LineNumberMode::Off),
        "absolute" | "abs" | "on" | "true" => Some(LineNumberMode::Absolute),
        "relative" | "rel" => Some(LineNumberMode::Relative),
        _ => None,
    }
}

pub fn parse_bar_widget(raw: &str) -> Option<BarWidget> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "cwd" => Some(BarWidget::Cwd),
        "cwd_full" | "full_cwd" => Some(BarWidget::CwdFull),
        "remote" | "ssh" => Some(BarWidget::Remote),
        "filter" => Some(BarWidget::Filter),
        "clipboard" | "clip" => Some(BarWidget::Clipboard),
        "hidden" => Some(BarWidget::Hidden),
        "sort" => Some(BarWidget::Sort),
        "status" => Some(BarWidget::Status),
        "perms" | "permissions" => Some(BarWidget::Perms),
        "size" => Some(BarWidget::Size),
        "mtime" | "modified" => Some(BarWidget::Mtime),
        "marked" => Some(BarWidget::Marked),
        "index" | "pos" | "position" => Some(BarWidget::Index),
        "count" => Some(BarWidget::Count),
        "hints" | "help" => Some(BarWidget::Hints),
        "name" => Some(BarWidget::Name),
        "kind" | "type" => Some(BarWidget::Kind),
        "symlink" | "symlink_target" => Some(BarWidget::SymlinkTarget),
        "space" | "spacer" => Some(BarWidget::Space),
        _ => None,
    }
}

pub fn parse_semantic_color(raw: &str) -> Option<SemanticColor> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "bg" | "background" => Some(SemanticColor::Bg),
        "fg" | "foreground" => Some(SemanticColor::Fg),
        "muted" => Some(SemanticColor::Muted),
        "accent" => Some(SemanticColor::Accent),
        "border" => Some(SemanticColor::Border),
        "header_bg" | "bar_bg" | "surface" => Some(SemanticColor::HeaderBg),
        "modal_bg" => Some(SemanticColor::ModalBg),
        "selected_bg" | "selection" => Some(SemanticColor::SelectedBg),
        "dir" => Some(SemanticColor::Dir),
        "symlink" => Some(SemanticColor::Symlink),
        "image" => Some(SemanticColor::Image),
        "video" => Some(SemanticColor::Video),
        "audio" => Some(SemanticColor::Audio),
        "archive" => Some(SemanticColor::Archive),
        "pdf" => Some(SemanticColor::Pdf),
        "executable" | "exec" => Some(SemanticColor::Executable),
        "error" => Some(SemanticColor::Error),
        "success" => Some(SemanticColor::Success),
        "warning" => Some(SemanticColor::Warning),
        _ => None,
    }
}

pub fn parse_theme_color_ref(raw: &str) -> Option<ThemeColorRef> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("none") || trimmed.eq_ignore_ascii_case("reset") {
        return Some(ThemeColorRef::Fixed(Color::Reset));
    }
    if let Some(sem) = parse_semantic_color(trimmed) {
        return Some(ThemeColorRef::Semantic(sem));
    }
    parse_color(trimmed).map(ThemeColorRef::Fixed)
}

pub fn color_to_lua_string(color: Color) -> String {
    match color {
        Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
        Color::Black => "black".to_string(),
        Color::Red => "red".to_string(),
        Color::Green => "green".to_string(),
        Color::Yellow => "yellow".to_string(),
        Color::Blue => "blue".to_string(),
        Color::Magenta => "magenta".to_string(),
        Color::Cyan => "cyan".to_string(),
        Color::Gray => "gray".to_string(),
        Color::DarkGray => "dark_gray".to_string(),
        Color::LightRed => "light_red".to_string(),
        Color::LightGreen => "light_green".to_string(),
        Color::LightYellow => "light_yellow".to_string(),
        Color::LightBlue => "light_blue".to_string(),
        Color::LightMagenta => "light_magenta".to_string(),
        Color::LightCyan => "light_cyan".to_string(),
        Color::White => "white".to_string(),
        Color::Reset | Color::Indexed(_) => "none".to_string(),
    }
}

pub fn parse_color(raw: &str) -> Option<Color> {
    let s = raw.trim();
    if let Some(hex) = s.strip_prefix('#')
        && hex.len() == 6
    {
        let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
        let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
        let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
        return Some(Color::Rgb(r, g, b));
    }

    match s.to_ascii_lowercase().as_str() {
        "black" => Some(Color::Black),
        "red" => Some(Color::Red),
        "green" => Some(Color::Green),
        "yellow" => Some(Color::Yellow),
        "blue" => Some(Color::Blue),
        "magenta" => Some(Color::Magenta),
        "cyan" => Some(Color::Cyan),
        "gray" | "grey" => Some(Color::Gray),
        "dark_gray" | "darkgray" | "dark_grey" => Some(Color::DarkGray),
        "light_red" | "lightred" => Some(Color::LightRed),
        "light_green" | "lightgreen" => Some(Color::LightGreen),
        "light_yellow" | "lightyellow" => Some(Color::LightYellow),
        "light_blue" | "lightblue" => Some(Color::LightBlue),
        "light_magenta" | "lightmagenta" => Some(Color::LightMagenta),
        "light_cyan" | "lightcyan" => Some(Color::LightCyan),
        "white" => Some(Color::White),
        _ => None,
    }
}

pub fn executable_on_path(name: &str) -> bool {
    if name.contains('/') {
        return std::path::Path::new(name).is_file();
    }
    let Ok(path_var) = std::env::var("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        if dir.join(name).is_file() {
            return true;
        }
    }
    false
}

pub fn resolve_default_editor(configured: Option<&str>) -> String {
    if let Some(ed) = configured.map(str::trim).filter(|s| !s.is_empty()) {
        return ed.to_string();
    }
    for var in ["VISUAL", "EDITOR"] {
        if let Ok(val) = std::env::var(var) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    for candidate in ["nvim", "vim", "vi"] {
        if executable_on_path(candidate) {
            return candidate.to_string();
        }
    }
    "vi".to_string()
}

pub fn resolve_default_opener(
    configured: Option<&str>,
    kind: FileKind,
    path: &std::path::Path,
) -> std::result::Result<(String, Vec<String>), String> {
    let path_str = path.to_string_lossy().into_owned();

    if let Some(op) = configured.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok((op.to_string(), vec![path_str]));
    }

    // 1. Prefer desktop openers when available on PATH or standard system paths.
    if cfg!(target_os = "macos") && executable_on_path("open") {
        return Ok(("open".to_string(), vec![path_str]));
    }
    for candidate in ["xdg-open", "/usr/bin/xdg-open"] {
        if executable_on_path(candidate) {
            return Ok((candidate.to_string(), vec![path_str]));
        }
    }
    for candidate in ["gio", "/usr/bin/gio"] {
        if executable_on_path(candidate) {
            return Ok((candidate.to_string(), vec!["open".to_string(), path_str]));
        }
    }
    for candidate in ["kde-open", "wslview"] {
        if executable_on_path(candidate) {
            return Ok((candidate.to_string(), vec![path_str]));
        }
    }

    // 2. Fall back to installed kind-specific viewers/players.
    let kind_candidates: &[(&str, &[&str])] = match kind {
        FileKind::Video => &[
            ("mpv", &[]),
            ("vlc", &[]),
            ("celluloid", &[]),
            ("totem", &[]),
            ("ffplay", &["-autoexit"]),
        ],
        FileKind::Image => &[
            ("imv", &[]),
            ("swayimg", &[]),
            ("nsxiv", &[]),
            ("sxiv", &[]),
            ("feh", &[]),
            ("loupe", &[]),
            ("eog", &[]),
            ("gwenview", &[]),
            ("ristretto", &[]),
            ("ffplay", &[]),
        ],
        FileKind::Audio => &[("mpv", &[]), ("vlc", &[]), ("ffplay", &["-autoexit"])],
        FileKind::Pdf => &[
            ("zathura", &[]),
            ("evince", &[]),
            ("okular", &[]),
            ("mupdf", &[]),
            ("qpdfview", &[]),
        ],
        _ => &[],
    };

    for (prog, extra_args) in kind_candidates {
        if executable_on_path(prog) {
            let mut args: Vec<String> = extra_args.iter().map(|s| (*s).to_string()).collect();
            args.push(path_str);
            return Ok(((*prog).to_string(), args));
        }
    }

    Err(format!(
        "No opener found for {} — install xdg-utils or set fex.openers in init.lua",
        kind.label()
    ))
}

pub fn default_config_root() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return Some(PathBuf::from(xdg).join("fex"));
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        return Some(PathBuf::from(home).join(".config").join("fex"));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hex_and_named_colors() {
        assert_eq!(parse_color("#89b4fa"), Some(Color::Rgb(0x89, 0xb4, 0xfa)));
        assert_eq!(parse_color("cyan"), Some(Color::Cyan));
        assert_eq!(parse_color("light_green"), Some(Color::LightGreen));
        assert_eq!(parse_color("not-a-color"), None);
    }

    #[test]
    fn parses_sort_modes() {
        assert_eq!(parse_sort_mode("name"), Some(SortMode::Name));
        assert_eq!(parse_sort_mode("mtime"), Some(SortMode::Modified));
        assert_eq!(parse_sort_mode("ext"), Some(SortMode::Extension));
        assert_eq!(parse_sort_mode("unknown"), None);
    }

    #[test]
    fn parses_ui_and_bar_enums_and_ratios() {
        assert_eq!(parse_pane_kind("parent"), Some(PaneKind::Parent));
        assert_eq!(parse_pane_kind("files"), Some(PaneKind::List));
        assert_eq!(parse_pane_kind("preview"), Some(PaneKind::Preview));
        assert_eq!(parse_border_style("sides"), Some(BorderStyle::Sides));
        assert_eq!(parse_border_style("borderless"), Some(BorderStyle::None));
        assert_eq!(
            parse_title_alignment("center"),
            Some(TitleAlignment::Center)
        );
        assert_eq!(parse_list_column("perms"), Some(ListColumn::Perms));
        assert_eq!(parse_bar_position("top"), Some(BarPosition::Top));
        assert_eq!(parse_bar_widget("cwd"), Some(BarWidget::Cwd));
        assert_eq!(parse_bar_widget("hints"), Some(BarWidget::Hints));

        let theme = ThemeConfig {
            accent: Color::Rgb(0x7a, 0xa2, 0xf7),
            ..Default::default()
        };
        assert_eq!(
            parse_theme_color_ref("accent").unwrap().resolve(&theme),
            Color::Rgb(0x7a, 0xa2, 0xf7)
        );
        assert_eq!(
            parse_theme_color_ref("#1a1b26").unwrap().resolve(&theme),
            Color::Rgb(0x1a, 0x1b, 0x26)
        );
        assert_eq!(color_to_lua_string(theme.accent), "#7aa2f7");

        let mut ui = UiConfig::default();
        assert_eq!(ui.effective_pane_ratios(45), vec![45, 55]);
        ui.panes = vec![PaneKind::Parent, PaneKind::List, PaneKind::Preview];
        assert_eq!(ui.effective_pane_ratios(45), vec![20, 35, 45]);
        ui.pane_ratios = Some(vec![1, 2, 2]);
        assert_eq!(ui.effective_pane_ratios(45), vec![20, 40, 40]);
    }
}
