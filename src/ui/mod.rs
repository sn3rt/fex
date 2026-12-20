use std::sync::atomic::Ordering;

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, List, ListItem, Paragraph, Wrap};
use ratatui_image::{Image, Resize, StatefulImage};
use unicode_width::UnicodeWidthStr;

use crate::app::{App, FuzzyState, InputMode, PreviewState, SshPickerEntry, SshPickerState};
use crate::config::lua_runtime::{BarContext, BarEvaluator};
use crate::config::{
    BarItem, BarPosition, BarSlot, BarWidget, BorderStyle, IconConfig, ListColumn, PaneKind,
    StyledSegment, ThemeConfig, TitleAlignment, UiConfig,
};
use crate::fs_entry::{
    FileEntry, FileKind, abbreviate_home, format_permissions, format_size, format_time,
};
use crate::preview::PreviewContent;
use crate::preview::media::format_duration;
use crate::preview::video_player::{KittyVideoWidget, VideoFrameContent, pack_size};
use crate::prompt::PromptState;

pub fn draw(frame: &mut Frame, app: &mut App, bar_eval: Option<&BarEvaluator>) -> Option<String> {
    if let Some(bg) = app.config.theme.bg {
        let bg_block = Block::default().style(Style::default().bg(bg).fg(app.config.theme.fg));
        frame.render_widget(bg_block, frame.area());
    }

    let outer = apply_padding(
        frame.area(),
        app.config.ui.padding_x,
        app.config.ui.padding_y,
    );
    if outer.width == 0 || outer.height == 0 {
        return None;
    }

    let filter_active = matches!(app.mode, InputMode::Filter(_));
    let mut top_bars: Vec<bool> = Vec::new(); // true = header, false = status
    let mut bottom_bars: Vec<bool> = Vec::new();

    if app.config.header.show {
        match app.config.header.position {
            BarPosition::Top => top_bars.push(true),
            BarPosition::Bottom => bottom_bars.push(true),
        }
    }
    if app.config.status.show {
        match app.config.status.position {
            BarPosition::Top => top_bars.push(false),
            BarPosition::Bottom => bottom_bars.push(false),
        }
    }

    let extra_filter_row = filter_active && bottom_bars.is_empty();
    let bottom_rows = bottom_bars.len() + usize::from(extra_filter_row);

    let mut v_constraints: Vec<Constraint> = Vec::with_capacity(top_bars.len() + 1 + bottom_rows);
    for _ in 0..top_bars.len() {
        v_constraints.push(Constraint::Length(1));
    }
    v_constraints.push(Constraint::Min(3));
    for _ in 0..bottom_rows {
        v_constraints.push(Constraint::Length(1));
    }

    let v_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(v_constraints)
        .split(outer);

    let mut bar_error: Option<String> = None;

    for (idx, &is_header) in top_bars.iter().enumerate() {
        render_configured_bar(
            frame,
            v_chunks[idx],
            is_header,
            app,
            bar_eval,
            &mut bar_error,
        );
    }

    let panes_area = v_chunks[top_bars.len()];
    render_panes(frame, panes_area, app);

    let bottom_start = top_bars.len() + 1;
    if extra_filter_row {
        if let InputMode::Filter(ref prompt) = app.mode {
            render_filter_bar(
                frame,
                v_chunks[bottom_start],
                prompt,
                app.entries.len(),
                app.all_entries.len(),
                &app.config.theme,
            );
        }
    } else {
        for (idx, &is_header) in bottom_bars.iter().enumerate() {
            let is_last = idx + 1 == bottom_bars.len();
            if is_last && let InputMode::Filter(ref prompt) = app.mode {
                render_filter_bar(
                    frame,
                    v_chunks[bottom_start + idx],
                    prompt,
                    app.entries.len(),
                    app.all_entries.len(),
                    &app.config.theme,
                );
            } else {
                render_configured_bar(
                    frame,
                    v_chunks[bottom_start + idx],
                    is_header,
                    app,
                    bar_eval,
                    &mut bar_error,
                );
            }
        }
    }

    let theme = app.config.theme.clone();
    let modal_border = modal_border_type(app.config.ui.effective_modal_borders());
    match &app.mode {
        InputMode::Normal | InputMode::Filter(_) => {}
        InputMode::ConfirmDelete {
            targets,
            allow_trash,
        } => render_confirm_delete(frame, targets, *allow_trash, &theme, modal_border),
        InputMode::ConfirmDrop(sources) => {
            render_confirm_drop(frame, sources, &app.cwd, &theme, modal_border)
        }
        InputMode::Prompt { kind, prompt } => {
            render_prompt(frame, kind.title(), prompt, &theme, modal_border)
        }
        InputMode::FuzzyFind(state) => render_fuzzy_modal(frame, state, &theme, modal_border),
        InputMode::SshConnect(state) => render_ssh_modal(frame, state, &theme, modal_border),
        InputMode::Help => render_help_modal(frame, &theme, modal_border),
    }

    bar_error
}

fn apply_padding(area: Rect, px: u16, py: u16) -> Rect {
    let x = area.x.saturating_add(px);
    let y = area.y.saturating_add(py);
    let width = area.width.saturating_sub(px.saturating_mul(2));
    let height = area.height.saturating_sub(py.saturating_mul(2));
    Rect::new(x, y, width, height)
}

