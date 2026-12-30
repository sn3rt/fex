use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use ropey::Rope;

use crate::editor::motion::{CharRange, Pos, char_idx_to_pos, clamp_pos, line_char_len, pos_to_char_idx};

const MAX_UNDO_STEPS: usize = 200;

#[derive(Debug, Clone)]
pub struct EditSnapshot {
    pub rope: Rope,
    pub cursor: Pos,
    pub dirty: bool,
}

pub fn push_undo(
    undo_stack: &mut Vec<EditSnapshot>,
    redo_stack: &mut Vec<EditSnapshot>,
    rope: &Rope,
    cursor: Pos,
    dirty: bool,
) {
    undo_stack.push(EditSnapshot {
        rope: rope.clone(),
        cursor,
        dirty,
    });
    if undo_stack.len() > MAX_UNDO_STEPS {
        undo_stack.remove(0);
    }
    redo_stack.clear();
}

pub fn undo(
    undo_stack: &mut Vec<EditSnapshot>,
    redo_stack: &mut Vec<EditSnapshot>,
    rope: &mut Rope,
    cursor: &mut Pos,
    dirty: &mut bool,
) -> Option<usize> {
    let prev = undo_stack.pop()?;
    redo_stack.push(EditSnapshot {
        rope: rope.clone(),
        cursor: *cursor,
        dirty: *dirty,
    });
    *rope = prev.rope;
    *cursor = clamp_pos(rope, prev.cursor, false);
    *dirty = prev.dirty;
    Some(0)
}

pub fn redo(
    undo_stack: &mut Vec<EditSnapshot>,
    redo_stack: &mut Vec<EditSnapshot>,
    rope: &mut Rope,
    cursor: &mut Pos,
    dirty: &mut bool,
) -> Option<usize> {
    let next = redo_stack.pop()?;
    undo_stack.push(EditSnapshot {
        rope: rope.clone(),
        cursor: *cursor,
        dirty: *dirty,
    });
    *rope = next.rope;
    *cursor = clamp_pos(rope, next.cursor, false);
    *dirty = next.dirty;
    Some(0)
}

pub fn insert_char(rope: &mut Rope, cursor: &mut Pos, ch: char) -> usize {
    let idx = pos_to_char_idx(rope, *cursor);
    rope.insert_char(idx, ch);
    let edited_line = cursor.line;
    cursor.col += 1;
    edited_line
}

pub fn insert_tab(
    rope: &mut Rope,
    cursor: &mut Pos,
    tab_width: usize,
    expand_tabs: bool,
) -> usize {
    let idx = pos_to_char_idx(rope, *cursor);
    let edited_line = cursor.line;
    if expand_tabs {
        let count = tab_width.max(1);
        let spaces = " ".repeat(count);
        rope.insert(idx, &spaces);
        cursor.col += count;
    } else {
        rope.insert_char(idx, '\t');
        cursor.col += 1;
    }
    edited_line
}

/// Inserts a newline at `cursor`, preserving leading indentation from the current line.
pub fn insert_newline(rope: &mut Rope, cursor: &mut Pos) -> usize {
    let edited_line = cursor.line;
    let indent = leading_whitespace(rope, cursor.line);
    // Don't copy more indent than exists before the cursor on the current line.
    let indent_chars: String = indent.chars().take(cursor.col).collect();
    let idx = pos_to_char_idx(rope, *cursor);
    let to_insert = format!("\n{indent_chars}");
    rope.insert(idx, &to_insert);
    cursor.line += 1;
    cursor.col = indent_chars.chars().count();
    edited_line
}

pub fn backspace(rope: &mut Rope, cursor: &mut Pos) -> Option<usize> {
    if cursor.col > 0 {
        let idx = pos_to_char_idx(rope, *cursor);
        if idx > 0 {
            rope.remove(idx - 1..idx);
            cursor.col -= 1;
            return Some(cursor.line);
        }
        return None;
    }
    if cursor.line > 0 {
        let prev_line = cursor.line - 1;
        let prev_len = line_char_len(rope, prev_line);
        let line_start = rope.line_to_char(cursor.line);
        // Remove the newline (and optional '\r') at the end of prev_line.
        let mut del_start = line_start.saturating_sub(1);
        if del_start > 0 && rope.char(del_start - 1) == '\r' {
            del_start -= 1;
        }
        rope.remove(del_start..line_start);
        cursor.line = prev_line;
        cursor.col = prev_len;
        return Some(prev_line);
    }
    None
}

