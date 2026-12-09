//! Shared ratatui rendering helpers.
//!
//! Programs keep their own layout and widgets; these helpers translate the
//! editor's UI-independent [`Style`] and [`Line`] types into ratatui cells.

use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color as RColor, Modifier, Style as RStyle};
use ratatui::text::{Line as RLine, Span as RSpan, Text};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use crate::buffer::{Buffer, Color, Line, Pos, Style};
use crate::search::{Search, SearchDirection};
use crate::window::{Divider, SplitAxis, WindowId, WindowTree};

/// Ratatui's first unused modifier bit, used to request a wavy underline.
///
/// Only the ANSI backend interprets this bit; other backends see the
/// accompanying `UNDERLINED` bit and draw a plain underline.
pub const UNDERCURL: Modifier = Modifier::from_bits_retain(0b0010_0000_0000);

/// Where to draw the point. During a forward isearch Emacs leaves point at the
/// end of the match; backward searches leave it at the beginning.
pub fn display_point(search: &Search, point: Pos) -> Pos {
    if search.active && search.direction == SearchDirection::Forward {
        search.match_end.unwrap_or(point)
    } else {
        point
    }
}

/// Split `cells` into hard-wrapped display rows, preserving every character.
pub fn wrap_cells(cells: &[(char, Style)], width: usize) -> Vec<Vec<(char, Style)>> {
    if width == 0 {
        return vec![cells.to_vec()];
    }
    if cells.is_empty() {
        return vec![Vec::new()];
    }
    cells.chunks(width).map(|chunk| chunk.to_vec()).collect()
}

/// The visual row and column of `col` when wrapped at `width`.
pub fn wrap_position(col: usize, width: usize) -> (usize, usize) {
    match col.checked_div(width) {
        Some(row) => (row, col % width),
        None => (0, col),
    }
}

/// The first display row to draw. When the logical window reaches the end of
/// the buffer, anchor the display to the bottom so a wrapping prompt stays
/// fully visible while point moves within it.
pub fn display_top(
    scroll: usize,
    total: usize,
    height: usize,
    cursor: usize,
    bottom_anchored: bool,
) -> usize {
    let mut top = scroll.min(total.saturating_sub(1));
    if bottom_anchored {
        top = total.saturating_sub(height);
    }
    if cursor < top {
        top = cursor;
    }
    if cursor >= top + height {
        top = cursor + 1 - height;
    }
    top
}

/// The first display row a buffer's window would show at `height` rows, using
/// the same prompt and bottom-anchoring rules as the renderer.
pub fn buffer_display_top(buffer: &Buffer, height: usize) -> usize {
    let height = height.max(1);
    let width = buffer.width().max(1);
    let prompt_row = buffer.last_row();
    let (total, cursor_display) = if buffer.is_irc() {
        let prompt_height = buffer.line(prompt_row).char_len().div_ceil(width).max(1);
        let point = buffer.point();
        let cursor = if point.row == prompt_row {
            prompt_row + point.col / width
        } else {
            point.row
        };
        (prompt_row + prompt_height, cursor)
    } else {
        (buffer.len(), buffer.point().row)
    };
    let bottom_anchored = buffer.is_irc() && buffer.scroll() + height >= buffer.len();
    display_top(
        buffer.scroll(),
        total,
        height,
        cursor_display,
        bottom_anchored,
    )
}

/// Compose an activity entry's style over the (reversed) mode-line base:
/// keywords bold, our-mentioned nicks un-reversed so they stand out.
pub fn track_style(base: RStyle, style: Style) -> RStyle {
    let mut out = base;
    if style.bold {
        out = out.add_modifier(Modifier::BOLD);
    }
    if style.reverse {
        out = out.remove_modifier(Modifier::REVERSED);
    }
    out
}

