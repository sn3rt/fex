use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};

use crate::app::InputMode;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    None,
    Quit,
    Move(isize),
    JumpTop,
    JumpBottom,
    EnterDir,
    Open,
    GoParent,
    GoHome,
    ToggleHidden,
    CycleSort,
    ToggleMark,
    ClearMarks,
    YankCopy,
    YankCut,
    Paste,
    StartRsync,
    RsyncMove(isize),
    RsyncToggleExclude,
    RsyncExpandDir,
    RsyncCollapseDir,
    RsyncStartAddPattern,
    RsyncRemovePattern,
    RsyncToggleCompress,
    RsyncToggleDelete,
    RsyncToggleDryRun,
    RsyncToggleGitignore,
    RsyncSubmit,
    CopyPath,
    CopyFile,
    DragOut,
    Subshell,
    StartSshConnect,
    SshDisconnect,
    SshMove(isize),
    SshSubmit,
    StartDelete,
    ConfirmTrash,
    ConfirmPermanentDelete,
    ConfirmDropCopy,
    ConfirmDropMove,
    ConfirmDropSymlink,
    ConfirmDropJump,
    ConfirmDropOpen,
    ConfirmDropYank,
    ConfirmDropRsync,
    StartRename,
    StartNewFile,
    StartNewDir,
    StartFilter,
    ClearFilter,
    StartFuzzyFind,
    FuzzyMove(isize),
    FuzzySubmit,
    PromptChar(char),
    PromptBackspace,
    PromptDelete,
    PromptLeft,
    PromptRight,
    PromptHome,
    PromptEnd,
    PromptClearToStart,
    PromptDeleteWord,
    PromptSubmit,
    CancelModal,
    ScrollPreview(i32),
    ScrollPreviewHorizontal(i32),
    ToggleHelp,
    Refresh,
    CalcDirSizes,
    ToggleVideoPlayback,
    ToggleProjectMode,
    ToggleSidebar,
    ToggleFocus,
    OpenExternal,
    NextBuffer,
    PrevBuffer,
    SelectBuffer(usize),
    ClickPane { col: u16, row: u16 },
    DragPane { col: u16, row: u16 },
    ReleasePane { col: u16, row: u16 },
    MiddleClickPane { col: u16, row: u16 },
    CopySelection,
    PasteClipboard,
    ScrollEditor(i32),
    ScrollEditorHorizontal(i32),
}

/// Returns `true` when `key` represents `Ctrl+Shift+<lower>` across both
/// Kitty/CSI-u keyboard enhancement (`CONTROL | SHIFT` + `'c'`/`'C'`) and
/// terminals that report shifted uppercase with `CONTROL`.
pub fn is_ctrl_shift_char(key: KeyEvent, lower: char) -> bool {
    let upper = lower.to_ascii_uppercase();
    key.modifiers.contains(KeyModifiers::CONTROL)
        && ((key.modifiers.contains(KeyModifiers::SHIFT)
            && matches!(key.code, KeyCode::Char(c) if c == lower || c == upper))
            || matches!(key.code, KeyCode::Char(c) if c == upper))
}

/// Lines or entries one notch of the wheel moves per pane type.
pub const LIST_WHEEL_STEP: isize = 1;
pub const EDITOR_WHEEL_STEP: i32 = 2;
pub const PREVIEW_WHEEL_STEP: i32 = 3;
/// Columns one horizontal scroll notch / swipe tick moves per pane type.
pub const EDITOR_HSCROLL_STEP: i32 = 4;
pub const PREVIEW_HSCROLL_STEP: i32 = 6;

