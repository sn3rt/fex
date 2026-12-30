use std::cell::RefCell;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::{Context, Result, anyhow};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use mlua::chunk::ChunkMode;
use mlua::{Function, Lua, Table, Value};

use crate::config::{
    BarConfig, BarItem, BarSlot, BarSlotId, CliOverrides, Config, DragCommand, IconConfig,
    ListConfig, LspServerConfig, PreviewConfig, ProjectConfig, SshConfig, StyledSegment,
    SyntaxColorConfig, ThemeConfig, TitleAlignment, UiConfig, color_to_lua_string,
    default_config_root, executable_on_path, parse_bar_position, parse_bar_widget,
    parse_border_style, parse_color, parse_dir_size_mode, parse_drop_action,
    parse_line_number_mode, parse_list_column, parse_pane_kind, parse_sidebar_side,
    parse_sort_mode, parse_ssh_edit_mode, parse_theme_color_ref, parse_title_alignment,
};
use crate::fs_entry::{FileEntry, FileKind, format_permissions, format_time};
use crate::input::Action;
use crate::ops::TransferProgress;

#[derive(Debug, Clone)]
pub enum LuaHostCommand {
    Cd(PathBuf),
    Notify(String),
    NotifyError(String),
    Action(Action),
    OpenBuffer(PathBuf),
    ToggleProjectMode,
    SaveBuffer(Option<PathBuf>),
    CloseBuffer(bool),
    EditorCommand(String),
    FocusSidebar,
    FocusEditor,
    Quit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorKeyHookOutcome {
    Pass,
    Handled,
    NamedAction(String),
    EditorCmd(String),
}

pub struct EditorBufferInfo<'a> {
    pub name: String,
    pub path: Option<&'a Path>,
    pub remote_path: Option<&'a Path>,
    pub dirty: bool,
    pub line: usize,
    pub col: usize,
    pub lines: usize,
    pub syntax: &'a str,
}

