//! The dashboard.
//!
//! Opens on the cache so there's a full table on screen immediately, then
//! streams in fresh results as a sweep runs behind it. Key handling and
//! rendering are split: this module owns state and events, `ui` owns pixels.

mod clipboard;
mod history;
mod keys;
mod ui;

use anyhow::Result;
use crossterm::{
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event as TermEvent, KeyCode, KeyEvent,
        KeyEventKind, KeyModifiers, KeyboardEnhancementFlags, ModifierKeyCode, MouseButton,
        MouseEvent, MouseEventKind, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Rect, Size},
    Terminal,
};
use std::collections::{BTreeMap, HashMap};
use std::io::{self, Stdout};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

use crate::cache;
use crate::column::{Column, MIN_WIDTH};
use crate::config::Config;
use crate::filter::{Filter, MatchMode, Query, Sort};
use crate::git;
use crate::hold::{self, Holds};
use crate::model::RepoStatus;
use crate::probe::{self, Tier, Timings};
use crate::watch;
use keys::{HandOff, Keys};

/// How long a status message stays on screen.
const MESSAGE_TTL: Duration = Duration::from_secs(6);

/// Repaint cadence while a sweep is running, so the spinner reads as motion.
/// When idle, only every fourth tick repaints.
const TICK: Duration = Duration::from_millis(250);

/// How long a sweep may claim to be running before the next one starts anyway.
/// A cold sweep of 550-plus repos takes seconds, so anything past this means
/// the sweep died without saying so, and a dashboard left open for days would
/// otherwise sit on the state it started with.
const SWEEP_STUCK_AFTER: Duration = Duration::from_secs(180);

/// Two presses on the same edge inside this count as a double-click, which
/// crossterm doesn't report on its own.
const DOUBLE_CLICK: Duration = Duration::from_millis(400);

/// Braille spinner frames, advanced once per tick.
pub const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Normal,
    Search,
    Detail,
    Help,
    /// The column picker: toggle columns on and off, and reorder them.
    Columns,
    /// The selected repo's recent commits, and what each one changed.
    History,
}

/// The `since` presets, cycled with the number keys.
pub const SINCE_PRESETS: &[(&str, &str)] = &[
    ("0", ""),
    ("1", "1h"),
    ("2", "1d"),
    ("3", "1w"),
    ("4", "1mo"),
];

/// A header edge held down by the mouse.
#[derive(Clone, Copy, Debug)]
pub struct ColumnDrag {
    /// Which boundary, as [`ui::Edge::index`].
    edge: usize,
    column: Column,
    /// Where the mouse went down, and how wide the column was then: every
    /// later position is measured from here rather than step by step, so the
    /// edge stays under the mouse however fast it moves.
    start_x: u16,
    start_width: usize,
    sign: i32,
    /// Whether it's actually moved. A press and release in place is a click,
    /// and shouldn't pin a column at the width it already had.
    moved: bool,
}

pub struct App {
    pub cfg: Arc<Config>,
    /// The hand-off keys, from `[keys]` or the defaults if that table had a
    /// problem.
    pub keys: Keys,
    /// Every known repo, keyed for updates by path.
    pub repos: Vec<RepoStatus>,
    pub by_root: HashMap<PathBuf, usize>,
    /// Every manual release hold, as last read from disk. Held here so a
    /// row arriving mid-sweep can be stamped on the way in and the `h` key
    /// has something to toggle against.
    pub holds: Holds,
    pub query: Query,
    /// Indices into `repos`, after filtering and sorting.
    pub visible: Vec<usize>,
    pub selected: usize,
    /// Which repo the selection is on, so it survives a re-sort.
    pub selected_root: Option<PathBuf>,
    pub scroll: usize,
    pub detail_scroll: u16,
    pub mode: Mode,
    pub search_input: String,
    pub message: Option<(String, Instant)>,
    pub groups: Vec<String>,
    /// Sweep progress: how many repos have reported, and out of how many.
    pub progress: (usize, usize),
    pub sweeping: bool,
    pub timings: Timings,
    /// When the last sweep finished, as unix seconds. Wall clock rather than
    /// an `Instant`, because `Instant` stops while the machine is asleep and
    /// this is shown to a person.
    pub last_sweep_at: Option<i64>,
    /// When the in-flight sweep started, for the stuck check.
    sweep_started: Option<Instant>,
    pub watching: bool,
    /// Advances every tick; drives the scanning spinner.
    pub spinner: usize,
    pub now: i64,
    pub rows_on_screen: usize,
    /// Columns on screen, left to right. Resolved from the config at startup
    /// and edited live by the column picker, which writes it back.
    pub columns: Vec<Column>,
    /// Row the column picker is sitting on, indexing [`App::picker_rows`].
    pub column_cursor: usize,
    /// Widths set by dragging a header edge, live while the drag is under
    /// way. Starts from `[ui] column_widths`, and is written back to it when
    /// the mouse is let go.
    pub column_widths: BTreeMap<Column, usize>,
    /// The header edge being dragged right now, if one is.
    pub column_drag: Option<ColumnDrag>,
    /// The header edge under the mouse, so it can be lit before it's grabbed.
    pub hover_edge: Option<usize>,
    /// The last press on a header edge, to tell a double-click from two.
    last_edge_press: Option<(Column, Instant)>,
    /// How far the overlay on screen can scroll before it's showing only
    /// empty space, measured by the last frame that drew it. Zero when there
    /// is no overlay, or when it fits.
    pub overlay_max_scroll: u16,
    /// Which modifier keys are held right now, so the footer can show what
    /// they'd do. Only ever non-empty when [`App::modifier_events`] is set:
    /// without the keyboard protocol a modifier is only seen alongside the key
    /// it modified, and the footer would latch on the last one pressed and
    /// stay wrong until something else was typed.
    pub mods: KeyModifiers,
    /// Whether this terminal reports modifier keys being pressed and released
    /// on their own (the kitty keyboard protocol: kitty, Ghostty, WezTerm,
    /// iTerm2 3.5+, foot). Apple Terminal doesn't, and there the footer stays
    /// the static list it always was.
    pub modifier_events: bool,
    /// The history view, while it's open. It belongs to one repo, and keeps
    /// hold of which even if the table's selection moves under it.
    pub history: Option<history::HistoryView>,
    /// The whole terminal, as of the last frame, so key handlers can size
    /// their steps to what's on screen.
    pub area: Rect,
    pub should_quit: bool,
}

impl App {
    pub fn new(cfg: Arc<Config>) -> Self {
        let mut repos: Vec<RepoStatus> = cache::load_for(&cfg).into_values().collect();
        repos.sort_by(|a, b| a.root.cmp(&b.root));
        // The cache has whatever holds were on these rows when it was written.
        // The holds file is the authority, and it may have moved since.
        let holds = hold::load();
        hold::apply(&mut repos, &holds);

        let mut query = Query::default();
        for name in &cfg.ui.default_filters {
            if let Ok(f) = name.parse::<Filter>() {
                query.filters.push(f);
            }
        }
        if let Ok(sort) = cfg.ui.default_sort.parse::<Sort>() {
            query.sort = sort;
        }
        let _ = query.set_since(&cfg.ui.default_since);

        // Resolved before `cfg` moves into the struct.
        let columns = cfg.columns();
        let column_widths = cfg.ui.column_widths.clone();
        let (keys, keys_problem) = match Keys::resolve(&cfg.keys) {
            Ok(keys) => (keys, None),
            Err(problem) => (Keys::default(), Some(problem)),
        };

        let mut app = Self {
            cfg,
            keys,
            repos,
            holds,
            by_root: HashMap::new(),
            query,
            visible: Vec::new(),
            selected: 0,
            selected_root: None,
            scroll: 0,
            detail_scroll: 0,
            columns,
            column_cursor: 0,
            column_widths,
            column_drag: None,
            hover_edge: None,
            last_edge_press: None,
            overlay_max_scroll: 0,
            mods: KeyModifiers::NONE,
            modifier_events: false,
            mode: Mode::Normal,
            search_input: String::new(),
            message: None,
            groups: Vec::new(),
            progress: (0, 0),
            sweeping: false,
            timings: Timings::default(),
            last_sweep_at: None,
            sweep_started: None,
            watching: false,
            spinner: 0,
            now: git::now_unix(),
            rows_on_screen: 20,
            history: None,
            area: Rect::new(0, 0, 120, 40),
            should_quit: false,
        };
        app.reindex();
        app.recompute();
        if let Some(problem) = keys_problem {
            app.notify(problem);
        }
        app
    }

    fn reindex(&mut self) {
        self.by_root = self
            .repos
            .iter()
            .enumerate()
            .map(|(i, r)| (r.root.clone(), i))
            .collect();
        let mut groups: Vec<String> = self
            .repos
            .iter()
            .map(|r| r.group.clone())
            .filter(|g| !g.is_empty())
            .collect();
        groups.sort();
        groups.dedup();
        self.groups = groups;
    }

    /// Reapply the query and put the selection back on whatever it was on.
    pub fn recompute(&mut self) {
        self.now = git::now_unix();
        self.visible = self.query.apply_indices(&self.repos, self.now);

        if let Some(root) = &self.selected_root {
            if let Some(pos) = self
                .visible
                .iter()
                .position(|i| &self.repos[*i].root == root)
            {
                self.selected = pos;
            }
        }
        if self.selected >= self.visible.len() {
            self.selected = self.visible.len().saturating_sub(1);
        }
        self.clamp_scroll();
    }

    pub fn upsert(&mut self, mut status: RepoStatus) {
        // A sweep reads the holds file when it starts. Anything held since
        // then would arrive without its hold and flicker back into the
        // needs-release list, so the row is stamped from what's in hand.
        status.hold = self.holds.get(&status.root).cloned();
        match self.by_root.get(&status.root) {
            Some(&idx) => self.repos[idx] = status,
            None => {
                self.by_root.insert(status.root.clone(), self.repos.len());
                self.repos.push(status);
            }
        }
    }

    /// Drop rows for repos the latest walk didn't find.
    pub fn retain_roots(&mut self, roots: &[PathBuf]) {
        let keep: std::collections::HashSet<&PathBuf> = roots.iter().collect();
        let before = self.repos.len();
        self.repos.retain(|r| keep.contains(&r.root));
        if self.repos.len() != before {
            self.reindex();
        }
    }

    pub fn current(&self) -> Option<&RepoStatus> {
        self.visible.get(self.selected).map(|i| &self.repos[*i])
    }

