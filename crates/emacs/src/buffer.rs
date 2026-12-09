//! The buffer model shared by every program.
//!
//! `Buffer` stores styled lines plus an Emacs-style point, mark, mark ring,
//! and a visual-row scroll position. A buffer may be free text (the whole
//! buffer is editable, like `*scratch*`) or prompt-based (only the final
//! prompt line is editable, like an rcirc input line); the same model serves
//! Dired listings, file views, and IRC scrollback.

use std::collections::VecDeque;
use std::sync::Arc;

use crate::spell::WordTarget;

/// A position in a buffer: zero-based line (`row`) and character (`col`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, PartialOrd, Ord, Hash)]
pub struct Pos {
    pub row: usize,
    pub col: usize,
}

impl Pos {
    pub fn new(row: usize, col: usize) -> Self {
        Pos { row, col }
    }
}

/// A minimal, UI-independent color palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Color {
    #[default]
    Default,
    Black,
    Red,
    Green,
    Yellow,
    Blue,
    Magenta,
    Cyan,
    Gray,
    DarkGray,
    LightRed,
    LightGreen,
    LightYellow,
    LightBlue,
    LightMagenta,
    LightCyan,
    White,
    /// A 24-bit truecolor value.
    Rgb(u8, u8, u8),
}

impl Color {
    /// Parse a color name (e.g. `"yellow"`, `"light-blue"`) or `#rrggbb`.
    pub fn parse(name: &str) -> Option<Color> {
        let key: String = name
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect::<String>()
            .to_ascii_lowercase();
        let named = match key.as_str() {
            "default" => Color::Default,
            "black" => Color::Black,
            "red" => Color::Red,
            "green" => Color::Green,
            "yellow" => Color::Yellow,
            "blue" => Color::Blue,
            "magenta" => Color::Magenta,
            "cyan" => Color::Cyan,
            "gray" | "grey" => Color::Gray,
            "darkgray" | "darkgrey" => Color::DarkGray,
            "lightred" => Color::LightRed,
            "lightgreen" => Color::LightGreen,
            "lightyellow" => Color::LightYellow,
            "lightblue" => Color::LightBlue,
            "lightmagenta" => Color::LightMagenta,
            "lightcyan" => Color::LightCyan,
            "white" => Color::White,
            _ => {
                let hex = name.trim().strip_prefix('#')?;
                if hex.len() != 6 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
                    return None;
                }
                let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
                let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
                let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
                return Some(Color::Rgb(r, g, b));
            }
        };
        Some(named)
    }
}

/// A minimal, UI-independent text style.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Style {
    pub color: Color,
    /// Background color; `Color::Default` leaves the terminal default.
    pub bg: Color,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    /// Draw the underline with a wavy style where the terminal supports it.
    pub curly_underline: bool,
    /// Color of the underline, when the terminal supports it.
    pub underline_color: Option<Color>,
    pub strikethrough: bool,
    pub dim: bool,
    pub reverse: bool,
}

impl Style {
    pub const fn fg(color: Color) -> Self {
        Style {
            color,
            bg: Color::Default,
            bold: false,
            italic: false,
            underline: false,
            curly_underline: false,
            underline_color: None,
            strikethrough: false,
            dim: false,
            reverse: false,
        }
    }

    pub const fn bg(mut self, color: Color) -> Self {
        self.bg = color;
        self
    }

    pub const fn bold(mut self) -> Self {
        self.bold = true;
        self
    }

    pub const fn underline(mut self) -> Self {
        self.underline = true;
        self
    }

    pub const fn curly(mut self) -> Self {
        self.underline = true;
        self.curly_underline = true;
        self
    }

    pub const fn underline_color(mut self, color: Color) -> Self {
        self.underline_color = Some(color);
        self
    }

    pub const fn strikethrough(mut self) -> Self {
        self.strikethrough = true;
        self
    }

    pub const fn reverse(mut self) -> Self {
        self.reverse = true;
        self
    }

    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Style {
            color: Color::Rgb(r, g, b),
            bg: Color::Default,
            bold: false,
            italic: false,
            underline: false,
            curly_underline: false,
            underline_color: None,
            strikethrough: false,
            dim: false,
            reverse: false,
        }
    }
}

/// A styled run of text within a line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub text: String,
    pub style: Style,
}

impl Span {
    pub fn new(text: impl Into<String>, style: Style) -> Self {
        Span {
            text: text.into(),
            style,
        }
    }
}

/// A piece of a URL that was wrapped across display lines. Every piece keeps
/// the complete URL so it can be opened from any row it occupies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UrlPiece {
    /// Character column in this display line where the URL text begins.
    pub start: usize,
    /// Character column just past the URL text in this display line.
    pub end: usize,
    /// The complete URL, including the parts on other display lines.
    pub url: String,
    /// Whether this piece contains the first character of the URL.
    pub first: bool,
}

/// A single display line, made of one or more styled spans.
#[derive(Debug, Clone, Default)]
pub struct Line {
    pub spans: Vec<Span>,
    /// When wrapping, continuation lines are indented by this many columns
    /// (the width of the line's prefix, e.g. timestamp + `<nick> `).
    pub indent: usize,
    /// Absolute time (Unix epoch seconds) this line was produced, if known.
    /// Used only by the scrollback cache; not part of line equality.
    pub time: Option<i64>,
    /// URL pieces carried by this display row, when wrapping split a URL.
    /// Derived by `wrap`; not part of line equality.
    pub urls: Vec<UrlPiece>,
    /// Rule/separator lines (`--- ... ---`, read markers) stay on one display
    /// row and are never softened into multiple rows.
    pub no_wrap: bool,
    /// Original text, including any formatting control codes, when the line is
    /// re-rendered later (e.g. from the scrollback cache). Not part of line
    /// equality.
    pub source: Option<String>,
    /// The original unwrapped line, shared by every display row produced by
    /// `wrap`. Not part of line equality.
    logical: Option<Arc<Line>>,
}

impl PartialEq for Line {
    fn eq(&self, other: &Self) -> bool {
        self.spans == other.spans && self.indent == other.indent && self.no_wrap == other.no_wrap
    }
}

impl Eq for Line {}

impl Line {
    pub fn plain(text: impl Into<String>) -> Self {
        Line {
            spans: vec![Span::new(text, Style::default())],
            indent: 0,
            time: None,
            urls: Vec::new(),
            no_wrap: false,
            source: None,
            logical: None,
        }
    }

    pub fn styled(text: impl Into<String>, style: Style) -> Self {
        Line {
            spans: vec![Span::new(text, style)],
            indent: 0,
            time: None,
            urls: Vec::new(),
            no_wrap: false,
            source: None,
            logical: None,
        }
    }

    pub fn from_spans(spans: Vec<Span>) -> Self {
        Line {
            spans,
            indent: 0,
            time: None,
            urls: Vec::new(),
            no_wrap: false,
            source: None,
            logical: None,
        }
    }

    /// Keep the original text for later re-rendering, e.g. scrollback history.
    pub fn with_source(mut self, source: impl Into<String>) -> Self {
        self.source = Some(source.into());
        self
    }

    /// Set the continuation indent used when wrapping.
    pub fn indented(mut self, indent: usize) -> Self {
        self.indent = indent;
        self
    }

    /// Mark this as a separator/rule line that must never wrap.
    pub fn no_wrap(mut self) -> Self {
        self.no_wrap = true;
        self
    }

    pub fn text(&self) -> String {
        let mut out = String::new();
        for span in &self.spans {
            out.push_str(&span.text);
        }
        out
    }

    /// The line's text before it was wrapped for display.
    pub fn logical_text(&self) -> String {
        match &self.logical {
            Some(line) => line.text(),
            None => self.text(),
        }
    }

    pub fn chars(&self) -> Vec<char> {
        self.text().chars().collect()
    }

    pub fn char_len(&self) -> usize {
        self.spans.iter().map(|s| s.text.chars().count()).sum()
    }

    /// The URL under `col` on this display row: its character range and the
    /// complete URL text. Split-URL rows use their `urls` metadata.
    pub fn url_at(&self, col: usize) -> Option<(usize, usize, String)> {
        if let Some(piece) = self.urls.iter().find(|p| col >= p.start && col < p.end) {
            return Some((piece.start, piece.end, piece.url.clone()));
        }
        let chars = self.chars();
        let mut idx = 0;
        while idx < chars.len() {
            if chars[idx].is_whitespace() {
                idx += 1;
                continue;
            }
            let start = idx;
            while idx < chars.len() && !chars[idx].is_whitespace() {
                idx += 1;
            }
            // A split URL's fragments are covered by `urls`; don't mistake
            // one for a URL of its own.
            if self.urls.iter().any(|p| start < p.end && idx > p.start) {
                continue;
            }
            let token: String = chars[start..idx].iter().collect();
            let Some(url) = extract_url(&token) else {
                continue;
            };
            let byte = token.find(&url).unwrap_or(0);
            let url_start = start + token[..byte].chars().count();
            let url_end = url_start + url.chars().count();
            if col >= url_start && col < url_end {
                return Some((url_start, url_end, url));
            }
        }
        None
    }

    /// Word-wrap this line to `width` columns. Continuation lines are indented
    /// by `self.indent`. Returns the original line unchanged if it fits.
    ///
    /// Words are kept whole where possible. A URL that does not fit is wrapped
    /// across rows at exact width; every row keeps the full URL in `urls`, so
    /// it can still be opened as one link.
    pub fn wrap(&self, width: usize) -> Vec<Line> {
        if width == 0 || self.no_wrap {
            return vec![self.clone()];
        }
        let cells: Vec<(char, Style)> = self
            .spans
            .iter()
            .flat_map(|s| s.text.chars().map(move |c| (c, s.style)))
            .collect();
        if cells.len() <= width {
            return vec![self.clone()];
        }

        let logical: Arc<Line> = Arc::new(Line {
            spans: self.spans.clone(),
            indent: self.indent,
            time: self.time,
            urls: Vec::new(),
            no_wrap: false,
            source: None,
            logical: None,
        });
        let indent = self.indent.min(width.saturating_sub(1));
        let mut chunks: Vec<Chunk> = Vec::new();
        let mut start = 0;
        let mut limit = width;
        // On the first line, never break inside the prefix (columns < indent).
        let mut min_break = indent;
        while start < cells.len() {
            if cells.len() - start <= limit {
                chunks.push(Chunk::new(&cells[start..]));
                break;
            }
            let window_end = start + limit;
            // `brk` is the index just past the last space within the window.
            let brk = (start + 1..=window_end)
                .rev()
                .find(|&i| cells[i - 1].0 == ' ' && i > min_break);
            if let Some(i) = brk {
                chunks.push(Chunk::new(&cells[start..i - 1]));
                start = i;
            } else {
                // No space to break on inside the window. Identify the token
                // that runs past the edge.
                let word_start = (start..window_end)
                    .rev()
                    .find(|&i| cells[i].0 == ' ')
                    .map(|i| (i + 1).max(min_break))
                    .unwrap_or(start);
                let word_end = (word_start..cells.len())
                    .find(|&i| cells[i].0 == ' ')
                    .unwrap_or(cells.len());
                let token_text: String = cells[word_start..word_end]
                    .iter()
                    .map(|(c, _)| *c)
                    .collect();
                if let Some(url) = extract_url(&token_text) {
                    if word_start > start && word_start > min_break {
                        // Give the URL a fresh row instead of letting it run
                        // past the edge of the current one. If the URL is the
                        // whole message, keep it on the prefix's row so an
                        // URL-only post doesn't leave a blank first line.
                        chunks.push(Chunk::new(&cells[start..word_start]));
                        start = word_start;
                        limit = width.saturating_sub(indent);
                        min_break = 0;
                        continue;
                    }
                    if word_end - start <= limit {
                        chunks.push(Chunk::new(&cells[start..word_end]));
                    } else {
                        let url_start = word_start
                            + token_text[..token_text.find(&url).unwrap_or(0)]
                                .chars()
                                .count();
                        let url_end = url_start + url.chars().count();
                        let mut seg_start = start;
                        while seg_start < word_end {
                            let seg_end = (seg_start + limit).min(word_end);
                            let piece_start = seg_start.max(url_start);
                            let piece_end = seg_end.min(url_end);
                            let mut urls = Vec::new();
                            if piece_start < piece_end {
                                urls.push(UrlPiece {
                                    start: piece_start - seg_start,
                                    end: piece_end - seg_start,
                                    url: url.clone(),
                                    first: url_start >= seg_start && url_start < seg_end,
                                });
                            }
                            chunks.push(Chunk {
                                cells: &cells[seg_start..seg_end],
                                urls,
                            });
                            seg_start = seg_end;
                            limit = width.saturating_sub(indent);
                        }
                    }
                    start = (word_end + 1).min(cells.len());
                } else if word_start > start {
                    chunks.push(Chunk::new(&cells[start..word_start]));
                    start = word_start;
                } else {
                    chunks.push(Chunk::new(&cells[start..window_end]));
                    start = window_end;
                }
            }
            limit = width.saturating_sub(indent);
            min_break = 0;
        }

        let mut lines: Vec<Line> = chunks
            .into_iter()
            .enumerate()
            .map(|(i, mut chunk)| {
                if i > 0 && indent > 0 {
                    for piece in &mut chunk.urls {
                        piece.start += indent;
                        piece.end += indent;
                    }
                }
                let mut line = cells_to_line(chunk.cells);
                if i > 0 && indent > 0 {
                    let mut spans = vec![Span::new(" ".repeat(indent), Style::default())];
                    spans.append(&mut line.spans);
                    line = Line::from_spans(spans);
                }
                line.urls = chunk.urls;
                line
            })
            .collect();
        for line in &mut lines {
            line.logical = Some(logical.clone());
        }
        lines
    }
}

