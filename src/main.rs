mod app;
mod config;
mod dir_size;
mod fs_entry;
mod input;
mod ops;
mod preview;
mod ui;

use std::io::{self, Stdout};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, anyhow};
use clap::Parser;
use crossterm::event::{Event, EventStream, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures::StreamExt;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui_image::picker::Picker;
use tokio::sync::mpsc;

use crate::app::{App, InputMode, PromptKind, TaskResult};
use crate::config::lua_runtime::{KeyHookOutcome, LuaHostCommand, LuaRuntime, OpenHookOutcome};
use crate::config::{CliOverrides, Config, parse_sort_mode, resolve_default_editor};
use crate::dir_size::{DirSizeRequest, spawn_dir_size_worker};
use crate::fs_entry::{FileEntry, FileKind};
use crate::input::{Action, map_key_event};
use crate::ops::Clipboard;
use crate::preview::spawn_preview_worker;

#[derive(Debug, Parser)]
#[command(
    name = "fex",
    version,
    about = "Fast async 2-pane terminal file manager"
)]
struct Cli {
    /// Starting directory (defaults to current working directory)
    path: Option<PathBuf>,

    /// Write the last visited directory to this file on exit (for shell cd wrappers)
    #[arg(long)]
    cwd_file: Option<PathBuf>,

    /// Load a specific Lua config file instead of ~/.config/fex/init.lua
    #[arg(long)]
    config: Option<PathBuf>,

    /// Load init.lua, but skip plugin/ and after/plugin/ discovery
    #[arg(long)]
    noplugin: bool,

    /// Start with default settings, skipping init.lua and all plugins
    #[arg(long)]
    clean: bool,

    /// Show hidden files at startup (overrides fex.show_hidden)
    #[arg(long)]
    show_hidden: bool,

    /// Initial sort mode: name, size, mtime, or ext (overrides fex.sort)
    #[arg(long)]
    sort: Option<String>,
}

fn install_panic_hook() {
    let original = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
        original(info);
    }));
}

fn setup_terminal() -> Result<Terminal<CrosstermBackend<Stdout>>> {
    enable_raw_mode().context("failed to enable terminal raw mode")?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen).context("failed to enter alternate screen")?;
    let backend = CrosstermBackend::new(stdout);
    Terminal::new(backend).context("failed to initialize ratatui terminal")
}

fn restore_terminal(terminal: &mut Terminal<CrosstermBackend<Stdout>>) {
    let _ = disable_raw_mode();
    let _ = execute!(terminal.backend_mut(), LeaveAlternateScreen);
    let _ = terminal.show_cursor();
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    let sort_override = match cli.sort {
        Some(ref raw) => Some(parse_sort_mode(raw).ok_or_else(|| {
            anyhow!("invalid --sort value '{raw}' (expected: name, size, mtime, ext)")
        })?),
        None => None,
    };

    let cli_overrides = CliOverrides {
        config_path: cli.config,
        noplugin: cli.noplugin,
        clean: cli.clean,
        show_hidden: cli.show_hidden.then_some(true),
        sort_mode: sort_override,
    };

    // Load init.lua and runtimepath plugins before entering raw mode so load-time
    // errors report file:line cleanly to stderr.
    let (lua, config) = LuaRuntime::load(&cli_overrides)?;

    let start_dir = match cli.path {
        Some(p) if p.is_dir() => p,
        Some(p) => p
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(".")),
        None => std::env::current_dir().context("failed to determine current directory")?,
    };

    install_panic_hook();
    let mut terminal = setup_terminal()?;

    // Query terminal graphics protocol (Kitty / Sixel / iTerm2) after entering raw mode;
    // gracefully fall back to Unicode half-blocks if unsupported or unresponsive.
    let picker = Picker::from_query_stdio().unwrap_or_else(|_| Picker::halfblocks());

    let final_cwd = run_app(&mut terminal, start_dir, config, lua, picker).await;
    restore_terminal(&mut terminal);

    let final_cwd = final_cwd?;
    if let Some(cwd_file) = cli.cwd_file {
        std::fs::write(&cwd_file, final_cwd.to_string_lossy().as_bytes())
            .with_context(|| format!("failed to write cwd file {}", cwd_file.display()))?;
    }

    Ok(())
}