fn modal_border_type(style: BorderStyle) -> BorderType {
    match style {
        BorderStyle::Plain => BorderType::Plain,
        BorderStyle::Thick => BorderType::Thick,
        BorderStyle::Double => BorderType::Double,
        BorderStyle::Rounded | BorderStyle::Sides | BorderStyle::None => BorderType::Rounded,
    }
}

fn make_pane_block<'a>(
    title: String,
    ui: &UiConfig,
    theme: &ThemeConfig,
    pane_idx: usize,
    area_width: u16,
) -> Block<'a> {
    let (borders, border_type) = match ui.borders {
        BorderStyle::Rounded => (Borders::ALL, BorderType::Rounded),
        BorderStyle::Plain => (Borders::ALL, BorderType::Plain),
        BorderStyle::Thick => (Borders::ALL, BorderType::Thick),
        BorderStyle::Double => (Borders::ALL, BorderType::Double),
        BorderStyle::Sides => {
            if pane_idx > 0 {
                (Borders::LEFT, BorderType::Plain)
            } else {
                (Borders::NONE, BorderType::Plain)
            }
        }
        BorderStyle::None => (Borders::NONE, BorderType::Plain),
    };

    let mut block = Block::default()
        .borders(borders)
        .border_type(border_type)
        .border_style(Style::default().fg(theme.border));

    if borders.contains(Borders::TOP) && ui.titles != TitleAlignment::Hidden {
        let fitted = truncate_right(&title, area_width.saturating_sub(2) as usize);
        let line = match ui.titles {
            TitleAlignment::Left => Line::from(fitted).left_aligned(),
            TitleAlignment::Center => Line::from(fitted).centered(),
            TitleAlignment::Right => Line::from(fitted).right_aligned(),
            TitleAlignment::Hidden => unreachable!(),
        };
        block = block.title(line);
    }

    block
}

fn render_panes(frame: &mut Frame, area: Rect, app: &mut App) {
    app.list_area = Rect::default();
    app.preview_area = Rect::default();

    let panes = app.config.ui.panes.clone();
    if panes.is_empty() || area.width == 0 || area.height == 0 {
        return;
    }

    let ratios = app.config.ui.effective_pane_ratios(app.config.pane_ratio);
    let gap = app.config.ui.pane_gap;

    let mut constraints: Vec<Constraint> = Vec::with_capacity(panes.len() * 2);
    let mut pane_chunk_indices: Vec<usize> = Vec::with_capacity(panes.len());
    for (i, &pct) in ratios.iter().enumerate() {
        if i > 0 && gap > 0 {
            constraints.push(Constraint::Length(gap));
        }
        pane_chunk_indices.push(constraints.len());
        constraints.push(Constraint::Percentage(pct));
    }

    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints(constraints)
        .split(area);

    for (pane_idx, (kind, chunk_idx)) in panes.into_iter().zip(pane_chunk_indices).enumerate() {
        let pane_area = chunks[chunk_idx];
        match kind {
            PaneKind::Parent => render_parent_list(frame, pane_area, app, pane_idx),
            PaneKind::List => {
                app.list_area = pane_area;
                render_file_list(frame, pane_area, app, pane_idx);
            }
            PaneKind::Preview => {
                app.preview_area = pane_area;
                render_preview(frame, pane_area, app, pane_idx);
            }
        }
    }
}

fn render_parent_list(frame: &mut Frame, area: Rect, app: &mut App, pane_idx: usize) {
    let parent_title = app
        .cwd
        .parent()
        .and_then(|p| p.file_name())
        .map(|n| format!(" {}/ ", n.to_string_lossy()))
        .unwrap_or_else(|| " / ".to_string());
    let block = make_pane_block(
        parent_title,
        &app.config.ui,
        &app.config.theme,
        pane_idx,
        area.width,
    );
    let inner = block.inner(area);
    let inner_width = inner.width as usize;

    if app.parent_entries.is_empty() {
        let empty = Paragraph::new(" (root)")
            .style(Style::default().fg(app.config.theme.muted))
            .block(block);
        frame.render_widget(empty, area);
        return;
    }

    let icons = &app.config.ui.icons;
    let theme = &app.config.theme;
    let items: Vec<ListItem> = app
        .parent_entries
        .iter()
        .map(|entry| {
            let (glyph, name_style) = entry_style(entry, icons, theme);
            let budget = inner_width.saturating_sub(1 + glyph.width() + 1).max(2);
            let fitted = truncate_right(&entry.name, budget);
            ListItem::new(Line::from(vec![
                Span::raw(" "),
                Span::styled(glyph, name_style),
                Span::styled(fitted, name_style),
            ]))
        })
        .collect();

    let list = List::new(items).block(block).highlight_style(
        Style::default()
            .bg(app.config.theme.selected_bg)
            .add_modifier(Modifier::BOLD),
    );
    frame.render_stateful_widget(list, area, &mut app.parent_list_state);
}