/// A slice of cells that will become one display line, plus the URL pieces it
/// carries (with columns relative to the slice).
struct Chunk<'a> {
    cells: &'a [(char, Style)],
    urls: Vec<UrlPiece>,
}

impl<'a> Chunk<'a> {
    fn new(cells: &'a [(char, Style)]) -> Self {
        Chunk {
            cells,
            urls: Vec::new(),
        }
    }
}

/// Maps every row before a rewrap to the row that now holds the same chunk.
/// Rows past the end map to the last row.
#[derive(Debug, Clone, Default)]
pub struct RowMap {
    rows: Vec<usize>,
}

impl RowMap {
    pub fn get(&self, row: usize) -> usize {
        self.rows
            .get(row)
            .copied()
            .unwrap_or_else(|| self.rows.last().copied().unwrap_or(0))
    }
}

/// Extract an http(s) URL from a whitespace-delimited token.
pub fn extract_url(token: &str) -> Option<String> {
    let start = token.find("http://").or_else(|| token.find("https://"))?;
    let trimmed = token[start..].trim_end_matches(|c: char| {
        matches!(
            c,
            ')' | '>' | ',' | '.' | ';' | '"' | '\'' | ']' | '}' | '\u{1}'
        )
    });
    (trimmed.len() > "https://".len()).then(|| trimmed.to_string())
}

fn cells_to_line(cells: &[(char, Style)]) -> Line {
    let mut spans: Vec<Span> = Vec::new();
    let mut cur = String::new();
    let mut cur_style: Option<Style> = None;
    for (ch, style) in cells {
        match cur_style {
            Some(s) if s == *style => cur.push(*ch),
            Some(_) => {
                if !cur.is_empty() {
                    spans.push(Span::new(std::mem::take(&mut cur), cur_style.unwrap()));
                }
                cur.push(*ch);
                cur_style = Some(*style);
            }
            None => {
                cur.push(*ch);
                cur_style = Some(*style);
            }
        }
    }
    if let Some(style) = cur_style {
        if !cur.is_empty() {
            spans.push(Span::new(cur, style));
        }
    }
    Line::from_spans(spans)
}

/// The maximum number of entries kept in the mark ring.
const MARK_RING_MAX: usize = 16;

/// A prior state of the input line, used to undo edits.
#[derive(Debug, Clone)]
struct InputUndo {
    text: String,
    /// Point as an offset from the prompt, so scrollback arriving between an
    /// edit and its undo cannot move it.
    col: usize,
}

/// The buffer model: styled lines plus point, mark, and visual scroll state.
///
/// With `prompt` set, the final line is the editable input line and editing is
/// only allowed there (an IRC buffer). Without it, the whole buffer is
/// editable unless marked read-only.
#[derive(Debug, Clone)]
pub struct Buffer {
    lines: Vec<Line>,
    prompt: Option<String>,
    prompt_len: usize,
    prompt_style: Style,
    point: Pos,
    mark: Option<Pos>,
    /// Former marks, most recent first (Emacs's buffer-local `mark-ring`).
    mark_ring: VecDeque<Pos>,
    /// Top line of the view.
    scroll: usize,
    /// Wrapped row within the top line, when a wrapped line is taller than the
    /// window.
    scroll_sub: usize,
    /// Wrap width in cells, used for visual-row scrolling.
    width: usize,
    read_only: bool,
    undo: Vec<InputUndo>,
    redo: Vec<InputUndo>,
}

impl Default for Buffer {
    fn default() -> Self {
        Buffer::new()
    }
}

impl Buffer {
    /// An empty, editable free-text buffer holding a single blank line.
    pub fn new() -> Self {
        Buffer {
            lines: vec![Line::plain("")],
            prompt: None,
            prompt_len: 0,
            prompt_style: Style::default(),
            point: Pos::new(0, 0),
            mark: None,
            mark_ring: VecDeque::new(),
            scroll: 0,
            scroll_sub: 0,
            width: 80,
            read_only: false,
            undo: Vec::new(),
            redo: Vec::new(),
        }
    }

    /// An IRC-style buffer whose final line is an editable prompt.
    pub fn with_prompt(prompt: impl Into<String>) -> Self {
        let prompt = prompt.into();
        let prompt_len = prompt.chars().count();
        let prompt_style = Style::fg(Color::Green).bold();
        Buffer {
            lines: vec![Line::styled(prompt.clone(), prompt_style)],
            prompt: Some(prompt),
            prompt_len,
            prompt_style,
            point: Pos::new(0, prompt_len),
            mark: None,
            mark_ring: VecDeque::new(),
            scroll: 0,
            scroll_sub: 0,
            width: 80,
            read_only: false,
            undo: Vec::new(),
            redo: Vec::new(),
        }
    }

    /// A free text buffer with no prompt (the whole buffer is editable).
    pub fn text() -> Self {
        Buffer::new()
    }

    /// A read-only buffer from the given lines (listings, file views).
    pub fn read_only_from(lines: Vec<Line>) -> Self {
        let mut buffer = Buffer::new();
        buffer.set_content(lines);
        buffer.read_only = true;
        buffer
    }

    pub fn set_read_only(&mut self, read_only: bool) {
        self.read_only = read_only;
    }

    pub fn editable(&self) -> bool {
        if self.read_only {
            return false;
        }
        if !self.is_irc() {
            return true;
        }
        self.point.row == self.last_row() && self.point.col >= self.prompt_len
    }

    /// Replace all content.
    pub fn set_content(&mut self, lines: Vec<Line>) {
        self.lines = if lines.is_empty() {
            vec![Line::plain("")]
        } else {
            lines
        };
        self.undo.clear();
        self.redo.clear();
        self.point = Pos::new(0, 0);
        self.mark = None;
        self.mark_ring.clear();
        self.scroll = 0;
        self.scroll_sub = 0;
        self.clamp_point();
    }

    /// Replace the scrollback with cached `history`, keeping a fresh prompt
    /// line (used when preloading an rcirc buffer from the history cache).
    pub fn load_scrollback(&mut self, history: Vec<Line>) {
        let prompt = self.prompt.clone().unwrap_or_default();
        self.lines = Vec::with_capacity(history.len() + 1);
        self.lines.extend(history);
        self.lines.push(Line::styled(prompt, self.prompt_style));
        self.point = Pos::new(self.last_row(), self.prompt_len);
        self.mark = None;
        self.mark_ring.clear();
        self.scroll = 0;
        self.scroll_sub = 0;
        self.undo.clear();
        self.redo.clear();
    }

    /// Set the style used to render the prompt (e.g. `rcirc-prompt`).
    pub fn set_prompt_style(&mut self, style: Style) {
        self.prompt_style = style;
        if self.is_irc() {
            let input = self.input();
            self.input_set(&input);
        }
    }

    /// Whether this is an rcirc-style buffer with a prompt line.
    pub fn is_irc(&self) -> bool {
        self.prompt.is_some()
    }

    /// The minimum column point may occupy on `row`.
    fn min_col(&self, row: usize) -> usize {
        if self.is_irc() && row == self.last_row() {
            self.prompt_len
        } else {
            0
        }
    }

    pub fn prompt_len(&self) -> usize {
        self.prompt_len
    }

    pub fn len(&self) -> usize {
        self.lines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lines.len() == 1 && self.input().is_empty()
    }

    pub fn line(&self, row: usize) -> &Line {
        &self.lines[row]
    }

    pub fn line_text(&self, row: usize) -> String {
        self.lines[row].text()
    }

    /// Replace the line at `row` (used to redraw a single listing entry).
    pub fn set_line(&mut self, row: usize, line: Line) {
        if row < self.lines.len() {
            self.lines[row] = line;
        }
    }

    /// The inclusive range of display rows occupied by the wrapped URL that
    /// includes `row`. An unsplit URL occupies just `row`.
    pub fn url_run_rows(&self, row: usize, url: &str) -> (usize, usize) {
        let mut start = row;
        while start > 0 {
            let current_first = self.lines[start]
                .urls
                .iter()
                .any(|p| p.url == url && p.first);
            if current_first {
                break;
            }
            if self.lines[start - 1].urls.iter().any(|p| p.url == url) {
                start -= 1;
            } else {
                break;
            }
        }
        let mut end = row;
        while end + 1 < self.lines.len() {
            match self.lines[end + 1].urls.iter().find(|p| p.url == url) {
                Some(piece) if !piece.first => end += 1,
                _ => break,
            }
        }
        (start, end)
    }

    pub fn point(&self) -> Pos {
        self.point
    }

    pub fn scroll(&self) -> usize {
        self.scroll
    }

    pub fn scroll_sub(&self) -> usize {
        self.scroll_sub
    }

    /// The wrap width used for visual-row scrolling.
    pub fn width(&self) -> usize {
        self.width
    }

    /// Set the wrap width used for visual-row scrolling.
    pub fn set_width(&mut self, width: usize) {
        self.width = width.max(1);
        self.scroll_sub = self
            .scroll_sub
            .min(self.line_rows(self.scroll).saturating_sub(1));
    }

    /// Re-wrap every stored scrollback row to `width`, joining rows that came
    /// from the same source line. Prompt rows are left untouched, as are
    /// separator/rule lines. Returns the old-row to new-row mapping.
    pub fn rewrap_lines(&mut self, width: usize) -> RowMap {
        let old = std::mem::take(&mut self.lines);
        let old_len = old.len();
        if old_len == 0 {
            self.lines.push(Line::plain(""));
            return RowMap::default();
        }
        let prompt_at = if self.is_irc() { old_len - 1 } else { old_len };
        let mut new_lines: Vec<Line> = Vec::with_capacity(old_len);
        let mut map = vec![0usize; old_len];
        let mut i = 0;
        while i < prompt_at {
            let group_start = i;
            let source = old[i].logical.clone();
            let group_end = match &source {
                Some(source) => {
                    let mut j = i + 1;
                    while j < prompt_at
                        && old[j]
                            .logical
                            .as_ref()
                            .is_some_and(|other| Arc::ptr_eq(source, other))
                    {
                        j += 1;
                    }
                    j
                }
                None => i + 1,
            };
            let logical = match &source {
                Some(source) => (**source).clone(),
                None => old[i].clone(),
            };
            let rows = logical.wrap(width);
            let base = new_lines.len();
            let last = rows.len().saturating_sub(1);
            for (offset, slot) in map[group_start..group_end].iter_mut().enumerate() {
                *slot = base + offset.min(last);
            }
            new_lines.extend(rows);
            i = group_end;
        }
        for k in prompt_at..old_len {
            map[k] = new_lines.len();
            new_lines.push(old[k].clone());
        }
        self.lines = new_lines;

        let old_last = old_len - 1;
        self.point.row = map[self.point.row.min(old_last)];
        self.point.col = self.clamp_col(self.point.row, self.point.col);
        if let Some(mark) = self.mark {
            let row = map[mark.row.min(old_last)];
            self.mark = Some(Pos::new(row, self.clamp_col(row, mark.col)));
        }
        for i in 0..self.mark_ring.len() {
            let mark = self.mark_ring[i];
            let row = map[mark.row.min(old_last)];
            self.mark_ring[i] = Pos::new(row, self.clamp_col(row, mark.col));
        }
        self.scroll = map[self.scroll.min(old_last)];
        self.scroll_sub = 0;
        self.clamp_view();
        RowMap { rows: map }
    }

    /// Set the top of the view to wrapped row `sub` of `line`.
    pub fn set_view_top(&mut self, line: usize, sub: usize) {
        self.scroll = line.min(self.last_row());
        self.scroll_sub = sub.min(self.line_rows(self.scroll).saturating_sub(1));
    }

    /// Set the first visible line (top of the first wrapped row).
    pub fn set_scroll(&mut self, row: usize) {
        self.set_view_top(row, 0);
    }

    pub fn last_row(&self) -> usize {
        self.lines.len() - 1
    }

    /// Append a line of scrollback. For prompt buffers the prompt line always
    /// stays last, so the new line is inserted just before it.
    pub fn push_line(&mut self, line: Line) {
        if self.is_irc() {
            let at = self.last_row();
            self.lines.insert(at, line);
            if self.point.row >= at {
                self.point.row += 1;
            }
            if let Some(mark) = &mut self.mark {
                if mark.row >= at {
                    mark.row += 1;
                }
            }
        } else {
            self.lines.push(line);
        }
        self.clamp_view();
    }

    pub fn push_plain(&mut self, text: impl Into<String>) {
        self.push_line(Line::plain(text));
    }

    /// Insert a line at an arbitrary row, keeping point/scroll/mark attached
    /// to the same content.
    pub fn insert_line(&mut self, row: usize, line: Line) {
        let row = row.min(self.lines.len());
        self.lines.insert(row, line);
        if self.point.row >= row {
            self.point.row += 1;
        }
        if let Some(mark) = &mut self.mark {
            if mark.row >= row {
                mark.row += 1;
            }
        }
        if self.scroll >= row {
            self.scroll += 1;
        }
        self.clamp_view();
    }

