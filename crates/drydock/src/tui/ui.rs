//! Dashboard rendering.
//!
//! Rows are built as styled lines rather than handed to a table widget, because
//! the columns need to stay put across five hundred rows and the state column
//! carries colour that has to line up with the counts beside it.

use ratatui::{
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph},
    Frame,
};

use crossterm::event::KeyModifiers;
use std::collections::BTreeMap;

use super::keys::HandOff;
use super::{App, Mode};
use crate::column::{Column, Width, BRANCH_CAP};
use crate::fmt;
use crate::model::{
    ChangeKind, ReleaseState, RepoStatus, Visibility, VisibilityStatus, WORKTREE_MARK,
};
use crate::paths;
use crate::report::Align;

pub(super) const ACCENT: Color = Color::Cyan;
pub(super) const DIM: Color = Color::DarkGray;
pub(super) const DIRTY: Color = Color::Yellow;
pub(super) const UNPUSHED: Color = Color::Cyan;
pub(super) const UNRELEASED: Color = Color::Magenta;
/// Commits waiting on the remote. Its own colour because it's its own axis:
/// unpushed is work you have that the remote doesn't, behind is work the
/// remote has that you don't, and rendering the second in the grey reserved
/// for "nothing to say" is how a repo twelve commits behind reads as quiet.
///
/// Light red rather than something softer, and bold with it, because behind
/// is the one count you can't work around: unpushed work is still in your
/// hands, but commits sitting on the remote block anything you do next until
/// you pull them. Near TROUBLE's red without being it — the two never appear
/// in the same column, and this is the same order of "deal with me first".
pub(super) const BEHIND: Color = Color::LightRed;
pub(super) const TROUBLE: Color = Color::Red;
pub(super) const CLEAN: Color = Color::Green;
// Private isn't a warning state -- it's the one most repos should be in -- so
// it gets a colour of its own rather than the grey reserved for cells that
// hold no answer at all. Internal is half of each, and reads as such.
const PRIVATE: Color = Color::Blue;
const INTERNAL: Color = Color::Cyan;

/// How much room the two content-sized columns would like, measured over the
/// rows that pass the filters. Each includes the one-space gutter.
#[derive(Clone, Copy, Default)]
struct ColumnWants {
    /// What nearly every row's branch needs: a high percentile, so one long
    /// name can't claim the column on its own.
    branch_typical: usize,
    /// The longest branch name listed.
    branch_longest: usize,
    /// The longest REPO cell listed.
    name: usize,
}

/// The columns on screen, left to right, with the width each one resolved to
/// for this terminal. Which columns are in here comes from the config (see
/// [`crate::column`]); only the widths are worked out here.
pub(super) struct TableLayout {
    pub(super) columns: Vec<(Column, usize)>,
}

/// The least the REPO column is left with when dragged widths need more than
/// the terminal has. Below this the dragged columns give way instead, back
/// as far as their built-in widths.
const REPO_MIN: usize = 20;

impl TableLayout {
    fn for_width(
        width: usize,
        wants: ColumnWants,
        columns: &[Column],
        dragged: &BTreeMap<Column, usize>,
    ) -> Self {
        // Every fixed column takes what it takes, the branch column takes only
        // what the branch names on screen need, and the repo name absorbs the
        // rest. That keeps the right-hand numbers in the same place as the
        // terminal resizes, which is what makes the table scannable. A width
        // somebody dragged replaces the built-in one, whichever kind it was.
        //
        // The branch column's own width is worked out against the built-in
        // widths, not the dragged ones: dragging TAG wider should cost REPO
        // the difference and leave BRANCH where it was, and on a narrow
        // terminal BRANCH mustn't be squeezed out by widths that are about to
        // give way anyway.
        let fixed: usize = columns
            .iter()
            .filter_map(|c| match c.width() {
                Width::Fixed(w) => Some(w),
                _ => None,
            })
            .sum();
        let leftover = width.saturating_sub(fixed);

        // Nearly every repo sits on `main` or `develop`, so a fixed share of
        // the leftover left a wide strip of empty space next to truncated repo
        // names. The branch column is guaranteed what most of its rows need,
        // and gets the longest name it lists whenever the repo names would
        // still fit beside it -- so the handful of `feature/…` worktrees in a
        // fleet of `develop` aren't cut to eight characters while the REPO
        // column sits half empty. Never more than half the leftover, and never
        // more than there is, or the age column would be pushed off the edge.
        let branch = if columns.contains(&Column::Branch) {
            let floor = wants.branch_typical.clamp(7, BRANCH_CAP);
            let spare = leftover.saturating_sub(wants.name);
            wants
                .branch_longest
                .clamp(7, BRANCH_CAP)
                .min(spare.max(floor))
                .min(leftover / 2)
        } else {
            0
        };

        // What each column would get with nobody's hand on it, which is as
        // far as a dragged width gives way on a terminal too narrow for it.
        let built_in = |c: &Column| match c.width() {
            Width::Fixed(w) => w,
            Width::Branch => branch,
            Width::Fill => 0,
        };
        let mut widths: Vec<usize> = columns
            .iter()
            .map(|c| match c.width() {
                Width::Fill => 0,
                _ => dragged.get(c).copied().unwrap_or_else(|| built_in(c)),
            })
            .collect();

        // Widths dragged out on a wide terminal mustn't push AGE off the edge
        // of a narrow one. The widest dragged column gives up a character at
        // a time until REPO has its minimum back or nothing dragged is above
        // its built-in width; the saved widths are untouched, so they return
        // as soon as there's room.
        let budget = width.saturating_sub(REPO_MIN);
        while widths.iter().sum::<usize>() > budget {
            let widest = columns
                .iter()
                .enumerate()
                .filter(|(i, c)| dragged.contains_key(c) && widths[*i] > built_in(c))
                .max_by_key(|(i, _)| widths[*i])
                .map(|(i, _)| i);
            match widest {
                Some(i) => widths[i] -= 1,
                None => break,
            }
        }
        let fill = width.saturating_sub(widths.iter().sum());

        let columns = columns
            .iter()
            .zip(widths)
            .map(|(c, w)| (*c, if c.width() == Width::Fill { fill } else { w }))
            .collect();
        Self { columns }
    }

    /// The draggable edges, as boundaries between neighbouring columns.
    ///
    /// REPO takes up the slack, so the column that resizes is the one on the
    /// far side of the edge from REPO: left of it, dragging an edge right
    /// widens the column to its left; right of it, the table is anchored to
    /// the right border, so dragging an edge left widens the column to its
    /// right. Either way the edge goes where the mouse does.
    pub(super) fn edges(&self) -> Vec<Edge> {
        let repo = self
            .columns
            .iter()
            .position(|(c, _)| c.width() == Width::Fill)
            .unwrap_or(self.columns.len());
        let mut x = 0;
        let mut edges = Vec::new();
        for i in 1..self.columns.len() {
            x += self.columns[i - 1].1;
            let (resizes, sign) = if i <= repo { (i - 1, 1) } else { (i, -1) };
            let (column, width) = self.columns[resizes];
            edges.push(Edge {
                index: i,
                x,
                column,
                width,
                sign,
            });
        }
        edges
    }
}

/// One draggable boundary in the header: where it sits, and which column it
/// resizes in which direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Edge {
    /// Which boundary: the one before `columns[index]`.
    pub(super) index: usize,
    /// Characters from the table's left edge to the first character of the
    /// column after the boundary.
    pub(super) x: usize,
    pub(super) column: Column,
    pub(super) width: usize,
    /// `1` when dragging right widens `column`, `-1` when it narrows it.
    pub(super) sign: i32,
}

/// What the column sizing needs to know about the rows, measured over every
/// row that passes the filters -- not just the ones on screen, so the columns
/// hold still while scrolling.
fn column_wants(app: &App) -> ColumnWants {
    let mut branch_widths: Vec<usize> = app
        .visible
        .iter()
        .map(|idx| app.repos[*idx].branch_label().chars().count() + 1)
        .collect();
    branch_widths.sort_unstable();
    ColumnWants {
        branch_typical: branch_widths
            .get(branch_widths.len().saturating_sub(1) * 95 / 100)
            .copied()
            .unwrap_or(0),
        branch_longest: branch_widths.last().copied().unwrap_or(0),
        name: app
            .visible
            .iter()
            .map(|idx| app.repos[*idx].display_name().chars().count() + 1)
            .max()
            .unwrap_or(0),
    }
}

/// The table's columns as the next frame will draw them, for a terminal of
/// this size. The mouse handler asks this rather than remembering the last
/// frame, so a drag can't act on a layout that's since moved.
pub(super) fn table_layout(app: &App, area: Rect) -> TableLayout {
    TableLayout::for_width(
        table_inner_width(area),
        column_wants(app),
        &app.columns,
        &app.column_widths,
    )
}