fn render_configured_bar(
    frame: &mut Frame,
    area: Rect,
    is_header: bool,
    app: &App,
    bar_eval: Option<&BarEvaluator>,
    bar_error: &mut Option<String>,
) {
    let bar = if is_header {
        &app.config.header
    } else {
        &app.config.status
    };

    let is_stock_default = bar.bg.is_none()
        && bar.fg.is_none()
        && bar.left == BarSlot::Default
        && bar.center == BarSlot::Empty
        && bar.right == BarSlot::Default;

    if is_stock_default {
        if is_header {
            render_header(frame, area, app);
        } else {
            render_status_bar(frame, area, app);
        }
        return;
    }

    let bar_bg = bar
        .bg
        .map(|c| c.resolve(&app.config.theme))
        .unwrap_or(app.config.theme.header_bg);
    let bar_fg = bar
        .fg
        .map(|c| c.resolve(&app.config.theme))
        .unwrap_or(app.config.theme.fg);
    let base_style = Style::default().bg(bar_bg).fg(bar_fg);

    let ctx = BarContext {
        cwd: &app.cwd,
        cwd_short: app.display_cwd(),
        remote_host: app.remote.as_ref().map(|s| s.target.host.as_str()),
        remote_target: app.remote.as_ref().map(|s| s.display_label()),
        filter: app.filter.as_deref(),
        show_hidden: app.show_hidden,
        sort_label: app.sort_mode.label(),
        count: app.entries.len(),
        total_count: app.all_entries.len(),
        index: app.selected_index(),
        marked_count: app.marked.len(),
        busy: app.op_in_progress,
        clipboard_mode: app
            .clipboard
            .as_ref()
            .filter(|c| !c.is_empty())
            .map(|c| if c.is_cut() { "cut" } else { "copy" }),
        clipboard_count: app.clipboard.as_ref().map(|c| c.len()).unwrap_or(0),
        status_text: app.status.as_ref().map(|s| s.text.as_str()),
        status_is_error: app.status.as_ref().is_some_and(|s| s.is_error),
        selected: app.selected_entry(),
        theme: &app.config.theme,
    };

    let left_spans = resolve_bar_slot(
        &bar.left,
        is_header,
        BarSide::Left,
        &bar.separator,
        app,
        &ctx,
        bar_eval,
        bar_error,
    );
    let center_spans = resolve_bar_slot(
        &bar.center,
        is_header,
        BarSide::Center,
        &bar.separator,
        app,
        &ctx,
        bar_eval,
        bar_error,
    );
    let right_spans = resolve_bar_slot(
        &bar.right,
        is_header,
        BarSide::Right,
        &bar.separator,
        app,
        &ctx,
        bar_eval,
        bar_error,
    );

    let line = compose_bar_line(area.width as usize, left_spans, center_spans, right_spans);
    let widget = Paragraph::new(line).style(base_style);
    frame.render_widget(widget, area);
}

#[derive(Clone, Copy)]
enum BarSide {
    Left,
    Center,
    Right,
}

#[allow(clippy::too_many_arguments)]
fn resolve_bar_slot<'a>(
    slot: &BarSlot,
    is_header: bool,
    side: BarSide,
    separator: &str,
    app: &App,
    ctx: &BarContext<'_>,
    bar_eval: Option<&BarEvaluator>,
    bar_error: &mut Option<String>,
) -> Vec<Span<'a>> {
    match slot {
        BarSlot::Empty => Vec::new(),
        BarSlot::Default => default_slot_spans(is_header, side, app),
        BarSlot::Items(items) => {
            let mut groups: Vec<Vec<Span<'a>>> = Vec::new();
            for item in items {
                let g = match item {
                    BarItem::Widget(w) => render_bar_widget(*w, app),
                    BarItem::Segment(seg) => vec![styled_segment_to_span(seg, &app.config.theme)],
                };
                if !g.is_empty() {
                    groups.push(g);
                }
            }
            join_span_groups(groups, separator)
        }
        BarSlot::LuaFn(slot_id) => {
            if let Some(eval) = bar_eval {
                match eval.eval_slot(*slot_id, ctx) {
                    Ok(segs) => segs
                        .iter()
                        .map(|s| styled_segment_to_span(s, &app.config.theme))
                        .collect(),
                    Err(err) => {
                        if bar_error.is_none() {
                            *bar_error = Some(err);
                        }
                        default_slot_spans(is_header, side, app)
                    }
                }
            } else {
                default_slot_spans(is_header, side, app)
            }
        }
    }
}

fn default_slot_spans<'a>(is_header: bool, side: BarSide, app: &App) -> Vec<Span<'a>> {
    match (is_header, side) {
        (true, BarSide::Left) => render_bar_widget(BarWidget::Cwd, app),
        (true, BarSide::Right) => {
            let widgets = [
                BarWidget::Filter,
                BarWidget::Clipboard,
                BarWidget::Hidden,
                BarWidget::Sort,
            ];
            let mut groups = Vec::new();
            for w in widgets {
                let g = render_bar_widget(w, app);
                if !g.is_empty() {
                    groups.push(g);
                }
            }
            join_span_groups(groups, " ")
        }
        (false, BarSide::Left) => {
            let status = render_bar_widget(BarWidget::Status, app);
            if !status.is_empty() {
                status
            } else if app.selected_entry().is_some() {
                let mut groups = Vec::new();
                for w in [BarWidget::Perms, BarWidget::Size, BarWidget::Mtime] {
                    let g = render_bar_widget(w, app);
                    if !g.is_empty() {
                        groups.push(g);
                    }
                }
                join_span_groups(groups, "  ")
            } else {
                vec![Span::styled(
                    " Empty",
                    Style::default().fg(app.config.theme.muted),
                )]
            }
        }
        (false, BarSide::Right) => {
            let mut groups = Vec::new();
            for w in [BarWidget::Marked, BarWidget::Index, BarWidget::Hints] {
                let g = render_bar_widget(w, app);
                if !g.is_empty() {
                    groups.push(g);
                }
            }
            join_span_groups(groups, "  ")
        }
        (_, BarSide::Center) => Vec::new(),
    }
}