    /// Remove the line at `row`, adjusting point/scroll/mark. Returns it.
    pub fn remove_line(&mut self, row: usize) -> Option<Line> {
        if row >= self.lines.len() {
            return None;
        }
        let removed = self.lines.remove(row);
        if self.lines.is_empty() {
            // A buffer always keeps at least one (possibly empty) line.
            self.lines.push(Line::plain(""));
        }
        let last = self.lines.len() - 1;
        if self.point.row > row {
            self.point.row -= 1;
        }
        self.point.row = self.point.row.min(last);
        self.point.col = self.clamp_col(self.point.row, self.point.col);
        if let Some(mark) = &mut self.mark {
            if mark.row > row {
                mark.row -= 1;
            }
            mark.row = mark.row.min(last);
        }
        if self.scroll > row {
            self.scroll -= 1;
        }
        self.clamp_view();
        Some(removed)
    }

    /// Drop the oldest `n` scrollback lines, adjusting point/scroll/mark.
    pub fn truncate_front(&mut self, n: usize) {
        if n == 0 || self.lines.len() <= 1 {
            return;
        }
        let n = n.min(self.lines.len() - 1);
        self.lines.drain(0..n);
        self.point.row = self.point.row.saturating_sub(n);
        self.scroll = self.scroll.saturating_sub(n);
        if let Some(mark) = &mut self.mark {
            mark.row = mark.row.saturating_sub(n);
        }
        self.clamp_view();
    }

    pub fn clear(&mut self) {
        if self.is_irc() {
            self.input_set("");
        } else {
            self.lines = vec![Line::plain("")];
        }
        self.scroll = 0;
        self.scroll_sub = 0;
        self.point = Pos::new(0, self.prompt_len);
        self.mark = None;
        self.mark_ring.clear();
        self.undo.clear();
        self.redo.clear();
    }

    /// The current input text (the prompt line after the prompt). Empty for
    /// free text buffers.
    pub fn input(&self) -> String {
        if !self.is_irc() {
            return String::new();
        }
        let chars = self.lines[self.last_row()].chars();
        chars[self.prompt_len.min(chars.len())..].iter().collect()
    }

    fn input_set(&mut self, text: &str) {
        let row = self.last_row();
        let prompt = self.prompt.clone().unwrap_or_default();
        self.lines[row] = Line::from_spans(vec![
            Span::new(prompt, self.prompt_style),
            Span::new(text, Style::default()),
        ]);
        self.point.col = self.point.col.max(self.prompt_len);
    }

    pub fn set_input(&mut self, text: &str) {
        if !self.is_irc() {
            return;
        }
        self.input_set(text);
        self.point = Pos::new(self.last_row(), self.prompt_len + text.chars().count());
        self.undo.clear();
        self.redo.clear();
    }

    /// Append `text` to the input line and leave point at the end.
    pub fn append_to_input(&mut self, text: &str) {
        if !self.is_irc() {
            return;
        }
        self.end_of_buffer();
        self.insert_str(text);
    }

    /// Record the current input line before an edit. Point is stored relative
    /// to the prompt so later scrollback insertions cannot invalidate it.
    fn record_input_undo(&mut self) {
        let entry = self.current_input_state();
        if self
            .undo
            .last()
            .is_some_and(|u| u.text == entry.text && u.col == entry.col)
        {
            return;
        }
        // A fresh edit ends the redo branch.
        self.redo.clear();
        Self::push_history(&mut self.undo, entry);
    }

    fn current_input_state(&self) -> InputUndo {
        let text = self.input();
        let col = if self.point.row == self.last_row() {
            self.point.col.saturating_sub(self.prompt_len)
        } else {
            // Point is in the scrollback: redo at the end of the input.
            text.chars().count()
        };
        InputUndo { text, col }
    }

    fn push_history(stack: &mut Vec<InputUndo>, entry: InputUndo) {
        const MAX_HISTORY: usize = 200;
        if stack.len() == MAX_HISTORY {
            stack.remove(0);
        }
        stack.push(entry);
    }

    fn restore_input_state(&mut self, entry: &InputUndo) {
        self.input_set(&entry.text);
        let len = entry.text.chars().count();
        self.point = Pos::new(self.last_row(), self.prompt_len + entry.col.min(len));
        self.mark = None;
        self.scroll_into_view();
    }

    /// Undo the most recent input-line edit. Returns `false` if there is
    /// nothing left to undo.
    pub fn undo(&mut self) -> bool {
        if !self.is_irc() {
            return false;
        }
        let Some(entry) = self.undo.pop() else {
            return false;
        };
        let current = self.current_input_state();
        Self::push_history(&mut self.redo, current);
        self.restore_input_state(&entry);
        true
    }

    /// Redo the most recently undone input-line edit. Returns `false` if
    /// there is nothing to redo.
    pub fn redo(&mut self) -> bool {
        if !self.is_irc() {
            return false;
        }
        let Some(entry) = self.redo.pop() else {
            return false;
        };
        let current = self.current_input_state();
        Self::push_history(&mut self.undo, current);
        self.restore_input_state(&entry);
        true
    }

    fn clamp_col(&self, row: usize, col: usize) -> usize {
        col.min(self.lines[row].char_len()).max(self.min_col(row))
    }

    pub fn set_point(&mut self, pos: Pos) {
        let row = pos.row.min(self.last_row());
        self.point = Pos::new(row, self.clamp_col(row, pos.col));
        self.scroll_into_view();
    }

    fn clamp_point(&mut self) {
        let row = self.point.row.min(self.last_row());
        self.point = Pos::new(row, self.clamp_col(row, self.point.col));
        self.clamp_view();
    }

    fn clamp_view(&mut self) {
        self.scroll = self.scroll.min(self.last_row());
        self.scroll_sub = self
            .scroll_sub
            .min(self.line_rows(self.scroll).saturating_sub(1));
    }

    fn clamped_pos(&self, pos: Pos) -> Pos {
        let row = pos.row.min(self.last_row());
        Pos::new(row, self.clamp_col(row, pos.col))
    }

    /// Wrapped rows a line occupies at the current width (an empty line is 1).
    /// Separator/rule lines are never wrapped by the renderer, even when they
    /// arrived at a wider wrap width than the current pane.
    fn line_rows(&self, line: usize) -> usize {
        if self.lines[line].no_wrap {
            return 1;
        }
        let n = self.lines[line].char_len();
        if n == 0 {
            1
        } else {
            n.div_ceil(self.width)
        }
    }

    /// The wrapped row of column `col` within its line.
    fn sub_of(&self, line: usize, col: usize) -> usize {
        (col / self.width).min(self.line_rows(line).saturating_sub(1))
    }

    /// Wrapped rows above the point (within its line, then earlier lines),
    /// capped at `at_most`.
    fn rows_above_point(&self, at_most: usize) -> usize {
        let mut rows = self.sub_of(self.point.row, self.point.col);
        let mut line = self.point.row;
        while rows < at_most && line > 0 {
            line -= 1;
            rows += self.line_rows(line);
        }
        rows.min(at_most)
    }

    /// Wrapped rows below the point (rest of its line, then later lines),
    /// capped at `at_most`.
    fn rows_below_point(&self, at_most: usize) -> usize {
        let mut rows =
            self.line_rows(self.point.row) - 1 - self.sub_of(self.point.row, self.point.col);
        let mut line = self.point.row;
        while rows < at_most && line < self.last_row() {
            line += 1;
            rows += self.line_rows(line);
        }
        rows.min(at_most)
    }

    /// The top line whose start leaves at least `target` wrapped rows above the
    /// point (the largest such line, so the scroll is minimal).
    fn top_line_for_margin(&self, target: usize) -> usize {
        let mut acc = self.sub_of(self.point.row, self.point.col);
        let mut line = self.point.row;
        while acc < target && line > 0 {
            line -= 1;
            acc += self.line_rows(line);
        }
        line
    }

    /// Wrapped rows from the view top down to the point.
    fn offset_from_top(&self) -> usize {
        if self.point.row < self.scroll {
            return 0;
        }
        let psub = self.sub_of(self.point.row, self.point.col);
        if self.point.row == self.scroll {
            return psub.saturating_sub(self.scroll_sub);
        }
        let mut off = self.line_rows(self.scroll) - self.scroll_sub;
        for l in (self.scroll + 1)..self.point.row {
            off += self.line_rows(l);
        }
        off + psub
    }

    /// The position `rows` wrapped rows below `(line, col)`.
    fn advance_forward(&self, line: usize, col: usize, rows: usize) -> (usize, usize) {
        let (mut line, mut col) = (line, col);
        let mut remaining = rows;
        while remaining > 0 {
            let len = self.lines[line].char_len();
            let sub = self.sub_of(line, col);
            let rows_below = self.line_rows(line) - 1 - sub;
            if remaining <= rows_below {
                col = (col + remaining * self.width).min(len);
                remaining = 0;
            } else {
                remaining -= rows_below + 1;
                if line >= self.last_row() {
                    col = len;
                    break;
                }
                line += 1;
                col = col.min(self.lines[line].char_len());
            }
        }
        (line, col)
    }

    /// The position `rows` wrapped rows above `(line, col)`.
    fn advance_backward(&self, line: usize, col: usize, rows: usize) -> (usize, usize) {
        let (mut line, mut col) = (line, col);
        let mut remaining = rows;
        while remaining > 0 {
            let sub = self.sub_of(line, col);
            if remaining <= sub {
                col = col.saturating_sub(remaining * self.width);
                remaining = 0;
            } else {
                remaining -= sub + 1;
                if line == 0 {
                    col = 0;
                    break;
                }
                let goal = col % self.width;
                line -= 1;
                let plen = self.lines[line].char_len();
                col = ((self.line_rows(line) - 1) * self.width + goal).min(plen);
            }
        }
        (line, col)
    }

    // ---- marks, region -----------------------------------------------------

    /// Set the mark at point, pushing the old active mark onto the ring.
    pub fn set_mark(&mut self) {
        if let Some(old) = self.mark {
            self.mark_ring.push_front(old);
            self.mark_ring.truncate(MARK_RING_MAX);
        }
        self.mark = Some(self.point);
    }

    /// Jump to the active mark and rotate the mark ring like `pop-mark`.
    ///
    /// Returns `None` when no mark is set, otherwise whether point was already
    /// at the mark before the jump.
    pub fn pop_to_mark(&mut self) -> Option<bool> {
        let mark = self.clamped_pos(self.mark?);
        let at_mark = self.point == mark;
        self.set_point(mark);
        if let Some(next) = self.mark_ring.pop_front() {
            self.mark = Some(self.clamped_pos(next));
            self.mark_ring.push_back(mark);
        } else {
            self.mark = Some(self.point);
        }
        Some(at_mark)
    }

    pub fn clear_mark(&mut self) {
        self.mark = None;
    }

    /// Swap point and mark. Returns `false` when no mark is set.
    pub fn exchange_point_and_mark(&mut self) -> bool {
        let Some(mark) = self.mark else {
            return false;
        };
        self.mark = Some(self.point);
        self.set_point(mark);
        true
    }

    pub fn region(&self) -> Option<(Pos, Pos)> {
        self.mark.map(|m| {
            if m <= self.point {
                (m, self.point)
            } else {
                (self.point, m)
            }
        })
    }

    pub fn region_text(&self) -> Option<String> {
        let (start, end) = self.region()?;
        Some(self.text_between(start, end))
    }

    pub fn text_between(&self, start: Pos, end: Pos) -> String {
        if start == end {
            return String::new();
        }
        let mut out = String::new();
        for row in start.row..=end.row {
            let chars = self.lines[row].chars();
            let from = if row == start.row { start.col } else { 0 };
            let to = if row == end.row { end.col } else { chars.len() };
            let from = from.min(chars.len());
            let to = to.min(chars.len());
            out.extend(&chars[from..to]);
            if row != end.row {
                out.push('\n');
            }
        }
        out
    }

    // ---- motion ------------------------------------------------------------

    pub fn forward_char(&mut self) {
        let row = self.point.row;
        let len = self.lines[row].char_len();
        if self.point.col < len {
            self.point.col += 1;
        } else if row < self.last_row() {
            self.point.row += 1;
            self.point.col = self.clamp_col(self.point.row, 0);
        }
        self.scroll_into_view();
    }

    pub fn backward_char(&mut self) {
        let row = self.point.row;
        if self.point.col > 0 {
            self.point.col -= 1;
            let min = self.min_col(row);
            if self.point.col < min {
                self.point.col = min;
            }
        } else if row > 0 {
            self.point.row -= 1;
            self.point.col = self.lines[self.point.row].char_len();
        }
        self.scroll_into_view();
    }

    pub fn next_line(&mut self) {
        if self.point.row < self.last_row() {
            self.point.row += 1;
            self.point.col = self.clamp_col(self.point.row, self.point.col);
        } else {
            self.point.col = self.lines[self.point.row].char_len();
        }
        self.scroll_into_view();
    }

    pub fn prev_line(&mut self) {
        if self.point.row > 0 {
            self.point.row -= 1;
            self.point.col = self.clamp_col(self.point.row, self.point.col);
        }
        self.scroll_into_view();
    }

    pub fn beginning_of_line(&mut self) {
        self.point.col = self.min_col(self.point.row);
    }

