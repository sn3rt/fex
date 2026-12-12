use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, List, ListItem, Paragraph, Wrap};
use ratatui_image::{Resize, StatefulImage};
use unicode_width::UnicodeWidthStr;

use crate::app::{App, InputMode, PreviewState};
use crate::config::ThemeConfig;
use crate::fs_entry::{FileEntry, FileKind, abbreviate_home, format_permissions, format_time};
use crate::preview::PreviewContent;

pub fn draw(frame: &mut Frame, app: &mut App) {
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(1),
        ])
        .split(frame.area());

    render_header(frame, root[0], app);

    let left_pct = app.config.pane_ratio.clamp(15, 85);
    let right_pct = 100u16.saturating_sub(left_pct);
    let panes = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(left_pct),
            Constraint::Percentage(right_pct),
        ])
        .split(root[1]);

    render_file_list(frame, panes[0], app);
    render_preview(frame, panes[1], app);
    render_status_bar(frame, root[2], app);

    match &app.mode {
        InputMode::Normal => {}
        InputMode::ConfirmDelete(targets) => render_confirm_delete(frame, targets),
        InputMode::Prompt { kind, input } => render_prompt(frame, kind.title(), input),
        InputMode::Help => render_help_modal(frame),
    }
}

fn render_header(frame: &mut Frame, area: Rect, app: &App) {
    let cwd_str = abbreviate_home(&app.cwd);
    let mut right_parts: Vec<Span> = Vec::new();

    if let Some(ref clip) = app.clipboard
        && !clip.is_empty()
    {
        let label = if clip.is_cut() {
            format!(" [cut: {}]", clip.len())
        } else {
            format!(" [copy: {}]", clip.len())
        };
        let color = if clip.is_cut() {
            Color::Yellow
        } else {
            Color::Green
        };
        right_parts.push(Span::styled(
            label,
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ));
    }

    if app.show_hidden {
        right_parts.push(Span::styled(
            " [hidden]",
            Style::default().fg(Color::DarkGray),
        ));
    }

    right_parts.push(Span::styled(
        format!(" [sort: {}] ", app.sort_mode.label()),
        Style::default().fg(Color::Cyan),
    ));

    let right_width: usize = right_parts.iter().map(|s| s.content.width()).sum();
    let max_left = (area.width as usize).saturating_sub(right_width + 2);
    let trimmed_cwd = truncate_left(&cwd_str, max_left);
    let pad = (area.width as usize).saturating_sub(trimmed_cwd.width() + right_width + 1);

    let mut spans = vec![
        Span::raw(" "),
        Span::styled(
            trimmed_cwd,
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" ".repeat(pad)),
    ];
    spans.extend(right_parts);

    let header =
        Paragraph::new(Line::from(spans)).style(Style::default().bg(app.config.theme.header_bg));
    frame.render_widget(header, area);
}

fn render_file_list(frame: &mut Frame, area: Rect, app: &mut App) {
    let title = format!(" Files ({}) ", app.entries.len());
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(app.config.theme.border));

    let inner_width = area.width.saturating_sub(2) as usize;

    if app.entries.is_empty() {
        let empty = Paragraph::new(" (empty directory)")
            .style(Style::default().fg(Color::DarkGray))
            .block(block);
        frame.render_widget(empty, area);
        return;
    }

    let items: Vec<ListItem> = app
        .entries
        .iter()
        .map(|entry| {
            let is_marked = app.marked.contains(&entry.path);
            let clip_badge = match &app.clipboard {
                Some(clip) if clip.contains(&entry.path) => {
                    if clip.is_cut() {
                        Span::styled("X", Style::default().fg(Color::Yellow))
                    } else {
                        Span::styled("C", Style::default().fg(Color::Green))
                    }
                }
                _ if is_marked => Span::styled(
                    "*",
                    Style::default()
                        .fg(Color::LightYellow)
                        .add_modifier(Modifier::BOLD),
                ),
                _ => Span::raw(" "),
            };

            let (glyph, name_style) = entry_style(entry, &app.config.theme);
            let size_label = entry.display_size();
            let size_style = if entry.dir_size.is_some_and(|d| d.partial) {
                Style::default().fg(Color::Yellow)
            } else {
                Style::default().fg(Color::DarkGray)
            };

            let display_name = if entry.is_symlink {
                match &entry.symlink_target {
                    Some(target) => format!("{} -> {}", entry.name, target.display()),
                    None => entry.name.clone(),
                }
            } else {
                entry.name.clone()
            };

            // Reserve space: 1 badge + 1 space + 2 glyph + 2 gap + size_label + 1 trailing space
            let reserved = 1 + 1 + glyph.width() + 2 + size_label.width() + 1;
            let name_budget = inner_width.saturating_sub(reserved).max(4);
            let fitted_name = truncate_right(&display_name, name_budget);
            let filler = inner_width
                .saturating_sub(2 + glyph.width() + fitted_name.width() + size_label.width() + 1);

            let line = Line::from(vec![
                clip_badge,
                Span::raw(" "),
                Span::styled(glyph, name_style),
                Span::styled(fitted_name, name_style),
                Span::raw(" ".repeat(filler)),
                Span::styled(size_label, size_style),
                Span::raw(" "),
            ]);

            ListItem::new(line)
        })
        .collect();

    let list = List::new(items).block(block).highlight_style(
        Style::default()
            .bg(app.config.theme.selected_bg)
            .add_modifier(Modifier::BOLD),
    );

    frame.render_stateful_widget(list, area, &mut app.list_state);
}