    pub fn spinner_frame(&self) -> &'static str {
        SPINNER[self.spinner % SPINNER.len()]
    }

    /// What the dashboard is busy doing, if anything, for the header and the
    /// empty-table placeholder.
    pub fn activity_note(&self) -> Option<String> {
        if !self.sweeping {
            return None;
        }
        let (done, total) = self.progress;
        Some(if total == 0 {
            "walking the scan roots".to_string()
        } else {
            format!("scanning {done}/{total} repos")
        })
    }

    /// Every column, in picker order: the ones on screen first in the order
    /// they're rendered, then the hidden ones. `true` means it's on screen.
    pub fn picker_rows(&self) -> Vec<(Column, bool)> {
        let mut rows: Vec<(Column, bool)> = self.columns.iter().map(|c| (*c, true)).collect();
        for column in Column::all() {
            if !self.columns.contains(column) {
                rows.push((*column, false));
            }
        }
        rows
    }

    /// Turn the column under the picker cursor on or off, keeping the cursor
    /// on that same column as it moves between the two sections.
    ///
    /// Returns whether this also turned visibility checking on, which the
    /// caller uses to kick off a sweep — the values can't arrive without one.
    pub fn toggle_selected_column(&mut self) -> bool {
        let rows = self.picker_rows();
        let Some((column, shown)) = rows.get(self.column_cursor).copied() else {
            return false;
        };
        if !column.toggleable() {
            self.notify(format!("{} can't be hidden", column.header(false)));
            return false;
        }

        if shown {
            self.columns.retain(|c| *c != column);
        } else {
            // Put it back where it belongs rather than on the end, so turning
            // VISIBILITY on lands it between RELEASE and CHANGES the way the
            // defaults have it.
            let canonical = Column::all();
            let rank = |c: &Column| canonical.iter().position(|x| x == c).unwrap_or(usize::MAX);
            let at = self
                .columns
                .iter()
                .position(|c| rank(c) > rank(&column))
                .unwrap_or(self.columns.len());
            self.columns.insert(at, column);
        }
        self.follow_column(column);

        // Asking for the VISIBILITY column is asking for visibility, so turn
        // the checking on with it. Leaving it off would give a column that can
        // only ever say "checking off" -- the exact thing that made this
        // column worth making configurable in the first place.
        //
        // Not symmetrical on the way out: hiding the column doesn't turn
        // checking off, because `--public`, `--private` and `--json` still use
        // it, and silently disabling those isn't implied by tidying a table.
        let turned_on = self.columns.contains(&column);
        let wants_checking = matches!(column, Column::Visibility | Column::VisibilityShort);
        if wants_checking && turned_on && !self.cfg.visibility.enabled {
            let mut cfg = (*self.cfg).clone();
            cfg.visibility.enabled = true;
            self.cfg = Arc::new(cfg);
            return true;
        }
        false
    }

    /// Move the column under the cursor one place left or right. Only has any
    /// meaning for a column that's on screen, since the hidden ones are just a
    /// list to pick from.
    pub fn move_selected_column(&mut self, delta: isize) {
        let rows = self.picker_rows();
        let Some((column, true)) = rows.get(self.column_cursor).copied() else {
            return;
        };
        let Some(from) = self.columns.iter().position(|c| *c == column) else {
            return;
        };
        let to = from as isize + delta;
        if to < 0 || to as usize >= self.columns.len() {
            return;
        }
        self.columns.swap(from, to as usize);
        self.follow_column(column);
    }

    /// Put the picker cursor back on `column` wherever it ended up.
    fn follow_column(&mut self, column: Column) {
        if let Some(at) = self.picker_rows().iter().position(|(c, _)| *c == column) {
            self.column_cursor = at;
        }
    }

    /// Scroll the overlay, stopping at the end of its content rather than
    /// running on into blank space — which a wheel reaches far faster than
    /// j/k ever did.
    pub fn scroll_overlay(&mut self, delta: i32) {
        let next = self.detail_scroll as i32 + delta;
        self.detail_scroll = next.clamp(0, self.overlay_max_scroll as i32) as u16;
    }

    pub fn move_column_cursor(&mut self, delta: isize) {
        let len = self.picker_rows().len();
        if len == 0 {
            return;
        }
        let next = (self.column_cursor as isize + delta).clamp(0, len as isize - 1);
        self.column_cursor = next as usize;
    }

    /// Write the current column list back to the config, so it survives a
    /// restart. Everything else in the file is left as the file has it.
    pub fn save_columns(&mut self) {
        let mut cfg = (*self.cfg).clone();
        cfg.ui.columns = Some(self.columns.clone());
        let columns = self.columns.clone();
        // Showing VISIBILITY turns checking on with it, and that has to
        // outlive the session as much as the column does.
        let visibility = cfg.visibility.enabled;
        match crate::config::update(|file| {
            file.ui.columns = Some(columns);
            file.visibility.enabled |= visibility;
        }) {
            Ok(path) => {
                self.cfg = Arc::new(cfg);
                self.notify(format!(
                    "columns saved to {}",
                    crate::paths::contract(&path)
                ));
            }
            Err(err) => self.notify(format!("could not save columns: {err:#}")),
        }
    }

    /// Drop the configured list and go back to what the defaults would show.
    pub fn reset_columns(&mut self) {
        self.columns = Column::defaults(self.cfg.visibility.enabled);
        self.column_cursor = 0;
    }

    /// The header edge to light up: the one being dragged, or failing that
    /// the one under the mouse.
    pub fn active_edge(&self) -> Option<usize> {
        self.column_drag.map(|d| d.edge).or(self.hover_edge)
    }

    pub fn notify(&mut self, message: impl Into<String>) {
        self.message = Some((message.into(), Instant::now()));
    }

    pub fn active_message(&self) -> Option<&str> {
        self.message
            .as_ref()
            .filter(|(_, at)| at.elapsed() < MESSAGE_TTL)
            .map(|(m, _)| m.as_str())
    }

    fn move_selection(&mut self, delta: isize) {
        if self.visible.is_empty() {
            return;
        }
        let last = self.visible.len() - 1;
        let next = (self.selected as isize + delta).clamp(0, last as isize) as usize;
        self.selected = next;
        self.selected_root = self.current().map(|r| r.root.clone());
        self.clamp_scroll();
    }

    /// Put the selection on whatever repo is drawn at this screen row.
    /// Returns false for a click on the header, the border, or past the end of
    /// the list, so the caller can leave the selection alone.
    fn select_at_row(&mut self, row: u16, first_row: u16) -> bool {
        if row < first_row {
            return false;
        }
        let idx = self.scroll + (row - first_row) as usize;
        if idx >= self.visible.len() {
            return false;
        }
        self.selected = idx;
        self.selected_root = self.current().map(|r| r.root.clone());
        true
    }

    fn clamp_scroll(&mut self) {
        let rows = self.rows_on_screen.max(1);
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + rows {
            self.scroll = self.selected + 1 - rows;
        }
        let max_scroll = self.visible.len().saturating_sub(rows);
        self.scroll = self.scroll.min(max_scroll);
    }

    fn set_since_preset(&mut self, key: char) {
        if let Some((_, spec)) = SINCE_PRESETS.iter().find(|(k, _)| *k == key.to_string()) {
            let _ = self.query.set_since(spec);
            self.notify(if spec.is_empty() {
                "Showing all ages".to_string()
            } else {
                format!("Showing repos touched in the last {spec}")
            });
            self.recompute();
        }
    }

    fn cycle_group(&mut self, forward: bool) {
        if self.groups.is_empty() {
            return;
        }
        // The cycle runs: all groups, then each group in turn.
        let current = self.query.group.clone();
        let pos = current
            .as_ref()
            .and_then(|g| self.groups.iter().position(|x| x == g))
            .map(|i| i as isize)
            .unwrap_or(-1);
        let len = self.groups.len() as isize;
        let next = if forward { pos + 1 } else { pos - 1 };
        self.query.group = if next < 0 || next >= len {
            None
        } else {
            Some(self.groups[next as usize].clone())
        };
        self.recompute();
    }
}

// ---------------------------------------------------------------------------
// Running
// ---------------------------------------------------------------------------

/// Everything the loop selects over.
enum Input {
    Term(TermEvent),
    Probe(probe::Event),
    /// Repos the watcher saw change.
    Changed(Vec<PathBuf>),
    /// The periodic backstop sweep is due.
    Resweep,
    /// The periodic fetch is due, if one is configured.
    AutoFetch,
    /// Git answering the history view.
    History(Box<history::Loaded>),
    /// A status message raised by a background task (e.g. a fetch summary).
    Notify(String),
    /// Repos confirmed gone from disk or detached during async reconciliation.
    RemoveRoots(Vec<PathBuf>),
    Tick,
}

pub async fn run(roots: Vec<String>) -> Result<()> {
    let (cfg, warning) = crate::config::load_or_default(&roots);
    let missing = crate::config::missing_roots(&roots);
    let cfg = Arc::new(cfg);

    let mut app = App::new(cfg.clone());
    if let Some(warning) = warning {
        app.notify(format!(
            "Config could not be read, using defaults: {warning}"
        ));
    }
    // The dashboard owns the terminal, so a stderr warning would be wiped by
    // the first frame. An empty table is the symptom of a mistyped `--root`,
    // and this is the only place left to say why.
    if !missing.is_empty() {
        app.notify(format!("Not a directory: {}", missing.join(", ")));
    }

    let (mut terminal, modifier_events) = setup_terminal()?;
    app.modifier_events = modifier_events;
    let result = run_loop(&mut terminal, &mut app).await;
    restore_terminal(&mut terminal, modifier_events)?;
    result
}

async fn run_loop(terminal: &mut Terminal<CrosstermBackend<Stdout>>, app: &mut App) -> Result<()> {
    let (tx, mut rx) = mpsc::unbounded_channel::<Input>();

    // Paint before doing anything else, always. Nothing below this line gets to
    // decide whether the user sees a window or a blank screen: if some piece of
    // setup turns out to be slow, the dashboard is already up and saying so.
    app.sweeping = true;
    draw(terminal, app)?;

    // Terminal events come from a blocking thread; crossterm's reader isn't
    // async and this keeps the loop free of polling.
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            while let Ok(ev) = event::read() {
                if tx.send(Input::Term(ev)).is_err() {
                    break;
                }
            }
        });
    }

    // Repaint clock.
    {
        let tx = tx.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(TICK);
            loop {
                interval.tick().await;
                if tx.send(Input::Tick).is_err() {
                    break;
                }
            }
        });
    }

    // Start scanning before setting up the watcher, so the slower of the two
    // never delays the other.
    start_sweep(app, &tx, Tier::Full);

    // Filesystem watcher, so edits show up without waiting for the next sweep.
    // The handle lives until the loop exits; dropping it stops the watcher.
    let _watcher = if app.cfg.refresh.watch {
        let tx = tx.clone();
        match watch::spawn(app.cfg.clone(), move |paths| {
            let _ = tx.send(Input::Changed(paths));
        }) {
            Ok(handle) => {
                app.watching = true;
                Some(handle)
            }
            Err(err) => {
                app.notify(format!("Filesystem watching is off: {err:#}"));
                None
            }
        }
    } else {
        None
    };

    // Periodic full sweep as a backstop for anything the watcher misses.
    {
        let tx = tx.clone();
        let interval = app.cfg.refresh_interval();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.tick().await; // the first tick fires immediately
            loop {
                ticker.tick().await;
                if tx.send(Input::Resweep).is_err() {
                    break;
                }
            }
        });
    }

    // Optional periodic fetch, so behind counts don't silently go stale.
    if app.cfg.remote.fetch {
        let tx = tx.clone();
        let interval = app.cfg.remote_interval();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                if tx.send(Input::AutoFetch).is_err() {
                    break;
                }
            }
        });
    }

    let mut dirty = true;
    let mut idle_ticks = 0u32;
    loop {
        if dirty {
            draw(terminal, app)?;
            dirty = false;
        }

        let Some(input) = rx.recv().await else { break };
        match input {
            Input::Tick => {
                // While a sweep is running, every tick repaints so the spinner
                // turns and the counter climbs. Idle, repaint about once a
                // second, which is often enough for the age column and quiet
                // enough to leave open all day.
                app.spinner = app.spinner.wrapping_add(1);
                idle_ticks += 1;
                let loading = app.history.as_ref().is_some_and(|h| h.loading());
                if app.sweeping || loading || idle_ticks >= 4 {
                    idle_ticks = 0;
                    dirty = true;
                }
            }
            Input::Term(TermEvent::Key(key)) => {
                // Every key event carries the modifier state, and with the
                // protocol on, the modifiers arrive as events of their own.
                // Tracked before dispatch so the footer is right in the same
                // frame as whatever the key did.
                track_modifiers(app, &key);
                // Repeat counts as press. Without the keyboard protocol a held
                // key just sends more presses, but `REPORT_EVENT_TYPES` splits
                // them out -- so ignoring them would mean holding `j` scrolled
                // exactly one row in the terminals this feature is for.
                if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat)
                    && !matches!(key.code, KeyCode::Modifier(_))
                {
                    handle_key(app, key, &tx);
                }
                dirty = true;
            }
            Input::Term(TermEvent::Resize(_, _)) => {
                terminal.autoresize()?;
                dirty = true;
            }
            Input::Term(TermEvent::Mouse(ev)) => {
                handle_mouse(app, ev, terminal.size().ok(), &tx);
                dirty = true;
            }
            Input::Term(_) => {}
            Input::Probe(event) => {
                handle_probe_event(app, event, &tx);
                dirty = true;
            }
            Input::History(loaded) => {
                history::on_loaded(app, *loaded, &tx);
                dirty = true;
            }
            Input::Changed(paths) => {
                reprobe_paths(app, paths, &tx);
                dirty = true;
            }
            Input::Resweep => {
                start_sweep(app, &tx, Tier::Full);
                dirty = true;
            }
            Input::AutoFetch => {
                let plan = collect_bulk_fetch_targets(app, 0..app.repos.len());
                if !plan.roots.is_empty() {
                    if plan.skipped_jj > 0 {
                        app.notify(format!(
                            "Fetching {} repos in the background (skipped {} jj)",
                            plan.roots.len(),
                            plan.skipped_jj
                        ));
                    } else {
                        app.notify(format!(
                            "Fetching {} repos in the background",
                            plan.roots.len()
                        ));
                    }
                    spawn_fetch(app, &tx, plan.roots);
                } else if plan.skipped_jj > 0 {
                    app.notify(format!(
                        "Skipped {} jj repo{} (set [jj] fetch_fleet = true to include)",
                        plan.skipped_jj,
                        if plan.skipped_jj == 1 { "" } else { "s" }
                    ));
                }
                dirty = true;
            }
            Input::Notify(msg) => {
                app.notify(msg);
                dirty = true;
            }
            Input::RemoveRoots(gone) => {
                if !gone.is_empty() {
                    app.repos.retain(|r| !gone.contains(&r.root));
                    app.reindex();
                    app.recompute();
                    dirty = true;
                }
            }
        }

        if app.should_quit {
            break;
        }
    }
    Ok(())
}

/// One frame. Kept separate so the first paint can happen before any setup.
fn draw(terminal: &mut Terminal<CrosstermBackend<Stdout>>, app: &mut App) -> Result<()> {
    app.now = git::now_unix();
    terminal.draw(|f| {
        app.area = f.area();
        app.rows_on_screen = ui::table_rows(f.area());
        app.overlay_max_scroll = ui::render(f, app);
    })?;
    Ok(())
}

fn handle_probe_event(app: &mut App, event: probe::Event, tx: &mpsc::UnboundedSender<Input>) {
    let mut updated = None;
    match event {
        probe::Event::Discovered { roots } => {
            app.progress = (0, roots.len());
            app.retain_roots(&roots);
        }
        probe::Event::Refs(status) => {
            updated = Some(status.root.clone());
            app.upsert(*status);
            app.progress.0 += 1;
        }
        probe::Event::Work(status) => {
            updated = Some(status.root.clone());
            app.upsert(*status);
        }
        probe::Event::Phase { name, elapsed } => {
            if name == "refs" {
                app.timings.refs = elapsed;
            }
        }
        probe::Event::Done { elapsed } => {
            app.sweeping = false;
            app.timings.total = elapsed;
            app.last_sweep_at = Some(git::now_unix());
            app.sweep_started = None;
            app.reindex();
            let _ = cache::save(&app.repos);
        }
    }
    app.recompute();
    if let Some(root) = updated {
        history::on_repo_update(app, &root, tx);
    }
}