    pub fn end_of_line(&mut self) {
        self.point.col = self.lines[self.point.row].char_len();
        self.scroll_into_view();
    }

    pub fn beginning_of_buffer(&mut self) {
        self.point = Pos::new(0, 0);
        self.scroll = 0;
        self.scroll_sub = 0;
    }

    pub fn end_of_buffer(&mut self) {
        let row = self.last_row();
        self.point = Pos::new(row, self.lines[row].char_len());
        self.scroll_into_view();
    }

    /// Whether point is at the very end of the buffer (following new output).
    pub fn at_end(&self) -> bool {
        let row = self.last_row();
        self.point.row == row && self.point.col == self.lines[row].char_len()
    }

    pub fn forward_word(&mut self) {
        let chars = self.lines[self.point.row].chars();
        let mut col = self.point.col;
        let min = self.min_col(self.point.row);
        if col >= chars.len() {
            self.next_line();
            return;
        }
        while col < chars.len() && !is_word(chars[col]) {
            col += 1;
        }
        while col < chars.len() && is_word(chars[col]) {
            col += 1;
        }
        self.point.col = col.max(min);
        self.scroll_into_view();
    }

    pub fn backward_word(&mut self) {
        let chars = self.lines[self.point.row].chars();
        let min = self.min_col(self.point.row);
        let mut col = self.point.col;
        while col > min && !is_word(chars[col - 1]) {
            col -= 1;
        }
        while col > min && is_word(chars[col - 1]) {
            col -= 1;
        }
        self.point.col = col;
        self.scroll_into_view();
    }

    /// Scroll the view forward by `rows` wrapped screen rows (`C-v`), carrying
    /// the point along so it keeps its screen row.
    pub fn page_forward(&mut self, rows: usize) {
        let off = self.offset_from_top();
        let (l, c) = self.advance_forward(self.point.row, self.point.col, rows);
        self.point = Pos::new(l, c);
        let (vl, vc) = self.advance_backward(self.point.row, self.point.col, off);
        self.set_view_top(vl, vc / self.width);
    }

    /// Scroll the view backward by `rows` wrapped screen rows (`M-v`).
    pub fn page_backward(&mut self, rows: usize) {
        let off = self.offset_from_top();
        let (l, c) = self.advance_backward(self.point.row, self.point.col, rows);
        self.point = Pos::new(l, c);
        let (vl, vc) = self.advance_backward(self.point.row, self.point.col, off);
        self.set_view_top(vl, vc / self.width);
    }

    /// Keep point within a window `height` wrapped rows tall, with `margin`
    /// rows of padding: the view scrolls once point comes within `margin` rows
    /// of the top or bottom (Emacs' `scroll-margin`). `margin` 0 scrolls only
    /// at the edges; 1 keeps point at least one row away from each edge.
    pub fn ensure_point_visible(&mut self, height: usize, margin: usize) {
        let height = height.max(1);
        let margin = margin.min(height.saturating_sub(1) / 2);
        // The margin is capped by the content actually above/below point, so it
        // never forces blank space past the start or end of the buffer.
        let top_margin = margin.min(self.rows_above_point(margin));
        let bottom_margin = margin.min(self.rows_below_point(margin));
        let psub = self.sub_of(self.point.row, self.point.col);
        let above = self.point.row < self.scroll
            || (self.point.row == self.scroll && psub < self.scroll_sub);
        let off = self.offset_from_top();
        if above || off < top_margin {
            if top_margin == 0 {
                // No margin: put point on the top row.
                self.set_view_top(self.point.row, psub);
            } else {
                // Scroll up, aligning the view top to a line start so the start
                // of the line above point is not cut off (which would hide the
                // true top of the buffer).
                let line = self.top_line_for_margin(top_margin);
                self.set_view_top(line, 0);
                if self.offset_from_top() >= height {
                    // Aligning would push point off the bottom; scroll minimally.
                    let (vl, vc) =
                        self.advance_backward(self.point.row, self.point.col, top_margin);
                    self.set_view_top(vl, vc / self.width);
                }
            }
        } else if off + bottom_margin >= height {
            // Scroll down so there are `bottom_margin` rows below point.
            let (l, c) = self.advance_forward(
                self.scroll,
                self.scroll_sub * self.width,
                off + bottom_margin + 1 - height,
            );
            self.set_view_top(l, c / self.width);
        }
    }

    // ---- case changing -----------------------------------------------------

    pub fn upcase_word(&mut self) {
        self.case_word(|word| word.iter().flat_map(|c| c.to_uppercase()).collect());
    }

    pub fn downcase_word(&mut self) {
        self.case_word(|word| word.iter().flat_map(|c| c.to_lowercase()).collect());
    }

    pub fn capitalize_word(&mut self) {
        self.case_word(capitalize_text);
    }

    /// Transform the word after point with `transform`, leaving point at the
    /// end of the (possibly length-changing) result.
    fn case_word(&mut self, transform: impl Fn(&[char]) -> String) {
        if !self.editable() {
            return;
        }
        if self.is_irc() {
            let base = self.prompt_len;
            let chars: Vec<char> = self.input().chars().collect();
            let mut col = self.point.col.saturating_sub(base).min(chars.len());
            while col < chars.len() && !is_word(chars[col]) {
                col += 1;
            }
            let start = col;
            while col < chars.len() && is_word(chars[col]) {
                col += 1;
            }
            let end = col;
            if start == end {
                self.point.col = base + end;
                return;
            }
            let changed = transform(&chars[start..end]);
            let new_len = changed.chars().count();
            let mut out: Vec<char> = Vec::with_capacity(chars.len());
            out.extend_from_slice(&chars[..start]);
            out.extend(changed.chars());
            out.extend_from_slice(&chars[end..]);
            let text: String = out.into_iter().collect();
            if text != self.input() {
                self.record_input_undo();
            }
            self.input_set(&text);
            self.point = Pos::new(self.last_row(), base + start + new_len);
        } else {
            let row = self.point.row;
            let chars: Vec<char> = self.lines[row].chars();
            let mut col = self.point.col.min(chars.len());
            while col < chars.len() && !is_word(chars[col]) {
                col += 1;
            }
            let start = col;
            while col < chars.len() && is_word(chars[col]) {
                col += 1;
            }
            let end = col;
            if start == end {
                self.point.col = end;
                return;
            }
            let changed = transform(&chars[start..end]);
            let new_len = changed.chars().count();
            let mut out: Vec<char> = Vec::with_capacity(chars.len());
            out.extend_from_slice(&chars[..start]);
            out.extend(changed.chars());
            out.extend_from_slice(&chars[end..]);
            self.lines[row] = Line::plain(out.into_iter().collect::<String>());
            self.point.col = start + new_len;
        }
        self.scroll_into_view();
    }

    pub fn backward_upcase_word(&mut self) {
        self.backward_case_word(|word| word.iter().flat_map(|c| c.to_uppercase()).collect());
    }

    pub fn backward_downcase_word(&mut self) {
        self.backward_case_word(|word| word.iter().flat_map(|c| c.to_lowercase()).collect());
    }

    pub fn backward_capitalize_word(&mut self) {
        self.backward_case_word(capitalize_text);
    }

    /// Transform the word before point with `transform`, leaving point in
    /// place (like Emacs with a negative argument).
    fn backward_case_word(&mut self, transform: impl Fn(&[char]) -> String) {
        if !self.editable() {
            return;
        }
        if self.is_irc() {
            let base = self.prompt_len;
            let point = self.point.col;
            let chars: Vec<char> = self.input().chars().collect();
            let end = point.saturating_sub(base).min(chars.len());
            let mut i = end;
            while i > 0 && !is_word(chars[i - 1]) {
                i -= 1;
            }
            while i > 0 && is_word(chars[i - 1]) {
                i -= 1;
            }
            let start = i;
            if start == end {
                return;
            }
            let changed = transform(&chars[start..end]);
            let new_len = changed.chars().count();
            let delta = new_len as isize - (end - start) as isize;
            let mut out: Vec<char> = Vec::with_capacity(chars.len());
            out.extend_from_slice(&chars[..start]);
            out.extend(changed.chars());
            out.extend_from_slice(&chars[end..]);
            let text: String = out.into_iter().collect();
            if text != self.input() {
                self.record_input_undo();
            }
            self.input_set(&text);
            let col = (point as isize + delta).max(base as isize) as usize;
            self.point = Pos::new(self.last_row(), col);
        } else {
            let row = self.point.row;
            let point = self.point.col;
            let chars = self.lines[row].chars();
            let end = point.min(chars.len());
            let mut i = end;
            while i > 0 && !is_word(chars[i - 1]) {
                i -= 1;
            }
            while i > 0 && is_word(chars[i - 1]) {
                i -= 1;
            }
            let start = i;
            if start == end {
                return;
            }
            let changed = transform(&chars[start..end]);
            let new_len = changed.chars().count();
            let delta = new_len as isize - (end - start) as isize;
            let mut out: Vec<char> = chars[..start].to_vec();
            out.extend(changed.chars());
            out.extend_from_slice(&chars[end..]);
            self.lines[row] = Line::plain(out.into_iter().collect::<String>());
            self.point.col = (point as isize + delta).max(0) as usize;
        }
        self.scroll_into_view();
    }

    /// Transpose the characters around point (`transpose-chars`, `C-t`).
    pub fn transpose_chars(&mut self) {
        if !self.editable() {
            return;
        }
        if self.is_irc() {
            let base = self.prompt_len;
            let mut chars: Vec<char> = self.input().chars().collect();
            let point = self.point.col.saturating_sub(base).min(chars.len());
            if let Some(new_point) = transpose_chars_at(&mut chars, point) {
                let text: String = chars.into_iter().collect();
                self.record_input_undo();
                self.input_set(&text);
                self.point = Pos::new(self.last_row(), base + new_point);
            }
        } else {
            let row = self.point.row;
            let mut chars = self.lines[row].chars();
            if let Some(new_point) = transpose_chars_at(&mut chars, self.point.col) {
                self.lines[row] = Line::plain(chars.into_iter().collect::<String>());
                self.point.col = new_point;
            }
        }
        self.scroll_into_view();
    }

    /// Transpose the words around point (`transpose-words`, `M-t`).
    pub fn transpose_words(&mut self) {
        if !self.editable() {
            return;
        }
        if self.is_irc() {
            let base = self.prompt_len;
            let mut chars: Vec<char> = self.input().chars().collect();
            let point = self.point.col.saturating_sub(base).min(chars.len());
            if let Some(new_point) = transpose_words_at(&mut chars, point) {
                let text: String = chars.into_iter().collect();
                self.record_input_undo();
                self.input_set(&text);
                self.point = Pos::new(self.last_row(), base + new_point);
            }
        } else {
            let row = self.point.row;
            let mut chars = self.lines[row].chars();
            if let Some(new_point) = transpose_words_at(&mut chars, self.point.col) {
                self.lines[row] = Line::plain(chars.into_iter().collect::<String>());
                self.point.col = new_point;
            }
        }
        self.scroll_into_view();
    }

    // ---- editing -----------------------------------------------------------

    pub fn insert_char(&mut self, c: char) {
        if !self.editable() {
            return;
        }
        if self.is_irc() {
            self.record_input_undo();
        }
        self.insert_char_raw(c);
    }

    pub fn insert_str(&mut self, s: &str) {
        if self.is_irc() {
            if !self.editable() {
                return;
            }
            // One undo step for a whole paste/insert.
            self.record_input_undo();
            for c in s.chars() {
                if c != '\r' {
                    self.insert_char_raw(c);
                }
            }
            return;
        }
        for c in s.chars() {
            if c == '\n' {
                self.insert_newline();
            } else if c != '\r' {
                self.insert_char(c);
            }
        }
    }

    fn insert_char_raw(&mut self, c: char) {
        if !self.editable() {
            return;
        }
        if self.is_irc() {
            let mut chars: Vec<char> = self.input().chars().collect();
            let idx = self.point.col - self.prompt_len;
            chars.insert(idx.min(chars.len()), c);
            let text: String = chars.into_iter().collect();
            self.input_set(&text);
            self.point.col += 1;
        } else {
            let row = self.point.row;
            let mut chars = self.lines[row].chars();
            let idx = self.point.col.min(chars.len());
            chars.insert(idx, c);
            self.lines[row] = Line::plain(chars.into_iter().collect::<String>());
            self.point.col += 1;
        }
        self.scroll_into_view();
    }

    /// Insert a line break at point (free text buffers only).
    pub fn insert_newline(&mut self) {
        if self.is_irc() || !self.editable() {
            return;
        }
        let row = self.point.row;
        let chars = self.lines[row].chars();
        let idx = self.point.col.min(chars.len());
        let left: String = chars[..idx].iter().collect();
        let right: String = chars[idx..].iter().collect();
        self.lines[row] = Line::plain(left);
        self.lines.insert(row + 1, Line::plain(right));
        self.point = Pos::new(row + 1, 0);
        self.scroll_into_view();
    }

    /// Insert a newline at point but leave point before it, so the rest of the
    /// line (and everything after) moves down (`open-line`, `C-o`).
    pub fn open_line(&mut self) {
        if self.is_irc() || !self.editable() {
            return;
        }
        let row = self.point.row;
        let chars = self.lines[row].chars();
        let idx = self.point.col.min(chars.len());
        let left: String = chars[..idx].iter().collect();
        let right: String = chars[idx..].iter().collect();
        self.lines[row] = Line::plain(left);
        self.lines.insert(row + 1, Line::plain(right));
        self.point = Pos::new(row, idx);
        self.scroll_into_view();
    }

