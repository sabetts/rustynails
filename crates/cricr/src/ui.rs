//! Rendering with ratatui.

use ratatui::layout::Rect;
use ratatui::text::{Line as RLine, Span as RSpan, Text};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use crate::app::{App, Viewport};
use emacs::buffer::Style;
use emacs::ui::*;
use emacs::window::{SplitAxis, WindowView};

pub fn draw(frame: &mut Frame, app: &mut App) -> Option<Viewport> {
    let minibuffer_height = app.minibuffer_height();
    let FrameLayout {
        panes,
        dividers,
        minibuffer,
    } = layout_frame(frame.area(), app.window_tree(), minibuffer_height);

    app.set_window_areas(
        panes
            .iter()
            .map(|(id, buffer_area, _)| (*id, *buffer_area))
            .collect(),
    );
    let visible: Vec<(usize, usize)> = panes
        .iter()
        .filter_map(|(id, buffer_area, _)| {
            app.window(*id)
                .map(|window| (window.buffer, buffer_area.width as usize))
        })
        .collect();
    app.reflow_visible_buffers(&visible);
    let active_id = app.active_window_id();
    let active_area = panes
        .iter()
        .find(|(id, _, _)| *id == active_id)
        .map(|(_, buffer_area, _)| *buffer_area)
        .unwrap_or(frame.area());
    app.prepare_active_view(active_area.width as usize, active_area.height as usize);

    let mut viewport = None;
    for &(id, buffer_area, mode_area) in &panes {
        let Some(window) = app.window(id) else {
            continue;
        };
        let active = id == active_id;
        let view = if active {
            let buf = &app.buffers[window.buffer].buffer;
            WindowView {
                point: buf.point(),
                scroll: buf.scroll(),
                scroll_sub: buf.scroll_sub(),
                width: buf.width(),
            }
        } else {
            window.view
        };
        let pane_viewport = draw_buffer(frame, app, window.buffer, view, active, buffer_area);
        if active {
            viewport = pane_viewport;
        }
        let minor = if let Some(detail) = app.spell_mode_line(window.buffer) {
            detail
        } else if active && app.buffers[window.buffer].ignore_activity {
            " Ignore".to_string()
        } else {
            String::new()
        };
        let entries = if active {
            app.activity_entries()
        } else {
            Vec::new()
        };
        draw_mode_line(
            frame,
            mode_area,
            ModeLineView {
                number: app.window_number(id),
                name: &app.mode_line_name_for(window.buffer),
                mode: &app.mode_line_mode_for(window.buffer),
                line: view.point.row + 1,
                minor: &minor,
                active,
            },
            |spans, base| {
                if !entries.is_empty() {
                    spans.push(RSpan::styled(" ", base));
                    spans.push(RSpan::styled("[", base));
                    for (i, (name, style)) in entries.iter().enumerate() {
                        if i > 0 {
                            spans.push(RSpan::styled(",", base));
                        }
                        spans.push(RSpan::styled(name.clone(), track_style(base, *style)));
                    }
                    spans.push(RSpan::styled("] ", base));
                }
            },
        );
    }
    for divider in &dividers {
        if divider.axis == SplitAxis::Right {
            draw_vertical_border(frame, divider.rect);
        }
    }
    app.set_dividers(dividers);
    if app.show_window_numbers() {
        draw_window_numbers(frame, app.cursor_style, &panes, |id| app.window_number(id));
    }
    draw_minibuffer(
        frame,
        minibuffer,
        MinibufferView {
            prompt: app.prompt_view(),
            completions: app.completions.as_deref(),
            search: &app.search,
            message: app.message.as_deref(),
            message_cursor: None,
            cursor_style: app.cursor_style,
            show_prompt_cursor: app.has_focus(),
            prompt_below_candidates: app.prompt_below_candidates(),
        },
    );
    viewport
}