pub fn delete_at_cursor(rope: &mut Rope, cursor: &mut Pos, insert_mode: bool) -> Option<usize> {
    let len = line_char_len(rope, cursor.line);
    if cursor.col < len {
        let idx = pos_to_char_idx(rope, *cursor);
        rope.remove(idx..idx + 1);
        *cursor = clamp_pos(rope, *cursor, insert_mode);
        return Some(cursor.line);
    }
    if insert_mode && cursor.line + 1 < rope.len_lines() {
        let next_start = rope.line_to_char(cursor.line + 1);
        let cur_end = pos_to_char_idx(rope, *cursor);
        if cur_end < next_start {
            rope.remove(cur_end..next_start);
            return Some(cursor.line);
        }
    }
    None
}

pub fn open_line_below(rope: &mut Rope, cursor: &mut Pos) -> usize {
    let indent = leading_whitespace(rope, cursor.line);
    let end_col = line_char_len(rope, cursor.line);
    let idx = rope.line_to_char(cursor.line) + end_col;
    rope.insert(idx, &format!("\n{indent}"));
    let edited = cursor.line;
    cursor.line += 1;
    cursor.col = indent.chars().count();
    edited
}

pub fn open_line_above(rope: &mut Rope, cursor: &mut Pos) -> usize {
    let indent = leading_whitespace(rope, cursor.line);
    let start_idx = rope.line_to_char(cursor.line);
    rope.insert(start_idx, &format!("{indent}\n"));
    cursor.col = indent.chars().count();
    cursor.line
}

pub fn extract_range(rope: &Rope, range: CharRange) -> String {
    let total = rope.len_chars();
    let start = range.start.min(total);
    let end = range.end.min(total);
    if start >= end {
        return String::new();
    }
    rope.slice(start..end).to_string()
}

/// Deletes `range` from `rope`, positioning `cursor` appropriately for either
/// Normal mode (`insert_after = false`) or Insert mode (`insert_after = true`).
/// Returns `(deleted_text, first_affected_line)`.
pub fn delete_range(
    rope: &mut Rope,
    cursor: &mut Pos,
    range: CharRange,
    insert_after: bool,
) -> (String, usize) {
    let total = rope.len_chars();
    let start = range.start.min(total);
    let end = range.end.min(total);
    let deleted = if start < end {
        rope.slice(start..end).to_string()
    } else {
        String::new()
    };

    if range.linewise {
        let start_line = rope.char_to_line(start);
        if insert_after {
            // `cc` / `c` linewise: preserve indentation on the first line and enter Insert mode.
            let indent = leading_whitespace(rope, start_line);
            let end_line_after = rope.char_to_line(end.saturating_sub(1));
            let has_trailing_nl = end > start && rope.char(end - 1) == '\n';
            if start < end {
                rope.remove(start..end);
            }
            let replacement = if has_trailing_nl || end_line_after + 1 < rope.len_lines() {
                format!("{indent}\n")
            } else {
                indent.clone()
            };
            rope.insert(start, &replacement);
            *cursor = Pos {
                line: start_line,
                col: indent.chars().count(),
            };
            return (deleted, start_line);
        }

        if start < end {
            rope.remove(start..end);
        }
        // If we removed the final lines and left a trailing newline at EOF, keep cursor on
        // the last meaningful line rather than the phantom empty trailing line.
        let mut target_line = start_line.min(rope.len_lines().saturating_sub(1));
        if rope.len_chars() > 0
            && rope.char(rope.len_chars() - 1) == '\n'
            && target_line == rope.len_lines().saturating_sub(1)
            && rope.len_lines() >= 2
        {
            target_line = rope.len_lines() - 2;
        }
        *cursor = clamp_pos(
            rope,
            Pos {
                line: target_line,
                col: 0,
            },
            false,
        );
        return (deleted, start_line.saturating_sub(1));
    }

    let start_line = rope.char_to_line(start);
    if start < end {
        rope.remove(start..end);
    }
    let pos = if insert_after {
        let clamped_idx = start.min(rope.len_chars());
        let line = rope.char_to_line(clamped_idx);
        let col = clamped_idx.saturating_sub(rope.line_to_char(line));
        clamp_pos(rope, Pos { line, col }, true)
    } else {
        char_idx_to_pos(rope, start)
    };
    *cursor = pos;
    (deleted, start_line)
}

pub fn indent_lines(
    rope: &mut Rope,
    start_line: usize,
    end_line: usize,
    tab_width: usize,
    expand_tabs: bool,
) -> usize {
    let total = rope.len_lines();
    let lo = start_line.min(end_line).min(total.saturating_sub(1));
    let hi = start_line.max(end_line).min(total.saturating_sub(1));
    let prefix = if expand_tabs {
        " ".repeat(tab_width.max(1))
    } else {
        "\t".to_string()
    };

    for line in lo..=hi {
        if line_char_len(rope, line) == 0 {
            continue;
        }
        let idx = rope.line_to_char(line);
        rope.insert(idx, &prefix);
    }
    lo
}