impl<'a> EditorBufferInfo<'a> {
    pub fn from_buffer(buf: &'a crate::editor::Buffer) -> Self {
        Self {
            name: buf.display_name(),
            path: buf.path.as_deref(),
            remote_path: buf.remote.as_ref().map(|r| r.remote_path.as_path()),
            dirty: buf.dirty,
            line: buf.cursor.line + 1,
            col: buf.cursor.col + 1,
            lines: buf.line_count(),
            syntax: buf.syntax_name(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyHookOutcome {
    Pass,
    Handled,
    Action(Action),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenHookOutcome {
    Pass,
    Handled,
    Command {
        program: String,
        args: Vec<String>,
        terminal: bool,
    },
}

pub struct BarContext<'a> {
    pub cwd: &'a Path,
    pub cwd_short: String,
    pub remote_host: Option<&'a str>,
    pub remote_target: Option<String>,
    pub filter: Option<&'a str>,
    pub show_hidden: bool,
    pub sort_label: &'a str,
    pub count: usize,
    pub total_count: usize,
    pub index: Option<usize>,
    pub marked_count: usize,
    pub busy: bool,
    pub transfer: Option<&'a TransferProgress>,
    pub clipboard_mode: Option<&'static str>,
    pub clipboard_count: usize,
    pub status_text: Option<&'a str>,
    pub status_is_error: bool,
    pub selected: Option<&'a FileEntry>,
    pub theme: &'a ThemeConfig,
    pub workspace: &'a str,
    pub editor_mode: Option<&'a str>,
    pub active_buffer_name: Option<String>,
    pub active_buffer_dirty: bool,
    pub active_buffer_line: Option<usize>,
    pub active_buffer_col: Option<usize>,
    pub active_buffer_lines: Option<usize>,
    pub active_buffer_syntax: Option<&'a str>,
}

/// Evaluates user-defined Lua bar functions (`fex.header.*` / `fex.status.*`)
/// inside `pcall`. Cloned from the active or freshly hot-reloaded Lua VM so bar
/// functions hot-reload safely without touching live `keys`, `openers`, or `on.*` hooks.
#[derive(Clone)]
pub struct BarEvaluator {
    lua: Lua,
}

impl BarEvaluator {
    pub fn eval_slot(
        &self,
        slot: BarSlotId,
        ctx: &BarContext<'_>,
    ) -> std::result::Result<Vec<StyledSegment>, String> {
        let (bar_key, slot_key) = match slot {
            BarSlotId::HeaderLeft => ("header", "left"),
            BarSlotId::HeaderCenter => ("header", "center"),
            BarSlotId::HeaderRight => ("header", "right"),
            BarSlotId::StatusLeft => ("status", "left"),
            BarSlotId::StatusCenter => ("status", "center"),
            BarSlotId::StatusRight => ("status", "right"),
        };

        let package: Table = self
            .lua
            .globals()
            .get("package")
            .map_err(|e| format!("bar lua error: {e}"))?;
        let loaded: Table = package
            .get("loaded")
            .map_err(|e| format!("bar lua error: {e}"))?;
        let fex: Table = loaded
            .get("fex")
            .map_err(|e| format!("bar lua error: {e}"))?;
        let bar_tbl: Table = fex
            .get(bar_key)
            .map_err(|e| format!("bar lua error: {e}"))?;
        let Value::Function(func) = bar_tbl
            .get::<Value>(slot_key)
            .map_err(|e| format!("bar lua error: {e}"))?
        else {
            return Ok(Vec::new());
        };

        let ctx_tbl =
            build_bar_context_table(&self.lua, ctx).map_err(|e| format!("bar ctx error: {e}"))?;
        let ret: Value = func
            .call(ctx_tbl)
            .map_err(|e| format!("fex.{bar_key}.{slot_key}: {e}"))?;

        parse_bar_fn_return(ret)
    }
}

pub struct LuaRuntime {
    lua: Lua,
    pending_commands: Rc<RefCell<Vec<LuaHostCommand>>>,
    loaded_plugins: HashSet<PathBuf>,
    pub startup_warnings: Vec<String>,
}

impl LuaRuntime {
    pub fn load(cli: &CliOverrides) -> Result<(Self, Config)> {
        let lua = Lua::new();
        let pending_commands = Rc::new(RefCell::new(Vec::new()));

        let mut runtime = Self {
            lua,
            pending_commands,
            loaded_plugins: HashSet::new(),
            startup_warnings: Vec::new(),
        };

        let user_root = resolve_user_root(cli);
        runtime.init_fex_module(user_root.as_deref())?;

        let mut config = Config::default();

        if !cli.clean {
            let init_path = resolve_init_path(cli, user_root.as_deref());
            if let Some(ref path) = init_path {
                if path.exists() {
                    runtime.exec_init_file(path)?;
                } else if cli.config_path.is_some() {
                    return Err(anyhow!("config file not found: {}", path.display()));
                }
            }

            if !cli.noplugin {
                runtime.load_runtimepath_plugins()?;
            }

            runtime.read_settings(&mut config)?;
        }

        config.apply_cli_overrides(cli);
        Ok((runtime, config))
    }

    pub fn bar_evaluator(&self) -> BarEvaluator {
        BarEvaluator {
            lua: self.lua.clone(),
        }
    }

    /// Evaluates the Lua config in a fresh, isolated VM so `require("palette")` and
    /// other modules always load the latest files from disk, returning the parsed
    /// `Config`, a fresh `BarEvaluator`, non-fatal warnings, and updated watch directories.
    /// The live session's registered keys, openers, and `on.*` hooks are never touched.
    pub fn reload_safe_settings(
        cli: &CliOverrides,
    ) -> Result<(Config, BarEvaluator, Vec<String>, Vec<PathBuf>)> {
        let (temp_runtime, config) = Self::load(cli)?;
        let watch_dirs = temp_runtime.config_watch_dirs(cli);
        let warnings = temp_runtime.startup_warnings.clone();
        let bar_eval = temp_runtime.bar_evaluator();
        Ok((config, bar_eval, warnings, watch_dirs))
    }

    /// Computes the real parent directories to watch for config/palette hot-reload.
    /// Always returns directories (never individual files) and follows symlinks on
    /// config files/directories so atomic `mv` replacements at the real target location
    /// keep firing events.
    pub fn config_watch_dirs(&self, cli: &CliOverrides) -> Vec<PathBuf> {
        if cli.clean {
            return Vec::new();
        }
        let mut dirs: Vec<PathBuf> = Vec::new();

        if let Some(user_root) = resolve_user_root(cli) {
            collect_real_watch_dirs(&user_root, &mut dirs);
        }
        if let Some(ref explicit) = cli.config_path {
            collect_file_real_parent(explicit, &mut dirs);
        }
        if let Ok(rtp) = self.current_runtimepath() {
            for root in rtp {
                // Watch user-writable runtimepath roots (skip system /etc/xdg/fex if absent).
                if root.is_dir() {
                    collect_real_watch_dirs(&root, &mut dirs);
                }
            }
        }

        dirs
    }

    fn init_fex_module(&self, user_root: Option<&Path>) -> Result<()> {
        let fex = self.lua.create_table()?;
        let keys = self.lua.create_table()?;
        let openers = self.lua.create_table()?;
        let on = self.lua.create_table()?;
        let handlers = self.lua.create_table()?;

        for event_name in [
            "cd",
            "select",
            "open",
            "key",
            "mode_change",
            "editor_key",
            "buf_open",
            "buf_save",
        ] {
            let list = self.lua.create_table()?;
            handlers.set(event_name, list.clone())?;

            let registrar = self
                .lua
                .create_function(move |_, func: Function| {
                    let next_idx = list.raw_len() + 1;
                    list.raw_set(next_idx, func)?;
                    Ok(())
                })
                .context("failed to create event registrar")?;
            on.set(event_name, registrar)?;
        }

        on.set("_handlers", handlers)?;
        fex.set("on", on)?;
        fex.set("keys", keys)?;
        let editor_keys = self.lua.create_table()?;
        editor_keys.set("normal", self.lua.create_table()?)?;
        editor_keys.set("insert", self.lua.create_table()?)?;
        editor_keys.set("visual", self.lua.create_table()?)?;
        fex.set("editor_keys", editor_keys)?;
        fex.set("openers", openers)?;
        fex.set("preview", self.lua.create_table()?)?;
        fex.set("theme", self.lua.create_table()?)?;
        fex.set("ui", self.lua.create_table()?)?;
        fex.set("header", self.lua.create_table()?)?;
        fex.set("status", self.lua.create_table()?)?;
        fex.set("ssh", self.lua.create_table()?)?;
        fex.set("project", self.lua.create_table()?)?;
        fex.set("syntax", self.lua.create_table()?)?;
        fex.set("lsp", self.lua.create_table()?)?;

        // Host commands that Lua callbacks can invoke to drive fex.
        let cmds_cd = Rc::clone(&self.pending_commands);
        fex.set(
            "cd",
            self.lua.create_function(move |_, path: String| {
                cmds_cd
                    .borrow_mut()
                    .push(LuaHostCommand::Cd(expand_tilde(&path)));
                Ok(())
            })?,
        )?;

        let cmds_notify = Rc::clone(&self.pending_commands);
        fex.set(
            "notify",
            self.lua.create_function(move |_, msg: String| {
                cmds_notify.borrow_mut().push(LuaHostCommand::Notify(msg));
                Ok(())
            })?,
        )?;

        let cmds_err = Rc::clone(&self.pending_commands);
        fex.set(
            "notify_error",
            self.lua.create_function(move |_, msg: String| {
                cmds_err.borrow_mut().push(LuaHostCommand::NotifyError(msg));
                Ok(())
            })?,
        )?;

        let cmds_action = Rc::clone(&self.pending_commands);
        fex.set(
            "action",
            self.lua.create_function(move |_, name: String| {
                let Some(act) = parse_action_name(&name) else {
                    return Err(mlua::Error::RuntimeError(format!(
                        "unknown fex action: '{name}'"
                    )));
                };
                cmds_action.borrow_mut().push(LuaHostCommand::Action(act));
                Ok(())
            })?,
        )?;

        let cmds_quit = Rc::clone(&self.pending_commands);
        fex.set(
            "quit",
            self.lua.create_function(move |_, ()| {
                cmds_quit.borrow_mut().push(LuaHostCommand::Quit);
                Ok(())
            })?,
        )?;

        let cmds_open_buf = Rc::clone(&self.pending_commands);
        fex.set(
            "open_buffer",
            self.lua.create_function(move |_, path: String| {
                cmds_open_buf
                    .borrow_mut()
                    .push(LuaHostCommand::OpenBuffer(expand_tilde(&path)));
                Ok(())
            })?,
        )?;

        let cmds_toggle_proj = Rc::clone(&self.pending_commands);
        fex.set(
            "toggle_project_mode",
            self.lua.create_function(move |_, ()| {
                cmds_toggle_proj
                    .borrow_mut()
                    .push(LuaHostCommand::ToggleProjectMode);
                Ok(())
            })?,
        )?;

        let cmds_save = Rc::clone(&self.pending_commands);
        fex.set(
            "save_buffer",
            self.lua.create_function(move |_, path: Option<String>| {
                cmds_save
                    .borrow_mut()
                    .push(LuaHostCommand::SaveBuffer(path.map(|p| expand_tilde(&p))));
                Ok(())
            })?,
        )?;

        let cmds_close = Rc::clone(&self.pending_commands);
        fex.set(
            "close_buffer",
            self.lua.create_function(move |_, force: Option<bool>| {
                cmds_close
                    .borrow_mut()
                    .push(LuaHostCommand::CloseBuffer(force.unwrap_or(false)));
                Ok(())
            })?,
        )?;

        let cmds_ed_cmd = Rc::clone(&self.pending_commands);
        fex.set(
            "editor_cmd",
            self.lua.create_function(move |_, cmd: String| {
                cmds_ed_cmd
                    .borrow_mut()
                    .push(LuaHostCommand::EditorCommand(cmd));
                Ok(())
            })?,
        )?;

        let cmds_focus_side = Rc::clone(&self.pending_commands);
        fex.set(
            "focus_sidebar",
            self.lua.create_function(move |_, ()| {
                cmds_focus_side
                    .borrow_mut()
                    .push(LuaHostCommand::FocusSidebar);
                Ok(())
            })?,
        )?;

        let cmds_focus_ed = Rc::clone(&self.pending_commands);
        fex.set(
            "focus_editor",
            self.lua.create_function(move |_, ()| {
                cmds_focus_ed
                    .borrow_mut()
                    .push(LuaHostCommand::FocusEditor);
                Ok(())
            })?,
        )?;

        fex.set(
            "has_executable",
            self.lua
                .create_function(|_, name: String| Ok(executable_on_path(&name)))?,
        )?;

        // Build initial Neovim-style runtimepath: system -> user -> pack/*/start/* -> after roots.
        let rtp_roots = build_initial_runtimepath(user_root);
        let rtp_table = self.lua.create_table()?;
        for (i, root) in rtp_roots.iter().enumerate() {
            rtp_table.raw_set(i + 1, root.to_string_lossy().into_owned())?;
        }
        fex.set("runtimepath", rtp_table)?;
        self.register_lua_search_paths(&rtp_roots)?;

        // Park the module table in package.loaded["fex"] before running any user chunk.
        let package: Table = self.lua.globals().get("package")?;
        let loaded: Table = package.get("loaded")?;
        loaded.set("fex", fex)?;

        Ok(())
    }

    fn fex_module(&self) -> Result<Table> {
        let package: Table = self.lua.globals().get("package")?;
        let loaded: Table = package.get("loaded")?;
        Ok(loaded.get("fex")?)
    }

    fn register_lua_search_paths(&self, roots: &[PathBuf]) -> Result<()> {
        let package: Table = self.lua.globals().get("package")?;
        let current: String = package.get("path").unwrap_or_default();
        let mut additions = Vec::new();
        for root in roots {
            let lua_dir = root.join("lua");
            let p1 = format!("{}/?.lua", lua_dir.display());
            let p2 = format!("{}/?/init.lua", lua_dir.display());
            if !current.contains(&p1) && !additions.contains(&p1) {
                additions.push(p1);
            }
            if !current.contains(&p2) && !additions.contains(&p2) {
                additions.push(p2);
            }
        }
        if !additions.is_empty() {
            let combined = if current.is_empty() {
                additions.join(";")
            } else {
                format!("{};{current}", additions.join(";"))
            };
            package.set("path", combined)?;
        }
        Ok(())
    }

    fn exec_init_file(&self, path: &Path) -> Result<()> {
        let source = fs::read_to_string(path)
            .with_context(|| format!("failed to read config {}", path.display()))?;
        let chunk_name = format!("@{}", path.display());
        // Load strictly as text source (never bytecode) and discard any return value (Rule 3).
        let _: Value = self
            .lua
            .load(&source)
            .set_name(&chunk_name)
            .set_mode(ChunkMode::Text)
            .eval()
            .map_err(|err| anyhow!("error loading {}: {err}", path.display()))?;
        Ok(())
    }

    fn load_runtimepath_plugins(&mut self) -> Result<()> {
        let rtp = self.current_runtimepath()?;
        let expanded = expand_runtimepath_with_packages(&rtp);
        self.register_lua_search_paths(&expanded)?;

        let (normal_roots, after_roots): (Vec<_>, Vec<_>) = expanded
            .into_iter()
            .partition(|p| p.file_name().and_then(|n| n.to_str()) != Some("after"));

        for root in normal_roots.into_iter().chain(after_roots) {
            let plugin_dir = root.join("plugin");
            if !plugin_dir.is_dir() {
                continue;
            }
            for file in discover_lua_files_sorted(&plugin_dir) {
                let canon = fs::canonicalize(&file).unwrap_or_else(|_| file.clone());
                if !self.loaded_plugins.insert(canon) {
                    continue;
                }
                if let Err(err) = self.exec_plugin_file(&file) {
                    self.startup_warnings
                        .push(format!("plugin {}: {err}", file.display()));
                }
            }
        }

        Ok(())
    }

    fn current_runtimepath(&self) -> Result<Vec<PathBuf>> {
        let fex = self.fex_module()?;
        let Ok(rtp) = fex.get::<Table>("runtimepath") else {
            return Ok(Vec::new());
        };
        let mut roots = Vec::new();
        for entry in rtp.sequence_values::<String>() {
            if let Ok(s) = entry
                && !s.is_empty()
            {
                roots.push(expand_tilde(&s));
            }
        }
        Ok(roots)
    }

    fn exec_plugin_file(&self, path: &Path) -> Result<()> {
        let source = fs::read_to_string(path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let chunk_name = format!("@{}", path.display());
        let _: Value = self
            .lua
            .load(&source)
            .set_name(&chunk_name)
            .set_mode(ChunkMode::Text)
            .eval()
            .map_err(|err| anyhow!("{err}"))?;
        Ok(())
    }

    fn read_settings(&mut self, config: &mut Config) -> Result<()> {
        let fex = self.fex_module()?;

        // Missing key means unset (Rule 1): only overwrite when explicitly assigned.
        if let Value::Boolean(b) = fex.get::<Value>("show_hidden")? {
            config.show_hidden = b;
        }
        if let Value::String(s) = fex.get::<Value>("sort")? {
            let raw = s.to_str()?;
            if let Some(mode) = parse_sort_mode(&raw) {
                config.sort_mode = mode;
            } else {
                self.startup_warnings
                    .push(format!("unknown fex.sort value '{raw}'"));
            }
        }
        if let Value::String(s) = fex.get::<Value>("dir_size")? {
            let raw = s.to_str()?;
            if let Some(mode) = parse_dir_size_mode(&raw) {
                config.dir_size = mode;
            } else {
                self.startup_warnings
                    .push(format!("unknown fex.dir_size value '{raw}'"));
            }
        }
        if let Value::Boolean(b) = fex.get::<Value>("trash")? {
            config.trash = b;
        }
        if let Value::String(s) = fex.get::<Value>("drop_action")? {
            let raw = s.to_str()?;
            if let Some(act) = parse_drop_action(&raw) {
                config.drop_action = act;
            } else {
                self.startup_warnings
                    .push(format!("unknown fex.drop_action value '{raw}'"));
            }
        }
        match fex.get::<Value>("drag_cmd")? {
            Value::String(s) => {
                let prog = s.to_str()?.trim().to_string();
                if !prog.is_empty() {
                    config.drag_cmd = Some(DragCommand {
                        program: prog,
                        args: Vec::new(),
                    });
                }
            }
            Value::Table(tbl) => {
                if let Ok(Value::String(cmd)) = tbl.get::<Value>("command") {
                    let program = cmd.to_str()?.trim().to_string();
                    if !program.is_empty() {
                        let mut args = Vec::new();
                        if let Ok(Value::Table(args_tbl)) = tbl.get::<Value>("args") {
                            args.extend(args_tbl.sequence_values::<String>().flatten());
                        }
                        config.drag_cmd = Some(DragCommand { program, args });
                    }
                }
            }
            _ => {}
        }
        if let Value::Integer(n) = fex.get::<Value>("pane_ratio")? {
            config.pane_ratio = (n as u16).clamp(15, 85);
        }
        if let Value::Boolean(b) = fex.get::<Value>("mouse")? {
            config.mouse = b;
        }
        if let Value::String(s) = fex.get::<Value>("editor")? {
            let val = s.to_str()?.trim().to_string();
            if !val.is_empty() {
                config.editor = Some(val);
            }
        }
        if let Value::String(s) = fex.get::<Value>("opener")? {
            let val = s.to_str()?.trim().to_string();
            if !val.is_empty() {
                config.opener = Some(val);
            }
        }

        if let Value::Table(preview_tbl) = fex.get::<Value>("preview")? {
            read_preview_config(&preview_tbl, &mut config.preview)?;
        }
        if let Value::Table(theme_tbl) = fex.get::<Value>("theme")? {
            read_theme_config(&theme_tbl, &mut config.theme, &mut self.startup_warnings)?;
        }
        if let Value::Table(ui_tbl) = fex.get::<Value>("ui")? {
            read_ui_config(&ui_tbl, &mut config.ui, &mut self.startup_warnings)?;
        }
        if let Value::Table(header_tbl) = fex.get::<Value>("header")? {
            read_bar_config(
                &header_tbl,
                "header",
                &mut config.header,
                &mut self.startup_warnings,
            )?;
        }
        if let Value::Table(status_tbl) = fex.get::<Value>("status")? {
            read_bar_config(
                &status_tbl,
                "status",
                &mut config.status,
                &mut self.startup_warnings,
            )?;
        }
        if let Value::Table(ssh_tbl) = fex.get::<Value>("ssh")? {
            read_ssh_config(&ssh_tbl, &mut config.ssh, &mut self.startup_warnings)?;
        }
        if let Value::Table(project_tbl) = fex.get::<Value>("project")? {
            read_project_config(&project_tbl, &mut config.project, &mut self.startup_warnings)?;
        }
        if let Value::Table(syntax_tbl) = fex.get::<Value>("syntax")? {
            read_syntax_config(&syntax_tbl, &mut config.syntax, &mut self.startup_warnings)?;
        }
        if let Value::Table(lsp_tbl) = fex.get::<Value>("lsp")? {
            read_lsp_config(&lsp_tbl, &mut config.lsp, &mut self.startup_warnings)?;
        }

        Ok(())
    }

    pub fn drain_commands(&self) -> Vec<LuaHostCommand> {
        std::mem::take(&mut *self.pending_commands.borrow_mut())
    }

    pub fn dispatch_cd(&self, cwd: &Path, prev: &Path) -> Vec<String> {
        let mut errors = Vec::new();
        let Ok(handlers) = self.event_handlers("cd") else {
            return errors;
        };
        if handlers.is_empty() {
            return errors;
        }

        // Build argument table once and reuse across all handlers (five-rules.md).
        let Ok(ev) = self.lua.create_table() else {
            return errors;
        };
        let _ = ev.set("cwd", cwd.to_string_lossy().into_owned());
        let _ = ev.set("prev", prev.to_string_lossy().into_owned());

        for (idx, func) in handlers.into_iter().enumerate() {
            if let Err(err) = func.call::<Value>(ev.clone()) {
                errors.push(format!("on.cd #{}: {err}", idx + 1));
            }
        }
        errors
    }

    pub fn dispatch_select(&self, entry: &FileEntry) -> Vec<String> {
        let mut errors = Vec::new();
        let Ok(handlers) = self.event_handlers("select") else {
            return errors;
        };
        if handlers.is_empty() {
            return errors;
        }

        let Ok(ev) = self.build_entry_table(entry) else {
            return errors;
        };

        for (idx, func) in handlers.into_iter().enumerate() {
            if let Err(err) = func.call::<Value>(ev.clone()) {
                errors.push(format!("on.select #{}: {err}", idx + 1));
            }
        }
        errors
    }

    pub fn dispatch_mode_change(
        &self,
        workspace: &str,
        prev_workspace: &str,
        editor_mode: Option<&str>,
        cwd: &Path,
        project_root: Option<&Path>,
    ) -> Vec<String> {
        let mut errors = Vec::new();
        let Ok(handlers) = self.event_handlers("mode_change") else {
            return errors;
        };
        if handlers.is_empty() {
            return errors;
        }

        let Ok(ev) = self.lua.create_table() else {
            return errors;
        };
        let _ = ev.set("workspace", workspace);
        let _ = ev.set("prev_workspace", prev_workspace);
        if let Some(em) = editor_mode {
            let _ = ev.set("editor_mode", em);
        }
        let _ = ev.set("cwd", cwd.to_string_lossy().into_owned());
        if let Some(root) = project_root {
            let _ = ev.set("project_root", root.to_string_lossy().into_owned());
        }
        let mux = detect_multiplexer();
        let _ = ev.set("in_multiplexer", mux.is_some());
        if let Some(mux_name) = mux {
            let _ = ev.set("multiplexer", mux_name);
        }

        for (idx, func) in handlers.into_iter().enumerate() {
            if let Err(err) = func.call::<Value>(ev.clone()) {
                errors.push(format!("on.mode_change #{}: {err}", idx + 1));
            }
        }
        errors
    }

    pub fn dispatch_buf_open(&self, info: &EditorBufferInfo<'_>) -> Vec<String> {
        self.dispatch_buf_event("buf_open", info)
    }

    pub fn dispatch_buf_save(&self, info: &EditorBufferInfo<'_>) -> Vec<String> {
        self.dispatch_buf_event("buf_save", info)
    }

    fn dispatch_buf_event(&self, event_name: &str, info: &EditorBufferInfo<'_>) -> Vec<String> {
        let mut errors = Vec::new();
        let Ok(handlers) = self.event_handlers(event_name) else {
            return errors;
        };
        if handlers.is_empty() {
            return errors;
        }
        let Ok(ev) = self.build_buffer_table(info) else {
            return errors;
        };
        for (idx, func) in handlers.into_iter().enumerate() {
            if let Err(err) = func.call::<Value>(ev.clone()) {
                errors.push(format!("on.{event_name} #{}: {err}", idx + 1));
            }
        }
        errors
    }

    pub fn dispatch_editor_key(
        &self,
        key: KeyEvent,
        mode_bucket: &str,
        cwd: &Path,
        project_root: Option<&Path>,
        buf: Option<&EditorBufferInfo<'_>>,
    ) -> (EditorKeyHookOutcome, Vec<String>) {
        let mut errors = Vec::new();
        let key_name = format_key_event(key);
        if key_name.is_empty() {
            return (EditorKeyHookOutcome::Pass, errors);
        }

        // 1. Repeatable fex.on.editor_key handlers (nil = pass, table = override).
        if let Ok(handlers) = self.event_handlers("editor_key")
            && !handlers.is_empty()
            && let Ok(ev) =
                self.build_editor_key_table(key, &key_name, mode_bucket, cwd, project_root, buf)
        {
            for (idx, func) in handlers.into_iter().enumerate() {
                match func.call::<Value>(ev.clone()) {
                    Ok(Value::Nil) => {}
                    Ok(Value::Table(tbl)) => {
                        if let Some(outcome) = parse_editor_key_hook_table(&tbl) {
                            return (outcome, errors);
                        }
                    }
                    Ok(_) => {}
                    Err(err) => errors.push(format!("on.editor_key #{}: {err}", idx + 1)),
                }
            }
        }

        // 2. Mode-scoped keyed map fex.editor_keys[mode_bucket][key_name].
        if let Ok(fex) = self.fex_module()
            && let Ok(ed_keys) = fex.get::<Table>("editor_keys")
            && let Ok(mode_tbl) = ed_keys.get::<Table>(mode_bucket)
            && let Ok(val) = mode_tbl.get::<Value>(key_name.as_str())
        {
            match val {
                Value::Nil => {}
                Value::String(s) => {
                    if let Ok(raw) = s.to_str() {
                        let trimmed = raw.trim();
                        if let Some(cmd) = trimmed.strip_prefix(':') {
                            return (EditorKeyHookOutcome::EditorCmd(cmd.to_string()), errors);
                        }
                        return (
                            EditorKeyHookOutcome::NamedAction(trimmed.to_string()),
                            errors,
                        );
                    }
                }
                Value::Function(func) => {
                    if let Ok(ev) = self.build_editor_key_table(
                        key,
                        &key_name,
                        mode_bucket,
                        cwd,
                        project_root,
                        buf,
                    ) {
                        match func.call::<Value>(ev) {
                            Ok(Value::Table(tbl)) => {
                                if matches!(tbl.get::<Value>("pass"), Ok(Value::Boolean(true))) {
                                    return (EditorKeyHookOutcome::Pass, errors);
                                }
                                if let Some(outcome) = parse_editor_key_hook_table(&tbl) {
                                    return (outcome, errors);
                                }
                                return (EditorKeyHookOutcome::Handled, errors);
                            }
                            Ok(_) => return (EditorKeyHookOutcome::Handled, errors),
                            Err(err) => {
                                errors.push(format!(
                                    "editor_keys.{mode_bucket}['{key_name}']: {err}"
                                ));
                                return (EditorKeyHookOutcome::Handled, errors);
                            }
                        }
                    }
                }
                _ => {
                    errors.push(format!(
                        "editor_keys.{mode_bucket}['{key_name}']: expected function or action string"
                    ));
                    return (EditorKeyHookOutcome::Handled, errors);
                }
            }
        }

        (EditorKeyHookOutcome::Pass, errors)
    }

    fn build_buffer_table(&self, info: &EditorBufferInfo<'_>) -> mlua::Result<Table> {
        let tbl = self.lua.create_table()?;
        tbl.set("name", info.name.as_str())?;
        if let Some(p) = info.path {
            tbl.set("path", p.to_string_lossy().into_owned())?;
        }
        if let Some(rp) = info.remote_path {
            tbl.set("remote_path", rp.to_string_lossy().into_owned())?;
        }
        tbl.set("dirty", info.dirty)?;
        tbl.set("line", info.line)?;
        tbl.set("col", info.col)?;
        tbl.set("lines", info.lines)?;
        tbl.set("syntax", info.syntax)?;
        Ok(tbl)
    }

    fn build_editor_key_table(
        &self,
        key: KeyEvent,
        key_name: &str,
        mode_bucket: &str,
        cwd: &Path,
        project_root: Option<&Path>,
        buf: Option<&EditorBufferInfo<'_>>,
    ) -> mlua::Result<Table> {
        let tbl = self.lua.create_table()?;
        tbl.set("key", key_name)?;
        tbl.set("mode", mode_bucket)?;
        tbl.set("ctrl", key.modifiers.contains(KeyModifiers::CONTROL))?;
        tbl.set("alt", key.modifiers.contains(KeyModifiers::ALT))?;
        tbl.set("shift", key.modifiers.contains(KeyModifiers::SHIFT))?;
        tbl.set("cwd", cwd.to_string_lossy().into_owned())?;
        if let Some(root) = project_root {
            tbl.set("project_root", root.to_string_lossy().into_owned())?;
        }
        if let Some(info) = buf {
            tbl.set("buffer", self.build_buffer_table(info)?)?;
        }
        Ok(tbl)
    }

    pub fn dispatch_key(
        &self,
        key: KeyEvent,
        cwd: &Path,
        selected: Option<&FileEntry>,
    ) -> (KeyHookOutcome, Vec<String>) {
        let mut errors = Vec::new();
        let key_name = format_key_event(key);

        // 1. Run repeatable fex.on.key list handlers (nil = carry on, table = override).
        if let Ok(handlers) = self.event_handlers("key")
            && !handlers.is_empty()
            && let Ok(ev) = self.build_key_table(key, &key_name, cwd, selected)
        {
            for (idx, func) in handlers.into_iter().enumerate() {
                match func.call::<Value>(ev.clone()) {
                    Ok(Value::Nil) => {}
                    Ok(Value::Table(tbl)) => {
                        if let Some(outcome) = parse_key_hook_table(&tbl) {
                            return (outcome, errors);
                        }
                    }
                    Ok(_) => {}
                    Err(err) => errors.push(format!("on.key #{}: {err}", idx + 1)),
                }
            }
        }

        // 2. Check keyed map fex.keys[key_name] (idempotent replacement).
        if let Ok(fex) = self.fex_module()
            && let Ok(keys_tbl) = fex.get::<Table>("keys")
            && let Ok(val) = keys_tbl.get::<Value>(key_name.as_str())
        {
            match val {
                Value::Nil => {}
                Value::String(s) => {
                    if let Ok(raw) = s.to_str() {
                        if let Some(action) = parse_action_name(&raw) {
                            return (KeyHookOutcome::Action(action), errors);
                        }
                        errors.push(format!("keys['{key_name}']: unknown action '{raw}'"));
                        return (KeyHookOutcome::Handled, errors);
                    }
                }
                Value::Function(func) => {
                    if let Ok(ev) = self.build_key_table(key, &key_name, cwd, selected) {
                        match func.call::<Value>(ev) {
                            Ok(Value::Table(tbl)) => {
                                if let Some(outcome) = parse_key_hook_table(&tbl) {
                                    return (outcome, errors);
                                }
                                return (KeyHookOutcome::Handled, errors);
                            }
                            Ok(_) => return (KeyHookOutcome::Handled, errors),
                            Err(err) => {
                                errors.push(format!("keys['{key_name}']: {err}"));
                                return (KeyHookOutcome::Handled, errors);
                            }
                        }
                    }
                }
                _ => {
                    errors.push(format!(
                        "keys['{key_name}']: expected function or action string"
                    ));
                    return (KeyHookOutcome::Handled, errors);
                }
            }
        }

        (KeyHookOutcome::Pass, errors)
    }

    pub fn dispatch_open(&self, entry: &FileEntry) -> (OpenHookOutcome, Vec<String>) {
        let mut errors = Vec::new();
        let Ok(ev) = self.build_entry_table(entry) else {
            return (OpenHookOutcome::Pass, errors);
        };

        // 1. Run repeatable fex.on.open list handlers (nil = carry on, table = override).
        if let Ok(handlers) = self.event_handlers("open") {
            for (idx, func) in handlers.into_iter().enumerate() {
                match func.call::<Value>(ev.clone()) {
                    Ok(Value::Nil) => {}
                    Ok(Value::Table(tbl)) => {
                        if let Some(outcome) = parse_open_hook_table(&tbl, entry) {
                            return (outcome, errors);
                        }
                    }
                    Ok(_) => {}
                    Err(err) => errors.push(format!("on.open #{}: {err}", idx + 1)),
                }
            }
        }

        // 2. Check keyed map fex.openers[ext] then fex.openers[kind].
        if let Ok(fex) = self.fex_module()
            && let Ok(openers_tbl) = fex.get::<Table>("openers")
        {
            let mut lookup_keys = Vec::with_capacity(2);
            if let Some(ext) = entry.path.extension().and_then(|e| e.to_str()) {
                lookup_keys.push(ext.to_ascii_lowercase());
            }
            lookup_keys.push(entry.kind.label().to_ascii_lowercase());

            for key in lookup_keys {
                let Ok(val) = openers_tbl.get::<Value>(key.as_str()) else {
                    continue;
                };
                match val {
                    Value::Nil => continue,
                    Value::String(s) => {
                        if let Ok(program) = s.to_str() {
                            return (
                                OpenHookOutcome::Command {
                                    program: program.to_string(),
                                    args: vec![entry.path.to_string_lossy().into_owned()],
                                    terminal: entry.kind == FileKind::Text,
                                },
                                errors,
                            );
                        }
                    }
                    Value::Table(tbl) => {
                        if let Some(outcome) = parse_open_hook_table(&tbl, entry) {
                            return (outcome, errors);
                        }
                    }
                    Value::Function(func) => match func.call::<Value>(ev.clone()) {
                        Ok(Value::Nil) => {}
                        Ok(Value::Table(tbl)) => {
                            if let Some(outcome) = parse_open_hook_table(&tbl, entry) {
                                return (outcome, errors);
                            }
                            return (OpenHookOutcome::Handled, errors);
                        }
                        Ok(_) => return (OpenHookOutcome::Handled, errors),
                        Err(err) => {
                            errors.push(format!("openers['{key}']: {err}"));
                            return (OpenHookOutcome::Handled, errors);
                        }
                    },
                    _ => {
                        errors.push(format!(
                            "openers['{key}']: expected string, table, or function"
                        ));
                        return (OpenHookOutcome::Handled, errors);
                    }
                }
            }
        }

        (OpenHookOutcome::Pass, errors)
    }

    fn event_handlers(&self, event_name: &str) -> Result<Vec<Function>> {
        let fex = self.fex_module()?;
        let on: Table = fex.get("on")?;
        let handlers: Table = on.get("_handlers")?;
        let list: Table = handlers.get(event_name)?;
        let funcs = list.sequence_values::<Function>().flatten().collect();
        Ok(funcs)
    }

    fn build_entry_table(&self, entry: &FileEntry) -> mlua::Result<Table> {
        let tbl = self.lua.create_table()?;
        tbl.set("path", entry.path.to_string_lossy().into_owned())?;
        tbl.set("name", entry.name.clone())?;
        tbl.set("kind", entry.kind.label().to_ascii_lowercase())?;
        tbl.set("is_dir", entry.is_dir)?;
        tbl.set("is_symlink", entry.is_symlink)?;
        tbl.set("size", entry.size)?;
        if let Some(ext) = entry.path.extension().and_then(|e| e.to_str()) {
            tbl.set("ext", ext.to_ascii_lowercase())?;
        }
        Ok(tbl)
    }

    fn build_key_table(
        &self,
        key: KeyEvent,
        key_name: &str,
        cwd: &Path,
        selected: Option<&FileEntry>,
    ) -> mlua::Result<Table> {
        let tbl = self.lua.create_table()?;
        tbl.set("key", key_name)?;
        tbl.set("ctrl", key.modifiers.contains(KeyModifiers::CONTROL))?;
        tbl.set("alt", key.modifiers.contains(KeyModifiers::ALT))?;
        tbl.set("shift", key.modifiers.contains(KeyModifiers::SHIFT))?;
        tbl.set("cwd", cwd.to_string_lossy().into_owned())?;
        if let Some(entry) = selected {
            tbl.set("selected", self.build_entry_table(entry)?)?;
        }
        Ok(tbl)
    }
}

fn parse_key_hook_table(tbl: &Table) -> Option<KeyHookOutcome> {
    if let Ok(Value::String(act)) = tbl.get::<Value>("action")
        && let Ok(raw) = act.to_str()
        && let Some(action) = parse_action_name(&raw)
    {
        return Some(KeyHookOutcome::Action(action));
    }
    if let Ok(Value::Boolean(true)) = tbl.get::<Value>("handled") {
        return Some(KeyHookOutcome::Handled);
    }
    None
}

fn parse_editor_key_hook_table(tbl: &Table) -> Option<EditorKeyHookOutcome> {
    if let Ok(Value::String(cmd)) = tbl.get::<Value>("command")
        && let Ok(raw) = cmd.to_str()
    {
        let trimmed = raw.trim().strip_prefix(':').unwrap_or(raw.trim());
        return Some(EditorKeyHookOutcome::EditorCmd(trimmed.to_string()));
    }
    if let Ok(Value::String(act)) = tbl.get::<Value>("action")
        && let Ok(raw) = act.to_str()
    {
        let trimmed = raw.trim();
        if let Some(cmd) = trimmed.strip_prefix(':') {
            return Some(EditorKeyHookOutcome::EditorCmd(cmd.to_string()));
        }
        return Some(EditorKeyHookOutcome::NamedAction(trimmed.to_string()));
    }
    if let Ok(Value::Boolean(true)) = tbl.get::<Value>("handled") {
        return Some(EditorKeyHookOutcome::Handled);
    }
    None
}

fn parse_open_hook_table(tbl: &Table, entry: &FileEntry) -> Option<OpenHookOutcome> {
    if let Ok(Value::Boolean(true)) = tbl.get::<Value>("handled") {
        return Some(OpenHookOutcome::Handled);
    }
    let Ok(Value::String(cmd)) = tbl.get::<Value>("command") else {
        return None;
    };
    let program = cmd.to_str().ok()?.to_string();
    let mut args = Vec::new();
    let mut has_explicit_args = false;
    if let Ok(Value::Table(args_tbl)) = tbl.get::<Value>("args") {
        has_explicit_args = true;
        args.extend(args_tbl.sequence_values::<String>().flatten());
    }
    let path_str = entry.path.to_string_lossy().into_owned();
    let should_append_path = !has_explicit_args
        || (!args.iter().any(|a| a == &path_str)
            && tbl.get::<Value>("append_path").ok() != Some(Value::Boolean(false)));
    if should_append_path {
        args.push(path_str);
    }

    let terminal = match tbl.get::<Value>("terminal").ok() {
        Some(Value::Boolean(b)) => b,
        _ => false,
    };

    Some(OpenHookOutcome::Command {
        program,
        args,
        terminal,
    })
}

fn read_preview_config(tbl: &Table, preview: &mut PreviewConfig) -> Result<()> {
    if let Value::Integer(n) = tbl.get::<Value>("max_lines")?
        && n > 0
    {
        preview.max_lines = n as usize;
    }
    if let Value::Integer(n) = tbl.get::<Value>("max_bytes")?
        && n > 0
    {
        preview.max_bytes = n as usize;
    }
    if let Value::Integer(n) = tbl.get::<Value>("debounce_ms")?
        && n >= 0
    {
        preview.debounce_ms = n as u64;
    }
    if let Value::String(s) = tbl.get::<Value>("syntax_theme")? {
        let name = s.to_str()?.trim().to_string();
        if !name.is_empty() {
            preview.syntax_theme = name;
        }
    }
    if let Value::Boolean(b) = tbl.get::<Value>("video_autoplay")? {
        preview.video_autoplay = b;
    }
    if let Value::Integer(n) = tbl.get::<Value>("video_fps")?
        && n > 0
    {
        preview.video_fps = (n as u32).clamp(1, 60);
    }
    if let Value::Integer(n) = tbl.get::<Value>("video_max_width")?
        && n > 0
    {
        preview.video_max_width = (n as u32).clamp(160, 1920);
    }
    Ok(())
}

fn read_theme_config(
    tbl: &Table,
    theme: &mut ThemeConfig,
    warnings: &mut Vec<String>,
) -> Result<()> {
    if let Value::String(s) = tbl.get::<Value>("bg")? {
        let raw = s.to_str()?;
        if raw.trim().eq_ignore_ascii_case("none") || raw.trim().eq_ignore_ascii_case("reset") {
            theme.bg = None;
        } else if let Some(color) = parse_color(&raw) {
            theme.bg = Some(color);
        } else {
            warnings.push(format!("invalid fex.theme.bg color '{raw}'"));
        }
    }

    let fields: [(&str, &mut ratatui::style::Color); 18] = [
        ("fg", &mut theme.fg),
        ("muted", &mut theme.muted),
        ("accent", &mut theme.accent),
        ("border", &mut theme.border),
        ("header_bg", &mut theme.header_bg),
        ("modal_bg", &mut theme.modal_bg),
        ("selected_bg", &mut theme.selected_bg),
        ("dir", &mut theme.dir),
        ("symlink", &mut theme.symlink),
        ("image", &mut theme.image),
        ("video", &mut theme.video),
        ("audio", &mut theme.audio),
        ("archive", &mut theme.archive),
        ("pdf", &mut theme.pdf),
        ("executable", &mut theme.executable),
        ("error", &mut theme.error),
        ("success", &mut theme.success),
        ("warning", &mut theme.warning),
    ];

    for (name, slot) in fields {
        if let Value::String(s) = tbl.get::<Value>(name)? {
            let raw = s.to_str()?;
            if let Some(color) = parse_color(&raw) {
                *slot = color;
            } else {
                warnings.push(format!("invalid fex.theme.{name} color '{raw}'"));
            }
        }
    }
    Ok(())
}

fn read_ssh_config(tbl: &Table, ssh: &mut SshConfig, warnings: &mut Vec<String>) -> Result<()> {
    if let Value::Table(hosts_tbl) = tbl.get::<Value>("hosts")? {
        let mut hosts = Vec::new();
        for raw in hosts_tbl.sequence_values::<String>().flatten() {
            let trimmed = raw.trim().to_string();
            if !trimmed.is_empty() && !hosts.contains(&trimmed) {
                hosts.push(trimmed);
            }
        }
        ssh.hosts = hosts;
    }
    if let Value::Integer(n) = tbl.get::<Value>("max_preview_bytes")?
        && n >= 0
    {
        ssh.max_preview_bytes = n as u64;
    }
    if let Value::Boolean(b) = tbl.get::<Value>("video_autoplay")? {
        ssh.video_autoplay = b;
    }
    if let Value::String(s) = tbl.get::<Value>("edit_mode")? {
        let raw = s.to_str()?;
        if let Some(mode) = parse_ssh_edit_mode(&raw) {
            ssh.edit_mode = mode;
        } else {
            warnings.push(format!("unknown fex.ssh.edit_mode value '{raw}'"));
        }
    }
    if let Value::Integer(n) = tbl.get::<Value>("control_persist")?
        && n >= 0
    {
        ssh.control_persist = (n as u64).min(3600);
    }
    Ok(())
}

fn read_project_config(
    tbl: &Table,
    project: &mut ProjectConfig,
    warnings: &mut Vec<String>,
) -> Result<()> {
    if let Value::String(s) = tbl.get::<Value>("sidebar")? {
        let raw = s.to_str()?;
        if let Some(side) = parse_sidebar_side(&raw) {
            project.sidebar = side;
        } else {
            warnings.push(format!("unknown fex.project.sidebar value '{raw}'"));
        }
    }
    if let Value::Integer(n) = tbl.get::<Value>("sidebar_ratio")?
        && n > 0
    {
        project.sidebar_ratio = (n as u16).clamp(15, 50);
    }
    if let Value::Boolean(b) = tbl.get::<Value>("show_sidebar")? {
        project.show_sidebar = b;
    }
    if let Value::Boolean(b) = tbl.get::<Value>("open_on_enter")? {
        project.open_on_enter = b;
    }
    match tbl.get::<Value>("line_numbers")? {
        Value::Boolean(true) => project.line_numbers = crate::config::LineNumberMode::Absolute,
        Value::Boolean(false) => project.line_numbers = crate::config::LineNumberMode::Off,
        Value::String(s) => {
            let raw = s.to_str()?;
            if let Some(mode) = parse_line_number_mode(&raw) {
                project.line_numbers = mode;
            } else {
                warnings.push(format!("unknown fex.project.line_numbers value '{raw}'"));
            }
        }
        _ => {}
    }
    if let Value::Integer(n) = tbl.get::<Value>("tab_width")?
        && n > 0
    {
        project.tab_width = (n as usize).clamp(1, 16);
    }
    if let Value::Boolean(b) = tbl.get::<Value>("expand_tabs")? {
        project.expand_tabs = b;
    }
    Ok(())
}

fn read_syntax_config(
    tbl: &Table,
    syntax: &mut SyntaxColorConfig,
    warnings: &mut Vec<String>,
) -> Result<()> {
    let mut read_slot = |keys: &[&str], slot: &mut Option<crate::config::ThemeColorRef>| -> Result<()> {
        for &k in keys {
            if let Value::String(s) = tbl.get::<Value>(k)? {
                let raw = s.to_str()?;
                if let Some(c) = parse_theme_color_ref(&raw) {
                    *slot = Some(c);
                } else {
                    warnings.push(format!("invalid fex.syntax.{k} color '{raw}'"));
                }
                break;
            }
        }
        Ok(())
    };

    read_slot(&["fg"], &mut syntax.fg)?;
    read_slot(&["comment", "comments"], &mut syntax.comment)?;
    read_slot(&["keyword", "keywords"], &mut syntax.keyword)?;
    read_slot(&["string", "strings"], &mut syntax.string)?;
    read_slot(&["number", "numbers"], &mut syntax.number)?;
    read_slot(&["constant", "constants"], &mut syntax.constant)?;
    read_slot(&["func", "function", "functions"], &mut syntax.func)?;
    read_slot(&["type", "types"], &mut syntax.type_name)?;
    read_slot(&["variable", "variables"], &mut syntax.variable)?;
    read_slot(&["operator", "operators"], &mut syntax.operator)?;
    read_slot(&["property", "properties", "field"], &mut syntax.property)?;
    read_slot(&["macro", "macros", "attribute"], &mut syntax.macro_name)?;
    read_slot(&["punctuation"], &mut syntax.punctuation)?;
    Ok(())
}

fn default_extensions_for_lang(lang: &str) -> Vec<String> {
    match lang.to_ascii_lowercase().as_str() {
        "rust" | "rs" => vec!["rs".into()],
        "lua" => vec!["lua".into()],
        "nix" => vec!["nix".into()],
        "python" | "py" => vec!["py".into(), "pyi".into()],
        "typescript" | "ts" => vec!["ts".into(), "tsx".into(), "mts".into(), "cts".into()],
        "javascript" | "js" => vec!["js".into(), "jsx".into(), "mjs".into(), "cjs".into()],
        "c" => vec!["c".into(), "h".into()],
        "cpp" | "c++" => vec!["cpp".into(), "cc".into(), "cxx".into(), "hpp".into(), "hh".into()],
        "go" => vec!["go".into()],
        "zig" => vec!["zig".into()],
        "json" => vec!["json".into(), "jsonc".into()],
        "toml" => vec!["toml".into()],
        "bash" | "sh" => vec!["sh".into(), "bash".into()],
        "html" => vec!["html".into(), "htm".into()],
        "css" => vec!["css".into(), "scss".into()],
        other => vec![other.to_string()],
    }
}

fn default_root_markers_for_lang(lang: &str) -> Vec<String> {
    match lang.to_ascii_lowercase().as_str() {
        "rust" | "rs" => vec!["Cargo.toml".into(), ".git".into()],
        "nix" => vec!["flake.nix".into(), ".git".into()],
        "python" | "py" => vec!["pyproject.toml".into(), "setup.py".into(), ".git".into()],
        "typescript" | "ts" | "javascript" | "js" => vec!["tsconfig.json".into(), "package.json".into(), ".git".into()],
        "go" => vec!["go.mod".into(), ".git".into()],
        "lua" => vec![".luarc.json".into(), ".git".into()],
        _ => vec![".git".into()],
    }
}

fn read_lsp_config(
    tbl: &Table,
    lsp: &mut std::collections::HashMap<String, LspServerConfig>,
    warnings: &mut Vec<String>,
) -> Result<()> {
    for pair in tbl.pairs::<String, Value>() {
        let (lang, val) = pair?;
        let Value::Table(srv) = val else {
            continue;
        };
        let mut cmd = Vec::new();
        match srv.get::<Value>("cmd")? {
            Value::String(s) => {
                let prog = s.to_str()?.trim().to_string();
                if !prog.is_empty() {
                    cmd.push(prog);
                }
            }
            Value::Table(cmd_tbl) => {
                for item in cmd_tbl.sequence_values::<String>().flatten() {
                    if !item.trim().is_empty() {
                        cmd.push(item);
                    }
                }
            }
            _ => {}
        }
        if cmd.is_empty() {
            warnings.push(format!("fex.lsp.{lang}: missing 'cmd'"));
            continue;
        }
        let mut extensions = Vec::new();
        if let Value::Table(ext_tbl) = srv.get::<Value>("extensions")? {
            for ext in ext_tbl.sequence_values::<String>().flatten() {
                let cleaned = ext.trim().trim_start_matches('.').to_ascii_lowercase();
                if !cleaned.is_empty() {
                    extensions.push(cleaned);
                }
            }
        }
        if extensions.is_empty() {
            extensions = default_extensions_for_lang(&lang);
        }
        let mut root_markers = Vec::new();
        if let Value::Table(rm_tbl) = srv.get::<Value>("root_markers")? {
            for marker in rm_tbl.sequence_values::<String>().flatten() {
                if !marker.trim().is_empty() {
                    root_markers.push(marker);
                }
            }
        }
        if root_markers.is_empty() {
            root_markers = default_root_markers_for_lang(&lang);
        }
        lsp.insert(
            lang.to_ascii_lowercase(),
            LspServerConfig {
                cmd,
                extensions,
                root_markers,
            },
        );
    }
    Ok(())
}

fn detect_multiplexer() -> Option<&'static str> {
    if std::env::var_os("TMUX").is_some_and(|v| !v.is_empty()) {
        Some("tmux")
    } else if std::env::var_os("ZELLIJ").is_some_and(|v| !v.is_empty())
        || std::env::var_os("ZELLIJ_SESSION_NAME").is_some_and(|v| !v.is_empty())
    {
        Some("zellij")
    } else if std::env::var_os("KITTY_WINDOW_ID").is_some_and(|v| !v.is_empty()) {
        Some("kitty")
    } else if std::env::var_os("WEZTERM_PANE").is_some_and(|v| !v.is_empty()) {
        Some("wezterm")
    } else {
        None
    }
}

fn read_ui_config(tbl: &Table, ui: &mut UiConfig, warnings: &mut Vec<String>) -> Result<()> {
    if let Value::Table(panes_tbl) = tbl.get::<Value>("panes")? {
        let mut parsed = Vec::new();
        for item in panes_tbl.sequence_values::<String>() {
            match item {
                Ok(raw) => {
                    if let Some(kind) = parse_pane_kind(&raw) {
                        if !parsed.contains(&kind) {
                            parsed.push(kind);
                        }
                    } else {
                        warnings.push(format!("unknown fex.ui.panes item '{raw}'"));
                    }
                }
                Err(_) => warnings.push("non-string entry in fex.ui.panes".to_string()),
            }
        }
        if !parsed.is_empty() {
            ui.panes = parsed;
        }
    }

    if let Value::Table(ratios_tbl) = tbl.get::<Value>("pane_ratios")? {
        let ratios: Vec<u16> = ratios_tbl
            .sequence_values::<i64>()
            .flatten()
            .filter(|&n| n > 0)
            .map(|n| (n as u16).min(1000))
            .collect();
        if !ratios.is_empty() {
            ui.pane_ratios = Some(ratios);
        }
    }

    if let Value::Integer(n) = tbl.get::<Value>("pane_gap")?
        && n >= 0
    {
        ui.pane_gap = (n as u16).min(8);
    }

    match tbl.get::<Value>("padding")? {
        Value::Integer(n) if n >= 0 => {
            let p = (n as u16).min(8);
            ui.padding_x = p;
            ui.padding_y = p;
        }
        Value::Table(pad_tbl) => {
            if let Value::Integer(x) = pad_tbl.get::<Value>("x")?
                && x >= 0
            {
                ui.padding_x = (x as u16).min(8);
            }
            if let Value::Integer(y) = pad_tbl.get::<Value>("y")?
                && y >= 0
            {
                ui.padding_y = (y as u16).min(8);
            }
        }
        _ => {}
    }

    if let Value::String(s) = tbl.get::<Value>("borders")? {
        let raw = s.to_str()?;
        if let Some(b) = parse_border_style(&raw) {
            ui.borders = b;
        } else {
            warnings.push(format!("unknown fex.ui.borders value '{raw}'"));
        }
    }

    if let Value::String(s) = tbl.get::<Value>("modal_borders")? {
        let raw = s.to_str()?;
        if let Some(b) = parse_border_style(&raw) {
            ui.modal_borders = Some(b);
        } else {
            warnings.push(format!("unknown fex.ui.modal_borders value '{raw}'"));
        }
    }

    match tbl.get::<Value>("titles")? {
        Value::Boolean(true) => ui.titles = TitleAlignment::Left,
        Value::Boolean(false) => ui.titles = TitleAlignment::Hidden,
        Value::String(s) => {
            let raw = s.to_str()?;
            if let Some(align) = parse_title_alignment(&raw) {
                ui.titles = align;
            } else {
                warnings.push(format!("unknown fex.ui.titles value '{raw}'"));
            }
        }
        _ => {}
    }

    if let Value::Table(list_tbl) = tbl.get::<Value>("list")? {
        read_list_config(&list_tbl, &mut ui.list, warnings)?;
    }

    if let Value::Table(icons_tbl) = tbl.get::<Value>("icons")? {
        read_icon_config(&icons_tbl, &mut ui.icons)?;
    }

    Ok(())
}

fn read_list_config(tbl: &Table, list: &mut ListConfig, warnings: &mut Vec<String>) -> Result<()> {
    if let Value::Table(cols_tbl) = tbl.get::<Value>("columns")? {
        let mut parsed = Vec::new();
        for item in cols_tbl.sequence_values::<String>() {
            match item {
                Ok(raw) => {
                    if let Some(col) = parse_list_column(&raw) {
                        if !parsed.contains(&col) {
                            parsed.push(col);
                        }
                    } else {
                        warnings.push(format!("unknown fex.ui.list.columns item '{raw}'"));
                    }
                }
                Err(_) => warnings.push("non-string entry in fex.ui.list.columns".to_string()),
            }
        }
        if !parsed.is_empty() {
            list.columns = parsed;
        }
    }

    if let Value::String(s) = tbl.get::<Value>("cursor")? {
        list.cursor = s.to_str()?.to_string();
    }

    if let Value::Boolean(b) = tbl.get::<Value>("show_symlink_target")? {
        list.show_symlink_target = b;
    }

    Ok(())
}

fn read_icon_config(tbl: &Table, icons: &mut IconConfig) -> Result<()> {
    let fields: [(&str, &mut String); 10] = [
        ("dir", &mut icons.dir),
        ("symlink", &mut icons.symlink),
        ("image", &mut icons.image),
        ("video", &mut icons.video),
        ("audio", &mut icons.audio),
        ("archive", &mut icons.archive),
        ("pdf", &mut icons.pdf),
        ("executable", &mut icons.executable),
        ("binary", &mut icons.binary),
        ("file", &mut icons.file),
    ];
    for (name, slot) in fields {
        if let Value::String(s) = tbl.get::<Value>(name)? {
            *slot = s.to_str()?.to_string();
        }
    }
    Ok(())
}

fn read_bar_config(
    tbl: &Table,
    bar_name: &str,
    bar: &mut BarConfig,
    warnings: &mut Vec<String>,
) -> Result<()> {
    if let Value::Boolean(b) = tbl.get::<Value>("show")? {
        bar.show = b;
    }

    if let Value::String(s) = tbl.get::<Value>("position")? {
        let raw = s.to_str()?;
        if let Some(pos) = parse_bar_position(&raw) {
            bar.position = pos;
        } else {
            warnings.push(format!("unknown fex.{bar_name}.position value '{raw}'"));
        }
    }

    if let Value::String(s) = tbl.get::<Value>("separator")? {
        bar.separator = s.to_str()?.to_string();
    }

    if let Value::Table(style_tbl) = tbl.get::<Value>("style")? {
        if let Value::String(s) = style_tbl.get::<Value>("bg")? {
            let raw = s.to_str()?;
            if let Some(c) = parse_theme_color_ref(&raw) {
                bar.bg = Some(c);
            } else {
                warnings.push(format!("invalid fex.{bar_name}.style.bg color '{raw}'"));
            }
        }
        if let Value::String(s) = style_tbl.get::<Value>("fg")? {
            let raw = s.to_str()?;
            if let Some(c) = parse_theme_color_ref(&raw) {
                bar.fg = Some(c);
            } else {
                warnings.push(format!("invalid fex.{bar_name}.style.fg color '{raw}'"));
            }
        }
    }

    let (left_id, center_id, right_id) = if bar_name == "header" {
        (
            BarSlotId::HeaderLeft,
            BarSlotId::HeaderCenter,
            BarSlotId::HeaderRight,
        )
    } else {
        (
            BarSlotId::StatusLeft,
            BarSlotId::StatusCenter,
            BarSlotId::StatusRight,
        )
    };

    read_bar_slot(
        tbl.get::<Value>("left")?,
        left_id,
        &format!("fex.{bar_name}.left"),
        &mut bar.left,
        warnings,
    )?;
    read_bar_slot(
        tbl.get::<Value>("center")?,
        center_id,
        &format!("fex.{bar_name}.center"),
        &mut bar.center,
        warnings,
    )?;
    read_bar_slot(
        tbl.get::<Value>("right")?,
        right_id,
        &format!("fex.{bar_name}.right"),
        &mut bar.right,
        warnings,
    )?;

    Ok(())
}

fn read_bar_slot(
    value: Value,
    slot_id: BarSlotId,
    label: &str,
    out: &mut BarSlot,
    warnings: &mut Vec<String>,
) -> Result<()> {
    match value {
        Value::Nil => {}
        Value::Boolean(false) => *out = BarSlot::Empty,
        Value::Boolean(true) => *out = BarSlot::Default,
        Value::Function(_) => *out = BarSlot::LuaFn(slot_id),
        Value::String(s) => {
            let raw = s.to_str()?.to_string();
            if let Some(w) = parse_bar_widget(&raw) {
                *out = BarSlot::Items(vec![BarItem::Widget(w)]);
            } else {
                *out = BarSlot::Items(vec![BarItem::Segment(StyledSegment {
                    text: raw,
                    fg: None,
                    bg: None,
                    bold: false,
                    italic: false,
                    dim: false,
                })]);
            }
        }
        Value::Table(tbl) => {
            // Single styled segment table `{ text = ... }` or sequence of widgets/segments.
            if matches!(tbl.get::<Value>("text")?, Value::String(_)) {
                let seg = parse_styled_segment_table(&tbl, Some(label), warnings)?;
                *out = BarSlot::Items(vec![BarItem::Segment(seg)]);
                return Ok(());
            }
            let mut items = Vec::new();
            for entry in tbl.sequence_values::<Value>() {
                match entry? {
                    Value::String(s) => {
                        let raw = s.to_str()?.to_string();
                        if let Some(w) = parse_bar_widget(&raw) {
                            items.push(BarItem::Widget(w));
                        } else {
                            items.push(BarItem::Segment(StyledSegment {
                                text: raw,
                                fg: None,
                                bg: None,
                                bold: false,
                                italic: false,
                                dim: false,
                            }));
                        }
                    }
                    Value::Table(seg_tbl) => {
                        if let Ok(Value::String(w)) = seg_tbl.get::<Value>("widget") {
                            let raw = w.to_str()?;
                            if let Some(widget) = parse_bar_widget(&raw) {
                                items.push(BarItem::Widget(widget));
                            } else {
                                warnings.push(format!("unknown widget '{raw}' in {label}"));
                            }
                        } else {
                            let seg = parse_styled_segment_table(&seg_tbl, Some(label), warnings)?;
                            if !seg.text.is_empty() {
                                items.push(BarItem::Segment(seg));
                            }
                        }
                    }
                    _ => {}
                }
            }
            if items.is_empty() {
                *out = BarSlot::Empty;
            } else {
                *out = BarSlot::Items(items);
            }
        }
        _ => warnings.push(format!("unsupported value for {label}")),
    }
    Ok(())
}

fn parse_styled_segment_table(
    tbl: &Table,
    label: Option<&str>,
    warnings: &mut Vec<String>,
) -> Result<StyledSegment> {
    let text = match tbl.get::<Value>("text")? {
        Value::String(s) => s.to_str()?.to_string(),
        _ => String::new(),
    };
    let fg = match tbl.get::<Value>("fg")? {
        Value::String(s) => {
            let raw = s.to_str()?;
            let parsed = parse_theme_color_ref(&raw);
            if parsed.is_none()
                && let Some(lbl) = label
            {
                warnings.push(format!("invalid fg color '{raw}' in {lbl}"));
            }
            parsed
        }
        _ => None,
    };
    let bg = match tbl.get::<Value>("bg")? {
        Value::String(s) => {
            let raw = s.to_str()?;
            let parsed = parse_theme_color_ref(&raw);
            if parsed.is_none()
                && let Some(lbl) = label
            {
                warnings.push(format!("invalid bg color '{raw}' in {lbl}"));
            }
            parsed
        }
        _ => None,
    };
    let bold = matches!(tbl.get::<Value>("bold")?, Value::Boolean(true));
    let italic = matches!(tbl.get::<Value>("italic")?, Value::Boolean(true));
    let dim = matches!(tbl.get::<Value>("dim")?, Value::Boolean(true));
    Ok(StyledSegment {
        text,
        fg,
        bg,
        bold,
        italic,
        dim,
    })
}

fn build_bar_context_table(lua: &Lua, ctx: &BarContext<'_>) -> mlua::Result<Table> {
    let tbl = lua.create_table()?;
    tbl.set("cwd", ctx.cwd.to_string_lossy().into_owned())?;
    tbl.set("cwd_short", ctx.cwd_short.clone())?;
    if let Some(host) = ctx.remote_host {
        let rem = lua.create_table()?;
        rem.set("host", host)?;
        if let Some(ref target) = ctx.remote_target {
            rem.set("target", target.as_str())?;
        }
        tbl.set("remote", rem)?;
    }
    if let Some(q) = ctx.filter {
        tbl.set("filter", q)?;
    }
    tbl.set("show_hidden", ctx.show_hidden)?;
    tbl.set("sort", ctx.sort_label)?;
    tbl.set("count", ctx.count)?;
    tbl.set("total_count", ctx.total_count)?;
    let index_label = match ctx.index {
        Some(i) => {
            tbl.set("index", i + 1)?;
            format!("{}/{}", i + 1, ctx.count)
        }
        None => "0/0".to_string(),
    };
    tbl.set("index_label", index_label)?;
    tbl.set("marked_count", ctx.marked_count)?;
    tbl.set("busy", ctx.busy)?;
    if let Some(tr) = ctx.transfer {
        let tr_tbl = lua.create_table()?;
        tr_tbl.set("kind", tr.kind.lua_name())?;
        tr_tbl.set("transport", tr.transport.as_str())?;
        tr_tbl.set("is_ssh", tr.is_ssh)?;
        tr_tbl.set("scanning", tr.scanning)?;
        tr_tbl.set("current_item", tr.current_item.as_str())?;
        tr_tbl.set("files_done", tr.files_done)?;
        tr_tbl.set("files_total", tr.files_total)?;
        tr_tbl.set("bytes_done", tr.bytes_done)?;
        tr_tbl.set("bytes_total", tr.bytes_total)?;
        if let Some(pct) = tr.percent() {
            tr_tbl.set("percent", pct)?;
        }
        tr_tbl.set("label", tr.compact_status())?;
        tbl.set("transfer", tr_tbl)?;
    }

    if let Some(mode) = ctx.clipboard_mode
        && ctx.clipboard_count > 0
    {
        let clip_tbl = lua.create_table()?;
        clip_tbl.set("mode", mode)?;
        clip_tbl.set("count", ctx.clipboard_count)?;
        tbl.set("clipboard", clip_tbl)?;
    }

    if let Some(text) = ctx.status_text {
        let st_tbl = lua.create_table()?;
        st_tbl.set("text", text)?;
        st_tbl.set("is_error", ctx.status_is_error)?;
        tbl.set("status", st_tbl)?;
    }

    if let Some(entry) = ctx.selected {
        let sel = lua.create_table()?;
        sel.set("path", entry.path.to_string_lossy().into_owned())?;
        sel.set("name", entry.name.clone())?;
        sel.set("kind", entry.kind.label().to_ascii_lowercase())?;
        sel.set("is_dir", entry.is_dir)?;
        sel.set("is_symlink", entry.is_symlink)?;
        if let Some(ref target) = entry.symlink_target {
            sel.set("symlink_target", target.to_string_lossy().into_owned())?;
        }
        sel.set("size", entry.size)?;
        sel.set("size_human", entry.display_size())?;
        sel.set(
            "perms",
            format_permissions(entry.mode, entry.is_dir, entry.is_symlink),
        )?;
        sel.set("mtime", format_time(entry.modified))?;
        if let Some(ext) = entry.path.extension().and_then(|e| e.to_str()) {
            sel.set("ext", ext.to_ascii_lowercase())?;
        }
        tbl.set("selected", sel)?;
    }

    let theme_tbl = lua.create_table()?;
    theme_tbl.set(
        "bg",
        ctx.theme
            .bg
            .map(color_to_lua_string)
            .unwrap_or_else(|| "none".to_string()),
    )?;
    theme_tbl.set("fg", color_to_lua_string(ctx.theme.fg))?;
    theme_tbl.set("muted", color_to_lua_string(ctx.theme.muted))?;
    theme_tbl.set("accent", color_to_lua_string(ctx.theme.accent))?;
    theme_tbl.set("border", color_to_lua_string(ctx.theme.border))?;
    theme_tbl.set("header_bg", color_to_lua_string(ctx.theme.header_bg))?;
    theme_tbl.set("modal_bg", color_to_lua_string(ctx.theme.modal_bg))?;
    theme_tbl.set("selected_bg", color_to_lua_string(ctx.theme.selected_bg))?;
    theme_tbl.set("dir", color_to_lua_string(ctx.theme.dir))?;
    theme_tbl.set("symlink", color_to_lua_string(ctx.theme.symlink))?;
    theme_tbl.set("image", color_to_lua_string(ctx.theme.image))?;
    theme_tbl.set("video", color_to_lua_string(ctx.theme.video))?;
    theme_tbl.set("audio", color_to_lua_string(ctx.theme.audio))?;
    theme_tbl.set("archive", color_to_lua_string(ctx.theme.archive))?;
    theme_tbl.set("pdf", color_to_lua_string(ctx.theme.pdf))?;
    theme_tbl.set("executable", color_to_lua_string(ctx.theme.executable))?;
    theme_tbl.set("error", color_to_lua_string(ctx.theme.error))?;
    theme_tbl.set("success", color_to_lua_string(ctx.theme.success))?;
    theme_tbl.set("warning", color_to_lua_string(ctx.theme.warning))?;
    tbl.set("theme", theme_tbl)?;
    tbl.set("workspace", ctx.workspace)?;
    if let Some(em) = ctx.editor_mode {
        tbl.set("editor_mode", em)?;
    }
    if let Some(ref buf_name) = ctx.active_buffer_name {
        let buf_tbl = lua.create_table()?;
        buf_tbl.set("name", buf_name.as_str())?;
        buf_tbl.set("dirty", ctx.active_buffer_dirty)?;
        if let Some(line) = ctx.active_buffer_line {
            buf_tbl.set("line", line)?;
        }
        if let Some(col) = ctx.active_buffer_col {
            buf_tbl.set("col", col)?;
        }
        if let Some(lines) = ctx.active_buffer_lines {
            buf_tbl.set("lines", lines)?;
        }
        if let Some(syntax) = ctx.active_buffer_syntax {
            buf_tbl.set("syntax", syntax)?;
        }
        tbl.set("buffer", buf_tbl)?;
    }

    Ok(tbl)
}

fn parse_bar_fn_return(val: Value) -> std::result::Result<Vec<StyledSegment>, String> {
    let mut dummy_warnings = Vec::new();
    match val {
        Value::Nil => Ok(Vec::new()),
        Value::String(s) => Ok(vec![StyledSegment {
            text: s.to_str().map_err(|e| e.to_string())?.to_string(),
            fg: None,
            bg: None,
            bold: false,
            italic: false,
            dim: false,
        }]),
        Value::Table(tbl) => {
            if matches!(tbl.get::<Value>("text"), Ok(Value::String(_))) {
                let seg = parse_styled_segment_table(&tbl, None, &mut dummy_warnings)
                    .map_err(|e| e.to_string())?;
                return Ok(if seg.text.is_empty() {
                    Vec::new()
                } else {
                    vec![seg]
                });
            }
            let mut out = Vec::new();
            for item in tbl.sequence_values::<Value>() {
                match item.map_err(|e| e.to_string())? {
                    Value::String(s) => {
                        let text = s.to_str().map_err(|e| e.to_string())?.to_string();
                        if !text.is_empty() {
                            out.push(StyledSegment {
                                text,
                                fg: None,
                                bg: None,
                                bold: false,
                                italic: false,
                                dim: false,
                            });
                        }
                    }
                    Value::Table(seg_tbl) => {
                        let seg = parse_styled_segment_table(&seg_tbl, None, &mut dummy_warnings)
                            .map_err(|e| e.to_string())?;
                        if !seg.text.is_empty() {
                            out.push(seg);
                        }
                    }
                    _ => {}
                }
            }
            Ok(out)
        }
        _ => Ok(Vec::new()),
    }
}

fn collect_real_watch_dirs(root: &Path, out: &mut Vec<PathBuf>) {
    if !root.exists() {
        return;
    }
    let canon_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    if canon_root.is_dir() {
        push_unique(out, canon_root.clone());
    }

    // Watch init.lua's real parent directory if init.lua is a symlink elsewhere.
    collect_file_real_parent(&root.join("init.lua"), out);

    // Watch lua/ (and any symlinked *.lua files inside it, e.g. lua/palette.lua -> ...).
    let lua_dir = root.join("lua");
    if lua_dir.exists() {
        let canon_lua = fs::canonicalize(&lua_dir).unwrap_or_else(|_| lua_dir.clone());
        if canon_lua.is_dir() {
            push_unique(out, canon_lua.clone());
            collect_lua_symlink_parents(&canon_lua, out);
        }
        if canon_lua != lua_dir && lua_dir.is_dir() {
            collect_lua_symlink_parents(&lua_dir, out);
        }
    }
}

fn collect_lua_symlink_parents(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let canon = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            push_unique(out, canon);
            collect_lua_symlink_parents(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("lua") {
            collect_file_real_parent(&path, out);
        }
    }
}

fn collect_file_real_parent(path: &Path, out: &mut Vec<PathBuf>) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    let resolved = if meta.file_type().is_symlink() {
        fs::canonicalize(path).unwrap_or_else(|_| {
            // Even if target does not exist yet (mid-mv), resolve symlink target parent.
            fs::read_link(path)
                .map(|target| {
                    if target.is_absolute() {
                        target
                    } else {
                        path.parent().unwrap_or(Path::new(".")).join(target)
                    }
                })
                .unwrap_or_else(|_| path.to_path_buf())
        })
    } else {
        fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    };
    if let Some(parent) = resolved.parent() {
        let canon_parent = fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
        if canon_parent.is_dir() {
            push_unique(out, canon_parent);
        }
    }
}

fn resolve_user_root(cli: &CliOverrides) -> Option<PathBuf> {
    if let Some(ref cfg_path) = cli.config_path {
        return cfg_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .or_else(|| Some(PathBuf::from(".")));
    }
    default_config_root()
}

fn resolve_init_path(cli: &CliOverrides, user_root: Option<&Path>) -> Option<PathBuf> {
    if let Some(ref explicit) = cli.config_path {
        return Some(explicit.clone());
    }
    user_root.map(|r| r.join("init.lua"))
}

fn build_initial_runtimepath(user_root: Option<&Path>) -> Vec<PathBuf> {
    let mut base_roots = vec![PathBuf::from("/etc/xdg/fex")];
    if let Some(root) = user_root {
        base_roots.push(root.to_path_buf());
    }
    expand_runtimepath_with_packages(&base_roots)
}

fn expand_runtimepath_with_packages(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut normal = Vec::new();
    let mut after = Vec::new();

    for root in roots {
        if root.file_name().and_then(|n| n.to_str()) == Some("after") {
            push_unique(&mut after, root.clone());
            continue;
        }
        push_unique(&mut normal, root.clone());

        // Discover Neovim-style pack/<group>/start/<plugin> packages.
        let pack_dir = root.join("pack");
        if let Ok(groups) = fs::read_dir(&pack_dir) {
            let mut group_paths: Vec<PathBuf> = groups
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.is_dir())
                .collect();
            group_paths.sort();

            for group in group_paths {
                let start_dir = group.join("start");
                if let Ok(plugins) = fs::read_dir(&start_dir) {
                    let mut plugin_paths: Vec<PathBuf> = plugins
                        .filter_map(|e| e.ok().map(|e| e.path()))
                        .filter(|p| p.is_dir())
                        .collect();
                    plugin_paths.sort();

                    for pkg in plugin_paths {
                        let pkg_after = pkg.join("after");
                        push_unique(&mut normal, pkg);
                        if pkg_after.is_dir() {
                            push_unique(&mut after, pkg_after);
                        }
                    }
                }
            }
        }

        let root_after = root.join("after");
        if root_after.is_dir() {
            push_unique(&mut after, root_after);
        }
    }

    normal.extend(after);
    normal
}

fn push_unique(list: &mut Vec<PathBuf>, item: PathBuf) {
    if !list.contains(&item) {
        list.push(item);
    }
}

fn discover_lua_files_sorted(dir: &Path) -> Vec<PathBuf> {
    let mut result = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return result;
    };
    let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    paths.sort();

    for path in paths {
        if path.is_dir() {
            result.extend(discover_lua_files_sorted(&path));
        } else if path.extension().and_then(|e| e.to_str()) == Some("lua") {
            result.push(path);
        }
    }
    result
}

fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    if raw == "~"
        && let Ok(home) = std::env::var("HOME")
    {
        return PathBuf::from(home);
    }
    PathBuf::from(raw)
}

