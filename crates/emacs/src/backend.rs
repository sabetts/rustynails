//! A ratatui backend with styled underlines and ConPTY-safe underline colors.

use std::io::{self, Write};

use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::style::{
    Attribute as CAttribute, Color as CColor, Colors as CColors, Print, SetAttribute,
    SetBackgroundColor, SetColors, SetForegroundColor,
};
use crossterm::terminal::{self, Clear, ClearType as CClearType};
use crossterm::{execute, queue};
use ratatui::backend::{Backend, ClearType, WindowSize};
use ratatui::buffer::Cell;
use ratatui::layout::{Position, Size};
use ratatui::style::{Color, Modifier};

use crate::ui::UNDERCURL;

/// A terminal backend that understands [`UNDERCURL`] and writes underline
/// colors with colon separators, which Windows ConPTY accepts.
pub struct AnsiBackend<W: Write> {
    writer: W,
    colors: bool,
}

impl<W: Write> AnsiBackend<W> {
    /// Create a backend that honors `NO_COLOR` for its lifetime.
    pub fn new(writer: W) -> Self {
        Self {
            writer,
            colors: !crossterm::style::Colored::ansi_color_disabled(),
        }
    }

    /// Consume the backend and return its writer.
    pub fn into_inner(self) -> W {
        self.writer
    }
}

impl<W: Write> Backend for AnsiBackend<W> {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        let mut fg = CColor::Reset;
        let mut bg = CColor::Reset;
        let mut underline_color = Color::Reset;
        let mut modifier = Modifier::empty();
        let mut underline = Underline::None;
        let mut last_pos: Option<Position> = None;
        for (x, y, cell) in content {
            if !matches!(last_pos, Some(p) if x == p.x + 1 && y == p.y) {
                queue!(self.writer, MoveTo(x, y))?;
            }
            last_pos = Some(Position { x, y });

            let cell_modifier = cell.modifier - Modifier::UNDERLINED - UNDERCURL;
            if cell_modifier != modifier {
                queue_modifier_diff(&mut self.writer, modifier, cell_modifier)?;
                modifier = cell_modifier;
            }

            let next_underline = if cell.modifier.contains(UNDERCURL) && self.colors {
                Underline::Curly
            } else if cell.modifier.contains(Modifier::UNDERLINED) {
                Underline::Straight
            } else {
                Underline::None
            };
            if next_underline != underline {
                match next_underline {
                    Underline::Curly => queue!(
                        self.writer,
                        SetAttribute(CAttribute::Underlined),
                        SetAttribute(CAttribute::Undercurled),
                    )?,
                    Underline::Straight => {
                        queue!(self.writer, SetAttribute(CAttribute::Underlined))?
                    }
                    Underline::None if underline != Underline::None => {
                        queue!(self.writer, SetAttribute(CAttribute::NoUnderline))?
                    }
                    Underline::None => {}
                }
                underline = next_underline;
            }

            let next_fg = ccolor(cell.fg);
            let next_bg = ccolor(cell.bg);
            if next_fg != fg || next_bg != bg {
                queue!(self.writer, SetColors(CColors::new(next_fg, next_bg)))?;
                fg = next_fg;
                bg = next_bg;
            }

            if self.colors && cell.underline_color != underline_color {
                write_underline_color(&mut self.writer, cell.underline_color)?;
                underline_color = cell.underline_color;
            }

            queue!(self.writer, Print(cell.symbol()))?;
        }

