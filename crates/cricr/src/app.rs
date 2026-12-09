//! Application state and the event loop.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use chrono::{DateTime, Datelike, Local, TimeZone};
use crossterm::event::{Event as TermEvent, KeyEventKind, MouseButton, MouseEvent, MouseEventKind};
use ratatui::backend::Backend;
use ratatui::layout::Rect;
use ratatui::Terminal;
use tokio::sync::mpsc;

use cricr_irc::commands::{self, LocalCommand, ParsedInput};
use cricr_irc::message::Tag;
use cricr_irc::{ClientCommand, ClientConfig, ClientHandle, Event};

use crate::config::Config;
use crate::history;
use crate::mirc;
use emacs::arg::ArgState;
use emacs::buffer::{extract_url, Buffer, Color, Line, Pos, Span, Style};
use emacs::input::History;
use emacs::keymap::{self, Action};
use emacs::kill::{KillOutcome, KillState};
use emacs::kmacro::Kmacro;
use emacs::search::{Search, SearchDirection};
use emacs::spell::{Checker, SpellSession};
use emacs::state::{Dabbrev, LastCommand};
use emacs::theme::Theme;
use emacs::window::{
    capture_view, restore_view, sensible_split_axis, Divider, SplitAxis, Window, WindowDirection,
    WindowHistoryEntry, WindowId, WindowSet, WindowTree, WindowView,
};

/// What kind of conversation a buffer represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Server,
    Channel,
    Query,
    /// A free text buffer (no prompt), like Emacs's `*scratch*`.
    Scratch,
    /// The `*Help*` buffer (also a free text buffer, but killable).
    Help,
    /// The temporary `*Choices*` buffer used by `M-$`.
    Choices,
}

/// What an active minibuffer prompt is asking for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CricrPromptKind {
    SwitchBuffer {
        other_window: bool,
    },
    BrowseUrl,
    /// Set the channel topic; the current topic is shown as a default
    /// (`C-c C-t`).
    Topic {
        default: String,
    },
    /// Kill (and part from) a buffer chosen from a list (`C-x k`).
    KillBuffer,
    /// Type a replacement for the active `M-$` session.
    SpellReplace,
}

/// The active minibuffer prompt, if any.
pub type Prompt = Option<emacs::prompt::PromptEdit<CricrPromptKind>>;

/// A pending multi-key prefix (`C-x`, `C-c`, or `C-c C-f`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Prefix {
    #[default]
    None,
    CtrlX,
    /// `C-x 4` (`C-x 4 b`).
    CtrlX4,
    CtrlC,
    CtrlCF,
    Help,
    /// `M-g` (window movement and numbering).
    MetaG,
}

/// Where `C-l` (`recenter-top-bottom`) put point's line last.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecenterPos {
    Middle,
    Top,
    Bottom,
}

/// One connection's shared state.
pub struct ServerState {
    pub name: String,
    pub handle: ClientHandle,
    pub our_nick: String,
    pub connected: bool,
    pub buffer: usize,
    /// Template used to (re)spawn the connection (channels are refreshed from
    /// `channels` on each attempt).
    client_config: ClientConfig,
    /// Channels we are currently joined to, and thus rejoin after a reconnect.
    channels: BTreeSet<String>,
    /// Failed reconnect attempts since the last successful connection.
    attempt: u32,
    /// When the next reconnect attempt is due, if one is scheduled.
    next_at: Option<Instant>,
}

/// One entry in a buffer's logical (unwrapped) scrollback log, used by the
/// on-disk history cache.
#[derive(Debug, Clone)]
pub struct HistoryLine {
    pub time: i64,
    pub line: Line,
}

/// One buffer (target).
pub struct Chan {
    pub server: usize,
    pub target: String,
    pub kind: Kind,
    pub buffer: Buffer,
    /// Unwrapped logical lines not yet written to the history cache
    /// (channel/query only). The on-disk cache is append-only and grows
    /// without bound; this only holds the lines awaiting the next flush.
    pub history: Vec<HistoryLine>,
    /// Whether `history` has lines not yet written to disk.
    pub history_dirty: bool,
    pub nicks: Vec<String>,
    pub unread: usize,
    /// Whether our nick was mentioned since the last visit.
    pub mentioned: bool,
    /// Row of the first unread line since the last visit.
    pub first_unread: Option<usize>,
    /// Row of the inserted "read up to here" separator line, if present.
    pub marker_row: Option<usize>,
    /// Set when the unread separator was created/moved by the idle rule while
    /// this buffer was the one being viewed (so the terminal title badges it).
    idle_marked: bool,
    /// When set, activity in this buffer is not tracked (`C-c C-i`).
    pub ignore_activity: bool,
    /// Monotonic stamp of the most recent activity, for mode-line ordering.
    pub last_activity: u64,
    /// When this buffer last saw activity, for the idle-based unread marker.
    last_activity_at: Instant,
    /// Monotonic stamp of the most recent visit, for buffer-list ordering.
    pub last_visited: u64,
    /// Last timestamp printed, so repeats can be blanked.
    last_timestamp: String,
    /// Year*12 + month of the last line seen, for month date separators.
    last_month: Option<i32>,
    /// Width the buffer's scrollback is currently wrapped at.
    pub wrap_width: usize,
    pub topic: Option<String>,
    /// Whether contiguous JOIN/PART/QUIT lines should be merged (channels only).
    compress: bool,
    /// The open run of mergeable event lines at the tail of the buffer.
    tail_run: Option<TailRun>,
}

/// The trailing run of JOIN/PART/QUIT lines being compressed into one line.
struct TailRun {
    /// Canonical lowercase nick with status prefixes stripped, for matching.
    nick_key: String,
    /// `month_index` of the run's first line; runs never cross a month.
    month: i32,
    /// Timestamp prefix captured from the first line (e.g. `"12:34 "`).
    prefix: String,
    /// The buffer's timestamp-dedup state at the run's first line, restored
    /// when a later event is merged so a new minute doesn't leak into the
    /// next line's prefix.
    last_timestamp: String,
    /// Summary head without reasons, e.g. `"*** alice JOIN PART"`.
    head: String,
    /// The exact unwrapped line currently displayed for this run.
    line: Line,
}

impl emacs::registry::VisitOrder for Chan {
    fn last_visited(&self) -> u64 {
        self.last_visited
    }
}

impl emacs::registry::Named for Chan {
    fn name(&self) -> &str {
        &self.target
    }
}

pub struct CricrKillData {
    replacements: Vec<(WindowId, Option<WindowHistoryEntry>)>,
}

impl emacs::registry::BufferHost for App {
    type KillData = CricrKillData;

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

    fn before_switch(&mut self, old: usize, _new: usize) {
        self.save_active_view();
        if !self.in_next_active {
            // Switching any other way ends a `C-c C-SPC` run.
            self.next_active_origin = None;
        }
        // Leaving a buffer: its unread separator has been seen.
        self.remove_marker(old);
    }

    fn after_switch(&mut self, _old: usize, new: usize) {
        self.buffers[new].unread = 0;
        self.buffers[new].mentioned = false;
        // Follow the newest output only if we were already at the end there;
        // otherwise leave point where the user last had it.
        if self.buffers[new].buffer.at_end() {
            self.buffers[new].buffer.end_of_buffer();
        }
        let view = capture_view(&self.buffers[new].buffer);
        self.set_window_buffer(self.active_window_id(), new, view);
    }

    fn prepare_kill(&mut self, idx: usize) -> Result<Self::KillData, String> {
        let kind = self.buffers[idx].kind;
        let server = self.buffers[idx].server;
        let target = self.buffers[idx].target.clone();
        match kind {
            Kind::Server => return Err("Cannot kill a server buffer".to_string()),
            Kind::Scratch => return Err("Cannot kill *scratch*".to_string()),
            Kind::Choices => return Err("Cannot kill *Choices*".to_string()),
            Kind::Channel => {
                self.send(
                    server,
                    ClientCommand::Part {
                        channel: target,
                        reason: None,
                    },
                );
            }
            Kind::Query | Kind::Help => {}
        }
        // Preserve the latest lines before the buffer (and its log) goes away.
        if self.buffers[idx].history_dirty {
            if let Some(dir) = self.history_dir.clone() {
                self.save_history_buffer(&dir, idx);
            }
        }
        self.save_active_view();
        let replacements = self.windows.kill_replacements(idx, self.buffers.len());
        Ok(CricrKillData { replacements })
    }

    fn set_message(&mut self, message: String) {
        self.message = Some(message);
    }

    fn remove_entry(&mut self, idx: usize) {
        self.buffers.remove(idx);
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
            self.buffers[buffer].unread = 0;
            self.buffers[buffer].mentioned = false;
            self.next_active_origin = None;
            self.visit_seq += 1;
            self.buffers[buffer].last_visited = self.visit_seq;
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
            CricrPromptKind::SwitchBuffer { .. } => self.switch_candidates(&edit.input).len(),
            CricrPromptKind::BrowseUrl => self.url_candidates(&edit.input).len(),
            CricrPromptKind::KillBuffer => self.kill_candidates(&edit.input).len(),
            CricrPromptKind::Topic { .. } => 0,
            CricrPromptKind::SpellReplace => 0,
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
        if self.spell_session.is_none() {
            self.message = Some("Quit".to_string());
        }
    }

    fn prompt_commit(&mut self) {
        App::commit_prompt(self);
    }

    fn prompt_enter_blocked(&self) -> bool {
        self.rapid_key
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
        App::prompt_upcase_word(self);
    }

    fn prompt_downcase_word(&mut self) {
        App::prompt_downcase_word(self);
    }

    fn prompt_capitalize_word(&mut self) {
        App::prompt_capitalize_word(self);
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

    fn prompt_dabbrev_expand(&mut self) {
        App::prompt_dabbrev_expand(self);
    }

    fn prompt_dabbrev_complete(&mut self) {
        App::prompt_dabbrev_complete(self);
    }

    fn prompt_recenter(&mut self) {
        self.recenter(None);
    }

    fn prompt_exchange_point_and_mark(&mut self) {
        App::prompt_exchange_point_and_mark(self);
    }
}

/// A quiet spell after which activity in the buffer you are already viewing
/// still gets an unread separator, so returning to the terminal shows where
/// output resumed.
const IDLE_MARK: Duration = Duration::from_secs(5 * 60);

/// How long a detected paste keeps folding newlines. On Windows bracketed
/// paste is unavailable, so a pasted newline arrives as a plain Enter key
/// press; a burst that carries a newline *followed by more input* is a paste,
/// and this latch keeps a paste split across drains folding.
const PASTE_LATCH: Duration = Duration::from_millis(30);

/// How long to wait before echoing an incomplete prefix key (`C-c-`), like
/// Emacs's `echo-keystrokes` (default one second).
const PREFIX_ECHO_DELAY: Duration = Duration::from_secs(1);

/// How many matching URLs the browse prompt offers at once.
const URL_CANDIDATE_LIMIT: usize = 20;

/// Wrapped rows moved by one mouse-wheel notch (Emacs `mouse-wheel-scroll-amount`).
const WHEEL_LINES: usize = 5;

/// Service nicks whose messages go to an existing query buffer, or the server
/// buffer when no such buffer exists.
const SERVICE_NICKS: &[&str] = &["NickServ", "SaslServ"];

const COMMANDS: &[&str] = &[
    "/msg",
    "/query",
    "/me",
    "/join",
    "/part",
    "/nick",
    "/quit",
    "/topic",
    "/mode",
    "/kick",
    "/invite",
    "/nickserv",
    "/ns",
    "/whois",
    "/who",
    "/names",
    "/away",
    "/quote",
    "/close",
    "/clear",
    "/disconnect",
    "/reconnect",
    "/buffer",
];

/// The buffer's screen rectangle and first visible buffer row on the last
/// draw, used to map mouse coordinates back to text.
#[derive(Debug, Clone, Copy)]
pub struct Viewport {
    pub area: Rect,
    pub top: usize,
    pub prompt_row: usize,
}

/// Top-level application.
pub struct App {
    pub config: Config,
    pub servers: Vec<ServerState>,
    pub buffers: Vec<Chan>,
    pub current: usize,
    pub history: History,
    pub search: Search,
    pub message: Option<String>,
    /// Candidates from `dabbrev-completion`, shown until the next keystroke.
    pub completions: Option<Vec<String>>,
    pub kills: KillState,
    /// Height (in rows) of the buffer view, from the last draw.
    pub viewport_rows: usize,
    /// Width (in columns) of the active window, from the last draw.
    pub viewport_cols: usize,
    /// Screen geometry from the last draw, for mouse hit-testing.
    viewport: Option<Viewport>,
    windows: WindowSet,
    /// The active buffer index last painted, so a switch forces a full repaint.
    drawn_buffer: Option<usize>,
    /// Last mouse position, used to underline the URL under the pointer.
    pub mouse: Option<(u16, u16)>,
    /// Whether the terminal window currently has focus.
    focused: bool,
    /// Quiet spell after which activity in the current buffer is marked unread.
    idle_mark: Duration,
    /// In-progress `M-/` (dabbrev) expansion, for cycling.
    dabbrev: Option<Dabbrev>,
    /// While set, key events are treated as part of an in-progress paste.
    pasting_until: Option<Instant>,
    /// Whether the key currently being handled arrived in a paste burst.
    rapid_key: bool,
    pub scrollback: usize,
    pub fill_column: usize,
    pub theme: Theme,
    /// Colors used to draw the point, independent of the text under it.
    pub cursor_style: Style,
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
    /// Misspelled-word ranges (prompt-line columns) for live underlines.
    flyspell_ranges: Vec<(usize, usize)>,
    /// The input the ranges were computed from, so work is redone only on change.
    flyspell_input: String,
    /// Which buffer `flyspell_input` belongs to.
    flyspell_buffer: Option<usize>,
    /// Set after a failed dictionary load so it isn't retried every frame.
    flyspell_failed: bool,
    /// Height of the minibuffer during the current prompt, never shrinking as
    /// the candidate list narrows (extra rows are padded with blank lines).
    minibuffer_rows: u16,
    previous: usize,
    activity_seq: u64,
    visit_seq: u64,
    /// Buffer the current `C-c C-SPC` run started from, so the run can return
    /// there once every activity buffer has been visited.
    next_active_origin: Option<usize>,
    /// Set while `next_active` is switching, so `switch_to` knows not to end
    /// the run.
    in_next_active: bool,
    prefix: Prefix,
    /// A numeric argument being built (Emacs universal argument), if any.
    numeric_arg: Option<ArgState>,
    /// A numeric argument carried across a `C-x` prefix (`C-u 3 C-x e`).
    prefix_arg: Option<ArgState>,
    /// The keyboard macro being recorded or replayed (`C-x (`, `C-x e`).
    kmacro: Kmacro,
    /// A pending prefix key hint (`C-c-`), shown after an idle delay the way
    /// Emacs's `echo-keystrokes` does.
    prefix_echo: Option<(String, Instant)>,
    /// Whether this key follows an already-shown prefix echo, so the next
    /// hint in the sequence should update immediately instead of waiting.
    echo_immediate: bool,
    quoted: bool,
    last_command: LastCommand,
    /// Last position used by `C-l`, for cycling middle/top/bottom.
    recenter_pos: Option<RecenterPos>,
    /// Pending `M-w` indication: (position to restore, deadline).
    copy_flash: Option<(Pos, Instant)>,
    /// Row of the first line inserted by the most recent `push_line`.
    last_push_row: usize,
    /// Scrollback cache directory (`None` when history caching is disabled).
    history_dir: Option<PathBuf>,
    /// The terminal title last written, so it is only emitted when it changes.
    last_title: String,
    /// When dirty scrollback should next be flushed by the GUI timer loop.
    history_flush_at: Instant,
    /// Runtime used to spawn network tasks. `None` when no reactor is running
    /// (most unit tests, which never connect).
    runtime: Option<tokio::runtime::Handle>,
    event_tx: mpsc::UnboundedSender<(usize, Event)>,
}

impl App {
    pub fn new(config: Config, event_tx: mpsc::UnboundedSender<(usize, Event)>) -> Self {
        let scrollback = config.ui.scrollback_lines;
        let fill_column = config.ui.fill_column;
        let clipboard = config.ui.clipboard;
        let theme = Theme::for_background(config.ui.background);
        let cursor_style = Style::fg(Color::parse(&config.ui.cursor_fg).unwrap_or(Color::Black))
            .bg(Color::parse(&config.ui.cursor_bg).unwrap_or(Color::Yellow));
        let history_dir = history::dir(&config);
        let history_flush_at =
            Instant::now() + Duration::from_secs(config.history.sync_secs.max(1));
        let runtime = tokio::runtime::Handle::try_current().ok();
        let mut app = App {
            config,
            servers: Vec::new(),
            buffers: Vec::new(),
            current: 0,
            history: History::default(),
            search: Search::default(),
            message: None,
            completions: None,
            kills: KillState::new(clipboard),
            viewport_rows: 20,
            viewport_cols: 80,
            viewport: None,
            windows: WindowSet::empty(),
            drawn_buffer: None,
            mouse: None,
            focused: true,
            idle_mark: IDLE_MARK,
            dabbrev: None,
            pasting_until: None,
            rapid_key: false,
            scrollback,
            fill_column,
            theme,
            cursor_style,
            should_quit: false,
            prompt: None,
            spell: None,
            spell_session: None,
            spell_window: None,
            spell_total_rows: 0,
            flyspell_ranges: Vec::new(),
            flyspell_input: String::new(),
            flyspell_buffer: None,
            flyspell_failed: false,
            minibuffer_rows: 1,
            previous: 0,
            activity_seq: 0,
            visit_seq: 0,
            next_active_origin: None,
            in_next_active: false,
            prefix: Prefix::None,
            numeric_arg: None,
            prefix_arg: None,
            kmacro: Kmacro::default(),
            prefix_echo: None,
            echo_immediate: false,
            quoted: false,
            last_command: LastCommand::Other,
            recenter_pos: None,
            copy_flash: None,
            last_push_row: 0,
            history_dir,
            last_title: String::new(),
            history_flush_at,
            runtime,
            event_tx,
        };
        app.connect_all();
        // Emacs always has a *scratch* buffer; start there unless a server
        // buffer exists so connection output is visible immediately.
        let scratch = app.new_buffer(0, "*scratch*".to_string(), Kind::Scratch);
        app.buffers[scratch]
            .buffer
            .set_content(scratch_lines().into_iter().map(Line::plain).collect());
        app.current = app.servers.first().map(|s| s.buffer).unwrap_or(scratch);
        app.previous = scratch;
        app.windows = WindowSet::new(app.current, capture_view(&app.buffers[app.current].buffer));
        app
    }

    fn connect_all(&mut self) {
        let servers = self.config.servers.clone();
        for server in &servers {
            match self.config.client_config(server) {
                Ok(client_config) => {
                    let index = self.servers.len();
                    let buf = self.new_buffer(index, server.name.clone(), Kind::Server);
                    let channels = client_config.channels.iter().cloned().collect();
                    let handle = self.spawn_client_events(index, client_config.clone());
                    let our_nick = server
                        .nick
                        .clone()
                        .unwrap_or_else(|| self.config.defaults.nick.clone());
                    self.servers.push(ServerState {
                        name: server.name.clone(),
                        handle,
                        our_nick: our_nick.clone(),
                        connected: false,
                        buffer: buf,
                        client_config,
                        channels,
                        attempt: 0,
                        next_at: None,
                    });
                }
                Err(err) => {
                    let idx = self.new_buffer(0, "*cricr*".to_string(), Kind::Server);
                    self.buffers[idx]
                        .buffer
                        .push_plain(format!("*** Failed to configure {}: {err:#}", server.name));
                }
            }
        }
    }

    /// Spawn a connection task for `config` and forward its events under
    /// `server`.
    fn spawn_client_events(&self, server: usize, config: ClientConfig) -> ClientHandle {
        let (handle, rx) = cricr_irc::spawn(config);
        let forward = self.event_tx.clone();
        let task = async move {
            let mut rx = rx;
            while let Some(event) = rx.recv().await {
                let _ = forward.send((server, event));
            }
        };
        match &self.runtime {
            Some(runtime) => {
                runtime.spawn(task);
            }
            None => {
                tokio::spawn(task);
            }
        }
        handle
    }

    /// (Re)connect `server`, rejoining the channels we were in.
    fn spawn_connection(&mut self, server: usize) {
        let mut config = self.servers[server].client_config.clone();
        config.channels = self.servers[server].channels.iter().cloned().collect();
        let handle = self.spawn_client_events(server, config);
        self.servers[server].handle = handle;
        self.servers[server].connected = false;
        // Membership from the previous session is stale; NAMES repopulates it.
        for buf in self
            .buffers
            .iter_mut()
            .filter(|b| b.server == server && b.kind == Kind::Channel)
        {
            buf.nicks.clear();
        }
    }

    /// Schedule the next reconnect attempt for `server`, with exponential
    /// backoff, and report it in every buffer of the server.
    fn schedule_reconnect(&mut self, server: usize) {
        if !self.config.reconnect.enabled {
            return;
        }
        let attempt = self.servers[server].attempt + 1;
        self.servers[server].attempt = attempt;
        let delay = reconnect_delay(
            attempt,
            self.config.reconnect.initial_secs,
            self.config.reconnect.max_secs,
        );
        self.servers[server].next_at = Some(Instant::now() + Duration::from_secs_f64(delay));
        let name = self.servers[server].name.clone();
        let secs = (delay.round() as u64).max(1);
        let text = format!("Reconnecting to {name} in {secs}s (attempt {attempt})");
        self.broadcast_message(server, &text);
    }

    /// Earliest scheduled reconnect deadline across all servers, if any.
    fn next_reconnect_deadline(&self) -> Option<Instant> {
        self.servers.iter().filter_map(|s| s.next_at).min()
    }

    /// Start any reconnect attempts whose deadline has passed.
    fn run_due_reconnects(&mut self) {
        let now = Instant::now();
        let due: Vec<usize> = self
            .servers
            .iter()
            .enumerate()
            .filter(|(_, s)| s.next_at.is_some_and(|t| t <= now))
            .map(|(i, _)| i)
            .collect();
        for server in due {
            self.servers[server].next_at = None;
            self.spawn_connection(server);
        }
    }

    fn new_buffer(&mut self, server: usize, target: String, kind: Kind) -> usize {
        let mut buffer = if matches!(kind, Kind::Scratch | Kind::Help | Kind::Choices) {
            Buffer::text()
        } else {
            Buffer::with_prompt("> ")
        };
        buffer.set_prompt_style(self.theme.prompt);
        self.buffers.push(Chan {
            server,
            target,
            kind,
            buffer,
            history: Vec::new(),
            history_dirty: false,
            nicks: Vec::new(),
            unread: 0,
            mentioned: false,
            first_unread: None,
            marker_row: None,
            idle_marked: false,
            ignore_activity: false,
            last_activity: 0,
            last_activity_at: Instant::now(),
            last_visited: 0,
            last_timestamp: String::new(),
            last_month: None,
            wrap_width: self.fill_column,
            topic: None,
            compress: kind == Kind::Channel && self.config.ui.compress_events,
            tail_run: None,
        });
        let idx = self.buffers.len() - 1;
        self.load_cached_history(idx);
        idx
    }

    /// Preload a channel/query buffer from the history cache, if enabled.
    fn load_cached_history(&mut self, idx: usize) {
        let Some(dir) = self.history_dir.clone() else {
            return;
        };
        if !matches!(self.buffers[idx].kind, Kind::Channel | Kind::Query) {
            return;
        }
        let Some(server) = self.servers.get(self.buffers[idx].server) else {
            return;
        };
        let server = server.name.clone();
        let target = self.buffers[idx].target.clone();
        // Only the visible tail is needed for display; the file keeps growing.
        let entries = history::load(&dir, &server, &target, self.scrollback.max(1));
        if entries.is_empty() {
            return;
        }
        // Merge runs of JOIN/PART/QUIT for display without rewriting the cache.
        let entries = if self.buffers[idx].kind == Kind::Channel && self.buffers[idx].compress {
            compress_history_entries(entries)
        } else {
            entries
        };
        // Render/re-wrap in order so the timestamp column dedups as it did live.
        self.buffers[idx].tail_run = None;
        self.buffers[idx].last_timestamp.clear();
        self.buffers[idx].last_month = None;
        let wrap_width = self.buffers[idx].wrap_width;
        let mut wrapped: Vec<Line> = Vec::new();
        for (time, body) in entries {
            if let Some(marker) = self.take_date_marker(idx, time) {
                wrapped.push(marker);
            }
            let line = self.render_log_line(idx, time, &body);
            wrapped.extend(line.wrap(wrap_width));
        }
        let had_history = !wrapped.is_empty();
        self.buffers[idx].buffer.load_scrollback(wrapped);
        // Cap the visible scrollback (the cache itself is not truncated).
        self.trim_scrollback(idx);
        if had_history {
            // Separate the preloaded history from anything that arrives next,
            // so it's clear where the cached history ends.
            let row = self.buffers[idx].buffer.last_row();
            let marker = self.marker_line(idx);
            self.buffers[idx].buffer.insert_line(row, marker);
            self.buffers[idx].marker_row = Some(row);
            self.buffers[idx].first_unread = Some(row + 1);
        }
    }

    /// Write every dirty channel/query buffer's scrollback to disk.
    fn save_all_history(&mut self) {
        let Some(dir) = self.history_dir.clone() else {
            return;
        };
        let indices: Vec<usize> = self
            .buffers
            .iter()
            .enumerate()
            .filter(|(_, b)| b.history_dirty && matches!(b.kind, Kind::Channel | Kind::Query))
            .map(|(i, _)| i)
            .collect();
        for idx in indices {
            self.save_history_buffer(&dir, idx);
        }
    }

    fn save_history_buffer(&mut self, dir: &Path, idx: usize) {
        let Some(server) = self
            .servers
            .get(self.buffers[idx].server)
            .map(|s| s.name.clone())
        else {
            return;
        };
        let target = self.buffers[idx].target.clone();
        let entries: Vec<history::Entry> = self.buffers[idx]
            .history
            .iter()
            .map(|h| (h.time, line_body(&h.line)))
            .collect();
        // The cache is append-only, so only the lines added since the last
        // flush need writing; they are then dropped from memory.
        match history::append(dir, &server, &target, &entries) {
            Ok(()) => {
                self.buffers[idx].history.clear();
                self.buffers[idx].history_dirty = false;
            }
            Err(err) => {
                // Leave the lines (and the dirty flag) so the next flush retries.
                self.message = Some(format!("Could not write history for {target}: {err}"));
            }
        }
    }

    // ---- accessors ---------------------------------------------------------

    pub fn current(&self) -> &Chan {
        &self.buffers[self.current]
    }

    pub fn current_mut(&mut self) -> &mut Chan {
        let i = self.current;
        &mut self.buffers[i]
    }

    fn our_nick(&self, server: usize) -> String {
        self.servers
            .get(server)
            .map(|s| s.our_nick.clone())
            .unwrap_or_default()
    }

    fn find_buffer(&self, server: usize, target: &str, kind: Kind) -> Option<usize> {
        self.buffers
            .iter()
            .position(|b| b.server == server && b.target == target && b.kind == kind)
    }

    /// Find a query buffer by service nick, ignoring case (`/msg nickserv` may
    /// create `nickserv` while the server sends from `NickServ`).
    fn find_query_buffer(&self, server: usize, target: &str) -> Option<usize> {
        self.buffers.iter().position(|b| {
            b.server == server && b.kind == Kind::Query && b.target.eq_ignore_ascii_case(target)
        })
    }

    /// Whether `nick` is a network service (NickServ, SaslServ, or the
    /// configured NickServ service name).
    fn is_service_nick(&self, server: usize, nick: &str) -> bool {
        if SERVICE_NICKS.iter().any(|s| nick.eq_ignore_ascii_case(s)) {
            return true;
        }
        self.servers
            .get(server)
            .and_then(|s| s.client_config.nickserv.as_ref())
            .is_some_and(|ns| nick.eq_ignore_ascii_case(&ns.service))
    }

    fn ensure_buffer(&mut self, server: usize, target: String, kind: Kind) -> usize {
        if let Some(i) = self.find_buffer(server, &target, kind) {
            return i;
        }
        self.new_buffer(server, target, kind)
    }

    fn push_line(&mut self, buf: usize, line: Line) {
        // Any ordinary line ends a run of mergeable event lines.
        self.buffers[buf].tail_run = None;
        self.record_history(buf, &line);
        self.emit_display(buf, &line);
    }

    /// Append a logical line to the on-disk history cache (channel/query only).
    /// This always receives the *raw* line, so the history v1 format is
    /// unchanged even when the display merges event lines.
    fn record_history(&mut self, buf: usize, line: &Line) {
        if self.history_dir.is_some()
            && matches!(self.buffers[buf].kind, Kind::Channel | Kind::Query)
        {
            let time = line.time.unwrap_or_else(now_epoch);
            self.buffers[buf].history.push(HistoryLine {
                time,
                line: line.clone(),
            });
            self.buffers[buf].history_dirty = true;
        }
    }

    /// Insert a date separator when the month changes, then wrap and append
    /// `line` to the display buffer.
    fn emit_display(&mut self, buf: usize, line: &Line) {
        if let Some(time) = line.time {
            if matches!(self.buffers[buf].kind, Kind::Channel | Kind::Query) {
                if let Some(marker) = self.take_date_marker(buf, time) {
                    self.buffers[buf].buffer.push_line(marker);
                }
            }
        }
        self.last_push_row = self.buffers[buf].buffer.len().saturating_sub(1);
        let wrap_width = self.buffers[buf].wrap_width;
        for wrapped in line.wrap(wrap_width) {
            self.buffers[buf].buffer.push_line(wrapped);
        }
        self.trim_scrollback(buf);
    }

    /// Push a JOIN/PART/QUIT line, merging it into the trailing run of events
    /// from the same nick when `compress_events` is enabled.
    fn push_event_line(&mut self, buf: usize, line: Line, nick: &str, response: &str) {
        self.record_history(buf, &line);
        if self.buffers[buf].kind != Kind::Channel || !self.buffers[buf].compress {
            self.buffers[buf].tail_run = None;
            self.emit_display(buf, &line);
            return;
        }
        let time = line.time.unwrap_or_else(now_epoch);
        let month = month_index(time);
        let nick_key = strip_prefixes(nick).to_ascii_lowercase();
        let continues = self.buffers[buf]
            .tail_run
            .as_ref()
            .is_some_and(|run| run.nick_key == nick_key && run.month == month);
        if continues {
            let (prefix, head, old_line, run_ts) = {
                let run = self.buffers[buf].tail_run.as_mut().unwrap();
                run.head.push(' ');
                run.head.push_str(response);
                (
                    run.prefix.clone(),
                    run.head.clone(),
                    run.line.clone(),
                    run.last_timestamp.clone(),
                )
            };
            let merged = self.event_summary_line(prefix, head, time);
            self.replace_tail_line(buf, &old_line, &merged);
            if let Some(run) = self.buffers[buf].tail_run.as_mut() {
                run.line = merged;
            }
            // Undo the dedup state the discarded raw line advanced.
            self.buffers[buf].last_timestamp = run_ts;
            return;
        }
        // Start a new run: show the raw line (with its reason) as it arrives.
        self.buffers[buf].tail_run = None;
        let prefix = line
            .spans
            .first()
            .map(|span| span.text.clone())
            .unwrap_or_default();
        let head = format!("*** {nick} {response}");
        self.emit_display(buf, &line);
        let last_timestamp = self.buffers[buf].last_timestamp.clone();
        self.buffers[buf].tail_run = Some(TailRun {
            nick_key,
            month,
            prefix,
            last_timestamp,
            head,
            line,
        });
    }

    /// Replace the display rows of the current tail line with `merged`.
    fn replace_tail_line(&mut self, buf: usize, old_line: &Line, merged: &Line) {
        let wrap_width = self.buffers[buf].wrap_width;
        let rows = old_line.wrap(wrap_width).len();
        for _ in 0..rows {
            let prompt = self.buffers[buf].buffer.last_row();
            if prompt == 0 {
                break;
            }
            self.buffers[buf].buffer.remove_line(prompt - 1);
        }
        let start = self.buffers[buf].buffer.last_row();
        for wrapped in merged.wrap(wrap_width) {
            self.buffers[buf].buffer.push_line(wrapped);
        }
        self.last_push_row = start;
        self.trim_scrollback(buf);
    }

    /// A merged event line: `*** nick JOIN PART ...` in the server face.
    fn event_summary_line(&self, prefix: String, head: String, time: i64) -> Line {
        let indent = prefix.chars().count() + head.chars().count();
        let mut line = Line::from_spans(vec![
            Span::new(prefix, self.theme.timestamp),
            Span::new(head.clone(), self.theme.server),
        ])
        .indented(indent)
        .with_source(head);
        line.time = Some(time);
        line
    }

    /// Record `time` as the buffer's latest month and return a date separator
    /// line when it differs from the previous one. The first line of a buffer
    /// gets no separator (only month *changes* are marked).
    fn take_date_marker(&mut self, buf: usize, time: i64) -> Option<Line> {
        let month = month_index(time);
        let marker = match self.buffers[buf].last_month {
            None => None,
            Some(prev) if prev == month => None,
            Some(_) => Some(self.date_marker_line(buf, time)),
        };
        self.buffers[buf].last_month = Some(month);
        marker
    }

    /// A `--- Apr 2026 ------` separator for the month containing `time`.
    fn date_marker_line(&self, buf: usize, time: i64) -> Line {
        let label = format_local(time, "%b %Y");
        let prefix = format!("--- {label} ");
        let dashes = self.buffers[buf]
            .wrap_width
            .saturating_sub(prefix.chars().count())
            .max(1);
        Line::styled(
            format!("{prefix}{}", "-".repeat(dashes)),
            Style::fg(Color::DarkGray),
        )
        .no_wrap()
    }

    fn trim_scrollback(&mut self, buf: usize) {
        let limit = self.scrollback.max(1);
        let excess = self.buffers[buf].buffer.len().saturating_sub(limit);
        if excess > 0 {
            self.buffers[buf].buffer.truncate_front(excess);
            if let Some(row) = &mut self.buffers[buf].first_unread {
                *row = row.saturating_sub(excess);
            }
            if let Some(row) = &mut self.buffers[buf].marker_row {
                *row = row.saturating_sub(excess);
            }
            // The line just pushed (recorded in `last_push_row` before the
            // trim) shifted up with everything else.
            self.last_push_row = self.last_push_row.saturating_sub(excess);
        }
    }

    fn bump_activity(&mut self, buf: usize, mentioned: bool) {
        let current = buf == self.current;
        let idle = self.buffers[buf].last_activity_at.elapsed() >= self.idle_mark;
        let ignored = matches!(
            self.buffers[buf].kind,
            Kind::Scratch | Kind::Help | Kind::Choices
        ) || self.buffers[buf].ignore_activity;
        // Activity in another buffer always counts as unread. Activity in the
        // buffer we are already viewing only counts after a quiet spell, so
        // returning to the terminal shows where output resumed (no mode-line
        // flag for the current buffer).
        if !ignored && (!current || idle) {
            if current {
                // Idle activity in the buffer we are viewing: drop the
                // separator before the first message of the quiet spell rather
                // than growing the unread region. Once it is showing, later
                // output in the same spell grows the unread region below it
                // instead of dragging the separator forward; the user
                // acknowledging the buffer (or leaving it) clears `idle_marked`,
                // which lets a fresh spell move the separator again.
                if !self.buffers[buf].idle_marked {
                    let mut row = self.last_push_row;
                    if let Some(old) = self.buffers[buf].marker_row {
                        // Removing a separator above the new line shifts it up.
                        if old < row {
                            row -= 1;
                        }
                        self.remove_marker(buf);
                    }
                    self.insert_marker(buf, row);
                    self.buffers[buf].idle_marked = true;
                }
            } else {
                self.activity_seq += 1;
                self.buffers[buf].unread += 1;
                self.buffers[buf].last_activity = self.activity_seq;
                if mentioned {
                    self.buffers[buf].mentioned = true;
                }
                // Insert a separator only when one isn't already showing. Gate
                // on `marker_row` (the separator actually inserted), not
                // `first_unread`, which persists after the separator is removed
                // so `C-c C-a` can still find where unread began.
                if self.buffers[buf].marker_row.is_none() {
                    let row = self.last_push_row;
                    self.insert_marker(buf, row);
                }
            }
        }
        self.buffers[buf].last_activity_at = Instant::now();
    }

