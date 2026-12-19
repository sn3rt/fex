mod app;
mod config;
mod dir_size;
mod drag_window;
mod drop;
mod fs_entry;
mod input;
mod ops;
mod preview;
mod prompt;
mod search;
mod ui;
mod watcher;

use std::io::{self, Stdout, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use clap::Parser;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    KeyEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui_image::picker::{Picker, ProtocolType};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::app::{App, FuzzyState, InputMode, PromptKind, TaskResult};
use crate::config::lua_runtime::{KeyHookOutcome, LuaHostCommand, LuaRuntime, OpenHookOutcome};
use crate::config::{
    CliOverrides, Config, DropAction, parse_sort_mode, resolve_default_editor,
    resolve_default_opener,
};
use crate::dir_size::{DirSizeRequest, spawn_dir_size_worker};
use crate::fs_entry::{FileEntry, FileKind};
use crate::input::{Action, map_key_event, map_mouse_event};
use crate::ops::Clipboard;
use crate::preview::spawn_preview_worker;
use crate::preview::video_player::{VideoCommand, kitty_delete_video_seq, spawn_video_player};
use crate::prompt::PromptState;
use crate::search::{FuzzyBatch, spawn_fuzzy_walk};
use crate::watcher::{ConfigWatcher, DirWatcher};

const WATCH_DEBOUNCE: Duration = Duration::from_millis(150);
const CONFIG_WATCH_DEBOUNCE: Duration = Duration::from_millis(120);

#[derive(Debug, Parser)]
#[command(
    name = "fex",
    version,
    about = "Fast async 2-pane terminal file manager"
)]
struct Cli {
    /// Starting directory (or file paths to drag when --drag is passed)
    paths: Vec<PathBuf>,

    /// Launch the built-in Wayland drag-and-drop popup for the given path(s)
    #[arg(long)]
    drag: bool,

    /// With --drag, keep the popup open after dropping instead of auto-closing
    #[arg(long)]
    keep: bool,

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
        let _ = execute!(
            io::stdout(),
            DisableMouseCapture,
            DisableBracketedPaste,
            LeaveAlternateScreen
        );
        original(info);
    }));
}

fn setup_terminal(mouse: bool) -> Result<Terminal<CrosstermBackend<Stdout>>> {
    enable_raw_mode().context("failed to enable terminal raw mode")?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableBracketedPaste)
        .context("failed to enter alternate screen")?;
    if mouse {
        execute!(stdout, EnableMouseCapture).context("failed to enable mouse capture")?;
    }
    let backend = CrosstermBackend::new(stdout);
    Terminal::new(backend).context("failed to initialize ratatui terminal")
}

fn restore_terminal(terminal: &mut Terminal<CrosstermBackend<Stdout>>) {
    let _ = disable_raw_mode();
    let _ = execute!(
        terminal.backend_mut(),
        DisableMouseCapture,
        DisableBracketedPaste,
        LeaveAlternateScreen
    );
    let _ = terminal.show_cursor();
    let _ = terminal.backend_mut().flush();
}

fn reenter_terminal(terminal: &mut Terminal<CrosstermBackend<Stdout>>, mouse: bool) -> Result<()> {
    // Reset terminal modes that interactive shells (zsh/bash) or editors may leave enabled
    // (application cursor keys, application keypad, bracketed paste) before resuming TUI.
    let backend = terminal.backend_mut();
    let _ = backend.write_all(b"\x1b[?1l\x1b>");
    let _ = execute!(
        backend,
        DisableBracketedPaste,
        EnterAlternateScreen,
        EnableBracketedPaste
    );
    if mouse {
        let _ = execute!(backend, EnableMouseCapture);
    }
    let _ = backend.flush();

    enable_raw_mode().context("failed to re-enable raw mode")?;
    let _ = terminal.hide_cursor();
    let _ = terminal.clear();

    // Drain any stray buffered input events left over from the child process.
    while crossterm::event::poll(Duration::ZERO).unwrap_or(false) {
        let _ = crossterm::event::read();
    }
    Ok(())
}

struct TerminalInput {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
    rx: mpsc::UnboundedReceiver<Event>,
}

impl TerminalInput {
    fn spawn() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_worker = Arc::clone(&stop);
        let (tx, rx) = mpsc::unbounded_channel();

        let handle = std::thread::spawn(move || {
            while !stop_worker.load(Ordering::Relaxed) {
                match crossterm::event::poll(Duration::from_millis(25)) {
                    Ok(true) => match crossterm::event::read() {
                        Ok(ev) => {
                            if tx.send(ev).is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    },
                    Ok(false) => {}
                    Err(_) => break,
                }
            }
        });

        Self {
            stop,
            handle: Some(handle),
            rx,
        }
    }