        queue!(
            self.writer,
            SetForegroundColor(CColor::Reset),
            SetBackgroundColor(CColor::Reset),
            SetAttribute(CAttribute::Reset),
        )?;
        if self.colors {
            write!(self.writer, "\x1b[59m")?;
        }
        Ok(())
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        execute!(self.writer, Hide)
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        execute!(self.writer, Show)
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        crossterm::cursor::position()
            .map(|(x, y)| Position { x, y })
            .map_err(io::Error::other)
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        let Position { x, y } = position.into();
        execute!(self.writer, MoveTo(x, y))
    }

    fn clear(&mut self) -> io::Result<()> {
        self.clear_region(ClearType::All)
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        execute!(
            self.writer,
            Clear(match clear_type {
                ClearType::All => CClearType::All,
                ClearType::AfterCursor => CClearType::FromCursorDown,
                ClearType::BeforeCursor => CClearType::FromCursorUp,
                ClearType::CurrentLine => CClearType::CurrentLine,
                ClearType::UntilNewLine => CClearType::UntilNewLine,
            })
        )
    }

    fn append_lines(&mut self, n: u16) -> io::Result<()> {
        for _ in 0..n {
            queue!(self.writer, Print("\n"))?;
        }
        self.writer.flush()
    }

    fn size(&self) -> io::Result<Size> {
        let (width, height) = terminal::size()?;
        Ok(Size { width, height })
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        let crossterm::terminal::WindowSize {
            columns,
            rows,
            width,
            height,
        } = terminal::window_size()?;
        Ok(WindowSize {
            columns_rows: Size {
                width: columns,
                height: rows,
            },
            pixels: Size { width, height },
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Underline {
    None,
    Straight,
    Curly,
}

fn queue_modifier_diff<W: Write>(w: &mut W, from: Modifier, to: Modifier) -> io::Result<()> {
    let removed = from - to;
    if removed.contains(Modifier::REVERSED) {
        queue!(w, SetAttribute(CAttribute::NoReverse))?;
    }

    let reset_intensity = removed.contains(Modifier::BOLD) || removed.contains(Modifier::DIM);
    if reset_intensity {
        queue!(w, SetAttribute(CAttribute::NormalIntensity))?;
        if to.contains(Modifier::DIM) {
            queue!(w, SetAttribute(CAttribute::Dim))?;
        }
        if to.contains(Modifier::BOLD) {
            queue!(w, SetAttribute(CAttribute::Bold))?;
        }
    }

    if removed.contains(Modifier::ITALIC) {
        queue!(w, SetAttribute(CAttribute::NoItalic))?;
    }
    if removed.contains(Modifier::CROSSED_OUT) {
        queue!(w, SetAttribute(CAttribute::NotCrossedOut))?;
    }
    if removed.contains(Modifier::HIDDEN) {
        queue!(w, SetAttribute(CAttribute::NoHidden))?;
    }
    if removed.contains(Modifier::SLOW_BLINK) || removed.contains(Modifier::RAPID_BLINK) {
        queue!(w, SetAttribute(CAttribute::NoBlink))?;
    }

    let added = to - from;
    if added.contains(Modifier::REVERSED) {
        queue!(w, SetAttribute(CAttribute::Reverse))?;
    }
    if added.contains(Modifier::BOLD) && !reset_intensity {
        queue!(w, SetAttribute(CAttribute::Bold))?;
    }
    if added.contains(Modifier::ITALIC) {
        queue!(w, SetAttribute(CAttribute::Italic))?;
    }
    if added.contains(Modifier::DIM) && !reset_intensity {
        queue!(w, SetAttribute(CAttribute::Dim))?;
    }
    if added.contains(Modifier::CROSSED_OUT) {
        queue!(w, SetAttribute(CAttribute::CrossedOut))?;
    }
    if added.contains(Modifier::HIDDEN) {
        queue!(w, SetAttribute(CAttribute::Hidden))?;
    }
    if added.contains(Modifier::SLOW_BLINK) {
        queue!(w, SetAttribute(CAttribute::SlowBlink))?;
    }
    if added.contains(Modifier::RAPID_BLINK) {
        queue!(w, SetAttribute(CAttribute::RapidBlink))?;
    }

    Ok(())
}

fn ccolor(color: Color) -> CColor {
    match color {
        Color::Reset => CColor::Reset,
        Color::Black => CColor::Black,
        Color::Red => CColor::DarkRed,
        Color::Green => CColor::DarkGreen,
        Color::Yellow => CColor::DarkYellow,
        Color::Blue => CColor::DarkBlue,
        Color::Magenta => CColor::DarkMagenta,
        Color::Cyan => CColor::DarkCyan,
        Color::Gray => CColor::Grey,
        Color::DarkGray => CColor::DarkGrey,
        Color::LightRed => CColor::Red,
        Color::LightGreen => CColor::Green,
        Color::LightBlue => CColor::Blue,
        Color::LightYellow => CColor::Yellow,
        Color::LightMagenta => CColor::Magenta,
        Color::LightCyan => CColor::Cyan,
        Color::White => CColor::White,
        Color::Indexed(i) => CColor::AnsiValue(i),
        Color::Rgb(r, g, b) => CColor::Rgb { r, g, b },
    }
}

fn write_underline_color<W: Write>(w: &mut W, color: Color) -> io::Result<()> {
    match color {
        Color::Reset => write!(w, "\x1b[59m"),
        Color::Indexed(i) => write!(w, "\x1b[58:5:{i}m"),
        Color::Rgb(r, g, b) => write!(w, "\x1b[58:2::{r}:{g}:{b}m"),
        named => match ansi_index(named) {
            Some(i) => write!(w, "\x1b[58:5:{i}m"),
            None => Ok(()),
        },
    }
}

fn ansi_index(color: Color) -> Option<u8> {
    Some(match color {
        Color::Black => 0,
        Color::Red => 1,
        Color::Green => 2,
        Color::Yellow => 3,
        Color::Blue => 4,
        Color::Magenta => 5,
        Color::Cyan => 6,
        Color::Gray => 7,
        Color::DarkGray => 8,
        Color::LightRed => 9,
        Color::LightGreen => 10,
        Color::LightYellow => 11,
        Color::LightBlue => 12,
        Color::LightMagenta => 13,
        Color::LightCyan => 14,
        Color::White => 15,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Style;

    fn backend(colors: bool) -> AnsiBackend<Vec<u8>> {
        AnsiBackend {
            writer: Vec::new(),
            colors,
        }
    }

    fn cell(symbol: &str, style: Style) -> Cell {
        let mut cell = Cell::default();
        cell.set_symbol(symbol);
        cell.set_style(style);
        cell
    }

    fn render(backend: &mut AnsiBackend<Vec<u8>>, cells: &[Cell]) -> String {
        backend
            .draw(
                cells
                    .iter()
                    .enumerate()
                    .map(|(x, cell)| (x as u16, 0, cell)),
            )
            .unwrap();
        let bytes = std::mem::take(&mut backend.writer);
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn curly_underline_emits_plain_then_curly_and_colon_color() {
        let cell = cell(
            "x",
            Style::default()
                .add_modifier(Modifier::UNDERLINED | UNDERCURL)
                .underline_color(Color::Rgb(255, 0, 0)),
        );
        let out = render(&mut backend(true), &[cell]);
        assert!(out.contains("\x1b[4m"));
        assert!(out.contains("\x1b[4:3m"));
        assert!(out.contains("\x1b[58:2::255:0:0m"));
        assert!(!out.contains("\x1b[58;"));
    }

    #[test]
    fn straight_underline_skips_the_curl_sequence() {
        let cell = cell(
            "x",
            Style::default()
                .add_modifier(Modifier::UNDERLINED)
                .underline_color(Color::Rgb(255, 0, 0)),
        );
        let out = render(&mut backend(true), &[cell]);
        assert!(out.contains("\x1b[4m"));
        assert!(!out.contains("\x1b[4:3m"));
        assert!(out.contains("\x1b[58:2::255:0:0m"));
        assert!(!out.contains("\x1b[58;"));
    }

    #[test]
    fn plain_underline_has_no_color_sequence() {
        let cell = cell("x", Style::default().add_modifier(Modifier::UNDERLINED));
        let out = render(&mut backend(true), &[cell]);
        assert!(out.contains("\x1b[4m"));
        assert!(!out.contains("\x1b[58"));
    }

    #[test]
    fn leaving_an_underline_clears_it() {
        let underlined = cell("a", Style::default().add_modifier(Modifier::UNDERLINED));
        let plain = cell("b", Style::default());
        let out = render(&mut backend(true), &[underlined, plain]);
        assert!(out.contains("\x1b[24m"));
    }

    #[test]
    fn no_color_keeps_plain_underlines_and_skips_curl() {
        let cell = cell(
            "x",
            Style::default()
                .add_modifier(Modifier::UNDERLINED | UNDERCURL)
                .underline_color(Color::Rgb(255, 0, 0)),
        );
        let out = render(&mut backend(false), &[cell]);
        assert!(out.contains("\x1b[4m"));
        assert!(!out.contains("\x1b[4:3m"));
        assert!(!out.contains("\x1b[58"));
    }
}