pub fn format_key_event(key: KeyEvent) -> String {
    let mut prefix = String::new();
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        prefix.push_str("ctrl-");
    }
    if key.modifiers.contains(KeyModifiers::ALT) {
        prefix.push_str("alt-");
    }

    let code_str = match key.code {
        KeyCode::Char(' ') => "space".to_string(),
        KeyCode::Char(c) => {
            if !prefix.is_empty() {
                c.to_ascii_lowercase().to_string()
            } else {
                c.to_string()
            }
        }
        KeyCode::Enter => "enter".to_string(),
        KeyCode::Esc => "esc".to_string(),
        KeyCode::Tab => "tab".to_string(),
        KeyCode::BackTab => "shift-tab".to_string(),
        KeyCode::Backspace => "backspace".to_string(),
        KeyCode::Delete => "delete".to_string(),
        KeyCode::Up => "up".to_string(),
        KeyCode::Down => "down".to_string(),
        KeyCode::Left => "left".to_string(),
        KeyCode::Right => "right".to_string(),
        KeyCode::Home => "home".to_string(),
        KeyCode::End => "end".to_string(),
        KeyCode::PageUp => "pageup".to_string(),
        KeyCode::PageDown => "pagedown".to_string(),
        KeyCode::F(n) => format!("f{n}"),
        _ => return String::new(),
    };

    format!("{prefix}{code_str}")
}

