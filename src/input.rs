use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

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
    StartDelete,
    ConfirmDelete,
    StartRename,
    StartNewFile,
    StartNewDir,
    PromptChar(char),
    PromptBackspace,
    PromptSubmit,
    CancelModal,
    ScrollPreview(i32),
    ToggleHelp,
    Refresh,
    CalcDirSizes,
}

pub fn map_key_event(key: KeyEvent, mode: &InputMode) -> Action {
    if key.kind == KeyEventKind::Release {
        return Action::None;
    }

    // Global Ctrl-C quit.
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        return Action::Quit;
    }

    match mode {
        InputMode::Normal => map_normal_key(key),
        InputMode::ConfirmDelete(_) => match key.code {
            KeyCode::Char('y' | 'Y') | KeyCode::Enter => Action::ConfirmDelete,
            KeyCode::Char('n' | 'N') | KeyCode::Esc => Action::CancelModal,
            _ => Action::None,
        },
        InputMode::Prompt { .. } => match key.code {
            KeyCode::Enter => Action::PromptSubmit,
            KeyCode::Esc => Action::CancelModal,
            KeyCode::Backspace => Action::PromptBackspace,
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                Action::PromptChar(c)
            }
            _ => Action::None,
        },
        InputMode::Help => match key.code {
            KeyCode::Esc | KeyCode::Char('?' | 'q') => Action::CancelModal,
            _ => Action::None,
        },
    }
}

fn map_normal_key(key: KeyEvent) -> Action {
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        return match key.code {
            KeyCode::Char('d') => Action::Move(15),
            KeyCode::Char('u') => Action::Move(-15),
            KeyCode::Char('r') => Action::Refresh,
            _ => Action::None,
        };
    }

    match key.code {
        KeyCode::Char('q') => Action::Quit,
        KeyCode::Char('j') | KeyCode::Down => Action::Move(1),
        KeyCode::Char('k') | KeyCode::Up => Action::Move(-1),
        KeyCode::Char('g') | KeyCode::Home => Action::JumpTop,
        KeyCode::Char('G') | KeyCode::End => Action::JumpBottom,
        KeyCode::Char('l') | KeyCode::Right => Action::EnterDir,
        KeyCode::Enter => Action::Open,
        KeyCode::Char('h') | KeyCode::Left | KeyCode::Backspace => Action::GoParent,
        KeyCode::Char('~') => Action::GoHome,
        KeyCode::Char('.') => Action::ToggleHidden,
        KeyCode::Char('s') => Action::CycleSort,
        KeyCode::Char(' ') => Action::ToggleMark,
        KeyCode::Char('v') => Action::ClearMarks,
        KeyCode::Char('y') => Action::YankCopy,
        KeyCode::Char('x') => Action::YankCut,
        KeyCode::Char('p') => Action::Paste,
        KeyCode::Char('d') | KeyCode::Delete => Action::StartDelete,
        KeyCode::Char('D') => Action::CalcDirSizes,
        KeyCode::Char('r') => Action::StartRename,
        KeyCode::Char('a') => Action::StartNewFile,
        KeyCode::Char('A') => Action::StartNewDir,
        KeyCode::Char('J') | KeyCode::PageDown => Action::ScrollPreview(8),
        KeyCode::Char('K') | KeyCode::PageUp => Action::ScrollPreview(-8),
        KeyCode::Char('?') => Action::ToggleHelp,
        KeyCode::Char('R') => Action::Refresh,
        _ => Action::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn right_and_l_only_enter_dirs_while_enter_opens() {
        let right = KeyEvent::new(KeyCode::Right, KeyModifiers::NONE);
        let l_key = KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE);
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);

        assert_eq!(map_key_event(right, &InputMode::Normal), Action::EnterDir);
        assert_eq!(map_key_event(l_key, &InputMode::Normal), Action::EnterDir);
        assert_eq!(map_key_event(enter, &InputMode::Normal), Action::Open);
    }
}