/// Inside the table's left and right borders.
fn table_inner_width(area: Rect) -> usize {
    area.width.saturating_sub(2) as usize
}

/// Screen row of the column header, where the edges can be dragged.
pub fn table_header_row(area: Rect) -> u16 {
    table_first_row(area) - 1
}

/// The edge a mouse at this screen column is on, if any. The gutter space at
/// the end of a column and the first character after it both count: a
/// one-character target is easy to miss with a mouse.
pub(super) fn edge_at(layout: &TableLayout, area: Rect, x: u16) -> Option<Edge> {
    let x = (x as usize).checked_sub(area.x as usize + 1)?;
    layout
        .edges()
        .into_iter()
        .find(|e| x + 1 == e.x || x == e.x)
}

/// How many repo rows fit, so the app can scroll by the right amount.
pub fn table_rows(area: Rect) -> usize {
    // title, filter bar, header, footer, plus the table's own border rows.
    area.height.saturating_sub(7).max(1) as usize
}

/// Screen row of the first repo in the table, so a click can be turned back
/// into a row. Counts down past the title, the filter bar, the table's top
/// border and the column header.
pub fn table_first_row(area: Rect) -> u16 {
    area.y + 4
}

/// Draws one frame and reports how far the overlay on top of it — if any —
/// can usefully be scrolled. Measured here because it's the only place that
/// knows both how many lines the pane came to and how many of them fit; the
/// input handlers clamp against it so the wheel can't spin off into blank
/// space below the content.
pub fn render(f: &mut Frame, app: &App) -> u16 {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // title and totals
            Constraint::Length(1), // active filters
            Constraint::Min(5),    // the table
            Constraint::Length(1), // key bar
            Constraint::Length(1), // message and progress
        ])
        .split(f.area());

    render_title(f, app, chunks[0]);
    render_filters(f, app, chunks[1]);
    render_table(f, app, chunks[2]);
    render_keys(f, app, chunks[3]);
    render_status(f, app, chunks[4]);

    match app.mode {
        Mode::Help => render_help(f, app, f.area()),
        Mode::Detail => render_detail(f, app, f.area()),
        Mode::Columns => {
            render_columns(f, app, f.area());
            0
        }
        Mode::History => {
            super::history::render(f, app);
            0
        }
        _ => 0,
    }
}

/// How far a pane of `lines` can scroll inside `area` before it's showing
/// nothing but empty space. Two rows of that area are its own borders.
fn max_scroll(lines: usize, area: Rect) -> u16 {
    let visible = area.height.saturating_sub(2) as usize;
    lines.saturating_sub(visible).try_into().unwrap_or(u16::MAX)
}

/// The scan roots as displayed, e.g. `~/Projects`.
fn roots_label(app: &App) -> String {
    app.cfg
        .root_paths()
        .iter()
        .map(|p| paths::contract(p))
        .collect::<Vec<_>>()
        .join(" ")
}

fn render_title(f: &mut Frame, app: &App, area: Rect) {
    let dirty = app.repos.iter().filter(|r| r.flags().dirty).count();
    let unpushed = app.repos.iter().filter(|r| r.flags().unpushed).count();
    let needs_release = app
        .repos
        .iter()
        .filter(|r| r.release_state() == ReleaseState::NeedsRelease)
        .count();
    let mut spans = vec![
        Span::styled(
            " drydock ",
            Style::default()
                .fg(Color::Black)
                .bg(ACCENT)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(roots_label(app), Style::default().fg(DIM)),
        Span::raw("  "),
        Span::styled(
            format!("{} repos", app.repos.len()),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Span::raw(" · "),
        Span::styled(format!("{dirty} dirty"), Style::default().fg(DIRTY)),
        Span::raw(" · "),
        Span::styled(
            format!("{unpushed} unpushed"),
            Style::default().fg(UNPUSHED),
        ),
        Span::raw(" · "),
        Span::styled(
            format!("{needs_release} need release"),
            Style::default().fg(UNRELEASED),
        ),
    ];

    // Behind, and never-checked, only appear when there are any. They're the
    // two counts that are usually zero, and a permanent "0 behind" would be
    // the same reassuring nothing the BEHIND column used to give.
    let behind = app.repos.iter().filter(|r| r.behind_total() > 0).count();
    if behind > 0 {
        spans.push(Span::raw(" · "));
        spans.push(Span::styled(
            format!("{behind} behind"),
            Style::default().fg(BEHIND).add_modifier(Modifier::BOLD),
        ));
    }
    // Only when something is actually held. Like behind and never-fetched,
    // this is a count that is zero for most people most of the time.
    let held = app
        .repos
        .iter()
        .filter(|r| r.release_state() == ReleaseState::Held)
        .count();
    if held > 0 {
        spans.push(Span::raw(" · "));
        spans.push(Span::styled(
            format!("{held} held"),
            Style::default().fg(DIM),
        ));
    }
    let never = app.repos.iter().filter(|r| r.never_fetched()).count();
    if never > 0 {
        spans.push(Span::raw(" · "));
        spans.push(Span::styled(
            format!("{never} never fetched"),
            Style::default().fg(DIM),
        ));
    }

    if app.watching {
        spans.push(Span::styled(" · live", Style::default().fg(CLEAN)));
    }
    if let Some(note) = app.activity_note() {
        spans.push(Span::raw(" · "));
        spans.push(Span::styled(
            format!("{} {note}", app.spinner_frame()),
            Style::default().fg(ACCENT),
        ));
    }

    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn render_filters(f: &mut Frame, app: &App, area: Rect) {
    let mut spans = vec![Span::styled(" filter ", Style::default().fg(DIM))];

    if app.query.filters.is_empty() {
        spans.push(Span::styled("everything", Style::default().fg(DIM)));
    } else {
        for (i, filter) in app.query.filters.iter().enumerate() {
            if i > 0 {
                spans.push(Span::styled(
                    format!(" {} ", app.query.match_mode.label()),
                    Style::default().fg(DIM),
                ));
            }
            spans.push(Span::styled(
                format!(" {} ", filter.label()),
                Style::default().fg(Color::Black).bg(ACCENT),
            ));
        }
    }

    if let Some(since) = &app.query.since {
        spans.push(Span::styled("  since ", Style::default().fg(DIM)));
        spans.push(Span::styled(
            humanize_window(since.as_secs()),
            Style::default().fg(Color::White),
        ));
    }
    if let Some(group) = &app.query.group {
        spans.push(Span::styled("  group ", Style::default().fg(DIM)));
        spans.push(Span::styled(
            group.clone(),
            Style::default().fg(Color::White),
        ));
    }
    spans.push(Span::styled("  sort ", Style::default().fg(DIM)));
    spans.push(Span::styled(
        format!(
            "{}{}",
            app.query.sort.label(),
            if app.query.reverse { " (reversed)" } else { "" }
        ),
        Style::default().fg(Color::White),
    ));

    if app.mode == Mode::Search {
        spans.push(Span::styled("  /", Style::default().fg(ACCENT)));
        spans.push(Span::styled(
            format!("{}▏", app.search_input),
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ));
    } else if !app.query.search.is_empty() {
        spans.push(Span::styled("  /", Style::default().fg(DIM)));
        spans.push(Span::styled(
            app.query.search.clone(),
            Style::default().fg(Color::White),
        ));
    }

    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn render_table(f: &mut Frame, app: &App, area: Rect) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(DIM))
        .title(Span::styled(
            if app.visible.len() == app.repos.len() {
                format!(" showing all {} ", app.repos.len())
            } else {
                format!(" showing {} of {} ", app.visible.len(), app.repos.len())
            },
            Style::default().fg(DIM),
        ));
    let inner = block.inner(area);
    f.render_widget(block, area);

    if inner.height < 2 {
        return;
    }
    let layout = TableLayout::for_width(
        inner.width as usize,
        column_wants(app),
        &app.columns,
        &app.column_widths,
    );
    let mut lines = vec![header_line(&layout, app.active_edge())];

    let rows = inner.height.saturating_sub(1) as usize;
    let end = (app.scroll + rows).min(app.visible.len());
    for (offset, idx) in app.visible[app.scroll.min(app.visible.len())..end]
        .iter()
        .enumerate()
    {
        let selected = app.scroll + offset == app.selected;
        lines.push(repo_line(&app.repos[*idx], &layout, app.now, selected));
    }

    if app.visible.is_empty() {
        lines.push(Line::from(""));
        // On a cold start there is nothing cached to show, so say what's
        // happening rather than leaving an empty box that reads as a hang.
        lines.push(match app.activity_note() {
            Some(note) => Line::from(vec![
                Span::styled(
                    format!("  {} ", app.spinner_frame()),
                    Style::default().fg(ACCENT),
                ),
                Span::styled(
                    format!("First scan of {} · {note}", roots_label(app)),
                    Style::default().fg(Color::White),
                ),
            ]),
            None => Line::from(Span::styled(
                "  Nothing matches the current filters. Press a to clear them.",
                Style::default().fg(DIM),
            )),
        });
    }

    f.render_widget(Paragraph::new(lines), inner);
}

/// The REPO cell. A linked worktree reads `origin ↳ worktree`, with the
/// marker in the accent colour so worktrees can be picked out going down the
/// column. When the cell is too narrow for both, the worktree's own name is
/// what gets cut: the origin is the half that says whose it is.
fn name_spans(repo: &RepoStatus, width: usize, style: Style) -> Vec<Span<'static>> {
    let room = width.saturating_sub(1);
    let (origin, own) = repo.name_parts();
    let Some(own) = own.filter(|_| room >= 4) else {
        return vec![Span::styled(
            pad(&fmt::truncate(&origin, room), width),
            style,
        )];
    };

    let mark = Style::default().fg(ACCENT);
    let lead = origin.chars().count() + WORKTREE_MARK.chars().count() + 2;
    let (spans, used) = if lead + 4 <= room {
        let own = fmt::truncate(&own, room - lead);
        let used = lead + own.chars().count();
        (
            vec![
                Span::styled(format!("{origin} "), style),
                Span::styled(format!("{WORKTREE_MARK} "), mark),
                Span::styled(own, style),
            ],
            used,
        )
    } else {
        // Not even a few characters of the worktree's name fit, so keep the
        // marker and as much of the origin as there's room for.
        let origin = fmt::truncate(&origin, room.saturating_sub(2));
        let used = origin.chars().count() + 2;
        (
            vec![
                Span::styled(format!("{origin} "), style),
                Span::styled(WORKTREE_MARK.to_string(), mark),
            ],
            used,
        )
    };
    let mut spans = spans;
    spans.push(Span::styled(" ".repeat(width.saturating_sub(used)), style));
    spans
}

/// The column header. While the mouse is over an edge, or dragging one, the
/// column it resizes is lit in the accent colour and a `│` marks the edge
/// itself, in whichever gutter space sits beside it -- a terminal can't show
/// a resize cursor, so this is how the header says it can be dragged.
fn header_line(layout: &TableLayout, active: Option<usize>) -> Line<'static> {
    let style = Style::default().fg(DIM).add_modifier(Modifier::BOLD);
    let hot = Style::default().fg(ACCENT).add_modifier(Modifier::BOLD);
    let edge = active.and_then(|i| layout.edges().into_iter().find(|e| e.index == i));

    let cells: Vec<String> = layout
        .columns
        .iter()
        .map(|(col, w)| {
            let text = col.header(false);
            match col.align() {
                Align::Right => rcell(text, *w),
                Align::Left => lcell(text, *w),
            }
        })
        .collect();

    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut marked = false;
    for (i, ((col, _), cell)) in layout.columns.iter().zip(&cells).enumerate() {
        let cell_style = if edge.is_some_and(|e| e.column == *col) {
            hot
        } else {
            style
        };
        if let Some(e) = edge.filter(|_| !marked) {
            if i + 1 == e.index && cell.ends_with(' ') {
                let body: String = cell.chars().take(cell.chars().count() - 1).collect();
                spans.push(Span::styled(body, cell_style));
                spans.push(Span::styled("│", hot));
                marked = true;
                continue;
            }
            if i == e.index && cell.starts_with(' ') {
                spans.push(Span::styled("│", hot));
                spans.push(Span::styled(cell[1..].to_string(), cell_style));
                marked = true;
                continue;
            }
        }
        spans.push(Span::styled(cell.clone(), cell_style));
    }
    Line::from(spans)
}