fn render_bar_widget<'a>(widget: BarWidget, app: &App) -> Vec<Span<'a>> {
    let theme = &app.config.theme;
    match widget {
        BarWidget::Cwd => vec![Span::styled(
            app.display_cwd(),
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        )],
        BarWidget::CwdFull => vec![Span::styled(
            match &app.remote {
                Some(sess) => format!("{}:{}", sess.display_label(), app.cwd.display()),
                None => app.cwd.to_string_lossy().into_owned(),
            },
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        )],
        BarWidget::Remote => match &app.remote {
            Some(sess) => vec![Span::styled(
                format!("[ssh: {}]", sess.display_label()),
                Style::default()
                    .fg(theme.warning)
                    .add_modifier(Modifier::BOLD),
            )],
            None => Vec::new(),
        },
        BarWidget::Filter => match app.filter {
            Some(ref q) => vec![Span::styled(
                format!("[filter: {q}]"),
                Style::default()
                    .fg(Color::LightMagenta)
                    .add_modifier(Modifier::BOLD),
            )],
            None => Vec::new(),
        },
        BarWidget::Clipboard => match app.clipboard {
            Some(ref clip) if !clip.is_empty() => {
                let (label, color) = if clip.is_cut() {
                    (format!("[cut: {}]", clip.len()), theme.warning)
                } else {
                    (format!("[copy: {}]", clip.len()), theme.success)
                };
                vec![Span::styled(
                    label,
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                )]
            }
            _ => Vec::new(),
        },
        BarWidget::Hidden => {
            if app.show_hidden {
                vec![Span::styled("[hidden]", Style::default().fg(theme.muted))]
            } else {
                Vec::new()
            }
        }
        BarWidget::Sort => vec![Span::styled(
            format!("[sort: {}]", app.sort_mode.label()),
            Style::default().fg(theme.accent),
        )],
        BarWidget::Status => {
            if app.op_in_progress {
                vec![Span::styled(
                    "Working...",
                    Style::default()
                        .fg(theme.warning)
                        .add_modifier(Modifier::BOLD),
                )]
            } else if let Some(ref status) = app.status {
                let color = if status.is_error {
                    theme.error
                } else {
                    theme.success
                };
                vec![Span::styled(
                    status.text.clone(),
                    Style::default().fg(color),
                )]
            } else {
                Vec::new()
            }
        }
        BarWidget::Perms => app
            .selected_entry()
            .map(|e| {
                vec![Span::styled(
                    format_permissions(e.mode, e.is_dir, e.is_symlink),
                    Style::default().fg(theme.fg),
                )]
            })
            .unwrap_or_default(),
        BarWidget::Size => app
            .selected_entry()
            .map(|e| {
                vec![Span::styled(
                    e.display_size(),
                    Style::default().fg(theme.fg),
                )]
            })
            .unwrap_or_default(),
        BarWidget::Mtime => app
            .selected_entry()
            .map(|e| {
                vec![Span::styled(
                    format_time(e.modified),
                    Style::default().fg(theme.muted),
                )]
            })
            .unwrap_or_default(),
        BarWidget::Marked => {
            if app.marked.is_empty() {
                Vec::new()
            } else {
                vec![Span::styled(
                    format!("[{} marked]", app.marked.len()),
                    Style::default()
                        .fg(theme.warning)
                        .add_modifier(Modifier::BOLD),
                )]
            }
        }
        BarWidget::Index => {
            let label = match app.selected_index() {
                Some(i) => format!("{}/{}", i + 1, app.entries.len()),
                None => "0/0".to_string(),
            };
            vec![Span::styled(label, Style::default().fg(theme.muted))]
        }
        BarWidget::Count => {
            let label = if app.filter.is_some() {
                format!("{}/{}", app.entries.len(), app.all_entries.len())
            } else {
                format!("{}", app.entries.len())
            };
            vec![Span::styled(label, Style::default().fg(theme.muted))]
        }
        BarWidget::Hints => vec![Span::styled(
            "/ filter  ? help  q quit",
            Style::default().fg(theme.muted),
        )],
        BarWidget::Name => app
            .selected_entry()
            .map(|e| vec![Span::styled(e.name.clone(), Style::default().fg(theme.fg))])
            .unwrap_or_default(),
        BarWidget::Kind => app
            .selected_entry()
            .map(|e| {
                vec![Span::styled(
                    e.kind.label().to_string(),
                    Style::default().fg(theme.muted),
                )]
            })
            .unwrap_or_default(),
        BarWidget::SymlinkTarget => app
            .selected_entry()
            .and_then(|e| e.symlink_target.as_ref())
            .map(|t| {
                vec![Span::styled(
                    format!("-> {}", t.display()),
                    Style::default().fg(theme.symlink),
                )]
            })
            .unwrap_or_default(),
        BarWidget::Space => vec![Span::raw(" ")],
    }
}