/// Kick off a sweep in the background, streaming results into the loop.
fn start_sweep(app: &mut App, tx: &mpsc::UnboundedSender<Input>, tier: Tier) {
    if app.sweeping {
        // Only skip if the sweep is plausibly still going. A sweep that never
        // reported back must not be able to block every one after it.
        let stuck = app
            .sweep_started
            .map(|at| at.elapsed() >= SWEEP_STUCK_AFTER)
            .unwrap_or(true);
        if !stuck {
            return;
        }
        tracing::warn!("previous sweep never finished; starting another");
        app.notify("The last sweep never finished. Starting another.");
    }
    app.sweeping = true;
    app.sweep_started = Some(Instant::now());
    let cfg = app.cfg.clone();
    let tx = tx.clone();
    // Seed sweeps from live in-memory rows so unrecorded watcher updates are
    // not reverted by older disk cache entries on the next periodic sweep.
    let seed_cache: HashMap<PathBuf, RepoStatus> = app
        .repos
        .iter()
        .map(|r| (r.root.clone(), r.clone()))
        .collect();
    tokio::spawn(async move {
        let (ptx, mut prx) = mpsc::unbounded_channel::<probe::Event>();
        let forward = tokio::spawn(async move {
            while let Some(event) = prx.recv().await {
                if tx.send(Input::Probe(event)).is_err() {
                    break;
                }
            }
        });
        if let Err(err) =
            probe::sweep_with_cache(cfg, tier, probe::Fetch::Skip, Some(seed_cache), Some(ptx))
                .await
        {
            tracing::warn!(error = %format!("{err:#}"), "sweep failed");
        }
        let _ = forward.await;
    });
}