fn repo_line(repo: &RepoStatus, layout: &TableLayout, now: i64, selected: bool) -> Line<'static> {
    let flags = repo.flags();
    let state_colour =
        if flags.error || flags.conflicted || flags.divergent || flags.stale || flags.in_progress {
            TROUBLE
        } else if flags.dirty {
            DIRTY
        } else if flags.unpushed {
            UNPUSHED
        } else {
            CLEAN
        };

    let base = if flags.clean() {
        Style::default().fg(DIM)
    } else {
        Style::default()
    };

    let marker =
        if flags.error || flags.conflicted || flags.divergent || flags.stale || flags.in_progress {
            "⚠"
        } else if flags.dirty {
            "●"
        } else if flags.unpushed {
            "↑"
        } else if repo.work.is_none() {
            "·"
        } else {
            "✓"
        };

    let mut spans: Vec<Span<'static>> = layout
        .columns
        .iter()
        .flat_map(|(col, w)| {
            let w = *w;
            let span = match col {
                Column::Group => Span::styled(lcell(&repo.group, w), base.fg(DIM)),
                // The one cell that's more than one span: a worktree's name
                // is in two parts, and they're styled apart.
                Column::Repo => {
                    return name_spans(
                        repo,
                        w,
                        if flags.clean() {
                            base
                        } else {
                            base.add_modifier(Modifier::BOLD)
                        },
                    )
                }
                Column::Branch => Span::styled(
                    lcell(&fmt::truncate(&repo.branch_label(), w.saturating_sub(1)), w),
                    base.fg(if flags.detached { TROUBLE } else { Color::Blue }),
                ),
                Column::State => Span::styled(
                    lcell(&format!("{marker} {}", repo.state_label()), w),
                    Style::default().fg(state_colour),
                ),
                Column::Release => Span::styled(
                    lcell(&release_cell(repo), w),
                    match repo.release_state() {
                        ReleaseState::NeedsRelease => Style::default().fg(UNRELEASED),
                        ReleaseState::Unreleased => base.fg(DIM),
                        ReleaseState::Released => base.fg(CLEAN),
                        // Grey on purpose: a held repo is one you have already
                        // dealt with, and the column exists to draw the eye to
                        // the ones you haven't.
                        ReleaseState::Held => base.fg(DIM),
                    },
                ),
                Column::Visibility => Span::styled(
                    lcell(&visibility_cell(repo), w),
                    visibility_style(repo, base),
                ),
                Column::VisibilityShort => Span::styled(
                    lcell(repo.visibility_marker(), w),
                    visibility_style(repo, base),
                ),
                Column::Changes => {
                    let changes = repo
                        .work
                        .as_ref()
                        .map(|wk| fmt::changes(wk.staged, wk.unstaged, wk.untracked, wk.conflicts))
                        // `…` means "still scanning". A bare repo has nothing
                        // to scan, which is a different thing.
                        .unwrap_or_else(|| {
                            if repo.is_bare() {
                                "·".into()
                            } else {
                                "…".into()
                            }
                        });
                    Span::styled(
                        lcell(&fmt::truncate(&changes, w.saturating_sub(1)), w),
                        base.fg(if flags.dirty { DIRTY } else { DIM }),
                    )
                }
                Column::Stashes => {
                    // Stashed work isn't a warning -- it's work you put down
                    // on purpose. It gets DIRTY's yellow because that's what
                    // it is, uncommitted work, but no bold: the row's real
                    // state is in STATE and CHANGES, and this shouldn't
                    // out-shout them.
                    match repo.stash_count() {
                        Some(n) if n > 0 => Span::styled(rcell(&n.to_string(), w), base.fg(DIRTY)),
                        Some(_) => Span::styled(rcell("·", w), base.fg(DIM)),
                        None => Span::styled(rcell("?", w), base.fg(DIM)),
                    }
                }
                // Both counts are the checked-out branch's, matching BRANCH
                // next door; `*` means another local branch has some too.
                // Only the branch's own count colours the cell -- a stale
                // side branch is a footnote, not a call to action on the row.
                Column::Ahead => {
                    let ahead = repo.branch_unpushed();
                    let text = fmt::marked(fmt::count(ahead), repo.other_branches_unpushed());
                    Span::styled(
                        rcell(&text, w),
                        base.fg(if ahead > 0 { UNPUSHED } else { DIM }),
                    )
                }
                Column::Behind => {
                    let behind = repo.branch_behind();
                    // `?`, not `·`: zero here means nothing was ever compared
                    // against a remote (git) or the behind target is not
                    // identifiable (jj).
                    if behind > 0 {
                        let text = fmt::marked(fmt::count(behind), repo.other_branches_behind());
                        Span::styled(
                            rcell(&text, w),
                            base.fg(BEHIND).add_modifier(Modifier::BOLD),
                        )
                    } else if repo.behind_unknown() {
                        Span::styled(rcell("?", w), base.fg(DIM))
                    } else {
                        let text = fmt::marked("·".to_string(), repo.other_branches_behind());
                        Span::styled(rcell(&text, w), base.fg(DIM))
                    }
                }
                Column::Fetched => {
                    let text = crate::column::fetched_label(repo, now);
                    Span::styled(
                        rcell(&text, w),
                        base.fg(if text == "never" { BEHIND } else { DIM }),
                    )
                }
                Column::Tag => Span::styled(
                    lcell(&fmt::truncate(&repo.tag_label(), w.saturating_sub(1)), w),
                    base.fg(DIM),
                ),
                Column::SinceTag => Span::styled(
                    rcell(&fmt::count(repo.commits_since_tag()), w),
                    base.fg(if repo.commits_since_tag() > 0 {
                        UNRELEASED
                    } else {
                        DIM
                    }),
                ),
                Column::Age => {
                    Span::styled(rcell(&fmt::age(repo.activity_at(), now), w), base.fg(DIM))
                }
            };
            vec![span]
        })
        .collect();

    if selected {
        // Reverse the whole row rather than recolour it, so the state colours
        // stay readable under the cursor.
        for span in spans.iter_mut() {
            span.style = span.style.add_modifier(Modifier::REVERSED);
        }
    }
    Line::from(spans)
}