fn styled_segment_to_span<'a>(seg: &StyledSegment, theme: &ThemeConfig) -> Span<'a> {
    let mut style = Style::default();
    if let Some(fg) = seg.fg {
        style = style.fg(fg.resolve(theme));
    }
    if let Some(bg) = seg.bg {
        style = style.bg(bg.resolve(theme));
    }
    if seg.bold {
        style = style.add_modifier(Modifier::BOLD);
    }
    if seg.italic {
        style = style.add_modifier(Modifier::ITALIC);
    }
    if seg.dim {
        style = style.add_modifier(Modifier::DIM);
    }
    Span::styled(seg.text.clone(), style)
}

fn join_span_groups<'a>(groups: Vec<Vec<Span<'a>>>, separator: &str) -> Vec<Span<'a>> {
    let mut out = Vec::new();
    for (i, group) in groups.into_iter().enumerate() {
        if i > 0 && !separator.is_empty() {
            out.push(Span::raw(separator.to_string()));
        }
        out.extend(group);
    }
    out
}

fn spans_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|s| s.content.width()).sum()
}

fn clip_spans<'a>(spans: Vec<Span<'a>>, max_width: usize) -> Vec<Span<'a>> {
    let mut out = Vec::new();
    let mut used = 0usize;
    for span in spans {
        if used >= max_width {
            break;
        }
        let w = span.content.width();
        if used + w <= max_width {
            used += w;
            out.push(span);
        } else {
            let rem = max_width - used;
            if rem > 0 {
                let clipped = truncate_right(&span.content, rem);
                out.push(Span::styled(clipped, span.style));
            }
            break;
        }
    }
    out
}

fn compose_bar_line<'a>(
    total_width: usize,
    left: Vec<Span<'a>>,
    center: Vec<Span<'a>>,
    right: Vec<Span<'a>>,
) -> Line<'a> {
    if total_width == 0 {
        return Line::default();
    }

    let right_clipped = clip_spans(right, total_width);
    let right_w = spans_width(&right_clipped);

    if center.is_empty() {
        let left_budget = total_width.saturating_sub(right_w);
        let left_clipped = clip_spans(left, left_budget);
        let left_w = spans_width(&left_clipped);
        let pad = total_width.saturating_sub(left_w + right_w);
        let mut spans = left_clipped;
        if pad > 0 {
            spans.push(Span::raw(" ".repeat(pad)));
        }
        spans.extend(right_clipped);
        return Line::from(spans);
    }

    let center_budget = total_width.saturating_sub(right_w);
    let center_clipped = clip_spans(center, center_budget);
    let center_w = spans_width(&center_clipped);
    let center_start = total_width
        .saturating_sub(center_w)
        .saturating_div(2)
        .min(total_width.saturating_sub(center_w + right_w));

    let left_clipped = clip_spans(left, center_start);
    let left_w = spans_width(&left_clipped);
    let pad_left = center_start.saturating_sub(left_w);
    let pad_right = total_width.saturating_sub(left_w + pad_left + center_w + right_w);

    let mut spans = left_clipped;
    if pad_left > 0 {
        spans.push(Span::raw(" ".repeat(pad_left)));
    }
    spans.extend(center_clipped);
    if pad_right > 0 {
        spans.push(Span::raw(" ".repeat(pad_right)));
    }
    spans.extend(right_clipped);
    Line::from(spans)
}

