mod app;
mod config;
mod dir_size;
mod drag_window;
mod drop;
mod editor;
mod fs_entry;
mod input;
mod lsp;
mod ops;
mod preview;
mod prompt;
mod remote;
mod rsync;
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
use crossterm::cursor::SetCursorStyle;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    KeyEventKind, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui_image::picker::cap_parser::QueryStdioOptions;
use ratatui_image::picker::{Capability, Picker, ProtocolType};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::app::{
    App, FuzzyState, InputMode, MainPaneKind, MouseDragOrigin, PreviewSelection, ProjectFocus,
    PromptKind, RemoteDirResult, SshPickerEntry, SshPickerState, TaskResult, WorkspaceMode,
};
use crate::config::lua_runtime::{
    EditorBufferInfo, EditorKeyHookOutcome, KeyHookOutcome, LuaHostCommand, LuaRuntime,
    OpenHookOutcome,
};
use crate::config::{
    CliOverrides, Config, DropAction, PaneKind, SshEditMode, parse_sort_mode,
    resolve_default_editor, resolve_default_opener,
};
use crate::dir_size::{DirSizeRequest, DirSizeUpdate, DirSizeValue, spawn_dir_size_worker};
use crate::editor::{EditorAction, EditorMode, RemoteBufferTarget};
use crate::fs_entry::{FileEntry, FileKind};
use crate::input::{Action, map_key_event, map_mouse_event};
use crate::lsp::{LspEvent, LspManager};
use crate::ops::{Clipboard, ClipboardOrigin, TransferKind, TransferProgress};
use crate::preview::spawn_preview_worker;
use crate::preview::video_player::{VideoCommand, kitty_delete_video_seq, spawn_video_player};
use crate::prompt::PromptState;
use crate::remote::{ConnectOutcome, SshSession, SshTarget, discover_ssh_config_hosts};
use crate::rsync::{
    RsyncExcludeItem, RsyncModalState, RsyncOptions, RsyncScanResult, build_children_items,
};
use crate::search::{FuzzyBatch, FuzzyCandidate, spawn_fuzzy_walk};
use crate::watcher::{ConfigWatcher, DirWatcher};

const WATCH_DEBOUNCE: Duration = Duration::from_millis(150);
const CONFIG_WATCH_DEBOUNCE: Duration = Duration::from_millis(120);
const LSP_CHANGE_DEBOUNCE: Duration = Duration::from_millis(250);

static KEYBOARD_ENHANCEMENT_SUPPORTED: AtomicBool = AtomicBool::new(false);
static KEYBOARD_ENHANCEMENT_ACTIVE: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Parser)]
#[command(
    name = "fex",
    version,
    about = "Fast async 2-pane terminal file manager"
)]
struct Cli {
    /// Starting directory (or file paths to drag when --drag is passed)
    paths: Vec<PathBuf>,

    /// Connect to a remote SSH host on startup (e.g. `mybox`, `user@host`, `user@host:/path`)
    #[arg(long)]
    ssh: Option<String>,

    /// Launch the built-in Wayland drag-and-drop popup for the given path(s)
    #[arg(long)]
    drag: bool,

    /// Probe terminal graphics capabilities (including Kitty /dev/shm support) and exit
    #[arg(long)]
    check_graphics: bool,

    /// Internal: render page 1 of a PDF to a PNG and print the page count
    #[arg(long, hide = true, num_args = 2, allow_hyphen_values = true, value_names = ["PDF", "PNG"])]
    render_pdf: Option<Vec<PathBuf>>,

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
        if KEYBOARD_ENHANCEMENT_ACTIVE.swap(false, Ordering::Relaxed) {
            let _ = execute!(io::stdout(), PopKeyboardEnhancementFlags);
        }
        let _ = execute!(
            io::stdout(),
            SetCursorStyle::DefaultUserShape,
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
    if crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false) {
        KEYBOARD_ENHANCEMENT_SUPPORTED.store(true, Ordering::Relaxed);
        if execute!(
            stdout,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )
        .is_ok()
        {
            KEYBOARD_ENHANCEMENT_ACTIVE.store(true, Ordering::Relaxed);
        }
    }
    let backend = CrosstermBackend::new(stdout);
    Terminal::new(backend).context("failed to initialize ratatui terminal")
}