/// Re-probe just the repos the watcher flagged. This is the whole point of
/// watching: a single repo costs milliseconds, where a full sweep costs seconds.
fn reprobe_paths(app: &mut App, paths: Vec<PathBuf>, tx: &mpsc::UnboundedSender<Input>) {
    let mut targets: Vec<(PathBuf, String, String, crate::model::VcsKind)> = Vec::new();
    let add = |app: &App,
               targets: &mut Vec<(PathBuf, String, String, crate::model::VcsKind)>,
               path: &PathBuf| {
        if targets.iter().any(|(root, _, _, _)| root == path) {
            return;
        }
        if let Some(&idx) = app.by_root.get(path) {
            let repo = &app.repos[idx];
            // Re-detect backend from disk so converting a repo (e.g.
            // `jj git init --colocate`) takes effect immediately.
            let vcs = if app.cfg.jj.enabled && path.join(".jj").exists() {
                crate::model::VcsKind::Jj
            } else {
                crate::model::VcsKind::Git
            };
            targets.push((
                repo.root.clone(),
                repo.group.clone(),
                repo.name.clone(),
                vcs,
            ));
        } else if let Some(d) = crate::discover::admit(&app.cfg, path) {
            // New since the last sweep: a fresh clone, or a worktree just
            // added. Listed now rather than at the next sweep, as long as the
            // sweep would list it too.
            targets.push((d.root, d.group, d.name, d.vcs));
        }
    };
    let mut gone: Vec<PathBuf> = Vec::new();
    let mut jj_groups: HashMap<PathBuf, (PathBuf, bool, Vec<RepoStatus>)> = HashMap::new();
    let mut jj_group_roots: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();

    for path in &paths {
        add(app, &mut targets, path);

        // Track jj groups using fast zero-subprocess `.jj/repo` and `op_heads`
        // reads; actual `jj workspace list` enumeration runs asynchronously so
        // the TUI event loop can never block or hang.
        if app.cfg.jj.enabled && path.join(".jj").exists() {
            if let Ok(repo_id) = crate::jj::resolve_repo_dir(path) {
                let current_heads = crate::jj::current_op_heads(path);
                let prev_heads = app.by_root.get(path).and_then(|&idx| {
                    app.repos[idx]
                        .work_key
                        .as_ref()
                        .and_then(|k| k.jj.as_ref())
                        .map(|jk| &jk.op_heads)
                });
                let heads_changed = prev_heads != Some(&current_heads);
                let entry = jj_groups
                    .entry(repo_id.clone())
                    .or_insert_with(|| (path.clone(), false, Vec::new()));
                if heads_changed {
                    entry.1 = true;
                }
                if heads_changed {
                    for repo in &app.repos {
                        let shares_repo = repo
                            .refs
                            .as_ref()
                            .and_then(|r| r.jj.as_ref())
                            .is_some_and(|j| j.repo_id == repo_id);
                        if shares_repo && !entry.2.iter().any(|s| s.root == repo.root) {
                            entry.2.push(repo.clone());
                            jj_group_roots.insert(repo.root.clone());
                        }
                    }
                }
            }
        }

        // Non-colocated jj repos have no git worktree list to reconcile.
        if !path.join(".git").exists() {
            continue;
        }
        // A worktree removed from this repo has no files left to send an
        // event of its own; the watcher reports the repo it was removed from
        // instead. Scope removal strictly to git rows so non-colocated jj
        // workspaces sharing the same origin are never dropped here.
        if let Some(family) = git::worktree_family(path).filter(|f| &f.origin == path) {
            gone.extend(
                app.repos
                    .iter()
                    .filter(|r| r.vcs.is_git())
                    .filter(|r| r.worktree_of() == Some(path.as_path()))
                    .filter(|r| !family.members.contains(&r.root))
                    .map(|r| r.root.clone()),
            );
            // Only the new ones: a known worktree gets events of its own, and
            // re-probing every member on each edit to the main checkout
            // would multiply the work for nothing.
            for member in &family.members {
                if !app.by_root.contains_key(member) {
                    add(app, &mut targets, member);
                }
            }
        }
    }
    if !gone.is_empty() {
        app.repos.retain(|r| !gone.contains(&r.root));
        app.reindex();
        app.recompute();
    }

    let mut git_targets: Vec<(PathBuf, String, String, crate::model::VcsKind)> = Vec::new();
    for (root, group, name, vcs) in targets {
        if vcs.is_jj() {
            if let Ok(repo_id) = crate::jj::resolve_repo_dir(&root) {
                let entry = jj_groups
                    .entry(repo_id)
                    .or_insert_with(|| (root.clone(), false, Vec::new()));
                if !entry.2.iter().any(|s| s.root == root) {
                    let prev = app
                        .by_root
                        .get(&root)
                        .map(|&i| app.repos[i].clone())
                        .unwrap_or_else(|| {
                            let mut r = RepoStatus::new(root.clone(), group, name);
                            r.vcs = vcs;
                            r
                        });
                    entry.2.push(prev);
                    jj_group_roots.insert(root);
                }
            } else {
                git_targets.push((root, group, name, vcs));
            }
        } else if !jj_group_roots.contains(&root) {
            git_targets.push((root, group, name, vcs));
        }
    }

    if git_targets.is_empty() && jj_groups.is_empty() {
        return;
    }

    let cfg = app.cfg.clone();
    let tx = tx.clone();
    let cached: HashMap<PathBuf, RepoStatus> = git_targets
        .iter()
        .filter_map(|(root, _, _, _)| {
            app.by_root
                .get(root)
                .map(|&i| (root.clone(), app.repos[i].clone()))
        })
        .collect();

    tokio::spawn(async move {
        for (root, group, name, vcs) in git_targets {
            let d = crate::discover::Discovered {
                root: root.clone(),
                group,
                name,
                vcs,
            };
            // Forced: the watcher only flags a repo because a file under it
            // changed, and the cache key would not notice an unstaged edit.
            let status = probe::probe_one(&d, &cfg, cached.get(&root), Tier::Full, true).await;
            if tx
                .send(Input::Probe(probe::Event::Work(Box::new(status))))
                .is_err()
            {
                return;
            }
        }

        for (repo_id, (representative, heads_changed, mut siblings)) in jj_groups {
            if heads_changed {
                if let Some(family) = crate::jj::workspace_family(&representative).await {
                    let mut remove = Vec::new();
                    siblings.retain(|sib| {
                        if family.members.contains(&sib.root) {
                            return true;
                        }
                        let still_same_repo = sib.root.join(".jj").exists()
                            && crate::jj::resolve_repo_dir(&sib.root).ok().as_ref()
                                == Some(&repo_id);
                        if still_same_repo {
                            // Keep moved workspaces that still point to this repo_id.
                            true
                        } else {
                            remove.push(sib.root.clone());
                            false
                        }
                    });
                    if !remove.is_empty() {
                        let _ = tx.send(Input::RemoveRoots(remove));
                    }
                    for member in &family.members {
                        if !siblings.iter().any(|s| s.root == *member) {
                            if let Some(d) = crate::discover::admit(&cfg, member) {
                                let mut r = RepoStatus::new(d.root, d.group, d.name);
                                r.vcs = d.vcs;
                                siblings.push(r);
                            }
                        }
                    }
                }
            }
            if !siblings.is_empty() {
                reprobe_jj_siblings(&cfg, &tx, &representative, siblings, true).await;
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------

/// Mouse input. The wheel moves the selection rather than scrolling the
/// viewport under it, so it lands in the same place as `j` and `k` and the
/// selected row never drifts off screen.
fn handle_mouse(
    app: &mut App,
    ev: MouseEvent,
    size: Option<Size>,
    tx: &mpsc::UnboundedSender<Input>,
) {
    // The detail and help panes cover the table, so a click there has nothing
    // to hit and the wheel belongs to the pane.
    match app.mode {
        Mode::History => {
            history::handle_mouse(app, ev, tx);
            return;
        }
        // Both panes scroll on the same state, and the wheel is what people
        // reach for before they find j/k.
        Mode::Detail | Mode::Help => {
            match ev.kind {
                MouseEventKind::ScrollDown => app.scroll_overlay(1),
                MouseEventKind::ScrollUp => app.scroll_overlay(-1),
                _ => {}
            }
            return;
        }
        // The picker doesn't scroll -- it's short enough to fit -- so the
        // wheel moves the cursor, which is the equivalent gesture.
        Mode::Columns => {
            match ev.kind {
                MouseEventKind::ScrollDown => app.move_column_cursor(1),
                MouseEventKind::ScrollUp => app.move_column_cursor(-1),
                _ => {}
            }
            return;
        }
        _ => {}
    }

    let Some(size) = size else { return };
    let area = Rect::new(0, 0, size.width, size.height);
    if handle_header_mouse(app, ev, area) {
        return;
    }

    match ev.kind {
        MouseEventKind::ScrollDown => app.move_selection(1),
        MouseEventKind::ScrollUp => app.move_selection(-1),
        MouseEventKind::Down(MouseButton::Left) => {
            let first = ui::table_first_row(area);
            if app.select_at_row(ev.row, first) {
                app.detail_scroll = 0;
            }
        }
        _ => {}
    }
}

/// Dragging column edges in the header. Returns whether the event was the
/// header's, so a press there doesn't also go looking for a row to select.
fn handle_header_mouse(app: &mut App, ev: MouseEvent, area: Rect) -> bool {
    let on_header = ev.row == ui::table_header_row(area);
    match ev.kind {
        // Only worth laying the table out when the mouse is on the header
        // row, or just left it with an edge still lit.
        MouseEventKind::Moved => {
            if on_header {
                let layout = ui::table_layout(app, area);
                app.hover_edge = ui::edge_at(&layout, area, ev.column).map(|e| e.index);
            } else {
                app.hover_edge = None;
            }
            false
        }
        MouseEventKind::Down(MouseButton::Left) if on_header => {
            let layout = ui::table_layout(app, area);
            let Some(edge) = ui::edge_at(&layout, area, ev.column) else {
                return true;
            };
            let double = app
                .last_edge_press
                .is_some_and(|(c, at)| c == edge.column && at.elapsed() < DOUBLE_CLICK);
            if double {
                app.last_edge_press = None;
                app.column_drag = None;
                reset_column_width(app, edge.column);
                return true;
            }
            app.last_edge_press = Some((edge.column, Instant::now()));
            app.column_drag = Some(ColumnDrag {
                edge: edge.index,
                column: edge.column,
                start_x: ev.column,
                start_width: edge.width,
                sign: edge.sign,
                moved: false,
            });
            true
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            let Some(drag) = app.column_drag.as_mut() else {
                return false;
            };
            let delta = (ev.column as i32 - drag.start_x as i32) * drag.sign;
            let width = (drag.start_width as i32 + delta).max(MIN_WIDTH as i32) as usize;
            drag.moved |= delta != 0;
            let column = drag.column;
            app.column_widths.insert(column, width);
            // The terminal may not have room for what was asked, so report
            // what the table actually gave it.
            let shown = shown_width(app, area, column).unwrap_or(width);
            app.notify(format!(
                "{} {shown} wide · let go to keep it, double-click the edge to reset",
                column.header(false)
            ));
            true
        }
        MouseEventKind::Up(MouseButton::Left) => {
            let Some(drag) = app.column_drag.take() else {
                return false;
            };
            if drag.moved {
                // Saved as drawn, so a drag past what the terminal could fit
                // doesn't store a width nobody has ever seen.
                if let Some(shown) = shown_width(app, area, drag.column) {
                    app.column_widths.insert(drag.column, shown);
                }
                // A completed drag isn't the first half of a double-click.
                app.last_edge_press = None;
                save_column_widths(app, drag.column);
            }
            true
        }
        _ => false,
    }
}

/// How wide a column is in the table as it would be drawn now.
fn shown_width(app: &App, area: Rect, column: Column) -> Option<usize> {
    ui::table_layout(app, area)
        .columns
        .iter()
        .find(|(c, _)| *c == column)
        .map(|(_, w)| *w)
}

/// Put a dragged column back on its built-in width.
fn reset_column_width(app: &mut App, column: Column) {
    if app.column_widths.remove(&column).is_none() {
        app.notify(format!(
            "{} is already at its automatic width",
            column.header(false)
        ));
        return;
    }
    let widths = app.column_widths.clone();
    let what = format!("{} back to its automatic width", column.header(false));
    match crate::config::update(|file| file.ui.column_widths = widths.clone()) {
        Ok(_) => {
            remember_column_widths(app, widths);
            app.notify(what);
        }
        Err(err) => app.notify(format!("{what}, but could not save it: {err:#}")),
    }
}

fn save_column_widths(app: &mut App, column: Column) {
    let widths = app.column_widths.clone();
    let what = format!(
        "{} kept at {}",
        column.header(false),
        widths.get(&column).copied().unwrap_or_default()
    );
    match crate::config::update(|file| file.ui.column_widths = widths.clone()) {
        Ok(_) => {
            remember_column_widths(app, widths);
            app.notify(what);
        }
        Err(err) => app.notify(format!("{what} for now, but could not save it: {err:#}")),
    }
}

/// Keep the running config in step with what was just written to the file.
fn remember_column_widths(app: &mut App, widths: BTreeMap<Column, usize>) {
    let mut cfg = (*app.cfg).clone();
    cfg.ui.column_widths = widths;
    app.cfg = Arc::new(cfg);
}

/// Keep [`App::mods`] in step with what's actually held down.
///
/// A modifier key reports as its own press and release; anything else carries
/// the modifiers that were down when it was typed. Both are used: the first
/// is what makes holding shift alone change the footer, the second keeps the
/// state honest if a press is somehow missed.
///
/// Does nothing at all unless the terminal reports modifier keys, since
/// otherwise the only sighting of shift is the `O` you just typed, and the
/// footer would sit there claiming shift was held long after it wasn't.
fn track_modifiers(app: &mut App, key: &KeyEvent) {
    if !app.modifier_events {
        return;
    }
    match key.code {
        KeyCode::Modifier(which) => {
            let flag = match which {
                ModifierKeyCode::LeftShift | ModifierKeyCode::RightShift => KeyModifiers::SHIFT,
                ModifierKeyCode::LeftControl | ModifierKeyCode::RightControl => {
                    KeyModifiers::CONTROL
                }
                ModifierKeyCode::LeftAlt | ModifierKeyCode::RightAlt => KeyModifiers::ALT,
                ModifierKeyCode::LeftSuper | ModifierKeyCode::RightSuper => KeyModifiers::SUPER,
                _ => return,
            };
            match key.kind {
                KeyEventKind::Press | KeyEventKind::Repeat => app.mods.insert(flag),
                KeyEventKind::Release => app.mods.remove(flag),
            }
        }
        // A released key reports the modifiers that were down for the press,
        // which is history by the time it arrives.
        _ if key.kind == KeyEventKind::Release => {}
        _ => app.mods = key.modifiers,
    }
}

/// Fold a held shift into the character itself, so `O` means `O`.
///
/// Under the kitty protocol a shifted letter can arrive as the unshifted
/// codepoint with a shift flag beside it, which no `KeyCode::Char('O')` arm
/// would ever match. Every binding in here is written as the character you
/// actually type, so this puts the event back into that shape rather than
/// making each arm ask about modifiers.
fn normalise_shift(mut key: KeyEvent) -> KeyEvent {
    if key.modifiers.contains(KeyModifiers::SHIFT) {
        if let KeyCode::Char(c) = key.code {
            if let Some(upper) = c.to_uppercase().next() {
                if upper != c {
                    key.code = KeyCode::Char(upper);
                }
            }
        }
    }
    key
}

fn handle_key(app: &mut App, key: KeyEvent, tx: &mpsc::UnboundedSender<Input>) {
    let key = normalise_shift(key);
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        match key.code {
            KeyCode::Char('c') => {
                app.should_quit = true;
                return;
            }
            KeyCode::Char('r') => {
                start_sweep(app, tx, Tier::Full);
                app.notify("Rescanning");
                return;
            }
            // Beside ctrl-r because they're the pair: one re-reads every repo
            // on disk, the other re-checks every repo against its remote.
            KeyCode::Char('f') => {
                fetch_fleet(app, tx);
                return;
            }
            // The third of the o-family: `o` Finder, `O` editor, `ctrl-o`
            // terminal. `T` still does the same thing.
            KeyCode::Char('o') => {
                open_terminal(app);
                return;
            }
            // In the history view the diff is what's long enough to page.
            KeyCode::Char('d') | KeyCode::Char('u') if app.mode == Mode::History => {
                history::half_page(app, key.code == KeyCode::Char('d'));
                return;
            }
            KeyCode::Char('d') => {
                let page = app.rows_on_screen as isize / 2;
                app.move_selection(page);
                return;
            }
            KeyCode::Char('u') => {
                let page = app.rows_on_screen as isize / 2;
                app.move_selection(-page);
                return;
            }
            _ => {}
        }
    }

    // Handing off to other tools works the same from the table, the detail
    // view and history, on whatever keys `[keys]` gives it. By default `o` is
    // the one you reach for most, so it's the file manager; the editor is a
    // shift away.
    if matches!(app.mode, Mode::Normal | Mode::Detail | Mode::History) {
        if let Some(action) = app.keys.action(key.code) {
            match action {
                // In history the thing worth copying is the commit.
                HandOff::Copy if app.mode == Mode::History => history::copy_hash(app),
                _ => hand_off(app, action),
            }
            return;
        }
    }

    match app.mode {
        Mode::Search => handle_search_key(app, key),
        Mode::Help => match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('?') => {
                app.mode = Mode::Normal;
                app.detail_scroll = 0;
            }
            KeyCode::Char('j') | KeyCode::Down => app.scroll_overlay(1),
            KeyCode::Char('k') | KeyCode::Up => app.scroll_overlay(-1),
            _ => {}
        },
        Mode::Columns => match key.code {
            // Closing is what commits the change: the table has been redrawing
            // live the whole time, so this is a confirmation, not an apply.
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter | KeyCode::Char('C') => {
                app.save_columns();
                app.mode = Mode::Normal;
            }
            KeyCode::Char('j') | KeyCode::Down => app.move_column_cursor(1),
            KeyCode::Char('k') | KeyCode::Up => app.move_column_cursor(-1),
            KeyCode::Char(' ') => {
                if app.toggle_selected_column() {
                    // Persisted straight away rather than at esc: this changed
                    // more than the table, and the sweep below is about to act
                    // on it.
                    app.save_columns();
                    start_sweep(app, tx, Tier::Refs);
                    app.notify("Visibility checking on. Asking gh now.");
                }
            }
            KeyCode::Char('J') => app.move_selected_column(1),
            KeyCode::Char('K') => app.move_selected_column(-1),
            KeyCode::Char('a') => app.reset_columns(),
            _ => {}
        },
        Mode::Detail => match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => {
                app.mode = Mode::Normal;
                app.detail_scroll = 0;
            }
            KeyCode::Char('j') | KeyCode::Down => app.scroll_overlay(1),
            KeyCode::Char('k') | KeyCode::Up => app.scroll_overlay(-1),
            KeyCode::PageDown => app.detail_scroll = app.detail_scroll.saturating_add(10),
            KeyCode::PageUp => app.detail_scroll = app.detail_scroll.saturating_sub(10),
            KeyCode::Char(' ') => {
                app.detail_scroll = 0;
                history::open(app, tx);
            }
            _ => {}
        },
        Mode::History => history::handle_key(app, key, tx),
        Mode::Normal => handle_normal_key(app, key, tx),
    }
}

fn handle_search_key(app: &mut App, key: KeyEvent) {
    match key.code {
        KeyCode::Esc => {
            app.search_input.clear();
            app.query.search.clear();
            app.mode = Mode::Normal;
            app.recompute();
        }
        KeyCode::Enter => app.mode = Mode::Normal,
        KeyCode::Backspace => {
            app.search_input.pop();
            app.query.search = app.search_input.clone();
            app.recompute();
        }
        KeyCode::Char(c) => {
            app.search_input.push(c);
            app.query.search = app.search_input.clone();
            app.recompute();
        }
        _ => {}
    }
}

fn handle_normal_key(app: &mut App, key: KeyEvent, tx: &mpsc::UnboundedSender<Input>) {
    match key.code {
        KeyCode::Char('q') | KeyCode::Esc => app.should_quit = true,
        KeyCode::Char('C') => {
            app.column_cursor = 0;
            app.mode = Mode::Columns;
        }
        KeyCode::Char('?') => {
            app.mode = Mode::Help;
            app.detail_scroll = 0;
        }
        KeyCode::Enter => {
            if app.current().is_some() {
                app.mode = Mode::Detail;
                app.detail_scroll = 0;
            }
        }
        // Quick Look's key: a look at what's been happening, and the same key
        // again to put it away.
        KeyCode::Char(' ') => history::open(app, tx),

        KeyCode::Char('j') | KeyCode::Down => app.move_selection(1),
        KeyCode::Char('k') | KeyCode::Up => app.move_selection(-1),
        KeyCode::PageDown => app.move_selection(app.rows_on_screen as isize),
        KeyCode::PageUp => app.move_selection(-(app.rows_on_screen as isize)),
        KeyCode::Home => app.move_selection(-(app.visible.len() as isize)),
        KeyCode::End => app.move_selection(app.visible.len() as isize),

        // Filter toggles.
        KeyCode::Char('d') => toggle(app, Filter::Dirty),
        KeyCode::Char('u') => toggle(app, Filter::Unpushed),
        KeyCode::Char('r') => toggle(app, Filter::NeedsRelease),
        KeyCode::Char('N') => toggle(app, Filter::Unreleased),
        KeyCode::Char('H') => toggle(app, Filter::Held),
        KeyCode::Char('h') => toggle_hold(app),
        KeyCode::Char('b') => toggle(app, Filter::Behind),
        KeyCode::Char('c') => toggle(app, Filter::Conflicted),
        KeyCode::Char('i') => toggle(app, Filter::InProgress),
        KeyCode::Char('x') => toggle(app, Filter::Detached),
        KeyCode::Char('e') => toggle(app, Filter::Error),
        KeyCode::Char('n') => toggle(app, Filter::Clean),
        KeyCode::Char('a') => {
            app.query.filters.clear();
            app.query.group = None;
            app.query.since = None;
            app.query.search.clear();
            app.search_input.clear();
            app.notify("Cleared all filters");
            app.recompute();
        }
        KeyCode::Char('&') => {
            app.query.match_mode = app.query.match_mode.toggled();
            app.notify(match app.query.match_mode {
                MatchMode::Any => "Matching any active filter",
                MatchMode::All => "Matching all active filters",
            });
            app.recompute();
        }

        KeyCode::Char('s') => {
            app.query.sort = app.query.sort.next(app.cfg.visibility.enabled);
            app.notify(format!("Sorted by {}", app.query.sort.label()));
            app.recompute();
        }
        KeyCode::Char('S') => {
            app.query.reverse = !app.query.reverse;
            app.recompute();
        }
        KeyCode::Char('[') => app.cycle_group(false),
        KeyCode::Char(']') => app.cycle_group(true),
        KeyCode::Char(c @ '0'..='4') => app.set_since_preset(c),
        KeyCode::Char('/') => {
            app.mode = Mode::Search;
            app.search_input = app.query.search.clone();
        }

        // The other hand-offs are on `[keys]` and run before this match.
        KeyCode::Char('w') => open_remote(app),
        KeyCode::Char('R') => {
            start_sweep(app, tx, Tier::Full);
            app.notify("Rescanning");
        }
        KeyCode::Char('f') => fetch_selected(app, tx),
        KeyCode::Char('F') => fetch_visible(app, tx),
        _ => {}
    }
}

fn is_jj_repo(cfg: &Config, repo: &RepoStatus) -> bool {
    repo.vcs.is_jj() || (cfg.jj.enabled && repo.root.join(".jj").exists())
}

/// Plan for a bulk fetch (`F`, `ctrl-f`, `AutoFetch`): deduplicated roots to
/// fetch plus the number of unique jj repos skipped due to `fetch_fleet = false`.
#[derive(Debug, PartialEq, Eq)]
struct BulkFetchPlan {
    roots: Vec<PathBuf>,
    skipped_jj: usize,
}

fn jj_repo_id_for(repo: &RepoStatus) -> PathBuf {
    repo.refs
        .as_ref()
        .and_then(|r| r.jj.as_ref())
        .map(|j| j.repo_id.clone())
        .or_else(|| crate::jj::resolve_repo_dir(&repo.root).ok())
        .unwrap_or_else(|| repo.root.clone())
}

fn collect_bulk_fetch_targets(app: &App, indices: impl Iterator<Item = usize>) -> BulkFetchPlan {
    let mut roots = Vec::new();
    let mut seen_jj_repos = std::collections::HashSet::new();
    let mut skipped_jj = 0usize;

    for idx in indices {
        let r = &app.repos[idx];
        let has_remote = r
            .refs
            .as_ref()
            .and_then(|refs| refs.remote_url.as_ref())
            .is_some();
        if !has_remote {
            continue;
        }
        if is_jj_repo(&app.cfg, r) {
            let repo_id = jj_repo_id_for(r);
            if !seen_jj_repos.insert(repo_id) {
                continue;
            }
            if app.cfg.jj.fetch_fleet {
                roots.push(r.root.clone());
            } else {
                skipped_jj += 1;
            }
        } else {
            roots.push(r.root.clone());
        }
    }

    BulkFetchPlan { roots, skipped_jj }
}

/// Fetch one repo, then re-probe it so the behind count updates.
fn fetch_selected(app: &mut App, tx: &mpsc::UnboundedSender<Input>) {
    let Some(repo) = app.current() else { return };
    if repo
        .refs
        .as_ref()
        .and_then(|r| r.remote_url.as_ref())
        .is_none()
    {
        app.notify("That repo has no remote to fetch from");
        return;
    }
    let root = repo.root.clone();
    let slug = repo.slug();
    let is_jj = is_jj_repo(&app.cfg, repo);
    app.notify(format!("Fetching {slug}"));
    if is_jj {
        spawn_fetch_jj_single(app, tx, root, slug);
    } else {
        spawn_fetch(app, tx, vec![root]);
    }
}

/// Fetch everything currently on screen. Bounded by the configured concurrency,
/// because this is the one operation here that touches the network.
fn fetch_visible(app: &mut App, tx: &mpsc::UnboundedSender<Input>) {
    let plan = collect_bulk_fetch_targets(app, app.visible.iter().copied());

    if plan.roots.is_empty() {
        if plan.skipped_jj > 0 {
            app.notify(format!(
                "Skipped {} jj repo{} (set [jj] fetch_fleet = true to include)",
                plan.skipped_jj,
                if plan.skipped_jj == 1 { "" } else { "s" }
            ));
        } else {
            app.notify("Nothing on screen has a remote");
        }
        return;
    }
    if plan.skipped_jj > 0 {
        app.notify(format!(
            "Fetching {} repos (skipped {} jj)",
            plan.roots.len(),
            plan.skipped_jj
        ));
    } else {
        app.notify(format!("Fetching {} repos", plan.roots.len()));
    }
    spawn_fetch(app, tx, plan.roots);
}

/// Fetch every repo in the fleet, filters and scrolling irrelevant.
///
/// `F` fetches what's on screen, which is the right default -- it's bounded by
/// what you're looking at. But the repos worth knowing about are exactly the
/// ones you aren't looking at: a repo you haven't filtered to, haven't
/// scrolled to, and haven't thought about is where an unnoticed upstream
/// change sits. This is the one that checks those.
fn fetch_fleet(app: &mut App, tx: &mpsc::UnboundedSender<Input>) {
    let plan = collect_bulk_fetch_targets(app, 0..app.repos.len());
    if plan.roots.is_empty() {
        if plan.skipped_jj > 0 {
            app.notify(format!(
                "Skipped {} jj repo{} (set [jj] fetch_fleet = true to include)",
                plan.skipped_jj,
                if plan.skipped_jj == 1 { "" } else { "s" }
            ));
        } else {
            app.notify("Nothing in the fleet has a remote");
        }
        return;
    }
    if plan.skipped_jj > 0 {
        app.notify(format!(
            "Fetching {} repos (skipped {} jj; set [jj] fetch_fleet = true to include)",
            plan.roots.len(),
            plan.skipped_jj
        ));
    } else {
        app.notify(format!(
            "Fetching all {} repos with a remote, rows update as they land",
            plan.roots.len()
        ));
    }
    spawn_fetch(app, tx, plan.roots);
}

/// Every repo with a remote, `app.visible` deliberately not consulted.
#[cfg(test)]
fn fleet_roots(app: &App) -> Vec<PathBuf> {
    collect_bulk_fetch_targets(app, 0..app.repos.len()).roots
}

fn collect_jj_siblings(app: &App, root: &std::path::Path) -> Vec<RepoStatus> {
    let target_repo_id = app
        .by_root
        .get(root)
        .map(|&i| jj_repo_id_for(&app.repos[i]))
        .or_else(|| crate::jj::resolve_repo_dir(root).ok());
    if let Some(repo_id) = target_repo_id {
        let siblings: Vec<RepoStatus> = app
            .repos
            .iter()
            .filter(|r| {
                r.refs
                    .as_ref()
                    .and_then(|refs| refs.jj.as_ref())
                    .is_some_and(|j| j.repo_id == repo_id)
            })
            .cloned()
            .collect();
        if !siblings.is_empty() {
            return siblings;
        }
    }
    app.by_root
        .get(root)
        .map(|&i| vec![app.repos[i].clone()])
        .unwrap_or_default()
}

async fn reprobe_jj_siblings(
    cfg: &Arc<Config>,
    tx: &mpsc::UnboundedSender<Input>,
    representative: &std::path::Path,
    siblings: Vec<RepoStatus>,
    force_work: bool,
) {
    let shared = crate::jj::probe_shared_repo(representative, cfg)
        .await
        .map_err(|e| format!("{e:#}"));
    let unlimited = tokio::sync::Semaphore::new(1);
    for previous in siblings {
        let mut status = RepoStatus::new(
            previous.root.clone(),
            previous.group.clone(),
            previous.name.clone(),
        );
        status.vcs = crate::model::VcsKind::Jj;
        status.hold = previous.hold.clone();
        if probe::fill_refs_with_shared(&mut status, cfg, Some(&previous), Some(&shared)).await {
            probe::fill_work(
                &mut status,
                cfg,
                Some(&previous),
                Tier::Full,
                force_work,
                &unlimited,
            )
            .await;
            probe::fill_visibility(&mut status, cfg, Some(&previous), &unlimited).await;
            let _ = tx.send(Input::Probe(probe::Event::Work(Box::new(status))));
        } else {
            probe::fill_visibility(&mut status, cfg, Some(&previous), &unlimited).await;
            let _ = tx.send(Input::Probe(probe::Event::Refs(Box::new(status))));
        }
    }
}

fn spawn_fetch_jj_single(
    app: &App,
    tx: &mpsc::UnboundedSender<Input>,
    root: PathBuf,
    slug: String,
) {
    let cfg = app.cfg.clone();
    let tx = tx.clone();
    let siblings = collect_jj_siblings(app, &root);
    let timeout = cfg.remote_timeout();
    tokio::spawn(async move {
        match crate::jj::fetch(&root, timeout).await {
            Ok(summary) => {
                let _ = tx.send(Input::Notify(summary.format_note(&slug)));
                reprobe_jj_siblings(&cfg, &tx, &root, siblings, summary.working_copy_updated).await;
            }
            Err(err) => {
                tracing::debug!(repo = %root.display(), error = %format!("{err:#}"), "jj fetch failed");
                let _ = tx.send(Input::Notify(format!("Fetch failed for {slug}: {err:#}")));
            }
        }
    });
}

fn spawn_fetch(app: &App, tx: &mpsc::UnboundedSender<Input>, roots: Vec<PathBuf>) {
    let cfg = app.cfg.clone();
    let tx = tx.clone();

    let mut git_targets: Vec<RepoStatus> = Vec::new();
    let mut jj_targets: Vec<(PathBuf, Vec<RepoStatus>)> = Vec::new();
    let mut seen_jj_repos = std::collections::HashSet::new();

    for root in roots {
        let Some(&i) = app.by_root.get(&root) else {
            continue;
        };
        let repo = &app.repos[i];
        if is_jj_repo(&cfg, repo) {
            let repo_id = jj_repo_id_for(repo);
            if seen_jj_repos.insert(repo_id) {
                let siblings = collect_jj_siblings(app, &root);
                jj_targets.push((root, siblings));
            }
        } else {
            git_targets.push(repo.clone());
        }
    }

    tokio::spawn(async move {
        let timeout = cfg.remote_timeout();
        let limit = Arc::new(tokio::sync::Semaphore::new(cfg.remote.concurrency.max(1)));
        let mut set = tokio::task::JoinSet::new();

        for previous in git_targets {
            let cfg = cfg.clone();
            let tx = tx.clone();
            let limit = limit.clone();
            set.spawn(async move {
                let _permit = limit.acquire().await;
                let root = previous.root.clone();
                if let Err(err) = git::fetch(&root, timeout).await {
                    tracing::debug!(repo = %root.display(), error = %format!("{err:#}"), "fetch failed");
                }
                let d = crate::discover::Discovered {
                    root: root.clone(),
                    group: previous.group.clone(),
                    name: previous.name.clone(),
                    vcs: previous.vcs,
                };
                let mut status =
                    probe::probe_one(&d, &cfg, Some(&previous), Tier::Refs, false).await;
                status.hold = previous.hold;
                let _ = tx.send(Input::Probe(probe::Event::Refs(Box::new(status))));
            });
        }

        for (root, siblings) in jj_targets {
            let cfg = cfg.clone();
            let tx = tx.clone();
            let limit = limit.clone();
            set.spawn(async move {
                let _permit = limit.acquire().await;
                let force_work = match crate::jj::fetch(&root, timeout).await {
                    Ok(summary) => summary.working_copy_updated,
                    Err(err) => {
                        tracing::debug!(repo = %root.display(), error = %format!("{err:#}"), "jj fetch failed");
                        false
                    }
                };
                reprobe_jj_siblings(&cfg, &tx, &root, siblings, force_work).await;
            });
        }

        while set.join_next().await.is_some() {}
    });
}

/// What pressing `h` on a repo should do. Split out from the keypress itself
/// so the decision can be tested without a holds file to write.
#[derive(Debug, PartialEq, Eq)]
enum HoldAction {
    /// Lift the hold covering what's checked out.
    Lift,
    /// Place one at the commit that's checked out.
    Place(Box<hold::Hold>),
    /// Nothing worth doing, and what to say about it.
    Refuse(String),
}

fn hold_action(repo: &RepoStatus, now: i64) -> HoldAction {
    // A hold whose commit has already been left behind is spent, so `h` there
    // places a fresh one at the new HEAD rather than clearing the old one --
    // which is what someone pressing it on a row that reads "needs release"
    // is asking for.
    if repo.hold_active() {
        return HoldAction::Lift;
    }
    if repo.release_state_raw() == crate::model::ReleaseState::Released {
        return HoldAction::Refuse(format!(
            "{} is released, with nothing past its tag",
            repo.slug()
        ));
    }
    let Some(sha) = repo.hold_pin_sha() else {
        return HoldAction::Refuse(format!("{} hasn't been probed yet", repo.slug()));
    };
    HoldAction::Place(Box::new(hold::Hold {
        sha: sha.to_string(),
        branch: repo
            .refs
            .as_ref()
            .and_then(|r| r.head.branch().map(|b| b.to_string())),
        tag: repo.refs.as_ref().and_then(|r| {
            r.described_tag
                .as_ref()
                .or(r.newest_tag.as_ref())
                .map(|t| t.name.clone())
        }),
        at: now,
        note: None,
    }))
}

/// Hold the selected repo out of "needs release", or lift the hold it's
/// under.
///
/// The hold is pinned to the commit that's checked out right now, which is
/// what makes this safe to press freely: it says "not this, not today", not
/// "never tell me about this repo again".
fn toggle_hold(app: &mut App) {
    let Some(repo) = app.current() else { return };
    let root = repo.root.clone();
    let slug = repo.slug();
    let since = repo.commits_since_tag();

    match hold_action(repo, git::now_unix()) {
        HoldAction::Refuse(why) => app.notify(why),
        HoldAction::Lift => {
            let previous = app.holds.remove(&root);
            if let Err(err) = hold::save(&app.holds) {
                if let Some(previous) = previous {
                    app.holds.set(&root, previous);
                }
                app.notify(format!("Could not write the holds file: {err:#}"));
                return;
            }
            stamp_hold(app, &root);
            app.notify(format!("Lifted the hold on {slug}"));
            app.recompute();
        }
        HoldAction::Place(held) => {
            let at = match &held.tag {
                Some(tag) => format!("{tag} +{since}"),
                None => held.sha.clone(),
            };
            let sha = held.sha.clone();
            app.holds.set(&root, *held);
            if let Err(err) = hold::save(&app.holds) {
                app.holds.remove(&root);
                app.notify(format!("Could not write the holds file: {err:#}"));
                return;
            }
            stamp_hold(app, &root);
            app.notify(format!(
                "Holding {slug} at {at} ({sha}) — the next commit lifts it"
            ));
            app.recompute();
        }
    }
}

/// Put the current hold, or the absence of one, back on a row after the file
/// has been written.
fn stamp_hold(app: &mut App, root: &std::path::Path) {
    let hold = app.holds.get(root).cloned();
    if let Some(&idx) = app.by_root.get(root) {
        app.repos[idx].hold = hold;
    }
}

fn toggle(app: &mut App, filter: Filter) {
    app.query.toggle(filter);
    let on = app.query.has(filter);
    app.notify(format!(
        "{} {}",
        if on { "Showing" } else { "No longer filtering" },
        filter.label()
    ));
    app.recompute();
}

// ---------------------------------------------------------------------------
// Handing off to other tools
// ---------------------------------------------------------------------------

fn spawn_command(app: &mut App, template: &[String], path: &std::path::Path, what: &str) {
    if template.is_empty() {
        app.notify(format!("No {what} command is configured"));
        return;
    }
    let args: Vec<String> = template
        .iter()
        .map(|a| a.replace("{path}", &path.to_string_lossy()))
        .collect();
    match std::process::Command::new(&args[0])
        .args(&args[1..])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(_) => app.notify(format!("Opened in {what}")),
        Err(err) => app.notify(format!("Could not run {}: {err}", args[0])),
    }
}

/// The repo a hand-off acts on: the one the history view is showing while
/// it's open, which a sweep can re-sort out from under the table's cursor,
/// and otherwise the table's selection.
fn handoff_repo(app: &App) -> Option<&RepoStatus> {
    match &app.history {
        Some(view) => app.by_root.get(&view.root).map(|&i| &app.repos[i]),
        None => app.current(),
    }
}

fn hand_off(app: &mut App, action: HandOff) {
    match action {
        HandOff::Editor => open_editor(app),
        HandOff::GitClient => open_git_client(app),
        HandOff::FileManager => open_file_manager(app),
        HandOff::Terminal => open_terminal(app),
        HandOff::Copy => copy_path(app),
    }
}

fn open_editor(app: &mut App) {
    let Some(path) = handoff_repo(app).map(|r| r.root.clone()) else {
        return;
    };
    let template = app.cfg.ui.editor_command.clone();
    spawn_command(app, &template, &path, "editor");
}

fn resolve_client_command<'a>(
    cfg: &'a Config,
    repo: &RepoStatus,
) -> Result<(&'a [String], &'static str), &'static str> {
    if repo.vcs.is_jj() {
        if let Some(cmd) = cfg.ui.jj_client_command.as_deref() {
            return Ok((cmd, "jj client"));
        }
        if repo.is_colocated_jj() {
            return Ok((cfg.ui.git_client_command.as_slice(), "git client"));
        }
        return Err("No jj client configured for non-colocated repos (set [ui] jj_client_command)");
    }
    Ok((cfg.ui.git_client_command.as_slice(), "git client"))
}