async fn run_app(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    start_dir: PathBuf,
    config: Config,
    lua: LuaRuntime,
    picker: Picker,
) -> Result<PathBuf> {
    let preview_cfg = config.preview.clone();
    let mut app = App::new(start_dir, config)?;
    let (preview_tx, mut preview_rx) = spawn_preview_worker(picker, preview_cfg);
    let (dir_size_tx, mut dir_size_rx) = spawn_dir_size_worker();
    let (op_tx, mut op_rx) = mpsc::unbounded_channel::<TaskResult>();

    if let Some(first_warn) = lua.startup_warnings.first() {
        app.set_error(format!("Config warning: {first_warn}"));
    }

    // Apply any commands queued during init.lua / plugin startup.
    let _ = apply_lua_commands(&mut app, &lua, &preview_tx, &dir_size_tx, &op_tx);

    if let Some(req) = app.make_preview_request() {
        let _ = preview_tx.send(req);
    }
    let _ = dir_size_tx.send(app.make_dir_size_request(false));
    if let Some(entry) = app.selected_entry().cloned() {
        let errs = lua.dispatch_select(&entry);
        report_lua_errors(&mut app, &errs);
        let _ = apply_lua_commands(&mut app, &lua, &preview_tx, &dir_size_tx, &op_tx);
    }

    let mut events = EventStream::new();

    loop {
        terminal.draw(|frame| ui::draw(frame, &mut app))?;

        if app.should_quit {
            break;
        }

        tokio::select! {
            maybe_event = events.next() => {
                let Some(Ok(event)) = maybe_event else {
                    break;
                };
                match event {
                    Event::Key(key) => {
                        if key.kind == KeyEventKind::Release {
                            continue;
                        }
                        app.clear_status();

                        let mut open_target: Option<OpenSpec> = None;

                        if matches!(app.mode, InputMode::Normal) {
                            let (hook_outcome, errs) =
                                lua.dispatch_key(key, &app.cwd, app.selected_entry());
                            report_lua_errors(&mut app, &errs);

                            let cmd_open = apply_lua_commands(
                                &mut app,
                                &lua,
                                &preview_tx,
                                &dir_size_tx,
                                &op_tx,
                            );
                            if cmd_open.is_some() {
                                open_target = cmd_open;
                            }

                            match hook_outcome {
                                KeyHookOutcome::Handled => {}
                                KeyHookOutcome::Action(act) => {
                                    open_target = handle_action(
                                        &mut app,
                                        &lua,
                                        act,
                                        &preview_tx,
                                        &dir_size_tx,
                                        &op_tx,
                                    )
                                    .or(open_target);
                                }
                                KeyHookOutcome::Pass => {
                                    let action = map_key_event(key, &app.mode);
                                    open_target = handle_action(
                                        &mut app,
                                        &lua,
                                        action,
                                        &preview_tx,
                                        &dir_size_tx,
                                        &op_tx,
                                    )
                                    .or(open_target);
                                }
                            }
                        } else {
                            let action = map_key_event(key, &app.mode);
                            open_target = handle_action(
                                &mut app,
                                &lua,
                                action,
                                &preview_tx,
                                &dir_size_tx,
                                &op_tx,
                            );
                        }

                        if let Some(spec) = open_target {
                            // Drop EventStream while an interactive terminal command owns stdin.
                            if spec.terminal {
                                drop(events);
                                run_open_spec(terminal, &mut app, &spec);
                                events = EventStream::new();
                                if let Some(req) = app.make_preview_request() {
                                    let _ = preview_tx.send(req);
                                }
                            } else {
                                run_open_spec(terminal, &mut app, &spec);
                            }
                        }
                    }
                    Event::Resize(_, _) => {
                        // Ratatui redraws cleanly on next loop iteration.
                    }
                    _ => {}
                }
            }
            Some(preview_res) = preview_rx.recv() => {
                app.apply_preview_result(preview_res);
            }
            Some(dir_size_update) = dir_size_rx.recv() => {
                app.apply_dir_size_update(dir_size_update);
            }
            Some(task_res) = op_rx.recv() => {
                if app.apply_task_result(task_res) {
                    if let Some(req) = app.make_preview_request() {
                        let _ = preview_tx.send(req);
                    }
                    let _ = dir_size_tx.send(app.make_dir_size_request(false));
                }
            }
        }
    }

    Ok(app.cwd)
}

