use std::sync::atomic::Ordering;

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, List, ListItem, Paragraph, Wrap};
use ratatui_image::{Image, Resize, StatefulImage};
use unicode_width::UnicodeWidthStr;

use crate::app::{App, FuzzyState, InputMode, PreviewState};
use crate::config::ThemeConfig;
use crate::fs_entry::{
    FileEntry, FileKind, abbreviate_home, format_permissions, format_size, format_time,
};
use crate::preview::PreviewContent;
use crate::preview::media::format_duration;
use crate::preview::video_player::pack_size;
use crate::prompt::PromptState;

pub fn draw(frame: &mut Frame, app: &mut App) {
    if let Some(bg) = app.config.theme.bg {
        let bg_block = Block::default().style(Style::default().bg(bg).fg(app.config.theme.fg));
        frame.render_widget(bg_block, frame.area());
    }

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

    app.list_area = panes[0];
    app.preview_area = panes[1];
    render_file_list(frame, panes[0], app);
    render_preview(frame, panes[1], app);

    if let InputMode::Filter(ref prompt) = app.mode {
        render_filter_bar(
            frame,
            root[2],
            prompt,
            app.entries.len(),
            app.all_entries.len(),
            &app.config.theme,
        );
    } else {
        render_status_bar(frame, root[2], app);
    }

    let theme = app.config.theme.clone();
    match &app.mode {
        InputMode::Normal | InputMode::Filter(_) => {}
        InputMode::ConfirmDelete {
            targets,
            allow_trash,
        } => render_confirm_delete(frame, targets, *allow_trash, &theme),
        InputMode::ConfirmDrop(sources) => render_confirm_drop(frame, sources, &app.cwd, &theme),
        InputMode::Prompt { kind, prompt } => render_prompt(frame, kind.title(), prompt, &theme),
        InputMode::FuzzyFind(state) => render_fuzzy_modal(frame, state, &theme),
        InputMode::Help => render_help_modal(frame, &theme),
    }
}