pub fn line_cells(line: &Line) -> Vec<(char, Style)> {
    let mut cells = Vec::new();
    for span in &line.spans {
        for ch in span.text.chars() {
            // Control characters (tabs, etc.) occupy no cell in ratatui but
            // the terminal may still act on them; show a space instead so every
            // character is exactly one cell and column math stays aligned.
            let ch = if ch.is_control() { ' ' } else { ch };
            cells.push((ch, span.style));
        }
    }
    cells
}

pub fn apply_highlights(
    cells: &mut [(char, Style)],
    row: usize,
    highlights: &[(Pos, usize)],
    current: Option<(Pos, usize)>,
    lazy: Style,
    isearch: Style,
) {
    for (pos, len) in highlights {
        if pos.row != row {
            continue;
        }
        let is_current = current
            .is_some_and(|(cpos, clen)| cpos.row == pos.row && cpos.col == pos.col && clen == *len);
        for i in pos.col..(pos.col + len).min(cells.len()) {
            cells[i].1.reverse = false;
            if is_current {
                cells[i].1.color = isearch.color;
                cells[i].1.bg = isearch.bg;
            } else {
                cells[i].1.bg = lazy.bg;
            }
        }
    }
}

/// Set the background of the given ranges, leaving each cell's foreground.
pub fn apply_background(
    cells: &mut [(char, Style)],
    row: usize,
    ranges: &[(Pos, usize)],
    bg: Color,
) {
    for (pos, len) in ranges {
        if pos.row != row {
            continue;
        }
        for i in pos.col..(pos.col + len).min(cells.len()) {
            cells[i].1.bg = bg;
        }
    }
}

pub fn place_cursor(cells: &mut Vec<(char, Style)>, col: usize, style: Style) {
    if col < cells.len() {
        cells[col].1 = style;
    } else {
        cells.push((' ', style));
    }
}

pub fn to_rline(cells: &[(char, Style)]) -> RLine<'static> {
    let mut spans: Vec<RSpan> = Vec::new();
    let mut current = String::new();
    let mut current_style: Option<Style> = None;
    for (ch, style) in cells {
        match current_style {
            Some(s) if s == *style => current.push(*ch),
            Some(s) => {
                spans.push(RSpan::styled(std::mem::take(&mut current), rstyle(s)));
                current.push(*ch);
                current_style = Some(*style);
            }
            None => {
                current.push(*ch);
                current_style = Some(*style);
            }
        }
    }
    if let Some(s) = current_style {
        spans.push(RSpan::styled(current, rstyle(s)));
    }
    RLine::from(spans)
}

pub fn rstyle(style: Style) -> RStyle {
    let mut out = RStyle::default().fg(rcolor(style.color));
    if style.bg != Color::Default {
        out = out.bg(rcolor(style.bg));
    }
    if style.bold {
        out = out.add_modifier(Modifier::BOLD);
    }
    if style.italic {
        out = out.add_modifier(Modifier::ITALIC);
    }
    if style.underline || style.curly_underline {
        out = out.add_modifier(Modifier::UNDERLINED);
    }
    if style.curly_underline {
        out = out.add_modifier(UNDERCURL);
    }
    if let Some(color) = style.underline_color {
        out = out.underline_color(rcolor(color));
    }
    if style.strikethrough {
        out = out.add_modifier(Modifier::CROSSED_OUT);
    }
    if style.dim {
        out = out.add_modifier(Modifier::DIM);
    }
    if style.reverse {
        out = out.add_modifier(Modifier::REVERSED);
    }
    out
}

