use ropey::Rope;
use unicode_width::UnicodeWidthChar;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Pos {
    pub line: usize,
    pub col: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CharRange {
    /// Inclusive start char index in the rope.
    pub start: usize,
    /// Exclusive end char index in the rope.
    pub end: usize,
    pub linewise: bool,
}

/// Number of characters on `line` excluding any trailing `\r` / `\n`.
pub fn line_char_len(rope: &Rope, line: usize) -> usize {
    if line >= rope.len_lines() {
        return 0;
    }
    let slice = rope.line(line);
    let mut len = slice.len_chars();
    while len > 0 {
        let ch = slice.char(len - 1);
        if ch == '\n' || ch == '\r' {
            len -= 1;
        } else {
            break;
        }
    }
    len
}

/// Maximum valid character column for `line` given whether Insert mode is active.
pub fn max_col(rope: &Rope, line: usize, insert_mode: bool) -> usize {
    let len = line_char_len(rope, line);
    if insert_mode {
        len
    } else {
        len.saturating_sub(1)
    }
}

pub fn clamp_pos(rope: &Rope, pos: Pos, insert_mode: bool) -> Pos {
    let last_line = rope.len_lines().saturating_sub(1);
    let line = pos.line.min(last_line);
    let col = pos.col.min(max_col(rope, line, insert_mode));
    Pos { line, col }
}

/// Converts a `(line, col)` position into a global char index within `rope`.
pub fn pos_to_char_idx(rope: &Rope, pos: Pos) -> usize {
    let last_line = rope.len_lines().saturating_sub(1);
    let line = pos.line.min(last_line);
    let line_start = rope.line_to_char(line);
    let col = pos.col.min(line_char_len(rope, line));
    line_start + col
}

/// Display column (in terminal cells) for `(line, char_col)`.
pub fn display_col(rope: &Rope, line: usize, char_col: usize, tab_width: usize) -> usize {
    if line >= rope.len_lines() {
        return 0;
    }
    let slice = rope.line(line);
    let limit = char_col.min(line_char_len(rope, line));
    let mut cells = 0usize;
    let tw = tab_width.max(1);
    for ch in slice.chars().take(limit) {
        cells += char_display_width(ch, tw);
    }
    cells
}

/// Maps a target terminal cell column back to a character column on `line`.
pub fn char_col_from_display_col(
    rope: &Rope,
    line: usize,
    target_cells: usize,
    tab_width: usize,
    insert_mode: bool,
) -> usize {
    if line >= rope.len_lines() {
        return 0;
    }
    let slice = rope.line(line);
    let len = line_char_len(rope, line);
    let tw = tab_width.max(1);
    let mut cells = 0usize;
    let mut col = 0usize;
    for ch in slice.chars().take(len) {
        let w = char_display_width(ch, tw);
        if cells + w > target_cells {
            break;
        }
        cells += w;
        col += 1;
    }
    col.min(max_col(rope, line, insert_mode))
}

#[inline]
pub fn char_display_width(ch: char, tab_width: usize) -> usize {
    if ch == '\t' {
        tab_width.max(1)
    } else {
        ch.width().unwrap_or(1)
    }
}

pub fn move_left(rope: &Rope, cursor: &mut Pos, desired_col: &mut usize, count: usize) {
    cursor.col = cursor.col.saturating_sub(count);
    *desired_col = cursor.col;
    let _ = rope;
}

pub fn move_right(
    rope: &Rope,
    cursor: &mut Pos,
    desired_col: &mut usize,
    count: usize,
    insert_mode: bool,
) {
    let limit = max_col(rope, cursor.line, insert_mode);
    cursor.col = cursor.col.saturating_add(count).min(limit);
    *desired_col = cursor.col;
}

pub fn move_up(
    rope: &Rope,
    cursor: &mut Pos,
    desired_col: &mut usize,
    count: usize,
    insert_mode: bool,
) {
    cursor.line = cursor.line.saturating_sub(count);
    let limit = max_col(rope, cursor.line, insert_mode);
    cursor.col = (*desired_col).min(limit);
}

pub fn move_down(
    rope: &Rope,
    cursor: &mut Pos,
    desired_col: &mut usize,
    count: usize,
    insert_mode: bool,
) {
    let last_line = rope.len_lines().saturating_sub(1);
    cursor.line = cursor.line.saturating_add(count).min(last_line);
    let limit = max_col(rope, cursor.line, insert_mode);
    cursor.col = (*desired_col).min(limit);
}

pub fn move_line_start(cursor: &mut Pos, desired_col: &mut usize) {
    cursor.col = 0;
    *desired_col = 0;
}

pub fn move_first_non_blank(rope: &Rope, cursor: &mut Pos, desired_col: &mut usize) {
    let len = line_char_len(rope, cursor.line);
    let slice = rope.line(cursor.line);
    let mut col = 0usize;
    for (idx, ch) in slice.chars().take(len).enumerate() {
        if !ch.is_whitespace() {
            col = idx;
            break;
        }
        col = idx;
    }
    cursor.col = col.min(max_col(rope, cursor.line, false));
    *desired_col = cursor.col;
}

pub fn move_line_end(rope: &Rope, cursor: &mut Pos, desired_col: &mut usize, insert_mode: bool) {
    cursor.col = max_col(rope, cursor.line, insert_mode);
    *desired_col = cursor.col;
}

pub fn move_doc_start(rope: &Rope, cursor: &mut Pos, desired_col: &mut usize) {
    cursor.line = 0;
    move_first_non_blank(rope, cursor, desired_col);
}

pub fn move_doc_end(rope: &Rope, cursor: &mut Pos, desired_col: &mut usize) {
    cursor.line = rope.len_lines().saturating_sub(1);
    move_first_non_blank(rope, cursor, desired_col);
}

pub fn goto_line(rope: &Rope, cursor: &mut Pos, desired_col: &mut usize, one_based_line: usize) {
    let last_line = rope.len_lines().saturating_sub(1);
    cursor.line = one_based_line.saturating_sub(1).min(last_line);
    move_first_non_blank(rope, cursor, desired_col);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CharClass {
    Whitespace,
    Word,
    Punct,
}

fn classify(ch: char) -> CharClass {
    if ch.is_whitespace() {
        CharClass::Whitespace
    } else if ch.is_alphanumeric() || ch == '_' {
        CharClass::Word
    } else {
        CharClass::Punct
    }
}

pub fn char_idx_to_pos(rope: &Rope, idx: usize) -> Pos {
    let clamped = idx.min(rope.len_chars());
    let line = rope.char_to_line(clamped);
    let col = clamped.saturating_sub(rope.line_to_char(line));
    clamp_pos(rope, Pos { line, col }, false)
}

/// Returns the word under `cursor` (for `*` search), if cursor is on a word char.
pub fn word_under_cursor(rope: &Rope, cursor: Pos) -> Option<String> {
    let range = resolve_text_object(rope, cursor, true, 'w')?;
    let text = rope.slice(range.start..range.end).to_string();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Finds `target` on the current line (`f`, `F`, `t`, `T`).
pub fn find_char_on_line(
    rope: &Rope,
    cursor: &mut Pos,
    desired_col: &mut usize,
    target: char,
    forward: bool,
    till: bool,
    count: usize,
) -> bool {
    let len = line_char_len(rope, cursor.line);
    if len == 0 {
        return false;
    }
    let chars: Vec<char> = rope.line(cursor.line).chars().take(len).collect();
    let mut found_col: Option<usize> = None;
    let mut remaining = count.max(1);

    if forward {
        let mut c = cursor.col + 1;
        while c < chars.len() {
            if chars[c] == target {
                remaining -= 1;
                if remaining == 0 {
                    found_col = Some(if till { c.saturating_sub(1) } else { c });
                    break;
                }
            }
            c += 1;
        }
    } else {
        let mut c = cursor.col;
        while c > 0 {
            c -= 1;
            if chars[c] == target {
                remaining -= 1;
                if remaining == 0 {
                    found_col = Some(if till {
                        (c + 1).min(chars.len().saturating_sub(1))
                    } else {
                        c
                    });
                    break;
                }
            }
        }
    }

    if let Some(col) = found_col {
        cursor.col = col;
        *desired_col = col;
        true
    } else {
        false
    }
}

/// Jumps to the matching bracket (`()`, `[]`, `{}`) on or after cursor on the current line (`%`).
pub fn move_matching_bracket(rope: &Rope, cursor: &mut Pos, desired_col: &mut usize) -> bool {
    let len = line_char_len(rope, cursor.line);
    if len == 0 {
        return false;
    }
    let line_start = rope.line_to_char(cursor.line);
    let mut start_idx = None;
    for col in cursor.col..len {
        let ch = rope.char(line_start + col);
        if matches!(ch, '(' | ')' | '[' | ']' | '{' | '}') {
            start_idx = Some(line_start + col);
            break;
        }
    }
    let Some(idx) = start_idx else {
        return false;
    };
    let ch = rope.char(idx);
    let (open, close, forward) = match ch {
        '(' => ('(', ')', true),
        ')' => ('(', ')', false),
        '[' => ('[', ']', true),
        ']' => ('[', ']', false),
        '{' => ('{', '}', true),
        '}' => ('{', '}', false),
        _ => return false,
    };

    let total = rope.len_chars();
    let mut depth = 0isize;
    if forward {
        for i in idx..total {
            let c = rope.char(i);
            if c == open {
                depth += 1;
            } else if c == close {
                depth -= 1;
                if depth == 0 {
                    *cursor = char_idx_to_pos(rope, i);
                    *desired_col = cursor.col;
                    return true;
                }
            }
        }
    } else {
        for i in (0..=idx).rev() {
            let c = rope.char(i);
            if c == close {
                depth += 1;
            } else if c == open {
                depth -= 1;
                if depth == 0 {
                    *cursor = char_idx_to_pos(rope, i);
                    *desired_col = cursor.col;
                    return true;
                }
            }
        }
    }
    false
}

/// Computes a full-line `CharRange` spanning `start_line..=end_line`.
pub fn line_range(rope: &Rope, a_line: usize, b_line: usize) -> CharRange {
    let total = rope.len_lines();
    let lo = a_line.min(b_line).min(total.saturating_sub(1));
    let hi = a_line.max(b_line).min(total.saturating_sub(1));
    let start = rope.line_to_char(lo);
    let end = if hi + 1 < total {
        rope.line_to_char(hi + 1)
    } else {
        rope.len_chars()
    };
    CharRange {
        start,
        end,
        linewise: true,
    }
}

/// Resolves a Vim text object (`iw`/`aw`, `iW`/`aW`, `i"`/`a"`, `i'`/`a'`, ``i` ``/``a` ``,
/// `i(`/`)`/`b`, `i[`/`]`, `i{`/`}`/`B`, `i<`/`>`) around `cursor`.
pub fn resolve_text_object(
    rope: &Rope,
    cursor: Pos,
    inner: bool,
    obj: char,
) -> Option<CharRange> {
    match obj {
        'w' | 'W' => resolve_word_object(rope, cursor, inner, obj == 'W'),
        '"' | '\'' | '`' => resolve_quote_object(rope, cursor, inner, obj),
        '(' | ')' | 'b' => resolve_pair_object(rope, cursor, inner, '(', ')'),
        '[' | ']' => resolve_pair_object(rope, cursor, inner, '[', ']'),
        '{' | '}' | 'B' => resolve_pair_object(rope, cursor, inner, '{', '}'),
        '<' | '>' => resolve_pair_object(rope, cursor, inner, '<', '>'),
        _ => None,
    }
}

fn resolve_word_object(
    rope: &Rope,
    cursor: Pos,
    inner: bool,
    big_word: bool,
) -> Option<CharRange> {
    let len = line_char_len(rope, cursor.line);
    if len == 0 {
        return None;
    }
    let line_start = rope.line_to_char(cursor.line);
    let chars: Vec<char> = rope.line(cursor.line).chars().take(len).collect();
    let col = cursor.col.min(chars.len().saturating_sub(1));

    let same_group = |a: char, b: char| -> bool {
        if big_word {
            a.is_whitespace() == b.is_whitespace()
        } else {
            classify(a) == classify(b)
        }
    };

    let target = chars[col];
    let mut start = col;
    while start > 0 && same_group(chars[start - 1], target) {
        start -= 1;
    }
    let mut end = col + 1;
    while end < chars.len() && same_group(chars[end], target) {
        end += 1;
    }

    if !inner && !target.is_whitespace() {
        let orig_end = end;
        while end < chars.len() && chars[end].is_whitespace() {
            end += 1;
        }
        if end == orig_end {
            while start > 0 && chars[start - 1].is_whitespace() {
                start -= 1;
            }
        }
    }

    Some(CharRange {
        start: line_start + start,
        end: line_start + end,
        linewise: false,
    })
}

fn resolve_quote_object(rope: &Rope, cursor: Pos, inner: bool, quote: char) -> Option<CharRange> {
    let len = line_char_len(rope, cursor.line);
    if len < 2 {
        return None;
    }
    let line_start = rope.line_to_char(cursor.line);
    let chars: Vec<char> = rope.line(cursor.line).chars().take(len).collect();
    let col = cursor.col.min(chars.len().saturating_sub(1));

    // Collect unescaped quote positions on the current line.
    let mut positions = Vec::new();
    let mut escaped = false;
    for (i, &c) in chars.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if c == '\\' {
            escaped = true;
            continue;
        }
        if c == quote {
            positions.push(i);
        }
    }

    // Find a pair enclosing `col`, or the first pair starting at/after `col`.
    let mut pair = None;
    let (pairs, _) = positions.as_chunks::<2>();
    for &[l, r] in pairs {
        if col >= l && col <= r {
            pair = Some((l, r));
            break;
        }
    }
    if pair.is_none() {
        for &[l, r] in pairs {
            if l >= col {
                pair = Some((l, r));
                break;
            }
        }
    }

    let (l, r) = pair?;
    let (start_col, end_col) = if inner { (l + 1, r) } else { (l, r + 1) };
    Some(CharRange {
        start: line_start + start_col,
        end: line_start + end_col,
        linewise: false,
    })
}

fn resolve_pair_object(
    rope: &Rope,
    cursor: Pos,
    inner: bool,
    open: char,
    close: char,
) -> Option<CharRange> {
    let total = rope.len_chars();
    if total < 2 {
        return None;
    }
    let idx = pos_to_char_idx(rope, cursor).min(total.saturating_sub(1));

    // Locate enclosing `open` walking backward from `idx`.
    let open_idx = if rope.char(idx) == open {
        idx
    } else {
        let mut depth = 0isize;
        let mut found = None;
        let mut i = idx;
        loop {
            let c = rope.char(i);
            if i < idx && c == close {
                depth += 1;
            } else if c == open {
                if depth == 0 {
                    found = Some(i);
                    break;
                }
                depth -= 1;
            }
            if i == 0 {
                break;
            }
            i -= 1;
        }
        found?
    };

    // Locate matching `close` walking forward from `open_idx`.
    let mut depth = 0isize;
    let mut close_idx = None;
    for i in open_idx..total {
        let c = rope.char(i);
        if c == open {
            depth += 1;
        } else if c == close {
            depth -= 1;
            if depth == 0 {
                close_idx = Some(i);
                break;
            }
        }
    }
    let close_idx = close_idx?;

    let (start, end) = if inner {
        (open_idx + 1, close_idx)
    } else {
        (open_idx, close_idx + 1)
    };
    Some(CharRange {
        start,
        end,
        linewise: false,
    })
}

pub fn move_word_forward(rope: &Rope, cursor: &mut Pos, desired_col: &mut usize, count: usize) {
    let total = rope.len_chars();
    if total == 0 {
        return;
    }
    let mut idx = pos_to_char_idx(rope, *cursor);

    for _ in 0..count {
        if idx + 1 >= total {
            break;
        }
        let start_class = classify(rope.char(idx));
        if start_class != CharClass::Whitespace {
            while idx < total && classify(rope.char(idx)) == start_class {
                idx += 1;
            }
        }
        while idx < total && classify(rope.char(idx)) == CharClass::Whitespace {
            // Stop on an empty line boundary like Vim.
            if rope.char(idx) == '\n' && idx + 1 < total && rope.char(idx + 1) == '\n' {
                idx += 1;
                break;
            }
            idx += 1;
        }
        if idx >= total {
            idx = total.saturating_sub(1);
            break;
        }
    }

    *cursor = char_idx_to_pos(rope, idx);
    *desired_col = cursor.col;
}

pub fn move_word_backward(rope: &Rope, cursor: &mut Pos, desired_col: &mut usize, count: usize) {
    let total = rope.len_chars();
    if total == 0 {
        return;
    }
    let mut idx = pos_to_char_idx(rope, *cursor);

    for _ in 0..count {
        if idx == 0 {
            break;
        }
        idx -= 1;
        while idx > 0 && classify(rope.char(idx)) == CharClass::Whitespace {
            idx -= 1;
        }
        let target_class = classify(rope.char(idx));
        while idx > 0 && classify(rope.char(idx - 1)) == target_class {
            idx -= 1;
        }
    }

    *cursor = char_idx_to_pos(rope, idx);
    *desired_col = cursor.col;
}

pub fn move_word_end(rope: &Rope, cursor: &mut Pos, desired_col: &mut usize, count: usize) {
    let total = rope.len_chars();
    if total == 0 {
        return;
    }
    let mut idx = pos_to_char_idx(rope, *cursor);

    for _ in 0..count {
        if idx + 1 >= total {
            break;
        }
        idx += 1;
        while idx < total && classify(rope.char(idx)) == CharClass::Whitespace {
            idx += 1;
        }
        if idx >= total {
            idx = total.saturating_sub(1);
            break;
        }
        let target_class = classify(rope.char(idx));
        while idx + 1 < total && classify(rope.char(idx + 1)) == target_class {
            idx += 1;
        }
    }

    *cursor = char_idx_to_pos(rope, idx);
    *desired_col = cursor.col;
}

pub fn ensure_cursor_visible(
    rope: &Rope,
    cursor: Pos,
    scroll_y: &mut usize,
    scroll_x: &mut usize,
    viewport_rows: usize,
    viewport_cols: usize,
    tab_width: usize,
) {
    if viewport_rows > 0 {
        if cursor.line < *scroll_y {
            *scroll_y = cursor.line;
        } else if cursor.line >= *scroll_y + viewport_rows {
            *scroll_y = cursor.line + 1 - viewport_rows;
        }
    }

    if viewport_cols > 0 {
        let cell_col = display_col(rope, cursor.line, cursor.col, tab_width);
        if cell_col < *scroll_x {
            *scroll_x = cell_col;
        } else if cell_col >= *scroll_x + viewport_cols {
            *scroll_x = cell_col + 1 - viewport_cols;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_desired_column_across_short_lines() {
        let rope = Rope::from_str("hello world\nhi\nabcdefghij\n");
        let mut cursor = Pos { line: 0, col: 8 };
        let mut desired = 8;

        move_down(&rope, &mut cursor, &mut desired, 1, false);
        assert_eq!(cursor, Pos { line: 1, col: 1 });
        assert_eq!(desired, 8);

        move_down(&rope, &mut cursor, &mut desired, 1, false);
        assert_eq!(cursor, Pos { line: 2, col: 8 });
    }

    #[test]
    fn word_motions_navigate_words_and_punctuation() {
        let rope = Rope::from_str("let foo_bar = 42;\nnext_line\n");
        let mut cursor = Pos::default();
        let mut desired = 0;

        move_word_forward(&rope, &mut cursor, &mut desired, 1);
        assert_eq!(cursor, Pos { line: 0, col: 4 }); // foo_bar

        move_word_forward(&rope, &mut cursor, &mut desired, 1);
        assert_eq!(cursor, Pos { line: 0, col: 12 }); // =

        move_word_end(&rope, &mut cursor, &mut desired, 1);
        assert_eq!(cursor, Pos { line: 0, col: 15 }); // '2' in 42

        move_word_backward(&rope, &mut cursor, &mut desired, 2);
        assert_eq!(cursor, Pos { line: 0, col: 12 }); // =
    }

    #[test]
    fn handles_unicode_and_viewport_scrolling() {
        let rope = Rope::from_str("    café naïve\n");
        assert_eq!(line_char_len(&rope, 0), 14);
        assert_eq!(display_col(&rope, 0, 8, 4), 8);

        let mut cursor = Pos::default();
        let mut desired = 0;
        move_first_non_blank(&rope, &mut cursor, &mut desired);
        assert_eq!(cursor, Pos { line: 0, col: 4 });

        let mut sy = 0;
        let mut sx = 0;
        ensure_cursor_visible(&rope, Pos { line: 0, col: 12 }, &mut sy, &mut sx, 5, 10, 4);
        assert_eq!(sx, 3);
    }
}