struct OpenSpec {
    program: String,
    args: Vec<String>,
    terminal: bool,
    reload_path: Option<PathBuf>,
}

fn report_lua_errors(app: &mut App, errors: &[String]) {
    if let Some(first) = errors.first() {
        app.set_error(format!("Lua: {first}"));
    }
}

fn apply_lua_commands(
    app: &mut App,
    lua: &LuaRuntime,
    preview_tx: &mpsc::UnboundedSender<preview::PreviewRequest>,
    dir_size_tx: &mpsc::UnboundedSender<DirSizeRequest>,
    op_tx: &mpsc::UnboundedSender<TaskResult>,
) -> Option<OpenSpec> {
    let mut pending_open = None;
    for cmd in lua.drain_commands() {
        match cmd {
            LuaHostCommand::Cd(path) => {
                let prev = app.cwd.clone();
                match app.change_dir(path, None) {
                    Ok(()) => {
                        if app.cwd != prev {
                            let errs = lua.dispatch_cd(&app.cwd, &prev);
                            report_lua_errors(app, &errs);
                            let _ = dir_size_tx.send(app.make_dir_size_request(false));
                        }
                        if let Some(req) = app.make_preview_request() {
                            let _ = preview_tx.send(req);
                        }
                        if let Some(entry) = app.selected_entry().cloned() {
                            let errs = lua.dispatch_select(&entry);
                            report_lua_errors(app, &errs);
                        }
                    }
                    Err(err) => app.set_error(format!("cd failed: {err}")),
                }
            }
            LuaHostCommand::Notify(msg) => app.set_info(msg),
            LuaHostCommand::NotifyError(msg) => app.set_error(msg),
            LuaHostCommand::Action(act) => {
                if let Some(spec) = handle_action(app, lua, act, preview_tx, dir_size_tx, op_tx) {
                    pending_open = Some(spec);
                }
            }
            LuaHostCommand::Quit => app.should_quit = true,
        }
    }
    pending_open
}