    /// Insert a "read up to here" separator at `row` and record it.
    fn insert_marker(&mut self, buf: usize, row: usize) {
        // A separator after the tail line means the run is no longer at the end.
        self.buffers[buf].tail_run = None;
        let marker = self.marker_line(buf);
        self.buffers[buf].buffer.insert_line(row, marker);
        self.buffers[buf].marker_row = Some(row);
        self.buffers[buf].first_unread = Some(row + 1);
    }

    fn marker_line(&self, buf: usize) -> Line {
        Line::styled(
            "-".repeat(self.buffers[buf].wrap_width.max(1)),
            Style::fg(Color::DarkGray),
        )
        .no_wrap()
    }

    /// Remove a buffer's read-marker separator, if present.
    fn remove_marker(&mut self, buf: usize) {
        self.buffers[buf].tail_run = None;
        if let Some(row) = self.buffers[buf].marker_row.take() {
            if row < self.buffers[buf].buffer.len() {
                self.buffers[buf].buffer.remove_line(row);
            }
            if let Some(first) = &mut self.buffers[buf].first_unread {
                *first = first.saturating_sub(1);
            }
        }
        self.buffers[buf].idle_marked = false;
    }

    fn switch_to(&mut self, idx: usize) {
        emacs::registry::switch_to(self, idx);
    }

    pub(crate) fn window_tree(&self) -> &WindowTree {
        self.windows.tree()
    }

    pub(crate) fn active_window_id(&self) -> WindowId {
        self.windows.active_id()
    }

    pub(crate) fn window(&self, id: WindowId) -> Option<&Window> {
        self.windows.window(id)
    }

    pub(crate) fn set_window_areas(&mut self, areas: Vec<(WindowId, Rect)>) {
        self.windows.set_areas(areas);
    }

    pub(crate) fn set_dividers(&mut self, dividers: Vec<Divider>) {
        self.windows.set_dividers(dividers);
    }

    pub(crate) fn window_number(&self, id: WindowId) -> Option<u8> {
        self.windows.number(id)
    }

    pub(crate) fn show_window_numbers(&self) -> bool {
        self.windows.show_numbers()
    }

    pub(crate) fn set_show_window_numbers(&mut self, show: bool) {
        self.windows.set_show_numbers(show);
    }

    /// Reflow every buffer visible this frame to its narrowest pane width.
    /// Buffers shown in more than one pane use the narrowest so no pane clips.
    pub(crate) fn reflow_visible_buffers(&mut self, visible: &[(usize, usize)]) {
        let mut widths: Vec<(usize, usize)> = Vec::new();
        for &(buffer, width) in visible {
            let width = width.max(1);
            match widths.iter_mut().find(|(b, _)| *b == buffer) {
                Some((_, existing)) => *existing = (*existing).min(width),
                None => widths.push((buffer, width)),
            }
        }
        for (buffer, width) in widths {
            let wrap_width = self.wrap_width_for(width);
            if self.buffers[buffer].wrap_width == wrap_width {
                continue;
            }
            let map = self.buffers[buffer].buffer.rewrap_lines(wrap_width);
            let last = self.buffers[buffer].buffer.last_row();
            self.buffers[buffer].wrap_width = wrap_width;
            if let Some(row) = self.buffers[buffer].first_unread {
                self.buffers[buffer].first_unread = Some(map.get(row).min(last));
            }
            if let Some(row) = self.buffers[buffer].marker_row {
                self.buffers[buffer].marker_row = Some(map.get(row).min(last));
            }
            self.buffers[buffer].buffer.set_width(width);
            self.windows
                .remap_buffer_views(buffer, &self.buffers[buffer].buffer, &map);
        }
    }

    fn wrap_width_for(&self, cols: usize) -> usize {
        if self.fill_column == 0 {
            0
        } else {
            self.fill_column.min(cols.max(1))
        }
    }

    pub(crate) fn prepare_active_view(&mut self, width: usize, height: usize) {
        self.viewport_cols = width.max(1);
        self.viewport_rows = height.max(1);
        let i = self.current;
        self.buffers[i].buffer.set_width(width.max(1));
        let margin = 0;
        self.buffers[i]
            .buffer
            .ensure_point_visible(height.max(1), margin);
    }

    fn save_active_view(&mut self) {
        let current = self.current;
        let view = capture_view(&self.buffers[current].buffer);
        self.windows.save_active_view(current, view);
    }

    fn set_window_buffer(&mut self, id: WindowId, idx: usize, view: WindowView) {
        if idx >= self.buffers.len() {
            return;
        }
        self.windows.set_window_buffer(id, idx, view);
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
        self.buffers[buffer].unread = 0;
        self.buffers[buffer].mentioned = false;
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

    fn switch_buffer_in_other_window(&mut self, idx: usize) {
        if self.windows.len() == 1 {
            self.split_active_window(sensible_split_axis(self.viewport_cols, self.viewport_rows));
        }
        if let Some(other) = self.next_window_id() {
            self.select_window(other);
            self.switch_to(idx);
        }
    }

    fn scratch_index(&self) -> Option<usize> {
        self.buffers.iter().position(|b| b.kind == Kind::Scratch)
    }

    /// Switch to the buffer with the most recent activity (mirrors
    /// `rcirc-next-active-buffer`). A run of consecutive `C-c C-SPC` presses
    /// remembers where it began and, once every activity buffer has been
    /// visited, returns there instead of falling through to `*scratch*`. A
    /// lone press with nothing to visit still goes to `*scratch*`.
    fn next_active(&mut self) {
        let target = self
            .buffers
            .iter()
            .enumerate()
            .filter(|(i, b)| *i != self.current && b.unread > 0)
            .max_by_key(|(_, b)| b.last_activity)
            .map(|(i, _)| i);
        match (self.next_active_origin, target) {
            // Mid-run: hop to the next buffer with activity.
            (Some(_), Some(i)) => self.switch_active(i),
            // Run exhausted: go back to where it started.
            (Some(origin), None) => {
                self.next_active_origin = None;
                if origin != self.current && origin < self.buffers.len() {
                    self.switch_active(origin);
                }
            }
            // Starting a run: remember the origin and jump.
            (None, Some(i)) => {
                self.next_active_origin = Some(self.current);
                self.switch_active(i);
            }
            // Nothing to visit and no run: fall back to `*scratch*`.
            (None, None) => {
                if let Some(s) = self.scratch_index() {
                    self.switch_active(s);
                }
            }
        }
    }

    /// Switch buffers as part of a `next_active` run (see `in_next_active`).
    fn switch_active(&mut self, idx: usize) {
        self.in_next_active = true;
        self.switch_to(idx);
        self.in_next_active = false;
    }

    /// Targets with pending activity, most recent first, with the mode-line
    /// track face for each (`rcirc-track-keyword`, or `rcirc-track-nick` when
    /// our nick was mentioned).
    pub fn activity_entries(&self) -> Vec<(String, Style)> {
        let targets: Vec<String> = self.buffers.iter().map(|b| b.target.clone()).collect();
        let short = abbreviate(&targets);
        self.active_indices(false)
            .into_iter()
            .map(|i| {
                let style = if self.buffers[i].mentioned {
                    self.theme.track_nick
                } else {
                    self.theme.track_keyword
                };
                (short[i].clone(), style)
            })
            .collect()
    }

    /// Indices of buffers with pending activity, most recent first. When
    /// `idle` is set, a buffer whose unread separator was created/moved by the
    /// idle rule while being viewed also counts (for the terminal title, not
    /// the mode line).
    fn active_indices(&self, idle: bool) -> Vec<usize> {
        let mut active: Vec<usize> = self
            .buffers
            .iter()
            .enumerate()
            .filter(|(_, b)| b.unread > 0 || (idle && b.idle_marked))
            .map(|(i, _)| i)
            .collect();
        active.sort_by_key(|&i| std::cmp::Reverse(self.buffers[i].last_activity));
        active
    }

    /// Targets with pending activity, most recent first.
    #[allow(dead_code)]
    pub fn activity_targets(&self) -> Vec<String> {
        self.activity_entries()
            .into_iter()
            .map(|(n, _)| n)
            .collect()
    }

    /// The `rcirc-activity-string`-style mode-line indicator.
    #[allow(dead_code)]
    pub fn activity_string(&self) -> String {
        let targets = self.activity_targets();
        if targets.is_empty() {
            String::new()
        } else {
            format!("[{}]", targets.join(","))
        }
    }

    /// The terminal title: the app name, with the buffers that have pending
    /// activity appended (e.g. `cricr [bob,#emacs]`). Unlike the mode line this
    /// also lists the buffer being viewed when it has an unread separator, so
    /// the terminal tab shows activity you may not be looking at.
    fn terminal_title(&self) -> String {
        let targets: Vec<String> = self.buffers.iter().map(|b| b.target.clone()).collect();
        let short = abbreviate(&targets);
        let active = self.active_indices(true);
        if active.is_empty() {
            return "cricr".to_string();
        }
        let shown: Vec<&str> = active.iter().take(4).map(|&i| short[i].as_str()).collect();
        let mut title = format!("cricr [{}", shown.join(","));
        if active.len() > shown.len() {
            title.push_str(&format!(" +{}", active.len() - shown.len()));
        }
        title.push(']');
        title
    }

    /// Emit the terminal title when the activity badge changes (`[ui]
    /// title_badge`).
    fn sync_title(&mut self) {
        if !self.config.ui.title_badge {
            return;
        }
        let title = self.terminal_title();
        if title == self.last_title {
            return;
        }
        self.write_title(&title);
        self.last_title = title;
    }

    /// Reset the terminal title on exit, leaving it for the shell to reclaim.
    fn reset_title(&mut self) {
        if !self.config.ui.title_badge {
            return;
        }
        self.write_title("");
        self.last_title.clear();
    }

    fn write_title(&self, title: &str) {
        let mut out = std::io::stdout();
        let _ = std::io::Write::write_all(&mut out, title_sequence(title).as_bytes());
        let _ = std::io::Write::flush(&mut out);
    }

    /// The name of the previously-current buffer (the `C-x b` default).
    pub fn previous_buffer_name(&self) -> String {
        emacs::registry::previous_buffer_name(&self.buffers, self.previous)
    }

    /// Whether the terminal window currently has focus.
    pub fn has_focus(&self) -> bool {
        self.focused
    }

    /// The title a windowed frontend should display.
    pub fn window_title(&self) -> String {
        let title = if self.config.ui.title_badge {
            self.terminal_title()
        } else {
            "cricr".to_string()
        };
        sanitize_title(&title)
    }

    /// Whether the app has asked to quit.
    pub fn should_quit(&self) -> bool {
        self.should_quit
    }

    /// Flush history and disconnect from every server before exiting.
    pub fn shutdown(&mut self) {
        self.save_all_history();
        for state in &self.servers {
            state.handle.quit("cricr");
        }
    }

    /// Whether activity in the current buffer is ignored.
    #[allow(dead_code)]
    pub fn ignore_activity(&self) -> bool {
        self.current().ignore_activity
    }

    /// The buffer name shown in the mode line.
    pub fn mode_line_name(&self) -> String {
        self.mode_line_name_for(self.current)
    }

    pub fn mode_line_name_for(&self, idx: usize) -> String {
        self.buffers[idx].target.clone()
    }

    /// The indicator shown in parentheses in the mode line: the server name
    /// for IRC buffers, or the major mode for the scratch buffer.
    #[allow(dead_code)]
    pub fn mode_line_mode(&self) -> String {
        self.mode_line_mode_for(self.current)
    }

    pub fn mode_line_mode_for(&self, idx: usize) -> String {
        let chan = &self.buffers[idx];
        match chan.kind {
            Kind::Scratch => "Fundamental".to_string(),
            Kind::Help => "Help".to_string(),
            Kind::Choices => "Choices".to_string(),
            _ => self.server_name(chan.server),
        }
    }

    fn server_name(&self, server: usize) -> String {
        self.servers
            .get(server)
            .map(|s| s.name.clone())
            .unwrap_or_default()
    }

    // ---- input -------------------------------------------------------------

    fn submit_input(&mut self) {
        let input = self.current().buffer.input();
        if input.trim().is_empty() {
            return;
        }
        let buf = self.current;
        let (server, target, kind) = {
            let c = self.current();
            (c.server, c.target.clone(), c.kind)
        };
        let ctx_target = (kind != Kind::Server).then(|| target.clone());

        self.current_mut().buffer.set_input("");
        self.history.push(&input);

        match commands::parse(&input, ctx_target.as_deref()) {
            ParsedInput::Nothing => {}
            ParsedInput::Message { text } => {
                if kind == Kind::Server {
                    self.send(server, ClientCommand::Raw(text.clone()));
                    self.echo_plain(server, target, text);
                } else {
                    if let Some(action) = action_body(&text) {
                        let nick = self.our_nick(server);
                        let line = self.action_line(server, buf, &[], &nick, action);
                        self.push_current(line);
                    } else {
                        let nick = self.our_nick(server);
                        let line = self.chat_line(server, buf, &[], &nick, &text);
                        self.push_current(line);
                    }
                    self.send(
                        server,
                        ClientCommand::Privmsg {
                            target: target.clone(),
                            text,
                        },
                    );
                }
            }
            ParsedInput::Send(cmd) => {
                let mut echoed = false;
                if let ClientCommand::Privmsg { target: t, text } = &cmd {
                    // Show the sent message in `t`'s own buffer, creating a
                    // query buffer for a nick (as rcirc's `rcirc-send-message`
                    // does). The current buffer is left unchanged.
                    let idx = if *t == target {
                        buf
                    } else {
                        let kind = if is_channel(t) {
                            Kind::Channel
                        } else {
                            Kind::Query
                        };
                        self.ensure_buffer(server, t.clone(), kind)
                    };
                    let nick = self.our_nick(server);
                    let line = if let Some(action) = action_body(text) {
                        self.action_line(server, idx, &[], &nick, action)
                    } else {
                        self.chat_line(server, idx, &[], &nick, text)
                    };
                    self.push_line(idx, line);
                    // Sending to a buffer other than the current one is
                    // activity there, just like any other printed message.
                    self.bump_activity(idx, false);
                    echoed = true;
                }
                // Echo commands (e.g. `/topic`) so they don't just vanish.
                if !echoed {
                    let line = self.command_echo_line(buf, &input);
                    self.push_line(buf, line);
                }
                // `/join`: jump straight to the channel buffer (creating it if
                // needed, which also preloads any cached history).
                let joining = match &cmd {
                    ClientCommand::Join { channel, .. } => Some(channel.clone()),
                    _ => None,
                };
                let quitting = matches!(cmd, ClientCommand::Quit { .. });
                self.send(server, cmd);
                if let Some(channel) = joining {
                    let idx = self.ensure_buffer(server, channel, Kind::Channel);
                    self.switch_to(idx);
                }
                if quitting {
                    self.should_quit = true;
                }
            }
            ParsedInput::Local(local) => {
                // Echo client-local commands too (e.g. `/reconnect`).
                let line = self.command_echo_line(buf, &input);
                self.push_line(buf, line);
                self.handle_local(server, local);
            }
            ParsedInput::Unknown { command } => {
                self.message = Some(format!("Unknown command: /{command}"));
            }
        }
    }

    fn handle_local(&mut self, server: usize, local: LocalCommand) {
        match local {
            LocalCommand::Query(nick) => {
                let idx = self.ensure_buffer(server, nick, Kind::Query);
                self.switch_to(idx);
            }
            LocalCommand::Clear => {
                let i = self.current;
                self.buffers[i].buffer.clear();
                self.buffers[i].last_timestamp.clear();
                self.buffers[i].last_month = None;
            }
            LocalCommand::Disconnect => {
                // An explicit disconnect should not queue a retry.
                self.servers[server].next_at = None;
                self.servers[server].handle.send(ClientCommand::Disconnect);
            }
            LocalCommand::Reconnect => {
                self.servers[server].attempt = 0;
                if self.servers[server].connected {
                    // Close the live connection; its `Quit` result does not
                    // schedule a retry, so queue an immediate reconnect behind it.
                    self.servers[server].next_at = Some(Instant::now());
                    self.servers[server].handle.send(ClientCommand::Quit {
                        reason: Some("reconnect".into()),
                    });
                } else {
                    self.servers[server].next_at = None;
                    self.spawn_connection(server);
                }
            }
            LocalCommand::Close => {
                let cur = self.current;
                self.kill_buffer(cur);
            }
            LocalCommand::Switch(name) => {
                if let Some(i) = self.buffers.iter().position(|b| b.target == name) {
                    self.switch_to(i);
                }
            }
        }
    }

    /// Kill a buffer: part from a channel (or close a query), then remove it.
    ///
    /// When the current buffer is killed, show the one it was switched from
    /// (like Emacs's `switch-to-prev-buffer`) and keep walking back through the
    /// visit history on later kills.
    fn kill_buffer(&mut self, idx: usize) {
        emacs::registry::kill_buffer(self, idx);
    }

    fn send(&mut self, server: usize, command: ClientCommand) {
        if let Some(state) = self.servers.get(server) {
            state.handle.send(command);
        }
    }

    fn push_current(&mut self, line: Line) {
        let i = self.current;
        self.push_line(i, line);
    }

    fn echo_plain(&mut self, server: usize, target: String, text: String) {
        let idx = self.ensure_buffer(server, target, Kind::Server);
        let line = self.system_line(idx, &text);
        self.push_line(idx, line);
    }

    // ---- key handling ------------------------------------------------------

    pub fn handle_key(&mut self, key: crossterm::event::KeyEvent) {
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
        // Any command other than C-l breaks the recenter cycle.
        let is_recenter = key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char(c) if c.eq_ignore_ascii_case(&'l'));
        if !is_recenter {
            self.recenter_pos = None;
        }
        // Any keystroke acknowledges the current buffer, including prefix and
        // prompt keys that never reach `perform`.
        self.note_user_activity();
        // Any keystroke cancels a pending `M-w` indication.
        self.copy_flash = None;
        // ...and the completion list from `dabbrev-completion`.
        self.completions = None;
        // If the current prefix was already echoed, keep subsequent hints in
        // that sequence immediate instead of clearing and waiting again.
        self.echo_immediate = !emacs::prefix::is_pending(&self.prefix_echo)
            && self.message.is_some()
            && (self.prefix != Prefix::None || self.numeric_arg.is_some());
        // ...and cancels an overdue-but-unshown prefix hint or window overlay.
        emacs::prefix::clear(&mut self.prefix_echo);
        self.set_show_window_numbers(false);
        if self.prompt.is_some() {
            self.handle_prompt_key(key);
            return;
        }
        if self.spell_session.is_some() {
            self.handle_spell_key(key);
            return;
        }
        if self.search.active {
            // C-l is `isearch-scroll`: recenter without leaving the search.
            if is_recenter {
                self.recenter(None);
                return;
            }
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
                // An IRC input line is single-line, so a quoted newline becomes
                // a space; free text buffers get a real line break.
                if self.current().buffer.is_irc() {
                    self.current_mut().buffer.insert_char(' ');
                } else {
                    self.current_mut().buffer.insert_newline();
                }
            }
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

        // Universal argument entry (`C-u`, `M-<digit>`, `M--`, digits).
        if self.handle_argument(key, ctrl) {
            return;
        }

        // A pending prefix always consumes the next key.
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

        self.message = None;
        let action = keymap::translate(key);
        // A newline that arrived inside a paste burst must not send.
        if action == Action::Open && self.rapid_key {
            self.paste_newline();
            return;
        }
        if action == Action::None {
            self.numeric_arg = None;
            if let Some(desc) = keymap::describe(key) {
                self.message = Some(format!("{desc} is undefined"));
            }
        } else {
            self.perform(action);
        }
    }