pub fn parse_action_name(name: &str) -> Option<Action> {
    match name.trim().to_ascii_lowercase().as_str() {
        "quit" => Some(Action::Quit),
        "move_down" | "down" => Some(Action::Move(1)),
        "move_up" | "up" => Some(Action::Move(-1)),
        "half_page_down" => Some(Action::Move(15)),
        "half_page_up" => Some(Action::Move(-15)),
        "top" => Some(Action::JumpTop),
        "bottom" => Some(Action::JumpBottom),
        "enter" | "enter_dir" => Some(Action::EnterDir),
        "open" => Some(Action::Open),
        "parent" => Some(Action::GoParent),
        "home" => Some(Action::GoHome),
        "toggle_hidden" => Some(Action::ToggleHidden),
        "cycle_sort" => Some(Action::CycleSort),
        "mark" | "toggle_mark" => Some(Action::ToggleMark),
        "clear_marks" => Some(Action::ClearMarks),
        "yank" | "copy" => Some(Action::YankCopy),
        "cut" => Some(Action::YankCut),
        "paste" => Some(Action::Paste),
        "rsync" | "paste_rsync" => Some(Action::StartRsync),
        "delete" => Some(Action::StartDelete),
        "rename" => Some(Action::StartRename),
        "new_file" => Some(Action::StartNewFile),
        "new_dir" => Some(Action::StartNewDir),
        "scroll_preview_down" => Some(Action::ScrollPreview(8)),
        "scroll_preview_up" => Some(Action::ScrollPreview(-8)),
        "scroll_preview_left" => Some(Action::ScrollPreviewHorizontal(-8)),
        "scroll_preview_right" => Some(Action::ScrollPreviewHorizontal(8)),
        "help" => Some(Action::ToggleHelp),
        "refresh" => Some(Action::Refresh),
        "calc_dir_sizes" | "dir_sizes" => Some(Action::CalcDirSizes),
        "filter" => Some(Action::StartFilter),
        "fuzzy_find" | "fuzzy" => Some(Action::StartFuzzyFind),
        "copy_path" => Some(Action::CopyPath),
        "copy_file" => Some(Action::CopyFile),
        "drag" | "drag_out" => Some(Action::DragOut),
        "subshell" | "shell" => Some(Action::Subshell),
        "ssh" | "ssh_connect" => Some(Action::StartSshConnect),
        "ssh_disconnect" => Some(Action::SshDisconnect),
        "toggle_video_playback" | "video_pause" => Some(Action::ToggleVideoPlayback),
        "toggle_project_mode" | "project_mode" | "edit_mode" => Some(Action::ToggleProjectMode),
        "toggle_sidebar" => Some(Action::ToggleSidebar),
        "toggle_focus" | "focus_other" => Some(Action::ToggleFocus),
        "open_external" => Some(Action::OpenExternal),
        "next_buffer" | "next_tab" => Some(Action::NextBuffer),
        "prev_buffer" | "prev_tab" => Some(Action::PrevBuffer),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Color;
    use tempfile::TempDir;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn loads_registration_config_and_leaves_unmentioned_settings_alone() {
        let dir = TempDir::new().unwrap();
        let init = dir.path().join("init.lua");
        fs::write(
            &init,
            r##"
local fex = require("fex")

fex.show_hidden = true
fex.sort = "size"
fex.pane_ratio = 35
fex.mouse = false
fex.preview = {
  max_lines = 120,
  syntax_theme = "InspiredGitHub",
}
fex.theme = {
  dir = "#89b4fa",
  border = "cyan",
}
fex.keys["f4"] = "toggle_hidden"
"##,
        )
        .unwrap();

        let cli = CliOverrides {
            config_path: Some(init),
            noplugin: true,
            ..Default::default()
        };
        let (rt, cfg) = LuaRuntime::load(&cli).unwrap();
        assert!(rt.startup_warnings.is_empty());
        assert!(cfg.show_hidden);
        assert_eq!(cfg.sort_mode, crate::fs_entry::SortMode::Size);
        assert_eq!(cfg.pane_ratio, 35);
        assert!(!cfg.mouse, "fex.mouse = false turns the mouse off");
        assert_eq!(cfg.preview.max_lines, 120);
        // Unmentioned nested setting stays at default (Rule 1).
        assert_eq!(cfg.preview.max_bytes, 256 * 1024);
        assert_eq!(cfg.preview.syntax_theme, "InspiredGitHub");
        assert_eq!(cfg.theme.dir, Color::Rgb(0x89, 0xb4, 0xfa));
        assert_eq!(cfg.theme.border, Color::Cyan);
        assert_eq!(cfg.editor, None);

        let (outcome, errs) =
            rt.dispatch_key(key(KeyCode::F(4), KeyModifiers::NONE), dir.path(), None);
        assert!(errs.is_empty());
        assert_eq!(outcome, KeyHookOutcome::Action(Action::ToggleHidden));
    }

    #[test]
    fn init_lua_error_is_fatal_and_reports_file_and_line() {
        let dir = TempDir::new().unwrap();
        let init = dir.path().join("init.lua");
        fs::write(&init, "local fex = require('fex')\nerror('boom')\n").unwrap();

        let cli = CliOverrides {
            config_path: Some(init.clone()),
            noplugin: true,
            ..Default::default()
        };
        let err = match LuaRuntime::load(&cli) {
            Ok(_) => panic!("expected init.lua error to be fatal"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("init.lua:2"), "unexpected error: {err}");
        assert!(err.contains("boom"));
    }

    #[test]
    fn handler_errors_are_isolated_and_remaining_handlers_run() {
        let dir = TempDir::new().unwrap();
        let init = dir.path().join("init.lua");
        fs::write(
            &init,
            r#"
local fex = require("fex")

fex.on.cd(function(ev)
  fex.notify("first:" .. ev.cwd)
end)

fex.on.cd(function()
  error("broken handler")
end)

fex.on.cd(function(ev)
  fex.notify("third:" .. ev.prev)
end)
"#,
        )
        .unwrap();

        let cli = CliOverrides {
            config_path: Some(init),
            noplugin: true,
            ..Default::default()
        };
        let (rt, _) = LuaRuntime::load(&cli).unwrap();
        let errs = rt.dispatch_cd(Path::new("/tmp/a"), Path::new("/tmp/b"));
        assert_eq!(errs.len(), 1);
        assert!(errs[0].contains("on.cd #2"));

        let cmds = rt.drain_commands();
        assert_eq!(cmds.len(), 2);
        assert!(matches!(&cmds[0], LuaHostCommand::Notify(s) if s == "first:/tmp/a"));
        assert!(matches!(&cmds[1], LuaHostCommand::Notify(s) if s == "third:/tmp/b"));
    }

    #[test]
    fn runtimepath_discovers_lua_plugin_pack_and_after_in_order() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("lua")).unwrap();
        fs::create_dir_all(root.join("plugin")).unwrap();
        fs::create_dir_all(root.join("pack/bundle/start/myplug/plugin")).unwrap();
        fs::create_dir_all(root.join("after/plugin")).unwrap();

        // lua/ helper is required, never auto-run.
        fs::write(
            root.join("lua/helper.lua"),
            r#"
local M = {}
M.tag = "from-helper"
return M
"#,
        )
        .unwrap();

        // Broken plugin must be reported without stopping subsequent plugins.
        fs::write(root.join("plugin/01_bad.lua"), "error('plugin broke')\n").unwrap();

        fs::write(
            root.join("plugin/02_good.lua"),
            r#"
local fex = require("fex")
local h = require("helper")
fex.keys["f5"] = "refresh"
fex.notify("plugin:" .. h.tag)
"#,
        )
        .unwrap();

        fs::write(
            root.join("pack/bundle/start/myplug/plugin/pkg.lua"),
            r#"
local fex = require("fex")
fex.keys["f5"] = "cycle_sort"
fex.notify("pack")
"#,
        )
        .unwrap();

        // after/ runs last and overrides the keyed binding idempotently.
        fs::write(
            root.join("after/plugin/override.lua"),
            r#"
local fex = require("fex")
fex.keys["f5"] = "toggle_hidden"
fex.notify("after")
"#,
        )
        .unwrap();

        let init = root.join("init.lua");
        fs::write(&init, "local fex = require('fex')\nfex.notify('init')\n").unwrap();

        let cli = CliOverrides {
            config_path: Some(init),
            ..Default::default()
        };
        let (rt, _) = LuaRuntime::load(&cli).unwrap();
        assert_eq!(rt.startup_warnings.len(), 1);
        assert!(rt.startup_warnings[0].contains("01_bad.lua"));

        let msgs: Vec<String> = rt
            .drain_commands()
            .into_iter()
            .filter_map(|c| match c {
                LuaHostCommand::Notify(s) => Some(s),
                _ => None,
            })
            .collect();
        assert_eq!(msgs, vec!["init", "plugin:from-helper", "pack", "after"]);

        let (outcome, errs) = rt.dispatch_key(key(KeyCode::F(5), KeyModifiers::NONE), root, None);
        assert!(errs.is_empty());
        assert_eq!(outcome, KeyHookOutcome::Action(Action::ToggleHidden));
    }

    #[test]
    fn open_hooks_and_keyed_openers_follow_return_contract() {
        let dir = TempDir::new().unwrap();
        let pdf = dir.path().join("doc.pdf");
        fs::write(&pdf, "%PDF-1.7").unwrap();
        let entry = FileEntry::from_path(pdf.clone()).unwrap();

        let init = dir.path().join("init.lua");
        fs::write(
            &init,
            r#"
local fex = require("fex")

fex.on.open(function(e)
  if e.ext == "txt" then
    return { command = "less", terminal = true }
  end
  -- nil means not mine, carry on
end)

fex.openers["pdf"] = { command = "zathura", args = { "--fork" }, terminal = false }
"#,
        )
        .unwrap();

        let cli = CliOverrides {
            config_path: Some(init),
            noplugin: true,
            ..Default::default()
        };
        let (rt, _) = LuaRuntime::load(&cli).unwrap();
        let (outcome, errs) = rt.dispatch_open(&entry);
        assert!(errs.is_empty());
        assert_eq!(
            outcome,
            OpenHookOutcome::Command {
                program: "zathura".to_string(),
                args: vec!["--fork".to_string(), pdf.to_string_lossy().into_owned()],
                terminal: false,
            }
        );
    }

    #[test]
    fn bytecode_chunks_are_rejected() {
        let dir = TempDir::new().unwrap();
        let init = dir.path().join("init.lua");
        // Lua 5.4 bytecode signature: \x1bLua
        fs::write(&init, b"\x1bLua\x54\x00").unwrap();

        let cli = CliOverrides {
            config_path: Some(init),
            noplugin: true,
            ..Default::default()
        };
        assert!(LuaRuntime::load(&cli).is_err());
    }

    #[test]
    fn example_init_lua_loads_cleanly() {
        let example = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples/init.lua");
        let cli = CliOverrides {
            config_path: Some(example),
            noplugin: true,
            ..Default::default()
        };
        let (rt, cfg) = LuaRuntime::load(&cli).unwrap();
        assert!(rt.startup_warnings.is_empty(), "{:?}", rt.startup_warnings);
        assert_eq!(cfg.pane_ratio, 45);
        assert!(cfg.mouse, "the mouse is on by default");
        assert_eq!(cfg.preview.max_lines, 300);
    }

    #[test]
    fn hot_reload_re_reads_mv_palette_without_reregistering_live_hooks() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let lua_dir = root.join("lua");
        fs::create_dir_all(&lua_dir).unwrap();

        let palette = lua_dir.join("palette.lua");
        fs::write(
            &palette,
            "return { dir = '#112233', accent = '#445566', bg = '#010203' }\n",
        )
        .unwrap();

        let init = root.join("init.lua");
        fs::write(
            &init,
            r#"
local fex = require("fex")
local ok, p = pcall(require, "palette")
if ok then
  fex.theme = {
    bg = p.bg,
    dir = p.dir,
    accent = p.accent,
  }
end
fex.show_hidden = false
fex.keys["f6"] = "refresh"
fex.on.cd(function(ev)
  fex.notify("cd:" .. ev.cwd)
end)
"#,
        )
        .unwrap();

        let cli = CliOverrides {
            config_path: Some(init),
            noplugin: true,
            ..Default::default()
        };

        let (live_rt, mut cfg) = LuaRuntime::load(&cli).unwrap();
        assert_eq!(cfg.theme.dir, Color::Rgb(0x11, 0x22, 0x33));
        assert_eq!(cfg.theme.accent, Color::Rgb(0x44, 0x55, 0x66));
        assert_eq!(cfg.theme.bg, Some(Color::Rgb(0x01, 0x02, 0x03)));

        // Simulate user toggling show_hidden mid-session.
        cfg.show_hidden = true;

        // Atomically replace palette.lua via mv, as theme switchers do.
        let tmp = lua_dir.join("palette.lua.tmp");
        fs::write(
            &tmp,
            "return { dir = '#aabbcc', accent = '#ddeeff', bg = 'none' }\n",
        )
        .unwrap();
        fs::rename(&tmp, &palette).unwrap();

        let (fresh_cfg, _bar_eval, warnings, _) = LuaRuntime::reload_safe_settings(&cli).unwrap();
        assert!(warnings.is_empty());
        cfg.apply_safe_reload(fresh_cfg);

        // Theme updated from new palette, while in-session show_hidden stayed true.
        assert_eq!(cfg.theme.dir, Color::Rgb(0xaa, 0xbb, 0xcc));
        assert_eq!(cfg.theme.accent, Color::Rgb(0xdd, 0xee, 0xff));
        assert_eq!(cfg.theme.bg, None);
        assert!(cfg.show_hidden);

        // Live runtime hooks were NOT duplicated or re-registered.
        let errs = live_rt.dispatch_cd(Path::new("/tmp"), Path::new("/"));
        assert!(errs.is_empty());
        assert_eq!(live_rt.drain_commands().len(), 1);
    }

    #[test]
    fn watch_dirs_follow_symlinked_palette_to_real_parent_dir() {
        let config_dir = TempDir::new().unwrap();
        let theme_dir = TempDir::new().unwrap();
        let lua_dir = config_dir.path().join("lua");
        fs::create_dir_all(&lua_dir).unwrap();

        let real_palette = theme_dir.path().join("palette.lua");
        fs::write(&real_palette, "return { dir = '#123456' }\n").unwrap();
        std::os::unix::fs::symlink(&real_palette, lua_dir.join("palette.lua")).unwrap();

        let init = config_dir.path().join("init.lua");
        fs::write(&init, "local fex = require('fex')\n").unwrap();

        let cli = CliOverrides {
            config_path: Some(init),
            noplugin: true,
            ..Default::default()
        };
        let (rt, _) = LuaRuntime::load(&cli).unwrap();
        let dirs = rt.config_watch_dirs(&cli);

        let canon_theme_dir = fs::canonicalize(theme_dir.path()).unwrap();
        let canon_lua_dir = fs::canonicalize(&lua_dir).unwrap();
        assert!(
            dirs.contains(&canon_theme_dir),
            "missing real target dir: {dirs:?}"
        );
        assert!(dirs.contains(&canon_lua_dir), "missing lua dir: {dirs:?}");
    }

    #[test]
    fn parses_drop_action_and_drag_cmd_settings() {
        let dir = TempDir::new().unwrap();
        let init = dir.path().join("init.lua");
        fs::write(
            &init,
            r#"
local fex = require("fex")
fex.drop_action = "copy"
fex.drag_cmd = { command = "ripdrag", args = { "-a", "-x" } }
"#,
        )
        .unwrap();

        let cli = CliOverrides {
            config_path: Some(init),
            noplugin: true,
            ..Default::default()
        };
        let (rt, cfg) = LuaRuntime::load(&cli).unwrap();
        assert!(rt.startup_warnings.is_empty());
        assert_eq!(cfg.drop_action, crate::config::DropAction::Copy);
        assert_eq!(
            cfg.drag_cmd,
            Some(DragCommand {
                program: "ripdrag".to_string(),
                args: vec!["-a".to_string(), "-x".to_string()],
            })
        );
    }

    #[test]
    fn parses_ui_layout_and_evaluates_custom_bar_functions_with_hot_reload() {
        let dir = TempDir::new().unwrap();
        let init = dir.path().join("init.lua");
        fs::write(
            &init,
            r##"
local fex = require("fex")
fex.theme = { accent = "#7aa2f7" }
fex.ui = {
  panes = { "parent", "list", "preview" },
  pane_ratios = { 20, 35, 45 },
  pane_gap = 1,
  padding = { x = 1, y = 0 },
  borders = "sides",
  titles = "center",
  list = {
    columns = { "mark", "icon", "name", "perms", "size" },
    cursor = "▌ ",
    show_symlink_target = false,
  },
  icons = { dir = "D " },
}
fex.header.show = false
fex.status.position = "bottom"
fex.status.separator = " | "
fex.status.left = {
  { text = " FEX ", bg = "accent", fg = "bg", bold = true },
  "cwd",
}
fex.status.right = function(ctx)
  return {
    { text = " " .. ctx.cwd_short .. " ", fg = ctx.theme.accent, bold = true },
    { text = ctx.index_label },
  }
end
fex.status.center = function()
  error("boom in center bar")
end
"##,
        )
        .unwrap();

        let cli = CliOverrides {
            config_path: Some(init.clone()),
            noplugin: true,
            ..Default::default()
        };
        let (rt, cfg) = LuaRuntime::load(&cli).unwrap();
        assert!(rt.startup_warnings.is_empty(), "{:?}", rt.startup_warnings);
        assert_eq!(
            cfg.ui.panes,
            vec![
                crate::config::PaneKind::Parent,
                crate::config::PaneKind::List,
                crate::config::PaneKind::Preview
            ]
        );
        assert_eq!(cfg.ui.pane_gap, 1);
        assert_eq!(cfg.ui.padding_x, 1);
        assert_eq!(cfg.ui.borders, crate::config::BorderStyle::Sides);
        assert_eq!(cfg.ui.titles, TitleAlignment::Center);
        assert_eq!(cfg.ui.list.cursor, "▌ ");
        assert!(!cfg.ui.list.show_symlink_target);
        assert_eq!(cfg.ui.icons.dir, "D ");
        assert!(!cfg.header.show);
        assert_eq!(cfg.status.separator, " | ");
        assert_eq!(cfg.status.right, BarSlot::LuaFn(BarSlotId::StatusRight));

        let bar_eval = rt.bar_evaluator();
        let ctx = BarContext {
            cwd: Path::new("/tmp/demo"),
            cwd_short: "/tmp/demo".to_string(),
            remote_host: None,
            remote_target: None,
            filter: None,
            show_hidden: false,
            sort_label: "name",
            count: 5,
            total_count: 5,
            index: Some(1),
            marked_count: 0,
            busy: false,
            transfer: None,
            clipboard_mode: None,
            clipboard_count: 0,
            status_text: None,
            status_is_error: false,
            selected: None,
            theme: &cfg.theme,
            workspace: "explorer",
            editor_mode: None,
            active_buffer_name: None,
            active_buffer_dirty: false,
            active_buffer_line: None,
            active_buffer_col: None,
            active_buffer_lines: None,
            active_buffer_syntax: None,
        };
        let segs = bar_eval.eval_slot(BarSlotId::StatusRight, &ctx).unwrap();
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].text, " /tmp/demo ");
        assert_eq!(segs[1].text, "2/5");

        // Error in a bar function is isolated via pcall and returned cleanly as Err.
        let err = bar_eval
            .eval_slot(BarSlotId::StatusCenter, &ctx)
            .unwrap_err();
        assert!(err.contains("boom in center bar"));

        // Hot-reload swaps the bar evaluator too.
        fs::write(
            &init,
            r#"
local fex = require("fex")
fex.status.right = function() return { { text = "reloaded" } } end
"#,
        )
        .unwrap();
        let (_fresh_cfg, fresh_eval, warnings, _) = LuaRuntime::reload_safe_settings(&cli).unwrap();
        assert!(warnings.is_empty());
        let segs2 = fresh_eval.eval_slot(BarSlotId::StatusRight, &ctx).unwrap();
        assert_eq!(segs2.len(), 1);
        assert_eq!(segs2[0].text, "reloaded");
    }

    #[test]
    fn parses_ssh_config_and_exposes_remote_in_bar_context() {
        let dir = TempDir::new().unwrap();
        let init = dir.path().join("init.lua");
        fs::write(
            &init,
            r##"
local fex = require("fex")
fex.ssh = {
  hosts = { "prod", "pi@10.0.0.5" },
  max_preview_bytes = 1048576,
  video_autoplay = true,
  edit_mode = "remote",
  control_persist = 120,
}
fex.status.left = function(ctx)
  if ctx.remote then
    return { { text = "SSH:" .. ctx.remote.host } }
  end
  return { { text = "LOCAL" } }
end
"##,
        )
        .unwrap();

        let cli = CliOverrides {
            config_path: Some(init),
            noplugin: true,
            ..Default::default()
        };
        let (rt, cfg) = LuaRuntime::load(&cli).unwrap();
        assert!(rt.startup_warnings.is_empty(), "{:?}", rt.startup_warnings);
        assert_eq!(cfg.ssh.hosts, vec!["prod", "pi@10.0.0.5"]);
        assert_eq!(cfg.ssh.max_preview_bytes, 1_048_576);
        assert!(cfg.ssh.video_autoplay);
        assert_eq!(cfg.ssh.edit_mode, crate::config::SshEditMode::Remote);
        assert_eq!(cfg.ssh.control_persist, 120);

        let eval = rt.bar_evaluator();
        let ctx = BarContext {
            cwd: Path::new("/etc"),
            cwd_short: "prod:/etc".to_string(),
            remote_host: Some("prod"),
            remote_target: Some("alice@prod".to_string()),
            filter: None,
            show_hidden: false,
            sort_label: "name",
            count: 1,
            total_count: 1,
            index: Some(0),
            marked_count: 0,
            busy: false,
            transfer: None,
            clipboard_mode: None,
            clipboard_count: 0,
            status_text: None,
            status_is_error: false,
            selected: None,
            theme: &cfg.theme,
            workspace: "explorer",
            editor_mode: None,
            active_buffer_name: None,
            active_buffer_dirty: false,
            active_buffer_line: None,
            active_buffer_col: None,
            active_buffer_lines: None,
            active_buffer_syntax: None,
        };
        let segs = eval.eval_slot(BarSlotId::StatusLeft, &ctx).unwrap();
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].text, "SSH:prod");
    }

    #[test]
    fn parses_project_config_and_dispatches_mode_change() {
        let dir = TempDir::new().unwrap();
        let init = dir.path().join("init.lua");
        fs::write(
            &init,
            r##"
local fex = require("fex")
fex.project = {
  sidebar = "right",
  sidebar_ratio = 30,
  show_sidebar = false,
  open_on_enter = false,
  line_numbers = "absolute",
  tab_width = 2,
  expand_tabs = false,
}
fex.on.mode_change(function(ev)
  fex.notify(ev.prev_workspace .. "->" .. ev.workspace .. ":" .. (ev.editor_mode or "none"))
end)
fex.status.left = function(ctx)
  if ctx.workspace == "project" and ctx.buffer then
    return { { text = ctx.editor_mode .. ":" .. ctx.buffer.name .. ":" .. tostring(ctx.buffer.line) } }
  end
  return { { text = ctx.workspace } }
end
"##,
        )
        .unwrap();

        let cli = CliOverrides {
            config_path: Some(init),
            noplugin: true,
            ..Default::default()
        };
        let (rt, cfg) = LuaRuntime::load(&cli).unwrap();
        assert!(rt.startup_warnings.is_empty(), "{:?}", rt.startup_warnings);
        assert_eq!(cfg.project.sidebar, crate::config::SidebarSide::Right);
        assert_eq!(cfg.project.sidebar_ratio, 30);
        assert!(!cfg.project.show_sidebar);
        assert!(!cfg.project.open_on_enter);
        assert_eq!(
            cfg.project.line_numbers,
            crate::config::LineNumberMode::Absolute
        );
        assert_eq!(cfg.project.tab_width, 2);
        assert!(!cfg.project.expand_tabs);

        let errs = rt.dispatch_mode_change(
            "project",
            "explorer",
            Some("normal"),
            dir.path(),
            Some(dir.path()),
        );
        assert!(errs.is_empty());
        let cmds = rt.drain_commands();
        assert!(matches!(
            cmds.as_slice(),
            [LuaHostCommand::Notify(msg)] if msg == "explorer->project:normal"
        ));

        let eval = rt.bar_evaluator();
        let ctx = BarContext {
            cwd: dir.path(),
            cwd_short: "demo".to_string(),
            remote_host: None,
            remote_target: None,
            filter: None,
            show_hidden: false,
            sort_label: "name",
            count: 1,
            total_count: 1,
            index: Some(0),
            marked_count: 0,
            busy: false,
            transfer: None,
            clipboard_mode: None,
            clipboard_count: 0,
            status_text: None,
            status_is_error: false,
            selected: None,
            theme: &cfg.theme,
            workspace: "project",
            editor_mode: Some("insert"),
            active_buffer_name: Some("main.rs".to_string()),
            active_buffer_dirty: true,
            active_buffer_line: Some(42),
            active_buffer_col: Some(7),
            active_buffer_lines: Some(100),
            active_buffer_syntax: Some("Rust"),
        };
        let segs = eval.eval_slot(BarSlotId::StatusLeft, &ctx).unwrap();
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].text, "insert:main.rs:42");
    }

    #[test]
    fn dispatches_editor_keys_buf_events_and_editor_host_commands() {
        let dir = TempDir::new().unwrap();
        let init = dir.path().join("init.lua");
        fs::write(
            &init,
            r##"
local fex = require("fex")

fex.editor_keys.normal["f2"] = "save"
fex.editor_keys.normal["alt-q"] = ":wq"
fex.editor_keys.insert["f3"] = function(ev)
  fex.save_buffer()
  fex.notify("saved:" .. ev.mode .. ":" .. ev.buffer.name)
end
fex.editor_keys.visual["f4"] = function()
  return { pass = true }
end

fex.on.editor_key(function(ev)
  if ev.key == "f9" then
    return { command = ":noh" }
  end
end)

fex.on.buf_open(function(buf)
  fex.notify("open:" .. buf.name .. ":" .. buf.syntax)
end)

fex.on.buf_save(function(buf)
  fex.notify("save:" .. buf.name .. ":" .. tostring(buf.line))
end)

fex.keys["f6"] = function()
  fex.open_buffer("README.md")
  fex.editor_cmd("10")
end
"##,
        )
        .unwrap();

        let cli = CliOverrides {
            config_path: Some(init),
            noplugin: true,
            ..Default::default()
        };
        let (rt, _) = LuaRuntime::load(&cli).unwrap();
        assert!(rt.startup_warnings.is_empty(), "{:?}", rt.startup_warnings);

        let sample_path = dir.path().join("demo.rs");
        let buf_info = EditorBufferInfo {
            name: "demo.rs".to_string(),
            path: Some(sample_path.as_path()),
            remote_path: None,
            dirty: true,
            line: 12,
            col: 4,
            lines: 80,
            syntax: "Rust",
        };

        // Named action string in normal mode.
        let (out, errs) = rt.dispatch_editor_key(
            key(KeyCode::F(2), KeyModifiers::NONE),
            "normal",
            dir.path(),
            Some(dir.path()),
            Some(&buf_info),
        );
        assert!(errs.is_empty());
        assert_eq!(out, EditorKeyHookOutcome::NamedAction("save".to_string()));

        // Ex command string in normal mode.
        let (out, errs) = rt.dispatch_editor_key(
            key(KeyCode::Char('q'), KeyModifiers::ALT),
            "normal",
            dir.path(),
            Some(dir.path()),
            Some(&buf_info),
        );
        assert!(errs.is_empty());
        assert_eq!(out, EditorKeyHookOutcome::EditorCmd("wq".to_string()));

        // Lua function in insert mode queues host commands.
        let (out, errs) = rt.dispatch_editor_key(
            key(KeyCode::F(3), KeyModifiers::NONE),
            "insert",
            dir.path(),
            Some(dir.path()),
            Some(&buf_info),
        );
        assert!(errs.is_empty());
        assert_eq!(out, EditorKeyHookOutcome::Handled);
        let cmds = rt.drain_commands();
        assert!(matches!(cmds.first(), Some(LuaHostCommand::SaveBuffer(None))));
        assert!(matches!(
            cmds.get(1),
            Some(LuaHostCommand::Notify(msg)) if msg == "saved:insert:demo.rs"
        ));

        // Returning `{ pass = true }` lets built-in editor key handler run.
        let (out, errs) = rt.dispatch_editor_key(
            key(KeyCode::F(4), KeyModifiers::NONE),
            "visual",
            dir.path(),
            Some(dir.path()),
            Some(&buf_info),
        );
        assert!(errs.is_empty());
        assert_eq!(out, EditorKeyHookOutcome::Pass);

        // Repeatable fex.on.editor_key interceptor runs first.
        let (out, errs) = rt.dispatch_editor_key(
            key(KeyCode::F(9), KeyModifiers::NONE),
            "normal",
            dir.path(),
            Some(dir.path()),
            Some(&buf_info),
        );
        assert!(errs.is_empty());
        assert_eq!(out, EditorKeyHookOutcome::EditorCmd("noh".to_string()));

        // buf_open and buf_save lifecycle hooks.
        assert!(rt.dispatch_buf_open(&buf_info).is_empty());
        assert!(rt.dispatch_buf_save(&buf_info).is_empty());
        let cmds = rt.drain_commands();
        assert!(matches!(
            cmds.as_slice(),
            [LuaHostCommand::Notify(a), LuaHostCommand::Notify(b)]
                if a == "open:demo.rs:Rust" && b == "save:demo.rs:12"
        ));

        // Explorer-mode fex.keys can call fex.open_buffer + fex.editor_cmd.
        let (k_out, k_errs) =
            rt.dispatch_key(key(KeyCode::F(6), KeyModifiers::NONE), dir.path(), None);
        assert!(k_errs.is_empty());
        assert_eq!(k_out, KeyHookOutcome::Handled);
        let cmds = rt.drain_commands();
        assert!(matches!(
            cmds.as_slice(),
            [LuaHostCommand::OpenBuffer(p), LuaHostCommand::EditorCommand(c)]
                if p == Path::new("README.md") && c == "10"
        ));
    }

    #[test]
    fn parses_syntax_colors_and_lsp_server_configs() {
        let dir = TempDir::new().unwrap();
        let init = dir.path().join("init.lua");
        fs::write(
            &init,
            r##"
local fex = require("fex")
fex.preview.syntax_theme = "fex"
fex.syntax = {
  keyword = "#cba6f7",
  comment = "muted",
  func = "dir",
}
fex.lsp = {
  rust = { cmd = { "rust-analyzer" } },
  nix = { cmd = "nil", root_markers = { "flake.nix" } },
}
"##,
        )
        .unwrap();

        let cli = CliOverrides {
            config_path: Some(init),
            noplugin: true,
            ..Default::default()
        };
        let (rt, cfg) = LuaRuntime::load(&cli).unwrap();
        assert!(rt.startup_warnings.is_empty(), "{:?}", rt.startup_warnings);
        assert_eq!(cfg.preview.syntax_theme, "fex");
        assert!(cfg.syntax.keyword.is_some());
        assert!(cfg.syntax.comment.is_some());
        assert!(cfg.syntax.func.is_some());
        assert_eq!(cfg.lsp["rust"].cmd, vec!["rust-analyzer"]);
        assert_eq!(cfg.lsp["rust"].extensions, vec!["rs"]);
        assert_eq!(cfg.lsp["nix"].cmd, vec!["nil"]);
        assert_eq!(cfg.lsp["nix"].root_markers, vec!["flake.nix"]);
    }
}
