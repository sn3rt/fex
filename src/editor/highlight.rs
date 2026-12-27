use std::collections::HashMap;
use std::path::Path;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use ropey::Rope;
use syntect::highlighting::{FontStyle, HighlightIterator, HighlightState, Highlighter, Theme};
use syntect::parsing::{ParseState, ScopeStack, SyntaxReference};

use crate::preview::text::{find_syntax_for_file, syntax_resources};

const CHECKPOINT_INTERVAL: usize = 32;

#[derive(Clone)]
struct Checkpoint {
    parse: ParseState,
    highlight: HighlightState,
}

pub struct BufferHighlighter {
    syntax: &'static SyntaxReference,
    theme_rev: u64,
    checkpoints: Vec<Checkpoint>,
    /// Exact parser/highlighter state right after `frontier_line - 1`, so
    /// scrolling forward parses only the newly exposed 1–2 lines instead of
    /// rewinding to the previous checkpoint.
    frontier: Option<(usize, Checkpoint)>,
    cache: HashMap<usize, Vec<Span<'static>>>,
}

impl std::fmt::Debug for BufferHighlighter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BufferHighlighter")
            .field("syntax", &self.syntax.name)
            .field("theme_rev", &self.theme_rev)
            .field("checkpoints", &self.checkpoints.len())
            .field("cached_lines", &self.cache.len())
            .finish()
    }
}

impl BufferHighlighter {
    pub fn new(path: Option<&Path>, first_line: Option<&str>) -> Self {
        let res = syntax_resources();
        let syntax = find_syntax_for_file(res, path, first_line);
        Self {
            syntax,
            theme_rev: u64::MAX,
            checkpoints: Vec::new(),
            frontier: None,
            cache: HashMap::new(),
        }
    }

    pub fn syntax_name(&self) -> &str {
        &self.syntax.name
    }

    pub fn reset_for_path(&mut self, path: Option<&Path>, first_line: Option<&str>) {
        let res = syntax_resources();
        self.syntax = find_syntax_for_file(res, path, first_line);
        self.checkpoints.clear();
        self.frontier = None;
        self.cache.clear();
    }

    pub fn invalidate_all(&mut self) {
        self.checkpoints.clear();
        self.frontier = None;
        self.cache.clear();
    }

    pub fn invalidate_from(&mut self, line: usize) {
        let keep_checkpoints = line / CHECKPOINT_INTERVAL + 1;
        if self.checkpoints.len() > keep_checkpoints {
            self.checkpoints.truncate(keep_checkpoints);
        }
        if let Some((f_line, _)) = self.frontier
            && f_line > line
        {
            self.frontier = None;
        }
        self.cache.retain(|&idx, _| idx < line);
    }

    /// Ensures lines `start_line..end_line` are highlighted and cached, returning
    /// styled spans for each line in that range.
    pub fn highlight_range(
        &mut self,
        rope: &Rope,
        start_line: usize,
        end_line: usize,
        theme: &Theme,
        theme_rev: u64,
        tab_width: usize,
    ) -> Vec<Vec<Span<'static>>> {
        if self.theme_rev != theme_rev {
            self.theme_rev = theme_rev;
            self.invalidate_all();
        }

        let total_lines = rope.len_lines();
        let clamped_start = start_line.min(total_lines);
        let clamped_end = end_line.min(total_lines);
        if clamped_start >= clamped_end {
            return Vec::new();
        }

        let all_cached = (clamped_start..clamped_end).all(|l| self.cache.contains_key(&l));
        if all_cached {
            return (clamped_start..clamped_end)
                .map(|l| self.cache.get(&l).cloned().unwrap_or_default())
                .collect();
        }

        let res = syntax_resources();
        let highlighter = Highlighter::new(theme);

        if self.checkpoints.is_empty() {
            self.checkpoints.push(Checkpoint {
                parse: ParseState::new(self.syntax),
                highlight: HighlightState::new(&highlighter, ScopeStack::new()),
            });
        }

        let first_missing = (clamped_start..clamped_end)
            .find(|l| !self.cache.contains_key(l))
            .unwrap_or(clamped_end);

        let target_cp_idx = (first_missing / CHECKPOINT_INTERVAL).min(self.checkpoints.len() - 1);
        let cp_line = target_cp_idx * CHECKPOINT_INTERVAL;