fn open_git_client(app: &mut App) {
    let Some(repo) = handoff_repo(app) else {
        return;
    };
    let (template, what) = match resolve_client_command(&app.cfg, repo) {
        Ok((cmd, label)) => (cmd.to_vec(), label),
        Err(msg) => {
            app.notify(msg);
            return;
        }
    };
    let path = repo.root.clone();
    spawn_command(app, &template, &path, what);
}

fn open_terminal(app: &mut App) {
    let Some(path) = handoff_repo(app).map(|r| r.root.clone()) else {
        return;
    };
    let template = app.cfg.ui.terminal_command.clone();
    spawn_command(app, &template, &path, "terminal");
}

fn open_file_manager(app: &mut App) {
    let Some(path) = handoff_repo(app).map(|r| r.root.clone()) else {
        return;
    };
    let template = app.cfg.ui.file_manager_command.clone();
    spawn_command(app, &template, &path, "Finder");
}

/// Open the repo's remote in a browser, converting an SSH remote to its https
/// equivalent first.
fn open_remote(app: &mut App) {
    let Some(url) = handoff_repo(app)
        .and_then(|r| r.refs.as_ref())
        .and_then(|refs| refs.remote_url.clone())
    else {
        app.notify("That repo has no remote");
        return;
    };
    let web = web_url(&url);
    match std::process::Command::new("open").arg(&web).spawn() {
        Ok(_) => app.notify(format!("Opened {web}")),
        Err(err) => app.notify(format!("Could not open {web}: {err}")),
    }
}