    pub fn delete_backward(&mut self) {
        if !self.editable() {
            return;
        }
        if self.is_irc() {
            let mut chars: Vec<char> = self.input().chars().collect();
            if !chars.is_empty() && self.point.col > self.prompt_len {
                let idx = (self.point.col - self.prompt_len - 1).min(chars.len() - 1);
                self.record_input_undo();
                chars.remove(idx);
                let text: String = chars.into_iter().collect();
                self.input_set(&text);
                self.point.col = self.prompt_len + idx;
            }
        } else if self.point.col > 0 {
            let row = self.point.row;
            let mut chars = self.lines[row].chars();
            chars.remove(self.point.col - 1);
            self.lines[row] = Line::plain(chars.into_iter().collect::<String>());
            self.point.col -= 1;
        } else if self.point.row > 0 {
            let row = self.point.row;
            let prev_len = self.lines[row - 1].char_len();
            let current = self.lines[row].text();
            let mut prev = self.lines[row - 1].chars();
            prev.extend(current.chars());
            self.lines[row - 1] = Line::plain(prev.into_iter().collect::<String>());
            self.lines.remove(row);
            self.point = Pos::new(row - 1, prev_len);
        }
        self.scroll_into_view();
    }

    pub fn delete_forward(&mut self) {
        if !self.editable() {
            return;
        }
        if self.is_irc() {
            let mut chars: Vec<char> = self.input().chars().collect();
            let idx = self.point.col - self.prompt_len;
            if idx < chars.len() {
                self.record_input_undo();
                chars.remove(idx);
            }
            let text: String = chars.into_iter().collect();
            self.input_set(&text);
        } else {
            let row = self.point.row;
            let len = self.lines[row].char_len();
            if self.point.col < len {
                let mut chars = self.lines[row].chars();
                chars.remove(self.point.col);
                self.lines[row] = Line::plain(chars.into_iter().collect::<String>());
            } else if row + 1 < self.lines.len() {
                let next = self.lines[row + 1].text();
                let mut chars = self.lines[row].chars();
                chars.extend(next.chars());
                self.lines[row] = Line::plain(chars.into_iter().collect::<String>());
                self.lines.remove(row + 1);
            }
        }
        self.scroll_into_view();
    }

    /// Kill from point to end of line; returns the killed text.
    pub fn kill_line(&mut self) -> String {
        if !self.editable() {
            return String::new();
        }
        if self.is_irc() {
            let chars: Vec<char> = self.input().chars().collect();
            let idx = (self.point.col - self.prompt_len).min(chars.len());
            let killed: String = chars[idx..].iter().collect();
            let kept: String = chars[..idx].iter().collect();
            if !killed.is_empty() {
                self.record_input_undo();
            }
            self.input_set(&kept);
            self.scroll_into_view();
            killed
        } else {
            let row = self.point.row;
            let chars = self.lines[row].chars();
            let idx = self.point.col.min(chars.len());
            let killed: String = chars[idx..].iter().collect();
            let kept: String = chars[..idx].iter().collect();
            self.lines[row] = Line::plain(kept);
            self.scroll_into_view();
            killed
        }
    }

    fn region_editable(&self, start: Pos, end: Pos) -> bool {
        if self.read_only {
            return false;
        }
        if self.is_irc() {
            start.row == self.last_row()
                && end.row == self.last_row()
                && start.col >= self.prompt_len
                && end.col >= self.prompt_len
        } else {
            true
        }
    }

    /// Delete the text between `start` and `end` (ordered, `start <= end`).
    /// Returns false if the region is not editable (e.g. rcirc history or a
    /// read-only buffer).
    pub fn delete_region(&mut self, start: Pos, end: Pos) -> bool {
        if start == end {
            return true;
        }
        if start > end || !self.region_editable(start, end) {
            return false;
        }
        if self.is_irc() {
            let base = self.prompt_len;
            self.record_input_undo();
            let mut chars: Vec<char> = self.input().chars().collect();
            let s = (start.col - base).min(chars.len());
            let e = (end.col - base).min(chars.len());
            chars.drain(s..e);
            let text: String = chars.into_iter().collect();
            self.input_set(&text);
            self.point = Pos::new(self.last_row(), base + s);
        } else if start.row == end.row {
            let mut chars = self.lines[start.row].chars();
            chars.drain(start.col..end.col.min(chars.len()));
            self.lines[start.row] = Line::plain(chars.into_iter().collect::<String>());
            self.point = Pos::new(start.row, start.col);
        } else {
            let left: String = self.lines[start.row].chars()[..start.col].iter().collect();
            let right_chars = self.lines[end.row].chars();
            let right: String = right_chars[end.col.min(right_chars.len())..]
                .iter()
                .collect();
            self.lines[start.row] = Line::plain(format!("{left}{right}"));
            for _ in 0..(end.row - start.row) {
                self.lines.remove(start.row + 1);
            }
            self.point = Pos::new(start.row, start.col);
        }
        self.mark = None;
        self.point.col = self.clamp_col(self.point.row, self.point.col);
        self.scroll_into_view();
        true
    }

    /// Kill the word before point (`M-DEL`), returning the killed text.
    pub fn backward_kill_word(&mut self) -> String {
        if !self.editable() {
            return String::new();
        }
        let row = self.point.row;
        let min = self.min_col(row);
        let chars = self.lines[row].chars();
        let mut col = self.point.col.min(chars.len());
        while col > min && !is_word(chars[col - 1]) {
            col -= 1;
        }
        while col > min && is_word(chars[col - 1]) {
            col -= 1;
        }
        if col == self.point.col {
            // At the line start: join with the previous line (kills the newline).
            if self.is_irc() || row == 0 {
                return String::new();
            }
            self.delete_backward();
            return "\n".to_string();
        }
        let start = Pos::new(row, col);
        let end = self.point;
        let text = self.text_between(start, end);
        self.delete_region(start, end);
        text
    }

    /// Kill from point to the end of the next word (`M-d`), returning the
    /// killed text.
    pub fn kill_word(&mut self) -> String {
        if !self.editable() {
            return String::new();
        }
        let row = self.point.row;
        let min = self.min_col(row);
        let chars = self.lines[row].chars();
        let mut col = self.point.col.min(chars.len());
        while col < chars.len() && !is_word(chars[col]) {
            col += 1;
        }
        while col < chars.len() && is_word(chars[col]) {
            col += 1;
        }
        col = col.max(min);
        if col == self.point.col {
            // At the line end: join with the next line (kills the newline).
            if self.is_irc() || row == self.last_row() {
                return String::new();
            }
            self.delete_forward();
            return "\n".to_string();
        }
        let start = self.point;
        let end = Pos::new(row, col);
        let text = self.text_between(start, end);
        self.delete_region(start, end);
        text
    }

    // ---- dabbrev -----------------------------------------------------------

    /// The word at point, or the preceding word when point is between words.
    /// A word includes internal apostrophes, so `don't` is checked whole.
    pub fn word_at_point(&self) -> Option<WordTarget> {
        let row = self.point.row;
        let min = self.min_col(row);
        let chars = self.lines[row].chars();
        let at = self.point.col.max(min).min(chars.len());
        let (mut start, mut end) = if at < chars.len() && spell_char(chars[at]) {
            let mut start = at;
            let mut end = at;
            while start > min && spell_char(chars[start - 1]) {
                start -= 1;
            }
            while end < chars.len() && spell_char(chars[end]) {
                end += 1;
            }
            (start, end)
        } else {
            let mut before = at;
            while before > min && !spell_char(chars[before - 1]) {
                before -= 1;
            }
            if before > min {
                let mut start = before;
                while start > min && spell_char(chars[start - 1]) {
                    start -= 1;
                }
                (start, before)
            } else {
                let mut after = at;
                while after < chars.len() && !spell_char(chars[after]) {
                    after += 1;
                }
                if after >= chars.len() {
                    return None;
                }
                let mut end = after;
                while end < chars.len() && spell_char(chars[end]) {
                    end += 1;
                }
                (after, end)
            }
        };
        while start < end && chars[start] == '\'' {
            start += 1;
        }
        while end > start && chars[end - 1] == '\'' {
            end -= 1;
        }
        let word: String = chars[start..end].iter().collect();
        word.chars().any(char::is_alphabetic).then_some(WordTarget {
            row,
            start,
            end,
            word,
        })
    }

    /// Replace the characters between `start` and `end` with `text`.
    /// IRC input records one undo step; read-only ranges are refused.
    pub fn replace_range(&mut self, start: Pos, end: Pos, text: &str) -> bool {
        if !self.editable() || start.row != end.row || start >= end {
            return false;
        }
        if self.is_irc() {
            let row = self.last_row();
            let base = self.prompt_len;
            if start.row != row || end.row != row || start.col < base || end.col < base {
                return false;
            }
            let mut chars: Vec<char> = self.input().chars().collect();
            let s = (start.col - base).min(chars.len());
            let e = (end.col - base).min(chars.len());
            if s > e {
                return false;
            }
            let added = text.chars().count();
            self.record_input_undo();
            chars.splice(s..e, text.chars());
            let joined: String = chars.into_iter().collect();
            self.input_set(&joined);
            self.point = Pos::new(row, base + s + added);
        } else {
            let row = start.row;
            let mut chars = self.lines[row].chars();
            let s = start.col.min(chars.len());
            let e = end.col.min(chars.len());
            if s > e {
                return false;
            }
            chars.splice(s..e, text.chars());
            self.lines[row] = Line::plain(chars.into_iter().collect::<String>());
            self.point = Pos::new(row, s + text.chars().count());
        }
        self.scroll_into_view();
        true
    }

    /// Text of the next word or single character at `from`, used by isearch
    /// `C-w` (`isearch-yank-word-or-char`). If the character at `from` or the
    /// one after it is a word constituent, advance through the rest of that
    /// word; otherwise take the single next character.
    pub fn next_word_or_char(&self, from: Pos) -> String {
        let chars = self.lines[from.row].chars();
        let at = from.col.min(chars.len());
        let word_at = |i: usize| chars.get(i).is_some_and(|&c| is_word(c));
        let end = if word_at(at) || word_at(at + 1) {
            let mut col = at;
            while col < chars.len() && !is_word(chars[col]) {
                col += 1;
            }
            while col < chars.len() && is_word(chars[col]) {
                col += 1;
            }
            col
        } else {
            (at + 1).min(chars.len())
        };
        chars[at..end].iter().collect()
    }

    /// The word immediately before point (the dabbrev abbreviation).
    pub fn word_before_point(&self) -> String {
        let row = self.point.row;
        let min = self.min_col(row);
        let chars = self.lines[row].chars();
        let end = self.point.col.min(chars.len());
        let mut start = end;
        while start > min && is_word(chars[start - 1]) {
            start -= 1;
        }
        chars[start..end].iter().collect()
    }

    /// Replace the word immediately before point with `word`, leaving point
    /// just after it.
    pub fn replace_word_before_point(&mut self, word: &str) {
        if !self.editable() {
            return;
        }
        if self.is_irc() {
            let base = self.prompt_len;
            let chars: Vec<char> = self.input().chars().collect();
            let end = self.point.col.saturating_sub(base).min(chars.len());
            let mut start = end;
            while start > 0 && is_word(chars[start - 1]) {
                start -= 1;
            }
            let mut out: Vec<char> = Vec::with_capacity(chars.len() + word.len());
            out.extend_from_slice(&chars[..start]);
            out.extend(word.chars());
            out.extend_from_slice(&chars[end..]);
            let text: String = out.into_iter().collect();
            if text != self.input() {
                self.record_input_undo();
            }
            self.input_set(&text);
            self.point = Pos::new(self.last_row(), base + start + word.chars().count());
        } else {
            let row = self.point.row;
            let chars: Vec<char> = self.lines[row].chars();
            let end = self.point.col.min(chars.len());
            let mut start = end;
            while start > 0 && is_word(chars[start - 1]) {
                start -= 1;
            }
            let mut out: Vec<char> = Vec::with_capacity(chars.len() + word.len());
            out.extend_from_slice(&chars[..start]);
            out.extend(word.chars());
            out.extend_from_slice(&chars[end..]);
            self.lines[row] = Line::plain(out.into_iter().collect::<String>());
            self.point.col = start + word.chars().count();
        }
        self.scroll_into_view();
    }

    /// Words in the buffer that begin with `prefix` (case-insensitively) and
    /// are longer than it, most recent first and de-duplicated.
    pub fn dabbrev_candidates(&self, prefix: &str) -> Vec<String> {
        if prefix.is_empty() {
            return Vec::new();
        }
        let lower = prefix.to_lowercase();
        let min_len = prefix.chars().count();
        let mut out: Vec<String> = Vec::new();
        for row in (0..self.lines.len()).rev() {
            for word in words_in(&self.lines[row].text()).into_iter().rev() {
                if word.chars().count() > min_len
                    && word.to_lowercase().starts_with(&lower)
                    && !out.contains(&word)
                {
                    out.push(word);
                }
            }
        }
        out
    }

    // ---- search ------------------------------------------------------------