/// What a mouse event does: left-click focuses a pane (and positions the editor
/// cursor when clicking inside the editor); the wheel scrolls whichever pane it
/// is over. Other mouse events, and events while a modal is open, do nothing.
pub fn map_mouse_event(
    ev: MouseEvent,
    mode: &InputMode,
    list: Rect,
    parent: Rect,
    preview: Rect,
    editor: Rect,
) -> Action {
    if !matches!(mode, InputMode::Normal | InputMode::Filter(_)) {
        return Action::None;
    }
    let at = Position::new(ev.column, ev.row);
    match ev.kind {
        MouseEventKind::Down(crossterm::event::MouseButton::Left) => {
            if list.contains(at)
                || parent.contains(at)
                || editor.contains(at)
                || preview.contains(at)
            {
                Action::ClickPane {
                    col: ev.column,
                    row: ev.row,
                }
            } else {
                Action::None
            }
        }
        MouseEventKind::Drag(crossterm::event::MouseButton::Left) => Action::DragPane {
            col: ev.column,
            row: ev.row,
        },
        MouseEventKind::Up(crossterm::event::MouseButton::Left) => Action::ReleasePane {
            col: ev.column,
            row: ev.row,
        },
        MouseEventKind::Down(crossterm::event::MouseButton::Middle) => {
            if editor.contains(at) {
                Action::MiddleClickPane {
                    col: ev.column,
                    row: ev.row,
                }
            } else {
                Action::None
            }
        }
        MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight => {
            let right = matches!(ev.kind, MouseEventKind::ScrollRight);
            if editor.contains(at) {
                Action::ScrollEditorHorizontal(if right {
                    EDITOR_HSCROLL_STEP
                } else {
                    -EDITOR_HSCROLL_STEP
                })
            } else if preview.contains(at) {
                Action::ScrollPreviewHorizontal(if right {
                    PREVIEW_HSCROLL_STEP
                } else {
                    -PREVIEW_HSCROLL_STEP
                })
            } else if editor.width > 0 && editor.height > 0 {
                Action::ScrollEditorHorizontal(if right {
                    EDITOR_HSCROLL_STEP
                } else {
                    -EDITOR_HSCROLL_STEP
                })
            } else if preview.width > 0 && preview.height > 0 {
                Action::ScrollPreviewHorizontal(if right {
                    PREVIEW_HSCROLL_STEP
                } else {
                    -PREVIEW_HSCROLL_STEP
                })
            } else {
                Action::None
            }
        }
        MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
            let down = matches!(ev.kind, MouseEventKind::ScrollDown);
            if ev.modifiers.contains(KeyModifiers::SHIFT) {
                if editor.contains(at) || (editor.width > 0 && editor.height > 0 && !preview.contains(at)) {
                    Action::ScrollEditorHorizontal(if down {
                        EDITOR_HSCROLL_STEP
                    } else {
                        -EDITOR_HSCROLL_STEP
                    })
                } else if preview.contains(at) || (preview.width > 0 && preview.height > 0) {
                    Action::ScrollPreviewHorizontal(if down {
                        PREVIEW_HSCROLL_STEP
                    } else {
                        -PREVIEW_HSCROLL_STEP
                    })
                } else {
                    Action::None
                }
            } else if editor.contains(at) {
                Action::ScrollEditor(if down {
                    EDITOR_WHEEL_STEP
                } else {
                    -EDITOR_WHEEL_STEP
                })
            } else if preview.contains(at) {
                Action::ScrollPreview(if down {
                    PREVIEW_WHEEL_STEP
                } else {
                    -PREVIEW_WHEEL_STEP
                })
            } else if list.contains(at) {
                Action::Move(if down {
                    LIST_WHEEL_STEP
                } else {
                    -LIST_WHEEL_STEP
                })
            } else {
                Action::None
            }
        }
        _ => Action::None,
    }
}

