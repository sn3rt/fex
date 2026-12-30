use std::sync::Arc;
use std::sync::atomic::Ordering;

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, List, ListItem, Paragraph, Wrap};
use ratatui_image::{Image, Resize, StatefulImage};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::app::{
    App, FuzzyState, InputMode, MainPaneKind, PreviewSelection, PreviewState, ProjectFocus,
    SshPickerEntry, SshPickerState, WorkspaceMode,
};
use crate::config::lua_runtime::{BarContext, BarEvaluator};
use crate::config::{
    BarItem, BarPosition, BarSlot, BarWidget, BorderStyle, IconConfig, LineNumberMode, ListColumn,
    PaneKind, SidebarSide, StyledSegment, ThemeConfig, TitleAlignment, UiConfig,
};
use crate::editor::EditorMode;
use crate::editor::motion::{display_col, ensure_cursor_visible, line_char_len};
use crate::lsp::{DiagSeverity, EditorDiagnostic};
use crate::fs_entry::{
    FileEntry, FileKind, abbreviate_home, format_permissions, format_size, format_time,
};
use crate::ops::{TransferKind, TransferProgress};
use crate::preview::PreviewContent;
use crate::preview::media::format_duration;
use crate::preview::video_player::{KittyVideoWidget, VideoFrameContent, pack_size};
use crate::prompt::PromptState;
use crate::rsync::RsyncModalState;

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
    let editor_prompt_active = app.is_editor_prompt_active();
    let bottom_prompt_active = filter_active || editor_prompt_active;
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

    let extra_prompt_row = bottom_prompt_active && bottom_bars.is_empty();
    let bottom_rows = bottom_bars.len() + usize::from(extra_prompt_row);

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
    if extra_prompt_row {
        if let InputMode::Filter(ref prompt) = app.mode {
            render_filter_bar(
                frame,
                v_chunks[bottom_start],
                prompt,
                app.entries.len(),
                app.all_entries.len(),
                &app.config.theme,
            );
        } else if let EditorMode::Command(ref prompt) = app.editor.mode {
            render_command_bar(frame, v_chunks[bottom_start], prompt, &app.config.theme);
        } else if let EditorMode::Search {
            ref prompt,
            forward,
            ..
        } = app.editor.mode
        {
            render_search_bar(
                frame,
                v_chunks[bottom_start],
                prompt,
                forward,
                app.editor.active_search_match_index(),
                app.editor.search_matches.len(),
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
            } else if is_last
                && editor_prompt_active
                && let EditorMode::Command(ref prompt) = app.editor.mode
            {
                render_command_bar(
                    frame,
                    v_chunks[bottom_start + idx],
                    prompt,
                    &app.config.theme,
                );
            } else if is_last
                && editor_prompt_active
                && let EditorMode::Search {
                    ref prompt,
                    forward,
                    ..
                } = app.editor.mode
            {
                render_search_bar(
                    frame,
                    v_chunks[bottom_start + idx],
                    prompt,
                    forward,
                    app.editor.active_search_match_index(),
                    app.editor.search_matches.len(),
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
    if let Some(ref tr) = app.transfer {
        render_transfer_toast(frame, panes_area, tr, &theme, modal_border);
    }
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
        InputMode::Rsync(state) => render_rsync_modal(frame, state, &theme, modal_border),
        InputMode::Hover { title, content } => {
            render_hover_modal(frame, title, content, &theme, modal_border)
        }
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
    focused: bool,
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

    let border_color = if focused { theme.accent } else { theme.border };
    let mut block = Block::default()
        .borders(borders)
        .border_type(border_type)
        .border_style(Style::default().fg(border_color));

    if borders.contains(Borders::TOP) && ui.titles != TitleAlignment::Hidden {
        let fitted = truncate_right(&title, area_width.saturating_sub(2) as usize);
        let title_style = if focused {
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.fg)
        };
        let span = Span::styled(fitted, title_style);
        let line = match ui.titles {
            TitleAlignment::Left => Line::from(span).left_aligned(),
            TitleAlignment::Center => Line::from(span).centered(),
            TitleAlignment::Right => Line::from(span).right_aligned(),
            TitleAlignment::Hidden => unreachable!(),
        };
        block = block.title(line);
    }

    block
}

fn render_panes(frame: &mut Frame, area: Rect, app: &mut App) {
    app.list_area = Rect::default();
    app.list_inner_area = Rect::default();
    app.parent_inner_area = Rect::default();
    app.preview_area = Rect::default();
    app.preview_inner_area = Rect::default();
    app.editor_area = Rect::default();
    app.editor_text_area = Rect::default();
    app.editor_tab_hits.clear();

    if area.width == 0 || area.height == 0 {
        return;
    }

    if app.workspace == WorkspaceMode::Project {
        render_project_panes(frame, area, app);
        return;
    }

    let panes = app.config.ui.panes.clone();
    if panes.is_empty() {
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
                render_file_list(frame, pane_area, app, pane_idx, false);
            }
            PaneKind::Preview => {
                app.preview_area = pane_area;
                render_preview(frame, pane_area, app, pane_idx, false);
            }
        }
    }
}

fn render_project_panes(frame: &mut Frame, area: Rect, app: &mut App) {
    let sidebar_focused = app.project_focus == ProjectFocus::Sidebar;
    let main_focused = app.project_focus == ProjectFocus::Main;
    let gap = app.config.ui.pane_gap;

    let (sidebar_slot, main_slot) = if app.sidebar_visible {
        let side_pct = app.config.project.sidebar_ratio.clamp(15, 50);
        let main_pct = 100u16.saturating_sub(side_pct);
        let left_is_sidebar = app.config.project.sidebar == SidebarSide::Left;

        let mut constraints = Vec::with_capacity(3);
        let first_pct = if left_is_sidebar { side_pct } else { main_pct };
        let second_pct = if left_is_sidebar { main_pct } else { side_pct };
        constraints.push(Constraint::Percentage(first_pct));
        if gap > 0 {
            constraints.push(Constraint::Length(gap));
        }
        constraints.push(Constraint::Percentage(second_pct));

        let chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints(constraints)
            .split(area);

        let first = chunks[0];
        let second = chunks[chunks.len() - 1];
        if left_is_sidebar {
            (Some((first, 0usize)), (second, 1usize))
        } else {
            (Some((second, 1usize)), (first, 0usize))
        }
    } else {
        (None, (area, 0usize))
    };

    if let Some((side_area, pane_idx)) = sidebar_slot {
        app.list_area = side_area;
        render_file_list(frame, side_area, app, pane_idx, sidebar_focused);
    }

    let (main_area, main_idx) = main_slot;
    match app.main_pane {
        MainPaneKind::Editor => {
            app.editor_area = main_area;
            render_editor_pane(frame, main_area, app, main_idx, main_focused);
        }
        MainPaneKind::Preview => {
            app.preview_area = main_area;
            render_preview(frame, main_area, app, main_idx, main_focused);
        }
    }
}