fn render_header(frame: &mut Frame, area: Rect, app: &App) {
    let cwd_str = app.display_cwd();
    let mut right_parts: Vec<Span> = Vec::new();

    if let Some(ref sess) = app.remote {
        right_parts.push(Span::styled(
            format!(" [ssh: {}]", sess.display_label()),
            Style::default()
                .fg(app.config.theme.warning)
                .add_modifier(Modifier::BOLD),
        ));
    }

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

fn render_file_list(frame: &mut Frame, area: Rect, app: &mut App, pane_idx: usize) {
    let title = if app.filter.is_some() {
        format!(" Files ({}/{}) ", app.entries.len(), app.all_entries.len())
    } else {
        format!(" Files ({}) ", app.entries.len())
    };
    let block = make_pane_block(
        title,
        &app.config.ui,
        &app.config.theme,
        pane_idx,
        area.width,
    );

    let inner_width = block.inner(area).width as usize;

    if app.entries.is_empty() {
        let msg = if app.remote_loading {
            " Loading remote directory..."
        } else if app.filter.is_some() {
            " (no matching files — press Esc to clear filter)"
        } else {
            " (empty directory)"
        };
        let empty = Paragraph::new(msg)
            .style(Style::default().fg(app.config.theme.muted))
            .block(block);
        frame.render_widget(empty, area);
        return;
    }

    let selected_idx = app.list_state.selected();
    let list_cfg = &app.config.ui.list;
    let icons = &app.config.ui.icons;
    let theme = &app.config.theme;
    let cursor_str = list_cfg.cursor.as_str();
    let cursor_w = cursor_str.width();
    let name_pos = list_cfg.columns.iter().position(|c| *c == ListColumn::Name);

    let items: Vec<ListItem> = app
        .entries
        .iter()
        .enumerate()
        .map(|(row_idx, entry)| {
            let is_selected = selected_idx == Some(row_idx);
            let is_marked = app.marked.contains(&entry.path);
            let (glyph, name_style) = entry_style(entry, icons, theme);

            let display_name = if entry.is_symlink && list_cfg.show_symlink_target {
                match &entry.symlink_target {
                    Some(target) => format!("{} -> {}", entry.name, target.display()),
                    None => entry.name.clone(),
                }
            } else {
                entry.name.clone()
            };

            let build_col = |col: ListColumn| -> Span<'static> {
                match col {
                    ListColumn::Mark => match &app.clipboard {
                        Some(clip)
                            if clip.contains_in_scope(&entry.path, app.current_remote_id()) =>
                        {
                            if clip.is_cut() {
                                Span::styled("X ", Style::default().fg(theme.warning))
                            } else {
                                Span::styled("C ", Style::default().fg(theme.success))
                            }
                        }
                        _ if is_marked => Span::styled(
                            "* ",
                            Style::default()
                                .fg(Color::LightYellow)
                                .add_modifier(Modifier::BOLD),
                        ),
                        _ => Span::raw("  "),
                    },
                    ListColumn::Icon => Span::styled(glyph.to_string(), name_style),
                    ListColumn::Size => {
                        let size_style = if entry.dir_size.is_some_and(|d| d.partial) {
                            Style::default().fg(theme.warning)
                        } else {
                            Style::default().fg(theme.muted)
                        };
                        Span::styled(entry.display_size(), size_style)
                    }
                    ListColumn::Perms => Span::styled(
                        format_permissions(entry.mode, entry.is_dir, entry.is_symlink),
                        Style::default().fg(theme.muted),
                    ),
                    ListColumn::Mtime => Span::styled(
                        format_time(entry.modified),
                        Style::default().fg(theme.muted),
                    ),
                    ListColumn::Name => Span::styled(display_name.clone(), name_style),
                }
            };

            let mut left_spans: Vec<Span<'static>> = Vec::new();
            let mut right_spans: Vec<Span<'static>> = Vec::new();

            if cursor_w > 0 {
                if is_selected {
                    left_spans.push(Span::styled(
                        cursor_str.to_string(),
                        Style::default()
                            .fg(theme.accent)
                            .add_modifier(Modifier::BOLD),
                    ));
                } else {
                    left_spans.push(Span::raw(" ".repeat(cursor_w)));
                }
            }

            match name_pos {
                Some(idx) => {
                    for &col in &list_cfg.columns[..idx] {
                        left_spans.push(build_col(col));
                        if matches!(
                            col,
                            ListColumn::Size | ListColumn::Perms | ListColumn::Mtime
                        ) {
                            left_spans.push(Span::raw("  "));
                        }
                    }
                    for (ri, &col) in list_cfg.columns[idx + 1..].iter().enumerate() {
                        if ri > 0 {
                            right_spans.push(Span::raw("  "));
                        }
                        right_spans.push(build_col(col));
                    }
                    if !right_spans.is_empty() {
                        right_spans.push(Span::raw(" "));
                    }

                    let left_w = spans_width(&left_spans);
                    let right_w = spans_width(&right_spans);
                    let gap_reserve = if right_w > 0 { 2 } else { 1 };
                    let name_budget = inner_width
                        .saturating_sub(left_w + right_w + gap_reserve)
                        .max(4);
                    let fitted_name = truncate_right(&display_name, name_budget);
                    let filler = inner_width.saturating_sub(left_w + fitted_name.width() + right_w);

                    let mut line_spans = left_spans;
                    line_spans.push(Span::styled(fitted_name, name_style));
                    if right_w > 0 && filler > 0 {
                        line_spans.push(Span::raw(" ".repeat(filler)));
                    }
                    line_spans.extend(right_spans);
                    ListItem::new(Line::from(line_spans))
                }
                None => {
                    for (ci, &col) in list_cfg.columns.iter().enumerate() {
                        if ci > 0 {
                            left_spans.push(Span::raw(" "));
                        }
                        left_spans.push(build_col(col));
                    }
                    ListItem::new(Line::from(clip_spans(left_spans, inner_width)))
                }
            }
        })
        .collect();

    let list = List::new(items).block(block).highlight_style(
        Style::default()
            .bg(app.config.theme.selected_bg)
            .add_modifier(Modifier::BOLD),
    );

    frame.render_stateful_widget(list, area, &mut app.list_state);
}

fn render_live_video_frame(frame: &mut Frame, live: &VideoFrameContent, area: Rect) {
    match live {
        VideoFrameContent::KittyDirect(kitty) => {
            frame.render_widget(KittyVideoWidget::new(kitty.cell_size), area);
        }
        VideoFrameContent::Protocol(proto) => {
            frame.render_widget(Image::new(proto), area);
        }
    }
}