pub fn map_key_event(key: KeyEvent, mode: &InputMode) -> Action {
    if key.kind == KeyEventKind::Release {
        return Action::None;
    }

    // Ctrl+Shift+C / Ctrl+Shift+V copy selection / paste clipboard (must precede Ctrl-C quit).
    if is_ctrl_shift_char(key, 'c') {
        return Action::CopySelection;
    }
    if is_ctrl_shift_char(key, 'v') {
        return Action::PasteClipboard;
    }

    // Global Ctrl-C quit.
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        return Action::Quit;
    }

    match mode {
        InputMode::Normal => map_normal_key(key),
        InputMode::ConfirmDelete { allow_trash, .. } => match key.code {
            KeyCode::Char('y' | 'Y') | KeyCode::Enter => {
                if *allow_trash {
                    Action::ConfirmTrash
                } else {
                    Action::ConfirmPermanentDelete
                }
            }
            KeyCode::Char('P') => Action::ConfirmPermanentDelete,
            KeyCode::Char('n' | 'N') | KeyCode::Esc => Action::CancelModal,
            _ => Action::None,
        },
        InputMode::ConfirmDrop(_) => match key.code {
            KeyCode::Char('c' | 'C') | KeyCode::Enter => Action::ConfirmDropCopy,
            KeyCode::Char('m' | 'M') => Action::ConfirmDropMove,
            KeyCode::Char('l' | 'L') => Action::ConfirmDropSymlink,
            KeyCode::Char('g' | 'G') => Action::ConfirmDropJump,
            KeyCode::Char('o' | 'O') => Action::ConfirmDropOpen,
            KeyCode::Char('y' | 'Y') => Action::ConfirmDropYank,
            KeyCode::Char('r' | 'R') => Action::ConfirmDropRsync,
            KeyCode::Char('n' | 'N') | KeyCode::Esc => Action::CancelModal,
            _ => Action::None,
        },
        InputMode::Rsync(state) => map_rsync_key(key, state.add_prompt.is_some()),
        InputMode::Prompt { .. } | InputMode::Filter(_) => map_prompt_key(key),
        InputMode::FuzzyFind(_) => map_fuzzy_key(key),
        InputMode::SshConnect(_) => map_ssh_key(key),
        InputMode::Hover { .. } => match key.code {
            KeyCode::Esc | KeyCode::Char('q' | 'K') | KeyCode::Enter => Action::CancelModal,
            _ => Action::None,
        },
        InputMode::Help => match key.code {
            KeyCode::Esc | KeyCode::Char('?' | 'q') => Action::CancelModal,
            _ => Action::None,
        },
    }
}

fn map_prompt_key(key: KeyEvent) -> Action {
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        return match key.code {
            KeyCode::Char('a') => Action::PromptHome,
            KeyCode::Char('e') => Action::PromptEnd,
            KeyCode::Char('u') => Action::PromptClearToStart,
            KeyCode::Char('w') => Action::PromptDeleteWord,
            KeyCode::Char('b') => Action::PromptLeft,
            KeyCode::Char('f') => Action::PromptRight,
            _ => Action::None,
        };
    }

    match key.code {
        KeyCode::Enter => Action::PromptSubmit,
        KeyCode::Esc => Action::CancelModal,
        KeyCode::Backspace => Action::PromptBackspace,
        KeyCode::Delete => Action::PromptDelete,
        KeyCode::Left => Action::PromptLeft,
        KeyCode::Right => Action::PromptRight,
        KeyCode::Home => Action::PromptHome,
        KeyCode::End => Action::PromptEnd,
        KeyCode::Char(c) => Action::PromptChar(c),
        _ => Action::None,
    }
}

fn map_fuzzy_key(key: KeyEvent) -> Action {
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        return match key.code {
            KeyCode::Char('j' | 'n') => Action::FuzzyMove(1),
            KeyCode::Char('k' | 'p') => Action::FuzzyMove(-1),
            KeyCode::Char('a') => Action::PromptHome,
            KeyCode::Char('e') => Action::PromptEnd,
            KeyCode::Char('u') => Action::PromptClearToStart,
            KeyCode::Char('w') => Action::PromptDeleteWord,
            _ => Action::None,
        };
    }

    match key.code {
        KeyCode::Enter => Action::FuzzySubmit,
        KeyCode::Esc => Action::CancelModal,
        KeyCode::Down | KeyCode::Tab => Action::FuzzyMove(1),
        KeyCode::Up | KeyCode::BackTab => Action::FuzzyMove(-1),
        KeyCode::PageDown => Action::FuzzyMove(10),
        KeyCode::PageUp => Action::FuzzyMove(-10),
        KeyCode::Backspace => Action::PromptBackspace,
        KeyCode::Delete => Action::PromptDelete,
        KeyCode::Left => Action::PromptLeft,
        KeyCode::Right => Action::PromptRight,
        KeyCode::Home => Action::PromptHome,
        KeyCode::End => Action::PromptEnd,
        KeyCode::Char(c) => Action::PromptChar(c),
        _ => Action::None,
    }
}