fn handle_action(
    app: &mut App,
    lua: &LuaRuntime,
    action: Action,
    preview_tx: &mpsc::UnboundedSender<preview::PreviewRequest>,
    dir_size_tx: &mpsc::UnboundedSender<DirSizeRequest>,
    op_tx: &mpsc::UnboundedSender<TaskResult>,
) -> Option<OpenSpec> {
    let prev_cwd = app.cwd.clone();
    let prev_selected = app.selected_entry().map(|e| e.path.clone());
    let mut needs_preview = false;
    let mut needs_dir_sizes = false;
    let mut open_spec = None;

    match action {
        Action::None => {}
        Action::Quit => app.should_quit = true,
        Action::Move(delta) => needs_preview = app.move_cursor(delta),
        Action::JumpTop => needs_preview = app.jump_top(),
        Action::JumpBottom => needs_preview = app.jump_bottom(),
        Action::EnterDir => {
            if let Some(entry) = app.selected_entry().cloned()
                && entry.is_dir
            {
                match app.change_dir(entry.path, None) {
                    Ok(()) => needs_preview = true,
                    Err(err) => app.set_error(format!("{err}")),
                }
            }
        }
        Action::Open => {
            if let Some(entry) = app.selected_entry().cloned() {
                if entry.is_dir {
                    match app.change_dir(entry.path, None) {
                        Ok(()) => needs_preview = true,
                        Err(err) => app.set_error(format!("{err}")),
                    }
                } else {
                    open_spec = resolve_open_spec(app, lua, &entry, preview_tx, dir_size_tx, op_tx);
                }
            }
        }
        Action::GoParent => match app.go_parent() {
            Ok(changed) => needs_preview = changed,
            Err(err) => app.set_error(format!("{err}")),
        },
        Action::GoHome => match app.go_home() {
            Ok(changed) => needs_preview = changed,
            Err(err) => app.set_error(format!("{err}")),
        },
        Action::ToggleHidden => match app.toggle_hidden() {
            Ok(()) => {
                needs_preview = true;
                needs_dir_sizes = true;
            }
            Err(err) => app.set_error(format!("{err}")),
        },
        Action::CycleSort => match app.cycle_sort() {
            Ok(()) => needs_preview = true,
            Err(err) => app.set_error(format!("{err}")),
        },
        Action::ToggleMark => needs_preview = app.toggle_mark(),
        Action::ClearMarks => app.clear_marks(),
        Action::YankCopy => app.yank_copy(),
        Action::YankCut => app.yank_cut(),
        Action::Paste => {
            if app.op_in_progress {
                app.set_error("Another file operation is already running");
            } else if let Some(clip) = app.clipboard.clone() {
                let dest_dir = app.cwd.clone();
                let tx = op_tx.clone();
                app.op_in_progress = true;
                tokio::task::spawn_blocking(move || {
                    let result = match clip {
                        Clipboard::Copy(sources) => match ops::copy_entries(&sources, &dest_dir) {
                            Ok(n) => TaskResult::Ok {
                                message: format!("Copied {n} item(s)"),
                                select_path: None,
                                clear_clipboard: false,
                            },
                            Err(e) => TaskResult::Err(format!("Copy failed: {e}")),
                        },
                        Clipboard::Cut(sources) => match ops::move_entries(&sources, &dest_dir) {
                            Ok(n) => TaskResult::Ok {
                                message: format!("Moved {n} item(s)"),
                                select_path: None,
                                clear_clipboard: true,
                            },
                            Err(e) => TaskResult::Err(format!("Move failed: {e}")),
                        },
                    };
                    let _ = tx.send(result);
                });
            } else {
                app.set_info("Clipboard is empty");
            }
        }
        Action::StartDelete => {
            let targets = app.active_targets();
            if !targets.is_empty() {
                app.mode = InputMode::ConfirmDelete(targets);
            }
        }
        Action::ConfirmDelete => {
            if let InputMode::ConfirmDelete(targets) =
                std::mem::replace(&mut app.mode, InputMode::Normal)
            {
                let tx = op_tx.clone();
                app.op_in_progress = true;
                tokio::task::spawn_blocking(move || {
                    let result = match ops::delete_entries(&targets) {
                        Ok(n) => TaskResult::Ok {
                            message: format!("Deleted {n} item(s)"),
                            select_path: None,
                            clear_clipboard: false,
                        },
                        Err(e) => TaskResult::Err(format!("Delete failed: {e}")),
                    };
                    let _ = tx.send(result);
                });
            }
        }
        Action::StartRename => {
            if let Some(entry) = app.selected_entry() {
                app.mode = InputMode::Prompt {
                    kind: PromptKind::Rename(entry.path.clone()),
                    input: entry.name.clone(),
                };
            }
        }
        Action::StartNewFile => {
            app.mode = InputMode::Prompt {
                kind: PromptKind::NewFile,
                input: String::new(),
            };
        }
        Action::StartNewDir => {
            app.mode = InputMode::Prompt {
                kind: PromptKind::NewDir,
                input: String::new(),
            };
        }
        Action::PromptChar(c) => {
            if let InputMode::Prompt { input, .. } = &mut app.mode {
                input.push(c);
            }
        }
        Action::PromptBackspace => {
            if let InputMode::Prompt { input, .. } = &mut app.mode {
                input.pop();
            }
        }
        Action::PromptSubmit => {
            if let InputMode::Prompt { kind, input } =
                std::mem::replace(&mut app.mode, InputMode::Normal)
            {
                let res = match kind {
                    PromptKind::Rename(target) => ops::rename_entry(&target, &input)
                        .map(|p| ("Renamed successfully".to_string(), p)),
                    PromptKind::NewFile => {
                        ops::create_file(&app.cwd, &input).map(|p| ("Created file".to_string(), p))
                    }
                    PromptKind::NewDir => ops::create_dir(&app.cwd, &input)
                        .map(|p| ("Created directory".to_string(), p)),
                };
                match res {
                    Ok((msg, created_path)) => {
                        app.invalidate_dir_size_cache();
                        if let Err(err) = app.reload_dir(Some(&created_path)) {
                            app.set_error(format!("Reload failed: {err}"));
                        } else {
                            app.set_info(msg);
                            needs_preview = true;
                            needs_dir_sizes = true;
                        }
                    }
                    Err(err) => app.set_error(format!("{err}")),
                }
            }
        }
        Action::CancelModal => {
            app.mode = InputMode::Normal;
        }
        Action::ScrollPreview(delta) => {
            app.scroll_preview(delta);
        }
        Action::ToggleHelp => {
            app.mode = match app.mode {
                InputMode::Help => InputMode::Normal,
                _ => InputMode::Help,
            };
        }
        Action::Refresh => {
            app.invalidate_dir_size_cache();
            match app.reload_dir(None) {
                Ok(()) => {
                    app.set_info("Reloaded");
                    needs_preview = true;
                    needs_dir_sizes = true;
                }
                Err(err) => app.set_error(format!("{err}")),
            }
        }
        Action::CalcDirSizes => {
            let req = app.make_dir_size_request(true);
            if req.dirs.is_empty() {
                app.set_info("No subdirectories to measure");
            } else {
                app.set_info(format!(
                    "Calculating full sizes for {} dir(s)...",
                    req.dirs.len()
                ));
                let _ = dir_size_tx.send(req);
            }
        }
    }

    if app.cwd != prev_cwd {
        needs_dir_sizes = true;
        let errs = lua.dispatch_cd(&app.cwd, &prev_cwd);
        report_lua_errors(app, &errs);
        let _ = apply_lua_commands(app, lua, preview_tx, dir_size_tx, op_tx);
    }

    let now_selected = app.selected_entry().cloned();
    if now_selected.as_ref().map(|e| &e.path) != prev_selected.as_ref()
        && let Some(ref entry) = now_selected
    {
        let errs = lua.dispatch_select(entry);
        report_lua_errors(app, &errs);
        let _ = apply_lua_commands(app, lua, preview_tx, dir_size_tx, op_tx);
    }

    if needs_preview && let Some(req) = app.make_preview_request() {
        let _ = preview_tx.send(req);
    }

    if needs_dir_sizes {
        let _ = dir_size_tx.send(app.make_dir_size_request(false));
    }

    open_spec
}