/// Green for "out in the open", the same reading as GitHub's own badge. Blue
/// for private, because it isn't a warning state — it's the one most repos
/// should be in, and greying it lumped it in with the cells that hold no
/// answer at all. Grey is kept for exactly those: not checked, no remote,
/// unsupported, unknown, failed.
fn visibility_style(repo: &RepoStatus, base: Style) -> Style {
    match repo.visibility.as_ref().map(|v| &v.status) {
        Some(VisibilityStatus::Known(Visibility::Public)) => base.fg(CLEAN),
        Some(VisibilityStatus::Known(Visibility::Private)) => base.fg(PRIVATE),
        Some(VisibilityStatus::Known(Visibility::Internal)) => base.fg(INTERNAL),
        Some(VisibilityStatus::Unsupported)
        | Some(VisibilityStatus::NoRemote)
        | Some(VisibilityStatus::Unknown)
        | Some(VisibilityStatus::CheckingDisabled)
        | Some(VisibilityStatus::CheckFailed(_))
        | None => base.fg(DIM),
    }
}

/// The long visibility cell: the shared marker, then a short form of the
/// label. Shortened only because the table is fixed-width — `status`,
/// `--json` and the detail view all show the full label, and for a real
/// failure the reason too. The VIS column drops the words entirely.
fn visibility_cell(repo: &RepoStatus) -> String {
    let label = match repo.visibility.as_ref().map(|v| &v.status) {
        Some(VisibilityStatus::Known(v)) => v.label(),
        Some(VisibilityStatus::Unsupported) => "unsupported",
        Some(VisibilityStatus::NoRemote) => "no remote",
        Some(VisibilityStatus::Unknown) => "unknown",
        Some(VisibilityStatus::CheckingDisabled) => "not checked",
        Some(VisibilityStatus::CheckFailed(_)) => "check failed",
        None => return "-".into(),
    };
    format!("{} {label}", repo.visibility_marker())
}

/// The release cell, with a marker so the column scans without reading words.
fn release_cell(repo: &RepoStatus) -> String {
    let state = repo.release_state();
    let marker = match state {
        ReleaseState::NeedsRelease => "◆",
        ReleaseState::Unreleased => "·",
        ReleaseState::Released => "✓",
        // The hollow of the same diamond: whatever ◆ was going to say about
        // this repo is still true, and has been answered.
        ReleaseState::Held => "◇",
    };
    format!("{marker} {}", state.label())
}

/// The hand-offs the table's footer has room for. Both rows list the same
/// ones, so a key shows up on whichever row it's typed from.
const TABLE_HAND_OFFS: &[(HandOff, &str)] = &[
    (HandOff::FileManager, "finder"),
    (HandOff::Editor, "editor"),
    (HandOff::Terminal, "terminal"),
];

