pub mod lua_runtime;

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
            video_fps: 15,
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
}