/// Lay out a window tree into `(window id, buffer area, mode-line area)`
/// panes, collecting the draggable dividers.
pub fn collect_panes(
    tree: &WindowTree,
    area: Rect,
    path: &mut Vec<usize>,
    out: &mut Vec<(WindowId, Rect, Rect)>,
    dividers: &mut Vec<Divider>,
) {
    match tree {
        WindowTree::Leaf(id) => {
            let rows = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).split(area);
            out.push((*id, rows[0], rows[1]));
        }
        WindowTree::Split {
            axis,
            first_weight,
            second_weight,
            first,
            second,
        } => {
            let chunks = match axis {
                SplitAxis::Below => Layout::vertical([
                    Constraint::Fill(*first_weight),
                    Constraint::Fill(*second_weight),
                ])
                .split(area),
                SplitAxis::Right => Layout::horizontal([
                    Constraint::Fill(*first_weight),
                    Constraint::Length(1),
                    Constraint::Fill(*second_weight),
                ])
                .split(area),
            };
            let divider_rect = match axis {
                SplitAxis::Below => Rect {
                    x: chunks[0].x,
                    y: chunks[0].y + chunks[0].height.saturating_sub(1),
                    width: chunks[0].width,
                    height: 1,
                },
                SplitAxis::Right => chunks[1],
            };
            dividers.push(Divider {
                axis: *axis,
                rect: divider_rect,
                container: area,
                path: path.clone(),
            });
            path.push(0);
            collect_panes(first, chunks[0], path, out, dividers);
            path.pop();
            path.push(1);
            let second_area = match axis {
                SplitAxis::Below => chunks[1],
                SplitAxis::Right => chunks[2],
            };
            collect_panes(second, second_area, path, out, dividers);
            path.pop();
        }
    }
}

/// The pane layout for one frame, plus the minibuffer area.
pub struct FrameLayout {
    pub panes: Vec<(WindowId, Rect, Rect)>,
    pub dividers: Vec<Divider>,
    pub minibuffer: Rect,
}

/// Split a frame into panes, mode lines, dividers, and the minibuffer.
pub fn layout_frame(area: Rect, tree: &WindowTree, minibuffer_height: u16) -> FrameLayout {
    let rows = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length(minibuffer_height.max(1)),
    ])
    .split(area);
    let mut panes = Vec::new();
    let mut dividers = Vec::new();
    let mut path = Vec::new();
    collect_panes(tree, rows[0], &mut path, &mut panes, &mut dividers);
    FrameLayout {
        panes,
        dividers,
        minibuffer: rows[1],
    }
}

/// The common fields of a window mode line.
pub struct ModeLineView<'a> {
    pub number: Option<u8>,
    pub name: &'a str,
    pub mode: &'a str,
    pub line: usize,
    pub minor: &'a str,
    pub active: bool,
}

/// Draw a window's mode line, with optional program-specific extras.
pub fn draw_mode_line(
    frame: &mut Frame,
    area: Rect,
    view: ModeLineView<'_>,
    extra: impl FnOnce(&mut Vec<RSpan>, RStyle),
) {
    let base = if view.active {
        RStyle::default().add_modifier(Modifier::REVERSED)
    } else {
        RStyle::default().add_modifier(Modifier::REVERSED | Modifier::DIM)
    };
    let number = view
        .number
        .map(|number| number.to_string())
        .unwrap_or_else(|| "-".to_string());
    let mut spans = vec![RSpan::styled(
        format!(
            " {number}  {}  ({}){}  L{} ",
            view.name, view.mode, view.minor, view.line
        ),
        base,
    )];
    extra(&mut spans, base);
    frame.render_widget(Paragraph::new(RLine::from(spans)).style(base), area);
}

/// Draw the vertical divider between side-by-side windows.
pub fn draw_vertical_border(frame: &mut Frame, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let lines = vec![RLine::from("│"); area.height as usize];
    frame.render_widget(Paragraph::new(Text::from(lines)), area);
}

const DIGIT_PATTERNS: [[&str; 5]; 10] = [
    ["███", "█ █", "█ █", "█ █", "███"],
    [" █ ", "██ ", " █ ", " █ ", "███"],
    ["███", "  █", "███", "█  ", "███"],
    ["███", "  █", "███", "  █", "███"],
    ["█ █", "█ █", "███", "  █", "  █"],
    ["███", "█  ", "███", "  █", "███"],
    ["███", "█  ", "███", "█ █", "███"],
    ["███", "  █", "  █", "  █", "  █"],
    ["███", "█ █", "███", "█ █", "███"],
    ["███", "█ █", "███", "  █", "███"],
];