fn map_rsync_key(key: KeyEvent, editing_pattern: bool) -> Action {
    if editing_pattern {
        return map_prompt_key(key);
    }
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        return match key.code {
            KeyCode::Char('d') => Action::RsyncMove(10),
            KeyCode::Char('u') => Action::RsyncMove(-10),
            KeyCode::Char('j' | 'n') => Action::RsyncMove(1),
            KeyCode::Char('k' | 'p') => Action::RsyncMove(-1),
            _ => Action::None,
        };
    }
    match key.code {
        KeyCode::Enter => Action::RsyncSubmit,
        KeyCode::Esc | KeyCode::Char('q') => Action::CancelModal,
        KeyCode::Char('j') | KeyCode::Down => Action::RsyncMove(1),
        KeyCode::Char('k') | KeyCode::Up => Action::RsyncMove(-1),
        KeyCode::PageDown => Action::RsyncMove(10),
        KeyCode::PageUp => Action::RsyncMove(-10),
        KeyCode::Char(' ') => Action::RsyncToggleExclude,
        KeyCode::Char('l') | KeyCode::Right => Action::RsyncExpandDir,
        KeyCode::Char('h') | KeyCode::Left => Action::RsyncCollapseDir,
        KeyCode::Char('a' | '/') => Action::RsyncStartAddPattern,
        KeyCode::Char('d') | KeyCode::Backspace | KeyCode::Delete => Action::RsyncRemovePattern,
        KeyCode::Char('c') => Action::RsyncToggleCompress,
        KeyCode::Char('x') => Action::RsyncToggleDelete,
        KeyCode::Char('n') => Action::RsyncToggleDryRun,
        KeyCode::Char('g') => Action::RsyncToggleGitignore,
        _ => Action::None,
    }
}

fn map_ssh_key(key: KeyEvent) -> Action {
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        return match key.code {
            KeyCode::Char('j' | 'n') => Action::SshMove(1),
            KeyCode::Char('k' | 'p') => Action::SshMove(-1),
            KeyCode::Char('a') => Action::PromptHome,
            KeyCode::Char('e') => Action::PromptEnd,
            KeyCode::Char('u') => Action::PromptClearToStart,
            KeyCode::Char('w') => Action::PromptDeleteWord,
            _ => Action::None,
        };
    }

    match key.code {
        KeyCode::Enter => Action::SshSubmit,
        KeyCode::Esc => Action::CancelModal,
        KeyCode::Down | KeyCode::Tab => Action::SshMove(1),
        KeyCode::Up | KeyCode::BackTab => Action::SshMove(-1),
        KeyCode::Backspace => Action::PromptBackspace,
        KeyCode::Delete => Action::PromptDelete,
        KeyCode::Left => Action::PromptLeft,
        KeyCode::Right => Action::PromptRight,
        KeyCode::Home => Action::PromptHome,
        KeyCode::End => Action::PromptEnd,
        KeyCode::Char(c) => Action::PromptChar(c),
        _ => Action::None,
    }
}