    /// Find the next occurrence of `query` from `from` in the given direction.
    /// Returns the match start and its character length.
    pub fn search(&self, query: &str, from: Pos, forward: bool) -> Option<(Pos, usize)> {
        if query.is_empty() {
            return None;
        }
        let needle: Vec<char> = query.to_lowercase().chars().collect();
        let rows: Vec<usize> = if forward {
            (from.row..self.lines.len()).collect()
        } else {
            (0..=from.row.min(self.last_row())).rev().collect()
        };
        for row in rows {
            let hay: Vec<char> = self.lines[row].text().to_lowercase().chars().collect();
            if forward {
                let start = if row == from.row { from.col } else { 0 };
                if let Some(col) = find_in(&hay, &needle, start.min(hay.len()), true) {
                    return Some((Pos::new(row, col), needle.len()));
                }
            } else {
                let end = if row == from.row { from.col } else { hay.len() };
                if let Some(col) = find_in(&hay, &needle, end.min(hay.len()), false) {
                    return Some((Pos::new(row, col), needle.len()));
                }
            }
        }
        None
    }

    /// All non-overlapping matches of `query`, for highlighting.
    pub fn matches(&self, query: &str) -> Vec<(Pos, usize)> {
        if query.is_empty() {
            return Vec::new();
        }
        let needle: Vec<char> = query.to_lowercase().chars().collect();
        let mut out = Vec::new();
        for row in 0..self.lines.len() {
            let hay: Vec<char> = self.lines[row].text().to_lowercase().chars().collect();
            let mut start = 0;
            while let Some(col) = find_in(&hay, &needle, start, true) {
                out.push((Pos::new(row, col), needle.len()));
                start = col + needle.len().max(1);
            }
        }
        out
    }

    // ---- scrolling ---------------------------------------------------------

    fn scroll_into_view(&mut self) {
        let psub = self.sub_of(self.point.row, self.point.col);
        if self.point.row < self.scroll || (self.point.row == self.scroll && psub < self.scroll_sub)
        {
            self.scroll = self.point.row;
            self.scroll_sub = psub;
        }
    }
}

pub fn capitalize_text(word: &[char]) -> String {
    let mut out = String::new();
    for (i, c) in word.iter().enumerate() {
        if i == 0 {
            out.extend(c.to_uppercase());
        } else {
            out.extend(c.to_lowercase());
        }
    }
    out
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn spell_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '\''
}

/// Transpose the two characters around `point`, returning the new point.
/// At the end of the text this swaps the last two characters; at the start it
/// swaps the first two.
pub fn transpose_chars_at(chars: &mut [char], point: usize) -> Option<usize> {
    let len = chars.len();
    if len < 2 {
        return None;
    }
    let point = point.min(len);
    let (a, b, new_point) = if point >= len {
        (len - 2, len - 1, len)
    } else if point == 0 {
        (0, 1, 2)
    } else {
        (point - 1, point, point + 1)
    };
    chars.swap(a, b);
    Some(new_point)
}

/// Character ranges covered by words in `chars`.
fn word_ranges(chars: &[char]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if is_word(chars[i]) {
            let start = i;
            while i < chars.len() && is_word(chars[i]) {
                i += 1;
            }
            ranges.push((start, i));
        } else {
            i += 1;
        }
    }
    ranges
}

/// Transpose the words around `point`, returning the new point. At the end of
/// the text this swaps the last two words.
pub fn transpose_words_at(chars: &mut Vec<char>, point: usize) -> Option<usize> {
    let len = chars.len();
    let ranges = word_ranges(chars);
    if ranges.len() < 2 {
        return None;
    }
    let (before, after) = if point >= len {
        (ranges.len() - 2, ranges.len() - 1)
    } else {
        let before = ranges.iter().rposition(|&(start, _)| start < point)?;
        let after = ranges.iter().position(|&(_, end)| end > point)?;
        if before >= after {
            return None;
        }
        (before, after)
    };
    let (start1, end1) = ranges[before];
    let (start2, end2) = ranges[after];
    let mut out = Vec::with_capacity(len);
    out.extend_from_slice(&chars[..start1]);
    out.extend_from_slice(&chars[start2..end2]);
    out.extend_from_slice(&chars[end1..start2]);
    out.extend_from_slice(&chars[start1..end1]);
    out.extend_from_slice(&chars[end2..]);
    *chars = out;
    Some(if point >= len { len } else { end2 })
}