pub fn dedent_lines(
    rope: &mut Rope,
    start_line: usize,
    end_line: usize,
    tab_width: usize,
) -> usize {
    let total = rope.len_lines();
    let lo = start_line.min(end_line).min(total.saturating_sub(1));
    let hi = start_line.max(end_line).min(total.saturating_sub(1));
    let tw = tab_width.max(1);

    for line in lo..=hi {
        let len = line_char_len(rope, line);
        if len == 0 {
            continue;
        }
        let line_start = rope.line_to_char(line);
        let first = rope.char(line_start);
        if first == '\t' {
            rope.remove(line_start..line_start + 1);
        } else if first == ' ' {
            let mut spaces = 0usize;
            while spaces < tw && spaces < len && rope.char(line_start + spaces) == ' ' {
                spaces += 1;
            }
            if spaces > 0 {
                rope.remove(line_start..line_start + spaces);
            }
        }
    }
    lo
}

/// Joins the current line with the following line(s) (`J`), replacing the newline
/// and leading indentation of the next line with a single space.
pub fn join_lines(rope: &mut Rope, cursor: &mut Pos, count: usize) -> Option<usize> {
    let mut joined_any = false;
    let start_line = cursor.line;
    for _ in 0..count.max(1) {
        if cursor.line + 1 >= rope.len_lines() {
            break;
        }
        let cur_len = line_char_len(rope, cursor.line);
        let next_start = rope.line_to_char(cursor.line + 1);
        let next_len = line_char_len(rope, cursor.line + 1);
        let mut ws = 0usize;
        while ws < next_len {
            let ch = rope.char(next_start + ws);
            if ch == ' ' || ch == '\t' {
                ws += 1;
            } else {
                break;
            }
        }
        let cur_end = rope.line_to_char(cursor.line) + cur_len;
        rope.remove(cur_end..next_start + ws);
        if cur_len > 0 && ws < next_len {
            rope.insert_char(cur_end, ' ');
            cursor.col = cur_len;
        } else {
            cursor.col = cur_len.saturating_sub(1);
        }
        joined_any = true;
    }
    joined_any.then_some(start_line)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchMatch {
    pub line: usize,
    pub start_col: usize,
    pub end_col: usize,
    pub start_char: usize,
}

/// Finds all occurrences of `query` in `rope` using Vim-style smartcase
/// (case-insensitive unless `query` contains an uppercase character).
pub fn find_matches(rope: &Rope, query: &str) -> Vec<SearchMatch> {
    if query.is_empty() {
        return Vec::new();
    }
    let case_sensitive = query.chars().any(char::is_uppercase);
    let needle_chars: Vec<char> = if case_sensitive {
        query.chars().collect()
    } else {
        query.chars().flat_map(char::to_lowercase).collect()
    };
    if needle_chars.is_empty() {
        return Vec::new();
    }

    let mut matches = Vec::new();
    for line_idx in 0..rope.len_lines() {
        let len = line_char_len(rope, line_idx);
        if len < needle_chars.len() {
            continue;
        }
        let line_chars: Vec<char> = rope.line(line_idx).chars().take(len).collect();
        let line_start = rope.line_to_char(line_idx);
        let mut col = 0usize;
        while col + needle_chars.len() <= line_chars.len() {
            let matched = if case_sensitive {
                line_chars[col..col + needle_chars.len()] == needle_chars[..]
            } else {
                line_chars[col..col + needle_chars.len()]
                    .iter()
                    .zip(needle_chars.iter())
                    .all(|(&a, &b)| a.to_lowercase().next() == Some(b))
            };
            if matched {
                matches.push(SearchMatch {
                    line: line_idx,
                    start_col: col,
                    end_col: col + needle_chars.len(),
                    start_char: line_start + col,
                });
                col += needle_chars.len();
            } else {
                col += 1;
            }
        }
    }
    matches
}

pub fn paste(
    rope: &mut Rope,
    cursor: &mut Pos,
    text: &str,
    linewise: bool,
    after: bool,
) -> Option<usize> {
    if text.is_empty() {
        return None;
    }

    if linewise {
        let cleaned = text.strip_suffix('\n').unwrap_or(text);
        if after {
            let line_end = rope.line_to_char(cursor.line) + line_char_len(rope, cursor.line);
            rope.insert(line_end, &format!("\n{cleaned}"));
            let edited = cursor.line;
            cursor.line += 1;
            cursor.col = 0;
            return Some(edited);
        } else {
            let line_start = rope.line_to_char(cursor.line);
            rope.insert(line_start, &format!("{cleaned}\n"));
            cursor.col = 0;
            return Some(cursor.line);
        }
    }

    let len = line_char_len(rope, cursor.line);
    let insert_col = if after && len > 0 {
        (cursor.col + 1).min(len)
    } else {
        cursor.col.min(len)
    };
    let idx = rope.line_to_char(cursor.line) + insert_col;
    rope.insert(idx, text);
    let edited = cursor.line;
    let added = text.chars().count();
    let end_idx = idx + added.saturating_sub(1);
    let new_line = rope.char_to_line(end_idx.min(rope.len_chars()));
    let new_col = end_idx.saturating_sub(rope.line_to_char(new_line));
    *cursor = clamp_pos(
        rope,
        Pos {
            line: new_line,
            col: new_col,
        },
        false,
    );
    Some(edited)
}

fn leading_whitespace(rope: &Rope, line: usize) -> String {
    if line >= rope.len_lines() {
        return String::new();
    }
    let len = line_char_len(rope, line);
    rope.line(line)
        .chars()
        .take(len)
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect()
}

/// Keep the staging file private until its contents are complete. Never fall
/// back to a truncating write if staging or permission preservation fails.
pub fn write_rope_to_disk(rope: &Rope, path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mode = match fs::metadata(path) {
        Ok(meta) => Some(meta.permissions().mode() & 0o777),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    let mut tmp = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("failed to stage save in {}", parent.display()))?;
    rope.write_to(tmp.as_file_mut())?;
    if let Some(mode) = mode {
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(mode))?;
        tmp.persist(path)
    } else {
        tmp.persist_noclobber(path)
    }
    .with_context(|| format!("failed to save {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn insert_newline_autoindents_and_backspace_joins() {
        let mut rope = Rope::from_str("    let x = 1;\n");
        let mut cursor = Pos { line: 0, col: 14 };

        insert_newline(&mut rope, &mut cursor);
        assert_eq!(cursor, Pos { line: 1, col: 4 });
        insert_char(&mut rope, &mut cursor, 'y');
        assert_eq!(rope.to_string(), "    let x = 1;\n    y\n");

        // Backspace back to line 0.
        for _ in 0..5 {
            backspace(&mut rope, &mut cursor);
        }
        assert_eq!(cursor, Pos { line: 1, col: 0 });
        backspace(&mut rope, &mut cursor);
        assert_eq!(cursor, Pos { line: 0, col: 14 });
        assert_eq!(rope.to_string(), "    let x = 1;\n");
    }

    #[test]
    fn delete_yank_paste_and_undo_redo_roundtrip() {
        let mut rope = Rope::from_str("one\ntwo\nthree\n");
        let mut cursor = Pos { line: 1, col: 0 };
        let mut dirty = false;
        let mut undo_stack = Vec::new();
        let mut redo_stack = Vec::new();

        push_undo(&mut undo_stack, &mut redo_stack, &rope, cursor, dirty);
        let range = crate::editor::motion::line_range(&rope, 1, 1);
        let (yanked, _) = delete_range(&mut rope, &mut cursor, range, false);
        dirty = true;
        assert_eq!(yanked, "two\n");
        assert_eq!(rope.to_string(), "one\nthree\n");

        push_undo(&mut undo_stack, &mut redo_stack, &rope, cursor, dirty);
        paste(&mut rope, &mut cursor, &yanked, true, true);
        assert_eq!(rope.to_string(), "one\nthree\ntwo\n");

        assert!(undo(
            &mut undo_stack,
            &mut redo_stack,
            &mut rope,
            &mut cursor,
            &mut dirty
        )
        .is_some());
        assert_eq!(rope.to_string(), "one\nthree\n");
        assert!(dirty);

        assert!(undo(
            &mut undo_stack,
            &mut redo_stack,
            &mut rope,
            &mut cursor,
            &mut dirty
        )
        .is_some());
        assert_eq!(rope.to_string(), "one\ntwo\nthree\n");
        assert!(!dirty);

        assert!(redo(
            &mut undo_stack,
            &mut redo_stack,
            &mut rope,
            &mut cursor,
            &mut dirty
        )
        .is_some());
        assert_eq!(rope.to_string(), "one\nthree\n");
    }

    #[test]
    fn save_preserves_private_and_executable_modes() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("config");
        fs::write(&file, "old").unwrap();
        for mode in [0o600, 0o750] {
            fs::set_permissions(&file, fs::Permissions::from_mode(mode)).unwrap();
            write_rope_to_disk(&Rope::from_str("new"), &file).unwrap();
            assert_eq!(
                fs::metadata(&file).unwrap().permissions().mode() & 0o777,
                mode
            );
        }
    }

    #[test]
    fn atomic_save_writes_exact_content() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("hello.txt");
        let rope = Rope::from_str("alpha\nbeta\n");
        write_rope_to_disk(&rope, &file).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "alpha\nbeta\n");
    }
}