fn draw_buffer(
    frame: &mut Frame,
    app: &App,
    buf_idx: usize,
    view: WindowView,
    active: bool,
    area: Rect,
) -> Option<Viewport> {
    let buf = &app.buffers[buf_idx].buffer;
    let height = area.height as usize;
    let width = area.width as usize;
    if height == 0 || width == 0 {
        return None;
    }

    let point = if active { buf.point() } else { view.point };
    let cursor_point = if active {
        display_point(&app.search, point)
    } else {
        point
    };
    let highlights = if active && app.search.active && !app.search.query.is_empty() {
        buf.matches(&app.search.query)
    } else {
        Vec::new()
    };
    let current_match = if active && app.search.active {
        app.search.match_end.and_then(|end| {
            (end.row == point.row && end.col > point.col).then(|| (point, end.col - point.col))
        })
    } else {
        None
    };

    // The prompt line is not stored wrapped, so split it for display. Every
    // other logical line occupies one display row.
    let prompt_row = buf.last_row();
    let (mut prompt_chunks, cursor_chunk, cursor_col) = if buf.is_irc() {
        let mut cells = line_cells(buf.line(prompt_row));
        apply_highlights(
            &mut cells,
            prompt_row,
            &highlights,
            current_match,
            app.theme.lazy_highlight,
            app.theme.isearch,
        );
        apply_spell_highlight(
            &mut cells,
            app.spell_highlight(buf_idx, prompt_row),
            app.theme.isearch,
        );
        apply_flyspell(
            &mut cells,
            app.flyspell_ranges(buf_idx),
            app.theme.spell_error,
            app.spell_curly(),
        );
        let (chunk, col) = wrap_position(cursor_point.col, width);
        (wrap_cells(&cells, width), chunk, col)
    } else {
        (Vec::new(), 0, 0)
    };
    if buf.is_irc() && cursor_point.row == prompt_row && cursor_chunk >= prompt_chunks.len() {
        // Point at the start of a fresh visual row (e.g. exactly at the wrap
        // boundary), so make room for the cursor.
        prompt_chunks.resize(cursor_chunk + 1, Vec::new());
    }
    let prompt_height = prompt_chunks.len().max(1);
    let total = if buf.is_irc() {
        prompt_row + prompt_height
    } else {
        buf.len()
    };
    let cursor_display = if buf.is_irc() && cursor_point.row == prompt_row {
        prompt_row + cursor_chunk
    } else {
        cursor_point.row
    };

    let scroll = if active { buf.scroll() } else { view.scroll };
    let bottom_anchored = buf.is_irc() && scroll + height >= buf.len();
    let top = display_top(scroll, total, height, cursor_display, bottom_anchored);
    let scrollback_end = if buf.is_irc() { prompt_row } else { total };
    let hover = if active {
        app.mouse.and_then(|(mx, my)| {
            if mx < area.x || mx >= area.right() || my < area.y || my >= area.bottom() {
                return None;
            }
            let display = top + (my - area.y) as usize;
            (display < scrollback_end).then(|| (display, (mx - area.x) as usize))
        })
    } else {
        None
    };
    let mut hover_ranges: Vec<(usize, usize, usize)> = Vec::new();
    if let Some((hover_row, hover_col)) = hover {
        if let Some((hover_start, hover_end, url)) = buf.line(hover_row).url_at(hover_col) {
            let (start_row, end_row) = buf.url_run_rows(hover_row, &url);
            for row in start_row..=end_row {
                let line = buf.line(row);
                let mut ranges: Vec<(usize, usize)> = line
                    .urls
                    .iter()
                    .filter(|piece| piece.url == url)
                    .map(|piece| (piece.start, piece.end))
                    .collect();
                if ranges.is_empty() && row == hover_row {
                    ranges.push((hover_start, hover_end));
                }
                for (start, end) in ranges {
                    hover_ranges.push((row, start, end));
                }
            }
        }
    }

    let mut lines: Vec<RLine> = Vec::with_capacity(height);
    for display in top..(top + height).min(total) {
        if buf.is_irc() && display >= prompt_row {
            let chunk = display - prompt_row;
            if let Some(cells) = prompt_chunks.get(chunk) {
                let mut cells = cells.clone();
                if active
                    && cursor_point.row == prompt_row
                    && app.prompt.is_none()
                    && app.has_focus()
                    && chunk == cursor_chunk
                {
                    place_cursor(&mut cells, cursor_col, app.cursor_style);
                }
                lines.push(to_rline(&cells));
            }
            continue;
        }
        let row = display;
        let mut cells = line_cells(buf.line(row));
        apply_highlights(
            &mut cells,
            row,
            &highlights,
            current_match,
            app.theme.lazy_highlight,
            app.theme.isearch,
        );
        apply_spell_highlight(
            &mut cells,
            app.spell_highlight(buf_idx, row),
            app.theme.isearch,
        );
        for (hover_row, start, end) in &hover_ranges {
            if *hover_row == row {
                let end = (*end).min(cells.len());
                if *start < end {
                    for cell in &mut cells[*start..end] {
                        cell.1.underline = true;
                    }
                }
            }
        }
        if active && row == cursor_point.row && app.prompt.is_none() && app.has_focus() {
            place_cursor(&mut cells, cursor_point.col, app.cursor_style);
        }
        lines.push(to_rline(&cells));
    }

    frame.render_widget(Paragraph::new(Text::from(lines)), area);
    active.then_some(Viewport {
        area,
        top,
        prompt_row: scrollback_end,
    })
}

fn apply_spell_highlight(cells: &mut [(char, Style)], range: Option<(usize, usize)>, style: Style) {
    let Some((start, end)) = range else {
        return;
    };
    for cell in cells.iter_mut().take(end).skip(start) {
        cell.1 = style;
    }
}