fn map_normal_key(key: KeyEvent) -> Action {
    if key.modifiers.contains(KeyModifiers::ALT) {
        return match key.code {
            KeyCode::Char(d @ '1'..='9') => Action::SelectBuffer((d as u8 - b'1') as usize),
            KeyCode::Right => Action::NextBuffer,
            KeyCode::Left => Action::PrevBuffer,
            _ => Action::None,
        };
    }

    if key.modifiers.contains(KeyModifiers::CONTROL) {
        return match key.code {
            KeyCode::Char('d') => Action::Move(15),
            KeyCode::Char('u') => Action::Move(-15),
            KeyCode::Char('r') => Action::Refresh,
            KeyCode::Char('f') => Action::StartFuzzyFind,
            KeyCode::Char('p') => Action::StartRsync,
            KeyCode::Char('g') => Action::DragOut,
            KeyCode::Char('y') => Action::CopyFile,
            KeyCode::Char('e') => Action::ToggleProjectMode,
            KeyCode::Char('b') => Action::ToggleSidebar,
            KeyCode::Char('w') => Action::ToggleFocus,
            KeyCode::PageDown => Action::NextBuffer,
            KeyCode::PageUp => Action::PrevBuffer,
            _ => Action::None,
        };
    }

    if key.modifiers.contains(KeyModifiers::SHIFT) {
        match key.code {
            KeyCode::Left => return Action::ScrollPreviewHorizontal(-8),
            KeyCode::Right => return Action::ScrollPreviewHorizontal(8),
            _ => {}
        }
    }

    match key.code {
        KeyCode::Char('q') => Action::Quit,
        KeyCode::Esc => Action::ClearFilter,
        KeyCode::Tab => Action::ToggleFocus,
        KeyCode::Char('j') | KeyCode::Down => Action::Move(1),
        KeyCode::Char('k') | KeyCode::Up => Action::Move(-1),
        KeyCode::Char('g') | KeyCode::Home => Action::JumpTop,
        KeyCode::Char('G') | KeyCode::End => Action::JumpBottom,
        KeyCode::Char('l') | KeyCode::Right => Action::EnterDir,
        KeyCode::Enter => Action::Open,
        KeyCode::Char('O') => Action::OpenExternal,
        KeyCode::Char('h') | KeyCode::Left | KeyCode::Backspace => Action::GoParent,
        KeyCode::Char('~') => Action::GoHome,
        KeyCode::Char('.') => Action::ToggleHidden,
        KeyCode::Char('s') => Action::CycleSort,
        KeyCode::Char('S') => Action::StartSshConnect,
        KeyCode::Char(' ') => Action::ToggleMark,
        KeyCode::Char('v') => Action::ClearMarks,
        KeyCode::Char('y') => Action::YankCopy,
        KeyCode::Char('Y') => Action::CopyPath,
        KeyCode::Char('x') => Action::YankCut,
        KeyCode::Char('p') => Action::Paste,
        KeyCode::Char('P') => Action::ToggleVideoPlayback,
        KeyCode::Char('$') => Action::Subshell,
        KeyCode::Char('/') => Action::StartFilter,
        KeyCode::Char('d') | KeyCode::Delete => Action::StartDelete,
        KeyCode::Char('D') => Action::CalcDirSizes,
        KeyCode::Char('r') => Action::StartRename,
        KeyCode::Char('a') => Action::StartNewFile,
        KeyCode::Char('A') => Action::StartNewDir,
        KeyCode::Char('J') | KeyCode::PageDown => Action::ScrollPreview(8),
        KeyCode::Char('K') | KeyCode::PageUp => Action::ScrollPreview(-8),
        KeyCode::Char('H') => Action::ScrollPreviewHorizontal(-8),
        KeyCode::Char('L') => Action::ScrollPreviewHorizontal(8),
        KeyCode::Char('?') => Action::ToggleHelp,
        KeyCode::Char('R') => Action::Refresh,
        _ => Action::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wheel(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn the_wheel_scrolls_whichever_pane_it_is_over() {
        // The list on the left, the preview on the right (as 80 columns at 45%).
        let list = Rect::new(0, 1, 36, 20);
        let preview = Rect::new(36, 1, 44, 20);
        let empty = Rect::default();
        let at = |kind, x, y| {
            map_mouse_event(
                wheel(kind, x, y),
                &InputMode::Normal,
                list,
                empty,
                preview,
                empty,
            )
        };

        assert_eq!(
            at(MouseEventKind::ScrollDown, 50, 5),
            Action::ScrollPreview(PREVIEW_WHEEL_STEP)
        );
        assert_eq!(
            at(MouseEventKind::ScrollUp, 79, 20),
            Action::ScrollPreview(-PREVIEW_WHEEL_STEP)
        );
        assert_eq!(
            at(MouseEventKind::ScrollDown, 10, 5),
            Action::Move(LIST_WHEEL_STEP)
        );
        assert_eq!(
            at(MouseEventKind::ScrollUp, 35, 5),
            Action::Move(-LIST_WHEEL_STEP)
        );
        // The header and status bar do nothing on scroll.
        assert_eq!(at(MouseEventKind::ScrollDown, 50, 0), Action::None);
        assert_eq!(at(MouseEventKind::ScrollDown, 50, 21), Action::None);
        // Left-clicking inside a pane emits ClickPane; outside does nothing.
        assert_eq!(
            at(
                MouseEventKind::Down(crossterm::event::MouseButton::Left),
                50,
                5
            ),
            Action::ClickPane { col: 50, row: 5 }
        );
        assert_eq!(
            at(
                MouseEventKind::Down(crossterm::event::MouseButton::Left),
                50,
                0
            ),
            Action::None
        );
        // Scrolling over the editor pane emits ScrollEditor.
        let editor = Rect::new(20, 1, 60, 20);
        assert_eq!(
            map_mouse_event(
                wheel(MouseEventKind::ScrollDown, 40, 5),
                &InputMode::Normal,
                Rect::new(0, 1, 20, 20),
                empty,
                empty,
                editor
            ),
            Action::ScrollEditor(EDITOR_WHEEL_STEP)
        );
        // Horizontal touchpad swipe / horizontal wheel over preview and editor.
        assert_eq!(
            at(MouseEventKind::ScrollRight, 50, 5),
            Action::ScrollPreviewHorizontal(PREVIEW_HSCROLL_STEP)
        );
        assert_eq!(
            at(MouseEventKind::ScrollLeft, 50, 5),
            Action::ScrollPreviewHorizontal(-PREVIEW_HSCROLL_STEP)
        );
        // Horizontal swipe over the file list falls back to the visible preview/editor pane.
        assert_eq!(
            at(MouseEventKind::ScrollRight, 10, 5),
            Action::ScrollPreviewHorizontal(PREVIEW_HSCROLL_STEP)
        );
        // With neither preview nor editor visible, horizontal scroll does nothing.
        assert_eq!(
            map_mouse_event(
                wheel(MouseEventKind::ScrollRight, 10, 5),
                &InputMode::Normal,
                list,
                empty,
                empty,
                empty
            ),
            Action::None
        );
        assert_eq!(
            map_mouse_event(
                wheel(MouseEventKind::ScrollRight, 40, 5),
                &InputMode::Normal,
                Rect::new(0, 1, 20, 20),
                empty,
                empty,
                editor
            ),
            Action::ScrollEditorHorizontal(EDITOR_HSCROLL_STEP)
        );
        assert_eq!(
            map_mouse_event(
                wheel(MouseEventKind::ScrollLeft, 40, 5),
                &InputMode::Normal,
                Rect::new(0, 1, 20, 20),
                empty,
                empty,
                editor
            ),
            Action::ScrollEditorHorizontal(-EDITOR_HSCROLL_STEP)
        );
        // Shift + vertical wheel scrolls horizontally over preview and editor.
        let shift_down = MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 50,
            row: 5,
            modifiers: KeyModifiers::SHIFT,
        };
        assert_eq!(
            map_mouse_event(shift_down, &InputMode::Normal, list, empty, preview, empty),
            Action::ScrollPreviewHorizontal(PREVIEW_HSCROLL_STEP)
        );
        let shift_up_ed = MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 40,
            row: 5,
            modifiers: KeyModifiers::SHIFT,
        };
        assert_eq!(
            map_mouse_event(
                shift_up_ed,
                &InputMode::Normal,
                Rect::new(0, 1, 20, 20),
                empty,
                empty,
                editor
            ),
            Action::ScrollEditorHorizontal(-EDITOR_HSCROLL_STEP)
        );
        // Left-drag and left-release always forward so drag-selection tracks smoothly past pane edges.
        assert_eq!(
            at(
                MouseEventKind::Drag(crossterm::event::MouseButton::Left),
                85,
                25
            ),
            Action::DragPane { col: 85, row: 25 }
        );
        assert_eq!(
            at(
                MouseEventKind::Up(crossterm::event::MouseButton::Left),
                85,
                25
            ),
            Action::ReleasePane { col: 85, row: 25 }
        );
        // A dialog open on top keeps the wheel from reaching what is beneath.
        assert_eq!(
            map_mouse_event(
                wheel(MouseEventKind::ScrollDown, 50, 5),
                &InputMode::Help,
                list,
                empty,
                preview,
                empty
            ),
            Action::None
        );
    }

    #[test]
    fn right_and_l_only_enter_dirs_while_enter_opens() {
        let right = KeyEvent::new(KeyCode::Right, KeyModifiers::NONE);
        let l_key = KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE);
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);

        assert_eq!(map_key_event(right, &InputMode::Normal), Action::EnterDir);
        assert_eq!(map_key_event(l_key, &InputMode::Normal), Action::EnterDir);
        assert_eq!(map_key_event(enter, &InputMode::Normal), Action::Open);
        assert_eq!(
            map_key_event(
                KeyEvent::new(KeyCode::Char('H'), KeyModifiers::SHIFT),
                &InputMode::Normal
            ),
            Action::ScrollPreviewHorizontal(-8)
        );
        assert_eq!(
            map_key_event(
                KeyEvent::new(KeyCode::Char('L'), KeyModifiers::SHIFT),
                &InputMode::Normal
            ),
            Action::ScrollPreviewHorizontal(8)
        );
        assert_eq!(
            map_key_event(
                KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT),
                &InputMode::Normal
            ),
            Action::ScrollPreviewHorizontal(-8)
        );
        assert_eq!(
            map_key_event(
                KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT),
                &InputMode::Normal
            ),
            Action::ScrollPreviewHorizontal(8)
        );
    }

    #[test]
    fn maps_search_clipboard_and_subshell_keys() {
        assert_eq!(
            map_key_event(
                KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE),
                &InputMode::Normal
            ),
            Action::StartFilter
        );
        assert_eq!(
            map_key_event(
                KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL),
                &InputMode::Normal
            ),
            Action::StartFuzzyFind
        );
        assert_eq!(
            map_key_event(
                KeyEvent::new(KeyCode::Char('Y'), KeyModifiers::SHIFT),
                &InputMode::Normal
            ),
            Action::CopyPath
        );
        assert_eq!(
            map_key_event(
                KeyEvent::new(KeyCode::Char('$'), KeyModifiers::SHIFT),
                &InputMode::Normal
            ),
            Action::Subshell
        );
        assert_eq!(
            map_key_event(
                KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
                &InputMode::Normal
            ),
            Action::DragOut
        );
        assert_eq!(
            map_key_event(
                KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL),
                &InputMode::Normal
            ),
            Action::CopyFile
        );

        let drop_mode = InputMode::ConfirmDrop(vec![]);
        assert_eq!(
            map_key_event(
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE),
                &drop_mode
            ),
            Action::ConfirmDropCopy
        );
        assert_eq!(
            map_key_event(
                KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE),
                &drop_mode
            ),
            Action::ConfirmDropMove
        );
        assert_eq!(
            map_key_event(
                KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE),
                &drop_mode
            ),
            Action::ConfirmDropJump
        );
        assert_eq!(
            map_key_event(
                KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE),
                &drop_mode
            ),
            Action::ConfirmDropSymlink
        );
        assert_eq!(
            map_key_event(
                KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE),
                &drop_mode
            ),
            Action::ConfirmDropOpen
        );
        assert_eq!(
            map_key_event(
                KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
                &drop_mode
            ),
            Action::ConfirmDropYank
        );

        // Ctrl+Shift+C copies selection (never quits), Ctrl+Shift+V pastes, plain Ctrl+C still quits.
        assert_eq!(
            map_key_event(
                KeyEvent::new(
                    KeyCode::Char('c'),
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT
                ),
                &InputMode::Normal
            ),
            Action::CopySelection
        );
        assert_eq!(
            map_key_event(
                KeyEvent::new(
                    KeyCode::Char('C'),
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT
                ),
                &InputMode::Normal
            ),
            Action::CopySelection
        );
        assert_eq!(
            map_key_event(
                KeyEvent::new(
                    KeyCode::Char('v'),
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT
                ),
                &InputMode::Normal
            ),
            Action::PasteClipboard
        );
        assert_eq!(
            map_key_event(
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                &InputMode::Normal
            ),
            Action::Quit
        );
    }
}