fn render_editor_pane(
    frame: &mut Frame,
    area: Rect,
    app: &mut App,
    pane_idx: usize,
    focused: bool,
) {
    let title = if let Some(buf) = app.editor.active_buffer() {
        let dirty = if buf.dirty { " [+]" } else { "" };
        format!(
            " {}{} — {} ({} lines) ",
            buf.display_name(),
            dirty,
            buf.syntax_name(),
            buf.line_count()
        )
    } else {
        " Editor ".to_string()
    };

    let block = make_pane_block(
        title,
        &app.config.ui,
        &app.config.theme,
        pane_idx,
        area.width,
        focused,
    );
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    if app.editor.buffers.is_empty() {
        let msg = vec![
            Line::from(""),
            Line::from(Span::styled(
                "  No file open",
                Style::default()
                    .fg(app.config.theme.fg)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
            Line::from(Span::styled(
                "  Press Tab / Ctrl-w to focus the sidebar and press Enter on a file,",
                Style::default().fg(app.config.theme.muted),
            )),
            Line::from(Span::styled(
                "  or press :e <path> to open a file directly.",
                Style::default().fg(app.config.theme.muted),
            )),
        ];
        frame.render_widget(Paragraph::new(msg), inner);
        return;
    }

    // Optional 1-row buffer tab strip when there's room.
    let (tab_area, body_area) = if inner.height >= 3 {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(1), Constraint::Min(1)])
            .split(inner);
        (Some(chunks[0]), chunks[1])
    } else {
        (None, inner)
    };

    if let Some(tabs) = tab_area {
        let (mode_label, mode_bg) = if !focused {
            (format!(" {} ", app.editor.mode.lua_name().to_ascii_uppercase()), app.config.theme.muted)
        } else {
            match app.editor.mode {
                EditorMode::Normal => (" NORMAL ".to_string(), app.config.theme.accent),
                EditorMode::Insert => (" INSERT ".to_string(), app.config.theme.success),
                EditorMode::Visual { linewise: false, .. } => {
                    (" VISUAL ".to_string(), app.config.theme.image)
                }
                EditorMode::Visual { linewise: true, .. } => {
                    (" V-LINE ".to_string(), app.config.theme.image)
                }
                EditorMode::Command(_) => (" COMMAND ".to_string(), app.config.theme.warning),
                EditorMode::Search { .. } => (" SEARCH ".to_string(), app.config.theme.warning),
            }
        };

        let mut spans: Vec<Span<'static>> = Vec::new();
        let mode_w = mode_label.width() as u16;
        let mut cur_x = tabs.x;
        let max_x = tabs.x.saturating_add(tabs.width);

        if cur_x < max_x {
            spans.push(Span::styled(
                mode_label,
                Style::default()
                    .fg(Color::Black)
                    .bg(mode_bg)
                    .add_modifier(Modifier::BOLD),
            ));
            cur_x = cur_x.saturating_add(mode_w);
        }
        if cur_x < max_x {
            spans.push(Span::styled(" ", Style::default().bg(app.config.theme.header_bg)));
            cur_x = cur_x.saturating_add(1);
        }

        // Reserve right-side cursor/diagnostics/pending info if there's room.
        let diags_for_bar = app.diagnostics_for_active_buffer();
        let err_count = diags_for_bar
            .iter()
            .filter(|d| d.severity == DiagSeverity::Error)
            .count();
        let warn_count = diags_for_bar
            .iter()
            .filter(|d| d.severity == DiagSeverity::Warning)
            .count();
        let diag_part = match (err_count, warn_count) {
            (0, 0) => String::new(),
            (e, 0) => format!("E:{e}  "),
            (0, w) => format!("W:{w}  "),
            (e, w) => format!("E:{e} W:{w}  "),
        };
        let pending = app.editor.pending_display();
        let right_info = if let Some(buf) = app.editor.active_buffer() {
            if pending.is_empty() {
                format!(" {diag_part}Ln {}, Col {} ", buf.cursor.line + 1, buf.cursor.col + 1)
            } else {
                format!(
                    " {diag_part}[{pending}]  Ln {}, Col {} ",
                    buf.cursor.line + 1,
                    buf.cursor.col + 1
                )
            }
        } else {
            String::new()
        };
        let right_w = right_info.width() as u16;
        let tabs_max_x = if tabs.width > mode_w + right_w + 12 {
            max_x.saturating_sub(right_w)
        } else {
            max_x
        };

        for (idx, buf) in app.editor.buffers.iter().enumerate() {
            if idx > 0 {
                if cur_x < tabs_max_x {
                    spans.push(Span::styled("│", Style::default().fg(app.config.theme.border)));
                    cur_x = cur_x.saturating_add(1);
                } else {
                    break;
                }
            }
            if cur_x >= tabs_max_x {
                break;
            }
            let is_active = idx == app.editor.active;
            let dirty = if buf.dirty { " [+]" } else { "" };
            let label = format!(" {}{} ", buf.display_name(), dirty);
            let label_w = label.width() as u16;
            let vis_w = label_w.min(tabs_max_x.saturating_sub(cur_x));
            if vis_w > 0 {
                app.editor_tab_hits
                    .push((Rect::new(cur_x, tabs.y, vis_w, 1), idx));
            }
            cur_x = cur_x.saturating_add(vis_w);
            let style = if is_active {
                Style::default()
                    .fg(app.config.theme.accent)
                    .bg(app.config.theme.selected_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
                    .fg(app.config.theme.muted)
                    .bg(app.config.theme.header_bg)
            };
            let fitted = if vis_w < label_w {
                truncate_right(&label, vis_w as usize)
            } else {
                label
            };
            spans.push(Span::styled(fitted, style));
        }

        if tabs_max_x < max_x && !right_info.is_empty() {
            let pad = tabs_max_x.saturating_sub(cur_x) as usize;
            if pad > 0 {
                spans.push(Span::styled(
                    " ".repeat(pad),
                    Style::default().bg(app.config.theme.header_bg),
                ));
            }
            spans.push(Span::styled(
                right_info,
                Style::default()
                    .fg(app.config.theme.muted)
                    .bg(app.config.theme.header_bg),
            ));
        }

        let tab_bar = Paragraph::new(Line::from(spans))
            .style(Style::default().bg(app.config.theme.header_bg));
        frame.render_widget(tab_bar, tabs);
    }

    let line_numbers = app.config.project.line_numbers;
    let tab_width = app.config.project.tab_width;
    let syntax_theme = Arc::clone(&app.syntax_theme);
    let syntax_theme_rev = app.syntax_theme_rev;
    let diags: Vec<EditorDiagnostic> = app.diagnostics_for_active_buffer().to_vec();
    let theme = app.config.theme.clone();

    let total_lines = app
        .editor
        .active_buffer()
        .map(|b| b.line_count())
        .unwrap_or(1);
    let num_digits = total_lines.max(1).to_string().len().max(3);
    let gutter_w: u16 = match line_numbers {
        LineNumberMode::Off => 0,
        LineNumberMode::Absolute | LineNumberMode::Relative => (num_digits + 2) as u16,
    };

    let viewport_rows = body_area.height as usize;
    let text_cols = body_area.width.saturating_sub(gutter_w) as usize;
    app.editor.viewport_rows = viewport_rows;
    app.editor.viewport_cols = text_cols;
    app.editor_text_area = Rect::new(
        body_area.x.saturating_add(gutter_w),
        body_area.y,
        text_cols as u16,
        body_area.height,
    );

    let is_prompt_mode = matches!(
        app.editor.mode,
        EditorMode::Command(_) | EditorMode::Search { .. }
    );
    let visual_sel = app.editor.visual_selection();
    let active_match_idx = app.editor.active_search_match_index();
    let search_matches = app.editor.search_matches.clone();
    let Some(buf) = app.editor.active_buffer_mut() else {
        return;
    };

    ensure_cursor_visible(
        &buf.rope,
        buf.cursor,
        &mut buf.scroll_y,
        &mut buf.scroll_x,
        viewport_rows,
        if buf.manual_scroll_x { 0 } else { text_cols },
        tab_width,
    );

    let start_line = buf.scroll_y;
    let end_line = (start_line + viewport_rows).min(buf.rope.len_lines());
    let highlighted = buf.highlighter.highlight_range(
        &buf.rope,
        start_line,
        end_line,
        &syntax_theme,
        syntax_theme_rev,
        tab_width,
    );

    let cursor_line = buf.cursor.line;
    let scroll_x = buf.scroll_x;
    let mut rendered_lines: Vec<Line<'static>> = Vec::with_capacity(viewport_rows);

    for row in 0..viewport_rows {
        let line_idx = start_line + row;
        if line_idx >= end_line {
            let mut spans = Vec::new();
            if gutter_w > 0 {
                spans.push(Span::styled(
                    format!(" {:>width$} ", "~", width = num_digits),
                    Style::default().fg(theme.muted),
                ));
            }
            rendered_lines.push(Line::from(spans));
            continue;
        }

        let is_cur_line = line_idx == cursor_line;
        let line_diag = diags
            .iter()
            .filter(|d| d.line == line_idx)
            .min_by_key(|d| d.severity);
        let mut row_spans: Vec<Span<'static>> = Vec::new();

        if gutter_w > 0 {
            let num = match line_numbers {
                LineNumberMode::Off => unreachable!(),
                LineNumberMode::Absolute => line_idx + 1,
                LineNumberMode::Relative => {
                    if is_cur_line {
                        line_idx + 1
                    } else {
                        line_idx.abs_diff(cursor_line)
                    }
                }
            };
            let g_style = if is_cur_line && focused {
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.muted)
            };
            if let Some(d) = line_diag {
                let sign_color = match d.severity {
                    DiagSeverity::Error => theme.error,
                    DiagSeverity::Warning => theme.warning,
                    DiagSeverity::Info => theme.accent,
                    DiagSeverity::Hint => theme.muted,
                };
                row_spans.push(Span::styled(
                    d.severity.sign(),
                    Style::default()
                        .fg(sign_color)
                        .add_modifier(Modifier::BOLD),
                ));
                row_spans.push(Span::styled(
                    format!("{num:>width$} ", width = num_digits),
                    g_style,
                ));
            } else {
                row_spans.push(Span::styled(
                    format!(" {num:>width$} ", width = num_digits),
                    g_style,
                ));
            }
        }

        // Compute display-cell overlay intervals for visual selection & search matches.
        let mut visual_cells: Option<(usize, usize)> = None;
        if let Some((sel_start, sel_end, linewise)) = visual_sel
            && line_idx >= sel_start.line
            && line_idx <= sel_end.line
        {
            if linewise {
                visual_cells = Some((0, usize::MAX));
            } else {
                let len = line_char_len(&buf.rope, line_idx);
                let c_start = if line_idx == sel_start.line {
                    display_col(&buf.rope, line_idx, sel_start.col, tab_width)
                } else {
                    0
                };
                let c_end = if line_idx == sel_end.line {
                    display_col(&buf.rope, line_idx, (sel_end.col + 1).min(len), tab_width)
                        .max(c_start + 1)
                } else {
                    display_col(&buf.rope, line_idx, len, tab_width).max(c_start + 1)
                };
                visual_cells = Some((c_start, c_end));
            }
        }

        let line_matches: Vec<(usize, usize, bool)> = search_matches
            .iter()
            .enumerate()
            .filter(|(_, m)| m.line == line_idx)
            .map(|(mi, m)| {
                let c_start = display_col(&buf.rope, line_idx, m.start_col, tab_width);
                let c_end = display_col(&buf.rope, line_idx, m.end_col, tab_width);
                (c_start, c_end, active_match_idx == Some(mi))
            })
            .collect();

        let hl_spans = highlighted.get(row).cloned().unwrap_or_default();
        let mut clipped = if visual_cells.is_some() || !line_matches.is_empty() {
            slice_and_overlay_spans(
                &hl_spans,
                scroll_x,
                text_cols,
                visual_cells,
                &line_matches,
                is_cur_line && focused,
                &theme,
            )
        } else {
            let base = slice_spans_horizontal(&hl_spans, scroll_x, text_cols);
            if is_cur_line && focused {
                let mut tinted = Vec::with_capacity(base.len() + 1);
                for mut s in base {
                    s.style = s.style.bg(theme.selected_bg);
                    tinted.push(s);
                }
                tinted
            } else {
                base
            }
        };

        // Append compact inline LSP diagnostic virtual text if room remains on the row.
        let mut used_w = spans_width(&clipped);
        if let Some(d) = line_diag
            && !d.message.is_empty()
            && visual_cells.is_none()
            && used_w + 6 < text_cols
        {
            let avail = text_cols.saturating_sub(used_w);
            let msg = format!("  ● {}", d.message);
            let fitted = truncate_right(&msg, avail);
            let diag_color = match d.severity {
                DiagSeverity::Error => theme.error,
                DiagSeverity::Warning => theme.warning,
                DiagSeverity::Info => theme.accent,
                DiagSeverity::Hint => theme.muted,
            };
            let mut style = Style::default()
                .fg(diag_color)
                .add_modifier(Modifier::ITALIC);
            if is_cur_line && focused {
                style = style.bg(theme.selected_bg);
            }
            used_w += fitted.width();
            clipped.push(Span::styled(fitted, style));
        }

        if is_cur_line && focused && visual_cells.is_none() && used_w < text_cols {
            clipped.push(Span::styled(
                " ".repeat(text_cols - used_w),
                Style::default().bg(theme.selected_bg),
            ));
        }
        row_spans.extend(clipped);

        rendered_lines.push(Line::from(row_spans));
    }

    frame.render_widget(Paragraph::new(rendered_lines), body_area);

    // Position the real terminal cursor on the active buffer cell when focused.
    if focused
        && matches!(app.mode, InputMode::Normal)
        && !is_prompt_mode
        && cursor_line >= start_line
        && cursor_line < start_line + viewport_rows
    {
        let cell_col = display_col(&buf.rope, cursor_line, buf.cursor.col, tab_width);
        if cell_col >= scroll_x && cell_col < scroll_x + text_cols.max(1) {
            let cx = body_area
                .x
                .saturating_add(gutter_w)
                .saturating_add((cell_col - scroll_x) as u16);
            let cy = body_area
                .y
                .saturating_add((cursor_line - start_line) as u16);
            frame.set_cursor_position(Position::new(cx, cy));
        }
    }
}