fn render_header(frame: &mut Frame, area: Rect, app: &App) {
    let cwd_str = abbreviate_home(&app.cwd);
    let mut right_parts: Vec<Span> = Vec::new();

    if let Some(ref query) = app.filter {
        right_parts.push(Span::styled(
            format!(" [filter: {query}]"),
            Style::default()
                .fg(Color::LightMagenta)
                .add_modifier(Modifier::BOLD),
        ));
    }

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
            Style::default().fg(app.config.theme.muted),
        ));
    }

    right_parts.push(Span::styled(
        format!(" [sort: {}] ", app.sort_mode.label()),
        Style::default().fg(app.config.theme.accent),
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
                .fg(app.config.theme.accent)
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
    let title = if app.filter.is_some() {
        format!(" Files ({}/{}) ", app.entries.len(), app.all_entries.len())
    } else {
        format!(" Files ({}) ", app.entries.len())
    };
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(app.config.theme.border));

    let inner_width = area.width.saturating_sub(2) as usize;

    if app.entries.is_empty() {
        let msg = if app.filter.is_some() {
            " (no matching files — press Esc to clear filter)"
        } else {
            " (empty directory)"
        };
        let empty = Paragraph::new(msg)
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
                Style::default().fg(app.config.theme.warning)
            } else {
                Style::default().fg(app.config.theme.muted)
            };

            let display_name = if entry.is_symlink {
                match &entry.symlink_target {
                    Some(target) => format!("{} -> {}", entry.name, target.display()),
                    None => entry.name.clone(),
                }
            } else {
                entry.name.clone()
            };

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
            PreviewContent::Archive(ar) => format!(
                " {} — {} ({} entries) ",
                selected_name, ar.format, ar.total_entries
            ),
            PreviewContent::Image { meta, .. } => format!(
                " {} — {}x{} {} ",
                selected_name, meta.width, meta.height, meta.format
            ),
            PreviewContent::Video { meta, .. } => {
                format!(" {} — {} ", selected_name, meta.summary_badge())
            }
            PreviewContent::Audio { meta, .. } => {
                format!(" {} — {} ", selected_name, meta.summary_badge())
            }
            PreviewContent::Pdf { page_count, .. } => match page_count {
                Some(n) => format!(" {selected_name} — PDF ({n} pages) "),
                None => format!(" {selected_name} — PDF "),
            },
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

    // Track current preview pane size so the video player encodes frames to fit cleanly.
    app.preview_render_size.store(
        pack_size(inner.width, inner.height.saturating_sub(1).max(1)),
        Ordering::Relaxed,
    );

    let video_playing = app.video_playing;
    let live_video_frame = app.video_frame.as_ref();

    match &mut app.preview {
        PreviewState::Empty => {
            let p = Paragraph::new(" No item selected").style(Style::default().fg(Color::DarkGray));
            frame.render_widget(p, inner);
        }
        PreviewState::Loading => {
            if let Some(live) = live_video_frame {
                let chunks = Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([Constraint::Min(3), Constraint::Length(1)])
                    .split(inner);
                frame.render_widget(Image::new(live), chunks[0]);
                let badge = Paragraph::new(Line::from(vec![
                    Span::styled(
                        " ▶ PLAYING ",
                        Style::default().fg(Color::Black).bg(Color::LightGreen),
                    ),
                    Span::styled(" [P] Pause", Style::default().fg(Color::DarkGray)),
                ]));
                frame.render_widget(badge, chunks[1]);
            } else {
                let p = Paragraph::new(" Loading preview...")
                    .style(Style::default().fg(Color::DarkGray));
                frame.render_widget(p, inner);
            }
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
            PreviewContent::Archive(ar) => {
                let mut lines: Vec<Line> = ar
                    .entries
                    .iter()
                    .map(|item| {
                        let style = if item.is_dir {
                            Style::default()
                                .fg(app.config.theme.dir)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::default().fg(Color::White)
                        };
                        let size_part = item
                            .size
                            .map(|s| format!("  ({})", format_size(s)))
                            .unwrap_or_default();
                        Line::from(vec![
                            Span::raw(" "),
                            Span::styled(item.name.clone(), style),
                            Span::styled(size_part, Style::default().fg(Color::DarkGray)),
                        ])
                    })
                    .collect();
                if ar.truncated {
                    lines.push(Line::from(Span::styled(
                        format!(
                            " ... {} more entries",
                            ar.total_entries.saturating_sub(ar.entries.len())
                        ),
                        Style::default().fg(Color::DarkGray),
                    )));
                }
                let p = Paragraph::new(lines).scroll((app.preview_scroll, 0));
                frame.render_widget(p, inner);
            }
            PreviewContent::Image { protocol, .. } => {
                let image_widget = StatefulImage::default().resize(Resize::Fit(None));
                frame.render_stateful_widget(image_widget, inner, protocol);
            }
            PreviewContent::Video {
                protocol,
                meta,
                hint,
            } => {
                if live_video_frame.is_some() || protocol.is_some() {
                    let chunks = Layout::default()
                        .direction(Direction::Vertical)
                        .constraints([Constraint::Min(3), Constraint::Length(1)])
                        .split(inner);

                    if let Some(live) = live_video_frame {
                        frame.render_widget(Image::new(live), chunks[0]);
                    } else if let Some(proto) = protocol {
                        let image_widget = StatefulImage::default().resize(Resize::Scale(None));
                        frame.render_stateful_widget(image_widget, chunks[0], proto);
                    }

                    let (state_label, state_bg) = if video_playing {
                        (" ▶ PLAYING ", Color::LightGreen)
                    } else {
                        (" ⏸ PAUSED ", Color::Yellow)
                    };
                    let info = Paragraph::new(Line::from(vec![
                        Span::styled(state_label, Style::default().fg(Color::Black).bg(state_bg)),
                        Span::raw(" "),
                        Span::styled(meta.summary_badge(), Style::default().fg(Color::Gray)),
                        Span::styled("  [P] play/pause", Style::default().fg(Color::DarkGray)),
                    ]));
                    frame.render_widget(info, chunks[1]);
                } else {
                    let mut lines = vec![
                        Line::from(Span::styled(
                            " Video Preview",
                            Style::default()
                                .fg(Color::LightMagenta)
                                .add_modifier(Modifier::BOLD),
                        )),
                        Line::from(""),
                        Line::from(format!(" Summary : {}", meta.summary_badge())),
                    ];
                    if let Some(ref fmt) = meta.format_name {
                        lines.push(Line::from(format!(" Format  : {fmt}")));
                    }
                    if let Some(h) = hint {
                        lines.push(Line::from(""));
                        lines.push(Line::from(Span::styled(
                            format!(" {h}"),
                            Style::default().fg(Color::DarkGray),
                        )));
                    }
                    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
                }
            }
            PreviewContent::Audio {
                protocol,
                meta,
                hint,
            } => {
                let mut tag_lines = Vec::new();
                if let Some(ref title) = meta.title {
                    tag_lines.push(Line::from(vec![
                        Span::styled(" Title   : ", Style::default().fg(Color::DarkGray)),
                        Span::styled(title.clone(), Style::default().add_modifier(Modifier::BOLD)),
                    ]));
                }
                if let Some(ref artist) = meta.artist {
                    tag_lines.push(Line::from(format!(" Artist  : {artist}")));
                }
                if let Some(ref album) = meta.album {
                    tag_lines.push(Line::from(format!(" Album   : {album}")));
                }
                if let Some(ref date) = meta.date {
                    tag_lines.push(Line::from(format!(" Year    : {date}")));
                }
                if let Some(dur) = meta.duration_secs {
                    tag_lines.push(Line::from(format!(" Length  : {}", format_duration(dur))));
                }
                tag_lines.push(Line::from(format!(" Stream  : {}", meta.summary_badge())));
                if let Some(ch) = meta.channels {
                    let ch_label = match ch {
                        1 => "Mono".to_string(),
                        2 => "Stereo".to_string(),
                        n => format!("{n} ch"),
                    };
                    tag_lines.push(Line::from(format!(" Channels: {ch_label}")));
                }
                if let Some(h) = hint {
                    tag_lines.push(Line::from(""));
                    tag_lines.push(Line::from(Span::styled(
                        format!(" {h}"),
                        Style::default().fg(Color::DarkGray),
                    )));
                }

                if let Some(proto) = protocol {
                    let info_height = (tag_lines.len() as u16 + 1).min(inner.height / 2).max(3);
                    let chunks = Layout::default()
                        .direction(Direction::Vertical)
                        .constraints([Constraint::Min(4), Constraint::Length(info_height)])
                        .split(inner);

                    let image_widget = StatefulImage::default().resize(Resize::Fit(None));
                    frame.render_stateful_widget(image_widget, chunks[0], proto);
                    frame.render_widget(
                        Paragraph::new(tag_lines).wrap(Wrap { trim: false }),
                        chunks[1],
                    );
                } else {
                    let mut all = vec![
                        Line::from(Span::styled(
                            " Audio",
                            Style::default()
                                .fg(Color::LightCyan)
                                .add_modifier(Modifier::BOLD),
                        )),
                        Line::from(""),
                    ];
                    all.extend(tag_lines);
                    frame.render_widget(Paragraph::new(all).wrap(Wrap { trim: false }), inner);
                }
            }
            PreviewContent::Pdf {
                protocol,
                page_count,
                text_fallback,
                hint,
            } => {
                if let Some(proto) = protocol {
                    let chunks = Layout::default()
                        .direction(Direction::Vertical)
                        .constraints([Constraint::Min(3), Constraint::Length(1)])
                        .split(inner);

                    let image_widget = StatefulImage::default().resize(Resize::Fit(None));
                    frame.render_stateful_widget(image_widget, chunks[0], proto);

                    let page_label = match page_count {
                        Some(n) => format!(" Page 1 of {n}"),
                        None => " Page 1".to_string(),
                    };
                    let info = Paragraph::new(Line::from(vec![
                        Span::styled(
                            " PDF ",
                            Style::default().fg(Color::Black).bg(Color::LightRed),
                        ),
                        Span::styled(page_label, Style::default().fg(Color::Gray)),
                    ]));
                    frame.render_widget(info, chunks[1]);
                } else if let Some(text) = text_fallback {
                    let p = Paragraph::new(text.as_str())
                        .scroll((app.preview_scroll, 0))
                        .wrap(Wrap { trim: false });
                    frame.render_widget(p, inner);
                } else {
                    let mut lines = vec![Line::from(Span::styled(
                        " PDF Document",
                        Style::default()
                            .fg(Color::LightRed)
                            .add_modifier(Modifier::BOLD),
                    ))];
                    if let Some(n) = page_count {
                        lines.push(Line::from(format!(" Pages: {n}")));
                    }
                    if let Some(h) = hint {
                        lines.push(Line::from(""));
                        lines.push(Line::from(Span::styled(
                            format!(" {h}"),
                            Style::default().fg(Color::DarkGray),
                        )));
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

fn render_filter_bar(
    frame: &mut Frame,
    area: Rect,
    prompt: &PromptState,
    shown: usize,
    total: usize,
    theme: &ThemeConfig,
) {
    let (before, after) = prompt.split_at_cursor();
    let right = format!("{shown}/{total}  [Enter] Keep  [Esc] Clear ");
    let left_width = 3 + before.width() + 1 + after.width();
    let pad = (area.width as usize).saturating_sub(left_width + right.width());

    let line = Line::from(vec![
        Span::styled(
            " / ",
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(before.to_string(), Style::default().fg(theme.fg)),
        Span::styled("▏", Style::default().fg(theme.accent)),
        Span::styled(after.to_string(), Style::default().fg(theme.fg)),
        Span::raw(" ".repeat(pad)),
        Span::styled(right, Style::default().fg(theme.muted)),
    ]);

    let bar = Paragraph::new(line).style(Style::default().bg(theme.header_bg));
    frame.render_widget(bar, area);
}

fn render_status_bar(frame: &mut Frame, area: Rect, app: &App) {
    let left_span = if app.op_in_progress {
        Span::styled(
            " Working...",
            Style::default()
                .fg(app.config.theme.warning)
                .add_modifier(Modifier::BOLD),
        )
    } else if let Some(ref status) = app.status {
        let color = if status.is_error {
            app.config.theme.error
        } else {
            app.config.theme.success
        };
        Span::styled(format!(" {}", status.text), Style::default().fg(color))
    } else if let Some(entry) = app.selected_entry() {
        let perms = format_permissions(entry.mode, entry.is_dir, entry.is_symlink);
        let mtime = format_time(entry.modified);
        let size = entry.display_size();
        Span::styled(
            format!(" {perms}  {size}  {mtime}"),
            Style::default().fg(app.config.theme.fg),
        )
    } else {
        Span::styled(" Empty", Style::default().fg(app.config.theme.muted))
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

    let right_text = format!("{marked_part}{idx_part}  / filter  ? help  q quit ");
    let pad = (area.width as usize).saturating_sub(left_span.content.width() + right_text.width());

    let line = Line::from(vec![
        left_span,
        Span::raw(" ".repeat(pad)),
        Span::styled(right_text, Style::default().fg(app.config.theme.muted)),
    ]);

    let bar = Paragraph::new(line).style(Style::default().bg(app.config.theme.header_bg));
    frame.render_widget(bar, area);
}

fn render_confirm_delete(
    frame: &mut Frame,
    targets: &[std::path::PathBuf],
    allow_trash: bool,
    theme: &ThemeConfig,
) {
    let area = centered_rect(62, 44, frame.area());
    frame.render_widget(Clear, area);

    let heading = if allow_trash {
        format!(" Move {} item(s) to Trash?", targets.len())
    } else {
        format!(" Permanently delete {} item(s)?", targets.len())
    };
    let heading_color = if allow_trash {
        theme.warning
    } else {
        theme.error
    };

    let mut lines = vec![
        Line::from(Span::styled(
            heading,
            Style::default()
                .fg(heading_color)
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

    if allow_trash {
        lines.push(Line::from(vec![
            Span::styled(
                " [y/Enter] ",
                Style::default()
                    .fg(theme.warning)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("Trash   "),
            Span::styled(
                "[P] ",
                Style::default()
                    .fg(theme.error)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("Permanent   "),
            Span::styled("[n/Esc] ", Style::default().fg(theme.accent)),
            Span::raw("Cancel"),
        ]));
    } else {
        lines.push(Line::from(vec![
            Span::styled(
                " [y/Enter] ",
                Style::default()
                    .fg(theme.error)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("Delete   "),
            Span::styled("[n/Esc] ", Style::default().fg(theme.accent)),
            Span::raw("Cancel"),
        ]));
    }

    let block = Block::default()
        .title(if allow_trash {
            " Confirm Trash / Delete "
        } else {
            " Confirm Delete "
        })
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(heading_color))
        .style(Style::default().bg(theme.modal_bg).fg(theme.fg));

    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn render_confirm_drop(
    frame: &mut Frame,
    sources: &[std::path::PathBuf],
    cwd: &std::path::Path,
    theme: &ThemeConfig,
) {
    let area = centered_rect(64, 46, frame.area());
    frame.render_widget(Clear, area);

    let dest_label = abbreviate_home(cwd);
    let mut lines = vec![
        Line::from(Span::styled(
            format!(" Dropped {} item(s) onto {dest_label}", sources.len()),
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
    ];

    for p in sources.iter().take(6) {
        let name = p
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| p.display().to_string());
        lines.push(Line::from(format!("   - {name}")));
    }
    if sources.len() > 6 {
        lines.push(Line::from(format!("   ... and {} more", sources.len() - 6)));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled(
            " [c/Enter] ",
            Style::default()
                .fg(theme.success)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("Copy   "),
        Span::styled(
            "[m] ",
            Style::default()
                .fg(theme.warning)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("Move   "),
        Span::styled(
            "[l] ",
            Style::default()
                .fg(theme.symlink)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("Symlink"),
    ]));
    lines.push(Line::from(vec![
        Span::styled(
            " [g] ",
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("Go to   "),
        Span::styled(
            "[o] ",
            Style::default()
                .fg(theme.executable)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("Open   "),
        Span::styled(
            "[y] ",
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("Yank   "),
        Span::styled("[Esc] ", Style::default().fg(theme.muted)),
        Span::raw("Cancel"),
    ]));

    let block = Block::default()
        .title(" Dropped Files ")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme.accent))
        .style(Style::default().bg(theme.modal_bg).fg(theme.fg));

    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn render_prompt(frame: &mut Frame, title: &str, prompt: &PromptState, theme: &ThemeConfig) {
    let area = centered_rect(58, 22, frame.area());
    frame.render_widget(Clear, area);

    let (before, after) = prompt.split_at_cursor();
    let lines = vec![
        Line::from(""),
        Line::from(vec![
            Span::raw(" > "),
            Span::styled(before.to_string(), Style::default().fg(theme.fg)),
            Span::styled("▏", Style::default().fg(theme.accent)),
            Span::styled(after.to_string(), Style::default().fg(theme.fg)),
        ]),
        Line::from(""),
        Line::from(Span::styled(
            " [Enter] Confirm   [Esc] Cancel   [Ctrl-u/w] Clear",
            Style::default().fg(theme.muted),
        )),
    ];

    let block = Block::default()
        .title(format!(" {title} "))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme.accent))
        .style(Style::default().bg(theme.modal_bg).fg(theme.fg));

    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn render_fuzzy_modal(frame: &mut Frame, state: &FuzzyState, theme: &ThemeConfig) {
    let area = centered_rect(76, 74, frame.area());
    frame.render_widget(Clear, area);

    let status_suffix = if state.scanning { " (scanning...)" } else { "" };
    let title = format!(
        " Fuzzy Find — {}/{} matches{status_suffix} ",
        state.matches.len(),
        state.candidates.len()
    );
    let outer_block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme.accent))
        .style(Style::default().bg(theme.modal_bg).fg(theme.fg));

    let inner = outer_block.inner(area);
    frame.render_widget(outer_block, area);

    if inner.height < 3 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(inner);

    let (before, after) = state.prompt.split_at_cursor();
    let query_line = Paragraph::new(Line::from(vec![
        Span::styled(
            " > ",
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(before.to_string(), Style::default().fg(theme.fg)),
        Span::styled("▏", Style::default().fg(theme.accent)),
        Span::styled(after.to_string(), Style::default().fg(theme.fg)),
    ]));
    frame.render_widget(query_line, chunks[0]);

    let list_height = chunks[1].height as usize;
    if state.matches.is_empty() {
        let msg = if state.scanning {
            " Scanning directory..."
        } else {
            " No matches"
        };
        frame.render_widget(
            Paragraph::new(msg).style(Style::default().fg(theme.muted)),
            chunks[1],
        );
    } else {
        let scroll_offset = state.selected.saturating_sub(list_height.saturating_sub(1));
        let max_w = chunks[1].width.saturating_sub(4) as usize;
        let items: Vec<ListItem> = state
            .matches
            .iter()
            .enumerate()
            .skip(scroll_offset)
            .take(list_height)
            .map(|(idx, m)| {
                let is_sel = idx == state.selected;
                let base_color = if m.is_dir { theme.dir } else { theme.fg };
                let style = if is_sel {
                    Style::default()
                        .fg(base_color)
                        .bg(theme.selected_bg)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(base_color)
                };
                let marker = if is_sel { " ▸ " } else { "   " };
                ListItem::new(Line::from(Span::styled(
                    format!("{marker}{}", truncate_left(&m.display, max_w)),
                    style,
                )))
            })
            .collect();
        frame.render_widget(List::new(items), chunks[1]);
    }

    let footer = Paragraph::new(Span::styled(
        " [Enter] Jump   [Up/Down/Ctrl-j/k] Select   [Esc] Close",
        Style::default().fg(theme.muted),
    ));
    frame.render_widget(footer, chunks[2]);
}

fn render_help_modal(frame: &mut Frame, theme: &ThemeConfig) {
    let area = centered_rect(72, 82, frame.area());
    frame.render_widget(Clear, area);

    let rows = [
        ("j / k / Up / Down", "Move cursor down / up"),
        ("h / l / Left / Right", "Parent directory / enter directory"),
        ("Enter", "Enter directory or open file"),
        ("g / G", "Jump to top / bottom"),
        ("Ctrl-d / Ctrl-u", "Scroll half-page down / up"),
        ("~", "Jump to home directory"),
        ("/  /  Esc", "Live filter directory / clear filter"),
        ("Ctrl-f", "Recursive fuzzy file finder"),
        ("J / K / PgDn / PgUp", "Scroll text / archive / PDF preview"),
        ("P", "Play / pause inline video preview"),
        (".", "Toggle hidden files"),
        ("s", "Cycle sort mode (name, size, mtime, ext)"),
        ("Space / v", "Toggle mark / clear marks"),
        ("y / x / p", "Copy (yank) / cut / paste"),
        ("Y", "Copy selected or marked path(s) to clipboard"),
        ("Ctrl-y", "Copy file(s) to OS clipboard (text/uri-list)"),
        ("Ctrl-g", "Open themed Wayland drag-out popup (fex --drag)"),
        ("r", "Rename (or bulk rename in $EDITOR when marked)"),
        ("a / A", "Create new file / directory"),
        ("d / Delete", "Trash or delete selected / marked items"),
        ("D", "Calculate full recursive dir sizes"),
        ("$", "Drop into $SHELL subshell in current dir"),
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
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(desc),
            ])
        })
        .collect();

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        " Press Esc, ?, or q to close",
        Style::default().fg(theme.muted),
    )));

    let block = Block::default()
        .title(" fex Keybindings ")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme.accent))
        .style(Style::default().bg(theme.modal_bg).fg(theme.fg));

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
        FileKind::Pdf => ("▤ ", Style::default().fg(theme.pdf)),
        FileKind::Binary => ("· ", Style::default().fg(theme.muted)),
        FileKind::Text => {
            if entry.is_executable() {
                ("* ", Style::default().fg(theme.executable))
            } else {
                ("  ", Style::default().fg(theme.fg))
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
    use crate::preview::archive::{ArchiveItem, ArchivePreview};
    use crate::preview::media::AudioMeta;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::fs;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use tempfile::TempDir;

    #[test]
    fn renders_two_pane_layout_previews_and_modals_without_panic() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("hello.rs"), "fn main() {}\n").unwrap();

        let mut app = App::new(dir.path().to_path_buf(), crate::config::Config::default()).unwrap();
        let backend = TestBackend::new(100, 32);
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

        // Archive preview rendering
        app.preview = PreviewState::Ready(Box::new(PreviewContent::Archive(ArchivePreview {
            format: "ZIP".to_string(),
            total_entries: 1,
            entries: vec![ArchiveItem {
                name: "inside.txt".to_string(),
                size: Some(42),
                is_dir: false,
            }],
            truncated: false,
        })));
        terminal.draw(|f| draw(f, &mut app)).unwrap();

        // Audio preview rendering
        app.preview = PreviewState::Ready(Box::new(PreviewContent::Audio {
            protocol: None,
            meta: AudioMeta {
                title: Some("Track 1".to_string()),
                artist: Some("Artist".to_string()),
                ..Default::default()
            },
            hint: None,
        }));
        terminal.draw(|f| draw(f, &mut app)).unwrap();

        // Filter bar + Fuzzy modal + Help modal
        app.mode = InputMode::Filter(PromptState::new("hel"));
        terminal.draw(|f| draw(f, &mut app)).unwrap();

        app.mode = InputMode::FuzzyFind(Box::new(FuzzyState::new(
            1,
            Arc::new(AtomicBool::new(false)),
        )));
        terminal.draw(|f| draw(f, &mut app)).unwrap();

        app.mode = InputMode::ConfirmDrop(vec![dir.path().join("hello.rs")]);
        terminal.draw(|f| draw(f, &mut app)).unwrap();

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