/// Split `text` into runs of word characters.
fn words_in(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in text.chars() {
        if is_word(c) {
            cur.push(c);
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Find `needle` inside `hay`, starting at char index `start`. When `forward`
/// is false, returns the last match strictly before `start`.
fn find_in(hay: &[char], needle: &[char], start: usize, forward: bool) -> Option<usize> {
    if needle.is_empty() || needle.len() > hay.len() {
        return None;
    }
    if forward {
        let last = hay.len() - needle.len();
        for i in start..=last {
            if hay[i..i + needle.len()] == *needle {
                return Some(i);
            }
        }
    } else {
        let start = start.min(hay.len());
        if start < needle.len() {
            return None;
        }
        for i in (0..=start - needle.len()).rev() {
            if hay[i..i + needle.len()] == *needle {
                return Some(i);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buf_with_history() -> Buffer {
        let mut b = Buffer::with_prompt("> ");
        b.push_plain("first line");
        b.push_plain("second line here");
        b
    }

    #[test]
    fn parses_color_names_and_hex() {
        assert_eq!(Color::parse("yellow"), Some(Color::Yellow));
        assert_eq!(Color::parse("Light-Blue"), Some(Color::LightBlue));
        assert_eq!(Color::parse("#1e90ff"), Some(Color::Rgb(0x1e, 0x90, 0xff)));
        assert_eq!(Color::parse("not-a-color"), None);
    }

    #[test]
    fn starts_on_prompt() {
        let b = Buffer::with_prompt("> ");
        assert_eq!(b.point(), Pos::new(0, 2));
        assert!(b.editable());
    }

    #[test]
    fn typing_and_deleting() {
        let mut b = Buffer::with_prompt("> ");
        for c in "hello".chars() {
            b.insert_char(c);
        }
        assert_eq!(b.input(), "hello");
        b.delete_backward();
        assert_eq!(b.input(), "hell");
        b.backward_char();
        b.insert_char('X');
        assert_eq!(b.input(), "helXl");
    }

    #[test]
    fn upcase_and_downcase_word() {
        let mut b = Buffer::with_prompt("> ");
        for c in "hello world".chars() {
            b.insert_char(c);
        }
        b.beginning_of_line();
        b.upcase_word();
        assert_eq!(b.input(), "HELLO world");
        assert_eq!(b.point().col, 2 + 5);
        b.beginning_of_line();
        b.downcase_word();
        assert_eq!(b.input(), "hello world");
    }

    #[test]
    fn case_word_in_free_text() {
        let mut b = Buffer::text();
        b.insert_str("foo bar");
        b.beginning_of_buffer();
        b.upcase_word();
        assert_eq!(b.line(0).text(), "FOO bar");
    }

    #[test]
    fn capitalize_word() {
        let mut b = Buffer::with_prompt("> ");
        b.set_input("hELLO wORLD");
        b.beginning_of_line();
        b.capitalize_word();
        assert_eq!(b.input(), "Hello wORLD");
        assert_eq!(b.point().col, 2 + 5);

        b.end_of_line();
        b.backward_capitalize_word();
        assert_eq!(b.input(), "Hello World");
        assert_eq!(b.point().col, 2 + 11);

        let mut b = Buffer::text();
        b.insert_str("hELLO wORLD");
        b.beginning_of_buffer();
        b.capitalize_word();
        assert_eq!(b.line(0).text(), "Hello wORLD");
        b.end_of_line();
        b.backward_capitalize_word();
        assert_eq!(b.line(0).text(), "Hello World");
    }

    #[test]
    fn transpose_chars_at_point() {
        let mut b = Buffer::with_prompt("> ");
        b.set_input("teh");
        b.transpose_chars();
        assert_eq!(b.input(), "the");
        assert_eq!(b.point().col, 2 + 3);

        b.set_input("abcd");
        b.set_point(Pos::new(0, 2 + 2));
        b.transpose_chars();
        assert_eq!(b.input(), "acbd");
        assert_eq!(b.point().col, 2 + 3);

        b.set_input("ab");
        b.beginning_of_line();
        b.transpose_chars();
        assert_eq!(b.input(), "ba");
        assert_eq!(b.point().col, 2 + 2);
    }

    #[test]
    fn transpose_words_at_point() {
        let mut b = Buffer::with_prompt("> ");
        b.set_input("hello world");
        b.transpose_words();
        assert_eq!(b.input(), "world hello");
        assert_eq!(b.point().col, 2 + 11);

        b.set_input("one two three");
        b.set_point(Pos::new(0, 2 + 3));
        b.transpose_words();
        assert_eq!(b.input(), "two one three");
        assert_eq!(b.point().col, 2 + 7);
    }

    #[test]
    fn transpose_in_free_text() {
        let mut b = Buffer::text();
        b.insert_str("teh");
        b.transpose_chars();
        assert_eq!(b.line(0).text(), "the");

        let mut b = Buffer::text();
        b.insert_str("hello world");
        b.transpose_words();
        assert_eq!(b.line(0).text(), "world hello");
    }

    #[test]
    fn backward_upcase_word() {
        let mut b = Buffer::with_prompt("> ");
        for c in "hello world".chars() {
            b.insert_char(c);
        }
        b.backward_upcase_word();
        assert_eq!(b.input(), "hello WORLD");
        assert_eq!(b.point().col, 2 + 11);
    }

    #[test]
    fn backward_downcase_word() {
        let mut b = Buffer::with_prompt("> ");
        for c in "HELLO WORLD".chars() {
            b.insert_char(c);
        }
        b.backward_downcase_word();
        assert_eq!(b.input(), "HELLO world");
        assert_eq!(b.point().col, 2 + 11);
    }

    #[test]
    fn cannot_edit_history() {
        let mut b = buf_with_history();
        b.beginning_of_buffer();
        b.insert_char('x');
        // still just the history line plus prompt
        assert_eq!(b.len(), 3);
        assert!(!b.editable());
    }

    #[test]
    fn motion_over_prompt_is_clamped() {
        let mut b = buf_with_history();
        // point on prompt line (row 2)
        assert_eq!(b.point().row, 2);
        b.backward_char();
        assert_eq!(b.point().col, b.prompt_len());
    }

    #[test]
    fn inserting_history_keeps_point_on_prompt() {
        let mut b = buf_with_history();
        let before = b.point();
        b.push_plain("third");
        assert_eq!(b.point().row, before.row + 1);
        assert!(b.editable());
    }

    #[test]
    fn search_forward_backward() {
        let b = buf_with_history();
        let hit = b.search("line", Pos::new(0, 0), true).unwrap();
        assert_eq!(hit.0, Pos::new(0, 6));
        let second = b
            .search("line", Pos::new(hit.0.row, hit.0.col + 1), true)
            .unwrap();
        assert_eq!(second.0.row, 1);
        let back = b.search("first", Pos::new(1, 0), false).unwrap();
        assert_eq!(back.0, Pos::new(0, 0));
    }

    #[test]
    fn matches_all() {
        let b = buf_with_history();
        let m = b.matches("line");
        assert_eq!(m.len(), 2);
    }

    #[test]
    fn region_text() {
        let mut b = Buffer::with_prompt("> ");
        b.set_input("abcdef");
        b.set_point(Pos::new(0, 3));
        b.set_mark();
        b.set_point(Pos::new(0, 5));
        assert_eq!(b.region_text().unwrap(), "bc");
    }

    #[test]
    fn word_at_point_includes_internal_apostrophes() {
        let mut b = Buffer::text();
        b.insert_str("hello don't world");
        b.set_point(Pos::new(0, 8));
        let word = b.word_at_point().unwrap();
        assert_eq!(word.word, "don't");
        assert_eq!((word.start, word.end), (6, 11));
    }

    #[test]
    fn word_at_point_uses_the_preceding_word_between_words() {
        let mut b = Buffer::text();
        b.insert_str("hello world");
        b.set_point(Pos::new(0, 5));
        let word = b.word_at_point().unwrap();
        assert_eq!(word.word, "hello");
    }

    #[test]
    fn word_at_point_ignores_the_irc_prompt() {
        let mut b = Buffer::with_prompt("> ");
        b.set_input("hello");
        b.set_point(Pos::new(0, 1));
        let word = b.word_at_point().unwrap();
        assert_eq!(word.word, "hello");
        assert_eq!(word.start, 2);
    }

    #[test]
    fn replace_range_edits_one_word() {
        let mut b = Buffer::text();
        b.insert_str("hello world");
        assert!(b.replace_range(Pos::new(0, 6), Pos::new(0, 11), "there"));
        assert_eq!(b.line_text(0), "hello there");
        assert_eq!(b.point(), Pos::new(0, 11));
    }

    #[test]
    fn replace_range_leaves_point_after_replacement_in_irc_input() {
        let mut b = Buffer::with_prompt("> ");
        let input = "some long prefix text ending with erand";
        b.set_input(input);
        let start = b.prompt_len() + input.find("erand").unwrap();
        let end = start + "erand".chars().count();
        assert!(b.replace_range(
            Pos::new(b.last_row(), start),
            Pos::new(b.last_row(), end),
            "errand"
        ));
        assert_eq!(b.input(), "some long prefix text ending with errand");
        assert_eq!(
            b.point(),
            Pos::new(b.last_row(), b.prompt_len() + input.len() - 5 + 6)
        );
        b.delete_backward();
        assert_eq!(b.input(), "some long prefix text ending with erran");
    }

    #[test]
    fn delete_backward_irc_input_does_not_panic_with_stale_point() {
        let mut b = Buffer::with_prompt("> ");
        b.set_input("hello");
        b.point = Pos::new(b.last_row(), b.prompt_len() + 100);
        b.delete_backward();
        assert_eq!(b.input(), "hell");
    }

    #[test]
    fn replace_range_refuses_read_only_buffers() {
        let mut b = Buffer::read_only_from(vec![Line::plain("hello")]);
        assert!(!b.replace_range(Pos::new(0, 0), Pos::new(0, 5), "there"));
        assert_eq!(b.line_text(0), "hello");
    }

    #[test]
    fn kill_line_returns_remainder() {
        let mut b = Buffer::with_prompt("> ");
        b.set_input("hello world");
        b.set_point(Pos::new(0, 2 + 5));
        let killed = b.kill_line();
        assert_eq!(killed, " world");
        assert_eq!(b.input(), "hello");
    }

    #[test]
    fn text_buffer_is_editable_everywhere() {
        let mut b = Buffer::text();
        assert!(!b.is_irc());
        assert!(b.editable());
        for c in "hello".chars() {
            b.insert_char(c);
        }
        assert_eq!(b.line(0).text(), "hello");
        b.insert_newline();
        b.insert_char('x');
        assert_eq!(b.line(1).text(), "x");
        assert_eq!(b.len(), 2);
        // point may sit anywhere
        b.set_point(Pos::new(0, 2));
        assert!(b.editable());
    }

    #[test]
    fn text_backspace_joins_lines() {
        let mut b = Buffer::text();
        b.insert_char('a');
        b.insert_newline();
        b.insert_char('b');
        b.delete_backward();
        assert_eq!(b.line(1).text(), "");
        b.delete_backward();
        assert_eq!(b.len(), 1);
        assert_eq!(b.line(0).text(), "a");
        assert_eq!(b.point(), Pos::new(0, 1));
    }

    #[test]
    fn text_forward_delete_joins_lines() {
        let mut b = Buffer::text();
        b.insert_char('a');
        b.insert_newline();
        b.insert_char('b');
        b.set_point(Pos::new(0, 1));
        b.delete_forward();
        assert_eq!(b.len(), 1);
        assert_eq!(b.line(0).text(), "ab");
    }

    #[test]
    fn backward_kill_word_deletes_word() {
        let mut b = Buffer::with_prompt("> ");
        b.set_input("hello world");
        assert_eq!(b.backward_kill_word(), "world");
        assert_eq!(b.input(), "hello ");
        assert_eq!(b.backward_kill_word(), "hello ");
        assert_eq!(b.input(), "");
        assert_eq!(b.backward_kill_word(), "");
    }

    #[test]
    fn kill_word_deletes_forward() {
        let mut b = Buffer::with_prompt("> ");
        b.set_input("hello world");
        b.beginning_of_line();
        // Like Emacs, point moves to the end of the word (before the space).
        assert_eq!(b.kill_word(), "hello");
        assert_eq!(b.input(), " world");
        assert_eq!(b.kill_word(), " world");
        assert_eq!(b.input(), "");
        assert_eq!(b.kill_word(), "");
    }

    #[test]
    fn dabbrev_candidates_and_replace() {
        let mut b = Buffer::with_prompt("> ");
        b.set_input("config configuration");
        let cands = b.dabbrev_candidates("conf");
        // Most recent word first; the prefix itself is not a candidate.
        assert_eq!(cands.first().map(String::as_str), Some("configuration"));
        assert!(cands.contains(&"config".to_string()));
        assert!(!b
            .dabbrev_candidates("config")
            .contains(&"config".to_string()));

        // Replace the word before point.
        b.set_input("conf");
        assert_eq!(b.word_before_point(), "conf");
        b.replace_word_before_point("configuration");
        assert_eq!(b.input(), "configuration");
        assert_eq!(b.word_before_point(), "configuration");
    }

    #[test]
    fn undo_restores_input_edits_across_new_output() {
        let mut b = Buffer::with_prompt("> ");
        b.insert_str("hello");
        b.insert_char('!');
        b.push_plain("incoming message");
        assert!(b.undo());
        assert_eq!(b.input(), "hello");
        assert_eq!(b.point(), Pos::new(b.last_row(), 7));
        assert!(b.undo());
        assert_eq!(b.input(), "");
        assert!(!b.undo());
    }

    #[test]
    fn undo_treats_a_paste_as_one_edit() {
        let mut b = Buffer::with_prompt("> ");
        b.insert_str("pasted text");
        assert!(b.undo());
        assert_eq!(b.input(), "");
        assert!(!b.undo());
    }

    #[test]
    fn undo_and_redo_walk_the_edit_history() {
        let mut b = Buffer::with_prompt("> ");
        b.insert_str("a");
        b.insert_char('b');
        b.insert_char('c');
        assert!(b.undo());
        assert_eq!(b.input(), "ab");
        assert_eq!(b.point(), Pos::new(b.last_row(), 4));
        assert!(b.undo());
        assert_eq!(b.input(), "a");
        assert!(b.redo());
        assert_eq!(b.input(), "ab");
        assert_eq!(b.point(), Pos::new(b.last_row(), 4));
        assert!(b.redo());
        assert_eq!(b.input(), "abc");
        assert_eq!(b.point(), Pos::new(b.last_row(), 5));
        assert!(!b.redo());
    }

    #[test]
    fn a_new_edit_clears_the_redo_branch() {
        let mut b = Buffer::with_prompt("> ");
        b.insert_str("a");
        b.insert_char('b');
        assert!(b.undo());
        assert_eq!(b.input(), "a");
        b.insert_char('c');
        assert!(!b.redo());
        assert_eq!(b.input(), "ac");
    }

    #[test]
    fn redo_survives_new_output() {
        let mut b = Buffer::with_prompt("> ");
        b.insert_str("hello");
        assert!(b.undo());
        b.push_plain("incoming message");
        assert!(b.redo());
        assert_eq!(b.input(), "hello");
        assert_eq!(b.point(), Pos::new(b.last_row(), 7));
    }

    #[test]
    fn set_input_starts_a_fresh_undo_history() {
        let mut b = Buffer::with_prompt("> ");
        b.insert_char('a');
        b.set_input("x");
        assert!(!b.undo());
        assert_eq!(b.input(), "x");
    }

    #[test]
    fn delete_backward_is_undoable() {
        let mut b = Buffer::with_prompt("> ");
        b.set_input("ab");
        b.delete_backward();
        assert_eq!(b.input(), "a");
        assert!(b.undo());
        assert_eq!(b.input(), "ab");
        assert_eq!(b.point(), Pos::new(b.last_row(), 4));
    }

    #[test]
    fn exchange_point_and_mark_swaps_ends() {
        let mut b = Buffer::with_prompt("> ");
        b.set_input("hello world");
        b.set_point(Pos::new(0, 8));
        b.set_mark();
        b.set_point(Pos::new(0, 13));
        assert!(b.exchange_point_and_mark());
        assert_eq!(b.point(), Pos::new(0, 8));
        assert_eq!(b.region_text().unwrap(), "world");
        assert!(b.exchange_point_and_mark());
        assert_eq!(b.point(), Pos::new(0, 13));
    }

    #[test]
    fn exchange_without_mark_fails() {
        let mut b = Buffer::with_prompt("> ");
        assert!(!b.exchange_point_and_mark());
    }

    #[test]
    fn delete_region_in_input() {
        let mut b = Buffer::with_prompt("> ");
        b.set_input("hello world");
        b.set_point(Pos::new(0, 8));
        b.set_mark();
        b.set_point(Pos::new(0, 13));
        let (start, end) = b.region().unwrap();
        assert_eq!(b.region_text().unwrap(), "world");
        assert!(b.delete_region(start, end));
        assert_eq!(b.input(), "hello ");
    }

    #[test]
    fn delete_region_rejects_read_only_history() {
        let mut b = Buffer::with_prompt("> ");
        b.push_plain("history line");
        b.set_point(Pos::new(0, 0));
        b.set_mark();
        b.set_point(Pos::new(0, 4));
        let (start, end) = b.region().unwrap();
        assert!(!b.delete_region(start, end));
    }

    #[test]
    fn delete_region_multiline_text() {
        let mut b = Buffer::text();
        b.insert_str("abc\ndef");
        b.set_point(Pos::new(0, 1));
        b.set_mark();
        b.set_point(Pos::new(1, 2));
        let (start, end) = b.region().unwrap();
        assert!(b.delete_region(start, end));
        assert_eq!(b.line(0).text(), "af");
        assert_eq!(b.len(), 1);
    }

    #[test]
    fn remove_last_line_keeps_a_blank_line() {
        let mut b = Buffer::text();
        assert_eq!(b.len(), 1);
        b.remove_line(0).expect("line removed");
        assert_eq!(b.len(), 1);
        assert_eq!(b.line(0).text(), "");
        assert_eq!(b.point(), Pos::new(0, 0));
    }

    #[test]
    fn next_line_at_end_moves_to_line_end() {
        let mut b = Buffer::text();
        b.insert_str("abc");
        b.beginning_of_buffer();
        b.next_line();
        assert_eq!(b.point(), Pos::new(0, 3));
    }

    #[test]
    fn append_to_input_appends_at_the_end_and_moves_point() {
        let mut b = Buffer::with_prompt("> ");
        b.push_plain("hello");
        b.set_input("reply ");
        b.set_point(Pos::new(0, 0));

        b.append_to_input("hello");

        assert_eq!(b.input(), "reply hello");
        assert_eq!(
            b.point(),
            Pos::new(b.last_row(), b.prompt_len() + "reply hello".chars().count())
        );
        assert!(b.undo());
        assert_eq!(b.input(), "reply ");
    }

    #[test]
    fn paging_moves_point_and_scroll() {
        let mut b = Buffer::with_prompt("> ");
        for i in 0..50 {
            b.push_plain(format!("line {i}"));
        }
        b.end_of_buffer();
        let before = b.point().row;
        b.page_backward(8);
        assert_eq!(b.point().row, before - 8);
        b.page_forward(8);
        assert_eq!(b.point().row, before);
    }

    #[test]
    fn short_line_is_not_wrapped() {
        let line = Line::plain("hello");
        assert_eq!(line.wrap(70).len(), 1);
    }

    #[test]
    fn separator_lines_never_wrap() {
        let line = Line::plain("a".repeat(80)).no_wrap();
        assert_eq!(line.wrap(20).len(), 1);
        assert_eq!(line.wrap(20)[0].char_len(), 80);
    }

    #[test]
    fn wraps_long_line_at_width() {
        let line = Line::plain("a".repeat(80)).indented(4);
        let wrapped = line.wrap(40);
        assert!(wrapped.len() >= 2);
        for l in &wrapped {
            assert!(l.char_len() <= 40, "line too long: {}", l.char_len());
        }
        // continuation lines carry the indent
        assert!(wrapped[1].text().starts_with("    "));
    }

    #[test]
    fn wraps_on_word_boundaries() {
        let line = Line::plain("word ".repeat(20).trim_end());
        let wrapped = line.wrap(30);
        assert!(wrapped.len() > 1);
        for l in &wrapped {
            assert!(l.char_len() <= 30);
            assert!(!l.text().starts_with(' '));
            assert!(!l.text().ends_with(' '));
        }
    }

    #[test]
    fn wrapped_rows_remember_the_unwrapped_text() {
        let text = "word ".repeat(20).trim_end().to_string();
        let line = Line::plain(text.clone());
        let wrapped = line.wrap(30);
        assert!(wrapped.len() > 1);
        for row in &wrapped {
            assert_eq!(row.logical_text(), text);
        }
    }

    #[test]
    fn wrapping_preserves_styles() {
        let line = Line::from_spans(vec![
            Span::new("nick: ", Style::rgb(1, 2, 3)),
            Span::new("y".repeat(80), Style::default()),
        ])
        .indented(6);
        let wrapped = line.wrap(40);
        assert!(wrapped[0].text().starts_with("nick: "));
        assert_eq!(wrapped[0].spans[0].style, Style::rgb(1, 2, 3));
        assert!(wrapped[1].text().starts_with("      "));
    }

    #[test]
    fn url_that_fits_on_a_fresh_row_moves_whole() {
        let prefix = "<nick> ";
        let url = format!("https://example.com/{}", "a".repeat(10));
        let line = Line::plain(format!("{prefix}see {url}")).indented(prefix.chars().count());
        let wrapped = line.wrap(40);
        assert!(
            wrapped.iter().any(|l| l.text().contains(&url)),
            "URL was split instead of moving whole: {wrapped:?}"
        );
        assert!(wrapped.iter().all(|l| l.urls.is_empty()));
    }

    #[test]
    fn long_url_wraps_at_exact_width_and_keeps_its_identity() {
        let prefix = "<nick> ";
        let long = format!("https://example.com/{}", "b".repeat(80));
        let line = Line::plain(format!("{prefix}{long}")).indented(prefix.chars().count());
        let wrapped = line.wrap(40);

        assert!(wrapped.len() > 1, "long URL did not wrap: {wrapped:?}");
        assert!(
            wrapped[0].text().contains("https://"),
            "URL-only post left a blank first row: {wrapped:?}"
        );
        for line in &wrapped {
            assert!(
                line.char_len() <= 40,
                "wrapped line is too long: {:?}",
                line.text()
            );
        }

        let mut pieces = String::new();
        let mut piece_count = 0;
        for line in &wrapped {
            for piece in &line.urls {
                piece_count += 1;
                assert_eq!(piece.url, long);
                let chars: Vec<char> = line.text().chars().collect();
                pieces.extend(&chars[piece.start..piece.end]);
            }
        }
        assert!(piece_count >= 3, "expected several URL pieces");
        assert_eq!(pieces, long);
        assert_eq!(
            wrapped
                .iter()
                .filter(|line| line.urls.iter().any(|piece| piece.first))
                .count(),
            1,
            "exactly one piece should start the URL"
        );
    }

    #[test]
    fn wrapped_url_run_spans_every_piece() {
        let prefix = "<nick> ";
        let long = format!("https://example.com/{}", "b".repeat(80));
        let line = Line::plain(format!("{prefix}{long}")).indented(prefix.chars().count());
        let mut buffer = Buffer::text();
        for wrapped in line.wrap(40) {
            buffer.push_line(wrapped);
        }

        let first = (0..buffer.len())
            .find(|&row| buffer.line(row).urls.iter().any(|piece| piece.first))
            .expect("first URL piece");
        let last = (0..buffer.len())
            .rev()
            .find(|&row| !buffer.line(row).urls.is_empty())
            .expect("last URL piece");
        for row in first..=last {
            assert_eq!(buffer.url_run_rows(row, &long), (first, last));
        }
    }

    #[test]
    fn wrapped_url_excludes_trailing_punctuation() {
        let prefix = "<nick> ";
        let long = format!("https://example.com/{}", "b".repeat(80));
        let line = Line::plain(format!("{prefix}({long}).")).indented(prefix.chars().count());
        let wrapped = line.wrap(40);

        let mut pieces = String::new();
        for line in &wrapped {
            for piece in &line.urls {
                assert_eq!(piece.url, long);
                let chars: Vec<char> = line.text().chars().collect();
                pieces.extend(&chars[piece.start..piece.end]);
            }
        }
        assert_eq!(pieces, long);
        assert!(wrapped.last().unwrap().text().ends_with(")."));
    }

    #[test]
    fn text_insert_str_with_newlines() {
        let mut b = Buffer::text();
        b.insert_str("a\nb");
        assert_eq!(b.len(), 2);
        assert_eq!(b.line(0).text(), "a");
        assert_eq!(b.line(1).text(), "b");
    }
}

#[cfg(test)]
mod visual_tests {
    use super::*;
    use std::collections::VecDeque;

    fn text_buffer(content: &str) -> Buffer {
        let lines = content.split('\n').map(Line::plain).collect();
        Buffer::read_only_from(lines)
    }

    #[test]
    fn rewrap_joins_and_splits_rows_from_the_same_line() {
        let text = "word ".repeat(10).trim_end().to_string();
        let line = Line::plain(text.clone()).indented(6);
        let mut b = Buffer::read_only_from(line.wrap(20));
        assert!(b.len() > 1);

        let map = b.rewrap_lines(80);
        assert_eq!(b.len(), 1);
        assert_eq!(map.get(0), 0);
        assert_eq!(b.line(0).logical_text(), text);

        b.rewrap_lines(20);
        assert!(b.len() > 1);
        for row in 0..b.len() {
            assert!(b.line(row).char_len() <= 20);
            assert_eq!(b.line(row).logical_text(), text);
        }
    }

    #[test]
    fn rewrap_remaps_point_and_mark() {
        let text = "word ".repeat(10).trim_end().to_string();
        let line = Line::plain(text.clone());
        let mut b = Buffer::read_only_from(line.wrap(20));
        b.set_read_only(false);
        b.set_point(Pos::new(2, 3));
        b.set_mark();
        b.set_point(Pos::new(1, 2));

        b.rewrap_lines(80);
        assert_eq!(b.len(), 1);
        assert_eq!(b.point().row, 0);
        assert!(b.point().col <= b.line(0).char_len());
        // The mark followed the same content into the joined row.
        assert!(b.exchange_point_and_mark());
        assert_eq!(b.point().row, 0);
        assert!(b.point().col <= b.line(0).char_len());
    }

    #[test]
    fn rewrap_leaves_the_prompt_and_separators_alone() {
        let long = Line::plain("word ".repeat(10).trim_end().to_string()).indented(2);
        let mut b = Buffer::with_prompt("> ");
        for row in long.wrap(20) {
            b.push_line(row);
        }
        b.push_line(Line::styled("-".repeat(80), Style::default()).no_wrap());

        b.rewrap_lines(40);
        assert_eq!(b.line(b.last_row()).text(), "> ");
        let separator = (0..b.len()).find(|&row| b.line(row).text() == "-".repeat(80));
        assert!(separator.is_some(), "separator stayed on one row");
    }

    #[test]
    fn starts_empty_and_editable() {
        let b = Buffer::new();
        assert_eq!(b.len(), 1);
        assert!(b.editable());
        assert_eq!(b.point(), Pos::new(0, 0));
    }

    #[test]
    fn paging_moves_by_wrapped_rows() {
        // Line 0 is 20 chars: two screen rows at width 10.
        let mut b = text_buffer("01234567890123456789\nsecond\nthird");
        b.set_read_only(false);
        b.set_width(10);
        b.set_point(Pos::new(0, 0));

        b.page_forward(2); // two rows down -> start of line 1
        assert_eq!(b.point(), Pos::new(1, 0));
        b.page_forward(1); // one more row -> line 2
        assert_eq!(b.point(), Pos::new(2, 0));

        b.page_backward(2); // up two rows -> second row of line 0
        assert_eq!(b.point(), Pos::new(0, 10));
        b.page_backward(1); // up one row -> start of line 0
        assert_eq!(b.point(), Pos::new(0, 0));
    }

    #[test]
    fn no_wrap_lines_occupy_one_display_row() {
        let mut b = Buffer::with_prompt("> ");
        b.set_width(10);
        b.push_line(Line::plain("-".repeat(30)).no_wrap());
        assert_eq!(b.line_rows(0), 1);
    }

    #[test]
    fn paging_does_not_miscount_no_wrap_separator_rows() {
        let mut b = Buffer::with_prompt("> ");
        b.set_width(10);
        b.push_plain("one");
        b.push_plain("two");
        b.push_line(Line::plain("-".repeat(30)).no_wrap());
        b.push_plain("three");
        b.push_plain("four");
        b.end_of_buffer();
        b.ensure_point_visible(4, 0);
        let before = b.offset_from_top();

        b.page_backward(1);
        assert_eq!(b.offset_from_top(), before);
        b.page_forward(1);
        assert_eq!(b.offset_from_top(), before);
    }

    #[test]
    fn open_line_leaves_point_before_the_newline() {
        let mut b = Buffer::new();
        for c in "hello".chars() {
            b.insert_char(c);
        }
        b.set_point(Pos::new(0, 2));
        b.open_line();

        assert_eq!(b.line_text(0), "he");
        assert_eq!(b.line_text(1), "llo");
        // Point stays before the inserted newline.
        assert_eq!(b.point(), Pos::new(0, 2));
    }

    #[test]
    fn scrolling_only_happens_at_the_view_edges() {
        // Two 12-char lines (2 rows each at width 10) then short lines.
        let mut b = text_buffer("aaaaaaaaaaaa\nbbbbbbbbbbbb\nc\nd\ne\nf\ng\nh");
        b.set_read_only(false);
        b.set_width(10);
        b.set_view_top(1, 1); // top is the second row of line 1
        b.set_point(Pos::new(5, 0));
        b.ensure_point_visible(5, 0);
        let top = (b.scroll(), b.scroll_sub());

        // Moving up within the view must not scroll.
        b.prev_line();
        b.ensure_point_visible(5, 0);
        assert_eq!((b.scroll(), b.scroll_sub()), top);

        // Moving up past the top scrolls by exactly the overflow.
        b.set_view_top(3, 0);
        b.set_point(Pos::new(3, 0));
        b.prev_line(); // point -> line 2, above the top (line 3)
        b.ensure_point_visible(5, 0);
        assert_eq!(b.scroll(), 2);
    }

    #[test]
    fn scroll_margin_keeps_point_off_the_edges() {
        let mut b = text_buffer("0\n1\n2\n3\n4\n5\n6\n7\n8\n9");
        b.set_width(80);

        // Margin 0: the point may sit on the last visible row.
        b.set_view_top(0, 0);
        b.set_point(Pos::new(4, 0));
        b.ensure_point_visible(5, 0);
        assert_eq!(b.scroll(), 0);

        // Margin 1: it scrolls to leave a row of padding below the point.
        b.set_view_top(0, 0);
        b.set_point(Pos::new(4, 0));
        b.ensure_point_visible(5, 1);
        assert_eq!(b.scroll(), 1);
    }

    #[test]
    fn scroll_margin_does_not_pad_past_the_buffer_ends() {
        let mut b = text_buffer("0\n1\n2\n3\n4\n5\n6\n7\n8\n9");
        b.set_width(80);

        // Ten lines in a ten-row window: the last line sits on the bottom row
        // rather than being pushed up by the margin.
        b.set_view_top(0, 0);
        b.set_point(Pos::new(9, 0));
        b.ensure_point_visible(10, 1);
        assert_eq!(b.scroll(), 0);

        // At the start, point reaches the top row.
        b.set_point(Pos::new(0, 0));
        b.ensure_point_visible(10, 1);
        assert_eq!((b.scroll(), b.scroll_sub()), (0, 0));
    }

    #[test]
    fn scroll_up_aligns_the_top_to_a_line_start() {
        // A long first line (two rows at width 10) then short lines.
        let mut b = text_buffer("01234567890123456789\nsecond\nthird");
        b.set_width(10);
        // Point on the second line, view resting as if scrolled to it.
        b.set_view_top(1, 0);
        b.set_point(Pos::new(1, 0));
        b.ensure_point_visible(5, 1);

        // The view top is the start of line 0: its first row is not cut off.
        assert_eq!((b.scroll(), b.scroll_sub()), (0, 0));
    }

    #[test]
    fn read_only_refuses_edits() {
        let mut b = text_buffer("abc");
        b.insert_char('x');
        assert_eq!(b.line_text(0), "abc");
        assert!(!b.delete_region(Pos::new(0, 0), Pos::new(0, 1)));
    }

    #[test]
    fn backward_upcase_word_keeps_point() {
        let mut b = Buffer::new();
        b.insert_str("hello world");
        b.backward_upcase_word();
        assert_eq!(b.line_text(0), "hello WORLD");
        assert_eq!(b.point().col, 11);
    }

    #[test]
    fn push_mark_keeps_the_most_recent_sixteen_entries() {
        let mut b = Buffer::new();
        b.insert_str("01234567890123456789");
        for col in 0..=17 {
            b.set_point(Pos::new(0, col));
            b.set_mark();
        }
        assert_eq!(b.mark_ring.len(), MARK_RING_MAX);
        assert_eq!(b.mark_ring.front(), Some(&Pos::new(0, 16)));
        assert_eq!(b.mark_ring.back(), Some(&Pos::new(0, 1)));
    }

    #[test]
    fn pop_to_mark_jumps_and_rotates_the_ring() {
        let mut b = Buffer::new();
        b.insert_str("abcd");
        for col in 0..=2 {
            b.set_point(Pos::new(0, col));
            b.set_mark();
        }
        b.set_point(Pos::new(0, 3));

        assert_eq!(b.pop_to_mark(), Some(false));
        assert_eq!(b.point(), Pos::new(0, 2));
        assert_eq!(b.mark, Some(Pos::new(0, 1)));
        assert_eq!(
            b.mark_ring,
            VecDeque::from([Pos::new(0, 0), Pos::new(0, 2)])
        );

        assert_eq!(b.pop_to_mark(), Some(false));
        assert_eq!(b.point(), Pos::new(0, 1));
        assert_eq!(b.mark, Some(Pos::new(0, 0)));

        assert_eq!(b.pop_to_mark(), Some(false));
        assert_eq!(b.point(), Pos::new(0, 0));
        assert_eq!(b.mark, Some(Pos::new(0, 2)));
    }

    #[test]
    fn pop_to_mark_without_a_mark_or_ring() {
        let mut b = Buffer::new();
        assert_eq!(b.pop_to_mark(), None);

        b.insert_str("abc");
        b.set_point(Pos::new(0, 1));
        b.set_mark();
        b.set_point(Pos::new(0, 2));
        assert_eq!(b.pop_to_mark(), Some(false));
        assert_eq!(b.point(), Pos::new(0, 1));
        assert_eq!(b.mark, Some(Pos::new(0, 1)));
        assert_eq!(b.pop_to_mark(), Some(true));
    }

    #[test]
    fn replacing_content_clears_the_mark_ring() {
        let mut b = Buffer::new();
        b.set_mark();
        b.set_point(Pos::new(0, 1));
        b.set_mark();
        b.set_content(vec![Line::plain("new")]);
        assert_eq!(b.mark, None);
        assert!(b.mark_ring.is_empty());
    }
}