        let (mut cur_line, mut parse_state, mut hl_state) =
            if let Some((f_line, ref f_cp)) = self.frontier
                && f_line <= first_missing
                && f_line >= cp_line
            {
                (f_line, f_cp.parse.clone(), f_cp.highlight.clone())
            } else {
                (
                    cp_line,
                    self.checkpoints[target_cp_idx].parse.clone(),
                    self.checkpoints[target_cp_idx].highlight.clone(),
                )
            };

        while cur_line < clamped_end {
            if cur_line.is_multiple_of(CHECKPOINT_INTERVAL) {
                let cp_idx = cur_line / CHECKPOINT_INTERVAL;
                if cp_idx >= self.checkpoints.len() {
                    self.checkpoints.push(Checkpoint {
                        parse: parse_state.clone(),
                        highlight: hl_state.clone(),
                    });
                }
            }

            let raw_owned = rope.line(cur_line).to_string();
            let parse_input = if raw_owned.ends_with('\n') {
                raw_owned
            } else {
                let mut s = raw_owned;
                s.push('\n');
                s
            };

            let ops = parse_state
                .parse_line(&parse_input, &res.syntax_set)
                .unwrap_or_default();

            let need_spans = cur_line >= clamped_start && !self.cache.contains_key(&cur_line);
            let iter = HighlightIterator::new(&mut hl_state, &ops[..], &parse_input, &highlighter);
            if need_spans {
                let spans: Vec<Span<'static>> = iter
                    .map(|(style, segment)| {
                        let cleaned = clean_line_for_display(segment, tab_width);
                        let mut ratatui_style = Style::default().fg(Color::Rgb(
                            style.foreground.r,
                            style.foreground.g,
                            style.foreground.b,
                        ));
                        if style.font_style.contains(FontStyle::BOLD) {
                            ratatui_style = ratatui_style.add_modifier(Modifier::BOLD);
                        }
                        if style.font_style.contains(FontStyle::ITALIC) {
                            ratatui_style = ratatui_style.add_modifier(Modifier::ITALIC);
                        }
                        if style.font_style.contains(FontStyle::UNDERLINE) {
                            ratatui_style = ratatui_style.add_modifier(Modifier::UNDERLINED);
                        }
                        Span::styled(cleaned, ratatui_style)
                    })
                    .filter(|s| !s.content.is_empty())
                    .collect();
                self.cache.insert(cur_line, spans);
            } else {
                for _ in iter {}
            }

            cur_line += 1;
        }

        self.frontier = Some((
            cur_line,
            Checkpoint {
                parse: parse_state,
                highlight: hl_state,
            },
        ));

        if self.cache.len() > 2048 {
            self.cache
                .retain(|&idx, _| idx + 128 >= clamped_start && idx <= clamped_end + 128);
        }

        (clamped_start..clamped_end)
            .map(|l| self.cache.get(&l).cloned().unwrap_or_default())
            .collect()
    }
}

fn clean_line_for_display(segment: &str, tab_width: usize) -> String {
    let trimmed = segment.trim_end_matches(['\r', '\n']);
    if !trimmed.contains('\t') {
        return trimmed.to_string();
    }
    let spaces = " ".repeat(tab_width.max(1));
    trimmed.replace('\t', &spaces)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{SyntaxColorConfig, ThemeConfig};
    use crate::preview::text::resolve_syntax_theme;
    use std::path::Path;

    #[test]
    fn incremental_checkpoint_highlighting_matches_fresh_highlight_after_edit() {
        let mut src = String::new();
        for i in 0..160 {
            src.push_str(&format!("fn func_{i}() -> usize {{ {i} }}\n"));
        }
        let mut rope = Rope::from_str(&src);
        let theme = resolve_syntax_theme(
            "base16-ocean.dark",
            &ThemeConfig::default(),
            &SyntaxColorConfig::default(),
        );
        let mut hl = BufferHighlighter::new(Some(Path::new("demo.rs")), None);
        assert_eq!(hl.syntax_name(), "Rust");

        let _ = hl.highlight_range(&rope, 120, 150, &theme, 1, 4);

        let char_idx = rope.line_to_char(70);
        rope.insert(char_idx, "/* start comment\n");
        hl.invalidate_from(70);

        let incremental = hl.highlight_range(&rope, 120, 140, &theme, 1, 4);

        let mut fresh_hl = BufferHighlighter::new(Some(Path::new("demo.rs")), None);
        let fresh = fresh_hl.highlight_range(&rope, 120, 140, &theme, 1, 4);

        assert_eq!(incremental, fresh);
    }
}