fn resolve_open_spec(
    app: &mut App,
    lua: &LuaRuntime,
    entry: &FileEntry,
    preview_tx: &mpsc::UnboundedSender<preview::PreviewRequest>,
    dir_size_tx: &mpsc::UnboundedSender<DirSizeRequest>,
    op_tx: &mpsc::UnboundedSender<TaskResult>,
) -> Option<OpenSpec> {
    let (outcome, errs) = lua.dispatch_open(entry);
    report_lua_errors(app, &errs);
    let _ = apply_lua_commands(app, lua, preview_tx, dir_size_tx, op_tx);

    match outcome {
        OpenHookOutcome::Handled => None,
        OpenHookOutcome::Command {
            program,
            args,
            terminal,
        } => Some(OpenSpec {
            program,
            args,
            terminal,
            reload_path: terminal.then(|| entry.path.clone()),
        }),
        OpenHookOutcome::Pass => match entry.kind {
            FileKind::Text => {
                let editor = resolve_default_editor(app.config.editor.as_deref());
                Some(OpenSpec {
                    program: editor,
                    args: vec![entry.path.to_string_lossy().into_owned()],
                    terminal: true,
                    reload_path: Some(entry.path.clone()),
                })
            }
            _ => {
                let opener = app.config.opener.clone().unwrap_or_else(|| {
                    if cfg!(target_os = "macos") {
                        "open".to_string()
                    } else {
                        "xdg-open".to_string()
                    }
                });
                Some(OpenSpec {
                    program: opener,
                    args: vec![entry.path.to_string_lossy().into_owned()],
                    terminal: false,
                    reload_path: None,
                })
            }
        },
    }
}

fn run_open_spec(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    app: &mut App,
    spec: &OpenSpec,
) {
    if spec.terminal {
        restore_terminal(terminal);
        let status = Command::new(&spec.program).args(&spec.args).status();

        let _ = enable_raw_mode();
        let _ = execute!(terminal.backend_mut(), EnterAlternateScreen);
        let _ = terminal.clear();

        match status {
            Ok(s) if s.success() => {
                let _ = app.reload_dir(spec.reload_path.as_deref());
            }
            Ok(s) => app.set_error(format!("'{}' exited with {s}", spec.program)),
            Err(err) => app.set_error(format!("Failed to launch '{}': {err}", spec.program)),
        }
    } else {
        match Command::new(&spec.program)
            .args(&spec.args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(_) => app.set_info(format!("Opened with {}", spec.program)),
            Err(err) => app.set_error(format!("Failed to launch '{}': {err}", spec.program)),
        }
    }
}