fn restore_terminal(terminal: &mut Terminal<CrosstermBackend<Stdout>>) {
    let _ = disable_raw_mode();
    if KEYBOARD_ENHANCEMENT_ACTIVE.swap(false, Ordering::Relaxed) {
        let _ = execute!(terminal.backend_mut(), PopKeyboardEnhancementFlags);
    }
    let _ = execute!(
        terminal.backend_mut(),
        SetCursorStyle::DefaultUserShape,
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
    if KEYBOARD_ENHANCEMENT_SUPPORTED.load(Ordering::Relaxed)
        && execute!(
            backend,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )
        .is_ok()
    {
        KEYBOARD_ENHANCEMENT_ACTIVE.store(true, Ordering::Relaxed);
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

    fn stop_and_join(&mut self) {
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

fn query_terminal_picker() -> Picker {
    let mut query_opts = QueryStdioOptions::default();
    #[cfg(not(windows))]
    {
        query_opts.kitty_shared_memory_object = QueryStdioOptions::probe_kitty_smo();
    }
    Picker::from_query_stdio_with_options(query_opts).unwrap_or_else(|_| Picker::halfblocks())
}

fn run_check_graphics() -> Result<()> {
    enable_raw_mode().context("failed to enable raw mode")?;
    let picker = query_terminal_picker();
    let _ = disable_raw_mode();

    let proto = picker.protocol_type();
    let font = picker.font_size();
    let caps = picker.capabilities();
    let has_shm = caps.contains(&Capability::KittySharedMemory);
    let mode = match (proto, has_shm) {
        (ProtocolType::Kitty, true) => "kitty-shm (/dev/shm, full res, up to 60 fps)",
        (ProtocolType::Kitty, false) => "kitty-base64 (inline PTY fallback, capped 640px / 15 fps)",
        (ProtocolType::Sixel, _) => "sixel",
        (ProtocolType::Iterm2, _) => "iterm2",
        (ProtocolType::Halfblocks, _) => "halfblocks",
    };
    println!("protocol: {proto:?}");
    println!("cell_size: {}x{} px", font.width, font.height);
    println!("tmux: {}", picker.tmux_detected());
    println!("kitty_shm: {}", if has_shm { "yes" } else { "no" });
    println!("video_path: {mode}");
    println!("capabilities: {caps:?}");
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    if cli.check_graphics {
        return run_check_graphics();
    }

    if let Some([pdf, png]) = cli.render_pdf.as_deref() {
        match preview::media::render_pdf_to_png(pdf, png) {
            Ok(pages) => println!("{pages}"),
            Err(err) => {
                eprintln!("{err}");
                std::process::exit(1);
            }
        }
        return Ok(());
    }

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

    let mut initial_ssh: Option<SshTarget> = match cli.ssh {
        Some(ref raw) => Some(
            SshTarget::parse(raw, true).ok_or_else(|| anyhow!("invalid --ssh target '{raw}'"))?,
        ),
        None => None,
    };

    let first_arg = cli.paths.into_iter().next();
    if initial_ssh.is_none()
        && let Some(ref p) = first_arg
        && let Some(parsed) = SshTarget::parse(&p.to_string_lossy(), false)
    {
        initial_ssh = Some(parsed);
    }

    let start_dir = if initial_ssh.is_some() {
        std::env::current_dir().context("failed to determine current directory")?
    } else {
        match first_arg {
            Some(p) if p.is_dir() => p,
            Some(p) => p
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from(".")),
            None => std::env::current_dir().context("failed to determine current directory")?,
        }
    };

    install_panic_hook();
    let mut terminal = setup_terminal(config.mouse)?;

    // Query terminal graphics protocol (Kitty / Sixel / iTerm2) and POSIX shared-memory
    // transfer support (`t=s`) after entering raw mode; gracefully fall back to Unicode
    // half-blocks if unsupported or unresponsive.
    let picker = query_terminal_picker();

    let final_cwd = run_app(
        &mut terminal,
        start_dir,
        initial_ssh,
        config,
        lua,
        cli_overrides,
        picker,
    )
    .await;
    restore_terminal(&mut terminal);

    let final_cwd = final_cwd?;
    if let Some(cwd_file) = cli.cwd_file {
        std::fs::write(&cwd_file, final_cwd.to_string_lossy().as_bytes())
            .with_context(|| format!("failed to write cwd file {}", cwd_file.display()))?;
    }

    Ok(())
}

enum SshConnectResult {
    Connected {
        session: Arc<SshSession>,
        initial_dir: PathBuf,
    },
    NeedsInteractive(SshTarget),
    Err(String),
}

enum RemoteFileReady {
    OpenLocal {
        session: Arc<SshSession>,
        remote_path: PathBuf,
        local_path: PathBuf,
        entry: FileEntry,
        force_external: bool,
    },
    DragLocal(Vec<PathBuf>),
    CopyLocal(Vec<PathBuf>),
    Err(String),
}

enum PendingTransfer {
    Paste {
        clip: Clipboard,
        dest_dir: PathBuf,
        dst_remote: Option<Arc<SshSession>>,
    },
    Drop {
        sources: Vec<PathBuf>,
        kind: DropTransferKind,
        dest_dir: PathBuf,
        dst_remote: Option<Arc<SshSession>>,
    },
    DeleteRemote {
        session: Arc<SshSession>,
        targets: Vec<PathBuf>,
    },
    Rsync {
        clip: Clipboard,
        dest_dir: PathBuf,
        dst_remote: Option<Arc<SshSession>>,
        opts: RsyncOptions,
    },
}

impl PendingTransfer {
    fn involved_sessions(&self) -> Vec<Arc<SshSession>> {
        let mut sessions: Vec<Arc<SshSession>> = Vec::new();
        match self {
            Self::Paste {
                clip, dst_remote, ..
            }
            | Self::Rsync {
                clip, dst_remote, ..
            } => {
                if let ClipboardOrigin::Remote(ref src) = clip.origin {
                    sessions.push(Arc::clone(src));
                }
                if let Some(dst) = dst_remote
                    && sessions.iter().all(|s| s.id != dst.id)
                {
                    sessions.push(Arc::clone(dst));
                }
            }
            Self::Drop { dst_remote, .. } => {
                if let Some(dst) = dst_remote {
                    sessions.push(Arc::clone(dst));
                }
            }
            Self::DeleteRemote { session, .. } => {
                sessions.push(Arc::clone(session));
            }
        }
        sessions
    }

    fn initial_kind(&self) -> TransferKind {
        match self {
            Self::DeleteRemote { .. } => TransferKind::Delete,
            Self::Rsync { .. } => TransferKind::Rsync,
            Self::Drop { kind, dst_remote, .. } => match (kind, dst_remote.is_some()) {
                (DropTransferKind::Symlink, _) => TransferKind::Symlink,
                (_, true) => TransferKind::Upload,
                (DropTransferKind::Move, false) => TransferKind::Move,
                (DropTransferKind::Copy, false) => TransferKind::Copy,
            },
            Self::Paste {
                clip, dst_remote, ..
            } => match (&clip.origin, dst_remote) {
                (ClipboardOrigin::Local, None) => {
                    if clip.is_cut {
                        TransferKind::Move
                    } else {
                        TransferKind::Copy
                    }
                }
                (ClipboardOrigin::Local, Some(_)) => TransferKind::Upload,
                (ClipboardOrigin::Remote(_), None) => TransferKind::Download,
                (ClipboardOrigin::Remote(s), Some(d)) if s.id == d.id => {
                    if clip.is_cut {
                        TransferKind::RemoteMove
                    } else {
                        TransferKind::RemoteCopy
                    }
                }
                (ClipboardOrigin::Remote(_), Some(_)) => TransferKind::CrossHost,
            },
        }
    }
}

enum TransferAuthEvent {
    Ready(PendingTransfer),
    NeedsInteractive {
        session: Arc<SshSession>,
        pending: PendingTransfer,
    },
    Err(String),
}

struct Channels {
    preview_tx: mpsc::UnboundedSender<preview::PreviewRequest>,
    video_tx: mpsc::UnboundedSender<VideoCommand>,
    dir_size_tx: mpsc::UnboundedSender<DirSizeRequest>,
    dir_size_result_tx: mpsc::UnboundedSender<DirSizeUpdate>,
    op_tx: mpsc::UnboundedSender<TaskResult>,
    progress_tx: mpsc::UnboundedSender<TransferProgress>,
    transfer_auth_tx: mpsc::UnboundedSender<TransferAuthEvent>,
    rsync_scan_tx: mpsc::UnboundedSender<RsyncScanResult>,
    fuzzy_tx: mpsc::UnboundedSender<FuzzyBatch>,
    remote_dir_tx: mpsc::UnboundedSender<RemoteDirResult>,
    ssh_connect_tx: mpsc::UnboundedSender<SshConnectResult>,
    remote_file_tx: mpsc::UnboundedSender<RemoteFileReady>,
    cli_overrides: CliOverrides,
}

enum SuspendAction {
    Open(OpenSpec),
    BulkRename(Vec<PathBuf>),
    Subshell,
    SshInteractiveAuth(SshTarget),
    SshReauthForTransfer {
        session: Arc<SshSession>,
        pending: PendingTransfer,
    },
    RemoteEditLocal {
        session: Arc<SshSession>,
        remote_path: PathBuf,
        local_path: PathBuf,
        editor: String,
    },
    RemoteEditRemote {
        session: Arc<SshSession>,
        remote_path: PathBuf,
        editor: String,
    },
    RemoteSubshell {
        session: Arc<SshSession>,
        remote_cwd: PathBuf,
    },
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
    initial_ssh: Option<SshTarget>,
    config: Config,
    lua: LuaRuntime,
    cli_overrides: CliOverrides,
    picker: Picker,
) -> Result<PathBuf> {
    let preview_cfg = Arc::new(RwLock::new(config.preview.clone()));
    let syntax_ctx = Arc::new(RwLock::new((config.theme.clone(), config.syntax.clone())));
    let mut app = App::new(start_dir, config)?;
    let is_kitty = picker.protocol_type() == ProtocolType::Kitty;
    let is_tmux = picker.tmux_detected();
    let (preview_tx, mut preview_rx) = spawn_preview_worker(
        picker.clone(),
        Arc::clone(&preview_cfg),
        Arc::clone(&syntax_ctx),
    );
    let (video_tx, mut video_rx) = spawn_video_player(
        picker,
        Arc::clone(&preview_cfg),
        Arc::clone(&app.preview_render_size),
    );
    let (dir_size_tx, mut dir_size_rx) = spawn_dir_size_worker();
    let (remote_du_tx, mut remote_du_rx) = mpsc::unbounded_channel::<DirSizeUpdate>();
    let (op_tx, mut op_rx) = mpsc::unbounded_channel::<TaskResult>();
    let (progress_tx, mut progress_rx) = mpsc::unbounded_channel::<TransferProgress>();
    let (transfer_auth_tx, mut transfer_auth_rx) = mpsc::unbounded_channel::<TransferAuthEvent>();
    let (rsync_scan_tx, mut rsync_scan_rx) = mpsc::unbounded_channel::<RsyncScanResult>();
    let (fuzzy_tx, mut fuzzy_rx) = mpsc::unbounded_channel::<FuzzyBatch>();
    let (remote_dir_tx, mut remote_dir_rx) = mpsc::unbounded_channel::<RemoteDirResult>();
    let (ssh_connect_tx, mut ssh_connect_rx) = mpsc::unbounded_channel::<SshConnectResult>();
    let (remote_file_tx, mut remote_file_rx) = mpsc::unbounded_channel::<RemoteFileReady>();
    let (lsp_tx, mut lsp_rx) = mpsc::unbounded_channel::<LspEvent>();
    let (watch_tx, mut watch_rx) = mpsc::unbounded_channel::<()>();
    let (cfg_watch_tx, mut cfg_watch_rx) = mpsc::unbounded_channel::<()>();
    let mut lsp = LspManager::new(app.config.lsp.clone(), lsp_tx);

    let mut watcher = DirWatcher::new(watch_tx);
    watcher.watch(&app.cwd);

    let mut config_watcher = ConfigWatcher::new(cfg_watch_tx);
    config_watcher.sync_dirs(&lua.config_watch_dirs(&cli_overrides));

    let channels = Channels {
        preview_tx,
        video_tx,
        dir_size_tx,
        dir_size_result_tx: remote_du_tx,
        op_tx,
        progress_tx,
        transfer_auth_tx,
        rsync_scan_tx,
        fuzzy_tx,
        remote_dir_tx,
        ssh_connect_tx,
        remote_file_tx,
        cli_overrides: cli_overrides.clone(),
    };

    if let Some(first_warn) = lua.startup_warnings.first() {
        app.set_error(format!("Config warning: {first_warn}"));
    }

    let _ = apply_lua_commands(&mut app, &lua, &mut lsp, &channels);
    if !app.is_remote() {
        watcher.watch(&app.cwd);
    }

    if let Some(target) = initial_ssh {
        spawn_ssh_connect(&mut app, target, &channels);
    } else {
        if let Some(req) = app.make_preview_request() {
            let _ = channels.preview_tx.send(req);
        }
        let _ = channels.video_tx.send(app.video_command_for_selection());
        let _ = channels.dir_size_tx.send(app.make_dir_size_request(false));
        if let Some(entry) = app.selected_entry().cloned() {
            let errs = lua.dispatch_select(&entry);
            report_lua_errors(&mut app, &errs);
            let _ = apply_lua_commands(&mut app, &lua, &mut lsp, &channels);
        }
    }

    let mut input = TerminalInput::spawn();
    let mut watch_deadline: Option<Instant> = None;
    let mut cfg_watch_deadline: Option<Instant> = None;
    let mut lsp_change_deadline: Option<(Instant, PathBuf)> = None;
    let mut had_live_video = false;
    let mut bar_eval = lua.bar_evaluator();
    let mut last_bar_error: Option<String> = None;
    let mut last_cursor_style: Option<SetCursorStyle> = None;

    loop {
        let desired_cursor_style = if app.is_editor_focused() && !app.is_editor_prompt_active() {
            match app.editor.mode {
                EditorMode::Insert => SetCursorStyle::SteadyBar,
                EditorMode::Normal
                | EditorMode::Visual { .. }
                | EditorMode::Command(_)
                | EditorMode::Search { .. } => SetCursorStyle::SteadyBlock,
            }
        } else {
            SetCursorStyle::DefaultUserShape
        };
        if last_cursor_style != Some(desired_cursor_style) {
            let _ = execute!(terminal.backend_mut(), desired_cursor_style);
            last_cursor_style = Some(desired_cursor_style);
        }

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
        if let Some(seq) = app.take_pending_video_transmit() {
            let _ = terminal.backend_mut().write_all(seq.as_bytes());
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
            lsp.shutdown_all();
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

        let lsp_change_sleep = async {
            match lsp_change_deadline {
                Some((deadline, _)) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending::<()>().await,
            }
        };

        tokio::select! {
            maybe_event = input.rx.recv() => {
                let Some(first_event) = maybe_event else {
                    break;
                };
                // Coalesce burst input events (e.g. rapid scroll wheel or key repeat)
                // into one render tick so the UI never lags behind queued events.
                let mut batch = vec![first_event];
                while batch.len() < 32 {
                    match input.rx.try_recv() {
                        Ok(ev) => batch.push(ev),
                        Err(_) => break,
                    }
                }
                for event in batch {
                    match event {
                        Event::Key(key) => {
                            if key.kind == KeyEventKind::Release {
                                continue;
                            }
                            app.clear_status();

                            let prev_workspace = app.workspace;
                            let prev_ed_mode = app.editor.mode.lua_name();
                            let prev_buf_len = app.editor.buffers.len();
                            let prev_buf_chars = app
                                .editor
                                .active_buffer()
                                .map(|b| (b.path.clone(), b.rope.len_chars(), b.undo_stack.len()));

                            let suspend: Option<SuspendAction> = if app.is_editor_focused() {
                                if let Some(mode_bucket) = app.editor.mode.keymap_mode_bucket() {
                                    let buf_info = app
                                        .editor
                                        .active_buffer()
                                        .map(EditorBufferInfo::from_buffer);
                                    let (hook_outcome, errs) = lua.dispatch_editor_key(
                                        key,
                                        mode_bucket,
                                        &app.cwd,
                                        app.project_root.as_deref(),
                                        buf_info.as_ref(),
                                    );
                                    report_lua_errors(&mut app, &errs);
                                    let from_cmds =
                                        apply_lua_commands(&mut app, &lua, &mut lsp, &channels);

                                    match hook_outcome {
                                        EditorKeyHookOutcome::Handled => from_cmds,
                                        EditorKeyHookOutcome::NamedAction(name) => {
                                            let ed_action = app
                                                .editor
                                                .run_named_action(&name, &app.config.project);
                                            handle_editor_action(
                                                &mut app, &lua, &mut lsp, ed_action, &channels,
                                            )
                                            .or(from_cmds)
                                        }
                                        EditorKeyHookOutcome::EditorCmd(cmd) => {
                                            let ed_action = app.editor.run_command(&cmd);
                                            handle_editor_action(
                                                &mut app, &lua, &mut lsp, ed_action, &channels,
                                            )
                                            .or(from_cmds)
                                        }
                                        EditorKeyHookOutcome::Pass => {
                                            let ed_action =
                                                app.editor.handle_key(key, &app.config.project);
                                            handle_editor_action(
                                                &mut app, &lua, &mut lsp, ed_action, &channels,
                                            )
                                            .or(from_cmds)
                                        }
                                    }
                                } else {
                                    let ed_action = app.editor.handle_key(key, &app.config.project);
                                    handle_editor_action(
                                        &mut app, &lua, &mut lsp, ed_action, &channels,
                                    )
                                }
                            } else if matches!(app.mode, InputMode::Normal) {
                                let (hook_outcome, errs) =
                                    lua.dispatch_key(key, &app.cwd, app.selected_entry());
                                report_lua_errors(&mut app, &errs);

                                let from_cmds =
                                    apply_lua_commands(&mut app, &lua, &mut lsp, &channels);

                                match hook_outcome {
                                    KeyHookOutcome::Handled => from_cmds,
                                    KeyHookOutcome::Action(act) => {
                                        handle_action(&mut app, &lua, &mut lsp, act, &channels)
                                            .or(from_cmds)
                                    }
                                    KeyHookOutcome::Pass => {
                                        let action = map_key_event(key, &app.mode);
                                        handle_action(&mut app, &lua, &mut lsp, action, &channels)
                                            .or(from_cmds)
                                    }
                                }
                            } else {
                                let action = map_key_event(key, &app.mode);
                                handle_action(&mut app, &lua, &mut lsp, action, &channels)
                            };

                            // Schedule debounced LSP didChange if active buffer content changed.
                            let now_buf_chars = app
                                .editor
                                .active_buffer()
                                .map(|b| (b.path.clone(), b.rope.len_chars(), b.undo_stack.len()));
                            if app.editor.buffers.len() == prev_buf_len
                                && now_buf_chars != prev_buf_chars
                                && let Some(buf) = app.editor.active_buffer()
                                && buf.remote.is_none()
                                && let Some(ref p) = buf.path
                            {
                                lsp_change_deadline =
                                    Some((Instant::now() + LSP_CHANGE_DEBOUNCE, p.clone()));
                            }

                            let now_ed_mode = app.editor.mode.lua_name();
                            if app.workspace != prev_workspace
                                || (app.workspace == WorkspaceMode::Project
                                    && now_ed_mode != prev_ed_mode)
                            {
                                let errs = lua.dispatch_mode_change(
                                    app.workspace.lua_name(),
                                    prev_workspace.lua_name(),
                                    (app.workspace == WorkspaceMode::Project)
                                        .then_some(now_ed_mode),
                                    &app.cwd,
                                    app.project_root.as_deref(),
                                );
                                report_lua_errors(&mut app, &errs);
                                let _ = apply_lua_commands(&mut app, &lua, &mut lsp, &channels);
                            }

                            if !app.is_remote() {
                                watcher.watch(&app.cwd);
                            }

                            if let Some(action) = suspend {
                                execute_suspend_flow(
                                    terminal,
                                    &mut app,
                                    action,
                                    &mut input,
                                    &channels,
                                    &mut watch_deadline,
                                )
                                .await;
                                break;
                            }
                            if app.should_quit {
                                break;
                            }
                        }
                        Event::Paste(text) => {
                            app.clear_status();
                            if app.is_editor_focused() {
                                app.editor.handle_paste(&text, &app.config.project);
                                if let Some(buf) = app.editor.active_buffer()
                                    && buf.remote.is_none()
                                    && let Some(ref p) = buf.path
                                {
                                    lsp_change_deadline =
                                        Some((Instant::now() + LSP_CHANGE_DEBOUNCE, p.clone()));
                                }
                            } else {
                                handle_paste_event(&mut app, &text, &channels);
                            }
                            if !app.is_remote() {
                                watcher.watch(&app.cwd);
                            }
                        }
                        Event::Mouse(ev) => {
                            let action = map_mouse_event(
                                ev,
                                &app.mode,
                                app.list_area,
                                app.parent_inner_area,
                                app.preview_area,
                                app.editor_area,
                            );
                            if !matches!(action, Action::None) {
                                let prev_workspace = app.workspace;
                                let prev_ed_mode = app.editor.mode.lua_name();
                                let suspend =
                                    handle_action(&mut app, &lua, &mut lsp, action, &channels);

                                let now_ed_mode = app.editor.mode.lua_name();
                                if app.workspace != prev_workspace
                                    || (app.workspace == WorkspaceMode::Project
                                        && now_ed_mode != prev_ed_mode)
                                {
                                    let errs = lua.dispatch_mode_change(
                                        app.workspace.lua_name(),
                                        prev_workspace.lua_name(),
                                        (app.workspace == WorkspaceMode::Project)
                                            .then_some(now_ed_mode),
                                        &app.cwd,
                                        app.project_root.as_deref(),
                                    );
                                    report_lua_errors(&mut app, &errs);
                                    let _ = apply_lua_commands(&mut app, &lua, &mut lsp, &channels);
                                }

                                if !app.is_remote() {
                                    watcher.watch(&app.cwd);
                                }

                                if let Some(action) = suspend {
                                    execute_suspend_flow(
                                        terminal,
                                        &mut app,
                                        action,
                                        &mut input,
                                        &channels,
                                        &mut watch_deadline,
                                    )
                                    .await;
                                    break;
                                }
                            }
                        }
                        Event::Resize(_, _) => {}
                        _ => {}
                    }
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
            Some(remote_du) = remote_du_rx.recv() => {
                app.apply_dir_size_update(remote_du);
            }
            Some(fuzzy_batch) = fuzzy_rx.recv() => {
                app.apply_fuzzy_batch(fuzzy_batch);
            }
            Some(rsync_scan) = rsync_scan_rx.recv() => {
                if let InputMode::Rsync(ref mut state) = app.mode {
                    state.apply_scan_result(rsync_scan);
                }
            }
            Some(remote_dir) = remote_dir_rx.recv() => {
                if app.apply_remote_dir_result(remote_dir) {
                    if let Some(req) = app.make_preview_request() {
                        let _ = channels.preview_tx.send(req);
                    }
                    let _ = channels.video_tx.send(app.video_command_for_selection());
                }
            }
            Some(conn_res) = ssh_connect_rx.recv() => {
                match conn_res {
                    SshConnectResult::Connected { session, initial_dir } => {
                        let label = session.display_label();
                        app.enter_remote_session(session, initial_dir.clone());
                        app.set_info(format!("Connected to {label}"));
                        spawn_remote_dir_load(&mut app, initial_dir, None, &channels);
                    }
                    SshConnectResult::NeedsInteractive(target) => {
                        execute_suspend_flow(
                            terminal,
                            &mut app,
                            SuspendAction::SshInteractiveAuth(target),
                            &mut input,
                            &channels,
                            &mut watch_deadline,
                        )
                        .await;
                    }
                    SshConnectResult::Err(err) => {
                        app.set_error(format!("SSH: {err}"));
                    }
                }
            }
            Some(file_ready) = remote_file_rx.recv() => {
                app.finish_remote_fetch();
                match file_ready {
                    RemoteFileReady::OpenLocal {
                        session,
                        remote_path,
                        local_path,
                        entry,
                        force_external,
                    } => {
                        if entry.kind == FileKind::Text
                            && !force_external
                            && app.config.project.open_on_enter
                        {
                            let target = RemoteBufferTarget {
                                session,
                                remote_path: remote_path.clone(),
                            };
                            match app.open_file_in_editor(local_path, Some(target)) {
                                Ok(()) => {
                                    app.set_info(format!(
                                        "Opened remote {} in editor",
                                        entry.name
                                    ));
                                    notify_buf_open(&mut app, &lua, &mut lsp, &channels);
                                }
                                Err(err) => app.set_error(format!("{err}")),
                            }
                        } else if entry.kind == FileKind::Text {
                            let editor = resolve_default_editor(app.config.editor.as_deref());
                            execute_suspend_flow(
                                terminal,
                                &mut app,
                                SuspendAction::RemoteEditLocal {
                                    session,
                                    remote_path,
                                    local_path,
                                    editor,
                                },
                                &mut input,
                                &channels,
                                &mut watch_deadline,
                            )
                            .await;
                        } else {
                            let local_entry = FileEntry {
                                path: local_path,
                                ..entry
                            };
                            if let Some(spec) =
                                resolve_open_spec(&mut app, &lua, &mut lsp, &local_entry, &channels)
                            {
                                execute_suspend_flow(
                                    terminal,
                                    &mut app,
                                    SuspendAction::Open(spec),
                                    &mut input,
                                    &channels,
                                    &mut watch_deadline,
                                )
                                .await;
                            }
                        }
                    }
                    RemoteFileReady::DragLocal(paths) => {
                        match ops::spawn_drag_source(
                            &paths,
                            app.config.drag_cmd.as_ref(),
                            &channels.cli_overrides,
                        ) {
                            Ok(tool) => {
                                app.set_info(format!(
                                    "Drag ready for {} remote item(s) ({tool})",
                                    paths.len()
                                ));
                            }
                            Err(err) => app.set_error(format!("{err}")),
                        }
                    }
                    RemoteFileReady::CopyLocal(paths) => {
                        match ops::copy_files_to_clipboard(&paths) {
                            Ok(via) => {
                                app.set_info(format!(
                                    "Copied {} remote item(s) ({via})",
                                    paths.len()
                                ));
                            }
                            Err(err) => app.set_error(format!("{err}")),
                        }
                    }
                    RemoteFileReady::Err(err) => {
                        app.set_error(format!("SSH download failed: {err}"));
                    }
                }
            }
            Some(lsp_ev) = lsp_rx.recv() => {
                match lsp_ev {
                    LspEvent::Diagnostics { path, items } => {
                        let canon = std::fs::canonicalize(&path).unwrap_or(path);
                        if items.is_empty() {
                            app.lsp_diagnostics.remove(&canon);
                        } else {
                            app.lsp_diagnostics.insert(canon, items);
                        }
                    }
                    LspEvent::GotoDefinition { path, line, col } => {
                        match app.open_file_in_editor(path.clone(), None) {
                            Ok(()) => {
                                app.editor
                                    .goto_position(line, col, app.config.project.tab_width);
                                notify_buf_open(&mut app, &lua, &mut lsp, &channels);
                            }
                            Err(err) => app.set_error(format!("LSP goto failed: {err}")),
                        }
                    }
                    LspEvent::Hover { title, content } => {
                        app.mode = InputMode::Hover { title, content };
                    }
                    LspEvent::Status(msg) => app.set_info(msg),
                    LspEvent::Error(msg) => app.set_error(msg),
                }
            }
            _ = lsp_change_sleep => {
                if let Some((_, path)) = lsp_change_deadline.take()
                    && let Some(buf) = app
                        .editor
                        .buffers
                        .iter()
                        .find(|b| b.remote.is_none() && b.path.as_deref() == Some(path.as_path()))
                {
                    lsp.did_change(&path, buf.rope.to_string());
                }
            }
            Some(()) = watch_rx.recv() => {
                while watch_rx.try_recv().is_ok() {}
                if !app.op_in_progress && !app.is_remote() {
                    watch_deadline = Some(Instant::now() + WATCH_DEBOUNCE);
                }
            }
            _ = watch_sleep => {
                watch_deadline = None;
                if !app.is_remote() {
                    app.invalidate_dir_size_cache();
                    if app.reload_dir(None).is_ok() {
                        if let Some(req) = app.make_preview_request() {
                            let _ = channels.preview_tx.send(req);
                        }
                        let _ = channels.video_tx.send(app.video_command_for_selection());
                        let _ = channels.dir_size_tx.send(app.make_dir_size_request(false));
                    }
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
                            || app.config.preview.max_bytes != fresh_cfg.preview.max_bytes
                            || app.config.syntax != fresh_cfg.syntax;

                        app.config.apply_safe_reload(fresh_cfg);
                        app.refresh_parent_entries();
                        app.refresh_syntax_theme();
                        lsp.sync_config(app.config.lsp.clone());
                        bar_eval = fresh_bar_eval;
                        last_bar_error = None;
                        if let Ok(mut guard) = preview_cfg.write() {
                            *guard = app.config.preview.clone();
                        }
                        if let Ok(mut guard) = syntax_ctx.write() {
                            *guard = (app.config.theme.clone(), app.config.syntax.clone());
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
            Some(mut prog) = progress_rx.recv() => {
                while let Ok(newer) = progress_rx.try_recv() {
                    prog = newer;
                }
                app.apply_transfer_progress(prog);
            }
            Some(auth_ev) = transfer_auth_rx.recv() => {
                match auth_ev {
                    TransferAuthEvent::Ready(pending) => {
                        execute_pending_transfer(&mut app, pending, &channels);
                    }
                    TransferAuthEvent::NeedsInteractive { session, pending } => {
                        execute_suspend_flow(
                            terminal,
                            &mut app,
                            SuspendAction::SshReauthForTransfer { session, pending },
                            &mut input,
                            &channels,
                            &mut watch_deadline,
                        )
                        .await;
                    }
                    TransferAuthEvent::Err(msg) => {
                        app.op_in_progress = false;
                        app.transfer = None;
                        app.set_error(msg);
                    }
                }
            }
            Some(task_res) = op_rx.recv() => {
                let select_target = match &task_res {
                    TaskResult::Ok { select_path, .. } => select_path.clone(),
                    TaskResult::Err(_) => None,
                };
                if app.apply_task_result(task_res) {
                    if app.is_remote() {
                        let cwd = app.cwd.clone();
                        spawn_remote_dir_load(&mut app, cwd, select_target, &channels);
                    } else {
                        if let Some(req) = app.make_preview_request() {
                            let _ = channels.preview_tx.send(req);
                        }
                        let _ = channels.video_tx.send(app.video_command_for_selection());
                        let _ = channels.dir_size_tx.send(app.make_dir_size_request(false));
                    }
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
    lsp: &mut LspManager,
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
                if let Some(s) = handle_action(app, lua, lsp, act, channels) {
                    pending = Some(s);
                }
            }
            LuaHostCommand::OpenBuffer(raw_path) => {
                let resolved = if raw_path.is_absolute() {
                    raw_path
                } else {
                    app.cwd.join(raw_path)
                };
                match app.open_file_in_editor(resolved, None) {
                    Ok(()) => {
                        if let Some(s) = notify_buf_open(app, lua, lsp, channels) {
                            pending = Some(s);
                        }
                    }
                    Err(err) => app.set_error(format!("{err}")),
                }
            }
            LuaHostCommand::ToggleProjectMode => {
                app.toggle_project_mode();
                if (app.workspace == WorkspaceMode::Explorer
                    || app.main_pane == MainPaneKind::Preview)
                    && let Some(req) = app.make_preview_request()
                {
                    let _ = channels.preview_tx.send(req);
                }
            }
            LuaHostCommand::SaveBuffer(path) => {
                if let Some(s) =
                    handle_editor_action(app, lua, lsp, EditorAction::SaveCurrent(path), channels)
                {
                    pending = Some(s);
                }
            }
            LuaHostCommand::CloseBuffer(force) => {
                if let Some(s) = handle_editor_action(
                    app,
                    lua,
                    lsp,
                    EditorAction::CloseBuffer { force },
                    channels,
                ) {
                    pending = Some(s);
                }
            }
            LuaHostCommand::EditorCommand(raw_cmd) => {
                let ed_act = app.editor.run_command(&raw_cmd);
                if let Some(s) = handle_editor_action(app, lua, lsp, ed_act, channels) {
                    pending = Some(s);
                }
            }
            LuaHostCommand::FocusSidebar => {
                if app.workspace == WorkspaceMode::Project {
                    app.sidebar_visible = true;
                    app.project_focus = ProjectFocus::Sidebar;
                }
            }
            LuaHostCommand::FocusEditor => {
                if app.workspace == WorkspaceMode::Project {
                    if app.editor.has_buffers() {
                        app.main_pane = MainPaneKind::Editor;
                    }
                    app.project_focus = ProjectFocus::Main;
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
        InputMode::SshConnect(state) => {
            edit(&mut state.prompt);
            state.recompute();
            false
        }
        InputMode::Rsync(state) => {
            if let Some(ref mut p) = state.add_prompt {
                edit(p);
            }
            false
        }
        _ => false,
    }
}

fn handle_action(
    app: &mut App,
    lua: &LuaRuntime,
    lsp: &mut LspManager,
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
        Action::Quit => {
            if app.editor.has_dirty_buffers() {
                app.set_error(
                    "Unsaved editor changes — save (:w), close (:q!), or force quit (:qa!)",
                );
            } else {
                app.should_quit = true;
            }
        }
        Action::ToggleProjectMode => {
            app.toggle_project_mode();
            if app.workspace == WorkspaceMode::Project {
                if app.main_pane == MainPaneKind::Preview {
                    needs_preview = true;
                }
            } else {
                needs_preview = true;
            }
        }
        Action::ToggleSidebar => {
            if app.workspace == WorkspaceMode::Project {
                app.sidebar_visible = !app.sidebar_visible;
                if !app.sidebar_visible {
                    app.project_focus = ProjectFocus::Main;
                }
            }
        }
        Action::ToggleFocus => {
            if app.workspace == WorkspaceMode::Project {
                if !app.sidebar_visible {
                    app.sidebar_visible = true;
                    app.project_focus = ProjectFocus::Sidebar;
                } else {
                    app.project_focus = match app.project_focus {
                        ProjectFocus::Sidebar => {
                            if app.editor.has_buffers() {
                                app.main_pane = MainPaneKind::Editor;
                            }
                            ProjectFocus::Main
                        }
                        ProjectFocus::Main => ProjectFocus::Sidebar,
                    };
                }
            }
        }
        Action::NextBuffer => {
            if app.workspace == WorkspaceMode::Project && app.editor.has_buffers() {
                app.editor.next_buffer();
                app.main_pane = MainPaneKind::Editor;
                app.project_focus = ProjectFocus::Main;
            }
        }
        Action::PrevBuffer => {
            if app.workspace == WorkspaceMode::Project && app.editor.has_buffers() {
                app.editor.prev_buffer();
                app.main_pane = MainPaneKind::Editor;
                app.project_focus = ProjectFocus::Main;
            }
        }
        Action::SelectBuffer(idx) => {
            if app.workspace == WorkspaceMode::Project && app.editor.select_buffer(idx) {
                app.main_pane = MainPaneKind::Editor;
                app.project_focus = ProjectFocus::Main;
            }
        }
        Action::ClickPane { col, row } => {
            app.mouse_drag = None;
            let at = ratatui::layout::Position::new(col, row);
            if app.workspace == WorkspaceMode::Project
                && let Some(&(_, tab_idx)) = app
                    .editor_tab_hits
                    .iter()
                    .find(|(rect, _)| rect.contains(at))
            {
                app.preview_selection = None;
                app.editor.select_buffer(tab_idx);
                app.main_pane = MainPaneKind::Editor;
                app.project_focus = ProjectFocus::Main;
            } else if app.workspace == WorkspaceMode::Project && app.editor_area.contains(at) {
                app.preview_selection = None;
                app.project_focus = ProjectFocus::Main;
                app.main_pane = MainPaneKind::Editor;
                if app.editor_text_area.contains(at) {
                    if matches!(app.editor.mode, EditorMode::Visual { .. }) {
                        app.editor.mode = EditorMode::Normal;
                    }
                    let rel_row = row.saturating_sub(app.editor_text_area.y) as usize;
                    let rel_col = col.saturating_sub(app.editor_text_area.x) as usize;
                    app.editor
                        .click_text_cell(rel_row, rel_col, app.config.project.tab_width);
                    if let Some(buf) = app.editor.active_buffer() {
                        app.mouse_drag = Some(MouseDragOrigin::Editor(buf.cursor));
                    }
                }
            } else if app.list_area.contains(at) {
                app.preview_selection = None;
                if app.workspace == WorkspaceMode::Project {
                    app.project_focus = ProjectFocus::Sidebar;
                }
                if app.list_inner_area.contains(at) {
                    let rel_row = row.saturating_sub(app.list_inner_area.y) as usize;
                    let idx = app.list_state.offset().saturating_add(rel_row);
                    if idx < app.entries.len() {
                        if app.select_index(idx) {
                            needs_preview = true;
                        }
                        if app.register_list_click(idx) {
                            suspend_action = handle_action(app, lua, lsp, Action::Open, channels);
                        }
                    }
                }
            } else if app.workspace == WorkspaceMode::Explorer
                && app.parent_inner_area.contains(at)
            {
                app.preview_selection = None;
                let rel_row = row.saturating_sub(app.parent_inner_area.y) as usize;
                let idx = app.parent_list_state.offset().saturating_add(rel_row);
                if let Some(entry) = app.parent_entries.get(idx).cloned() {
                    if entry.is_dir {
                        if app.is_remote() {
                            spawn_remote_dir_load(app, entry.path, None, channels);
                        } else if app.change_dir(entry.path, None).is_ok() {
                            needs_preview = true;
                        }
                    } else if let Some(parent_dir) = entry.path.parent().map(Path::to_path_buf) {
                        if app.is_remote() {
                            spawn_remote_dir_load(app, parent_dir, Some(entry.path), channels);
                        } else if app.change_dir(parent_dir, Some(&entry.path)).is_ok() {
                            needs_preview = true;
                        }
                    }
                }
            } else if app.preview_area.contains(at) {
                if app.workspace == WorkspaceMode::Project {
                    app.project_focus = ProjectFocus::Main;
                }
                app.preview_selection = None;
                if app.preview_inner_area.contains(at) {
                    let rel_row = row.saturating_sub(app.preview_inner_area.y) as usize;
                    let rel_col = col.saturating_sub(app.preview_inner_area.x) as usize;
                    if let Some(pos) = app.preview_pos_from_rel(rel_row, rel_col) {
                        app.mouse_drag = Some(MouseDragOrigin::Preview(pos));
                    }
                }
            }
        }
        Action::DragPane { col, row } => match app.mouse_drag {
            Some(MouseDragOrigin::Preview(anchor)) => {
                let area = app.preview_inner_area;
                if area.width > 0 && area.height > 0 {
                    if row < area.y {
                        app.scroll_preview(-1);
                    } else if row >= area.y.saturating_add(area.height) {
                        app.scroll_preview(1);
                    }
                    if col < area.x {
                        app.scroll_preview_horizontal(-2);
                    } else if col >= area.x.saturating_add(area.width) {
                        app.scroll_preview_horizontal(2);
                    }
                    let clamped_row = row.clamp(area.y, area.y.saturating_add(area.height - 1));
                    let clamped_col = col.clamp(area.x, area.x.saturating_add(area.width - 1));
                    let rel_row = clamped_row.saturating_sub(area.y) as usize;
                    let rel_col = clamped_col.saturating_sub(area.x) as usize;
                    if let Some(cursor) = app.preview_pos_from_rel(rel_row, rel_col) {
                        app.preview_selection = Some(PreviewSelection { anchor, cursor });
                    }
                }
            }
            Some(MouseDragOrigin::Editor(anchor)) => {
                let area = app.editor_text_area;
                if area.width > 0 && area.height > 0 {
                    let tab_width = app.config.project.tab_width;
                    if row < area.y {
                        app.editor.scroll_viewport(-1);
                    } else if row >= area.y.saturating_add(area.height) {
                        app.editor.scroll_viewport(1);
                    }
                    if col < area.x {
                        app.editor.scroll_viewport_x(-2, tab_width);
                    } else if col >= area.x.saturating_add(area.width) {
                        app.editor.scroll_viewport_x(2, tab_width);
                    }
                    let clamped_row = row.clamp(area.y, area.y.saturating_add(area.height - 1));
                    let clamped_col = col.clamp(area.x, area.x.saturating_add(area.width - 1));
                    let rel_row = clamped_row.saturating_sub(area.y) as usize;
                    let rel_col = clamped_col.saturating_sub(area.x) as usize;
                    app.editor
                        .drag_select_text_cell(anchor, rel_row, rel_col, tab_width);
                }
            }
            None => {}
        },
        Action::ReleasePane { .. } => {
            if let Some(origin) = app.mouse_drag.take()
                && matches!(origin, MouseDragOrigin::Preview(_))
                && let Some(text) = app.preview_selection_text()
            {
                app.set_info(format!(
                    "Selected {} chars — y or Ctrl+Shift+C to copy, Esc to clear",
                    text.chars().count()
                ));
            }
        }
        Action::CopySelection => {
            if let Some(text) = app.preview_selection_text() {
                let via = copy_text_to_clipboard(&text);
                app.set_info(format!("Copied {} chars ({via})", text.chars().count()));
            } else {
                app.set_info("Select text in preview first to copy");
            }
        }
        Action::PasteClipboard => {
            if let Some(text) = ops::paste_from_system_clipboard()
                && !text.is_empty()
            {
                handle_paste_event(app, &text, channels);
            } else {
                app.set_info("Clipboard is empty");
            }
        }
        Action::MiddleClickPane { col, row } => {
            let at = ratatui::layout::Position::new(col, row);
            if app.workspace == WorkspaceMode::Project
                && let Some(&(_, tab_idx)) = app
                    .editor_tab_hits
                    .iter()
                    .find(|(rect, _)| rect.contains(at))
            {
                app.editor.select_buffer(tab_idx);
                let closing_path = app
                    .editor
                    .active_buffer()
                    .filter(|b| b.remote.is_none())
                    .and_then(|b| b.path.clone());
                match app.editor.close_active(false) {
                    Ok(now_empty) => {
                        if let Some(p) = closing_path {
                            lsp.did_close(&p);
                        }
                        if now_empty {
                            app.main_pane = MainPaneKind::Preview;
                            app.project_focus = ProjectFocus::Sidebar;
                            needs_preview = true;
                        }
                    }
                    Err(msg) => app.set_error(msg),
                }
            }
        }
        Action::ScrollEditor(delta) => {
            app.editor.scroll_viewport(delta);
        }
        Action::ScrollEditorHorizontal(delta) => {
            app.editor
                .scroll_viewport_x(delta, app.config.project.tab_width);
        }
        Action::Move(delta) => needs_preview = app.move_cursor(delta),
        Action::JumpTop => needs_preview = app.jump_top(),
        Action::JumpBottom => needs_preview = app.jump_bottom(),
        Action::EnterDir => {
            if let Some(entry) = app.selected_entry().cloned()
                && entry.is_dir
            {
                if app.is_remote() {
                    spawn_remote_dir_load(app, entry.path, None, channels);
                } else {
                    match app.change_dir(entry.path, None) {
                        Ok(()) => needs_preview = true,
                        Err(err) => app.set_error(format!("{err}")),
                    }
                }
            }
        }
        Action::Open | Action::OpenExternal => {
            let force_external = matches!(action, Action::OpenExternal);
            if let Some(entry) = app.selected_entry().cloned() {
                if entry.is_dir {
                    if app.is_remote() {
                        spawn_remote_dir_load(app, entry.path, None, channels);
                    } else {
                        match app.change_dir(entry.path, None) {
                            Ok(()) => needs_preview = true,
                            Err(err) => app.set_error(format!("{err}")),
                        }
                    }
                } else if let Some(sess) = app.remote.clone() {
                    if entry.kind == FileKind::Text
                        && force_external
                        && app.config.ssh.edit_mode == SshEditMode::Remote
                    {
                        let editor = resolve_default_editor(app.config.editor.as_deref());
                        suspend_action = Some(SuspendAction::RemoteEditRemote {
                            session: sess,
                            remote_path: entry.path,
                            editor,
                        });
                    } else if entry.kind != FileKind::Text
                        && !force_external
                        && app.workspace == WorkspaceMode::Project
                    {
                        app.main_pane = MainPaneKind::Preview;
                        needs_preview = true;
                    } else {
                        app.remote_fetch_in_progress = true;
                        app.set_info(format!("Downloading {}...", entry.name));
                        let tx = channels.remote_file_tx.clone();
                        let prog_tx = channels.progress_tx.clone();
                        tokio::spawn(async move {
                            let res = match sess
                                .fetch_to_cache_with_progress(
                                    &entry.path,
                                    entry.size,
                                    entry.modified,
                                    Some(prog_tx),
                                )
                                .await
                            {
                                Ok(local_path) => RemoteFileReady::OpenLocal {
                                    session: sess,
                                    remote_path: entry.path.clone(),
                                    local_path,
                                    entry,
                                    force_external,
                                },
                                Err(e) => RemoteFileReady::Err(format!("{e}")),
                            };
                            let _ = tx.send(res);
                        });
                    }
                } else if !force_external
                    && app.workspace == WorkspaceMode::Project
                    && entry.kind != FileKind::Text
                {
                    // Non-text media/PDF/archive in Project Mode renders natively in the big pane.
                    app.main_pane = MainPaneKind::Preview;
                    needs_preview = true;
                } else if !force_external && entry.kind == FileKind::Text {
                    let (outcome, errs) = lua.dispatch_open(&entry);
                    report_lua_errors(app, &errs);
                    let _ = apply_lua_commands(app, lua, lsp, channels);
                    match outcome {
                        OpenHookOutcome::Handled => {}
                        OpenHookOutcome::Command {
                            program,
                            args,
                            terminal,
                        } => {
                            suspend_action = Some(SuspendAction::Open(OpenSpec {
                                program,
                                args,
                                terminal,
                                reload_path: terminal.then(|| entry.path.clone()),
                            }));
                        }
                        OpenHookOutcome::Pass => {
                            if app.config.project.open_on_enter
                                || app.workspace == WorkspaceMode::Project
                            {
                                match app.open_file_in_editor(entry.path.clone(), None) {
                                    Ok(()) => {
                                        suspend_action = notify_buf_open(app, lua, lsp, channels);
                                    }
                                    Err(err) => app.set_error(format!("{err}")),
                                }
                            } else {
                                let editor = resolve_default_editor(app.config.editor.as_deref());
                                suspend_action = Some(SuspendAction::Open(OpenSpec {
                                    program: editor,
                                    args: vec![entry.path.to_string_lossy().into_owned()],
                                    terminal: true,
                                    reload_path: Some(entry.path.clone()),
                                }));
                            }
                        }
                    }
                } else if let Some(spec) = resolve_open_spec(app, lua, lsp, &entry, channels) {
                    suspend_action = Some(SuspendAction::Open(spec));
                }
            }
        }
        Action::GoParent => {
            if !app.can_go_parent() {
                app.set_info("At project root");
            } else if app.is_remote() {
                if let Some(parent) = app.cwd.parent().map(Path::to_path_buf)
                    && parent != app.cwd
                {
                    let old = app.cwd.clone();
                    spawn_remote_dir_load(app, parent, Some(old), channels);
                }
            } else {
                match app.go_parent() {
                    Ok(changed) => needs_preview = changed,
                    Err(err) => app.set_error(format!("{err}")),
                }
            }
        }
        Action::GoHome => {
            if app.workspace == WorkspaceMode::Project
                && let Some(root) = app.project_root.clone()
            {
                if root != app.cwd {
                    if app.is_remote() {
                        spawn_remote_dir_load(app, root, None, channels);
                    } else {
                        match app.change_dir(root, None) {
                            Ok(()) => needs_preview = true,
                            Err(err) => app.set_error(format!("{err}")),
                        }
                    }
                }
            } else if let Some(ref sess) = app.remote {
                let target = sess.remote_home.clone();
                if target != app.cwd {
                    spawn_remote_dir_load(app, target, None, channels);
                }
            } else {
                match app.go_home() {
                    Ok(changed) => needs_preview = changed,
                    Err(err) => app.set_error(format!("{err}")),
                }
            }
        }
        Action::ToggleHidden => {
            if app.is_remote() {
                app.show_hidden = !app.show_hidden;
                app.set_info(if app.show_hidden {
                    "Showing hidden files"
                } else {
                    "Hiding dotfiles"
                });
                let cwd = app.cwd.clone();
                spawn_remote_dir_load(app, cwd, None, channels);
            } else {
                match app.toggle_hidden() {
                    Ok(()) => {
                        needs_preview = true;
                        needs_dir_sizes = true;
                    }
                    Err(err) => app.set_error(format!("{err}")),
                }
            }
        }
        Action::CycleSort => {
            if app.is_remote() {
                app.sort_mode = app.sort_mode.next();
                app.set_info(format!("Sorted by {}", app.sort_mode.label()));
                let cwd = app.cwd.clone();
                spawn_remote_dir_load(app, cwd, None, channels);
            } else {
                match app.cycle_sort() {
                    Ok(()) => needs_preview = true,
                    Err(err) => app.set_error(format!("{err}")),
                }
            }
        }
        Action::ToggleMark => needs_preview = app.toggle_mark(),
        Action::ClearMarks => app.clear_marks(),
        Action::YankCopy => {
            if let Some(text) = app.preview_selection_text() {
                let via = copy_text_to_clipboard(&text);
                app.preview_selection = None;
                app.set_info(format!("Copied {} chars ({via})", text.chars().count()));
            } else {
                app.yank_copy();
            }
        }
        Action::YankCut => app.yank_cut(),
        Action::CopyPath => {
            let targets = app.active_targets();
            if !targets.is_empty() {
                let joined = targets
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("\n");
                let via = copy_text_to_clipboard(&joined);
                app.set_info(format!("Copied {} path(s) ({via})", targets.len()));
            }
        }
        Action::CopyFile => {
            let targets = app.active_targets();
            if !targets.is_empty() {
                if let Some(sess) = app.remote.clone() {
                    spawn_remote_fetch_for_local_tool(app, sess, targets, false, channels);
                } else {
                    match ops::copy_files_to_clipboard(&targets) {
                        Ok(via) => {
                            app.set_info(format!("Copied {} item(s) ({via})", targets.len()));
                        }
                        Err(err) => app.set_error(format!("{err}")),
                    }
                }
            }
        }
        Action::DragOut => {
            let targets = app.active_targets();
            if !targets.is_empty() {
                if let Some(sess) = app.remote.clone() {
                    spawn_remote_fetch_for_local_tool(app, sess, targets, true, channels);
                } else {
                    match ops::spawn_drag_source(
                        &targets,
                        app.config.drag_cmd.as_ref(),
                        &channels.cli_overrides,
                    ) {
                        Ok(tool) => {
                            app.set_info(format!(
                                "Drag ready for {} item(s) ({tool})",
                                targets.len()
                            ));
                        }
                        Err(err) => app.set_error(format!("{err}")),
                    }
                }
            }
        }
        Action::ConfirmDropCopy => {
            if let InputMode::ConfirmDrop(sources) =
                std::mem::replace(&mut app.mode, InputMode::Normal)
            {
                spawn_drop_transfer(app, sources, DropTransferKind::Copy, channels);
            }
        }
        Action::ConfirmDropMove => {
            if let InputMode::ConfirmDrop(sources) =
                std::mem::replace(&mut app.mode, InputMode::Normal)
            {
                spawn_drop_transfer(app, sources, DropTransferKind::Move, channels);
            }
        }
        Action::ConfirmDropSymlink => {
            if let InputMode::ConfirmDrop(sources) =
                std::mem::replace(&mut app.mode, InputMode::Normal)
            {
                spawn_drop_transfer(app, sources, DropTransferKind::Symlink, channels);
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
                            if let Some(spec) = resolve_open_spec(app, lua, lsp, &entry, channels) {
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
                app.clipboard = Some(Clipboard::copy_local(sources));
                app.set_info(format!("Yanked {count} dropped item(s) — press p to paste"));
            }
        }
        Action::ConfirmDropRsync => {
            if let InputMode::ConfirmDrop(sources) =
                std::mem::replace(&mut app.mode, InputMode::Normal)
                && !sources.is_empty()
            {
                if app.op_in_progress {
                    app.set_error("Another file operation is already running");
                } else {
                    open_rsync_modal(app, Clipboard::copy_local(sources), channels);
                }
            }
        }
        Action::Subshell => {
            if let Some(sess) = app.remote.clone() {
                suspend_action = Some(SuspendAction::RemoteSubshell {
                    session: sess,
                    remote_cwd: app.cwd.clone(),
                });
            } else {
                suspend_action = Some(SuspendAction::Subshell);
            }
        }
        Action::StartSshConnect => {
            let mut hosts = discover_ssh_config_hosts();
            for extra in &app.config.ssh.hosts {
                if !hosts.contains(extra) {
                    hosts.push(extra.clone());
                }
            }
            let connected_label = app.remote.as_ref().map(|s| s.display_label());
            app.mode = InputMode::SshConnect(Box::new(SshPickerState::new(hosts, connected_label)));
        }
        Action::SshDisconnect => match app.disconnect_remote() {
            Ok(true) => {
                needs_preview = true;
                needs_dir_sizes = true;
            }
            Ok(false) => app.set_info("Already browsing locally"),
            Err(err) => app.set_error(format!("Disconnect error: {err}")),
        },
        Action::SshMove(delta) => {
            if let InputMode::SshConnect(ref mut state) = app.mode {
                state.move_selection(delta);
            }
        }
        Action::SshSubmit => {
            if let InputMode::SshConnect(state) =
                std::mem::replace(&mut app.mode, InputMode::Normal)
            {
                let typed = state.prompt.as_str().trim().to_string();
                let selected = state.selected_item().cloned();
                match selected {
                    Some(SshPickerEntry::Disconnect(_))
                        if typed.is_empty()
                            || "disconnect".contains(&typed.to_ascii_lowercase())
                            || "local".contains(&typed.to_ascii_lowercase()) =>
                    {
                        match app.disconnect_remote() {
                            Ok(true) => {
                                needs_preview = true;
                                needs_dir_sizes = true;
                            }
                            Ok(false) => {}
                            Err(err) => app.set_error(format!("Disconnect error: {err}")),
                        }
                    }
                    Some(SshPickerEntry::Host(host))
                        if !typed.contains('@') && !typed.contains(':') && !typed.contains('/') =>
                    {
                        if let Some(target) = SshTarget::parse(&host, true) {
                            spawn_ssh_connect(app, target, channels);
                        }
                    }
                    _ => {
                        if let Some(target) = SshTarget::parse(&typed, true) {
                            spawn_ssh_connect(app, target, channels);
                        } else if !typed.is_empty() {
                            app.set_error(format!("Invalid SSH target '{typed}'"));
                        }
                    }
                }
            }
        }
        Action::Paste => {
            if app.op_in_progress {
                app.set_error("Another file operation is already running");
            } else if let Some(clip) = app.clipboard.clone() {
                spawn_paste_operation(app, clip, channels);
            } else {
                app.set_info("Clipboard is empty");
            }
        }
        Action::StartRsync => {
            if app.op_in_progress {
                app.set_error("Another file operation is already running");
            } else if let Some(clip) = app.clipboard.clone() {
                open_rsync_modal(app, clip, channels);
            } else {
                app.set_info("Clipboard is empty — yank (y/x) files first, then press Ctrl-p for rsync");
            }
        }
        Action::RsyncMove(delta) => {
            if let InputMode::Rsync(ref mut state) = app.mode {
                state.move_selection(delta);
            }
        }
        Action::RsyncToggleExclude => {
            if let InputMode::Rsync(ref mut state) = app.mode {
                state.toggle_selected_exclude();
            }
        }
        Action::RsyncExpandDir => {
            if let InputMode::Rsync(ref mut state) = app.mode {
                match state.clip.origin.clone() {
                    ClipboardOrigin::Local => state.expand_selected_local(),
                    ClipboardOrigin::Remote(sess) => {
                        if let Some((parent_rule, path, depth)) = state.selected_expandable_dir() {
                            let generation = state.generation;
                            let tx = channels.rsync_scan_tx.clone();
                            tokio::spawn(async move {
                                let res = sess
                                    .list_entries(&path, true, crate::fs_entry::SortMode::Name)
                                    .await
                                    .map(|entries| {
                                        let raw = entries
                                            .into_iter()
                                            .map(|e| (e.name, e.path, e.is_dir && !e.is_symlink))
                                            .collect();
                                        build_children_items(&parent_rule, depth + 1, raw)
                                    })
                                    .map_err(|e| format!("{e}"));
                                let _ = tx.send(RsyncScanResult {
                                    generation,
                                    parent_rule: Some(parent_rule),
                                    items: res,
                                });
                            });
                        }
                    }
                }
            }
        }
        Action::RsyncCollapseDir => {
            if let InputMode::Rsync(ref mut state) = app.mode {
                state.collapse_selected();
            }
        }
        Action::RsyncStartAddPattern => {
            if let InputMode::Rsync(ref mut state) = app.mode {
                state.add_prompt = Some(PromptState::empty());
            }
        }
        Action::RsyncRemovePattern => {
            if let InputMode::Rsync(ref mut state) = app.mode {
                state.remove_selected_custom();
            }
        }
        Action::RsyncToggleCompress => {
            if let InputMode::Rsync(ref mut state) = app.mode {
                state.compress = !state.compress;
            }
        }
        Action::RsyncToggleDelete => {
            if let InputMode::Rsync(ref mut state) = app.mode {
                state.delete_extraneous = !state.delete_extraneous;
            }
        }
        Action::RsyncToggleDryRun => {
            if let InputMode::Rsync(ref mut state) = app.mode {
                state.dry_run = !state.dry_run;
            }
        }
        Action::RsyncToggleGitignore => {
            if let InputMode::Rsync(ref mut state) = app.mode {
                state.respect_gitignore = !state.respect_gitignore;
            }
        }
        Action::RsyncSubmit => {
            if let InputMode::Rsync(state) = std::mem::replace(&mut app.mode, InputMode::Normal) {
                let opts = state.to_options();
                let pending = PendingTransfer::Rsync {
                    clip: state.clip,
                    dest_dir: state.dest_dir,
                    dst_remote: state.dst_remote,
                    opts,
                };
                start_or_preflight_transfer(app, pending, channels);
            }
        }
        Action::StartDelete => {
            let targets = app.active_targets();
            if !targets.is_empty() {
                app.mode = InputMode::ConfirmDelete {
                    targets,
                    allow_trash: app.config.trash && !app.is_remote(),
                };
            }
        }
        Action::ConfirmTrash => {
            if let InputMode::ConfirmDelete { targets, .. } =
                std::mem::replace(&mut app.mode, InputMode::Normal)
            {
                if app.op_in_progress {
                    app.set_error("Another file operation is already running");
                } else {
                    let tx = channels.op_tx.clone();
                    let prog_tx = channels.progress_tx.clone();
                    app.op_in_progress = true;
                    tokio::task::spawn_blocking(move || {
                        let result = match ops::trash_entries_with_progress(&targets, Some(prog_tx))
                        {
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
        }
        Action::ConfirmPermanentDelete => {
            if let InputMode::ConfirmDelete { targets, .. } =
                std::mem::replace(&mut app.mode, InputMode::Normal)
            {
                if app.op_in_progress {
                    app.set_error("Another file operation is already running");
                } else if let Some(sess) = app.remote.clone() {
                    start_or_preflight_transfer(
                        app,
                        PendingTransfer::DeleteRemote {
                            session: sess,
                            targets,
                        },
                        channels,
                    );
                } else {
                    let tx = channels.op_tx.clone();
                    let prog_tx = channels.progress_tx.clone();
                    app.op_in_progress = true;
                    tokio::task::spawn_blocking(move || {
                        let result =
                            match ops::delete_entries_with_progress(&targets, Some(prog_tx)) {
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
        }
        Action::StartRename => {
            if app.marked.len() > 1 && !app.is_remote() {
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
            if app.preview_selection.take().is_some() {
                app.mouse_drag = None;
            } else if app.clear_filter() {
                app.set_info("Filter cleared");
                needs_preview = true;
            }
        }
        Action::StartFuzzyFind => {
            app.fuzzy_generation = app.fuzzy_generation.wrapping_add(1);
            let generation = app.fuzzy_generation;
            let search_root = if app.workspace == WorkspaceMode::Project {
                app.project_root
                    .clone()
                    .unwrap_or_else(|| app.cwd.clone())
            } else {
                app.cwd.clone()
            };
            if let Some(sess) = app.remote.clone() {
                let cancel = Arc::new(AtomicBool::new(false));
                let cancel_bg = Arc::clone(&cancel);
                let show_hidden = app.show_hidden;
                let tx = channels.fuzzy_tx.clone();
                tokio::spawn(async move {
                    if let Ok(found) = sess.remote_find_entries(&search_root, show_hidden).await
                        && !cancel_bg.load(Ordering::Relaxed)
                    {
                        let candidates: Vec<FuzzyCandidate> = found
                            .into_iter()
                            .map(|(display, path, is_dir)| FuzzyCandidate {
                                display,
                                path,
                                is_dir,
                            })
                            .collect();
                        let _ = tx.send(FuzzyBatch {
                            generation,
                            items: candidates,
                            done: true,
                        });
                    } else {
                        let _ = tx.send(FuzzyBatch {
                            generation,
                            items: Vec::new(),
                            done: true,
                        });
                    }
                });
                app.mode = InputMode::FuzzyFind(Box::new(FuzzyState::new(generation, cancel)));
            } else {
                let cancel = spawn_fuzzy_walk(
                    generation,
                    search_root,
                    app.show_hidden,
                    channels.fuzzy_tx.clone(),
                );
                app.mode = InputMode::FuzzyFind(Box::new(FuzzyState::new(generation, cancel)));
            }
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
                if app.is_remote() {
                    spawn_remote_dir_load(app, dest_dir, select_path, channels);
                } else {
                    match app.change_dir(dest_dir, select_path.as_deref()) {
                        Ok(()) => needs_preview = true,
                        Err(err) => app.set_error(format!("{err}")),
                    }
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
                let input = prompt.as_str().to_string();
                if let Some(sess) = app.remote.clone() {
                    let cwd = app.cwd.clone();
                    let tx = channels.op_tx.clone();
                    app.op_in_progress = true;
                    let tr_kind = match kind {
                        PromptKind::Rename(_) => TransferKind::Rename,
                        PromptKind::NewFile | PromptKind::NewDir => TransferKind::Create,
                    };
                    let mut tr = TransferProgress::new(
                        tr_kind,
                        format!("SSH {}", sess.display_label()),
                        true,
                    );
                    tr.files_total = 1;
                    tr.current_item = input.clone();
                    app.transfer = Some(tr);
                    tokio::spawn(async move {
                        let res = match kind {
                            PromptKind::Rename(target) => sess
                                .rename_entry(&target, &input)
                                .await
                                .map(|p| ("Renamed remote item".to_string(), p)),
                            PromptKind::NewFile => sess
                                .create_file(&cwd, &input)
                                .await
                                .map(|p| ("Created remote file".to_string(), p)),
                            PromptKind::NewDir => sess
                                .create_dir(&cwd, &input)
                                .await
                                .map(|p| ("Created remote directory".to_string(), p)),
                        };
                        let task_res = match res {
                            Ok((message, path)) => TaskResult::Ok {
                                message,
                                select_path: Some(path),
                                clear_clipboard: false,
                            },
                            Err(err) => TaskResult::Err(format!("{err}")),
                        };
                        let _ = tx.send(task_res);
                    });
                } else {
                    let res = match kind {
                        PromptKind::Rename(target) => ops::rename_entry(&target, &input)
                            .map(|p| ("Renamed successfully".to_string(), p)),
                        PromptKind::NewFile => ops::create_file(&app.cwd, &input)
                            .map(|p| ("Created file".to_string(), p)),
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
            InputMode::Filter(prompt) => {
                app.set_filter_query(Some(prompt.as_str().to_string()));
                needs_preview = true;
            }
            InputMode::Rsync(mut state) => {
                if let Some(prompt) = state.add_prompt.take() {
                    state.add_custom_pattern(prompt.as_str());
                }
                app.mode = InputMode::Rsync(state);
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
            InputMode::Rsync(ref mut state) if state.add_prompt.is_some() => {
                state.add_prompt = None;
            }
            _ => {
                app.mode = InputMode::Normal;
            }
        },
        Action::ScrollPreview(delta) => {
            app.scroll_preview(delta);
        }
        Action::ScrollPreviewHorizontal(delta) => {
            app.scroll_preview_horizontal(delta);
        }
        Action::ToggleHelp => {
            app.mode = match app.mode {
                InputMode::Help => InputMode::Normal,
                _ => InputMode::Help,
            };
        }
        Action::Refresh => {
            app.invalidate_dir_size_cache();
            if app.is_remote() {
                let cwd = app.cwd.clone();
                spawn_remote_dir_load(app, cwd, None, channels);
                app.set_info("Reloading remote...");
            } else {
                match app.reload_dir(None) {
                    Ok(()) => {
                        app.set_info("Reloaded");
                        needs_preview = true;
                        needs_dir_sizes = true;
                    }
                    Err(err) => app.set_error(format!("{err}")),
                }
            }
        }
        Action::CalcDirSizes => {
            if let Some(sess) = app.remote.clone() {
                app.dir_size_generation = app.dir_size_generation.wrapping_add(1);
                let generation = app.dir_size_generation;
                let dirs: Vec<PathBuf> = app
                    .all_entries
                    .iter()
                    .filter(|e| e.is_dir)
                    .map(|e| e.path.clone())
                    .collect();
                if dirs.is_empty() {
                    app.set_info("No subdirectories to measure");
                } else {
                    app.set_info(format!("Measuring {} remote dir(s) via du...", dirs.len()));
                    let tx = channels.dir_size_result_tx.clone();
                    tokio::spawn(async move {
                        for dir in dirs {
                            if let Some(bytes) = sess.remote_du_bytes(&dir).await {
                                let _ = tx.send(DirSizeUpdate {
                                    generation,
                                    path: dir,
                                    value: DirSizeValue {
                                        bytes,
                                        partial: false,
                                    },
                                });
                            }
                        }
                    });
                }
            } else {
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
        let _ = apply_lua_commands(app, lua, lsp, channels);
    }

    let now_selected = app.selected_entry().cloned();
    if now_selected.as_ref().map(|e| &e.path) != prev_selected.as_ref()
        && let Some(ref entry) = now_selected
    {
        let errs = lua.dispatch_select(entry);
        report_lua_errors(app, &errs);
        let _ = apply_lua_commands(app, lua, lsp, channels);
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

fn notify_buf_open(
    app: &mut App,
    lua: &LuaRuntime,
    lsp: &mut LspManager,
    channels: &Channels,
) -> Option<SuspendAction> {
    if let Some(buf) = app.editor.active_buffer()
        && buf.remote.is_none()
        && let Some(ref path) = buf.path
    {
        lsp.did_open(path, buf.rope.to_string(), app.project_root.as_deref());
    }
    let info = app.editor.active_buffer().map(EditorBufferInfo::from_buffer)?;
    let errs = lua.dispatch_buf_open(&info);
    report_lua_errors(app, &errs);
    apply_lua_commands(app, lua, lsp, channels)
}

fn notify_buf_save(
    app: &mut App,
    lua: &LuaRuntime,
    lsp: &mut LspManager,
    channels: &Channels,
) -> Option<SuspendAction> {
    if let Some(buf) = app.editor.active_buffer()
        && buf.remote.is_none()
        && let Some(ref path) = buf.path
    {
        lsp.did_save(path, buf.rope.to_string());
    }
    let info = app.editor.active_buffer().map(EditorBufferInfo::from_buffer)?;
    let errs = lua.dispatch_buf_save(&info);
    report_lua_errors(app, &errs);
    apply_lua_commands(app, lua, lsp, channels)
}

fn save_active_buffer(
    app: &mut App,
    lua: &LuaRuntime,
    lsp: &mut LspManager,
    explicit_path: Option<PathBuf>,
    channels: &Channels,
) -> (bool, Option<SuspendAction>) {
    let cwd = app.cwd.clone();
    let Some(buf) = app.editor.active_buffer_mut() else {
        return (false, None);
    };
    let target = match explicit_path {
        Some(p) => {
            if p.is_absolute() {
                Some(p)
            } else {
                Some(cwd.join(p))
            }
        }
        None => buf.path.clone(),
    };
    let Some(local_path) = target else {
        app.set_error("No file name (use :w <path>)");
        return (false, None);
    };
    if let Err(err) = editor::edit::write_rope_to_disk(&buf.rope, &local_path) {
        app.set_error(format!("Save failed: {err}"));
        return (false, None);
    }
    let first_line = (buf.rope.len_lines() > 0).then(|| buf.rope.line(0).to_string());
    let path_changed = buf.path.as_deref() != Some(local_path.as_path());
    buf.path = Some(local_path.clone());
    buf.dirty = false;
    if path_changed {
        buf.highlighter
            .reset_for_path(Some(&local_path), first_line.as_deref());
    }

    let remote_opt = buf.remote.clone();
    if let Some(rem) = remote_opt {
        let tx = channels.op_tx.clone();
        let prog_tx = channels.progress_tx.clone();
        let name = rem
            .remote_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| rem.remote_path.display().to_string());
        let host = rem.session.display_label();
        app.op_in_progress = true;
        app.set_info(format!("Uploading {name} to {host}..."));
        tokio::spawn(async move {
            let res = match rem
                .session
                .upload_file_with_progress(&local_path, &rem.remote_path, Some(prog_tx))
                .await
            {
                Ok(_) => TaskResult::Ok {
                    message: format!("Saved & uploaded {name} to {host}"),
                    select_path: Some(rem.remote_path),
                    clear_clipboard: false,
                },
                Err(e) => TaskResult::Err(format!("Upload failed: {e}")),
            };
            let _ = tx.send(res);
        });
    } else {
        let name = local_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| local_path.display().to_string());
        app.set_info(format!("Saved {name}"));
    }

    let suspend = notify_buf_save(app, lua, lsp, channels);
    (true, suspend)
}

fn handle_editor_action(
    app: &mut App,
    lua: &LuaRuntime,
    lsp: &mut LspManager,
    action: EditorAction,
    channels: &Channels,
) -> Option<SuspendAction> {
    match action {
        EditorAction::None => None,
        EditorAction::Status(msg) => {
            app.set_info(msg);
            None
        }
        EditorAction::Error(msg) => {
            app.set_error(msg);
            None
        }
        EditorAction::YankOsc52(text) => {
            let seq = ops::osc52_clipboard_sequence(&text);
            let mut stdout = io::stdout();
            let _ = stdout.write_all(seq.as_bytes());
            let _ = stdout.flush();
            app.set_info(format!("Copied {} chars (OSC 52)", text.chars().count()));
            None
        }
        EditorAction::ToggleProjectMode => {
            app.toggle_project_mode();
            if app.workspace == WorkspaceMode::Explorer
                && let Some(req) = app.make_preview_request()
            {
                let _ = channels.preview_tx.send(req);
            }
            None
        }
        EditorAction::ToggleSidebar => {
            app.sidebar_visible = !app.sidebar_visible;
            if !app.sidebar_visible {
                app.project_focus = ProjectFocus::Main;
            }
            None
        }
        EditorAction::FocusSidebar => {
            app.sidebar_visible = true;
            app.project_focus = ProjectFocus::Sidebar;
            None
        }
        EditorAction::GotoDefinition => {
            if let Some(buf) = app.editor.active_buffer()
                && buf.remote.is_none()
                && let Some(ref p) = buf.path
            {
                if !lsp.request_definition(p, buf.cursor.line, buf.cursor.col) {
                    app.set_info("No LSP server active for this file");
                }
            } else {
                app.set_info("No LSP server active for this file");
            }
            None
        }
        EditorAction::Hover => {
            if let Some(buf) = app.editor.active_buffer()
                && buf.remote.is_none()
                && let Some(ref p) = buf.path
            {
                if !lsp.request_hover(p, buf.cursor.line, buf.cursor.col) {
                    app.set_info("No LSP server active for this file");
                }
            } else {
                app.set_info("No LSP server active for this file");
            }
            None
        }
        EditorAction::NextDiagnostic | EditorAction::PrevDiagnostic => {
            let forward = matches!(action, EditorAction::NextDiagnostic);
            let diags = app.diagnostics_for_active_buffer().to_vec();
            if diags.is_empty() {
                app.set_info("No diagnostics in buffer");
                return None;
            }
            let cur = app
                .editor
                .active_buffer()
                .map(|b| (b.cursor.line, b.cursor.col))
                .unwrap_or((0, 0));
            let target = if forward {
                diags
                    .iter()
                    .find(|d| (d.line, d.col) > cur)
                    .unwrap_or(&diags[0])
            } else {
                diags
                    .iter()
                    .rev()
                    .find(|d| (d.line, d.col) < cur)
                    .unwrap_or(&diags[diags.len() - 1])
            };
            let line = target.line;
            let col = target.col;
            let msg = format!("[{}] {}", target.severity.sign(), target.message);
            app.editor
                .goto_position(line, col, app.config.project.tab_width);
            app.set_info(msg);
            None
        }
        EditorAction::CloseBuffer { force } => {
            let closing_path = app
                .editor
                .active_buffer()
                .filter(|b| b.remote.is_none())
                .and_then(|b| b.path.clone());
            match app.editor.close_active(force) {
                Ok(now_empty) => {
                    if let Some(p) = closing_path {
                        lsp.did_close(&p);
                    }
                    if now_empty {
                        app.main_pane = MainPaneKind::Preview;
                        app.project_focus = ProjectFocus::Sidebar;
                        if let Some(req) = app.make_preview_request() {
                            let _ = channels.preview_tx.send(req);
                        }
                    }
                }
                Err(msg) => app.set_error(msg),
            }
            None
        }
        EditorAction::QuitApp { force } => {
            if !force && app.editor.has_dirty_buffers() {
                app.set_error(
                    "Unsaved editor changes — save (:w), close (:q!), or force quit (:qa!)",
                );
            } else {
                app.should_quit = true;
            }
            None
        }
        EditorAction::SaveCurrent(explicit_path) => {
            let (_, suspend) = save_active_buffer(app, lua, lsp, explicit_path, channels);
            suspend
        }
        EditorAction::SaveAndClose(explicit_path) => {
            let (saved, suspend) = save_active_buffer(app, lua, lsp, explicit_path, channels);
            if saved {
                let closing_path = app
                    .editor
                    .active_buffer()
                    .filter(|b| b.remote.is_none())
                    .and_then(|b| b.path.clone());
                let is_remote = app.editor.active_buffer().is_some_and(|b| b.remote.is_some());
                if !is_remote {
                    if let Some(p) = closing_path {
                        lsp.did_close(&p);
                    }
                    if let Ok(now_empty) = app.editor.close_active(true)
                        && now_empty
                    {
                        app.main_pane = MainPaneKind::Preview;
                        app.project_focus = ProjectFocus::Sidebar;
                        if let Some(req) = app.make_preview_request() {
                            let _ = channels.preview_tx.send(req);
                        }
                    }
                }
            }
            suspend
        }
        EditorAction::OpenPath(raw_path) => {
            let resolved = if raw_path.is_absolute() {
                raw_path
            } else {
                app.cwd.join(raw_path)
            };
            match app.open_file_in_editor(resolved, None) {
                Ok(()) => notify_buf_open(app, lua, lsp, channels),
                Err(err) => {
                    app.set_error(format!("{err}"));
                    None
                }
            }
        }
        EditorAction::OpenExternal(path) => {
            let editor_bin = resolve_default_editor(app.config.editor.as_deref());
            Some(SuspendAction::Open(OpenSpec {
                program: editor_bin,
                args: vec![path.to_string_lossy().into_owned()],
                terminal: true,
                reload_path: Some(path),
            }))
        }
    }
}

fn copy_text_to_clipboard(text: &str) -> &'static str {
    let backend = ops::copy_to_system_clipboard(text);
    // Emit OSC 52 when no native clipboard CLI succeeded.
    if backend.is_none() {
        let seq = ops::osc52_clipboard_sequence(text);
        let mut stdout = io::stdout();
        let _ = stdout.write_all(seq.as_bytes());
        let _ = stdout.flush();
    }
    backend.unwrap_or("OSC 52")
}

fn handle_paste_event(app: &mut App, text: &str, channels: &Channels) {
    match &app.mode {
        InputMode::Prompt { .. }
        | InputMode::Filter(_)
        | InputMode::FuzzyFind(_)
        | InputMode::SshConnect(_)
        | InputMode::Rsync(_) => {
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
                    spawn_drop_transfer(app, dropped, DropTransferKind::Copy, channels);
                }
                DropAction::Move => {
                    spawn_drop_transfer(app, dropped, DropTransferKind::Move, channels);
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
    channels: &Channels,
) {
    if app.op_in_progress {
        app.set_error("Another file operation is already running");
        return;
    }
    let pending = PendingTransfer::Drop {
        sources,
        kind,
        dest_dir: app.cwd.clone(),
        dst_remote: app.remote.clone(),
    };
    start_or_preflight_transfer(app, pending, channels);
}

fn resolve_open_spec(
    app: &mut App,
    lua: &LuaRuntime,
    lsp: &mut LspManager,
    entry: &FileEntry,
    channels: &Channels,
) -> Option<OpenSpec> {
    let (outcome, errs) = lua.dispatch_open(entry);
    report_lua_errors(app, &errs);
    let _ = apply_lua_commands(app, lua, lsp, channels);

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
            let stage = match ops::private_tempdir_in(std::env::temp_dir()) {
                Ok(dir) => dir,
                Err(err) => {
                    app.set_error(format!("Bulk rename failed: {err}"));
                    return;
                }
            };
            let tmp_path = stage.path().join("rename.txt");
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
        SuspendAction::SshInteractiveAuth(_)
        | SuspendAction::SshReauthForTransfer { .. }
        | SuspendAction::RemoteEditLocal { .. }
        | SuspendAction::RemoteEditRemote { .. }
        | SuspendAction::RemoteSubshell { .. } => {}
    }
}

async fn execute_suspend_flow(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    app: &mut App,
    action: SuspendAction,
    input: &mut TerminalInput,
    channels: &Channels,
    watch_deadline: &mut Option<Instant>,
) {
    let needs_tty = match &action {
        SuspendAction::Open(spec) => spec.terminal,
        SuspendAction::BulkRename(_)
        | SuspendAction::Subshell
        | SuspendAction::SshInteractiveAuth(_)
        | SuspendAction::SshReauthForTransfer { .. }
        | SuspendAction::RemoteEditLocal { .. }
        | SuspendAction::RemoteEditRemote { .. }
        | SuspendAction::RemoteSubshell { .. } => true,
    };

    if !needs_tty {
        if matches!(action, SuspendAction::Open(_)) && app.video_playing {
            app.video_playing = false;
            let _ = channels.video_tx.send(VideoCommand::Stop);
        }
        run_suspend_action(terminal, app, action);
        return;
    }

    let _ = channels.video_tx.send(VideoCommand::Stop);
    app.video_playing = false;
    input.stop_and_join();

    match action {
        SuspendAction::SshInteractiveAuth(target) => {
            restore_terminal(terminal);
            let master_res =
                SshSession::establish_master_interactive(&target, app.config.ssh.control_persist);
            let _ = reenter_terminal(terminal, app.config.mouse);
            *input = TerminalInput::spawn();
            *watch_deadline = None;

            match master_res {
                Ok((id, control_dir)) => {
                    app.set_info(format!("Opening SFTP on {}...", target.display_label()));
                    let tx = channels.ssh_connect_tx.clone();
                    tokio::spawn(async move {
                        let res = match SshSession::open_on_existing_master(id, target, control_dir)
                            .await
                        {
                            Ok(sess) => {
                                let sess = Arc::new(sess);
                                match sess.resolve_initial_dir().await {
                                    Ok(dir) => SshConnectResult::Connected {
                                        session: sess,
                                        initial_dir: dir,
                                    },
                                    Err(e) => SshConnectResult::Err(format!("{e}")),
                                }
                            }
                            Err(e) => SshConnectResult::Err(format!("{e}")),
                        };
                        let _ = tx.send(res);
                    });
                }
                Err(err) => app.set_error(format!("{err}")),
            }
            return;
        }
        SuspendAction::SshReauthForTransfer { session, pending } => {
            let persist = app.config.ssh.control_persist;
            restore_terminal(terminal);
            let reauth_res = session.reestablish_master_interactive(persist);
            let _ = reenter_terminal(terminal, app.config.mouse);
            *input = TerminalInput::spawn();
            *watch_deadline = None;

            match reauth_res {
                Ok(()) => {
                    app.set_info(format!("Reconnecting SFTP on {}...", session.display_label()));
                    let auth_tx = channels.transfer_auth_tx.clone();
                    tokio::spawn(async move {
                        if let Err(e) = session.reopen_sftp_channel().await {
                            let _ = auth_tx.send(TransferAuthEvent::Err(format!(
                                "Failed to reopen SFTP channel: {e}"
                            )));
                            return;
                        }
                        run_transfer_auth_preflight(pending, persist, auth_tx).await;
                    });
                }
                Err(err) => {
                    app.op_in_progress = false;
                    app.transfer = None;
                    app.set_error(format!("{err}"));
                }
            }
            return;
        }
        SuspendAction::RemoteEditLocal {
            session,
            remote_path,
            local_path,
            editor,
        } => {
            let before_bytes = std::fs::read(&local_path).ok();
            restore_terminal(terminal);
            let status = Command::new(&editor)
                .arg(&local_path)
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .status();
            let _ = reenter_terminal(terminal, app.config.mouse);
            *input = TerminalInput::spawn();
            *watch_deadline = None;

            match status {
                Ok(s) if s.success() => {
                    let after_bytes = std::fs::read(&local_path).ok();
                    if before_bytes != after_bytes {
                        let tx = channels.op_tx.clone();
                        let prog_tx = channels.progress_tx.clone();
                        let name = remote_path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| remote_path.display().to_string());
                        let host = session.display_label();
                        app.op_in_progress = true;
                        app.set_info(format!("Uploading {name} to {host}..."));
                        tokio::spawn(async move {
                            let res = match session
                                .upload_file_with_progress(&local_path, &remote_path, Some(prog_tx))
                                .await
                            {
                                Ok(_) => TaskResult::Ok {
                                    message: format!("Uploaded {name} to {host}"),
                                    select_path: Some(remote_path),
                                    clear_clipboard: false,
                                },
                                Err(e) => TaskResult::Err(format!("Upload failed: {e}")),
                            };
                            let _ = tx.send(res);
                        });
                    } else {
                        app.set_info("No changes to upload");
                    }
                }
                Ok(s) => app.set_error(format!("'{editor}' exited with {s}")),
                Err(err) => app.set_error(format!("Failed to launch '{editor}': {err}")),
            }
            return;
        }
        SuspendAction::RemoteEditRemote {
            session,
            remote_path,
            editor,
        } => {
            restore_terminal(terminal);
            let status = session
                .build_remote_editor_command(&editor, &remote_path)
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .status();
            let _ = reenter_terminal(terminal, app.config.mouse);
            *input = TerminalInput::spawn();
            *watch_deadline = None;

            match status {
                Ok(_) => {
                    let cwd = app.cwd.clone();
                    spawn_remote_dir_load(app, cwd, Some(remote_path), channels);
                }
                Err(err) => app.set_error(format!("Remote editor failed: {err}")),
            }
            return;
        }
        SuspendAction::RemoteSubshell {
            session,
            remote_cwd,
        } => {
            let label = session.display_label();
            restore_terminal(terminal);
            let status = session
                .build_subshell_command(&remote_cwd)
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .status();
            let _ = reenter_terminal(terminal, app.config.mouse);
            *input = TerminalInput::spawn();
            *watch_deadline = None;

            match status {
                Ok(_) => {
                    app.set_info(format!("Returned from {label} shell"));
                    let cwd = app.cwd.clone();
                    spawn_remote_dir_load(app, cwd, None, channels);
                }
                Err(err) => app.set_error(format!("Remote shell failed: {err}")),
            }
            return;
        }
        other => {
            run_suspend_action(terminal, app, other);
        }
    }

    *input = TerminalInput::spawn();
    if let Some(req) = app.make_preview_request() {
        let _ = channels.preview_tx.send(req);
    }
    let _ = channels.video_tx.send(app.video_command_for_selection());
    let _ = channels.dir_size_tx.send(app.make_dir_size_request(false));
    *watch_deadline = None;
}

fn spawn_ssh_connect(app: &mut App, target: SshTarget, channels: &Channels) {
    app.set_info(format!("Connecting to {}...", target.display_label()));
    let persist = app.config.ssh.control_persist;
    let tx = channels.ssh_connect_tx.clone();
    tokio::spawn(async move {
        let res = match SshSession::connect_non_interactive(target.clone(), persist).await {
            Ok(ConnectOutcome::Connected(session)) => match session.resolve_initial_dir().await {
                Ok(initial_dir) => SshConnectResult::Connected {
                    session,
                    initial_dir,
                },
                Err(e) => SshConnectResult::Err(format!("{e}")),
            },
            Ok(ConnectOutcome::NeedsInteractiveAuth) => SshConnectResult::NeedsInteractive(target),
            Err(e) => SshConnectResult::Err(format!("{e}")),
        };
        let _ = tx.send(res);
    });
}

fn spawn_remote_dir_load(
    app: &mut App,
    target_dir: PathBuf,
    select_target: Option<PathBuf>,
    channels: &Channels,
) {
    let Some(sess) = app.remote.clone() else {
        return;
    };
    let generation = app.next_remote_dir_gen();
    let show_hidden = app.show_hidden;
    let sort_mode = app.sort_mode;
    let need_parent = app.config.ui.panes.contains(&PaneKind::Parent);
    let tx = channels.remote_dir_tx.clone();

    tokio::spawn(async move {
        let entries = sess
            .list_entries(&target_dir, show_hidden, sort_mode)
            .await
            .map_err(|e| format!("{e:#}"));
        let parent_entries = if need_parent
            && entries.is_ok()
            && let Some(parent_dir) = target_dir.parent()
            && let Ok(p_list) = sess.list_entries(parent_dir, show_hidden, sort_mode).await
        {
            let p_sel = p_list.iter().position(|e| e.path == target_dir);
            Some((p_list, p_sel))
        } else {
            None
        };
        let _ = tx.send(RemoteDirResult {
            generation,
            cwd: target_dir,
            select_target,
            entries,
            parent_entries,
        });
    });
}

fn spawn_remote_fetch_for_local_tool(
    app: &mut App,
    sess: Arc<SshSession>,
    targets: Vec<PathBuf>,
    is_drag: bool,
    channels: &Channels,
) {
    let max_bytes = app.config.ssh.max_preview_bytes;
    let tx = channels.remote_file_tx.clone();
    let prog_tx = channels.progress_tx.clone();
    app.remote_fetch_in_progress = true;
    app.set_info(format!("Fetching {} remote item(s)...", targets.len()));
    tokio::spawn(async move {
        let mut local_paths = Vec::new();
        for remote_path in targets {
            match sess.stat_entry(&remote_path).await {
                Ok(entry) if entry.is_dir => {
                    let _ = tx.send(RemoteFileReady::Err(
                        "Remote drag/copy supports files (use y/p to download folders)".into(),
                    ));
                    return;
                }
                Ok(entry) if entry.size > max_bytes => {
                    let _ = tx.send(RemoteFileReady::Err(format!(
                        "'{}' exceeds ssh.max_preview_bytes cap",
                        entry.name
                    )));
                    return;
                }
                Ok(entry) => {
                    match sess
                        .fetch_to_cache_with_progress(
                            &remote_path,
                            entry.size,
                            entry.modified,
                            Some(prog_tx.clone()),
                        )
                        .await
                    {
                        Ok(local) => local_paths.push(local),
                        Err(e) => {
                            let _ = tx.send(RemoteFileReady::Err(format!("{e}")));
                            return;
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.send(RemoteFileReady::Err(format!("{e}")));
                    return;
                }
            }
        }
        let msg = if is_drag {
            RemoteFileReady::DragLocal(local_paths)
        } else {
            RemoteFileReady::CopyLocal(local_paths)
        };
        let _ = tx.send(msg);
    });
}

fn open_rsync_modal(app: &mut App, clip: Clipboard, channels: &Channels) {
    app.rsync_generation = app.rsync_generation.wrapping_add(1);
    let generation = app.rsync_generation;
    let modal = RsyncModalState::new(generation, clip.clone(), app.cwd.clone(), app.remote.clone());
    app.mode = InputMode::Rsync(Box::new(modal));

    if let ClipboardOrigin::Remote(sess) = clip.origin {
        let sources = clip.paths;
        let tx = channels.rsync_scan_tx.clone();
        tokio::spawn(async move {
            let res: std::result::Result<Vec<RsyncExcludeItem>, String> = async {
                if sources.len() == 1 {
                    let entry = sess
                        .stat_entry(&sources[0])
                        .await
                        .map_err(|e| format!("{e}"))?;
                    if entry.is_dir && !entry.is_symlink {
                        let root_rule = format!("/{}/", entry.name);
                        let children = sess
                            .list_entries(&sources[0], true, crate::fs_entry::SortMode::Name)
                            .await
                            .map_err(|e| format!("{e}"))?;
                        let raw = children
                            .into_iter()
                            .map(|e| (e.name, e.path, e.is_dir && !e.is_symlink))
                            .collect();
                        return Ok(build_children_items(&root_rule, 0, raw));
                    }
                }
                let mut raw = Vec::with_capacity(sources.len());
                for src in sources {
                    let is_dir = sess
                        .stat_entry(&src)
                        .await
                        .map(|e| e.is_dir && !e.is_symlink)
                        .unwrap_or(false);
                    let name = src
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| src.display().to_string());
                    raw.push((name, src, is_dir));
                }
                Ok(build_children_items("", 0, raw))
            }
            .await;

            let _ = tx.send(RsyncScanResult {
                generation,
                parent_rule: None,
                items: res,
            });
        });
    }
}

fn spawn_paste_operation(app: &mut App, clip: Clipboard, channels: &Channels) {
    let pending = PendingTransfer::Paste {
        clip,
        dest_dir: app.cwd.clone(),
        dst_remote: app.remote.clone(),
    };
    start_or_preflight_transfer(app, pending, channels);
}

fn start_or_preflight_transfer(app: &mut App, pending: PendingTransfer, channels: &Channels) {
    let sessions = pending.involved_sessions();
    if sessions.is_empty() {
        app.op_in_progress = true;
        execute_pending_transfer(app, pending, channels);
        return;
    }

    app.op_in_progress = true;
    let host_label = sessions[0].display_label();
    let mut initial = TransferProgress::new(
        pending.initial_kind(),
        format!("SSH {host_label}"),
        true,
    );
    initial.scanning = true;
    app.transfer = Some(initial);

    let persist = app.config.ssh.control_persist;
    let auth_tx = channels.transfer_auth_tx.clone();
    tokio::spawn(async move {
        run_transfer_auth_preflight(pending, persist, auth_tx).await;
    });
}

async fn run_transfer_auth_preflight(
    pending: PendingTransfer,
    control_persist: u64,
    auth_tx: mpsc::UnboundedSender<TransferAuthEvent>,
) {
    for session in pending.involved_sessions() {
        if session.check_master_alive().await {
            continue;
        }
        match session.reconnect_master_non_interactive(control_persist).await {
            Ok(true) => {}
            Ok(false) => {
                let _ = auth_tx.send(TransferAuthEvent::NeedsInteractive { session, pending });
                return;
            }
            Err(e) => {
                let _ = auth_tx.send(TransferAuthEvent::Err(format!(
                    "SSH session for {} disconnected: {e}",
                    session.display_label()
                )));
                return;
            }
        }
    }
    let _ = auth_tx.send(TransferAuthEvent::Ready(pending));
}

fn execute_pending_transfer(app: &mut App, pending: PendingTransfer, channels: &Channels) {
    let tx = channels.op_tx.clone();
    let prog_tx = channels.progress_tx.clone();
    app.op_in_progress = true;

    match pending {
        PendingTransfer::Rsync {
            clip,
            dest_dir,
            dst_remote,
            opts,
        } => {
            let is_cut = clip.is_cut;
            let dry_run = opts.dry_run;
            let has_excludes = opts.respect_gitignore || !opts.excludes.is_empty();
            let sources = clip.paths;

            let format_summary = |outcome: rsync::RsyncOutcome, route: &str| {
                let excl_part = if outcome.excluded_count > 0 {
                    format!(" ({} excluded)", outcome.excluded_count)
                } else {
                    String::new()
                };
                if outcome.dry_run {
                    format!(
                        "Rsync dry-run {route}: {} file(s) would sync{excl_part}",
                        outcome.files_seen
                    )
                } else {
                    format!(
                        "Rsynced {} file(s) ({}) {route}{excl_part}",
                        outcome.files_seen,
                        crate::fs_entry::format_size(outcome.bytes_transferred)
                    )
                }
            };

            match (clip.origin, dst_remote) {
                (ClipboardOrigin::Local, None) => {
                    tokio::spawn(async move {
                        let res = match rsync::run_rsync_local(
                            &sources,
                            &dest_dir,
                            &opts,
                            Some(prog_tx),
                        )
                        .await
                        {
                            Ok(outcome) => {
                                TaskResult::Ok {
                                    message: format_summary(outcome, "locally"),
                                    select_path: None,
                                    clear_clipboard: is_cut && !dry_run,
                                }
                            }
                            Err(e) => TaskResult::Err(format!("{e}")),
                        };
                        let _ = tx.send(res);
                    });
                }
                (ClipboardOrigin::Local, Some(dst_sess)) => {
                    let label = dst_sess.display_label();
                    tokio::spawn(async move {
                        let res = match rsync::run_rsync_upload(
                            &sources,
                            &dst_sess,
                            &dest_dir,
                            &opts,
                            Some(prog_tx),
                        )
                        .await
                        {
                            Ok(outcome) => {
                                TaskResult::Ok {
                                    message: format_summary(outcome, &format!("to {label}")),
                                    select_path: None,
                                    clear_clipboard: is_cut && !dry_run,
                                }
                            }
                            Err(e) => TaskResult::Err(format!("{e}")),
                        };
                        let _ = tx.send(res);
                    });
                }
                (ClipboardOrigin::Remote(src_sess), None) => {
                    let label = src_sess.display_label();
                    tokio::spawn(async move {
                        let res = match rsync::run_rsync_download(
                            &src_sess,
                            &sources,
                            &dest_dir,
                            &opts,
                            Some(prog_tx),
                        )
                        .await
                        {
                            Ok(outcome) => {
                                TaskResult::Ok {
                                    message: format_summary(outcome, &format!("from {label}")),
                                    select_path: None,
                                    clear_clipboard: is_cut && !dry_run,
                                }
                            }
                            Err(e) => TaskResult::Err(format!("{e}")),
                        };
                        let _ = tx.send(res);
                    });
                }
                (ClipboardOrigin::Remote(src_sess), Some(dst_sess))
                    if src_sess.id == dst_sess.id =>
                {
                    let label = dst_sess.display_label();
                    tokio::spawn(async move {
                        let res = match rsync::run_rsync_same_host_remote(
                            &dst_sess,
                            &sources,
                            &dest_dir,
                            &opts,
                            Some(prog_tx),
                        )
                        .await
                        {
                            Ok(outcome) => {
                                TaskResult::Ok {
                                    message: format_summary(outcome, &format!("on {label}")),
                                    select_path: None,
                                    clear_clipboard: is_cut && !dry_run,
                                }
                            }
                            Err(e) => TaskResult::Err(format!("{e}")),
                        };
                        let _ = tx.send(res);
                    });
                }
                (ClipboardOrigin::Remote(src_sess), Some(dst_sess)) => {
                    let src_label = src_sess.display_label();
                    let dst_label = dst_sess.display_label();
                    tokio::spawn(async move {
                        let Ok(stage) = ops::private_tempdir_in(std::env::temp_dir()) else {
                            let _ = tx
                                .send(TaskResult::Err("Failed to create temp staging dir".into()));
                            return;
                        };
                        let mut dl_opts = opts.clone();
                        dl_opts.delete_extraneous = false;
                        dl_opts.dry_run = false;
                        dl_opts.remove_source_files = false;
                        if let Err(e) = rsync::run_rsync_download(
                            &src_sess,
                            &sources,
                            stage.path(),
                            &dl_opts,
                            Some(prog_tx.clone()),
                        )
                        .await
                        {
                            let _ = tx.send(TaskResult::Err(format!(
                                "Cross-host rsync download failed: {e}"
                            )));
                            return;
                        }
                        let staged_sources: Vec<PathBuf> = sources
                            .iter()
                            .filter_map(|s| s.file_name().map(|n| stage.path().join(n)))
                            .collect();
                        let mut ul_opts = opts.clone();
                        ul_opts.remove_source_files = false;
                        let res = match rsync::run_rsync_upload(
                            &staged_sources,
                            &dst_sess,
                            &dest_dir,
                            &ul_opts,
                            Some(prog_tx),
                        )
                        .await
                        {
                            Ok(mut outcome) => {
                                outcome.excluded_count = opts.excludes.len();
                                let mut message =
                                    format_summary(outcome, &format!("{src_label} → {dst_label}"));
                                if is_cut && !dry_run {
                                    if has_excludes {
                                        message.push_str(
                                            " (filtered cross-host copy, originals kept)",
                                        );
                                    } else if let Err(e) = src_sess.delete_entries(&sources).await {
                                        let _ = tx.send(TaskResult::Err(format!(
                                            "Copied, but source cleanup failed: {e}"
                                        )));
                                        return;
                                    }
                                }
                                TaskResult::Ok {
                                    message,
                                    select_path: None,
                                    clear_clipboard: is_cut && !dry_run && !has_excludes,
                                }
                            }
                            Err(e) => {
                                TaskResult::Err(format!("Cross-host rsync upload failed: {e}"))
                            }
                        };
                        let _ = tx.send(res);
                    });
                }
            }
        }
        PendingTransfer::DeleteRemote { session, targets } => {
            let label = session.display_label();
            tokio::spawn(async move {
                let result = match session
                    .delete_entries_with_progress(&targets, Some(prog_tx))
                    .await
                {
                    Ok(n) => TaskResult::Ok {
                        message: format!("Deleted {n} remote item(s) on {label}"),
                        select_path: None,
                        clear_clipboard: false,
                    },
                    Err(e) => TaskResult::Err(format!("Remote delete failed: {e}")),
                };
                let _ = tx.send(result);
            });
        }
        PendingTransfer::Drop {
            sources,
            kind,
            dest_dir,
            dst_remote,
        } => {
            if let Some(sess) = dst_remote {
                tokio::spawn(async move {
                    let result = match kind {
                        DropTransferKind::Symlink => TaskResult::Err(
                            "Cannot symlink local files directly onto remote host".into(),
                        ),
                        DropTransferKind::Copy | DropTransferKind::Move => {
                            let is_move = matches!(kind, DropTransferKind::Move);
                            let mut batch: Vec<(PathBuf, String)> =
                                Vec::with_capacity(sources.len());
                            let mut moved_sources: Vec<PathBuf> = Vec::new();
                            for src in &sources {
                                let Some(name) = src.file_name().and_then(|n| n.to_str()) else {
                                    continue;
                                };
                                let dst = sess.unique_remote_path(&dest_dir, name).await;
                                batch.push((src.clone(), dst.to_string_lossy().into_owned()));
                                moved_sources.push(src.clone());
                            }
                            let label = sess.display_label();
                            let transport = format!("SSH → {label}");
                            match sess
                                .upload_batch_with_progress(
                                    batch,
                                    TransferKind::Upload,
                                    transport,
                                    Some(prog_tx),
                                )
                                .await
                            {
                                Ok(()) => {
                                    let uploaded = moved_sources.len();
                                    if is_move && let Err(e) = ops::delete_entries(&moved_sources) {
                                        let _ = tx.send(TaskResult::Err(format!(
                                            "Uploaded, but source cleanup failed: {e}"
                                        )));
                                        return;
                                    }
                                    TaskResult::Ok {
                                        message: if is_move {
                                            format!("Uploaded & moved {uploaded} item(s) to {label}")
                                        } else {
                                            format!("Uploaded {uploaded} item(s) to {label}")
                                        },
                                        select_path: None,
                                        clear_clipboard: false,
                                    }
                                }
                                Err(e) => TaskResult::Err(format!("Remote upload failed: {e}")),
                            }
                        }
                    };
                    let _ = tx.send(result);
                });
                return;
            }
            tokio::task::spawn_blocking(move || {
                let result = match kind {
                    DropTransferKind::Move => {
                        match ops::move_entries_with_progress(&sources, &dest_dir, Some(prog_tx)) {
                            Ok(n) => TaskResult::Ok {
                                message: format!("Moved {n} dropped item(s)"),
                                select_path: None,
                                clear_clipboard: false,
                            },
                            Err(e) => TaskResult::Err(format!("Drop move failed: {e}")),
                        }
                    }
                    DropTransferKind::Copy => {
                        match ops::copy_entries_with_progress(&sources, &dest_dir, Some(prog_tx)) {
                            Ok(n) => TaskResult::Ok {
                                message: format!("Copied {n} dropped item(s)"),
                                select_path: None,
                                clear_clipboard: false,
                            },
                            Err(e) => TaskResult::Err(format!("Drop copy failed: {e}")),
                        }
                    }
                    DropTransferKind::Symlink => {
                        match ops::symlink_entries_with_progress(&sources, &dest_dir, Some(prog_tx))
                        {
                            Ok(n) => TaskResult::Ok {
                                message: format!("Linked {n} dropped item(s)"),
                                select_path: None,
                                clear_clipboard: false,
                            },
                            Err(e) => TaskResult::Err(format!("Drop symlink failed: {e}")),
                        }
                    }
                };
                let _ = tx.send(result);
            });
        }
        PendingTransfer::Paste {
            clip,
            dest_dir,
            dst_remote,
        } => match (clip.origin, dst_remote) {
            (ClipboardOrigin::Local, None) => {
                let sources = clip.paths;
                let is_cut = clip.is_cut;
                tokio::task::spawn_blocking(move || {
                    let result = if is_cut {
                        match ops::move_entries_with_progress(&sources, &dest_dir, Some(prog_tx)) {
                            Ok(n) => TaskResult::Ok {
                                message: format!("Moved {n} item(s)"),
                                select_path: None,
                                clear_clipboard: true,
                            },
                            Err(e) => TaskResult::Err(format!("Move failed: {e}")),
                        }
                    } else {
                        match ops::copy_entries_with_progress(&sources, &dest_dir, Some(prog_tx)) {
                            Ok(n) => TaskResult::Ok {
                                message: format!("Copied {n} item(s)"),
                                select_path: None,
                                clear_clipboard: false,
                            },
                            Err(e) => TaskResult::Err(format!("Copy failed: {e}")),
                        }
                    };
                    let _ = tx.send(result);
                });
            }
            (ClipboardOrigin::Remote(src_sess), Some(dst_sess)) if src_sess.id == dst_sess.id => {
                let sources = clip.paths;
                let is_cut = clip.is_cut;
                let label = dst_sess.display_label();
                tokio::spawn(async move {
                    let result = if is_cut {
                        let mut p = TransferProgress::new(
                            TransferKind::RemoteMove,
                            format!("SSH {label}"),
                            true,
                        );
                        p.files_total = sources.len();
                        let _ = prog_tx.send(p);
                        match dst_sess.move_remote_entries(&sources, &dest_dir).await {
                            Ok(n) => TaskResult::Ok {
                                message: format!("Moved {n} remote item(s) on {label}"),
                                select_path: None,
                                clear_clipboard: true,
                            },
                            Err(e) => TaskResult::Err(format!("Remote move failed: {e}")),
                        }
                    } else {
                        match dst_sess
                            .copy_remote_entries_with_progress(&sources, &dest_dir, Some(prog_tx))
                            .await
                        {
                            Ok(n) => TaskResult::Ok {
                                message: format!("Copied {n} remote item(s) on {label}"),
                                select_path: None,
                                clear_clipboard: false,
                            },
                            Err(e) => TaskResult::Err(format!("Remote copy failed: {e}")),
                        }
                    };
                    let _ = tx.send(result);
                });
            }
            (ClipboardOrigin::Remote(src_sess), None) => {
                // Remote -> Local download!
                let sources = clip.paths;
                let is_cut = clip.is_cut;
                let label = src_sess.display_label();
                tokio::spawn(async move {
                    let mut batch: Vec<(String, PathBuf)> = Vec::with_capacity(sources.len());
                    let mut transferred_sources: Vec<PathBuf> = Vec::new();
                    for src in &sources {
                        let Some(name) = src.file_name() else {
                            continue;
                        };
                        let local_dst = ops::unique_dest_path(&dest_dir, name);
                        batch.push((src.to_string_lossy().into_owned(), local_dst));
                        transferred_sources.push(src.clone());
                    }
                    let transport = format!("SSH ← {label}");
                    if let Err(e) = src_sess
                        .download_batch_with_progress(
                            batch,
                            TransferKind::Download,
                            transport,
                            Some(prog_tx),
                        )
                        .await
                    {
                        let _ = tx.send(TaskResult::Err(format!("Download failed: {e}")));
                        return;
                    }
                    let count = transferred_sources.len();
                    if is_cut && let Err(e) = src_sess.delete_entries(&transferred_sources).await {
                        let _ = tx.send(TaskResult::Err(format!(
                            "Copied, but source cleanup failed: {e}"
                        )));
                        return;
                    }
                    let verb = if is_cut { "Moved" } else { "Downloaded" };
                    let _ = tx.send(TaskResult::Ok {
                        message: format!("{verb} {count} item(s) from {label}"),
                        select_path: None,
                        clear_clipboard: is_cut,
                    });
                });
            }
            (ClipboardOrigin::Local, Some(dst_sess)) => {
                // Local -> Remote upload!
                let sources = clip.paths;
                let is_cut = clip.is_cut;
                let label = dst_sess.display_label();
                tokio::spawn(async move {
                    let mut batch: Vec<(PathBuf, String)> = Vec::with_capacity(sources.len());
                    let mut transferred_sources: Vec<PathBuf> = Vec::new();
                    for src in &sources {
                        let Some(name) = src.file_name().and_then(|n| n.to_str()) else {
                            continue;
                        };
                        let remote_dst = dst_sess.unique_remote_path(&dest_dir, name).await;
                        batch.push((src.clone(), remote_dst.to_string_lossy().into_owned()));
                        transferred_sources.push(src.clone());
                    }
                    let transport = format!("SSH → {label}");
                    if let Err(e) = dst_sess
                        .upload_batch_with_progress(
                            batch,
                            TransferKind::Upload,
                            transport,
                            Some(prog_tx),
                        )
                        .await
                    {
                        let _ = tx.send(TaskResult::Err(format!("Upload failed: {e}")));
                        return;
                    }
                    let count = transferred_sources.len();
                    if is_cut && let Err(e) = ops::delete_entries(&transferred_sources) {
                        let _ = tx.send(TaskResult::Err(format!(
                            "Copied, but source cleanup failed: {e}"
                        )));
                        return;
                    }
                    let verb = if is_cut { "Moved" } else { "Uploaded" };
                    let _ = tx.send(TaskResult::Ok {
                        message: format!("{verb} {count} item(s) to {label}"),
                        select_path: None,
                        clear_clipboard: is_cut,
                    });
                });
            }
            (ClipboardOrigin::Remote(src_sess), Some(dst_sess)) => {
                // Remote A -> Remote B transfer via local temp staging.
                let sources = clip.paths;
                let is_cut = clip.is_cut;
                let src_label = src_sess.display_label();
                let dst_label = dst_sess.display_label();
                tokio::spawn(async move {
                    let Ok(stage) = ops::private_tempdir_in(std::env::temp_dir()) else {
                        let _ =
                            tx.send(TaskResult::Err("Failed to create temp staging dir".into()));
                        return;
                    };
                    let mut dl_batch: Vec<(String, PathBuf)> = Vec::with_capacity(sources.len());
                    let mut ul_batch: Vec<(PathBuf, String)> = Vec::with_capacity(sources.len());
                    let mut transferred_sources: Vec<PathBuf> = Vec::new();
                    for src in &sources {
                        let Some(name) = src.file_name().and_then(|n| n.to_str()) else {
                            continue;
                        };
                        let staged = stage.path().join(name);
                        let remote_dst = dst_sess.unique_remote_path(&dest_dir, name).await;
                        dl_batch.push((src.to_string_lossy().into_owned(), staged.clone()));
                        ul_batch.push((staged, remote_dst.to_string_lossy().into_owned()));
                        transferred_sources.push(src.clone());
                    }
                    if let Err(e) = src_sess
                        .download_batch_with_progress(
                            dl_batch,
                            TransferKind::CrossHost,
                            format!("SSH ← {src_label}"),
                            Some(prog_tx.clone()),
                        )
                        .await
                    {
                        let _ = tx.send(TaskResult::Err(format!(
                            "Cross-host download failed: {e}"
                        )));
                        return;
                    }
                    if let Err(e) = dst_sess
                        .upload_batch_with_progress(
                            ul_batch,
                            TransferKind::CrossHost,
                            format!("SSH → {dst_label}"),
                            Some(prog_tx),
                        )
                        .await
                    {
                        let _ = tx.send(TaskResult::Err(format!("Cross-host upload failed: {e}")));
                        return;
                    }
                    let count = transferred_sources.len();
                    if is_cut && let Err(e) = src_sess.delete_entries(&transferred_sources).await {
                        let _ = tx.send(TaskResult::Err(format!(
                            "Copied, but source cleanup failed: {e}"
                        )));
                        return;
                    }
                    let _ = tx.send(TaskResult::Ok {
                        message: format!(
                            "Transferred {count} item(s) from {src_label} to {dst_label}"
                        ),
                        select_path: None,
                        clear_clipboard: is_cut,
                    });
                });
            }
        },
    }
}