fn render_preview(frame: &mut Frame, area: Rect, app: &mut App) {
    let selected_name = app
        .selected_entry()
        .map(|e| e.name.clone())
        .unwrap_or_else(|| "Preview".to_string());

    let title = match &app.preview {
        PreviewState::Ready(content) => match content.as_ref() {
            PreviewContent::Text(tp) => {
                let trunc = if tp.truncated { "+" } else { "" };
                format!(
                    " {} — {} ({}{} lines) ",
                    selected_name, tp.syntax_name, tp.line_count, trunc
                )
            }
            PreviewContent::Image { meta, .. } => format!(
                " {} — {}x{} {} ",
                selected_name, meta.width, meta.height, meta.format
            ),
            PreviewContent::Video { meta, .. } => {
                format!(" {} — {} ", selected_name, meta.summary_badge())
            }
            PreviewContent::Directory(entries) => {
                format!(" {}/ ({} items) ", selected_name, entries.len())
            }
            _ => format!(" {selected_name} "),
        },
        _ => format!(" {selected_name} "),
    };

    let block = Block::default()
        .title(truncate_right(
            &title,
            area.width.saturating_sub(2) as usize,
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(app.config.theme.border));

    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    match &mut app.preview {
        PreviewState::Empty => {
            let p = Paragraph::new(" No item selected").style(Style::default().fg(Color::DarkGray));
            frame.render_widget(p, inner);
        }
        PreviewState::Loading => {
            let p =
                Paragraph::new(" Loading preview...").style(Style::default().fg(Color::DarkGray));
            frame.render_widget(p, inner);
        }
        PreviewState::Ready(content) => match content.as_mut() {
            PreviewContent::Directory(entries) => {
                if entries.is_empty() {
                    let p = Paragraph::new(" (empty directory)")
                        .style(Style::default().fg(Color::DarkGray));
                    frame.render_widget(p, inner);
                } else {
                    let items: Vec<ListItem> = entries
                        .iter()
                        .take(inner.height as usize)
                        .map(|e| {
                            let (glyph, style) = entry_style(e, &app.config.theme);
                            ListItem::new(Line::from(vec![
                                Span::raw(" "),
                                Span::styled(glyph, style),
                                Span::styled(e.name.clone(), style),
                            ]))
                        })
                        .collect();
                    frame.render_widget(List::new(items), inner);
                }
            }
            PreviewContent::Text(tp) => {
                let p = Paragraph::new(tp.text.clone()).scroll((app.preview_scroll, 0));
                frame.render_widget(p, inner);
            }
            PreviewContent::Image { protocol, .. } => {
                let image_widget = StatefulImage::default().resize(Resize::Fit(None));
                frame.render_stateful_widget(image_widget, inner, protocol);
            }
            PreviewContent::Video { protocol, meta } => {
                if let Some(proto) = protocol {
                    let chunks = Layout::default()
                        .direction(Direction::Vertical)
                        .constraints([Constraint::Min(3), Constraint::Length(1)])
                        .split(inner);

                    let image_widget = StatefulImage::default().resize(Resize::Fit(None));
                    frame.render_stateful_widget(image_widget, chunks[0], proto);

                    let info = Paragraph::new(Line::from(vec![
                        Span::styled(
                            " VIDEO ",
                            Style::default().fg(Color::Black).bg(Color::Magenta),
                        ),
                        Span::raw(" "),
                        Span::styled(meta.summary_badge(), Style::default().fg(Color::Gray)),
                    ]));
                    frame.render_widget(info, chunks[1]);
                } else {
                    let mut lines = vec![
                        Line::from(Span::styled(
                            " Video Preview (thumbnail unavailable)",
                            Style::default().fg(Color::Yellow),
                        )),
                        Line::from(""),
                        Line::from(format!(" Summary : {}", meta.summary_badge())),
                    ];
                    if let Some(ref fmt) = meta.format_name {
                        lines.push(Line::from(format!(" Format  : {fmt}")));
                    }
                    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
                }
            }
            PreviewContent::Metadata(summary) => {
                let mut lines = vec![
                    Line::from(Span::styled(
                        format!(" {}", summary.name),
                        Style::default().add_modifier(Modifier::BOLD),
                    )),
                    Line::from(""),
                    Line::from(format!(" Type        : {}", summary.kind)),
                    Line::from(format!(" Size        : {}", summary.size)),
                    Line::from(format!(" Permissions : {}", summary.permissions)),
                    Line::from(format!(" Modified    : {}", summary.modified)),
                ];
                if let Some(ref target) = summary.symlink_target {
                    lines.push(Line::from(format!(" Symlink ->  : {target}")));
                }
                frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
            }
            PreviewContent::Error(err) => {
                let p = Paragraph::new(format!(" Preview error:\n {err}"))
                    .style(Style::default().fg(Color::Red))
                    .wrap(Wrap { trim: false });
                frame.render_widget(p, inner);
            }
        },
    }
}

fn render_status_bar(frame: &mut Frame, area: Rect, app: &App) {
    let left_span = if app.op_in_progress {
        Span::styled(
            " Working...",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )
    } else if let Some(ref status) = app.status {
        let color = if status.is_error {
            Color::LightRed
        } else {
            Color::LightGreen
        };
        Span::styled(format!(" {}", status.text), Style::default().fg(color))
    } else if let Some(entry) = app.selected_entry() {
        let perms = format_permissions(entry.mode, entry.is_dir, entry.is_symlink);
        let mtime = format_time(entry.modified);
        let size = entry.display_size();
        Span::styled(
            format!(" {perms}  {size}  {mtime}"),
            Style::default().fg(Color::Gray),
        )
    } else {
        Span::styled(" Empty", Style::default().fg(Color::DarkGray))
    };

    let idx_part = match app.selected_index() {
        Some(i) => format!("{}/{}", i + 1, app.entries.len()),
        None => "0/0".to_string(),
    };

    let marked_part = if app.marked.is_empty() {
        String::new()
    } else {
        format!("[{} marked]  ", app.marked.len())
    };

    let right_text = format!("{marked_part}{idx_part}  ? help  q quit ");
    let pad = (area.width as usize).saturating_sub(left_span.content.width() + right_text.width());

    let line = Line::from(vec![
        left_span,
        Span::raw(" ".repeat(pad)),
        Span::styled(right_text, Style::default().fg(Color::DarkGray)),
    ]);

    let bar = Paragraph::new(line).style(Style::default().bg(app.config.theme.header_bg));
    frame.render_widget(bar, area);
}

fn render_confirm_delete(frame: &mut Frame, targets: &[std::path::PathBuf]) {
    let area = centered_rect(58, 42, frame.area());
    frame.render_widget(Clear, area);

    let mut lines = vec![
        Line::from(Span::styled(
            format!(" Permanently delete {} item(s)?", targets.len()),
            Style::default()
                .fg(Color::LightRed)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
    ];

    for p in targets.iter().take(6) {
        let name = p
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| p.display().to_string());
        lines.push(Line::from(format!("   - {name}")));
    }
    if targets.len() > 6 {
        lines.push(Line::from(format!("   ... and {} more", targets.len() - 6)));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled(
            " [y/Enter] ",
            Style::default()
                .fg(Color::LightRed)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("Delete   "),
        Span::styled(" [n/Esc] ", Style::default().fg(Color::Cyan)),
        Span::raw("Cancel"),
    ]));

    let block = Block::default()
        .title(" Confirm Delete ")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::LightRed))
        .style(Style::default().bg(Color::Rgb(22, 24, 30)));

    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn render_prompt(frame: &mut Frame, title: &str, input: &str) {
    let area = centered_rect(56, 22, frame.area());
    frame.render_widget(Clear, area);

    let lines = vec![
        Line::from(""),
        Line::from(vec![
            Span::raw(" > "),
            Span::styled(input.to_string(), Style::default().fg(Color::White)),
            Span::styled("▏", Style::default().fg(Color::Cyan)),
        ]),
        Line::from(""),
        Line::from(Span::styled(
            " [Enter] Confirm   [Esc] Cancel",
            Style::default().fg(Color::DarkGray),
        )),
    ];

    let block = Block::default()
        .title(format!(" {title} "))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::Cyan))
        .style(Style::default().bg(Color::Rgb(22, 24, 30)));

    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn render_help_modal(frame: &mut Frame) {
    let area = centered_rect(68, 72, frame.area());
    frame.render_widget(Clear, area);

    let rows = [
        ("j / k / Up / Down", "Move cursor down / up"),
        ("h / l / Left / Right", "Parent directory / enter directory"),
        ("Enter", "Enter directory or open file"),
        ("g / G", "Jump to top / bottom"),
        ("Ctrl-d / Ctrl-u", "Scroll half-page down / up"),
        ("~", "Jump to home directory"),
        ("J / K / PgDn / PgUp", "Scroll text preview"),
        (".", "Toggle hidden files"),
        ("s", "Cycle sort mode (name, size, mtime, ext)"),
        ("Space / v", "Toggle mark / clear marks"),
        ("y / x / p", "Copy (yank) / cut / paste"),
        ("r", "Rename selected item"),
        ("a / A", "Create new file / directory"),
        ("d / Delete", "Delete selected or marked items"),
        ("D", "Calculate full recursive dir sizes"),
        ("R / Ctrl-r", "Reload current directory"),
        ("? / q", "Toggle help / quit"),
    ];

    let mut lines: Vec<Line> = rows
        .into_iter()
        .map(|(keys, desc)| {
            Line::from(vec![
                Span::styled(
                    format!(" {keys:<22}"),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(desc),
            ])
        })
        .collect();

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        " Press Esc, ?, or q to close",
        Style::default().fg(Color::DarkGray),
    )));

    let block = Block::default()
        .title(" fex Keybindings ")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::Cyan))
        .style(Style::default().bg(Color::Rgb(22, 24, 30)));

    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn entry_style(entry: &FileEntry, theme: &ThemeConfig) -> (&'static str, Style) {
    if entry.is_symlink {
        return ("@ ", Style::default().fg(theme.symlink));
    }
    match entry.kind {
        FileKind::Directory => (
            "▸ ",
            Style::default().fg(theme.dir).add_modifier(Modifier::BOLD),
        ),
        FileKind::Image => ("~ ", Style::default().fg(theme.image)),
        FileKind::Video => ("▶ ", Style::default().fg(theme.video)),
        FileKind::Audio => ("♪ ", Style::default().fg(theme.audio)),
        FileKind::Archive => ("# ", Style::default().fg(theme.archive)),
        FileKind::Binary => ("· ", Style::default().fg(Color::Gray)),
        FileKind::Text => {
            if entry.is_executable() {
                ("* ", Style::default().fg(theme.executable))
            } else {
                ("  ", Style::default().fg(Color::White))
            }
        }
    }
}

fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(area);

    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vertical[1])[1]
}

fn truncate_right(s: &str, max_width: usize) -> String {
    if s.width() <= max_width {
        return s.to_string();
    }
    if max_width <= 1 {
        return "…".to_string();
    }
    let mut out = String::new();
    let mut w = 0;
    for ch in s.chars() {
        let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if w + cw + 1 > max_width {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out.push('…');
    out
}

fn truncate_left(s: &str, max_width: usize) -> String {
    if s.width() <= max_width {
        return s.to_string();
    }
    if max_width <= 1 {
        return "…".to_string();
    }
    let mut chars: Vec<char> = Vec::new();
    let mut w = 0;
    for ch in s.chars().rev() {
        let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if w + cw + 1 > max_width {
            break;
        }
        chars.push(ch);
        w += cw;
    }
    chars.reverse();
    let mut out = String::from("…");
    out.extend(chars);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn renders_two_pane_layout_and_modals_without_panic() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("hello.rs"), "fn main() {}\n").unwrap();

        let mut app = App::new(dir.path().to_path_buf(), crate::config::Config::default()).unwrap();
        let backend = TestBackend::new(100, 30);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let buf_str: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(buf_str.contains("hello.rs"));
        assert!(buf_str.contains("Files (1)"));

        app.mode = InputMode::Help;
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let help_str: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(help_str.contains("fex Keybindings"));
    }
}
