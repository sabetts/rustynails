//! Application state and the event loop.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{self, Event as TermEvent, KeyEvent, KeyEventKind};
use ratatui::backend::Backend;
use ratatui::layout::Rect;
use ratatui::Terminal;

use crate::buffer_menu::{BufferMenu, BufferMenuEntry, MenuMark};
use crate::config::Config;
use crate::dired::{Dired, Mark, SortKey};
use crate::file;
use crate::hexl;
use crate::message_log::MessageLog;
use crate::paste;
use crate::shell;
use crate::syntax;
use crate::ui;
use emacs::arg::ArgState;
use emacs::buffer::{Buffer, Color, Line, Pos, Style};
use emacs::input::History;
use emacs::keymap::{self, Action};
use emacs::kill::{KillOutcome, KillState};
use emacs::kmacro::Kmacro;
use emacs::prompt::{visible_candidates, PROMPT_CANDIDATE_ROWS};
use emacs::search::{Search, SearchDirection};
use emacs::spell::{Checker, SpellSession};
use emacs::state::{Dabbrev, LastCommand};
use emacs::theme::Theme;
use emacs::window::{
    buffer_char_size, capture_view, restore_view, sensible_split_axis, WindowDirection, WindowSet,
};
pub use emacs::window::{
    Divider, SplitAxis, Window, WindowHistoryEntry, WindowId, WindowTree, WindowView,
};

/// What kind of content a buffer holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A free text buffer (like Emacs's `*scratch*`).
    Scratch,
    /// The `*Help*` buffer.
    Help,
    /// The `*Buffer List*` buffer.
    BufferMenu,
    /// A Dired directory listing.
    Dired,
    /// A read-only file view.
    File,
    /// A read-only image view (GUI only).
    Image,
    /// A read-only hex viewer (Emacs `hexl-mode`).
    Hexl,
    /// Read-only output from a shell command.
    Shell,
    /// The `*Messages*` log of echo-area messages.
    Messages,
    /// The temporary `*Choices*` buffer used by `M-$`.
    Choices,
}

/// One window showing an image buffer, as recorded by the last draw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImagePane {
    pub buffer: usize,
    pub area: Rect,
}

/// One buffer.
pub struct Buf {
    pub name: String,
    pub kind: Kind,
    pub buffer: Buffer,
    /// Directory listing state, for `Dired` buffers.
    pub dired: Option<Dired>,
    /// Buffer-list state, for `*Buffer List*`.
    buffer_menu: Option<BufferMenu>,
    /// Editable filename state, for Wdired buffers.
    dired_edit: Option<DiredEdit>,
    /// Offset column width, for `Hexl` buffers (see `hexl_highlights`).
    pub hexl_width: Option<usize>,
    /// Monotonic stamp of the most recent visit, for buffer-list ordering.
    last_visited: u64,
}

impl emacs::registry::VisitOrder for Buf {
    fn last_visited(&self) -> u64 {
        self.last_visited
    }
}

impl emacs::registry::Named for Buf {
    fn name(&self) -> &str {
        &self.name
    }
}

pub struct DiredKillData {
    replacements: Vec<(WindowId, Option<WindowHistoryEntry>)>,
}

impl emacs::registry::BufferHost for App {
    type KillData = DiredKillData;

    fn buffer_count(&self) -> usize {
        self.buffers.len()
    }

    fn current_index(&self) -> usize {
        self.current
    }

    fn set_current_index(&mut self, idx: usize) {
        self.current = idx;
    }

    fn previous_index(&self) -> usize {
        self.previous
    }

    fn set_previous_index(&mut self, idx: usize) {
        self.previous = idx;
    }

    fn next_visit_stamp(&mut self) -> u64 {
        self.visit_seq += 1;
        self.visit_seq
    }

    fn set_last_visited(&mut self, idx: usize, stamp: u64) {
        self.buffers[idx].last_visited = stamp;
    }

    fn before_switch(&mut self, _old: usize, _new: usize) {
        self.save_active_view();
    }

    fn after_switch(&mut self, _old: usize, new: usize) {
        let cols = self.viewport_cols;
        let height = self.viewport_rows.max(1);
        let margin = self.scroll_margin;
        let buf = &mut self.buffers[new].buffer;
        buf.set_width(cols);
        buf.ensure_point_visible(height, margin);
        let view = capture_view(&self.buffers[new].buffer);
        self.set_window_buffer(self.active_window_id(), new, view);
    }

    fn revisiting_current_is_noop(&self) -> bool {
        true
    }

    fn prepare_kill(&mut self, idx: usize) -> Result<Self::KillData, String> {
        if self.buffers[idx].kind == Kind::Scratch {
            return Err("Cannot kill *scratch*".to_string());
        }
        if self.buffers[idx].kind == Kind::Choices {
            return Err("Cannot kill *Choices*".to_string());
        }
        if self.buffers[idx].kind == Kind::Messages {
            self.message_log.clear();
            self.last_logged_message = self.message.clone();
        }
        let name = self.buffers[idx].name.clone();
        if self
            .shell_job
            .as_ref()
            .is_some_and(|job| job.buffer_name.as_deref() == Some(name.as_str()))
        {
            if let Some(job) = &mut self.shell_job {
                job.process.kill();
            }
            self.shell_job = None;
            self.message = Some("Shell command killed".to_string());
        }
        self.save_active_view();
        let replacements = self.windows.kill_replacements(idx, self.buffers.len());
        Ok(DiredKillData { replacements })
    }

    fn set_message(&mut self, message: String) {
        self.message = Some(message);
    }

    fn remove_entry(&mut self, idx: usize) {
        self.buffers.remove(idx);
        // Removing a buffer shifts indices, so the painted index no longer
        // identifies the same buffer.
        self.drawn_buffer = None;
    }

    fn after_remove(&mut self, idx: usize, data: Self::KillData) {
        let fallback = idx.min(self.buffers.len().saturating_sub(1));
        let fallback_view = capture_view(&self.buffers[fallback].buffer);
        let active_replacement =
            self.windows
                .remove_buffer(idx, fallback, fallback_view, data.replacements);
        if let Some((buffer, view)) = active_replacement {
            self.current = buffer;
            restore_view(&mut self.buffers[buffer].buffer, view);
            self.note_buffer_visit(buffer);
        } else if let Some(buffer) = emacs::registry::index_after_removing(self.current, idx) {
            self.current = buffer;
        } else {
            self.current = fallback;
        }
        self.windows.set_active_buffer(self.current);
        self.previous =
            emacs::registry::index_after_removing(self.previous, idx).unwrap_or(fallback);
        if self.previous == self.current {
            self.previous = self
                .windows
                .active_history_previous(self.current)
                .unwrap_or(fallback);
        }
    }
}

impl emacs::prompt::PromptHost for App {
    fn prompt_take_quoted(&mut self) -> bool {
        if self.quoted {
            self.quoted = false;
            self.message = None;
            true
        } else {
            false
        }
    }

    fn prompt_set_quoted(&mut self, quoted: bool) {
        self.quoted = quoted;
    }

    fn prompt_start_echo(&mut self, hint: &str) {
        self.start_echo(hint);
    }

    fn prompt_cx(&self) -> bool {
        self.prompt.as_ref().is_some_and(|edit| edit.cx)
    }

    fn prompt_set_cx(&mut self, cx: bool) {
        if let Some(edit) = self.prompt.as_mut() {
            edit.cx = cx;
        }
    }

    fn prompt_candidate_count(&self) -> usize {
        let Some(edit) = self.prompt.as_ref() else {
            return 0;
        };
        match &edit.kind {
            DiredPromptKind::SwitchBuffer { .. } => self.switch_candidates(&edit.input).len(),
            DiredPromptKind::KillBuffer => self.kill_candidates(&edit.input).len(),
            DiredPromptKind::FindFile { dired, .. } => {
                self.file_candidates(&edit.input, *dired).len()
            }
            DiredPromptKind::Rename { copy } => self
                .file_candidates(
                    &edit.input,
                    *copy || self.dired_paths(Mark::Marked).len() > 1,
                )
                .len(),
            DiredPromptKind::CreateDirectory => self.file_candidates(&edit.input, false).len(),
            DiredPromptKind::ShellCommand => edit.candidates.len(),
            DiredPromptKind::MarkExtension
            | DiredPromptKind::Confirm { .. }
            | DiredPromptKind::SpellReplace => 0,
        }
    }

    fn prompt_move_selection(&mut self, count: usize, delta: isize) {
        App::prompt_move(self, count, delta);
    }

    fn prompt_cancel(&mut self) {
        App::cancel_prompt(self);
    }

    fn prompt_abort(&mut self) {
        App::cancel_prompt(self);
    }

    fn prompt_commit(&mut self) {
        App::commit_prompt(self);
    }

    fn prompt_complete(&mut self) {
        App::prompt_complete(self);
    }

    fn prompt_last_command(&self) -> LastCommand {
        self.last_command
    }

    fn prompt_set_last_command(&mut self, command: LastCommand) {
        self.last_command = command;
    }

    fn prompt_reset_dabbrev(&mut self) {
        self.dabbrev = None;
    }

    fn prompt_reset_history_navigation(&mut self) {
        self.history.reset_navigation();
        self.file_history.reset_navigation();
        self.shell_history.reset_navigation();
    }

    fn prompt_insert(&mut self, c: char) {
        App::prompt_insert(self, c);
    }

    fn prompt_insert_str(&mut self, text: &str) {
        App::prompt_insert_str(self, text);
    }

    fn prompt_delete_backward(&mut self) {
        App::prompt_delete_backward(self);
    }

    fn prompt_delete_forward(&mut self) {
        App::prompt_delete_forward(self);
    }

    fn prompt_move_cursor(&mut self, delta: isize) {
        App::prompt_move_cursor(self, delta);
    }

    fn prompt_cursor_start(&mut self) {
        App::prompt_cursor_start(self);
    }

    fn prompt_cursor_end(&mut self) {
        App::prompt_cursor_end(self);
    }

    fn prompt_backward_word(&mut self) {
        App::prompt_backward_word(self);
    }

    fn prompt_forward_word(&mut self) {
        App::prompt_forward_word(self);
    }

    fn prompt_upcase_word(&mut self) {
        App::prompt_case_word(self, true);
    }

    fn prompt_downcase_word(&mut self) {
        App::prompt_case_word(self, false);
    }

    fn prompt_capitalize_word(&mut self) {
        if App::prompt_edit(self, |edit| edit.capitalize_word()) == Some(true) {
            self.last_command = LastCommand::Other;
        }
    }

    fn prompt_transpose_chars(&mut self) {
        App::prompt_transpose_chars(self);
    }

    fn prompt_transpose_words(&mut self) {
        App::prompt_transpose_words(self);
    }

    fn prompt_backward_kill_word(&mut self, prev: LastCommand) {
        App::prompt_backward_kill_word(self, prev);
    }

    fn prompt_kill_word(&mut self, prev: LastCommand) {
        App::prompt_kill_word(self, prev);
    }

    fn prompt_kill_line(&mut self, prev: LastCommand) {
        App::prompt_kill_line(self, prev);
    }

    fn prompt_set_mark(&mut self) {
        App::prompt_set_mark(self);
    }

    fn prompt_kill_region(&mut self, prev: LastCommand) {
        App::prompt_kill_region(self, prev);
    }

    fn prompt_copy_region(&mut self, prev: LastCommand) {
        App::prompt_copy_region(self, prev);
    }

    fn prompt_yank(&mut self) {
        App::prompt_yank(self);
    }

    fn prompt_yank_pop(&mut self, prev: LastCommand) {
        App::prompt_yank_pop(self, prev);
    }

    fn prompt_history_prev(&mut self) {
        App::prompt_history_prev(self);
    }

    fn prompt_history_next(&mut self) {
        App::prompt_history_next(self);
    }

    fn prompt_dabbrev_expand(&mut self) {}

    fn prompt_exchange_point_and_mark(&mut self) {
        App::prompt_exchange_point_and_mark(self);
    }
}

#[derive(Debug, Clone)]
struct DiredEdit {
    /// The original listing, restored when changes are aborted.
    old_lines: Vec<Line>,
    old_point: Pos,
    /// Edited names, one per `Dired.entries` item.
    names: Vec<String>,
}

/// What an active minibuffer prompt is asking for.
#[derive(Debug, Clone)]
pub enum DiredPromptKind {
    /// `C-x 4 b`: switch the buffer in the other window.
    SwitchBuffer {
        other_window: bool,
    },
    KillBuffer,
    /// Find a file (`C-x C-f`) or open a Dired buffer (`C-x d`).
    FindFile {
        /// `true` for `C-x d` (a directory listing), `false` for a file.
        dired: bool,
        /// `C-x 4 f` / `C-x 4 d`: show it in the other window.
        other_window: bool,
    },
    /// Read a destination for the marked files, or the file at point (`R`
    /// renames/moves; `C` copies when `copy` is true).
    Rename {
        copy: bool,
    },
    /// Read a file extension; every file ending in it is marked (`* .`).
    MarkExtension,
    /// Read a directory name to create (`+`).
    CreateDirectory,
    /// Read a shell command (`M-!`).
    ShellCommand,
    /// Type a replacement for the active `M-$` session.
    SpellReplace,
    /// A `yes-or-no-p` confirmation: type the answer, then `RET`.
    Confirm {
        message: String,
        action: PendingAction,
    },
}

/// The active minibuffer prompt, if any.
pub type Prompt = Option<emacs::prompt::PromptEdit<DiredPromptKind>>;

/// A completion for the shell-command prompt. `start` and `end` are char
/// indices of the token to replace, and candidates are replacement tokens.
struct ShellCompletion {
    start: usize,
    end: usize,
    candidates: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompletionPathStyle {
    Native,
    GitBash,
}

/// A deferred action awaiting confirmation.
#[derive(Debug, Clone)]
pub enum PendingAction {
    Flagged,
    Marked,
    Current(PathBuf),
    /// Continue deleting after the user confirmed a non-empty directory.
    Delete {
        paths: Vec<PathBuf>,
        index: usize,
        deleted: usize,
        errors: Vec<String>,
        all: bool,
    },
    /// Continue a Wdired commit after confirming an overwrite.
    WdiredCommit(WdiredCommit),
    /// Kill the live shell output buffer and its process.
    KillShellBuffer {
        name: String,
    },
}

/// Rename operations and pending overwrite confirmations for Wdired.
#[derive(Debug, Clone)]
pub struct WdiredCommit {
    /// Entry index, source path, and target path for each changed name.
    renames: Vec<(usize, PathBuf, PathBuf)>,
    /// Positions in `renames` whose target already exists.
    conflicts: Vec<usize>,
    next_conflict: usize,
}

#[derive(Debug, Clone)]
struct RenameWork {
    /// Index of the corresponding entry in the old listing.
    plan: usize,
    original: PathBuf,
    current: PathBuf,
    target: PathBuf,
}

/// A shell command whose first second is foreground and whose remaining
/// lifetime is background.
struct ShellJob {
    process: shell::ShellProcess,
    /// While set, the command is foreground and `C-g` cancels it. Once the
    /// deadline passes, output is shown in `*Shell Command Output*`.
    foreground_until: Option<Instant>,
    /// The output buffer once the command has been backgrounded.
    buffer_name: Option<String>,
    /// How much of the output has already been rendered.
    rendered: usize,
}

#[derive(Debug, Clone)]
struct DiredReload {
    dir: PathBuf,
    sort: SortKey,
    marks: Vec<(String, Mark)>,
    preferred: Option<String>,
    fallback: Vec<String>,
    default_point: Pos,
}

/// A pending multi-key prefix (`C-x`, `C-c`, `C-h`, or Dired's `*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Prefix {
    #[default]
    None,
    CtrlX,
    /// `C-x 4` (`C-x 4 b`, `C-x 4 d`, `C-x 4 f`).
    CtrlX4,
    /// `M-g` (window movement and numbering).
    MetaG,
    CtrlC,
    Help,
    /// Dired's `*` marking prefix (`* !`, `* .`).
    Star,
}

/// How long after a detected paste we keep folding queued keys into it, so a
/// paste delivered in chunks is not interpreted as commands.
const PASTE_LATCH: Duration = Duration::from_millis(50);

/// How long to wait before echoing an incomplete prefix key (`C-c-`), like
/// Emacs's `echo-keystrokes` (default one second).
const PREFIX_ECHO_DELAY: Duration = Duration::from_secs(1);

/// How long `read-answer` shows its "Please answer ..." message after an
/// unrecognized reply before asking again.
const CONFIRM_FLASH: Duration = Duration::from_secs(2);

/// How long a shell command stays foreground before it is shown in an output
/// buffer and allowed to continue in the background.
#[cfg(not(test))]
const SHELL_FOREGROUND_WAIT: Duration = Duration::from_secs(1);
/// Tests that need backgrounding set their own short wait; keeping other test
/// commands foreground avoids races with slower shell startup.
#[cfg(test)]
const SHELL_FOREGROUND_WAIT: Duration = Duration::from_secs(30);

/// How often the event loop checks on a running shell command.
const SHELL_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Top-level application.
pub struct App {
    pub config: Config,
    pub theme: Theme,
    /// Colors used to draw the point, independent of the text under it.
    pub cursor_style: Style,
    pub buffers: Vec<Buf>,
    pub current: usize,
    pub previous: usize,
    pub(crate) windows: WindowSet,
    /// The active buffer index last painted, so a switch can force a full
    /// repaint instead of trusting ratatui's diff against a possibly-drifted
    /// terminal screen.
    drawn_buffer: Option<usize>,
    /// Monotonic counter for the most recent buffer visit, for list ordering.
    visit_seq: u64,
    pub history: History,
    /// Paths submitted through file-related prompts.
    file_history: History,
    pub search: Search,
    pub message: Option<String>,
    /// Where to draw point in a non-prompt echo-area message (used while a
    /// foreground shell command runs).
    message_cursor: Option<usize>,
    /// The log shown by `C-h e`.
    message_log: MessageLog,
    /// The most recent message copied into `message_log`.
    last_logged_message: Option<String>,
    pub kills: KillState,
    /// Height (in rows) of the buffer view, from the last draw.
    pub viewport_rows: usize,
    /// Width (in columns) of the buffer view, from the last draw.
    pub viewport_cols: usize,
    pub should_quit: bool,
    pub prompt: Prompt,
    /// The embedded dictionary, loaded on first use.
    spell: Option<Checker>,
    /// The active `M-$` session, if any.
    pub spell_session: Option<SpellSession>,
    /// The temporary `*Choices*` window, if one is showing.
    spell_window: Option<WindowId>,
    /// Height available to the source and choices windows together.
    spell_total_rows: usize,
    /// Height of the minibuffer during the current prompt, never shrinking as
    /// the candidate list narrows.
    minibuffer_rows: u16,
    /// Whether the previous frame had an active minibuffer prompt. Used so a
    /// prompt can shrink after a multi-line echo message.
    minibuffer_had_prompt: bool,
    prefix: Prefix,
    /// A pending prefix key or numeric-argument hint (`C-c-`, `C-u`), shown
    /// after an idle delay the way Emacs's `echo-keystrokes` does.
    prefix_echo: Option<(String, Instant)>,
    /// Whether this key follows an already-shown prefix echo, so the next
    /// hint in the sequence should update immediately instead of waiting.
    echo_immediate: bool,
    /// A confirmation waiting behind an invalid-answer message: the prompt to
    /// restore, and when to restore it if no key arrives first.
    confirm_flash: Option<(Prompt, Instant)>,
    /// Pending `M-w` indication: (position to restore, deadline).
    copy_flash: Option<(Pos, Instant)>,
    numeric_arg: Option<ArgState>,
    /// A numeric argument carried across a `C-x` prefix (`C-u 3 C-x e`).
    prefix_arg: Option<ArgState>,
    /// The keyboard macro being recorded or replayed (`C-x (`, `C-x e`).
    kmacro: Kmacro,
    quoted: bool,
    last_command: LastCommand,
    dabbrev: Option<Dabbrev>,
    /// While set, key events are treated as part of an in-progress paste (a
    /// Windows paste delivered as individual keys; see `handle_term_event`).
    pasting_until: Option<Instant>,
    /// Whether Dired shows sizes human-readably (`ls -h`); `ui.human_sizes`.
    human_sizes: bool,
    /// Rows of padding kept above/below point before scrolling.
    scroll_margin: usize,
    /// Whether image buffers can be displayed by this frontend.
    images_enabled: bool,
    /// Image-buffer windows recorded during the last draw.
    image_panes: Vec<ImagePane>,
    /// The one shell command currently running, foreground or background.
    shell_job: Option<ShellJob>,
    /// The directory the most recent shell command ran in, for the output buffer.
    shell_dir: Option<PathBuf>,
    /// How long a new shell command stays foreground. Tests shorten this.
    shell_foreground_wait: Duration,
    /// Commands submitted through `M-!`.
    shell_history: History,
    /// PowerShell command names, loaded from the warm worker on the first
    /// command-position Tab.
    powershell_commands: Option<Vec<String>>,
    /// A warm PowerShell completion process, kept only while the `M-!` prompt
    /// is open.
    powershell_completer: Option<shell::PowerShellCompleter>,
}

impl App {
    pub fn new(config: Config) -> Self {
        let theme = Theme::for_background(config.ui.background);
        let human_sizes = config.ui.human_sizes;
        let scroll_margin = config.ui.scroll_margin;
        let clipboard = config.ui.clipboard;
        let cursor_style = Style::fg(Color::parse(&config.ui.cursor_fg).unwrap_or(Color::Black))
            .bg(Color::parse(&config.ui.cursor_bg).unwrap_or(Color::Yellow));
        let mut app = App {
            config,
            theme,
            cursor_style,
            buffers: Vec::new(),
            current: 0,
            previous: 0,
            windows: WindowSet::empty(),
            drawn_buffer: None,
            visit_seq: 0,
            history: History::default(),
            file_history: History::default(),
            search: Search::default(),
            message: None,
            message_cursor: None,
            message_log: MessageLog::default(),
            last_logged_message: None,
            kills: KillState::new(clipboard),
            viewport_rows: 20,
            viewport_cols: 80,
            should_quit: false,
            prompt: None,
            spell: None,
            spell_session: None,
            spell_window: None,
            spell_total_rows: 0,
            minibuffer_rows: 1,
            minibuffer_had_prompt: false,
            prefix: Prefix::None,
            prefix_echo: None,
            echo_immediate: false,
            confirm_flash: None,
            copy_flash: None,
            numeric_arg: None,
            prefix_arg: None,
            kmacro: Kmacro::default(),
            quoted: false,
            last_command: LastCommand::Other,
            dabbrev: None,
            pasting_until: None,
            human_sizes,
            scroll_margin,
            images_enabled: false,
            image_panes: Vec::new(),
            shell_job: None,
            shell_dir: None,
            shell_foreground_wait: SHELL_FOREGROUND_WAIT,
            shell_history: History::default(),
            powershell_commands: None,
            powershell_completer: None,
        };
        let scratch = app.new_buffer("*scratch*".to_string(), Kind::Scratch, Buffer::new());
        app.buffers[scratch]
            .buffer
            .set_content(scratch_lines().into_iter().map(Line::plain).collect());
        app.current = scratch;
        app.previous = scratch;
        app.windows = WindowSet::new(scratch, capture_view(&app.buffers[scratch].buffer));
        // Open a Dired buffer for the home directory and show it on boot.
        if let Some(home) = home_dir() {
            app.open_dired(home);
        }
        app
    }

    fn new_buffer(&mut self, name: String, kind: Kind, buffer: Buffer) -> usize {
        self.buffers.push(Buf {
            name,
            kind,
            buffer,
            dired: None,
            buffer_menu: None,
            dired_edit: None,
            hexl_width: None,
            last_visited: 0,
        });
        self.buffers.len() - 1
    }

    // ---- accessors ---------------------------------------------------------

    pub fn current(&self) -> &Buf {
        &self.buffers[self.current]
    }

    pub fn current_mut(&mut self) -> &mut Buf {
        let i = self.current;
        &mut self.buffers[i]
    }

    /// Enable image buffers. Only the GUI frontend calls this.
    pub fn enable_image_mode(&mut self) {
        self.images_enabled = true;
    }

    pub fn images_enabled(&self) -> bool {
        self.images_enabled
    }

    /// Image-buffer windows from the last draw.
    pub fn image_panes(&self) -> &[ImagePane] {
        &self.image_panes
    }

    pub(crate) fn set_image_panes(&mut self, panes: Vec<ImagePane>) {
        self.image_panes = panes;
    }

    fn find_buffer(&self, name: &str) -> Option<usize> {
        if let Some(i) = self.buffers.iter().position(|b| b.name == name) {
            return Some(i);
        }
        // Fall back to a case-insensitive match.
        let lower = name.to_lowercase();
        self.buffers
            .iter()
            .position(|b| b.name.to_lowercase() == lower)
    }

    pub fn mode_line_name(&self) -> String {
        self.mode_line_name_for(self.current)
    }

    #[cfg(test)]
    pub fn mode_line_mode(&self) -> String {
        self.mode_line_mode_for(self.current)
    }

    pub fn mode_line_name_for(&self, idx: usize) -> String {
        self.buffers[idx].name.clone()
    }

    pub fn mode_line_mode_for(&self, idx: usize) -> String {
        match self.buffers[idx].kind {
            Kind::Scratch | Kind::File => "Fundamental".to_string(),
            Kind::Help => "Help".to_string(),
            Kind::BufferMenu => "Buffer Menu".to_string(),
            // Emacs shows the listing order in the mode name, e.g. "Dired by name".
            Kind::Dired if self.buffers[idx].dired_edit.is_some() => "Editable Dired".to_string(),
            Kind::Dired => match self.buffers[idx].dired.as_ref() {
                Some(d) => format!("Dired by {}", d.sort.label()),
                None => "Dired".to_string(),
            },
            Kind::Hexl => "Hexl".to_string(),
            Kind::Image => "Image".to_string(),
            Kind::Shell => "Shell Command".to_string(),
            Kind::Messages => "Messages".to_string(),
            Kind::Choices => "Choices".to_string(),
        }
    }

    pub(crate) fn window(&self, id: WindowId) -> Option<&Window> {
        self.windows.window(id)
    }

    pub(crate) fn window_tree(&self) -> &WindowTree {
        self.windows.tree()
    }

    pub(crate) fn active_window_id(&self) -> WindowId {
        self.windows.active_id()
    }

    pub(crate) fn set_window_areas(&mut self, areas: Vec<(WindowId, Rect)>) {
        self.windows.set_areas(areas);
    }

    pub(crate) fn set_dividers(&mut self, dividers: Vec<Divider>) {
        self.windows.set_dividers(dividers);
    }

    pub(crate) fn show_window_numbers(&self) -> bool {
        self.windows.show_numbers()
    }

    pub(crate) fn set_show_window_numbers(&mut self, show: bool) {
        self.windows.set_show_numbers(show);
    }

    /// The displayed number for a window: 1-9, then 0 for the tenth window.
    pub(crate) fn window_number(&self, id: WindowId) -> Option<u8> {
        self.windows.number(id)
    }

    fn save_active_view(&mut self) {
        let current = self.current;
        let view = capture_view(&self.buffers[current].buffer);
        self.windows.save_active_view(current, view);
    }

    /// Show `idx` in a window, recording the buffer it was showing before.
    fn set_window_buffer(&mut self, id: WindowId, idx: usize, view: WindowView) {
        if idx >= self.buffers.len() {
            return;
        }
        self.windows.set_window_buffer(id, idx, view);
    }

    fn note_buffer_visit(&mut self, idx: usize) {
        self.visit_seq += 1;
        self.buffers[idx].last_visited = self.visit_seq;
    }

    /// Column ranges to highlight in the hex view, so the byte under point is
    /// shown in both its hex and ASCII forms (like `hexl-mode`). Empty for
    /// non-hex buffers or when point is not over a byte.
    pub fn hexl_highlights(&self) -> Vec<(Pos, usize)> {
        let buf = self.current();
        if buf.kind != Kind::Hexl {
            return Vec::new();
        }
        let Some(width) = buf.hexl_width else {
            return Vec::new();
        };
        let point = buf.buffer.point();
        let line = buf.buffer.line(point.row).text();
        match hexl::byte_at(&line, point.col, width) {
            Some((hex_col, ascii_col)) => vec![
                (Pos::new(point.row, hex_col), 2),
                (Pos::new(point.row, ascii_col), 1),
            ],
            None => Vec::new(),
        }
    }

    fn switch_to(&mut self, idx: usize) {
        emacs::registry::switch_to(self, idx);
    }

    fn select_window(&mut self, id: WindowId) {
        if id == self.active_window_id() {
            return;
        }
        let current = self.current;
        let current_view = capture_view(&self.buffers[current].buffer);
        let Some((buffer, view)) = self.windows.select(id, current, current_view) else {
            return;
        };
        if buffer != current {
            self.previous = current;
        }
        self.current = buffer;
        restore_view(&mut self.buffers[buffer].buffer, view);
        self.note_buffer_visit(buffer);
    }

    fn split_active_window(&mut self, axis: SplitAxis) {
        let current = self.current;
        let view = capture_view(&self.buffers[current].buffer);
        if let Err(message) =
            self.windows
                .split(axis, self.viewport_cols, self.viewport_rows, current, view)
        {
            self.message = Some(message.to_string());
        }
    }

    fn delete_active_window(&mut self) {
        if self.windows.len() <= 1 {
            self.message = Some("Only one window".to_string());
            return;
        }
        let Some((buffer, view)) = self.windows.delete_active() else {
            return;
        };
        self.current = buffer;
        restore_view(&mut self.buffers[buffer].buffer, view);
        self.note_buffer_visit(buffer);
    }

    fn delete_other_windows(&mut self) {
        if self.windows.len() <= 1 {
            self.message = Some("Only one window".to_string());
            return;
        }
        let current = self.current;
        let view = capture_view(&self.buffers[current].buffer);
        self.windows.delete_others(current, view);
    }

    fn other_window(&mut self) {
        if let Some(id) = self.windows.next_id() {
            self.select_window(id);
        } else {
            self.message = Some("Only one window".to_string());
        }
    }

    fn next_window_id(&self) -> Option<WindowId> {
        self.windows.next_id()
    }

    fn focus_window_number(&mut self, number: u8) {
        if let Some(id) = self.windows.focus_number(number) {
            self.select_window(id);
        } else {
            self.message = Some(format!("No window {number}"));
        }
    }

    fn focus_direction(&mut self, direction: WindowDirection) {
        if let Some(id) = self.windows.focus_direction(direction) {
            self.select_window(id);
        } else {
            self.message = Some(format!(
                "No window {}",
                match direction {
                    WindowDirection::Left => "to the left",
                    WindowDirection::Right => "to the right",
                    WindowDirection::Up => "above",
                    WindowDirection::Down => "below",
                }
            ));
        }
    }

    fn sensible_split_axis(&self) -> SplitAxis {
        sensible_split_axis(self.viewport_cols, self.viewport_rows)
    }

    fn switch_buffer_in_other_window(&mut self, idx: usize) {
        if idx >= self.buffers.len() {
            return;
        }
        if self.windows.len() == 1 {
            self.split_active_window(self.sensible_split_axis());
        }
        let Some(other) = self.next_window_id() else {
            return;
        };
        self.save_active_view();
        let old = self.current;
        let view = capture_view(&self.buffers[idx].buffer);
        self.set_window_buffer(other, idx, view);
        self.previous = old;
        self.select_window(other);
    }

    /// Kill a buffer through an interactive request, asking first when it owns
    /// a running shell process.
    fn request_kill_buffer(&mut self, idx: usize) {
        if idx >= self.buffers.len() {
            return;
        }
        let name = self.buffers[idx].name.clone();
        let live = self
            .shell_job
            .as_ref()
            .is_some_and(|job| job.buffer_name.as_deref() == Some(name.as_str()));
        if live {
            self.prompt = Some(emacs::prompt::PromptEdit::new(DiredPromptKind::Confirm {
                message: format!("Buffer {name} has a running process; kill it? (yes or no) "),
                action: PendingAction::KillShellBuffer { name },
            }));
        } else {
            self.kill_buffer(idx);
        }
    }

    /// Kill a buffer. `*scratch*` cannot be killed.
    /// Kill a buffer. `*scratch*` cannot be killed.
    fn kill_buffer(&mut self, idx: usize) {
        emacs::registry::kill_buffer(self, idx);
    }

    // ---- shell commands ----------------------------------------------------

    /// `M-!`: read and run a shell command.
    fn start_shell_command(&mut self) {
        if self.shell_job.is_some() {
            self.message = Some("A shell command is already running".to_string());
            return;
        }
        self.shell_history.reset_navigation();
        self.powershell_completer = if self.config.shell.program == shell::ShellProgram::Powershell
        {
            let dir = self.shell_directory();
            let preload = self.powershell_commands.is_none();
            shell::PowerShellCompleter::start(&dir, preload).ok()
        } else {
            None
        };
        self.prompt = Some(emacs::prompt::PromptEdit::new(
            DiredPromptKind::ShellCommand,
        ));
    }

    fn run_shell_command(&mut self, command: &str) {
        let command = command.trim();
        if command.is_empty() {
            return;
        }
        if self.shell_job.is_some() {
            self.message = Some("A shell command is already running".to_string());
            return;
        }
        let dir = self.shell_directory();
        self.shell_dir = Some(dir.clone());
        match shell::ShellProcess::spawn_with_profile(command, &dir, self.config.shell.program) {
            Ok(process) => {
                self.shell_history.push(command);
                self.shell_job = Some(ShellJob {
                    process,
                    foreground_until: Some(Instant::now() + self.shell_foreground_wait),
                    buffer_name: None,
                    rendered: 0,
                });
                self.message = Some(format!("Shell command: {command}"));
                self.message_cursor = Some(0);
            }
            Err(err) => {
                self.message = Some(format!("Cannot run shell command: {err}"));
                self.message_cursor = None;
            }
        }
    }

    fn shell_directory(&self) -> PathBuf {
        self.buffer_directory()
            .unwrap_or_else(|| home_dir().unwrap_or_else(|| PathBuf::from(".")))
    }

    /// The directory associated with the current buffer, if it has one.
    fn buffer_directory(&self) -> Option<PathBuf> {
        if let Some(dired) = &self.current().dired {
            return Some(dired.dir.clone());
        }
        match self.current().kind {
            Kind::File | Kind::Hexl | Kind::Image => PathBuf::from(&self.current().name)
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
                .map(Path::to_path_buf),
            Kind::Shell => self.shell_dir.clone(),
            _ => None,
        }
    }

    /// Cancel a shell command that has not yet moved to the background.
    fn cancel_foreground_shell(&mut self) {
        if let Some(mut job) = self.shell_job.take() {
            job.process.kill();
        }
        self.message = Some("Shell command canceled".to_string());
        self.message_cursor = None;
    }

    /// Advance the active shell job, finalizing it or moving it to the output
    /// buffer once its foreground grace period has elapsed.
    fn poll_shell_job(&mut self) {
        let Some(job) = self.shell_job.as_mut() else {
            return;
        };
        job.process.pump();
        let status = match job.process.try_finish() {
            Ok(status) => status,
            Err(err) => {
                job.process.kill();
                self.shell_job = None;
                self.message = Some(format!("Shell command failed: {err}"));
                return;
            }
        };
        if let Some(status) = status {
            let background = job.buffer_name.take();
            let output = job.process.output().to_vec();
            self.shell_job = None;
            self.finish_shell_command(background.as_deref(), &output, status);
            return;
        }
        if job
            .foreground_until
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            job.foreground_until = None;
            job.buffer_name = Some(shell::OUTPUT_BUFFER.to_string());
            let output = job.process.output().to_vec();
            job.rendered = output.len();
            self.show_shell_output(&output, true);
            self.message = Some("Shell command running in background".to_string());
            self.message_cursor = None;
            return;
        }
        if job.buffer_name.is_some() {
            let output = job.process.output().to_vec();
            if output.len() != job.rendered {
                job.rendered = output.len();
                self.show_shell_output(&output, true);
            }
        }
    }

    fn finish_shell_command(
        &mut self,
        background: Option<&str>,
        output: &[u8],
        status: std::process::ExitStatus,
    ) {
        self.message_cursor = None;
        if output.is_empty() {
            if background.is_some() {
                self.show_shell_output(output, true);
            }
            self.message = Some(if status.success() {
                "(Shell command succeeded with no output)".to_string()
            } else {
                shell_failure_message(status)
            });
            return;
        }

        if background.is_some() {
            self.show_shell_output(output, true);
            self.message = (!status.success()).then(|| shell_failure_message(status));
            return;
        }

        let text = file::to_lines(output).join("\n");
        let mut echo = text.clone();
        if !status.success() {
            echo.push('\n');
            echo.push_str(&shell_failure_message(status));
        }
        if self.shell_output_echoes(&echo) {
            self.message = Some(echo);
        } else {
            self.show_shell_output(output, false);
            self.message = (!status.success()).then(|| shell_failure_message(status));
        }
    }

    /// Whether shell output can fit in the echo area, using Emacs's default
    /// `max-mini-window-height` of one quarter of the frame.
    fn shell_output_echoes(&self, text: &str) -> bool {
        let limit = (self.viewport_rows / 4).max(1);
        let width = self.viewport_cols.max(1);
        let mut rows = 0;
        for line in text.split('\n') {
            rows += line.chars().count().max(1).div_ceil(width);
            if rows > limit {
                return false;
            }
        }
        true
    }

    fn ensure_shell_buffer(&mut self) -> usize {
        if let Some(idx) = self.find_buffer(shell::OUTPUT_BUFFER) {
            self.buffers[idx].kind = Kind::Shell;
            self.buffers[idx].buffer.set_read_only(true);
            return idx;
        }
        let buffer = Buffer::read_only_from(vec![Line::plain("")]);
        self.new_buffer(shell::OUTPUT_BUFFER.to_string(), Kind::Shell, buffer)
    }

    fn update_shell_output(&mut self, idx: usize, output: &[u8], follow: bool) {
        let lines = file::to_lines(output)
            .into_iter()
            .map(Line::plain)
            .collect();
        let buffer = &mut self.buffers[idx].buffer;
        buffer.set_content(lines);
        buffer.set_read_only(true);
        if follow {
            buffer.end_of_buffer();
        } else {
            buffer.beginning_of_buffer();
        }
        self.buffers[idx].kind = Kind::Shell;
    }

    fn show_shell_output(&mut self, output: &[u8], follow: bool) {
        let idx = self.ensure_shell_buffer();
        self.update_shell_output(idx, output, follow);
        if self.current == idx {
            return;
        }
        if let Some(id) = self.windows.find_buffer_window(idx) {
            let width = self.window_width(id);
            self.buffers[idx].buffer.set_width(width);
            if follow {
                self.buffers[idx].buffer.end_of_buffer();
            } else {
                self.buffers[idx].buffer.beginning_of_buffer();
            }
            let view = capture_view(&self.buffers[idx].buffer);
            self.windows.set_window_view(id, view);
            return;
        }
        self.display_buffer_in_other_window(idx, follow);
    }

    /// Show a buffer in another window without selecting it.
    fn display_buffer_in_other_window(&mut self, idx: usize, follow: bool) {
        if idx >= self.buffers.len() || self.current == idx {
            return;
        }
        if let Some(id) = self.windows.find_buffer_window(idx) {
            let width = self.window_width(id);
            self.buffers[idx].buffer.set_width(width);
            if follow {
                self.buffers[idx].buffer.end_of_buffer();
            } else {
                self.buffers[idx].buffer.beginning_of_buffer();
            }
            let view = capture_view(&self.buffers[idx].buffer);
            self.windows.set_window_view(id, view);
            return;
        }
        let axis = if self.windows.len() == 1 {
            let axis = self.sensible_split_axis();
            self.split_active_window(axis);
            if self.windows.len() == 1 {
                self.switch_to(idx);
                return;
            }
            Some(axis)
        } else {
            None
        };
        let Some(other) = self.next_window_id() else {
            self.switch_to(idx);
            return;
        };
        self.save_active_view();
        let width = match axis {
            Some(SplitAxis::Right) => self.viewport_cols.saturating_sub(1) / 2,
            Some(SplitAxis::Below) | None => self.window_width(other),
        }
        .max(1);
        self.buffers[idx].buffer.set_width(width);
        if follow {
            self.buffers[idx].buffer.end_of_buffer();
        } else {
            self.buffers[idx].buffer.beginning_of_buffer();
        }
        let view = capture_view(&self.buffers[idx].buffer);
        self.set_window_buffer(other, idx, view);
    }

    // ---- dired -------------------------------------------------------------

    /// Open (or switch to) a Dired buffer for `dir`.
    fn open_dired(&mut self, dir: PathBuf) {
        if let Some(idx) = self.find_or_create_dired(dir) {
            self.switch_to(idx);
        }
    }

    /// Show (or switch to) a Dired buffer for `dir` in another window, like
    /// Emacs's `dired-other-window` (`C-x 4 d`).
    fn open_dired_other_window(&mut self, dir: PathBuf) {
        if let Some(idx) = self.find_or_create_dired(dir) {
            self.switch_buffer_in_other_window(idx);
        }
    }

    fn find_or_create_dired(&mut self, dir: PathBuf) -> Option<usize> {
        let name = dir.display().to_string();
        if let Some(idx) = self.find_buffer(&name) {
            return Some(idx);
        }
        match Dired::read(&dir, self.config.ui.show_hidden, self.human_sizes) {
            Ok(dired) => {
                let lines = dired.render(&self.theme);
                let buffer = Buffer::read_only_from(lines);
                let idx = self.new_buffer(name, Kind::Dired, buffer);
                self.buffers[idx].dired = Some(dired);
                self.goto_first_file(idx);
                Some(idx)
            }
            Err(err) => {
                self.message = Some(format!("Cannot read {}: {err}", dir.display()));
                None
            }
        }
    }

    /// Open (or switch to) a read-only view of `path`.
    pub fn open_file(&mut self, path: PathBuf) {
        if let Some(idx) = self.find_or_create_file(path) {
            self.switch_to(idx);
        }
    }

    /// Open (or switch to) a read-only view of `path` in the other window.
    fn open_file_other_window(&mut self, path: PathBuf) {
        if let Some(idx) = self.find_or_create_file(path) {
            self.switch_buffer_in_other_window(idx);
        }
    }

    /// Find or create a read-only view of `path` without selecting it.
    fn find_or_create_file(&mut self, path: PathBuf) -> Option<usize> {
        let name = path.display().to_string();
        if let Some(idx) = self.find_buffer(&name) {
            return Some(idx);
        }
        if self.images_enabled && file::is_image_path(&path) {
            return self.find_or_create_image(path);
        }
        match fs::read(&path) {
            Ok(bytes) if file::looks_binary(&bytes) => self.find_or_create_hexl(path, bytes),
            Ok(bytes) => {
                let raw = file::to_lines(&bytes);
                let lines = match syntax::detect(&path) {
                    Some(lang) => syntax::highlight(lang, &raw, &self.theme.syntax),
                    None => raw.into_iter().map(Line::plain).collect(),
                };
                let buffer = Buffer::read_only_from(lines);
                Some(self.new_buffer(name, Kind::File, buffer))
            }
            Err(err) => {
                self.message = Some(format!("Cannot read {}: {err}", path.display()));
                None
            }
        }
    }

    /// Create an image buffer without reading the file. The GUI decodes it.
    fn find_or_create_image(&mut self, path: PathBuf) -> Option<usize> {
        let name = path.display().to_string();
        if let Some(idx) = self.find_buffer(&name) {
            return Some(idx);
        }
        match fs::metadata(&path) {
            Ok(metadata) if metadata.is_file() => {
                let buffer = Buffer::read_only_from(vec![Line::plain("")]);
                Some(self.new_buffer(name, Kind::Image, buffer))
            }
            Ok(_) => {
                self.message = Some(format!("Not a file: {}", path.display()));
                None
            }
            Err(err) => {
                self.message = Some(format!("Cannot read {}: {err}", path.display()));
                None
            }
        }
    }

    /// Find or create a read-only hex view of a binary file without selecting it.
    fn find_or_create_hexl(&mut self, path: PathBuf, bytes: Vec<u8>) -> Option<usize> {
        let name = path.display().to_string();
        if let Some(idx) = self.find_buffer(&name) {
            return Some(idx);
        }
        let (buffer, width, truncated) = Self::hexl_buffer(&bytes);
        let idx = self.new_buffer(name, Kind::Hexl, buffer);
        self.buffers[idx].hexl_width = Some(width);
        if truncated {
            self.message = Some(format!(
                "{} is large; showing the first {} bytes",
                path.display(),
                hexl::MAX_BYTES
            ));
        }
        Some(idx)
    }

    /// Build a hexl buffer, truncating at `hexl::MAX_BYTES`.
    fn hexl_buffer(bytes: &[u8]) -> (Buffer, usize, bool) {
        let truncated = bytes.len() > hexl::MAX_BYTES;
        let shown = &bytes[..bytes.len().min(hexl::MAX_BYTES)];
        let mut lines = hexl::render(shown);
        if truncated {
            lines.push(Line::plain(""));
            lines.push(Line::plain(format!(
                "  ... file truncated: showing the first {} bytes ...",
                hexl::MAX_BYTES
            )));
        }
        let width = hexl::offset_width(shown.len());
        (Buffer::read_only_from(lines), width, truncated)
    }

    /// Switch `idx` from image mode to its hexl view.
    pub fn show_hexl_buffer(&mut self, idx: usize) -> bool {
        let Some(buf) = self.buffers.get(idx) else {
            return false;
        };
        if buf.kind != Kind::Image {
            return false;
        }
        let path = PathBuf::from(&buf.name);
        match fs::read(&path) {
            Ok(bytes) => {
                let (buffer, width, truncated) = Self::hexl_buffer(&bytes);
                self.buffers[idx].kind = Kind::Hexl;
                self.buffers[idx].hexl_width = Some(width);
                self.buffers[idx].buffer = buffer;
                self.drawn_buffer = None;
                self.message = Some(if truncated {
                    format!(
                        "{} is large; showing the first {} bytes",
                        path.display(),
                        hexl::MAX_BYTES
                    )
                } else {
                    format!("Displaying {}", path.display())
                });
                true
            }
            Err(err) => {
                self.message = Some(format!("Cannot read {}: {err}", path.display()));
                false
            }
        }
    }

    /// `C-c C-c`: toggle the current image buffer between Image and Hexl.
    /// Returns whether the key was handled.
    fn toggle_image_display(&mut self) -> bool {
        let idx = self.current;
        let path = PathBuf::from(&self.buffers[idx].name);
        match self.buffers[idx].kind {
            Kind::Image => self.show_hexl_buffer(idx),
            Kind::Hexl if file::is_image_path(&path) => {
                if !self.images_enabled {
                    self.message = Some("Image display requires diredrs-gui".to_string());
                    return true;
                }
                self.buffers[idx].kind = Kind::Image;
                self.buffers[idx].hexl_width = None;
                self.buffers[idx].buffer = Buffer::read_only_from(vec![Line::plain("")]);
                self.drawn_buffer = None;
                self.message = Some(format!("Displaying {}", path.display()));
                true
            }
            _ => false,
        }
    }

    /// Put point on the first file line's name.
    fn goto_first_file(&mut self, idx: usize) {
        let pos = self.buffers[idx].dired.as_ref().and_then(|d| {
            d.first_file_row()
                .map(|row| Pos::new(row, d.filename_col(row).unwrap_or(0)))
        });
        if let Some(pos) = pos {
            self.buffers[idx].buffer.set_point(pos);
        }
    }

    /// Put point on the name of the entry called `name`, if it is listed.
    fn dired_goto_name(&mut self, idx: usize, name: &str) {
        let pos = self.buffers[idx].dired.as_ref().and_then(|d| {
            d.entries.iter().position(|e| e.name == name).map(|i| {
                let row = d.row_of(i);
                Pos::new(row, d.filename_col(row).unwrap_or(0))
            })
        });
        if let Some(pos) = pos {
            self.buffers[idx].buffer.set_point(pos);
        }
    }

    /// The entry index under point, if point is on a file line.
    fn dired_entry_at_point(&self) -> Option<usize> {
        let buf = self.current();
        let dired = buf.dired.as_ref()?;
        dired.entry_index_at(buf.buffer.point().row)
    }

    /// Move point `times` lines down (`delta` +1) or up (-1), like Emacs'
    /// `dired-next-line`: move by physical line, then land on the file name
    /// when the target line is a file (so the header line is reachable).
    fn dired_move(&mut self, delta: isize, times: i32) {
        let idx = self.current;
        for _ in 0..times {
            let last = self.buffers[idx].buffer.last_row() as isize;
            let target = (self.buffers[idx].buffer.point().row as isize + delta).clamp(0, last);
            let target = target as usize;
            // Land on the file name, or at the line start on a non-file line
            // (the header) like `dired-move-to-filename`.
            let col = self.buffers[idx]
                .dired
                .as_ref()
                .and_then(|d| d.filename_col(target))
                .unwrap_or(0);
            self.buffers[idx].buffer.set_point(Pos::new(target, col));
        }
    }

    /// Move to the next (`delta` +1) or previous (-1) directory line (`>` /
    /// `<`), like Emacs' `dired-next-dirline` / `dired-prev-dirline`. Point
    /// stays put when there is no such line.
    fn dired_dir_line(&mut self, delta: isize) {
        let idx = self.current;
        let target = {
            let Some(d) = self.buffers[idx].dired.as_ref() else {
                return;
            };
            let len = d.entries.len() as isize;
            let row = self.buffers[idx].buffer.point().row;
            let start = match d.entry_index_at(row) {
                Some(i) => i as isize + delta,
                None if delta > 0 => 0,
                None => len - 1,
            };
            let mut r = start;
            let mut found = None;
            while r >= 0 && r < len {
                if d.entries[r as usize].is_dir {
                    found = Some(r as usize);
                    break;
                }
                r += delta;
            }
            found
        };
        if let Some(i) = target {
            let (row, col) = {
                let d = self.buffers[idx].dired.as_ref().unwrap();
                let row = d.row_of(i);
                (row, d.filename_col(row).unwrap_or(0))
            };
            self.buffers[idx].buffer.set_point(Pos::new(row, col));
        }
    }

    /// The parent path when point is on the synthetic `..` row.
    fn dired_parent_at_point(&self) -> Option<PathBuf> {
        let buf = self.current();
        let dired = buf.dired.as_ref()?;
        (dired.parent_row() == Some(buf.buffer.point().row))
            .then(|| dired.parent_path().map(Path::to_path_buf))
            .flatten()
    }

    /// Visit the file or directory at point.
    fn dired_visit(&mut self) {
        if let Some(parent) = self.dired_parent_at_point() {
            self.open_dired(parent);
            return;
        }
        let Some(i) = self.dired_entry_at_point() else {
            self.message = Some("No file on this line".to_string());
            return;
        };
        let (is_dir, path) = {
            let entry = &self.current().dired.as_ref().unwrap().entries[i];
            (entry.is_dir, entry.path.clone())
        };
        if is_dir {
            self.open_dired(path);
        } else {
            self.open_file(path);
        }
    }

    /// Open the parent directory (`^`).
    fn dired_up(&mut self) {
        let Some(dir) = self.current().dired.as_ref().map(|d| d.dir.clone()) else {
            return;
        };
        match dir.parent() {
            Some(parent) => self.open_dired(parent.to_path_buf()),
            None => self.message = Some("Already at the root directory".to_string()),
        }
    }

    /// Re-read the current directory listing (`g`), preserving marks by name.
    fn dired_revert(&mut self) {
        let idx = self.current;
        let point = self.buffers[idx].buffer.point();
        let Some((dir, sort, names, point_index)) = self.buffers[idx].dired.as_ref().map(|d| {
            let names: Vec<String> = d.entries.iter().map(|e| e.name.clone()).collect();
            (d.dir.clone(), d.sort, names, d.entry_index_at(point.row))
        }) else {
            return;
        };
        let marks: Vec<(String, Mark)> = self.buffers[idx]
            .dired
            .as_ref()
            .unwrap()
            .entries
            .iter()
            .filter(|e| e.mark != Mark::None)
            .map(|e| (e.name.clone(), e.mark))
            .collect();
        let preferred = point_index.map(|index| names[index].clone());
        let fallback = point_index
            .map(|index| {
                names[index + 1..]
                    .iter()
                    .chain(names[..index].iter().rev())
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let reload = DiredReload {
            dir,
            sort,
            marks,
            preferred,
            fallback,
            default_point: point,
        };
        if self.reload_dired(idx, reload) {
            self.message = Some(format!(
                "Reverted {}",
                self.buffers[idx].dired.as_ref().unwrap().dir.display()
            ));
        }
    }

    /// Re-read `idx`'s directory, applying `marks`, preserving its sort order,
    /// and placing point on the first name in `preferred` or `fallback`.
    fn reload_dired(&mut self, idx: usize, reload: DiredReload) -> bool {
        let DiredReload {
            dir,
            sort,
            marks,
            preferred,
            fallback,
            default_point,
        } = reload;
        match Dired::read(&dir, self.config.ui.show_hidden, self.human_sizes) {
            Ok(mut dired) => {
                for entry in &mut dired.entries {
                    if let Some((_, mark)) = marks.iter().find(|(n, _)| *n == entry.name) {
                        entry.mark = *mark;
                    }
                }
                dired.set_sort(sort);
                let target_row = preferred.into_iter().chain(fallback).find_map(|name| {
                    dired
                        .entries
                        .iter()
                        .position(|e| e.name == name)
                        .map(|i| dired.row_of(i))
                });
                let target = target_row
                    .map(|row| Pos::new(row, dired.filename_col(row).unwrap_or(0)))
                    .unwrap_or(default_point);
                let lines = dired.render(&self.theme);
                self.buffers[idx].buffer.set_content(lines);
                self.buffers[idx].dired = Some(dired);
                self.buffers[idx].buffer.set_point(target);
                true
            }
            Err(err) => {
                self.message = Some(format!("Cannot read {}: {err}", dir.display()));
                false
            }
        }
    }

    // ---- wdired ------------------------------------------------------------

    fn wdired_active(&self) -> bool {
        self.current().dired_edit.is_some()
    }

    fn wdired_toggle(&mut self) {
        if self.wdired_active() {
            self.wdired_commit();
        } else {
            self.wdired_enter();
        }
    }

    fn wdired_enter(&mut self) {
        let idx = self.current;
        if self.buffers[idx].kind != Kind::Dired || self.buffers[idx].dired_edit.is_some() {
            return;
        }
        let theme = self.theme;
        let Some((old_lines, names, old_point)) = self.buffers[idx].dired.as_ref().map(|d| {
            (
                d.render(&theme),
                d.entries.iter().map(|e| e.name.clone()).collect::<Vec<_>>(),
                self.buffers[idx].buffer.point(),
            )
        }) else {
            self.message = Some("Not a Dired buffer".to_string());
            return;
        };
        let lines = self.buffers[idx]
            .dired
            .as_ref()
            .map(|d| d.render_with_names(&theme, &names))
            .unwrap_or_default();
        self.buffers[idx].buffer.set_content(lines);
        self.buffers[idx].buffer.set_point(old_point);
        self.buffers[idx].dired_edit = Some(DiredEdit {
            old_lines,
            old_point,
            names,
        });
        self.wdired_clamp_point();
        self.message =
            Some("Press C-c C-c or C-x C-q when finished; C-c ESC aborts changes".to_string());
    }

    fn wdired_abort(&mut self) {
        let idx = self.current;
        let Some(edit) = self.buffers[idx].dired_edit.take() else {
            self.message = Some("Not editing file names".to_string());
            return;
        };
        self.buffers[idx].buffer.set_content(edit.old_lines);
        self.buffers[idx].buffer.set_point(edit.old_point);
        self.message = Some("Changes aborted".to_string());
    }

    fn wdired_commit(&mut self) {
        let idx = self.current;
        let Some(edit) = self.buffers[idx].dired_edit.clone() else {
            self.message = Some("Not editing file names".to_string());
            return;
        };
        let Some(dired) = self.buffers[idx].dired.as_ref() else {
            return;
        };
        let dir = dired.dir.clone();
        let mut renames = Vec::new();
        for (i, name) in edit.names.iter().enumerate() {
            if *name == dired.entries[i].name {
                continue;
            }
            if let Err(err) = wdired_validate_name(name) {
                self.message = Some(err);
                return;
            }
            renames.push((i, dired.entries[i].path.clone(), dir.join(name)));
        }
        if renames.is_empty() {
            self.buffers[idx].dired_edit = None;
            self.buffers[idx].buffer.set_content(edit.old_lines);
            self.buffers[idx].buffer.set_point(edit.old_point);
            self.message = Some("(No changes to be performed)".to_string());
            return;
        }

        let mut targets = HashMap::new();
        for (position, (_, _, target)) in renames.iter().enumerate() {
            if targets.insert(wdired_path_key(target), position).is_some() {
                self.message = Some("Trying to rename 2 files to the same name".to_string());
                return;
            }
        }

        let sources: HashSet<String> = renames
            .iter()
            .map(|(_, old, _)| wdired_path_key(old))
            .collect();
        let conflicts: Vec<usize> = renames
            .iter()
            .enumerate()
            .filter(|(_, (_, old, target))| {
                wdired_target_exists(target)
                    && !wdired_same_file(old, target)
                    && !sources.contains(&wdired_path_key(target))
            })
            .map(|(position, _)| position)
            .collect();
        let commit = WdiredCommit {
            renames,
            conflicts,
            next_conflict: 0,
        };
        self.ask_wdired_conflict(commit);
    }

    fn ask_wdired_conflict(&mut self, commit: WdiredCommit) {
        if let Some(&position) = commit.conflicts.get(commit.next_conflict) {
            let target = commit.renames[position].2.display();
            self.prompt = Some(emacs::prompt::PromptEdit::new(DiredPromptKind::Confirm {
                message: format!("Overwrite {}? (yes or no) ", target),
                action: PendingAction::WdiredCommit(commit),
            }));
        } else {
            self.run_wdired_renames(commit);
        }
    }

    fn run_wdired_renames(&mut self, commit: WdiredCommit) {
        let idx = self.current;
        let Some((dir, sort, old_names, old_marks, point_index, default_point)) =
            self.buffers[idx].dired.as_ref().map(|d| {
                let entries = &d.entries;
                (
                    d.dir.clone(),
                    d.sort,
                    entries.iter().map(|e| e.name.clone()).collect::<Vec<_>>(),
                    entries
                        .iter()
                        .map(|e| (e.name.clone(), e.path.clone(), e.mark))
                        .collect::<Vec<_>>(),
                    d.entry_index_at(self.buffers[idx].buffer.point().row),
                    self.buffers[idx].buffer.point(),
                )
            })
        else {
            return;
        };

        let overwrite_keys: HashSet<String> = commit
            .conflicts
            .iter()
            .map(|position| wdired_path_key(&commit.renames[*position].2))
            .collect();
        let mut pending: Vec<RenameWork> = commit
            .renames
            .iter()
            .map(|(plan, old, target)| RenameWork {
                plan: *plan,
                original: old.clone(),
                current: old.clone(),
                target: target.clone(),
            })
            .collect();
        let mut sources: HashMap<String, usize> = pending
            .iter()
            .map(|work| (wdired_path_key(&work.current), work.plan))
            .collect();
        let mut successful: Vec<(usize, PathBuf, PathBuf)> = Vec::new();
        let mut errors: Vec<String> = Vec::new();

        while !pending.is_empty() {
            let mut residue = Vec::new();
            let mut progressed = false;
            for mut work in pending.drain(..) {
                let current_key = wdired_path_key(&work.current);
                let target_key = wdired_path_key(&work.target);
                let target_exists = wdired_target_exists(&work.target);
                let same_file = target_exists && wdired_same_file(&work.current, &work.target);
                let occupied_by_source = sources
                    .get(&target_key)
                    .is_some_and(|plan| *plan != work.plan);

                if target_exists && !same_file && occupied_by_source {
                    residue.push(work);
                    continue;
                }
                if target_exists && !same_file && !overwrite_keys.contains(&target_key) {
                    errors.push(format!("{} already exists", work.target.display()));
                    sources.remove(&current_key);
                    continue;
                }
                if same_file {
                    match wdired_temp_path(&work.current) {
                        Ok(temp) => match fs::rename(&work.current, &temp) {
                            Ok(()) => {
                                sources.remove(&current_key);
                                work.current = temp;
                                sources.insert(wdired_path_key(&work.current), work.plan);
                                residue.push(work);
                                progressed = true;
                            }
                            Err(err) => {
                                errors.push(format!(
                                    "Rename {} failed: {err}",
                                    work.current.display()
                                ));
                                sources.remove(&current_key);
                            }
                        },
                        Err(err) => {
                            errors.push(format!("Cannot create temporary name: {err}"));
                            sources.remove(&current_key);
                        }
                    }
                    continue;
                }
                let parent_ready = match work.target.parent() {
                    Some(parent) => fs::create_dir_all(parent).is_ok(),
                    None => true,
                };
                if !parent_ready {
                    errors.push(format!(
                        "Cannot create directory for {}",
                        work.target.display()
                    ));
                    sources.remove(&current_key);
                    continue;
                }
                let backup = if target_exists {
                    match wdired_temp_path(&work.target)
                        .and_then(|temp| fs::rename(&work.target, &temp).map(|()| temp))
                    {
                        Ok(temp) => Some(temp),
                        Err(err) => {
                            errors
                                .push(format!("Cannot overwrite {}: {err}", work.target.display()));
                            sources.remove(&current_key);
                            continue;
                        }
                    }
                } else {
                    None
                };
                match fs::rename(&work.current, &work.target) {
                    Ok(()) => {
                        if let Some(backup) = backup {
                            remove_wdired_path(&backup);
                        }
                        sources.remove(&current_key);
                        successful.push((work.plan, work.original, work.target));
                        progressed = true;
                    }
                    Err(err) => {
                        if let Some(backup) = backup {
                            let _ = fs::rename(&backup, &work.target);
                        }
                        if work.current != work.original
                            && !wdired_target_exists(&work.original)
                            && fs::rename(&work.current, &work.original).is_ok()
                        {
                            work.current = work.original.clone();
                        }
                        if work.current == work.original {
                            errors.push(format!(
                                "Rename {} to {} failed: {err}",
                                work.original.display(),
                                work.target.display()
                            ));
                        } else {
                            errors.push(format!(
                                "Rename {} to {} failed: {err}; left at {}",
                                work.original.display(),
                                work.target.display(),
                                work.current.display()
                            ));
                        }
                        sources.remove(&current_key);
                    }
                }
            }

            if residue.is_empty() {
                break;
            }
            if !progressed {
                let mut work = residue.remove(0);
                let current_key = wdired_path_key(&work.current);
                match wdired_temp_path(&work.current)
                    .and_then(|temp| fs::rename(&work.current, &temp).map(|()| temp))
                {
                    Ok(temp) => {
                        sources.remove(&current_key);
                        work.current = temp;
                        sources.insert(wdired_path_key(&work.current), work.plan);
                        residue.push(work);
                    }
                    Err(err) => {
                        errors.push(format!(
                            "Cannot break rename cycle at {}: {err}",
                            work.current.display()
                        ));
                        sources.remove(&current_key);
                    }
                }
            }
            pending = residue;
        }

        for (_, old, new) in &successful {
            self.rename_open_buffers(old, new);
        }

        let mut successful_by_entry: HashMap<usize, (&PathBuf, &PathBuf)> = HashMap::new();
        for (plan, old, target) in &successful {
            successful_by_entry.insert(*plan, (old, target));
        }
        let overwritten: HashSet<String> = commit
            .conflicts
            .iter()
            .map(|position| wdired_path_key(&commit.renames[*position].2))
            .collect();
        let mut marks: Vec<(String, Mark)> = Vec::new();
        for (i, (old_name, old_path, mark)) in old_marks.iter().enumerate() {
            if successful_by_entry.contains_key(&i) {
                continue;
            }
            if overwritten.contains(&wdired_path_key(old_path)) {
                continue;
            }
            marks.push((old_name.clone(), *mark));
        }
        for (plan, _, target) in &successful {
            if target.parent() == Some(dir.as_path()) {
                if let Some(name) = target.file_name() {
                    marks.push((name.to_string_lossy().into_owned(), old_marks[*plan].2));
                }
            }
        }

        let preferred = point_index.and_then(|index| {
            successful_by_entry
                .get(&index)
                .and_then(|(_, target)| {
                    (target.parent() == Some(dir.as_path()))
                        .then(|| target.file_name().map(|n| n.to_string_lossy().into_owned()))
                        .flatten()
                })
                .or_else(|| {
                    (!successful_by_entry.contains_key(&index)).then(|| old_names[index].clone())
                })
        });
        let fallback = point_index
            .map(|index| {
                old_names[index + 1..]
                    .iter()
                    .enumerate()
                    .map(|(offset, name)| {
                        let entry = index + 1 + offset;
                        wdired_final_name(name, entry, &successful_by_entry, &dir)
                    })
                    .chain(
                        old_names[..index]
                            .iter()
                            .enumerate()
                            .rev()
                            .map(|(entry, name)| {
                                wdired_final_name(name, entry, &successful_by_entry, &dir)
                            }),
                    )
                    .collect()
            })
            .unwrap_or_default();

        self.buffers[idx].dired_edit = None;
        let renamed = successful.len();
        let reloaded = self.reload_dired(
            idx,
            DiredReload {
                dir,
                sort,
                marks,
                preferred,
                fallback,
                default_point,
            },
        );
        if !reloaded {
            return;
        }
        self.message = Some(if errors.is_empty() {
            format!("Renamed {renamed} file(s)")
        } else if renamed == 0 {
            format!("Rename failed: {}", errors[0])
        } else {
            format!(
                "Renamed {renamed} file(s); {} failed: {}",
                errors.len(),
                errors[0]
            )
        });
    }

    fn wdired_name_range(&self) -> Option<(usize, usize, usize)> {
        let buf = self.current();
        let edit = buf.dired_edit.as_ref()?;
        let dired = buf.dired.as_ref()?;
        let row = buf.buffer.point().row;
        let i = dired.entry_index_at(row)?;
        let start = dired.filename_col(row)?;
        let end = start + edit.names.get(i)?.chars().count();
        Some((i, start, end))
    }

    fn wdired_clamp_point(&mut self) {
        let Some((_, start, end)) = self.wdired_name_range() else {
            return;
        };
        let point = self.current().buffer.point();
        let col = point.col.clamp(start, end);
        if col != point.col {
            self.current_mut()
                .buffer
                .set_point(Pos::new(point.row, col));
        }
    }

    fn wdired_redraw_name(&mut self, i: usize, cursor_col: usize) {
        let idx = self.current;
        let theme = self.theme;
        let Some((row, line)) = ({
            let buf = &self.buffers[idx];
            let dired = buf.dired.as_ref();
            let name = buf
                .dired_edit
                .as_ref()
                .and_then(|edit| edit.names.get(i))
                .cloned();
            dired.zip(name).map(|(dired, name)| {
                (
                    dired.row_of(i),
                    dired.render_line_with_name(i, &name, &theme),
                )
            })
        }) else {
            return;
        };
        self.buffers[idx].buffer.set_line(row, line);
        self.buffers[idx]
            .buffer
            .set_point(Pos::new(row, cursor_col));
    }

    fn wdired_store_name(&mut self, i: usize, start: usize, chars: &[char], offset: usize) {
        let idx = self.current;
        if let Some(edit) = self.buffers[idx].dired_edit.as_mut() {
            edit.names[i] = chars.iter().collect();
        }
        self.wdired_redraw_name(i, start + offset);
    }

    fn wdired_insert_text(&mut self, text: &str) -> bool {
        if text.is_empty() {
            return true;
        }
        if text.chars().any(|c| matches!(c, '\n' | '\r' | '\0')) {
            self.message = Some("File names cannot contain newlines".to_string());
            return true;
        }
        let Some((i, start, _)) = self.wdired_name_range() else {
            self.message = Some("Text is read-only".to_string());
            return true;
        };
        let mut chars: Vec<char> = self.current().dired_edit.as_ref().unwrap().names[i]
            .chars()
            .collect();
        let offset = self
            .current()
            .buffer
            .point()
            .col
            .saturating_sub(start)
            .min(chars.len());
        let inserted = text.chars().count();
        chars.splice(offset..offset, text.chars());
        self.wdired_store_name(i, start, &chars, offset + inserted);
        true
    }

    fn wdired_delete_backward(&mut self) -> bool {
        let Some((i, start, _)) = self.wdired_name_range() else {
            self.message = Some("Text is read-only".to_string());
            return true;
        };
        let mut chars: Vec<char> = self.current().dired_edit.as_ref().unwrap().names[i]
            .chars()
            .collect();
        let offset = self
            .current()
            .buffer
            .point()
            .col
            .saturating_sub(start)
            .min(chars.len());
        if offset == 0 {
            self.message = Some("Beginning of file name".to_string());
            return true;
        }
        chars.remove(offset - 1);
        self.wdired_store_name(i, start, &chars, offset - 1);
        true
    }

    fn wdired_delete_forward(&mut self) -> bool {
        let Some((i, start, _)) = self.wdired_name_range() else {
            self.message = Some("Text is read-only".to_string());
            return true;
        };
        let mut chars: Vec<char> = self.current().dired_edit.as_ref().unwrap().names[i]
            .chars()
            .collect();
        let offset = self
            .current()
            .buffer
            .point()
            .col
            .saturating_sub(start)
            .min(chars.len());
        if offset >= chars.len() {
            self.message = Some("End of file name".to_string());
            return true;
        }
        chars.remove(offset);
        self.wdired_store_name(i, start, &chars, offset);
        true
    }

    fn wdired_kill_line(&mut self, prev: LastCommand) -> bool {
        let Some((i, start, _)) = self.wdired_name_range() else {
            self.message = Some("Text is read-only".to_string());
            return true;
        };
        let mut chars: Vec<char> = self.current().dired_edit.as_ref().unwrap().names[i]
            .chars()
            .collect();
        let offset = self
            .current()
            .buffer
            .point()
            .col
            .saturating_sub(start)
            .min(chars.len());
        let killed: String = chars[offset..].iter().collect();
        chars.truncate(offset);
        self.wdired_store_name(i, start, &chars, offset);
        if !killed.is_empty() {
            self.kill_new(&killed, prev == LastCommand::Kill);
            self.last_command = LastCommand::Kill;
        }
        true
    }

    fn wdired_kill_region(&mut self, prev: LastCommand) -> bool {
        let Some((start, end)) = self.current().buffer.region() else {
            self.message = Some("The mark is not set now, so there is no region".to_string());
            return true;
        };
        if start == end {
            return true;
        }
        let Some((i, name_start, name_end)) = ({
            let buf = self.current();
            let edit = buf.dired_edit.as_ref();
            let dired = buf.dired.as_ref();
            edit.zip(dired).and_then(|(edit, dired)| {
                let i = dired.entry_index_at(start.row)?;
                let name_start = dired.filename_col(start.row)?;
                let name_end = name_start + edit.names.get(i)?.chars().count();
                Some((i, name_start, name_end))
            })
        }) else {
            self.message = Some("Text is read-only".to_string());
            return true;
        };
        if start.row != end.row || start.col < name_start || end.col > name_end {
            self.message = Some("Text is read-only".to_string());
            return true;
        }
        let idx = self.current;
        let mut chars: Vec<char> = self.buffers[idx].dired_edit.as_ref().unwrap().names[i]
            .chars()
            .collect();
        let from = start.col - name_start;
        let to = end.col - name_start;
        let killed: String = chars[from..to].iter().collect();
        chars.drain(from..to);
        self.buffers[idx].buffer.clear_mark();
        self.wdired_store_name(i, name_start, &chars, from);
        self.kill_new(&killed, prev == LastCommand::Kill);
        self.last_command = LastCommand::Kill;
        true
    }

    fn wdired_kill_word(&mut self, backward: bool, prev: LastCommand) -> bool {
        let Some((i, start, _)) = self.wdired_name_range() else {
            self.message = Some("Text is read-only".to_string());
            return true;
        };
        let mut chars: Vec<char> = self.current().dired_edit.as_ref().unwrap().names[i]
            .chars()
            .collect();
        let point = self
            .current()
            .buffer
            .point()
            .col
            .saturating_sub(start)
            .min(chars.len());
        let (from, to) = if backward {
            let mut from = point;
            while from > 0 && !wdired_word(chars[from - 1]) {
                from -= 1;
            }
            while from > 0 && wdired_word(chars[from - 1]) {
                from -= 1;
            }
            (from, point)
        } else {
            let mut to = point;
            while to < chars.len() && !wdired_word(chars[to]) {
                to += 1;
            }
            while to < chars.len() && wdired_word(chars[to]) {
                to += 1;
            }
            (point, to)
        };
        if from == to {
            return true;
        }
        let killed: String = chars[from..to].iter().collect();
        chars.drain(from..to);
        self.wdired_store_name(i, start, &chars, from);
        self.kill_new(&killed, prev == LastCommand::Kill);
        self.last_command = LastCommand::Kill;
        true
    }

    fn wdired_yank(&mut self) -> bool {
        let Some(text) = self.kills.ring.current() else {
            self.message = Some("Kill ring is empty".to_string());
            return true;
        };
        self.wdired_insert_text(&text)
    }

    fn handle_wdired_key(&mut self, key: KeyEvent) -> bool {
        let prev = self.last_command;
        self.last_command = LastCommand::Other;
        match keymap::translate(key) {
            Action::SelfInsert(c) => self.wdired_insert_text(&c.to_string()),
            Action::DeleteBackward => self.wdired_delete_backward(),
            Action::DeleteForward => self.wdired_delete_forward(),
            Action::KillLine => self.wdired_kill_line(prev),
            Action::KillRegion => self.wdired_kill_region(prev),
            Action::BackwardKillWord => self.wdired_kill_word(true, prev),
            Action::KillWord => self.wdired_kill_word(false, prev),
            Action::Yank => self.wdired_yank(),
            Action::Open | Action::Complete | Action::OpenLine => {
                self.message = Some(
                    keymap::describe(key)
                        .map(|key| format!("{key} is undefined"))
                        .unwrap_or_default(),
                );
                true
            }
            _ => false,
        }
    }

    /// Cycle the listing order name -> date -> size (`s`).
    fn dired_cycle_sort(&mut self) {
        let idx = self.current;
        if self.buffers[idx].dired.is_none() {
            return;
        }
        // Remember the file under point so it stays under point.
        let anchor = self.dired_entry_at_point().and_then(|i| {
            self.buffers[idx]
                .dired
                .as_ref()
                .map(|d| d.entries[i].name.clone())
        });
        let theme = self.theme;
        let (sort, lines, target) = {
            let dired = self.buffers[idx].dired.as_mut().unwrap();
            dired.set_sort(dired.sort.next());
            let lines = dired.render(&theme);
            let target = anchor.and_then(|name| {
                dired.entries.iter().position(|e| e.name == name).map(|i| {
                    let row = dired.row_of(i);
                    (row, dired.filename_col(row).unwrap_or(0))
                })
            });
            (dired.sort, lines, target)
        };
        self.buffers[idx].buffer.set_content(lines);
        match target {
            Some((row, col)) => self.buffers[idx].buffer.set_point(Pos::new(row, col)),
            None => self.goto_first_file(idx),
        }
        self.message = Some(format!("Sorting by {}", sort.label()));
    }

    /// Kill the current Dired buffer (`q`).
    fn dired_quit(&mut self) {
        let idx = self.current;
        self.kill_buffer(idx);
    }

    /// Set the mark of the entry at point and move `advance` file lines.
    fn dired_set_mark(&mut self, mark: Mark, advance: isize) {
        let Some(i) = self.dired_entry_at_point() else {
            self.message = Some("No file on this line".to_string());
            return;
        };
        let idx = self.current;
        if self.buffers[idx].dired.as_ref().unwrap().entries[i].mark != mark {
            self.buffers[idx].dired.as_mut().unwrap().entries[i].mark = mark;
            let theme = self.theme;
            let row = self.buffers[idx].dired.as_ref().unwrap().row_of(i);
            let line = self.buffers[idx]
                .dired
                .as_ref()
                .unwrap()
                .render_line(i, &theme);
            self.buffers[idx].buffer.set_line(row, line);
        }
        if advance != 0 {
            self.dired_move(advance, 1);
        }
    }

    /// Swap `*` marks with unmarked (`t`).
    fn dired_toggle_marks(&mut self) {
        let idx = self.current;
        if let Some(d) = self.buffers[idx].dired.as_mut() {
            for entry in &mut d.entries {
                entry.mark = match entry.mark {
                    Mark::None => Mark::Marked,
                    Mark::Marked => Mark::None,
                    Mark::Flagged => Mark::Flagged,
                };
            }
        }
        self.dired_rebuild(idx);
    }

    /// Remove every mark (`U`).
    fn dired_unmark_all(&mut self) {
        let idx = self.current;
        if let Some(d) = self.buffers[idx].dired.as_mut() {
            for entry in &mut d.entries {
                entry.mark = Mark::None;
            }
        }
        self.dired_rebuild(idx);
    }

    /// Prompt for an extension whose files are then marked (`* .`). The
    /// current file's extension is offered as the default.
    fn start_mark_extension(&mut self) {
        let input = self
            .dired_entry_at_point()
            .and_then(|i| {
                self.current()
                    .dired
                    .as_ref()
                    .and_then(|d| d.entries[i].path.extension())
                    .map(|e| e.to_string_lossy().into_owned())
            })
            .unwrap_or_default();
        self.prompt = Some(emacs::prompt::PromptEdit::with_input(
            DiredPromptKind::MarkExtension,
            input,
        ));
    }

    /// Mark every file whose name ends in `.<ext>` (`* .`).
    fn mark_by_extension(&mut self, ext: &str) {
        let ext = ext.trim().trim_start_matches('.');
        if ext.is_empty() {
            self.message = Some("No extension given".to_string());
            return;
        }
        let idx = self.current;
        let suffix = format!(".{}", ext.to_lowercase());
        let mut count = 0usize;
        if let Some(d) = self.buffers[idx].dired.as_mut() {
            for entry in &mut d.entries {
                if entry.name.to_lowercase().ends_with(&suffix) {
                    entry.mark = Mark::Marked;
                    count += 1;
                }
            }
        }
        self.dired_rebuild(idx);
        self.message = Some(format!("Marked {count} file(s)"));
    }

    /// Flag for deletion the files matching `pred` (`#` / `~`); a numeric
    /// argument unmarks them instead, like `dired-flag-auto-save-files` and
    /// `dired-flag-backup-files`.
    fn dired_flag_files(&mut self, what: &str, pred: impl Fn(&str) -> bool) {
        let unflag = self.numeric_arg.take().is_some();
        let idx = self.current;
        let mark = if unflag { Mark::None } else { Mark::Flagged };
        let mut count = 0usize;
        if let Some(d) = self.buffers[idx].dired.as_mut() {
            for entry in &mut d.entries {
                if !entry.is_dir && pred(&entry.name) {
                    entry.mark = mark;
                    count += 1;
                }
            }
        }
        self.dired_rebuild(idx);
        self.message = Some(format!(
            "{} {count} {what}",
            if unflag { "Unmarked" } else { "Flagged" }
        ));
    }

    /// Re-render a listing in place, keeping point.
    fn dired_rebuild(&mut self, idx: usize) {
        let theme = self.theme;
        let lines = self.buffers[idx]
            .dired
            .as_ref()
            .map(|d| d.render(&theme))
            .unwrap_or_default();
        let pos = self.buffers[idx].buffer.point();
        self.buffers[idx].buffer.set_content(lines);
        self.buffers[idx].buffer.set_point(pos);
    }

    /// Paths of every entry carrying `mark`.
    fn dired_paths(&self, mark: Mark) -> Vec<PathBuf> {
        self.current()
            .dired
            .as_ref()
            .map(|d| {
                d.entries
                    .iter()
                    .filter(|e| e.mark == mark)
                    .map(|e| e.path.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Copy the marked (or current) file names to the kill ring (`w`). With a
    /// numeric argument, copy absolute paths.
    fn dired_copy_names(&mut self) {
        // On the `..` row, copy the parent directory itself (absolute).
        if let Some(parent) = self.dired_parent_at_point() {
            self.numeric_arg = None;
            let mut text = parent.display().to_string();
            if !text.ends_with(std::path::MAIN_SEPARATOR) {
                text.push(std::path::MAIN_SEPARATOR);
            }
            self.kill_new(&text, false);
            self.message = Some(text);
            return;
        }
        // On a directory header line, copy the directory itself (absolute),
        // ignoring marks, like `dired-copy-filename-as-kill`.
        if self.dired_entry_at_point().is_none() {
            if let Some(dir) = self.current().dired.as_ref().map(|d| d.dir.clone()) {
                let mut text = dir.display().to_string();
                if !text.ends_with(std::path::MAIN_SEPARATOR) {
                    text.push(std::path::MAIN_SEPARATOR);
                }
                self.kill_new(&text, false);
                self.message = Some(text);
                return;
            }
        }

        let absolute = self.numeric_arg.take().is_some();
        let marked = self.dired_paths(Mark::Marked);
        let chosen: Vec<PathBuf> = if !marked.is_empty() {
            marked
        } else if let Some(i) = self.dired_entry_at_point() {
            vec![self.current().dired.as_ref().unwrap().entries[i]
                .path
                .clone()]
        } else {
            self.message = Some("No file on this line".to_string());
            return;
        };
        let names: Vec<String> = chosen
            .iter()
            .map(|p| {
                if absolute {
                    p.display().to_string()
                } else {
                    p.file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| p.display().to_string())
                }
            })
            .collect();
        let text = names.join(" ");
        self.kill_new(&text, false);
        // Emacs echoes the copied names (`(message "%s" string)`).
        self.message = Some(text);
    }

    /// Prompt for a new name for the marked files, or the file at point (`R`).
    fn start_rename(&mut self) {
        self.start_transfer(false);
    }

    /// Prompt for a destination for the marked files, or the file at point
    /// (`C`, `dired-do-copy`).
    fn start_copy(&mut self) {
        self.start_transfer(true);
    }

    fn start_transfer(&mut self, copy: bool) {
        self.file_history.reset_navigation();
        // A copy and a group rename ask for a target directory. Rename starts
        // from the current directory plus the file name when one file is
        // involved.
        let marked = self.dired_paths(Mark::Marked);
        let dir = self.default_directory();
        let at_point = self.dired_entry_at_point().and_then(|i| {
            self.current()
                .dired
                .as_ref()
                .map(|d| d.entries[i].path.clone())
        });
        let single = if marked.len() == 1 {
            marked.first().cloned()
        } else {
            at_point
        };
        let input = if copy || marked.len() > 1 {
            directory_input(&dir)
        } else {
            single
                .and_then(|path| {
                    path.file_name()
                        .map(|n| format!("{}{}", directory_input(&dir), n.to_string_lossy()))
                })
                .unwrap_or_default()
        };
        self.prompt = Some(emacs::prompt::PromptEdit::with_input(
            DiredPromptKind::Rename { copy },
            input,
        ));
    }

    /// Rename/move the marked files (or the file at point) to `target` (`R`).
    fn commit_rename(&mut self, target: &str) {
        let target = target.trim();
        let marked = self.dired_paths(Mark::Marked);
        let sources: Vec<PathBuf> = if !marked.is_empty() {
            marked
        } else if let Some(i) = self.dired_entry_at_point() {
            vec![self.current().dired.as_ref().unwrap().entries[i]
                .path
                .clone()]
        } else {
            self.message = Some("No file on this line".to_string());
            return;
        };
        if target.is_empty() {
            self.message = Some("No target name given".to_string());
            return;
        }
        let dest = self.expand_path(target);
        // A single file is renamed to `dest`; several files (or an existing
        // directory) are moved into `dest` as a directory.
        let into_dir = sources.len() > 1 || dest.is_dir();
        if sources.len() > 1 && !dest.is_dir() {
            self.message = Some(format!("Not a directory: {}", dest.display()));
            return;
        }

        let mut renamed: Vec<(PathBuf, PathBuf)> = Vec::new();
        let mut errors = 0usize;
        for src in &sources {
            let to = if into_dir {
                match src.file_name() {
                    Some(name) => dest.join(name),
                    None => {
                        errors += 1;
                        continue;
                    }
                }
            } else {
                dest.clone()
            };
            match fs::rename(src, &to) {
                Ok(()) => renamed.push((src.clone(), to)),
                Err(_) => errors += 1,
            }
        }
        for (old, new) in &renamed {
            self.rename_open_buffers(old, new);
        }
        self.dired_revert();
        // Keep point on the renamed file when it is still in this listing
        // (i.e. it was renamed in place rather than moved elsewhere).
        let idx = self.current;
        if let Some(dir) = self.buffers[idx].dired.as_ref().map(|d| d.dir.clone()) {
            if let Some(name) = renamed.iter().find_map(|(_, new)| {
                (new.parent() == Some(dir.as_path()))
                    .then(|| new.file_name().map(|n| n.to_string_lossy().into_owned()))
                    .flatten()
            }) {
                self.dired_goto_name(idx, &name);
            }
        }
        self.message = Some(if errors == 0 {
            match renamed.as_slice() {
                [(_, new)] => format!("Renamed to {}", new.display()),
                _ => format!("Renamed {} file(s)", renamed.len()),
            }
        } else {
            format!("Renamed {} file(s); {errors} failed", renamed.len())
        });
    }

    /// Copy the marked files (or the file at point) to `target` (`C`,
    /// `dired-do-copy`).
    fn commit_copy(&mut self, target: &str) {
        let target = target.trim();
        let marked = self.dired_paths(Mark::Marked);
        let sources: Vec<PathBuf> = if !marked.is_empty() {
            marked
        } else if let Some(i) = self.dired_entry_at_point() {
            vec![self.current().dired.as_ref().unwrap().entries[i]
                .path
                .clone()]
        } else {
            self.message = Some("No file on this line".to_string());
            return;
        };
        if target.is_empty() {
            self.message = Some("No target name given".to_string());
            return;
        }
        let dest = self.expand_path(target);
        // `C` always copies into a target directory, keeping each file name.
        if !dest.is_dir() {
            self.message = Some(format!("Not a directory: {}", dest.display()));
            return;
        }

        let mut copied: Vec<PathBuf> = Vec::new();
        let mut errors: Vec<String> = Vec::new();
        for src in &sources {
            let to = match src.file_name() {
                Some(name) => dest.join(name),
                None => {
                    errors.push(format!("{} has no file name", src.display()));
                    continue;
                }
            };
            if to.exists() {
                errors.push(format!("{} already exists", to.display()));
                continue;
            }
            match copy_path(src, &to) {
                Ok(()) => copied.push(to),
                Err(err) => errors.push(format!("{}: {err}", src.display())),
            }
        }
        self.dired_revert();
        // Keep point on a copy that landed in this directory.
        let idx = self.current;
        if let Some(dir) = self.buffers[idx].dired.as_ref().map(|d| d.dir.clone()) {
            if let Some(name) = copied.iter().find_map(|new| {
                (new.parent() == Some(dir.as_path()))
                    .then(|| new.file_name().map(|n| n.to_string_lossy().into_owned()))
                    .flatten()
            }) {
                self.dired_goto_name(idx, &name);
            }
        }
        self.message = Some(match (copied.as_slice(), errors.is_empty()) {
            ([new], true) => format!("Copied to {}", new.display()),
            (_, true) => format!("Copied {} file(s)", copied.len()),
            ([], false) => format!("Copy failed: {}", errors.join("; ")),
            (_, false) => format!("Copied {} file(s); {} failed", copied.len(), errors.len()),
        });
    }

    /// Prompt for a directory to create (`+`), defaulting to the current
    /// directory.
    fn start_create_directory(&mut self) {
        self.file_history.reset_navigation();
        let mut input = self.default_directory().display().to_string();
        if !input.ends_with(std::path::MAIN_SEPARATOR) {
            input.push(std::path::MAIN_SEPARATOR);
        }
        self.prompt = Some(emacs::prompt::PromptEdit::with_input(
            DiredPromptKind::CreateDirectory,
            input,
        ));
    }

    /// Create the directory `target` (`+`), like `dired-create-directory`.
    fn commit_create_directory(&mut self, target: &str) {
        let target = target.trim();
        if target.is_empty() {
            self.message = Some("No directory name given".to_string());
            return;
        }
        let path = self.expand_path(target);
        if path.exists() {
            self.message = Some(format!("{} already exists", path.display()));
            return;
        }
        match fs::create_dir_all(&path) {
            Ok(()) => {
                self.dired_revert();
                if let Some(name) = path.file_name() {
                    let name = name.to_string_lossy().into_owned();
                    let idx = self.current;
                    self.dired_goto_name(idx, &name);
                }
                self.message = Some(format!("Created {}", path.display()));
            }
            Err(err) => self.message = Some(format!("Cannot create {}: {err}", path.display())),
        }
    }

    /// Point open file/hexl buffers at `new` after their path was renamed.
    fn rename_open_buffers(&mut self, old: &Path, new: &Path) {
        for buf in &mut self.buffers {
            let path = Path::new(&buf.name);
            if path == old {
                buf.name = new.display().to_string();
            } else if let Ok(suffix) = path.strip_prefix(old) {
                if !suffix.as_os_str().is_empty() {
                    buf.name = new.join(suffix).display().to_string();
                }
            }
        }
    }

    /// Ask before deleting the files carrying `mark`.
    fn dired_start_delete(&mut self, mark: Mark) {
        let count = self.dired_paths(mark).len();
        if count == 0 {
            // Like `dired-do-delete` with no marks: offer the file at point.
            if mark == Mark::Marked {
                if let Some((name, path)) = self.dired_entry_at_point().and_then(|i| {
                    self.current()
                        .dired
                        .as_ref()
                        .map(|d| (d.entries[i].name.clone(), d.entries[i].path.clone()))
                }) {
                    self.prompt = Some(emacs::prompt::PromptEdit::new(DiredPromptKind::Confirm {
                        message: format!("Delete {name} (yes or no) "),
                        action: PendingAction::Current(path),
                    }));
                    return;
                }
            }
            self.message = Some(
                match mark {
                    Mark::Flagged => "No files flagged for deletion",
                    _ => "No files marked",
                }
                .to_string(),
            );
            return;
        }
        let (action, what) = match mark {
            Mark::Flagged => (PendingAction::Flagged, "flagged"),
            _ => (PendingAction::Marked, "marked"),
        };
        self.prompt = Some(emacs::prompt::PromptEdit::new(DiredPromptKind::Confirm {
            message: format!("Delete {count} {what} file(s)? (yes or no) "),
            action,
        }));
    }

    /// Run a confirmed action.
    fn run_pending(&mut self, action: PendingAction) {
        let mut deleted = 0;
        let mut errors = Vec::new();
        let mut all = false;
        let (paths, index) = match action {
            PendingAction::Flagged => (self.dired_paths(Mark::Flagged), 0),
            PendingAction::Marked => (self.dired_paths(Mark::Marked), 0),
            PendingAction::Current(path) => (vec![path], 0),
            PendingAction::Delete {
                paths,
                index,
                deleted: already_deleted,
                errors: previous_errors,
                all: delete_all,
            } => {
                deleted = already_deleted;
                errors = previous_errors;
                all = delete_all;
                delete_one(&paths[index], &mut deleted, &mut errors);
                (paths, index + 1)
            }
            PendingAction::WdiredCommit(mut commit) => {
                commit.next_conflict += 1;
                self.ask_wdired_conflict(commit);
                return;
            }
            PendingAction::KillShellBuffer { name } => {
                if let Some(idx) = self.find_buffer(&name) {
                    self.kill_buffer(idx);
                    self.message = Some("Shell command killed".to_string());
                }
                return;
            }
        };
        self.continue_delete(paths, index, deleted, errors, all);
    }

    /// Delete paths one at a time, asking before entering a non-empty
    /// directory, like `dired-delete-file`.
    fn continue_delete(
        &mut self,
        paths: Vec<PathBuf>,
        mut index: usize,
        mut deleted: usize,
        mut errors: Vec<String>,
        all: bool,
    ) {
        while index < paths.len() {
            let path = &paths[index];
            if !all && directory_has_entries(path) {
                let name = self.dired_relative(path);
                self.prompt = Some(emacs::prompt::PromptEdit::new(DiredPromptKind::Confirm {
                    message: format!("Recursively delete {name}? (yes, no, all, quit) "),
                    action: PendingAction::Delete {
                        paths,
                        index,
                        deleted,
                        errors,
                        all,
                    },
                }));
                return;
            }
            delete_one(path, &mut deleted, &mut errors);
            index += 1;
        }
        self.dired_revert();
        self.message = Some(delete_summary(deleted, &errors));
    }

    /// The path shown in prompts, relative to the current Dired directory.
    fn dired_relative(&self, path: &Path) -> String {
        self.current()
            .dired
            .as_ref()
            .and_then(|d| path.strip_prefix(&d.dir).ok())
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| path.display().to_string())
    }

    /// Dispatch plain Dired keys. Returns `true` when the key was handled.
    fn handle_dired_key(&mut self, code: crossterm::event::KeyCode) -> bool {
        use crossterm::event::KeyCode;
        match code {
            KeyCode::Char('n') | KeyCode::Char(' ') => {
                self.dired_move(1, 1);
                true
            }
            KeyCode::Char('p') => {
                self.dired_move(-1, 1);
                true
            }
            KeyCode::Char('f') | KeyCode::Char('e') | KeyCode::Char('v') | KeyCode::Char('o') => {
                self.dired_visit();
                true
            }
            KeyCode::Char('^') => {
                self.dired_up();
                true
            }
            KeyCode::Char('g') => {
                self.dired_revert();
                true
            }
            KeyCode::Char('q') => {
                self.dired_quit();
                true
            }
            KeyCode::Char('<') => {
                self.dired_dir_line(-1);
                true
            }
            KeyCode::Char('>') => {
                self.dired_dir_line(1);
                true
            }
            KeyCode::Char('m') => {
                self.dired_set_mark(Mark::Marked, 1);
                true
            }
            KeyCode::Char('u') => {
                self.dired_set_mark(Mark::None, 1);
                true
            }
            KeyCode::Backspace => {
                self.dired_set_mark(Mark::None, -1);
                true
            }
            KeyCode::Char('d') => {
                self.dired_set_mark(Mark::Flagged, 1);
                true
            }
            KeyCode::Char('t') => {
                self.dired_toggle_marks();
                true
            }
            KeyCode::Char('U') => {
                self.dired_unmark_all();
                true
            }
            KeyCode::Char('x') => {
                self.dired_start_delete(Mark::Flagged);
                true
            }
            KeyCode::Char('D') => {
                self.dired_start_delete(Mark::Marked);
                true
            }
            KeyCode::Char('#') => {
                self.dired_flag_files("auto-save file(s)", is_auto_save_file);
                true
            }
            KeyCode::Char('~') => {
                self.dired_flag_files("backup file(s)", is_backup_file);
                true
            }
            KeyCode::Char('w') => {
                self.dired_copy_names();
                true
            }
            KeyCode::Char('s') => {
                self.dired_cycle_sort();
                true
            }
            KeyCode::Char('R') => {
                self.start_rename();
                true
            }
            KeyCode::Char('C') => {
                self.start_copy();
                true
            }
            KeyCode::Char('*') => {
                self.numeric_arg = None;
                self.start_prefix(Prefix::Star, "*");
                true
            }
            KeyCode::Char('+') => {
                self.start_create_directory();
                true
            }
            _ => false,
        }
    }

    // ---- the loop ----------------------------------------------------------

    /// Force a full repaint when the active buffer changes. The terminal's real
    /// contents can drift from ratatui's previous frame (for example with
    /// ambiguous-width glyphs), and a diff-only redraw then leaves fragments of
    /// the old buffer visible after switching back to a shorter one.
    ///
    /// Invalidate ratatui's previous frame instead of clearing the terminal:
    /// the next draw emits every cell, but the physical screen is never blanked
    /// first. `Terminal::draw` leaves the current buffer empty after its
    /// buffer swap, so swapping again immediately before drawing is safe.
    fn repaint_for_buffer_switch<B: Backend>(&mut self, terminal: &mut Terminal<B>) -> bool {
        emacs::terminal::repaint_for_buffer_switch(terminal, &mut self.drawn_buffer, self.current)
    }

    /// Render one frame. Returns whether it was a full repaint, so the GUI can
    /// restore image panes after the blank-cell repair pass.
    pub fn render_frame<B: Backend>(&mut self, terminal: &mut Terminal<B>) -> Result<bool> {
        let full_repaint = self.repaint_for_buffer_switch(terminal);
        emacs::terminal::render_frame(terminal, full_repaint, |frame| ui::draw(frame, self))
            .map_err(|err| anyhow::anyhow!("{err}"))?;
        Ok(full_repaint)
    }

    /// Advance background work (the active shell job). Returns whether a
    /// redraw is useful.
    pub fn poll_background(&mut self) -> bool {
        let was_running = self.shell_job.is_some();
        self.poll_shell_job();
        was_running || self.shell_job.is_some()
    }

    /// Run due timers. Returns whether anything that may affect the display
    /// changed.
    pub fn poll_timers(&mut self, now: Instant) -> bool {
        let copy_due = self
            .copy_flash
            .as_ref()
            .is_some_and(|(_, deadline)| *deadline <= now);
        if copy_due {
            if let Some((restore, _)) = self.copy_flash.take() {
                self.current_mut().buffer.set_point(restore);
            }
        }
        let confirm_due = self
            .confirm_flash
            .as_ref()
            .is_some_and(|(_, deadline)| *deadline <= now);
        self.expire_confirm_flash(now);
        let prefix_due = emacs::prefix::deadline(&self.prefix_echo).is_some_and(|d| d <= now);
        self.echo_pending_prefix(now);
        copy_due || confirm_due || prefix_due
    }

    /// The next instant at which [`Self::poll_timers`] or
    /// [`Self::poll_background`] has work to do.
    pub fn next_deadline(&self) -> Option<Instant> {
        let shell_deadline = self
            .shell_job
            .as_ref()
            .map(|_| Instant::now() + SHELL_POLL_INTERVAL);
        [
            self.copy_flash.as_ref().map(|(_, deadline)| *deadline),
            self.confirm_flash.as_ref().map(|(_, deadline)| *deadline),
            emacs::prefix::deadline(&self.prefix_echo),
            shell_deadline,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub fn shutdown(&mut self) {
        if let Some(job) = self.shell_job.as_mut() {
            job.process.kill();
        }
    }

    pub fn run<B: Backend>(&mut self, terminal: &mut Terminal<B>) -> Result<()> {
        loop {
            self.poll_shell_job();
            self.render_frame(terminal)?;
            if self.should_quit {
                self.shutdown();
                break;
            }
            let deadline = self.next_deadline();
            let now = Instant::now();
            match deadline {
                Some(deadline) if deadline > now => {
                    if event::poll(deadline - now)? {
                        self.handle_term_event(event::read()?);
                    } else {
                        self.poll_timers(Instant::now());
                    }
                }
                Some(_) => {
                    self.poll_timers(Instant::now());
                }
                None => {
                    self.handle_term_event(event::read()?);
                }
            }
        }
        Ok(())
    }

    /// Wait for the next terminal event, or handle a due prefix hint, invalid
    /// confirmation message, or `M-w` indication once its delay has elapsed.
    /// Returns `None` when a timer fired instead of an event arriving.
    #[allow(dead_code)]
    fn next_event(&mut self) -> Result<Option<TermEvent>> {
        let prefix_deadline = emacs::prefix::deadline(&self.prefix_echo);
        let confirm_deadline = self.confirm_flash.as_ref().map(|(_, deadline)| *deadline);
        let flash_deadline = self.copy_flash.as_ref().map(|(_, deadline)| *deadline);
        let shell_deadline = self
            .shell_job
            .as_ref()
            .map(|_| Instant::now() + SHELL_POLL_INTERVAL);
        let deadline = [
            prefix_deadline,
            confirm_deadline,
            flash_deadline,
            shell_deadline,
        ]
        .into_iter()
        .flatten()
        .min();
        if let Some(deadline) = deadline {
            let now = Instant::now();
            if deadline > now && event::poll(deadline - now)? {
                return Ok(Some(event::read()?));
            }
            let now = Instant::now();
            if self
                .copy_flash
                .as_ref()
                .is_some_and(|(_, deadline)| *deadline <= now)
            {
                if let Some((restore, _)) = self.copy_flash.take() {
                    self.current_mut().buffer.set_point(restore);
                }
            }
            self.expire_confirm_flash(now);
            self.echo_pending_prefix(now);
            return Ok(None);
        }
        Ok(Some(event::read()?))
    }

    /// Handle one terminal event. On Windows a paste arrives as a burst of key
    /// events rather than an `Event::Paste`, so a detected burst is collected
    /// and routed to `handle_paste` instead of being dispatched as commands.
    pub fn handle_term_event(&mut self, event: TermEvent) {
        use crossterm::event::KeyEventKind;
        match event {
            TermEvent::Paste(text) => self.handle_paste(text),
            TermEvent::Mouse(mouse) => self.handle_mouse(mouse),
            TermEvent::Key(mut key) => {
                if key.kind == KeyEventKind::Release {
                    return;
                }
                let latched = self.pasting_until.is_some_and(|t| Instant::now() < t);
                let ch = emacs::paste::char_for(&key);
                if paste::is_paste(paste::pending_events(), latched, ch.is_some()) {
                    let mut text = String::new();
                    if let Some(c) = ch {
                        text.push(c);
                    }
                    self.drain_paste(&mut text);
                    self.pasting_until = Some(Instant::now() + PASTE_LATCH);
                    self.handle_paste(text);
                } else {
                    self.pasting_until = None;
                    // Alacritty on Windows reports Ctrl+Space as a plain
                    // Space. Only promote a lone key; paste bursts have
                    // already been routed above and keep their spaces.
                    #[cfg(windows)]
                    keymap::promote_ctrl_space(&mut key, keymap::ctrl_is_down());
                    self.handle_key(key);
                }
            }
            _ => {}
        }
    }

    fn handle_mouse(&mut self, mouse: crossterm::event::MouseEvent) {
        use crossterm::event::{MouseButton, MouseEventKind};
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.windows.start_drag_at(mouse.column, mouse.row);
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                self.windows.drag_to(mouse.column, mouse.row);
            }
            MouseEventKind::Up(MouseButton::Left) => self.windows.end_drag(),
            _ => {}
        }
    }

    /// Read any further already-queued key events (the rest of a paste) and
    /// append their text.
    fn drain_paste(&mut self, text: &mut String) {
        use crossterm::event::KeyEventKind;
        loop {
            if !event::poll(Duration::ZERO).unwrap_or(false) {
                break;
            }
            // On Windows, stop once the console queue is empty so a key that
            // arrived after the paste is not swallowed.
            if cfg!(windows) && paste::pending_events() == 0 {
                break;
            }
            match event::read() {
                Ok(TermEvent::Key(key)) if key.kind != KeyEventKind::Release => {
                    if let Some(c) = emacs::paste::char_for(&key) {
                        text.push(c);
                    }
                }
                Ok(TermEvent::Paste(t)) => text.push_str(&t),
                Ok(_) => {}
                Err(_) => break,
            }
        }
    }

    fn ensure_scroll_visible(&mut self) {
        let height = self.viewport_rows.max(1);
        let margin = self.scroll_margin;
        self.current_mut()
            .buffer
            .ensure_point_visible(height, margin);
    }

    pub(crate) fn prepare_active_view(&mut self, width: usize, height: usize) {
        let width = width.max(1);
        self.viewport_cols = width;
        self.viewport_rows = height.max(1);
        self.current_mut().buffer.set_width(width);
        self.ensure_scroll_visible();
    }

    // ---- key handling ------------------------------------------------------

    pub fn handle_key(&mut self, key: KeyEvent) {
        use crossterm::event::{KeyCode, KeyModifiers};
        if key.kind == KeyEventKind::Release {
            return;
        }
        // `C-g` aborts an in-progress macro definition: the partial macro is
        // discarded and the previous one restored. A quoted C-g (`C-q C-g`)
        // is ordinary macro input.
        let aborting_recording = self.kmacro.is_recording()
            && !self.kmacro.is_executing()
            && !self.quoted
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && key.code == KeyCode::Char('g');
        if aborting_recording {
            self.kmacro.abort();
        } else {
            self.kmacro.record(key);
        }
        // After `C-x e`, a plain `e` repeats the macro.
        if !aborting_recording && self.kmacro.repeat_matches(&key) {
            self.run_macro(1);
            return;
        }
        self.kmacro.disarm_repeat();
        // Typing during an invalid-answer message resumes the question and
        // feeds this key to it, so the first keystroke is not lost.
        if self.confirm_flash.is_some() {
            self.resume_confirm();
        }
        // Any keystroke cancels a pending `M-w` indication.
        self.copy_flash = None;
        // If the current prefix was already echoed, keep subsequent hints in
        // that sequence immediate instead of clearing and waiting again.
        self.echo_immediate = !emacs::prefix::is_pending(&self.prefix_echo)
            && self.message.is_some()
            && (self.prefix != Prefix::None || self.numeric_arg.is_some());
        // Any keystroke cancels an overdue-but-unshown prefix hint or overlay.
        emacs::prefix::clear(&mut self.prefix_echo);
        self.set_show_window_numbers(false);
        let foreground_shell = self
            .shell_job
            .as_ref()
            .is_some_and(|job| job.foreground_until.is_some());
        if foreground_shell {
            if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('g') {
                self.cancel_foreground_shell();
            }
            return;
        }
        if self.prompt.is_some() {
            self.handle_prompt_key(key);
            return;
        }
        if self.spell_session.is_some() {
            self.handle_spell_key(key);
            return;
        }
        if self.search.active {
            // Motion commands exit isearch and then perform their normal
            // action from the current match, like Emacs: forward searches
            // continue from the end of the match, backward ones from its start.
            if emacs::isearch::is_motion(key) {
                let direction = self.search.direction;
                let match_end = self.search.match_end;
                self.search.accept();
                if direction == SearchDirection::Forward {
                    if let Some(end) = match_end {
                        self.current_mut().buffer.set_point(end);
                    }
                }
            } else {
                self.handle_search_key(key);
                return;
            }
        }
        if self.quoted {
            self.quoted = false;
            self.message = None;
            if let KeyCode::Char(c) = key.code {
                self.current_mut().buffer.insert_char(c);
            } else if key.code == KeyCode::Tab {
                self.current_mut().buffer.insert_char('\t');
            } else if key.code == KeyCode::Enter {
                self.current_mut().buffer.insert_newline();
            }
            return;
        }
        // A new command may produce the same text as the previous one; allow
        // the message log to count it as a repeat rather than suppressing it.
        self.last_logged_message = None;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

        if self.handle_argument(key, ctrl) {
            return;
        }

        if self.prefix != Prefix::None {
            self.numeric_arg = None;
            self.handle_prefix(key, ctrl);
            return;
        }

        if ctrl && key.code == KeyCode::Char('x') {
            // Carry a numeric argument across the prefix (`C-u 3 C-x e`) while
            // keeping it out of reach of digit subcommands like `C-x 2`.
            self.prefix_arg = self.numeric_arg.take();
            self.start_prefix(Prefix::CtrlX, "C-x-");
            return;
        }
        if ctrl && key.code == KeyCode::Char('c') {
            self.numeric_arg = None;
            self.start_prefix(Prefix::CtrlC, "C-c-");
            return;
        }
        // C-h (help) prefix. Some terminals report Ctrl+H as Backspace.
        if ctrl && matches!(key.code, KeyCode::Char('h') | KeyCode::Backspace) {
            self.numeric_arg = None;
            self.start_prefix(Prefix::Help, "C-h-");
            return;
        }
        if !ctrl && key.modifiers.contains(KeyModifiers::ALT) && key.code == KeyCode::Char('g') {
            self.numeric_arg = None;
            self.start_prefix(Prefix::MetaG, "M-g-");
            return;
        }
        if !ctrl && key.modifiers.contains(KeyModifiers::ALT) && key.code == KeyCode::Char('!') {
            self.numeric_arg = None;
            self.start_shell_command();
            return;
        }

        if self.wdired_active() {
            self.message = None;
            if self.handle_wdired_key(key) {
                return;
            }
        }

        if self.current().kind == Kind::BufferMenu {
            self.message = None;
            if self.handle_buffer_menu_key(key) {
                return;
            }
        }

        // Plain keys in a Dired buffer drive Dired commands (n, p, f, ^, g,
        // q, ...) rather than inserting text. Clear the echo area first (as
        // Emacs does before each command) so a command that reports something
        // leaves its message visible rather than having it wiped afterwards.
        if self.current().kind == Kind::Dired
            && !key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
        {
            self.message = None;
            if self.handle_dired_key(key.code) {
                return;
            }
        }

        self.message = None;
        let action = keymap::translate(key);
        if action == Action::None {
            self.numeric_arg = None;
            if let Some(desc) = keymap::describe(key) {
                self.message = Some(format!("{desc} is undefined"));
            }
        } else {
            self.perform(action);
            if self.wdired_active() {
                self.wdired_clamp_point();
            }
        }
    }

    /// Handle keys that build the universal/numeric argument. Returns `true`
    /// when the key was consumed.
    fn handle_argument(&mut self, key: KeyEvent, ctrl: bool) -> bool {
        if emacs::arg::handle_key(&mut self.numeric_arg, key, ctrl) {
            self.show_argument();
            true
        } else {
            false
        }
    }

    fn show_argument(&mut self) {
        self.message = None;
        if let Some(arg) = self.numeric_arg {
            self.start_echo(&arg.description());
        }
    }

    fn take_arg(&mut self) -> i32 {
        emacs::arg::take(&mut self.numeric_arg)
    }

    /// Begin an incomplete key sequence and arrange for its hint to be
    /// echoed only if the user pauses.
    fn start_prefix(&mut self, prefix: Prefix, hint: &str) {
        self.prefix = prefix;
        self.set_show_window_numbers(false);
        self.message = None;
        let delay = if prefix == Prefix::MetaG {
            Duration::from_millis(self.config.ui.window_number_delay_ms)
        } else {
            PREFIX_ECHO_DELAY
        };
        self.start_echo_after(hint, delay);
    }

    fn start_echo(&mut self, hint: &str) {
        self.start_echo_after(hint, PREFIX_ECHO_DELAY);
    }

    fn start_echo_after(&mut self, hint: &str, delay: Duration) {
        if self.echo_immediate {
            self.show_echo_hint(hint);
        } else {
            emacs::prefix::arm(&mut self.prefix_echo, hint, delay);
        }
    }

    fn show_echo_hint(&mut self, hint: &str) {
        emacs::prefix::clear(&mut self.prefix_echo);
        self.message = Some(hint.to_string());
        if self.prefix == Prefix::MetaG {
            self.set_show_window_numbers(true);
        }
    }

    /// Show the pending prefix hint once its delay has elapsed.
    fn echo_pending_prefix(&mut self, now: Instant) {
        if let Some(hint) = emacs::prefix::take_due(&mut self.prefix_echo, now) {
            self.show_echo_hint(&hint);
        }
    }

    fn handle_prefix(&mut self, key: KeyEvent, ctrl: bool) {
        use crossterm::event::{KeyCode, KeyModifiers};
        let prefix = std::mem::take(&mut self.prefix);
        let arg = self.prefix_arg.take();
        self.message = None;
        match prefix {
            Prefix::None => {}
            Prefix::CtrlX => match key.code {
                KeyCode::Char('c') if ctrl => self.should_quit = true,
                KeyCode::Char('2') => self.split_active_window(SplitAxis::Below),
                KeyCode::Char('3') => self.split_active_window(SplitAxis::Right),
                KeyCode::Char('0') => self.delete_active_window(),
                KeyCode::Char('1') => self.delete_other_windows(),
                KeyCode::Char('o') => self.other_window(),
                KeyCode::Char('4') => self.start_prefix(Prefix::CtrlX4, "C-x 4-"),
                KeyCode::Char('b') if ctrl => self.list_buffers(),
                KeyCode::Char('b') => self.start_switch_buffer(false),
                KeyCode::Char('k') => self.start_kill_buffer(),
                KeyCode::Char('x') if ctrl => self.exchange_point_and_mark(),
                KeyCode::Char('f') if ctrl => self.start_find_file(false, false),
                KeyCode::Char('d') => self.start_find_file(true, false),
                KeyCode::Char('q') if self.current().kind == Kind::Dired => self.wdired_toggle(),
                KeyCode::Char('(') => self.start_macro_recording(),
                KeyCode::Char(')') => self.end_macro_recording(),
                KeyCode::Char('e') => {
                    self.call_macro(arg.map(ArgState::value).unwrap_or(1));
                }
                KeyCode::Char('g') if ctrl => {}
                _ => self.undefined("C-x", key),
            },
            Prefix::CtrlX4 => match key.code {
                KeyCode::Char('b') => self.start_switch_buffer(true),
                KeyCode::Char('d') => self.start_find_file(true, true),
                KeyCode::Char('f') => self.start_find_file(false, true),
                KeyCode::Char('g') if ctrl => {}
                _ => self.undefined("C-x 4", key),
            },
            Prefix::MetaG => {
                let alt = key.modifiers.contains(KeyModifiers::ALT);
                match key.code {
                    KeyCode::Char('f') if alt => self.focus_direction(WindowDirection::Right),
                    KeyCode::Char('b') if alt => self.focus_direction(WindowDirection::Left),
                    KeyCode::Char('p') if alt => self.focus_direction(WindowDirection::Up),
                    KeyCode::Char('n') if alt => self.focus_direction(WindowDirection::Down),
                    KeyCode::Char(d) if !ctrl && !alt && d.is_ascii_digit() => {
                        if let Some(number) = d.to_digit(10) {
                            self.focus_window_number(number as u8);
                        }
                    }
                    KeyCode::Esc => {}
                    KeyCode::Char('g') if ctrl => {}
                    _ => self.undefined("M-g", key),
                }
            }
            Prefix::CtrlC => match key.code {
                KeyCode::Char('c') if ctrl && self.wdired_active() => self.wdired_commit(),
                KeyCode::Char('c') if ctrl => {
                    if !self.toggle_image_display() {
                        self.undefined("C-c", key);
                    }
                }
                KeyCode::Char('k') if ctrl && self.wdired_active() => self.wdired_abort(),
                KeyCode::Esc if self.wdired_active() => self.wdired_abort(),
                KeyCode::Char('g') if ctrl => {}
                _ => self.undefined("C-c", key),
            },
            Prefix::Help => match key.code {
                KeyCode::Char('b') => self.show_help(),
                KeyCode::Char('e') => self.show_messages(),
                KeyCode::Char('g') if ctrl => {}
                _ => self.undefined("C-h", key),
            },
            Prefix::Star => match key.code {
                KeyCode::Char('!') => self.dired_unmark_all(),
                KeyCode::Char('.') => self.start_mark_extension(),
                _ => self.undefined("*", key),
            },
        }
    }

    // ---- keyboard macros ---------------------------------------------------

    /// `C-x (`: start recording a keyboard macro.
    fn start_macro_recording(&mut self) {
        if self.kmacro.is_executing() {
            return;
        }
        if self.kmacro.is_recording() {
            self.message = Some("Already defining keyboard macro".to_string());
            return;
        }
        self.kmacro.start();
        self.message = Some("Defining keyboard macro...".to_string());
    }

    /// `C-x )`: finish the current definition.
    fn end_macro_recording(&mut self) {
        if !self.kmacro.is_recording() {
            self.message = Some("Not defining a keyboard macro".to_string());
            return;
        }
        self.kmacro.stop(crossterm::event::KeyCode::Char(')'));
        self.message = Some(if self.kmacro.is_empty() {
            "Ignore empty macro".to_string()
        } else {
            "Keyboard macro defined".to_string()
        });
    }

    /// `C-x e`: execute the last macro, ending a definition first if needed.
    fn call_macro(&mut self, count: i32) {
        if self.kmacro.is_executing() {
            return;
        }
        if self.kmacro.is_recording() {
            self.kmacro.stop(crossterm::event::KeyCode::Char('e'));
        }
        if self.kmacro.is_empty() {
            self.kmacro.disarm_repeat();
            self.message = Some("No keyboard macro defined".to_string());
            return;
        }
        self.run_macro(count);
    }

    /// Replay the last macro `count` times (at least once).
    fn run_macro(&mut self, count: i32) {
        let Some(keys) = self.kmacro.begin_execution() else {
            return;
        };
        let times = if count > 0 { count as usize } else { 1 };
        for _ in 0..times {
            if self.should_quit {
                break;
            }
            for key in &keys {
                self.handle_key(*key);
                if self.should_quit {
                    break;
                }
            }
        }
        self.kmacro.end_execution();
        if !self.should_quit {
            self.kmacro.arm_repeat();
            if self.message.is_none() {
                self.message = Some("(Type e to repeat macro)".to_string());
            }
        }
    }

    fn undefined(&mut self, prefix: &str, key: KeyEvent) {
        if let Some(desc) = keymap::describe(key) {
            self.message = Some(format!("{prefix} {desc} is undefined"));
        }
    }

    /// `C-h b`: show the key bindings in a `*Help*` buffer.
    fn show_help(&mut self) {
        let lines: Vec<Line> = help_lines().into_iter().map(Line::plain).collect();
        let idx = match self.find_buffer("*Help*") {
            Some(idx) => {
                self.buffers[idx].buffer.set_content(lines);
                idx
            }
            None => {
                let mut buf = Buffer::read_only_from(lines);
                buf.set_read_only(true);
                self.new_buffer("*Help*".to_string(), Kind::Help, buf)
            }
        };
        self.switch_to(idx);
        self.buffers[idx].buffer.beginning_of_buffer();
    }

    // ---- messages ----------------------------------------------------------

    /// Log the echo-area message currently on screen, if it has changed.
    pub(crate) fn capture_echo_message(&mut self) {
        if self.prompt.is_some() || self.search.active {
            return;
        }
        if self.message_cursor.is_some()
            || self.numeric_arg.is_some()
            || self.prefix != Prefix::None
            || self.prefix_echo.is_some()
        {
            return;
        }
        let Some(message) = self.message.clone() else {
            self.last_logged_message = None;
            return;
        };
        if message.is_empty() || self.last_logged_message.as_deref() == Some(message.as_str()) {
            return;
        }
        self.last_logged_message = Some(message.clone());
        self.message_log.push(&message);
        self.refresh_messages_buffer();
    }

    fn ensure_messages_buffer(&mut self) -> usize {
        if let Some(idx) = self.find_buffer("*Messages*") {
            self.buffers[idx].kind = Kind::Messages;
            self.buffers[idx].buffer.set_read_only(true);
            return idx;
        }
        let buffer = Buffer::read_only_from(vec![Line::plain("")]);
        self.new_buffer("*Messages*".to_string(), Kind::Messages, buffer)
    }

    fn refresh_messages_buffer(&mut self) {
        let Some(idx) = self.find_buffer("*Messages*") else {
            return;
        };
        let lines: Vec<Line> = if self.message_log.is_empty() {
            vec![Line::plain("")]
        } else {
            self.message_log
                .lines()
                .into_iter()
                .map(Line::plain)
                .collect()
        };
        self.buffers[idx].kind = Kind::Messages;
        self.buffers[idx].buffer.set_content(lines);
        self.buffers[idx].buffer.set_read_only(true);
        self.buffers[idx].buffer.end_of_buffer();
        let view = capture_view(&self.buffers[idx].buffer);
        self.windows.set_buffer_view(idx, view);
    }

    /// `C-h e`: show the echo-area message log without selecting it.
    fn show_messages(&mut self) {
        self.capture_echo_message();
        let idx = self.ensure_messages_buffer();
        self.refresh_messages_buffer();
        self.display_buffer_in_other_window(idx, true);
    }

    // ---- buffer menu -------------------------------------------------------

    /// `C-x C-b`: show the `*Buffer List*`, like `list-buffers`.
    fn list_buffers(&mut self) {
        let from_menu = self.current().kind == Kind::BufferMenu;
        let origin = if from_menu {
            self.current()
                .buffer_menu
                .as_ref()
                .and_then(|menu| menu.origin.clone())
        } else {
            Some(self.current().name.clone())
        };
        let preferred = from_menu
            .then(|| self.buffer_menu_target_at_point())
            .flatten();
        let idx = match self.find_buffer("*Buffer List*") {
            Some(idx) => idx,
            None => {
                let buffer = Buffer::read_only_from(vec![Line::plain("")]);
                let idx = self.new_buffer("*Buffer List*".to_string(), Kind::BufferMenu, buffer);
                self.buffers[idx].buffer_menu = Some(BufferMenu::default());
                idx
            }
        };
        if self.buffers[idx].buffer_menu.is_none() {
            self.buffers[idx].buffer_menu = Some(BufferMenu::default());
        }
        self.rebuild_buffer_menu(idx, origin, preferred);
        self.show_buffer_menu(idx);
    }

    /// Rebuild the table from the current buffers, preserving marks by name and
    /// optionally restoring point to `preferred`.
    fn rebuild_buffer_menu(
        &mut self,
        idx: usize,
        origin: Option<String>,
        preferred: Option<String>,
    ) {
        let marks: HashMap<String, MenuMark> = self.buffers[idx]
            .buffer_menu
            .as_ref()
            .map(|menu| {
                menu.entries
                    .iter()
                    .filter(|entry| entry.mark != MenuMark::None)
                    .map(|entry| (entry.name.clone(), entry.mark))
                    .collect()
            })
            .unwrap_or_default();
        let mut indices: Vec<usize> = (0..self.buffers.len())
            .filter(|i| *i != idx && self.buffers[*i].kind != Kind::Choices)
            .collect();
        indices.sort_by(|a, b| {
            self.buffers[*b]
                .last_visited
                .cmp(&self.buffers[*a].last_visited)
                .then_with(|| self.buffers[*a].name.cmp(&self.buffers[*b].name))
        });
        let entries: Vec<BufferMenuEntry> = indices
            .into_iter()
            .map(|i| {
                let buf = &self.buffers[i];
                let file = match buf.kind {
                    Kind::Dired | Kind::File | Kind::Hexl | Kind::Image => buf.name.clone(),
                    Kind::Scratch
                    | Kind::Help
                    | Kind::BufferMenu
                    | Kind::Shell
                    | Kind::Messages
                    | Kind::Choices => String::new(),
                };
                BufferMenuEntry {
                    name: buf.name.clone(),
                    size: buffer_char_size(&buf.buffer),
                    mode: self.mode_line_mode_for(i),
                    file,
                    read_only: !buf.buffer.editable(),
                    mark: marks.get(&buf.name).copied().unwrap_or(MenuMark::None),
                }
            })
            .collect();
        let menu = BufferMenu { entries, origin };
        let lines = menu.render(&self.theme, self.viewport_cols);
        let target_row = preferred
            .and_then(|name| {
                menu.entries
                    .iter()
                    .position(|entry| entry.name == name)
                    .map(|i| menu.row_of(i))
            })
            .or_else(|| (!menu.entries.is_empty()).then(|| menu.row_of(0)));
        self.buffers[idx].buffer_menu = Some(menu);
        self.buffers[idx].buffer.set_content(lines);
        if let Some(row) = target_row {
            self.buffers[idx].buffer.set_point(Pos::new(row, 0));
        }
    }

    /// Display the menu in another window, keeping the current window selected.
    /// Reuse an existing menu window when one is already visible.
    fn show_buffer_menu(&mut self, idx: usize) {
        if self.current == idx {
            return;
        }
        if let Some(id) = self.windows.find_buffer_window(idx) {
            let width = self.window_width(id);
            self.resize_buffer_menu(idx, width);
            let view = capture_view(&self.buffers[idx].buffer);
            self.windows.set_window_view(id, view);
            return;
        }
        let axis = if self.windows.len() == 1 {
            let axis = self.sensible_split_axis();
            self.split_active_window(axis);
            if self.windows.len() == 1 {
                self.switch_to(idx);
                return;
            }
            Some(axis)
        } else {
            None
        };
        let Some(other) = self.next_window_id() else {
            self.switch_to(idx);
            return;
        };
        self.save_active_view();
        let width = match axis {
            Some(SplitAxis::Right) => self.viewport_cols.saturating_sub(1) / 2,
            Some(SplitAxis::Below) | None => self.window_width(other),
        }
        .max(1);
        self.resize_buffer_menu(idx, width);
        let view = capture_view(&self.buffers[idx].buffer);
        self.set_window_buffer(other, idx, view);
    }

    fn window_width(&self, id: WindowId) -> usize {
        self.windows
            .area_width(id)
            .unwrap_or(self.viewport_cols)
            .max(1)
    }

    fn resize_buffer_menu(&mut self, idx: usize, width: usize) {
        if self.buffers[idx].buffer_menu.is_none() {
            return;
        }
        let point = self.buffers[idx].buffer.point();
        let lines = self.buffers[idx]
            .buffer_menu
            .as_ref()
            .map(|menu| menu.render(&self.theme, width))
            .unwrap_or_default();
        self.buffers[idx].buffer.set_width(width);
        self.buffers[idx].buffer.set_content(lines);
        self.buffers[idx].buffer.set_point(point);
    }

    fn buffer_menu_entry_at_point(&self) -> Option<usize> {
        let menu = self.current().buffer_menu.as_ref()?;
        menu.entry_index_at(self.current().buffer.point().row)
    }

    fn buffer_menu_target_at_point(&self) -> Option<String> {
        let menu = self.current().buffer_menu.as_ref()?;
        let index = self.buffer_menu_entry_at_point()?;
        menu.entries.get(index).map(|entry| entry.name.clone())
    }

    fn buffer_menu_move(&mut self, delta: isize, times: i32) {
        let idx = self.current;
        let Some(menu) = self.buffers[idx].buffer_menu.as_ref() else {
            return;
        };
        if menu.entries.is_empty() {
            return;
        }
        let current = self.buffers[idx]
            .buffer_menu
            .as_ref()
            .and_then(|menu| menu.entry_index_at(self.buffers[idx].buffer.point().row))
            .unwrap_or(0);
        let last = menu.entries.len() - 1;
        let target = (current as isize + delta * times as isize).clamp(0, last as isize) as usize;
        let row = menu.row_of(target);
        self.buffers[idx].buffer.set_point(Pos::new(row, 0));
    }

    fn buffer_menu_redraw(&mut self, idx: usize) {
        let point = self.buffers[idx].buffer.point();
        let lines = self.buffers[idx]
            .buffer_menu
            .as_ref()
            .map(|menu| menu.render(&self.theme, self.viewport_cols))
            .unwrap_or_default();
        self.buffers[idx].buffer.set_content(lines);
        self.buffers[idx].buffer.set_point(point);
    }

    fn buffer_menu_set_mark(&mut self, mark: MenuMark, advance: isize) {
        let Some(index) = self.buffer_menu_entry_at_point() else {
            return;
        };
        let idx = self.current;
        if let Some(menu) = self.buffers[idx].buffer_menu.as_mut() {
            menu.entries[index].mark = mark;
        }
        self.buffer_menu_redraw(idx);
        if advance != 0 {
            self.buffer_menu_move(advance, 1);
        }
    }

    fn buffer_menu_mark_delete(&mut self, count: i32) {
        let count = if count == 0 { 1 } else { count };
        let direction = if count < 0 { -1 } else { 1 };
        for _ in 0..count.unsigned_abs() {
            self.buffer_menu_set_mark(MenuMark::Delete, direction);
        }
    }

    fn buffer_menu_unmark(&mut self, backup: bool) {
        self.buffer_menu_set_mark(MenuMark::None, if backup { -1 } else { 1 });
    }

    fn buffer_menu_backup_unmark(&mut self) {
        if self.current().buffer.point().row <= 1 {
            return;
        }
        self.buffer_menu_move(-1, 1);
        self.buffer_menu_set_mark(MenuMark::None, 0);
    }

    fn buffer_menu_unmark_all(&mut self) {
        let idx = self.current;
        if let Some(menu) = self.buffers[idx].buffer_menu.as_mut() {
            for entry in &mut menu.entries {
                entry.mark = MenuMark::None;
            }
        }
        self.buffer_menu_redraw(idx);
    }

    fn buffer_menu_execute(&mut self) {
        let menu_idx = self.current;
        let Some(menu) = self.buffers[menu_idx].buffer_menu.as_ref() else {
            return;
        };
        let names: Vec<String> = menu
            .entries
            .iter()
            .filter(|entry| entry.mark == MenuMark::Delete)
            .map(|entry| entry.name.clone())
            .collect();
        if names.is_empty() {
            self.message = Some("No buffers marked for deletion".to_string());
            return;
        }
        let origin = menu.origin.clone();
        let menu_name = self.buffers[menu_idx].name.clone();
        let mut killed = 0usize;
        let mut refused = Vec::new();
        for name in names {
            let Some(target) = self.find_buffer(&name) else {
                continue;
            };
            if self.buffers[target].kind == Kind::Scratch || self.buffers[target].name == menu_name
            {
                refused.push(name);
                continue;
            }
            self.kill_buffer(target);
            killed += 1;
        }
        let Some(menu_idx) = self.find_buffer(&menu_name) else {
            return;
        };
        if let Some(menu) = self.buffers[menu_idx].buffer_menu.as_mut() {
            for entry in &mut menu.entries {
                if entry.mark == MenuMark::Delete {
                    entry.mark = MenuMark::None;
                }
            }
        }
        self.rebuild_buffer_menu(menu_idx, origin, None);
        let mut parts = Vec::new();
        if killed > 0 {
            parts.push(format!("Killed {killed} buffer(s)"));
        }
        if !refused.is_empty() {
            parts.push(format!("Cannot kill {}", refused.join(", ")));
        }
        self.message = Some(parts.join("; "));
    }

    fn buffer_menu_select(&mut self, other_window: bool) {
        let Some(name) = self.buffer_menu_target_at_point() else {
            self.message = Some("No buffer on this line".to_string());
            return;
        };
        let Some(idx) = self.find_buffer(&name) else {
            self.message = Some(format!("This buffer has been killed: {name}"));
            return;
        };
        if other_window {
            self.switch_buffer_in_other_window(idx);
        } else {
            self.switch_to(idx);
        }
    }

    /// `v`: show this line's buffer and every buffer marked with `>`.
    fn buffer_menu_select_marked(&mut self) {
        let Some(name) = self.buffer_menu_target_at_point() else {
            self.message = Some("No buffer on this line".to_string());
            return;
        };
        let Some(target) = self.find_buffer(&name) else {
            self.message = Some(format!("This buffer has been killed: {name}"));
            return;
        };
        let idx = self.current;
        let marked: Vec<String> = self.buffers[idx]
            .buffer_menu
            .as_ref()
            .map(|menu| {
                menu.entries
                    .iter()
                    .filter(|entry| entry.mark == MenuMark::Display)
                    .map(|entry| entry.name.clone())
                    .collect()
            })
            .unwrap_or_default();
        if let Some(menu) = self.buffers[idx].buffer_menu.as_mut() {
            for entry in &mut menu.entries {
                if entry.mark == MenuMark::Display {
                    entry.mark = MenuMark::None;
                }
            }
        }
        if self.windows.len() > 1 {
            self.delete_other_windows();
        }
        let first = self.active_window_id();
        self.switch_to(target);
        for name in marked {
            if name == self.buffers[self.current].name {
                continue;
            }
            let Some(target) = self.find_buffer(&name) else {
                continue;
            };
            let before = self.windows.len();
            self.split_active_window(SplitAxis::Below);
            if self.windows.len() == before {
                break;
            }
            let Some(other) = self.next_window_id() else {
                break;
            };
            self.select_window(other);
            self.switch_to(target);
        }
        if self.windows.len() > 1 {
            self.select_window(first);
        }
    }

    fn buffer_menu_revert(&mut self) {
        let idx = self.current;
        let Some(menu) = self.buffers[idx].buffer_menu.as_ref() else {
            return;
        };
        let origin = menu.origin.clone();
        let preferred = self.buffer_menu_target_at_point();
        self.rebuild_buffer_menu(idx, origin, preferred);
        self.message = Some("Reverted *Buffer List*".to_string());
    }

    /// `q`: remove the menu from the display without killing its buffer.
    fn buffer_menu_quit(&mut self) {
        if self.windows.len() > 1 {
            self.delete_active_window();
            return;
        }
        let origin = self
            .current()
            .buffer_menu
            .as_ref()
            .and_then(|menu| menu.origin.clone());
        let fallback = origin
            .and_then(|name| self.find_buffer(&name))
            .or_else(|| {
                let previous = self.previous;
                self.buffers
                    .get(previous)
                    .filter(|buf| buf.kind != Kind::BufferMenu)
                    .map(|buf| buf.name.clone())
                    .and_then(|name| self.find_buffer(&name))
            })
            .or_else(|| {
                self.buffers
                    .iter()
                    .position(|buf| buf.kind == Kind::Scratch)
            });
        if let Some(idx) = fallback {
            self.switch_to(idx);
        }
    }

    fn take_menu_arg(&mut self) -> (i32, bool) {
        let arg = self.numeric_arg.take();
        (arg.map(ArgState::value).unwrap_or(1), arg.is_some())
    }

    fn handle_buffer_menu_key(&mut self, key: KeyEvent) -> bool {
        use crossterm::event::{KeyCode, KeyModifiers};
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.modifiers.contains(KeyModifiers::ALT) {
            return false;
        }
        match key.code {
            KeyCode::Char('n') => {
                let (count, _) = self.take_menu_arg();
                self.buffer_menu_move(1, count);
                true
            }
            KeyCode::Char('p') => {
                let (count, _) = self.take_menu_arg();
                self.buffer_menu_move(-1, count);
                true
            }
            KeyCode::Char(' ') if !ctrl => {
                let (count, _) = self.take_menu_arg();
                self.buffer_menu_move(1, count);
                true
            }
            KeyCode::Char('m') if !ctrl => {
                let _ = self.take_menu_arg();
                self.buffer_menu_set_mark(MenuMark::Display, 1);
                true
            }
            KeyCode::Char('d') if !ctrl => {
                let (count, _) = self.take_menu_arg();
                self.buffer_menu_mark_delete(count);
                true
            }
            KeyCode::Char('d') if ctrl => {
                let (count, _) = self.take_menu_arg();
                let count = if count == 0 { 1 } else { count };
                self.buffer_menu_mark_delete(-count);
                true
            }
            KeyCode::Char('k') => {
                let (count, _) = self.take_menu_arg();
                self.buffer_menu_mark_delete(count);
                true
            }
            KeyCode::Char('u') if !ctrl => {
                let (_, backup) = self.take_menu_arg();
                self.buffer_menu_unmark(backup);
                true
            }
            KeyCode::Char('U') if !ctrl => {
                let _ = self.take_menu_arg();
                self.buffer_menu_unmark_all();
                true
            }
            KeyCode::Char('x') if !ctrl => {
                let _ = self.take_menu_arg();
                self.buffer_menu_execute();
                true
            }
            KeyCode::Char('f') | KeyCode::Char('e') if !ctrl => {
                let _ = self.take_menu_arg();
                self.buffer_menu_select(false);
                true
            }
            KeyCode::Char('o') if !ctrl => {
                let _ = self.take_menu_arg();
                self.buffer_menu_select(true);
                true
            }
            KeyCode::Char('v') if !ctrl => {
                let _ = self.take_menu_arg();
                self.buffer_menu_select_marked();
                true
            }
            KeyCode::Char('g') if !ctrl => {
                let _ = self.take_menu_arg();
                self.buffer_menu_revert();
                true
            }
            KeyCode::Char('q') if !ctrl => {
                let _ = self.take_menu_arg();
                self.buffer_menu_quit();
                true
            }
            KeyCode::Enter => {
                let _ = self.take_menu_arg();
                self.buffer_menu_select(false);
                true
            }
            KeyCode::Backspace => {
                let _ = self.take_menu_arg();
                self.buffer_menu_backup_unmark();
                true
            }
            _ => false,
        }
    }

    // ---- prompts -----------------------------------------------------------

    fn start_switch_buffer(&mut self, other_window: bool) {
        self.history.reset_navigation();
        self.prompt = Some(emacs::prompt::PromptEdit::new(
            DiredPromptKind::SwitchBuffer { other_window },
        ));
    }

    fn start_kill_buffer(&mut self) {
        self.history.reset_navigation();
        self.prompt = Some(emacs::prompt::PromptEdit::new(DiredPromptKind::KillBuffer));
    }

    fn start_find_file(&mut self, dired: bool, other_window: bool) {
        self.file_history.reset_navigation();
        let mut input = self.default_directory().display().to_string();
        if !input.ends_with(std::path::MAIN_SEPARATOR) {
            input.push(std::path::MAIN_SEPARATOR);
        }
        self.prompt = Some(emacs::prompt::PromptEdit::with_input(
            DiredPromptKind::FindFile {
                dired,
                other_window,
            },
            input,
        ));
    }

    /// The directory new prompts start in: the current buffer's directory, or
    /// the home directory when it has none.
    fn default_directory(&self) -> PathBuf {
        self.buffer_directory()
            .unwrap_or_else(|| home_dir().unwrap_or_else(|| PathBuf::from(".")))
    }

    /// Resolve a user-entered path against the default directory, expanding a
    /// leading `~`.
    fn expand_path(&self, input: &str) -> PathBuf {
        self.expand_path_in(input, &self.default_directory())
    }

    /// Resolve a user-entered path against `base`, expanding a leading `~`.
    fn expand_path_in(&self, input: &str, base: &Path) -> PathBuf {
        self.expand_path_in_style(input, base, CompletionPathStyle::Native)
    }

    fn expand_path_in_style(
        &self,
        input: &str,
        base: &Path,
        style: CompletionPathStyle,
    ) -> PathBuf {
        let trimmed = input.trim();
        if let Some(rest) = trimmed.strip_prefix('~') {
            if let Some(home) = home_dir() {
                let rest = rest.trim_start_matches(['/', '\\']);
                return if rest.is_empty() {
                    home
                } else {
                    home.join(rest)
                };
            }
        }
        if style == CompletionPathStyle::GitBash {
            if let Some(path) = git_bash_path(trimmed) {
                return path;
            }
        }
        let input = if style == CompletionPathStyle::GitBash {
            trimmed.replace('\\', "/")
        } else {
            trimmed.to_string()
        };
        let path = PathBuf::from(&input);
        if path.is_absolute() || input.is_empty() {
            path
        } else {
            base.join(path)
        }
    }

    /// Completion candidates for the last path component of `input`. With
    /// `dirs_only` (the `C-x d` prompt) only directories are listed.
    fn file_candidates(&self, input: &str, dirs_only: bool) -> Vec<String> {
        self.file_candidates_in(input, dirs_only, &self.default_directory())
    }

    /// Completion candidates for `input` relative to `base_dir`.
    fn file_candidates_in(&self, input: &str, dirs_only: bool, base_dir: &Path) -> Vec<String> {
        self.file_candidates_in_style(input, dirs_only, base_dir, CompletionPathStyle::Native)
    }

    fn file_candidates_in_style(
        &self,
        input: &str,
        dirs_only: bool,
        base_dir: &Path,
        style: CompletionPathStyle,
    ) -> Vec<String> {
        let (dir_part, prefix) = match input.rfind(['/', '\\']) {
            Some(i) => (&input[..=i], &input[i + 1..]),
            None => ("", input),
        };
        let base = if dir_part.is_empty() {
            base_dir.to_path_buf()
        } else {
            self.expand_path_in_style(dir_part, base_dir, style)
        };
        let prefix_lower = prefix.to_lowercase();
        let dir_part = if style == CompletionPathStyle::GitBash {
            dir_part.replace('\\', "/")
        } else {
            dir_part.to_string()
        };
        let separator = if style == CompletionPathStyle::GitBash {
            '/'
        } else {
            std::path::MAIN_SEPARATOR
        };
        let mut out = Vec::new();
        if let Ok(read) = fs::read_dir(&base) {
            for entry in read.flatten() {
                let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
                if dirs_only && !is_dir {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                // Match the typed component case-insensitively.
                if name.to_lowercase().starts_with(&prefix_lower) {
                    let sep = if is_dir {
                        separator.to_string()
                    } else {
                        String::new()
                    };
                    out.push(format!("{dir_part}{name}{sep}"));
                }
            }
        }
        out.sort();
        out.truncate(50);
        out
    }

    /// Complete the shell token at `cursor`. The first word of a command
    /// completes executable names; arguments and path-like command words
    /// complete files relative to the shell's working directory.
    fn shell_completion(&mut self, input: &str, cursor: usize) -> ShellCompletion {
        let (start, end) = shell_token_bounds(input, cursor);
        let token = input
            .chars()
            .skip(start)
            .take(end - start)
            .collect::<String>();
        let command_position = shell_command_position(input, start);
        let path_like = token.starts_with('~') || token.chars().any(|c| matches!(c, '/' | '\\'));
        let quoted = token.starts_with('"') || token.starts_with('\'');
        let previous_is_parameter = shell_previous_word(input, start)
            .is_some_and(|word| word.starts_with('-') && word.chars().count() > 1);
        let powershell_argument = self.config.shell.program == shell::ShellProgram::Powershell
            && !command_position
            && (token.starts_with('-') || quoted || (previous_is_parameter && !path_like));
        let path_style = if self.config.shell.program == shell::ShellProgram::GitBash {
            CompletionPathStyle::GitBash
        } else {
            CompletionPathStyle::Native
        };
        let candidates = if command_position && !path_like {
            self.command_candidates(&token)
        } else if powershell_argument {
            self.powershell_argument_candidates(input, cursor)
                .unwrap_or_else(|| {
                    self.file_candidates_in_style(
                        &token,
                        false,
                        &self.shell_directory(),
                        path_style,
                    )
                })
        } else {
            self.file_candidates_in_style(&token, false, &self.shell_directory(), path_style)
        };
        ShellCompletion {
            start,
            end,
            candidates,
        }
    }

    /// Command names for the active shell profile.
    fn command_candidates(&mut self, prefix: &str) -> Vec<String> {
        if self.config.shell.program == shell::ShellProgram::Powershell {
            if self.powershell_commands.is_none() {
                let result = self
                    .ensure_powershell_completer()
                    .map(|completer| completer.command_names());
                match result {
                    Some(Ok(names)) => self.powershell_commands = Some(names),
                    Some(Err(_)) => self.powershell_completer = None,
                    None => {}
                }
            }
            let prefix_lower = prefix.to_lowercase();
            let mut seen = HashSet::new();
            let mut out: Vec<String> = Vec::new();
            if let Some(names) = &self.powershell_commands {
                for name in names {
                    if name.to_lowercase().starts_with(&prefix_lower)
                        && seen.insert(name.to_lowercase())
                    {
                        out.push(name.clone());
                    }
                }
            }
            for name in self.path_command_candidates(prefix, false) {
                if seen.insert(name.to_lowercase()) {
                    out.push(name);
                }
            }
            out.sort();
            out.truncate(50);
            return out;
        }
        if self.config.shell.program == shell::ShellProgram::GitBash {
            let mut seen = HashSet::new();
            let mut out: Vec<String> = self
                .git_bash_command_candidates(prefix)
                .into_iter()
                .filter(|name| seen.insert(name.to_lowercase()))
                .collect();
            for mut name in self.path_command_candidates(prefix, false) {
                if name.to_lowercase().ends_with(".exe") {
                    name.truncate(name.len() - 4);
                }
                if seen.insert(name.to_lowercase()) {
                    out.push(name);
                }
            }
            out.sort();
            out.truncate(50);
            return out;
        }
        self.path_command_candidates(
            prefix,
            self.config.shell.program == shell::ShellProgram::Cmd,
        )
    }

    /// The warm PowerShell worker, started if necessary.
    fn ensure_powershell_completer(&mut self) -> Option<&mut shell::PowerShellCompleter> {
        if self.powershell_completer.is_none() {
            let dir = self.shell_directory();
            let preload = self.powershell_commands.is_none();
            self.powershell_completer = shell::PowerShellCompleter::start(&dir, preload).ok();
        }
        self.powershell_completer.as_mut()
    }

    /// Completions from PowerShell's own engine for arguments and their values.
    fn powershell_argument_candidates(
        &mut self,
        input: &str,
        cursor: usize,
    ) -> Option<Vec<String>> {
        let dir = self.shell_directory();
        let result = self
            .ensure_powershell_completer()?
            .complete(input, cursor, &dir);
        let completions = match result {
            Ok(completions) => completions,
            Err(_) => {
                self.powershell_completer = None;
                return None;
            }
        };
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for completion in completions {
            let mut text = completion.text;
            if completion
                .result_type
                .eq_ignore_ascii_case("ProviderContainer")
            {
                text = completion_directory(&text);
            }
            if seen.insert(text.to_lowercase()) {
                out.push(text);
            }
            if out.len() == 50 {
                break;
            }
        }
        Some(out)
    }

    fn git_bash_command_candidates(&self, prefix: &str) -> Vec<String> {
        let prefix_lower = prefix.to_lowercase();
        let mut out = Vec::new();
        for dir in shell::git_bash_command_dirs() {
            if let Ok(read) = fs::read_dir(dir) {
                for entry in read.flatten() {
                    if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                        continue;
                    }
                    let mut name = entry.file_name().to_string_lossy().into_owned();
                    if name.to_lowercase().ends_with(".exe") {
                        name.truncate(name.len() - 4);
                    }
                    if name.to_lowercase().starts_with(&prefix_lower) {
                        out.push(name);
                    }
                }
            }
        }
        out
    }

    /// Executable names on `PATH`, optionally including the shell directory.
    fn path_command_candidates(&self, prefix: &str, include_shell_dir: bool) -> Vec<String> {
        let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
            .map(|paths| std::env::split_paths(&paths).collect())
            .unwrap_or_default();
        if cfg!(windows) && include_shell_dir {
            dirs.push(self.shell_directory());
        }

        let prefix_lower = prefix.to_lowercase();
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for dir in dirs {
            let dir = if dir.is_absolute() {
                dir
            } else {
                self.shell_directory().join(dir)
            };
            if let Ok(read) = fs::read_dir(&dir) {
                for entry in read.flatten() {
                    if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                        continue;
                    }
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if !name.to_lowercase().starts_with(&prefix_lower)
                        || !is_executable_file(&entry.path())
                    {
                        continue;
                    }
                    if seen.insert(name.to_lowercase()) {
                        out.push(name);
                    }
                }
            }
        }
        out.sort();
        out.truncate(50);
        out
    }

    fn buffer_candidates(&self, input: &str, include_current: bool) -> Vec<usize> {
        emacs::registry::buffer_candidates_where(
            &self.buffers,
            self.current,
            include_current,
            input,
            5,
            |i| self.buffers[i].kind != Kind::Choices,
        )
    }

    fn switch_candidates(&self, input: &str) -> Vec<usize> {
        self.buffer_candidates(input, false)
    }

    fn kill_candidates(&self, input: &str) -> Vec<usize> {
        self.buffer_candidates(input, true)
    }

    fn prompt_move(&mut self, count: usize, delta: isize) {
        let shell = self.prompt.as_ref().and_then(|edit| {
            matches!(edit.kind, DiredPromptKind::ShellCommand)
                .then(|| (edit.input.clone(), edit.cursor, edit.candidates.is_empty()))
        });
        if let Some((input, cursor, empty)) = shell {
            let candidates = if empty {
                self.shell_completion(&input, cursor).candidates
            } else {
                Vec::new()
            };
            if let Some(edit) = self.prompt.as_mut() {
                if edit.candidates.is_empty() && !candidates.is_empty() {
                    edit.candidates = candidates;
                }
                if !edit.candidates.is_empty() {
                    let n = edit.candidates.len();
                    edit.move_selection(n, delta);
                }
            }
            return;
        }
        if let Some(edit) = self.prompt.as_mut() {
            match edit.kind {
                DiredPromptKind::SwitchBuffer { .. }
                | DiredPromptKind::KillBuffer
                | DiredPromptKind::FindFile { .. }
                | DiredPromptKind::Rename { .. }
                | DiredPromptKind::CreateDirectory => {
                    edit.move_selection(count, delta);
                }
                _ => {}
            }
        }
    }

    fn prompt_edit<R>(
        &mut self,
        f: impl FnOnce(&mut emacs::prompt::PromptEdit<DiredPromptKind>) -> R,
    ) -> Option<R> {
        self.prompt.as_mut().map(f)
    }

    fn prompt_set_mark(&mut self) {
        if let Some(edit) = self.prompt.as_mut() {
            edit.set_mark();
            self.message = Some("Mark set".to_string());
        }
    }

    fn prompt_exchange_point_and_mark(&mut self) {
        self.prompt_edit(|edit| edit.exchange_point_and_mark());
    }

    fn prompt_history_prev(&mut self) {
        let Some((current, shell, file)) = self.prompt_history_input() else {
            return;
        };
        let text = if shell {
            self.shell_history.prev(&current)
        } else if file {
            self.file_history.prev(&current)
        } else {
            self.history.prev(&current)
        };
        if let Some(text) = text {
            self.set_prompt_input(&text);
        }
    }

    fn prompt_history_next(&mut self) {
        let Some((_, shell, file)) = self.prompt_history_input() else {
            return;
        };
        let text = if shell {
            self.shell_history.next()
        } else if file {
            self.file_history.next()
        } else {
            self.history.next()
        };
        if let Some(text) = text {
            self.set_prompt_input(&text);
        }
    }

    /// The current prompt input and which history it navigates, if any.
    fn prompt_history_input(&self) -> Option<(String, bool, bool)> {
        let edit = self.prompt.as_ref()?;
        let (shell, file) = match edit.kind {
            DiredPromptKind::ShellCommand => (true, false),
            DiredPromptKind::FindFile { .. }
            | DiredPromptKind::Rename { .. }
            | DiredPromptKind::CreateDirectory => (false, true),
            DiredPromptKind::SwitchBuffer { .. } | DiredPromptKind::KillBuffer => (false, false),
            DiredPromptKind::MarkExtension
            | DiredPromptKind::Confirm { .. }
            | DiredPromptKind::SpellReplace => return None,
        };
        Some((edit.input.clone(), shell, file))
    }

    fn set_prompt_input(&mut self, text: &str) {
        self.prompt_edit(|edit| edit.set_input(text));
    }

    fn prompt_insert(&mut self, c: char) {
        let mut buf = [0u8; 4];
        self.prompt_insert_str(c.encode_utf8(&mut buf));
    }

    fn prompt_insert_str(&mut self, text: &str) {
        if self.prompt_edit(|edit| edit.insert_str(text)) == Some(true) {
            self.last_command = LastCommand::Other;
        }
    }

    fn prompt_delete_backward(&mut self) {
        if self.prompt_edit(|edit| edit.delete_backward()) == Some(true) {
            self.last_command = LastCommand::Other;
        }
    }

    fn prompt_delete_forward(&mut self) {
        if self.prompt_edit(|edit| edit.delete_forward()) == Some(true) {
            self.last_command = LastCommand::Other;
        }
    }

    fn prompt_transpose_chars(&mut self) {
        if self.prompt_edit(|edit| edit.transpose_chars()) == Some(true) {
            self.last_command = LastCommand::Other;
        }
    }

    fn prompt_transpose_words(&mut self) {
        if self.prompt_edit(|edit| edit.transpose_words()) == Some(true) {
            self.last_command = LastCommand::Other;
        }
    }

    fn prompt_forward_word(&mut self) {
        self.prompt_edit(|edit| edit.forward_word());
    }

    fn prompt_backward_word(&mut self) {
        self.prompt_edit(|edit| edit.backward_word());
    }

    fn prompt_backward_kill_word(&mut self, prev: LastCommand) {
        let killed = self
            .prompt
            .as_mut()
            .and_then(|edit| edit.backward_kill_word());
        if let Some(text) = killed {
            self.kill_new(&text, prev == LastCommand::Kill);
            self.last_command = LastCommand::Kill;
        }
    }

    fn prompt_kill_word(&mut self, prev: LastCommand) {
        let killed = self.prompt.as_mut().and_then(|edit| edit.kill_word());
        if let Some(text) = killed {
            self.kill_new(&text, prev == LastCommand::Kill);
            self.last_command = LastCommand::Kill;
        }
    }

    fn prompt_case_word(&mut self, up: bool) {
        if self.prompt_edit(|edit| edit.case_word(up)) == Some(true) {
            self.last_command = LastCommand::Other;
        }
    }

    fn prompt_move_cursor(&mut self, delta: isize) {
        self.prompt_edit(|edit| edit.move_cursor(delta));
    }

    fn prompt_cursor_start(&mut self) {
        self.prompt_edit(|edit| edit.cursor_start());
    }

    fn prompt_cursor_end(&mut self) {
        self.prompt_edit(|edit| edit.cursor_end());
    }

    fn prompt_kill_line(&mut self, prev: LastCommand) {
        let killed = self.prompt.as_mut().and_then(|edit| edit.kill_line());
        if let Some(killed) = killed {
            self.kill_new(&killed, prev == LastCommand::Kill);
            self.last_command = LastCommand::Kill;
        }
    }

    fn prompt_yank(&mut self) {
        let Some(text) = emacs::kill::yank_text(&mut self.kills.ring, self.kills.clipboard) else {
            return;
        };
        if let Some(edit) = self.prompt.as_mut() {
            edit.yank(&text);
            self.last_command = LastCommand::Yank;
        }
    }

    fn prompt_yank_pop(&mut self, prev: LastCommand) {
        if prev != LastCommand::Yank {
            return;
        }
        let Some(text) = self.kills.ring.yank_pop() else {
            return;
        };
        if let Some(edit) = self.prompt.as_mut() {
            edit.yank_pop(&text);
            self.last_command = LastCommand::Yank;
        }
    }

    fn prompt_kill_region(&mut self, prev: LastCommand) {
        let killed = self.prompt.as_mut().and_then(|edit| edit.kill_region());
        if let Some(killed) = killed {
            self.kill_new(&killed, prev == LastCommand::Kill);
            self.last_command = LastCommand::Kill;
        }
    }

    fn prompt_copy_region(&mut self, prev: LastCommand) {
        let text = self.prompt.as_ref().and_then(|edit| edit.copy_region());
        if let Some(text) = text {
            self.kill_new(&text, prev == LastCommand::Kill);
            self.last_command = LastCommand::Kill;
        }
    }

    fn prompt_complete(&mut self) {
        self.last_command = LastCommand::Other;
        let shell = self.prompt.as_ref().and_then(|edit| {
            matches!(edit.kind, DiredPromptKind::ShellCommand)
                .then(|| (edit.input.clone(), edit.cursor, edit.selected))
        });
        if let Some((input, cursor, selected)) = shell {
            let completion = self.shell_completion(&input, cursor);
            let start = completion.start;
            let end = completion.end;
            let candidates = completion.candidates;
            if candidates.is_empty() {
                if let Some(edit) = self.prompt.as_mut() {
                    edit.selected = None;
                    edit.candidates.clear();
                }
                return;
            }
            let typed = input
                .chars()
                .skip(start)
                .take(end - start)
                .collect::<String>();
            let selected_candidate = selected.and_then(|i| candidates.get(i).cloned());
            let unique = selected_candidate.is_some() || candidates.len() == 1;
            let completed = selected_candidate.unwrap_or_else(|| {
                if candidates.len() == 1 {
                    candidates[0].clone()
                } else {
                    completion_prefix(&typed, &candidates)
                }
            });
            let is_directory = unique && completion_is_directory(&completed);
            let new_cursor = start + completed.chars().count();
            if let Some(edit) = self.prompt.as_mut() {
                let from = char_to_byte(&edit.input, start);
                let to = char_to_byte(&edit.input, end);
                edit.input.replace_range(from..to, &completed);
                edit.cursor = new_cursor;
                edit.selected = None;
                edit.candidates = if unique && !is_directory {
                    Vec::new()
                } else {
                    candidates
                };
                if unique && !is_directory {
                    edit.input
                        .insert(char_to_byte(&edit.input, new_cursor), ' ');
                    edit.cursor = new_cursor + 1;
                }
            }
            if is_directory {
                let (input, cursor) = match self.prompt.as_ref() {
                    Some(edit) => (edit.input.clone(), edit.cursor),
                    None => return,
                };
                let candidates = self.shell_completion(&input, cursor).candidates;
                if let Some(edit) = self.prompt.as_mut() {
                    edit.candidates = candidates;
                }
            }
            return;
        }
        let Some((kind, input)) = self
            .prompt
            .as_ref()
            .map(|edit| (edit.kind.clone(), edit.input.clone()))
        else {
            return;
        };
        let typed = input.clone();
        let candidates = match kind {
            DiredPromptKind::SwitchBuffer { .. } => self
                .switch_candidates(&input)
                .into_iter()
                .map(|i| self.buffers[i].name.clone())
                .collect::<Vec<_>>(),
            DiredPromptKind::KillBuffer => self
                .kill_candidates(&input)
                .into_iter()
                .map(|i| self.buffers[i].name.clone())
                .collect::<Vec<_>>(),
            DiredPromptKind::FindFile { dired, .. } => self.file_candidates(&input, dired),
            DiredPromptKind::Rename { copy } => {
                self.file_candidates(&input, copy || self.dired_paths(Mark::Marked).len() > 1)
            }
            DiredPromptKind::CreateDirectory => self.file_candidates(&input, false),
            DiredPromptKind::MarkExtension
            | DiredPromptKind::ShellCommand
            | DiredPromptKind::Confirm { .. }
            | DiredPromptKind::SpellReplace => return,
        };
        if candidates.is_empty() {
            return;
        }
        let selected = self.prompt.as_ref().and_then(|edit| edit.selected);
        let completion = selected
            .and_then(|i| candidates.get(i).cloned())
            .unwrap_or_else(|| {
                if candidates.len() == 1 {
                    candidates[0].clone()
                } else {
                    completion_prefix(&typed, &candidates)
                }
            });
        if let Some(edit) = self.prompt.as_mut() {
            edit.apply_completion(&completion);
        }
    }

    fn cancel_prompt(&mut self) {
        self.prompt = None;
        self.powershell_completer = None;
        self.message = self
            .spell_session
            .as_ref()
            .map(|_| emacs::spell::INSTRUCTIONS.to_string());
    }

    fn flash_invalid_answer(&mut self, prompt: Prompt, options: &[&str]) {
        let choices = options
            .iter()
            .map(|option| format!("'{option}'"))
            .collect::<Vec<_>>()
            .join(" or ");
        self.prompt = None;
        self.confirm_flash = Some((prompt, Instant::now() + CONFIRM_FLASH));
        self.message = Some(format!("Please answer {choices}."));
    }

    /// Bring back a confirmation that was waiting behind an invalid answer.
    fn resume_confirm(&mut self) {
        if let Some((prompt, _)) = self.confirm_flash.take() {
            self.prompt = prompt;
            self.message = None;
        }
    }

    /// Restore a confirmation once its invalid-answer message has timed out.
    fn expire_confirm_flash(&mut self, now: Instant) {
        if self
            .confirm_flash
            .as_ref()
            .is_some_and(|(_, deadline)| *deadline <= now)
        {
            self.resume_confirm();
        }
    }

    fn handle_prompt_key(&mut self, key: KeyEvent) {
        emacs::prompt::handle_key(self, key);
    }

    fn commit_prompt(&mut self) {
        self.powershell_completer = None;
        self.message = Option::None;
        let Some(edit) = self.prompt.take() else {
            return;
        };
        match edit.kind {
            DiredPromptKind::SwitchBuffer { other_window } => {
                let candidates = self.switch_candidates(&edit.input);
                let selected = edit.selected_index(candidates.len());
                let target = if let Some(&i) = candidates.get(selected) {
                    Some(i)
                } else if edit.input.trim().is_empty() {
                    Some(self.previous)
                } else {
                    self.find_buffer(edit.input.trim())
                };
                if let Some(i) = target {
                    if other_window {
                        self.switch_buffer_in_other_window(i);
                    } else {
                        self.switch_to(i);
                    }
                } else {
                    self.message = Some(format!("No such buffer: {}", edit.input.trim()));
                }
                self.history.push(&edit.input);
            }
            DiredPromptKind::KillBuffer => {
                let candidates = self.kill_candidates(&edit.input);
                let selected = edit.selected_index(candidates.len());
                if let Some(&i) = candidates.get(selected) {
                    self.request_kill_buffer(i);
                } else if let Some(i) = self.find_buffer(edit.input.trim()) {
                    self.request_kill_buffer(i);
                } else if edit.input.trim().is_empty() {
                    let cur = self.current;
                    self.request_kill_buffer(cur);
                } else {
                    self.message = Some(format!("No such buffer: {}", edit.input.trim()));
                }
                self.history.push(&edit.input);
            }
            DiredPromptKind::FindFile {
                dired,
                other_window,
            } => {
                // Use the highlighted completion if one was chosen with
                // Up/Down; otherwise the typed input.
                let candidates = self.file_candidates(&edit.input, dired);
                let chosen = match edit.selected {
                    Some(i) => candidates.get(i).cloned().unwrap_or(edit.input),
                    None => edit.input,
                };
                let path = self.expand_path(&chosen);
                if path.as_os_str().is_empty() {
                    return;
                }
                if dired || path.is_dir() {
                    if path.is_dir() {
                        if other_window {
                            self.open_dired_other_window(path);
                        } else {
                            self.open_dired(path);
                        }
                    } else {
                        self.message = Some(format!("Not a directory: {}", path.display()));
                    }
                } else if path.exists() {
                    if other_window {
                        self.open_file_other_window(path);
                    } else {
                        self.open_file(path);
                    }
                } else {
                    self.message = Some(format!("No such file: {}", path.display()));
                }
                self.file_history.push(&chosen);
            }
            DiredPromptKind::Rename { copy } => {
                let candidates = self.file_candidates(&edit.input, copy);
                let chosen = match edit.selected {
                    Some(i) => candidates.get(i).cloned().unwrap_or(edit.input),
                    None => edit.input,
                };
                self.file_history.push(&chosen);
                if copy {
                    self.commit_copy(&chosen);
                } else {
                    self.commit_rename(&chosen);
                }
            }
            DiredPromptKind::CreateDirectory => {
                let candidates = self.file_candidates(&edit.input, false);
                let chosen = match edit.selected {
                    Some(i) => candidates.get(i).cloned().unwrap_or(edit.input),
                    None => edit.input,
                };
                self.file_history.push(&chosen);
                self.commit_create_directory(&chosen);
            }
            DiredPromptKind::MarkExtension => self.mark_by_extension(&edit.input),
            DiredPromptKind::ShellCommand => self.run_shell_command(&edit.input),
            DiredPromptKind::Confirm { message, action } => match action {
                PendingAction::Delete {
                    paths,
                    index,
                    deleted,
                    errors,
                    all,
                } => match recursive_answer(&edit.input) {
                    RecursiveAnswer::Yes => {
                        self.run_pending(PendingAction::Delete {
                            paths,
                            index,
                            deleted,
                            errors,
                            all,
                        });
                    }
                    RecursiveAnswer::No => {
                        self.continue_delete(paths, index + 1, deleted, errors, all);
                    }
                    RecursiveAnswer::All => {
                        self.continue_delete(paths, index, deleted, errors, true);
                    }
                    RecursiveAnswer::Quit => {
                        self.dired_revert();
                        self.message = Some("OK, canceled".to_string());
                    }
                    RecursiveAnswer::Invalid => {
                        self.flash_invalid_answer(
                            Some(emacs::prompt::PromptEdit::new(DiredPromptKind::Confirm {
                                message,
                                action: PendingAction::Delete {
                                    paths,
                                    index,
                                    deleted,
                                    errors,
                                    all,
                                },
                            })),
                            &["yes", "no", "all", "quit"],
                        );
                    }
                },
                action => {
                    if answer_is_yes(&edit.input) {
                        self.run_pending(action);
                    } else if answer_is_no(&edit.input) {
                        self.message = Some("Canceled".to_string());
                    } else {
                        // Re-ask, like `yes-or-no-p`.
                        self.flash_invalid_answer(
                            Some(emacs::prompt::PromptEdit::new(DiredPromptKind::Confirm {
                                message,
                                action,
                            })),
                            &["yes", "no"],
                        );
                    }
                }
            },
            DiredPromptKind::SpellReplace => self.finish_spell_replace(&edit.input),
        }
    }

    /// The active prompt as (prompt line, cursor column, visible candidate
    /// list, selected index within that list).
    pub fn prompt_view(&self) -> Option<(String, usize, Vec<String>, usize)> {
        let edit = self.prompt.as_ref()?;
        let (prefix, candidates, selected) = match &edit.kind {
            DiredPromptKind::SwitchBuffer { other_window } => {
                let names = self
                    .switch_candidates(&edit.input)
                    .into_iter()
                    .map(|i| self.buffers[i].name.clone())
                    .collect::<Vec<_>>();
                let selected = edit.selected_index(names.len());
                let prefix = if *other_window {
                    format!(
                        "Switch to buffer in other window (default {}): ",
                        self.previous_buffer_name()
                    )
                } else {
                    format!(
                        "Switch to buffer (default {}): ",
                        self.previous_buffer_name()
                    )
                };
                (prefix, names, selected)
            }
            DiredPromptKind::KillBuffer => {
                let names = self
                    .kill_candidates(&edit.input)
                    .into_iter()
                    .map(|i| self.buffers[i].name.clone())
                    .collect::<Vec<_>>();
                let selected = edit.selected_index(names.len());
                (
                    format!("Kill buffer (default {}): ", self.mode_line_name()),
                    names,
                    selected,
                )
            }
            DiredPromptKind::FindFile { dired, .. } => {
                let prefix = if *dired {
                    "Dired (directory): "
                } else {
                    "Find file: "
                };
                (
                    prefix.to_string(),
                    self.file_candidates(&edit.input, *dired),
                    edit.selected.unwrap_or(usize::MAX),
                )
            }
            DiredPromptKind::Rename { copy } => {
                let prefix = if *copy { "Copy to: " } else { "Rename to: " };
                (
                    prefix.to_string(),
                    self.file_candidates(
                        &edit.input,
                        *copy || self.dired_paths(Mark::Marked).len() > 1,
                    ),
                    edit.selected.unwrap_or(usize::MAX),
                )
            }
            DiredPromptKind::CreateDirectory => (
                "Create directory: ".to_string(),
                self.file_candidates(&edit.input, false),
                edit.selected.unwrap_or(usize::MAX),
            ),
            DiredPromptKind::MarkExtension => ("Mark extension: ".to_string(), Vec::new(), 0),
            DiredPromptKind::ShellCommand => (
                "Shell command: ".to_string(),
                edit.candidates.clone(),
                edit.selected.unwrap_or(usize::MAX),
            ),
            DiredPromptKind::Confirm { message, .. } => (message.clone(), Vec::new(), 0),
            DiredPromptKind::SpellReplace => ("Replacement for: ".to_string(), Vec::new(), 0),
        };
        let (prompt, cursor, candidates, selected) =
            emacs::prompt::view(&prefix, edit, candidates, selected);
        let (candidates, selected) = visible_candidates(candidates, selected);
        Some((prompt, cursor, candidates, selected))
    }

    fn previous_buffer_name(&self) -> String {
        emacs::registry::previous_buffer_name(&self.buffers, self.previous)
    }

    pub(crate) fn message_cursor(&self) -> Option<usize> {
        self.message_cursor
    }

    /// Height of the minibuffer area, expanded to show prompt candidates or
    /// multi-line shell output in the echo area.
    pub fn minibuffer_height(&mut self) -> u16 {
        let prompt = self.prompt_view();
        let prompt_active = prompt.is_some();
        let desired = if let Some((_, _, candidates, _)) = prompt {
            (1 + candidates.len().min(PROMPT_CANDIDATE_ROWS)) as u16
        } else if self.search.active {
            1
        } else {
            self.message
                .as_deref()
                .map(|message| message.split('\n').count().max(1) as u16)
                .unwrap_or(1)
        };
        self.minibuffer_rows = if prompt_active && self.minibuffer_had_prompt {
            self.minibuffer_rows.max(desired)
        } else {
            desired
        };
        self.minibuffer_had_prompt = prompt_active;
        self.minibuffer_rows
    }

    // ---- actions -----------------------------------------------------------

    fn checker(&mut self) -> Option<&mut Checker> {
        if self.spell.is_none() {
            match Checker::load(
                &self.config.spell.language,
                self.config.spell.dictionary_dir.as_deref(),
            ) {
                Ok(checker) => self.spell = Some(checker),
                Err(err) => {
                    self.message = Some(format!("Spell checker unavailable: {err}"));
                    return None;
                }
            }
        }
        self.spell.as_mut()
    }

    fn choices_buffer(&mut self) -> usize {
        if let Some(idx) = self.buffers.iter().position(|b| b.kind == Kind::Choices) {
            return idx;
        }
        let idx = self.new_buffer("*Choices*".to_string(), Kind::Choices, Buffer::new());
        self.buffers[idx].buffer.set_read_only(true);
        idx
    }

    fn refresh_spell_choices(&mut self) {
        let Some(session) = self.spell_session.as_ref() else {
            return;
        };
        let width = self.viewport_cols.max(1);
        let lines = session.lines(width);
        let height = session.height(width);
        let idx = self.choices_buffer();
        self.buffers[idx].buffer.set_content(lines);
        self.buffers[idx].buffer.set_read_only(true);
        self.buffers[idx].buffer.set_width(width);
        let view = capture_view(&self.buffers[idx].buffer);
        if self.spell_window.is_none() {
            let total = self.viewport_rows.saturating_add(1).max(5);
            let current = self.current;
            let current_view = capture_view(&self.buffers[current].buffer);
            match self
                .windows
                .insert_above(idx, view, total, height, current, current_view)
            {
                Ok(id) => {
                    self.spell_window = Some(id);
                    self.spell_total_rows = total;
                }
                Err(err) => {
                    self.spell_session = None;
                    self.spell_total_rows = 0;
                    self.message = Some(err.to_string());
                }
            }
        } else if let Some(id) = self.spell_window {
            self.windows
                .resize_window(id, self.spell_total_rows, height);
        }
    }

    fn spell_word(&mut self) {
        let Some(target) = self.current().buffer.word_at_point() else {
            self.message = Some("No word found to check!".to_string());
            return;
        };
        let (correct, suggestions, dictionary) = {
            let Some(checker) = self.checker() else {
                return;
            };
            let correct = checker.check(&target.word);
            let suggestions = if correct {
                Vec::new()
            } else {
                checker.suggest(&target.word, 10)
            };
            (correct, suggestions, checker.language().to_string())
        };
        if correct {
            self.message = Some(format!("{} is correct", target.word));
            return;
        }
        let buffer = self.current;
        let origin = self.current().buffer.point();
        self.spell_session = Some(SpellSession::new(
            buffer,
            target,
            origin,
            suggestions,
            dictionary,
        ));
        self.refresh_spell_choices();
        if self.spell_session.is_some() {
            self.message = Some(emacs::spell::INSTRUCTIONS.to_string());
        }
    }

    pub fn spell_highlight(&self, buffer: usize, row: usize) -> Option<(usize, usize)> {
        let session = self.spell_session.as_ref()?;
        (session.buffer == buffer && session.target.row == row)
            .then_some((session.target.start, session.target.end))
    }

    pub fn spell_mode_line(&self, buffer: usize) -> Option<String> {
        if self.buffers[buffer].kind != Kind::Choices {
            return None;
        }
        self.spell_session.as_ref().map(SpellSession::mode_line)
    }

    fn end_spell(&mut self, point: Option<Pos>, message: Option<String>) {
        let session = self.spell_session.take();
        if let Some(id) = self.spell_window.take() {
            self.windows.remove_window(id);
        }
        self.spell_total_rows = 0;
        if let (Some(session), Some(point)) = (session, point) {
            if let Some(buffer) = self.buffers.get_mut(session.buffer) {
                buffer.buffer.set_point(point);
            }
        }
        self.message = message;
    }

    fn handle_spell_key(&mut self, key: KeyEvent) {
        use crossterm::event::{KeyCode, KeyModifiers};
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(session) = self.spell_session.as_ref() else {
            return;
        };
        let origin = session.origin;
        if ctrl && matches!(key.code, KeyCode::Char('g')) {
            self.end_spell(Some(origin), Some("Quit".to_string()));
            return;
        }
        if ctrl && matches!(key.code, KeyCode::Char('h') | KeyCode::Backspace) {
            if let Some(session) = self.spell_session.as_mut() {
                session.help = !session.help;
            }
            self.refresh_spell_choices();
            return;
        }
        match key.code {
            KeyCode::Char(' ') => self.end_spell(Some(origin), None),
            KeyCode::Char(c @ '0'..='9') => {
                let Some(choice) = session.choice(c).map(str::to_string) else {
                    return;
                };
                let buffer = session.buffer;
                let start = session.target.start_pos();
                let end = session.target.end_pos();
                let replaced = self
                    .buffers
                    .get_mut(buffer)
                    .is_some_and(|entry| entry.buffer.replace_range(start, end, &choice));
                if replaced {
                    self.end_spell(None, None);
                } else {
                    self.message = Some("Text is read-only".to_string());
                }
            }
            KeyCode::Char('a' | 'A') => {
                let word = session.target.word.clone();
                if let Some(checker) = self.checker() {
                    checker.accept(&word);
                }
                self.end_spell(Some(origin), None);
            }
            KeyCode::Char('r') => self.start_spell_replace(),
            KeyCode::Char('?') => {
                if let Some(session) = self.spell_session.as_mut() {
                    session.help = !session.help;
                }
                self.refresh_spell_choices();
            }
            KeyCode::Char('x') => {
                self.end_spell(Some(origin), Some("Exited spell-checking".to_string()));
            }
            KeyCode::Char('X') => {
                self.end_spell(None, Some("Spell-checking suspended".to_string()));
            }
            KeyCode::Char('q') => self.end_spell(Some(origin), Some("Quit".to_string())),
            _ => {}
        }
    }

    fn start_spell_replace(&mut self) {
        let Some(session) = self.spell_session.as_ref() else {
            return;
        };
        self.prompt = Some(emacs::prompt::PromptEdit::with_input(
            DiredPromptKind::SpellReplace,
            session.target.word.clone(),
        ));
    }

    fn finish_spell_replace(&mut self, replacement: &str) {
        let Some(session) = self.spell_session.as_ref() else {
            return;
        };
        if replacement.is_empty() {
            return;
        }
        let buffer = session.buffer;
        let start = session.target.start_pos();
        let end = session.target.end_pos();
        let replaced = self
            .buffers
            .get_mut(buffer)
            .is_some_and(|entry| entry.buffer.replace_range(start, end, replacement));
        if !replaced {
            self.message = Some("Text is read-only".to_string());
            return;
        }
        let new_end = Pos::new(start.row, start.col + replacement.chars().count());
        if let Some(session) = self.spell_session.as_mut() {
            session.target.end = new_end.col;
            session.target.word = replacement.to_string();
            session.help = false;
        }
        let correct = self
            .checker()
            .is_some_and(|checker| checker.check(replacement));
        if correct {
            self.end_spell(None, Some(format!("{replacement} is correct")));
            return;
        }
        let suggestions = self
            .checker()
            .map(|checker| checker.suggest(replacement, 10))
            .unwrap_or_default();
        if let Some(session) = self.spell_session.as_mut() {
            session.suggestions = suggestions;
        }
        self.refresh_spell_choices();
        self.message = Some(emacs::spell::INSTRUCTIONS.to_string());
    }

    fn perform(&mut self, action: Action) {
        use Action::*;
        if action != DabbrevExpand {
            self.dabbrev = Option::None;
        }
        let prev = self.last_command;
        self.last_command = LastCommand::Other;
        let arg = self.numeric_arg;
        let n = self.take_arg();
        let mark_prefix = arg.is_some();
        // `C-u C-u C-SPC` sets the mark even though other prefixes pop it,
        // matching `set-mark-command`'s raw universal-argument case.
        let mark_set_unconditionally =
            arg.is_some_and(|arg| !arg.digits && arg.sign > 0 && arg.magnitude > 4);
        if matches!(action, NextLine | PrevLine) {
            if self.current().kind == Kind::Dired && !self.wdired_active() {
                let delta = if action == NextLine { 1 } else { -1 };
                self.dired_move(delta, n.unsigned_abs() as i32);
            } else {
                self.move_lines(if action == NextLine { n } else { -n });
            }
            return;
        }
        if matches!(action, Undo | Redo) {
            self.message = Some(
                if action == Undo {
                    "Undo is not available"
                } else {
                    "Redo is not available"
                }
                .to_string(),
            );
            return;
        }
        match emacs::edit::perform(action, n, &mut self.current_mut().buffer) {
            emacs::edit::EditOutcome::Handled => return,
            emacs::edit::EditOutcome::ReadOnly => {
                self.message = Some("Text is read-only".to_string());
                return;
            }
            emacs::edit::EditOutcome::Kill(text) => {
                self.kill_new(&text, prev == LastCommand::Kill);
                self.last_command = LastCommand::Kill;
                return;
            }
            emacs::edit::EditOutcome::Undo(_) | emacs::edit::EditOutcome::Redo(_) => return,
            emacs::edit::EditOutcome::Unhandled => {}
        }
        match action {
            None => {}
            Open => {
                if self.current().kind == Kind::Dired {
                    for _ in 0..n.unsigned_abs().max(1) {
                        self.dired_visit();
                    }
                } else if self.current().buffer.editable() {
                    let buf = self.current_mut();
                    for _ in 0..n.max(0) {
                        buf.buffer.insert_newline();
                    }
                }
            }
            OpenLine => {
                if self.check_editable() {
                    for _ in 0..n.max(0) {
                        self.current_mut().buffer.open_line();
                    }
                }
            }
            DabbrevExpand => self.dabbrev_expand(),
            DabbrevComplete => {
                self.message = Some("Dabbrev completion is not available".to_string())
            }
            SpellWord => self.spell_word(),
            PageUp => self.page_up(),
            PageDown => self.page_down(),
            Recenter => self.recenter(arg),
            SetMark => {
                if mark_prefix && !mark_set_unconditionally {
                    if let Some(at_mark) = self.current_mut().buffer.pop_to_mark() {
                        self.message = at_mark.then(|| "Mark popped".to_string());
                    } else {
                        self.message = Some("No mark set in this buffer".to_string());
                    }
                } else {
                    self.current_mut().buffer.set_mark();
                    self.message = Some("Mark set".to_string());
                }
            }
            KillRegion => self.kill_region(prev),
            CopyRegion => self.copy_region(prev),
            Yank => self.yank(),
            YankPop => self.yank_pop(prev),
            HistoryPrev => self.history_prev(),
            HistoryNext => self.history_next(),
            Complete => {
                if self.check_editable() {
                    self.current_mut().buffer.insert_str("    ");
                }
            }
            SearchForward => self.start_search(SearchDirection::Forward),
            SearchBackward => self.start_search(SearchDirection::Backward),
            QuotedInsert => {
                self.quoted = true;
                self.start_echo("C-q-");
            }
            Abort => {
                self.current_mut().buffer.clear_mark();
                self.message = Option::None;
            }
            _ => {}
        }
    }

    /// Ensure the current buffer is editable, setting a message otherwise.
    fn check_editable(&mut self) -> bool {
        if self.current().buffer.editable() {
            true
        } else {
            self.message = Some("Text is read-only".to_string());
            false
        }
    }

    fn move_lines(&mut self, n: i32) {
        for _ in 0..n.abs() {
            if n >= 0 {
                let at_last = self.current().buffer.point().row == self.current().buffer.last_row();
                self.current_mut().buffer.next_line();
                if at_last {
                    self.message = Some("End of buffer".to_string());
                }
            } else {
                self.current_mut().buffer.prev_line();
            }
        }
    }

    fn recenter(&mut self, arg: Option<ArgState>) {
        let height = self.viewport_rows.max(1);
        let row = self.current().buffer.point().row;
        let line = match arg {
            Some(a) if !a.digits => height / 2,
            Some(a) => {
                let n = a.value();
                if n < 0 {
                    height.saturating_sub(n.unsigned_abs() as usize)
                } else {
                    (n as usize).min(height - 1)
                }
            }
            None => height / 2,
        };
        self.current_mut()
            .buffer
            .set_view_top(row.saturating_sub(line), 0);
    }

    fn page_lines(&self) -> usize {
        self.viewport_rows.saturating_sub(2).max(1)
    }

    fn page_up(&mut self) {
        let rows = self.page_lines();
        self.current_mut().buffer.page_backward(rows);
    }

    fn page_down(&mut self) {
        let rows = self.page_lines();
        self.current_mut().buffer.page_forward(rows);
    }

    fn dabbrev_expand(&mut self) {
        let i = self.current;
        if !self.buffers[i].buffer.editable() {
            return;
        }
        if let Some(prev) = self.dabbrev_current() {
            if self.buffers[i].buffer.word_before_point() == prev {
                self.dabbrev_advance_buffer(i);
                return;
            }
        }
        let prefix = self.buffers[i].buffer.word_before_point();
        if prefix.is_empty() {
            self.dabbrev = None;
            return;
        }
        let candidates = self.buffers[i].buffer.dabbrev_candidates(&prefix);
        let Some(first) = candidates.first().cloned() else {
            self.dabbrev = None;
            self.message = Some(format!("No dabbrev expansion for \"{prefix}\""));
            return;
        };
        self.buffers[i].buffer.replace_word_before_point(&first);
        self.dabbrev = Some(Dabbrev {
            expansions: candidates,
            index: 0,
        });
    }

    fn dabbrev_current(&self) -> Option<String> {
        self.dabbrev
            .as_ref()
            .and_then(|d| d.expansions.get(d.index).cloned())
    }

    fn dabbrev_advance_buffer(&mut self, i: usize) {
        let (next, word) = {
            let d = self.dabbrev.as_ref().unwrap();
            let next = (d.index + 1) % d.expansions.len();
            (next, d.expansions[next].clone())
        };
        self.buffers[i].buffer.replace_word_before_point(&word);
        if let Some(d) = self.dabbrev.as_mut() {
            d.index = next;
        }
    }

    // ---- kill ring ---------------------------------------------------------

    fn kill_new(&mut self, text: &str, append: bool) {
        self.kills.kill_new(text, append);
    }

    /// `C-x C-x`: swap point and mark.
    fn exchange_point_and_mark(&mut self) {
        if !self.current_mut().buffer.exchange_point_and_mark() {
            self.message = Some("No mark set in this buffer".to_string());
        }
    }

    /// `M-w`: save the region to the kill ring (no deletion).
    fn copy_region(&mut self, prev: LastCommand) {
        let i = self.current;
        let outcome = self.kills.copy_region(
            &mut self.buffers[i].buffer,
            &mut self.last_command,
            prev,
            self.viewport_rows,
            Instant::now(),
        );
        match outcome {
            KillOutcome::Copied { flash } => self.copy_flash = flash,
            KillOutcome::Message(message) => self.message = Some(message),
            KillOutcome::Handled => {}
        }
    }

    fn kill_region(&mut self, prev: LastCommand) {
        let i = self.current;
        let outcome = self.kills.kill_region(
            &mut self.buffers[i].buffer,
            &mut self.last_command,
            prev,
            self.viewport_rows,
            Instant::now(),
        );
        if let KillOutcome::Message(message) = outcome {
            self.message = Some(message);
        }
    }

    fn yank(&mut self) {
        let i = self.current;
        let outcome = self.kills.yank(
            &mut self.buffers[i].buffer,
            &mut self.last_command,
            self.viewport_rows,
            Instant::now(),
        );
        if let KillOutcome::Message(message) = outcome {
            self.message = Some(message);
        }
    }

    fn yank_pop(&mut self, prev: LastCommand) {
        let i = self.current;
        let outcome = self.kills.yank_pop(
            &mut self.buffers[i].buffer,
            &mut self.last_command,
            prev,
            self.viewport_rows,
            Instant::now(),
        );
        if let KillOutcome::Message(message) = outcome {
            self.message = Some(message);
        }
    }

    fn history_prev(&mut self) {
        if let Some(text) = self.history.prev("") {
            let _ = text;
        }
    }

    fn history_next(&mut self) {
        let _ = self.history.next();
    }

    // ---- search ------------------------------------------------------------

    fn start_search(&mut self, direction: SearchDirection) {
        let i = self.current;
        emacs::isearch::start(&self.buffers[i].buffer, &mut self.search, direction);
    }

    fn handle_search_key(&mut self, key: KeyEvent) {
        let i = self.current;
        emacs::isearch::handle_key(&mut self.buffers[i].buffer, &mut self.search, key);
    }

    // ---- paste -------------------------------------------------------------

    fn handle_paste(&mut self, text: String) {
        if text.is_empty() {
            return;
        }
        if self
            .shell_job
            .as_ref()
            .is_some_and(|job| job.foreground_until.is_some())
        {
            return;
        }
        if self.confirm_flash.is_some() {
            self.resume_confirm();
        }
        if self.prompt.is_some() {
            let filtered: String = text.chars().filter(|c| *c != '\r').collect();
            self.prompt_insert_str(&filtered);
            self.kills.ring.push(&filtered, false);
            return;
        }
        if self.wdired_active() {
            let filtered: String = text.chars().filter(|c| *c != '\r').collect();
            self.wdired_insert_text(&filtered);
            self.kills.ring.push(&text, false);
            return;
        }
        if !self.current().buffer.editable() {
            self.message = Some("Text is read-only".to_string());
            return;
        }
        let i = self.current;
        self.buffers[i].buffer.insert_str(&text);
        self.kills.ring.push(&text, false);
    }

    /// Insert text produced by an IME commit or another non-keystroke source.
    /// Unlike a paste, this does not touch the kill ring.
    pub fn handle_text_input(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if self
            .shell_job
            .as_ref()
            .is_some_and(|job| job.foreground_until.is_some())
        {
            return;
        }
        if self.confirm_flash.is_some() {
            self.resume_confirm();
        }
        if self.prompt.is_some() {
            let filtered: String = text.chars().filter(|c| *c != '\r').collect();
            self.prompt_insert_str(&filtered);
            return;
        }
        if self.wdired_active() {
            let filtered: String = text.chars().filter(|c| *c != '\r').collect();
            self.wdired_insert_text(&filtered);
            return;
        }
        if !self.current().buffer.editable() {
            self.message = Some("Text is read-only".to_string());
            return;
        }
        let i = self.current;
        self.buffers[i].buffer.insert_str(text);
    }
}

/// Copy a file or directory tree, preserving symlinks as links. The caller
/// checks that the destination does not already exist.
fn copy_path(src: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        return copy_symlink(src, to);
    }
    if meta.is_dir() {
        if destination_inside_source(src, to) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "cannot copy a directory into itself",
            ));
        }
        fs::create_dir(to)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            copy_path(&entry.path(), &to.join(entry.file_name()))?;
        }
    } else {
        fs::copy(src, to)?;
    }
    Ok(())
}

#[cfg(unix)]
fn copy_symlink(src: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(fs::read_link(src)?, to)
}

#[cfg(windows)]
fn copy_symlink(src: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    let target = fs::read_link(src)?;
    if fs::metadata(src)?.is_dir() {
        std::os::windows::fs::symlink_dir(target, to)
    } else {
        std::os::windows::fs::symlink_file(target, to)
    }
}

#[cfg(not(any(unix, windows)))]
fn copy_symlink(src: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    fs::copy(src, to).map(|_| ())
}

/// Whether `to` would land inside the directory `src`.
fn destination_inside_source(src: &std::path::Path, to: &std::path::Path) -> bool {
    fn normalize(path: &std::path::Path) -> PathBuf {
        if let Ok(canonical) = fs::canonicalize(path) {
            return canonical;
        }
        if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
            let parent = fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
            return parent.join(name);
        }
        path.to_path_buf()
    }
    normalize(to).starts_with(normalize(src))
}

fn wdired_validate_name(name: &str) -> std::result::Result<(), String> {
    if name.is_empty() {
        return Err("File name cannot be empty".to_string());
    }
    if name.chars().any(|c| matches!(c, '\0' | '\n' | '\r')) {
        return Err("File name cannot contain newlines".to_string());
    }
    let path = Path::new(name);
    if path.is_absolute() || path.has_root() {
        return Err("File name must be relative to the Dired directory".to_string());
    }
    if path
        .components()
        .any(|component| matches!(component, Component::Prefix(_) | Component::RootDir))
    {
        return Err("File name must be relative to the Dired directory".to_string());
    }
    match path.components().next_back() {
        Some(Component::Normal(_)) => Ok(()),
        _ => Err("Invalid file name".to_string()),
    }
}

fn wdired_normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            component => out.push(component.as_os_str()),
        }
    }
    out
}

fn wdired_path_key(path: &Path) -> String {
    let normalized = wdired_normalize_path(path);
    #[cfg(windows)]
    {
        normalized.to_string_lossy().to_lowercase()
    }
    #[cfg(not(windows))]
    {
        normalized.to_string_lossy().into_owned()
    }
}

fn wdired_target_exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn wdired_same_file(left: &Path, right: &Path) -> bool {
    match (fs::canonicalize(left), fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

fn wdired_temp_path(path: &Path) -> std::io::Result<PathBuf> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stem = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "rename".to_string());
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    for counter in 0..1000 {
        let candidate = parent.join(format!(
            ".diredrs-{stem}-{}-{stamp}-{counter}.tmp",
            std::process::id()
        ));
        if !wdired_target_exists(&candidate) {
            return Ok(candidate);
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "cannot find a temporary name",
    ))
}

fn remove_wdired_path(path: &Path) {
    if let Ok(metadata) = fs::symlink_metadata(path) {
        if metadata.file_type().is_dir() {
            let _ = fs::remove_dir_all(path);
        } else if metadata.file_type().is_symlink()
            && cfg!(windows)
            && fs::metadata(path).is_ok_and(|m| m.is_dir())
        {
            let _ = fs::remove_dir(path).or_else(|_| fs::remove_file(path));
        } else {
            let _ = fs::remove_file(path);
        }
    }
}

fn wdired_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn wdired_final_name(
    old_name: &str,
    entry: usize,
    successful: &HashMap<usize, (&PathBuf, &PathBuf)>,
    dir: &Path,
) -> String {
    successful
        .get(&entry)
        .and_then(|(_, target)| {
            (target.parent() == Some(dir))
                .then(|| {
                    target
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                })
                .flatten()
        })
        .unwrap_or_else(|| old_name.to_string())
}

fn directory_has_entries(path: &Path) -> bool {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return false;
    };
    if metadata.file_type().is_symlink() {
        return false;
    }
    metadata.file_type().is_dir()
        && fs::read_dir(path)
            .map(|mut entries| entries.next().is_some())
            .unwrap_or(true)
}

fn delete_one(path: &Path, deleted: &mut usize, errors: &mut Vec<String>) {
    let metadata = fs::symlink_metadata(path);
    let is_dir = metadata
        .as_ref()
        .map(|m| m.file_type().is_dir())
        .unwrap_or(false);
    let is_symlink = metadata
        .as_ref()
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    let result = if is_dir {
        fs::remove_dir_all(path)
    } else if is_symlink && cfg!(windows) && fs::metadata(path).is_ok_and(|m| m.is_dir()) {
        fs::remove_dir(path).or_else(|_| fs::remove_file(path))
    } else {
        fs::remove_file(path)
    };
    match result {
        Ok(()) => *deleted += 1,
        Err(err) => {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            errors.push(format!("{name}: {err}"));
        }
    }
}

fn delete_summary(deleted: usize, errors: &[String]) -> String {
    if errors.is_empty() {
        format!("Deleted {deleted} file(s)")
    } else {
        format!("Deleted {deleted}; errors: {}", errors.join("; "))
    }
}

/// The user's home directory, falling back to environment variables.
/// Whether `name` looks like an Emacs auto-save file (`#...#`), matching
/// `auto-save-file-name-p`.
fn is_auto_save_file(name: &str) -> bool {
    name.len() >= 2 && name.starts_with('#') && name.ends_with('#')
}

/// Whether `name` is an Emacs backup file (ends with `~`), matching
/// `backup-file-name-p`.
fn is_backup_file(name: &str) -> bool {
    name.ends_with('~')
}

/// Whether a `yes-or-no-p` answer means "yes".
fn shell_failure_message(status: std::process::ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("Shell command failed with code {code}"),
        None => "Shell command terminated".to_string(),
    }
}

fn answer_is_yes(answer: &str) -> bool {
    answer.trim().eq_ignore_ascii_case("yes")
}

/// Whether a `yes-or-no-p` answer means "no".
fn answer_is_no(answer: &str) -> bool {
    answer.trim().eq_ignore_ascii_case("no")
}

/// An answer to the recursive-delete `read-answer` question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecursiveAnswer {
    Yes,
    No,
    All,
    Quit,
    Invalid,
}

/// Parse `dired-delete-file`'s answers: yes, no, all, and quit.
fn recursive_answer(answer: &str) -> RecursiveAnswer {
    match answer.trim().to_ascii_lowercase().as_str() {
        "yes" => RecursiveAnswer::Yes,
        "no" => RecursiveAnswer::No,
        "all" => RecursiveAnswer::All,
        "quit" => RecursiveAnswer::Quit,
        _ => RecursiveAnswer::Invalid,
    }
}

/// A directory name as minibuffer input, with a trailing separator.
fn directory_input(dir: &std::path::Path) -> String {
    let mut input = dir.display().to_string();
    if !input.ends_with(std::path::MAIN_SEPARATOR) {
        input.push(std::path::MAIN_SEPARATOR);
    }
    input
}

fn home_dir() -> Option<PathBuf> {
    if let Some(dirs) = directories::UserDirs::new() {
        return Some(dirs.home_dir().to_path_buf());
    }
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// Move a `FindFile` candidate selection: `None` means "use the typed input".
/// The first Up from no selection lands on the last candidate, the first Down
/// on the first.
#[cfg(test)]
fn select_move(selected: Option<usize>, count: usize, delta: isize) -> Option<usize> {
    if count == 0 {
        return None;
    }
    let last = count - 1;
    let next = match selected {
        None => {
            if delta < 0 {
                last
            } else {
                0
            }
        }
        Some(s) => (s as isize + delta).clamp(0, last as isize) as usize,
    };
    Some(next)
}

/// Whether `key` is a motion command that should leave isearch and run.
/// Byte offset of the `idx`-th char in `s`, clamped to the end.
fn char_to_byte(s: &str, idx: usize) -> usize {
    s.char_indices().nth(idx).map(|(i, _)| i).unwrap_or(s.len())
}

/// Whether a char separates shell words.
fn is_shell_boundary(c: char) -> bool {
    c.is_whitespace() || matches!(c, ';' | '|' | '&' | '<' | '>')
}

/// The char range of the shell word containing `cursor`, keeping quoted words
/// such as `"C:\Program Files"` together.
fn shell_token_bounds(input: &str, cursor: usize) -> (usize, usize) {
    let chars: Vec<char> = input.chars().collect();
    let cursor = cursor.min(chars.len());
    let mut start = 0;
    let mut quote = None;
    for (index, &c) in chars[..cursor].iter().enumerate() {
        if let Some(active) = quote {
            if c == active {
                quote = None;
            }
        } else if (c == '"' || c == '\'') && index == start {
            quote = Some(c);
        } else if is_shell_boundary(c) {
            start = index + 1;
        }
    }
    let mut end = cursor;
    while end < chars.len() {
        let c = chars[end];
        if let Some(active) = quote {
            if c == active {
                quote = None;
            }
        } else if (c == '"' || c == '\'') && end == start {
            quote = Some(c);
        } else if is_shell_boundary(c) {
            break;
        }
        end += 1;
    }
    (start, end)
}

/// The word immediately before the token starting at `start`.
fn shell_previous_word(input: &str, start: usize) -> Option<String> {
    let chars: Vec<char> = input.chars().collect();
    let mut end = start.min(chars.len());
    while end > 0 && chars[end - 1].is_whitespace() {
        end -= 1;
    }
    if end == 0 {
        return None;
    }
    let mut begin = end;
    while begin > 0 && !is_shell_boundary(chars[begin - 1]) {
        begin -= 1;
    }
    Some(chars[begin..end].iter().collect())
}

/// Whether the word at `start` is the command rather than an argument.
fn shell_command_position(input: &str, start: usize) -> bool {
    input
        .chars()
        .take(start)
        .filter(|c| !c.is_whitespace())
        .last()
        .is_none_or(|c| matches!(c, ';' | '|' | '&'))
}

/// Whether a completed path token names a directory.
fn completion_is_directory(candidate: &str) -> bool {
    let unquoted = candidate
        .strip_suffix('"')
        .or_else(|| candidate.strip_suffix('\''))
        .unwrap_or(candidate);
    unquoted.ends_with(['/', '\\'])
}

/// Add a path separator to a directory completion, before a closing quote.
fn completion_directory(candidate: &str) -> String {
    if candidate.ends_with(['/', '\\']) {
        return candidate.to_string();
    }
    let separator = std::path::MAIN_SEPARATOR;
    if let Some(prefix) = candidate.strip_suffix('"') {
        format!("{prefix}{separator}\"")
    } else if let Some(prefix) = candidate.strip_suffix('\'') {
        format!("{prefix}{separator}'")
    } else {
        format!("{candidate}{separator}")
    }
}

/// Convert a Git Bash path into the corresponding Windows path.
fn git_bash_path(input: &str) -> Option<PathBuf> {
    let input = input.replace('\\', "/");
    if let Some(root) = shell::git_bash_root() {
        for (prefix, directory) in [("/usr/", "usr"), ("/mingw64/", "mingw64")] {
            if let Some(rest) = input.strip_prefix(prefix) {
                return Some(root.join(directory).join(rest));
            }
        }
    }
    if let Some(rest) = input.strip_prefix('/') {
        if let Some((drive, tail)) = rest.split_once('/') {
            if drive.len() == 1 && drive.as_bytes()[0].is_ascii_alphabetic() {
                return Some(PathBuf::from(format!(
                    "{}:/{tail}",
                    drive.to_ascii_uppercase()
                )));
            }
        }
    }
    let bytes = input.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'/' {
        return Some(PathBuf::from(input));
    }
    None
}

#[cfg(windows)]
fn is_executable_file(path: &Path) -> bool {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default();
    std::env::var("PATHEXT")
        .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string())
        .split(';')
        .filter(|candidate| !candidate.trim().is_empty())
        .any(|candidate| {
            candidate
                .trim()
                .trim_start_matches('.')
                .eq_ignore_ascii_case(extension)
        })
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path)
        .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(any(windows, unix)))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

/// Extend `typed` with the part shared by every candidate after it. Matching
/// is case-insensitive, as in `file_candidates`, but the already-typed text is
/// preserved rather than replaced by a differently-cased common prefix.
fn completion_prefix(typed: &str, candidates: &[String]) -> String {
    let Some(first) = candidates.first() else {
        return typed.to_string();
    };
    if !candidates
        .iter()
        .all(|candidate| starts_with_ignore_case(candidate, typed))
    {
        return typed.to_string();
    }
    let typed_len = typed.chars().count();
    let mut extension_len = first.chars().count() - typed_len;
    for candidate in &candidates[1..] {
        let shared = first
            .chars()
            .skip(typed_len)
            .zip(candidate.chars().skip(typed_len))
            .take_while(|(a, b)| chars_eq_ignore_case(*a, *b))
            .count();
        extension_len = extension_len.min(shared);
    }
    let mut completion = typed.to_string();
    completion.extend(first.chars().skip(typed_len).take(extension_len));
    completion
}

fn starts_with_ignore_case(text: &str, prefix: &str) -> bool {
    let mut chars = text.chars();
    prefix.chars().all(|expected| {
        chars
            .next()
            .is_some_and(|c| chars_eq_ignore_case(c, expected))
    })
}

fn chars_eq_ignore_case(a: char, b: char) -> bool {
    a.to_lowercase().eq(b.to_lowercase())
}

/// The introductory text placed in the `*scratch*` buffer at startup.
fn scratch_lines() -> Vec<String> {
    let path = crate::config::default_path();
    [
        "diredrs - a directory editor with Emacs-style editing".to_string(),
        String::new(),
        "Welcome to the *scratch* buffer: a free-text buffer for notes and".to_string(),
        "drafts. Nothing typed here touches the filesystem.".to_string(),
        String::new(),
        "Configuration".to_string(),
        "  By default diredrs reads its config from:".to_string(),
        format!("      {}", path.display()),
        String::new(),
        "  A commented template is written there on first run.".to_string(),
        String::new(),
        "Discovering commands".to_string(),
        "  C-h b          list all key bindings in a *Help* buffer".to_string(),
        "  C-h e          show recent echo-area messages in *Messages*".to_string(),
        "  C-x 2 / C-x 3  split the window below / to the right".to_string(),
        "  C-x 0 / C-x 1  delete this / other windows".to_string(),
        "  C-x o          move to the other window".to_string(),
        "  C-x b          switch buffers".to_string(),
        "  C-x C-b        list buffers".to_string(),
        "  C-x 4 b        switch buffers in the other window".to_string(),
        "  C-x 4 d        open a directory in Dired in the other window".to_string(),
        "  C-x 4 f        find a file in the other window".to_string(),
        "  M-!            run a shell command (TAB completes)".to_string(),
        "  C-x k          kill a buffer".to_string(),
        "  C-x C-c        quit".to_string(),
    ]
    .to_vec()
}

/// The text of the `*Help*` buffer (`C-h b`).
fn help_lines() -> Vec<String> {
    [
        "diredrs key bindings",
        "",
        "Movement",
        "  C-f / C-b      forward / backward character",
        "  C-n / C-p      next / previous line",
        "  M-f / M-b      forward / backward word",
        "  C-a / C-e      beginning / end of line",
        "  M-< / M->      beginning / end of buffer",
        "  C-v / M-v      scroll up / down a screen",
        "  C-s / C-r      incremental search forward / backward",
        "  C-s C-s        repeat the last search",
        "  C-w            yank the next word or char into the search",
        "",
        "Editing (in writable buffers)",
        "  RET            insert a newline",
        "  C-o            insert a newline, leaving point before it",
        "  M-u / M-l      upcase / downcase word",
        "  C-t / M-t      transpose characters / words",
        "  M-/            dabbrev-expand",
        "  M-$            spell-check the word at point",
        "  C-k            kill to end of line",
        "  M-Backspace    kill word backward",
        "  M-d            kill word forward",
        "  C-d            delete character forward",
        "  C-SPC          set mark",
        "  C-u C-SPC      pop mark",
        "  C-w / M-w      kill / copy region",
        "  C-y / M-y      yank / yank-pop",
        "  C-q            quoted insert",
        "",
        "Dired",
        "  n / p / C-n / C-p   next / previous line",
        "  SPC                 next line",
        "  DEL                 unmark backward (and move up)",
        "  RET / f / e         visit the file or directory at point",
        "  ^                   go up to the parent directory",
        "  g                   revert the listing",
        "  q                   bury the Dired buffer",
        "  m / u               mark / unmark (and move down)",
        "  d                   flag for deletion",
        "  x                   delete flagged files",
        "  D                   delete marked files",
        "  R                   rename / move file(s)",
        "  C                   copy file(s)",
        "  t / U               toggle / remove all marks",
        "  * !                 unmark all files",
        "  * .                 mark files by extension",
        "  #                   flag auto-save files for deletion",
        "  ~                   flag backup files for deletion",
        "  +                   create a directory",
        "  w                   copy marked file name(s) to the kill ring",
        "  s                   cycle sorting: name / date / size",
        "  < / >               previous / next directory line",
        "  C-x C-q             edit file names in the listing (Wdired)",
        "",
        "Wdired",
        "  C-c C-c / C-x C-q   commit renames and return to Dired",
        "  C-c ESC / C-c C-k   abort changes and return to Dired",
        "  typing              edit the filename at point",
        "  C-k / M-d / C-y     kill and yank within the filename",
        "",
        "Image buffers (GUI)",
        "  C-c C-c             toggle between image and hexl display",
        "",
        "Buffer Menu (C-x C-b)",
        "  n / p / SPC         next / previous line",
        "  m                   mark for display (then v)",
        "  d / k / C-d         mark for deletion / move back",
        "  x                   kill buffers marked for deletion",
        "  u / U / DEL         unmark / unmark all / back up and unmark",
        "  f / e / RET         select this line's buffer",
        "  o                   select it in another window",
        "  v                   select it and show display-marked buffers",
        "  g / q               revert / quit the Buffer Menu",
        "",
        "Prompts",
        "  M-p / M-n           previous / next history entry",
        "",
        "Shell commands",
        "  M-!                 run a shell command in the current directory",
        "                      TAB completes command names and file paths;",
        "                      Shell profile: [shell] program in the config.",
        "                      Values: cmd, powershell, unix, or gitbash.",
        "                      Short output stays in the echo area; longer",
        "                      output goes to *Shell Command Output*.",
        "                      C-g cancels it during the first second.",
        "  C-x k               kill that buffer and a running command (with",
        "                      confirmation; answering no keeps both)",
        "",
        "Files and buffers",
        "  C-x C-f        find file (visit a file by path; TAB completes)",
        "  C-x d          open a directory in Dired",
        "  C-x 4 d        open a directory in Dired in the other window",
        "  C-x 4 f        find a file in the other window",
        "  C-x b          switch buffer",
        "  C-x C-b        list buffers",
        "  C-x k          kill buffer",
        "  C-x C-x        exchange point and mark",
        "  C-x C-c        quit",
        "",
        "Windows",
        "  C-x 2          split the window below",
        "  C-x 3          split the window to the right",
        "  C-x 0          delete the active window",
        "  C-x 1          delete all other windows",
        "  C-x o          move to the next window",
        "  C-x 4 b        switch buffer in the other window",
        "  M-g M-f/M-b    move focus right / left",
        "  M-g M-p/M-n    move focus up / down",
        "  M-g 1-9 / 0    jump to window 1-9 / 10",
        "",
        "Keyboard macros",
        "  C-x (          start defining a keyboard macro",
        "  C-x )          end the definition",
        "  C-x e          execute the last macro; e repeats it",
        "  C-u 3 C-x e    execute it three times",
        "",
        "Help",
        "  C-h b          describe bindings (this buffer)",
        "  C-h e          show recent echo-area messages (*Messages*)",
        "  C-g            abort the current command",
        "",
        "Arguments",
        "  C-u            numeric argument (4); repeat to multiply (C-u C-u = 16)",
        "  M-<digit>      start a numeric argument, e.g. M-3",
        "  M--            negative argument",
        "",
        "Notes",
        "  C-w / M-w / C-k mirror kills to the system clipboard.",
        "  In the GUI, C-y also takes a new system-clipboard value.",
        "  In a terminal Ctrl-V may paste (the terminal owns the chord); use",
        "  the PageDown key, or unbind Ctrl-V in the terminal to get C-v back.",
        "  Pasting into a read-only buffer is refused (\"Text is read-only\").",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dired::SortKey;
    use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use emacs::text::snippet;

    fn mouse(app: &mut App, kind: MouseEventKind, column: u16, row: u16) {
        app.handle_term_event(TermEvent::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }));
    }

    fn press(app: &mut App, c: char) {
        app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    }

    fn type_text(app: &mut App, text: &str) {
        for c in text.chars() {
            press(app, c);
        }
    }

    fn replace_wdired_name(app: &mut App, name: &str) {
        ctrl(app, 'a');
        ctrl(app, 'k');
        type_text(app, name);
    }

    fn alt(app: &mut App, c: char) {
        app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT));
    }

    fn ctrl(app: &mut App, c: char) {
        app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
    }

    fn ctrl_x(app: &mut App, c: char) {
        ctrl(app, 'x');
        press(app, c);
    }

    fn ctrl_x_ctrl(app: &mut App, c: char) {
        ctrl(app, 'x');
        ctrl(app, c);
    }

    fn ctrl_h(app: &mut App, c: char) {
        ctrl(app, 'h');
        press(app, c);
    }

    fn focus_scratch(app: &mut App) {
        if let Some(i) = app.buffers.iter().position(|b| b.kind == Kind::Scratch) {
            app.switch_to(i);
        }
    }

    fn open_buffer_menu(app: &mut App) {
        ctrl_x_ctrl(app, 'b');
        if app.current().kind != Kind::BufferMenu {
            ctrl_x(app, 'o');
        }
    }

    fn buffer_menu_row(app: &App, name: &str) -> usize {
        let menu = app.current().buffer_menu.as_ref().unwrap();
        let index = menu
            .entries
            .iter()
            .position(|entry| entry.name == name)
            .unwrap_or_else(|| panic!("{name} is not in the Buffer Menu"));
        menu.row_of(index)
    }

    fn menu_entry<'a>(app: &'a App, name: &str) -> &'a crate::buffer_menu::BufferMenuEntry {
        app.current()
            .buffer_menu
            .as_ref()
            .unwrap()
            .entries
            .iter()
            .find(|entry| entry.name == name)
            .unwrap()
    }

    fn switch_to_scratch_in_other_window(app: &mut App) {
        ctrl_x(app, '4');
        press(app, 'b');
        if let Some(edit) = app.prompt.as_mut() {
            edit.set_input("*scratch*");
            edit.selected = Some(0);
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    }

    fn only_split_axis(app: &App) -> SplitAxis {
        match app.window_tree() {
            WindowTree::Split { axis, .. } => *axis,
            WindowTree::Leaf(_) => panic!("expected a split window tree"),
        }
    }

    fn enter_shell_command(app: &mut App, command: &str) {
        alt(app, '!');
        type_text(app, command);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    }

    fn wait_for_shell(app: &mut App) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            app.poll_shell_job();
            if app.shell_job.is_none() {
                return;
            }
            assert!(Instant::now() < deadline, "shell command timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn wait_for_shell_background(app: &mut App) {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            app.poll_shell_job();
            match &app.shell_job {
                Some(job) if job.buffer_name.is_some() => return,
                Some(_) => {}
                None => panic!("shell command finished before it was backgrounded"),
            }
            assert!(
                Instant::now() < deadline,
                "shell command never backgrounded"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn long_shell_command() -> &'static str {
        #[cfg(windows)]
        {
            "Write-Output started; Start-Sleep -Seconds 5"
        }
        #[cfg(not(windows))]
        {
            "echo started; sleep 5"
        }
    }

    fn five_shell_lines() -> &'static str {
        #[cfg(windows)]
        {
            "Write-Output one; Write-Output two; Write-Output three; Write-Output four; Write-Output five"
        }
        #[cfg(not(windows))]
        {
            "echo one; echo two; echo three; echo four; echo five"
        }
    }

    fn many_shell_lines() -> &'static str {
        #[cfg(windows)]
        {
            "Write-Output one; Write-Output two; Write-Output three; Write-Output four; Write-Output five; Write-Output six"
        }
        #[cfg(not(windows))]
        {
            "echo one; echo two; echo three; echo four; echo five; echo six"
        }
    }

    fn kill_buffer_prompt(app: &mut App, name: &str) {
        ctrl_x(app, 'k');
        if let Some(edit) = app.prompt.as_mut() {
            edit.set_input(name);
            edit.selected = Some(0);
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    }

    fn start_find_prompt(app: &mut App, input: &str) {
        let mut edit = emacs::prompt::PromptEdit::with_input(
            DiredPromptKind::FindFile {
                dired: false,
                other_window: false,
            },
            input.to_string(),
        );
        edit.cursor = 0;
        app.prompt = Some(edit);
    }

    fn prompt_text(app: &App) -> (String, usize) {
        let edit = app.prompt.as_ref().expect("expected a prompt");
        assert!(matches!(edit.kind, DiredPromptKind::FindFile { .. }));
        (edit.input.clone(), edit.cursor)
    }

    fn find_prompt(
        input: String,
        cursor: usize,
        dired: bool,
        other_window: bool,
        selected: Option<usize>,
    ) -> Prompt {
        let mut edit = emacs::prompt::PromptEdit::with_input(
            DiredPromptKind::FindFile {
                dired,
                other_window,
            },
            input,
        );
        edit.cursor = cursor;
        edit.selected = selected;
        Some(edit)
    }

    fn rename_prompt(input: String, cursor: usize, selected: Option<usize>, copy: bool) -> Prompt {
        let mut edit =
            emacs::prompt::PromptEdit::with_input(DiredPromptKind::Rename { copy }, input);
        edit.cursor = cursor;
        edit.selected = selected;
        Some(edit)
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "diredrs-app-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn boot_has_a_scratch_buffer() {
        let app = App::new(Config::default());
        assert!(app.buffers.iter().any(|b| b.kind == Kind::Scratch));
    }

    #[test]
    fn c_x_2_and_3_split_the_active_window() {
        let mut app = App::new(Config::default());
        let active = app.active_window_id();
        let current = app.current;
        assert_eq!(app.windows.len(), 1);

        ctrl_x(&mut app, '2');
        assert_eq!(app.windows.len(), 2);
        assert_eq!(app.active_window_id(), active);
        assert_eq!(app.current, current);
        assert!(app.windows.iter().all(|w| w.buffer == current));

        ctrl_x(&mut app, '3');
        assert_eq!(app.windows.len(), 3);
        assert_eq!(app.active_window_id(), active);
        let ids = app.windows.ids();
        assert_eq!(ids.len(), 3);
        assert_eq!(ids[0], active);
        assert!(app.windows.iter().all(|w| w.buffer == current));
    }

    #[test]
    fn dragging_the_vertical_divider_resizes_windows() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut app = App::new(Config::default());
        ctrl_x(&mut app, '3');
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();

        let first = app.windows.ids()[0];
        let width = |app: &App, id| {
            app.windows
                .areas()
                .iter()
                .find(|(window, _)| *window == id)
                .unwrap()
                .1
                .width
        };
        let before = width(&app, first);
        let divider = app
            .windows
            .dividers()
            .iter()
            .find(|d| d.axis == SplitAxis::Right)
            .cloned()
            .unwrap();
        mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            divider.rect.x,
            divider.rect.y,
        );
        mouse(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            divider.rect.x + 5,
            divider.rect.y,
        );
        mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            divider.rect.x + 5,
            divider.rect.y,
        );
        terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        assert_eq!(width(&app, first), before + 5);

        // Dragging past the left edge clamps the first pane to one column.
        let divider = app
            .windows
            .dividers()
            .iter()
            .find(|d| d.axis == SplitAxis::Right)
            .cloned()
            .unwrap();
        mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            divider.rect.x,
            divider.rect.y,
        );
        mouse(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            0,
            divider.rect.y,
        );
        mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            0,
            divider.rect.y,
        );
        terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        assert_eq!(width(&app, first), 1);
    }

    #[test]
    fn dragging_the_upper_mode_line_resizes_stacked_windows() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut app = App::new(Config::default());
        ctrl_x(&mut app, '2');
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();

        let first = app.windows.ids()[0];
        let height = |app: &App, id| {
            app.windows
                .areas()
                .iter()
                .find(|(window, _)| *window == id)
                .unwrap()
                .1
                .height
        };
        let before = height(&app, first);
        let divider = app
            .windows
            .dividers()
            .iter()
            .find(|d| d.axis == SplitAxis::Below)
            .cloned()
            .unwrap();
        assert_eq!(divider.rect.height, 1);
        mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            divider.rect.x,
            divider.rect.y,
        );
        mouse(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            divider.rect.x,
            divider.rect.y + 3,
        );
        mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            divider.rect.x,
            divider.rect.y + 3,
        );
        terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        assert_eq!(height(&app, first), before + 3);

        // Dragging to the top clamps the upper pane to one content row.
        let divider = app
            .windows
            .dividers()
            .iter()
            .find(|d| d.axis == SplitAxis::Below)
            .cloned()
            .unwrap();
        mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            divider.rect.x,
            divider.rect.y,
        );
        mouse(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            divider.rect.x,
            0,
        );
        mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            divider.rect.x,
            0,
        );
        terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        assert_eq!(height(&app, first), 1);
    }

    #[test]
    fn dragging_outside_a_divider_does_not_resize_windows() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut app = App::new(Config::default());
        ctrl_x(&mut app, '3');
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        let before = app.windows.areas().to_vec();

        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), 0, 0);
        mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), 20, 10);
        mouse(&mut app, MouseEventKind::Up(MouseButton::Left), 20, 10);
        terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        assert_eq!(app.windows.areas(), before);
    }

    #[test]
    fn c_x_0_deletes_the_active_window_and_c_x_1_keeps_it() {
        let mut app = App::new(Config::default());
        ctrl_x(&mut app, '2');
        ctrl_x(&mut app, '3');
        let before = app.windows.ids();
        assert_eq!(before.len(), 3);

        ctrl_x(&mut app, '0');
        assert_eq!(app.windows.len(), 2);
        assert_eq!(app.active_window_id(), before[1]);
        assert_eq!(app.windows.ids(), vec![before[1], before[2]]);
        assert_eq!(
            app.current,
            app.window(app.active_window_id()).unwrap().buffer
        );

        let active = app.active_window_id();
        let current = app.current;
        ctrl_x(&mut app, '1');
        assert_eq!(app.windows.len(), 1);
        assert_eq!(app.active_window_id(), active);
        assert_eq!(app.current, current);
        assert_eq!(app.windows.ids(), vec![active]);

        app.message = None;
        ctrl_x(&mut app, '0');
        assert_eq!(app.windows.len(), 1);
        assert_eq!(app.message.as_deref(), Some("Only one window"));
    }

    #[test]
    fn c_x_o_preserves_independent_views() {
        let mut app = App::new(Config::default());
        let scratch = app
            .buffers
            .iter()
            .position(|b| b.kind == Kind::Scratch)
            .unwrap();
        app.switch_to(scratch);
        let first = app.active_window_id();

        ctrl_x(&mut app, '2');
        ctrl(&mut app, 'n');
        let first_point = app.current().buffer.point();
        assert_eq!(first_point.row, 1);

        ctrl_x(&mut app, 'o');
        assert_ne!(app.active_window_id(), first);
        assert_eq!(app.current().buffer.point(), Pos::new(0, 0));

        ctrl(&mut app, 'n');
        ctrl(&mut app, 'n');
        let second_point = app.current().buffer.point();
        assert_eq!(second_point.row, 2);

        ctrl_x(&mut app, 'o');
        assert_eq!(app.active_window_id(), first);
        assert_eq!(app.current().buffer.point(), first_point);
        ctrl_x(&mut app, 'o');
        assert_eq!(app.current().buffer.point(), second_point);
    }

    #[test]
    fn m_g_moves_focus_directionally() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut app = App::new(Config::default());
        let mut terminal = Terminal::new(TestBackend::new(40, 12)).unwrap();
        ctrl_x(&mut app, '2');
        ctrl_x(&mut app, '3');
        terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();

        let ids = app.windows.ids();
        let left = ids[0];
        let right = ids[1];
        let bottom = ids[2];
        assert_eq!(app.active_window_id(), left);

        alt(&mut app, 'g');
        alt(&mut app, 'f');
        assert_eq!(app.active_window_id(), right);

        alt(&mut app, 'g');
        alt(&mut app, 'b');
        assert_eq!(app.active_window_id(), left);

        alt(&mut app, 'g');
        alt(&mut app, 'n');
        assert_eq!(app.active_window_id(), bottom);

        alt(&mut app, 'g');
        alt(&mut app, 'p');
        assert_eq!(app.active_window_id(), left);
    }

    #[test]
    fn m_g_numbers_jump_and_follow_tree_order() {
        let mut app = App::new(Config::default());
        ctrl_x(&mut app, '2');
        ctrl_x(&mut app, '3');
        let ids = app.windows.ids();
        assert_eq!(app.window_number(ids[0]), Some(1));
        assert_eq!(app.window_number(ids[1]), Some(2));
        assert_eq!(app.window_number(ids[2]), Some(3));

        alt(&mut app, 'g');
        press(&mut app, '2');
        assert_eq!(app.active_window_id(), ids[1]);

        alt(&mut app, 'g');
        press(&mut app, '0');
        assert_eq!(app.active_window_id(), ids[1]);
        assert_eq!(app.message.as_deref(), Some("No window 0"));

        ctrl_x(&mut app, '0');
        let after = app.windows.ids();
        assert_eq!(after, vec![ids[0], ids[2]]);
        assert_eq!(app.window_number(after[0]), Some(1));
        assert_eq!(app.window_number(after[1]), Some(2));

        alt(&mut app, 'g');
        press(&mut app, '1');
        assert_eq!(app.active_window_id(), after[0]);
    }

    #[test]
    fn waiting_after_m_g_shows_numbers_until_the_next_key() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut app = App::new(Config::default());
        ctrl_x(&mut app, '2');
        alt(&mut app, 'g');
        assert!(!app.show_window_numbers());

        let delay = Duration::from_millis(app.config.ui.window_number_delay_ms);
        assert_eq!(delay, Duration::from_millis(250));
        app.echo_pending_prefix(Instant::now() + Duration::from_millis(100));
        assert!(!app.show_window_numbers());
        app.echo_pending_prefix(Instant::now() + delay);
        assert!(app.show_window_numbers());

        let mut terminal = Terminal::new(TestBackend::new(40, 12)).unwrap();
        terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        let buffer = terminal.backend().buffer();
        let blocks = (0..12u16)
            .flat_map(|y| (0..40u16).map(move |x| (x, y)))
            .filter(|(x, y)| buffer[(*x, *y)].symbol() == "█")
            .count();
        assert!(blocks > 0);

        app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL));
        assert!(!app.show_window_numbers());
    }

    #[test]
    fn m_g_overlay_delay_is_configurable() {
        let mut config = Config::default();
        config.ui.window_number_delay_ms = 600;
        let mut app = App::new(config);
        alt(&mut app, 'g');
        app.echo_pending_prefix(Instant::now() + Duration::from_millis(500));
        assert!(!app.show_window_numbers());
        app.echo_pending_prefix(Instant::now() + Duration::from_millis(600));
        assert!(app.show_window_numbers());
    }

    #[test]
    fn c_x_4_b_splits_when_needed_and_switches_the_other_window() {
        let dir = temp_dir("other-buffer");
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        let dired = app.active_window_id();
        let dired_buffer = app.current;

        ctrl_x(&mut app, '4');
        press(&mut app, 'b');
        assert!(matches!(
            app.prompt.as_ref().map(|edit| &edit.kind),
            Some(DiredPromptKind::SwitchBuffer { other_window: true })
        ));
        assert!(app
            .prompt_view()
            .unwrap()
            .0
            .starts_with("Switch to buffer in other window"));
        if let Some(edit) = app.prompt.as_mut() {
            edit.set_input("*scratch*");
            edit.selected = Some(0);
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(app.windows.len(), 2);
        assert_ne!(app.active_window_id(), dired);
        assert_eq!(app.current().kind, Kind::Scratch);
        assert_eq!(app.window(dired).unwrap().buffer, dired_buffer);
        let other = app.window(app.active_window_id()).unwrap();
        assert_eq!(other.buffer, app.current);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn c_x_4_b_splits_wide_windows_side_by_side() {
        let dir = temp_dir("other-buffer-wide");
        let mut app = App::new(Config::default());
        app.prepare_active_view(100, 20);
        app.open_dired(dir.clone());

        switch_to_scratch_in_other_window(&mut app);

        assert_eq!(app.windows.len(), 2);
        assert_eq!(only_split_axis(&app), SplitAxis::Right);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn c_x_4_b_stacks_tall_windows() {
        let dir = temp_dir("other-buffer-tall");
        let mut app = App::new(Config::default());
        app.prepare_active_view(30, 40);
        app.open_dired(dir.clone());

        switch_to_scratch_in_other_window(&mut app);

        assert_eq!(app.windows.len(), 2);
        assert_eq!(only_split_axis(&app), SplitAxis::Below);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn c_x_4_b_uses_the_next_window_when_already_split() {
        let dir = temp_dir("other-existing");
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        ctrl_x(&mut app, '2');
        let first = app.active_window_id();
        let other = app.next_window_id().unwrap();
        let dired = app.current;

        ctrl_x(&mut app, '4');
        press(&mut app, 'b');
        if let Some(edit) = app.prompt.as_mut() {
            edit.set_input("*scratch*");
            edit.selected = Some(0);
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(app.windows.len(), 2);
        assert_eq!(app.active_window_id(), other);
        assert_eq!(app.current().kind, Kind::Scratch);
        assert_eq!(app.window(first).unwrap().buffer, dired);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn c_x_4_d_opens_dired_in_the_other_window() {
        let dir = temp_dir("dired-other-window");
        std::fs::write(dir.join("x"), b"x").unwrap();
        let mut app = App::new(Config::default());
        app.prepare_active_view(100, 20);
        let first = app.active_window_id();
        let first_buffer = app.current;

        ctrl_x(&mut app, '4');
        press(&mut app, 'd');
        assert!(matches!(
            app.prompt.as_ref().map(|edit| &edit.kind),
            Some(DiredPromptKind::FindFile {
                dired: true,
                other_window: true
            })
        ));
        assert!(app
            .prompt_view()
            .unwrap()
            .0
            .starts_with("Dired (directory): "));
        if let Some(edit) = app.prompt.as_mut() {
            edit.input = String::new();
            edit.cursor = 0;
        }
        type_into_prompt(&mut app, &dir.display().to_string());
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(app.windows.len(), 2);
        assert_eq!(only_split_axis(&app), SplitAxis::Right);
        assert_ne!(app.active_window_id(), first);
        assert_eq!(app.current().kind, Kind::Dired);
        assert_eq!(app.current().name, dir.display().to_string());
        assert_eq!(app.window(first).unwrap().buffer, first_buffer);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn c_x_4_f_opens_a_file_in_the_other_window() {
        let dir = temp_dir("file-other-window");
        let file = dir.join("hello.txt");
        std::fs::write(&file, b"hello\n").unwrap();
        let mut app = App::new(Config::default());
        app.prepare_active_view(100, 20);
        let first = app.active_window_id();
        let first_buffer = app.current;

        ctrl_x(&mut app, '4');
        press(&mut app, 'f');
        assert!(matches!(
            app.prompt.as_ref().map(|edit| &edit.kind),
            Some(DiredPromptKind::FindFile {
                dired: false,
                other_window: true
            })
        ));
        assert!(app.prompt_view().unwrap().0.starts_with("Find file: "));
        if let Some(edit) = app.prompt.as_mut() {
            edit.input = String::new();
            edit.cursor = 0;
        }
        type_into_prompt(&mut app, &file.display().to_string());
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(app.windows.len(), 2);
        assert_eq!(only_split_axis(&app), SplitAxis::Right);
        assert_ne!(app.active_window_id(), first);
        assert_eq!(app.current().kind, Kind::File);
        assert_eq!(app.current().name, file.display().to_string());
        assert_eq!(app.window(first).unwrap().buffer, first_buffer);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn split_windows_render_both_mode_lines() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let dir = temp_dir("split-render");
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        let mut app = App::new(Config::default());
        let mut terminal = Terminal::new(TestBackend::new(40, 12)).unwrap();
        app.open_dired(dir.clone());

        ctrl_x(&mut app, '3');
        ctrl_x(&mut app, '4');
        press(&mut app, 'b');
        if let Some(edit) = app.prompt.as_mut() {
            edit.set_input("*scratch*");
            edit.selected = Some(0);
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();

        let buffer = terminal.backend().buffer();
        let row = |y: u16| {
            (0..40u16)
                .map(|x| buffer[(x, y)].symbol().to_string())
                .collect::<String>()
        };
        let border = (0..40u16)
            .find(|x| buffer[(*x, 0)].symbol() == "│")
            .expect("missing vertical border");
        for y in 0..11u16 {
            assert_eq!(buffer[(border, y)].symbol(), "│", "divider gap at row {y}");
        }

        let mode_line = row(10);
        assert!(mode_line.contains("*scratch*"), "{mode_line}");
        assert!(mode_line.contains(" 1 "), "{mode_line}");
        assert!(mode_line.contains(" 2 "), "{mode_line}");
        let reversed = (0..40u16)
            .filter(|x| {
                buffer[(*x, 10)]
                    .modifier
                    .contains(ratatui::style::Modifier::REVERSED)
            })
            .count();
        assert_eq!(reversed, 39, "{mode_line}");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn killing_a_buffer_repairs_every_window() {
        let dir = temp_dir("kill-window");
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        let dired = app.current;

        ctrl_x(&mut app, '4');
        press(&mut app, 'b');
        if let Some(edit) = app.prompt.as_mut() {
            edit.set_input("*scratch*");
            edit.selected = Some(0);
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.current().kind, Kind::Scratch);

        app.kill_buffer(dired);
        assert_eq!(app.windows.len(), 2);
        assert!(app.windows.iter().all(|w| w.buffer < app.buffers.len()));
        assert!(!app
            .windows
            .iter()
            .any(|w| app.buffers[w.buffer].name == dir.display().to_string()));
        assert_eq!(
            app.current,
            app.window(app.active_window_id()).unwrap().buffer
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn killing_the_current_buffer_returns_to_the_previous_buffer() {
        let dir = temp_dir("kill-previous");
        let file = dir.join("file.txt");
        std::fs::write(&file, b"x").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        let dired = app.current;
        app.open_file(file);
        assert_eq!(app.current().kind, Kind::File);

        // Create *Messages* after the file without switching away. A
        // vector-order fallback would pick it instead of the previous buffer.
        ctrl_h(&mut app, 'e');
        assert_eq!(app.current().kind, Kind::File);

        ctrl_x(&mut app, 'k');
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(app.current, dired);
        assert_eq!(app.current().kind, Kind::Dired);
        assert!(app.windows.iter().all(|w| w.buffer < app.buffers.len()));
        assert_eq!(
            app.current,
            app.window(app.active_window_id()).unwrap().buffer
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn killing_a_buffer_returns_each_window_to_its_own_previous_buffer() {
        let dir = temp_dir("kill-per-window");
        let file = dir.join("shared.txt");
        std::fs::write(&file, b"x").unwrap();
        let mut app = App::new(Config::default());
        app.prepare_active_view(100, 20);
        app.open_dired(dir.clone());
        let dired_name = app.current().name.clone();
        let dired_window = app.active_window_id();

        // Window B: Dired -> *scratch*.
        switch_to_scratch_in_other_window(&mut app);
        let scratch_window = app.active_window_id();
        assert_eq!(app.current().kind, Kind::Scratch);

        // Window A: Dired -> the file.
        app.select_window(dired_window);
        app.open_file(file);
        let file = app.current;
        assert_eq!(app.window(dired_window).unwrap().buffer, file);

        // Window B: *scratch* -> the same file.
        app.select_window(scratch_window);
        app.switch_to(file);
        assert_eq!(app.window(scratch_window).unwrap().buffer, file);
        assert_eq!(app.window(dired_window).unwrap().buffer, file);

        app.kill_buffer(file);

        assert_eq!(
            app.buffers[app.window(dired_window).unwrap().buffer].name,
            dired_name
        );
        assert_eq!(
            app.buffers[app.window(scratch_window).unwrap().buffer].kind,
            Kind::Scratch
        );
        assert_eq!(
            app.current,
            app.window(app.active_window_id()).unwrap().buffer
        );
        assert_eq!(app.current().kind, Kind::Scratch);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn killing_a_buffer_restores_the_windows_saved_view() {
        let dir = temp_dir("kill-view");
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        let mut app = App::new(Config::default());
        app.prepare_active_view(80, 20);
        app.open_dired(dir.clone());
        let first = app
            .current()
            .dired
            .as_ref()
            .unwrap()
            .first_file_row()
            .unwrap();
        app.current_mut().buffer.set_point(Pos::new(first + 1, 0));
        let saved = app.current().buffer.point();

        app.open_file(b);
        ctrl_x(&mut app, 'k');
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(app.current().kind, Kind::Dired);
        assert_eq!(app.current().buffer.point(), saved);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn keyboard_macros_record_replay_and_repeat() {
        let mut app = App::new(Config::default());
        focus_scratch(&mut app);
        let before = app.current().buffer.line_text(0).len();

        ctrl_x(&mut app, '(');
        type_text(&mut app, "ab");
        ctrl_x(&mut app, ')');
        assert_eq!(app.current().buffer.line_text(0).len(), before + 2);

        ctrl_x(&mut app, 'e');
        assert_eq!(app.current().buffer.line_text(0).len(), before + 4);
        press(&mut app, 'e');
        press(&mut app, 'e');
        assert_eq!(app.current().buffer.line_text(0).len(), before + 8);
    }

    #[test]
    fn keyboard_macro_honors_a_numeric_argument() {
        let mut app = App::new(Config::default());
        focus_scratch(&mut app);

        ctrl_x(&mut app, '(');
        press(&mut app, 'x');
        ctrl_x(&mut app, ')');
        let before = app.current().buffer.line_text(0).len();

        ctrl(&mut app, 'u');
        press(&mut app, '3');
        ctrl_x(&mut app, 'e');
        assert_eq!(app.current().buffer.line_text(0).len(), before + 3);
    }

    #[test]
    fn c_x_e_ends_and_calls_an_in_progress_definition() {
        let mut app = App::new(Config::default());
        focus_scratch(&mut app);
        let before = app.current().buffer.line_text(0).len();

        ctrl_x(&mut app, '(');
        press(&mut app, 'z');
        ctrl_x(&mut app, 'e');

        assert_eq!(app.current().buffer.line_text(0).len(), before + 2);
        assert!(!app.kmacro.is_recording());
    }

    #[test]
    fn c_g_aborts_the_definition_and_restores_the_previous_macro() {
        let mut app = App::new(Config::default());
        focus_scratch(&mut app);

        ctrl_x(&mut app, '(');
        press(&mut app, 'a');
        ctrl_x(&mut app, ')');

        ctrl_x(&mut app, '(');
        press(&mut app, 'b');
        ctrl(&mut app, 'g');
        assert!(!app.kmacro.is_recording());

        ctrl_x(&mut app, 'e');
        press(&mut app, 'e');
        assert!(app.current().buffer.line_text(0).starts_with("abaa"));
    }

    #[test]
    fn quoted_c_g_does_not_abort_recording() {
        let mut app = App::new(Config::default());
        focus_scratch(&mut app);
        ctrl_x(&mut app, '(');
        ctrl(&mut app, 'q');
        ctrl(&mut app, 'g');
        assert!(app.kmacro.is_recording());
    }

    #[test]
    fn keyboard_macro_repeats_in_dired_without_visiting() {
        let dir = temp_dir("kmacro-dired");
        for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        let first = app
            .current()
            .dired
            .as_ref()
            .unwrap()
            .first_file_row()
            .unwrap();
        assert_eq!(app.current().buffer.point().row, first);

        ctrl_x(&mut app, '(');
        press(&mut app, 'n');
        ctrl_x(&mut app, ')');
        // The `n` moved once while it was being recorded.
        assert_eq!(app.current().buffer.point().row, first + 1);

        ctrl_x(&mut app, 'e');
        assert_eq!(app.current().buffer.point().row, first + 2);

        // `e` repeats the macro rather than visiting the file at point.
        press(&mut app, 'e');
        assert_eq!(app.current().buffer.point().row, first + 3);
        assert_eq!(app.current().kind, Kind::Dired);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn dired_navigation_and_quit() {
        let dir = temp_dir("nav");
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        std::fs::write(dir.join("b.txt"), b"b").unwrap();

        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        assert_eq!(app.current().kind, Kind::Dired);
        let first = app
            .current()
            .dired
            .as_ref()
            .unwrap()
            .first_file_row()
            .unwrap();
        assert_eq!(app.current().buffer.point().row, first);

        press(&mut app, 'n');
        assert_eq!(app.current().buffer.point().row, first + 1);
        press(&mut app, 'p');
        assert_eq!(app.current().buffer.point().row, first);

        // `q` kills the Dired buffer.
        let name = app.current().name.clone();
        press(&mut app, 'q');
        assert!(app.find_buffer(&name).is_none());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn dired_ret_visits_directory() {
        let dir = temp_dir("visit");
        std::fs::create_dir(dir.join("sub")).unwrap();

        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        // Point is on the single entry (the subdirectory); RET opens it.
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.current().name, dir.join("sub").display().to_string());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn dired_ret_on_dotdot_opens_the_parent() {
        let dir = temp_dir("parent-entry");
        let child = dir.join("child");
        std::fs::create_dir(&child).unwrap();
        std::fs::write(child.join("note.txt"), b"x").unwrap();

        let mut app = App::new(Config::default());
        app.open_dired(child.clone());
        let d = app.current().dired.as_ref().unwrap();
        assert_eq!(d.parent_path(), Some(dir.as_path()));
        assert!(app.current().buffer.line(1).text().contains(".."));

        // Point starts on note.txt; `p` moves onto `..`, RET visits the parent.
        press(&mut app, 'p');
        assert_eq!(app.current().buffer.point().row, 1);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.current().name, dir.display().to_string());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn opens_text_file_read_only() {
        let dir = temp_dir("file");
        let path = dir.join("note.txt");
        std::fs::write(&path, b"hello\nworld\n").unwrap();

        let mut app = App::new(Config::default());
        app.open_file(path.clone());
        assert_eq!(app.current().kind, Kind::File);
        assert!(!app.current().buffer.editable());
        assert_eq!(app.current().buffer.line(0).text(), "hello");
        assert_eq!(app.current().buffer.len(), 2);

        // Editing a file view is refused.
        let before = app.current().buffer.line(0).text();
        press(&mut app, 'x');
        assert_eq!(app.current().buffer.line(0).text(), before);
        assert_eq!(app.message.as_deref(), Some("Text is read-only"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn opens_binary_file_in_hexl() {
        let dir = temp_dir("hex");
        let path = dir.join("data.bin");
        std::fs::write(&path, [0x00u8, 0x01, 0x02, 0xff]).unwrap();

        let mut app = App::new(Config::default());
        app.open_file(path.clone());
        assert_eq!(app.current().kind, Kind::Hexl);
        assert!(!app.current().buffer.editable());
        assert!(app
            .current()
            .buffer
            .line(0)
            .text()
            .starts_with("00000000: 0001 02ff"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn opens_image_in_image_mode_when_enabled() {
        let dir = temp_dir("image-mode");
        let path = dir.join("photo.PNG");
        std::fs::write(&path, b"\x89PNG\r\n\x1a\n").unwrap();

        let mut app = App::new(Config::default());
        app.enable_image_mode();
        app.open_file(path.clone());

        assert_eq!(app.current().kind, Kind::Image);
        assert_eq!(app.mode_line_mode(), "Image");
        assert!(!app.current().buffer.editable());
        assert_eq!(app.current().buffer.line(0).text(), "");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn opens_image_in_hexl_without_image_mode() {
        let dir = temp_dir("image-tui");
        let path = dir.join("photo.png");
        std::fs::write(&path, [0x89, 0x50, 0x4e, 0x47, 0x00, 0xff]).unwrap();

        let mut app = App::new(Config::default());
        app.open_file(path.clone());

        assert_eq!(app.current().kind, Kind::Hexl);
        assert!(app.current().buffer.line(0).text().starts_with("00000000:"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn c_c_c_toggles_image_and_hexl() {
        let dir = temp_dir("image-toggle");
        let path = dir.join("photo.png");
        std::fs::write(&path, [0x89, 0x50, 0x4e, 0x47, 0x00, 0xff]).unwrap();

        let mut app = App::new(Config::default());
        app.enable_image_mode();
        app.open_file(path.clone());
        assert_eq!(app.current().kind, Kind::Image);

        ctrl(&mut app, 'c');
        ctrl(&mut app, 'c');
        assert_eq!(app.current().kind, Kind::Hexl);
        assert_eq!(app.mode_line_mode(), "Hexl");
        assert!(app.current().hexl_width.is_some());
        assert!(app.current().buffer.line(0).text().starts_with("00000000:"));

        ctrl(&mut app, 'c');
        ctrl(&mut app, 'c');
        assert_eq!(app.current().kind, Kind::Image);
        assert_eq!(app.mode_line_mode(), "Image");
        assert!(app.current().hexl_width.is_none());
        assert_eq!(app.current().buffer.line(0).text(), "");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn c_c_c_does_not_toggle_non_image_hexl() {
        let dir = temp_dir("hexl-toggle-noop");
        let path = dir.join("data.bin");
        std::fs::write(&path, [0u8, 1, 2, 3]).unwrap();

        let mut app = App::new(Config::default());
        app.enable_image_mode();
        app.open_file(path.clone());
        assert_eq!(app.current().kind, Kind::Hexl);

        ctrl(&mut app, 'c');
        ctrl(&mut app, 'c');
        assert_eq!(app.current().kind, Kind::Hexl);
        assert_eq!(app.message.as_deref(), Some("C-c C-c is undefined"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn c_c_c_explains_that_images_need_the_gui() {
        let dir = temp_dir("image-tui-toggle");
        let path = dir.join("photo.png");
        std::fs::write(&path, [0x89, 0x50, 0x4e, 0x47, 0x00, 0xff]).unwrap();

        let mut app = App::new(Config::default());
        app.open_file(path.clone());
        assert_eq!(app.current().kind, Kind::Hexl);

        ctrl(&mut app, 'c');
        ctrl(&mut app, 'c');
        assert_eq!(app.current().kind, Kind::Hexl);
        assert_eq!(
            app.message.as_deref(),
            Some("Image display requires diredrs-gui")
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn image_buffers_report_window_panes() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let dir = temp_dir("image-pane");
        let path = dir.join("photo.png");
        std::fs::write(&path, b"\x89PNG\r\n\x1a\n").unwrap();

        let mut app = App::new(Config::default());
        app.enable_image_mode();
        app.open_file(path.clone());
        let mut terminal = Terminal::new(TestBackend::new(40, 12)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();

        assert_eq!(app.image_panes().len(), 1);
        assert_eq!(app.image_panes()[0].buffer, app.current);
        assert_eq!(app.image_panes()[0].area.width, 40);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn hex_view_links_hex_and_ascii() {
        let dir = temp_dir("hexlink");
        let path = dir.join("data.bin");
        std::fs::write(&path, [0u8, 1, 2, 3, 0xff]).unwrap();

        let mut app = App::new(Config::default());
        app.open_file(path.clone());
        assert_eq!(app.current().kind, Kind::Hexl);

        let w = app.current().hexl_width.unwrap();
        let hex_start = w + 2;
        let ascii_start = w + 43;

        // Point on byte 1's hex digit -> that hex pair and its ASCII char.
        app.current_mut()
            .buffer
            .set_point(Pos::new(0, hex_start + 2));
        let hl = app.hexl_highlights();
        assert!(hl.contains(&(Pos::new(0, hex_start + 2), 2)));
        assert!(hl.contains(&(Pos::new(0, ascii_start + 1), 1)));

        // Point on ASCII char 3 -> its hex pair and the ASCII char.
        app.current_mut()
            .buffer
            .set_point(Pos::new(0, ascii_start + 3));
        let hl = app.hexl_highlights();
        assert!(hl.contains(&(Pos::new(0, hex_start + 7), 2)));
        assert!(hl.contains(&(Pos::new(0, ascii_start + 3), 1)));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn marks_flags_and_deletes() {
        let dir = temp_dir("marks");
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        std::fs::write(dir.join("b.txt"), b"b").unwrap();

        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        // Mark the first entry; the row shows `*` and point advances.
        press(&mut app, 'm');
        let row0 = app.current().dired.as_ref().unwrap().row_of(0);
        assert_eq!(
            app.current().dired.as_ref().unwrap().entries[0].mark,
            Mark::Marked
        );
        assert!(app.current().buffer.line(row0).text().starts_with("* "));

        // Flag the second entry, then delete flagged files. The confirmation
        // is a `yes-or-no-p`: type the answer, then RET.
        press(&mut app, 'd');
        assert_eq!(
            app.current().dired.as_ref().unwrap().entries[1].mark,
            Mark::Flagged
        );
        press(&mut app, 'x');
        assert!(matches!(
            app.prompt.as_ref().map(|edit| &edit.kind),
            Some(DiredPromptKind::Confirm { .. })
        ));
        type_into_prompt(&mut app, "yes");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        assert!(!dir.join("b.txt").exists());
        let d = app.current().dired.as_ref().unwrap();
        assert_eq!(d.entries.len(), 1);
        assert_eq!(d.entries[0].name, "a.txt");
        // The mark on a.txt survives the revert.
        assert_eq!(d.entries[0].mark, Mark::Marked);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn d_and_x_delete_only_their_own_marks() {
        let dir = temp_dir("mixed-marks");
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        std::fs::write(dir.join("b.txt"), b"b").unwrap();
        std::fs::write(dir.join("c.txt"), b"c").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        press(&mut app, 'm'); // * a.txt
        press(&mut app, 'd'); // D b.txt
        press(&mut app, 'D');
        type_into_prompt(&mut app, "yes");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        // `D` removed only the `*` mark; the flagged file remains flagged.
        assert!(!dir.join("a.txt").exists());
        assert!(dir.join("b.txt").exists());
        assert!(dir.join("c.txt").exists());
        let marks: Vec<(String, Mark)> = app
            .current()
            .dired
            .as_ref()
            .unwrap()
            .entries
            .iter()
            .map(|e| (e.name.clone(), e.mark))
            .collect();
        assert_eq!(
            marks,
            [
                ("b.txt".to_string(), Mark::Flagged),
                ("c.txt".to_string(), Mark::None)
            ]
        );

        // `x` then removes only the flagged file.
        press(&mut app, 'x');
        type_into_prompt(&mut app, "yes");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(!dir.join("b.txt").exists());
        assert!(dir.join("c.txt").exists());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn d_without_marks_deletes_the_file_at_point() {
        let dir = temp_dir("delete-current");
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        std::fs::write(dir.join("b.txt"), b"b").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        // No marks: `D` asks about the current file by name.
        press(&mut app, 'D');
        assert!(matches!(
            app.prompt.as_ref().map(|edit| &edit.kind),
            Some(DiredPromptKind::Confirm { message, .. }) if message == "Delete a.txt (yes or no) "
        ));
        type_into_prompt(&mut app, "yes");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        assert!(!dir.join("a.txt").exists());
        assert!(dir.join("b.txt").exists());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn deleting_a_file_keeps_point_on_the_nearest_entry() {
        let dir = temp_dir("delete-point");
        for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        let idx = app.current;
        app.dired_goto_name(idx, "c.txt");

        press(&mut app, 'D');
        type_into_prompt(&mut app, "yes");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let entry = app.dired_entry_at_point().unwrap();
        assert_eq!(
            app.current().dired.as_ref().unwrap().entries[entry].name,
            "d.txt"
        );

        press(&mut app, 'D');
        type_into_prompt(&mut app, "yes");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let entry = app.dired_entry_at_point().unwrap();
        assert_eq!(
            app.current().dired.as_ref().unwrap().entries[entry].name,
            "b.txt"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn deleting_a_nonempty_directory_asks_to_recurse() {
        let dir = temp_dir("delete-recursive");
        let sub = dir.join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("nested.txt"), b"x").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        press(&mut app, 'D');
        type_into_prompt(&mut app, "yes");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(
            app.prompt.as_ref().map(|edit| &edit.kind),
            Some(DiredPromptKind::Confirm { message, .. }) if message == "Recursively delete sub? (yes, no, all, quit) "
        ));
        assert!(sub.join("nested.txt").exists());

        // Short answers are rejected with a timed message.
        type_into_prompt(&mut app, "y");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.prompt.is_none());
        assert_eq!(
            app.message.as_deref(),
            Some("Please answer 'yes' or 'no' or 'all' or 'quit'.")
        );
        assert!(sub.join("nested.txt").exists());

        // Once the message times out, the question returns.
        app.expire_confirm_flash(Instant::now() + CONFIRM_FLASH);
        assert!(matches!(
            app.prompt.as_ref().map(|edit| &edit.kind),
            Some(DiredPromptKind::Confirm { message, .. })
                if message == "Recursively delete sub? (yes, no, all, quit) "
        ));
        assert!(app.message.is_none());

        // `no` skips this directory.
        type_into_prompt(&mut app, "no");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(sub.join("nested.txt").exists());
        assert!(app.prompt.is_none());

        press(&mut app, 'D');
        type_into_prompt(&mut app, "yes");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        type_into_prompt(&mut app, "yes");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(!sub.exists());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn all_skips_the_remaining_recursive_questions() {
        let dir = temp_dir("delete-recursive-all");
        for name in ["aaa", "bbb"] {
            let sub = dir.join(name);
            std::fs::create_dir(&sub).unwrap();
            std::fs::write(sub.join("nested.txt"), b"x").unwrap();
        }
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        press(&mut app, 'd');
        press(&mut app, 'd');
        press(&mut app, 'x');
        type_into_prompt(&mut app, "yes");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(
            app.prompt.as_ref().map(|edit| &edit.kind),
            Some(DiredPromptKind::Confirm { message, .. })
                if message == "Recursively delete aaa? (yes, no, all, quit) "
        ));

        type_into_prompt(&mut app, "all");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(!dir.join("aaa").exists());
        assert!(!dir.join("bbb").exists());
        assert!(app.prompt.is_none());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn quit_stops_the_remaining_recursive_deletions() {
        let dir = temp_dir("delete-recursive-quit");
        for name in ["aaa", "bbb"] {
            let sub = dir.join(name);
            std::fs::create_dir(&sub).unwrap();
            std::fs::write(sub.join("nested.txt"), b"x").unwrap();
        }
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        press(&mut app, 'd');
        press(&mut app, 'd');
        press(&mut app, 'x');
        type_into_prompt(&mut app, "yes");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        type_into_prompt(&mut app, "quit");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(dir.join("aaa").exists());
        assert!(dir.join("bbb").exists());
        assert!(app.prompt.is_none());
        assert_eq!(app.message.as_deref(), Some("OK, canceled"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn deleting_an_empty_directory_does_not_ask_to_recurse() {
        let dir = temp_dir("delete-empty-recursive");
        let sub = dir.join("sub");
        std::fs::create_dir(&sub).unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        press(&mut app, 'D');
        type_into_prompt(&mut app, "yes");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(!sub.exists());
        assert!(app.prompt.is_none());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn delete_confirmation_needs_the_answer_then_ret() {
        let dir = temp_dir("confirm");
        std::fs::write(dir.join("a.txt"), b"x").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        press(&mut app, 'd'); // flag a.txt
        press(&mut app, 'x'); // ask

        // A bare `y` is not an accepted answer: show the choices instead.
        press(&mut app, 'y');
        assert!(dir.join("a.txt").exists());
        assert!(matches!(
            app.prompt.as_ref().map(|edit| &edit.kind),
            Some(DiredPromptKind::Confirm { .. })
        ));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(dir.join("a.txt").exists());
        assert!(app.prompt.is_none());
        assert_eq!(app.message.as_deref(), Some("Please answer 'yes' or 'no'."));

        // Typing while the message is visible returns to the prompt with the
        // first keystroke retained.
        press(&mut app, 'y');
        let edit = app.prompt.as_ref().expect("expected the confirm prompt");
        assert!(matches!(edit.kind, DiredPromptKind::Confirm { .. }));
        assert_eq!(edit.input, "y");
        assert!(app.message.is_none());
        type_into_prompt(&mut app, "es");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(!dir.join("a.txt").exists());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn canceling_delete_before_confirmation_leaves_files_untouched() {
        let dir = temp_dir("delete-cancel");
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        std::fs::write(dir.join("b.txt"), b"b").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        press(&mut app, 'd'); // flag a.txt
        press(&mut app, 'x'); // ask
        assert!(matches!(
            app.prompt.as_ref().map(|edit| &edit.kind),
            Some(DiredPromptKind::Confirm { .. })
        ));
        ctrl(&mut app, 'g');
        assert!(app.prompt.is_none());
        assert!(dir.join("a.txt").exists());
        assert!(dir.join("b.txt").exists());

        // With no marks, `D` offers the file at point; `no` cancels it.
        press(&mut app, 'D');
        assert!(matches!(
            app.prompt.as_ref().map(|edit| &edit.kind),
            Some(DiredPromptKind::Confirm { message, .. }) if message == "Delete b.txt (yes or no) "
        ));
        answer(&mut app, "no");
        assert!(dir.join("a.txt").exists());
        assert!(dir.join("b.txt").exists());
        assert!(app.prompt.is_none());
        assert_eq!(app.message.as_deref(), Some("Canceled"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn header_and_parent_rows_never_offer_delete() {
        let dir = temp_dir("delete-nonfile-rows");
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        // Point starts on a.txt; move up onto the synthetic `..` row.
        press(&mut app, 'p');
        assert_eq!(app.current().buffer.point().row, 1);
        press(&mut app, 'd');
        assert_eq!(app.message.as_deref(), Some("No file on this line"));
        press(&mut app, 'D');
        assert!(app.prompt.is_none());
        assert_eq!(app.message.as_deref(), Some("No files marked"));
        press(&mut app, 'x');
        assert!(app.prompt.is_none());
        assert_eq!(
            app.message.as_deref(),
            Some("No files flagged for deletion")
        );

        // The header line is equally untouchable.
        app.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
        assert_eq!(app.current().buffer.point().row, 0);
        press(&mut app, 'D');
        assert!(app.prompt.is_none());
        assert_eq!(app.message.as_deref(), Some("No files marked"));
        press(&mut app, 'x');
        assert!(app.prompt.is_none());
        assert_eq!(
            app.message.as_deref(),
            Some("No files flagged for deletion")
        );

        assert!(dir.join("a.txt").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn recursive_delete_handles_hidden_contents_and_preserves_siblings() {
        let dir = temp_dir("delete-recursive-tree");
        let victim = dir.join("victim");
        std::fs::create_dir_all(victim.join("nested")).unwrap();
        std::fs::create_dir_all(victim.join(".hidden-dir")).unwrap();
        std::fs::write(victim.join("nested").join("deep.txt"), b"x").unwrap();
        std::fs::write(victim.join(".hidden"), b"x").unwrap();
        std::fs::write(victim.join(".hidden-dir").join("secret.txt"), b"x").unwrap();
        let sibling_dir = dir.join("sibling-dir");
        std::fs::create_dir(&sibling_dir).unwrap();
        std::fs::write(sibling_dir.join("keep.txt"), b"x").unwrap();
        std::fs::write(dir.join("sibling.txt"), b"x").unwrap();
        let hidden_only = dir.join("hidden-only");
        std::fs::create_dir(&hidden_only).unwrap();
        std::fs::write(hidden_only.join(".secret"), b"x").unwrap();

        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        let idx = app.current;
        app.dired_goto_name(idx, "victim");
        press(&mut app, 'D');
        assert!(matches!(
            app.prompt.as_ref().map(|edit| &edit.kind),
            Some(DiredPromptKind::Confirm { message, .. }) if message == "Delete victim (yes or no) "
        ));
        answer(&mut app, "yes");
        assert!(matches!(
            app.prompt.as_ref().map(|edit| &edit.kind),
            Some(DiredPromptKind::Confirm { message, .. })
                if message == "Recursively delete victim? (yes, no, all, quit) "
        ));
        answer(&mut app, "yes");

        assert!(!victim.exists());
        assert!(dir.join("sibling.txt").exists());
        assert!(sibling_dir.join("keep.txt").exists());

        // A directory whose only contents are hidden still needs the warning.
        let idx = app.current;
        app.dired_goto_name(idx, "hidden-only");
        press(&mut app, 'D');
        answer(&mut app, "yes");
        assert!(matches!(
            app.prompt.as_ref().map(|edit| &edit.kind),
            Some(DiredPromptKind::Confirm { message, .. })
                if message == "Recursively delete hidden-only? (yes, no, all, quit) "
        ));
        assert!(hidden_only.join(".secret").exists());
        answer(&mut app, "yes");
        assert!(!hidden_only.exists());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn recursive_no_skips_only_that_directory_and_continues() {
        let dir = temp_dir("delete-recursive-no");
        for name in ["aaa", "bbb"] {
            let sub = dir.join(name);
            std::fs::create_dir(&sub).unwrap();
            std::fs::write(sub.join("nested.txt"), b"x").unwrap();
        }
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        press(&mut app, 'd');
        press(&mut app, 'd');
        press(&mut app, 'x');
        answer(&mut app, "yes");
        assert!(matches!(
            app.prompt.as_ref().map(|edit| &edit.kind),
            Some(DiredPromptKind::Confirm { message, .. })
                if message == "Recursively delete aaa? (yes, no, all, quit) "
        ));

        answer(&mut app, "no");
        assert!(dir.join("aaa").join("nested.txt").exists());
        assert!(matches!(
            app.prompt.as_ref().map(|edit| &edit.kind),
            Some(DiredPromptKind::Confirm { message, .. })
                if message == "Recursively delete bbb? (yes, no, all, quit) "
        ));

        answer(&mut app, "yes");
        assert!(dir.join("aaa").join("nested.txt").exists());
        assert!(!dir.join("bbb").exists());
        assert!(app.prompt.is_none());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn recursive_quit_keeps_prior_deletions_and_remaining_targets() {
        let dir = temp_dir("delete-recursive-partial-quit");
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        for name in ["bbb", "ccc"] {
            let sub = dir.join(name);
            std::fs::create_dir(&sub).unwrap();
            std::fs::write(sub.join("nested.txt"), b"x").unwrap();
        }
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        press(&mut app, 't'); // mark every entry
        press(&mut app, 'D');
        answer(&mut app, "yes");
        assert!(matches!(
            app.prompt.as_ref().map(|edit| &edit.kind),
            Some(DiredPromptKind::Confirm { message, .. })
                if message == "Recursively delete bbb? (yes, no, all, quit) "
        ));
        answer(&mut app, "yes");
        assert!(matches!(
            app.prompt.as_ref().map(|edit| &edit.kind),
            Some(DiredPromptKind::Confirm { message, .. })
                if message == "Recursively delete ccc? (yes, no, all, quit) "
        ));
        answer(&mut app, "quit");

        assert!(!dir.join("a.txt").exists());
        assert!(!dir.join("bbb").exists());
        assert!(dir.join("ccc").join("nested.txt").exists());
        assert!(app.prompt.is_none());
        assert_eq!(app.message.as_deref(), Some("OK, canceled"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn deleting_symlinks_removes_links_not_targets() {
        let root = temp_dir("delete-symlinks");
        let dired_dir = root.join("dired");
        let target_dir = root.join("target-dir");
        let target_file = root.join("target-file.txt");
        std::fs::create_dir(&dired_dir).unwrap();
        std::fs::create_dir(&target_dir).unwrap();
        std::fs::write(target_dir.join("keep.txt"), b"x").unwrap();
        std::fs::write(&target_file, b"x").unwrap();

        let file_link = dired_dir.join("file-link");
        let dir_link = dired_dir.join("dir-link");
        if !try_symlink(&target_file, &file_link, false)
            || !try_symlink(&target_dir, &dir_link, true)
        {
            eprintln!("skipping symlink deletion test: cannot create symlinks");
            std::fs::remove_dir_all(&root).ok();
            return;
        }

        let mut app = App::new(Config::default());
        app.open_dired(dired_dir.clone());
        press(&mut app, 't');
        press(&mut app, 'D');
        answer(&mut app, "yes");

        assert!(app.prompt.is_none());
        assert!(!file_link.exists());
        assert!(!dir_link.exists());
        assert!(target_file.exists());
        assert!(target_dir.join("keep.txt").exists());

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn recursive_delete_does_not_follow_nested_symlinks() {
        let root = temp_dir("delete-nested-symlink");
        let victim = root.join("victim");
        let outside = root.join("outside");
        std::fs::create_dir(&victim).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(victim.join("ordinary.txt"), b"x").unwrap();
        std::fs::write(outside.join("keep.txt"), b"x").unwrap();
        if !try_symlink(&outside, &victim.join("outside-link"), true) {
            eprintln!("skipping nested symlink test: cannot create symlinks");
            std::fs::remove_dir_all(&root).ok();
            return;
        }

        let mut app = App::new(Config::default());
        app.open_dired(root.clone());
        let idx = app.current;
        app.dired_goto_name(idx, "victim");
        press(&mut app, 'D');
        answer(&mut app, "yes");
        assert!(matches!(
            app.prompt.as_ref().map(|edit| &edit.kind),
            Some(DiredPromptKind::Confirm { message, .. })
                if message == "Recursively delete victim? (yes, no, all, quit) "
        ));
        answer(&mut app, "yes");

        assert!(!victim.exists());
        assert!(outside.join("keep.txt").exists());

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn delete_failure_is_reported_and_does_not_abort_the_batch() {
        let dir = temp_dir("delete-failure");
        let missing = dir.join("a-missing.txt");
        let present = dir.join("b-present.txt");
        std::fs::write(&missing, b"a").unwrap();
        std::fs::write(&present, b"b").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        press(&mut app, 'd');
        press(&mut app, 'd');
        std::fs::remove_file(&missing).unwrap();
        press(&mut app, 'x');
        answer(&mut app, "yes");

        assert!(!present.exists());
        let message = app.message.as_deref().unwrap();
        assert!(
            message.starts_with("Deleted 1; errors: a-missing.txt:"),
            "unexpected message: {message}"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn w_copies_marked_names() {
        let dir = temp_dir("copy");
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        std::fs::write(dir.join("b.txt"), b"b").unwrap();

        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        press(&mut app, 'm'); // mark a.txt
        press(&mut app, 'm'); // mark b.txt
        press(&mut app, 'w');
        assert_eq!(app.kills.ring.current().as_deref(), Some("a.txt b.txt"));
        // The copied names are echoed, like Emacs.
        assert_eq!(app.message.as_deref(), Some("a.txt b.txt"));

        // With nothing marked, the file at point is copied.
        press(&mut app, 'U'); // unmark all; point is still on b.txt
        press(&mut app, 'w');
        assert_eq!(app.kills.ring.current().as_deref(), Some("b.txt"));
        assert_eq!(app.message.as_deref(), Some("b.txt"));

        std::fs::remove_dir_all(&dir).ok();
    }

    fn type_into_prompt(app: &mut App, text: &str) {
        for c in text.chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
    }

    fn answer(app: &mut App, text: &str) {
        type_into_prompt(app, text);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    }

    fn clear_prompt_input(app: &mut App) {
        if let Some(edit) = app.prompt.as_mut() {
            edit.input.clear();
            edit.cursor = 0;
        }
    }

    fn enter_find_file(app: &mut App, path: &Path) {
        ctrl_x_ctrl(app, 'f');
        clear_prompt_input(app);
        type_into_prompt(app, &path.display().to_string());
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    }

    fn enter_dired(app: &mut App, path: &Path) {
        ctrl_x(app, 'd');
        clear_prompt_input(app);
        type_into_prompt(app, &path.display().to_string());
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    }

    #[cfg(unix)]
    fn try_symlink(target: &Path, link: &Path, _is_dir: bool) -> bool {
        std::os::unix::fs::symlink(target, link).expect("create symlink");
        true
    }

    #[cfg(windows)]
    fn try_symlink(target: &Path, link: &Path, is_dir: bool) -> bool {
        let result = if is_dir {
            std::os::windows::fs::symlink_dir(target, link)
        } else {
            std::os::windows::fs::symlink_file(target, link)
        };
        match result {
            Ok(()) => true,
            Err(err)
                if err.kind() == std::io::ErrorKind::PermissionDenied
                    || err.raw_os_error() == Some(1314) =>
            {
                false
            }
            Err(err) => panic!("cannot create symlink {}: {err}", link.display()),
        }
    }

    #[cfg(not(any(unix, windows)))]
    fn try_symlink(_target: &Path, _link: &Path, _is_dir: bool) -> bool {
        false
    }

    #[test]
    fn find_file_visits_a_path() {
        let dir = temp_dir("ff");
        let path = dir.join("hello.txt");
        std::fs::write(&path, b"hi\n").unwrap();

        let mut app = App::new(Config::default());
        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        app.handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL));
        assert!(matches!(
            app.prompt.as_ref().map(|edit| &edit.kind),
            Some(DiredPromptKind::FindFile { dired: false, .. })
        ));

        // Replace the default input with the absolute path.
        if let Some(edit) = app.prompt.as_mut() {
            edit.input = String::new();
            edit.cursor = 0;
        }
        type_into_prompt(&mut app, &path.display().to_string());
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.current().kind, Kind::File);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn find_file_prompt_navigates_file_history() {
        let dir = temp_dir("ff-history");
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();

        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        enter_find_file(&mut app, &a);
        enter_find_file(&mut app, &b);

        ctrl_x_ctrl(&mut app, 'f');
        let draft = prompt_text(&app).0;
        alt(&mut app, 'p');
        assert_eq!(prompt_text(&app).0, b.display().to_string());
        alt(&mut app, 'p');
        assert_eq!(prompt_text(&app).0, a.display().to_string());
        alt(&mut app, 'n');
        assert_eq!(prompt_text(&app).0, b.display().to_string());
        alt(&mut app, 'n');
        assert_eq!(prompt_text(&app).0, draft);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn dired_prompt_navigates_file_history() {
        let dir = temp_dir("dired-history");
        let sub = dir.join("sub");
        std::fs::create_dir(&sub).unwrap();

        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        enter_dired(&mut app, &sub);
        let scratch = app
            .buffers
            .iter()
            .position(|b| b.kind == Kind::Scratch)
            .unwrap();
        app.switch_to(scratch);

        ctrl_x(&mut app, 'd');
        let draft = prompt_text(&app).0;
        alt(&mut app, 'p');
        assert_eq!(prompt_text(&app).0, sub.display().to_string());
        alt(&mut app, 'n');
        assert_eq!(prompt_text(&app).0, draft);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn cx_d_opens_a_directory() {
        let dir = temp_dir("cxd");
        std::fs::write(dir.join("x"), b"x").unwrap();

        let mut app = App::new(Config::default());
        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
        assert!(matches!(
            app.prompt.as_ref().map(|edit| &edit.kind),
            Some(DiredPromptKind::FindFile { dired: true, .. })
        ));

        if let Some(edit) = app.prompt.as_mut() {
            edit.input = String::new();
            edit.cursor = 0;
        }
        type_into_prompt(&mut app, &dir.display().to_string());
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.current().kind, Kind::Dired);
        assert_eq!(app.current().name, dir.display().to_string());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn cx_d_defaults_to_the_current_files_directory() {
        let dir = temp_dir("cxd-file-dir");
        let file = dir.join("hello.txt");
        std::fs::write(&file, b"hi\n").unwrap();

        let mut app = App::new(Config::default());
        app.open_file(file);
        ctrl_x(&mut app, 'd');
        let edit = app.prompt.as_ref().expect("expected the find-file prompt");
        let input = &edit.input;
        assert_eq!(
            input,
            &format!("{}{}", dir.display(), std::path::MAIN_SEPARATOR)
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn cx_d_defaults_to_the_shell_output_buffers_directory() {
        let dir = temp_dir("cxd-shell-dir");
        // Use the lightweight platform shell rather than the default
        // PowerShell, whose startup would compete with the completion tests.
        #[cfg(windows)]
        let (program, command) = (
            shell::ShellProgram::Cmd,
            "echo one& echo two& echo three& echo four& echo five& echo six",
        );
        #[cfg(not(windows))]
        let (program, command) = (
            shell::ShellProgram::Unix,
            "echo one; echo two; echo three; echo four; echo five; echo six",
        );
        let mut config = Config::default();
        config.shell.program = program;
        let mut app = App::new(config);
        app.open_dired(dir.clone());
        enter_shell_command(&mut app, command);
        wait_for_shell(&mut app);
        let idx = app.find_buffer(shell::OUTPUT_BUFFER).unwrap();
        app.switch_to(idx);

        ctrl_x(&mut app, 'd');
        let edit = app.prompt.as_ref().expect("expected the find-file prompt");
        let input = &edit.input;
        assert_eq!(
            input,
            &format!("{}{}", dir.display(), std::path::MAIN_SEPARATOR)
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn select_move_clamps_at_edges() {
        assert_eq!(select_move(None, 3, 1), Some(0));
        assert_eq!(select_move(None, 3, -1), Some(2));
        assert_eq!(select_move(Some(0), 3, -1), Some(0));
        assert_eq!(select_move(Some(0), 3, 1), Some(1));
        assert_eq!(select_move(Some(2), 3, 1), Some(2));
        assert_eq!(select_move(Some(1), 0, 1), None);
    }

    #[test]
    fn visible_candidates_centers_and_clamps_the_selection() {
        let names = |n: usize| (0..n).map(|i| format!("d{i:02}")).collect::<Vec<_>>();

        let (shown, selected) = visible_candidates(names(10), usize::MAX);
        assert_eq!(shown, names(5));
        assert_eq!(selected, usize::MAX);

        let (shown, selected) = visible_candidates(names(10), 0);
        assert_eq!(shown, names(5));
        assert_eq!(selected, 0);

        let (_, selected) = visible_candidates(names(10), 2);
        assert_eq!(selected, 2);

        let (shown, selected) = visible_candidates(names(10), 5);
        assert_eq!(shown, names(10)[3..8].to_vec());
        assert_eq!(selected, 2);

        let (shown, selected) = visible_candidates(names(10), 9);
        assert_eq!(shown, names(10)[5..10].to_vec());
        assert_eq!(selected, 4);

        let (shown, selected) = visible_candidates(names(3), 1);
        assert_eq!(shown, names(3));
        assert_eq!(selected, 1);
    }

    #[test]
    fn cx_d_candidate_list_scrolls_to_keep_the_selection_visible() {
        let dir = temp_dir("cxd-scroll");
        for i in 0..10 {
            std::fs::create_dir(dir.join(format!("d{i:02}"))).unwrap();
        }

        let mut app = App::new(Config::default());
        ctrl_x(&mut app, 'd');
        if let Some(edit) = app.prompt.as_mut() {
            edit.input = directory_input(&dir);
            edit.cursor = edit.input.chars().count();
        }
        for _ in 0..8 {
            app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        }
        let separator = std::path::MAIN_SEPARATOR;
        let (_, _, candidates, selected) = app.prompt_view().unwrap();
        assert_eq!(candidates.len(), PROMPT_CANDIDATE_ROWS);
        assert_eq!(selected, 2);
        assert!(candidates[0].ends_with(&format!("d05{separator}")));
        assert!(candidates[selected].ends_with(&format!("d07{separator}")));

        for _ in 0..2 {
            app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        }
        let (_, _, candidates, selected) = app.prompt_view().unwrap();
        assert_eq!(candidates.len(), PROMPT_CANDIDATE_ROWS);
        assert_eq!(selected, 4);
        assert!(candidates[selected].ends_with(&format!("d09{separator}")));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn cx_d_arrows_select_a_directory() {
        let dir = temp_dir("cxd-nav");
        std::fs::create_dir(dir.join("aaa")).unwrap();
        std::fs::create_dir(dir.join("bbb")).unwrap();
        std::fs::write(dir.join("file.txt"), b"x").unwrap();

        let mut app = App::new(Config::default());
        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
        // Point the prompt at our directory.
        if let Some(edit) = app.prompt.as_mut() {
            edit.input = format!("{}{}", dir.display(), std::path::MAIN_SEPARATOR);
            edit.cursor = edit.input.chars().count();
        }
        // Only directories are listed (aaa, bbb); files are excluded.
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(app.current().kind, Kind::Dired);
        let opened = app.current().dired.as_ref().unwrap();
        assert_eq!(opened.dir.file_name().and_then(|n| n.to_str()), Some("bbb"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn kill_list_puts_current_first() {
        let dir = temp_dir("killorder");
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        // Open the help buffer; it becomes the current buffer.
        app.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL));
        app.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE));
        assert_eq!(app.current().name, "*Help*");
        let cands = app.kill_candidates("");
        assert_eq!(app.buffers[cands[0]].name, "*Help*");

        // `C-x k RET` with the default selection kills the current buffer.
        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        app.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.find_buffer("*Help*").is_none());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn c_h_e_shows_recent_messages_without_selecting() {
        let dir = temp_dir("messages-view");
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        let origin = app.current;

        press(&mut app, 's');
        app.capture_echo_message();
        ctrl_h(&mut app, 'e');

        let idx = app.find_buffer("*Messages*").unwrap();
        assert_eq!(app.current, origin);
        assert!(app.windows.iter().any(|window| window.buffer == idx));
        assert_eq!(app.buffers[idx].kind, Kind::Messages);
        assert!(!app.buffers[idx].buffer.editable());
        let text: String = (0..app.buffers[idx].buffer.len())
            .map(|row| app.buffers[idx].buffer.line_text(row))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Sorting by"), "{text:?}");
        assert_eq!(
            app.buffers[idx].buffer.point().row,
            app.buffers[idx].buffer.last_row()
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn messages_log_shows_multiline_shell_output() {
        let dir = temp_dir("messages-shell");
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        enter_shell_command(&mut app, five_shell_lines());
        wait_for_shell(&mut app);
        app.capture_echo_message();
        ctrl_h(&mut app, 'e');

        let idx = app.find_buffer("*Messages*").unwrap();
        let text: String = (0..app.buffers[idx].buffer.len())
            .map(|row| app.buffers[idx].buffer.line_text(row))
            .collect::<Vec<_>>()
            .join("\n");
        for word in ["one", "two", "three", "four", "five"] {
            assert!(text.contains(word), "{word} missing from {text:?}");
        }
        assert!(!text.contains("Shell command:"), "{text:?}");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn repeated_echo_messages_are_counted() {
        let mut app = App::new(Config::default());
        let scratch = app
            .buffers
            .iter()
            .position(|b| b.kind == Kind::Scratch)
            .unwrap();
        app.switch_to(scratch);
        app.current_mut().buffer.end_of_buffer();

        ctrl(&mut app, 'n');
        app.capture_echo_message();
        ctrl(&mut app, 'n');
        app.capture_echo_message();
        ctrl_h(&mut app, 'e');

        let idx = app.find_buffer("*Messages*").unwrap();
        let text: String = (0..app.buffers[idx].buffer.len())
            .map(|row| app.buffers[idx].buffer.line_text(row))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("End of buffer [2 times]"), "{text:?}");
    }

    #[test]
    fn numeric_argument_echo_waits_and_matches_emacs() {
        let mut app = App::new(Config::default());

        ctrl(&mut app, 'u');
        assert_eq!(app.message, None);
        assert!(app.prefix_echo.is_some());
        app.echo_pending_prefix(Instant::now() + PREFIX_ECHO_DELAY);
        assert_eq!(app.message.as_deref(), Some("C-u"));
        app.capture_echo_message();

        ctrl(&mut app, 'u');
        app.echo_pending_prefix(Instant::now() + PREFIX_ECHO_DELAY);
        assert_eq!(app.message.as_deref(), Some("C-u C-u"));

        ctrl(&mut app, 'u');
        app.echo_pending_prefix(Instant::now() + PREFIX_ECHO_DELAY);
        assert_eq!(app.message.as_deref(), Some("C-u C-u C-u"));

        ctrl_h(&mut app, 'e');
        let idx = app.find_buffer("*Messages*").unwrap();
        let text: String = (0..app.buffers[idx].buffer.len())
            .map(|row| app.buffers[idx].buffer.line_text(row))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!text.contains("C-u"), "{text:?}");
    }

    #[test]
    fn echoed_numeric_argument_updates_immediately() {
        let mut app = App::new(Config::default());

        ctrl(&mut app, 'u');
        app.echo_pending_prefix(Instant::now() + PREFIX_ECHO_DELAY);
        assert_eq!(app.message.as_deref(), Some("C-u"));

        press(&mut app, '3');
        assert_eq!(app.message.as_deref(), Some("C-u 3"));
        assert!(app.prefix_echo.is_none());

        press(&mut app, '4');
        assert_eq!(app.message.as_deref(), Some("C-u 34"));
        assert!(app.prefix_echo.is_none());
    }

    #[test]
    fn echoed_prefix_updates_immediately() {
        let mut app = App::new(Config::default());

        ctrl(&mut app, 'x');
        app.echo_pending_prefix(Instant::now() + PREFIX_ECHO_DELAY);
        assert_eq!(app.message.as_deref(), Some("C-x-"));

        press(&mut app, '4');
        assert_eq!(app.prefix, Prefix::CtrlX4);
        assert_eq!(app.message.as_deref(), Some("C-x 4-"));
        assert!(app.prefix_echo.is_none());
    }

    #[test]
    fn typed_numeric_arguments_echo_as_numbers() {
        let mut app = App::new(Config::default());

        ctrl(&mut app, 'u');
        press(&mut app, '3');
        app.echo_pending_prefix(Instant::now() + PREFIX_ECHO_DELAY);
        assert_eq!(app.message.as_deref(), Some("C-u 3"));

        let mut app = App::new(Config::default());
        alt(&mut app, '-');
        app.echo_pending_prefix(Instant::now() + PREFIX_ECHO_DELAY);
        assert_eq!(app.message.as_deref(), Some("C-u -"));
        press(&mut app, '2');
        app.echo_pending_prefix(Instant::now() + PREFIX_ECHO_DELAY);
        assert_eq!(app.message.as_deref(), Some("C-u -2"));
    }

    #[test]
    fn pending_prefix_hint_is_not_logged() {
        let mut app = App::new(Config::default());

        ctrl(&mut app, 'x');
        app.echo_pending_prefix(Instant::now() + Duration::from_secs(1));
        assert_eq!(app.message.as_deref(), Some("C-x-"));
        app.capture_echo_message();

        assert!(app.message_log.is_empty());
    }

    #[test]
    fn killing_messages_clears_the_log() {
        let dir = temp_dir("messages-kill");
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        app.message = Some("remember me".to_string());
        app.capture_echo_message();
        ctrl_h(&mut app, 'e');
        let idx = app.find_buffer("*Messages*").unwrap();
        app.kill_buffer(idx);
        assert!(app.message_log.is_empty());

        ctrl_h(&mut app, 'e');
        let idx = app.find_buffer("*Messages*").unwrap();
        let text: String = (0..app.buffers[idx].buffer.len())
            .map(|row| app.buffers[idx].buffer.line_text(row))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!text.contains("remember me"), "{text:?}");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn switch_list_is_recency_ordered() {
        let a = temp_dir("orderA");
        let b = temp_dir("orderB");
        let mut app = App::new(Config::default());
        app.open_dired(a.clone());
        app.open_dired(b.clone());
        app.open_dired(a.clone()); // current is a

        // Excluding the current buffer, b was visited most recently.
        let cands = app.switch_candidates("");
        assert_eq!(app.buffers[cands[0]].name, b.display().to_string());

        std::fs::remove_dir_all(&a).ok();
        std::fs::remove_dir_all(&b).ok();
    }

    #[test]
    fn c_x_b_still_opens_the_switch_prompt() {
        let mut app = App::new(Config::default());
        ctrl_x(&mut app, 'b');
        assert!(matches!(
            app.prompt.as_ref().map(|edit| &edit.kind),
            Some(DiredPromptKind::SwitchBuffer { .. })
        ));
        assert!(app.find_buffer("*Buffer List*").is_none());
    }

    #[test]
    fn c_x_c_b_opens_the_buffer_list_in_another_window() {
        let dir = temp_dir("buffer-menu-open");
        let mut app = App::new(Config::default());
        app.prepare_active_view(100, 20);
        app.open_dired(dir.clone());
        let origin = app.current;
        let active = app.active_window_id();
        let before = app.buffers.len();

        ctrl_x_ctrl(&mut app, 'b');

        assert_eq!(app.buffers.len(), before + 1);
        assert_eq!(app.current, origin);
        assert_eq!(app.active_window_id(), active);
        assert_eq!(app.windows.len(), 2);
        let menu_idx = app.find_buffer("*Buffer List*").unwrap();
        assert_eq!(app.buffers[menu_idx].kind, Kind::BufferMenu);
        assert_eq!(
            app.windows
                .iter()
                .filter(|window| window.buffer == menu_idx)
                .count(),
            1
        );

        let text: Vec<String> = (0..app.buffers[menu_idx].buffer.len())
            .map(|row| app.buffers[menu_idx].buffer.line_text(row))
            .collect();
        assert!(text[0].starts_with("C R M Buffer"));
        assert!(text.iter().any(|line| line.starts_with(". ")));
        assert!(text.iter().any(|line| line.contains("*scratch*")));
        assert!(!text.iter().any(|line| line.contains("*Buffer List*")));

        open_buffer_menu(&mut app);
        assert_eq!(app.buffers.len(), before + 1);
        assert_eq!(app.current().kind, Kind::BufferMenu);
        assert_eq!(app.windows.len(), 2);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn buffer_menu_splits_wide_windows_side_by_side() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let dir = temp_dir("buffer-menu-smart-split");
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();

        ctrl_x_ctrl(&mut app, 'b');

        assert_eq!(only_split_axis(&app), SplitAxis::Right);
        let menu = app.find_buffer("*Buffer List*").unwrap();
        terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        let width = app
            .windows
            .areas()
            .iter()
            .find(|(id, _)| {
                app.windows
                    .iter()
                    .any(|window| window.id == *id && window.buffer == menu)
            })
            .map(|(_, area)| usize::from(area.width))
            .unwrap();
        assert!(app.buffers[menu].buffer.line_text(0).chars().count() <= width);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn buffer_menu_stacks_tall_windows_below() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let dir = temp_dir("buffer-menu-smart-tall");
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        let mut terminal = Terminal::new(TestBackend::new(30, 40)).unwrap();
        terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();

        ctrl_x_ctrl(&mut app, 'b');

        assert_eq!(only_split_axis(&app), SplitAxis::Below);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn buffer_menu_fits_an_existing_side_by_side_window() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let dir = temp_dir("buffer-menu-width");
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        ctrl_x(&mut app, '3');
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();

        ctrl_x_ctrl(&mut app, 'b');
        let menu = app.find_buffer("*Buffer List*").unwrap();
        let width = app
            .windows
            .areas()
            .iter()
            .find(|(id, _)| {
                app.windows
                    .iter()
                    .any(|window| window.id == *id && window.buffer == menu)
            })
            .map(|(_, area)| usize::from(area.width))
            .unwrap();
        assert!(app.buffers[menu].buffer.line_text(0).chars().count() <= width);
        terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn buffer_menu_navigation_and_unmarking() {
        let dir = temp_dir("buffer-menu-nav");
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        open_buffer_menu(&mut app);

        let first = app.current().buffer_menu.as_ref().unwrap().entries[0]
            .name
            .clone();
        let second = app.current().buffer_menu.as_ref().unwrap().entries[1]
            .name
            .clone();
        app.current_mut().buffer.set_point(Pos::new(1, 0));
        press(&mut app, 'm');
        assert_eq!(menu_entry(&app, &first).mark, MenuMark::Display);
        assert_eq!(app.current().buffer.point().row, 2);

        app.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(app.current().buffer.point().row, 1);
        assert_eq!(menu_entry(&app, &first).mark, MenuMark::None);

        press(&mut app, 'n');
        press(&mut app, 'm');
        assert_eq!(menu_entry(&app, &second).mark, MenuMark::Display);
        app.current_mut().buffer.set_point(Pos::new(2, 0));
        press(&mut app, 'u');
        assert_eq!(menu_entry(&app, &second).mark, MenuMark::None);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn buffer_menu_marks_reverts_and_selects() {
        let dir = temp_dir("buffer-menu-select");
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        open_buffer_menu(&mut app);

        let scratch = app.find_buffer("*scratch*").unwrap();
        let scratch_name = app.buffers[scratch].name.clone();
        let row = buffer_menu_row(&app, &scratch_name);
        app.current_mut().buffer.set_point(Pos::new(row, 0));
        press(&mut app, 'm');
        assert_eq!(menu_entry(&app, &scratch_name).mark, MenuMark::Display);
        let marked_row = app.current().buffer.point().row;

        press(&mut app, 'g');
        assert_eq!(app.current().buffer.point().row, marked_row);
        assert_eq!(menu_entry(&app, &scratch_name).mark, MenuMark::Display);
        assert_eq!(app.message.as_deref(), Some("Reverted *Buffer List*"));

        press(&mut app, 'U');
        assert!(app
            .current()
            .buffer_menu
            .as_ref()
            .unwrap()
            .entries
            .iter()
            .all(|entry| entry.mark == MenuMark::None));

        app.current_mut().buffer.set_point(Pos::new(row, 0));
        press(&mut app, 'f');
        assert_eq!(app.current().kind, Kind::Scratch);
        assert_eq!(app.current().name, scratch_name);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn buffer_menu_deletes_marked_buffers_and_protects_scratch() {
        let dir = temp_dir("buffer-menu-delete");
        let victim = dir.join("victim.txt");
        std::fs::write(&victim, b"x").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        app.open_file(victim.clone());
        let victim_name = victim.display().to_string();
        open_buffer_menu(&mut app);

        let scratch = app.find_buffer("*scratch*").unwrap();
        let scratch_name = app.buffers[scratch].name.clone();
        let victim_row = buffer_menu_row(&app, &victim_name);
        app.current_mut().buffer.set_point(Pos::new(victim_row, 0));
        press(&mut app, 'd');
        let scratch_row = buffer_menu_row(&app, &scratch_name);
        app.current_mut().buffer.set_point(Pos::new(scratch_row, 0));
        press(&mut app, 'd');

        press(&mut app, 'x');

        assert!(app.find_buffer(&victim_name).is_none());
        assert!(app.find_buffer(&scratch_name).is_some());
        assert!(app.find_buffer("*Buffer List*").is_some());
        let message = app.message.as_deref().unwrap();
        assert!(message.contains("Killed 1 buffer"));
        assert!(message.contains("Cannot kill *scratch*"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn buffer_menu_v_shows_marked_buffers_and_q_quits() {
        let dir = temp_dir("buffer-menu-v");
        let file = dir.join("target.txt");
        std::fs::write(&file, b"x").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        app.open_file(file.clone());
        let target = app.current().name.clone();
        open_buffer_menu(&mut app);

        let scratch_name = app.buffers[app.find_buffer("*scratch*").unwrap()]
            .name
            .clone();
        let scratch_row = buffer_menu_row(&app, &scratch_name);
        app.current_mut().buffer.set_point(Pos::new(scratch_row, 0));
        press(&mut app, 'm');
        let target_row = buffer_menu_row(&app, &target);
        app.current_mut().buffer.set_point(Pos::new(target_row, 0));

        press(&mut app, 'v');

        assert_eq!(app.current().name, target);
        assert_eq!(app.windows.len(), 2);
        let shown: Vec<String> = app
            .windows
            .iter()
            .map(|window| app.buffers[window.buffer].name.clone())
            .collect();
        assert!(shown.contains(&target));
        assert!(shown.contains(&scratch_name));
        let menu = app.find_buffer("*Buffer List*").unwrap();
        assert!(app.buffers[menu]
            .buffer_menu
            .as_ref()
            .unwrap()
            .entries
            .iter()
            .all(|entry| entry.mark == MenuMark::None));

        open_buffer_menu(&mut app);
        press(&mut app, 'q');
        assert_eq!(app.windows.len(), 1);
        assert_eq!(app.current().name, target);
        assert!(app.find_buffer("*Buffer List*").is_some());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn dired_can_reach_the_top() {
        let dir = temp_dir("diredtop");
        for i in 0..40 {
            std::fs::write(dir.join(format!("f{i:02}.txt")), b"x").unwrap();
        }
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        // Scroll well down, then walk back up to the first file line.
        app.current_mut().buffer.set_view_top(30, 0);
        app.current_mut().buffer.set_point(Pos::new(35, 0));
        app.ensure_scroll_visible();
        for _ in 0..50 {
            press(&mut app, 'p');
        }
        app.ensure_scroll_visible();

        assert_eq!(
            app.current().buffer.scroll(),
            0,
            "view should reach the top"
        );
        assert_eq!(app.current().buffer.scroll_sub(), 0);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn dired_c_p_reaches_the_header_line() {
        let dir = temp_dir("diredcp");
        std::fs::write(dir.join("a.txt"), b"x").unwrap();
        std::fs::write(dir.join("b.txt"), b"x").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        // Point starts on the first real file line, below `..` (row 2).
        assert_eq!(app.current().buffer.point().row, 2);

        // C-p moves up through `..` to the header line (row 0), at line start.
        app.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
        assert_eq!(app.current().buffer.point().row, 1);
        app.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
        assert_eq!(app.current().buffer.point(), Pos::new(0, 0));

        // C-n comes back down onto the first file's line.
        app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL));
        app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL));
        assert_eq!(app.current().buffer.point().row, 2);
        assert_eq!(app.dired_entry_at_point(), Some(0));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ctrl_o_opens_a_line_in_scratch() {
        let mut app = App::new(Config::default());
        let scratch = app
            .buffers
            .iter()
            .position(|b| b.kind == Kind::Scratch)
            .unwrap();
        app.switch_to(scratch);
        app.current_mut().buffer = Buffer::new();
        for c in "hello".chars() {
            press(&mut app, c);
        }
        // Point is at column 5; move back to column 2, then open a line.
        for _ in 0..3 {
            app.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL));
        }
        app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));

        assert_eq!(app.current().buffer.line_text(0), "he");
        assert_eq!(app.current().buffer.line_text(1), "llo");
    }

    #[test]
    fn mode_line_shows_the_sort_key() {
        let dir = temp_dir("sortmodeline");
        std::fs::write(dir.join("a.txt"), b"x").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        assert_eq!(app.mode_line_mode(), "Dired by name");
        press(&mut app, 's');
        assert_eq!(app.mode_line_mode(), "Dired by date");
        press(&mut app, 's');
        assert_eq!(app.mode_line_mode(), "Dired by size");
        press(&mut app, 's');
        assert_eq!(app.mode_line_mode(), "Dired by name");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn angle_brackets_move_between_directory_lines() {
        let dir = temp_dir("dirline");
        std::fs::create_dir(dir.join("adir")).unwrap();
        std::fs::create_dir(dir.join("bdir")).unwrap();
        std::fs::write(dir.join("file.txt"), b"x").unwrap();

        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        let name_at_point = |app: &App| -> String {
            let i = app.dired_entry_at_point().unwrap();
            app.current().dired.as_ref().unwrap().entries[i]
                .name
                .clone()
        };
        // Sorted by name: adir, bdir, file.txt. Point starts on adir.
        assert_eq!(name_at_point(&app), "adir");
        press(&mut app, '>'); // skips file.txt, lands on bdir
        assert_eq!(name_at_point(&app), "bdir");
        press(&mut app, '>'); // no further directory line: point stays
        assert_eq!(name_at_point(&app), "bdir");
        press(&mut app, '<'); // back to adir
        assert_eq!(name_at_point(&app), "adir");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn long_lines_wrap_onto_the_next_row() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let dir = temp_dir("wrap");
        // A 30-char line in a 10-wide buffer area wraps to three rows.
        std::fs::write(dir.join("long.txt"), b"012345678901234567890123456789\n").unwrap();

        let mut app = App::new(Config::default());
        let mut terminal = Terminal::new(TestBackend::new(10, 10)).unwrap();
        app.open_file(dir.join("long.txt"));
        terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();

        let buf = terminal.backend().buffer();
        let row = |y: u16| {
            (0..10u16)
                .map(|x| buf[(x, y)].symbol().to_string())
                .collect::<String>()
        };
        assert_eq!(row(0), "0123456789");
        assert_eq!(row(1), "0123456789");
        assert_eq!(row(2), "0123456789");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn listing_uses_human_readable_sizes() {
        let dir = temp_dir("humantoggle");
        std::fs::write(dir.join("big.bin"), vec![0u8; 2048]).unwrap();
        let mut app = App::new(Config::default());
        assert!(app.human_sizes);
        app.open_dired(dir.clone());
        // Row 2 is the first real file line (header is row 0, `..` is row 1).
        assert!(app.current().buffer.line(2).text().contains("2.0K"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn star_bang_unmarks_all() {
        let dir = temp_dir("unmarkall");
        std::fs::write(dir.join("a.txt"), b"x").unwrap();
        std::fs::write(dir.join("b.txt"), b"x").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        press(&mut app, 'm');
        press(&mut app, 'm');
        assert!(app
            .current()
            .dired
            .as_ref()
            .unwrap()
            .entries
            .iter()
            .any(|e| e.mark == Mark::Marked));

        press(&mut app, '*');
        press(&mut app, '!');
        assert!(app
            .current()
            .dired
            .as_ref()
            .unwrap()
            .entries
            .iter()
            .all(|e| e.mark == Mark::None));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn w_on_the_header_copies_the_directory() {
        let dir = temp_dir("copydir");
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        // Move to the header line, then copy: the directory goes on the ring.
        app.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
        press(&mut app, 'w');
        let expected = format!("{}{}", dir.display(), std::path::MAIN_SEPARATOR);
        assert_eq!(app.kills.ring.current().as_deref(), Some(expected.as_str()));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn plus_creates_a_directory() {
        let dir = temp_dir("mkdir");
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        press(&mut app, '+');
        assert!(matches!(
            app.prompt.as_ref().map(|edit| &edit.kind),
            Some(DiredPromptKind::CreateDirectory)
        ));
        if let Some(edit) = app.prompt.as_mut() {
            edit.input = format!("{}{}newdir", dir.display(), std::path::MAIN_SEPARATOR);
            edit.cursor = edit.input.chars().count();
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        assert!(dir.join("newdir").is_dir());
        let d = app.current().dired.as_ref().unwrap();
        assert!(d.entries.iter().any(|e| e.name == "newdir"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn hash_flags_auto_save_files() {
        let dir = temp_dir("autosave");
        std::fs::write(dir.join("real.txt"), b"x").unwrap();
        std::fs::write(dir.join("#other#"), b"x").unwrap();
        std::fs::write(dir.join("#real.txt#"), b"x").unwrap();
        std::fs::write(dir.join("#open"), b"x").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        press(&mut app, '#');

        let d = app.current().dired.as_ref().unwrap();
        let flagged: Vec<&str> = d
            .entries
            .iter()
            .filter(|e| e.mark == Mark::Flagged)
            .map(|e| e.name.as_str())
            .collect();
        // Only names that both begin and end with `#`.
        assert_eq!(flagged, ["#other#", "#real.txt#"]);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn tilde_flags_backup_files() {
        let dir = temp_dir("backup");
        std::fs::write(dir.join("real.txt"), b"x").unwrap();
        std::fs::write(dir.join("real.txt~"), b"x").unwrap();
        std::fs::write(dir.join("notes~"), b"x").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        press(&mut app, '~');

        let d = app.current().dired.as_ref().unwrap();
        let flagged: Vec<&str> = d
            .entries
            .iter()
            .filter(|e| e.mark == Mark::Flagged)
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(flagged, ["notes~", "real.txt~"]);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn star_dot_marks_by_extension() {
        let dir = temp_dir("markext");
        std::fs::write(dir.join("a.txt"), b"x").unwrap();
        std::fs::write(dir.join("b.txt"), b"x").unwrap();
        std::fs::write(dir.join("c.rs"), b"x").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        // `* .` opens the extension prompt, defaulted to the current file's.
        press(&mut app, '*');
        press(&mut app, '.');
        if let Some(edit) = app.prompt.as_mut() {
            assert!(matches!(edit.kind, DiredPromptKind::MarkExtension));
            edit.input = "txt".to_string();
            edit.cursor = edit.input.chars().count();
        } else {
            panic!("expected the extension prompt");
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        let d = app.current().dired.as_ref().unwrap();
        let marked: Vec<&str> = d
            .entries
            .iter()
            .filter(|e| e.mark == Mark::Marked)
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(marked, ["a.txt", "b.txt"]);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn t_inverts_the_selection() {
        let dir = temp_dir("invert");
        std::fs::write(dir.join("a.txt"), b"x").unwrap();
        std::fs::write(dir.join("b.txt"), b"x").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        press(&mut app, 'm'); // mark a.txt

        press(&mut app, 't');
        let d = app.current().dired.as_ref().unwrap();
        let a = d.entries.iter().find(|e| e.name == "a.txt").unwrap();
        let b = d.entries.iter().find(|e| e.name == "b.txt").unwrap();
        assert_eq!(a.mark, Mark::None);
        assert_eq!(b.mark, Mark::Marked);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn r_renames_the_file_at_point() {
        let dir = temp_dir("rename");
        // `aaa.txt` sorts first so the rename target is not the first file.
        std::fs::write(dir.join("aaa.txt"), b"x").unwrap();
        std::fs::write(dir.join("old.txt"), b"hello").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        press(&mut app, 'n'); // move to old.txt
        press(&mut app, 'R');
        if let Some(edit) = app.prompt.as_mut() {
            assert!(matches!(edit.kind, DiredPromptKind::Rename { .. }));
            // Start from the current directory plus the current file name.
            assert_eq!(edit.input, dir.join("old.txt").display().to_string());
            edit.input = "new.txt".to_string();
            edit.cursor = edit.input.chars().count();
        } else {
            panic!("expected the rename prompt");
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        assert!(!dir.join("old.txt").exists());
        assert!(dir.join("new.txt").exists());
        let d = app.current().dired.as_ref().unwrap();
        assert!(d.entries.iter().any(|e| e.name == "new.txt"));
        // Point stays on the renamed file.
        let i = app.dired_entry_at_point().unwrap();
        assert_eq!(
            app.current().dired.as_ref().unwrap().entries[i].name,
            "new.txt"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn r_renames_marked_files_into_a_target_directory() {
        let dir = temp_dir("rename-marked");
        let target = dir.join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        std::fs::write(dir.join("b.txt"), b"b").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        press(&mut app, 'm'); // a.txt
        press(&mut app, 'm'); // b.txt
        press(&mut app, 'R');
        if let Some(edit) = app.prompt.as_mut() {
            let DiredPromptKind::Rename { copy } = edit.kind else {
                panic!("expected the rename prompt");
            };
            // A group rename prompts for a directory, defaulting to the
            // current one.
            assert!(!copy);
            assert_eq!(edit.input, directory_input(&dir));
            edit.input = target.display().to_string();
            edit.cursor = edit.input.chars().count();
        } else {
            panic!("expected the rename prompt");
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        assert!(!dir.join("a.txt").exists());
        assert!(!dir.join("b.txt").exists());
        assert_eq!(std::fs::read(target.join("a.txt")).unwrap(), b"a");
        assert_eq!(std::fs::read(target.join("b.txt")).unwrap(), b"b");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn c_copies_the_file_at_point() {
        let dir = temp_dir("copy-file");
        let target = dir.join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(dir.join("aaa.txt"), b"x").unwrap();
        std::fs::write(dir.join("old.txt"), b"hello").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        press(&mut app, 'n'); // move to old.txt
        press(&mut app, 'C');
        if let Some(edit) = app.prompt.as_mut() {
            let DiredPromptKind::Rename { copy } = edit.kind else {
                panic!("expected the copy prompt");
            };
            assert!(copy);
            // Copy prompts for a directory, never a file name.
            assert_eq!(edit.input, directory_input(&dir));
            edit.input = target.display().to_string();
            edit.cursor = edit.input.chars().count();
        } else {
            panic!("expected the copy prompt");
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        // The original remains and the copy has the same contents.
        assert_eq!(std::fs::read(dir.join("old.txt")).unwrap(), b"hello");
        assert_eq!(std::fs::read(target.join("old.txt")).unwrap(), b"hello");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn c_copies_marked_files_into_a_directory() {
        let dir = temp_dir("copy-marked");
        let target = dir.join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        std::fs::write(dir.join("b.txt"), b"b").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        press(&mut app, 'm'); // a.txt
        press(&mut app, 'm'); // b.txt
        press(&mut app, 'C');
        if let Some(edit) = app.prompt.as_mut() {
            assert!(matches!(edit.kind, DiredPromptKind::Rename { .. }));
            assert_eq!(edit.input, directory_input(&dir));
            edit.input = target.display().to_string();
            edit.cursor = edit.input.chars().count();
        } else {
            panic!("expected the copy prompt");
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(std::fs::read(target.join("a.txt")).unwrap(), b"a");
        assert_eq!(std::fs::read(target.join("b.txt")).unwrap(), b"b");
        // The originals stay in place.
        assert!(dir.join("a.txt").exists());
        assert!(dir.join("b.txt").exists());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn c_requires_a_target_directory() {
        let dir = temp_dir("copy-not-dir");
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        press(&mut app, 'C');
        if let Some(edit) = app.prompt.as_mut() {
            assert!(matches!(edit.kind, DiredPromptKind::Rename { .. }));
            edit.input = "missing".to_string();
            edit.cursor = edit.input.chars().count();
        } else {
            panic!("expected the copy prompt");
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        assert!(!dir.join("missing").exists());
        assert!(app
            .message
            .as_deref()
            .unwrap_or_default()
            .contains("Not a directory"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn c_refuses_to_overwrite_an_existing_file() {
        let dir = temp_dir("copy-exists");
        let target = dir.join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        std::fs::write(target.join("a.txt"), b"keep").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        press(&mut app, 'C');
        if let Some(edit) = app.prompt.as_mut() {
            assert!(matches!(edit.kind, DiredPromptKind::Rename { .. }));
            edit.input = target.display().to_string();
            edit.cursor = edit.input.chars().count();
        } else {
            panic!("expected the copy prompt");
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(std::fs::read(target.join("a.txt")).unwrap(), b"keep");
        assert!(app
            .message
            .as_deref()
            .unwrap_or_default()
            .contains("already exists"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn c_copies_a_directory_recursively() {
        let dir = temp_dir("copy-dir");
        let src = dir.join("src");
        let target = dir.join("target");
        std::fs::create_dir(&src).unwrap();
        std::fs::create_dir(&target).unwrap();
        std::fs::write(src.join("inner.txt"), b"inner").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        press(&mut app, 'C');
        if let Some(edit) = app.prompt.as_mut() {
            assert!(matches!(edit.kind, DiredPromptKind::Rename { .. }));
            edit.input = target.display().to_string();
            edit.cursor = edit.input.chars().count();
        } else {
            panic!("expected the copy prompt");
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(
            std::fs::read(target.join("src").join("inner.txt")).unwrap(),
            b"inner"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn copying_a_directory_into_itself_is_refused() {
        let dir = temp_dir("copy-into-self");
        let src = dir.join("src");
        std::fs::create_dir(&src).unwrap();
        assert!(copy_path(&src, &src.join("nested")).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn s_toggles_dired_sort_keeping_point() {
        let dir = temp_dir("sorttoggle");
        std::fs::write(dir.join("a.txt"), b"x").unwrap();
        std::fs::write(dir.join("b.txt"), b"x").unwrap();

        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        // Move to the second file (b.txt) so point is not the first entry.
        press(&mut app, 'n');

        press(&mut app, 's');
        assert_eq!(app.current().dired.as_ref().unwrap().sort, SortKey::Date);
        // Point stays on the same file across the re-sort.
        let i = app.dired_entry_at_point().unwrap();
        assert_eq!(
            app.current().dired.as_ref().unwrap().entries[i].name,
            "b.txt"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn buffer_match_is_case_insensitive() {
        let a = temp_dir("casebufA");
        let b = temp_dir("casebufB");
        let mut app = App::new(Config::default());
        app.open_dired(a.clone());
        app.open_dired(b.clone()); // make `a` non-current

        // Typing the name in a different case still finds the buffer.
        let cands = app.switch_candidates(&a.display().to_string().to_uppercase());
        assert!(cands
            .iter()
            .any(|&i| app.buffers[i].name == a.display().to_string()));

        std::fs::remove_dir_all(&a).ok();
        std::fs::remove_dir_all(&b).ok();
    }

    #[test]
    fn path_completion_is_case_insensitive() {
        let dir = temp_dir("casefile");
        std::fs::write(dir.join("Foo.txt"), b"x").unwrap();
        let app = App::new(Config::default());

        let input = format!("{}{}foo", dir.display(), std::path::MAIN_SEPARATOR);
        let cands = app.file_candidates(&input, false);
        assert!(cands.iter().any(|c| c.ends_with("Foo.txt")));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn only_cx_cc_quits_in_scratch() {
        let mut app = App::new(Config::default());
        // Focus the scratch buffer (home Dired may be current).
        if let Some(i) = app.buffers.iter().position(|b| b.kind == Kind::Scratch) {
            app.switch_to(i);
        }
        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.should_quit);
    }

    #[test]
    fn switching_to_shorter_buffer_clears_leftovers() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let dir = temp_dir("switch");
        std::fs::write(dir.join("short.txt"), b"one\ntwo\n").unwrap();

        let mut app = App::new(Config::default());
        let mut terminal = Terminal::new(TestBackend::new(40, 10)).unwrap();
        // Render a long buffer (scratch has many lines).
        let scratch = app
            .buffers
            .iter()
            .position(|b| b.kind == Kind::Scratch)
            .unwrap();
        app.switch_to(scratch);
        terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        // Switch to a two-line file.
        app.open_file(dir.join("short.txt"));
        terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();

        let buf = terminal.backend().buffer();
        // Rows below the two lines (buffer area is 0..8) must be blank.
        for y in 2..8u16 {
            for x in 0..40u16 {
                assert_eq!(buf[(x, y)].symbol(), " ", "leftover at ({x},{y})");
            }
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn switching_back_to_dired_forces_a_full_repaint() {
        use ratatui::backend::{Backend as _, TestBackend};
        use ratatui::buffer::Cell;
        use ratatui::Terminal;
        let dir = temp_dir("switch-back");
        let file = dir.join("f.txt");
        std::fs::write(&file, "one\ntwo\n").unwrap();

        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        let mut terminal = Terminal::new(TestBackend::new(40, 12)).unwrap();
        app.render_frame(&mut terminal).unwrap();
        app.open_file(file);
        app.render_frame(&mut terminal).unwrap();

        // Simulate the screen drifting from ratatui's model. Both the file and
        // Dired frames are blank at this cell, so a diff-only repaint would
        // leave the corruption in place.
        let corrupt = Cell::new("X");
        terminal
            .backend_mut()
            .draw([(0, 7, &corrupt)].into_iter())
            .unwrap();

        app.open_dired(dir.clone());
        app.render_frame(&mut terminal).unwrap();
        assert_eq!(terminal.backend().buffer()[(0, 7)].symbol(), " ");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn buffer_switch_repaint_does_not_clear_the_screen() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let dir = temp_dir("switch-noclear");
        let file = dir.join("f.txt");
        std::fs::write(&file, "one\n").unwrap();

        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        let mut terminal = Terminal::new(TestBackend::new(40, 12)).unwrap();
        app.render_frame(&mut terminal).unwrap();

        app.open_file(file);
        assert!(app.repaint_for_buffer_switch(&mut terminal));
        assert!(
            terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .any(|cell| cell.symbol() != " "),
            "buffer switch blanked the screen before drawing"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn paste_into_read_only_buffer_is_refused() {
        let dir = temp_dir("paste-refuse");
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        let before = app.current().dired.as_ref().unwrap().entries.len();
        // A pasted "d x" must not flag or delete anything.
        app.handle_paste("d x".to_string());
        assert_eq!(app.message.as_deref(), Some("Text is read-only"));
        assert_eq!(app.current().dired.as_ref().unwrap().entries.len(), before);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn paste_into_scratch_inserts_text() {
        let mut app = App::new(Config::default());
        if let Some(i) = app.buffers.iter().position(|b| b.kind == Kind::Scratch) {
            app.switch_to(i);
        }
        app.current_mut().buffer.beginning_of_buffer();
        app.handle_paste("hello".to_string());
        assert!(app.current().buffer.line(0).text().contains("hello"));
    }

    #[test]
    fn transpose_bindings_edit_the_buffer() {
        let mut app = App::new(Config::default());
        if let Some(i) = app.buffers.iter().position(|b| b.kind == Kind::Scratch) {
            app.switch_to(i);
        }
        app.current_mut()
            .buffer
            .set_content(vec![Line::plain("teh")]);
        app.current_mut().buffer.end_of_line();
        app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        assert_eq!(app.current().buffer.line(0).text(), "the");

        app.current_mut()
            .buffer
            .set_content(vec![Line::plain("hello world")]);
        app.current_mut().buffer.end_of_line();
        app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::ALT));
        assert_eq!(app.current().buffer.line(0).text(), "world hello");
    }

    #[test]
    fn prefix_echo_waits_for_idle_delay() {
        let mut app = App::new(Config::default());
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(matches!(app.prefix, Prefix::CtrlC));
        // Nothing is echoed immediately.
        assert_eq!(app.message, None);
        assert!(app.prefix_echo.is_some());

        app.echo_pending_prefix(Instant::now() + PREFIX_ECHO_DELAY);
        assert_eq!(app.message.as_deref(), Some("C-c-"));
        assert!(app.prefix_echo.is_none());
    }

    #[test]
    fn completing_a_prefix_cancels_its_echo() {
        let mut app = App::new(Config::default());
        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        app.handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL));
        assert!(matches!(
            app.prompt.as_ref().map(|edit| &edit.kind),
            Some(DiredPromptKind::FindFile { .. })
        ));
        assert!(app.prefix_echo.is_none());
        assert_ne!(app.message.as_deref(), Some("C-x-"));
    }

    #[test]
    fn prompt_word_motion_and_kills() {
        let mut app = App::new(Config::default());
        start_find_prompt(&mut app, "hello world foo");
        alt(&mut app, 'f');
        assert_eq!(prompt_text(&app).1, 5);
        alt(&mut app, 'f');
        assert_eq!(prompt_text(&app).1, 11);
        alt(&mut app, 'b');
        assert_eq!(prompt_text(&app).1, 6);
        alt(&mut app, 'b');
        assert_eq!(prompt_text(&app).1, 0);

        start_find_prompt(&mut app, "hello world");
        app.prompt = find_prompt("hello world".to_string(), 11, false, false, None);
        app.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::ALT));
        assert_eq!(prompt_text(&app), ("hello ".to_string(), 6));
        assert_eq!(app.kills.ring.current().as_deref(), Some("world"));

        start_find_prompt(&mut app, "hello world");
        alt(&mut app, 'd');
        assert_eq!(prompt_text(&app), (" world".to_string(), 0));

        start_find_prompt(&mut app, "hello");
        alt(&mut app, '>');
        assert_eq!(prompt_text(&app).1, 5);
        alt(&mut app, '<');
        assert_eq!(prompt_text(&app).1, 0);
    }

    #[test]
    fn prompt_case_words() {
        let mut app = App::new(Config::default());
        start_find_prompt(&mut app, "hello world");
        alt(&mut app, 'u');
        assert_eq!(prompt_text(&app), ("HELLO world".to_string(), 5));

        start_find_prompt(&mut app, "HELLO world");
        alt(&mut app, 'l');
        assert_eq!(prompt_text(&app), ("hello world".to_string(), 5));
    }

    #[test]
    fn prompt_tab_accepts_the_selected_directory() {
        let dir = temp_dir("prompt-tab");
        std::fs::create_dir(dir.join("alpha")).unwrap();
        std::fs::create_dir(dir.join("beta")).unwrap();
        let input = directory_input(&dir);
        let expected = directory_input(&dir.join("beta"));
        let mut app = App::new(Config::default());

        app.prompt = find_prompt(input.clone(), input.chars().count(), true, false, Some(1));
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(
            prompt_text(&app),
            (expected.clone(), expected.chars().count())
        );
        assert!(matches!(
            app.prompt.as_ref().map(|edit| &edit.kind),
            Some(DiredPromptKind::FindFile { .. })
        ));
        assert!(app.prompt.as_ref().unwrap().selected.is_none());

        app.prompt = rename_prompt(input.clone(), input.chars().count(), Some(1), true);
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let edit = app.prompt.as_ref().expect("expected rename prompt");
        assert!(matches!(edit.kind, DiredPromptKind::Rename { .. }));
        assert_eq!(edit.input, expected);
        assert_eq!(edit.cursor, expected.chars().count());
        assert!(edit.selected.is_none());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn prompt_tab_completion_keeps_the_prompt_open_for_refinement() {
        let dir = temp_dir("prompt-tab-refine");
        let alpha = dir.join("alpha");
        std::fs::create_dir(&alpha).unwrap();
        std::fs::create_dir(alpha.join("inner")).unwrap();
        std::fs::create_dir(dir.join("beta")).unwrap();
        let input = directory_input(&dir);
        let mut app = App::new(Config::default());

        app.prompt = find_prompt(
            input,
            directory_input(&dir).chars().count(),
            true,
            false,
            Some(0),
        );
        // Tab completes the highlighted directory but does not submit it.
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(prompt_text(&app).0, directory_input(&alpha));
        assert!(matches!(
            app.prompt.as_ref().map(|edit| &edit.kind),
            Some(DiredPromptKind::FindFile { .. })
        ));

        // The candidate list now shows alpha's children; pick and complete one.
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(prompt_text(&app).0, directory_input(&alpha.join("inner")));
        assert!(matches!(
            app.prompt.as_ref().map(|edit| &edit.kind),
            Some(DiredPromptKind::FindFile { .. })
        ));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn prompt_tab_extends_to_the_next_divergence() {
        let dir = temp_dir("prompt-tab-divergence");
        std::fs::create_dir(dir.join("alpha")).unwrap();
        std::fs::create_dir(dir.join("alpine")).unwrap();
        let input = directory_input(&dir);
        let expected = format!("{}alp", input);
        let mut app = App::new(Config::default());

        app.prompt = find_prompt(input.clone(), input.chars().count(), true, false, None);
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(
            prompt_text(&app),
            (expected.clone(), expected.chars().count())
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn prompt_tab_keeps_case_different_typed_text() {
        let dir = temp_dir("prompt-tab-case");
        std::fs::create_dir(dir.join("Alice")).unwrap();
        std::fs::create_dir(dir.join("anna")).unwrap();
        let input = format!("{}a", directory_input(&dir));
        let mut app = App::new(Config::default());

        app.prompt = find_prompt(input.clone(), input.chars().count(), true, false, None);
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(prompt_text(&app), (input.clone(), input.chars().count()));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn prompt_mark_regions_and_exchange() {
        let mut app = App::new(Config::default());
        app.prompt = find_prompt("hello world".to_string(), 11, false, false, None);
        ctrl(&mut app, ' ');
        assert_eq!(app.prompt.as_ref().unwrap().mark, Some(11));
        for _ in 0..5 {
            ctrl(&mut app, 'b');
        }
        alt(&mut app, 'w');
        assert_eq!(app.kills.ring.current().as_deref(), Some("world"));
        assert_eq!(prompt_text(&app), ("hello world".to_string(), 6));

        ctrl(&mut app, 'w');
        assert_eq!(prompt_text(&app), ("hello ".to_string(), 6));
        assert_eq!(app.prompt.as_ref().unwrap().mark, None);

        start_find_prompt(&mut app, "hello");
        app.prompt = find_prompt("hello".to_string(), 5, false, false, None);
        ctrl(&mut app, ' ');
        for _ in 0..2 {
            ctrl(&mut app, 'b');
        }
        ctrl(&mut app, 'x');
        ctrl(&mut app, 'x');
        assert_eq!(prompt_text(&app), ("hello".to_string(), 5));
        assert_eq!(app.prompt.as_ref().unwrap().mark, Some(3));
    }

    #[test]
    fn prompt_yank_pop_and_quoted_insert() {
        let mut app = App::new(Config::default());
        app.kills.ring.push("one", false);
        app.kills.ring.push("two", false);
        start_find_prompt(&mut app, "x");
        ctrl(&mut app, 'y');
        assert_eq!(prompt_text(&app).0, "twox");
        alt(&mut app, 'y');
        assert_eq!(prompt_text(&app).0, "onex");
        alt(&mut app, 'y');
        assert_eq!(prompt_text(&app).0, "twox");

        start_find_prompt(&mut app, "");
        ctrl(&mut app, 'q');
        press(&mut app, 'a');
        assert_eq!(prompt_text(&app).0, "a");
    }

    #[test]
    fn ctrl_space_sets_mark_for_copy_region() {
        let mut app = App::new(Config::default());
        if let Some(i) = app.buffers.iter().position(|b| b.kind == Kind::Scratch) {
            app.switch_to(i);
        }
        app.current_mut()
            .buffer
            .set_content(vec![Line::plain("hello world")]);
        app.current_mut().buffer.end_of_line();
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL));
        assert_eq!(app.message.as_deref(), Some("Mark set"));
        for _ in 0..5 {
            app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::ALT));
        assert_eq!(app.kills.ring.current().as_deref(), Some("world"));
        assert_eq!(app.current().buffer.line(0).text(), "hello world");
        // Point flashes at the far end of the region (the mark).
        assert_eq!(app.current().buffer.point(), Pos::new(0, 11));
        assert!(app.copy_flash.is_some());
    }

    #[test]
    fn c_u_c_space_pops_the_mark_ring() {
        let mut app = App::new(Config::default());
        if let Some(i) = app.buffers.iter().position(|b| b.kind == Kind::Scratch) {
            app.switch_to(i);
        }
        app.current_mut()
            .buffer
            .set_content(vec![Line::plain("0123456789")]);
        for col in 0..=2 {
            app.current_mut().buffer.set_point(Pos::new(0, col));
            ctrl(&mut app, ' ');
        }
        app.current_mut().buffer.set_point(Pos::new(0, 3));

        ctrl(&mut app, 'u');
        ctrl(&mut app, ' ');
        assert_eq!(app.current().buffer.point(), Pos::new(0, 2));
        assert_eq!(
            app.current().buffer.region(),
            Some((Pos::new(0, 1), Pos::new(0, 2)))
        );
        assert_eq!(app.message, None);

        ctrl(&mut app, 'u');
        ctrl(&mut app, ' ');
        assert_eq!(app.current().buffer.point(), Pos::new(0, 1));
        assert_eq!(
            app.current().buffer.region(),
            Some((Pos::new(0, 0), Pos::new(0, 1)))
        );

        ctrl(&mut app, 'u');
        ctrl(&mut app, ' ');
        assert_eq!(app.current().buffer.point(), Pos::new(0, 0));
        assert_eq!(
            app.current().buffer.region(),
            Some((Pos::new(0, 0), Pos::new(0, 2)))
        );
    }

    #[test]
    fn c_u_c_space_without_a_mark_reports_it() {
        let mut app = App::new(Config::default());
        if let Some(i) = app.buffers.iter().position(|b| b.kind == Kind::Scratch) {
            app.switch_to(i);
        }
        ctrl(&mut app, 'u');
        ctrl(&mut app, ' ');
        assert_eq!(app.message.as_deref(), Some("No mark set in this buffer"));

        ctrl(&mut app, ' ');
        ctrl(&mut app, 'u');
        ctrl(&mut app, ' ');
        assert_eq!(app.message.as_deref(), Some("Mark popped"));
    }

    #[test]
    fn c_u_c_u_c_space_sets_the_mark_instead_of_popping() {
        let mut app = App::new(Config::default());
        if let Some(i) = app.buffers.iter().position(|b| b.kind == Kind::Scratch) {
            app.switch_to(i);
        }
        app.current_mut()
            .buffer
            .set_content(vec![Line::plain("0123456789")]);
        app.current_mut().buffer.set_point(Pos::new(0, 1));

        ctrl(&mut app, 'u');
        ctrl(&mut app, 'u');
        ctrl(&mut app, ' ');
        assert_eq!(app.current().buffer.point(), Pos::new(0, 1));
        assert_eq!(
            app.current().buffer.region(),
            Some((Pos::new(0, 1), Pos::new(0, 1)))
        );
        assert_eq!(app.message.as_deref(), Some("Mark set"));
    }

    #[test]
    fn copy_flash_restores_point_after_its_deadline() {
        let mut app = App::new(Config::default());
        if let Some(i) = app.buffers.iter().position(|b| b.kind == Kind::Scratch) {
            app.switch_to(i);
        }
        app.current_mut()
            .buffer
            .set_content(vec![Line::plain("hello world")]);
        app.current_mut().buffer.set_point(Pos::new(0, 6));
        app.current_mut().buffer.set_mark();
        app.current_mut().buffer.set_point(Pos::new(0, 11));
        app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::ALT));
        assert_eq!(app.current().buffer.point(), Pos::new(0, 6));

        app.copy_flash = Some((Pos::new(0, 11), Instant::now()));
        assert!(app.next_event().unwrap().is_none());
        assert_eq!(app.current().buffer.point(), Pos::new(0, 11));
        assert!(app.copy_flash.is_none());
    }

    #[test]
    fn snippet_is_single_line_and_limited() {
        assert_eq!(snippet("a\nb   c"), "a b c");
        let long = "x".repeat(100);
        assert!(snippet(&long).chars().count() <= 41);
    }

    #[test]
    fn ctrl_space_then_m_w_copies_a_dired_region() {
        let dir = temp_dir("copy-region");
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        std::fs::write(dir.join("b.txt"), b"b").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        app.current_mut().buffer.beginning_of_buffer();
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL));
        app.handle_key(KeyEvent::new(
            KeyCode::Char('>'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        ));
        app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::ALT));

        let copied = app.kills.ring.current().unwrap();
        assert!(copied.contains("a.txt"));
        assert!(copied.contains("b.txt"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn c_x_c_x_exchanges_point_and_mark() {
        let mut app = App::new(Config::default());
        if let Some(i) = app.buffers.iter().position(|b| b.kind == Kind::Scratch) {
            app.switch_to(i);
        }
        app.current_mut()
            .buffer
            .set_content(vec![Line::plain("hello world")]);
        app.current_mut().buffer.set_point(Pos::new(0, 6));
        app.current_mut().buffer.set_mark();
        app.current_mut().buffer.set_point(Pos::new(0, 11));
        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        assert_eq!(app.current().buffer.point(), Pos::new(0, 6));
        assert_eq!(app.current().buffer.region_text().as_deref(), Some("world"));
    }

    #[test]
    fn c_x_c_x_without_mark_reports_it() {
        let mut app = App::new(Config::default());
        if let Some(i) = app.buffers.iter().position(|b| b.kind == Kind::Scratch) {
            app.switch_to(i);
        }
        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        assert_eq!(app.message.as_deref(), Some("No mark set in this buffer"));
    }

    #[test]
    fn motion_key_exits_isearch_and_moves() {
        let mut app = App::new(Config::default());
        if let Some(i) = app.buffers.iter().position(|b| b.kind == Kind::Scratch) {
            app.switch_to(i);
        }
        app.current_mut().buffer.set_content(vec![
            Line::plain("alpha"),
            Line::plain("beta"),
            Line::plain("gamma"),
        ]);
        app.current_mut().buffer.beginning_of_buffer();
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        for c in "beta".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        assert!(app.search.active);
        app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL));
        assert!(!app.search.active);
        assert_eq!(app.current().buffer.point(), Pos::new(2, 4));
    }

    #[test]
    fn enter_accepts_forward_search_at_match_end() {
        let mut app = App::new(Config::default());
        if let Some(i) = app.buffers.iter().position(|b| b.kind == Kind::Scratch) {
            app.switch_to(i);
        }
        app.current_mut().buffer.set_content(vec![
            Line::plain("alpha"),
            Line::plain("beta"),
            Line::plain("gamma"),
        ]);
        app.current_mut().buffer.beginning_of_buffer();
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        for c in "beta".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        assert_eq!(app.current().buffer.point(), Pos::new(1, 0));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(!app.search.active);
        assert_eq!(app.current().buffer.point(), Pos::new(1, 4));
    }

    #[test]
    fn c_s_c_s_repeats_the_last_search() {
        let mut app = App::new(Config::default());
        if let Some(i) = app.buffers.iter().position(|b| b.kind == Kind::Scratch) {
            app.switch_to(i);
        }
        app.current_mut().buffer.set_content(vec![
            Line::plain("alpha"),
            Line::plain("needle one"),
            Line::plain("middle"),
            Line::plain("needle two"),
        ]);
        app.current_mut().buffer.beginning_of_buffer();

        ctrl(&mut app, 's');
        type_text(&mut app, "needle");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.current().buffer.point(), Pos::new(1, 6));

        ctrl(&mut app, 's');
        ctrl(&mut app, 's');
        assert!(app.search.active);
        assert_eq!(app.search.query, "needle");
        assert_eq!(app.current().buffer.point(), Pos::new(3, 0));

        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(!app.search.active);
        assert_eq!(app.current().buffer.point(), Pos::new(3, 6));
    }

    #[test]
    fn backward_search_keeps_matching_when_query_extends() {
        let mut app = App::new(Config::default());
        if let Some(i) = app.buffers.iter().position(|b| b.kind == Kind::Scratch) {
            app.switch_to(i);
        }
        app.current_mut().buffer.set_content(vec![
            Line::plain("abbott"),
            Line::plain("middle"),
            Line::plain("abc"),
        ]);
        app.current_mut().buffer.end_of_buffer();
        ctrl(&mut app, 'r');
        press(&mut app, 'a');
        assert_eq!(app.current().buffer.point(), Pos::new(2, 0));
        press(&mut app, 'b');
        assert_eq!(app.current().buffer.point(), Pos::new(2, 0));
        press(&mut app, 'c');
        assert_eq!(app.current().buffer.point(), Pos::new(2, 0));
    }

    #[test]
    fn c_n_on_last_line_reports_end_of_buffer() {
        let mut app = App::new(Config::default());
        if let Some(i) = app.buffers.iter().position(|b| b.kind == Kind::Scratch) {
            app.switch_to(i);
        }
        app.current_mut()
            .buffer
            .set_content(vec![Line::plain("hello")]);
        app.current_mut().buffer.beginning_of_line();
        app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL));
        assert_eq!(app.current().buffer.point(), Pos::new(0, 5));
        assert_eq!(app.message.as_deref(), Some("End of buffer"));
    }

    #[test]
    fn wdired_enters_and_edits_only_the_displayed_name() {
        let dir = temp_dir("wdired-edit");
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        ctrl_x(&mut app, 'q');
        assert_eq!(app.mode_line_mode(), "Editable Dired");
        assert!(app.current().dired_edit.is_some());

        press(&mut app, 'X');
        assert_eq!(
            app.current().dired_edit.as_ref().unwrap().names[0],
            "Xa.txt"
        );
        let row = app.current().dired.as_ref().unwrap().row_of(0);
        assert!(app.current().buffer.line_text(row).contains("Xa.txt"));
        assert!(dir.join("a.txt").exists());
        assert!(!dir.join("Xa.txt").exists());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn wdired_vertical_motion_keeps_the_column() {
        let dir = temp_dir("wdired-column");
        std::fs::write(dir.join("alpha.txt"), b"a").unwrap();
        std::fs::write(dir.join("beta.txt"), b"b").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        ctrl_x(&mut app, 'q');

        let (first, second, col) = {
            let dired = app.current().dired.as_ref().unwrap();
            let first = dired.row_of(0);
            (
                first,
                dired.row_of(1),
                dired.filename_col(first).unwrap() + 3,
            )
        };
        app.current_mut().buffer.set_point(Pos::new(first, col));

        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(app.current().buffer.point(), Pos::new(second, col));
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.current().buffer.point(), Pos::new(first, col));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn wdired_kill_region_deletes_only_the_file_name() {
        let dir = temp_dir("wdired-kill-region");
        std::fs::write(dir.join("alpha.txt"), b"a").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        ctrl_x(&mut app, 'q');

        let (row, start) = {
            let dired = app.current().dired.as_ref().unwrap();
            let row = dired.row_of(0);
            (row, dired.filename_col(row).unwrap())
        };
        app.current_mut().buffer.set_point(Pos::new(row, start + 1));
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL));
        app.current_mut().buffer.set_point(Pos::new(row, start + 3));
        ctrl(&mut app, 'w');

        assert_eq!(
            app.current().dired_edit.as_ref().unwrap().names[0],
            "aha.txt"
        );
        assert!(app.current().buffer.line_text(row).contains("aha.txt"));
        assert_eq!(app.current().buffer.point(), Pos::new(row, start + 1));
        assert!(app.current().buffer.region().is_none());
        assert_eq!(app.kills.ring.current().as_deref(), Some("lp"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn wdired_kill_region_refuses_to_touch_protected_text() {
        let dir = temp_dir("wdired-kill-protected");
        std::fs::write(dir.join("alpha.txt"), b"a").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        ctrl_x(&mut app, 'q');

        let (row, start) = {
            let dired = app.current().dired.as_ref().unwrap();
            let row = dired.row_of(0);
            (row, dired.filename_col(row).unwrap())
        };
        app.current_mut().buffer.set_point(Pos::new(row, start - 2));
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL));
        app.current_mut().buffer.set_point(Pos::new(row, start + 2));
        ctrl(&mut app, 'w');

        assert_eq!(
            app.current().dired_edit.as_ref().unwrap().names[0],
            "alpha.txt"
        );
        assert_eq!(app.message.as_deref(), Some("Text is read-only"));
        assert!(app.current().buffer.line_text(row).contains("alpha.txt"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn c_c_c_c_commits_renames_and_returns_to_dired() {
        let dir = temp_dir("wdired-commit");
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        ctrl_x(&mut app, 'q');
        replace_wdired_name(&mut app, "c.txt");
        ctrl(&mut app, 'c');
        ctrl(&mut app, 'c');

        assert_eq!(app.mode_line_mode(), "Dired by name");
        assert!(app.current().dired_edit.is_none());
        assert!(dir.join("c.txt").exists());
        assert!(!dir.join("a.txt").exists());
        let dired = app.current().dired.as_ref().unwrap();
        let index = dired
            .entry_index_at(app.current().buffer.point().row)
            .unwrap();
        assert_eq!(dired.entries[index].name, "c.txt");
        assert_eq!(app.message.as_deref(), Some("Renamed 1 file(s)"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn c_x_c_q_also_commits_and_updates_open_buffers() {
        let dir = temp_dir("wdired-toggle-commit");
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        let mut app = App::new(Config::default());
        app.open_file(dir.join("a.txt"));
        app.open_dired(dir.clone());

        ctrl_x(&mut app, 'q');
        replace_wdired_name(&mut app, "c.txt");
        ctrl_x(&mut app, 'q');

        assert!(dir.join("c.txt").exists());
        assert!(app
            .buffers
            .iter()
            .any(|buf| buf.name == dir.join("c.txt").display().to_string()));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn c_c_esc_aborts_and_restores_the_listing() {
        let dir = temp_dir("wdired-abort");
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        ctrl_x(&mut app, 'q');
        replace_wdired_name(&mut app, "changed.txt");
        ctrl(&mut app, 'c');
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        assert_eq!(app.mode_line_mode(), "Dired by name");
        assert!(app.current().dired_edit.is_none());
        assert!(dir.join("a.txt").exists());
        assert!(!dir.join("changed.txt").exists());
        let row = app.current().dired.as_ref().unwrap().row_of(0);
        assert!(app.current().buffer.line_text(row).contains("a.txt"));
        assert_eq!(app.message.as_deref(), Some("Changes aborted"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn wdired_rejects_duplicate_target_names_without_changes() {
        let dir = temp_dir("wdired-duplicate");
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        std::fs::write(dir.join("b.txt"), b"b").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        ctrl_x(&mut app, 'q');
        replace_wdired_name(&mut app, "same.txt");
        ctrl(&mut app, 'n');
        replace_wdired_name(&mut app, "same.txt");
        ctrl(&mut app, 'c');
        ctrl(&mut app, 'c');

        assert!(app.current().dired_edit.is_some());
        assert_eq!(
            app.message.as_deref(),
            Some("Trying to rename 2 files to the same name")
        );
        assert!(dir.join("a.txt").exists());
        assert!(dir.join("b.txt").exists());
        assert!(!dir.join("same.txt").exists());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn wdired_swaps_names_through_temporary_paths() {
        let dir = temp_dir("wdired-swap");
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        std::fs::write(dir.join("b.txt"), b"b").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        ctrl_x(&mut app, 'q');
        replace_wdired_name(&mut app, "b.txt");
        ctrl(&mut app, 'n');
        replace_wdired_name(&mut app, "a.txt");
        ctrl(&mut app, 'c');
        ctrl(&mut app, 'c');

        assert_eq!(std::fs::read(dir.join("a.txt")).unwrap(), b"b");
        assert_eq!(std::fs::read(dir.join("b.txt")).unwrap(), b"a");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn wdired_handles_rename_chains() {
        let dir = temp_dir("wdired-chain");
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        std::fs::write(dir.join("b.txt"), b"b").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        ctrl_x(&mut app, 'q');
        replace_wdired_name(&mut app, "b.txt");
        ctrl(&mut app, 'n');
        replace_wdired_name(&mut app, "c.txt");
        ctrl(&mut app, 'c');
        ctrl(&mut app, 'c');

        assert!(!dir.join("a.txt").exists());
        assert_eq!(std::fs::read(dir.join("b.txt")).unwrap(), b"a");
        assert_eq!(std::fs::read(dir.join("c.txt")).unwrap(), b"b");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn wdired_creates_parent_directories_for_relative_paths() {
        let dir = temp_dir("wdired-subpath");
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        ctrl_x(&mut app, 'q');
        replace_wdired_name(&mut app, "sub/c.txt");
        ctrl(&mut app, 'c');
        ctrl(&mut app, 'c');

        assert_eq!(std::fs::read(dir.join("sub/c.txt")).unwrap(), b"a");
        assert!(!dir.join("a.txt").exists());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn wdired_prompts_before_overwriting_and_can_cancel() {
        let dir = temp_dir("wdired-overwrite");
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        std::fs::write(dir.join("b.txt"), b"b").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        ctrl_x(&mut app, 'q');
        replace_wdired_name(&mut app, "b.txt");
        ctrl(&mut app, 'c');
        ctrl(&mut app, 'c');
        assert!(matches!(
            app.prompt.as_ref().map(|edit| &edit.kind),
            Some(DiredPromptKind::Confirm { .. })
        ));

        answer(&mut app, "no");
        assert!(app.current().dired_edit.is_some());
        assert_eq!(std::fs::read(dir.join("a.txt")).unwrap(), b"a");
        assert_eq!(std::fs::read(dir.join("b.txt")).unwrap(), b"b");

        ctrl(&mut app, 'c');
        ctrl(&mut app, 'c');
        answer(&mut app, "yes");
        assert!(app.current().dired_edit.is_none());
        assert!(!dir.join("a.txt").exists());
        assert_eq!(std::fs::read(dir.join("b.txt")).unwrap(), b"a");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn wdired_rejects_empty_names_and_protected_text() {
        let dir = temp_dir("wdired-protected");
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        ctrl_x(&mut app, 'q');
        ctrl(&mut app, 'a');
        ctrl(&mut app, 'k');
        ctrl(&mut app, 'c');
        ctrl(&mut app, 'c');
        assert_eq!(app.message.as_deref(), Some("File name cannot be empty"));
        assert!(app.current().dired_edit.is_some());

        app.current_mut().buffer.set_point(Pos::new(0, 0));
        press(&mut app, 'X');
        assert_eq!(app.message.as_deref(), Some("Text is read-only"));
        assert!(app.current().buffer.line_text(0).starts_with("  "));
        assert!(dir.join("a.txt").exists());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn wdired_preserves_marks_when_renaming() {
        let dir = temp_dir("wdired-marks");
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        std::fs::write(dir.join("b.txt"), b"b").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        press(&mut app, 'm');
        ctrl_x(&mut app, 'q');
        ctrl(&mut app, 'p');
        replace_wdired_name(&mut app, "c.txt");
        ctrl(&mut app, 'c');
        ctrl(&mut app, 'c');

        let dired = app.current().dired.as_ref().unwrap();
        let entry = dired.entries.iter().find(|e| e.name == "c.txt").unwrap();
        assert_eq!(entry.mark, Mark::Marked);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn shell_token_bounds_keep_quoted_arguments_together() {
        let input = r#"Get-ChildItem -Path "C:\Program Files"#;
        let start = input.find('"').unwrap();
        let end = input.chars().count();
        assert_eq!(shell_token_bounds(input, end), (start, end));
        assert_eq!(
            shell_token_bounds(input, input.find("Files").unwrap()),
            (start, end)
        );
    }

    #[cfg(windows)]
    #[test]
    fn quoted_directory_completion_keeps_the_separator_inside_quotes() {
        assert!(completion_is_directory(r#""C:\Program Files\""#));
        assert_eq!(
            completion_directory(r#""C:\Program Files""#),
            r#""C:\Program Files\""#
        );
    }

    #[test]
    fn m_bang_opens_a_shell_command_prompt() {
        let mut app = App::new(Config::default());
        alt(&mut app, '!');
        assert!(matches!(
            app.prompt.as_ref().map(|edit| &edit.kind),
            Some(DiredPromptKind::ShellCommand)
        ));
    }

    #[test]
    fn shell_command_tab_completes_file_arguments() {
        let dir = temp_dir("shell-complete-file");
        std::fs::write(dir.join("alpha.txt"), b"a").unwrap();
        std::fs::write(dir.join("alpine.txt"), b"b").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        alt(&mut app, '!');
        type_text(&mut app, "cat al");
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));

        let edit = app.prompt.as_ref().expect("expected shell prompt");
        assert!(matches!(edit.kind, DiredPromptKind::ShellCommand));
        let input = &edit.input;
        let cursor = &edit.cursor;
        let selected = &edit.selected;
        let candidates = &edit.candidates;
        assert_eq!(input, "cat alp");
        assert_eq!(*cursor, input.chars().count());
        assert_eq!(*selected, None);
        assert_eq!(candidates, &["alpha.txt", "alpine.txt"]);

        press(&mut app, 'h');
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let edit = app.prompt.as_ref().expect("expected shell prompt");
        assert!(matches!(edit.kind, DiredPromptKind::ShellCommand));
        let input = &edit.input;
        let cursor = &edit.cursor;
        let selected = &edit.selected;
        let candidates = &edit.candidates;
        assert_eq!(input, "cat alpha.txt ");
        assert_eq!(*cursor, input.chars().count());
        assert_eq!(*selected, None);
        assert!(candidates.is_empty());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn shell_command_tab_completes_relative_paths() {
        let dir = temp_dir("shell-complete-path");
        let docs = dir.join("docs");
        std::fs::create_dir(&docs).unwrap();
        std::fs::write(docs.join("manual.txt"), b"x").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        alt(&mut app, '!');
        type_text(&mut app, "cat do");
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let completed_dir = format!("cat docs{}", std::path::MAIN_SEPARATOR);
        let edit = app.prompt.as_ref().expect("expected shell prompt");
        assert!(matches!(edit.kind, DiredPromptKind::ShellCommand));
        let input = &edit.input;
        let cursor = &edit.cursor;
        let selected = &edit.selected;
        let candidates = &edit.candidates;
        let _ = (input, cursor, selected, candidates);
        assert_eq!(input, &completed_dir);
        assert_eq!(*cursor, completed_dir.chars().count());
        assert_eq!(
            candidates,
            &[format!("docs{}manual.txt", std::path::MAIN_SEPARATOR)]
        );

        type_text(&mut app, "ma");
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let edit = app.prompt.as_ref().expect("expected shell prompt");
        assert!(matches!(edit.kind, DiredPromptKind::ShellCommand));
        let input = &edit.input;
        let cursor = &edit.cursor;
        let selected = &edit.selected;
        let candidates = &edit.candidates;
        let _ = (input, cursor, selected, candidates);
        assert_eq!(
            input,
            &format!("cat docs{}manual.txt ", std::path::MAIN_SEPARATOR)
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn shell_command_tab_selection_and_path_like_command_words() {
        let dir = temp_dir("shell-complete-selection");
        std::fs::write(dir.join("alpha.txt"), b"a").unwrap();
        std::fs::write(dir.join("beta.txt"), b"b").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        alt(&mut app, '!');
        type_text(&mut app, "cat ");
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let edit = app.prompt.as_ref().expect("expected shell prompt");
        assert!(matches!(edit.kind, DiredPromptKind::ShellCommand));
        let input = &edit.input;
        let cursor = &edit.cursor;
        let selected = &edit.selected;
        let candidates = &edit.candidates;
        let _ = (input, cursor, selected, candidates);
        assert_eq!(input, "cat ");
        assert_eq!(candidates, &["alpha.txt", "beta.txt"]);

        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let edit = app.prompt.as_ref().expect("expected shell prompt");
        assert!(matches!(edit.kind, DiredPromptKind::ShellCommand));
        let input = &edit.input;
        let cursor = &edit.cursor;
        let selected = &edit.selected;
        let candidates = &edit.candidates;
        let _ = (input, cursor, selected, candidates);
        assert_eq!(input, "cat alpha.txt ");

        press(&mut app, 'x');
        ctrl(&mut app, 'a');
        ctrl(&mut app, 'k');
        type_text(&mut app, "./al");
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let edit = app.prompt.as_ref().expect("expected shell prompt");
        assert!(matches!(edit.kind, DiredPromptKind::ShellCommand));
        let input = &edit.input;
        let cursor = &edit.cursor;
        let selected = &edit.selected;
        let candidates = &edit.candidates;
        let _ = (input, cursor, selected, candidates);
        assert_eq!(input, "./alpha.txt ");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(windows)]
    #[test]
    fn shell_command_tab_completes_commands_in_the_shell_directory() {
        let dir = temp_dir("shell-complete-command");
        std::fs::write(dir.join("mytool.cmd"), b"@echo off\r\n").unwrap();
        let mut config = Config::default();
        config.shell.program = shell::ShellProgram::Cmd;
        let mut app = App::new(config);
        app.open_dired(dir.clone());

        alt(&mut app, '!');
        type_text(&mut app, "myt");
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let edit = app.prompt.as_ref().expect("expected shell prompt");
        assert!(matches!(edit.kind, DiredPromptKind::ShellCommand));
        let input = &edit.input;
        let cursor = &edit.cursor;
        let selected = &edit.selected;
        let candidates = &edit.candidates;
        let _ = (input, cursor, selected, candidates);
        assert_eq!(input, "mytool.cmd ");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(windows)]
    #[test]
    fn shell_command_tab_completes_powershell_cmdlets() {
        let dir = temp_dir("shell-complete-powershell");
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        alt(&mut app, '!');
        type_text(&mut app, "Compress-Ar");
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let edit = app.prompt.as_ref().expect("expected shell prompt");
        assert!(matches!(edit.kind, DiredPromptKind::ShellCommand));
        let input = &edit.input;
        let cursor = &edit.cursor;
        let selected = &edit.selected;
        let candidates = &edit.candidates;
        let _ = (input, cursor, selected, candidates);
        assert_eq!(input, "Compress-Archive ");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(windows)]
    #[test]
    fn shell_command_tab_on_an_empty_prefix_lists_powershell_commands() {
        let dir = temp_dir("shell-complete-powershell-empty");
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        alt(&mut app, '!');
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let edit = app.prompt.as_ref().expect("expected shell prompt");
        assert!(matches!(edit.kind, DiredPromptKind::ShellCommand));
        let input = &edit.input;
        let cursor = &edit.cursor;
        let selected = &edit.selected;
        let candidates = &edit.candidates;
        let _ = (input, cursor, selected, candidates);
        assert!(!candidates.is_empty());
        assert!(app.powershell_commands.as_ref().is_some_and(|names| names
            .iter()
            .any(|name| name.eq_ignore_ascii_case("Compress-Archive"))));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(windows)]
    #[test]
    fn powershell_completion_worker_lives_only_while_the_prompt_is_open() {
        let dir = temp_dir("shell-complete-worker");
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        alt(&mut app, '!');
        assert!(app.powershell_completer.is_some());
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.powershell_completer.is_none());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(windows)]
    #[test]
    fn shell_command_tab_completes_powershell_parameters() {
        let dir = temp_dir("shell-complete-powershell-parameter");
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        alt(&mut app, '!');
        type_text(&mut app, "Get-ChildItem -Pa");
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let edit = app.prompt.as_ref().expect("expected shell prompt");
        assert!(matches!(edit.kind, DiredPromptKind::ShellCommand));
        let input = &edit.input;
        let cursor = &edit.cursor;
        let selected = &edit.selected;
        let candidates = &edit.candidates;
        let _ = (input, cursor, selected, candidates);
        assert_eq!(input, "Get-ChildItem -Path ");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(windows)]
    #[test]
    fn shell_command_tab_completes_powershell_parameter_values() {
        let dir = temp_dir("shell-complete-powershell-value");
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        alt(&mut app, '!');
        type_text(&mut app, "Get-ChildItem -ErrorAction Si");
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let edit = app.prompt.as_ref().expect("expected shell prompt");
        assert!(matches!(edit.kind, DiredPromptKind::ShellCommand));
        let input = &edit.input;
        let cursor = &edit.cursor;
        let selected = &edit.selected;
        let candidates = &edit.candidates;
        let _ = (input, cursor, selected, candidates);
        assert_eq!(input, "Get-ChildItem -ErrorAction SilentlyContinue ");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(windows)]
    #[test]
    fn shell_command_tab_completes_quoted_powershell_paths() {
        let dir = temp_dir("shell-complete-powershell-quoted");
        let spaced = dir.join("space dir");
        std::fs::create_dir(&spaced).unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        alt(&mut app, '!');
        type_text(
            &mut app,
            &format!("Get-ChildItem -Path \"{}", spaced.display()),
        );
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let expected = format!("Get-ChildItem -Path \"{}", spaced.display());
        let edit = app.prompt.as_ref().expect("expected shell prompt");
        assert!(matches!(edit.kind, DiredPromptKind::ShellCommand));
        let input = &edit.input;
        let cursor = &edit.cursor;
        let selected = &edit.selected;
        let candidates = &edit.candidates;
        let _ = (input, cursor, selected, candidates);
        assert_eq!(input, &format!("{expected}\\\""));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(windows)]
    #[test]
    fn shell_command_tab_uses_git_bash_paths() {
        let dir = temp_dir("shell-complete-gitbash-paths");
        let docs = dir.join("docs");
        std::fs::create_dir(&docs).unwrap();
        std::fs::write(docs.join("manual.txt"), b"x").unwrap();
        let mut config = Config::default();
        config.shell.program = shell::ShellProgram::GitBash;
        let mut app = App::new(config);
        app.open_dired(dir.clone());

        alt(&mut app, '!');
        type_text(&mut app, "cat do");
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let edit = app.prompt.as_ref().expect("expected shell prompt");
        assert!(matches!(edit.kind, DiredPromptKind::ShellCommand));
        let input = &edit.input;
        let cursor = &edit.cursor;
        let selected = &edit.selected;
        let candidates = &edit.candidates;
        let _ = (input, cursor, selected, candidates);
        assert_eq!(input, "cat docs/");
        assert_eq!(candidates, &["docs/manual.txt"]);

        type_text(&mut app, "ma");
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let edit = app.prompt.as_ref().expect("expected shell prompt");
        assert!(matches!(edit.kind, DiredPromptKind::ShellCommand));
        let input = &edit.input;
        let cursor = &edit.cursor;
        let selected = &edit.selected;
        let candidates = &edit.candidates;
        let _ = (input, cursor, selected, candidates);
        assert_eq!(input, "cat docs/manual.txt ");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(windows)]
    #[test]
    fn git_bash_drive_paths_convert_to_windows() {
        assert_eq!(
            git_bash_path("/c/Users/sabetts"),
            Some(PathBuf::from("C:/Users/sabetts"))
        );
    }

    #[cfg(windows)]
    #[test]
    fn shell_command_tab_completes_git_bash_commands() {
        if shell::git_bash_root().is_none() {
            return;
        }
        let dir = temp_dir("shell-complete-gitbash-commands");
        let mut config = Config::default();
        config.shell.program = shell::ShellProgram::GitBash;
        let mut app = App::new(config);
        app.open_dired(dir.clone());

        alt(&mut app, '!');
        type_text(&mut app, "gre");
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let edit = app.prompt.as_ref().expect("expected shell prompt");
        assert!(matches!(edit.kind, DiredPromptKind::ShellCommand));
        let input = &edit.input;
        let cursor = &edit.cursor;
        let selected = &edit.selected;
        let candidates = &edit.candidates;
        let _ = (input, cursor, selected, candidates);
        assert!(
            input == "grep " || candidates.iter().any(|candidate| candidate == "grep"),
            "input={input:?} candidates={candidates:?}"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(windows)]
    #[test]
    fn m_bang_uses_the_configured_shell_profile() {
        let dir = temp_dir("shell-profile");
        let mut config = Config::default();
        config.shell.program = shell::ShellProgram::Cmd;
        let mut app = App::new(config);
        app.open_dired(dir.clone());

        enter_shell_command(&mut app, "echo one& echo two");
        wait_for_shell(&mut app);

        let message = app.message.as_deref().unwrap_or_default();
        assert!(message.contains("one"), "{message:?}");
        assert!(message.contains("two"), "{message:?}");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn shell_command_echoes_short_output() {
        let dir = temp_dir("shell-echo");
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        let origin = app.current;

        enter_shell_command(&mut app, "echo hello");
        wait_for_shell(&mut app);

        assert_eq!(app.current, origin);
        assert_eq!(app.windows.len(), 1);
        assert_eq!(app.message.as_deref(), Some("hello"));
        assert!(app.find_buffer(shell::OUTPUT_BUFFER).is_none());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn shell_prompt_shrinks_an_expanded_echo_area() {
        let dir = temp_dir("shell-echo-shrink");
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        enter_shell_command(&mut app, five_shell_lines());
        wait_for_shell(&mut app);
        assert!(app.find_buffer(shell::OUTPUT_BUFFER).is_none());
        assert_eq!(app.minibuffer_height(), 5);

        alt(&mut app, '!');
        assert!(matches!(
            app.prompt.as_ref().map(|edit| &edit.kind),
            Some(DiredPromptKind::ShellCommand)
        ));
        assert_eq!(app.minibuffer_height(), 1);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn shell_prompt_clears_previous_multiline_echo_output() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let dir = temp_dir("shell-echo-clear");
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();

        enter_shell_command(&mut app, five_shell_lines());
        wait_for_shell(&mut app);
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();

        alt(&mut app, '!');
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();

        let buffer = terminal.backend().buffer();
        let width = buffer.area.width as usize;
        let rows: Vec<String> = buffer
            .content()
            .chunks(width)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect())
            .collect();
        assert!(
            rows.iter().all(|row| !row.contains("one")),
            "stale shell output remained: {rows:#?}"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn shell_command_echo_does_not_touch_an_existing_output_buffer() {
        let dir = temp_dir("shell-echo-existing");
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        enter_shell_command(&mut app, many_shell_lines());
        wait_for_shell(&mut app);
        let idx = app.find_buffer(shell::OUTPUT_BUFFER).unwrap();

        enter_shell_command(&mut app, "echo hello");
        wait_for_shell(&mut app);
        assert_eq!(app.message.as_deref(), Some("hello"));
        assert_eq!(app.buffers[idx].buffer.len(), 6);
        assert!(app.buffers[idx].buffer.line_text(0).contains("one"));
        assert!(app.buffers[idx].buffer.line_text(5).contains("six"));

        enter_shell_command(&mut app, "exit 0");
        wait_for_shell(&mut app);
        assert_eq!(
            app.message.as_deref(),
            Some("(Shell command succeeded with no output)")
        );
        assert_eq!(app.buffers[idx].buffer.len(), 6);
        assert!(app.buffers[idx].buffer.line_text(5).contains("six"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn shell_command_shows_long_output_without_selecting_it() {
        let dir = temp_dir("shell-output");
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());
        let origin = app.current;

        enter_shell_command(&mut app, many_shell_lines());
        wait_for_shell(&mut app);

        let idx = app.find_buffer(shell::OUTPUT_BUFFER).unwrap();
        assert_eq!(app.current, origin);
        assert!(app.windows.iter().any(|window| window.buffer == idx));
        assert_eq!(app.buffers[idx].kind, Kind::Shell);
        assert!(!app.buffers[idx].buffer.editable());
        assert!(app.buffers[idx].buffer.line_text(0).contains("one"));
        assert!(app.buffers[idx].buffer.line_text(5).contains("six"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn shell_command_uses_its_own_history() {
        let dir = temp_dir("shell-history");
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        enter_shell_command(&mut app, "echo one");
        wait_for_shell(&mut app);
        alt(&mut app, '!');
        assert!(matches!(
            app.prompt.as_ref().map(|edit| &edit.kind),
            Some(DiredPromptKind::ShellCommand)
        ));

        alt(&mut app, 'p');
        let edit = app.prompt.as_ref().expect("expected shell prompt");
        assert!(matches!(edit.kind, DiredPromptKind::ShellCommand));
        let input = &edit.input;
        let cursor = &edit.cursor;
        let selected = &edit.selected;
        let candidates = &edit.candidates;
        let _ = (input, cursor, selected, candidates);
        assert_eq!(input, "echo one");
        assert_eq!(*cursor, input.chars().count());

        alt(&mut app, 'n');
        let edit = app.prompt.as_ref().expect("expected shell prompt");
        assert!(matches!(edit.kind, DiredPromptKind::ShellCommand));
        let input = &edit.input;
        let cursor = &edit.cursor;
        let selected = &edit.selected;
        let candidates = &edit.candidates;
        let _ = (input, cursor, selected, candidates);
        assert!(input.is_empty());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn shell_command_reports_failure_and_empty_success() {
        let dir = temp_dir("shell-status");
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        enter_shell_command(&mut app, "exit 7");
        wait_for_shell(&mut app);
        assert!(app
            .message
            .as_deref()
            .is_some_and(|message| message.contains("code 7")));
        assert!(app.find_buffer(shell::OUTPUT_BUFFER).is_none());

        enter_shell_command(&mut app, "exit 0");
        wait_for_shell(&mut app);
        assert_eq!(
            app.message.as_deref(),
            Some("(Shell command succeeded with no output)")
        );

        #[cfg(windows)]
        let failing = "Write-Output bad; exit 3";
        #[cfg(not(windows))]
        let failing = "echo bad; exit 3";
        enter_shell_command(&mut app, failing);
        wait_for_shell(&mut app);
        assert!(app
            .message
            .as_deref()
            .is_some_and(|message| message.contains("bad") && message.contains("code 3")));
        assert!(app.find_buffer(shell::OUTPUT_BUFFER).is_none());
        assert_eq!(app.minibuffer_height(), 2);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn c_g_cancels_a_foreground_shell_command() {
        let dir = temp_dir("shell-cancel-foreground");
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        enter_shell_command(&mut app, long_shell_command());
        assert!(app.shell_job.is_some());
        assert_eq!(
            app.message,
            Some(format!("Shell command: {}", long_shell_command()))
        );
        assert_eq!(app.message_cursor(), Some(0));
        ctrl(&mut app, 'g');

        assert!(app.shell_job.is_none());
        assert!(app.find_buffer(shell::OUTPUT_BUFFER).is_none());
        assert_eq!(app.message.as_deref(), Some("Shell command canceled"));
        assert!(app.message_cursor().is_none());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn background_shell_command_survives_c_g_until_its_buffer_is_killed() {
        let dir = temp_dir("shell-background");
        let mut app = App::new(Config::default());
        app.shell_foreground_wait = Duration::from_millis(20);
        app.open_dired(dir.clone());

        enter_shell_command(&mut app, long_shell_command());
        wait_for_shell_background(&mut app);
        let idx = app.find_buffer(shell::OUTPUT_BUFFER).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !app.buffers[idx].buffer.line_text(0).contains("started") {
            assert!(Instant::now() < deadline, "shell output never arrived");
            app.poll_shell_job();
            std::thread::sleep(Duration::from_millis(5));
        }

        ctrl(&mut app, 'g');
        assert!(app.shell_job.is_some());
        assert!(app.find_buffer(shell::OUTPUT_BUFFER).is_some());

        kill_buffer_prompt(&mut app, shell::OUTPUT_BUFFER);
        assert!(matches!(
            app.prompt.as_ref().map(|edit| &edit.kind),
            Some(DiredPromptKind::Confirm { .. })
        ));
        answer(&mut app, "no");
        assert!(app.shell_job.is_some());
        assert!(app.find_buffer(shell::OUTPUT_BUFFER).is_some());

        kill_buffer_prompt(&mut app, shell::OUTPUT_BUFFER);
        assert!(matches!(
            app.prompt.as_ref().map(|edit| &edit.kind),
            Some(DiredPromptKind::Confirm { .. })
        ));
        answer(&mut app, "yes");
        assert!(app.shell_job.is_none());
        assert!(app.find_buffer(shell::OUTPUT_BUFFER).is_none());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(windows)]
    #[test]
    fn wdired_handles_case_only_renames() {
        let dir = temp_dir("wdired-case");
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        let mut app = App::new(Config::default());
        app.open_dired(dir.clone());

        ctrl_x(&mut app, 'q');
        replace_wdired_name(&mut app, "A.txt");
        ctrl(&mut app, 'c');
        ctrl(&mut app, 'c');

        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(names.contains(&"A.txt".to_string()));
        assert!(!names.contains(&"a.txt".to_string()));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn meta_dollar_opens_choices_in_scratch() {
        let mut app = App::new(Config::default());
        let scratch = app.find_buffer("*scratch*").unwrap();
        app.switch_to(scratch);
        app.buffers[scratch]
            .buffer
            .set_content(vec![Line::plain("helllo world")]);
        app.buffers[scratch].buffer.set_point(Pos::new(0, 6));
        app.handle_key(KeyEvent::new(KeyCode::Char('$'), KeyModifiers::ALT));
        assert!(app.spell_session.is_some());
        assert!(app.buffers.iter().any(|b| b.kind == Kind::Choices));
        assert!(app.windows.len() > 1);
        let expected = app
            .spell_session
            .as_ref()
            .unwrap()
            .choice('0')
            .unwrap()
            .to_string();
        app.handle_key(KeyEvent::new(KeyCode::Char('0'), KeyModifiers::NONE));
        assert_eq!(
            app.buffers[scratch].buffer.line_text(0),
            expected + " world"
        );
        assert!(app.spell_session.is_none());
        assert_eq!(app.windows.len(), 1);
    }

    #[test]
    fn meta_dollar_space_keeps_the_word_in_scratch() {
        let mut app = App::new(Config::default());
        let scratch = app.find_buffer("*scratch*").unwrap();
        app.switch_to(scratch);
        app.buffers[scratch]
            .buffer
            .set_content(vec![Line::plain("helllo")]);
        app.buffers[scratch].buffer.set_point(Pos::new(0, 6));
        app.handle_key(KeyEvent::new(KeyCode::Char('$'), KeyModifiers::ALT));
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
        assert_eq!(app.buffers[scratch].buffer.line_text(0), "helllo");
        assert!(app.spell_session.is_none());
    }
}