fn render_preview(frame: &mut Frame, area: Rect, app: &mut App, pane_idx: usize) {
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

    let block = make_pane_block(
        title,
        &app.config.ui,
        &app.config.theme,
        pane_idx,
        area.width,
    );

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
                render_live_video_frame(frame, live, chunks[0]);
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
                            let (glyph, style) =
                                entry_style(e, &app.config.ui.icons, &app.config.theme);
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
                        render_live_video_frame(frame, live, chunks[0]);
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
    border_type: BorderType,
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
        .border_type(border_type)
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
    border_type: BorderType,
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
        .border_type(border_type)
        .border_style(Style::default().fg(theme.accent))
        .style(Style::default().bg(theme.modal_bg).fg(theme.fg));

    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn render_prompt(
    frame: &mut Frame,
    title: &str,
    prompt: &PromptState,
    theme: &ThemeConfig,
    border_type: BorderType,
) {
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
        .border_type(border_type)
        .border_style(Style::default().fg(theme.accent))
        .style(Style::default().bg(theme.modal_bg).fg(theme.fg));

    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn render_fuzzy_modal(
    frame: &mut Frame,
    state: &FuzzyState,
    theme: &ThemeConfig,
    border_type: BorderType,
) {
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
        .border_type(border_type)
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

fn render_ssh_modal(
    frame: &mut Frame,
    state: &SshPickerState,
    theme: &ThemeConfig,
    border_type: BorderType,
) {
    let area = centered_rect(68, 62, frame.area());
    frame.render_widget(Clear, area);

    let title = match &state.connected_label {
        Some(label) => format!(" SSH Remote (connected: {label}) "),
        None => " SSH Remote — Connect ".to_string(),
    };
    let outer_block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_type(border_type)
        .border_style(Style::default().fg(theme.accent))
        .style(Style::default().bg(theme.modal_bg).fg(theme.fg));

    let inner = outer_block.inner(area);
    frame.render_widget(outer_block, area);

    if inner.height < 4 {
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
    let placeholder = if state.prompt.as_str().is_empty() {
        "user@host[:/path] or filter ~/.ssh/config"
    } else {
        ""
    };
    let query_line = Paragraph::new(Line::from(vec![
        Span::styled(
            " ssh:// ",
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(before.to_string(), Style::default().fg(theme.fg)),
        Span::styled("▏", Style::default().fg(theme.accent)),
        Span::styled(after.to_string(), Style::default().fg(theme.fg)),
        Span::styled(placeholder, Style::default().fg(theme.muted)),
    ]));
    frame.render_widget(query_line, chunks[0]);

    let list_height = chunks[1].height as usize;
    if state.items.is_empty() {
        let msg = if state.prompt.as_str().trim().is_empty() {
            " Type user@host (or host alias) and press Enter to connect"
        } else {
            " Press Enter to connect to typed target"
        };
        frame.render_widget(
            Paragraph::new(msg).style(Style::default().fg(theme.muted)),
            chunks[1],
        );
    } else {
        let scroll_offset = state.selected.saturating_sub(list_height.saturating_sub(1));
        let items: Vec<ListItem> = state
            .items
            .iter()
            .enumerate()
            .skip(scroll_offset)
            .take(list_height)
            .map(|(idx, entry)| {
                let is_sel = idx == state.selected;
                let (label, base_color) = match entry {
                    SshPickerEntry::Disconnect(host) => (
                        format!("Disconnect from {host} (return to local)"),
                        theme.warning,
                    ),
                    SshPickerEntry::Host(host) => (host.clone(), theme.fg),
                };
                let style = if is_sel {
                    Style::default()
                        .fg(base_color)
                        .bg(theme.selected_bg)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(base_color)
                };
                let marker = if is_sel { " ▸ " } else { "   " };
                ListItem::new(Line::from(Span::styled(format!("{marker}{label}"), style)))
            })
            .collect();
        frame.render_widget(List::new(items), chunks[1]);
    }

    let footer = Paragraph::new(Span::styled(
        " [Enter] Connect / Disconnect   [Up/Down] Select   [Esc] Close",
        Style::default().fg(theme.muted),
    ));
    frame.render_widget(footer, chunks[2]);
}

fn render_help_modal(frame: &mut Frame, theme: &ThemeConfig, border_type: BorderType) {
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
        ("S", "Connect / disconnect SSH remote host"),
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
        .border_type(border_type)
        .border_style(Style::default().fg(theme.accent))
        .style(Style::default().bg(theme.modal_bg).fg(theme.fg));

    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn entry_style<'a>(
    entry: &FileEntry,
    icons: &'a IconConfig,
    theme: &ThemeConfig,
) -> (&'a str, Style) {
    if entry.is_symlink {
        return (icons.symlink.as_str(), Style::default().fg(theme.symlink));
    }
    match entry.kind {
        FileKind::Directory => (
            icons.dir.as_str(),
            Style::default().fg(theme.dir).add_modifier(Modifier::BOLD),
        ),
        FileKind::Image => (icons.image.as_str(), Style::default().fg(theme.image)),
        FileKind::Video => (icons.video.as_str(), Style::default().fg(theme.video)),
        FileKind::Audio => (icons.audio.as_str(), Style::default().fg(theme.audio)),
        FileKind::Archive => (icons.archive.as_str(), Style::default().fg(theme.archive)),
        FileKind::Pdf => (icons.pdf.as_str(), Style::default().fg(theme.pdf)),
        FileKind::Binary => (icons.binary.as_str(), Style::default().fg(theme.muted)),
        FileKind::Text => {
            if entry.is_executable() {
                (
                    icons.executable.as_str(),
                    Style::default().fg(theme.executable),
                )
            } else {
                (icons.file.as_str(), Style::default().fg(theme.fg))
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

        terminal
            .draw(|f| {
                draw(f, &mut app, None);
            })
            .unwrap();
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
        terminal
            .draw(|f| {
                draw(f, &mut app, None);
            })
            .unwrap();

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
        terminal
            .draw(|f| {
                draw(f, &mut app, None);
            })
            .unwrap();

        // Filter bar + Fuzzy modal + Help modal
        app.mode = InputMode::Filter(PromptState::new("hel"));
        terminal
            .draw(|f| {
                draw(f, &mut app, None);
            })
            .unwrap();

        app.mode = InputMode::FuzzyFind(Box::new(FuzzyState::new(
            1,
            Arc::new(AtomicBool::new(false)),
        )));
        terminal
            .draw(|f| {
                draw(f, &mut app, None);
            })
            .unwrap();

        app.mode = InputMode::ConfirmDrop(vec![dir.path().join("hello.rs")]);
        terminal
            .draw(|f| {
                draw(f, &mut app, None);
            })
            .unwrap();

        app.mode = InputMode::SshConnect(Box::new(SshPickerState::new(
            vec!["prod".to_string(), "staging".to_string()],
            None,
        )));
        terminal
            .draw(|f| {
                draw(f, &mut app, None);
            })
            .unwrap();

        app.mode = InputMode::Help;
        terminal
            .draw(|f| {
                draw(f, &mut app, None);
            })
            .unwrap();
        let help_str: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(help_str.contains("fex Keybindings"));
    }

    #[test]
    fn renders_custom_layouts_borders_parent_pane_and_bars_without_panic() {
        let root = TempDir::new().unwrap();
        let child = root.path().join("sub");
        fs::create_dir(&child).unwrap();
        fs::write(child.join("alpha.txt"), "hello").unwrap();
        fs::write(root.path().join("sibling.txt"), "sib").unwrap();

        let mut cfg = crate::config::Config::default();
        cfg.ui.panes = vec![PaneKind::Parent, PaneKind::List, PaneKind::Preview];
        cfg.ui.pane_ratios = Some(vec![20, 35, 45]);
        cfg.ui.pane_gap = 1;
        cfg.ui.padding_x = 1;
        cfg.ui.borders = BorderStyle::Sides;
        cfg.ui.titles = TitleAlignment::Hidden;
        cfg.ui.list.columns = vec![
            ListColumn::Mark,
            ListColumn::Icon,
            ListColumn::Name,
            ListColumn::Perms,
            ListColumn::Size,
        ];
        cfg.ui.list.cursor = "▌ ".to_string();
        cfg.header.show = false;
        cfg.status.left = BarSlot::Items(vec![
            BarItem::Segment(StyledSegment {
                text: " FEX ".to_string(),
                fg: Some(crate::config::ThemeColorRef::Semantic(
                    crate::config::SemanticColor::Bg,
                )),
                bg: Some(crate::config::ThemeColorRef::Semantic(
                    crate::config::SemanticColor::Accent,
                )),
                bold: true,
                italic: false,
                dim: false,
            }),
            BarItem::Widget(BarWidget::Cwd),
        ]);
        cfg.status.center = BarSlot::Items(vec![BarItem::Widget(BarWidget::Sort)]);
        cfg.status.right = BarSlot::Items(vec![BarItem::Widget(BarWidget::Index)]);

        let mut app = App::new(child, cfg).unwrap();
        let mut terminal = Terminal::new(TestBackend::new(110, 30)).unwrap();

        terminal
            .draw(|f| {
                draw(f, &mut app, None);
            })
            .unwrap();
        let buf_str: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(buf_str.contains("sibling.txt"));
        assert!(buf_str.contains("alpha.txt"));
        assert!(buf_str.contains("FEX"));
        assert!(app.list_area.width > 0 && app.preview_area.width > 0);
        assert!(app.list_area.x < app.preview_area.x);

        // Single-pane borderless mode + both bars hidden + live filter fallback row.
        app.config.ui.panes = vec![PaneKind::List];
        app.config.ui.borders = BorderStyle::None;
        app.config.status.show = false;
        app.mode = InputMode::Filter(PromptState::new("alp"));
        terminal
            .draw(|f| {
                draw(f, &mut app, None);
            })
            .unwrap();
        assert!(app.list_area.width > 0);
        assert_eq!(app.preview_area.width, 0);

        // Flipped 2-pane + stacked bars on bottom on narrow terminal.
        app.mode = InputMode::Normal;
        app.config.ui.panes = vec![PaneKind::Preview, PaneKind::List];
        app.config.ui.pane_ratios = Some(vec![50, 50]);
        app.config.header.show = true;
        app.config.header.position = BarPosition::Bottom;
        app.config.status.show = true;
        app.config.status.position = BarPosition::Bottom;
        let mut narrow = Terminal::new(TestBackend::new(40, 12)).unwrap();
        narrow
            .draw(|f| {
                draw(f, &mut app, None);
            })
            .unwrap();
        assert!(app.preview_area.x < app.list_area.x);
    }
}