/// What the footer lists, which depends on what's held down.
///
/// Holding shift or ctrl swaps the row for what those keys would do right
/// now, so the modified bindings are discoverable by pressing the modifier
/// rather than by reading the help. Terminals that don't report a bare
/// modifier keep [`App::mods`] empty and always get the first row.
///
/// The hand-off keys come from `[keys]`, so each lands on the shift row or
/// the plain one by whether it's a capital, wherever that view lists them.
pub(super) fn key_hints(app: &App) -> Vec<(String, &'static str)> {
    let shift = app.mods.contains(KeyModifiers::SHIFT);
    let ctrl = app.mods.contains(KeyModifiers::CONTROL);

    let fixed = |list: &[(&str, &'static str)]| -> Vec<(String, &'static str)> {
        list.iter()
            .map(|(k, what)| (k.to_string(), *what))
            .collect()
    };
    let hand_offs = |list: &[(HandOff, &'static str)]| -> Vec<(String, &'static str)> {
        list.iter()
            .map(|&(action, what)| (app.keys.key(action), what))
            .filter(|(key, _)| key.is_uppercase() == shift)
            .map(|(key, what)| (key.to_string(), what))
            .collect()
    };
    let join = |a: &[(&str, &'static str)],
                hands: &[(HandOff, &'static str)],
                b: &[(&str, &'static str)]| {
        let mut row = fixed(a);
        row.extend(hand_offs(hands));
        row.extend(fixed(b));
        row
    };

    match app.mode {
        // Ctrl wins when both are down: its bindings are the same everywhere,
        // so showing them is never wrong, and a chord in progress is more
        // likely to be a ctrl one.
        _ if ctrl => fixed(&[
            ("^o", "terminal"),
            ("^f", "fetch all"),
            ("^r", "rescan"),
            ("^d/^u", "half page"),
            ("^c", "quit"),
        ]),
        Mode::Detail => join(
            if shift {
                &[]
            } else {
                &[("esc", "back"), ("j/k", "scroll")]
            },
            &[
                (HandOff::FileManager, "finder"),
                (HandOff::GitClient, "client"),
                (HandOff::Copy, "copy path"),
                (HandOff::Editor, "editor"),
                (HandOff::Terminal, "terminal"),
            ],
            &[],
        ),
        Mode::Search => fixed(&[("esc", "cancel"), ("enter", "keep"), ("type", "to filter")]),
        Mode::History => join(
            if shift {
                &[("J/K", "scroll diff"), ("W", "wrap long lines")]
            } else if app.history.as_ref().is_some_and(|h| h.is_jj()) {
                &[
                    ("space", "close"),
                    ("j/k", "commit"),
                    ("J/K", "scroll"),
                    ("^d/^u", "half page"),
                    ("n/p", "next/prev file"),
                    ("W", "wrap"),
                    ("a", "all revisions"),
                ]
            } else {
                &[
                    ("space", "close"),
                    ("j/k", "commit"),
                    ("J/K", "scroll"),
                    ("^d/^u", "half page"),
                    ("n/p", "next/prev file"),
                    ("W", "wrap"),
                    ("a", "all branches"),
                ]
            },
            &[
                (HandOff::Copy, "copy hash"),
                (HandOff::GitClient, "client"),
                (HandOff::Editor, "editor"),
                (HandOff::Terminal, "terminal"),
            ],
            &[],
        ),
        Mode::Columns if shift => fixed(&[("J/K", "move column"), ("C", "close")]),
        _ if shift => join(
            &[],
            TABLE_HAND_OFFS,
            &[
                ("F", "fetch screen"),
                ("N", "unreleased"),
                ("H", "held"),
                ("S", "reverse sort"),
                ("C", "columns"),
                ("R", "rescan"),
            ],
        ),
        _ => join(
            &[
                ("j/k", "move"),
                ("⏎", "detail"),
                ("space", "history"),
                ("d", "dirty"),
                ("u", "unpushed"),
                ("r", "needs release"),
                ("h", "hold"),
                ("a", "clear"),
                ("s", "sort"),
                ("/", "search"),
                ("[ ]", "group"),
                ("1-4", "since"),
            ],
            TABLE_HAND_OFFS,
            &[("^f", "fetch all"), ("?", "help")],
        ),
    }
}

fn render_keys(f: &mut Frame, app: &App, area: Rect) {
    let keys = key_hints(app);

    let mut spans = vec![Span::raw(" ")];
    for (key, what) in keys {
        spans.push(Span::styled(
            key,
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(format!(" {what}  "), Style::default().fg(DIM)));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn render_status(f: &mut Frame, app: &App, area: Rect) {
    let text = match app.active_message() {
        Some(message) => Span::styled(format!(" {message}"), Style::default().fg(Color::White)),
        None => {
            let mut parts = Vec::new();
            if let Some(note) = app.activity_note() {
                parts.push(note);
            }
            // How long ago, not just how long it took. Without this a dashboard
            // whose sweeps have stopped looks exactly like one that is up to
            // date, which is the worst way for this tool to fail.
            if let Some(at) = app.last_sweep_at {
                parts.push(format!(
                    "swept {} ago in {}",
                    fmt::age(at, app.now),
                    fmt::duration(app.timings.total)
                ));
            }
            if app.timings.work_cached > 0 {
                parts.push(format!("{} from cache", app.timings.work_cached));
            }
            if let Some(repo) = app.current() {
                let (at, source) = repo.activity();
                parts.push(format!(
                    "{} · {} ago via {}",
                    paths::contract(&repo.root),
                    fmt::age(at, app.now),
                    source.label()
                ));
            }
            Span::styled(
                format!(" {}", parts.join("  ·  ")),
                Style::default().fg(DIM),
            )
        }
    };
    f.render_widget(Paragraph::new(Line::from(text)), area);
}

// ---------------------------------------------------------------------------
// Overlays
// ---------------------------------------------------------------------------

fn centred(area: Rect, width_pct: u16, height_pct: u16) -> Rect {
    let w = area.width * width_pct / 100;
    let h = area.height * height_pct / 100;
    Rect {
        x: area.x + (area.width.saturating_sub(w)) / 2,
        y: area.y + (area.height.saturating_sub(h)) / 2,
        width: w,
        height: h,
    }
}

/// One legend row: the glyph, the colour the table draws it in, and what it
/// means in that column.
type Marker = (&'static str, Color, &'static str);
/// One column's worth of legend: its header, then its markers.
type MarkerGroup = (&'static str, Vec<Marker>);

/// The marker legend for `?`, grouped by the column each glyph belongs to and
/// limited to the columns actually on screen — a legend for a column you've
/// turned off is dead weight.
///
/// The same glyph means different things in different columns (`●` is dirty
/// in STATE and public in VISIBILITY, `·` is "nothing" nearly everywhere), so
/// grouping is what makes it readable rather than a flat list of collisions.
/// Colours are the table's own: printed in plain white this would teach half
/// of what a cell says.
pub fn marker_legend(app: &App) -> Vec<MarkerGroup> {
    let mut groups: Vec<MarkerGroup> = Vec::new();
    let shown = |c: Column| app.columns.contains(&c);

    if shown(Column::State) {
        groups.push((
            "STATE",
            vec![
                ("⚠", TROUBLE, "conflict, operation in progress, or error"),
                ("●", DIRTY, "uncommitted changes"),
                ("↑", UNPUSHED, "commits not pushed to the upstream"),
                ("✓", CLEAN, "nothing outstanding"),
                ("·", DIM, "not scanned yet, or a bare repo"),
            ],
        ));
    }
    if shown(Column::Release) {
        groups.push((
            "RELEASE",
            vec![
                ("◆", UNRELEASED, "commits or changes past the newest tag"),
                (
                    "◇",
                    DIM,
                    "held: this commit was marked as not worth a release",
                ),
                ("✓", CLEAN, "tagged, with nothing since"),
                ("·", DIM, "no tags at all"),
            ],
        ));
    }
    if shown(Column::Changes) {
        groups.push((
            "CHANGES",
            vec![
                ("!", DIRTY, "conflicted files"),
                ("+", DIRTY, "staged"),
                ("~", DIRTY, "unstaged"),
                ("?", DIRTY, "untracked"),
                ("·", DIM, "a clean working tree"),
            ],
        ));
    }
    if shown(Column::Visibility) || shown(Column::VisibilityShort) {
        groups.push((
            "VISIBILITY",
            vec![
                ("●", CLEAN, "public"),
                ("⊘", PRIVATE, "private"),
                ("◐", INTERNAL, "internal, on GitHub Enterprise"),
                ("!", DIM, "a check failed — press ⏎ for the reason"),
                ("·", DIM, "no answer: not checked, no remote, unknown host"),
            ],
        ));
    }
    groups
}

/// Put the `[keys]` hand-off keys into a help entry, which names them as
/// `{editor}` and so on rather than by their default keys.
fn with_hand_off_keys(text: &str, app: &App) -> String {
    let keys = &app.keys;
    text.replace("{editor}", &keys.editor.to_string())
        .replace("{git_client}", &keys.git_client.to_string())
        .replace("{file_manager}", &keys.file_manager.to_string())
        .replace("{terminal}", &keys.terminal.to_string())
        .replace("{copy}", &keys.copy.to_string())
}

fn render_help(f: &mut Frame, app: &App, area: Rect) -> u16 {
    let area = centred(area, 72, 92);
    f.render_widget(Clear, area);

    let sections: &[(&str, &[(&str, &str)])] = &[
        (
            "Moving around",
            &[
                ("j / k, ↑ / ↓", "move the selection"),
                ("ctrl-d / ctrl-u", "half a page"),
                ("home / end", "first and last row"),
                ("click", "select that row"),
                (
                    "header edge",
                    "drag to resize a column, double-click to reset it",
                ),
                ("wheel", "move the selection, or scroll the detail view"),
                ("enter", "open the detail view"),
                (
                    "space",
                    "recent commits and their diffs, space again to close",
                ),
                ("q", "quit"),
            ],
        ),
        (
            "Narrowing the list",
            &[
                ("d", "uncommitted changes"),
                ("u", "commits not pushed"),
                ("r", "needs a release: commits or changes past the tag"),
                ("N", "never released: no tags at all"),
                ("H", "held out of needs-release by hand"),
                ("b", "behind the upstream"),
                ("c / i", "conflicts / operation in progress"),
                ("x / e", "detached HEAD / probe errors"),
                ("n", "nothing outstanding"),
                ("&", "switch between matching any and all filters"),
                ("a", "clear every filter"),
                ("/", "search by name, group or branch"),
                ("[ / ]", "step through groups"),
                ("1 2 3 4", "touched in the last hour, day, week, month"),
                ("0", "any age"),
            ],
        ),
        (
            "Holding a release",
            &[
                ("h", "hold this repo, or lift the hold it's under"),
                ("", "a hold covers the commit it was placed at, so the next"),
                ("", "commit lifts it and the repo comes back into the list"),
                ("H", "show what's held"),
            ],
        ),
        (
            "The history view",
            &[
                ("j / k", "step through the commits"),
                ("J / K, pgdn / pgup", "scroll the diff"),
                ("ctrl-d / ctrl-u", "half a page of diff"),
                ("n / p", "next and previous file in the diff"),
                ("W", "wrap long lines in the diff, remembered"),
                ("a", "every branch, or back to this one and its upstream"),
                ("{copy}", "copy the commit hash"),
                (
                    "{git_client}, {file_manager}, {editor}, {terminal}, w",
                    "hand off, as in the table",
                ),
                ("space / esc", "back to the table"),
            ],
        ),
        (
            "Ordering",
            &[("s", "cycle the sort key"), ("S", "reverse the sort")],
        ),
        (
            "Checking the remotes",
            &[
                ("f", "fetch the selected repo"),
                ("F", "fetch everything on screen"),
                ("ctrl-f", "fetch every repo in the fleet, filters ignored"),
            ],
        ),
        (
            "Handing off",
            &[
                ("{file_manager}", "show the folder in Finder"),
                ("{editor}", "open in your editor"),
                ("{terminal} / ctrl-o", "open a terminal there"),
                ("{git_client}", "open in your git client"),
                ("w", "open the remote in a browser"),
                ("{copy}", "copy the path"),
                ("R / ctrl-r", "rescan now"),
                ("C", "choose which columns to show"),
            ],
        ),
    ];

    let mut lines = Vec::new();
    for (title, entries) in sections {
        lines.push(Line::from(Span::styled(
            format!(" {title}"),
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        )));
        for (key, what) in *entries {
            let key = with_hand_off_keys(key, app);
            lines.push(Line::from(vec![
                Span::styled(format!("   {:<16}", key), Style::default().fg(Color::White)),
                Span::styled((*what).to_string(), Style::default().fg(DIM)),
            ]));
        }
        lines.push(Line::from(""));
    }
    let legend = marker_legend(app);
    if !legend.is_empty() {
        lines.push(Line::from(Span::styled(
            " Markers",
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        )));
        for (i, (column, entries)) in legend.into_iter().enumerate() {
            if i > 0 {
                lines.push(Line::from(""));
            }
            lines.push(Line::from(Span::styled(
                format!("   {column}"),
                Style::default().fg(Color::White),
            )));
            for (marker, colour, what) in entries {
                lines.push(Line::from(vec![
                    Span::styled(format!("     {marker:<14}"), Style::default().fg(colour)),
                    Span::styled(what.to_string(), Style::default().fg(DIM)),
                ]));
            }
        }
        lines.push(Line::from(""));
    }

    for note in [
        " Ahead and behind counts come from refs you have already fetched, so",
        " \"behind\" is only as fresh as your last fetch. A `?` there means",
        " nothing has ever fetched that repo, so its behind count has never",
        " been checked against anything -- press f, F or ctrl-f to check it.",
    ] {
        lines.push(Line::from(Span::styled(note, Style::default().fg(DIM))));
    }

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(ACCENT))
        .title(" keys · j/k to scroll · esc to close ")
        .title_alignment(Alignment::Center);
    let scrollable = max_scroll(lines.len(), area);
    f.render_widget(
        Paragraph::new(lines)
            .block(block)
            .scroll((app.detail_scroll.min(scrollable), 0)),
        area,
    );
    scrollable
}

/// The column picker. Shows every column, the ones on screen first in the
/// order they're drawn, then the ones that aren't. The table behind keeps
/// redrawing as this changes, so the effect of every toggle is visible before
/// it's committed.
fn render_columns(f: &mut Frame, app: &App, area: Rect) {
    let area = centred(area, 72, 80);
    f.render_widget(Clear, area);

    let rows = app.picker_rows();
    let shown = app.columns.len();
    let mut lines: Vec<Line> = Vec::new();

    for (i, (column, on)) in rows.iter().enumerate() {
        // The one divider in the list: everything above it is on screen, in
        // render order, and everything below is not.
        if i == shown && shown < rows.len() {
            lines.push(Line::from(Span::styled(
                "   ── not shown ──",
                Style::default().fg(DIM),
            )));
        }

        let selected = i == app.column_cursor;
        let box_glyph = if *on { "◉" } else { "○" };
        let mut style = if *on {
            Style::default().fg(Color::White)
        } else {
            Style::default().fg(DIM)
        };
        if selected {
            style = style.add_modifier(Modifier::REVERSED);
        }
        // REPO can't be turned off, so say why rather than letting someone
        // press space at it and wonder.
        let note = if column.toggleable() {
            column.describe()
        } else {
            "always shown"
        };
        lines.push(Line::from(vec![
            Span::styled(format!("  {box_glyph} {:<12}", column.header(false)), style),
            Span::styled(format!("  {note}"), Style::default().fg(DIM)),
        ]));
    }

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        " Order is the order they're drawn, left to right.",
        Style::default().fg(DIM),
    )));
    if !app.cfg.visibility.enabled {
        lines.push(Line::from(Span::styled(
            " VISIBILITY needs visibility.enabled in the config to hold a value;",
            Style::default().fg(DIM),
        )));
        lines.push(Line::from(Span::styled(
            " showing it with checking off gives a column of \"checking off\".",
            Style::default().fg(DIM),
        )));
    }

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(ACCENT))
        .title(" columns · space toggles · J/K reorders · a resets · esc saves ")
        .title_alignment(Alignment::Center);
    f.render_widget(Paragraph::new(lines).block(block), area);
}

fn render_detail(f: &mut Frame, app: &App, area: Rect) -> u16 {
    let Some(repo) = app.current() else { return 0 };
    let area = centred(area, 84, 86);
    f.render_widget(Clear, area);

    let mut lines: Vec<Line> = Vec::new();
    let label = |text: &str| Span::styled(format!("  {:<14}", text), Style::default().fg(DIM));

    lines.push(Line::from(vec![
        label("path"),
        Span::raw(paths::contract(&repo.root)),
    ]));
    if let Some(origin) = repo.worktree_of() {
        lines.push(Line::from(vec![
            label("worktree of"),
            Span::raw(paths::contract(origin)),
        ]));
    }
    lines.push(Line::from(vec![
        label("state"),
        Span::styled(
            repo.state_label().to_string(),
            Style::default().add_modifier(Modifier::BOLD),
        ),
    ]));

    if let Some(hold) = &repo.hold {
        let text = if repo.hold_active() {
            format!(
                "held at {}, placed {} ago — without it this reads \"{}\"",
                hold.label(),
                fmt::age(hold.at, app.now),
                repo.release_state_raw().label()
            )
        } else {
            format!(
                "lifted: it was placed at {} and HEAD has moved since",
                hold.label()
            )
        };
        lines.push(Line::from(vec![
            label("hold"),
            Span::styled(text, Style::default().fg(DIM)),
        ]));
        if let Some(note) = &hold.note {
            lines.push(Line::from(vec![
                label(""),
                Span::styled(format!("\u{201c}{note}\u{201d}"), Style::default().fg(DIM)),
            ]));
        }
    }

    if let Some(v) = &repo.visibility {
        let mut spans = vec![
            label("visibility"),
            Span::styled(
                v.status.label().to_string(),
                visibility_style(repo, Style::default()),
            ),
        ];
        match &v.status {
            // A real provider call happened for both of these, so there's a
            // real "checked ... ago" to report. CheckFailed also gets its
            // reason spelled out here, unlike the table cell -- this is the
            // one place with room for it.
            VisibilityStatus::Known(_) => {
                spans.push(Span::styled(
                    format!("  (checked {} ago)", fmt::age(v.checked_at, app.now)),
                    Style::default().fg(DIM),
                ));
            }
            VisibilityStatus::CheckFailed(reason) => {
                spans.push(Span::styled(
                    format!("  ({} ago): {reason}", fmt::age(v.checked_at, app.now)),
                    Style::default().fg(DIM),
                ));
            }
            // Unsupported, NoRemote and CheckingDisabled all come from
            // reading the remote URL or the config, not a real provider
            // call, so there's nothing that was actually "checked".
            VisibilityStatus::Unsupported
            | VisibilityStatus::NoRemote
            | VisibilityStatus::Unknown
            | VisibilityStatus::CheckingDisabled => {}
        }
        lines.push(Line::from(spans));
    }

    let (at, source) = repo.activity();
    lines.push(Line::from(vec![
        label("activity"),
        Span::raw(format!(
            "{} ago ({})",
            fmt::age(at, app.now),
            source.label()
        )),
    ]));

    if let Some(refs) = &repo.refs {
        if let Some(jj) = &refs.jj {
            lines.push(Line::from(vec![
                label("vcs"),
                Span::raw(if jj.is_colocated {
                    "jj (colocated)"
                } else {
                    "jj (non-colocated)"
                }),
            ]));
        }
        lines.push(Line::from(vec![
            label("head"),
            Span::styled(refs.head.label(), Style::default().fg(Color::Blue)),
        ]));
        lines.push(Line::from(vec![
            label("remote"),
            Span::raw(
                refs.remote_url
                    .clone()
                    .unwrap_or_else(|| "(none)".to_string()),
            ),
        ]));
        if refs.remote_url.is_some() {
            match refs.fetched_at {
                Some(at) if refs.jj.is_some() => lines.push(Line::from(vec![
                    label("fetched"),
                    Span::styled(
                        format!("{} ago (lower bound)", fmt::age(at, app.now)),
                        Style::default().fg(DIM),
                    ),
                ])),
                Some(at) => lines.push(Line::from(vec![
                    label("fetched"),
                    Span::styled(
                        format!("{} ago", fmt::age(at, app.now)),
                        Style::default().fg(DIM),
                    ),
                ])),
                None if refs.jj.is_some() => lines.push(Line::from(vec![
                    label("fetched"),
                    Span::styled(
                        "unknown (lower bound; no fetch recorded yet)".to_string(),
                        Style::default().fg(DIM),
                    ),
                ])),
                None => lines.push(Line::from(vec![
                    label("fetched"),
                    Span::styled(
                        "never — this repo's behind count has never been checked".to_string(),
                        Style::default().fg(BEHIND),
                    ),
                ])),
            }
        }
        if let Some(jj) = &refs.jj {
            if jj.behind.is_none() {
                lines.push(Line::from(vec![
                    label("behind"),
                    Span::styled(
                        "? (behind target not identifiable)".to_string(),
                        Style::default().fg(DIM),
                    ),
                ]));
            }
            if jj.attention.has_any() {
                let mut parts = Vec::new();
                if jj.attention.conflicted_commits > 0 {
                    parts.push(format!(
                        "{} conflicted commit{}",
                        jj.attention.conflicted_commits,
                        if jj.attention.conflicted_commits == 1 {
                            ""
                        } else {
                            "s"
                        }
                    ));
                }
                if jj.attention.divergent_changes > 0 {
                    parts.push(format!(
                        "{} divergent change{}",
                        jj.attention.divergent_changes,
                        if jj.attention.divergent_changes == 1 {
                            ""
                        } else {
                            "s"
                        }
                    ));
                }
                if jj.attention.conflicted_bookmarks > 0 {
                    parts.push(format!(
                        "{} conflicted bookmark{}",
                        jj.attention.conflicted_bookmarks,
                        if jj.attention.conflicted_bookmarks == 1 {
                            ""
                        } else {
                            "s"
                        }
                    ));
                }
                if jj.attention.stale_working_copy {
                    parts.push("stale working copy (run `jj workspace update-stale`)".into());
                }
                lines.push(Line::from(vec![
                    label("attention"),
                    Span::styled(parts.join(", "), Style::default().fg(TROUBLE)),
                ]));
            }
        }
        if refs.stashes > 0 {
            lines.push(Line::from(vec![
                label("stashes"),
                Span::raw(refs.stashes.to_string()),
            ]));
        }
        if let Some(op) = refs.operation {
            lines.push(Line::from(vec![
                label("in progress"),
                Span::styled(op.label().to_string(), Style::default().fg(TROUBLE)),
            ]));
        }

        match (&refs.described_tag, refs.commits_since_tag) {
            (Some(tag), Some(count)) => {
                let date_note = if refs.jj.is_some() {
                    ", commit date"
                } else {
                    ""
                };
                lines.push(Line::from(vec![
                    label("last tag"),
                    Span::raw(format!(
                        "{} ({} ago{date_note})",
                        tag.name,
                        fmt::age(tag.at, app.now)
                    )),
                ]));
                lines.push(Line::from(vec![
                    label("since tag"),
                    Span::styled(
                        format!("{count} commit{}", if count == 1 { "" } else { "s" }),
                        Style::default().fg(if count > 0 { UNRELEASED } else { DIM }),
                    ),
                ]));
            }
            _ => lines.push(Line::from(vec![
                label("last tag"),
                Span::styled("none reachable".to_string(), Style::default().fg(DIM)),
            ])),
        }
        if refs.tag_off_branch() {
            if let Some(newest) = &refs.newest_tag {
                lines.push(Line::from(vec![
                    label(""),
                    Span::styled(
                        format!(
                            "newest tag {} is not an ancestor of HEAD (normal with git-flow)",
                            newest.name
                        ),
                        Style::default().fg(DIM),
                    ),
                ]));
            }
        }
        if let Some(cl) = &refs.changelog {
            let note = if cl.tagged {
                "matches a tag".to_string()
            } else if cl.unreleased_blocks > 1 {
                format!("{} unreleased blocks stacked up", cl.unreleased_blocks)
            } else {
                "not tagged yet".to_string()
            };
            lines.push(Line::from(vec![
                label("changelog"),
                Span::raw(format!("{} ", cl.version)),
                Span::styled(
                    format!("({note})"),
                    Style::default().fg(if cl.tagged { DIM } else { UNRELEASED }),
                ),
            ]));
        }

        // Branches, most recently committed first.
        let mut branches: Vec<_> = refs.branches.iter().collect();
        branches.sort_by_key(|b| std::cmp::Reverse(b.committed_at));
        if !branches.is_empty() {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "  branches",
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            )));
            for b in branches.iter().take(12) {
                let tracking = match (&b.upstream, b.gone) {
                    (_, true) => "upstream gone".to_string(),
                    (None, _) => "no upstream".to_string(),
                    (Some(u), _) => {
                        let mut s = u.clone();
                        if b.ahead > 0 {
                            s.push_str(&format!(" ↑{}", b.ahead));
                        }
                        if b.behind > 0 {
                            s.push_str(&format!(" ↓{}", b.behind));
                        }
                        s
                    }
                };
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("    {:<26}", fmt::truncate(&b.name, 25)),
                        Style::default().fg(Color::Blue),
                    ),
                    Span::styled(
                        format!("{:<34}", fmt::truncate(&tracking, 33)),
                        Style::default().fg(if b.ahead > 0 {
                            UNPUSHED
                        } else if b.behind > 0 {
                            BEHIND
                        } else {
                            DIM
                        }),
                    ),
                    Span::styled(
                        format!("{:>5}  ", fmt::age(b.committed_at, app.now)),
                        Style::default().fg(DIM),
                    ),
                    Span::raw(fmt::truncate(&b.subject, 40)),
                ]));
            }
        }

        if !refs.since_tag_subjects.is_empty() {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                format!(
                    "  commits since {}",
                    refs.described_tag
                        .as_ref()
                        .map(|t| t.name.as_str())
                        .unwrap_or("the last tag")
                ),
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            )));
            for subject in refs.since_tag_subjects.iter().take(20) {
                lines.push(Line::from(vec![
                    Span::styled("    · ", Style::default().fg(DIM)),
                    Span::raw(fmt::truncate(subject, 100)),
                ]));
            }
        }
    }

    if let Some(work) = &repo.work {
        lines.push(Line::from(""));
        lines.push(Line::from(vec![
            Span::styled(
                "  changed files  ",
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                fmt::changes(work.staged, work.unstaged, work.untracked, work.conflicts),
                Style::default().fg(DIRTY),
            ),
        ]));
        for file in work.files.iter().take(30) {
            let (marker, colour) = match file.kind {
                ChangeKind::Staged => ("+", CLEAN),
                ChangeKind::Unstaged => ("~", DIRTY),
                ChangeKind::Untracked => ("?", DIM),
                ChangeKind::Conflicted => ("!", TROUBLE),
            };
            lines.push(Line::from(vec![
                Span::styled(format!("    {marker} "), Style::default().fg(colour)),
                Span::raw(fmt::truncate(&file.path, 90)),
            ]));
        }
        if work.truncated || work.files.len() > 30 {
            lines.push(Line::from(Span::styled(
                "    … more",
                Style::default().fg(DIM),
            )));
        }
    }

    if let Some(err) = &repo.error {
        lines.push(Line::from(""));
        lines.push(Line::from(vec![
            label("error"),
            Span::styled(err.clone(), Style::default().fg(TROUBLE)),
        ]));
    }

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(ACCENT))
        .title(format!(" {} ", repo.slug()))
        .title_alignment(Alignment::Center);

    let scrollable = max_scroll(lines.len(), area);
    f.render_widget(
        Paragraph::new(lines)
            .block(block)
            .scroll((app.detail_scroll.min(scrollable), 0)),
        area,
    );
    scrollable
}