/// Turn a git remote into something a browser can open.
pub fn web_url(remote: &str) -> String {
    let trimmed = remote.trim().trim_end_matches(".git");
    if let Some(rest) = trimmed.strip_prefix("git@") {
        if let Some((host, path)) = rest.split_once(':') {
            return format!("https://{host}/{path}");
        }
    }
    if let Some(rest) = trimmed.strip_prefix("ssh://git@") {
        return format!("https://{rest}");
    }
    trimmed.to_string()
}

fn copy_path(app: &mut App) {
    let Some(path) = handoff_repo(app).map(|r| r.root.clone()) else {
        return;
    };
    let text = path.to_string_lossy().to_string();
    copy_text(app, &text);
}

fn copy_text(app: &mut App, text: &str) {
    app.notify(clipboard::copy(text));
}

// ---------------------------------------------------------------------------
// Terminal lifecycle and headless rendering
// ---------------------------------------------------------------------------

/// Returns the terminal, and whether it reports modifier keys on their own.
fn setup_terminal() -> Result<(Terminal<CrosstermBackend<Stdout>>, bool)> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;

    // Standalone modifier keys are only reported under the kitty keyboard
    // protocol, and only with `REPORT_ALL_KEYS_AS_ESCAPE_CODES` -- the spec is
    // explicit that a bare shift is invisible without it. Both flags together,
    // or neither: asking for event types alone would buy nothing.
    //
    // Terminals that don't support it are left exactly as they were. This is
    // the whole reason the footer's live hints are a nicety rather than the
    // only way to learn a key: `?` lists everything, whatever you're running.
    let modifier_events = crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false);
    if modifier_events {
        let _ = execute!(
            stdout,
            PushKeyboardEnhancementFlags(
                KeyboardEnhancementFlags::REPORT_EVENT_TYPES
                    | KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES
                    // Without this, a shifted key arrives as its *unshifted*
                    // codepoint plus a shift flag -- `shift+o` as `o`, not
                    // `O` -- and every uppercase binding here would stop
                    // working the moment the protocol was on. See
                    // [`normalise_shift`], which covers it even if a terminal
                    // accepts the flag and then doesn't honour it.
                    | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS
            )
        );
    }
    Ok((
        Terminal::new(CrosstermBackend::new(stdout))?,
        modifier_events,
    ))
}

fn restore_terminal(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    modifier_events: bool,
) -> Result<()> {
    disable_raw_mode()?;
    // Popped before leaving the alternate screen, so the flags don't outlive
    // the dashboard and leave the shell that follows reading keys differently.
    if modifier_events {
        let _ = execute!(terminal.backend_mut(), PopKeyboardEnhancementFlags);
    }
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )?;
    terminal.show_cursor()?;
    Ok(())
}

/// Render one frame to plain text. Lets layout be checked without a terminal,
/// which is the only practical way to review a TUI from a script.
pub async fn snapshot(width: u16, height: u16, view: &str, roots: Vec<String>) -> Result<String> {
    let (cfg, _) = crate::config::load_or_default(&roots);
    let cfg = Arc::new(cfg);
    let mut app = App::new(cfg.clone());

    // Cold-start states are rendered without probing, so the "first scan"
    // placeholder can be checked the same way every other view is.
    if view == "scanning" {
        app.repos.clear();
        app.reindex();
        app.sweeping = true;
        app.progress = (0, 0);
        app.rows_on_screen = height.saturating_sub(6) as usize;
        app.recompute();
        return render_once(&app, width, height);
    }
    if view == "scanning-partial" {
        app.sweeping = true;
        app.progress = (137, 558);
    }

    if app.repos.is_empty() {
        // Nothing cached, so probe enough to render something real.
        let fleet = probe::sweep(cfg, Tier::Full, probe::Fetch::Skip, None).await?;
        app.repos = fleet.repos;
        app.timings = fleet.timings;
        app.reindex();
    }
    app.rows_on_screen = height.saturating_sub(6) as usize;
    app.recompute();

    match view {
        // The footer changes with what's held down, and holding a key is the
        // one thing a snapshot can't do on its own.
        "shift" => app.mods = KeyModifiers::SHIFT,
        "ctrl" => app.mods = KeyModifiers::CONTROL,
        "help" => app.mode = Mode::Help,
        "detail" => app.mode = Mode::Detail,
        "columns" => app.mode = Mode::Columns,
        // `history`, or `history:<name>` to open it on a particular repo.
        // `+wrap` turns wrapping on without touching the config.
        v if v.starts_with("history") => {
            app.area = Rect::new(0, 0, width, height);
            let wrap = v.contains("+wrap");
            if let Some((_, name)) = v.split_once(':') {
                if let Some(pos) = app.visible.iter().position(|i| app.repos[*i].name == name) {
                    app.selected = pos;
                }
            }
            history::open_now(&mut app, wrap).await;
        }
        "search" => {
            app.mode = Mode::Search;
            app.search_input = "grav-plugin".into();
            app.query.search = app.search_input.clone();
            app.recompute();
        }
        "filtered" => {
            app.query.filters = vec![Filter::Dirty, Filter::Unpushed];
            let _ = app.query.set_since("1w");
            app.recompute();
        }
        _ => {}
    }

    render_once(&app, width, height)
}