pub fn window_number_style(cursor: Style) -> Style {
    Style {
        color: cursor.bg,
        bg: cursor.color,
        ..cursor
    }
}

/// Draw large window numbers over each pane, used by the idle `M-g` overlay.
pub fn draw_window_numbers<F>(
    frame: &mut Frame,
    cursor_style: Style,
    panes: &[(WindowId, Rect, Rect)],
    number: F,
) where
    F: Fn(WindowId) -> Option<u8>,
{
    let style = rstyle(window_number_style(cursor_style));
    for &(id, area, _) in panes {
        let Some(number) = number(id) else {
            continue;
        };
        let pattern = &DIGIT_PATTERNS[usize::from(number)];
        if area.width >= 3 && area.height >= 5 {
            let x = area.x + (area.width - 3) / 2;
            let y = area.y + (area.height - 5) / 2;
            let lines: Vec<RLine> = pattern
                .iter()
                .map(|row| RLine::from(RSpan::styled((*row).to_string(), style)))
                .collect();
            frame.render_widget(Paragraph::new(Text::from(lines)), Rect::new(x, y, 3, 5));
        } else if area.width > 0 && area.height > 0 {
            let x = area.x + (area.width - 1) / 2;
            let y = area.y + (area.height - 1) / 2;
            frame.render_widget(
                Paragraph::new(number.to_string()).style(style),
                Rect::new(x, y, 1, 1),
            );
        }
    }
}

/// Everything the shared minibuffer renderer needs.
pub struct MinibufferView<'a> {
    /// The active prompt as `(prompt line, cursor column, candidates, selected
    /// index)`.
    pub prompt: Option<(String, usize, Vec<String>, usize)>,
    /// `dabbrev-completion` candidates shown until the next key.
    pub completions: Option<&'a [String]>,
    pub search: &'a Search,
    pub message: Option<&'a str>,
    /// Where to draw point in a non-prompt message.
    pub message_cursor: Option<usize>,
    pub cursor_style: Style,
    /// Whether to draw the cursor inside the prompt input.
    pub show_prompt_cursor: bool,
    /// Draw the prompt line below its candidates, keeping it at the bottom of
    /// the minibuffer.
    pub prompt_below_candidates: bool,
}

/// Draw the minibuffer: the active prompt, the isearch query, or an echo-area
/// message.
pub fn draw_minibuffer(frame: &mut Frame, area: Rect, view: MinibufferView<'_>) {
    if let Some((prompt, cursor, candidates, selected)) = view.prompt {
        let mut cells: Vec<(char, Style)> = prompt.chars().map(|c| (c, Style::default())).collect();
        if view.show_prompt_cursor {
            place_cursor(&mut cells, cursor, view.cursor_style);
        }
        let prompt_line = to_rline(&cells);
        let candidate_lines: Vec<RLine> = candidates
            .iter()
            .enumerate()
            .map(|(i, candidate)| {
                let style = if i == selected {
                    RStyle::default().add_modifier(Modifier::REVERSED)
                } else {
                    RStyle::default()
                };
                RLine::from(RSpan::styled(format!("  {candidate}"), style))
            })
            .collect();
        let mut lines: Vec<RLine> = Vec::with_capacity(candidates.len() + 1);
        if view.prompt_below_candidates {
            let pad = (area.height as usize).saturating_sub(candidate_lines.len() + 1);
            for _ in 0..pad {
                lines.push(RLine::from(""));
            }
            lines.extend(candidate_lines);
            lines.push(prompt_line);
        } else {
            lines.push(prompt_line);
            lines.extend(candidate_lines);
        }
        frame.render_widget(Paragraph::new(Text::from(lines)), area);
        return;
    }

    if let Some(candidates) = view.completions {
        let lines: Vec<RLine> = candidates
            .iter()
            .take(5)
            .map(|candidate| RLine::from(RSpan::raw(format!("  {candidate}"))))
            .collect();
        frame.render_widget(Paragraph::new(Text::from(lines)), area);
        return;
    }

    if view.search.active {
        let prefix = match view.search.direction {
            SearchDirection::Forward => "I-search",
            SearchDirection::Backward => "I-search backward",
        };
        let suffix = if view.search.failed { " [failing]" } else { "" };
        let text = format!("{prefix}: {}{suffix}", view.search.query);
        frame.render_widget(Paragraph::new(text), area);
        return;
    }

    if let Some(cursor) = view.message_cursor {
        let text = view.message.unwrap_or_default();
        let mut cells: Vec<(char, Style)> = text.chars().map(|c| (c, Style::default())).collect();
        place_cursor(&mut cells, cursor, view.cursor_style);
        frame.render_widget(Paragraph::new(to_rline(&cells)), area);
        return;
    }

    frame.render_widget(Paragraph::new(view.message.unwrap_or_default()), area);
}