    fn stop_and_join(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for TerminalInput {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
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

    if cli.drag {
        return drag_window::run_drag_window(cli.paths, &config.theme, cli.keep);
    }

    let start_dir = match cli.paths.into_iter().next() {
        Some(p) if p.is_dir() => p,
        Some(p) => p
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(".")),
        None => std::env::current_dir().context("failed to determine current directory")?,
    };

    install_panic_hook();
    let mut terminal = setup_terminal(config.mouse)?;

    // Query terminal graphics protocol (Kitty / Sixel / iTerm2) after entering raw mode;
    // gracefully fall back to Unicode half-blocks if unsupported or unresponsive.
    let picker = Picker::from_query_stdio().unwrap_or_else(|_| Picker::halfblocks());

    let final_cwd = run_app(&mut terminal, start_dir, config, lua, cli_overrides, picker).await;
    restore_terminal(&mut terminal);

    let final_cwd = final_cwd?;
    if let Some(cwd_file) = cli.cwd_file {
        std::fs::write(&cwd_file, final_cwd.to_string_lossy().as_bytes())
            .with_context(|| format!("failed to write cwd file {}", cwd_file.display()))?;
    }

    Ok(())
}

struct Channels {
    preview_tx: mpsc::UnboundedSender<preview::PreviewRequest>,
    video_tx: mpsc::UnboundedSender<VideoCommand>,
    dir_size_tx: mpsc::UnboundedSender<DirSizeRequest>,
    op_tx: mpsc::UnboundedSender<TaskResult>,
    fuzzy_tx: mpsc::UnboundedSender<FuzzyBatch>,
    cli_overrides: CliOverrides,
}

enum SuspendAction {
    Open(OpenSpec),
    BulkRename(Vec<PathBuf>),
    Subshell,
}

struct OpenSpec {
    program: String,
    args: Vec<String>,
    terminal: bool,
    reload_path: Option<PathBuf>,
}

async fn run_app(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    start_dir: PathBuf,
    config: Config,
    lua: LuaRuntime,
    cli_overrides: CliOverrides,
    picker: Picker,
) -> Result<PathBuf> {
    let preview_cfg = Arc::new(RwLock::new(config.preview.clone()));
    let mut app = App::new(start_dir, config)?;
    let is_kitty = picker.protocol_type() == ProtocolType::Kitty;
    let is_tmux = picker.tmux_detected();
    let (preview_tx, mut preview_rx) =
        spawn_preview_worker(picker.clone(), Arc::clone(&preview_cfg));
    let (video_tx, mut video_rx) = spawn_video_player(
        picker,
        Arc::clone(&preview_cfg),
        Arc::clone(&app.preview_render_size),
    );
    let (dir_size_tx, mut dir_size_rx) = spawn_dir_size_worker();
    let (op_tx, mut op_rx) = mpsc::unbounded_channel::<TaskResult>();
    let (fuzzy_tx, mut fuzzy_rx) = mpsc::unbounded_channel::<FuzzyBatch>();
    let (watch_tx, mut watch_rx) = mpsc::unbounded_channel::<()>();
    let (cfg_watch_tx, mut cfg_watch_rx) = mpsc::unbounded_channel::<()>();

    let mut watcher = DirWatcher::new(watch_tx);
    watcher.watch(&app.cwd);

    let mut config_watcher = ConfigWatcher::new(cfg_watch_tx);
    config_watcher.sync_dirs(&lua.config_watch_dirs(&cli_overrides));

    let channels = Channels {
        preview_tx,
        video_tx,
        dir_size_tx,
        op_tx,
        fuzzy_tx,
        cli_overrides: cli_overrides.clone(),
    };

    if let Some(first_warn) = lua.startup_warnings.first() {
        app.set_error(format!("Config warning: {first_warn}"));
    }

    let _ = apply_lua_commands(&mut app, &lua, &channels);
    watcher.watch(&app.cwd);

    if let Some(req) = app.make_preview_request() {
        let _ = channels.preview_tx.send(req);
    }
    let _ = channels.video_tx.send(app.video_command_for_selection());
    let _ = channels.dir_size_tx.send(app.make_dir_size_request(false));
    if let Some(entry) = app.selected_entry().cloned() {
        let errs = lua.dispatch_select(&entry);
        report_lua_errors(&mut app, &errs);
        let _ = apply_lua_commands(&mut app, &lua, &channels);
    }

    let mut input = TerminalInput::spawn();
    let mut watch_deadline: Option<Instant> = None;
    let mut cfg_watch_deadline: Option<Instant> = None;
    let mut had_live_video = false;
    let mut bar_eval = lua.bar_evaluator();
    let mut last_bar_error: Option<String> = None;

    loop {
        let has_live_video = app.video_frame.is_some();
        // Wrap every render in DEC Mode 2026 Synchronized Output so terminals (Kitty, forn,
        // Ghostty, Foot, WezTerm) paint each frame atomically with zero mid-frame tearing
        // or black patches during live video playback.
        let _ = terminal.backend_mut().write_all(b"\x1b[?2026h");
        if is_kitty && had_live_video && !has_live_video {
            let _ = terminal
                .backend_mut()
                .write_all(kitty_delete_video_seq(is_tmux).as_bytes());
        }
        let mut draw_bar_err = None;
        let draw_res = terminal
            .draw(|frame| {
                draw_bar_err = ui::draw(frame, &mut app, Some(&bar_eval));
            })
            .map(|_| ());
        let _ = terminal.backend_mut().write_all(b"\x1b[?2026l");
        let _ = terminal.backend_mut().flush();
        draw_res?;
        had_live_video = has_live_video;
        if let Some(err) = draw_bar_err {
            if last_bar_error.as_deref() != Some(err.as_str()) {
                app.set_error(format!("Lua bar: {err}"));
                last_bar_error = Some(err);
            }
        } else {
            last_bar_error = None;
        }

        if app.should_quit {
            let _ = channels.video_tx.send(VideoCommand::Stop);
            if is_kitty && had_live_video {
                let _ = terminal
                    .backend_mut()
                    .write_all(kitty_delete_video_seq(is_tmux).as_bytes());
                let _ = terminal.backend_mut().flush();
            }
            break;
        }

        let watch_sleep = async {
            match watch_deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending::<()>().await,
            }
        };

        let cfg_watch_sleep = async {
            match cfg_watch_deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending::<()>().await,
            }
        };