    /// Handle keys that build the universal/numeric argument. Returns `true`
    /// when the key was consumed.
    fn handle_argument(&mut self, key: crossterm::event::KeyEvent, ctrl: bool) -> bool {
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

    /// Consume the pending numeric argument, returning it (default `1`).
    fn take_arg(&mut self) -> i32 {
        emacs::arg::take(&mut self.numeric_arg)
    }

    /// Begin an incomplete key sequence and arrange for its hint to be
    /// echoed only if the user pauses.
    fn start_prefix(&mut self, prefix: Prefix, hint: &str) {
        self.prefix = prefix;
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

    fn handle_prefix(&mut self, key: crossterm::event::KeyEvent, ctrl: bool) {
        use crossterm::event::KeyCode;
        let prefix = std::mem::take(&mut self.prefix);
        let arg = self.prefix_arg.take();
        self.message = None;
        // A prefix sequence is not a recenter, even when it ends in C-l.
        self.recenter_pos = None;
        match prefix {
            Prefix::None => {}
            Prefix::CtrlX => match key.code {
                KeyCode::Char('c') if ctrl => self.should_quit = true,
                KeyCode::Char('2') => self.split_active_window(SplitAxis::Below),
                KeyCode::Char('3') => self.split_active_window(SplitAxis::Right),
                KeyCode::Char('0') => self.delete_active_window(),
                KeyCode::Char('1') => self.delete_other_windows(),
                KeyCode::Char('o') => self.other_window(),
                KeyCode::Char('[') => self.goto_month_marker(false),
                KeyCode::Char(']') => self.goto_month_marker(true),
                KeyCode::Char('4') => self.start_prefix(Prefix::CtrlX4, "C-x 4-"),
                KeyCode::Char('b') => self.start_switch_buffer(),
                KeyCode::Char('k') => self.start_kill_buffer(),
                KeyCode::Char('x') if ctrl => self.exchange_point_and_mark(),
                KeyCode::Char('(') => self.start_macro_recording(),
                KeyCode::Char(')') => self.end_macro_recording(),
                KeyCode::Char('e') => {
                    self.call_macro(arg.map(ArgState::value).unwrap_or(1));
                }
                KeyCode::Char('g') if ctrl => self.message = Some("Quit".to_string()),
                _ => self.undefined("C-x", key),
            },
            Prefix::CtrlX4 => match key.code {
                KeyCode::Char('b') => self.start_switch_buffer_other_window(),
                _ => self.undefined("C-x 4", key),
            },
            Prefix::CtrlC => match key.code {
                KeyCode::Char('b') if ctrl => self.start_browse_url(),
                KeyCode::Char(' ') | KeyCode::Char('@') | KeyCode::Char('\0') => self.next_active(),
                KeyCode::Char('g') if ctrl => self.message = Some("Quit".to_string()),
                KeyCode::Char('f') if ctrl => {
                    self.start_prefix(Prefix::CtrlCF, "C-c C-f-");
                }
                KeyCode::Char('n') if ctrl => self.cmd_names(),
                KeyCode::Char('i') if ctrl => self.toggle_ignore_activity(),
                KeyCode::Char('j') if ctrl => self.prefill("/join "),
                KeyCode::Char('p') if ctrl => self.prefill("/part "),
                KeyCode::Char('q') if ctrl => self.prefill("/query "),
                KeyCode::Char('t') if ctrl => self.start_topic(),
                KeyCode::Char('w') if ctrl => self.prefill("/whois "),
                KeyCode::Char('m') if ctrl => self.prefill("/msg "),
                KeyCode::Char('k') if ctrl => self.prefill("/kick "),
                KeyCode::Char('d') if ctrl => self.prefill("/mode "),
                KeyCode::Char('r') if ctrl => self.prefill("/nick "),
                KeyCode::Char('x') if ctrl => self.prefill("/quit "),
                KeyCode::Char('s') if ctrl => self.switch_to_server(),
                KeyCode::Char('a') if ctrl => self.jump_first_unread(),
                _ => self.undefined("C-c", key),
            },
            Prefix::MetaG => {
                let alt = key.modifiers.contains(crossterm::event::KeyModifiers::ALT);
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
            Prefix::CtrlCF => match key.code {
                KeyCode::Char('b') if ctrl => self.insert_format('\u{2}'),
                KeyCode::Char('i') if ctrl => self.insert_format('\u{1d}'),
                KeyCode::Char('u') if ctrl => self.insert_format('\u{1f}'),
                KeyCode::Char('s') if ctrl => self.insert_format('\u{1e}'),
                KeyCode::Char('f') | KeyCode::Char('t') if ctrl => self.insert_format('\u{11}'),
                KeyCode::Char('d') if ctrl => self.unformat(),
                KeyCode::Char('g') if ctrl => self.message = Some("Quit".to_string()),
                _ => self.undefined("C-c C-f", key),
            },
            Prefix::Help => match key.code {
                KeyCode::Char('b') => self.show_help(),
                KeyCode::Char('g') if ctrl => self.message = Some("Quit".to_string()),
                _ => self.undefined("C-h", key),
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
        let rapid_key = self.rapid_key;
        self.rapid_key = false;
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
        self.rapid_key = rapid_key;
        self.kmacro.end_execution();
        if !self.should_quit {
            self.kmacro.arm_repeat();
            if self.message.is_none() {
                self.message = Some("(Type e to repeat macro)".to_string());
            }
        }
    }

    /// `C-h b`: show the key bindings in a `*Help*` buffer.
    fn show_help(&mut self) {
        let lines: Vec<Line> = help_lines().into_iter().map(Line::plain).collect();
        let idx = match self.buffers.iter().position(|b| b.target == "*Help*") {
            Some(idx) => {
                self.buffers[idx].buffer.set_content(lines);
                idx
            }
            None => {
                let idx = self.new_buffer(0, "*Help*".to_string(), Kind::Help);
                self.buffers[idx].buffer.set_content(lines);
                idx
            }
        };
        self.switch_to(idx);
        // Show the list from the top (switch_to moves point to the end).
        self.buffers[idx].buffer.beginning_of_buffer();
    }

    fn undefined(&mut self, prefix: &str, key: crossterm::event::KeyEvent) {
        if let Some(desc) = keymap::describe(key) {
            self.message = Some(format!("{prefix} {desc} is undefined"));
        }
    }

    /// Put a command prefix into the current buffer's input line.
    fn prefill(&mut self, text: &str) {
        let i = self.current;
        if self.buffers[i].buffer.is_irc() {
            self.buffers[i].buffer.set_input(text);
        }
    }

    fn cmd_names(&mut self) {
        let (server, target) = {
            let c = self.current();
            (c.server, c.target.clone())
        };
        self.send(server, ClientCommand::Names { channel: target });
    }

    fn switch_to_server(&mut self) {
        let server = self.current().server;
        if let Some(idx) = self.servers.get(server).map(|s| s.buffer) {
            self.switch_to(idx);
        }
    }

    fn jump_first_unread(&mut self) {
        let i = self.current;
        match self.buffers[i].first_unread {
            Some(row) => {
                let row = row.min(self.buffers[i].buffer.last_row());
                self.buffers[i].buffer.set_point(Pos::new(row, 0));
            }
            None => self.buffers[i].buffer.end_of_buffer(),
        }
    }

    /// Whether `row` is a month date separator (`--- <Mon YYYY> ---...`).
    fn is_month_marker(&self, buf: usize, row: usize) -> bool {
        if !matches!(self.buffers[buf].kind, Kind::Channel | Kind::Query) {
            return false;
        }
        let line = self.buffers[buf].buffer.line(row);
        line.no_wrap && line.text().starts_with("--- ")
    }

    /// `C-x [ / C-x ]`: move to the previous/next month separator. With no
    /// marker in that direction, move to the start/end of the buffer.
    fn goto_month_marker(&mut self, forward: bool) {
        let i = self.current;
        let cur = self.buffers[i].buffer.point().row;
        let last = self.buffers[i].buffer.last_row();
        let target = if forward {
            (cur + 1..=last).find(|&row| self.is_month_marker(i, row))
        } else {
            (0..cur).rev().find(|&row| self.is_month_marker(i, row))
        };
        match target {
            Some(row) => self.buffers[i].buffer.set_point(Pos::new(row, 0)),
            None if forward => self.buffers[i].buffer.end_of_buffer(),
            None => self.buffers[i].buffer.beginning_of_buffer(),
        }
    }

    fn insert_format(&mut self, code: char) {
        let i = self.current;
        if !self.buffers[i].buffer.is_irc() {
            return;
        }
        if let Some((start, end)) = self.buffers[i].buffer.region() {
            self.buffers[i].buffer.set_point(end);
            self.buffers[i].buffer.insert_char('\u{f}');
            self.buffers[i].buffer.set_point(start);
            self.buffers[i].buffer.insert_char(code);
            self.buffers[i].buffer.clear_mark();
        } else {
            self.buffers[i].buffer.insert_char(code);
            self.buffers[i].buffer.insert_char('\u{f}');
            self.buffers[i].buffer.backward_char();
        }
    }

    fn unformat(&mut self) {
        const CODES: [char; 5] = ['\u{2}', '\u{1d}', '\u{1f}', '\u{1e}', '\u{11}'];
        let i = self.current;
        if !self.buffers[i].buffer.is_irc() {
            return;
        }
        let input: Vec<char> = self.buffers[i].buffer.input().chars().collect();
        let prompt_len = self.buffers[i].buffer.prompt_len();
        let cursor = self.buffers[i]
            .buffer
            .point()
            .col
            .saturating_sub(prompt_len)
            .min(input.len());
        let start = (0..cursor).rev().find(|&ci| CODES.contains(&input[ci]));
        if let Some(start) = start {
            if let Some(end) = (start + 1..input.len()).find(|&ci| input[ci] == '\u{f}') {
                let mut new = input.clone();
                new.remove(end);
                new.remove(start);
                let text: String = new.into_iter().collect();
                self.buffers[i].buffer.set_input(&text);
            }
        }
    }

    fn start_prompt(
        &mut self,
        kind: CricrPromptKind,
    ) -> emacs::prompt::PromptEdit<CricrPromptKind> {
        let mut edit = emacs::prompt::PromptEdit::new(kind);
        edit.selected = Some(0);
        edit
    }

    fn start_switch_buffer(&mut self) {
        self.prompt = Some(self.start_prompt(CricrPromptKind::SwitchBuffer {
            other_window: false,
        }));
    }

    fn start_switch_buffer_other_window(&mut self) {
        self.prompt = Some(self.start_prompt(CricrPromptKind::SwitchBuffer { other_window: true }));
    }

    fn start_browse_url(&mut self) {
        let mut edit = self.start_prompt(CricrPromptKind::BrowseUrl);
        // The display is oldest-first, so start on the newest URL.
        edit.selected = None;
        self.prompt = Some(edit);
    }

    fn start_kill_buffer(&mut self) {
        self.prompt = Some(self.start_prompt(CricrPromptKind::KillBuffer));
    }

    /// Buffers matching `input` (case-insensitive substring), most recently
    /// visited first. `include_current` keeps the current buffer in the list.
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

    /// Buffers matching `input`, excluding the current one (for switching).
    fn switch_candidates(&self, input: &str) -> Vec<usize> {
        self.buffer_candidates(input, false)
    }

    /// Buffers matching `input`, including the current one (for killing).
    fn kill_candidates(&self, input: &str) -> Vec<usize> {
        self.buffer_candidates(input, true)
    }

    /// URLs in the current buffer matching `input`, most recent first.
    fn url_candidates(&self, input: &str) -> Vec<String> {
        let needle = input.to_lowercase();
        self.buffer_urls()
            .into_iter()
            .filter(|u| needle.is_empty() || u.to_lowercase().contains(&needle))
            .take(URL_CANDIDATE_LIMIT)
            .collect()
    }

    /// URLs as the browse prompt displays them: oldest first, so the newest
    /// sits immediately above the prompt like the buffer's latest lines.
    fn browse_url_candidates(&self, input: &str) -> Vec<String> {
        let mut urls = self.url_candidates(input);
        urls.reverse();
        urls
    }

    /// The browse prompt starts on the newest URL, the last displayed item.
    fn browse_url_selected(
        edit: &emacs::prompt::PromptEdit<CricrPromptKind>,
        count: usize,
    ) -> usize {
        let last = count.saturating_sub(1);
        edit.selected.unwrap_or(last).min(last)
    }

    fn buffer_urls(&self) -> Vec<String> {
        let buf = &self.current().buffer;
        // (row, column, url) for every occurrence in the buffer, newest last.
        let mut found: Vec<(usize, usize, String)> = Vec::new();
        for row in 0..buf.len() {
            let line = buf.line(row);
            for piece in &line.urls {
                if piece.first {
                    found.push((row, piece.start, piece.url.clone()));
                }
            }
            let chars: Vec<char> = line.text().chars().collect();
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
                // A split URL's fragments are covered by `line.urls`; don't
                // mistake a partial fragment for a complete URL.
                if line.urls.iter().any(|p| start < p.end && idx > p.start) {
                    continue;
                }
                let token: String = chars[start..idx].iter().collect();
                if let Some(url) = extract_url(&token) {
                    let byte = token.find(&url).unwrap_or(0);
                    let col = start + token[..byte].chars().count();
                    found.push((row, col, url));
                }
            }
        }
        // Most recent occurrence first; a repeated URL appears only once, at
        // the position of its latest occurrence.
        found.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
        let mut urls: Vec<String> = Vec::new();
        for (_, _, url) in found {
            if !urls.contains(&url) {
                urls.push(url);
            }
        }
        urls
    }

    /// The URL under point on the current line, if any.
    fn url_at_point(&self) -> Option<String> {
        let buf = &self.current().buffer;
        let point = buf.point();
        buf.line(point.row).url_at(point.col).map(|(_, _, url)| url)
    }

    /// The URL under a screen coordinate, if any.
    fn url_at_screen(&self, x: u16, y: u16) -> Option<String> {
        let viewport = self.viewport?;
        let area = viewport.area;
        if x < area.x || x >= area.right() || y < area.y || y >= area.bottom() {
            return None;
        }
        let display = viewport.top + (y - area.y) as usize;
        let buffer = &self.current().buffer;
        if display >= viewport.prompt_row || display >= buffer.len() {
            return None;
        }
        let col = (x - area.x) as usize;
        buffer.line(display).url_at(col).map(|(_, _, url)| url)
    }

    fn handle_mouse(&mut self, mouse: MouseEvent) {
        match mouse.kind {
            MouseEventKind::Moved => {
                self.mouse = Some((mouse.column, mouse.row));
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.mouse = Some((mouse.column, mouse.row));
                if self.windows.start_drag_at(mouse.column, mouse.row) {
                    return;
                }
                if self.focus_window_at(mouse.column, mouse.row) {
                    return;
                }
                if let Some(url) = self.url_at_screen(mouse.column, mouse.row) {
                    self.open_url(&url);
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                self.windows.drag_to(mouse.column, mouse.row);
            }
            MouseEventKind::Up(MouseButton::Left) => self.windows.end_drag(),
            MouseEventKind::ScrollUp => self.wheel_scroll_at(mouse.column, mouse.row, true),
            MouseEventKind::ScrollDown => self.wheel_scroll_at(mouse.column, mouse.row, false),
            _ => {}
        }
    }

    fn prompt_move(&mut self, count: usize, delta: isize) {
        if let Some(edit) = self.prompt.as_mut() {
            if edit.kind == CricrPromptKind::BrowseUrl && edit.selected.is_none() && count > 0 {
                edit.selected = Some(count - 1);
            }
            edit.move_selection(count, delta);
        }
    }

    fn prompt_edit<R>(
        &mut self,
        f: impl FnOnce(&mut emacs::prompt::PromptEdit<CricrPromptKind>) -> R,
    ) -> Option<R> {
        self.prompt.as_mut().map(f)
    }

    fn prompt_set_mark(&mut self) {
        if let Some(edit) = self.prompt.as_mut() {
            edit.set_mark();
            self.message = Some("Mark set".to_string());
        }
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

    fn prompt_move_cursor(&mut self, delta: isize) {
        self.prompt_edit(|edit| edit.move_cursor(delta));
        self.last_command = LastCommand::Other;
    }

    fn prompt_cursor_start(&mut self) {
        self.prompt_edit(|edit| edit.cursor_start());
        self.last_command = LastCommand::Other;
    }

    fn prompt_cursor_end(&mut self) {
        self.prompt_edit(|edit| edit.cursor_end());
        self.last_command = LastCommand::Other;
    }

    fn prompt_forward_word(&mut self) {
        self.prompt_edit(|edit| edit.forward_word());
        self.last_command = LastCommand::Other;
    }

    fn prompt_backward_word(&mut self) {
        self.prompt_edit(|edit| edit.backward_word());
        self.last_command = LastCommand::Other;
    }

    fn prompt_upcase_word(&mut self) {
        self.prompt_case_word(true);
    }

    fn prompt_downcase_word(&mut self) {
        self.prompt_case_word(false);
    }

    fn prompt_capitalize_word(&mut self) {
        if self.prompt_edit(|edit| edit.capitalize_word()) == Some(true) {
            self.last_command = LastCommand::Other;
        }
    }

    fn prompt_case_word(&mut self, up: bool) {
        if self.prompt_edit(|edit| edit.case_word(up)) == Some(true) {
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

    fn prompt_kill_line(&mut self, prev: LastCommand) {
        let killed = self.prompt.as_mut().and_then(|edit| edit.kill_line());
        if let Some(killed) = killed {
            self.kill_new(&killed, prev == LastCommand::Kill);
            self.last_command = LastCommand::Kill;
        }
    }

    fn prompt_backward_kill_word(&mut self, prev: LastCommand) {
        let killed = self
            .prompt
            .as_mut()
            .and_then(|edit| edit.backward_kill_word());
        if let Some(killed) = killed {
            self.kill_new(&killed, prev == LastCommand::Kill);
            self.last_command = LastCommand::Kill;
        }
    }

    fn prompt_kill_word(&mut self, prev: LastCommand) {
        let killed = self.prompt.as_mut().and_then(|edit| edit.kill_word());
        if let Some(killed) = killed {
            self.kill_new(&killed, prev == LastCommand::Kill);
            self.last_command = LastCommand::Kill;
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

    fn prompt_exchange_point_and_mark(&mut self) {
        self.prompt_edit(|edit| edit.exchange_point_and_mark());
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

    fn prompt_history_prev(&mut self) {
        let Some(current) = self.prompt_input() else {
            return;
        };
        if let Some(text) = self.history.prev(&current) {
            self.set_prompt_input(&text);
        }
    }

    fn prompt_history_next(&mut self) {
        if self.prompt_input().is_none() {
            return;
        }
        if let Some(text) = self.history.next() {
            self.set_prompt_input(&text);
        }
    }

    fn prompt_input(&self) -> Option<String> {
        self.prompt.as_ref().map(|edit| edit.input.clone())
    }

    fn set_prompt_input(&mut self, text: &str) {
        self.prompt_edit(|edit| edit.set_input(text));
    }

    fn cancel_prompt(&mut self) {
        self.prompt = None;
        self.message = self
            .spell_session
            .as_ref()
            .map(|_| emacs::spell::INSTRUCTIONS.to_string());
    }

    fn prompt_complete(&mut self) {
        let Some(edit) = self.prompt.as_ref() else {
            return;
        };
        let candidates = match &edit.kind {
            CricrPromptKind::SwitchBuffer { .. } => self
                .switch_candidates(&edit.input)
                .into_iter()
                .map(|i| self.buffers[i].target.clone())
                .collect::<Vec<_>>(),
            CricrPromptKind::BrowseUrl => self.browse_url_candidates(&edit.input),
            CricrPromptKind::KillBuffer => self
                .kill_candidates(&edit.input)
                .into_iter()
                .map(|i| self.buffers[i].target.clone())
                .collect::<Vec<_>>(),
            CricrPromptKind::Topic { .. } => return,
            CricrPromptKind::SpellReplace => return,
        };
        if candidates.is_empty() {
            return;
        }
        let completion = if candidates.len() == 1 {
            candidates[0].clone()
        } else {
            common_prefix(&candidates)
        };
        if let Some(edit) = self.prompt.as_mut() {
            edit.apply_completion(&completion);
        }
    }

    fn handle_prompt_key(&mut self, key: crossterm::event::KeyEvent) {
        emacs::prompt::handle_key(self, key);
    }

    fn commit_prompt(&mut self) {
        let Some(edit) = self.prompt.take() else {
            return;
        };
        match edit.kind {
            CricrPromptKind::SwitchBuffer { other_window } => {
                let candidates = self.switch_candidates(&edit.input);
                let selected = edit.selected_index(candidates.len());
                let target = if let Some(&i) = candidates.get(selected) {
                    Some(i)
                } else if edit.input.trim().is_empty() {
                    let prev = self.previous;
                    (prev < self.buffers.len()).then_some(prev)
                } else {
                    self.buffers
                        .iter()
                        .position(|b| b.target == edit.input.trim())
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
            }
            CricrPromptKind::BrowseUrl => {
                let urls = self.browse_url_candidates(&edit.input);
                let selected = Self::browse_url_selected(&edit, urls.len());
                let url = urls.get(selected).cloned().or_else(|| {
                    (!edit.input.trim().is_empty()).then(|| edit.input.trim().to_string())
                });
                if let Some(url) = url {
                    self.open_url(&url);
                }
            }
            CricrPromptKind::KillBuffer => {
                let candidates = self.kill_candidates(&edit.input);
                let selected = edit.selected_index(candidates.len());
                if let Some(&i) = candidates.get(selected) {
                    self.kill_buffer(i);
                } else if let Some(i) = self
                    .buffers
                    .iter()
                    .position(|b| b.target == edit.input.trim())
                {
                    self.kill_buffer(i);
                } else if edit.input.trim().is_empty() {
                    let cur = self.current;
                    self.kill_buffer(cur);
                } else {
                    self.message = Some(format!("No such buffer: {}", edit.input.trim()));
                }
            }
            CricrPromptKind::SpellReplace => self.finish_spell_replace(&edit.input),
            CricrPromptKind::Topic { default } => {
                let (server, kind, target) = {
                    let c = self.current();
                    (c.server, c.kind, c.target.clone())
                };
                if kind != Kind::Channel {
                    self.message = Some("Not a channel buffer".to_string());
                    return;
                }
                // Empty input means "keep the default" (the current topic).
                let text = if edit.input.trim().is_empty() {
                    default
                } else {
                    edit.input
                };
                let current = self.current().topic.clone().unwrap_or_default();
                if text.is_empty() {
                    // Nothing at all: query the topic.
                    self.send(
                        server,
                        ClientCommand::Topic {
                            channel: target,
                            topic: None,
                        },
                    );
                } else if text != current {
                    self.send(
                        server,
                        ClientCommand::Topic {
                            channel: target,
                            topic: Some(text),
                        },
                    );
                }
            }
        }
    }

    fn start_topic(&mut self) {
        let default = self.current().topic.clone().unwrap_or_default();
        self.prompt = Some(self.start_prompt(CricrPromptKind::Topic { default }));
    }

    fn toggle_ignore_activity(&mut self) {
        let i = self.current;
        self.buffers[i].ignore_activity = !self.buffers[i].ignore_activity;
        // Clear any activity already recorded for this buffer.
        if self.buffers[i].ignore_activity {
            self.remove_marker(i);
            self.buffers[i].unread = 0;
            self.buffers[i].mentioned = false;
            self.buffers[i].first_unread = None;
        }
        self.message = Some(
            if self.buffers[i].ignore_activity {
                "Ignore activity in this buffer"
            } else {
                "Notice activity in this buffer"
            }
            .to_string(),
        );
    }

    fn open_url(&mut self, url: &str) {
        let url = normalize_url(url);
        if let Err(err) = platform_open(&url) {
            self.message = Some(format!("Could not open {url}: {err}"));
        }
    }

    /// The active prompt as (prompt line, cursor column, candidate list,
    /// selected index).
    pub fn prompt_view(&self) -> Option<(String, usize, Vec<String>, usize)> {
        let edit = self.prompt.as_ref()?;
        let (prefix, candidates) = match &edit.kind {
            CricrPromptKind::SwitchBuffer { .. } => {
                let names = self
                    .switch_candidates(&edit.input)
                    .into_iter()
                    .map(|i| self.buffers[i].target.clone())
                    .collect();
                (
                    format!(
                        "Switch to buffer (default {}): ",
                        self.previous_buffer_name()
                    ),
                    names,
                )
            }
            CricrPromptKind::BrowseUrl => (
                "Browse URL: ".to_string(),
                self.browse_url_candidates(&edit.input),
            ),
            CricrPromptKind::KillBuffer => {
                let names = self
                    .kill_candidates(&edit.input)
                    .into_iter()
                    .map(|i| self.buffers[i].target.clone())
                    .collect();
                (
                    format!("Kill buffer (default {}): ", self.mode_line_name()),
                    names,
                )
            }
            CricrPromptKind::SpellReplace => ("Replacement for: ".to_string(), Vec::new()),
            CricrPromptKind::Topic { default } => {
                let prefix = if default.is_empty() {
                    "Topic: ".to_string()
                } else {
                    format!("Topic (default {default}): ")
                };
                (prefix, Vec::new())
            }
        };
        let selected = if edit.kind == CricrPromptKind::BrowseUrl {
            Self::browse_url_selected(edit, candidates.len())
        } else {
            edit.selected_index(candidates.len())
        };
        let (prompt, cursor, candidates, selected) =
            emacs::prompt::view(&prefix, edit, candidates, selected);
        let (candidates, selected) = emacs::prompt::visible_candidates(candidates, selected);
        Some((prompt, cursor, candidates, selected))
    }

    /// Whether the active prompt is drawn below its candidate list.
    pub fn prompt_below_candidates(&self) -> bool {
        self.prompt
            .as_ref()
            .is_some_and(|edit| edit.kind == CricrPromptKind::BrowseUrl)
    }

    /// Height of the minibuffer area, expanded to show prompt candidates.
    ///
    /// Within a single prompt the height only ever grows: narrowing the
    /// candidate list keeps the previously reserved rows (padded with blank
    /// lines) rather than shrinking the echo area. The height resets once the
    /// prompt closes.
    pub fn minibuffer_height(&mut self) -> u16 {
        let desired = if let Some((_, _, candidates, _)) = self.prompt_view() {
            (1 + candidates.len().min(emacs::prompt::PROMPT_CANDIDATE_ROWS)) as u16
        } else if let Some(candidates) = &self.completions {
            (1 + candidates.len().min(emacs::prompt::PROMPT_CANDIDATE_ROWS)) as u16
        } else {
            1
        };
        self.minibuffer_rows = if self.prompt.is_none() {
            desired
        } else {
            self.minibuffer_rows.max(desired)
        };
        self.minibuffer_rows
    }

    /// Clear the current buffer's terminal-title activity badge (the unread
    /// separator line itself is left in place) and restart the quiet timer, so
    /// a reply moments later isn't treated as idle activity.
    fn note_user_activity(&mut self) {
        let cur = self.current;
        self.buffers[cur].idle_marked = false;
        self.buffers[cur].last_activity_at = Instant::now();
    }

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
        let idx = self.new_buffer(0, "*Choices*".to_string(), Kind::Choices);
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
        self.buffers[idx].wrap_width = width;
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

    pub(crate) fn spell_highlight(&self, buffer: usize, row: usize) -> Option<(usize, usize)> {
        let session = self.spell_session.as_ref()?;
        (session.buffer == buffer && session.target.row == row)
            .then_some((session.target.start, session.target.end))
    }

    pub(crate) fn spell_mode_line(&self, buffer: usize) -> Option<String> {
        (self.buffers[buffer].kind == Kind::Choices)
            .then(|| self.spell_session.as_ref().map(SpellSession::mode_line))
            .flatten()
    }

    /// Whether live misspellings should use a wavy underline.
    pub(crate) fn spell_curly(&self) -> bool {
        self.config.spell.error_style.is_curly()
    }

    /// Misspelled word ranges (prompt-line columns) for the live underlines.
    pub(crate) fn flyspell_ranges(&self, buffer: usize) -> &[(usize, usize)] {
        if buffer == self.current {
            &self.flyspell_ranges
        } else {
            &[]
        }
    }

    /// Recompute the live spell-check underlines for the current buffer.
    fn refresh_flyspell(&mut self) {
        if !self.config.spell.flyspell {
            self.flyspell_ranges.clear();
            self.flyspell_input.clear();
            self.flyspell_buffer = None;
            return;
        }
        let current = self.current;
        let (supported, input, base, point, ignore) = {
            let entry = &self.buffers[current];
            let supported = entry.buffer.is_irc() && entry.buffer.editable();
            let input = entry.buffer.input();
            let base = entry.buffer.prompt_len();
            let point = (entry.buffer.point().row == entry.buffer.last_row())
                .then(|| entry.buffer.point().col.saturating_sub(base));
            let mut ignore = BTreeSet::new();
            for nick in &entry.nicks {
                ignore.insert(strip_prefixes(nick).to_lowercase());
            }
            if !entry.target.is_empty() {
                ignore.insert(entry.target.to_lowercase());
            }
            ignore.insert(self.server_name(entry.server).to_lowercase());
            (supported, input, base, point, ignore)
        };
        if !supported || input.is_empty() {
            self.flyspell_ranges.clear();
            self.flyspell_input = input;
            self.flyspell_buffer = Some(current);
            return;
        }
        if self.flyspell_buffer == Some(current) && self.flyspell_input == input {
            return;
        }
        if self.spell.is_none() && !self.flyspell_failed {
            match Checker::load(
                &self.config.spell.language,
                self.config.spell.dictionary_dir.as_deref(),
            ) {
                Ok(checker) => self.spell = Some(checker),
                Err(_) => self.flyspell_failed = true,
            }
        }
        let Some(checker) = self.spell.as_ref() else {
            self.flyspell_ranges.clear();
            self.flyspell_input = input;
            self.flyspell_buffer = Some(current);
            return;
        };
        let chars: Vec<char> = input.chars().collect();
        let text_start = flyspell_text_start(&chars);
        let mut ranges = Vec::new();
        for (start, end) in checker.misspelled_words(&input) {
            // Slash commands only spell-check their free-text arguments.
            if start < text_start {
                continue;
            }
            // Don't flag the word still being typed.
            if let Some(point) = point {
                if start <= point && point <= end {
                    continue;
                }
            }
            // Skip nicks/channels and URL-ish tokens.
            if start > 0
                && matches!(
                    chars[start - 1],
                    '#' | '@' | '+' | '&' | '~' | '!' | '/' | '.' | ':'
                )
            {
                continue;
            }
            let word: String = chars[start..end].iter().collect();
            if ignore.contains(&word.to_lowercase()) {
                continue;
            }
            ranges.push((base + start, base + end));
        }
        self.flyspell_ranges = ranges;
        self.flyspell_input = input;
        self.flyspell_buffer = Some(current);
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

    fn handle_spell_key(&mut self, key: crossterm::event::KeyEvent) {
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
                // The accepted word may lose its live underline.
                self.flyspell_input.clear();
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
            KeyCode::Char('l') if ctrl => {}
            _ => {}
        }
    }

    fn start_spell_replace(&mut self) {
        let Some(session) = self.spell_session.as_ref() else {
            return;
        };
        self.prompt = Some(emacs::prompt::PromptEdit::with_input(
            CricrPromptKind::SpellReplace,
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
        self.note_user_activity();
        // Any real command ends a `C-c C-SPC` run.
        self.next_active_origin = Option::None;
        // A pending numeric argument (Emacs universal argument), default 1.
        let arg = self.numeric_arg;
        let n = self.take_arg();
        // `C-n` on the last line reports the end of the buffer.
        if matches!(action, NextLine | PrevLine) {
            self.move_lines(if action == NextLine { n } else { -n });
            return;
        }
        match emacs::edit::perform(action, n, &mut self.current_mut().buffer) {
            emacs::edit::EditOutcome::Handled | emacs::edit::EditOutcome::ReadOnly => return,
            emacs::edit::EditOutcome::Kill(text) => {
                self.kill_new(&text, prev == LastCommand::Kill);
                self.last_command = LastCommand::Kill;
                return;
            }
            emacs::edit::EditOutcome::Undo(done) => {
                self.message = Some(if done {
                    "Undo".to_string()
                } else {
                    "No further undo information".to_string()
                });
                return;
            }
            emacs::edit::EditOutcome::Redo(done) => {
                self.message = Some(if done {
                    "Redo".to_string()
                } else {
                    "No undone changes to redo".to_string()
                });
                return;
            }
            emacs::edit::EditOutcome::Unhandled => {}
        }
        match action {
            None => {}
            Open => {
                if self.current().buffer.is_irc() && !self.current().buffer.editable() {
                    // RET on a URL opens it; elsewhere in the scrollback it
                    // appends that line to the input, unwrapping it first.
                    if let Some(url) = self.url_at_point() {
                        self.open_url(&url);
                        return;
                    }
                    let row = self.current().buffer.point().row;
                    let text = self.current().buffer.line(row).logical_text();
                    self.current_mut().buffer.append_to_input(&text);
                    return;
                }
                if matches!(self.current().kind, Kind::Scratch | Kind::Help) {
                    self.current_mut().buffer.insert_newline();
                } else {
                    self.submit_input();
                }
            }
            DabbrevExpand => self.dabbrev_expand(),
            DabbrevComplete => self.dabbrev_complete(),
            SpellWord => self.spell_word(),
            PageUp => self.page_up(),
            PageDown => self.page_down(),
            Recenter => self.recenter(arg),
            OpenLine => {}
            SetMark => {
                self.current_mut().buffer.set_mark();
                self.message = Some("Mark set".to_string());
            }
            KillRegion => self.kill_region(prev),
            CopyRegion => self.copy_region(prev),
            Yank => self.yank(),
            YankPop => self.yank_pop(prev),
            HistoryPrev => self.history_prev(),
            HistoryNext => self.history_next(),
            Complete => {
                if matches!(self.current().kind, Kind::Scratch | Kind::Help) {
                    self.current_mut().buffer.insert_str("    ");
                } else {
                    self.complete();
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
                self.message = Some("Quit".to_string());
            }
            _ => {}
        }
    }

    /// Move point by `n` lines (negative moves up).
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

    /// `M-/`: expand the word before point from another word in the buffer,
    /// cycling through candidates on repeated invocations.
    fn dabbrev_expand(&mut self) {
        let i = self.current;
        if !self.buffers[i].buffer.editable() {
            return;
        }
        // Continue cycling when the word before point is the last expansion.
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

    /// `C-M-/`: complete the word before point from every match in the
    /// buffer, inserting the common prefix and listing the candidates.
    fn dabbrev_complete(&mut self) {
        let i = self.current;
        if !self.buffers[i].buffer.editable() {
            return;
        }
        let prefix = self.buffers[i].buffer.word_before_point();
        if prefix.is_empty() {
            self.message = Some("No possible abbreviation preceding point".to_string());
            return;
        }
        let candidates = self.buffers[i].buffer.dabbrev_candidates(&prefix);
        if candidates.is_empty() {
            self.message = Some(format!("No dynamic expansion for \"{prefix}\" found"));
            return;
        }
        let completion = if candidates.len() == 1 {
            candidates[0].clone()
        } else {
            common_prefix(&candidates)
        };
        if completion.chars().count() > prefix.chars().count() {
            self.buffers[i]
                .buffer
                .replace_word_before_point(&completion);
        }
        if candidates.len() > 1 {
            self.completions = Some(candidates);
        }
    }

    /// `C-M-/` in the minibuffer: complete from the buffer being edited.
    fn prompt_dabbrev_complete(&mut self) {
        let cur = self.current;
        let prefix = self.prompt_word_before_cursor();
        if prefix.is_empty() {
            self.message = Some("No possible abbreviation preceding point".to_string());
            return;
        }
        let candidates = self.buffers[cur].buffer.dabbrev_candidates(&prefix);
        if candidates.is_empty() {
            self.message = Some(format!("No dynamic expansion for \"{prefix}\" found"));
            return;
        }
        let completion = if candidates.len() == 1 {
            candidates[0].clone()
        } else {
            common_prefix(&candidates)
        };
        if completion.chars().count() > prefix.chars().count() {
            self.prompt_replace_word_before_cursor(&completion);
        }
        if candidates.len() > 1 {
            self.message = Some(format!("Completions: {}", candidates.join("  ")));
        }
    }

    /// The word the current `M-/` cycle last inserted, if any.
    fn dabbrev_current(&self) -> Option<String> {
        self.dabbrev
            .as_ref()
            .and_then(|d| d.expansions.get(d.index).cloned())
    }

    /// Replace the word before point with the next `M-/` candidate.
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

    /// `M-/` in the minibuffer: expand the word before the cursor, drawing
    /// candidates from the buffer being edited (like Emacs searching buffers).
    fn prompt_dabbrev_expand(&mut self) {
        let cur = self.current;
        if let Some(prev) = self.dabbrev_current() {
            if self.prompt_word_before_cursor() == prev {
                let (next, word) = {
                    let d = self.dabbrev.as_ref().unwrap();
                    let next = (d.index + 1) % d.expansions.len();
                    (next, d.expansions[next].clone())
                };
                self.prompt_replace_word_before_cursor(&word);
                if let Some(d) = self.dabbrev.as_mut() {
                    d.index = next;
                }
                return;
            }
        }
        let prefix = self.prompt_word_before_cursor();
        if prefix.is_empty() {
            self.dabbrev = None;
            return;
        }
        let candidates = self.buffers[cur].buffer.dabbrev_candidates(&prefix);
        let Some(first) = candidates.first().cloned() else {
            self.dabbrev = None;
            return;
        };
        self.prompt_replace_word_before_cursor(&first);
        self.dabbrev = Some(Dabbrev {
            expansions: candidates,
            index: 0,
        });
    }

    fn prompt_word_before_cursor(&mut self) -> String {
        self.prompt_edit(|edit| {
            let chars: Vec<char> = edit.input.chars().collect();
            let end = edit.cursor.min(chars.len());
            let mut start = end;
            while start > 0 && is_word_char(chars[start - 1]) {
                start -= 1;
            }
            chars[start..end].iter().collect()
        })
        .unwrap_or_default()
    }

    fn prompt_replace_word_before_cursor(&mut self, word: &str) {
        self.prompt_edit(|edit| {
            let chars: Vec<char> = edit.input.chars().collect();
            let end = edit.cursor.min(chars.len());
            let mut start = end;
            while start > 0 && is_word_char(chars[start - 1]) {
                start -= 1;
            }
            let s = char_to_byte(&edit.input, start);
            let e = char_to_byte(&edit.input, end);
            edit.input.replace_range(s..e, word);
            edit.cursor = start + word.chars().count();
        });
    }

    /// Delete `n` characters (negative deletes backward).
    /// A screenful minus two lines, like Emacs `next-screen-context-lines`.
    fn page_lines(&self) -> usize {
        self.viewport_rows.saturating_sub(2).max(1)
    }

    /// Scroll the current buffer's window so point stays visible, moving the
    /// window only when point reaches the top or bottom edge (Emacs-style).
    fn ensure_scroll_visible(&mut self) {
        let height = self.viewport_rows.max(1);
        let cur = self.current;
        self.buffers[cur].buffer.ensure_point_visible(height, 0);
    }

    fn page_up(&mut self) {
        let n = self.page_lines();
        self.current_mut().buffer.page_backward(n);
    }

    fn page_down(&mut self) {
        let n = self.page_lines();
        self.current_mut().buffer.page_forward(n);
    }

    /// Scroll one mouse-wheel notch, carrying point so the cursor stays visible.
    fn wheel_scroll(&mut self, up: bool) {
        let height = self.viewport_rows.max(1);
        self.normalize_wheel_view(self.current, height);
        if up {
            self.current_mut().buffer.page_backward(WHEEL_LINES);
        } else {
            self.current_mut().buffer.page_forward(WHEEL_LINES);
        }
    }

    /// Align the buffer's internal view top with what the window actually shows
    /// before paging, so bottom anchoring cannot make the cursor move first.
    fn normalize_wheel_view(&mut self, buf: usize, height: usize) {
        let top = emacs::ui::buffer_display_top(&self.buffers[buf].buffer, height);
        self.buffers[buf].buffer.set_scroll(top);
    }

    /// The window and buffer area containing a screen coordinate.
    fn window_area_at_screen(&self, column: u16, row: u16) -> Option<(WindowId, Rect)> {
        self.windows.areas().iter().find_map(|(id, area)| {
            let inside = column >= area.x
                && column < area.x.saturating_add(area.width)
                && row >= area.y
                && row < area.y.saturating_add(area.height);
            inside.then_some((*id, *area))
        })
    }

    /// The window whose buffer area contains a screen coordinate.
    fn window_at_screen(&self, column: u16, row: u16) -> Option<WindowId> {
        self.window_area_at_screen(column, row).map(|(id, _)| id)
    }

    /// Focus the pane under a click, leaving its cursor where the pane last
    /// had it. Returns whether a different window was selected.
    fn focus_window_at(&mut self, column: u16, row: u16) -> bool {
        let Some(id) = self.window_at_screen(column, row) else {
            return false;
        };
        if id == self.active_window_id() {
            return false;
        }
        self.select_window(id);
        true
    }

    /// Scroll the pane under the pointer without moving focus. The active
    /// buffer keeps its live view when the same buffer is shown in another pane.
    fn wheel_scroll_at(&mut self, column: u16, row: u16, up: bool) {
        let Some((id, area)) = self.window_area_at_screen(column, row) else {
            self.wheel_scroll(up);
            return;
        };
        if id == self.active_window_id() {
            self.wheel_scroll(up);
            return;
        }
        let Some(window) = self.window(id) else {
            return;
        };
        let target = window.buffer;
        let view = window.view;
        let current = self.current;
        let current_view = capture_view(&self.buffers[current].buffer);

        restore_view(&mut self.buffers[target].buffer, view);
        self.normalize_wheel_view(target, area.height as usize);
        if up {
            self.buffers[target].buffer.page_backward(WHEEL_LINES);
        } else {
            self.buffers[target].buffer.page_forward(WHEEL_LINES);
        }
        let scrolled = capture_view(&self.buffers[target].buffer);
        self.windows.set_window_view(id, scrolled);

        if target == current {
            restore_view(&mut self.buffers[current].buffer, current_view);
        }
    }

    /// `C-l`: Emacs `recenter-top-bottom`. Without an argument the window
    /// cycles middle -> top -> bottom; with one, point's line is placed that
    /// many rows from the window top (plain `C-u` centers, negative counts
    /// from the bottom).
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
            None => {
                let next = match self.recenter_pos {
                    None | Some(RecenterPos::Bottom) => RecenterPos::Middle,
                    Some(RecenterPos::Middle) => RecenterPos::Top,
                    Some(RecenterPos::Top) => RecenterPos::Bottom,
                };
                self.recenter_pos = Some(next);
                match next {
                    RecenterPos::Middle => height / 2,
                    RecenterPos::Top => 0,
                    RecenterPos::Bottom => height - 1,
                }
            }
        };
        self.current_mut()
            .buffer
            .set_scroll(row.saturating_sub(line));
    }

    /// Add text to the kill ring and mirror the result to the native or
    /// terminal clipboard.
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

    /// `C-w`: kill the region (delete and save to the kill ring).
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

    /// `C-y`: insert the most recent kill.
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

    /// `M-y`: replace the just-yanked text with the previous kill.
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
        let current = self.current().buffer.input();
        if let Some(text) = self.history.prev(&current) {
            self.current_mut().buffer.set_input(&text);
        }
    }

    fn history_next(&mut self) {
        if let Some(text) = self.history.next() {
            self.current_mut().buffer.set_input(&text);
        }
    }

    // ---- search ------------------------------------------------------------

    fn start_search(&mut self, direction: SearchDirection) {
        let i = self.current;
        emacs::isearch::start(&self.buffers[i].buffer, &mut self.search, direction);
    }

    fn handle_search_key(&mut self, key: crossterm::event::KeyEvent) {
        let i = self.current;
        if emacs::isearch::handle_key(&mut self.buffers[i].buffer, &mut self.search, key)
            == emacs::isearch::SearchKey::Quit
        {
            self.message = Some("Quit".to_string());
        }
    }

    // ---- completion --------------------------------------------------------

    fn complete(&mut self) {
        let buf = self.current();
        let input = buf.buffer.input();
        let prompt_len = buf.buffer.prompt_len();
        let cursor = buf.buffer.point().col.saturating_sub(prompt_len);
        let chars: Vec<char> = input.chars().collect();
        let cursor = cursor.min(chars.len());
        let mut start = cursor;
        while start > 0 && !chars[start - 1].is_whitespace() {
            start -= 1;
        }
        let token: String = chars[start..cursor].iter().collect();
        let is_command = start == 0 && token.starts_with('/');

        let candidates: Vec<String> = if is_command {
            COMMANDS
                .iter()
                .filter(|c| c.starts_with(&token))
                .map(|s| s.to_string())
                .collect()
        } else {
            let lower = token.to_lowercase();
            buf.nicks
                .iter()
                .map(|n| strip_prefixes(n).to_string())
                .filter(|n| n.to_lowercase().starts_with(&lower))
                .collect()
        };
        if candidates.is_empty() {
            return;
        }
        let completion = if candidates.len() == 1 {
            let c = candidates[0].clone();
            if is_command {
                c
            } else if start == 0 {
                format!("{c}: ")
            } else {
                format!("{c} ")
            }
        } else {
            common_prefix(&candidates)
        };

        let mut new: Vec<char> = chars[..start].to_vec();
        let added = completion.chars().count();
        new.extend(completion.chars());
        new.extend_from_slice(&chars[cursor..]);
        let text: String = new.into_iter().collect();
        let buf = self.current_mut();
        buf.buffer.set_input(&text);
        let pos = Pos::new(buf.buffer.point().row, prompt_len + start + added);
        buf.buffer.set_point(pos);
    }

    // ---- formatting --------------------------------------------------------

    fn nick_style(&self, server: usize, nick: &str) -> Style {
        if nick == self.our_nick(server) {
            self.theme.my_nick
        } else {
            self.theme.other_nick
        }
    }

    /// The timestamp field for `buf`, rendered from the absolute `time` with
    /// the configured format. Repeated timestamps are blanked so only the first
    /// line of a run carries the time.
    fn time_prefix(&mut self, buf: usize, time: i64) -> String {
        let fmt = self.config.ui.timestamp_format.clone();
        let ts = format_local(time, &fmt);
        if self.buffers[buf].last_timestamp == ts {
            " ".repeat(ts.chars().count() + 1)
        } else {
            self.buffers[buf].last_timestamp = ts.clone();
            format!("{ts} ")
        }
    }

    /// Message body as spans: whole-word occurrences of our nick get
    /// `rcirc-nick-in-message`, URLs get `rcirc-url`. Returns whether our nick
    /// was mentioned.
    fn message_spans(&self, server: usize, text: &str) -> (Vec<Span>, bool) {
        let our = self.our_nick(server);
        self.markup_spans(&our, text, Style::default())
    }

    /// Tokenize `text`, applying mIRC formatting, then `rcirc-url` (bold) to
    /// URLs and `rcirc-nick-in-message` to whole-word occurrences of `our`.
    /// Non-marked text uses `base` (default for chat, server color for server
    /// lines).
    fn markup_spans(&self, our: &str, text: &str, base: Style) -> (Vec<Span>, bool) {
        let mut mentioned = false;
        let mut spans = Vec::new();
        for segment in mirc::spans(text, base) {
            self.tokenize(
                &segment.text,
                our,
                segment.style,
                &mut mentioned,
                &mut spans,
            );
        }
        (spans, mentioned)
    }

    fn tokenize(
        &self,
        text: &str,
        our: &str,
        base: Style,
        mentioned: &mut bool,
        spans: &mut Vec<Span>,
    ) {
        let mut run = String::new();
        let mut run_space: Option<bool> = None;
        for ch in text.chars() {
            let space = ch.is_whitespace();
            match run_space {
                Some(s) if s == space => run.push(ch),
                Some(s) => {
                    self.emit_run(&mut run, s, our, base, mentioned, spans);
                    run.push(ch);
                    run_space = Some(space);
                }
                None => {
                    run.push(ch);
                    run_space = Some(space);
                }
            }
        }
        if let Some(s) = run_space {
            self.emit_run(&mut run, s, our, base, mentioned, spans);
        }
    }

    fn emit_run(
        &self,
        run: &mut String,
        space: bool,
        our: &str,
        base: Style,
        mentioned: &mut bool,
        spans: &mut Vec<Span>,
    ) {
        if run.is_empty() {
            return;
        }
        let text = std::mem::take(run);
        if space {
            spans.push(Span::new(text, base));
        } else {
            spans.extend(self.token_spans(&text, our, base, mentioned));
        }
    }

    fn token_spans(&self, token: &str, our: &str, base: Style, mentioned: &mut bool) -> Vec<Span> {
        if let Some(url) = extract_url(token) {
            if let Some(start) = token.find(&url) {
                let mut spans = Vec::new();
                let before = &token[..start];
                let after = &token[start + url.len()..];
                if !before.is_empty() {
                    spans.extend(self.nick_spans(before, our, base, mentioned));
                }
                spans.push(Span::new(url, self.theme.url));
                if !after.is_empty() {
                    spans.extend(self.nick_spans(after, our, base, mentioned));
                }
                return spans;
            }
        }
        self.nick_spans(token, our, base, mentioned)
    }

    /// Highlight whole-word occurrences of `our` within `text`.
    fn nick_spans(&self, text: &str, our: &str, base: Style, mentioned: &mut bool) -> Vec<Span> {
        let chars: Vec<char> = text.chars().collect();
        let needle: Vec<char> = our.to_lowercase().chars().collect();
        if our.is_empty() || needle.len() > chars.len() {
            return vec![Span::new(text.to_string(), base)];
        }
        let lowered: Vec<char> = text.to_lowercase().chars().collect();
        let mut spans = Vec::new();
        let mut last = 0;
        let mut i = 0;
        while i + needle.len() <= chars.len() {
            let hit = lowered[i..i + needle.len()] == needle[..];
            let before_ok = i == 0 || !is_word_char(chars[i - 1]);
            let after_ok =
                i + needle.len() >= chars.len() || !is_word_char(chars[i + needle.len()]);
            if hit && before_ok && after_ok {
                if i > last {
                    spans.push(Span::new(chars[last..i].iter().collect::<String>(), base));
                }
                spans.push(Span::new(
                    chars[i..i + needle.len()].iter().collect::<String>(),
                    self.theme.nick_in_message,
                ));
                *mentioned = true;
                last = i + needle.len();
                i = last;
            } else {
                i += 1;
            }
        }
        if last < chars.len() {
            spans.push(Span::new(chars[last..].iter().collect::<String>(), base));
        }
        if spans.is_empty() {
            spans.push(Span::new(text.to_string(), base));
        }
        spans
    }

    fn chat_line(
        &mut self,
        server: usize,
        buf: usize,
        tags: &[Tag],
        nick: &str,
        text: &str,
    ) -> Line {
        let time = event_time(tags);
        let prefix = self.time_prefix(buf, time);
        let nstyle = self.nick_style(server, nick);
        let (mut body, mentioned) = self.message_spans(server, text);
        if mentioned {
            for span in &mut body {
                span.style = span.style.bold();
            }
        }
        let indent = prefix.chars().count() + nick.chars().count() + 3;
        let mut spans = vec![
            Span::new(prefix, self.theme.timestamp),
            Span::new(format!("<{nick}>"), nstyle),
            Span::new(" ".to_string(), Style::default()),
        ];
        spans.extend(body);
        let mut line = Line::from_spans(spans)
            .indented(indent)
            .with_source(format!("<{nick}> {text}"));
        line.time = Some(time);
        line
    }

    fn action_line(
        &mut self,
        server: usize,
        buf: usize,
        tags: &[Tag],
        nick: &str,
        body: &str,
    ) -> Line {
        let time = event_time(tags);
        let prefix = self.time_prefix(buf, time);
        let nstyle = self.nick_style(server, nick);
        let source = format!("[{nick} {body}]");
        let (body, _) = self.message_spans(server, body);
        let indent = prefix.chars().count() + nick.chars().count() + 2;
        let mut spans = vec![
            Span::new(prefix, self.theme.timestamp),
            Span::new("[".to_string(), Style::default()),
            Span::new(nick.to_string(), nstyle),
            Span::new(" ".to_string(), Style::default()),
        ];
        spans.extend(body);
        spans.push(Span::new("]".to_string(), Style::default()));
        let mut line = Line::from_spans(spans).indented(indent).with_source(source);
        line.time = Some(time);
        line
    }

    fn notice_line(
        &mut self,
        server: usize,
        buf: usize,
        tags: &[Tag],
        nick: &str,
        text: &str,
    ) -> Line {
        let time = event_time(tags);
        let prefix = self.time_prefix(buf, time);
        let nstyle = self.nick_style(server, nick);
        let (body, _) = self.message_spans(server, text);
        let indent = prefix.chars().count() + nick.chars().count() + 3;
        let mut spans = vec![
            Span::new(prefix, self.theme.timestamp),
            Span::new("-".to_string(), nstyle),
            Span::new(nick.to_string(), nstyle),
            Span::new("- ".to_string(), nstyle),
        ];
        spans.extend(body);
        let mut line = Line::from_spans(spans)
            .indented(indent)
            .with_source(format!("-{nick}- {text}"));
        line.time = Some(time);
        line
    }

    /// A server/event line in rcirc's default format: `*** [sender] RESPONSE
    /// text`, rendered in the `rcirc-server` face.
    fn server_line(
        &mut self,
        buf: usize,
        sender: Option<&str>,
        response: &str,
        text: &str,
    ) -> Line {
        let time = now_epoch();
        let prefix = self.time_prefix(buf, time);
        let mut head = String::from("***");
        if let Some(sender) = sender {
            head.push(' ');
            head.push_str(sender);
        }
        if !response.is_empty() {
            head.push(' ');
            head.push_str(response);
        }
        let source = if text.is_empty() {
            head.clone()
        } else {
            format!("{head} {text}")
        };
        let indent = prefix.chars().count() + head.chars().count() + usize::from(!text.is_empty());
        let mut spans = vec![
            Span::new(prefix, self.theme.timestamp),
            Span::new(head, self.theme.server),
        ];
        if !text.is_empty() {
            spans.push(Span::new(" ".to_string(), self.theme.server));
            // URLs/nick markup applies here too (rcirc-markup-urls runs on all
            // responses), with the server face as the base color.
            let our = self.our_nick(self.buffers[buf].server);
            let (body, _) = self.markup_spans(&our, text, self.theme.server);
            spans.extend(body);
        }
        let mut line = Line::from_spans(spans).indented(indent).with_source(source);
        line.time = Some(time);
        line
    }

    /// A connection/system message (`*** text`).
    fn system_line(&mut self, buf: usize, text: &str) -> Line {
        self.server_line(buf, None, "", text)
    }

    /// Echo a user-issued command (`>>> /topic ...`) in the current buffer.
    fn command_echo_line(&mut self, buf: usize, text: &str) -> Line {
        let time = now_epoch();
        let prefix = self.time_prefix(buf, time);
        let indent = prefix.chars().count() + 4;
        let mut line = Line::from_spans(vec![
            Span::new(prefix, self.theme.timestamp),
            Span::new(format!(">>> {text}"), Style::fg(Color::Gray)),
        ])
        .indented(indent);
        line.time = Some(time);
        line
    }

    /// An error/warning line (`!!! text`) in `font-lock-warning-face`.
    fn error_line(&mut self, buf: usize, text: &str) -> Line {
        let time = now_epoch();
        let prefix = self.time_prefix(buf, time);
        let indent = prefix.chars().count() + 4;
        let mut line = Line::from_spans(vec![
            Span::new(prefix, self.theme.timestamp),
            Span::new(format!("!!! {text}"), self.theme.warning),
        ])
        .indented(indent);
        line.time = Some(time);
        line
    }

    /// Rebuild a logical line from the cache: render the timestamp column from
    /// the absolute `time`, recover the body's face from its rcirc prefix.
    fn render_log_line(&mut self, buf: usize, time: i64, body: &str) -> Line {
        let server = self.buffers[buf].server;
        let prefix = self.time_prefix(buf, time);
        let prefix_w = prefix.chars().count();
        let ts_style = self.theme.timestamp;
        let mut spans = vec![Span::new(prefix, ts_style)];
        let indent;

        if let Some(rest) = body.strip_prefix('<') {
            if let Some(close) = rest.find('>') {
                let nick = rest[..close].to_string();
                let text = rest[close + 1..]
                    .strip_prefix(' ')
                    .unwrap_or(&rest[close + 1..]);
                let nstyle = self.nick_style(server, &nick);
                let (mut b, mentioned) = self.message_spans(server, text);
                if mentioned {
                    for span in &mut b {
                        span.style = span.style.bold();
                    }
                }
                indent = prefix_w + nick.chars().count() + 3;
                spans.push(Span::new(format!("<{nick}>"), nstyle));
                spans.push(Span::new(" ".to_string(), Style::default()));
                spans.extend(b);
                return self.finish_log_line(spans, indent, time);
            }
        } else if let Some(inner) = body.strip_prefix('[').and_then(|b| b.strip_suffix(']')) {
            if let Some((nick, text)) = inner.split_once(' ') {
                let nstyle = self.nick_style(server, nick);
                let (b, _) = self.message_spans(server, text);
                indent = prefix_w + nick.chars().count() + 2;
                spans.push(Span::new("[".to_string(), Style::default()));
                spans.push(Span::new(nick.to_string(), nstyle));
                spans.push(Span::new(" ".to_string(), Style::default()));
                spans.extend(b);
                spans.push(Span::new("]".to_string(), Style::default()));
                return self.finish_log_line(spans, indent, time);
            }
        } else if let Some(rest) = body.strip_prefix('-') {
            if let Some(idx) = rest.find("- ") {
                let nick = rest[..idx].to_string();
                let text = &rest[idx + 2..];
                let nstyle = self.nick_style(server, &nick);
                let (b, _) = self.message_spans(server, text);
                indent = prefix_w + nick.chars().count() + 3;
                spans.push(Span::new("-".to_string(), nstyle));
                spans.push(Span::new(nick.to_string(), nstyle));
                spans.push(Span::new("- ".to_string(), nstyle));
                spans.extend(b);
                return self.finish_log_line(spans, indent, time);
            }
        }

        // Server/system (`*** ...`), command echo (`>>> ...`), error (`!!! ...`),
        // or anything else: render the remainder with an appropriate base face.
        if let Some(rest) = body.strip_prefix("*** ") {
            let our = self.our_nick(server);
            let (b, _) = self.markup_spans(&our, rest, self.theme.server);
            indent = prefix_w + 4;
            spans.push(Span::new("*** ".to_string(), self.theme.server));
            spans.extend(b);
        } else if body.starts_with(">>> ") {
            indent = prefix_w + 4;
            spans.push(Span::new(body.to_string(), Style::fg(Color::Gray)));
        } else if body.starts_with("!!! ") {
            indent = prefix_w + 4;
            spans.push(Span::new(body.to_string(), self.theme.warning));
        } else {
            indent = prefix_w;
            spans.push(Span::new(body.to_string(), Style::default()));
        }
        self.finish_log_line(spans, indent, time)
    }

    fn finish_log_line(&self, spans: Vec<Span>, indent: usize, time: i64) -> Line {
        let mut line = Line::from_spans(spans).indented(indent);
        line.time = Some(time);
        line
    }

    /// Print an error into every buffer of `server` (mirrors rcirc's sentinel
    /// printing an `ERROR` response in all buffers on disconnect).
    fn broadcast_error(&mut self, server: usize, message: &str) {
        let text = format!("{}: {message}", self.server_name(server));
        self.broadcast_message(server, &text);
    }

    /// Print `text` verbatim as an `!!!` line into every buffer of `server`.
    fn broadcast_message(&mut self, server: usize, text: &str) {
        let targets: Vec<usize> = self
            .buffers
            .iter()
            .enumerate()
            .filter(|(_, b)| b.server == server && b.kind != Kind::Scratch)
            .map(|(i, _)| i)
            .collect();
        for idx in targets {
            let line = self.error_line(idx, text);
            self.push_line(idx, line);
        }
    }

    // ---- network events ----------------------------------------------------

    pub fn handle_event(&mut self, server: usize, event: Event) {
        match event {
            Event::Connecting { server: name } => {
                let idx = self.servers[server].buffer;
                let line = self.system_line(idx, &format!("Connecting to {name}..."));
                self.push_line(idx, line);
            }
            Event::Connected => {
                let reconnected = self.servers[server].attempt > 0;
                self.servers[server].attempt = 0;
                self.servers[server].next_at = None;
                let idx = self.servers[server].buffer;
                let text = if reconnected {
                    "Reconnected"
                } else {
                    "Connected"
                };
                let line = self.system_line(idx, text);
                self.push_line(idx, line);
                self.servers[server].connected = true;
            }
            Event::TlsEstablished => {
                let idx = self.servers[server].buffer;
                let line = self.system_line(idx, "TLS established");
                self.push_line(idx, line);
            }
            Event::Registered { nick } => {
                self.servers[server].our_nick = nick.clone();
                let idx = self.servers[server].buffer;
                let line = self.system_line(idx, &format!("Registered as {nick}"));
                self.push_line(idx, line);
            }
            Event::Disconnected { reason } => {
                self.servers[server].connected = false;
                self.broadcast_error(server, &reason);
                // `Quit` is emitted for our own /disconnect and /quit.
                if reason != "Quit" {
                    self.schedule_reconnect(server);
                }
            }
            Event::ConnectionError { error } => {
                self.servers[server].connected = false;
                // Report the underlying failure only for the first error of an
                // outage; each retry is summarized by `schedule_reconnect`
                // ("Reconnecting ... (attempt N)") rather than repeating the
                // same connect error every few seconds.
                if self.servers[server].attempt == 0 {
                    self.broadcast_error(server, &error);
                }
                self.schedule_reconnect(server);
            }
            Event::Privmsg {
                from,
                target,
                text,
                tags,
            } => {
                let idx = self.route_message(server, &from, &target);
                let mentioned = self.message_spans(server, &text).1;
                let line = self.chat_line(server, idx, &tags, &from, &text);
                self.push_line(idx, line);
                self.bump_activity(idx, mentioned);
            }
            Event::Notice {
                from,
                target,
                text,
                tags,
            } => {
                let idx = self.route_message(server, &from, &target);
                let mentioned = self.message_spans(server, &text).1;
                let line = self.notice_line(server, idx, &tags, &from, &text);
                self.push_line(idx, line);
                self.bump_activity(idx, mentioned);
            }
            Event::Action {
                from,
                target,
                text,
                tags,
            } => {
                let idx = self.route_message(server, &from, &target);
                let mentioned = self.message_spans(server, &text).1;
                let line = self.action_line(server, idx, &tags, &from, &text);
                self.push_line(idx, line);
                self.bump_activity(idx, mentioned);
            }
            Event::Ctcp {
                from,
                target,
                request,
                body,
            } => {
                let idx = self.route_message(server, &from, &target);
                let text = if body.is_empty() {
                    request
                } else {
                    format!("{request} {body}")
                };
                let line = self.server_line(idx, Some(&from), "CTCP", &text);
                self.push_line(idx, line);
            }
            Event::Join { channel, nick } => {
                let idx = self.ensure_buffer(server, channel.clone(), Kind::Channel);
                self.add_nick(idx, &nick);
                let line = self.server_line(idx, Some(&nick), "JOIN", "");
                self.push_event_line(idx, line, &nick, "JOIN");
                // Our own /join should surface the new channel as activity,
                // and marks it to be rejoined after a reconnect.
                if same_nick(&nick, &self.our_nick(server)) {
                    self.servers[server].channels.insert(channel);
                    self.bump_activity(idx, false);
                }
            }
            Event::Part {
                channel,
                nick,
                reason,
            } => {
                if same_nick(&nick, &self.our_nick(server)) {
                    self.servers[server].channels.remove(&channel);
                }
                // Do not recreate a channel buffer we've killed/parted.
                if let Some(idx) = self.find_buffer(server, &channel, Kind::Channel) {
                    self.remove_nick(idx, &nick);
                    let line =
                        self.server_line(idx, Some(&nick), "PART", &format!("{channel} {reason}"));
                    self.push_event_line(idx, line, &nick, "PART");
                }
            }
            Event::Kick {
                channel,
                nick,
                by,
                reason,
            } => {
                if same_nick(&nick, &self.our_nick(server)) {
                    self.servers[server].channels.remove(&channel);
                }
                if let Some(idx) = self.find_buffer(server, &channel, Kind::Channel) {
                    self.remove_nick(idx, &nick);
                    let text = format!("{nick} {channel} {reason}");
                    let line = self.server_line(idx, Some(&by), "KICK", text.trim_end());
                    self.push_line(idx, line);
                }
            }
            Event::Quit { nick, reason } => {
                for idx in 0..self.buffers.len() {
                    if self.buffers[idx].kind == Kind::Channel
                        && self.buffers[idx].server == server
                        && self.buffers[idx].nicks.iter().any(|n| same_nick(n, &nick))
                    {
                        self.remove_nick(idx, &nick);
                        let line = self.server_line(idx, Some(&nick), "QUIT", &reason);
                        self.push_event_line(idx, line, &nick, "QUIT");
                    }
                }
            }
            Event::Nick { old, new } => {
                let ours = same_nick(&old, &self.our_nick(server));
                if ours {
                    self.servers[server].our_nick = new.clone();
                }
                for idx in 0..self.buffers.len() {
                    if self.buffers[idx].server == server {
                        if let Some(pos) = self.buffers[idx]
                            .nicks
                            .iter()
                            .position(|n| same_nick(n, &old))
                        {
                            // Preserve channel-status prefixes (e.g. keep `@nick`).
                            let entry = {
                                let stored = &self.buffers[idx].nicks[pos];
                                let bare = strip_prefixes(stored);
                                let prefix = &stored[..stored.len() - bare.len()];
                                format!("{prefix}{new}")
                            };
                            self.buffers[idx].nicks[pos] = entry;
                        }
                    }
                }
                let idx = self.servers[server].buffer;
                let line = self.server_line(idx, Some(&old), "NICK", &new);
                self.push_line(idx, line);
                // Our own /nick should register as activity.
                if ours {
                    self.bump_activity(idx, false);
                }
            }
            Event::TopicChanged { channel, topic, by } => {
                let idx = self.ensure_buffer(server, channel.clone(), Kind::Channel);
                self.buffers[idx].topic = Some(topic.clone());
                let line = self.server_line(idx, Some(&by), "TOPIC", &topic);
                self.push_line(idx, line);
                self.bump_activity(idx, false);
            }
            Event::TopicReply { channel, topic, .. } => {
                let idx = self.ensure_buffer(server, channel.clone(), Kind::Channel);
                self.buffers[idx].topic = Some(topic.clone());
                let line = self.server_line(idx, None, "TOPIC", &topic);
                self.push_line(idx, line);
                self.bump_activity(idx, false);
            }
            Event::TopicSet {
                channel,
                setter,
                time,
            } => {
                let idx = self.ensure_buffer(server, channel.clone(), Kind::Channel);
                let when = format_time(time);
                let text = format!("Topic set by {setter} on {when}");
                let line = self.server_line(idx, None, "", &text);
                self.push_line(idx, line);
                self.bump_activity(idx, false);
            }
            Event::Mode { target, modes } => {
                // Channel modes go to the channel buffer; user modes (e.g. our
                // own `MODE nick +Ziw`) go to the server buffer.
                let idx = if is_channel(&target) {
                    Some(self.ensure_buffer(server, target.clone(), Kind::Channel))
                } else {
                    self.servers.get(server).map(|s| s.buffer)
                };
                if let Some(idx) = idx {
                    let line = self.server_line(idx, None, "MODE", &format!("{target} {modes}"));
                    self.push_line(idx, line);
                }
            }
            Event::Names { channel, nicks } => {
                let idx = self.ensure_buffer(server, channel, Kind::Channel);
                for nick in nicks {
                    self.add_nick(idx, &nick);
                }
            }
            Event::NamesEnd { channel } => {
                let idx = self.ensure_buffer(server, channel, Kind::Channel);
                let names = self.buffers[idx].nicks.join(" ");
                let line = self.server_line(idx, None, "NAMES", &names);
                self.push_line(idx, line);
            }
            Event::Whois { nick, line } => {
                let idx = self.servers[server].buffer;
                let l = self.system_line(idx, &format!("{nick}: {line}"));
                self.push_line(idx, l);
            }
            Event::Motd { text } => {
                let idx = self.servers[server].buffer;
                if !text.is_empty() {
                    let l = self.system_line(idx, &text);
                    self.push_line(idx, l);
                }
            }
            Event::ServerText {
                command,
                target,
                text,
            } => {
                if !text.is_empty() {
                    // Show channel-related numerics (e.g. topic errors) in the
                    // channel buffer, not the server buffer.
                    let idx = target
                        .as_deref()
                        .and_then(|t| self.find_buffer(server, t, Kind::Channel))
                        .or_else(|| self.servers.get(server).map(|s| s.buffer));
                    if let Some(idx) = idx {
                        let l = self.server_line(idx, None, &command, &text);
                        self.push_line(idx, l);
                        self.bump_activity(idx, false);
                    }
                }
            }
            Event::Isupport { tokens } => {
                let idx = self.servers[server].buffer;
                let line = self.system_line(idx, &format!("Supported: {}", tokens.join(" ")));
                self.push_line(idx, line);
            }
            Event::Ping { .. } | Event::Pong { .. } => {}
            Event::CapAck { caps } => {
                let idx = self.servers[server].buffer;
                let line =
                    self.system_line(idx, &format!("Capabilities enabled: {}", caps.join(" ")));
                self.push_line(idx, line);
            }
            Event::CapNak { caps } => {
                let idx = self.servers[server].buffer;
                let line =
                    self.system_line(idx, &format!("Capabilities rejected: {}", caps.join(" ")));
                self.push_line(idx, line);
            }
            Event::CapList { .. } | Event::Authenticate => {}
            Event::LoggedIn => {
                let idx = self.servers[server].buffer;
                let line = self.system_line(idx, "SASL authentication succeeded");
                self.push_line(idx, line);
            }
            Event::StandardReply { level, text } => {
                let idx = self.servers[server].buffer;
                let line = self.system_line(idx, &format!("{level}: {text}"));
                self.push_line(idx, line);
            }
            Event::Sent { .. } | Event::Received { .. } | Event::RawMessage { .. } => {}
        }
    }

    /// Route an incoming message to a buffer. Server notices (target `*` or an
    /// empty target, or sent by the server itself) go to the server buffer;
    /// channel targets go to the channel; everything else opens a query named
    /// after the other party.
    fn route_message(&mut self, server: usize, from: &str, target: &str) -> usize {
        let route = classify(
            from,
            target,
            &self.our_nick(server),
            &self.server_name(server),
        );
        match route {
            Route::Server => self.servers[server].buffer,
            Route::Channel(channel) => self.ensure_buffer(server, channel, Kind::Channel),
            Route::Query(nick) => {
                if self.is_service_nick(server, &nick) {
                    self.find_query_buffer(server, &nick)
                        .unwrap_or(self.servers[server].buffer)
                } else {
                    self.ensure_buffer(server, nick, Kind::Query)
                }
            }
        }
    }

    fn add_nick(&mut self, buf: usize, nick: &str) {
        let bare = strip_prefixes(nick);
        let existing = self.buffers[buf]
            .nicks
            .iter()
            .position(|n| same_nick(n, bare));
        match existing {
            // Keep the more informative (prefixed) spelling, e.g. `@nick`.
            Some(pos) => {
                if nick.chars().count() > self.buffers[buf].nicks[pos].chars().count() {
                    self.buffers[buf].nicks[pos] = nick.to_string();
                }
            }
            None => {
                self.buffers[buf].nicks.push(nick.to_string());
                self.buffers[buf].nicks.sort();
            }
        }
    }

    fn remove_nick(&mut self, buf: usize, nick: &str) {
        self.buffers[buf].nicks.retain(|n| !same_nick(n, nick));
    }

    // ---- loop --------------------------------------------------------------

    fn repaint_for_buffer_switch<B: Backend>(&mut self, terminal: &mut Terminal<B>) -> bool {
        emacs::terminal::repaint_for_buffer_switch(terminal, &mut self.drawn_buffer, self.current)
    }

    /// Render one frame, keeping the viewport height in sync with the backend.
    pub fn render<B: Backend>(&mut self, terminal: &mut Terminal<B>) -> Result<()> {
        let minibuffer = self.minibuffer_height();
        if let Ok(size) = terminal.size() {
            // Buffer view height = terminal rows minus the mode line and the
            // (possibly multi-row) minibuffer.
            self.viewport_rows = (size.height as usize).saturating_sub(1 + minibuffer as usize);
        }
        self.ensure_scroll_visible();
        self.refresh_flyspell();
        let full_repaint = self.repaint_for_buffer_switch(terminal);
        let mut viewport = None;
        emacs::terminal::render_frame(terminal, full_repaint, |frame| {
            viewport = crate::ui::draw(frame, self);
        })
        .map_err(|err| anyhow::anyhow!("{err}"))?;
        self.viewport = viewport;
        Ok(())
    }

    /// Run due timers (copy flash, prefix echo, reconnects, history flush).
    /// Returns whether anything that may affect the display changed.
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
        let prefix_due = emacs::prefix::deadline(&self.prefix_echo).is_some_and(|d| d <= now);
        self.echo_pending_prefix(now);
        let reconnect_due = self.next_reconnect_deadline().is_some_and(|d| d <= now);
        self.run_due_reconnects();
        let history_due = now >= self.history_flush_at;
        if history_due {
            self.save_all_history();
            self.history_flush_at = now + Duration::from_secs(self.config.history.sync_secs.max(1));
        }
        copy_due || prefix_due || reconnect_due || history_due
    }

    /// The next instant at which [`Self::poll_timers`] has work to do.
    pub fn next_deadline(&self) -> Option<Instant> {
        let mut deadline = self.history_flush_at;
        for candidate in [
            self.copy_flash.map(|(_, deadline)| deadline),
            emacs::prefix::deadline(&self.prefix_echo),
            self.next_reconnect_deadline(),
        ]
        .into_iter()
        .flatten()
        {
            deadline = deadline.min(candidate);
        }
        Some(deadline)
    }

    pub async fn run<B: Backend>(
        &mut self,
        terminal: &mut Terminal<B>,
        mut net_rx: mpsc::UnboundedReceiver<(usize, Event)>,
        mut term_rx: mpsc::UnboundedReceiver<TermEvent>,
    ) -> Result<()> {
        loop {
            self.render(terminal)?;
            self.sync_title();
            if self.should_quit {
                self.reset_title();
                self.shutdown();
                break;
            }
            let deadline = self.next_deadline();
            tokio::select! {
                Some((server, event)) = net_rx.recv() => {
                    self.handle_event(server, event);
                    // Batch a burst of server output into a single redraw.
                    while let Ok((server, event)) = net_rx.try_recv() {
                        self.handle_event(server, event);
                    }
                }
                Some(term_event) = term_rx.recv() => {
                    // Batch a burst of input (e.g. a paste) into one redraw,
                    // so the whole burst can be classified at once.
                    let mut batch = vec![term_event];
                    while let Ok(event) = term_rx.try_recv() {
                        batch.push(event);
                    }
                    self.handle_term_batch(batch);
                }
                _ = async {
                    match deadline {
                        Some(deadline) => {
                            tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await
                        }
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    self.poll_timers(Instant::now());
                }
                else => break,
            }
        }
        Ok(())
    }

    fn handle_term_batch(&mut self, mut batch: Vec<TermEvent>) {
        let now = Instant::now();
        // Alacritty on Windows reports Ctrl+Space as a plain Space. Only
        // promote a lone space; a paste burst holds typed text that must keep
        // its spaces even while Ctrl is still held after Ctrl+V.
        #[cfg(windows)]
        emacs::paste::promote_ctrl_space_in_batch(&mut batch, keymap::ctrl_is_down());
        // A burst carrying a newline followed by more input is a paste (e.g. on
        // Windows, where bracketed paste is not available); the latch keeps a
        // paste that is split across drains folding.
        let multiline = emacs::paste::is_multiline_paste(&batch);
        let pasting = multiline || self.pasting_until.is_some_and(|t| now < t);
        if pasting {
            self.pasting_until = Some(now + PASTE_LATCH);
        }
        for event in batch {
            match event {
                TermEvent::Key(key) => {
                    self.rapid_key = pasting;
                    self.handle_key(key);
                }
                TermEvent::Paste(text) => self.handle_paste(text),
                TermEvent::Mouse(mouse) => self.handle_mouse(mouse),
                TermEvent::FocusGained => self.focused = true,
                TermEvent::FocusLost => self.focused = false,
                _ => {}
            }
        }
        self.rapid_key = false;
    }

    /// A newline that arrived inside a paste burst: fold it into the input
    /// rather than sending (a space for rcirc buffers, a real newline for free
    /// text buffers).
    fn paste_newline(&mut self) {
        let i = self.current;
        if self.buffers[i].buffer.is_irc() {
            self.buffers[i].buffer.insert_char(' ');
        } else {
            self.buffers[i].buffer.insert_newline();
        }
    }

    /// Insert pasted text. In an rcirc buffer newlines become spaces (the input
    /// is a single line); the scratch buffer keeps them.
    fn handle_paste(&mut self, text: String) {
        if text.is_empty() {
            return;
        }
        // Prompt input: drop newlines.
        if self.prompt.is_some() {
            let filtered: String = text.chars().filter(|c| *c != '\r' && *c != '\n').collect();
            if filtered.is_empty() {
                return;
            }
            self.prompt_insert_str(&filtered);
            self.kills.ring.push(&filtered, false);
            return;
        }
        let i = self.current;
        let inserted = if self.buffers[i].buffer.is_irc() {
            text.chars()
                .filter(|c| *c != '\r')
                .map(|c| if c == '\n' { ' ' } else { c })
                .collect::<String>()
        } else {
            text
        };
        self.buffers[i].buffer.insert_str(&inserted);
        // Make pasted text available to C-y / M-y.
        self.kills.ring.push(&inserted, false);
    }

    /// Insert text produced by an IME commit or another non-keystroke source.
    /// Unlike a paste, this does not touch the kill ring.
    pub fn handle_text_input(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if self.prompt.is_some() {
            let filtered: String = text.chars().filter(|c| *c != '\r' && *c != '\n').collect();
            if !filtered.is_empty() {
                self.prompt_insert_str(&filtered);
            }
            return;
        }
        let i = self.current;
        let inserted = if self.buffers[i].buffer.is_irc() {
            text.chars()
                .filter(|c| *c != '\r')
                .map(|c| if c == '\n' { ' ' } else { c })
                .collect::<String>()
        } else {
            text.to_string()
        };
        self.buffers[i].buffer.insert_str(&inserted);
    }

    /// Handle one terminal event without the TUI's paste-burst batching. The
    /// GUI delivers pastes as a single `Event::Paste`.
    pub fn handle_term_event(&mut self, event: TermEvent) {
        match event {
            TermEvent::Key(key) => self.handle_key(key),
            TermEvent::Paste(text) => self.handle_paste(text),
            TermEvent::Mouse(mouse) => self.handle_mouse(mouse),
            TermEvent::FocusGained => self.focused = true,
            TermEvent::FocusLost => self.focused = false,
            _ => {}
        }
    }
}

/// Where an incoming message should be shown.
#[derive(Debug, PartialEq, Eq)]
enum Route {
    Server,
    Channel(String),
    Query(String),
}

/// Decide the destination buffer for a message from `from` addressed to
/// `target`. Server-originated traffic (`target` of `*`/empty, or sent by the
/// server itself) belongs in the server buffer; not a `#channel` → a query.
fn classify(from: &str, target: &str, our: &str, server_name: &str) -> Route {
    if target == "*" || target.is_empty() || from == server_name {
        Route::Server
    } else if is_channel(target) {
        Route::Channel(target.to_string())
    } else if target == our {
        Route::Query(from.to_string())
    } else {
        Route::Query(target.to_string())
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Whether `key` is a motion command that should leave isearch and run.
/// Byte offset of the `idx`-th char in `s`, clamped to the end.
fn char_to_byte(s: &str, idx: usize) -> usize {
    s.char_indices().nth(idx).map(|(i, _)| i).unwrap_or(s.len())
}

/// Exponential backoff delay (in seconds) for reconnect `attempt` (1-based),
/// capped at `max`.
fn reconnect_delay(attempt: u32, initial: f64, max: f64) -> f64 {
    let initial = initial.max(0.1);
    let max = max.max(initial);
    let exp = attempt.saturating_sub(1).min(20) as i32;
    (initial * 2f64.powi(exp)).min(max)
}

fn is_channel(target: &str) -> bool {
    matches!(
        target.chars().next(),
        Some('#') | Some('&') | Some('!') | Some('+')
    )
}

/// Character index where flyspell may begin checking a slash command.
///
/// Plain input is checked from the start. For slash commands, syntax and
/// arguments are skipped; only message, topic, and reason text is checked.
fn flyspell_text_start(chars: &[char]) -> usize {
    let Some(first) = chars.iter().position(|c| !c.is_whitespace()) else {
        return 0;
    };
    if chars[first] != '/' {
        return 0;
    }
    let command_end = chars[first + 1..]
        .iter()
        .position(|c| c.is_whitespace())
        .map_or(chars.len(), |i| first + 1 + i);
    let command: String = chars[first + 1..command_end]
        .iter()
        .collect::<String>()
        .to_ascii_lowercase();
    let args_start = skip_whitespace(chars, command_end);
    let after_first = skip_token(chars, args_start);
    let first_word: String = chars[args_start..after_first].iter().collect();
    match command.as_str() {
        "msg" | "notice" => skip_whitespace(chars, after_first),
        "me" | "away" | "quit" => args_start,
        "topic" if is_channel(&first_word) => skip_whitespace(chars, after_first),
        "topic" => args_start,
        "part" | "kick" => skip_whitespace(chars, after_first),
        _ => chars.len(),
    }
}

fn skip_whitespace(chars: &[char], mut i: usize) -> usize {
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    i
}

fn skip_token(chars: &[char], mut i: usize) -> usize {
    while i < chars.len() && !chars[i].is_whitespace() {
        i += 1;
    }
    i
}

fn strip_prefixes(nick: &str) -> &str {
    nick.trim_start_matches(['@', '+', '%', '&', '~'])
}

/// Compare two nicks, ignoring channel-status prefixes and ASCII case.
fn same_nick(a: &str, b: &str) -> bool {
    strip_prefixes(a).eq_ignore_ascii_case(strip_prefixes(b))
}

fn action_body(text: &str) -> Option<&str> {
    let inner = text.strip_prefix('\u{1}')?.strip_suffix('\u{1}')?;
    inner.strip_prefix("ACTION ")
}

/// The shortest unique prefix of each name (mirrors rcirc's prefix-tree
/// abbreviation used for the mode-line activity indicator).
fn abbreviate(targets: &[String]) -> Vec<String> {
    (0..targets.len())
        .map(|i| {
            let name = &targets[i];
            let chars: Vec<char> = name.chars().collect();
            for len in 1..=chars.len() {
                let prefix: String = chars[..len].iter().collect();
                if (0..targets.len()).all(|j| j == i || !targets[j].starts_with(&prefix)) {
                    return prefix;
                }
            }
            name.clone()
        })
        .collect()
}

fn common_prefix(items: &[String]) -> String {
    let Some(first) = items.first() else {
        return String::new();
    };
    let mut end = first.chars().count();
    for item in &items[1..] {
        let limit = first
            .chars()
            .zip(item.chars())
            .take_while(|(a, b)| a == b)
            .count();
        end = end.min(limit);
    }
    first.chars().take(end).collect()
}

/// The introductory text placed in the `*scratch*` buffer at startup.
fn scratch_lines() -> Vec<String> {
    let path = crate::config::default_path();
    [
        "cricr — a standalone IRC client with Emacs-style editing".to_string(),
        String::new(),
        "Welcome to the *scratch* buffer: a free-text buffer for notes and".to_string(),
        "drafts. Nothing typed here is sent to a server.".to_string(),
        String::new(),
        "Configuration".to_string(),
        "  By default cricr reads its config from:".to_string(),
        format!("      {}", path.display()),
        String::new(),
        "  A commented template is written there on first run. Edit it to add".to_string(),
        "  servers, SASL/NickServ credentials, channels, and UI options. Pass".to_string(),
        "  `cricr --config <file>` to use a different file.".to_string(),
        String::new(),
        "Discovering commands".to_string(),
        "  C-h b          list all key bindings in a *Help* buffer".to_string(),
        "  C-x b          switch buffers".to_string(),
        "  C-x 2 / C-x 3  split windows; M-g moves between them".to_string(),
        "  C-x C-c        quit".to_string(),
        "  Commands typed in a buffer start with `/` (e.g. /join, /whois).".to_string(),
        String::new(),
        "Notes".to_string(),
        "  Pasted text is added to the kill ring (recall with C-y / M-y).".to_string(),
        "  C-w / M-w / C-k mirror the kill to the system clipboard.".to_string(),
        "  In the GUI, C-y also takes a new system-clipboard value.".to_string(),
    ]
    .to_vec()
}

/// The text of the `*Help*` buffer (`C-h b`).
fn help_lines() -> Vec<String> {
    [
        "cricr key bindings",
        "",
        "Movement",
        "  C-f / C-b      forward / backward character",
        "  C-n / C-p      next / previous line",
        "  M-f / M-b      forward / backward word",
        "  C-a / C-e      beginning / end of line",
        "  M-< / M->      beginning / end of buffer",
        "  C-v / M-v      scroll up / down a screen",
        "  C-x [ / C-x ]  previous / next month",
        "  C-l            recenter (middle / top / bottom)",
        "  C-s / C-r      incremental search forward / backward",
        "  C-s C-s        repeat the last search",
        "  C-w            yank the next word or char into the search",
        "",
        "Editing",
        "  RET            send input (scrollback: open URL or copy line)",
        "  TAB            complete nick or /command",
        "  M-p / M-n      previous / next input",
        "  M-u / M-l / M-c  upcase / downcase / capitalize word",
        "  M-/            dabbrev-expand (complete from a word in the buffer)",
        "  C-M-/          dabbrev-completion (complete prefix and list matches)",
        "  M-$            spell-check the word at point",
        "  (flyspell)     misspellings are underlined as you type",
        "  C-k            kill to end of line",
        "  M-Backspace    kill word backward",
        "  M-d            kill word forward",
        "  C-d            delete character forward",
        "  C-_ / C--      undo an edit on the input line",
        "  C-M-_ / C-?    redo an undone edit",
        "  C-SPC          set mark",
        "  C-w / M-w      kill / copy region",
        "  C-y / M-y      yank / yank-pop",
        "  C-q            quoted insert",
        "",
        "Buffers",
        "  C-x b          switch buffer",
        "  C-x k          kill buffer (parts a channel)",
        "  C-x C-x        exchange point and mark",
        "  C-x C-c        quit",
        "  C-c C-SPC      jump to the next buffer with activity",
        "  C-c C-a        jump to the first unread line",
        "  C-c C-s        switch to the server buffer",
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
        "  mouse          click focuses; drag a divider; wheel scrolls that window",
        "",
        "Keyboard macros",
        "  C-x (          start defining a keyboard macro",
        "  C-x )          end the definition",
        "  C-x e          execute the last macro; e repeats it",
        "  C-u 3 C-x e    execute it three times",
        "",
        "IRC commands",
        "  C-c C-n        /names",
        "  C-c C-t        set the channel topic",
        "  C-c C-b        browse a URL found in the buffer",
        "  C-c C-i        toggle ignoring activity",
        "  C-c C-j/p/q/w/m/k/d/r/x  /join /part /query /whois /msg /kick /mode /nick /quit",
        "  C-c C-f C-b/i/u/s/f/t    bold / italic / underline / strike / fixed",
        "  C-c C-f C-d    remove formatting",
        "",
        "Help",
        "  C-h b          describe bindings (this buffer)",
        "  C-g            abort the current command",
        "",
        "Arguments",
        "  C-u            numeric argument (4); repeat to multiply (C-u C-u = 16)",
        "  M-<digit>      start a numeric argument, e.g. M-3",
        "  M--            negative argument (M-- M-u upcases the previous word)",
        "  C-u 3 C-f      forward 3 characters; C-u C-n moves down 4 lines",
        "",
        "Notes",
        "  Pasted text is added to the kill ring (recall with C-y / M-y).",
        "  C-w / M-w / C-k mirror the kill to the system clipboard.",
        "  In the GUI, C-y also takes a new system-clipboard value.",
        "  Your terminal may capture Ctrl+V for paste; rebind it (e.g. to",
        "  Ctrl+Shift+V) if you want C-v to scroll a page.",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// The OSC 2 escape sequence that sets the terminal title. Control characters
/// are stripped so a buffer name can never inject an escape sequence, and the
/// result is length-capped.
fn title_sequence(title: &str) -> String {
    format!("\u{1b}]2;{}\u{7}", sanitize_title(title))
}

/// Strip control characters and cap a window-title string.
fn sanitize_title(title: &str) -> String {
    title
        .chars()
        .filter(|c| !c.is_control() && *c != '\u{7f}')
        .take(120)
        .collect()
}

/// Give a bare host (`example.com`) a scheme so the OS opener treats it as a
/// URL rather than a program/file.
fn normalize_url(input: &str) -> String {
    let trimmed = input.trim();
    if trimmed.contains("://") || trimmed.starts_with("mailto:") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    }
}

#[cfg(target_os = "windows")]
fn platform_open(url: &str) -> std::io::Result<()> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    Command::new("cmd")
        .args(["/C", "start", "", url])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map(|_| ())
}

#[cfg(target_os = "macos")]
fn platform_open(url: &str) -> std::io::Result<()> {
    use std::process::{Command, Stdio};
    Command::new("open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn platform_open(url: &str) -> std::io::Result<()> {
    use std::process::{Command, Stdio};
    Command::new("xdg-open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
}

/// Format a unix timestamp in local time, e.g. `Sun Sep 20 20:59:52 2026`.
fn format_time(unix: i64) -> String {
    use chrono::{Local, TimeZone};
    match Local.timestamp_opt(unix, 0).single() {
        Some(dt) => dt.format("%a %b %-d %H:%M:%S %Y").to_string(),
        None => unix.to_string(),
    }
}

/// The current time as Unix epoch seconds.
fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Format `time` (epoch seconds) in local time with `fmt` (e.g. `"%H:%M"`).
fn format_local(time: i64, fmt: &str) -> String {
    Local
        .timestamp_opt(time, 0)
        .single()
        .map(|dt| dt.format(fmt).to_string())
        .unwrap_or_default()
}

/// A monotonic month index (year * 12 + month) for `time` in local time, so
/// consecutive months compare unequal. `i32::MIN` when the time is invalid.
fn month_index(time: i64) -> i32 {
    Local
        .timestamp_opt(time, 0)
        .single()
        .map(|dt| dt.year() * 12 + dt.month0() as i32)
        .unwrap_or(i32::MIN)
}

/// A cached logical line's body: its text minus the timestamp column (which is
/// the line's first span and is re-rendered on load).
fn line_body(line: &Line) -> String {
    if let Some(source) = &line.source {
        return source.clone();
    }
    if line.spans.len() <= 1 {
        return line.text();
    }
    let mut out = String::new();
    for span in &line.spans[1..] {
        out.push_str(&span.text);
    }
    out
}

/// Split a cached `*** <nick> RESPONSE ...` body into `(nick, RESPONSE)` when
/// RESPONSE is one of the mergeable events.
fn event_parts(body: &str) -> Option<(&str, &str)> {
    let rest = body.strip_prefix("*** ")?;
    let mut tokens = rest.split_whitespace();
    let nick = tokens.next()?;
    let response = tokens.next()?;
    matches!(response, "JOIN" | "PART" | "QUIT").then_some((nick, response))
}

/// Merge contiguous JOIN/PART/QUIT lines from the same nick in cached history.
/// A lone event keeps its raw body (and reason); a run of two or more becomes
/// `*** nick RESPONSE ...` with reasons dropped. The cache itself is untouched.
fn compress_history_entries(entries: Vec<history::Entry>) -> Vec<history::Entry> {
    struct Open {
        nick_key: String,
        month: i32,
        out_idx: usize,
        nick: String,
        responses: Vec<String>,
    }

    let mut out: Vec<history::Entry> = Vec::with_capacity(entries.len());
    let mut open: Option<Open> = None;
    for (time, body) in entries {
        let Some((nick, response)) = event_parts(&body) else {
            open = None;
            out.push((time, body));
            continue;
        };
        let nick_key = strip_prefixes(nick).to_ascii_lowercase();
        let month = month_index(time);
        if let Some(run) = &mut open {
            if run.nick_key == nick_key && run.month == month {
                run.responses.push(response.to_string());
                out[run.out_idx].1 = format!("*** {} {}", run.nick, run.responses.join(" "));
                continue;
            }
        }
        let out_idx = out.len();
        let nick_owned = nick.to_string();
        let responses = vec![response.to_string()];
        out.push((time, body));
        open = Some(Open {
            nick_key,
            month,
            out_idx,
            nick: nick_owned,
            responses,
        });
    }
    out
}

/// The absolute time of an event: the IRCv3 `server-time` tag when present,
/// else the current local time.
fn event_time(tags: &[Tag]) -> i64 {
    for tag in tags {
        if tag.key == "time" {
            if let Some(value) = &tag.value {
                if let Ok(dt) = DateTime::parse_from_rfc3339(value) {
                    return dt.timestamp();
                }
            }
        }
    }
    now_epoch()
}

/// Advance a point by one cell, for the next search starting position.
#[cfg(test)]
mod tests {
    use super::*;
    use emacs::clipboard::osc52_sequence;
    use emacs::text::snippet;

    #[test]
    fn abbreviate_shortest_unique_prefixes() {
        let v = vec![
            "#emacs".to_string(),
            "#emacs-dev".to_string(),
            "*scratch*".to_string(),
            "bob".to_string(),
        ];
        assert_eq!(abbreviate(&v), vec!["#emacs", "#emacs-", "*", "b"]);
        assert_eq!(abbreviate(&["#cricr".to_string()]), vec!["#"]);
    }

    #[test]
    fn common_prefix_works() {
        let items = vec!["hello".to_string(), "help".to_string(), "helm".to_string()];
        assert_eq!(common_prefix(&items), "hel");
    }

    fn press(app: &mut App, code: crossterm::event::KeyCode, mods: crossterm::event::KeyModifiers) {
        app.handle_key(crossterm::event::KeyEvent::new(code, mods));
    }

    #[test]
    fn quoted_newline_is_a_space_in_irc_but_a_break_in_scratch() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.current_mut().buffer.set_input("ab");
        press(&mut app, KeyCode::Char('q'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.buffers[ch].buffer.input(), "ab ");
        assert!(!app.buffers[ch].buffer.input().contains('\n'));

        let scratch = app
            .buffers
            .iter()
            .position(|b| b.kind == Kind::Scratch)
            .unwrap();
        app.switch_to(scratch);
        let before = app.buffers[scratch].buffer.len();
        app.current_mut().buffer.beginning_of_buffer();
        app.current_mut().buffer.insert_str("xy");
        press(&mut app, KeyCode::Char('q'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.buffers[scratch].buffer.len(), before + 1);
        assert_eq!(app.buffers[scratch].buffer.line(0).text(), "xy");
    }

    #[test]
    fn cx_b_opens_switch_prompt() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('b'), KeyModifiers::NONE);
        assert!(app
            .prompt
            .as_ref()
            .is_some_and(|edit| matches!(edit.kind, CricrPromptKind::SwitchBuffer { .. })));
        assert!(!app.should_quit);
    }

    #[test]
    fn cc_cb_twice_does_not_quit() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert!(app
            .prompt
            .as_ref()
            .is_some_and(|edit| edit.kind == CricrPromptKind::BrowseUrl));
        // A second C-c cancels the prompt; the following key does nothing odd.
        press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(app.prompt.is_none());
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert!(!app.should_quit, "C-c C-b twice must not quit");
    }

    #[test]
    fn prefix_echo_waits_for_idle_delay() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(matches!(app.prefix, Prefix::CtrlC));
        // Nothing is echoed immediately.
        assert_eq!(app.message, None);
        assert!(app.prefix_echo.is_some());

        app.echo_pending_prefix(Instant::now() + PREFIX_ECHO_DELAY);
        assert_eq!(app.message.as_deref(), Some("C-c-"));
        assert!(app.prefix_echo.is_none());
    }

    #[test]
    fn numeric_argument_echo_waits_and_matches_emacs() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();

        press(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
        // Nothing is echoed immediately; a bare C-u describes itself as "C-u".
        assert_eq!(app.message, None);
        assert!(app.prefix_echo.is_some());
        app.echo_pending_prefix(Instant::now() + PREFIX_ECHO_DELAY);
        assert_eq!(app.message.as_deref(), Some("C-u"));

        press(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
        assert_eq!(app.message.as_deref(), Some("C-u C-u"));

        press(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
        assert_eq!(app.message.as_deref(), Some("C-u C-u C-u"));
    }

    #[test]
    fn echoed_numeric_argument_updates_immediately() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();

        press(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
        app.echo_pending_prefix(Instant::now() + PREFIX_ECHO_DELAY);
        assert_eq!(app.message.as_deref(), Some("C-u"));

        press(&mut app, KeyCode::Char('3'), KeyModifiers::NONE);
        assert_eq!(app.message.as_deref(), Some("C-u 3"));
        assert!(app.prefix_echo.is_none());

        press(&mut app, KeyCode::Char('4'), KeyModifiers::NONE);
        assert_eq!(app.message.as_deref(), Some("C-u 34"));
        assert!(app.prefix_echo.is_none());
    }

    #[test]
    fn typed_numeric_arguments_echo_as_numbers() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();

        press(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('3'), KeyModifiers::NONE);
        app.echo_pending_prefix(Instant::now() + PREFIX_ECHO_DELAY);
        assert_eq!(app.message.as_deref(), Some("C-u 3"));

        let mut app = app_without_servers();
        press(&mut app, KeyCode::Char('-'), KeyModifiers::ALT);
        app.echo_pending_prefix(Instant::now() + PREFIX_ECHO_DELAY);
        assert_eq!(app.message.as_deref(), Some("C-u -"));
        press(&mut app, KeyCode::Char('2'), KeyModifiers::NONE);
        assert_eq!(app.message.as_deref(), Some("C-u -2"));
    }

    #[test]
    fn completing_a_prefix_cancels_its_echo() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert!(app
            .prompt
            .as_ref()
            .is_some_and(|edit| edit.kind == CricrPromptKind::BrowseUrl));
        assert!(app.prefix_echo.is_none());
        assert_ne!(app.message.as_deref(), Some("C-c-"));
    }

    #[test]
    fn enter_accepts_forward_search_at_match_end() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        {
            let b = &mut app.current_mut().buffer;
            b.push_plain("alpha");
            b.push_plain("beta");
            b.push_plain("gamma");
            b.beginning_of_buffer();
        }
        press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        for c in "beta".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        assert_eq!(app.current().buffer.point(), Pos::new(1, 0));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(!app.search.active);
        assert_eq!(app.current().buffer.point(), Pos::new(1, 4));
    }

    #[test]
    fn c_s_c_s_repeats_the_last_search() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        {
            let b = &mut app.current_mut().buffer;
            b.push_plain("alpha");
            b.push_plain("needle one");
            b.push_plain("middle");
            b.push_plain("needle two");
            b.beginning_of_buffer();
        }
        press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        for c in "needle".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.current().buffer.point(), Pos::new(1, 6));

        press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        assert!(app.search.active);
        assert_eq!(app.search.query, "needle");
        assert_eq!(app.current().buffer.point(), Pos::new(3, 0));

        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(!app.search.active);
        assert_eq!(app.current().buffer.point(), Pos::new(3, 6));
    }

    #[test]
    fn motion_key_exits_isearch_and_moves() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        {
            let b = &mut app.current_mut().buffer;
            b.push_plain("alpha");
            b.push_plain("beta");
            b.push_plain("gamma");
            b.beginning_of_buffer();
        }
        press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        for c in "beta".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        assert!(app.search.active);
        let found = app.current().buffer.point();
        // C-n leaves isearch at the end of the match and moves down a line.
        press(&mut app, KeyCode::Char('n'), KeyModifiers::CONTROL);
        assert!(!app.search.active);
        assert_eq!(app.current().buffer.point(), Pos::new(found.row + 1, 4));
    }

    #[test]
    fn forward_search_motion_starts_at_match_end() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        {
            let b = &mut app.current_mut().buffer;
            b.push_plain("alpha");
            b.push_plain("beta");
            b.push_plain("gamma");
            b.beginning_of_buffer();
        }
        press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        for c in "beta".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        assert_eq!(app.current().buffer.point(), Pos::new(1, 0));
        // Motion after a forward search starts at the end of "beta".
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(app.current().buffer.point(), Pos::new(1, 3));
    }

    #[test]
    fn backward_search_motion_starts_at_match_start() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        {
            let b = &mut app.current_mut().buffer;
            b.push_plain("alpha");
            b.push_plain("beta");
            b.push_plain("gamma");
            b.end_of_buffer();
        }
        press(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
        for c in "beta".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        assert_eq!(app.current().buffer.point(), Pos::new(1, 0));
        // Motion after a backward search starts at the match's beginning.
        press(&mut app, KeyCode::Char('f'), KeyModifiers::CONTROL);
        assert_eq!(app.current().buffer.point(), Pos::new(1, 1));
    }

    #[test]
    fn backward_search_keeps_matching_when_query_extends() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        {
            let b = &mut app.current_mut().buffer;
            b.push_plain("abbott");
            b.push_plain("middle");
            b.push_plain("abc");
            b.end_of_buffer();
        }
        press(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('a'), KeyModifiers::NONE);
        assert_eq!(app.current().buffer.point(), Pos::new(2, 0));
        press(&mut app, KeyCode::Char('b'), KeyModifiers::NONE);
        assert_eq!(app.current().buffer.point(), Pos::new(2, 0));
        press(&mut app, KeyCode::Char('c'), KeyModifiers::NONE);
        assert_eq!(app.current().buffer.point(), Pos::new(2, 0));
    }

    #[test]
    fn control_meta_beginning_of_buffer_exits_isearch() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        {
            let b = &mut app.current_mut().buffer;
            b.push_plain("alpha");
            b.push_plain("beta");
            b.push_plain("gamma");
            b.beginning_of_buffer();
        }
        press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        for c in "gamma".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        assert!(app.search.active);
        press(
            &mut app,
            KeyCode::Char('<'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        );
        assert!(!app.search.active);
        assert_eq!(app.current().buffer.point(), Pos::new(0, 0));
    }

    #[test]
    fn only_cx_cc_quits() {
        use crossterm::event::{KeyCode, KeyModifiers};
        for a in ['c', 'x', 'g', 'b', 'n', 'p'] {
            for b in ['c', 'x', 'g', 'b', ' ', '@'] {
                let mut app = app_without_servers();
                press(&mut app, KeyCode::Char(a), KeyModifiers::CONTROL);
                press(&mut app, KeyCode::Char(b), KeyModifiers::CONTROL);
                if a == 'x' && b == 'c' {
                    assert!(app.should_quit, "C-x C-c should quit");
                } else {
                    assert!(!app.should_quit, "C-{a} C-{b} must not quit");
                }
            }
        }
    }

    #[test]
    fn c_g_shows_quit_in_the_echo_area() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();

        press(&mut app, KeyCode::Char('g'), KeyModifiers::CONTROL);
        assert_eq!(app.message.as_deref(), Some("Quit"));

        // While a prefix is pending.
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('g'), KeyModifiers::CONTROL);
        assert_eq!(app.message.as_deref(), Some("Quit"));

        // While a prompt is open.
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('b'), KeyModifiers::NONE);
        assert!(app
            .prompt
            .as_ref()
            .is_some_and(|edit| matches!(edit.kind, CricrPromptKind::SwitchBuffer { .. })));
        press(&mut app, KeyCode::Char('g'), KeyModifiers::CONTROL);
        assert!(app.prompt.is_none());
        assert_eq!(app.message.as_deref(), Some("Quit"));

        // During isearch.
        press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('g'), KeyModifiers::CONTROL);
        assert!(!app.search.active);
        assert_eq!(app.message.as_deref(), Some("Quit"));
    }

    #[test]
    fn keyboard_macros_record_replay_and_repeat() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let before = app.current().buffer.line_text(0).len();

        // C-x ( ab C-x )
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('('), KeyModifiers::NONE);
        for c in "ab".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char(')'), KeyModifiers::NONE);
        assert_eq!(app.current().buffer.line_text(0).len(), before + 2);

        // C-x e runs it once; plain e repeats twice more.
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('e'), KeyModifiers::NONE);
        assert_eq!(app.current().buffer.line_text(0).len(), before + 4);
        press(&mut app, KeyCode::Char('e'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('e'), KeyModifiers::NONE);
        assert_eq!(app.current().buffer.line_text(0).len(), before + 8);
    }

    #[test]
    fn keyboard_macro_honors_a_numeric_argument() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();

        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('('), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char(')'), KeyModifiers::NONE);
        let before = app.current().buffer.line_text(0).len();

