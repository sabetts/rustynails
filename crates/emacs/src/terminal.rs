//! Terminal setup and teardown shared by the programs.

use std::io::Stdout;

use anyhow::Result;
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::{Backend, CrosstermBackend};
use ratatui::buffer::{Buffer, Cell, CellDiffOption};
use ratatui::{Frame, Terminal};
use unicode_width::UnicodeWidthStr;

/// Which optional terminal features a program wants.
#[derive(Debug, Clone, Copy)]
pub struct TerminalOptions {
    pub mouse: bool,
    pub focus: bool,
}

/// Enter raw mode and the alternate screen, enabling the requested features.
pub fn init(options: TerminalOptions) -> Result<Terminal<CrosstermBackend<Stdout>>> {
    init_with_backend(CrosstermBackend::new(std::io::stdout()), options)
}

/// Enter raw mode and the alternate screen with a caller-supplied backend.
pub fn init_with_backend<B: Backend>(backend: B, options: TerminalOptions) -> Result<Terminal<B>>
where
    B::Error: Send + Sync + 'static,
{
    enable_raw_mode()?;
    let mut out = std::io::stdout();
    execute!(out, EnterAlternateScreen, EnableBracketedPaste)?;
    if options.focus {
        execute!(out, EnableFocusChange)?;
    }
    if options.mouse {
        execute!(out, EnableMouseCapture)?;
    }
    Ok(Terminal::new(backend)?)
}

/// Force a full repaint when the active buffer changes.
///
/// The terminal's real contents can drift from ratatui's previous frame (for
/// example with ambiguous-width glyphs), and a diff-only redraw then leaves
/// fragments of the old buffer visible after switching to a shorter one. This
/// invalidates ratatui's previous frame without clearing the physical screen:
/// the next draw emits every cell, but nothing is blanked first.
pub fn repaint_for_buffer_switch<B: Backend>(
    terminal: &mut Terminal<B>,
    drawn: &mut Option<usize>,
    current: usize,
) -> bool {
    if *drawn != Some(current) {
        terminal.swap_buffers();
        *drawn = Some(current);
        true
    } else {
        false
    }
}

/// Draw one frame, repairing cells a normal diff cannot see.
///
/// After [`repaint_for_buffer_switch`] resets ratatui's previous buffer,
/// non-blank cells are emitted by the diff, but blank cells already match the
/// reset buffer and are skipped. Write those blanks directly so the whole
/// frame is refreshed without first clearing the screen.
pub fn render_frame<B: Backend>(
    terminal: &mut Terminal<B>,
    full_repaint: bool,
    draw: impl FnOnce(&mut Frame),
) -> Result<(), B::Error> {
    let buffer = {
        let frame = terminal.draw(draw)?;
        full_repaint.then(|| frame.buffer.clone())
    };
    if let Some(buffer) = buffer {
        let backend = terminal.backend_mut();
        paint_missing_blank_cells(backend, &buffer)?;
        backend.flush()?;
    }
    Ok(())
}

fn paint_missing_blank_cells<B: Backend>(backend: &mut B, buffer: &Buffer) -> Result<(), B::Error> {
    let width = buffer.area.width as usize;
    if width == 0 {
        return Ok(());
    }
    let mut updates = Vec::new();
    let mut to_skip = 0usize;
    for (i, cell) in buffer.content().iter().enumerate() {
        if to_skip == 0 && !cell_is_skipped(cell) && *cell == Cell::EMPTY {
            let x = buffer.area.x + (i % width) as u16;
            let y = buffer.area.y + (i / width) as u16;
            updates.push((x, y, cell));
        }
        to_skip = cell.symbol().width().saturating_sub(1);
    }
    backend.draw(updates.into_iter())
}

#[allow(deprecated)]
fn cell_is_skipped(cell: &Cell) -> bool {
    matches!(cell.diff_option, CellDiffOption::Skip) || cell.skip
}

/// Undo [`init`], restoring the terminal even if the app failed.
pub fn restore<B: Backend>(terminal: &mut Terminal<B>, options: TerminalOptions) {
    disable_raw_mode().ok();
    let mut out = std::io::stdout();
    if options.mouse {
        execute!(out, DisableMouseCapture).ok();
    }
    if options.focus {
        execute!(out, DisableFocusChange).ok();
    }
    execute!(out, DisableBracketedPaste, LeaveAlternateScreen).ok();
    terminal.show_cursor().ok();
}