        tokio::select! {
            maybe_event = input.rx.recv() => {
                let Some(event) = maybe_event else {
                    break;
                };
                match event {
                    Event::Key(key) => {
                        if key.kind == KeyEventKind::Release {
                            continue;
                        }
                        app.clear_status();

                        let suspend: Option<SuspendAction> =
                            if matches!(app.mode, InputMode::Normal) {
                                let (hook_outcome, errs) =
                                    lua.dispatch_key(key, &app.cwd, app.selected_entry());
                                report_lua_errors(&mut app, &errs);

                                let from_cmds = apply_lua_commands(&mut app, &lua, &channels);

                                match hook_outcome {
                                    KeyHookOutcome::Handled => from_cmds,
                                    KeyHookOutcome::Action(act) => {
                                        handle_action(&mut app, &lua, act, &channels).or(from_cmds)
                                    }
                                    KeyHookOutcome::Pass => {
                                        let action = map_key_event(key, &app.mode);
                                        handle_action(&mut app, &lua, action, &channels)
                                            .or(from_cmds)
                                    }
                                }
                            } else {
                                let action = map_key_event(key, &app.mode);
                                handle_action(&mut app, &lua, action, &channels)
                            };

                        watcher.watch(&app.cwd);

                        if let Some(action) = suspend {
                            let needs_tty = match &action {
                                SuspendAction::Open(spec) => spec.terminal,
                                SuspendAction::BulkRename(_) | SuspendAction::Subshell => true,
                            };
                            if needs_tty {
                                let _ = channels.video_tx.send(VideoCommand::Stop);
                                app.video_playing = false;
                                // Fully stop and join the input reader thread before handing
                                // the TTY to a child shell or editor.
                                input.stop_and_join();
                                run_suspend_action(terminal, &mut app, action);
                                input = TerminalInput::spawn();
                                if let Some(req) = app.make_preview_request() {
                                    let _ = channels.preview_tx.send(req);
                                }
                                let _ = channels.video_tx.send(app.video_command_for_selection());
                                let _ = channels.dir_size_tx.send(app.make_dir_size_request(false));
                                watch_deadline = None;
                            } else {
                                // Pause inline preview while an external player opens the video.
                                if matches!(action, SuspendAction::Open(_)) && app.video_playing {
                                    app.video_playing = false;
                                    let _ = channels.video_tx.send(VideoCommand::Stop);
                                }
                                run_suspend_action(terminal, &mut app, action);
                            }
                        }
                    }
                    Event::Paste(text) => {
                        app.clear_status();
                        handle_paste_event(&mut app, &text, &channels);
                        watcher.watch(&app.cwd);
                    }
                    Event::Mouse(ev) => {
                        let action =
                            map_mouse_event(ev, &app.mode, app.list_area, app.preview_area);
                        if !matches!(action, Action::None) {
                            handle_action(&mut app, &lua, action, &channels);
                        }
                    }
                    Event::Resize(_, _) => {}
                    _ => {}
                }
            }
            Some(preview_res) = preview_rx.recv() => {
                app.apply_preview_result(preview_res);
            }
            Some(mut video_frame) = video_rx.recv() => {
                // Keep only the latest decoded frame so playback never falls behind.
                while let Ok(newer) = video_rx.try_recv() {
                    video_frame = newer;
                }
                app.apply_video_frame(video_frame);
            }
            Some(dir_size_update) = dir_size_rx.recv() => {
                app.apply_dir_size_update(dir_size_update);
            }
            Some(fuzzy_batch) = fuzzy_rx.recv() => {
                app.apply_fuzzy_batch(fuzzy_batch);
            }
            Some(()) = watch_rx.recv() => {
                while watch_rx.try_recv().is_ok() {}
                if !app.op_in_progress {
                    watch_deadline = Some(Instant::now() + WATCH_DEBOUNCE);
                }
            }
            _ = watch_sleep => {
                watch_deadline = None;
                app.invalidate_dir_size_cache();
                if app.reload_dir(None).is_ok() {
                    if let Some(req) = app.make_preview_request() {
                        let _ = channels.preview_tx.send(req);
                    }
                    let _ = channels.video_tx.send(app.video_command_for_selection());
                    let _ = channels.dir_size_tx.send(app.make_dir_size_request(false));
                }
            }
            Some(()) = cfg_watch_rx.recv() => {
                while cfg_watch_rx.try_recv().is_ok() {}
                cfg_watch_deadline = Some(Instant::now() + CONFIG_WATCH_DEBOUNCE);
            }
            _ = cfg_watch_sleep => {
                cfg_watch_deadline = None;
                match LuaRuntime::reload_safe_settings(&cli_overrides) {
                    Ok((fresh_cfg, fresh_bar_eval, warnings, watch_dirs)) => {
                        let preview_changed = app.config.preview.syntax_theme
                            != fresh_cfg.preview.syntax_theme
                            || app.config.preview.max_lines != fresh_cfg.preview.max_lines
                            || app.config.preview.max_bytes != fresh_cfg.preview.max_bytes;

                        app.config.apply_safe_reload(fresh_cfg);
                        app.refresh_parent_entries();
                        bar_eval = fresh_bar_eval;
                        last_bar_error = None;
                        if let Ok(mut guard) = preview_cfg.write() {
                            *guard = app.config.preview.clone();
                        }
                        config_watcher.sync_dirs(&watch_dirs);

                        if preview_changed && let Some(req) = app.make_preview_request() {
                            let _ = channels.preview_tx.send(req);
                        }
                        if let Some(warn) = warnings.first() {
                            app.set_error(format!("Config warning: {warn}"));
                        } else {
                            app.set_info("Theme/config reloaded");
                        }
                    }
                    Err(err) => {
                        app.set_error(format!("Config reload failed: {err}"));
                    }
                }
            }
            Some(task_res) = op_rx.recv() => {
                if app.apply_task_result(task_res) {
                    if let Some(req) = app.make_preview_request() {
                        let _ = channels.preview_tx.send(req);
                    }
                    let _ = channels.video_tx.send(app.video_command_for_selection());
                    let _ = channels.dir_size_tx.send(app.make_dir_size_request(false));
                }
            }
        }
    }

    input.stop_and_join();
    Ok(app.cwd)
}