fn render_once(app: &App, width: u16, height: u16) -> Result<String> {
    let backend = ratatui::backend::TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend)?;
    terminal.draw(|f| {
        ui::render(f, app);
    })?;

    let buffer = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..height {
        let mut line = String::new();
        for x in 0..width {
            if let Some(cell) = buffer.cell((x, y)) {
                line.push_str(cell.symbol());
            }
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app_with(rows: usize) -> App {
        let mut app = App::new(Arc::new(Config::default()));
        app.repos = (0..rows)
            .map(|i| {
                RepoStatus::new(
                    PathBuf::from(format!("/p/g/r{i}")),
                    "g".into(),
                    format!("r{i}"),
                )
            })
            .collect();
        app.reindex();
        app.query.filters.clear();
        app.recompute();
        app.visible = (0..rows).collect();
        app
    }

    fn picker_app() -> App {
        let mut app = app_with(1);
        app.columns = Column::defaults(false);
        app.column_cursor = 0;
        app
    }

    // Holding shift should say what shift does. The terminal that can't
    // report a bare modifier keeps `mods` empty and gets the plain row, which
    // is the same row it always had.
    #[test]
    fn the_footer_follows_the_modifier_being_held() {
        let mut app = app_with(1);
        let plain = crate::tui::ui::key_hints(&app);
        assert!(plain.iter().any(|(k, what)| k == "o" && *what == "finder"));

        app.mods = KeyModifiers::SHIFT;
        let shifted = crate::tui::ui::key_hints(&app);
        assert!(shifted
            .iter()
            .any(|(k, what)| k == "O" && *what == "editor"));

        app.mods = KeyModifiers::CONTROL;
        let ctrl = crate::tui::ui::key_hints(&app);
        assert!(ctrl
            .iter()
            .any(|(k, what)| k == "^o" && *what == "terminal"));

        // Both down is a chord in progress; ctrl's bindings are the same in
        // every mode, so showing them is never wrong.
        app.mods = KeyModifiers::SHIFT | KeyModifiers::CONTROL;
        assert_eq!(crate::tui::ui::key_hints(&app), ctrl);
    }

    // A moved key has to move in the footer too, onto the plain row or the
    // shift row by whether it's a capital, or the footer teaches the wrong key.
    #[test]
    fn the_footer_shows_the_keys_from_the_keys_table() {
        let mut cfg = Config::default();
        cfg.keys.editor = "v".into();
        cfg.keys.file_manager = "Y".into();
        let mut app = App::new(Arc::new(cfg));
        assert_eq!(app.keys.editor, 'v');

        let plain = crate::tui::ui::key_hints(&app);
        assert!(plain.iter().any(|(k, what)| k == "v" && *what == "editor"));
        assert!(!plain.iter().any(|(k, _)| k == "o"));

        app.mods = KeyModifiers::SHIFT;
        let shifted = crate::tui::ui::key_hints(&app);
        assert!(shifted
            .iter()
            .any(|(k, what)| k == "Y" && *what == "finder"));
        assert!(!shifted.iter().any(|(_, what)| *what == "editor"));
    }

    // A bad table is reported and costs only the keys: the rest of the
    // config still applies.
    #[test]
    fn a_bad_keys_table_falls_back_to_the_default_keys_and_says_so() {
        let mut cfg = Config::default();
        cfg.keys.editor = "q".into();
        cfg.ui.default_sort = "name".into();
        let app = App::new(Arc::new(cfg));
        assert_eq!(app.keys, Keys::default());
        assert_eq!(app.query.sort, Sort::Name);
        let message = app.active_message().unwrap_or_default();
        assert!(
            message.contains("[keys]") && message.contains("editor"),
            "{message}"
        );
    }

    // A terminal that reports the unshifted codepoint with a shift flag would
    // otherwise miss every uppercase binding in the dashboard.
    #[test]
    fn a_shifted_letter_is_the_letter_you_typed() {
        let shifted = normalise_shift(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::SHIFT));
        assert_eq!(shifted.code, KeyCode::Char('O'));

        // Terminals that send the shifted key directly are already right.
        let already = normalise_shift(KeyEvent::new(KeyCode::Char('O'), KeyModifiers::SHIFT));
        assert_eq!(already.code, KeyCode::Char('O'));

        // Nothing else is touched: ctrl-f is not ctrl-F.
        let ctrl = normalise_shift(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL));
        assert_eq!(ctrl.code, KeyCode::Char('f'));
    }

    // Without the keyboard protocol the only sighting of shift is the `O` you
    // just typed, and a latched footer would claim it was still held.
    #[test]
    fn modifiers_are_not_tracked_when_the_terminal_cannot_report_them() {
        let mut app = app_with(1);
        app.modifier_events = false;
        track_modifiers(
            &mut app,
            &KeyEvent::new(KeyCode::Char('O'), KeyModifiers::SHIFT),
        );
        assert_eq!(app.mods, KeyModifiers::NONE);

        app.modifier_events = true;
        track_modifiers(
            &mut app,
            &KeyEvent::new(KeyCode::Char('O'), KeyModifiers::SHIFT),
        );
        assert_eq!(app.mods, KeyModifiers::SHIFT);

        // Letting go of shift itself clears it.
        let mut release = KeyEvent::new(
            KeyCode::Modifier(ModifierKeyCode::LeftShift),
            KeyModifiers::SHIFT,
        );
        release.kind = KeyEventKind::Release;
        track_modifiers(&mut app, &release);
        assert_eq!(app.mods, KeyModifiers::NONE);
    }

    /// The whole point of ctrl-f over `F`: the repo you can't see is exactly
    /// the one whose upstream changes you don't know about.
    #[test]
    fn the_fleet_fetch_ignores_what_is_filtered_or_scrolled_away() {
        let mut app = app_with(3);
        for (i, repo) in app.repos.iter_mut().enumerate() {
            let mut refs = crate::model::RefsInfo {
                head: crate::model::Head::Branch("main".into()),
                branches: Vec::new(),
                last_commit: None,
                stashes: 0,
                operation: None,
                newest_tag: None,
                described_tag: None,
                commits_since_tag: None,
                since_tag_subjects: Vec::new(),
                tags_orphaned: false,
                index_mtime: None,
                fetched_at: None,
                remote_url: Some(format!("git@github.com:owner/r{i}.git")),
                changelog: None,
                is_bare: false,
                is_shallow: false,
                worktree_of: None,
                jj: None,
            };
            // The last one has no remote, so there's nothing to fetch from.
            if i == 2 {
                refs.remote_url = None;
            }
            repo.refs = Some(refs);
        }
        // Only one row is on screen. `F` would fetch that one.
        app.visible = vec![0];

        let roots = fleet_roots(&app);
        assert_eq!(
            roots,
            vec![PathBuf::from("/p/g/r0"), PathBuf::from("/p/g/r1")]
        );
    }

    /// One repo a commit past its tag: the row `h` is for.
    fn releasable_repo() -> RepoStatus {
        let mut repo = RepoStatus::new(PathBuf::from("/p/g/r0"), "g".into(), "r0".into());
        let tag = crate::model::TagInfo {
            name: "1.0.3".into(),
            at: 500,
        };
        repo.refs = Some(crate::model::RefsInfo {
            head: crate::model::Head::Branch("develop".into()),
            branches: vec![crate::model::BranchInfo {
                name: "develop".into(),
                upstream: None,
                ahead: 0,
                behind: 0,
                gone: false,
                committed_at: 1_000,
                sha: "abc1234".into(),
                subject: "Update the changelog".into(),
            }],
            last_commit: None,
            stashes: 0,
            operation: None,
            newest_tag: Some(tag.clone()),
            described_tag: Some(tag),
            commits_since_tag: Some(1),
            since_tag_subjects: vec!["Update the changelog".into()],
            tags_orphaned: false,
            index_mtime: None,
            fetched_at: None,
            remote_url: None,
            changelog: None,
            is_bare: false,
            is_shallow: false,
            worktree_of: None,
            jj: None,
        });
        repo
    }

    /// `h` reads the row it's pressed on: it places a hold on work past a
    /// tag, lifts one that's still covering HEAD, and re-places rather than
    /// clears when the commit it covered has been left behind.
    #[test]
    fn the_hold_key_places_lifts_and_re_places() {
        let mut repo = releasable_repo();

        let placed = match hold_action(&repo, 2_000) {
            HoldAction::Place(held) => *held,
            other => panic!("expected a hold, got {other:?}"),
        };
        assert_eq!(placed.sha, "abc1234");
        assert_eq!(placed.tag.as_deref(), Some("1.0.3"));
        assert_eq!(placed.branch.as_deref(), Some("develop"));

        repo.hold = Some(placed);
        assert_eq!(hold_action(&repo, 2_000), HoldAction::Lift);

        // A commit lands. The hold is spent, so pressing h again holds the
        // new state rather than clearing the old one.
        repo.refs.as_mut().unwrap().branches[0].sha = "9999999".into();
        match hold_action(&repo, 3_000) {
            HoldAction::Place(held) => assert_eq!(held.sha, "9999999"),
            other => panic!("expected a fresh hold, got {other:?}"),
        }
    }

    // Holding a repo with nothing past its tag would pin a commit that is
    // already released: the first commit to make it releasable is the same
    // one that lifts the hold, so it could never suppress anything.
    #[test]
    fn the_hold_key_refuses_a_repo_with_nothing_past_its_tag() {
        let mut repo = releasable_repo();
        repo.refs.as_mut().unwrap().commits_since_tag = Some(0);
        assert!(matches!(hold_action(&repo, 2_000), HoldAction::Refuse(_)));
    }

    fn cursor_on(app: &App) -> Column {
        app.picker_rows()[app.column_cursor].0
    }

    /// The list is "on screen, in render order" then "not on screen", so the
    /// panel reads as the table does rather than as an alphabet.
    #[test]
    fn the_picker_lists_shown_columns_first_then_hidden_ones() {
        let app = picker_app();
        let rows = app.picker_rows();
        assert_eq!(rows.len(), Column::all().len(), "every column is listed");
        let shown: Vec<Column> = rows.iter().filter(|(_, on)| *on).map(|(c, _)| *c).collect();
        assert_eq!(shown, app.columns);
        // Both visibility forms, STASH and FETCHED sit in the hidden section
        // by default -- the four opt-in columns.
        let hidden: Vec<Column> = rows
            .iter()
            .filter(|(_, on)| !*on)
            .map(|(c, _)| *c)
            .collect();
        assert_eq!(
            hidden,
            vec![
                Column::Visibility,
                Column::VisibilityShort,
                Column::Stashes,
                Column::Fetched
            ]
        );
    }

    // Turning a column back on should put it where the defaults have it, not
    // on the far right -- otherwise enabling VISIBILITY lands it past AGE.
    #[test]
    fn a_column_turned_back_on_returns_to_its_canonical_place() {
        let mut app = picker_app();
        let at = app
            .picker_rows()
            .iter()
            .position(|(c, _)| *c == Column::Visibility)
            .unwrap();
        app.column_cursor = at;
        app.toggle_selected_column();
        assert_eq!(
            app.columns,
            Column::defaults(true),
            "enabling VISIBILITY should reproduce the enabled defaults exactly"
        );
    }

    /// The cursor tracks the column, not the row index, so a toggle doesn't
    /// leave it pointing at whatever slid into that slot.
    #[test]
    fn the_cursor_follows_the_column_it_was_on_across_a_toggle() {
        let mut app = picker_app();
        let at = app
            .picker_rows()
            .iter()
            .position(|(c, _)| *c == Column::Tag)
            .unwrap();
        app.column_cursor = at;
        app.toggle_selected_column();
        assert!(!app.columns.contains(&Column::Tag));
        assert_eq!(cursor_on(&app), Column::Tag, "cursor drifted off TAG");
        app.toggle_selected_column();
        assert!(app.columns.contains(&Column::Tag));
        assert_eq!(cursor_on(&app), Column::Tag);
    }

    // Asking for the column is asking for the values. Leaving checking off
    // would give a column that can only ever read "checking off".
    // The legend only earns its space when one of the visibility columns is
    // actually on screen, and it has to appear for either form.
    // A wheel reaches the end of a pane far faster than j/k, so an unclamped
    // scroll leaves you staring at blank space with no clue which way is back.
    #[test]
    fn an_overlay_scroll_stops_at_the_end_of_its_content() {
        let mut app = app_with(1);
        app.overlay_max_scroll = 4;
        app.scroll_overlay(100);
        assert_eq!(app.detail_scroll, 4);
        app.scroll_overlay(1);
        assert_eq!(app.detail_scroll, 4, "should not have gone past the end");
        app.scroll_overlay(-100);
        assert_eq!(app.detail_scroll, 0);
        app.scroll_overlay(-1);
        assert_eq!(app.detail_scroll, 0, "should not have gone above the top");
    }

    // A pane that fits needs no scrolling at all, and the wheel shouldn't
    // pretend otherwise.
    #[test]
    fn an_overlay_that_fits_does_not_scroll() {
        let mut app = app_with(1);
        app.overlay_max_scroll = 0;
        app.scroll_overlay(3);
        assert_eq!(app.detail_scroll, 0);
    }

    #[test]
    fn the_help_legend_follows_the_columns_on_screen() {
        let titles = |app: &App| -> Vec<&'static str> {
            ui::marker_legend(app).into_iter().map(|(t, _)| t).collect()
        };
        let mut app = picker_app();
        assert!(!titles(&app).contains(&"VISIBILITY"));
        for form in [Column::Visibility, Column::VisibilityShort] {
            app.columns = Column::defaults(false);
            app.columns.push(form);
            assert!(
                titles(&app).contains(&"VISIBILITY"),
                "legend missing with {}",
                form.key()
            );
        }

        // Every group follows its own column, so a legend never explains
        // glyphs that aren't on screen.
        app.columns = Column::defaults(false);
        assert_eq!(titles(&app), vec!["STATE", "RELEASE", "CHANGES"]);
        app.columns = vec![Column::Repo];
        assert!(titles(&app).is_empty(), "nothing to explain, no legend");
    }

    #[test]
    fn showing_the_visibility_column_turns_checking_on_with_it() {
        let mut app = picker_app();
        assert!(!app.cfg.visibility.enabled);
        let at = app
            .picker_rows()
            .iter()
            .position(|(c, _)| *c == Column::Visibility)
            .unwrap();
        app.column_cursor = at;
        assert!(app.toggle_selected_column(), "should report the change");
        assert!(app.cfg.visibility.enabled);
    }

    // The short form is the same data, so it needs checking on just as much.
    #[test]
    fn showing_the_short_visibility_column_also_turns_checking_on() {
        let mut app = picker_app();
        assert!(!app.cfg.visibility.enabled);
        let at = app
            .picker_rows()
            .iter()
            .position(|(c, _)| *c == Column::VisibilityShort)
            .unwrap();
        app.column_cursor = at;
        assert!(app.toggle_selected_column());
        assert!(app.cfg.visibility.enabled);
    }

    // Not symmetrical: --public, --private and --json still read visibility,
    // so tidying the table mustn't silently disable them.
    #[test]
    fn hiding_the_visibility_column_leaves_checking_alone() {
        let mut app = picker_app();
        let at = app
            .picker_rows()
            .iter()
            .position(|(c, _)| *c == Column::Visibility)
            .unwrap();
        app.column_cursor = at;
        app.toggle_selected_column();
        assert!(app.cfg.visibility.enabled);
        assert!(
            !app.toggle_selected_column(),
            "hiding is not a config change"
        );
        assert!(app.columns.iter().all(|c| *c != Column::Visibility));
        assert!(app.cfg.visibility.enabled, "checking should have survived");
    }

    // Only VISIBILITY carries a config change; nothing else should touch it.
    #[test]
    fn toggling_any_other_column_changes_no_config() {
        let mut app = picker_app();
        // Found by identity each time rather than by a fixed index: toggling
        // moves a column between the two sections, so the row order shifts
        // underneath a plain counting loop.
        for column in Column::all() {
            if matches!(column, Column::Visibility | Column::VisibilityShort) {
                continue;
            }
            let at = app
                .picker_rows()
                .iter()
                .position(|(c, _)| c == column)
                .unwrap();
            app.column_cursor = at;
            assert!(
                !app.toggle_selected_column(),
                "{} reported a config change",
                column.key()
            );
        }
        assert!(!app.cfg.visibility.enabled);
    }

    #[tokio::test]
    async fn stage_1_guardrails_skip_jj_fetch_and_non_colocated_git_client() {
        let mut app = app_with(2);
        app.repos[0].vcs = crate::model::VcsKind::Jj;
        app.repos[0].refs = Some(crate::model::RefsInfo {
            head: crate::model::Head::Jj {
                change_id: "abcdefgh".into(),
                bookmarks: Vec::new(),
            },
            branches: Vec::new(),
            last_commit: None,
            stashes: 0,
            operation: None,
            newest_tag: None,
            described_tag: None,
            commits_since_tag: None,
            since_tag_subjects: Vec::new(),
            tags_orphaned: false,
            index_mtime: None,
            fetched_at: None,
            remote_url: Some("git@github.com:owner/jj.git".into()),
            changelog: None,
            is_bare: false,
            is_shallow: false,
            worktree_of: None,
            jj: Some(crate::model::JjInfo {
                hold_pin: None,
                unpushed: 0,
                behind: None,
                attention: crate::model::JjAttention::default(),
                is_colocated: false,
                repo_id: PathBuf::from("/p/g/r0/.jj/repo"),
            }),
        });
        app.repos[1].refs = Some(crate::model::RefsInfo {
            head: crate::model::Head::Branch("main".into()),
            branches: Vec::new(),
            last_commit: None,
            stashes: 0,
            operation: None,
            newest_tag: None,
            described_tag: None,
            commits_since_tag: None,
            since_tag_subjects: Vec::new(),
            tags_orphaned: false,
            index_mtime: None,
            fetched_at: None,
            remote_url: Some("git@github.com:owner/git.git".into()),
            changelog: None,
            is_bare: false,
            is_shallow: false,
            worktree_of: None,
            jj: None,
        });

        // Bulk fetch skips jj repos by default when fetch_fleet = false.
        let plan = collect_bulk_fetch_targets(&app, 0..app.repos.len());
        assert_eq!(plan.roots, vec![PathBuf::from("/p/g/r1")]);
        assert_eq!(plan.skipped_jj, 1);

        // Single-repo `f` on jj repo starts fetching instead of refusing.
        let (tx, _rx) = mpsc::unbounded_channel();
        app.selected = 0;
        fetch_selected(&mut app, &tx);
        assert!(
            app.active_message()
                .unwrap_or_default()
                .contains("Fetching g/r0"),
            "{:?}",
            app.active_message()
        );

        // Opting in via fetch_fleet includes jj repos and deduplicates siblings.
        let mut ws2 = app.repos[0].clone();
        ws2.root = PathBuf::from("/p/g/r0-ws2");
        ws2.name = "r0-ws2".into();
        let mut opt_in_cfg = (*app.cfg).clone();
        opt_in_cfg.jj.fetch_fleet = true;
        app.cfg = Arc::new(opt_in_cfg);
        app.repos.push(ws2);
        app.reindex();
        let opt_in = collect_bulk_fetch_targets(&app, 0..app.repos.len());
        assert_eq!(
            opt_in.roots,
            vec![PathBuf::from("/p/g/r0"), PathBuf::from("/p/g/r1")]
        );
        assert_eq!(opt_in.skipped_jj, 0);

        // `t` on non-colocated jj repo refuses cleanly when jj_client_command is unset.
        open_git_client(&mut app);
        assert!(
            app.active_message()
                .unwrap_or_default()
                .contains("jj_client_command"),
            "{:?}",
            app.active_message()
        );

        // `space` history view now opens on jj repos (Stage 3).
        history::open(&mut app, &tx);
        assert!(app.history.is_some());
        assert!(matches!(app.mode, Mode::History));
        history::close(&mut app);
    }

    #[tokio::test]
    async fn reprobe_paths_on_colocated_origin_keeps_non_colocated_jj_sibling() {
        let dir = tempfile::tempdir().unwrap();
        let co = dir.path().join("g").join("co");
        let jj_ws = dir.path().join("g").join("co-jj");
        std::fs::create_dir_all(&co).unwrap();
        std::fs::create_dir_all(&jj_ws).unwrap();

        let status = |cwd: &std::path::Path, args: &[&str]| {
            std::process::Command::new("git")
                .current_dir(cwd)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@e")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@e")
                .status()
                .unwrap()
                .success()
        };
        assert!(status(&co, &["init", "-q", "-b", "main"]));
        assert!(status(&co, &["commit", "-qm", "init", "--allow-empty"]));

        let co_c = co.canonicalize().unwrap();
        let jj_ws_c = jj_ws.canonicalize().unwrap();

        let mut cfg = Config::default();
        cfg.jj.enabled = true;
        cfg.roots = vec![dir.path().to_string_lossy().to_string()];
        let mut app = App::new(Arc::new(cfg));

        let mut origin_row = RepoStatus::new(co_c.clone(), "g".into(), "co".into());
        origin_row.vcs = crate::model::VcsKind::Jj;
        let mut sibling_row = RepoStatus::new(jj_ws_c.clone(), "g".into(), "co-jj".into());
        sibling_row.vcs = crate::model::VcsKind::Jj;
        sibling_row.refs = Some(crate::model::RefsInfo {
            head: crate::model::Head::Jj {
                change_id: "abcdefgh".into(),
                bookmarks: Vec::new(),
            },
            branches: Vec::new(),
            last_commit: None,
            stashes: 0,
            operation: None,
            newest_tag: None,
            described_tag: None,
            commits_since_tag: None,
            since_tag_subjects: Vec::new(),
            tags_orphaned: false,
            index_mtime: None,
            fetched_at: None,
            remote_url: None,
            changelog: None,
            is_bare: false,
            is_shallow: false,
            worktree_of: Some(co_c.clone()),
            jj: Some(crate::model::JjInfo {
                hold_pin: None,
                unpushed: 0,
                behind: Some(0),
                attention: crate::model::JjAttention::default(),
                is_colocated: false,
                repo_id: co_c.join(".jj/repo"),
            }),
        });
        app.repos = vec![origin_row, sibling_row];
        app.reindex();

        let (tx, _rx) = mpsc::unbounded_channel();
        reprobe_paths(&mut app, vec![co_c], &tx);
        assert!(
            app.repos.iter().any(|r| r.root == jj_ws_c),
            "git worktree reconciliation must never drop jj siblings"
        );
    }

    #[tokio::test]
    async fn reprobe_jj_siblings_preserves_cached_visibility() {
        use crate::model::{Visibility, VisibilityInfo, VisibilityStatus};

        let dir = tempfile::tempdir().unwrap();
        let repo_root = dir.path().join("g").join("missing-jj");
        let mut cfg = Config::default();
        cfg.jj.enabled = true;
        cfg.visibility.enabled = true;
        let cfg = Arc::new(cfg);

        let mut prev = RepoStatus::new(repo_root.clone(), "g".into(), "missing-jj".into());
        prev.vcs = crate::model::VcsKind::Jj;
        prev.visibility = Some(VisibilityInfo {
            status: VisibilityStatus::Known(Visibility::Private),
            checked_at: git::now_unix(),
        });
        prev.refs = Some(crate::model::RefsInfo {
            head: crate::model::Head::Jj {
                change_id: "abcdefgh".into(),
                bookmarks: Vec::new(),
            },
            branches: Vec::new(),
            last_commit: None,
            stashes: 0,
            operation: None,
            newest_tag: None,
            described_tag: None,
            commits_since_tag: None,
            since_tag_subjects: Vec::new(),
            tags_orphaned: false,
            index_mtime: None,
            fetched_at: None,
            remote_url: Some("git@github.com:o/missing-jj.git".into()),
            changelog: None,
            is_bare: false,
            is_shallow: false,
            worktree_of: None,
            jj: Some(crate::model::JjInfo {
                hold_pin: None,
                unpushed: 0,
                behind: Some(0),
                attention: crate::model::JjAttention::default(),
                is_colocated: false,
                repo_id: repo_root.join(".jj/repo"),
            }),
        });

        let (tx, mut rx) = mpsc::unbounded_channel();
        reprobe_jj_siblings(&cfg, &tx, &repo_root, vec![prev], false).await;
        let Input::Probe(probe::Event::Refs(updated) | probe::Event::Work(updated)) =
            rx.recv().await.unwrap()
        else {
            panic!("expected probe event");
        };
        assert_eq!(
            updated.visibility.as_ref().map(|v| &v.status),
            Some(&VisibilityStatus::Known(Visibility::Private))
        );
    }

    #[test]
    fn resolve_client_command_covers_git_and_jj_combinations() {
        let mut cfg = Config::default();
        let mut git_repo = RepoStatus::new(PathBuf::from("/p/g/git"), "g".into(), "git".into());
        git_repo.vcs = crate::model::VcsKind::Git;

        let make_jj = |is_colocated: bool| {
            let mut r = RepoStatus::new(PathBuf::from("/p/g/jj"), "g".into(), "jj".into());
            r.vcs = crate::model::VcsKind::Jj;
            r.refs = Some(crate::model::RefsInfo {
                head: crate::model::Head::Jj {
                    change_id: "abcdefgh".into(),
                    bookmarks: Vec::new(),
                },
                branches: Vec::new(),
                last_commit: None,
                stashes: 0,
                operation: None,
                newest_tag: None,
                described_tag: None,
                commits_since_tag: None,
                since_tag_subjects: Vec::new(),
                tags_orphaned: false,
                index_mtime: None,
                fetched_at: None,
                remote_url: None,
                changelog: None,
                is_bare: false,
                is_shallow: false,
                worktree_of: None,
                jj: Some(crate::model::JjInfo {
                    hold_pin: None,
                    unpushed: 0,
                    behind: None,
                    attention: crate::model::JjAttention::default(),
                    is_colocated,
                    repo_id: PathBuf::from("/p/g/jj/.jj/repo"),
                }),
            });
            r
        };
        let co_jj = make_jj(true);
        let nc_jj = make_jj(false);

        // Unset jj_client_command: git and colocated jj use git_client_command; non-colocated errors.
        assert_eq!(
            resolve_client_command(&cfg, &git_repo).unwrap().1,
            "git client"
        );
        assert_eq!(
            resolve_client_command(&cfg, &co_jj).unwrap().1,
            "git client"
        );
        assert!(resolve_client_command(&cfg, &nc_jj)
            .unwrap_err()
            .contains("jj_client_command"));

        // With jj_client_command set: both colocated and non-colocated jj use jj_client_command.
        cfg.ui.jj_client_command = Some(vec!["jjui".into(), "{path}".into()]);
        assert_eq!(
            resolve_client_command(&cfg, &git_repo).unwrap().1,
            "git client"
        );
        assert_eq!(
            resolve_client_command(&cfg, &co_jj).unwrap(),
            (cfg.ui.jj_client_command.as_deref().unwrap(), "jj client")
        );
        assert_eq!(
            resolve_client_command(&cfg, &nc_jj).unwrap(),
            (cfg.ui.jj_client_command.as_deref().unwrap(), "jj client")
        );
    }

    #[test]
    fn reordering_moves_the_column_and_keeps_the_cursor_on_it() {
        let mut app = picker_app();
        app.column_cursor = 0;
        let first = cursor_on(&app);
        app.move_selected_column(1);
        assert_eq!(app.columns[1], first);
        assert_eq!(cursor_on(&app), first);
        assert_eq!(app.column_cursor, 1);
    }

    #[test]
    fn reordering_stops_at_the_ends_rather_than_wrapping() {
        let mut app = picker_app();
        let before = app.columns.clone();
        app.column_cursor = 0;
        app.move_selected_column(-1);
        assert_eq!(app.columns, before);
        app.column_cursor = before.len() - 1;
        app.move_selected_column(1);
        assert_eq!(app.columns, before);
    }

    // A table of rows you can't tell apart isn't worth rendering, so space on
    // REPO says so instead of quietly doing nothing.
    #[test]
    fn repo_cannot_be_toggled_off() {
        let mut app = picker_app();
        let at = app
            .picker_rows()
            .iter()
            .position(|(c, _)| *c == Column::Repo)
            .unwrap();
        app.column_cursor = at;
        app.toggle_selected_column();
        assert!(app.columns.contains(&Column::Repo));
        assert!(app.message.is_some(), "should have said why");
    }

    // Hidden columns aren't in a meaningful order, so J/K on one is a no-op
    // rather than a silent reorder of a list nobody sees.
    #[test]
    fn a_hidden_column_cannot_be_reordered() {
        let mut app = picker_app();
        let before = app.columns.clone();
        app.column_cursor = app.picker_rows().len() - 1;
        assert!(!app.picker_rows()[app.column_cursor].1);
        app.move_selected_column(-1);
        assert_eq!(app.columns, before);
    }

    #[test]
    fn the_cursor_cannot_leave_the_list() {
        let mut app = picker_app();
        app.move_column_cursor(-5);
        assert_eq!(app.column_cursor, 0);
        app.move_column_cursor(500);
        assert_eq!(app.column_cursor, app.picker_rows().len() - 1);
    }

    /// The click-to-row arithmetic has to agree with what actually gets drawn.
    /// Both sides are pinned here so a layout change can't quietly shift the
    /// selection by a row.
    #[test]
    fn a_click_lands_on_the_row_under_it() {
        let mut app = app_with(50);
        app.rows_on_screen = 10;
        let first = ui::table_first_row(Rect::new(0, 0, 130, 16));
        assert_eq!(first, 4, "title, filter bar, border, column header");

        assert!(app.select_at_row(first, first));
        assert_eq!(app.selected, 0);
        assert!(app.select_at_row(first + 3, first));
        assert_eq!(app.selected, 3);

        // Scrolled, the same screen row is a different repo.
        app.scroll = 20;
        assert!(app.select_at_row(first + 3, first));
        assert_eq!(app.selected, 23);

        // The header, the border and the title are not rows.
        app.selected = 7;
        for y in 0..first {
            assert!(!app.select_at_row(y, first), "row {y} is chrome");
        }
        assert_eq!(app.selected, 7, "a click on chrome leaves the selection");
    }

    /// Clicking past the end of a short list must not select a row that isn't
    /// there. Easy to get wrong, since the table is drawn full height.
    #[test]
    fn a_click_below_the_last_repo_does_nothing() {
        let mut app = app_with(3);
        let first = ui::table_first_row(Rect::new(0, 0, 130, 40));
        assert!(app.select_at_row(first + 2, first));
        assert_eq!(app.selected, 2);
        assert!(!app.select_at_row(first + 3, first));
        assert_eq!(app.selected, 2);
        assert!(!app.select_at_row(first + 30, first));
        assert_eq!(app.selected, 2);
    }

    /// A sweep that never reports back must not block the ones after it. This
    /// is what left a dashboard sitting on four-day-old data: one sweep died
    /// without emitting Done, and every later sweep hit the in-flight guard.
    #[tokio::test]
    async fn a_sweep_that_never_finished_does_not_block_the_next_one() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut app = app_with(1);

        start_sweep(&mut app, &tx, Tier::Full);
        assert!(app.sweeping);
        let first = app.sweep_started.expect("a sweep in flight is timed");

        // Still plausibly running, so nothing new starts.
        start_sweep(&mut app, &tx, Tier::Full);
        assert_eq!(app.sweep_started, Some(first), "no second sweep yet");

        // Past the point where it can still be alive, another one starts.
        app.sweep_started = Some(first - SWEEP_STUCK_AFTER);
        start_sweep(&mut app, &tx, Tier::Full);
        assert!(app.sweep_started.expect("restarted") > first);

        // And a sweep marked in flight with no start time at all, which no
        // longer happens but would be indistinguishable from wedged, restarts.
        app.sweep_started = None;
        start_sweep(&mut app, &tx, Tier::Full);
        assert!(app.sweep_started.is_some());
    }

    #[test]
    fn ssh_remotes_become_browsable() {
        assert_eq!(
            web_url("git@github.com:getgrav/grav.git"),
            "https://github.com/getgrav/grav"
        );
        assert_eq!(
            web_url("https://github.com/getgrav/grav.git"),
            "https://github.com/getgrav/grav"
        );
        assert_eq!(
            web_url("ssh://git@git.example.com/team/repo.git"),
            "https://git.example.com/team/repo"
        );
    }
}