        // C-u 3 C-x e runs the macro three times.
        press(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('3'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('e'), KeyModifiers::NONE);
        assert_eq!(app.current().buffer.line_text(0).len(), before + 3);
    }

    #[test]
    fn c_x_e_ends_and_calls_an_in_progress_definition() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let before = app.current().buffer.line_text(0).len();

        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('('), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('z'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('e'), KeyModifiers::NONE);

        // One 'z' while defining, one from the call.
        assert_eq!(app.current().buffer.line_text(0).len(), before + 2);
        assert!(!app.kmacro.is_recording());
    }

    #[test]
    fn c_g_aborts_the_definition_and_restores_the_previous_macro() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();

        // Define a macro that inserts "a".
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('('), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('a'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char(')'), KeyModifiers::NONE);

        // Start a second macro, type "b", then abort with C-g.
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('('), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('b'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('g'), KeyModifiers::CONTROL);
        assert!(!app.kmacro.is_recording());
        assert_eq!(app.message.as_deref(), Some("Quit"));

        // The previous macro (insert "a") is restored, not the partial one.
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('e'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('e'), KeyModifiers::NONE);
        assert!(app.current().buffer.line_text(0).starts_with("abaa"));
    }

    #[test]
    fn quoted_c_g_does_not_abort_recording() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('('), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('q'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('g'), KeyModifiers::CONTROL);
        assert!(app.kmacro.is_recording());
    }

    #[test]
    fn unbound_key_reports_undefined() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        press(&mut app, KeyCode::F(1), KeyModifiers::NONE);
        assert!(app
            .message
            .as_deref()
            .unwrap_or("")
            .ends_with("is undefined"));
    }

    #[test]
    fn c_x_then_unbound_reports_undefined() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::F(1), KeyModifiers::NONE);
        assert_eq!(app.message.as_deref(), Some("C-x <f1> is undefined"));
    }

    #[test]
    fn c_c_c_n_runs_names_without_quitting() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('n'), KeyModifiers::CONTROL);
        assert!(!app.should_quit);
    }

    #[test]
    fn c_c_c_f_b_inserts_bold_code() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('f'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(app.current().buffer.input(), "\u{2}\u{f}");
    }

    #[test]
    fn toggle_ignore_activity_suppresses_activity() {
        let mut app = app_without_servers();
        let a = app.new_buffer(0, "#a".to_string(), Kind::Channel);
        app.switch_to(a);
        app.toggle_ignore_activity();
        assert!(app.buffers[a].ignore_activity);
        assert!(app.ignore_activity());
        let scratch = app
            .buffers
            .iter()
            .position(|b| b.kind == Kind::Scratch)
            .unwrap();
        app.switch_to(scratch);
        app.bump_activity(a, false);
        assert_eq!(app.buffers[a].unread, 0, "ignored buffer gets no activity");
    }

    #[test]
    fn c_c_c_t_prefills_current_topic() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let a = app.new_buffer(0, "#a".to_string(), Kind::Channel);
        app.switch_to(a);
        app.buffers[a].topic = Some("hello world".to_string());
        press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('t'), KeyModifiers::CONTROL);
        let edit = app.prompt.as_ref().expect("expected Topic prompt");
        match &edit.kind {
            CricrPromptKind::Topic { default } => {
                // The current topic is a default, not inserted editable text.
                assert_eq!(edit.input, "");
                assert_eq!(default, "hello world");
            }
            other => panic!("expected Topic prompt, got {other:?}"),
        }
        // Typing replaces (rather than appends to) the topic.
        for c in "new topic".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.prompt.is_none());
    }

    #[test]
    fn page_down_and_up_move_by_a_screenful() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        for i in 0..50 {
            app.push_line(ch, Line::plain(format!("line {i}")));
        }
        app.switch_to(ch);
        app.viewport_rows = 10; // page = 8 lines
        let bottom = app.current().buffer.point().row;
        app.perform(Action::PageUp);
        assert_eq!(app.current().buffer.point().row, bottom - 8);
        app.perform(Action::PageDown);
        assert_eq!(app.current().buffer.point().row, bottom);
    }

    #[test]
    fn c_x_bracket_jumps_between_month_separators() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        push_history_line(&mut app, ch, "apr", ts(2026, 4, 10));
        push_history_line(&mut app, ch, "may", ts(2026, 5, 2));
        push_history_line(&mut app, ch, "jun", ts(2026, 6, 3));
        app.switch_to(ch);
        let row_of = |app: &App, needle: &str| {
            (0..app.buffers[ch].buffer.len())
                .find(|&r| app.buffers[ch].buffer.line(r).text().starts_with(needle))
                .unwrap_or_else(|| panic!("missing {needle}"))
        };
        let may = row_of(&app, "--- May 2026");
        let jun = row_of(&app, "--- Jun 2026");
        assert!(may > 0 && jun > may, "separators in order");

        app.current_mut().buffer.set_point(Pos::new(0, 0));
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char(']'), KeyModifiers::NONE);
        assert_eq!(app.current().buffer.point().row, may, "next month");

        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char(']'), KeyModifiers::NONE);
        assert_eq!(app.current().buffer.point().row, jun, "next month again");

        // No later month: fall back to the end of the buffer.
        let last = app.current().buffer.last_row();
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char(']'), KeyModifiers::NONE);
        assert_eq!(app.current().buffer.point().row, last);

        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('['), KeyModifiers::NONE);
        assert_eq!(app.current().buffer.point().row, jun, "previous month");

        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('['), KeyModifiers::NONE);
        assert_eq!(
            app.current().buffer.point().row,
            may,
            "previous month again"
        );

        // No earlier month: fall back to the start of the buffer.
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('['), KeyModifiers::NONE);
        assert_eq!(app.current().buffer.point(), Pos::new(0, 0));
    }

    #[test]
    fn c_x_bracket_falls_back_to_buffer_ends() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let q = app.new_buffer(0, "someone".to_string(), Kind::Query);
        for i in 0..10 {
            app.push_line(q, Line::plain(format!("line {i}")));
        }
        app.switch_to(q);
        app.current_mut().buffer.set_point(Pos::new(4, 0));

        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char(']'), KeyModifiers::NONE);
        assert_eq!(
            app.current().buffer.point().row,
            app.current().buffer.last_row()
        );

        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('['), KeyModifiers::NONE);
        assert_eq!(app.current().buffer.point(), Pos::new(0, 0));
    }

    #[test]
    fn c_l_cycles_recenter_positions() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        for i in 0..50 {
            app.push_line(ch, Line::plain(format!("line {i}")));
        }
        app.switch_to(ch);
        app.viewport_rows = 10;
        app.current_mut().buffer.set_point(Pos::new(25, 0));

        press(&mut app, KeyCode::Char('l'), KeyModifiers::CONTROL);
        assert_eq!(app.current().buffer.scroll(), 20, "middle");
        press(&mut app, KeyCode::Char('l'), KeyModifiers::CONTROL);
        assert_eq!(app.current().buffer.scroll(), 25, "top");
        press(&mut app, KeyCode::Char('l'), KeyModifiers::CONTROL);
        assert_eq!(app.current().buffer.scroll(), 16, "bottom");
        press(&mut app, KeyCode::Char('l'), KeyModifiers::CONTROL);
        assert_eq!(app.current().buffer.scroll(), 20, "middle again");
    }

    #[test]
    fn recenter_cycle_restarts_after_another_command() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        for i in 0..50 {
            app.push_line(ch, Line::plain(format!("line {i}")));
        }
        app.switch_to(ch);
        app.viewport_rows = 10;
        app.current_mut().buffer.set_point(Pos::new(25, 0));

        press(&mut app, KeyCode::Char('l'), KeyModifiers::CONTROL);
        assert_eq!(app.current().buffer.scroll(), 20);
        press(&mut app, KeyCode::Char('p'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('l'), KeyModifiers::CONTROL);
        // Point moved to row 24; C-l centers again instead of moving to the
        // top of the window.
        assert_eq!(app.current().buffer.scroll(), 19);
    }

    #[test]
    fn recenter_honors_a_numeric_argument() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        for i in 0..50 {
            app.push_line(ch, Line::plain(format!("line {i}")));
        }
        app.switch_to(ch);
        app.viewport_rows = 10;
        app.current_mut().buffer.set_point(Pos::new(25, 0));

        // M-3 C-l: point's line three rows below the window top.
        app.numeric_arg = Some(ArgState {
            magnitude: 3,
            sign: 1,
            digits: true,
        });
        app.perform(Action::Recenter);
        assert_eq!(app.current().buffer.scroll(), 22);

        // Plain C-u C-l centers.
        app.numeric_arg = Some(ArgState {
            magnitude: 4,
            sign: 1,
            digits: false,
        });
        app.perform(Action::Recenter);
        assert_eq!(app.current().buffer.scroll(), 20);
    }

    #[test]
    fn ret_on_a_chat_line_copies_it_into_the_input() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.push_line(ch, Line::plain("hello there"));
        app.switch_to(ch);
        let rows = app.current().buffer.len();
        app.current_mut().buffer.set_point(Pos::new(0, 3));

        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);

        assert_eq!(app.current().buffer.input(), "hello there");
        assert_eq!(app.current().buffer.len(), rows, "RET must not send");
        let point = app.current().buffer.point();
        assert_eq!(point.row, app.current().buffer.last_row());
        assert_eq!(
            point.col,
            app.current().buffer.prompt_len() + "hello there".chars().count()
        );
    }

    #[test]
    fn ret_on_a_chat_line_appends_to_the_existing_input() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.push_line(ch, Line::plain("hello there"));
        app.switch_to(ch);
        app.current_mut().buffer.set_input("reply ");
        app.current_mut().buffer.set_point(Pos::new(0, 0));

        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);

        assert_eq!(app.current().buffer.input(), "reply hello there");
    }

    #[test]
    fn ret_on_a_wrapped_chat_line_copies_the_whole_message() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        let text = format!("<bob> {}", "word ".repeat(20).trim_end());
        app.fill_column = 20;
        app.buffers[ch].wrap_width = 20;
        app.push_line(ch, Line::plain(text.clone()).indented(6));
        app.switch_to(ch);
        let last_message_row = app.current().buffer.last_row() - 1;
        app.current_mut()
            .buffer
            .set_point(Pos::new(last_message_row, 8));

        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);

        assert_eq!(app.current().buffer.input(), text);
        let point = app.current().buffer.point();
        assert_eq!(point.row, app.current().buffer.last_row());
        assert_eq!(
            point.col,
            app.current().buffer.prompt_len() + text.chars().count()
        );
    }

    #[test]
    fn window_scrolls_only_at_the_edges() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        for i in 0..20 {
            app.push_line(ch, Line::plain(format!("line {i}")));
        }
        app.switch_to(ch);
        app.viewport_rows = 5;
        app.current_mut().buffer.end_of_buffer();
        app.ensure_scroll_visible();
        let bottom = app.current().buffer.scroll();
        // At the end, the window shows the last `height` rows.
        assert_eq!(bottom, app.current().buffer.last_row() + 1 - 5);

        // Moving up one line keeps the window put; point moves within it.
        app.perform(Action::PrevLine);
        app.ensure_scroll_visible();
        assert_eq!(
            app.current().buffer.scroll(),
            bottom,
            "should not scroll yet"
        );

        // Only when point reaches the top edge does the window scroll by one.
        for _ in 0..4 {
            app.perform(Action::PrevLine);
            app.ensure_scroll_visible();
        }
        assert_eq!(app.current().buffer.scroll(), bottom - 1);
    }

    #[test]
    fn yank_and_yank_pop_cycle_kill_ring() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.kills.ring.push("one", false);
        app.kills.ring.push("two", false);
        app.perform(Action::Yank);
        assert_eq!(app.current().buffer.input(), "two");
        app.perform(Action::YankPop);
        assert_eq!(app.current().buffer.input(), "one");
        app.perform(Action::YankPop);
        assert_eq!(app.current().buffer.input(), "two");
    }

    #[test]
    fn copy_region_flashes_the_other_end() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.current_mut().buffer.set_input("hello world");
        app.current_mut().buffer.set_point(Pos::new(0, 8));
        app.current_mut().buffer.set_mark();
        app.current_mut().buffer.set_point(Pos::new(0, 13));
        app.viewport_rows = 20;
        app.perform(Action::CopyRegion);
        // point was the region end, so it flashes the start
        assert_eq!(app.current().buffer.point(), Pos::new(0, 8));
        assert!(app.copy_flash.is_some());
    }

    #[test]
    fn snippet_is_single_line_and_limited() {
        assert_eq!(snippet("a\nb   c"), "a b c");
        let long = "x".repeat(100);
        assert!(snippet(&long).chars().count() <= 41);
    }

    #[test]
    fn c_minus_undoes_input_edits_after_new_output() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.current_mut().buffer.set_input("hello");
        press(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
        assert_eq!(app.current().buffer.input(), "hell");
        app.current_mut()
            .buffer
            .push_plain("someone said something");
        press(&mut app, KeyCode::Char('-'), KeyModifiers::CONTROL);
        assert_eq!(app.current().buffer.input(), "hello");
        assert_eq!(app.message.as_deref(), Some("Undo"));
    }

    #[test]
    fn undo_without_history_reports_it() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        press(&mut app, KeyCode::Char('-'), KeyModifiers::CONTROL);
        assert_eq!(app.message.as_deref(), Some("No further undo information"));
    }

    #[test]
    fn ctrl_meta_underscore_redoes_input_edits() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.current_mut().buffer.set_input("hello");
        press(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('-'), KeyModifiers::CONTROL);
        assert_eq!(app.current().buffer.input(), "hello");
        press(
            &mut app,
            KeyCode::Char('_'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        );
        assert_eq!(app.current().buffer.input(), "hell");
        assert_eq!(app.message.as_deref(), Some("Redo"));
    }

    #[test]
    fn redo_without_an_undo_reports_it() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        press(
            &mut app,
            KeyCode::Char('_'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        );
        assert_eq!(app.message.as_deref(), Some("No undone changes to redo"));
    }

    #[test]
    fn c_x_c_x_exchanges_point_and_mark() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.current_mut().buffer.set_input("hello world");
        app.current_mut().buffer.set_point(Pos::new(0, 8));
        app.current_mut().buffer.set_mark();
        app.current_mut().buffer.set_point(Pos::new(0, 13));
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        assert_eq!(app.current().buffer.point(), Pos::new(0, 8));
        assert_eq!(app.current().buffer.region_text().as_deref(), Some("world"));
    }

    #[test]
    fn c_x_c_x_without_mark_reports_it() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        assert_eq!(app.message.as_deref(), Some("No mark set in this buffer"));
    }

    #[test]
    fn kill_region_and_yank_roundtrip() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.current_mut().buffer.set_input("hello world");
        // select "world"
        app.current_mut().buffer.set_point(Pos::new(0, 8));
        app.current_mut().buffer.set_mark();
        app.current_mut().buffer.set_point(Pos::new(0, 13));
        app.perform(Action::KillRegion);
        assert_eq!(app.current().buffer.input(), "hello ");
        app.perform(Action::Yank);
        assert_eq!(app.current().buffer.input(), "hello world");
    }

    #[test]
    fn ctrl_space_sets_mark_for_copy_region() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.current_mut().buffer.set_input("hello world");
        // Mark the end, move back over "world", then copy the region.
        press(&mut app, KeyCode::Char(' '), KeyModifiers::CONTROL);
        assert_eq!(app.message.as_deref(), Some("Mark set"));
        // NUL is another common encoding of C-SPC / C-@.
        press(&mut app, KeyCode::Char('\0'), KeyModifiers::NONE);
        assert_eq!(app.message.as_deref(), Some("Mark set"));
        for _ in 0..5 {
            press(&mut app, KeyCode::Left, KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Char('w'), KeyModifiers::ALT);
        assert_eq!(app.kills.ring.current().as_deref(), Some("world"));
        assert_eq!(app.current().buffer.input(), "hello world");
    }

    #[tokio::test]
    async fn topic_command_reaches_the_wire() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (rd, mut wr) = stream.into_split();
            let mut rd = BufReader::new(rd);
            let mut buf = String::new();
            loop {
                buf.clear();
                if rd.read_line(&mut buf).await.unwrap() == 0 {
                    break;
                }
                let line = buf.trim_end().to_string();
                let upper = line.to_ascii_uppercase();
                if upper.starts_with("CAP LS") {
                    wr.write_all(b":srv CAP * LS :\r\n").await.unwrap();
                } else if upper.starts_with("CAP END") {
                    wr.write_all(b":srv 001 nick :Welcome\r\n").await.unwrap();
                } else if upper.starts_with("TOPIC ") {
                    assert!(line.contains("TOPIC #test :hello world"), "got: {line}");
                    return;
                }
            }
            panic!("no TOPIC seen");
        });

        let mut cfg = test_config();
        cfg.servers.push(crate::config::ServerConfig {
            name: "127.0.0.1".to_string(),
            port: Some(addr.port()),
            tls: Some(false),
            nick: Some("nick".to_string()),
            user_name: None,
            full_name: None,
            password: None,
            channels: Vec::new(),
            sasl: None,
            nickserv: None,
            cert: None,
            key: None,
        });
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut app = App::new(cfg, tx);
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let ch = app.new_buffer(0, "#test".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.current_mut().buffer.set_input("/topic hello world");
        app.submit_input();

        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), server).await;
    }

    #[test]
    fn c_h_b_shows_help_buffer() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        press(&mut app, KeyCode::Char('h'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('b'), KeyModifiers::NONE);
        let help = app
            .buffers
            .iter()
            .position(|b| b.target == "*Help*")
            .expect("help buffer created");
        let text: String = (0..app.buffers[help].buffer.len())
            .map(|r| app.buffers[help].buffer.line(r).text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("cricr key bindings"));
        assert!(text.contains("C-x b"));
        assert_eq!(app.current, help);
        // The list is shown from the top.
        assert_eq!(app.buffers[help].buffer.point(), Pos::new(0, 0));
    }

    #[test]
    fn cx_k_kills_selected_buffer() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let a = app.new_buffer(0, "#a".to_string(), Kind::Channel);
        app.new_buffer(0, "#b".to_string(), Kind::Channel);
        app.switch_to(a);
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('k'), KeyModifiers::NONE);
        assert!(app
            .prompt
            .as_ref()
            .is_some_and(|edit| edit.kind == CricrPromptKind::KillBuffer));
        for c in "#b".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.buffers.iter().all(|x| x.target != "#b"));
        assert!(!app.should_quit);
    }

    #[test]
    fn help_buffer_is_killable() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        press(&mut app, KeyCode::Char('h'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('b'), KeyModifiers::NONE);
        let help = app
            .buffers
            .iter()
            .position(|b| b.target == "*Help*")
            .unwrap();
        let before = app.buffers.len();
        app.kill_buffer(help);
        assert_eq!(app.buffers.len(), before - 1);
        assert!(app.buffers.iter().all(|b| b.target != "*Help*"));
    }

    #[test]
    fn killing_the_current_buffer_returns_to_the_previous_buffer() {
        let mut app = app_without_servers();
        let a = app.new_buffer(0, "#a".to_string(), Kind::Channel);
        app.switch_to(a);
        let b = app.new_buffer(0, "#b".to_string(), Kind::Channel);
        app.switch_to(b);
        // A newer buffer that was never visited must not win over the buffer
        // we actually came from.
        app.new_buffer(0, "#c".to_string(), Kind::Channel);

        app.kill_buffer(b);

        assert_eq!(app.current().target, "#a");
        assert_eq!(app.previous_buffer_name(), "*scratch*");
    }

    #[test]
    fn killing_the_current_buffer_walks_back_through_history() {
        let mut app = app_without_servers();
        let a = app.new_buffer(0, "#a".to_string(), Kind::Channel);
        app.switch_to(a);
        let b = app.new_buffer(0, "#b".to_string(), Kind::Channel);
        app.switch_to(b);
        let c = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(c);

        app.kill_buffer(c);
        assert_eq!(app.current().target, "#b");
        assert_eq!(app.previous_buffer_name(), "#a");

        let cur = app.current;
        app.kill_buffer(cur);
        assert_eq!(app.current().target, "#a");
        assert_eq!(app.previous_buffer_name(), "*scratch*");

        let cur = app.current;
        app.kill_buffer(cur);
        assert_eq!(app.current().target, "*scratch*");
    }

    #[test]
    fn killing_a_non_current_buffer_leaves_current_and_point_alone() {
        let mut app = app_without_servers();
        let a = app.new_buffer(0, "#a".to_string(), Kind::Channel);
        app.switch_to(a);
        let b = app.new_buffer(0, "#b".to_string(), Kind::Channel);
        app.switch_to(b);
        app.push_line(b, Line::plain("history".to_string()));
        app.buffers[b].buffer.set_point(Pos::new(0, 0));

        app.kill_buffer(a);

        assert_eq!(app.current, b - 1);
        assert_eq!(app.current().target, "#b");
        assert_eq!(app.buffers[app.current].buffer.point(), Pos::new(0, 0));
    }

    #[test]
    fn kill_scratch_is_refused() {
        let mut app = app_without_servers();
        let s = app
            .buffers
            .iter()
            .position(|b| b.kind == Kind::Scratch)
            .unwrap();
        let before = app.buffers.len();
        app.kill_buffer(s);
        assert_eq!(app.buffers.len(), before);
        assert!(app.message.as_deref().unwrap().contains("Cannot kill"));
    }

    #[test]
    fn part_of_killed_channel_does_not_recreate_it() {
        let mut app = app_without_servers();
        let a = app.new_buffer(0, "#a".to_string(), Kind::Channel);
        app.kill_buffer(a);
        app.handle_event(
            0,
            Event::Part {
                channel: "#a".to_string(),
                nick: "me".to_string(),
                reason: String::new(),
            },
        );
        assert!(app.buffers.iter().all(|b| b.target != "#a"));
    }

    #[test]
    fn channel_numeric_routes_to_channel_and_records_activity() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.handle_event(
            0,
            Event::ServerText {
                command: "482".to_string(),
                target: Some("#c".to_string()),
                text: "#c :You're not channel operator".to_string(),
            },
        );
        let text: Vec<String> = (0..app.buffers[ch].buffer.len())
            .map(|r| app.buffers[ch].buffer.line(r).text())
            .collect();
        assert!(text.iter().any(|l| l.contains("482")));
        assert_eq!(app.buffers[ch].unread, 1, "activity recorded");
    }

    #[test]
    fn topic_set_line_is_rendered() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.handle_event(
            0,
            Event::TopicSet {
                channel: "#c".to_string(),
                setter: "rcy".to_string(),
                time: 1_758_407_992,
            },
        );
        let text: Vec<String> = (0..app.buffers[ch].buffer.len())
            .map(|r| app.buffers[ch].buffer.line(r).text())
            .collect();
        assert!(text.iter().any(|l| l.contains("Topic set by rcy on")));
    }

    #[test]
    fn issued_command_is_echoed_in_current_buffer() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.current_mut().buffer.set_input("/topic blah");
        app.submit_input();
        let text: Vec<String> = (0..app.buffers[ch].buffer.len())
            .map(|r| app.buffers[ch].buffer.line(r).text())
            .collect();
        assert!(text.iter().any(|l| l.contains(">>> /topic blah")));
    }

    #[tokio::test]
    async fn local_command_is_echoed() {
        let mut app = app_with_unreachable_server();
        let buf = app.servers[0].buffer;
        app.current_mut().buffer.set_input("/reconnect");
        app.submit_input();
        let text: Vec<String> = (0..app.buffers[buf].buffer.len())
            .map(|r| app.buffers[buf].buffer.line(r).text())
            .collect();
        assert!(text.iter().any(|l| l.contains(">>> /reconnect")));
    }

    #[test]
    fn slash_join_switches_to_the_channel() {
        let mut app = app_without_servers();
        let start = app.new_buffer(0, "#start".to_string(), Kind::Channel);
        app.switch_to(start);
        app.current_mut().buffer.set_input("/join #new");
        app.submit_input();
        let idx = app
            .buffers
            .iter()
            .position(|b| b.target == "#new" && b.kind == Kind::Channel)
            .expect("channel buffer created");
        assert_eq!(app.current, idx, "should switch to the joined channel");
    }

    #[test]
    fn slash_msg_creates_query_buffer_and_echoes() {
        let mut app = app_without_servers();
        let start = app.new_buffer(0, "#chan".to_string(), Kind::Channel);
        app.switch_to(start);
        app.current_mut().buffer.set_input("/msg bob hi there");
        app.submit_input();
        let idx = app
            .buffers
            .iter()
            .position(|b| b.target == "bob" && b.kind == Kind::Query)
            .expect("query buffer created for the nick");
        let text: Vec<String> = (0..app.buffers[idx].buffer.len())
            .map(|r| app.buffers[idx].buffer.line(r).text())
            .collect();
        assert!(
            text.iter().any(|l| l.contains("hi there")),
            "sent message should appear in the query buffer: {text:?}"
        );
        assert_eq!(app.current, start, "stays in the originating buffer");
        // The sent line shows up as activity in the mode line.
        assert_eq!(app.buffers[idx].unread, 1, "query buffer has activity");
        let targets: Vec<String> = app.buffers.iter().map(|b| b.target.clone()).collect();
        let short = abbreviate(&targets);
        let bob = short[app.buffers.iter().position(|b| b.target == "bob").unwrap()].clone();
        assert!(
            app.activity_entries().iter().any(|(name, _)| *name == bob),
            "mode line should list the query buffer ({bob})"
        );
    }

    #[tokio::test]
    async fn own_join_records_activity() {
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = listener.accept().await;
        });

        let mut cfg = test_config();
        cfg.servers.push(crate::config::ServerConfig {
            name: "127.0.0.1".to_string(),
            port: Some(addr.port()),
            tls: Some(false),
            nick: Some("me".to_string()),
            user_name: None,
            full_name: None,
            password: None,
            channels: Vec::new(),
            sasl: None,
            nickserv: None,
            cert: None,
            key: None,
        });
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut app = App::new(cfg, tx);

        app.handle_event(
            0,
            Event::Join {
                channel: "#new".to_string(),
                nick: "me".to_string(),
            },
        );
        let idx = app
            .buffers
            .iter()
            .position(|b| b.target == "#new")
            .expect("channel buffer created");
        assert_eq!(app.buffers[idx].unread, 1, "own join records activity");
        assert!(!app.activity_entries().is_empty());
    }

    #[tokio::test]
    async fn user_mode_goes_to_server_buffer() {
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = listener.accept().await;
        });

        let mut cfg = test_config();
        cfg.servers.push(crate::config::ServerConfig {
            name: "127.0.0.1".to_string(),
            port: Some(addr.port()),
            tls: Some(false),
            nick: Some("me".to_string()),
            user_name: None,
            full_name: None,
            password: None,
            channels: Vec::new(),
            sasl: None,
            nickserv: None,
            cert: None,
            key: None,
        });
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut app = App::new(cfg, tx);
        let server_buf = app.servers[0].buffer;
        let before = app.buffers.len();

        app.handle_event(
            0,
            Event::Mode {
                target: "me".to_string(),
                modes: "+Ziw".to_string(),
            },
        );

        assert_eq!(
            app.buffers.len(),
            before,
            "user mode must not create a buffer"
        );
        let text: Vec<String> = (0..app.buffers[server_buf].buffer.len())
            .map(|r| app.buffers[server_buf].buffer.line(r).text())
            .collect();
        assert!(text.iter().any(|l| l.contains("+Ziw")));
    }

    #[tokio::test]
    async fn own_nick_change_records_activity() {
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = listener.accept().await;
        });

        let mut cfg = test_config();
        cfg.servers.push(crate::config::ServerConfig {
            name: "127.0.0.1".to_string(),
            port: Some(addr.port()),
            tls: Some(false),
            nick: Some("me".to_string()),
            user_name: None,
            full_name: None,
            password: None,
            channels: Vec::new(),
            sasl: None,
            nickserv: None,
            cert: None,
            key: None,
        });
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut app = App::new(cfg, tx);
        // Look at a channel so the server buffer is not current.
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        let server_buf = app.servers[0].buffer;

        app.handle_event(
            0,
            Event::Nick {
                old: "me".to_string(),
                new: "me2".to_string(),
            },
        );

        assert_eq!(app.servers[0].our_nick, "me2");
        assert_eq!(
            app.buffers[server_buf].unread, 1,
            "own /nick records activity"
        );
    }

    #[test]
    fn paste_folds_newlines_into_irc_input() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.handle_paste("hello\r\nworld".to_string());
        assert_eq!(app.current().buffer.input(), "hello world");
    }

    #[test]
    fn paste_preserves_spaces() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.handle_paste("two  spaces and one".to_string());
        assert_eq!(app.current().buffer.input(), "two  spaces and one");
    }

    #[test]
    fn flyspell_underlines_misspelled_input() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.current_mut().buffer.set_input("helo wrld ");
        app.refresh_flyspell();
        let base = app.current().buffer.prompt_len();
        assert_eq!(
            app.flyspell_ranges(ch),
            &[(base, base + 4), (base + 5, base + 9)]
        );

        // The word still being typed is left alone.
        app.current_mut().buffer.set_input("helo wrld");
        app.refresh_flyspell();
        assert_eq!(app.flyspell_ranges(ch), &[(base, base + 4)]);

        // Correct words have no underline.
        app.current_mut().buffer.set_input("hello world ");
        app.refresh_flyspell();
        assert!(app.flyspell_ranges(ch).is_empty());
    }

    #[test]
    fn flyspell_underlines_misspelled_server_input() {
        let mut app = app_without_servers();
        let server = app.new_buffer(0, "server".to_string(), Kind::Server);
        app.switch_to(server);
        app.current_mut().buffer.set_input("helo wrld ");
        app.refresh_flyspell();
        let base = app.current().buffer.prompt_len();
        assert_eq!(
            app.flyspell_ranges(server),
            &[(base, base + 4), (base + 5, base + 9)]
        );
    }

    #[test]
    fn flyspell_text_start_for_slash_commands() {
        fn checked(input: &str) -> String {
            let chars: Vec<char> = input.chars().collect();
            chars[flyspell_text_start(&chars)..].iter().collect()
        }

        assert_eq!(checked("helo wrld "), "helo wrld ");
        assert_eq!(checked("/msg sabetts helo wrld "), "helo wrld ");
        assert_eq!(checked("/notice sabetts helo "), "helo ");
        assert_eq!(checked("/me waves at everyone "), "waves at everyone ");
        assert_eq!(checked("/topic #chan new topic "), "new topic ");
        assert_eq!(checked("/topic new topic "), "new topic ");
        assert_eq!(checked("/part #chan bye now "), "bye now ");
        assert_eq!(checked("/quit bye now "), "bye now ");
        assert_eq!(checked("/kick sabetts bye now "), "bye now ");
        assert_eq!(checked("/away brb lunch "), "brb lunch ");
        assert_eq!(checked("/join #chan key "), "");
        assert_eq!(checked("/nick newnick "), "");
        assert_eq!(checked("/whois sabetts "), "");
        assert_eq!(checked("/mode #chan +o sabetts "), "");
        assert_eq!(checked("/nickserv identify secret "), "");
        assert_eq!(checked("/quote PRIVMSG #chan :helo "), "");
        assert_eq!(checked("/"), "");
        assert_eq!(checked("/msg"), "");
    }

    #[test]
    fn flyspell_checks_only_free_text_in_slash_commands() {
        fn checked(app: &mut App, buffer: usize, input: &str) -> String {
            app.current_mut().buffer.set_input(input);
            app.refresh_flyspell();
            let base = app.current().buffer.prompt_len();
            app.flyspell_ranges(buffer)
                .iter()
                .map(|&(start, end)| {
                    input
                        .chars()
                        .skip(start - base)
                        .take(end - start)
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join(" ")
        }

        let mut app = app_without_servers();
        let server = app.new_buffer(0, "server".to_string(), Kind::Server);
        app.switch_to(server);
        assert_eq!(checked(&mut app, server, "helo wrld "), "helo wrld");
        assert_eq!(
            checked(&mut app, server, "/msg sabetts helo wrld "),
            "helo wrld"
        );
        assert_eq!(checked(&mut app, server, "/notice sabetts helo "), "helo");
        assert_eq!(
            checked(&mut app, server, "/me wavs everywun "),
            "wavs everywun"
        );
        assert_eq!(
            checked(&mut app, server, "/topic #chan nuu topik "),
            "nuu topik"
        );
        assert_eq!(checked(&mut app, server, "/topic nuu topik "), "nuu topik");
        assert_eq!(
            checked(&mut app, server, "/part #chan byee noww "),
            "byee noww"
        );
        assert_eq!(checked(&mut app, server, "/quit byee noww "), "byee noww");
        assert_eq!(
            checked(&mut app, server, "/kick sabetts byee noww "),
            "byee noww"
        );
        assert_eq!(
            checked(&mut app, server, "/away awayy messag "),
            "awayy messag"
        );
        assert_eq!(checked(&mut app, server, "/join #chan key "), "");
        assert_eq!(checked(&mut app, server, "/nick newnick "), "");
        assert_eq!(checked(&mut app, server, "/whois sabetts "), "");
        assert_eq!(checked(&mut app, server, "/nickserv identify secret "), "");

        let channel = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(channel);
        assert_eq!(checked(&mut app, channel, "/msg sabetts helo "), "helo");

        let help = app.new_buffer(0, "*Help*".to_string(), Kind::Help);
        app.switch_to(help);
        app.refresh_flyspell();
        assert!(app.flyspell_ranges(help).is_empty());
    }

    #[test]
    fn flyspell_underlines_are_drawn_in_the_prompt() {
        use ratatui::backend::TestBackend;
        use ratatui::style::Modifier;
        use ratatui::Terminal;

        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.current_mut().buffer.set_input("helo wrld ");
        app.refresh_flyspell();

        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
        terminal
            .draw(|frame| {
                crate::ui::draw(frame, &mut app);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let width = buffer.area.width as usize;
        let mut found = false;
        for y in 0..buffer.area.height as usize {
            for x in 0..width.saturating_sub(3) {
                let cells = &buffer.content()[y * width + x..y * width + x + 4];
                let text: String = cells.iter().map(|cell| cell.symbol()).collect();
                if text == "helo" {
                    found = true;
                    for cell in cells {
                        assert!(cell.modifier.contains(Modifier::UNDERLINED));
                        assert!(cell.modifier.contains(emacs::ui::UNDERCURL));
                    }
                }
            }
        }
        assert!(found, "misspelled word should be rendered");
    }

    #[test]
    fn pasted_newline_does_not_send() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.current_mut().buffer.set_input("hello");
        // A newline arriving in a paste burst folds into the input.
        app.rapid_key = true;
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.current().buffer.input(), "hello ");
        // A typed Enter still sends.
        app.rapid_key = false;
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.current().buffer.input(), "");
    }

    #[test]
    fn multiline_paste_burst_is_recognized() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let ch = |c: char| TermEvent::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        let enter = || TermEvent::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        // A typed letter then Enter: Enter is last, so it's not a paste.
        assert!(!emacs::paste::is_multiline_paste(&[ch('a'), enter()]));
        // A multiline paste: the newline is followed by more text.
        assert!(emacs::paste::is_multiline_paste(&[
            ch('a'),
            enter(),
            ch('b')
        ]));
    }

    #[test]
    fn focus_events_toggle_the_cursor() {
        let mut app = app_without_servers();
        assert!(app.has_focus());
        app.handle_term_batch(vec![TermEvent::FocusLost]);
        assert!(!app.has_focus());
        app.handle_term_batch(vec![TermEvent::FocusGained]);
        assert!(app.has_focus());
    }

    #[test]
    fn cursor_is_not_drawn_while_unfocused() {
        use ratatui::backend::TestBackend;
        use ratatui::style::Color as RColor;

        let mut app = app_without_servers();
        let mut terminal = Terminal::new(TestBackend::new(40, 10)).unwrap();
        let cursor_cells = |terminal: &Terminal<TestBackend>| {
            terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .filter(|cell| cell.bg == RColor::Yellow)
                .count()
        };

        terminal
            .draw(|frame| {
                crate::ui::draw(frame, &mut app);
            })
            .unwrap();
        assert!(cursor_cells(&terminal) > 0);

        app.handle_term_batch(vec![TermEvent::FocusLost]);
        terminal
            .draw(|frame| {
                crate::ui::draw(frame, &mut app);
            })
            .unwrap();
        assert_eq!(cursor_cells(&terminal), 0);

        app.handle_term_batch(vec![TermEvent::FocusGained]);
        terminal
            .draw(|frame| {
                crate::ui::draw(frame, &mut app);
            })
            .unwrap();
        assert!(cursor_cells(&terminal) > 0);
    }

    #[cfg(windows)]
    #[test]
    fn alacritty_space_promotion_skips_paste_bursts() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let space = || TermEvent::Key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
        let ch = |c: char| TermEvent::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));

        let mut lone = vec![space()];
        emacs::paste::promote_ctrl_space_in_batch(&mut lone, true);
        let TermEvent::Key(key) = &lone[0] else {
            panic!("expected key");
        };
        assert!(key.modifiers.contains(KeyModifiers::CONTROL));

        // A pasted burst must keep its spaces as typed text.
        let mut burst = vec![ch('r'), ch('e'), space(), ch('d')];
        emacs::paste::promote_ctrl_space_in_batch(&mut burst, true);
        let TermEvent::Key(key) = &burst[2] else {
            panic!("expected key");
        };
        assert!(!key.modifiers.contains(KeyModifiers::CONTROL));

        // Without Ctrl held, a lone space stays a space.
        let mut plain = vec![space()];
        emacs::paste::promote_ctrl_space_in_batch(&mut plain, false);
        let TermEvent::Key(key) = &plain[0] else {
            panic!("expected key");
        };
        assert!(!key.modifiers.contains(KeyModifiers::CONTROL));
    }

    #[test]
    fn burst_letter_enter_sends_but_multiline_paste_folds() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let key = |c: char| TermEvent::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        let enter = || TermEvent::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);

        // Typing "!" then Enter quickly: Enter is the last key, so it sends.
        app.current_mut().buffer.set_input("hi");
        app.handle_term_batch(vec![key('!'), enter()]);
        assert_eq!(app.current().buffer.input(), "");

        // A multiline paste: the newline folds instead of sending.
        app.current_mut().buffer.set_input("a");
        app.handle_term_batch(vec![enter(), key('b')]);
        assert_eq!(app.current().buffer.input(), "a b");
    }

    #[test]
    fn paste_adds_to_kill_ring() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.handle_paste("hello\nworld".to_string());
        assert_eq!(app.current().buffer.input(), "hello world");
        assert_eq!(app.kills.ring.current().as_deref(), Some("hello world"));
    }

    #[test]
    fn osc52_sequence_encodes_text() {
        assert_eq!(
            osc52_sequence("hi").as_deref(),
            Some("\u{1b}]52;c;aGk=\u{7}")
        );
        assert_eq!(osc52_sequence(""), None);
    }

    #[test]
    fn title_sequence_sanitizes_and_wraps() {
        assert_eq!(title_sequence("cricr"), "\u{1b}]2;cricr\u{7}");
        // Control characters (a stray BEL/ESC) can't inject escapes.
        assert_eq!(title_sequence("a\u{7}b\u{1b}c"), "\u{1b}]2;abc\u{7}");
    }

    #[test]
    fn terminal_title_lists_active_buffers() {
        let mut app = app_without_servers();
        app.config.ui.title_badge = true;
        let a = app.new_buffer(0, "#a".to_string(), Kind::Channel);
        let b = app.new_buffer(0, "bob".to_string(), Kind::Query);
        app.switch_to(a);
        assert_eq!(app.terminal_title(), "cricr");

        app.bump_activity(b, false);
        let title = app.terminal_title();
        assert!(title.starts_with("cricr ["), "unexpected title: {title}");
        assert!(title.contains('b'), "activity buffer missing: {title}");

        // Visiting the buffer clears its activity, dropping it from the title.
        app.switch_to(b);
        assert_eq!(app.terminal_title(), "cricr");
    }

    #[test]
    fn idle_marker_badges_the_current_buffer_title() {
        let mut app = app_without_servers();
        app.config.ui.title_badge = true;
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        assert_eq!(app.terminal_title(), "cricr");

        // An idle post in the visible buffer drops the separator and badges it.
        app.idle_mark = Duration::ZERO;
        app.push_line(ch, Line::plain("hi"));
        app.bump_activity(ch, false);
        let title = app.terminal_title();
        assert!(title.starts_with("cricr ["), "expected a badge: {title}");

        // Leaving the buffer clears the badge (and the separator).
        let scratch = app
            .buffers
            .iter()
            .position(|b| b.kind == Kind::Scratch)
            .unwrap();
        app.switch_to(scratch);
        assert_eq!(app.terminal_title(), "cricr");
    }

    #[test]
    fn activity_clears_the_current_buffer_badge() {
        let mut app = app_without_servers();
        app.config.ui.title_badge = true;
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        // An idle post badges the buffer being viewed.
        app.idle_mark = Duration::ZERO;
        app.push_line(ch, Line::plain("hi"));
        app.bump_activity(ch, false);
        assert!(app.buffers[ch].idle_marked);
        assert!(app.terminal_title().starts_with("cricr ["));

        // Being active in the buffer clears the badge (the separator stays).
        app.perform(Action::PrevLine);
        assert!(!app.buffers[ch].idle_marked);
        assert_eq!(app.terminal_title(), "cricr");
        assert!(
            app.buffers[ch].marker_row.is_some(),
            "separator should remain"
        );
    }

    #[test]
    fn prefix_commands_clear_the_current_buffer_badge() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        app.config.ui.title_badge = true;
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.idle_mark = Duration::ZERO;
        app.push_line(ch, Line::plain("hi"));
        app.bump_activity(ch, false);
        assert!(app.buffers[ch].idle_marked);
        assert!(app.terminal_title().starts_with("cricr ["));

        // C-c C-b opens the browse prompt; the prefix itself acknowledges the
        // buffer even though it never reaches `perform`.
        press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert!(app
            .prompt
            .as_ref()
            .is_some_and(|edit| edit.kind == CricrPromptKind::BrowseUrl));
        assert!(!app.buffers[ch].idle_marked);
        assert_eq!(app.terminal_title(), "cricr");
    }

    #[test]
    fn user_activity_resets_the_idle_timer() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        // The buffer has been quiet for a long time...
        app.buffers[ch].last_activity_at = Instant::now()
            .checked_sub(Duration::from_secs(600))
            .unwrap_or_else(Instant::now);
        // ...then the user posts.
        app.perform(Action::Open);
        // A reply moments later is not idle activity: no separator, no badge.
        app.push_line(ch, Line::plain("reply"));
        app.bump_activity(ch, false);
        assert!(
            app.buffers[ch].marker_row.is_none(),
            "a reply right after posting must not be marked unread"
        );
        assert!(!app.buffers[ch].idle_marked);
    }

    #[test]
    fn title_badge_off_does_not_touch_title() {
        let mut app = app_without_servers();
        app.config.ui.title_badge = false;
        let b = app.new_buffer(0, "bob".to_string(), Kind::Query);
        app.bump_activity(b, false);
        // Disabled: sync is a no-op and nothing is cached (or written).
        app.sync_title();
        assert!(app.last_title.is_empty());
    }

    #[test]
    fn paste_into_scratch_keeps_newlines() {
        let mut app = app_without_servers();
        // Clear the seeded startup text so the paste lands at the top.
        app.current_mut().buffer.clear();
        app.handle_paste("a\nb".to_string());
        assert_eq!(app.current().buffer.line(0).text(), "a");
        assert_eq!(app.current().buffer.line(1).text(), "b");
    }

    #[test]
    fn scratch_buffer_shows_startup_help() {
        let app = app_without_servers();
        let scratch = app.current();
        let text: String = (0..scratch.buffer.len())
            .map(|r| scratch.buffer.line(r).text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("C-h b"), "should mention C-h b for bindings");
        assert!(
            text.contains("cricr --config"),
            "should explain config file"
        );
        assert!(text.to_lowercase().contains("configuration"));
    }

    fn hist_config(dir: &Path) -> Config {
        let mut cfg: Config = toml::from_str(
            "[history]\nenabled = true\n[[servers]]\nname = \"127.0.0.1\"\nport = 1\ntls = false\nnick = \"nick\"\n",
        )
        .unwrap();
        cfg.history.dir = Some(dir.to_path_buf());
        cfg
    }

    fn push_history_line(app: &mut App, ch: usize, body: &str, time: i64) {
        let mut line = Line::styled(format!("<alice> {body}"), Style::default());
        line.time = Some(time);
        app.push_line(ch, line);
    }

    /// An epoch timestamp for noon local time on the given date.
    fn ts(year: i32, month: u32, day: u32) -> i64 {
        Local
            .with_ymd_and_hms(year, month, day, 12, 0, 0)
            .single()
            .unwrap()
            .timestamp()
    }

    fn buffer_text(app: &App, idx: usize) -> Vec<String> {
        (0..app.buffers[idx].buffer.len())
            .map(|r| app.buffers[idx].buffer.line(r).text())
            .collect()
    }

    #[test]
    fn month_change_inserts_date_separator() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        push_history_line(&mut app, ch, "one", ts(2026, 4, 10));
        push_history_line(&mut app, ch, "two", ts(2026, 4, 20));
        push_history_line(&mut app, ch, "three", ts(2026, 5, 2));
        let text = buffer_text(&app, ch);
        // Only the month *change* is marked; the first line is not.
        assert!(
            !text.iter().any(|l| l.starts_with("--- Apr 2026")),
            "{text:?}"
        );
        let separators: Vec<&String> = text
            .iter()
            .filter(|l| l.starts_with("--- May 2026"))
            .collect();
        assert_eq!(separators.len(), 1, "{text:?}");
        assert!(separators[0].starts_with("--- May 2026 "), "{text:?}");
        assert!(separators[0].ends_with('-'), "{text:?}");
        assert_eq!(separators[0].chars().count(), app.fill_column);
    }

    #[tokio::test]
    async fn history_load_inserts_date_separators() {
        let dir = std::env::temp_dir().join(format!("cricr-hist-months-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg = hist_config(&dir);
        {
            let (tx, _rx) = mpsc::unbounded_channel();
            let mut app = App::new(cfg.clone(), tx);
            let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
            push_history_line(&mut app, ch, "apr", ts(2026, 4, 1));
            push_history_line(&mut app, ch, "may", ts(2026, 5, 1));
            app.save_all_history();
        }

        let (tx, _rx) = mpsc::unbounded_channel();
        let mut app = App::new(cfg, tx);
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        let text = buffer_text(&app, ch);
        assert!(
            text.iter().any(|l| l.starts_with("--- May 2026")),
            "date separator missing on reload: {text:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn history_is_saved_and_prefilled_on_join() {
        let dir = std::env::temp_dir().join(format!("cricr-hist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg = hist_config(&dir);

        {
            let (tx, _rx) = mpsc::unbounded_channel();
            let mut app = App::new(cfg.clone(), tx);
            let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
            let mut line = Line::styled("<alice> hello there", Style::default());
            line.time = Some(1_700_000_000);
            app.push_line(ch, line);
            app.save_all_history();
        }

        // A fresh app loads the cache when the channel buffer is created.
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut app = App::new(cfg, tx);
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        let text: Vec<String> = (0..app.buffers[ch].buffer.len())
            .map(|r| app.buffers[ch].buffer.line(r).text())
            .collect();
        assert!(
            text.iter().any(|l| l.contains("hello there")),
            "preloaded history missing: {text:?}"
        );
        // An unread separator marks where the preloaded history ends.
        let marker = app.buffers[ch]
            .marker_row
            .expect("history separator inserted");
        assert!(
            text[marker].starts_with("---"),
            "not a separator: {:?}",
            text[marker]
        );
        let hello = text.iter().position(|l| l.contains("hello there")).unwrap();
        assert!(marker > hello, "separator should follow the history");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn history_keeps_preloaded_lines_across_saves() {
        let dir = std::env::temp_dir().join(format!("cricr-hist-keep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg = hist_config(&dir);

        // First session writes one line.
        {
            let (tx, _rx) = mpsc::unbounded_channel();
            let mut app = App::new(cfg.clone(), tx);
            let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
            let mut line = Line::styled("<alice> first", Style::default());
            line.time = Some(1_700_000_000);
            app.push_line(ch, line);
            app.save_all_history();
        }

        // Second session loads it, adds a line, and saves again. The save must
        // include the preloaded line, not just the newly added one.
        {
            let (tx, _rx) = mpsc::unbounded_channel();
            let mut app = App::new(cfg.clone(), tx);
            let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
            let mut line = Line::styled("<bob> second", Style::default());
            line.time = Some(1_700_000_060);
            app.push_line(ch, line);
            app.save_all_history();
        }

        // Third session still sees both lines.
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut app = App::new(cfg, tx);
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        let text: Vec<String> = (0..app.buffers[ch].buffer.len())
            .map(|r| app.buffers[ch].buffer.line(r).text())
            .collect();
        assert!(
            text.iter().any(|l| l.contains("first")),
            "preloaded history dropped after a later save: {text:?}"
        );
        assert!(text.iter().any(|l| l.contains("second")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn history_appends_new_lines_across_saves() {
        let dir = std::env::temp_dir().join(format!("cricr-hist-append-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg = hist_config(&dir);

        {
            let (tx, _rx) = mpsc::unbounded_channel();
            let mut app = App::new(cfg.clone(), tx);
            let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
            push_history_line(&mut app, ch, "one", 1_700_000_000);
            app.save_all_history();
        }
        {
            let (tx, _rx) = mpsc::unbounded_channel();
            let mut app = App::new(cfg.clone(), tx);
            let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
            push_history_line(&mut app, ch, "two", 1_700_000_001);
            app.save_all_history();
            push_history_line(&mut app, ch, "three", 1_700_000_002);
            app.save_all_history();
        }

        let entries = history::load(&dir, "127.0.0.1", "#c", 10);
        assert_eq!(entries.len(), 3, "entries: {entries:?}");
        for word in ["one", "two", "three"] {
            let n = entries.iter().filter(|(_, b)| b.contains(word)).count();
            assert_eq!(n, 1, "{word} should appear once: {entries:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn history_grows_beyond_scrollback() {
        let dir = std::env::temp_dir().join(format!("cricr-hist-grow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = hist_config(&dir);
        cfg.ui.scrollback_lines = 2;

        let (tx, _rx) = mpsc::unbounded_channel();
        let mut app = App::new(cfg, tx);
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        push_history_line(&mut app, ch, "one", 1_700_000_000);
        push_history_line(&mut app, ch, "two", 1_700_000_001);
        push_history_line(&mut app, ch, "three", 1_700_000_002);
        app.save_all_history();

        // The on-screen scrollback is capped...
        assert!(
            app.buffers[ch].buffer.len() <= 2,
            "display should be capped at scrollback_lines"
        );
        // ...but the cache keeps every line.
        let entries = history::load(&dir, "127.0.0.1", "#c", 10);
        assert_eq!(entries.len(), 3, "cache must not truncate: {entries:?}");
        assert!(entries.iter().any(|(_, b)| b.contains("one")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn history_reload_rewraps_to_current_width() {
        let dir = std::env::temp_dir().join(format!("cricr-hist-wrap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = hist_config(&dir);
        cfg.ui.fill_column = 70;

        let long = format!("<alice> {}", "word ".repeat(40));
        {
            let (tx, _rx) = mpsc::unbounded_channel();
            let mut app = App::new(cfg.clone(), tx);
            let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
            let mut line = Line::styled(long.clone(), Style::default());
            line.time = Some(1_700_000_000);
            app.push_line(ch, line);
            app.save_all_history();
        }

        // Reloading at a much narrower width wraps the one logical line.
        cfg.ui.fill_column = 20;
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut app = App::new(cfg, tx);
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        assert!(
            app.buffers[ch].buffer.len() > 3,
            "expected the long line to wrap into several rows"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn visible_buffers_reflow_to_their_pane_widths() {
        let mut app = app_without_servers();
        app.fill_column = 80;
        let a = app.new_buffer(0, "#a".to_string(), Kind::Channel);
        let b = app.new_buffer(0, "#b".to_string(), Kind::Channel);
        let long = format!("{} TAILWORD", "word ".repeat(40).trim_end());
        app.push_line(a, Line::plain(long.clone()));
        app.push_line(b, Line::plain(long.clone()));
        let wide_rows = app.buffers[a].buffer.len();

        app.reflow_visible_buffers(&[(a, 20), (b, 40)]);
        assert_eq!(app.buffers[a].wrap_width, 20);
        assert_eq!(app.buffers[b].wrap_width, 40);
        assert!(app.buffers[a].buffer.len() > wide_rows);
        for row in 0..app.buffers[a].buffer.len() {
            assert!(app.buffers[a].buffer.line(row).char_len() <= 20);
        }
        for row in 0..app.buffers[b].buffer.len() {
            assert!(app.buffers[b].buffer.line(row).char_len() <= 40);
        }
        assert!(app.buffers[a]
            .buffer
            .line(0)
            .logical_text()
            .contains("TAILWORD"));

        app.reflow_visible_buffers(&[(a, 80), (b, 80)]);
        assert_eq!(app.buffers[a].buffer.len(), wide_rows);
    }

    #[test]
    fn a_buffer_in_two_panes_uses_the_narrower_width() {
        let mut app = app_without_servers();
        app.fill_column = 80;
        let ch = app.new_buffer(0, "#a".to_string(), Kind::Channel);
        app.push_line(ch, Line::plain("word ".repeat(40).trim_end()));

        app.reflow_visible_buffers(&[(ch, 90), (ch, 30)]);
        assert_eq!(app.buffers[ch].wrap_width, 30);
        for row in 0..app.buffers[ch].buffer.len() {
            assert!(app.buffers[ch].buffer.line(row).char_len() <= 30);
        }
    }

    #[test]
    fn separators_do_not_wrap_when_the_pane_changes() {
        let mut app = app_without_servers();
        app.fill_column = 80;
        let ch = app.new_buffer(0, "#a".to_string(), Kind::Channel);
        app.reflow_visible_buffers(&[(ch, 40)]);
        app.insert_marker(ch, 0);
        assert_eq!(app.buffers[ch].buffer.line(0).char_len(), 40);

        app.reflow_visible_buffers(&[(ch, 80)]);
        assert_eq!(app.buffers[ch].buffer.line(0).char_len(), 40);
        assert_eq!(app.buffers[ch].buffer.line(0).text(), "-".repeat(40));
    }

    #[test]
    fn drawing_a_narrow_terminal_shows_the_end_of_a_long_message() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut app = app_without_servers();
        app.fill_column = 80;
        let ch = app.new_buffer(0, "#a".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.push_line(
            ch,
            Line::plain(format!("{} TAILWORD", "word ".repeat(40).trim_end())),
        );

        let mut terminal = Terminal::new(TestBackend::new(30, 12)).unwrap();
        terminal
            .draw(|frame| {
                crate::ui::draw(frame, &mut app);
            })
            .unwrap();
        let painted: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(painted.contains("TAILWORD"));
    }

    #[test]
    fn history_capture_is_skipped_when_disabled() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        let mut line = Line::styled("<alice> hi", Style::default());
        line.time = Some(1_700_000_000);
        app.push_line(ch, line);
        assert!(app.buffers[ch].history.is_empty());
    }

    #[test]
    fn activity_inserts_read_marker_and_switch_removes_it() {
        let mut app = app_without_servers();
        let a = app.new_buffer(0, "#a".to_string(), Kind::Channel);
        app.push_line(a, Line::plain("hello"));
        app.bump_activity(a, false);

        assert!(app.buffers[a].marker_row.is_some());
        let has_marker = (0..app.buffers[a].buffer.len())
            .any(|r| app.buffers[a].buffer.line(r).text().starts_with("---"));
        assert!(has_marker, "separator line inserted");
        // first unread sits just below the marker
        assert_eq!(
            app.buffers[a].first_unread,
            app.buffers[a].marker_row.map(|r| r + 1)
        );

        // visiting the buffer keeps the marker visible
        app.switch_to(a);
        assert!(app.buffers[a].marker_row.is_some());

        // leaving the buffer removes it
        let scratch = app
            .buffers
            .iter()
            .position(|b| b.kind == Kind::Scratch)
            .unwrap();
        app.switch_to(scratch);
        assert!(app.buffers[a].marker_row.is_none());
        let still = (0..app.buffers[a].buffer.len())
            .any(|r| app.buffers[a].buffer.line(r).text().starts_with("---"));
        assert!(!still, "separator removed on leaving");
    }

    #[test]
    fn current_buffer_marks_unread_only_after_idle() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.idle_mark = Duration::from_secs(3600); // not idle

        // Fresh activity in the buffer we are viewing is not marked.
        app.push_line(ch, Line::plain("now"));
        app.bump_activity(ch, false);
        assert!(
            app.buffers[ch].marker_row.is_none(),
            "no marker while active"
        );
        assert_eq!(app.buffers[ch].unread, 0);

        // After a quiet spell, activity in the current buffer is marked.
        app.idle_mark = Duration::ZERO; // always idle
        app.push_line(ch, Line::plain("later"));
        app.bump_activity(ch, false);
        assert!(app.buffers[ch].marker_row.is_some(), "marker after idle");
        assert_eq!(
            app.buffers[ch].first_unread,
            app.buffers[ch].marker_row.map(|r| r + 1)
        );
        // The current buffer stays out of the mode-line activity list.
        assert_eq!(app.buffers[ch].unread, 0);
    }

    #[test]
    fn idle_post_moves_the_current_buffer_marker() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.idle_mark = Duration::ZERO; // always idle

        // A first idle post drops the separator.
        app.push_line(ch, Line::plain("first"));
        app.bump_activity(ch, false);
        let first = app.buffers[ch].marker_row.expect("separator inserted");

        // Pressing a key does not move it.
        app.perform(Action::PrevLine);
        assert_eq!(
            app.buffers[ch].marker_row,
            Some(first),
            "keys must not move the separator"
        );

        // A later idle post moves the separator down to just before it.
        app.push_line(ch, Line::plain("second"));
        app.bump_activity(ch, false);
        let moved = app.buffers[ch].marker_row.expect("separator kept");
        assert!(moved > first, "separator should move to the new post");
        assert_eq!(app.buffers[ch].first_unread, Some(moved + 1));
        assert!(app.buffers[ch].buffer.line(moved).text().starts_with("---"));
        assert!(app.buffers[ch]
            .buffer
            .line(moved + 1)
            .text()
            .contains("second"));
    }

    #[test]
    fn idle_separator_stays_put_while_the_buffer_stays_idle() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.idle_mark = Duration::from_secs(300);
        let quiet = || {
            Instant::now()
                .checked_sub(Duration::from_secs(600))
                .unwrap_or_else(Instant::now)
        };

        // The first post after a quiet spell drops the separator.
        app.buffers[ch].last_activity_at = quiet();
        app.push_line(ch, Line::plain("post 0"));
        app.bump_activity(ch, false);
        let first = app.buffers[ch].marker_row.expect("separator inserted");
        assert!(app.buffers[ch].idle_marked);

        // Later output while the user stays away grows the unread region below
        // the separator instead of dragging it forward, even across further
        // quiet spells.
        for i in 1..4 {
            app.buffers[ch].last_activity_at = quiet();
            app.push_line(ch, Line::plain(format!("post {i}")));
            app.bump_activity(ch, false);
            assert_eq!(
                app.buffers[ch].marker_row,
                Some(first),
                "separator must not drift while the user is idle"
            );
        }
        assert!(app.buffers[ch]
            .buffer
            .line(first + 1)
            .text()
            .contains("post 0"));

        // Acknowledging the buffer lets a fresh quiet spell move it.
        app.perform(Action::PrevLine);
        app.buffers[ch].last_activity_at = quiet();
        app.push_line(ch, Line::plain("post 4"));
        app.bump_activity(ch, false);
        assert!(
            app.buffers[ch].marker_row.unwrap() > first,
            "separator moves once the buffer has been acknowledged"
        );
    }

    #[test]
    fn separator_lands_above_the_new_line_when_scrollback_is_trimmed() {
        let mut app = app_without_servers();
        app.scrollback = 4;
        let a = app.new_buffer(0, "#a".to_string(), Kind::Channel);
        let scratch = app
            .buffers
            .iter()
            .position(|b| b.kind == Kind::Scratch)
            .unwrap();
        app.switch_to(scratch);
        for i in 0..6 {
            app.push_line(a, Line::plain(format!("line {i}")));
        }
        // The buffer is now at the scrollback limit; new unread arrives.
        app.push_line(a, Line::plain("LAST"));
        app.bump_activity(a, false);
        let row = app.buffers[a].marker_row.expect("separator inserted");
        assert!(app.buffers[a].buffer.line(row + 1).text().contains("LAST"));
    }

    #[test]
    fn second_unread_activity_inserts_a_new_separator() {
        let mut app = app_without_servers();
        let a = app.new_buffer(0, "#a".to_string(), Kind::Channel);
        let scratch = app
            .buffers
            .iter()
            .position(|b| b.kind == Kind::Scratch)
            .unwrap();
        app.switch_to(scratch);

        app.push_line(a, Line::plain("one"));
        app.bump_activity(a, false);
        assert!(app.buffers[a].marker_row.is_some(), "first separator");

        // Visiting and leaving the buffer removes its separator...
        app.switch_to(a);
        app.switch_to(scratch);
        assert!(app.buffers[a].marker_row.is_none());

        // ...but a later message must drop a fresh one.
        app.push_line(a, Line::plain("two"));
        app.bump_activity(a, false);
        let row = app.buffers[a]
            .marker_row
            .expect("separator after new activity");
        assert!(app.buffers[a].buffer.line(row + 1).text().contains("two"));
    }

    #[test]
    fn nick_prefixes_dedupe() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.add_nick(ch, "crictest");
        app.add_nick(ch, "@crictest");
        assert_eq!(app.buffers[ch].nicks, vec!["@crictest"]);
        app.remove_nick(ch, "crictest");
        assert!(app.buffers[ch].nicks.is_empty());
    }

    #[test]
    fn quit_for_prefixed_nick_is_shown() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.add_nick(ch, "@crictest");
        app.handle_event(
            0,
            Event::Quit {
                nick: "crictest".to_string(),
                reason: "Quit: bye".to_string(),
            },
        );
        assert!(buffer_text(&app, ch).iter().any(|l| l.contains("QUIT")));
        assert!(app.buffers[ch].nicks.is_empty());
    }

    #[test]
    fn quit_nick_match_is_case_insensitive() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.add_nick(ch, "CricTest");
        app.handle_event(
            0,
            Event::Quit {
                nick: "crictest".to_string(),
                reason: "bye".to_string(),
            },
        );
        assert!(buffer_text(&app, ch).iter().any(|l| l.contains("QUIT")));
        assert!(app.buffers[ch].nicks.is_empty());
    }

    #[test]
    fn compress_events_merges_contiguous_join_part() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.handle_event(
            0,
            Event::Join {
                channel: "#c".to_string(),
                nick: "alice".to_string(),
            },
        );
        app.handle_event(
            0,
            Event::Part {
                channel: "#c".to_string(),
                nick: "alice".to_string(),
                reason: "bye".to_string(),
            },
        );
        let text = buffer_text(&app, ch);
        let events: Vec<&String> = text.iter().filter(|l| l.contains("*** alice")).collect();
        assert_eq!(events.len(), 1, "{text:?}");
        assert!(events[0].contains("*** alice JOIN PART"), "{text:?}");
        assert!(!events[0].contains("bye"), "reason dropped: {text:?}");
    }

    #[test]
    fn compress_events_merges_repeated_events() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.handle_event(
            0,
            Event::Join {
                channel: "#c".to_string(),
                nick: "alice".to_string(),
            },
        );
        app.handle_event(
            0,
            Event::Part {
                channel: "#c".to_string(),
                nick: "alice".to_string(),
                reason: String::new(),
            },
        );
        app.handle_event(
            0,
            Event::Join {
                channel: "#c".to_string(),
                nick: "alice".to_string(),
            },
        );
        app.handle_event(
            0,
            Event::Quit {
                nick: "alice".to_string(),
                reason: "Quit: leaving".to_string(),
            },
        );
        let text = buffer_text(&app, ch);
        let events: Vec<&String> = text.iter().filter(|l| l.contains("*** alice")).collect();
        assert_eq!(events.len(), 1, "{text:?}");
        assert!(
            events[0].contains("*** alice JOIN PART JOIN QUIT"),
            "{text:?}"
        );
    }

    #[test]
    fn compress_events_breaks_on_chat() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.handle_event(
            0,
            Event::Join {
                channel: "#c".to_string(),
                nick: "alice".to_string(),
            },
        );
        app.handle_event(
            0,
            Event::Privmsg {
                from: "bob".to_string(),
                target: "#c".to_string(),
                text: "hi".to_string(),
                tags: Vec::new(),
            },
        );
        app.handle_event(
            0,
            Event::Part {
                channel: "#c".to_string(),
                nick: "alice".to_string(),
                reason: "bye".to_string(),
            },
        );
        let text = buffer_text(&app, ch);
        let events: Vec<&String> = text.iter().filter(|l| l.contains("*** alice")).collect();
        assert_eq!(events.len(), 2, "{text:?}");
        assert!(events.iter().any(|l| l.contains("PART #c bye")), "{text:?}");
    }

    #[test]
    fn compress_events_does_not_merge_different_nicks() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        for nick in ["alice", "bob"] {
            app.handle_event(
                0,
                Event::Join {
                    channel: "#c".to_string(),
                    nick: nick.to_string(),
                },
            );
        }
        let text = buffer_text(&app, ch);
        let events: Vec<&String> = text.iter().filter(|l| l.contains("***")).collect();
        assert_eq!(events.len(), 2, "{text:?}");
    }

    #[test]
    fn compress_events_can_be_disabled() {
        let mut cfg = test_config();
        cfg.ui.compress_events = false;
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut app = App::new(cfg, tx);
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.handle_event(
            0,
            Event::Join {
                channel: "#c".to_string(),
                nick: "alice".to_string(),
            },
        );
        app.handle_event(
            0,
            Event::Part {
                channel: "#c".to_string(),
                nick: "alice".to_string(),
                reason: "bye".to_string(),
            },
        );
        let text = buffer_text(&app, ch);
        let events: Vec<&String> = text.iter().filter(|l| l.contains("*** alice")).collect();
        assert_eq!(events.len(), 2, "{text:?}");
        assert!(events.iter().any(|l| l.contains("PART #c bye")), "{text:?}");
    }

    #[test]
    fn compress_events_extend_after_rewrap() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.buffers[ch].wrap_width = 40;
        app.handle_event(
            0,
            Event::Join {
                channel: "#c".to_string(),
                nick: "alice".to_string(),
            },
        );
        // Simulate the pane narrowing: the tail line now occupies more rows.
        app.buffers[ch].wrap_width = 12;
        let _ = app.buffers[ch].buffer.rewrap_lines(12);
        app.handle_event(
            0,
            Event::Part {
                channel: "#c".to_string(),
                nick: "alice".to_string(),
                reason: "bye".to_string(),
            },
        );
        let joined = buffer_text(&app, ch).join("\n");
        let flat: String = joined.chars().filter(|c| !c.is_whitespace()).collect();
        assert_eq!(flat.matches("alice").count(), 1, "{joined}");
        assert_eq!(flat.matches("JOINPART").count(), 1, "{joined}");
    }

    #[tokio::test]
    async fn compress_cached_history_merges_runs() {
        let dir = std::env::temp_dir().join(format!("cricr-hist-compress-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let entries = vec![
            (ts(2026, 4, 10), "<alice> hi".to_string()),
            (ts(2026, 4, 10), "*** alice JOIN".to_string()),
            (ts(2026, 4, 10), "*** alice PART #c bye".to_string()),
        ];
        history::append(&dir, "127.0.0.1", "#c", &entries).unwrap();

        let (tx, _rx) = mpsc::unbounded_channel();
        let mut app = App::new(hist_config(&dir), tx);
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        let text = buffer_text(&app, ch);
        assert!(
            text.iter().any(|l| l.contains("*** alice JOIN PART")),
            "{text:?}"
        );
        assert!(!text.iter().any(|l| l.contains("bye")), "{text:?}");
        // The v1 cache itself is unchanged.
        assert_eq!(history::load(&dir, "127.0.0.1", "#c", 10), entries);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn nick_change_preserves_status_prefix() {
        let mut app = app_with_unreachable_server();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.add_nick(ch, "@crictest");
        app.handle_event(
            0,
            Event::Nick {
                old: "crictest".to_string(),
                new: "newnick".to_string(),
            },
        );
        assert_eq!(app.buffers[ch].nicks, vec!["@newnick"]);
    }

    #[test]
    fn disconnect_broadcasts_to_each_buffer() {
        let mut app = app_without_servers();
        let a = app.new_buffer(0, "#a".to_string(), Kind::Channel);
        let b = app.new_buffer(0, "#b".to_string(), Kind::Query);
        let scratch = app
            .buffers
            .iter()
            .position(|x| x.kind == Kind::Scratch)
            .unwrap();
        let before_a = app.buffers[a].buffer.len();
        let before_b = app.buffers[b].buffer.len();
        let before_scratch = app.buffers[scratch].buffer.len();

        app.broadcast_error(0, "connection closed");

        assert!(app.buffers[a].buffer.len() > before_a);
        assert!(app.buffers[b].buffer.len() > before_b);
        assert_eq!(app.buffers[scratch].buffer.len(), before_scratch);
        let text: Vec<String> = (0..app.buffers[a].buffer.len())
            .map(|r| app.buffers[a].buffer.line(r).text())
            .collect();
        assert!(text
            .iter()
            .any(|l| l.contains("!!!") && l.contains("connection closed")));
    }

    #[test]
    fn long_messages_wrap_on_push() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.fill_column = 20;
        app.buffers[ch].wrap_width = 20;
        let before = app.buffers[ch].buffer.len();
        app.push_line(ch, Line::plain("x".repeat(100)));
        assert!(app.buffers[ch].buffer.len() > before + 1);
        for row in 0..app.buffers[ch].buffer.len() {
            assert!(app.buffers[ch].buffer.line(row).char_len() <= 20);
        }
    }

    #[test]
    fn server_targets_fold_into_server_buffer() {
        let s = "irc.libera.chat";
        // registration notices: NOTICE * :***
        assert_eq!(classify(s, "*", "me", s), Route::Server);
        // a service notice addressed to us is a query with the service
        assert_eq!(
            classify("NickServ", "me", "me", s),
            Route::Query("NickServ".into())
        );
        // channel traffic
        assert_eq!(
            classify("bob", "#rust", "me", s),
            Route::Channel("#rust".into())
        );
        // a private message from another user
        assert_eq!(classify("bob", "me", "me", s), Route::Query("bob".into()));
    }

    fn query_buffer_count(app: &App) -> usize {
        app.buffers.iter().filter(|b| b.kind == Kind::Query).count()
    }

    #[tokio::test]
    async fn service_notices_without_a_query_buffer_go_to_the_server_buffer() {
        let mut app = app_with_unreachable_server();
        let server_buf = app.servers[0].buffer;
        for (from, text) in [
            ("NickServ", "You are now identified for nick."),
            ("SaslServ", "SASL authentication successful"),
        ] {
            app.handle_event(
                0,
                Event::Notice {
                    from: from.into(),
                    target: "nick".into(),
                    text: text.into(),
                    tags: Vec::new(),
                },
            );
        }
        assert_eq!(query_buffer_count(&app), 0, "no service query buffer");
        let text = buffer_text(&app, server_buf);
        assert!(text.iter().any(|l| l.contains("You are now identified")));
        assert!(text.iter().any(|l| l.contains("SASL authentication")));
    }

    #[tokio::test]
    async fn service_notices_use_an_existing_query_buffer_case_insensitively() {
        let mut app = app_with_unreachable_server();
        let query = app.new_buffer(0, "nickserv".to_string(), Kind::Query);
        app.handle_event(
            0,
            Event::Notice {
                from: "NickServ".into(),
                target: "nick".into(),
                text: "You are now identified for nick.".into(),
                tags: Vec::new(),
            },
        );
        assert_eq!(query_buffer_count(&app), 1, "no duplicate buffer");
        let text = buffer_text(&app, query);
        assert!(text.iter().any(|l| l.contains("You are now identified")));
    }

    #[tokio::test]
    async fn service_notice_to_a_channel_routes_to_the_channel() {
        let mut app = app_with_unreachable_server();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.handle_event(
            0,
            Event::Notice {
                from: "NickServ".into(),
                target: "#c".into(),
                text: "channel service notice".into(),
                tags: Vec::new(),
            },
        );
        assert_eq!(query_buffer_count(&app), 0);
        let text = buffer_text(&app, ch);
        assert!(text.iter().any(|l| l.contains("channel service notice")));
    }

    #[tokio::test]
    async fn configured_service_nick_falls_back_to_the_server_buffer() {
        let cfg: Config = toml::from_str(
            "[history]\nenabled = false\n[[servers]]\nname = \"127.0.0.1\"\nport = 1\ntls = false\nnick = \"nick\"\nnickserv = { password = \"secret\", service = \"AuthServ\" }\n",
        )
        .unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut app = App::new(cfg, tx);
        let server_buf = app.servers[0].buffer;
        app.handle_event(
            0,
            Event::Notice {
                from: "AuthServ".into(),
                target: "nick".into(),
                text: "identified".into(),
                tags: Vec::new(),
            },
        );
        assert_eq!(query_buffer_count(&app), 0);
        let text = buffer_text(&app, server_buf);
        assert!(text.iter().any(|l| l.contains("identified")));
    }

    #[test]
    fn channel_detection() {
        assert!(is_channel("#rust"));
        assert!(is_channel("&local"));
        assert!(!is_channel("nick"));
    }

    #[test]
    fn action_parsing() {
        assert_eq!(action_body("\u{1}ACTION waves\u{1}"), Some("waves"));
        assert_eq!(action_body("hello"), None);
    }

    /// A config with the scrollback cache disabled, so tests stay hermetic
    /// (never read or write the real user cache directory).
    fn test_config() -> Config {
        let mut cfg = Config::default();
        cfg.history.enabled = false;
        cfg
    }

    #[test]
    fn c_x_splits_and_deletes_windows() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('2'), KeyModifiers::NONE);
        assert_eq!(app.windows.len(), 2);
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('1'), KeyModifiers::NONE);
        assert_eq!(app.windows.len(), 1);
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('3'), KeyModifiers::NONE);
        assert_eq!(app.windows.len(), 2);
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('0'), KeyModifiers::NONE);
        assert_eq!(app.windows.len(), 1);
    }

    #[test]
    fn c_x_o_moves_between_windows() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('2'), KeyModifiers::NONE);
        let first = app.active_window_id();
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('o'), KeyModifiers::NONE);
        assert_ne!(app.active_window_id(), first);
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('o'), KeyModifiers::NONE);
        assert_eq!(app.active_window_id(), first);
    }

    #[test]
    fn c_x_4_b_switches_the_other_window() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let a = app.new_buffer(0, "#a".to_string(), Kind::Channel);
        let first = app.active_window_id();
        app.switch_to(a);
        let original = app.current;
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('4'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('b'), KeyModifiers::NONE);
        for c in "#a".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.current, a);
        assert_ne!(app.active_window_id(), first);
        assert_eq!(app.windows.len(), 2);
        assert!(original < app.buffers.len());
    }

    #[test]
    fn killing_a_buffer_repairs_each_window_from_its_history() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let a = app.new_buffer(0, "#a".to_string(), Kind::Channel);
        let b = app.new_buffer(0, "#b".to_string(), Kind::Channel);
        let c = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(b);
        app.switch_to(a);
        let first = app.active_window_id();

        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('3'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('o'), KeyModifiers::NONE);
        let second = app.active_window_id();
        app.switch_to(c);
        app.switch_to(a);
        assert_eq!(app.window(first).unwrap().buffer, a);
        assert_eq!(app.window(second).unwrap().buffer, a);

        app.kill_buffer(a);

        assert_eq!(app.buffers[app.window(first).unwrap().buffer].target, "#b");
        assert_eq!(app.buffers[app.window(second).unwrap().buffer].target, "#c");
        assert_eq!(app.current().target, "#c");
    }

    #[test]
    fn m_g_moves_focus_directionally() {
        use crossterm::event::{KeyCode, KeyModifiers};
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut app = app_without_servers();
        let mut terminal = Terminal::new(TestBackend::new(40, 12)).unwrap();
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('2'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('3'), KeyModifiers::NONE);
        terminal
            .draw(|frame| {
                crate::ui::draw(frame, &mut app);
            })
            .unwrap();

        let ids = app.windows.ids();
        let left = ids[0];
        let right = ids[1];
        let bottom = ids[2];
        assert_eq!(app.active_window_id(), left);

        press(&mut app, KeyCode::Char('g'), KeyModifiers::ALT);
        press(&mut app, KeyCode::Char('f'), KeyModifiers::ALT);
        assert_eq!(app.active_window_id(), right);

        press(&mut app, KeyCode::Char('g'), KeyModifiers::ALT);
        press(&mut app, KeyCode::Char('b'), KeyModifiers::ALT);
        assert_eq!(app.active_window_id(), left);

        press(&mut app, KeyCode::Char('g'), KeyModifiers::ALT);
        press(&mut app, KeyCode::Char('n'), KeyModifiers::ALT);
        assert_eq!(app.active_window_id(), bottom);

        press(&mut app, KeyCode::Char('g'), KeyModifiers::ALT);
        press(&mut app, KeyCode::Char('p'), KeyModifiers::ALT);
        assert_eq!(app.active_window_id(), left);
    }

    #[test]
    fn m_g_numbers_jump_and_follow_tree_order() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('2'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('3'), KeyModifiers::NONE);
        let ids = app.windows.ids();
        assert_eq!(app.window_number(ids[0]), Some(1));
        assert_eq!(app.window_number(ids[1]), Some(2));
        assert_eq!(app.window_number(ids[2]), Some(3));

        press(&mut app, KeyCode::Char('g'), KeyModifiers::ALT);
        press(&mut app, KeyCode::Char('2'), KeyModifiers::NONE);
        assert_eq!(app.active_window_id(), ids[1]);

        press(&mut app, KeyCode::Char('g'), KeyModifiers::ALT);
        press(&mut app, KeyCode::Char('0'), KeyModifiers::NONE);
        assert_eq!(app.active_window_id(), ids[1]);
        assert_eq!(app.message.as_deref(), Some("No window 0"));
    }

    #[test]
    fn waiting_after_m_g_shows_numbers_until_the_next_key() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('2'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('g'), KeyModifiers::ALT);
        assert!(!app.show_window_numbers());

        let delay = Duration::from_millis(app.config.ui.window_number_delay_ms);
        assert_eq!(delay, Duration::from_millis(250));
        app.echo_pending_prefix(Instant::now() + Duration::from_millis(100));
        assert!(!app.show_window_numbers());
        app.echo_pending_prefix(Instant::now() + delay);
        assert!(app.show_window_numbers());

        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(!app.show_window_numbers());
    }

    #[test]
    fn dragging_the_vertical_divider_resizes_windows() {
        use crossterm::event::{KeyCode, KeyModifiers, MouseEventKind};
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut app = app_without_servers();
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('3'), KeyModifiers::NONE);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| {
                crate::ui::draw(frame, &mut app);
            })
            .unwrap();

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
            .find(|divider| divider.axis == SplitAxis::Right)
            .cloned()
            .unwrap();
        mouse(
            &mut app,
            MouseEventKind::Down(crossterm::event::MouseButton::Left),
            divider.rect.x,
            divider.rect.y,
        );
        mouse(
            &mut app,
            MouseEventKind::Drag(crossterm::event::MouseButton::Left),
            divider.rect.x + 5,
            divider.rect.y,
        );
        mouse(
            &mut app,
            MouseEventKind::Up(crossterm::event::MouseButton::Left),
            divider.rect.x + 5,
            divider.rect.y,
        );
        terminal
            .draw(|frame| {
                crate::ui::draw(frame, &mut app);
            })
            .unwrap();
        assert_eq!(width(&app, first), before + 5);
    }

    #[test]
    fn dragging_the_upper_mode_line_resizes_stacked_windows() {
        use crossterm::event::{KeyCode, KeyModifiers, MouseEventKind};
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut app = app_without_servers();
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('2'), KeyModifiers::NONE);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| {
                crate::ui::draw(frame, &mut app);
            })
            .unwrap();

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
            .find(|divider| divider.axis == SplitAxis::Below)
            .cloned()
            .unwrap();
        mouse(
            &mut app,
            MouseEventKind::Down(crossterm::event::MouseButton::Left),
            divider.rect.x,
            divider.rect.y,
        );
        mouse(
            &mut app,
            MouseEventKind::Drag(crossterm::event::MouseButton::Left),
            divider.rect.x,
            divider.rect.y + 3,
        );
        mouse(
            &mut app,
            MouseEventKind::Up(crossterm::event::MouseButton::Left),
            divider.rect.x,
            divider.rect.y + 3,
        );
        terminal
            .draw(|frame| {
                crate::ui::draw(frame, &mut app);
            })
            .unwrap();
        assert_eq!(height(&app, first), before + 3);
    }

    #[test]
    fn dragging_outside_a_divider_does_not_resize_windows() {
        use crossterm::event::{KeyCode, KeyModifiers, MouseEventKind};
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut app = app_without_servers();
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('3'), KeyModifiers::NONE);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| {
                crate::ui::draw(frame, &mut app);
            })
            .unwrap();
        let before = app.windows.areas().to_vec();

        mouse(
            &mut app,
            MouseEventKind::Down(crossterm::event::MouseButton::Left),
            0,
            0,
        );
        mouse(
            &mut app,
            MouseEventKind::Drag(crossterm::event::MouseButton::Left),
            20,
            10,
        );
        mouse(
            &mut app,
            MouseEventKind::Up(crossterm::event::MouseButton::Left),
            20,
            10,
        );
        terminal
            .draw(|frame| {
                crate::ui::draw(frame, &mut app);
            })
            .unwrap();
        assert_eq!(app.windows.areas(), before);
    }

    #[test]
    fn mouse_wheel_scrolls_the_current_buffer() {
        use crossterm::event::MouseEventKind;
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        for i in 0..50 {
            app.push_line(ch, Line::plain(format!("line {i}")));
        }
        app.switch_to(ch);
        app.viewport_rows = 10;
        let bottom = app.current().buffer.point().row;

        mouse(&mut app, MouseEventKind::ScrollUp, 0, 0);
        assert_eq!(app.current().buffer.point().row, bottom - WHEEL_LINES);

        mouse(&mut app, MouseEventKind::ScrollDown, 0, 0);
        assert_eq!(app.current().buffer.point().row, bottom);
    }

    #[test]
    fn mouse_wheel_scrolling_stops_at_buffer_ends() {
        use crossterm::event::MouseEventKind;
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        for i in 0..10 {
            app.push_line(ch, Line::plain(format!("line {i}")));
        }
        app.switch_to(ch);
        app.viewport_rows = 10;
        let bottom = app.current().buffer.point().row;

        for _ in 0..10 {
            mouse(&mut app, MouseEventKind::ScrollUp, 0, 0);
        }
        assert_eq!(app.current().buffer.point().row, 0);

        for _ in 0..10 {
            mouse(&mut app, MouseEventKind::ScrollDown, 0, 0);
        }
        assert_eq!(app.current().buffer.point().row, bottom);
    }

    #[test]
    fn mouse_wheel_scrolls_the_pane_under_the_pointer_without_focusing_it() {
        use crossterm::event::MouseEventKind;
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut app = app_without_servers();
        let a = app.new_buffer(0, "#a".to_string(), Kind::Channel);
        let b = app.new_buffer(0, "#b".to_string(), Kind::Channel);
        for i in 0..50 {
            app.push_line(a, Line::plain(format!("a {i}")));
            app.push_line(b, Line::plain(format!("b {i}")));
        }
        app.switch_to(a);
        app.split_active_window(SplitAxis::Right);
        let ids = app.windows.ids();
        let inactive = ids[1];
        let view = capture_view(&app.buffers[b].buffer);
        app.set_window_buffer(inactive, b, view);

        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| {
                crate::ui::draw(frame, &mut app);
            })
            .unwrap();

        let area = app
            .windows
            .areas()
            .iter()
            .find(|(id, _)| *id == inactive)
            .map(|(_, area)| *area)
            .unwrap();
        app.windows.set_window_view(
            inactive,
            WindowView {
                point: Pos::new(25, 0),
                scroll: 20,
                scroll_sub: 0,
                width: area.width as usize,
            },
        );
        let active_point = app.current().buffer.point();
        let active_scroll = app.current().buffer.scroll();

        mouse(&mut app, MouseEventKind::ScrollUp, area.x + 1, area.y + 1);

        let scrolled = app.window(inactive).unwrap().view;
        assert_eq!(scrolled.point, Pos::new(20, 0));
        assert_eq!(scrolled.scroll, 15);
        assert_eq!(app.active_window_id(), ids[0]);
        assert_eq!(app.current().buffer.point(), active_point);
        assert_eq!(app.current().buffer.scroll(), active_scroll);
    }

    #[test]
    fn mouse_wheel_on_a_duplicate_buffer_pane_keeps_the_active_view() {
        use crossterm::event::MouseEventKind;
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut app = app_without_servers();
        let a = app.new_buffer(0, "#a".to_string(), Kind::Channel);
        for i in 0..50 {
            app.push_line(a, Line::plain(format!("line {i}")));
        }
        app.switch_to(a);
        app.split_active_window(SplitAxis::Right);
        let ids = app.windows.ids();
        let inactive = ids[1];

        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| {
                crate::ui::draw(frame, &mut app);
            })
            .unwrap();

        let area = app
            .windows
            .areas()
            .iter()
            .find(|(id, _)| *id == inactive)
            .map(|(_, area)| *area)
            .unwrap();
        app.windows.set_window_view(
            inactive,
            WindowView {
                point: Pos::new(25, 0),
                scroll: 20,
                scroll_sub: 0,
                width: area.width as usize,
            },
        );
        let active_point = app.current().buffer.point();
        let active_scroll = app.current().buffer.scroll();

        mouse(&mut app, MouseEventKind::ScrollUp, area.x + 1, area.y + 1);

        let scrolled = app.window(inactive).unwrap().view;
        assert_eq!(scrolled.point, Pos::new(20, 0));
        assert_eq!(scrolled.scroll, 15);
        assert_eq!(app.current().buffer.point(), active_point);
        assert_eq!(app.current().buffer.scroll(), active_scroll);
    }

    #[test]
    fn clicking_a_pane_focuses_it_without_moving_the_cursor() {
        use crossterm::event::{MouseButton, MouseEventKind};
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut app = app_without_servers();
        let a = app.new_buffer(0, "#a".to_string(), Kind::Channel);
        let b = app.new_buffer(0, "#b".to_string(), Kind::Channel);
        for i in 0..50 {
            app.push_line(a, Line::plain(format!("a {i}")));
            app.push_line(b, Line::plain(format!("b {i}")));
        }
        app.switch_to(a);
        app.split_active_window(SplitAxis::Right);
        let ids = app.windows.ids();
        let inactive = ids[1];
        let view = capture_view(&app.buffers[b].buffer);
        app.set_window_buffer(inactive, b, view);

        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| {
                crate::ui::draw(frame, &mut app);
            })
            .unwrap();

        let area = app
            .windows
            .areas()
            .iter()
            .find(|(id, _)| *id == inactive)
            .map(|(_, area)| *area)
            .unwrap();
        let saved = WindowView {
            point: Pos::new(25, 0),
            scroll: 20,
            scroll_sub: 0,
            width: area.width as usize,
        };
        app.windows.set_window_view(inactive, saved);

        mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            area.x + 1,
            area.y + 1,
        );

        assert_eq!(app.active_window_id(), inactive);
        assert_eq!(app.current().target, "#b");
        assert_eq!(app.current().buffer.point(), saved.point);
        assert_eq!(app.current().buffer.scroll(), saved.scroll);
    }

    #[test]
    fn mouse_wheel_keeps_a_server_buffer_cursor_on_its_screen_row() {
        use crossterm::event::MouseEventKind;
        let mut app = app_without_servers();
        let server = app.new_buffer(0, "server".to_string(), Kind::Server);
        for i in 0..40 {
            app.push_line(server, Line::plain(format!("line {i}")));
        }
        app.switch_to(server);
        app.viewport_rows = 10;
        app.prepare_active_view(80, 10);
        let buf = &mut app.current_mut().buffer;
        buf.end_of_buffer();
        let last = buf.last_row();
        // The internal top can lag behind the bottom-anchored display.
        buf.set_scroll(last);
        let before_top = emacs::ui::buffer_display_top(buf, 10);
        let before_row = last - before_top;

        mouse(&mut app, MouseEventKind::ScrollUp, 0, 0);

        let buf = &app.current().buffer;
        let after_top = emacs::ui::buffer_display_top(buf, 10);
        let cursor = buf.point().row
            + (buf.point().col / buf.width().max(1))
                * usize::from(buf.point().row == buf.last_row());
        assert_eq!(cursor - after_top, before_row);
        assert_eq!(buf.point().row, last - WHEEL_LINES);
    }

    #[test]
    fn mouse_wheel_counts_a_no_wrap_separator_as_one_row() {
        use crossterm::event::MouseEventKind;
        let mut app = app_without_servers();
        app.fill_column = 80;
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        for i in 0..12 {
            app.push_line(ch, Line::plain(format!("line {i}")));
        }
        app.insert_marker(ch, 10);
        app.switch_to(ch);
        // The marker keeps its old width when the pane narrows, but it is still
        // a single row on screen.
        app.reflow_visible_buffers(&[(ch, 40)]);
        app.viewport_rows = 10;
        app.prepare_active_view(40, 10);
        let before = app.current().buffer.scroll();

        mouse(&mut app, MouseEventKind::ScrollUp, 0, 0);
        assert_eq!(
            app.current().buffer.scroll(),
            before.saturating_sub(WHEEL_LINES)
        );
    }

    #[test]
    fn switching_buffers_forces_one_full_repaint() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut app = app_without_servers();
        let mut terminal = Terminal::new(TestBackend::new(40, 12)).unwrap();
        assert!(app.repaint_for_buffer_switch(&mut terminal));
        assert!(!app.repaint_for_buffer_switch(&mut terminal));

        let other = app.new_buffer(0, "#other".to_string(), Kind::Channel);
        app.switch_to(other);
        assert!(app.repaint_for_buffer_switch(&mut terminal));
    }

    fn mouse(app: &mut App, kind: crossterm::event::MouseEventKind, column: u16, row: u16) {
        app.handle_mouse(crossterm::event::MouseEvent {
            kind,
            column,
            row,
            modifiers: crossterm::event::KeyModifiers::NONE,
        });
    }

    fn app_without_servers() -> App {
        let (tx, _rx) = mpsc::unbounded_channel();
        App::new(test_config(), tx)
    }

    /// An app with one server pointed at an unreachable port, so the client
    /// task spawns (and fails) without needing a real server.
    fn app_with_unreachable_server() -> App {
        let cfg: Config = toml::from_str(
            "[history]\nenabled = false\n[[servers]]\nname = \"127.0.0.1\"\nport = 1\ntls = false\nnick = \"nick\"\n",
        )
        .unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        App::new(cfg, tx)
    }

    #[test]
    fn reconnect_delay_is_exponential_and_capped() {
        assert_eq!(reconnect_delay(1, 1.0, 120.0), 1.0);
        assert_eq!(reconnect_delay(2, 1.0, 120.0), 2.0);
        assert_eq!(reconnect_delay(3, 1.0, 120.0), 4.0);
        assert_eq!(reconnect_delay(8, 1.0, 120.0), 120.0); // 128 -> capped
        assert_eq!(reconnect_delay(3, 5.0, 20.0), 20.0); // 20 -> capped
    }

    #[tokio::test]
    async fn unexpected_disconnect_schedules_reconnect() {
        let mut app = app_with_unreachable_server();
        assert_eq!(app.servers.len(), 1);
        app.handle_event(
            0,
            Event::Disconnected {
                reason: "Connection closed".into(),
            },
        );
        assert!(app.servers[0].next_at.is_some());
        assert_eq!(app.servers[0].attempt, 1);

        app.handle_event(
            0,
            Event::ConnectionError {
                error: "boom".into(),
            },
        );
        assert_eq!(app.servers[0].attempt, 2);
    }

    #[tokio::test]
    async fn reconnect_failures_report_the_attempt_number() {
        let mut app = app_with_unreachable_server();
        let server_buf = app.servers[0].buffer;

        // The first failure of an outage shows the underlying error once, and
        // each retry reports its attempt number instead of repeating it.
        app.handle_event(
            0,
            Event::ConnectionError {
                error: "boom".into(),
            },
        );
        app.handle_event(
            0,
            Event::ConnectionError {
                error: "boom".into(),
            },
        );
        app.handle_event(
            0,
            Event::ConnectionError {
                error: "boom".into(),
            },
        );

        let text = buffer_text(&app, server_buf).join("\n");
        assert_eq!(
            text.matches("boom").count(),
            1,
            "raw error shown once: {text}"
        );
        assert!(text.contains("Reconnecting to 127.0.0.1 in"), "{text}");
        for attempt in 1..=3 {
            assert!(
                text.contains(&format!("(attempt {attempt})")),
                "missing attempt {attempt}: {text}"
            );
        }
        assert_eq!(app.servers[0].attempt, 3);
    }

    #[tokio::test]
    async fn quit_and_disabled_config_do_not_reconnect() {
        let mut app = app_with_unreachable_server();
        app.handle_event(
            0,
            Event::Disconnected {
                reason: "Quit".into(),
            },
        );
        assert!(app.servers[0].next_at.is_none());
        assert_eq!(app.servers[0].attempt, 0);

        app.config.reconnect.enabled = false;
        app.handle_event(
            0,
            Event::ConnectionError {
                error: "boom".into(),
            },
        );
        assert!(app.servers[0].next_at.is_none());
    }

    #[tokio::test]
    async fn connected_event_resets_backoff() {
        let mut app = app_with_unreachable_server();
        app.handle_event(
            0,
            Event::Disconnected {
                reason: "dropped".into(),
            },
        );
        assert_eq!(app.servers[0].attempt, 1);
        app.handle_event(0, Event::Connected);
        assert_eq!(app.servers[0].attempt, 0);
        assert!(app.servers[0].next_at.is_none());
        assert!(app.servers[0].connected);
    }

    #[tokio::test]
    async fn join_part_kick_track_channels_for_reconnect() {
        let mut app = app_with_unreachable_server();
        let nick = app.servers[0].our_nick.clone();
        app.handle_event(
            0,
            Event::Join {
                channel: "#a".into(),
                nick: nick.clone(),
            },
        );
        assert!(app.servers[0].channels.contains("#a"));

        // Someone else's join is not remembered.
        app.handle_event(
            0,
            Event::Join {
                channel: "#b".into(),
                nick: "someone".into(),
            },
        );
        assert!(!app.servers[0].channels.contains("#b"));

        app.handle_event(
            0,
            Event::Part {
                channel: "#a".into(),
                nick: nick.clone(),
                reason: String::new(),
            },
        );
        assert!(!app.servers[0].channels.contains("#a"));

        app.handle_event(
            0,
            Event::Join {
                channel: "#c".into(),
                nick: nick.clone(),
            },
        );
        app.handle_event(
            0,
            Event::Kick {
                channel: "#c".into(),
                nick,
                by: "op".into(),
                reason: String::new(),
            },
        );
        assert!(!app.servers[0].channels.contains("#c"));
    }

    #[tokio::test]
    async fn reconnect_command_clears_pending_attempt() {
        use cricr_irc::commands::LocalCommand;
        let mut app = app_with_unreachable_server();
        app.servers[0].attempt = 3;
        app.servers[0].next_at = Some(Instant::now() + Duration::from_secs(60));
        app.handle_local(0, LocalCommand::Reconnect);
        assert_eq!(app.servers[0].attempt, 0);
        assert!(app.servers[0].next_at.is_none());
    }

    #[test]
    fn activity_string_is_most_recent_first() {
        let mut app = app_without_servers();
        assert_eq!(app.mode_line_mode(), "Fundamental");
        let a = app.new_buffer(0, "#a".to_string(), Kind::Channel);
        let b = app.new_buffer(0, "#b".to_string(), Kind::Query);
        app.bump_activity(a, false);
        app.bump_activity(b, true);
        assert_eq!(app.activity_string(), "[#b,#a]");
        app.switch_to(a);
        assert_eq!(app.activity_string(), "[#b]");
        // b was a mention, so its track style is the (reverse) nick face
        assert!(app.activity_entries()[0].1.reverse);
    }

    #[test]
    fn next_active_prefers_most_recent_then_scratch() {
        let mut app = app_without_servers();
        let scratch = app.current;
        let a = app.new_buffer(0, "#a".to_string(), Kind::Channel);
        let b = app.new_buffer(0, "#b".to_string(), Kind::Channel);
        app.bump_activity(a, false);
        app.bump_activity(b, false);
        app.next_active();
        assert_eq!(app.current, b, "should jump to the most recent activity");
        app.next_active();
        assert_eq!(app.current, a, "then the next-most-recent");
        app.next_active();
        assert_eq!(app.current, scratch, "no activity left -> *scratch*");
    }

    #[test]
    fn next_active_run_returns_to_where_it_started() {
        let mut app = app_without_servers();
        let scratch = app.current;
        let a = app.new_buffer(0, "#a".to_string(), Kind::Channel);
        let b = app.new_buffer(0, "#b".to_string(), Kind::Channel);
        let c = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(a);
        app.bump_activity(b, false);
        app.bump_activity(c, false);

        app.next_active();
        assert_eq!(app.current, c, "most recent activity");
        app.next_active();
        assert_eq!(app.current, b, "next-most-recent");
        app.next_active();
        assert_eq!(
            app.current, a,
            "run exhausted -> back to the start, not *scratch*"
        );
        // A fresh run with nothing to visit still falls back to *scratch*.
        app.next_active();
        assert_eq!(app.current, scratch);
    }

    #[test]
    fn next_active_run_ends_on_another_command() {
        let mut app = app_without_servers();
        let a = app.new_buffer(0, "#a".to_string(), Kind::Channel);
        let b = app.new_buffer(0, "#b".to_string(), Kind::Channel);
        let c = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(a);
        app.bump_activity(b, false);
        app.bump_activity(c, false);

        app.next_active();
        assert_eq!(app.current, c, "most recent activity");
        // Typing in the buffer ends the run...
        app.perform(Action::SelfInsert('x'));
        app.next_active();
        assert_eq!(app.current, b, "a new run starts from #c");
        app.next_active();
        assert_eq!(app.current, c, "returns to where this run started");
    }

    #[test]
    fn switching_preserves_point_unless_it_was_at_the_end() {
        let mut app = app_without_servers();
        let a = app.new_buffer(0, "#a".to_string(), Kind::Channel);
        let b = app.new_buffer(0, "#b".to_string(), Kind::Channel);
        for i in 0..20 {
            app.push_line(a, Line::plain(format!("line {i}")));
        }

        // Left in the middle: returning keeps the same point.
        app.switch_to(a);
        app.current_mut().buffer.beginning_of_buffer();
        let top = app.buffers[a].buffer.point();
        app.switch_to(b);
        app.switch_to(a);
        assert_eq!(app.buffers[a].buffer.point(), top);

        // Left at the end: returning follows new output to the new end.
        app.current_mut().buffer.end_of_buffer();
        app.switch_to(b);
        app.push_line(a, Line::plain("newest"));
        app.switch_to(a);
        assert!(app.buffers[a].buffer.at_end());
        assert_eq!(
            app.buffers[a].buffer.point().row,
            app.buffers[a].buffer.last_row()
        );
    }

    #[test]
    fn switch_buffer_prompt_resolves_names() {
        let mut app = app_without_servers();
        let a = app.new_buffer(0, "#a".to_string(), Kind::Channel);
        app.prompt = Some(emacs::prompt::PromptEdit::with_input(
            CricrPromptKind::SwitchBuffer {
                other_window: false,
            },
            "#a".to_string(),
        ));
        app.commit_prompt();
        assert_eq!(app.current, a);
        assert!(app.prompt.is_none());
    }

    #[test]
    fn switch_candidates_are_substring_and_recent_first() {
        let mut app = app_without_servers();
        let a = app.new_buffer(0, "#alpha".to_string(), Kind::Channel);
        let b = app.new_buffer(0, "#beta".to_string(), Kind::Channel);
        // visiting b last makes it most recent
        app.switch_to(a);
        app.switch_to(b);
        app.prompt = Some(emacs::prompt::PromptEdit::new(
            CricrPromptKind::SwitchBuffer {
                other_window: false,
            },
        ));
        let names: Vec<String> = app
            .switch_candidates("")
            .into_iter()
            .map(|i| app.buffers[i].target.clone())
            .collect();
        // current is #beta (excluded); recency order: #alpha then *scratch*
        assert_eq!(names, vec!["#alpha", "*scratch*"]);
        assert_eq!(app.switch_candidates("alp"), vec![a]);
    }

    fn prompt_input(app: &App) -> String {
        app.prompt
            .as_ref()
            .map(|edit| edit.input.clone())
            .unwrap_or_default()
    }

    fn prompt_cursor(app: &App) -> usize {
        app.prompt.as_ref().map(|edit| edit.cursor).unwrap_or(0)
    }

    #[test]
    fn prompt_motion_and_insert_in_the_middle() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        app.start_browse_url();
        for c in "hello".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(prompt_cursor(&app), 3);
        press(&mut app, KeyCode::Char('X'), KeyModifiers::NONE);
        assert_eq!(prompt_input(&app), "helXlo");
        assert_eq!(prompt_cursor(&app), 4);
        press(&mut app, KeyCode::Char('a'), KeyModifiers::CONTROL);
        assert_eq!(prompt_cursor(&app), 0);
        press(&mut app, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert_eq!(prompt_cursor(&app), 6);
    }

    #[test]
    fn prompt_forward_and_backward_delete() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        app.start_browse_url();
        for c in "abc".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        // Backspace at end removes 'c'.
        press(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
        assert_eq!(prompt_input(&app), "ab");
        // C-a then C-d removes 'a' (forward delete).
        press(&mut app, KeyCode::Char('a'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('d'), KeyModifiers::CONTROL);
        assert_eq!(prompt_input(&app), "b");
    }

    #[test]
    fn prompt_word_motion_and_kill_yank() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        app.start_browse_url();
        for c in "one two".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Char('a'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('f'), KeyModifiers::ALT);
        assert_eq!(prompt_cursor(&app), 3);
        press(&mut app, KeyCode::Char('k'), KeyModifiers::CONTROL);
        assert_eq!(prompt_input(&app), "one");
        assert_eq!(app.kills.ring.current().as_deref(), Some(" two"));
        press(&mut app, KeyCode::Char('y'), KeyModifiers::CONTROL);
        assert_eq!(prompt_input(&app), "one two");
        // M-b moves back to the start of "two".
        press(&mut app, KeyCode::Char('b'), KeyModifiers::ALT);
        assert_eq!(prompt_cursor(&app), 4);
    }

    #[test]
    fn prompt_kill_word_forward() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        app.start_browse_url();
        for c in "one two".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Char('a'), KeyModifiers::CONTROL);
        // M-d kills the word at point.
        press(&mut app, KeyCode::Char('d'), KeyModifiers::ALT);
        assert_eq!(prompt_input(&app), " two");
        assert_eq!(app.kills.ring.current().as_deref(), Some("one"));
    }

    #[test]
    fn prompt_upcase_and_downcase_word() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        app.start_browse_url();
        for c in "hello world".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Char('a'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('u'), KeyModifiers::ALT);
        assert_eq!(prompt_input(&app), "HELLO world");
        assert_eq!(prompt_cursor(&app), 5);
        press(&mut app, KeyCode::Char('a'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('l'), KeyModifiers::ALT);
        assert_eq!(prompt_input(&app), "hello world");
        press(&mut app, KeyCode::Char('a'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('c'), KeyModifiers::ALT);
        assert_eq!(prompt_input(&app), "Hello world");
        assert_eq!(prompt_cursor(&app), 5);
    }

    #[test]
    fn upcase_word_action_edits_buffer_input() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.current_mut().buffer.set_input("hello there");
        app.current_mut().buffer.beginning_of_line();
        app.perform(Action::UpcaseWord);
        assert_eq!(app.current().buffer.input(), "HELLO there");
        app.current_mut().buffer.beginning_of_line();
        app.perform(Action::DowncaseWord);
        assert_eq!(app.current().buffer.input(), "hello there");
        app.current_mut().buffer.set_input("hELLO wORLD");
        app.current_mut().buffer.beginning_of_line();
        app.perform(Action::CapitalizeWord);
        assert_eq!(app.current().buffer.input(), "Hello wORLD");
    }

    #[test]
    fn transpose_actions_edit_buffer_input() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.current_mut().buffer.set_input("teh");
        app.perform(Action::TransposeChars);
        assert_eq!(app.current().buffer.input(), "the");
        app.current_mut().buffer.set_input("hello world");
        app.perform(Action::TransposeWords);
        assert_eq!(app.current().buffer.input(), "world hello");
    }

    #[test]
    fn prompt_transpose_bindings() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        app.start_browse_url();
        for c in "teh".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Char('t'), KeyModifiers::CONTROL);
        assert_eq!(prompt_input(&app), "the");
        assert_eq!(prompt_cursor(&app), 3);

        let mut app = app_without_servers();
        app.start_browse_url();
        for c in "hello world".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Char('t'), KeyModifiers::ALT);
        assert_eq!(prompt_input(&app), "world hello");
        assert_eq!(prompt_cursor(&app), 11);
    }

    #[test]
    fn tab_at_line_start_completes_nick_with_colon() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.add_nick(ch, "alice");
        app.switch_to(ch);
        app.current_mut().buffer.set_input("ali");
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(app.current().buffer.input(), "alice: ");
    }

    #[test]
    fn tab_mid_line_completes_nick_without_colon() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.add_nick(ch, "alice");
        app.switch_to(ch);
        app.current_mut().buffer.set_input("hello ali");
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(app.current().buffer.input(), "hello alice ");
    }

    #[test]
    fn dabbrev_expand_cycles_candidates() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.current_mut().buffer.set_input("regina reginald regi");
        // Point is at the end; M-/ expands the word "regi".
        app.perform(Action::DabbrevExpand);
        assert_eq!(app.current().buffer.input(), "regina reginald reginald");
        // A second M-/ cycles to the next candidate.
        app.perform(Action::DabbrevExpand);
        assert_eq!(app.current().buffer.input(), "regina reginald regina");
        // A third cycles back to the first.
        app.perform(Action::DabbrevExpand);
        assert_eq!(app.current().buffer.input(), "regina reginald reginald");
    }

    #[test]
    fn dabbrev_completion_inserts_common_prefix_and_lists_matches() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.current_mut()
            .buffer
            .set_input("configuration configure conf");
        app.perform(Action::DabbrevComplete);
        assert_eq!(
            app.current().buffer.input(),
            "configuration configure configur"
        );
        let completions = app.completions.as_ref().unwrap();
        assert_eq!(completions.len(), 2);
        assert!(completions.contains(&"configuration".to_string()));
        assert!(completions.contains(&"configure".to_string()));
        assert_eq!(app.minibuffer_height(), 3);
    }

    #[test]
    fn dabbrev_completion_inserts_a_unique_match() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.current_mut().buffer.set_input("hello hel");
        app.perform(Action::DabbrevComplete);
        assert_eq!(app.current().buffer.input(), "hello hello");
        assert!(app.completions.is_none());
    }

    #[test]
    fn dabbrev_completion_without_matches_reports_it() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.current_mut().buffer.set_input("zzz");
        app.perform(Action::DabbrevComplete);
        assert_eq!(app.current().buffer.input(), "zzz");
        assert_eq!(
            app.message.as_deref(),
            Some("No dynamic expansion for \"zzz\" found")
        );
    }

    #[test]
    fn c_m_slash_runs_dabbrev_completion_and_next_key_hides_it() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.current_mut()
            .buffer
            .set_input("configuration configure conf");
        press(
            &mut app,
            KeyCode::Char('/'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        );
        assert_eq!(
            app.current().buffer.input(),
            "configuration configure configur"
        );
        assert!(app.completions.is_some());
        press(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
        assert!(app.completions.is_none());
        assert_eq!(
            app.current().buffer.input(),
            "configuration configure configurx"
        );
    }

    #[test]
    fn c_n_on_last_line_reports_end_of_buffer() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.current_mut().buffer.set_input("hello");
        app.current_mut().buffer.beginning_of_line();
        let base = app.current().buffer.prompt_len();
        press(&mut app, KeyCode::Char('n'), KeyModifiers::CONTROL);
        assert_eq!(app.current().buffer.point().col, base + 5);
        assert_eq!(app.message.as_deref(), Some("End of buffer"));
    }

    #[test]
    fn c_u_c_n_moves_down_four_lines() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        for i in 0..10 {
            app.push_line(ch, Line::plain(format!("line {i}")));
        }
        app.switch_to(ch);
        app.current_mut().buffer.beginning_of_buffer();
        press(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('n'), KeyModifiers::CONTROL);
        assert_eq!(app.current().buffer.point().row, 4);
    }

    #[test]
    fn c_u_3_c_f_moves_forward_three() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.current_mut().buffer.set_input("abcdef");
        app.current_mut().buffer.beginning_of_line();
        let base = app.current().buffer.prompt_len();
        press(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('3'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('f'), KeyModifiers::CONTROL);
        assert_eq!(app.current().buffer.point().col, base + 3);
    }

    #[test]
    fn m_minus_m_u_upcases_previous_word() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.current_mut().buffer.set_input("hello world");
        let base = app.current().buffer.prompt_len();
        press(&mut app, KeyCode::Char('-'), KeyModifiers::ALT);
        press(&mut app, KeyCode::Char('u'), KeyModifiers::ALT);
        assert_eq!(app.current().buffer.input(), "hello WORLD");
        // Point stays where it was (at the end of the line).
        assert_eq!(app.current().buffer.point().col, base + 11);

        app.current_mut().buffer.set_input("hello WORLD");
        press(&mut app, KeyCode::Char('-'), KeyModifiers::ALT);
        press(&mut app, KeyCode::Char('l'), KeyModifiers::ALT);
        assert_eq!(app.current().buffer.input(), "hello world");
        assert_eq!(app.current().buffer.point().col, base + 11);

        app.current_mut().buffer.set_input("hello WORLD");
        press(&mut app, KeyCode::Char('-'), KeyModifiers::ALT);
        press(&mut app, KeyCode::Char('c'), KeyModifiers::ALT);
        assert_eq!(app.current().buffer.input(), "hello World");
        assert_eq!(app.current().buffer.point().col, base + 11);
    }

    #[test]
    fn numeric_argument_repeats_self_insert_and_multiplies() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        // C-u 3 x -> "xxx"
        press(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('3'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
        assert_eq!(app.current().buffer.input(), "xxx");
        app.current_mut().buffer.set_input("");
        // C-u C-u z -> 16 z's
        press(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('z'), KeyModifiers::NONE);
        assert_eq!(app.current().buffer.input(), "z".repeat(16));
    }

    #[test]
    fn nick_and_url_spans_are_marked() {
        let app = app_without_servers();
        let mut mentioned = false;
        let base = Style::default();
        let spans = app.nick_spans("hey crictest!", "crictest", base, &mut mentioned);
        assert!(mentioned);
        assert!(spans
            .iter()
            .any(|s| s.text == "crictest" && s.style == app.theme.nick_in_message));

        let mut mentioned = false;
        let url_spans = app.token_spans(
            "see https://example.com/x.",
            "crictest",
            base,
            &mut mentioned,
        );
        assert!(url_spans
            .iter()
            .any(|s| s.style.bold && s.text == "https://example.com/x"));
    }

    #[test]
    fn mirc_formatting_styles_chat_lines() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        let line = app.chat_line(
            0,
            ch,
            &[],
            "nick",
            "\u{03}4red\u{03} \u{02}bold\u{02} \u{1f}under\u{1f} \u{1e}strike\u{1e}",
        );
        let find = |text: &str| line.spans.iter().find(|s| s.text == text).unwrap();
        assert_eq!(find("red").style.color, Color::Rgb(0xff, 0x00, 0x00));
        assert!(find("bold").style.bold);
        assert!(find("under").style.underline);
        assert!(find("strike").style.strikethrough);
        assert!(!line.text().contains('\u{03}'));
        assert!(!line.text().contains('\u{02}'));
        assert!(!line.text().contains('\u{1f}'));
        assert!(!line.text().contains('\u{1e}'));
    }

    #[test]
    fn history_preserves_mirc_codes_for_rerendering() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        let line = app.chat_line(0, ch, &[], "nick", "\u{03}4red\u{03}");
        let body = line_body(&line);
        assert_eq!(body, "<nick> \u{03}4red\u{03}");
        let rendered = app.render_log_line(ch, line.time.unwrap(), &body);
        assert!(rendered
            .spans
            .iter()
            .any(|s| s.text == "red" && s.style.color == Color::Rgb(0xff, 0x00, 0x00)));
    }

    #[test]
    fn server_line_marks_urls() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        let line = app.server_line(ch, None, "TOPIC", "see https://example.com/x now");
        assert!(line
            .spans
            .iter()
            .any(|s| s.text == "https://example.com/x" && s.style.bold));
    }

    #[test]
    fn url_at_point_finds_the_url_under_cursor() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        {
            let b = &mut app.current_mut().buffer;
            b.push_plain("see https://example.com/x now");
            b.set_point(Pos::new(0, 8));
        }
        assert_eq!(app.url_at_point().as_deref(), Some("https://example.com/x"));
        // Whitespace outside the URL does not count.
        app.current_mut().buffer.set_point(Pos::new(0, 3));
        assert_eq!(app.url_at_point(), None);
        app.current_mut().buffer.set_point(Pos::new(0, 27));
        assert_eq!(app.url_at_point(), None);
    }

    #[test]
    fn url_at_point_returns_full_url_from_every_wrapped_piece() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.fill_column = 40;
        app.buffers[ch].wrap_width = 40;
        let prefix = "<nick> ";
        let long = format!("https://example.com/{}", "b".repeat(80));
        let line = Line::plain(format!("{prefix}{long}")).indented(prefix.chars().count());
        app.push_line(ch, line);

        let mut found = 0;
        let rows = app.current().buffer.len();
        for row in 0..rows {
            let cols = app.current().buffer.line(row).char_len();
            for col in 0..cols {
                app.current_mut().buffer.set_point(Pos::new(row, col));
                if let Some(url) = app.url_at_point() {
                    assert_eq!(url, long, "wrong URL at row {row}, col {col}");
                    found += 1;
                }
            }
        }
        assert_eq!(found, long.chars().count());
    }

    #[test]
    fn url_at_screen_maps_mouse_to_wrapped_url_pieces() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.fill_column = 40;
        app.buffers[ch].wrap_width = 40;
        let prefix = "<nick> ";
        let long = format!("https://example.com/{}", "b".repeat(80));
        let line = Line::plain(format!("{prefix}{long}")).indented(prefix.chars().count());
        app.push_line(ch, line);
        let prompt_row = app.current().buffer.last_row();
        app.viewport = Some(Viewport {
            area: Rect::new(0, 0, 40, 10),
            top: 0,
            prompt_row,
        });

        let mut pieces = 0;
        for row in 0..prompt_row {
            for piece in &app.current().buffer.line(row).urls {
                assert_eq!(
                    app.url_at_screen(piece.start as u16, row as u16).as_deref(),
                    Some(piece.url.as_str())
                );
                assert_eq!(
                    app.url_at_screen((piece.end - 1) as u16, row as u16)
                        .as_deref(),
                    Some(piece.url.as_str())
                );
                pieces += 1;
            }
        }
        assert!(pieces >= 3);
    }

    #[test]
    fn browse_url_lists_a_wrapped_url_once() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.fill_column = 40;
        app.buffers[ch].wrap_width = 40;
        let prefix = "<nick> ";
        let long = format!("https://example.com/{}", "b".repeat(80));
        let line = Line::plain(format!("{prefix}{long}")).indented(prefix.chars().count());
        app.push_line(ch, line);

        app.start_browse_url();
        assert_eq!(app.url_candidates(""), vec![long]);
    }

    #[test]
    fn browse_url_orders_by_most_recent_occurrence() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        for text in [
            "https://a.example",
            "https://b.example",
            "https://a.example",
        ] {
            app.push_line(ch, Line::plain(text));
        }
        assert_eq!(
            app.url_candidates(""),
            vec!["https://a.example", "https://b.example"]
        );
    }

    #[test]
    fn browse_url_orders_urls_within_a_line_rightmost_first() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.push_line(ch, Line::plain("https://a.example https://b.example"));
        assert_eq!(
            app.url_candidates(""),
            vec!["https://b.example", "https://a.example"]
        );
    }

    #[test]
    fn browse_url_includes_a_328_channel_url() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        let url = "https://example.com/channel";
        app.handle_event(
            0,
            Event::ServerText {
                command: "328".to_string(),
                target: Some("#c".to_string()),
                text: format!("#c {url}"),
            },
        );
        assert_eq!(app.url_candidates(""), vec![url]);
    }

    #[test]
    fn browse_url_lists_a_repeated_url_at_its_latest_position() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        let url = "https://example.com/channel";
        app.push_line(ch, Line::plain(format!("old {url}")));
        app.push_line(ch, Line::plain("https://other.example"));
        app.handle_event(
            0,
            Event::ServerText {
                command: "328".to_string(),
                target: Some("#c".to_string()),
                text: format!("#c {url}"),
            },
        );
        assert_eq!(app.url_candidates(""), vec![url, "https://other.example"]);
    }

    #[test]
    fn browse_url_caps_the_candidate_list() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        for i in 0..25 {
            app.push_line(ch, Line::plain(format!("https://example.com/{i}")));
        }
        let urls = app.url_candidates("");
        assert_eq!(urls.len(), URL_CANDIDATE_LIMIT);
        assert_eq!(urls[0], "https://example.com/24");
        assert_eq!(urls[URL_CANDIDATE_LIMIT - 1], "https://example.com/5");
    }

    #[test]
    fn browse_url_prompt_scrolls_to_keep_the_selection_visible() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        for i in 0..20 {
            app.push_line(ch, Line::plain(format!("https://example.com/{i}")));
        }
        app.start_browse_url();
        app.prompt.as_mut().unwrap().selected = Some(10);
        let (_, _, candidates, selected) = app.prompt_view().unwrap();
        assert_eq!(candidates.len(), emacs::prompt::PROMPT_CANDIDATE_ROWS);
        assert_eq!(selected, 2);
        assert_eq!(candidates[selected], "https://example.com/10");

        app.prompt.as_mut().unwrap().selected = Some(19);
        let (_, _, candidates, selected) = app.prompt_view().unwrap();
        assert_eq!(candidates.len(), emacs::prompt::PROMPT_CANDIDATE_ROWS);
        assert_eq!(selected, emacs::prompt::PROMPT_CANDIDATE_ROWS - 1);
        assert_eq!(candidates[selected], "https://example.com/19");
    }

    #[test]
    fn browse_url_prompt_lists_oldest_first_and_selects_newest() {
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        for text in [
            "https://a.example",
            "https://b.example",
            "https://a.example",
        ] {
            app.push_line(ch, Line::plain(text));
        }
        app.start_browse_url();
        let (prefix, _, candidates, selected) = app.prompt_view().unwrap();
        assert_eq!(prefix, "Browse URL: ");
        assert_eq!(candidates, vec!["https://b.example", "https://a.example"]);
        assert_eq!(selected, candidates.len() - 1);
        assert_eq!(candidates[selected], "https://a.example");
    }

    #[test]
    fn browse_url_prompt_arrows_move_toward_older_urls() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        for i in 0..3 {
            app.push_line(ch, Line::plain(format!("https://example.com/{i}")));
        }
        app.start_browse_url();
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        let (_, _, candidates, selected) = app.prompt_view().unwrap();
        assert_eq!(candidates[selected], "https://example.com/1");
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        let (_, _, candidates, selected) = app.prompt_view().unwrap();
        assert_eq!(candidates[selected], "https://example.com/0");
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        let (_, _, candidates, selected) = app.prompt_view().unwrap();
        assert_eq!(candidates[selected], "https://example.com/1");
    }

    #[test]
    fn browse_url_prompt_draws_newest_urls_above_the_prompt() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        for i in 0..8 {
            app.push_line(ch, Line::plain(format!("https://example.com/{i}")));
        }
        app.start_browse_url();
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
        terminal
            .draw(|frame| {
                crate::ui::draw(frame, &mut app);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let width = buffer.area.width as usize;
        let row = |y: usize| -> String {
            buffer.content()[y * width..(y + 1) * width]
                .iter()
                .map(|cell| cell.symbol())
                .collect()
        };
        assert!(row(11).starts_with("Browse URL:"));
        assert!(row(10).contains("https://example.com/7"));
        assert!(row(9).contains("https://example.com/6"));

        app.prompt.as_mut().unwrap().set_input("7");
        terminal
            .draw(|frame| {
                crate::ui::draw(frame, &mut app);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let width = buffer.area.width as usize;
        let row = |y: usize| -> String {
            buffer.content()[y * width..(y + 1) * width]
                .iter()
                .map(|cell| cell.symbol())
                .collect()
        };
        assert!(row(11).starts_with("Browse URL:"));
        assert!(row(10).contains("https://example.com/7"));
        assert!(row(6).trim().is_empty());
    }

    #[test]
    fn normalize_url_adds_scheme() {
        assert_eq!(normalize_url("example.com"), "https://example.com");
        assert_eq!(normalize_url("  example.com/x  "), "https://example.com/x");
        assert_eq!(normalize_url("http://x"), "http://x");
        assert_eq!(normalize_url("mailto:a@b"), "mailto:a@b");
    }

    #[test]
    fn extract_url_trims_punctuation() {
        assert_eq!(
            extract_url("see (https://example.com/x).").as_deref(),
            Some("https://example.com/x")
        );
        assert_eq!(extract_url("http://a.b"), Some("http://a.b".to_string()));
        assert_eq!(extract_url("not-a-url"), None);
    }

    #[test]
    fn meta_dollar_reports_correct_words() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.current_mut().buffer.set_input("hello");
        press(&mut app, KeyCode::Char('$'), KeyModifiers::ALT);
        assert_eq!(app.message.as_deref(), Some("hello is correct"));
        assert!(app.spell_session.is_none());
    }

    #[test]
    fn meta_dollar_opens_choices_and_digit_replaces() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.current_mut().buffer.set_input("helllo");
        press(&mut app, KeyCode::Char('$'), KeyModifiers::ALT);
        let expected = app
            .spell_session
            .as_ref()
            .unwrap()
            .choice('0')
            .unwrap()
            .to_string();
        assert!(app.buffers.iter().any(|b| b.kind == Kind::Choices));
        assert!(app.windows.len() > 1);
        press(&mut app, KeyCode::Char('0'), KeyModifiers::NONE);
        assert_eq!(app.current().buffer.input(), expected);
        assert!(app.spell_session.is_none());
        assert_eq!(app.windows.len(), 1);
    }

    #[test]
    fn meta_dollar_space_keeps_the_word() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.current_mut().buffer.set_input("helllo");
        press(&mut app, KeyCode::Char('$'), KeyModifiers::ALT);
        press(&mut app, KeyCode::Char(' '), KeyModifiers::NONE);
        assert_eq!(app.current().buffer.input(), "helllo");
        assert!(app.spell_session.is_none());
    }

    #[test]
    fn meta_dollar_r_replaces_and_rechecks() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = app_without_servers();
        let ch = app.new_buffer(0, "#c".to_string(), Kind::Channel);
        app.switch_to(ch);
        app.current_mut().buffer.set_input("helllo");
        press(&mut app, KeyCode::Char('$'), KeyModifiers::ALT);
        press(&mut app, KeyCode::Char('r'), KeyModifiers::NONE);
        assert!(matches!(
            app.prompt.as_ref().map(|edit| &edit.kind),
            Some(CricrPromptKind::SpellReplace)
        ));
        app.prompt.as_mut().unwrap().set_input("hello");
        app.commit_prompt();
        assert_eq!(app.current().buffer.input(), "hello");
        assert!(app.spell_session.is_none());
        assert_eq!(app.message.as_deref(), Some("hello is correct"));
    }
}