fn report_lua_errors(app: &mut App, errors: &[String]) {
    if let Some(first) = errors.first() {
        app.set_error(format!("Lua: {first}"));
    }
}

fn apply_lua_commands(
    app: &mut App,
    lua: &LuaRuntime,
    channels: &Channels,
) -> Option<SuspendAction> {
    let mut pending = None;
    for cmd in lua.drain_commands() {
        match cmd {
            LuaHostCommand::Cd(path) => {
                let prev = app.cwd.clone();
                match app.change_dir(path, None) {
                    Ok(()) => {
                        if app.cwd != prev {
                            let errs = lua.dispatch_cd(&app.cwd, &prev);
                            report_lua_errors(app, &errs);
                            let _ = channels.dir_size_tx.send(app.make_dir_size_request(false));
                        }
                        if let Some(req) = app.make_preview_request() {
                            let _ = channels.preview_tx.send(req);
                        }
                        let _ = channels.video_tx.send(app.video_command_for_selection());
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
                if let Some(s) = handle_action(app, lua, act, channels) {
                    pending = Some(s);
                }
            }
            LuaHostCommand::Quit => app.should_quit = true,
        }
    }
    pending
}

fn edit_active_prompt(app: &mut App, edit: impl FnOnce(&mut PromptState)) -> bool {
    match &mut app.mode {
        InputMode::Prompt { prompt, .. } => {
            edit(prompt);
            false
        }
        InputMode::Filter(prompt) => {
            edit(prompt);
            let query = prompt.as_str().to_string();
            app.set_filter_query(Some(query));
            true
        }
        InputMode::FuzzyFind(state) => {
            edit(&mut state.prompt);
            state.recompute_matches();
            false
        }
        _ => false,
    }
}

fn handle_action(
    app: &mut App,
    lua: &LuaRuntime,
    action: Action,
    channels: &Channels,
) -> Option<SuspendAction> {
    let prev_cwd = app.cwd.clone();
    let prev_selected = app.selected_entry().map(|e| e.path.clone());
    let mut needs_preview = false;
    let mut needs_dir_sizes = false;
    let mut suspend_action = None;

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
                } else if let Some(spec) = resolve_open_spec(app, lua, &entry, channels) {
                    suspend_action = Some(SuspendAction::Open(spec));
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
        Action::CopyPath => {
            let targets = app.active_targets();
            if !targets.is_empty() {
                let joined = targets
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("\n");
                let backend = ops::copy_to_system_clipboard(&joined);
                // Always emit OSC 52 as well when no native clipboard CLI succeeded.
                if backend.is_none() {
                    let seq = ops::osc52_clipboard_sequence(&joined);
                    let mut stdout = io::stdout();
                    let _ = stdout.write_all(seq.as_bytes());
                    let _ = stdout.flush();
                }
                let via = backend.unwrap_or("OSC 52");
                app.set_info(format!("Copied {} path(s) ({via})", targets.len()));
            }
        }
        Action::CopyFile => {
            let targets = app.active_targets();
            if !targets.is_empty() {
                match ops::copy_files_to_clipboard(&targets) {
                    Ok(via) => {
                        app.set_info(format!("Copied {} item(s) ({via})", targets.len()));
                    }
                    Err(err) => app.set_error(format!("{err}")),
                }
            }
        }
        Action::DragOut => {
            let targets = app.active_targets();
            if !targets.is_empty() {
                match ops::spawn_drag_source(
                    &targets,
                    app.config.drag_cmd.as_ref(),
                    &channels.cli_overrides,
                ) {
                    Ok(tool) => {
                        app.set_info(format!("Drag ready for {} item(s) ({tool})", targets.len()));
                    }
                    Err(err) => app.set_error(format!("{err}")),
                }
            }
        }
        Action::ConfirmDropCopy => {
            if let InputMode::ConfirmDrop(sources) =
                std::mem::replace(&mut app.mode, InputMode::Normal)
            {
                spawn_drop_transfer(app, sources, DropTransferKind::Copy, &channels.op_tx);
            }
        }
        Action::ConfirmDropMove => {
            if let InputMode::ConfirmDrop(sources) =
                std::mem::replace(&mut app.mode, InputMode::Normal)
            {
                spawn_drop_transfer(app, sources, DropTransferKind::Move, &channels.op_tx);
            }
        }
        Action::ConfirmDropSymlink => {
            if let InputMode::ConfirmDrop(sources) =
                std::mem::replace(&mut app.mode, InputMode::Normal)
            {
                spawn_drop_transfer(app, sources, DropTransferKind::Symlink, &channels.op_tx);
            }
        }
        Action::ConfirmDropJump => {
            if let InputMode::ConfirmDrop(sources) =
                std::mem::replace(&mut app.mode, InputMode::Normal)
                && let Some(first) = sources.into_iter().next()
            {
                let (dest_dir, select_path) = if first.is_dir() {
                    (first, None)
                } else {
                    let parent = first
                        .parent()
                        .map(Path::to_path_buf)
                        .unwrap_or_else(|| app.cwd.clone());
                    (parent, Some(first))
                };
                match app.change_dir(dest_dir, select_path.as_deref()) {
                    Ok(()) => needs_preview = true,
                    Err(err) => app.set_error(format!("{err}")),
                }
            }
        }
        Action::ConfirmDropOpen => {
            if let InputMode::ConfirmDrop(sources) =
                std::mem::replace(&mut app.mode, InputMode::Normal)
                && let Some(first) = sources.into_iter().next()
            {
                if first.is_dir() {
                    match app.change_dir(first, None) {
                        Ok(()) => needs_preview = true,
                        Err(err) => app.set_error(format!("{err}")),
                    }
                } else {
                    match FileEntry::from_path(first) {
                        Ok(entry) => {
                            if let Some(spec) = resolve_open_spec(app, lua, &entry, channels) {
                                suspend_action = Some(SuspendAction::Open(spec));
                            }
                        }
                        Err(err) => app.set_error(format!("Cannot open dropped file: {err}")),
                    }
                }
            }
        }
        Action::ConfirmDropYank => {
            if let InputMode::ConfirmDrop(sources) =
                std::mem::replace(&mut app.mode, InputMode::Normal)
                && !sources.is_empty()
            {
                let count = sources.len();
                app.clipboard = Some(Clipboard::Copy(sources));
                app.set_info(format!("Yanked {count} dropped item(s) — press p to paste"));
            }
        }
        Action::Subshell => {
            suspend_action = Some(SuspendAction::Subshell);
        }
        Action::Paste => {
            if app.op_in_progress {
                app.set_error("Another file operation is already running");
            } else if let Some(clip) = app.clipboard.clone() {
                let dest_dir = app.cwd.clone();
                let tx = channels.op_tx.clone();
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
                app.mode = InputMode::ConfirmDelete {
                    targets,
                    allow_trash: app.config.trash,
                };
            }
        }
        Action::ConfirmTrash => {
            if let InputMode::ConfirmDelete { targets, .. } =
                std::mem::replace(&mut app.mode, InputMode::Normal)
            {
                let tx = channels.op_tx.clone();
                app.op_in_progress = true;
                tokio::task::spawn_blocking(move || {
                    let result = match ops::trash_entries(&targets) {
                        Ok(n) => TaskResult::Ok {
                            message: format!("Moved {n} item(s) to Trash"),
                            select_path: None,
                            clear_clipboard: false,
                        },
                        Err(e) => TaskResult::Err(format!("Trash failed: {e}")),
                    };
                    let _ = tx.send(result);
                });
            }
        }
        Action::ConfirmPermanentDelete => {
            if let InputMode::ConfirmDelete { targets, .. } =
                std::mem::replace(&mut app.mode, InputMode::Normal)
            {
                let tx = channels.op_tx.clone();
                app.op_in_progress = true;
                tokio::task::spawn_blocking(move || {
                    let result = match ops::delete_entries(&targets) {
                        Ok(n) => TaskResult::Ok {
                            message: format!("Permanently deleted {n} item(s)"),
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
            if app.marked.len() > 1 {
                suspend_action = Some(SuspendAction::BulkRename(app.active_targets()));
            } else if let Some(entry) = app.selected_entry() {
                app.mode = InputMode::Prompt {
                    kind: PromptKind::Rename(entry.path.clone()),
                    prompt: PromptState::new(entry.name.clone()),
                };
            }
        }
        Action::StartNewFile => {
            app.mode = InputMode::Prompt {
                kind: PromptKind::NewFile,
                prompt: PromptState::empty(),
            };
        }
        Action::StartNewDir => {
            app.mode = InputMode::Prompt {
                kind: PromptKind::NewDir,
                prompt: PromptState::empty(),
            };
        }
        Action::StartFilter => {
            let initial = app.filter.clone().unwrap_or_default();
            app.mode = InputMode::Filter(PromptState::new(initial));
        }
        Action::ClearFilter => {
            if app.clear_filter() {
                app.set_info("Filter cleared");
                needs_preview = true;
            }
        }
        Action::StartFuzzyFind => {
            app.fuzzy_generation = app.fuzzy_generation.wrapping_add(1);
            let generation = app.fuzzy_generation;
            let cancel = spawn_fuzzy_walk(
                generation,
                app.cwd.clone(),
                app.show_hidden,
                channels.fuzzy_tx.clone(),
            );
            app.mode = InputMode::FuzzyFind(Box::new(FuzzyState::new(generation, cancel)));
        }
        Action::FuzzyMove(delta) => {
            if let InputMode::FuzzyFind(ref mut state) = app.mode {
                state.move_selection(delta);
            }
        }
        Action::FuzzySubmit => {
            let target = match &app.mode {
                InputMode::FuzzyFind(state) => {
                    state.selected_match().map(|m| (m.path.clone(), m.is_dir))
                }
                _ => None,
            };
            app.close_fuzzy();
            if let Some((path, is_dir)) = target {
                let (dest_dir, select_path) = if is_dir {
                    (path, None)
                } else {
                    let parent = path
                        .parent()
                        .map(Path::to_path_buf)
                        .unwrap_or_else(|| app.cwd.clone());
                    (parent, Some(path))
                };
                match app.change_dir(dest_dir, select_path.as_deref()) {
                    Ok(()) => needs_preview = true,
                    Err(err) => app.set_error(format!("{err}")),
                }
            }
        }
        Action::PromptChar(c) => {
            needs_preview = edit_active_prompt(app, |p| p.insert(c));
        }
        Action::PromptBackspace => {
            needs_preview = edit_active_prompt(app, PromptState::backspace);
        }
        Action::PromptDelete => {
            needs_preview = edit_active_prompt(app, PromptState::delete);
        }
        Action::PromptLeft => {
            let _ = edit_active_prompt(app, PromptState::move_left);
        }
        Action::PromptRight => {
            let _ = edit_active_prompt(app, PromptState::move_right);
        }
        Action::PromptHome => {
            let _ = edit_active_prompt(app, PromptState::move_home);
        }
        Action::PromptEnd => {
            let _ = edit_active_prompt(app, PromptState::move_end);
        }
        Action::PromptClearToStart => {
            needs_preview = edit_active_prompt(app, PromptState::clear_to_start);
        }
        Action::PromptDeleteWord => {
            needs_preview = edit_active_prompt(app, PromptState::delete_word);
        }
        Action::PromptSubmit => match std::mem::replace(&mut app.mode, InputMode::Normal) {
            InputMode::Prompt { kind, prompt } => {
                let input = prompt.as_str();
                let res = match kind {
                    PromptKind::Rename(target) => ops::rename_entry(&target, input)
                        .map(|p| ("Renamed successfully".to_string(), p)),
                    PromptKind::NewFile => {
                        ops::create_file(&app.cwd, input).map(|p| ("Created file".to_string(), p))
                    }
                    PromptKind::NewDir => ops::create_dir(&app.cwd, input)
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
            InputMode::Filter(prompt) => {
                app.set_filter_query(Some(prompt.as_str().to_string()));
                needs_preview = true;
            }
            _ => {}
        },
        Action::CancelModal => match app.mode {
            InputMode::Filter(_) => {
                app.mode = InputMode::Normal;
                if app.clear_filter() {
                    needs_preview = true;
                }
            }
            InputMode::FuzzyFind(_) => {
                app.close_fuzzy();
            }
            _ => {
                app.mode = InputMode::Normal;
            }
        },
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
                let _ = channels.dir_size_tx.send(req);
            }
        }
        Action::ToggleVideoPlayback => {
            if let Some(cmd) = app.toggle_video_playback() {
                let _ = channels.video_tx.send(cmd);
            }
        }
    }

    if app.cwd != prev_cwd {
        needs_dir_sizes = true;
        let errs = lua.dispatch_cd(&app.cwd, &prev_cwd);
        report_lua_errors(app, &errs);
        let _ = apply_lua_commands(app, lua, channels);
    }

    let now_selected = app.selected_entry().cloned();
    if now_selected.as_ref().map(|e| &e.path) != prev_selected.as_ref()
        && let Some(ref entry) = now_selected
    {
        let errs = lua.dispatch_select(entry);
        report_lua_errors(app, &errs);
        let _ = apply_lua_commands(app, lua, channels);
    }

    if needs_preview {
        if let Some(req) = app.make_preview_request() {
            let _ = channels.preview_tx.send(req);
        }
        let _ = channels.video_tx.send(app.video_command_for_selection());
    }

    if needs_dir_sizes {
        let _ = channels.dir_size_tx.send(app.make_dir_size_request(false));
    }

    suspend_action
}

fn handle_paste_event(app: &mut App, text: &str, channels: &Channels) {
    match &app.mode {
        InputMode::Prompt { .. } | InputMode::Filter(_) | InputMode::FuzzyFind(_) => {
            let sanitized = text.replace(['\r', '\n'], " ");
            let needs_preview = edit_active_prompt(app, |p| {
                for ch in sanitized.chars() {
                    p.insert(ch);
                }
            });
            if needs_preview {
                if let Some(req) = app.make_preview_request() {
                    let _ = channels.preview_tx.send(req);
                }
                let _ = channels.video_tx.send(app.video_command_for_selection());
            }
        }
        InputMode::Normal => {
            let dropped = drop::parse_dropped_paths(text);
            if dropped.is_empty() {
                app.set_info("Ignored paste (not local file paths)");
                return;
            }
            match app.config.drop_action {
                DropAction::Ask => {
                    app.mode = InputMode::ConfirmDrop(dropped);
                }
                DropAction::Copy => {
                    spawn_drop_transfer(app, dropped, DropTransferKind::Copy, &channels.op_tx);
                }
                DropAction::Move => {
                    spawn_drop_transfer(app, dropped, DropTransferKind::Move, &channels.op_tx);
                }
            }
        }
        _ => {}
    }
}

#[derive(Debug, Clone, Copy)]
enum DropTransferKind {
    Copy,
    Move,
    Symlink,
}

fn spawn_drop_transfer(
    app: &mut App,
    sources: Vec<PathBuf>,
    kind: DropTransferKind,
    op_tx: &mpsc::UnboundedSender<TaskResult>,
) {
    if app.op_in_progress {
        app.set_error("Another file operation is already running");
        return;
    }
    let dest_dir = app.cwd.clone();
    let tx = op_tx.clone();
    app.op_in_progress = true;
    tokio::task::spawn_blocking(move || {
        let result = match kind {
            DropTransferKind::Move => match ops::move_entries(&sources, &dest_dir) {
                Ok(n) => TaskResult::Ok {
                    message: format!("Moved {n} dropped item(s)"),
                    select_path: None,
                    clear_clipboard: false,
                },
                Err(e) => TaskResult::Err(format!("Drop move failed: {e}")),
            },
            DropTransferKind::Copy => match ops::copy_entries(&sources, &dest_dir) {
                Ok(n) => TaskResult::Ok {
                    message: format!("Copied {n} dropped item(s)"),
                    select_path: None,
                    clear_clipboard: false,
                },
                Err(e) => TaskResult::Err(format!("Drop copy failed: {e}")),
            },
            DropTransferKind::Symlink => match ops::symlink_entries(&sources, &dest_dir) {
                Ok(n) => TaskResult::Ok {
                    message: format!("Linked {n} dropped item(s)"),
                    select_path: None,
                    clear_clipboard: false,
                },
                Err(e) => TaskResult::Err(format!("Drop symlink failed: {e}")),
            },
        };
        let _ = tx.send(result);
    });
}

fn resolve_open_spec(
    app: &mut App,
    lua: &LuaRuntime,
    entry: &FileEntry,
    channels: &Channels,
) -> Option<OpenSpec> {
    let (outcome, errs) = lua.dispatch_open(entry);
    report_lua_errors(app, &errs);
    let _ = apply_lua_commands(app, lua, channels);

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
                match resolve_default_opener(app.config.opener.as_deref(), entry.kind, &entry.path)
                {
                    Ok((program, args)) => Some(OpenSpec {
                        program,
                        args,
                        terminal: false,
                        reload_path: None,
                    }),
                    Err(msg) => {
                        app.set_error(msg);
                        None
                    }
                }
            }
        },
    }
}

fn run_suspend_action(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    app: &mut App,
    action: SuspendAction,
) {
    match action {
        SuspendAction::Open(spec) => {
            if spec.terminal {
                restore_terminal(terminal);
                let status = Command::new(&spec.program)
                    .args(&spec.args)
                    .stdin(Stdio::inherit())
                    .stdout(Stdio::inherit())
                    .stderr(Stdio::inherit())
                    .status();
                if let Err(err) = reenter_terminal(terminal, app.config.mouse) {
                    app.set_error(format!("Terminal restore error: {err}"));
                    return;
                }

                match status {
                    Ok(s) if s.success() => {
                        app.invalidate_dir_size_cache();
                        let _ = app.reload_dir(spec.reload_path.as_deref());
                    }
                    Ok(s) => app.set_error(format!("'{}' exited with {s}", spec.program)),
                    Err(err) => {
                        app.set_error(format!("Failed to launch '{}': {err}", spec.program))
                    }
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
                    Err(err) => {
                        app.set_error(format!("Failed to launch '{}': {err}", spec.program))
                    }
                }
            }
        }
        SuspendAction::BulkRename(targets) => {
            let editor = resolve_default_editor(app.config.editor.as_deref());
            let tmp_path =
                std::env::temp_dir().join(format!("fex-bulk-rename-{}.txt", std::process::id()));
            let initial_lines = targets
                .iter()
                .map(|p| {
                    p.file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                })
                .collect::<Vec<_>>()
                .join("\n")
                + "\n";

            if let Err(err) = std::fs::write(&tmp_path, &initial_lines) {
                app.set_error(format!("Bulk rename failed: {err}"));
                return;
            }

            restore_terminal(terminal);
            let status = Command::new(&editor)
                .arg(&tmp_path)
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .status();
            if let Err(err) = reenter_terminal(terminal, app.config.mouse) {
                let _ = std::fs::remove_file(&tmp_path);
                app.set_error(format!("Terminal restore error: {err}"));
                return;
            }

            match status {
                Ok(s) if s.success() => match std::fs::read_to_string(&tmp_path) {
                    Ok(edited) => {
                        let new_names: Vec<String> = edited.lines().map(str::to_string).collect();
                        match ops::apply_bulk_rename(&targets, &new_names) {
                            Ok(0) => app.set_info("Bulk rename: no changes"),
                            Ok(n) => {
                                app.marked.clear();
                                app.invalidate_dir_size_cache();
                                let _ = app.reload_dir(None);
                                app.set_info(format!("Renamed {n} item(s)"));
                            }
                            Err(err) => app.set_error(format!("Bulk rename: {err}")),
                        }
                    }
                    Err(err) => app.set_error(format!("Failed reading rename list: {err}")),
                },
                Ok(s) => app.set_error(format!("'{editor}' exited with {s}; rename cancelled")),
                Err(err) => app.set_error(format!("Failed to launch '{editor}': {err}")),
            }
            let _ = std::fs::remove_file(&tmp_path);
        }
        SuspendAction::Subshell => {
            let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
            restore_terminal(terminal);
            let status = Command::new(&shell)
                .current_dir(&app.cwd)
                .env("FEX_LEVEL", "1")
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .status();
            if let Err(err) = reenter_terminal(terminal, app.config.mouse) {
                app.set_error(format!("Terminal restore error: {err}"));
                return;
            }

            app.invalidate_dir_size_cache();
            let _ = app.reload_dir(None);
            match status {
                Ok(_) => app.set_info("Returned from subshell"),
                Err(err) => app.set_error(format!("Failed to launch '{shell}': {err}")),
            }
        }
    }
}