/// Underline live misspellings without changing the word's foreground or
/// background, so it composes with search and `M-$` highlighting.
fn apply_flyspell(
    cells: &mut [(char, Style)],
    ranges: &[(usize, usize)],
    style: Style,
    curly: bool,
) {
    for &(start, end) in ranges {
        let end = end.min(cells.len());
        for cell in cells.iter_mut().take(end).skip(start) {
            cell.1.underline = true;
            cell.1.curly_underline = curly;
            if style.underline_color.is_some() {
                cell.1.underline_color = style.underline_color;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use emacs::buffer::{Color, Pos, Style};
    use emacs::search::{Search, SearchDirection};

    #[test]
    fn wraps_cells_without_losing_characters() {
        let cells: Vec<(char, Style)> = "abcdef".chars().map(|c| (c, Style::default())).collect();
        let chunks = wrap_cells(&cells, 4);
        assert_eq!(chunks.len(), 2);
        let text: String = chunks.iter().flatten().map(|(c, _)| *c).collect();
        assert_eq!(text, "abcdef");
        assert_eq!(chunks[0].len(), 4);
        assert_eq!(chunks[1].len(), 2);
    }

    #[test]
    fn wrap_position_maps_cursor_to_visual_row() {
        assert_eq!(wrap_position(0, 4), (0, 0));
        assert_eq!(wrap_position(3, 4), (0, 3));
        assert_eq!(wrap_position(4, 4), (1, 0));
        assert_eq!(wrap_position(7, 4), (1, 3));
    }

    #[test]
    fn bottom_anchored_window_stays_put_within_wrapped_prompt() {
        // A three-row prompt ending at display row 24 stays fully visible as
        // the cursor moves from its start to its end.
        assert_eq!(display_top(13, 25, 10, 22, true), 15);
        assert_eq!(display_top(13, 25, 10, 24, true), 15);
        // Moving above the window's top edge does scroll it.
        assert_eq!(display_top(13, 25, 10, 14, true), 14);
    }

    #[test]
    fn window_scrolls_only_at_the_edges() {
        assert_eq!(display_top(5, 25, 10, 5, false), 5);
        assert_eq!(display_top(5, 25, 10, 14, false), 5);
        assert_eq!(display_top(5, 25, 10, 16, false), 7);
    }

    #[test]
    fn cursor_style_is_independent_of_the_text_under_it() {
        let mut cells = vec![('a', Style::fg(Color::Green).bold())];
        let cursor = Style::fg(Color::Black).bg(Color::Yellow);
        place_cursor(&mut cells, 0, cursor);
        assert_eq!(cells[0].1, cursor);
    }

    #[test]
    fn isearch_cursor_sits_at_the_match_edge() {
        let mut search = Search::default();
        search.active = true;
        search.direction = SearchDirection::Forward;
        search.match_end = Some(Pos::new(0, 4));
        assert_eq!(display_point(&search, Pos::new(0, 0)), Pos::new(0, 4));
        search.direction = SearchDirection::Backward;
        assert_eq!(display_point(&search, Pos::new(0, 0)), Pos::new(0, 0));
    }

    #[test]
    fn isearch_uses_lazy_highlight_for_other_matches() {
        let mut cells = vec![('a', Style::default()); 8];
        let lazy = Style::fg(Color::White).bg(Color::Rgb(0x66, 0x8b, 0x8b));
        let isearch = Style::fg(Color::Rgb(0x8b, 0x23, 0x23)).bg(Color::Rgb(0xee, 0x79, 0x9f));
        let highlights = vec![(Pos::new(0, 0), 2), (Pos::new(0, 4), 2)];
        apply_highlights(
            &mut cells,
            0,
            &highlights,
            Some((Pos::new(0, 0), 2)),
            lazy,
            isearch,
        );
        assert_eq!(cells[0].1.bg, isearch.bg);
        assert_eq!(cells[0].1.color, isearch.color);
        assert_eq!(cells[4].1.bg, lazy.bg);
        assert_eq!(cells[4].1.color, Style::default().color);
    }

    #[test]
    fn flyspell_underline_preserves_text_style() {
        let mut cells = vec![('a', Style::fg(Color::Green))];
        let style = Style::default().underline().underline_color(Color::Red);
        apply_flyspell(&mut cells, &[(0, 1)], style, true);
        assert!(cells[0].1.underline);
        assert!(cells[0].1.curly_underline);
        assert_eq!(cells[0].1.underline_color, Some(Color::Red));
        assert_eq!(cells[0].1.color, Color::Green);
    }

    #[test]
    fn flyspell_underline_style_can_be_straight() {
        let mut cells = vec![('a', Style::default())];
        let style = Style::default().underline().underline_color(Color::Red);
        apply_flyspell(&mut cells, &[(0, 1)], style, false);
        assert!(cells[0].1.underline);
        assert!(!cells[0].1.curly_underline);
        assert_eq!(cells[0].1.underline_color, Some(Color::Red));
    }
}