// ---------------------------------------------------------------------------

pub(super) fn pad(text: &str, width: usize) -> String {
    let len = text.chars().count();
    if len >= width {
        fmt::truncate(text, width)
    } else {
        format!("{text}{}", " ".repeat(width - len))
    }
}

/// A table cell, left-aligned. Unlike [`pad`] it always keeps the one-space
/// gutter, so a column dragged narrower than its content truncates rather
/// than running into the next one.
fn lcell(text: &str, width: usize) -> String {
    pad(&fmt::truncate(text, width.saturating_sub(1)), width)
}

/// A table cell, right-aligned, with the same guaranteed gutter.
fn rcell(text: &str, width: usize) -> String {
    rpad(&fmt::truncate(text, width.saturating_sub(1)), width)
}

fn rpad(text: &str, width: usize) -> String {
    let len = text.chars().count();
    if len >= width {
        fmt::truncate(text, width)
    } else {
        format!("{}{text} ", " ".repeat(width - len - 1))
    }
}

fn humanize_window(secs: u64) -> String {
    match secs {
        s if s < 3_600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h", s / 3_600),
        s if s < 604_800 => format!("{}d", s / 86_400),
        s if s < 2_592_000 => format!("{}w", s / 604_800),
        s => format!("{}mo", s / 2_592_000),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Head, RefsInfo};

    fn branch_width(layout: &TableLayout) -> usize {
        layout
            .columns
            .iter()
            .find(|(c, _)| *c == Column::Branch)
            .map(|(_, w)| *w)
            .unwrap()
    }

    // The screenshot this came from: a wide terminal, a REPO column half
    // empty, and `feature/theme-blocks` cut to `feature/…` because 95% of
    // the fleet sits on `develop`.
    #[test]
    fn a_long_branch_gets_its_room_when_the_repo_names_leave_it() {
        let columns = Column::defaults(true);
        let wants = ColumnWants {
            branch_typical: "develop".len() + 1,
            branch_longest: "feature/home-version-line".len() + 1,
            name: 40,
        };
        let layout = TableLayout::for_width(200, wants, &columns, &BTreeMap::new());
        assert_eq!(branch_width(&layout), wants.branch_longest);
    }

    // On a narrow terminal the repo names come first: the branch column
    // falls back to what most rows need, and the long one truncates.
    #[test]
    fn a_long_branch_still_truncates_when_the_repo_names_need_the_room() {
        let columns = Column::defaults(true);
        let wants = ColumnWants {
            branch_typical: "develop".len() + 1,
            branch_longest: "feature/home-version-line".len() + 1,
            name: 40,
        };
        let layout = TableLayout::for_width(130, wants, &columns, &BTreeMap::new());
        assert_eq!(branch_width(&layout), "develop".len() + 1);
    }

    #[test]
    fn no_branch_is_given_more_than_the_cap() {
        let wants = ColumnWants {
            branch_typical: 8,
            branch_longest: 80,
            name: 10,
        };
        let layout = TableLayout::for_width(300, wants, &Column::defaults(true), &BTreeMap::new());
        assert_eq!(branch_width(&layout), BRANCH_CAP);
    }

    fn width_of(layout: &TableLayout, column: Column) -> usize {
        layout
            .columns
            .iter()
            .find(|(c, _)| *c == column)
            .map(|(_, w)| *w)
            .unwrap()
    }

    fn develop_fleet() -> ColumnWants {
        ColumnWants {
            branch_typical: 8,
            branch_longest: 8,
            name: 30,
        }
    }

    // A dragged width replaces the built-in one -- including BRANCH's, which
    // would otherwise size itself to the names listed -- and REPO takes up
    // the difference, so everything right of it stays where it was.
    #[test]
    fn a_dragged_width_wins_and_repo_takes_up_the_difference() {
        let columns = Column::defaults(true);
        let before = TableLayout::for_width(200, develop_fleet(), &columns, &BTreeMap::new());
        let dragged = BTreeMap::from([(Column::Branch, 30), (Column::Group, 8)]);
        let after = TableLayout::for_width(200, develop_fleet(), &columns, &dragged);

        assert_eq!(width_of(&after, Column::Branch), 30);
        assert_eq!(width_of(&after, Column::Group), 8);
        assert_eq!(
            width_of(&after, Column::Repo),
            width_of(&before, Column::Repo) - (30 - width_of(&before, Column::Branch)) + (14 - 8)
        );
        let total: usize = after.columns.iter().map(|(_, w)| w).sum();
        assert_eq!(total, 200);
    }

    // Widths dragged out on a wide terminal give way on a narrow one, back
    // as far as their built-in widths, rather than pushing AGE off the edge.
    #[test]
    fn dragged_widths_give_way_on_a_narrow_terminal() {
        let columns = Column::defaults(true);
        let dragged = BTreeMap::from([(Column::Branch, 40), (Column::Tag, 30)]);
        let layout = TableLayout::for_width(150, develop_fleet(), &columns, &dragged);
        let total: usize = layout.columns.iter().map(|(_, w)| w).sum();
        assert_eq!(total, 150);
        assert_eq!(width_of(&layout, Column::Repo), REPO_MIN);
        // The wider one gave up the most.
        assert!(width_of(&layout, Column::Branch) < 40);
        assert!(width_of(&layout, Column::Tag) < 30);

        // Far too narrow for even the built-in widths: the dragged columns
        // stop at those, and the table is no worse off than with no drags.
        let tiny = TableLayout::for_width(90, develop_fleet(), &columns, &dragged);
        let plain = TableLayout::for_width(90, develop_fleet(), &columns, &BTreeMap::new());
        assert_eq!(width_of(&tiny, Column::Tag), width_of(&plain, Column::Tag));
        assert_eq!(
            width_of(&tiny, Column::Branch),
            width_of(&plain, Column::Branch)
        );
    }

    // Found by hand: TAG dragged to 54 on a wide terminal squeezed BRANCH
    // down to nothing once the window narrowed, and on the wide one it took
    // BRANCH's room as well as REPO's. Dragging one column costs REPO alone.
    #[test]
    fn dragging_one_column_leaves_branch_where_it_was() {
        let columns = Column::defaults(true);
        let wants = ColumnWants {
            branch_typical: 8,
            branch_longest: 26,
            name: 50,
        };
        let dragged = BTreeMap::from([(Column::Tag, 54)]);
        for width in [198, 118] {
            let plain = TableLayout::for_width(width, wants, &columns, &BTreeMap::new());
            let wide_tag = TableLayout::for_width(width, wants, &columns, &dragged);
            assert_eq!(
                width_of(&wide_tag, Column::Branch),
                width_of(&plain, Column::Branch),
                "at {width}"
            );
            assert!(width_of(&wide_tag, Column::Branch) > 0, "at {width}");
        }
    }

    // Left of REPO an edge resizes the column before it; right of REPO the
    // table hangs off the right border, so it resizes the column after.
    // Either way, the edge follows the mouse.
    #[test]
    fn each_edge_resizes_the_column_on_the_far_side_from_repo() {
        let columns = vec![Column::Group, Column::Repo, Column::Branch, Column::Age];
        let layout = TableLayout::for_width(100, develop_fleet(), &columns, &BTreeMap::new());
        let edges = layout.edges();
        let summary: Vec<(Column, i32)> = edges.iter().map(|e| (e.column, e.sign)).collect();
        assert_eq!(
            summary,
            vec![(Column::Group, 1), (Column::Branch, -1), (Column::Age, -1)]
        );
        // Each edge sits where the next column starts.
        assert_eq!(edges[0].x, 14);
        assert_eq!(edges[1].x, 14 + width_of(&layout, Column::Repo));
    }

    #[test]
    fn the_mouse_finds_an_edge_from_either_side_of_it() {
        let columns = vec![Column::Group, Column::Repo, Column::Age];
        let layout = TableLayout::for_width(100, develop_fleet(), &columns, &BTreeMap::new());
        // The table starts one in from the screen edge, inside its border, so
        // the GROUP|REPO edge is at screen column 15 and its gutter at 14.
        let area = Rect::new(0, 0, 102, 40);
        assert_eq!(
            edge_at(&layout, area, 14).map(|e| e.column),
            Some(Column::Group)
        );
        assert_eq!(
            edge_at(&layout, area, 15).map(|e| e.column),
            Some(Column::Group)
        );
        assert_eq!(edge_at(&layout, area, 13), None);
        assert_eq!(edge_at(&layout, area, 0), None);
    }

    // A terminal has no resize cursor, so the header marks the edge under
    // the mouse with a `│` in the gutter beside it.
    #[test]
    fn the_active_edge_is_marked_in_the_header() {
        let columns = vec![Column::Group, Column::Repo, Column::Ahead, Column::Behind];
        let layout = TableLayout::for_width(60, develop_fleet(), &columns, &BTreeMap::new());
        let plain = text(&header_line(&layout, None).spans);
        assert!(!plain.contains('│'));

        // GROUP's gutter is its own trailing space.
        let marked = text(&header_line(&layout, Some(1)).spans);
        assert_eq!(marked.chars().nth(13), Some('│'));
        assert_eq!(marked.chars().count(), plain.chars().count());

        // Right-aligned columns keep their gutter at the end too.
        let marked = text(&header_line(&layout, Some(3)).spans);
        let at = 14 + width_of(&layout, Column::Repo) + 5;
        assert_eq!(marked.chars().nth(at), Some('│'));
        assert_eq!(marked.chars().count(), plain.chars().count());
    }

    fn worktree(origin: &str, own: &str) -> RepoStatus {
        let mut repo = RepoStatus::new(
            format!("/p/grav/_worktrees/{own}").into(),
            "grav".into(),
            format!("_worktrees/{own}"),
        );
        repo.refs = Some(RefsInfo {
            head: Head::Branch("feature/theme-blocks".into()),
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
            worktree_of: Some(format!("/p/grav/{origin}").into()),
            jj: None,
        });
        repo
    }

    fn text(spans: &[Span]) -> String {
        spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn a_worktree_leads_with_the_repo_it_belongs_to() {
        let repo = worktree("grav-theme-kahuna", "kahuna-theme-blocks");
        let spans = name_spans(&repo, 50, Style::default());
        assert_eq!(
            text(&spans).trim_end(),
            "grav-theme-kahuna ↳ kahuna-theme-blocks"
        );
        assert_eq!(text(&spans).chars().count(), 50);
    }

    // The worktree's own name is the half that goes: the origin is what
    // says whose it is.
    #[test]
    fn a_narrow_cell_cuts_the_worktree_name_not_the_origin() {
        let repo = worktree("grav-theme-kahuna", "kahuna-theme-blocks");
        let spans = name_spans(&repo, 30, Style::default());
        assert_eq!(text(&spans).trim_end(), "grav-theme-kahuna ↳ kahuna-t…");
        assert_eq!(text(&spans).chars().count(), 30);

        let spans = name_spans(&repo, 20, Style::default());
        assert_eq!(text(&spans).trim_end(), "grav-theme-kahuna ↳");
        assert_eq!(text(&spans).chars().count(), 20);
    }

    #[test]
    fn a_main_checkout_is_just_its_name() {
        let repo = RepoStatus::new(
            "/p/grav/grav-plugin-api".into(),
            "grav".into(),
            "grav-plugin-api".into(),
        );
        assert_eq!(
            text(&name_spans(&repo, 20, Style::default())).trim_end(),
            "grav-plugin-api"
        );
    }
}