pub fn rcolor(color: Color) -> RColor {
    match color {
        Color::Default => RColor::Reset,
        Color::Black => RColor::Black,
        Color::Red => RColor::Red,
        Color::Green => RColor::Green,
        Color::Yellow => RColor::Yellow,
        Color::Blue => RColor::Blue,
        Color::Magenta => RColor::Magenta,
        Color::Cyan => RColor::Cyan,
        Color::Gray => RColor::Gray,
        Color::DarkGray => RColor::DarkGray,
        Color::LightRed => RColor::LightRed,
        Color::LightGreen => RColor::LightGreen,
        Color::LightYellow => RColor::LightYellow,
        Color::LightBlue => RColor::LightBlue,
        Color::LightMagenta => RColor::LightMagenta,
        Color::LightCyan => RColor::LightCyan,
        Color::White => RColor::White,
        Color::Rgb(r, g, b) => RColor::Rgb(r, g, b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_layout_splits_panes_and_minibuffer() {
        let layout = layout_frame(Rect::new(0, 0, 80, 24), &WindowTree::Leaf(1), 2);
        assert_eq!(layout.minibuffer, Rect::new(0, 22, 80, 2));
        assert_eq!(layout.panes.len(), 1);
        let (id, buffer_area, mode_area) = layout.panes[0];
        assert_eq!(id, 1);
        assert_eq!(buffer_area, Rect::new(0, 0, 80, 21));
        assert_eq!(mode_area, Rect::new(0, 21, 80, 1));
        assert!(layout.dividers.is_empty());
    }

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
    fn control_chars_render_as_spaces() {
        let cells = line_cells(&Line::plain("a\tb"));
        assert_eq!(cells.len(), 3);
        assert_eq!(cells[1].0, ' ');
    }

    #[test]
    fn window_number_style_swaps_foreground_and_background() {
        let cursor = Style::fg(Color::Black).bg(Color::Yellow);
        let style = window_number_style(cursor);
        assert_eq!(style.color, Color::Yellow);
        assert_eq!(style.bg, Color::Black);
    }

    #[test]
    fn rstyle_carries_strikethrough() {
        let style = rstyle(Style::default().strikethrough());
        assert!(style.add_modifier.contains(Modifier::CROSSED_OUT));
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
    fn rstyle_maps_underline_color() {
        let style = Style::default().underline().underline_color(Color::Red);
        let rendered = rstyle(style);
        assert!(rendered.add_modifier.contains(Modifier::UNDERLINED));
        assert_eq!(rendered.underline_color, Some(RColor::Red));
    }

    #[test]
    fn rstyle_maps_curly_underline_to_both_bits() {
        let rendered = rstyle(Style::default().curly().underline_color(Color::Red));
        assert!(rendered.add_modifier.contains(Modifier::UNDERLINED));
        assert!(rendered.add_modifier.contains(UNDERCURL));
        assert_eq!(rendered.underline_color, Some(RColor::Red));
    }

    #[test]
    fn undercurl_uses_an_unclaimed_modifier_bit() {
        assert!(!Modifier::all().contains(UNDERCURL));
    }
}