/// Slices a line of styled spans horizontally starting at display cell `skip_cells`
/// for at most `max_cells` display cells.
fn slice_spans_horizontal(
    spans: &[Span<'static>],
    skip_cells: usize,
    max_cells: usize,
) -> Vec<Span<'static>> {
    if max_cells == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut cur_cell = 0usize;
    let mut emitted = 0usize;

    for span in spans {
        if emitted >= max_cells {
            break;
        }
        let mut piece = String::new();
        for ch in span.content.chars() {
            let w = ch.width().unwrap_or(1);
            if cur_cell + w <= skip_cells {
                cur_cell += w;
                continue;
            }
            if cur_cell < skip_cells {
                let vis = (cur_cell + w) - skip_cells;
                if emitted + vis > max_cells {
                    break;
                }
                for _ in 0..vis {
                    piece.push(' ');
                }
                emitted += vis;
                cur_cell += w;
                continue;
            }
            if emitted + w > max_cells {
                break;
            }
            piece.push(ch);
            emitted += w;
            cur_cell += w;
        }
        if !piece.is_empty() {
            out.push(Span::styled(piece, span.style));
        }
    }
    out
}

/// Slices `spans` horizontally and overlays Visual selection and search match styles.
fn slice_and_overlay_spans(
    spans: &[Span<'static>],
    skip_cells: usize,
    max_cells: usize,
    visual_cells: Option<(usize, usize)>,
    line_matches: &[(usize, usize, bool)],
    cur_line_tint: bool,
    theme: &ThemeConfig,
) -> Vec<Span<'static>> {
    if max_cells == 0 {
        return Vec::new();
    }

    let style_for_cell = |abs_cell: usize, base: Style| -> Style {
        if let Some((vs, ve)) = visual_cells
            && abs_cell >= vs
            && abs_cell < ve
        {
            return Style::default().fg(Color::Black).bg(theme.accent);
        }
        for &(ms, me, is_active) in line_matches {
            if abs_cell >= ms && abs_cell < me {
                return if is_active {
                    Style::default()
                        .fg(Color::Black)
                        .bg(theme.warning)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                        .fg(theme.warning)
                        .bg(theme.selected_bg)
                        .add_modifier(Modifier::UNDERLINED)
                };
            }
        }
        if cur_line_tint {
            base.bg(theme.selected_bg)
        } else {
            base
        }
    };

    let mut out: Vec<Span<'static>> = Vec::new();
    let mut run_text = String::new();
    let mut run_style: Option<Style> = None;

    let mut push_ch = |ch: char, st: Style| {
        if run_style == Some(st) {
            run_text.push(ch);
        } else {
            if !run_text.is_empty()
                && let Some(prev) = run_style
            {
                out.push(Span::styled(std::mem::take(&mut run_text), prev));
            }
            run_style = Some(st);
            run_text.push(ch);
        }
    };

    let mut cur_cell = 0usize;
    let mut emitted = 0usize;

    for span in spans {
        if emitted >= max_cells {
            break;
        }
        for ch in span.content.chars() {
            let w = ch.width().unwrap_or(1);
            if cur_cell + w <= skip_cells {
                cur_cell += w;
                continue;
            }
            if cur_cell < skip_cells {
                let vis = (cur_cell + w) - skip_cells;
                if emitted + vis > max_cells {
                    break;
                }
                for offset in 0..vis {
                    let st = style_for_cell(skip_cells + offset, span.style);
                    push_ch(' ', st);
                }
                emitted += vis;
                cur_cell += w;
                continue;
            }
            if emitted + w > max_cells {
                break;
            }
            let st = style_for_cell(cur_cell, span.style);
            push_ch(ch, st);
            emitted += w;
            cur_cell += w;
        }
    }

    // Pad trailing cells on empty/short lines if linewise visual or cur_line_tint covers them.
    let trailing_visual = visual_cells.is_some_and(|(vs, ve)| ve > skip_cells + emitted && vs < skip_cells + max_cells);
    if trailing_visual || cur_line_tint {
        let target = if trailing_visual {
            match visual_cells {
                Some((_, usize::MAX)) => max_cells,
                Some((_, ve)) => ve.saturating_sub(skip_cells).min(max_cells),
                None => emitted,
            }
        } else {
            max_cells
        };
        while emitted < target {
            let abs_cell = skip_cells + emitted;
            let st = style_for_cell(abs_cell, Style::default());
            push_ch(' ', st);
            emitted += 1;
        }
    }

    if !run_text.is_empty()
        && let Some(st) = run_style
    {
        out.push(Span::styled(run_text, st));
    }
    out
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
        false,
    );
    let inner = block.inner(area);
    app.parent_inner_area = inner;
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

    let active_buf = app.editor.active_buffer();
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
        transfer: app.transfer.as_ref(),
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
        workspace: app.workspace.lua_name(),
        editor_mode: (app.workspace == WorkspaceMode::Project
            && app.main_pane == MainPaneKind::Editor)
            .then(|| app.editor.mode.lua_name()),
        active_buffer_name: active_buf.map(|b| b.display_name()),
        active_buffer_dirty: active_buf.is_some_and(|b| b.dirty),
        active_buffer_line: active_buf.map(|b| b.cursor.line + 1),
        active_buffer_col: active_buf.map(|b| b.cursor.col + 1),
        active_buffer_lines: active_buf.map(|b| b.line_count()),
        active_buffer_syntax: active_buf.map(|b| b.syntax_name()),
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
            if let Some(ref tr) = app.transfer {
                let color = transfer_accent_color(tr, theme);
                vec![Span::styled(
                    tr.compact_status(),
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                )]
            } else if app.op_in_progress {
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

fn render_file_list(
    frame: &mut Frame,
    area: Rect,
    app: &mut App,
    pane_idx: usize,
    focused: bool,
) {
    let title = if app.workspace == WorkspaceMode::Project {
        app.sidebar_project_title()
    } else if app.filter.is_some() {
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
        focused,
    );

    let inner = block.inner(area);
    app.list_inner_area = inner;
    let inner_width = inner.width as usize;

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

fn render_preview(
    frame: &mut Frame,
    area: Rect,
    app: &mut App,
    pane_idx: usize,
    focused: bool,
) {
    let selected_name = app
        .selected_entry()
        .map(|e| e.name.clone())
        .unwrap_or_else(|| "Preview".to_string());

    let title = match &app.preview {
        PreviewState::Ready(content) => match content.as_ref() {
            PreviewContent::Text(tp) => {
                let trunc = if tp.truncated { "+" } else { "" };
                let col_note = if app.preview_scroll_x > 0 {
                    format!(", col +{}", app.preview_scroll_x)
                } else {
                    String::new()
                };
                format!(
                    " {} — {} ({}{} lines{}) ",
                    selected_name, tp.syntax_name, tp.line_count, trunc, col_note
                )
            }
            PreviewContent::Archive(ar) => {
                let col_note = if app.preview_scroll_x > 0 {
                    format!(", col +{}", app.preview_scroll_x)
                } else {
                    String::new()
                };
                format!(
                    " {} — {} ({} entries{}) ",
                    selected_name, ar.format, ar.total_entries, col_note
                )
            }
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
        focused,
    );

    let inner = block.inner(area);
    app.preview_inner_area = inner;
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
    let preview_sel = app.preview_selection.map(PreviewSelection::ordered);
    let theme = app.config.theme.clone();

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
                let start = app.preview_scroll as usize;
                let max_rows = inner.height as usize;
                let max_cols = inner.width as usize;
                let skip_x = app.preview_scroll_x as usize;
                let visible: Vec<Line<'static>> = tp
                    .text
                    .lines
                    .iter()
                    .enumerate()
                    .skip(start)
                    .take(max_rows)
                    .map(|(line_idx, line)| {
                        let visual_cells = preview_sel.and_then(|(s, e)| {
                            if line_idx < s.line || line_idx > e.line {
                                return None;
                            }
                            let line_w = line.width();
                            let c_start = if line_idx == s.line { s.col } else { 0 };
                            let c_end = if line_idx == e.line {
                                (e.col + 1).min(line_w.max(c_start + 1))
                            } else {
                                line_w.max(c_start + 1)
                            };
                            Some((c_start, c_end))
                        });
                        if visual_cells.is_some() {
                            Line::from(slice_and_overlay_spans(
                                &line.spans,
                                skip_x,
                                max_cols,
                                visual_cells,
                                &[],
                                false,
                                &theme,
                            ))
                        } else if skip_x == 0 {
                            line.clone()
                        } else {
                            Line::from(slice_spans_horizontal(&line.spans, skip_x, max_cols))
                        }
                    })
                    .collect();
                frame.render_widget(Paragraph::new(visible), inner);
            }
            PreviewContent::Archive(ar) => {
                let start = app.preview_scroll as usize;
                let max_rows = inner.height as usize;
                let max_cols = inner.width as usize;
                let skip_x = app.preview_scroll_x as usize;
                let mut lines: Vec<Line<'static>> = ar
                    .entries
                    .iter()
                    .enumerate()
                    .skip(start)
                    .take(max_rows)
                    .map(|(line_idx, item)| {
                        let style = if item.is_dir {
                            Style::default()
                                .fg(theme.dir)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::default().fg(Color::White)
                        };
                        let size_part = item
                            .size
                            .map(|s| format!("  ({})", format_size(s)))
                            .unwrap_or_default();
                        let spans = vec![
                            Span::raw(" "),
                            Span::styled(item.name.clone(), style),
                            Span::styled(size_part, Style::default().fg(Color::DarkGray)),
                        ];
                        let visual_cells = preview_sel.and_then(|(s, e)| {
                            if line_idx < s.line || line_idx > e.line {
                                return None;
                            }
                            let line_w = spans_width(&spans);
                            let c_start = if line_idx == s.line { s.col } else { 0 };
                            let c_end = if line_idx == e.line {
                                (e.col + 1).min(line_w.max(c_start + 1))
                            } else {
                                line_w.max(c_start + 1)
                            };
                            Some((c_start, c_end))
                        });
                        if visual_cells.is_some() {
                            Line::from(slice_and_overlay_spans(
                                &spans,
                                skip_x,
                                max_cols,
                                visual_cells,
                                &[],
                                false,
                                &theme,
                            ))
                        } else if skip_x == 0 {
                            Line::from(spans)
                        } else {
                            Line::from(slice_spans_horizontal(&spans, skip_x, max_cols))
                        }
                    })
                    .collect();
                if ar.truncated && lines.len() < max_rows && start <= ar.entries.len() {
                    let spans = vec![Span::styled(
                        format!(
                            " ... {} more entries",
                            ar.total_entries.saturating_sub(ar.entries.len())
                        ),
                        Style::default().fg(Color::DarkGray),
                    )];
                    lines.push(if skip_x == 0 {
                        Line::from(spans)
                    } else {
                        Line::from(slice_spans_horizontal(&spans, skip_x, max_cols))
                    });
                }
                frame.render_widget(Paragraph::new(lines), inner);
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

fn render_command_bar(frame: &mut Frame, area: Rect, prompt: &PromptState, theme: &ThemeConfig) {
    let (before, after) = prompt.split_at_cursor();
    let right = "[Enter] Run  [Esc] Cancel ";
    let left_width = 2 + before.width() + 1 + after.width();
    let pad = (area.width as usize).saturating_sub(left_width + right.width());

    let line = Line::from(vec![
        Span::styled(
            " :",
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

fn render_search_bar(
    frame: &mut Frame,
    area: Rect,
    prompt: &PromptState,
    forward: bool,
    active_idx: Option<usize>,
    total_matches: usize,
    theme: &ThemeConfig,
) {
    let (before, after) = prompt.split_at_cursor();
    let prefix = if forward { " /" } else { " ?" };
    let count_label = if prompt.as_str().is_empty() {
        String::new()
    } else if total_matches == 0 {
        "[0 matches]  ".to_string()
    } else if let Some(idx) = active_idx {
        format!("[{}/{}]  ", idx + 1, total_matches)
    } else {
        format!("[{total_matches} matches]  ")
    };
    let right = format!("{count_label}[Enter] Search  [Esc] Cancel ");
    let left_width = 2 + before.width() + 1 + after.width();
    let pad = (area.width as usize).saturating_sub(left_width + right.width());

    let line = Line::from(vec![
        Span::styled(
            prefix,
            Style::default()
                .fg(theme.warning)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(before.to_string(), Style::default().fg(theme.fg)),
        Span::styled("▏", Style::default().fg(theme.warning)),
        Span::styled(after.to_string(), Style::default().fg(theme.fg)),
        Span::raw(" ".repeat(pad)),
        Span::styled(right, Style::default().fg(theme.muted)),
    ]);

    let bar = Paragraph::new(line).style(Style::default().bg(theme.header_bg));
    frame.render_widget(bar, area);
}

fn render_status_bar(frame: &mut Frame, area: Rect, app: &App) {
    if app.workspace == WorkspaceMode::Project {
        render_project_status_bar(frame, area, app);
        return;
    }
    let left_span = if let Some(ref tr) = app.transfer {
        let color = transfer_accent_color(tr, &app.config.theme);
        Span::styled(
            format!(" {}", tr.compact_status()),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        )
    } else if app.op_in_progress {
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
    let left_budget = (area.width as usize).saturating_sub(right_text.width());
    let fitted_left = if left_span.content.width() > left_budget {
        Span::styled(
            truncate_right(&left_span.content, left_budget),
            left_span.style,
        )
    } else {
        left_span
    };
    let pad = (area.width as usize).saturating_sub(fitted_left.content.width() + right_text.width());

    let line = Line::from(vec![
        fitted_left,
        Span::raw(" ".repeat(pad)),
        Span::styled(right_text, Style::default().fg(app.config.theme.muted)),
    ]);

    let bar = Paragraph::new(line).style(Style::default().bg(app.config.theme.header_bg));
    frame.render_widget(bar, area);
}

fn render_project_status_bar(frame: &mut Frame, area: Rect, app: &App) {
    let theme = &app.config.theme;
    let (pill_text, pill_bg) = if app.project_focus == ProjectFocus::Sidebar {
        (" SIDEBAR ", theme.dir)
    } else if app.main_pane == MainPaneKind::Preview {
        (" PREVIEW ", theme.image)
    } else {
        match app.editor.mode {
            EditorMode::Normal => (" NORMAL ", theme.accent),
            EditorMode::Insert => (" INSERT ", theme.success),
            EditorMode::Visual { linewise: false, .. } => (" VISUAL ", theme.image),
            EditorMode::Visual { linewise: true, .. } => (" V-LINE ", theme.image),
            EditorMode::Command(_) => (" COMMAND ", theme.warning),
            EditorMode::Search { .. } => (" SEARCH ", theme.warning),
        }
    };

    let mut left_spans = vec![Span::styled(
        pill_text,
        Style::default()
            .fg(Color::Black)
            .bg(pill_bg)
            .add_modifier(Modifier::BOLD),
    )];

    if let Some(ref tr) = app.transfer {
        let color = transfer_accent_color(tr, theme);
        left_spans.push(Span::styled(
            format!(" {}", tr.compact_status()),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ));
    } else if app.op_in_progress {
        left_spans.push(Span::styled(
            " Working...",
            Style::default()
                .fg(theme.warning)
                .add_modifier(Modifier::BOLD),
        ));
    } else if let Some(ref status) = app.status {
        let color = if status.is_error {
            theme.error
        } else {
            theme.success
        };
        left_spans.push(Span::styled(
            format!(" {}", status.text),
            Style::default().fg(color),
        ));
    } else if let Some(buf) = app.editor.active_buffer()
        && app.main_pane == MainPaneKind::Editor
    {
        let dirty = if buf.dirty { " [+]" } else { "" };
        left_spans.push(Span::styled(
            format!(" {}{}", buf.display_name(), dirty),
            Style::default().fg(theme.fg),
        ));
        left_spans.push(Span::styled(
            format!("  {}", buf.syntax_name()),
            Style::default().fg(theme.muted),
        ));
    } else if let Some(entry) = app.selected_entry() {
        left_spans.push(Span::styled(
            format!(" {}  {}", entry.name, entry.display_size()),
            Style::default().fg(theme.fg),
        ));
    }

    let pending_part = {
        let p = app.editor.pending_display();
        if p.is_empty() {
            String::new()
        } else {
            format!("[{p}]  ")
        }
    };

    let search_part = if !app.editor.search_matches.is_empty() {
        match app.editor.active_search_match_index() {
            Some(i) => format!("[{}/{}]  ", i + 1, app.editor.search_matches.len()),
            None => format!("[{} matches]  ", app.editor.search_matches.len()),
        }
    } else {
        String::new()
    };

    let pos_part = if app.main_pane == MainPaneKind::Editor
        && let Some(buf) = app.editor.active_buffer()
    {
        format!("Ln {}, Col {}  ", buf.cursor.line + 1, buf.cursor.col + 1)
    } else {
        String::new()
    };

    let right_text = format!(
        "{pending_part}{search_part}{pos_part}Tab/Ctrl-w focus  Ctrl-b sidebar  Ctrl-e explorer  :q close "
    );
    let left_budget = (area.width as usize).saturating_sub(right_text.width());
    let mut clipped_left = clip_spans(left_spans, left_budget);
    let left_w = spans_width(&clipped_left);
    let pad = (area.width as usize).saturating_sub(left_w + right_text.width());

    clipped_left.push(Span::raw(" ".repeat(pad)));
    clipped_left.push(Span::styled(right_text, Style::default().fg(theme.muted)));

    let bar = Paragraph::new(Line::from(clipped_left)).style(Style::default().bg(theme.header_bg));
    frame.render_widget(bar, area);
}

fn transfer_accent_color(tr: &TransferProgress, theme: &ThemeConfig) -> Color {
    match tr.kind {
        TransferKind::Delete => theme.error,
        TransferKind::Trash => theme.warning,
        _ if tr.is_ssh => theme.warning,
        _ => theme.accent,
    }
}

fn transfer_bar_color(tr: &TransferProgress, theme: &ThemeConfig) -> Color {
    match tr.kind {
        TransferKind::Delete => theme.error,
        TransferKind::Trash => theme.warning,
        _ if tr.is_ssh => theme.warning,
        _ => theme.success,
    }
}

fn render_transfer_toast(
    frame: &mut Frame,
    panes_area: Rect,
    tr: &TransferProgress,
    theme: &ThemeConfig,
    border_type: BorderType,
) {
    if panes_area.width < 34 || panes_area.height < 6 {
        return;
    }
    let width = panes_area.width.saturating_sub(2).min(56);
    let height = 5u16;
    let x = panes_area.x + panes_area.width.saturating_sub(width + 1);
    let y = panes_area.y + panes_area.height.saturating_sub(height);
    let area = Rect::new(x, y, width, height);

    frame.render_widget(Clear, area);

    let border_color = transfer_accent_color(tr, theme);
    let block = Block::default()
        .title(Span::styled(
            truncate_right(&tr.title(), width.saturating_sub(2) as usize),
            Style::default()
                .fg(border_color)
                .add_modifier(Modifier::BOLD),
        ))
        .borders(Borders::ALL)
        .border_type(border_type)
        .border_style(Style::default().fg(border_color))
        .style(Style::default().bg(theme.modal_bg).fg(theme.fg));

    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 10 || inner.height < 3 {
        return;
    }

    let inner_w = inner.width as usize;

    let line0 = if tr.scanning {
        let scan_info = if tr.files_total > 0 || tr.bytes_total > 0 {
            format!(
                " Scanning... {} files ({})",
                tr.files_total,
                format_size(tr.bytes_total)
            )
        } else {
            " Scanning...".to_string()
        };
        Line::from(Span::styled(
            truncate_right(&scan_info, inner_w),
            Style::default().fg(border_color),
        ))
    } else {
        let pct = tr.percent().unwrap_or(0);
        let pct_label = format!(" {:>3}% ", pct);
        let bar_w = inner_w.saturating_sub(1 + pct_label.width());
        let filled = ((bar_w as u64 * u64::from(pct)) / 100) as usize;
        let empty = bar_w.saturating_sub(filled);
        let bar_color = transfer_bar_color(tr, theme);
        Line::from(vec![
            Span::raw(" "),
            Span::styled("█".repeat(filled), Style::default().fg(bar_color)),
            Span::styled("░".repeat(empty), Style::default().fg(theme.muted)),
            Span::styled(
                pct_label,
                Style::default()
                    .fg(theme.fg)
                    .add_modifier(Modifier::BOLD),
            ),
        ])
    };

    let left_metrics = if tr.bytes_total > 0 {
        let mut s = format!(
            " {} / {}",
            format_size(tr.bytes_done.min(tr.bytes_total)),
            format_size(tr.bytes_total)
        );
        if let Some(speed) = tr.speed_label() {
            s.push_str(&format!("  ({speed})"));
        }
        s
    } else if tr.bytes_done > 0 {
        let mut s = format!(" {}", format_size(tr.bytes_done));
        if let Some(speed) = tr.speed_label() {
            s.push_str(&format!("  ({speed})"));
        }
        s
    } else if tr.files_total > 0 {
        format!(
            " {} / {} items",
            tr.files_done.min(tr.files_total),
            tr.files_total
        )
    } else {
        " Preparing...".to_string()
    };
    let right_metrics = if tr.files_total > 1 && (tr.bytes_total > 0 || tr.bytes_done > 0) {
        format!(
            "{}/{} files ",
            tr.files_done.min(tr.files_total),
            tr.files_total
        )
    } else {
        String::new()
    };
    let left_budget = inner_w.saturating_sub(right_metrics.width());
    let fitted_left = truncate_right(&left_metrics, left_budget);
    let pad = inner_w.saturating_sub(fitted_left.width() + right_metrics.width());
    let line1 = Line::from(vec![
        Span::styled(fitted_left, Style::default().fg(theme.fg)),
        Span::raw(" ".repeat(pad)),
        Span::styled(right_metrics, Style::default().fg(theme.muted)),
    ]);

    let item_text = if tr.current_item.is_empty() {
        " ".to_string()
    } else {
        format!(" → {}", tr.current_item)
    };
    let line2 = Line::from(Span::styled(
        truncate_left(&item_text, inner_w),
        Style::default().fg(theme.muted),
    ));

    frame.render_widget(Paragraph::new(vec![line0, line1, line2]), inner);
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
        Span::raw("Symlink   "),
        Span::styled(
            "[r] ",
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("Rsync"),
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

fn render_rsync_modal(
    frame: &mut Frame,
    state: &RsyncModalState,
    theme: &ThemeConfig,
    border_type: BorderType,
) {
    let area = centered_rect(78, 76, frame.area());
    frame.render_widget(Clear, area);

    let excl_count = state.excluded_count();
    let title = if excl_count > 0 {
        format!(" Rsync — {excl_count} excluded ")
    } else {
        " Rsync — Exclude Files / Folders & Options ".to_string()
    };
    let border_color = if state.delete_extraneous {
        theme.error
    } else if state.is_ssh {
        theme.warning
    } else {
        theme.accent
    };
    let outer_block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_type(border_type)
        .border_style(Style::default().fg(border_color))
        .style(Style::default().bg(theme.modal_bg).fg(theme.fg));

    let inner = outer_block.inner(area);
    frame.render_widget(outer_block, area);
    if inner.height < 6 || inner.width < 20 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(2),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(inner);

    // Row 0: Route
    let route = truncate_right(&format!(" {}", state.route_label), chunks[0].width as usize);
    frame.render_widget(
        Paragraph::new(Span::styled(
            route,
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        )),
        chunks[0],
    );

    // Row 1: Toggleable rsync options
    let pill = |key: &str, label: &str, active: bool, active_color: Color| -> Vec<Span<'static>> {
        let state_str = if active { "ON" } else { "off" };
        let style = if active {
            Style::default()
                .fg(active_color)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.muted)
        };
        vec![
            Span::styled(format!("[{key}] "), Style::default().fg(theme.accent)),
            Span::styled(format!("{label}:{state_str}   "), style),
        ]
    };
    let mut opt_spans = vec![Span::raw(" ")];
    opt_spans.extend(pill("c", "compress", state.compress, theme.success));
    opt_spans.extend(pill(
        "g",
        ".gitignore",
        state.respect_gitignore,
        theme.success,
    ));
    opt_spans.extend(pill("x", "delete", state.delete_extraneous, theme.error));
    opt_spans.extend(pill("n", "dry-run", state.dry_run, theme.warning));
    frame.render_widget(Paragraph::new(Line::from(opt_spans)), chunks[1]);

    // Row 2: Inline custom exclude prompt OR list header
    if let Some(ref prompt) = state.add_prompt {
        let (before, after) = prompt.split_at_cursor();
        let prompt_line = Line::from(vec![
            Span::styled(
                " Exclude glob: ",
                Style::default()
                    .fg(theme.warning)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(before.to_string(), Style::default().fg(theme.fg)),
            Span::styled("▏", Style::default().fg(theme.accent)),
            Span::styled(after.to_string(), Style::default().fg(theme.fg)),
            Span::styled(
                if prompt.as_str().is_empty() {
                    "e.g. *.log, node_modules/, build/"
                } else {
                    ""
                },
                Style::default().fg(theme.muted),
            ),
        ]);
        frame.render_widget(Paragraph::new(prompt_line), chunks[2]);
    } else {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                " Files & folders to exclude (Space: toggle, l/h: expand/collapse, a: add glob):",
                Style::default().fg(theme.muted),
            ))),
            chunks[2],
        );
    }

    // Row 3: Scrollable list of files/folders & custom exclude globs
    let list_height = chunks[3].height as usize;
    if state.loading {
        frame.render_widget(
            Paragraph::new(" Loading remote directory entries...")
                .style(Style::default().fg(theme.muted)),
            chunks[3],
        );
    } else if state.items.is_empty() {
        frame.render_widget(
            Paragraph::new(" (no entries found — press [a] to add custom exclude patterns)")
                .style(Style::default().fg(theme.muted)),
            chunks[3],
        );
    } else {
        let scroll_offset = state.selected.saturating_sub(list_height.saturating_sub(1));
        let max_w = chunks[3].width.saturating_sub(2) as usize;
        let items: Vec<ListItem> = state
            .items
            .iter()
            .enumerate()
            .skip(scroll_offset)
            .take(list_height)
            .map(|(idx, item)| {
                let is_sel = idx == state.selected && state.add_prompt.is_none();
                let marker = if is_sel { " ▸ " } else { "   " };
                let indent = "  ".repeat(item.depth);
                let checkbox = if item.excluded { "[x] " } else { "[ ] " };
                let icon = if item.is_custom {
                    "glob: "
                } else if item.is_dir {
                    if item.expanded { "▾ " } else { "▸ " }
                } else {
                    "  "
                };
                let suffix = if item.is_dir && !item.is_custom {
                    "/"
                } else {
                    ""
                };
                let raw_name = format!("{}{}", item.name, suffix);
                let prefix_w =
                    marker.width() + indent.width() + checkbox.width() + icon.width();
                let fitted_name = truncate_right(&raw_name, max_w.saturating_sub(prefix_w));

                let bg = if is_sel {
                    Some(theme.selected_bg)
                } else {
                    None
                };
                let apply_bg = |mut st: Style| {
                    if let Some(b) = bg {
                        st = st.bg(b);
                    }
                    if is_sel {
                        st = st.add_modifier(Modifier::BOLD);
                    }
                    st
                };

                let check_style = apply_bg(if item.excluded {
                    Style::default()
                        .fg(theme.error)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(theme.muted)
                });
                let name_color = if item.excluded {
                    theme.error
                } else if item.is_custom {
                    theme.warning
                } else if item.is_dir {
                    theme.dir
                } else {
                    theme.fg
                };
                let name_style = apply_bg(Style::default().fg(name_color));
                let marker_style = apply_bg(Style::default().fg(theme.accent));

                ListItem::new(Line::from(vec![
                    Span::styled(format!("{marker}{indent}"), marker_style),
                    Span::styled(checkbox, check_style),
                    Span::styled(format!("{icon}{fitted_name}"), name_style),
                ]))
            })
            .collect();
        frame.render_widget(List::new(items), chunks[3]);
    }

    // Row 4: Footer hints
    let footer_text = if state.add_prompt.is_some() {
        " [Enter] Add exclude pattern   [Esc] Back to list"
    } else {
        " [Enter] Start rsync   [Space] Exclude   [l/h] Expand   [a] Add glob   [d] Remove glob   [Esc] Cancel"
    };
    frame.render_widget(
        Paragraph::new(Span::styled(
            truncate_right(footer_text, chunks[4].width as usize),
            Style::default().fg(theme.muted),
        )),
        chunks[4],
    );
}

fn render_hover_modal(
    frame: &mut Frame,
    title: &str,
    content: &str,
    theme: &ThemeConfig,
    border_type: BorderType,
) {
    let area = centered_rect(72, 60, frame.area());
    frame.render_widget(Clear, area);

    let block = Block::default()
        .title(format!(" {title} "))
        .borders(Borders::ALL)
        .border_type(border_type)
        .border_style(Style::default().fg(theme.accent))
        .style(Style::default().bg(theme.modal_bg).fg(theme.fg));

    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height < 2 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(inner);

    let body_lines: Vec<Line> = content
        .lines()
        .map(|l| Line::from(format!(" {l}")))
        .collect();
    frame.render_widget(
        Paragraph::new(body_lines).wrap(Wrap { trim: false }),
        chunks[0],
    );
    frame.render_widget(
        Paragraph::new(Span::styled(
            " [Esc / q / K] Close",
            Style::default().fg(theme.muted),
        )),
        chunks[1],
    );
}

fn render_help_modal(frame: &mut Frame, theme: &ThemeConfig, border_type: BorderType) {
    let area = centered_rect(72, 82, frame.area());
    frame.render_widget(Clear, area);

    let rows = [
        ("j / k / Up / Down", "Move cursor down / up"),
        ("h / l / Left / Right", "Parent directory / enter directory"),
        ("Enter", "Enter dir, open text in Project Editor, or open media"),
        ("O", "Open selected file in external $EDITOR / opener"),
        ("Ctrl-e", "Toggle Explorer <-> Project / Edit Mode (sets project root)"),
        ("Ctrl-w / Tab", "Switch focus between Sidebar and Editor in Project Mode"),
        ("Ctrl-b", "Toggle Sidebar visibility in Project Mode"),
        ("gt / gT / Alt-1..9", "Switch open editor tabs (or Alt-Left/Right, click tab)"),
        ("Editor: d/c/y + obj", "Composable ops: ciw, di\", da(, dt), >>, <<, D, C, J"),
        ("Editor: v / V  /  /", "Visual char/line select; / ? n N * search; y/p OS clip"),
        ("Editor: gd / K / [d]d", "LSP go-to-definition, hover docs, prev/next diagnostic"),
        ("g / G", "Jump to top / bottom"),
        ("Ctrl-d / Ctrl-u", "Scroll half-page down / up"),
        ("~", "Jump to home directory"),
        ("/  /  Esc", "Live filter directory / clear filter"),
        ("Ctrl-f", "Recursive fuzzy file finder"),
        ("J / K / PgDn / PgUp", "Scroll text / archive / PDF preview vertically"),
        ("H / L / Shift-←/→", "Scroll preview horizontally (or touchpad swipe / Shift+wheel)"),
        ("Drag / Ctrl+Shift+C/V", "Select text in preview/editor; y or Ctrl+Shift+C/V copy/paste"),
        ("Editor: zh/zl/zH/zL", "Scroll editor horizontally (or Shift-←/→ / touchpad swipe)"),
        ("P", "Play / pause inline video preview"),
        (".", "Toggle hidden files"),
        ("s", "Cycle sort mode (name, size, mtime, ext)"),
        ("S", "Connect / disconnect SSH remote host"),
        ("Space / v", "Toggle mark / clear marks"),
        ("y / x / p", "Copy (yank) / cut / paste"),
        ("Ctrl-p", "Paste via rsync (exclude files/folders + live progress)"),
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

    #[test]
    fn renders_transfer_progress_status_and_toast_without_panic() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("video.mkv"), "hello").unwrap();

        let mut app = App::new(dir.path().to_path_buf(), crate::config::Config::default()).unwrap();
        app.op_in_progress = true;
        let mut tr = crate::ops::TransferProgress::new(
            crate::ops::TransferKind::Upload,
            "SSH → prod",
            true,
        );
        tr.files_total = 4;
        tr.files_done = 2;
        tr.bytes_total = 10 * 1024 * 1024;
        tr.bytes_done = 5 * 1024 * 1024;
        tr.current_item = "video.mkv".to_string();
        app.apply_transfer_progress(tr);

        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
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
        assert!(buf_str.contains("Uploading (SSH → prod)"));
        assert!(buf_str.contains("50%"));
        assert!(buf_str.contains("video.mkv"));

        // Local scanning state also renders cleanly.
        let mut scan_tr = crate::ops::TransferProgress::new(
            crate::ops::TransferKind::Copy,
            "Local",
            false,
        );
        scan_tr.scanning = true;
        scan_tr.files_total = 12;
        scan_tr.bytes_total = 4096;
        app.apply_transfer_progress(scan_tr);
        terminal
            .draw(|f| {
                draw(f, &mut app, None);
            })
            .unwrap();
        let scan_str: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(scan_str.contains("Copying (Local)"));
        assert!(scan_str.contains("Scanning"));

        // Delete & Trash states render cleanly too.
        let mut del_tr = crate::ops::TransferProgress::new(
            crate::ops::TransferKind::Delete,
            "SSH prod",
            true,
        );
        del_tr.files_total = 10;
        del_tr.files_done = 7;
        del_tr.current_item = "old.log".to_string();
        app.apply_transfer_progress(del_tr);
        terminal
            .draw(|f| {
                draw(f, &mut app, None);
            })
            .unwrap();
        let del_str: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(del_str.contains("Deleting (SSH prod)"));
        assert!(del_str.contains("70%"));
        assert!(del_str.contains("old.log"));

        // Rsync modal + rsync live progress toast render cleanly.
        let proj = dir.path().join("proj");
        fs::create_dir_all(proj.join("target")).unwrap();
        fs::write(proj.join("README.md"), "hi").unwrap();
        let clip = crate::ops::Clipboard::copy_local(vec![proj]);
        let mut modal = RsyncModalState::new(1, clip, dir.path().to_path_buf(), None);
        modal.toggle_selected_exclude();
        modal.add_custom_pattern("*.log");
        app.mode = InputMode::Rsync(Box::new(modal));
        terminal
            .draw(|f| {
                draw(f, &mut app, None);
            })
            .unwrap();
        let rsync_str: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(rsync_str.contains("Rsync — 2 excluded"));
        assert!(rsync_str.contains("*.log"));
        assert!(rsync_str.contains("target/"));
    }

    #[test]
    fn horizontal_scroll_reveals_end_of_long_lines_in_preview_and_editor() {
        let dir = TempDir::new().unwrap();
        let long_line = format!("{}TAIL_MARKER", "a".repeat(90));
        let file = dir.path().join("wide.rs");
        fs::write(&file, format!("short\n{long_line}\n")).unwrap();

        let mut app = App::new(dir.path().to_path_buf(), crate::config::Config::default()).unwrap();
        app.preview = PreviewState::Ready(Box::new(PreviewContent::Text(
            crate::preview::text::TextPreview {
                text: ratatui::text::Text::from(vec![
                    Line::from("short"),
                    Line::from(long_line.clone()),
                ]),
                syntax_name: "Rust".to_string(),
                line_count: 2,
                truncated: false,
            },
        )));

        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        terminal
            .draw(|f| {
                draw(f, &mut app, None);
            })
            .unwrap();
        let before: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(!before.contains("TAIL_MARKER"));

        // Scroll preview right to the end of the long line.
        app.scroll_preview_horizontal(200);
        assert!(app.preview_scroll_x > 0);
        terminal
            .draw(|f| {
                draw(f, &mut app, None);
            })
            .unwrap();
        let after: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(after.contains("TAIL_MARKER"));
        assert!(after.contains("col +"));

        // Now open the same file in Project Editor with cursor on line 0 ("short").
        app.open_file_in_editor(file, None).unwrap();
        terminal
            .draw(|f| {
                draw(f, &mut app, None);
            })
            .unwrap();
        let ed_before: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(!ed_before.contains("TAIL_MARKER"));

        // Scroll editor horizontally even though cursor is on the short line 0.
        app.editor
            .scroll_viewport_x(200, app.config.project.tab_width);
        let expected_sx = app.editor.active_buffer().unwrap().scroll_x;
        assert!(expected_sx > 0);
        terminal
            .draw(|f| {
                draw(f, &mut app, None);
            })
            .unwrap();
        // Redraw must NOT snap scroll_x back to 0!
        assert_eq!(app.editor.active_buffer().unwrap().scroll_x, expected_sx);
        let ed_after: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(ed_after.contains("TAIL_MARKER"));
    }

    #[test]
    fn preview_selection_highlights_selected_cells_with_accent_bg() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("note.txt"), "hello world\n").unwrap();

        let mut app = App::new(dir.path().to_path_buf(), crate::config::Config::default()).unwrap();
        app.preview = PreviewState::Ready(Box::new(PreviewContent::Text(
            crate::preview::text::TextPreview {
                text: ratatui::text::Text::from(vec![Line::from("hello world")]),
                syntax_name: "Plain Text".to_string(),
                line_count: 1,
                truncated: false,
            },
        )));
        app.preview_selection = Some(PreviewSelection {
            anchor: crate::app::PreviewPos { line: 0, col: 6 },
            cursor: crate::app::PreviewPos { line: 0, col: 10 },
        });

        let mut terminal = Terminal::new(TestBackend::new(80, 16)).unwrap();
        terminal
            .draw(|f| {
                draw(f, &mut app, None);
            })
            .unwrap();

        let accent = app.config.theme.accent;
        let inner = app.preview_inner_area;
        // 'w' at col 6 inside preview inner area should be highlighted with accent bg.
        let cell_w = &terminal.backend().buffer()[(inner.x + 6, inner.y)];
        assert_eq!(cell_w.symbol(), "w");
        assert_eq!(cell_w.bg, accent);
        // 'h' at col 0 should NOT have accent bg.
        let cell_h = &terminal.backend().buffer()[(inner.x, inner.y)];
        assert_eq!(cell_h.symbol(), "h");
        assert_ne!(cell_h.bg, accent);
    }
}
