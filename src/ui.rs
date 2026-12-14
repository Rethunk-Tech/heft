use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::io::{self, Write, stdout};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crossterm::cursor::Hide;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{EnterAlternateScreen, disable_raw_mode, enable_raw_mode};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Clear, Padding, Paragraph, Row, Table, Wrap};
use unicode_width::UnicodeWidthStr;

use crate::caps;
use crate::cli::Trend;
use crate::config::{self, View};
use crate::cpu;
use crate::explain;
use crate::glyph;
use crate::kgp;
use crate::mem;
use crate::num::{f64_of_usize, sat_u64, sat_usize};
use crate::once::{
    COLUMNS, Column, Columns, Filter, Sort, fmt_bytes, fmt_pct, haystack, hide_column,
    ident_haystack, keep_matches, keep_top, keep_users, sort_tree,
};
use crate::proc;
use crate::rules::Rules;
use crate::sixel;
use crate::types::{
    Error, Folder, HostTree, IdentNode, Metrics, ProcNode, folder_nproc, host_metrics, sum_idents,
    tree_host_nproc, user_metrics, user_nproc,
};

/// CPU and MEMORY. A machine with swap gets a third for it.
const HEADER_ROWS: u16 = 2;

/// Swap gets a row of its own (`tank_widths` says why it is not a tank), and a
/// swapless host -- `SwapTotal: 0` -- draws two.
fn header_rows(tree: &HostTree) -> u16 {
    HEADER_ROWS + u16::from(tree.swap.swap_total_bytes > 0)
}

/// What covers the table. One at a time, so opening one closes the other.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Overlay {
    None,
    /// `?`: the keys and the bar swatches.
    Help,
    /// `i`. Holds no data of its own: it is drawn from the selected row of the
    /// current frame, so it follows a re-sort or a new sample the way the
    /// highlight does rather than freezing a stale snapshot.
    Detail,
}

impl Overlay {
    /// `this`, or nothing if `this` is already open.
    fn toggled(self, this: Self) -> Self {
        if self == this { Self::None } else { this }
    }
}

struct App {
    tree: HostTree,
    cursor: usize,
    row_off: usize,
    row_vis: usize,
    expand: HashSet<String>,
    view: View,
    cols: Columns,
    filter_edit: bool,
    /// The last `/` text that compiled. Kept rather than recomputed per frame
    /// because a pattern is half-written for most of the keystrokes that make
    /// it: `app[` is not a regex, and dropping the filter for that frame would
    /// flash the whole tree back on screen between two characters. The footer
    /// says when the text on screen is not what is filtering.
    filter_re: Option<Filter>,
    /// Whether the text on screen compiles. The key handler already has the
    /// answer when it tries to replace `filter_re`, so the footer reads it
    /// instead of recompiling the pattern on every frame. Every site that
    /// edits the text goes through that one branch, which is what keeps this
    /// from going stale.
    filter_ok: bool,
    /// `g` is open: digits edit `goto`, Enter jumps, Esc cancels without quitting.
    goto_edit: bool,
    goto: String,
    /// Row id to pin after `handle_key`. Goto expands ancestors that are not
    /// in the current `rows`, so copying `rows[cursor].id` would drop the jump.
    /// `run_loop` consumes it once.
    want_id: Option<String>,
    col_off: u16,
    status: String,
    overlay: Overlay,
    /// When `p` froze the table, or `None` when it is live. Sampling carries on
    /// underneath, so unpausing shows the current machine rather than replaying
    /// a backlog; this only stops the swap into `tree`. Sorting, filtering,
    /// expanding and `i` all keep working on the held tree, which is the point
    /// of freezing it.
    paused: Option<Instant>,
    /// Recent values of the sort metric per row id, oldest first, for the
    /// `spark` column. Only the TUI has this: `--once` and `--json` take two
    /// walks, so there is no history for them to draw.
    ///
    /// Cleared when the sort column changes, because the buffer would
    /// otherwise hold two metrics in different units and draw them as one
    /// picture. Rows that stop appearing are dropped on the same pass that
    /// records, so an exited process does not hold a buffer for the run.
    history: HashMap<String, VecDeque<f64>>,
    /// Present only when TREND is drawn with the kitty protocol: the image in
    /// flight, and what it costs to keep it in step. `None` is the ordinary character ramp.
    kgp: Option<kgp::Kgp>,
    trend: Trend,
    /// A sixel image and the escape that places it, built during `draw` and
    /// written after ratatui has flushed -- sixel paints over cells rather
    /// than into them, so it has to go last.
    sixel_out: Option<String>,
    /// The sort label `history` was collected under, so a change to it can
    /// clear the buffers rather than mixing units.
    sorted_by: String,
    /// Cells TREND was last drawn with, which is also how many samples each
    /// `history` buffer keeps: the column takes the table's spare width, so
    /// this moves with the terminal and with what is hidden.
    trend_w: usize,
}

/// Foreground colour the TREND cells carry under `--trend sixel`, so the
/// rectangle they occupy can be read back out of the rendered frame. The cells
/// themselves are spaces, so it is never seen; reading the frame back keeps
/// ratatui's layout the one place that decides where the column landed.
const SIXEL_MARK: Color = Color::Rgb(0, 0, 1);

/// The narrowest TREND is drawn, and the depth `history` starts at before the
/// first frame has measured the table.
const TREND: usize = 9;

/// The widest TREND is drawn. Uncapped, a table with a few columns hidden
/// would give it every spare cell, history nobody reads across, taken from the
/// name column beside it.
const TREND_MAX: u16 = 30;

/// Turn what the terminal answered into what to draw.
///
/// The kitty protocol ties its image to the cell grid, so it survives a
/// scroll without repainting, and where the terminal is on this machine its
/// pixels go through shared memory and cost tens of bytes a frame. That makes
/// it the first choice locally. Over ssh the same transport has to send every
/// pixel inline, far more than sixel sends, because a line is mostly empty and
/// sixel run-length-encodes the empty part. So where the terminal is at the
/// other end of a connection and offers sixel, sixel wins.
const fn resolve_trend(caps: caps::Caps, remote: bool) -> Trend {
    match (caps.kitty, caps.sixel, remote) {
        (true, true, true) | (false, true, _) => Trend::Sixel,
        (true, _, _) => Trend::Kitty,
        (false, false, _) => Trend::Chars,
    }
}

/// # Errors
///
/// Returns an error if the terminal cannot enter or leave raw mode, the sampler
/// thread cannot be spawned, a frame cannot be drawn, or a view save fails.
pub fn run(
    interval: Duration,
    pss_interval: Duration,
    view: View,
    trend: Trend,
) -> Result<(), Error> {
    // Resolve columns before the alternate screen: a warning about a stale
    // hide entry printed after it would be wiped on the first frame.
    let cols = Columns::for_tui(&view);
    // The same for a rules.d file skipped as malformed: the sampler thread
    // reuses this load, and would otherwise print its warning into the
    // alternate screen.
    crate::rules::Rules::load();
    // Before raw mode, so the guard captures the settings it will have to put
    // back, and covers the window from here to the teardown below.
    crate::tty::guard();
    enable_raw_mode()?;
    let mut out = stdout();
    // Cleared and homed: a terminal that ignores ?1049 draws over the main
    // screen, and heft's spaces would leave the old contents showing through.
    execute!(
        out,
        EnterAlternateScreen,
        crossterm::terminal::Clear(crossterm::terminal::ClearType::All),
        crossterm::cursor::MoveTo(0, 0),
        Hide
    )?;
    // After raw mode and inside the alternate screen: the reply would
    // otherwise be line-buffered and echoed, and any terminal that prints the
    // query instead of answering it has that wiped by the first frame.
    let trend = if trend == Trend::Auto {
        let resolved = resolve_trend(caps::probe(), kgp::is_remote());
        caps::drain();
        resolved
    } else {
        trend
    };
    let backend = CrosstermBackend::new(out);
    let mut terminal = Terminal::new(backend)?;
    let result = run_loop(&mut terminal, interval, pss_interval, view, cols, trend);
    disable_raw_mode()?;
    let mut out = io::stdout();
    out.write_all(crate::tty::RESTORE)?;
    out.flush()?;
    // Disarm only once the terminal is genuinely back, or a signal arriving
    // during teardown would write escape codes over a shell prompt.
    crate::tty::released();
    result
}

fn run_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    interval: Duration,
    pss_interval: Duration,
    view: View,
    cols: Columns,
    trend: Trend,
) -> Result<(), Error> {
    let slot = Arc::new(Mutex::new(None));
    let stalls = Arc::new(AtomicBool::new(crate::once::samples_cgroup(&cols, &view)));
    let _sampler = proc::spawn_sampler(interval, pss_interval, slot.clone(), stalls.clone())?;
    let tree = proc::placeholder_tree();
    let filter_re = Filter::new(&view.filter);
    let filter_ok = filter_re.is_some();
    let mut app = App {
        expand: default_expand(),
        tree,
        cursor: 0,
        row_off: 0,
        row_vis: 1,
        view,
        cols,
        filter_edit: false,
        filter_re,
        filter_ok,
        goto_edit: false,
        goto: String::new(),
        want_id: None,
        col_off: 0,
        status: String::new(),
        overlay: Overlay::None,
        paused: None,
        history: HashMap::new(),
        kgp: (trend == Trend::Kitty).then(kgp::Kgp::new),
        trend,
        sixel_out: None,
        sorted_by: String::new(),
        trend_w: TREND,
    };
    // The highlight is this id, not `cursor`'s slot: PSS desc (the default)
    // reshuffles the flattened list every sample, and so do the sort keys, `/`,
    // `--top`, and expand/collapse.
    let mut cursor_id = String::from("host");
    let mut fresh = true;
    let mut input = true;
    let mut rows = Vec::new();
    let mut drawn_clock = None;
    loop {
        // The `i` pane shows the stall figures whatever the columns are.
        stalls.store(
            crate::once::samples_cgroup(&app.cols, &app.view) || app.overlay == Overlay::Detail,
            Ordering::Relaxed,
        );
        let clock = pause_clock(app.paused);
        if should_draw(input || fresh, clock, drawn_clock) {
            input = false;
            drawn_clock = clock;
            // Re-sorting an already ordered tree each frame is what lets the
            // sort keys reorder every level without re-sampling.
            sort_tree(
                &mut app.tree,
                Sort::from_label(&app.view.sort),
                app.view.desc,
            );
            rows = flatten(&app.tree, &app.expand, &app.view, app.filter_re.as_ref());
            // Once per published sample, not once per frame: a redraw for a
            // keypress is not a new measurement.
            if std::mem::take(&mut fresh) {
                record_history(&mut app, &rows);
            }
            app.cursor = remap_cursor(&rows, &cursor_id);
            app.row_vis = table_body_rows(terminal.size()?.height, header_rows(&app.tree));
            app.row_off = follow_viewport(app.cursor, app.row_off, app.row_vis, rows.len());
            terminal.draw(|f| draw(f, &mut app, &rows))?;
            // Last, and on every draw: a cell ratatui rewrites erases the
            // pixels over it. The `sixel` module doc says why that is affordable.
            if let Some(px) = app.sixel_out.take() {
                let mut out = io::stdout();
                out.write_all(px.as_bytes())?;
                out.flush()?;
            }
        }
        // Any event, not only a key press: a resize must redraw too.
        if event::poll(Duration::from_millis(50))? {
            input = true;
            if let Event::Key(k) = event::read()?
                && k.kind == KeyEventKind::Press
                && handle_key(&mut app, k.code, k.modifiers, &rows)?
            {
                break;
            }
        }
        // After `j`/`k` (and after a gone row landed on its parent) pin the
        // id we will look up on the next flatten, not the one we arrived with.
        // `want_id` wins once: goto expands a row the current `rows` do not
        // contain, so pinning from `rows[cursor]` would throw the jump away.
        if let Some(id) = app.want_id.take() {
            cursor_id = id;
        } else if let Some(r) = rows.get(app.cursor) {
            cursor_id.clone_from(&r.id);
        }
        // Taken even while paused, so the sampler's slot never backs up and
        // unpausing shows the machine as it is rather than as it was.
        if let Some(tree) = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            && app.paused.is_none()
        {
            app.tree = tree;
            keep_users(&mut app.tree, &app.view.users);
            prune_expand(&app.tree, &mut app.expand);
            fresh = true;
        }
    }
    if let Some(k) = app.kgp.as_mut() {
        k.teardown(&mut io::stdout());
    }
    Ok(())
}

/// The whole seconds the `PAUSED` footer prints, or `None` when live.
fn pause_clock(paused: Option<Instant>) -> Option<u64> {
    paused.map(|since| since.elapsed().as_secs())
}

/// Whether the loop draws this pass: on input or a new sample, or when the
/// `PAUSED` footer's seconds have moved. Nothing else on screen changes on its
/// own, so an idle screen costs no redraws between samples.
fn should_draw(changed: bool, clock: Option<u64>, drawn_clock: Option<u64>) -> bool {
    changed || clock != drawn_clock
}

fn default_expand() -> HashSet<String> {
    let mut s = HashSet::new();
    s.insert("host".into());
    let me = cpu::euid();
    s.insert(format!("user:{me}"));
    s.insert(format!("user:{me}/apps"));
    s.insert(format!("user:{me}/containers"));
    s
}

struct Flat {
    id: String,
    depth: u16,
    name: String,
    nproc: u32,
    metrics: Metrics,
    expandable: bool,
    /// See `TableRow::trimmable`: Host, Users and folder headers are the shape
    /// of the tree, not candidates for `--top`.
    trimmable: bool,
    /// See `TableRow::search`. A collapsed row has no process rows beneath it
    /// to match, so an identity carries the argv and working directory of its
    /// whole subtree or `/` would only reach what happens to be expanded.
    search: Option<String>,
}

fn flatten(
    tree: &HostTree,
    expand: &HashSet<String>,
    view: &View,
    filter: Option<&Filter>,
) -> Vec<Flat> {
    // Resolved before the walk: the filter haystack is built only for a tick
    // that searches it.
    let filter = filter.filter(|_| !view.filter.is_empty());
    let deep = filter.is_some();
    let mut rows = Vec::new();
    let host_n = tree_host_nproc(tree);
    rows.push(Flat {
        id: "host".into(),
        depth: 0,
        name: "Host".into(),
        nproc: host_n,
        metrics: host_metrics(tree),
        expandable: true,
        trimmable: false,
        search: None,
    });
    if expand.contains("host") {
        for user in &tree.users {
            let uid = user.uid;
            let id = format!("user:{uid}");
            rows.push(Flat {
                id: id.clone(),
                depth: 1,
                name: user.name.clone(),
                nproc: user_nproc(user),
                metrics: user_metrics(user),
                expandable: true,
                trimmable: false,
                search: None,
            });
            if expand.contains(&id) {
                for (slug, title, idents) in [
                    ("apps", Folder::Applications.title(), &user.applications),
                    (
                        "services",
                        Folder::UserServices.title(),
                        &user.user_services,
                    ),
                    (
                        "agents",
                        Folder::AgentSessions.title(),
                        &user.agent_sessions,
                    ),
                    ("containers", Folder::Containers.title(), &user.containers),
                ] {
                    push_folder(
                        &mut rows,
                        expand,
                        2,
                        &format!("user:{uid}/{slug}"),
                        title,
                        idents,
                        deep,
                    );
                }
            }
        }
        for (id, title, idents) in [
            (
                "host/containers",
                Folder::Containers.title(),
                &tree.containers,
            ),
            ("host/system", Folder::System.title(), &tree.system),
        ] {
            push_folder(&mut rows, expand, 1, id, title, idents, deep);
        }
    }
    if let Some(filter) = filter {
        keep_rows(&mut rows, filter);
    }
    if let Some(n) = view.top {
        keep_top(&mut rows, n, |r| (r.depth, r.trimmable));
    }
    rows
}

/// Append this sample's sort-metric value for every visible row, and forget
/// the rows that are gone. Keyed by `Flat::id`, so a row keeps its history
/// across a re-sort or a filter but a genuinely different row never inherits
/// one.
fn record_history(app: &mut App, rows: &[Flat]) {
    let sort = Sort::from_label(&app.view.sort);
    // Two metrics in one buffer would be drawn as one picture, so changing
    // what is measured starts the measurement again.
    if app.sorted_by != sort.label() {
        app.history.clear();
        app.sorted_by = sort.label().to_string();
    }
    // A set, not a scan of `rows` per entry: the scan is quadratic.
    let live: HashSet<&str> = rows.iter().map(|r| r.id.as_str()).collect();
    app.history.retain(|id, _| live.contains(id.as_str()));
    for r in rows {
        let v = sort.value(r.nproc, &r.metrics).unwrap_or(0.0);
        let buf = app.history.entry(r.id.clone()).or_default();
        while buf.len() >= app.trend_w.max(1) {
            buf.pop_front();
        }
        buf.push_back(v);
    }
}

/// What a full-height mark stands for this tick: the metric's own full scale
/// where it has one, else the heaviest history among the rows that are
/// entries rather than totals.
///
/// `Flat::trimmable` is the same "is this an entry" test `--top` uses, and it
/// is what keeps Host out of it: Host is the sum of the machine, so scaling
/// against it would draw every real row flat along the bottom.
///
/// Zero when nothing has a figure yet, which `spark` and `paint` both read as
/// "put the mark on the floor".
fn trend_scale(sort: Sort, rows: &[Flat], history: &HashMap<String, VecDeque<f64>>) -> f64 {
    if let Some(full) = sort.trend_full() {
        return full;
    }
    rows.iter()
        .filter(|r| r.trimmable)
        .filter_map(|r| history.get(&r.id))
        .flat_map(|b| b.iter().copied())
        .fold(0.0_f64, f64::max)
}

/// A row's recent history as rising blocks against `full`, not against the
/// row's own peak.
///
/// Its own peak is what this did first, and it made most of the column solid:
/// a row sitting flat at 2% had every sample equal to its own maximum, so it
/// drew nine full-height blocks, while a row flat at zero drew a line along
/// the bottom. "Flat and idle" and "flat and busy" came out as opposites, and
/// no two rows could be compared at all.
///
/// Zero to the lowest step rather than to a blank: a row that has been at zero
/// throughout has a history, and it is flat. A row with no history at all --
/// one that has just appeared -- gets an empty cell, which is heft's blank:
/// no figure exists yet.
fn spark(buf: Option<&VecDeque<f64>>, full: f64) -> String {
    let Some(buf) = buf.filter(|b| !b.is_empty()) else {
        return String::new();
    };
    let ramp = glyph::spark_ramp();
    if full.is_nan() || full <= 0.0 {
        // Nothing on screen has a figure yet, so every row is on the floor
        // rather than dividing by it.
        return ramp[0].to_string().repeat(buf.len());
    }
    let top = f64_of_usize(ramp.len() - 1);
    buf.iter()
        .map(|v| {
            if v.is_nan() || *v <= 0.0 {
                return ramp[0];
            }
            let step = ((v / full).min(1.0) * top).round();
            ramp[sat_usize(step).min(ramp.len() - 1)]
        })
        .collect()
}

fn keep_rows(rows: &mut Vec<Flat>, filter: &Filter) {
    keep_matches(rows, filter, |r| {
        (r.depth, r.search.as_deref().unwrap_or(r.name.as_str()))
    });
}

fn push_folder(
    rows: &mut Vec<Flat>,
    expand: &HashSet<String>,
    depth: u16,
    id: &str,
    title: &str,
    idents: &[IdentNode],
    deep: bool,
) {
    rows.push(Flat {
        id: id.to_string(),
        depth,
        name: format!("{title} ({})", idents.len()),
        nproc: folder_nproc(idents),
        metrics: sum_idents(idents),
        expandable: !idents.is_empty(),
        trimmable: false,
        search: None,
    });
    if idents.is_empty() || !expand.contains(id) {
        return;
    }
    for ident in idents {
        let iid = format!("{id}/{}", ident.id);
        rows.push(Flat {
            id: iid.clone(),
            depth: depth + 1,
            name: ident.title(),
            nproc: ident.nproc,
            metrics: ident.metrics.clone(),
            expandable: true,
            trimmable: true,
            search: deep.then(|| ident_haystack(ident)),
        });
        if !expand.contains(&iid) {
            continue;
        }
        for member in &ident.containers {
            let mid = format!("{iid}/m/{}", member.id);
            rows.push(Flat {
                id: mid.clone(),
                depth: depth + 2,
                name: member.id.clone(),
                nproc: member.nproc,
                metrics: member.metrics.clone(),
                expandable: true,
                trimmable: true,
                search: deep.then(|| haystack(&member.id, &member.processes)),
            });
            if expand.contains(&mid) {
                push_procs(rows, expand, depth + 3, &mid, &member.processes, deep);
            }
        }
        for inst in &ident.instances {
            let sid = format!("{iid}/i/{}", inst.key);
            // The row's only instance is named after the unit the row already
            // names: its processes go directly under the row. The id is
            // unchanged, so a pid still resolves to its row.
            if ident.lone_instance_repeats_id() {
                push_procs(rows, expand, depth + 2, &sid, &inst.processes, deep);
                continue;
            }
            rows.push(Flat {
                id: sid.clone(),
                depth: depth + 2,
                name: inst.key.clone(),
                nproc: inst.nproc,
                metrics: inst.metrics.clone(),
                expandable: true,
                trimmable: true,
                search: deep.then(|| haystack(&inst.key, &inst.processes)),
            });
            if expand.contains(&sid) {
                push_procs(rows, expand, depth + 3, &sid, &inst.processes, deep);
            }
        }
    }
}

fn push_procs(
    rows: &mut Vec<Flat>,
    expand: &HashSet<String>,
    depth: u16,
    prefix: &str,
    procs: &[ProcNode],
    deep: bool,
) {
    for p in procs {
        let id = format!("{prefix}/p/{}", p.pid);
        let name = format!("{} [{}]", p.name, p.pid);
        rows.push(Flat {
            id: id.clone(),
            depth,
            search: deep.then(|| haystack(&name, std::slice::from_ref(p))),
            name,
            nproc: 1,
            metrics: p.metrics.clone(),
            expandable: !p.children.is_empty(),
            trimmable: true,
        });
        if expand.contains(&id) {
            push_procs(rows, expand, depth + 1, &id, &p.children, deep);
        }
    }
}

/// A key while `/` is open: it edits the pattern, and nothing else binds.
fn edit_filter(app: &mut App, code: KeyCode) {
    let before = app.view.filter.clone();
    match code {
        KeyCode::Esc => {
            app.filter_edit = false;
            app.view.filter.clear();
        }
        KeyCode::Enter => app.filter_edit = false,
        KeyCode::Backspace => {
            app.view.filter.pop();
        }
        KeyCode::Char(c) => {
            app.view.filter.push(c);
        }
        _ => {}
    }
    // Only replace it when the new text compiles; `App::filter_re` says why.
    if app.view.filter != before {
        let compiled = Filter::new(&app.view.filter);
        app.filter_ok = compiled.is_some();
        if let Some(f) = compiled {
            app.filter_re = Some(f);
        }
    }
}

/// A key while `g` is open: digits and Backspace only. Esc cancels without quitting.
fn edit_goto(app: &mut App, code: KeyCode) {
    match code {
        KeyCode::Esc => {
            app.goto_edit = false;
            app.goto.clear();
        }
        KeyCode::Enter => {
            app.goto_edit = false;
            apply_goto(app);
        }
        KeyCode::Backspace => {
            app.goto.pop();
        }
        KeyCode::Char(c) if c.is_ascii_digit() => app.goto.push(c),
        _ => {}
    }
}

fn apply_goto(app: &mut App) {
    let raw = std::mem::take(&mut app.goto);
    let Ok(pid) = raw.parse::<u32>() else {
        app.status = if raw.is_empty() {
            "pid not found".into()
        } else {
            format!("pid {raw} not found")
        };
        return;
    };
    let mut ancestors = Vec::new();
    let Some(id) = pid_row_id(&app.tree, pid, &mut ancestors) else {
        app.status = format!("pid {pid} not found");
        return;
    };
    for a in ancestors {
        app.expand.insert(a);
    }
    app.want_id = Some(id);
    app.status.clear();
}

fn pid_row_id(tree: &HostTree, pid: u32, ancestors: &mut Vec<String>) -> Option<String> {
    ancestors.push("host".into());
    for user in &tree.users {
        let uid = user.uid;
        ancestors.push(format!("user:{uid}"));
        for (slug, idents) in [
            ("apps", user.applications.as_slice()),
            ("services", user.user_services.as_slice()),
            ("agents", user.agent_sessions.as_slice()),
            ("containers", user.containers.as_slice()),
        ] {
            let folder = format!("user:{uid}/{slug}");
            ancestors.push(folder.clone());
            if let Some(id) = pid_in_idents(&folder, idents, pid, ancestors) {
                return Some(id);
            }
            ancestors.pop();
        }
        ancestors.pop();
    }
    for (folder, idents) in [
        ("host/containers", tree.containers.as_slice()),
        ("host/system", tree.system.as_slice()),
    ] {
        ancestors.push(folder.into());
        if let Some(id) = pid_in_idents(folder, idents, pid, ancestors) {
            return Some(id);
        }
        ancestors.pop();
    }
    None
}

fn pid_in_idents(
    folder: &str,
    idents: &[IdentNode],
    pid: u32,
    ancestors: &mut Vec<String>,
) -> Option<String> {
    for ident in idents {
        let iid = format!("{folder}/{}", ident.id);
        ancestors.push(iid.clone());
        for member in &ident.containers {
            let mid = format!("{iid}/m/{}", member.id);
            ancestors.push(mid.clone());
            if let Some(id) = pid_in_procs(&mid, &member.processes, pid, ancestors) {
                return Some(id);
            }
            ancestors.pop();
        }
        for inst in &ident.instances {
            let sid = format!("{iid}/i/{}", inst.key);
            ancestors.push(sid.clone());
            if let Some(id) = pid_in_procs(&sid, &inst.processes, pid, ancestors) {
                return Some(id);
            }
            ancestors.pop();
        }
        ancestors.pop();
    }
    None
}

fn pid_in_procs(
    prefix: &str,
    procs: &[ProcNode],
    pid: u32,
    ancestors: &mut Vec<String>,
) -> Option<String> {
    for p in procs {
        let id = format!("{prefix}/p/{}", p.pid);
        if p.pid == pid {
            return Some(id);
        }
        ancestors.push(id.clone());
        if let Some(hit) = pid_in_procs(&id, &p.children, pid, ancestors) {
            return Some(hit);
        }
        ancestors.pop();
    }
    None
}

fn jump_match(app: &mut App, rows: &[Flat], back: bool) {
    if app.view.filter.is_empty() {
        return;
    }
    let Some(filter) = app.filter_re.as_ref() else {
        return;
    };
    let hits: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, r)| {
            r.trimmable && filter.matches(r.search.as_deref().unwrap_or(r.name.as_str()))
        })
        .map(|(i, _)| i)
        .collect();
    let Some(&first) = hits.first() else {
        return;
    };
    let next = if back {
        hits.iter()
            .rev()
            .find(|&&i| i < app.cursor)
            .copied()
            .unwrap_or(*hits.last().unwrap_or(&first))
    } else {
        hits.iter()
            .find(|&&i| i > app.cursor)
            .copied()
            .unwrap_or(first)
    };
    app.cursor = next;
    app.want_id = Some(rows[next].id.clone());
}

fn prune_expand(tree: &HostTree, expand: &mut HashSet<String>) {
    let mut live = HashSet::new();
    expand_tree(tree, &mut live);
    live.extend(default_expand());
    expand.retain(|id| live.contains(id));
}

fn expand_tree(tree: &HostTree, expand: &mut HashSet<String>) {
    expand.insert("host".into());
    for user in &tree.users {
        let uid = user.uid;
        expand.insert(format!("user:{uid}"));
        for (slug, idents) in [
            ("apps", user.applications.as_slice()),
            ("services", user.user_services.as_slice()),
            ("agents", user.agent_sessions.as_slice()),
            ("containers", user.containers.as_slice()),
        ] {
            let folder = format!("user:{uid}/{slug}");
            expand_idents(&folder, idents, expand);
        }
    }
    for (folder, idents) in [
        ("host/containers", tree.containers.as_slice()),
        ("host/system", tree.system.as_slice()),
    ] {
        expand_idents(folder, idents, expand);
    }
}

fn expand_idents(folder: &str, idents: &[IdentNode], expand: &mut HashSet<String>) {
    if idents.is_empty() {
        return;
    }
    expand.insert(folder.to_string());
    for ident in idents {
        let iid = format!("{folder}/{}", ident.id);
        expand.insert(iid.clone());
        for member in &ident.containers {
            let mid = format!("{iid}/m/{}", member.id);
            expand.insert(mid.clone());
            expand_procs(&mid, &member.processes, expand);
        }
        for inst in &ident.instances {
            let sid = format!("{iid}/i/{}", inst.key);
            expand.insert(sid.clone());
            expand_procs(&sid, &inst.processes, expand);
        }
    }
}

fn expand_procs(prefix: &str, procs: &[ProcNode], expand: &mut HashSet<String>) {
    for p in procs {
        let id = format!("{prefix}/p/{}", p.pid);
        if !p.children.is_empty() {
            expand.insert(id.clone());
            expand_procs(&id, &p.children, expand);
        }
    }
}

/// `s` reports a write failure in the footer rather than leaving the TUI:
/// the terminal is restored either way, but quitting is not how a full disk
/// or a permissioned config dir is corrected.
fn view_save_status(result: Result<(), Error>) -> String {
    match result {
        Ok(()) => format!("saved {}", config::view_path().display()),
        Err(e) => format!("save failed: {e}"),
    }
}

fn handle_key(
    app: &mut App,
    code: KeyCode,
    mods: KeyModifiers,
    rows: &[Flat],
) -> Result<bool, Error> {
    // Raw mode turns ISIG off, so the terminal never raises SIGINT and heft
    // has to answer Ctrl-C itself. Without it, every modified key falls
    // through: Ctrl-C cycles the sort column, Ctrl-D reverses the direction,
    // and Ctrl-S writes view.json without the user ever pressing `s`. One guard rather than a
    // check per arm, so a binding added later cannot reintroduce it.
    //
    // SHIFT is deliberately not here: a capital is how you type one.
    if mods.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) {
        return Ok(mods.contains(KeyModifiers::CONTROL) && code == KeyCode::Char('c'));
    }
    if app.filter_edit {
        edit_filter(app, code);
        return Ok(false);
    }
    if app.goto_edit {
        edit_goto(app, code);
        return Ok(false);
    }
    if matches!(code, KeyCode::Char('?') | KeyCode::F(1)) {
        app.overlay = app.overlay.toggled(Overlay::Help);
        return Ok(false);
    }
    if code == KeyCode::Char('i') {
        app.overlay = app.overlay.toggled(Overlay::Detail);
        return Ok(false);
    }
    if app.overlay != Overlay::None && code == KeyCode::Esc {
        app.overlay = Overlay::None;
        return Ok(false);
    }
    if code == KeyCode::Char('p') {
        app.paused = match app.paused {
            Some(_) => None,
            None => Some(Instant::now()),
        };
        return Ok(false);
    }
    match code {
        KeyCode::Char('q') | KeyCode::Esc => return Ok(true),
        KeyCode::Char('/') => app.filter_edit = true,
        KeyCode::Char('g') => {
            app.goto_edit = true;
            app.goto.clear();
        }
        KeyCode::Char('n') => jump_match(app, rows, false),
        KeyCode::Char('N') => jump_match(app, rows, true),
        KeyCode::Char('E') => expand_tree(&app.tree, &mut app.expand),
        KeyCode::Char('c') => app.expand = default_expand(),
        KeyCode::Char('s' | 'S') => app.status = view_save_status(config::save_view(&app.view)),
        KeyCode::Char('d') => app.view.desc = !app.view.desc,
        KeyCode::Char('H') => {
            let label = app.view.sort.clone();
            let next = Sort::from_label(&label).step(&app.cols, false);
            if hide_column(&mut app.view, &label) {
                refresh_columns(app);
                if app.cols.iter().all(|c| c.label != app.view.sort) {
                    app.view.sort = next.label().into();
                }
                app.status = format!("hidden {label}");
            } else {
                app.status = "name cannot be hidden".into();
            }
        }
        KeyCode::Char('u' | 'U') => {
            if let Some(label) = app.view.hide_columns.pop() {
                refresh_columns(app);
                app.status = format!("shown {label}");
            }
        }
        KeyCode::Up | KeyCode::Char('k') => app.cursor = app.cursor.saturating_sub(1),
        KeyCode::Down | KeyCode::Char('j') => {
            if app.cursor + 1 < rows.len() {
                app.cursor += 1;
            }
        }
        // `[` `]` because some terminals never deliver Shift-arrow: Konsole
        // binds it to tab switching, the Linux console sends a bare arrow, and
        // rxvt's `ESC [ c` / `ESC [ d` is a parse error crossterm drops.
        KeyCode::Left | KeyCode::Right | KeyCode::Char('[' | ']')
            if mods.contains(KeyModifiers::SHIFT) || matches!(code, KeyCode::Char(_)) =>
        {
            let back = matches!(code, KeyCode::Left | KeyCode::Char('['));
            app.view.sort = Sort::from_label(&app.view.sort)
                .step(&app.cols, back)
                .label()
                .into();
        }
        KeyCode::Left | KeyCode::Char('h') => app.col_off = app.col_off.saturating_sub(1),
        KeyCode::Right | KeyCode::Char('l') => app.col_off = app.col_off.saturating_add(1),
        KeyCode::Char(' ') | KeyCode::Enter => {
            if let Some(r) = rows.get(app.cursor)
                && r.expandable
                && !app.expand.insert(r.id.clone())
            {
                app.expand.remove(&r.id);
            }
        }
        KeyCode::PageUp => app.cursor = app.cursor.saturating_sub(app.row_vis.max(1)),
        KeyCode::PageDown => {
            app.cursor = (app.cursor + app.row_vis.max(1)).min(rows.len().saturating_sub(1));
        }
        KeyCode::Home => app.cursor = 0,
        KeyCode::End => app.cursor = rows.len().saturating_sub(1),
        _ => {}
    }
    Ok(false)
}

fn refresh_columns(app: &mut App) {
    app.cols = Columns::for_tui(&app.view);
}

/// The columns `←` / `→` scroll: every one past `skip`, plus `name`, which
/// stays put because it is the only column saying whose figures these are.
fn scrolled(cols: &Columns, skip: usize) -> Vec<&'static Column> {
    let mut k = 0;
    cols.iter()
        .filter(|c| {
            if c.label == "name" {
                return true;
            }
            k += 1;
            k > skip
        })
        .collect()
}

/// How many of `cols` fit in `avail` at their full width, and the width
/// those take.
///
/// ratatui clips a cell that runs out of room, so a narrow terminal would draw
/// `20.1G` as `2` and `548.5` as `5` with nothing to say they had been cut —
/// heft showing a figure that is wrong, which is the one thing every other
/// rule in it avoids. A column is either drawn whole or not drawn, and
/// `←` / `→` reach the ones left off, which is what those keys are for.
///
/// At least one column always survives. The name column is a label rather than
/// a figure, so a cut name misleads nobody; `once::trunc` already ellipsises
/// it.
fn columns_that_fit(cols: &[&Column], avail: u16) -> (usize, u16) {
    // ratatui's default spacing between two columns.
    const SPACING: u16 = 1;
    let mut used = 0u16;
    let mut n = 0usize;
    for (i, c) in cols.iter().enumerate() {
        let need = if i == 0 { c.width } else { c.width + SPACING };
        if used + need > avail {
            break;
        }
        used += need;
        n += 1;
    }
    (n.max(1), used)
}

/// A cgroup stalled for this share of an interval is contending for the
/// resource rather than merely using it. Below it the figure is ordinary
/// scheduling noise, and marking it would train the eye to ignore the mark.
const STALL_ALARM: f64 = 20.0;

/// Whether this column's figure, on this row, says the row is in trouble.
///
/// `%CORE` reads a stalled cgroup as quiet, so nothing else on the row
/// distinguishes a cgroup stuck waiting on the disk from an idle one.
fn alarming(label: &str, m: &Metrics) -> bool {
    crate::once::COLUMNS
        .iter()
        .find(|c| c.label == label && c.stall)
        .and_then(|c| (c.key?)(0, m))
        .is_some_and(|v| v >= STALL_ALARM)
}

/// Red where there is colour, reverse video where there is not -- the same
/// fallback the sort header already uses, so the mark survives `NO_COLOR`,
/// a pipe, and a monochrome terminal. Reverse also costs no column width,
/// which a marker character would: `CPU ST` is six wide and `100.0` is five.
fn alarm_style() -> Style {
    if colored() {
        Style::default().fg(Color::Red)
    } else {
        Style::default().add_modifier(Modifier::REVERSED)
    }
}

/// Every header stays bold; the sort column is reversed so it is still marked
/// when `NO_COLOR` drops hue. The cursor row already uses reverse, so this is
/// the same highlight, on the one cell the sort is talking about.
fn sort_header<'a>(cols: impl Iterator<Item = &'a Column>, sort: &str) -> Row<'static> {
    Row::new(cols.map(|c| {
        let cell = Cell::from(c.header);
        if c.label == sort {
            cell.style(Style::default().add_modifier(Modifier::REVERSED))
        } else {
            cell
        }
    }))
    .style(Style::default().add_modifier(Modifier::BOLD))
}

/// The image both image transports draw, or `None` where one cannot be made:
/// a terminal that reports no pixel size, an absurd cell, an empty table.
///
/// One image for the whole column: the protocol's row diacritics index into
/// it, so nine cells of one band cost the same escape as the whole table. The
/// row range is known here and nowhere else, which is why this runs from
/// `draw` rather than from the loop.
fn trend_image(
    app: &App,
    rows: &[Flat],
    start: usize,
    end: usize,
    full: f64,
) -> Option<kgp::Image> {
    let cell = kgp::cell_px()?;
    let bands: Vec<Option<&VecDeque<f64>>> = rows[start..end]
        .iter()
        .map(|r| r.trimmable.then(|| app.history.get(&r.id)).flatten())
        .collect();
    if bands.is_empty() || bands.len() > kgp::MAX_BANDS {
        return None;
    }
    kgp::paint(
        &bands,
        u32::try_from(app.trend_w).ok()?,
        cell,
        trend_colour(),
        full,
    )
}

/// The cyan the CPU bar's `usr` segment already uses, and a neutral grey under
/// `NO_COLOR` -- an image is the one thing in heft that cannot fall back to a
/// fill character, so it answers the variable directly.
fn trend_colour() -> [u8; 3] {
    if colored() {
        [0x00, 0xaf, 0xd7]
    } else {
        [0xbc, 0xbc, 0xbc]
    }
}

/// The top-left cell of the marked TREND column, read back out of the frame
/// ratatui just filled. Computing it instead would be a second copy of
/// ratatui's column layout, wrong the first time that layout changed.
fn marked_corner(buf: &ratatui::buffer::Buffer, area: Rect) -> Option<(u16, u16)> {
    let mut best: Option<(u16, u16)> = None;
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            if buf.cell((x, y)).is_some_and(|c| c.fg == SIXEL_MARK) {
                best = Some(match best {
                    Some((bx, by)) => (bx.min(x), by.min(y)),
                    None => (x, y),
                });
            }
        }
    }
    best
}

/// Hand the kitty image to the terminal, returning whether the placeholders
/// may be drawn. Any reason it cannot be done falls back to the character ramp
/// for that frame rather than leaving the column blank.
fn send_trend(app: &mut App, rows: &[Flat], start: usize, end: usize, full: f64) -> bool {
    let Some(img) = trend_image(app, rows, start, end, full) else {
        return false;
    };
    let (Ok(rows_tall), Ok(cols)) = (u32::try_from(end - start), u32::try_from(app.trend_w)) else {
        return false;
    };
    let Some(k) = app.kgp.as_mut() else {
        return false;
    };
    k.send(&mut io::stdout(), &img, cols, rows_tall).is_ok()
}

/// The columns drawn at `app.col_off` in a table pane `width` cells wide, the
/// cells NAME grows by, and TREND's width when it is one of them. Trims
/// `history` to that width, since it is also how many samples a row keeps.
fn layout_columns(
    app: &mut App,
    rows: &[Flat],
    width: u16,
) -> (Vec<&'static Column>, u16, Option<u16>) {
    // Once every remaining column fits, another `→` would only trade a figure
    // for blank space, so the offset walks back to the last one that scrolled
    // something into view. That also undoes presses past the end.
    let fits = |off: u16| {
        let s = scrolled(&app.cols, usize::from(off));
        columns_that_fit(&s, width).0 == s.len()
    };
    while app.col_off > 0 && fits(app.col_off - 1) {
        app.col_off -= 1;
    }
    let mut shown = scrolled(&app.cols, usize::from(app.col_off));
    let (fit, used) = columns_that_fit(&shown, width);
    shown.truncate(fit);
    // NAME first grows to the longest row title in the tree, so a deep or long
    // name is not cut to feed TREND; what slack is left widens TREND, one more
    // sample per cell. Every row rather than the visible ones, so the split
    // moves when the tree does and not on every scroll.
    let slack = width.saturating_sub(used);
    let name_need = rows
        .iter()
        .map(|r| 2 * usize::from(r.depth) + 2 + r.name.width())
        .max()
        .unwrap_or(0);
    let name_extra = shown
        .iter()
        .find(|c| c.label == "name")
        .map_or(0, |c| {
            u16::try_from(name_need)
                .unwrap_or(u16::MAX)
                .saturating_sub(c.width)
        })
        .min(slack);
    let trend_cells = shown
        .iter()
        .find(|c| c.label == "spark")
        .map(|c| (c.width + slack - name_extra).min(TREND_MAX));
    if let Some(w) = trend_cells.map(usize::from) {
        if w < app.trend_w {
            for b in app.history.values_mut() {
                while b.len() > w {
                    b.pop_front();
                }
            }
        }
        app.trend_w = w;
    }
    (shown, name_extra, trend_cells)
}

/// The constraint each column `layout_columns` kept is drawn at.
fn column_widths(shown: &[&Column], name_extra: u16, trend_cells: Option<u16>) -> Vec<Constraint> {
    shown
        .iter()
        .map(|c| match (c.label, trend_cells) {
            ("spark", Some(w)) => Constraint::Length(w),
            // Min, so whatever TREND_MAX leaves over lands on the name.
            ("name", _) => Constraint::Min(c.width + name_extra),
            _ => Constraint::Length(c.width),
        })
        .collect()
}

fn draw(f: &mut ratatui::Frame<'_>, app: &mut App, rows: &[Flat]) {
    let chunks = Layout::vertical([
        Constraint::Length(header_rows(&app.tree)),
        Constraint::Length(1),
        Constraint::Min(4),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .split(f.area());
    draw_header(f, chunks[0], app);
    render_rule(f, chunks[1]);
    let (shown, name_extra, trend_cells) = layout_columns(app, rows, chunks[2].width);
    let start = app.row_off.min(rows.len());
    let end = start.saturating_add(app.row_vis.max(1)).min(rows.len());
    // Only when the column is actually on screen: an image nothing references
    // is invisible either way, and on the inline transport it is most of a
    // megabyte of escape for nothing.
    let spark_shown = trend_cells.is_some();
    // One scale for every row of the frame, so the column is comparable down
    // the table and not just within a row.
    let full = trend_scale(Sort::from_label(&app.view.sort), rows, &app.history);
    let (trend_img, trend_pixels) = match app.trend {
        // `run` resolves Auto before the first frame, so it never reaches
        // here; drawing characters is the right answer if it ever did.
        Trend::Auto | Trend::Chars => (false, None),
        Trend::Kitty => (
            spark_shown && end > start && send_trend(app, rows, start, end, full),
            None,
        ),
        Trend::Sixel => {
            let img = (spark_shown && end > start)
                .then(|| trend_image(app, rows, start, end, full))
                .flatten();
            (img.is_some(), img)
        }
    };
    let mut table_rows = Vec::new();
    for (i, r) in rows[start..end].iter().enumerate() {
        let mark = if r.expandable {
            if app.expand.contains(&r.id) {
                glyph::expanded()
            } else {
                glyph::collapsed()
            }
        } else {
            "  "
        };
        let name = format!("{}{}{}", "  ".repeat(r.depth as usize), mark, r.name);
        let cells: Vec<Cell> = shown
            .iter()
            .map(|c| {
                // The one column whose value is not a function of this
                // sample, so `Column::fmt` (which sees only this sample)
                // cannot produce it.
                let sixel_cell = c.label == "spark" && trend_img && app.trend == Trend::Sixel;
                let placed = if c.label == "spark"
                    && trend_img
                    && r.trimmable
                    && app.trend == Trend::Kitty
                {
                    kgp::placeholder(i, app.trend_w)
                } else {
                    None
                };
                let text = match (&placed, c.label) {
                    (Some(p), _) => p.clone(),
                    // Spaces the image is painted over. The cells still have
                    // to be written, or ratatui would leave whatever was in
                    // them showing through a transparent sparkline.
                    (None, "spark") if sixel_cell => " ".repeat(app.trend_w),
                    // Blank on a row that is not an entry. The scale is built
                    // from entries, so a sum has no figure on it -- Host would
                    // sit pinned to the ceiling saying only that it is the
                    // total, which the header already draws to scale.
                    (None, "spark") if !r.trimmable => String::new(),
                    (None, "spark") => spark(app.history.get(&r.id), full),
                    _ => (c.fmt)(&name, r.nproc, &r.metrics),
                };
                let cell = Cell::from(text);
                if sixel_cell {
                    cell.style(Style::default().fg(SIXEL_MARK))
                } else if placed.is_some() {
                    // The image id as a style; `kgp::placeholder` says why.
                    let (r8, g8, b8) = kgp::id_rgb();
                    cell.style(Style::default().fg(Color::Rgb(r8, g8, b8)))
                } else if alarming(c.label, &r.metrics) {
                    cell.style(alarm_style())
                } else {
                    cell
                }
            })
            .collect();
        let row = Row::new(cells);
        table_rows.push(if start + i == app.cursor {
            row.style(Style::default().add_modifier(Modifier::REVERSED))
        } else {
            row
        });
    }
    let widths = column_widths(&shown, name_extra, trend_cells);
    let table =
        Table::new(table_rows, widths).header(sort_header(shown.iter().copied(), &app.view.sort));
    f.render_widget(table, chunks[2]);
    // After the widget, because the marks only exist once it has filled the
    // buffer; written to the terminal only after ratatui flushes, since sixel
    // paints over cells rather than into them.
    app.sixel_out = None;
    if let Some(img) = trend_pixels
        && let Some((x, y)) = marked_corner(f.buffer_mut(), chunks[2])
    {
        app.sixel_out = Some(sixel::at(y, x, &sixel::encode(&img, trend_colour())));
    }
    draw_overlay(f, chunks[2], app.overlay, rows.get(app.cursor), &app.tree);
    draw_footer(f, chunks[3], chunks[4], app);
}

/// The open overlay, if any, over the table `pane`; `selected` is the row `i`
/// describes.
fn draw_overlay(
    f: &mut ratatui::Frame<'_>,
    pane: Rect,
    overlay: Overlay,
    selected: Option<&Flat>,
    tree: &HostTree,
) {
    match overlay {
        // Over the whole frame, not the table pane: on a short terminal the
        // pane cut the list off after `i`, taking `?` itself and the bar
        // swatches with it.
        Overlay::Help => {
            let full = f.area();
            draw_help(f, full);
        }
        Overlay::Detail => draw_detail(f, pane, selected, tree),
        Overlay::None => {}
    }
}

/// Key hints, sort, pause age, coverage, filter and status under a rule, and
/// the build label where they leave room.
fn draw_footer(f: &mut ratatui::Frame<'_>, rule: Rect, area: Rect, app: &App) {
    // `?` says the text on screen is not a usable pattern yet, so what is on
    // the table is still the last one that compiled.
    let stale = if app.filter_ok { "" } else { " ?" };
    let filter = if app.goto_edit {
        format!("goto> {}_", app.goto)
    } else if app.filter_edit {
        format!("filter> {}_{stale}", app.view.filter)
    } else if app.view.filter.is_empty() {
        String::new()
    } else {
        format!("filter: {}{stale}", app.view.filter)
    };
    // A frozen monitor that does not say it is frozen is how a stale number
    // gets read as current, so the age of the held view is on screen, not just
    // the fact of the pause.
    let paused = app.paused.map_or_else(String::new, |since| {
        format!("  PAUSED {}s", since.elapsed().as_secs())
    });
    let (_, _, left, right) = glyph::arrows();
    let footer = format!(
        " q quit  / filter  S-{left}{right} sort ({})  i detail  p pause  s save  ? help{}{}  {}  {}",
        app.view.sort,
        paused,
        crate::once::coverage_tail(&app.tree),
        filter,
        app.status
    );
    render_rule(f, rule);
    // Drawn only into space the footer leaves, so a bug report's screenshot
    // names its build without ever costing a key hint or the filter text.
    let label = concat!("heft ", env!("HEFT_VERSION"), " ");
    let fits = Line::from(footer.as_str()).width() + label.len() < area.width as usize;
    f.render_widget(Paragraph::new(footer), area);
    if fits {
        f.render_widget(Line::from(label).right_aligned(), area);
    }
}

fn render_rule(f: &mut ratatui::Frame<'_>, area: Rect) {
    f.render_widget(
        Paragraph::new(glyph::rule().to_string().repeat(area.width as usize)),
        area,
    );
}

fn draw_header(f: &mut ratatui::Frame<'_>, area: Rect, app: &App) {
    // One column short of the pane: the MEM row is built to land exactly on
    // its width, and a figure in the last cell reads as cut off wherever the
    // terminal's padding or scrollbar overlaps that cell.
    let width = (area.width as usize).saturating_sub(1);
    let (mem, mem_bar_w) = mem_header_line(&app.tree, width);
    // Every row's bar is drawn to MEM's, so the brackets stack in one column
    // however many rows there are.
    let mut lines = vec![cpu_header_line(&app.tree, width, mem_bar_w), mem];
    if let Some(swap) = swap_header_line(&app.tree, width, mem_bar_w) {
        lines.push(swap);
    }
    f.render_widget(Paragraph::new(lines), area);
}

/// The SWAP row, or `None` on a host with no swap configured -- where there is
/// no swap for a page to be in, so there is no figure and no row, the same
/// blank contract the `SWAP` column keeps.
fn swap_header_line(tree: &HostTree, width: usize, bar_w: usize) -> Option<Line<'static>> {
    let total = (tree.swap.swap_total_bytes > 0).then_some(tree.swap.swap_total_bytes)?;
    let used = tree.swap.swap_used_bytes.min(total);
    let group = |w| {
        bar_group(
            "SWAP",
            label_width(tree),
            w,
            &[(used, Color::Indexed(179), glyph::full())], // #d7af5f gold
            used,
            total,
        )
    };
    // Drawn to MEM's bar width and padded on the right, the same way the CPU
    // row is, so all three brackets stack in one column. Its own suffix is
    // shorter than MEM's, so there is always slack to give back.
    let (mut spans, fits) = group(width);
    if fits > bar_w {
        let pad = fits - bar_w;
        spans = group(width - pad).0;
        spans.push(Span::raw(" ".repeat(pad)));
    }
    Some(Line::from(spans))
}

fn pct_weight(p: f64) -> u64 {
    sat_u64((p.clamp(0.0, 100.0) * 100.0).round())
}

/// `bar_w` is the MEMORY row's first tank, not this row's own slack. MEM's
/// `] 78.2G/125.1G  ` is normally the longer suffix, but `mem_header_line`
/// caps its bar to this row's slack too, so both are drawn to the narrower fit
/// and padded on the right, which is what makes the two brackets stack. Where the MEMORY row splits into tanks (a discrete card, a host with
/// swap) it is the first tank that is matched: those are the two brackets in
/// the same place on the screen, and the pad simply runs under the tanks
/// beside it.
fn cpu_header_line(tree: &HostTree, width: usize, bar_w: usize) -> Line<'static> {
    let (prefix, mid, fits) = cpu_parts(tree, width);
    let bar_w = bar_w.min(fits);
    let pcts = [tree.cpu_user_pct, tree.cpu_system_pct, tree.cpu_wait_pct];
    let parts: Vec<(u64, Color, char)> = pcts
        .iter()
        .zip(cpu_key())
        .map(|(&p, (_, color, fill))| (pct_weight(p), color, fill))
        .collect();
    let mut spans = vec![Span::raw(prefix)];
    spans.extend(stacked_bar(bar_w, &parts, 10_000));
    spans.push(Span::raw(mid));
    spans.push(Span::raw(" ".repeat(fits - bar_w)));
    Line::from(spans)
}

/// The CPU row's prefix and suffix, and the bar width left between them.
fn cpu_parts(tree: &HostTree, width: usize) -> (String, String, usize) {
    let prefix = bar_prefix("CPU", label_width(tree));
    let mid = format!("] {:>5}%  ", fmt_pct(tree.cpu_pct));
    // No host `psi` tail here: it is text on the row whose point is a bar.
    // `--once` and `--json` still carry the figures, where nothing is drawn to
    // scale. `bar_w` is what lines the two bars up.
    let fits = width.saturating_sub(prefix.len() + mid.len());
    (prefix, mid, fits)
}

/// Every bar's label, right-aligned to the longest one *this machine draws*,
/// so `[` lands in one column on every header row.
///
/// Aligned to `SWAP` unconditionally instead, a machine with neither swap nor
/// a discrete card -- the ordinary case -- paid a column of bar for a label
/// that was never on screen. The header heft draws there has to be the one it
/// draws with no swap row.
///
/// One helper rather than a literal per row: `cpu_parts` builds its own prefix
/// and `bar_group` builds the rest, so two copies of this would drift the
/// first time a label changed.
fn bar_prefix(label: &str, label_w: usize) -> String {
    format!(" {label:>label_w$} [")
}

/// Discrete VRAM is a second device, so it is measured against its own
/// capacity rather than `MemTotal`. Unified (APU) VRAM is a carve-out of
/// `MemTotal` and stays inside the MEM bar.
fn discrete_vram(tree: &HostTree) -> Option<u64> {
    (!tree.unified_memory)
        .then(|| tree.vram_total_bytes.filter(|v| *v > 0))
        .flatten()
}

/// The longest label on screen. `CPU` and `MEM` are always there; `VRAM` and
/// `SWAP` are a column longer and only sometimes.
fn label_width(tree: &HostTree) -> usize {
    if tree.swap.swap_total_bytes > 0 || discrete_vram(tree).is_some() {
        4
    } else {
        3
    }
}

/// `LABEL [bar] used/total` sized to exactly `width` columns (the bar
/// absorbs the slack), so two of these can share one header row. Returns the
/// width the bar settled on as well as the spans, because the CPU row above is
/// drawn to the same scale.
fn bar_group(
    label: &str,
    label_w: usize,
    width: usize,
    parts: &[(u64, Color, char)],
    used: u64,
    // `total` is both the figure printed after the bar and the scale it is
    // drawn against.
    total: u64,
) -> (Vec<Span<'static>>, usize) {
    let prefix = bar_prefix(label, label_w);
    let mid = format!("] {}/{}  ", fmt_bytes(Some(used)), fmt_bytes(Some(total)));
    let bar_w = width.saturating_sub(prefix.len() + mid.len());
    let mut spans = vec![Span::raw(prefix)];
    spans.extend(stacked_bar(bar_w, parts, total.max(1)));
    spans.push(Span::raw(mid));
    (spans, bar_w)
}

/// The line, and the first tank's bar width for `cpu_header_line` to match.
fn mem_header_line(tree: &HostTree, width: usize) -> (Line<'static>, usize) {
    let host = host_metrics(tree);
    let discrete = discrete_vram(tree);
    let label_w = label_width(tree);
    // GTT is pinned system RAM on a discrete card too, already counted in
    // `used`, so it paints inside MEM either way. The kernel's own
    // `mem_info_*_used` wins where the driver publishes it (amdgpu): the drm
    // clients heft can see miss the ones it cannot read, and the GTT they hold
    // would read as anon. i915 and
    // xe publish no such counter, so the client sum is the fallback there.
    let vram = if tree.unified_memory {
        tree.vram_used_bytes.or(host.vram_bytes).unwrap_or(0)
    } else {
        0
    };
    let gtt = tree.gtt_used_bytes.or(host.gtt_bytes).unwrap_or(0);
    let sizes = mem::clip_used(
        tree.mem_used_bytes,
        tree.mem_total_bytes,
        [
            vram,
            gtt,
            tree.zram_used_bytes,
            tree.mem_shmem_bytes,
            tree.mem_kernel_bytes,
            tree.mem_anon_bytes,
        ],
        // What `MemAvailable` counts as free: drawn after `used`, not in it.
        [
            tree.mem_cached_bytes.saturating_sub(tree.mem_shmem_bytes),
            tree.mem_sreclaimable_bytes,
            tree.mem_buffers_bytes,
        ],
    );
    let tanks = tank_widths(width, 1 + usize::from(discrete.is_some()));
    let mem_width = tanks[0];
    let parts: Vec<(u64, Color, char)> = sizes
        .iter()
        .zip(mem_key())
        .map(|(&n, (_, color, fill))| (n, color, fill))
        .collect();
    let group = |w| {
        bar_group(
            "MEM",
            label_w,
            w,
            &parts,
            tree.mem_used_bytes,
            tree.mem_total_bytes,
        )
    };
    let (mut spans, mut mem_bar_w) = group(mem_width);
    // Capped to the CPU row's slack as well: a MEM bar the CPU row cannot
    // match leaves the two closing brackets in different columns.
    let cap = cpu_parts(tree, width).2;
    if mem_bar_w > cap {
        let pad = mem_bar_w - cap;
        (spans, mem_bar_w) = group(mem_width - pad);
        spans.push(Span::raw(" ".repeat(pad)));
    }
    if let Some(vram_total) = discrete {
        let vram_used = tree.vram_used_bytes.unwrap_or(0).min(vram_total);
        spans.extend(
            bar_group(
                "VRAM",
                label_w,
                tanks[1],
                &[(vram_used, mem_key()[0].1, glyph::full())],
                vram_used,
                vram_total,
            )
            .0,
        );
    }
    (Line::from(spans), mem_bar_w)
}

/// What a VRAM or SWAP tank is given: ` SWAP [` and `] 1.2G/8.0G  ` are about
/// 24 columns of fixed text between them, so this is that plus a bar you can
/// read.
const SIDE_TANK: usize = 32;

/// Split one header row across its bar groups so the parts still sum to
/// `width`; a `width / tanks` each would lose the remainder and shorten the
/// line, which is exactly what the rendered-width assertions catch.
///
/// MEM keeps what the others do not need, rather than an equal share. Split
/// evenly, a machine with swap gave half the row to a tank whose bar says one
/// thing, and because `cpu_header_line` matches its bar to MEM's, the CPU bar
/// was halved along with it -- two headline bars shrunk to make room for a
/// readout that needs 24 columns whatever the terminal is.
///
/// The budget is capped at half the row so a narrow terminal degrades to the
/// even split rather than starving MEM, and the remainder still lands inside
/// it, so the parts sum to `width` exactly.
fn tank_widths(width: usize, tanks: usize) -> Vec<usize> {
    let Some(extras) = tanks.checked_sub(1).filter(|e| *e > 0) else {
        return vec![width];
    };
    let budget = (SIDE_TANK * extras).min(width / 2);
    let mut out = vec![width - budget];
    out.extend((0..extras).scan(budget, |rest, i| {
        let w = *rest / (extras - i);
        *rest -= w;
        Some(w)
    }));
    out
}

/// `NO_COLOR` (no-color.org): set to anything that is not the empty string
/// disables hue, whatever the value -- `0` and `false` disable it too. Kept
/// separate from the read so the rule can be checked without touching the
/// process environment.
fn no_color(var: Option<&OsStr>) -> bool {
    var.is_some_and(|v| !v.is_empty())
}

/// Read once. The environment cannot change while heft runs, the same reason
/// `glyph` resolves its character set once.
fn colored() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| !no_color(std::env::var_os("NO_COLOR").as_deref()))
}

/// Hue is the redundant half of every distinction heft draws, so honouring
/// `NO_COLOR` costs a reader nothing: the fill glyph stays either way.
fn fg(color: Color) -> Style {
    if colored() {
        Style::default().fg(color)
    } else {
        Style::default()
    }
}

/// The CPU bar's segments in drawing order: label, colour, fill.
///
/// Every bar colour is an xterm-256 index rather than one of the sixteen named
/// colours. A terminal theme redefines those sixteen, so the same segment drew
/// brown in one terminal and yellow in the next, and Gray and White came out
/// as one shade; indices 16-255 are the same fixed cube everywhere.
fn cpu_key() -> [(&'static str, Color, char); 3] {
    [
        ("usr", Color::Indexed(75), glyph::full()), // #5fafff sky blue
        ("sys", Color::Indexed(209), glyph::dark()), // #ff875f salmon
        ("wait", Color::Indexed(221), glyph::medium()), // #ffd75f amber
    ]
}

/// The MEM bar's segments in drawing order. One table for the bar and the `?`
/// overlay, so a segment cannot be drawn under one name and explained under
/// another. Every colour is its own and every fill is full height; the fills
/// alternate so two neighbours still part where there is no colour.
fn mem_key() -> [(&'static str, Color, char); 10] {
    [
        // Inside `used`: warm for the GPU, cool for compressed and shared
        // memory, green for the process memory that is most of the bar.
        ("vram", Color::Indexed(204), glyph::full()), // #ff5f87 rose
        ("gtt", Color::Indexed(208), glyph::dark()),  // #ff8700 orange
        ("zram", Color::Indexed(69), glyph::medium()), // #5f87ff blue
        ("shm", Color::Indexed(43), glyph::full()),   // #00d7af teal
        ("kernel", Color::Indexed(141), glyph::dark()), // #af87ff lavender
        ("anon", Color::Indexed(113), glyph::full()), // #87d75f green
        ("other", Color::Indexed(250), glyph::medium()), // #bcbcbc grey
        // Beyond `used`: muted, because this is room the kernel can hand back.
        ("cache", Color::Indexed(66), glyph::dark()), // #5f8787 slate
        ("slab", Color::Indexed(96), glyph::medium()), // #875f87 plum
        ("buf", Color::Indexed(101), glyph::full()),  // #87875f olive
    ]
}

/// The swatches the `?` overlay draws in place of a legend on each bar: the
/// columns a legend took were columns of bar.
fn bar_key() -> Vec<Line<'static>> {
    let row = |name: &str, key: &[(&'static str, Color, char)]| {
        let mut spans = vec![Span::raw(format!("{name:<20} "))];
        for (i, (label, color, fill)) in key.iter().enumerate() {
            if i > 0 {
                spans.push(Span::raw("  "));
            }
            spans.push(Span::styled(fill.to_string().repeat(2), fg(*color)));
            spans.push(Span::raw(format!(" {label}")));
        }
        Line::from(spans)
    };
    let mem = mem_key();
    vec![
        row("CPU bar", &cpu_key()),
        row("MEM bar (used)", &mem[..4]),
        row("", &mem[4..7]),
        row("MEM bar (after)", &mem[7..]),
    ]
}

/// Each segment carries its own colour and a fill that differs from its
/// neighbours', and `?` shows a swatch of each. Hue alone cannot carry the
/// distinction: cyan against magenta is the pair deuteranopia collapses, and a
/// piped or recorded frame keeps the characters and loses the styling. Drawing
/// the glyphs unconditionally keeps one render path rather than a colour one
/// and a monochrome one that drift -- and it is what makes `NO_COLOR` a
/// styling question rather than a second layout.
fn stacked_bar(width: usize, parts: &[(u64, Color, char)], capacity: u64) -> Vec<Span<'static>> {
    if width == 0 {
        return Vec::new();
    }
    let weights: Vec<u64> = parts.iter().map(|(w, _, _)| *w).collect();
    let cells = share_cells(&weights, capacity, width);
    let filled: usize = cells.iter().sum();
    let mut out = Vec::new();
    for (n, (_, color, glyph)) in cells.into_iter().zip(parts.iter()) {
        if n > 0 {
            out.push(Span::styled(glyph.to_string().repeat(n), fg(*color)));
        }
    }
    let rest = width.saturating_sub(filled);
    if rest > 0 {
        out.push(Span::styled(
            glyph::light().to_string().repeat(rest),
            fg(Color::Indexed(238)), // #444444, fixed like the segments above it
        ));
    }
    out
}

/// Largest-remainder allocation so segment cells sum to `floor(sum(parts)/capacity * width)`.
fn share_cells(parts: &[u64], capacity: u64, width: usize) -> Vec<usize> {
    let n = parts.len();
    if n == 0 || width == 0 || capacity == 0 {
        return vec![0; n];
    }
    let mut cells: Vec<usize> = parts
        .iter()
        .map(|w| ((u128::from(*w) * width as u128) / u128::from(capacity)) as usize)
        .collect();
    let assigned: usize = cells.iter().sum();
    let target = ((u128::from(parts.iter().copied().sum::<u64>()) * width as u128)
        / u128::from(capacity)) as usize;
    let mut extra = target
        .saturating_sub(assigned)
        .min(width.saturating_sub(assigned));
    let mut order: Vec<(u128, usize)> = parts
        .iter()
        .enumerate()
        .map(|(i, w)| (u128::from(*w) * width as u128 % u128::from(capacity), i))
        .collect();
    order.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    for (_, i) in order {
        if extra == 0 {
            break;
        }
        cells[i] += 1;
        extra -= 1;
    }
    cells
}

fn help_text() -> String {
    let (up, down, left, right) = glyph::arrows();
    crate::keys::KEYS
        .iter()
        .map(|(k, desc)| {
            let k = k
                .replace("{up}", &up.to_string())
                .replace("{down}", &down.to_string())
                .replace("{left}", &left.to_string())
                .replace("{right}", &right.to_string());
            format!("{k:<20} {desc}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Every column for one row, hidden ones included, plus what the row *is*
/// when it is a single process. A narrow terminal shows six of twenty columns
/// and `←` `→` reach the rest one screen at a time; this reads them all at
/// once for the row under the cursor, which is the question a scroll is
/// usually standing in for. A blank stays blank here for the same reason it
/// does in the table: no figure exists, which is not a zero.
fn detail_text(row: &Flat, tree: &HostTree, avail: usize) -> String {
    let mut lines = vec![row.name.clone(), String::new()];
    lines.extend(metric_grid(row, avail));
    if let Some(pid) = row_pid(&row.id) {
        lines.push(String::new());
        // One per line: these are paths and command lines, and wrapping a
        // cgroup path into a grid cell would make it unreadable.
        for (k, v) in proc::detail(pid) {
            lines.push(format!("{k:<9} {v}"));
        }
        if let Some(found) = explain::locate(tree, pid) {
            // Re-read rather than carried on the tree: same as `--explain`.
            let p = proc::read_pid(pid, false, false, None, &mut Vec::new());
            let rules = Rules::load();
            lines.push(String::new());
            lines.extend(explain::placement_lines(&found, p.as_ref(), rules));
        }
    } else if row.trimmable
        && let Some(placed) = explain::identity_placement(tree, &row.id)
    {
        lines.push(String::new());
        lines.extend(placed);
    }
    lines.join("\n")
}

/// Column width for one `LABEL value` cell, plus the gutter between cells.
/// `NETNS RX` is the longest header and a disk rate like `31.1M/s` the longest
/// value, so the pair fits in 19 columns.
const CELL: usize = 19;
const GUTTER: usize = 2;

/// The metric pairs laid across as many columns as the pane is wide.
///
/// Stacked one per line they made a twenty-row column of two-character values
/// beside an empty half-screen, and — the real fault — pushed `EXE`, `CGROUP`
/// and `CMDLINE` past the bottom of the pane, where `Paragraph` simply cuts
/// them. Those three are why the pane exists.
///
/// Filled column-major, so reading down a column keeps the compiled order
/// (`PSS` beside `RSS` beside `SWAP`) rather than scattering related columns
/// across a row.
fn metric_grid(row: &Flat, avail: usize) -> Vec<String> {
    let cells: Vec<String> = COLUMNS
        .iter()
        // `spark` is drawn from history the pane does not have, so its `fmt` is
        // always empty and the cell would only ever say `-`.
        .filter(|c| c.label != "name" && c.label != "spark")
        .map(|c| {
            let v = (c.fmt)(&row.name, row.nproc, &row.metrics);
            // The label shows even when the value is blank: a blank cell is a
            // metric heft could not read, which is a fact worth seeing. Drawn
            // as `-`, because a column of labels with nothing after them reads
            // as figures cut off at the frame rather than figures that do not
            // exist.
            let v = if v.is_empty() { "-".to_string() } else { v };
            format!("{:<9} {v:<9}", c.header)
        })
        .collect();
    let per_row = ((avail + GUTTER) / (CELL + GUTTER)).clamp(1, 4);
    let depth = cells.len().div_ceil(per_row);
    (0..depth)
        .map(|r| {
            (0..per_row)
                .filter_map(|c| cells.get(c * depth + r))
                .map(String::as_str)
                .collect::<Vec<_>>()
                // Not trimmed: a blank value keeps its width, so a column
                // whose figures are all blank does not end at its labels and
                // read as a pane cut off at the frame.
                .join(&" ".repeat(GUTTER))
        })
        .collect()
}

/// A process row's id ends `…/p/<pid>`; every other row is an aggregate and
/// has no single `/proc` entry to describe.
fn row_pid(id: &str) -> Option<u32> {
    id.rsplit_once("/p/")?.1.parse().ok()
}

fn draw_detail(f: &mut ratatui::Frame<'_>, area: Rect, row: Option<&Flat>, tree: &HostTree) {
    let Some(row) = row else { return };
    // `popup` keeps a column clear of the pane each side, then spends four on
    // its border and padding; a grid built wider than that wraps mid-cell.
    let avail = usize::from(area.width.saturating_sub(6));
    let text = detail_text(row, tree, avail);
    popup(f, area, plain(&text), "detail  (i or Esc to close)");
}

fn draw_help(f: &mut ratatui::Frame<'_>, area: Rect) {
    popup(f, area, help_lines(area.width), "keys");
}

/// The key list in two columns where `width` holds them, so the overlay is
/// half as tall, then the bar swatches. Filled column-major, so reading down
/// the left column and then the right keeps the table's order.
fn help_lines(width: u16) -> Vec<Line<'static>> {
    // The border and padding `popup` adds, and the gutter between columns.
    const CHROME: usize = 4;
    const GUTTER: usize = 3;
    let text = help_text();
    let keys: Vec<&str> = text.lines().collect();
    // Each column as wide as its own longest line, so one long description
    // widens only its own half.
    let half = keys.len().div_ceil(2);
    // Display width, as `popup` sizes the overlay: `{:<w$}` pads by chars.
    let col = |ls: &[&str]| ls.iter().map(|l| l.width()).max().unwrap_or(0);
    let (lw, rw) = (col(&keys[..half]), col(&keys[half..]));
    let mut lines = if usize::from(width) >= lw + GUTTER + rw + CHROME {
        (0..half)
            .map(|i| {
                let right = keys.get(half + i).copied().unwrap_or("");
                let pad = " ".repeat(lw - keys[i].width() + GUTTER);
                Line::from(format!("{}{pad}{right}", keys[i]))
            })
            .collect()
    } else {
        plain(&text)
    };
    lines.push(Line::default());
    lines.extend(bar_key());
    lines
}

fn plain(text: &str) -> Vec<Line<'static>> {
    text.lines().map(|l| Line::from(l.to_string())).collect()
}

/// Centred, sized to its text, never wider or taller than the pane it covers.
/// One definition for both overlays so they cannot drift apart.
fn popup(f: &mut ratatui::Frame<'_>, area: Rect, lines: Vec<Line<'static>>, title: &str) {
    // A border each side and a space of padding inside it.
    const CHROME: u16 = 4;
    let cols = u16::try_from(lines.iter().map(Line::width).max().unwrap_or(0)).unwrap_or(u16::MAX);
    let width = cols
        .saturating_add(CHROME)
        .min(area.width.saturating_sub(2))
        .max(3);
    // A long CMDLINE wraps rather than being cut at the frame, so the height
    // has to count the rows wrapping will actually produce.
    let inner = usize::from(width.saturating_sub(CHROME)).max(1);
    let rows = u16::try_from(
        lines
            .iter()
            .map(|l| l.width().max(1).div_ceil(inner))
            .sum::<usize>(),
    )
    .unwrap_or(u16::MAX);
    let height = rows
        .saturating_add(2)
        .min(area.height.saturating_sub(1))
        .max(3);
    let rect = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };
    f.render_widget(Clear, rect);
    f.render_widget(
        Paragraph::new(lines).wrap(Wrap { trim: false }).block(
            Block::default()
                .borders(Borders::ALL)
                .padding(Padding::horizontal(1))
                .title(title.to_string()),
        ),
        rect,
    );
}

/// Body rows that fit in the table pane: the terminal minus the header, the
/// two rules, the column header and the footer.
const fn table_body_rows(term_h: u16, header: u16) -> usize {
    term_h.saturating_sub(header + 4) as usize
}

/// Index of `id` after the flattened list was rebuilt. A raw cursor followed
/// PSS rank (and every other reorder), so the highlight jumped identities each
/// sample. Missing id: the nearest remaining ancestor, walking `a/b/c` → `a/b`
/// → `a` so `firefox` does not match `firefox-esr`, or 0 if none remain.
fn remap_cursor(rows: &[Flat], id: &str) -> usize {
    if rows.is_empty() {
        return 0;
    }
    let mut probe = id;
    loop {
        if let Some(i) = rows.iter().position(|r| r.id == probe) {
            return i;
        }
        match probe.rsplit_once('/') {
            Some((parent, _)) => probe = parent,
            None => return 0,
        }
    }
}

/// First visible index so `selected` stays in `[offset, offset+visible)`.
fn follow_viewport(selected: usize, offset: usize, visible: usize, n: usize) -> usize {
    if visible == 0 || n == 0 {
        return 0;
    }
    let max_off = n.saturating_sub(visible);
    if selected < offset {
        selected.min(max_off)
    } else if selected >= offset.saturating_add(visible) {
        selected
            .saturating_add(1)
            .saturating_sub(visible)
            .min(max_off)
    } else {
        offset.min(max_off)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_idle_table_is_not_redrawn_but_the_pause_clock_is() {
        assert!(!should_draw(false, None, None), "live and idle");
        assert!(should_draw(true, None, None), "input or a sample");
        assert!(!should_draw(false, Some(3), Some(3)), "same second held");
        assert!(should_draw(false, Some(4), Some(3)), "the footer ticks");
    }

    #[test]
    fn follow_viewport_keeps_selection_visible() {
        assert_eq!(follow_viewport(10, 0, 5, 20), 6);
        assert_eq!(follow_viewport(2, 5, 5, 20), 2);
        assert_eq!(follow_viewport(6, 5, 5, 20), 5);
        assert_eq!(follow_viewport(4, 0, 5, 20), 0);
        assert_eq!(follow_viewport(1, 8, 5, 3), 0);
        assert_eq!(follow_viewport(0, 0, 5, 0), 0);
        assert_eq!(follow_viewport(3, 0, 0, 10), 0);
    }

    fn row_id<'a>(rows: &'a [Flat], id: &str) -> &'a str {
        &rows[remap_cursor(rows, id)].id
    }

    /// Two trees, identities in opposite order: the cursor is firefox's id,
    /// not whichever row currently occupies firefox's old slot.
    #[test]
    fn remap_cursor_stays_on_the_same_id_when_the_list_reorders() {
        let expand = default_expand();
        let view = View::default();
        let me = cpu::euid();
        let id = format!("user:{me}/apps/firefox");
        let desc = flatten(
            &apps_tree(vec![ident("firefox"), ident("cursor")]),
            &expand,
            &view,
            None,
        );
        let asc = flatten(
            &apps_tree(vec![ident("cursor"), ident("firefox")]),
            &expand,
            &view,
            None,
        );
        assert_eq!(row_id(&desc, &id), id);
        assert_eq!(row_id(&asc, &id), id);
        assert_ne!(remap_cursor(&desc, &id), remap_cursor(&asc, &id));
    }

    #[test]
    fn remap_cursor_stays_on_the_same_id_when_a_sibling_is_inserted_above() {
        let expand = default_expand();
        let view = View::default();
        let me = cpu::euid();
        let id = format!("user:{me}/apps/firefox");
        let before = flatten(&apps_tree(vec![ident("firefox")]), &expand, &view, None);
        let after = flatten(
            &apps_tree(vec![ident("chrome"), ident("firefox")]),
            &expand,
            &view,
            None,
        );
        assert_eq!(row_id(&before, &id), id);
        assert_eq!(row_id(&after, &id), id);
        assert_eq!(remap_cursor(&before, &id) + 1, remap_cursor(&after, &id));
    }

    #[test]
    fn remap_cursor_survives_a_filter_that_drops_other_rows() {
        let mut rows = filter_rows();
        keep_rows(&mut rows, &f("firefox"));
        assert_eq!(row_id(&rows, "firefox"), "firefox");
        assert_eq!(names(&rows), ["Host", "alice", "Applications", "firefox"]);
    }

    #[test]
    fn remap_cursor_lands_on_the_parent_when_the_row_is_gone() {
        let expand = default_expand();
        let view = View::default();
        let me = cpu::euid();
        let rows = flatten(&apps_tree(vec![ident("cursor")]), &expand, &view, None);
        let gone = format!("user:{me}/apps/firefox");
        assert_eq!(row_id(&rows, &gone), format!("user:{me}/apps"));
        let gone_pid = format!("user:{me}/apps/firefox/i/pgid/p/123");
        assert_eq!(row_id(&rows, &gone_pid), format!("user:{me}/apps"));
        assert_eq!(remap_cursor(&[], "host"), 0);
    }

    /// The overlay's whole point is the columns the terminal is too narrow to
    /// show, so it must list every one of them regardless of `hide_columns`,
    /// and reach `/proc` only for a row that is one process.
    #[test]
    fn detail_lists_every_column_and_only_reads_proc_for_a_pid() {
        let mut row = flat(3, "firefox");
        let text = detail_text(&row, &HostTree::default(), 80);
        for c in COLUMNS
            .iter()
            .filter(|c| c.label != "name" && c.label != "spark")
        {
            assert!(text.contains(c.header), "{} missing from {text}", c.header);
        }
        assert!(!text.contains("TREND"), "no history to draw here: {text}");
        assert!(!text.contains("CGROUP"), "an aggregate row has no one pid");
        assert!(
            text.contains("MEM ST    -"),
            "a blank figure is drawn: {text}"
        );

        row.id = "host/apps/firefox/i/1/p/1".into();
        assert_eq!(row_pid(&row.id), Some(1));
        // pid 1 exists on any Linux box the suite runs on, readable or not.
        assert!(detail_text(&row, &HostTree::default(), 80).contains("CGROUP"));
    }

    /// `i` reads the working directory with the other per-process facts. The
    /// row is this test process, so the pane shows the directory it is in.
    #[test]
    fn detail_shows_the_working_directory() {
        let mut row = flat(4, "heft");
        row.id = format!("host/apps/heft/i/1/p/{}", std::process::id());
        let text = detail_text(&row, &HostTree::default(), 200);
        let cwd = std::env::current_dir().expect("the test process has a cwd");
        let cwd = cwd.to_str().expect("the test cwd is utf-8");
        assert!(text.contains(&format!("CWD       {cwd}")), "{text}");
    }

    /// Stacked one per line the pairs ran past the bottom of the pane, cutting
    /// EXE, CGROUP and CMDLINE — the three the pane exists for. A wide pane
    /// must lay them across; a narrow one must still fall back to one column.
    #[test]
    fn detail_metrics_fill_the_width_they_are_given() {
        let row = flat(3, "firefox");
        let deep = |w| detail_text(&row, &HostTree::default(), w).lines().count();
        let wide = deep(150);
        assert!(
            wide < deep(20),
            "a wide pane must be shorter than a narrow one"
        );
        // Twenty metrics over four columns is five rows, plus title and blank.
        assert!(wide <= 8, "expected a compact grid, got {wide} lines");
        for line in detail_text(&row, &HostTree::default(), 150).lines() {
            assert!(line.chars().count() <= 150, "grid overflowed: {line:?}");
        }
        // The last column's figures are blank on this row. Trimmed, the widest
        // line ended at `MEM ST` and the pane sized itself to the labels.
        let grid = metric_grid(&row, 150);
        assert_eq!(grid[0].chars().count(), 4 * CELL + 3 * GUTTER);
    }

    #[test]
    fn detail_shows_placement_for_a_process_and_identity_row() {
        use crate::types::InstanceNode;
        let tree = apps_tree(vec![IdentNode {
            id: "firefox".into(),
            nproc: 1,
            instances: vec![InstanceNode {
                key: "firefox/1".into(),
                nproc: 1,
                processes: vec![ProcNode {
                    pid: 424_242,
                    name: "firefox".into(),
                    ..ProcNode::default()
                }],
                ..InstanceNode::default()
            }],
            ..IdentNode::default()
        }]);
        let me = cpu::euid();
        let mut proc_row = flat(4, "firefox [424242]");
        proc_row.id = format!("user:{me}/apps/firefox/i/firefox/1/p/424242");
        let text = detail_text(&proc_row, &tree, 80);
        assert!(
            text.contains("placed") && text.contains("Applications"),
            "{text}"
        );
        assert!(
            text.contains("identity") && text.contains("firefox"),
            "{text}"
        );
        assert!(text.contains("instance"), "{text}");
        assert!(text.contains("rules"), "{text}");
        assert!(!text.contains("90-mine.json"), "{text}");

        let mut ident_row = flat(3, "firefox");
        ident_row.id = format!("user:{me}/apps/firefox");
        let ident = detail_text(&ident_row, &tree, 80);
        assert!(ident.contains("placement key"), "{ident}");
        assert!(!ident.contains("rules"), "{ident}");

        let mut host = flat(0, "Host");
        host.id = "host".into();
        host.trimmable = false;
        let header = detail_text(&host, &tree, 80);
        assert!(!header.contains("placed"), "{header}");
    }

    /// The trend is drawn against a scale the whole frame shares, not against
    /// each row's own peak. A row that has been flat at zero has a history and
    /// it is flat; a row with none yet is blank, which is heft's no-figure
    /// cell.
    #[test]
    fn a_trend_draws_against_the_frames_scale() {
        let buf = |v: &[f64]| VecDeque::from(v.to_vec());
        let ramp = glyph::spark_ramp();
        let low = ramp[0];
        let high = ramp[ramp.len() - 1];

        assert_eq!(spark(None, 100.0), "");
        assert_eq!(spark(Some(&buf(&[])), 100.0), "");
        // Steadily zero is flat at the bottom, not blank.
        assert_eq!(spark(Some(&buf(&[0.0, 0.0])), 100.0), format!("{low}{low}"));
        // Against its own peak a row flat at 4% would draw every sample full
        // height, so most of the column would be solid and two rows could not
        // be told apart.
        assert_eq!(
            spark(Some(&buf(&[4.0; 3])), 100.0),
            format!("{low}{low}{low}")
        );
        // 400% and 4% are now different pictures, which is the point.
        assert_eq!(
            spark(Some(&buf(&[0.0, 400.0])), 100.0),
            format!("{low}{high}")
        );
        assert_eq!(spark(Some(&buf(&[0.0, 4.0])), 100.0), format!("{low}{low}"));
        // Full scale tops out, and above it pins rather than rescaling.
        assert_eq!(spark(Some(&buf(&[100.0])), 100.0), high.to_string());
        // Nothing on screen has a figure yet: the floor, not a divide by zero.
        assert_eq!(spark(Some(&buf(&[5.0])), 0.0), low.to_string());
        // One sample per value, so the cell never outgrows the column.
        assert_eq!(
            spark(Some(&buf(&[1.0; TREND])), 100.0).chars().count(),
            TREND
        );
    }

    fn flat_row(id: &str, trimmable: bool) -> Flat {
        Flat {
            id: id.to_string(),
            depth: 0,
            name: id.to_string(),
            nproc: 1,
            metrics: Metrics::default(),
            expandable: false,
            trimmable,
            search: None,
        }
    }

    /// What the terminal answers decides what is drawn, and where two answers
    /// are possible the cheaper transport for that connection wins.
    #[test]
    fn auto_prefers_the_cell_grid_locally_and_the_wire_cost_remotely() {
        let caps = |kitty, sixel| caps::Caps { kitty, sixel };
        // Locally the kitty protocol's pixels go through shared memory, and
        // its image is tied to the cell grid rather than repainted.
        assert_eq!(resolve_trend(caps(true, true), false), Trend::Kitty);
        assert_eq!(resolve_trend(caps(true, false), false), Trend::Kitty);
        // Over ssh that transport sends every pixel inline, far more than
        // sixel's run-length-encoded frame.
        assert_eq!(resolve_trend(caps(true, true), true), Trend::Sixel);
        // Only one on offer, so the connection does not come into it.
        assert_eq!(resolve_trend(caps(false, true), false), Trend::Sixel);
        assert_eq!(resolve_trend(caps(false, true), true), Trend::Sixel);
        assert_eq!(resolve_trend(caps(true, false), true), Trend::Kitty);
        // A terminal that answered neither gets the character ramp, which is
        // also what a terminal that did not answer at all gets.
        assert_eq!(resolve_trend(caps(false, false), false), Trend::Chars);
        assert_eq!(resolve_trend(caps::Caps::default(), true), Trend::Chars);
    }

    /// A sum is not on the scale the entries are drawn against, so it gets
    /// heft's blank rather than a mark pinned to the ceiling.
    #[test]
    fn an_aggregate_row_has_no_trend() {
        let history = HashMap::from([
            ("host".to_string(), VecDeque::from(vec![50.0])),
            ("a".to_string(), VecDeque::from(vec![50.0])),
        ]);
        let rows = [flat_row("host", false), flat_row("a", true)];
        let bands: Vec<Option<&VecDeque<f64>>> = rows
            .iter()
            .map(|r| r.trimmable.then(|| history.get(&r.id)).flatten())
            .collect();
        assert!(bands[0].is_none(), "Host is a sum, not an entry");
        assert!(bands[1].is_some());
    }

    /// A percentage is full at 100 whatever else is on screen. Everything else
    /// scales to the heaviest entry -- never to Host, which is the sum of the
    /// machine and would draw every real row flat along the bottom.
    #[test]
    fn the_scale_is_the_metric_s_own_or_the_heaviest_entry() {
        let mut history = HashMap::new();
        history.insert("host".to_string(), VecDeque::from(vec![9_000.0]));
        history.insert("a".to_string(), VecDeque::from(vec![10.0, 40.0]));
        history.insert("b".to_string(), VecDeque::from(vec![25.0]));
        let rows = vec![
            flat_row("host", false),
            flat_row("a", true),
            flat_row("b", true),
        ];
        // Each scale is a stored sample or a constant, never arithmetic, so it
        // is exact.
        let exactly = |got: f64, want: f64| (got - want).abs() < f64::EPSILON;
        assert!(
            exactly(
                trend_scale(Sort::from_label("core"), &rows, &history),
                100.0
            ),
            "a percentage does not depend on what else is drawn"
        );
        assert!(
            exactly(trend_scale(Sort::from_label("pss"), &rows, &history), 40.0),
            "the heaviest entry, and Host is not one"
        );
        assert!(
            exactly(
                trend_scale(Sort::from_label("pss"), &rows, &HashMap::new()),
                0.0
            ),
            "nothing measured yet"
        );
    }

    /// A clipped number is a wrong number: at 50 columns ratatui drew `20.1G`
    /// as `2`. Every column the layout keeps must have room for its whole
    /// width, and the ones it drops stay reachable with `←` / `→`.
    #[test]
    fn a_column_is_drawn_whole_or_not_at_all() {
        let cols = Columns::for_tui(&View::default());
        let width_of = |i: usize| cols.iter().nth(i).expect("column").width;
        let shown = scrolled(&cols, 0);
        for avail in [10_u16, 20, 30, 44, 50, 70, 100, 160, 400] {
            let (n, _) = columns_that_fit(&shown, avail);
            assert!(n >= 1, "at least one column always survives");
            if n < shown.len() {
                // The next column was refused, so it genuinely did not fit.
                let used: u16 = (0..n).map(|i| width_of(i) + u16::from(i > 0)).sum();
                assert!(
                    used + width_of(n) + 1 > avail,
                    "column {n} was dropped but fits in {avail}"
                );
            }
            // Never claims room it does not have, except for the one column
            // that always survives.
            if n > 1 {
                let used: u16 = (0..n).map(|i| width_of(i) + u16::from(i > 0)).sum();
                assert!(used <= avail, "{n} columns overflow {avail}");
            }
        }
        // Wider is never fewer columns.
        let (narrow, _) = columns_that_fit(&shown, 50);
        let (wide, _) = columns_that_fit(&shown, 160);
        assert!(wide > narrow, "a wider table must show more columns");
        // Scrolling moves the figures and never the name they belong to.
        let all = shown.len();
        let shown = scrolled(&cols, 3);
        assert_eq!(shown[0].label, "name");
        assert_eq!(shown.len(), all - 3);
    }

    /// `%CORE` reads a stalled cgroup as quiet, which is why the stall columns
    /// exist -- and why a figure in them has to look different from the zeros
    /// beside it.
    #[test]
    fn only_a_figure_in_trouble_is_marked() {
        let m = |cpu: Option<f64>| Metrics {
            cpu_stall_pct: cpu,
            ..Metrics::default()
        };
        // At the threshold, not merely past it.
        assert!(alarming("cpustall", &m(Some(STALL_ALARM))));
        assert!(!alarming("cpustall", &m(Some(STALL_ALARM - 0.1))));
        // A blank stall is no figure at all, so there is nothing to mark.
        assert!(!alarming("cpustall", &m(None)));
        // Every other column is left alone, including a large one.
        assert!(!alarming("core", &m(Some(99.0))));
        assert!(!alarming("name", &m(Some(99.0))));
    }

    /// On a short terminal a one-column overlay puts `?`/`F1` and every swatch
    /// below the fold. Wide enough, the keys take two columns and the whole
    /// overlay is barely taller than the table pane it covers.
    #[test]
    fn help_fits_a_short_wide_terminal() {
        let keys = help_text().lines().count();
        let wide = help_lines(137);
        assert_eq!(wide.len(), keys.div_ceil(2) + 1 + bar_key().len());
        let text = wide
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("F1") && text.contains("buf"), "{text}");
        assert_eq!(help_lines(60).len(), keys + 1 + bar_key().len());
        // Short descriptions are what let an ordinary 90-column terminal pair them.
        assert_eq!(help_lines(90).len(), wide.len());
    }

    #[test]
    fn help_text_aligns_keys() {
        let text = help_text();
        let lines: Vec<&str> = text.lines().collect();
        assert!(!lines.is_empty());
        assert!(lines.iter().all(|l| !l.is_empty()));
        for line in &lines {
            let chars: Vec<char> = line.chars().collect();
            assert!(chars.len() > 20);
            assert_eq!(chars[20], ' ');
        }
    }

    #[test]
    fn table_body_rows_two_header_no_box() {
        assert_eq!(table_body_rows(24, HEADER_ROWS), 18);
        assert_eq!(table_body_rows(6, HEADER_ROWS), 0);
        assert_eq!(table_body_rows(7, HEADER_ROWS), 1);
        // A machine with swap spends one more row on the header, so the table
        // gets one fewer -- and the arithmetic has to know, or the last row
        // would be drawn under the footer.
        assert_eq!(table_body_rows(24, HEADER_ROWS + 1), 17);
        assert_eq!(table_body_rows(7, HEADER_ROWS + 1), 0);
    }

    /// Swap earns a row of its own; a machine without it draws the two rows
    /// heft always drew, so nothing is spent on a tank that says nothing.
    #[test]
    fn the_header_grows_a_row_only_for_swap() {
        let g = 1024 * 1024 * 1024;
        let mut tree = tree_with_gpu(&mem::GpuPool::default());
        assert_eq!(header_rows(&tree), 2);
        assert!(swap_header_line(&tree, 100, 40).is_none());
        tree.swap.swap_total_bytes = 8 * g;
        tree.swap.swap_used_bytes = 2 * g;
        assert_eq!(header_rows(&tree), 3);
        let swap = swap_header_line(&tree, 100, 40).expect("a row").to_string();
        assert!(swap.starts_with(" SWAP ["), "{swap}");
        assert!(swap.contains("2.0G/8.0G"), "{swap}");
        assert_eq!(swap.chars().count(), 100);
        // Discrete VRAM still shares the MEMORY row: it is a second memory,
        // and its readout belongs beside the one it is being compared with.
        tree.vram_total_bytes = Some(12 * g);
        tree.vram_used_bytes = Some(6 * g);
        let mem = mem_header_line(&tree, 120).0.to_string();
        assert!(mem.contains("VRAM ["), "{mem}");
        assert!(!mem.contains("SWAP"), "swap left this row: {mem}");
    }

    #[test]
    fn the_sort_column_header_is_the_one_on_screen() {
        let cols = Columns::from_view(&View::default());
        assert_eq!(sort_header_title(&cols, 0, "pss"), Some("PSS"));
        assert_eq!(sort_header_title(&cols, 0, "name"), Some("NAME"));
        assert_eq!(sort_header_title(&cols, 1, "name"), None);
        let hidden = Columns::from_view(&View {
            hide_columns: vec!["pss".into()],
            ..View::default()
        });
        assert_eq!(sort_header_title(&hidden, 0, "pss"), None);
        assert_eq!(sort_header_title(&hidden, 0, "rss"), Some("RSS"));
        let _ = sort_header(cols.iter(), "pss");
    }

    fn sort_header_title(cols: &Columns, skip: usize, sort: &str) -> Option<&'static str> {
        cols.iter()
            .skip(skip)
            .find_map(|c| (c.label == sort).then_some(c.header))
    }

    /// Every ASCII substitute has to be one column, because the header lines
    /// are built to land on an exact width. `stacked_bar` takes its glyphs as
    /// arguments, so this checks the real render path rather than the table.
    /// no-color.org: presence and non-emptiness decide, never the value, so a
    /// shell that exports `NO_COLOR=0` still means it.
    #[test]
    fn no_color_reads_presence_not_value() {
        assert!(!no_color(None));
        assert!(!no_color(Some(OsStr::new(""))));
        for v in ["1", "0", "false", "no", "yes"] {
            assert!(no_color(Some(OsStr::new(v))), "{v}");
        }
    }

    #[test]
    fn an_ascii_bar_fills_exactly_as_many_cells_as_a_unicode_one() {
        let parts = |a: char, b: char, c: char| {
            [
                (30_u64, Color::Cyan, a),
                (30, Color::Magenta, b),
                (20, Color::Yellow, c),
            ]
        };
        for width in [1_usize, 7, 40, 137] {
            let uni: String = stacked_bar(width, &parts('█', '▓', '▒'), 100)
                .iter()
                .map(|s| s.content.as_ref())
                .collect();
            let asc: String = stacked_bar(width, &parts('#', '=', '+'), 100)
                .iter()
                .map(|s| s.content.as_ref())
                .collect();
            assert_eq!(uni.chars().count(), width, "unicode at {width}");
            assert_eq!(asc.chars().count(), width, "ascii at {width}");
            // Only the segments are arguments; the unfilled tail comes from
            // `glyph::light()`, which is process-wide and defaults to Unicode
            // here. Which character it is was checked in a pty against the
            // real binary; that it occupies one column is what this asserts.
        }
    }

    #[test]
    fn share_cells_sums_to_fill() {
        let cells = share_cells(&[25, 25, 50], 100, 10);
        assert_eq!(cells.iter().sum::<usize>(), 10);
        assert_eq!(cells, vec![3, 2, 5]);
    }

    #[test]
    fn share_cells_leaves_remainder_for_idle() {
        let cells = share_cells(&[18, 10, 5], 100, 20);
        assert_eq!(cells.iter().sum::<usize>(), 6);
    }

    #[test]
    fn cpu_header_omits_disk_rates_and_fills_width() {
        let tree = HostTree {
            cpu_pct: 9.6,
            cpu_user_pct: 5.0,
            cpu_system_pct: 3.0,
            cpu_wait_pct: 1.6,
            // A host with memory: the MEMORY row's `] used/total  ` is what
            // makes its suffix the longer of the two, and a zeroed tree prints
            // `] 0/0  ` instead, which no machine does.
            mem_used_bytes: 80 * 1024 * 1024 * 1024,
            mem_total_bytes: 125 * 1024 * 1024 * 1024,
            mem_cached_bytes: 20 * 1024 * 1024 * 1024,
            system: vec![IdentNode {
                id: "sys".into(),
                nproc: 1,
                metrics: Metrics {
                    disk_r_bps: Some(96.4e6),
                    disk_w_bps: Some(833.2e3),
                    ..Metrics::default()
                },
                instances: Vec::new(),
                containers: Vec::new(),
                ..IdentNode::default()
            }],
            ..HostTree::default()
        };
        let mut tree = tree;
        let width = 80;
        // The two rows as `draw_header` builds them: the CPU bar takes the
        // MEMORY row's first tank width, so the pair is checked together.
        let rows = |tree: &HostTree, width: usize| {
            let (mem, bar_w) = mem_header_line(tree, width);
            (
                cpu_header_line(tree, width, bar_w).to_string(),
                mem.to_string(),
            )
        };
        // The bar's closing bracket, which is the character a reader sees
        // stacked on the row below.
        let bracket = |line: &str| line.chars().position(|c| c == ']');

        let (text, mem) = rows(&tree, width);
        assert!(!text.contains("usr"), "the key is in the ? overlay: {text}");
        assert!(!text.contains("/s R"));
        assert!(!text.contains("/s W"));
        // The only check that catches a suffix that disagrees with the
        // width the bar subtracts: the rendered line must land on `width`.
        assert_eq!(text.chars().count(), width);
        assert_eq!(mem.chars().count(), width);
        // Each row's own slack differs with its figure; both bars are drawn to
        // the narrower one.
        assert_eq!(bracket(&text), bracket(&mem), "{text}\n{mem}");

        let (wide, wide_mem) = rows(&tree, 200);
        assert_eq!(wide.chars().count(), 200);
        assert_eq!(wide_mem.chars().count(), 200);
        assert_eq!(bracket(&wide), bracket(&wide_mem), "{wide}\n{wide_mem}");

        // A host with pressure renders no differently: no `psi` tail on this
        // row, for the reason `cpu_parts` gives.
        tree.psi_cpu_avg10 = Some(12.75);
        tree.psi_io_avg10 = None;
        tree.psi_mem_avg10 = Some(0.0);
        let (withpsi, psi_mem) = rows(&tree, width);
        assert!(!withpsi.contains("psi"), "{withpsi}");
        assert_eq!(withpsi.chars().count(), width);
        assert_eq!(bracket(&withpsi), bracket(&psi_mem), "{withpsi}\n{psi_mem}");

        // The one case that does not align, and the ceiling on `bar_w`: with
        // no memory at all the MEMORY suffix is the shorter of the two, and
        // this row stops at its own slack rather than overrunning the line to
        // reach the bracket below.
        let (cpu0, mem0) = rows(&HostTree::default(), width);
        assert_eq!(cpu0.chars().count(), width);
        assert_eq!(mem0.chars().count(), width);
        assert!(bracket(&cpu0) <= bracket(&mem0), "{cpu0}\n{mem0}");
    }

    fn tree_with_gpu(gpu: &mem::GpuPool) -> HostTree {
        let mem_total = 32 * 1024 * 1024 * 1024;
        HostTree {
            mem_used_bytes: 8 * 1024 * 1024 * 1024,
            mem_total_bytes: mem_total,
            vram_used_bytes: gpu.vram_used,
            vram_total_bytes: gpu.vram_total,
            gtt_used_bytes: gpu.gtt_used,
            unified_memory: mem::is_unified(mem_total, gpu),
            ..HostTree::default()
        }
    }

    #[test]
    fn discrete_vram_gets_its_own_capacity() {
        let g = 1024 * 1024 * 1024;
        let tree = tree_with_gpu(&mem::GpuPool {
            vram_used: Some(6 * g),
            vram_total: Some(12 * g),
            gtt_total: Some(4 * g),
            gtt_used: None,
        });
        assert!(!tree.unified_memory);
        let text = mem_header_line(&tree, 100).0.to_string();
        // VRAM is drawn against the card's own 12G, not MemTotal.
        assert!(text.contains("VRAM ["), "{text}");
        assert!(text.contains("6.0G/12.0G"), "{text}");
        assert!(text.contains("8.0G/32.0G"), "{text}");
        assert_eq!(text.chars().count(), 100);
    }

    #[test]
    fn discrete_gtt_still_paints_in_the_mem_bar() {
        let g = 1024 * 1024 * 1024;
        let mut tree = tree_with_gpu(&mem::GpuPool {
            vram_used: Some(6 * g),
            vram_total: Some(12 * g),
            gtt_total: Some(4 * g),
            gtt_used: None,
        });
        tree.system = vec![IdentNode {
            id: "sys".into(),
            nproc: 1,
            metrics: Metrics {
                gtt_bytes: Some(2 * g),
                ..Metrics::default()
            },
            instances: Vec::new(),
            containers: Vec::new(),
            ..IdentNode::default()
        }];
        let (line, _) = mem_header_line(&tree, 100);
        let text = line.to_string();
        // GTT stays in MEM with VRAM in its own tank: it is system RAM inside
        // the MEM bar's used.
        assert!(!text.contains("gtt"), "no legend on the bar: {text}");
        assert!(
            !text.contains("vram/"),
            "discrete vram is not a MEM segment"
        );
        assert!(line.spans.iter().any(|s| s.content.contains('▓')), "{text}");
        assert_eq!(text.chars().count(), 100);
    }

    #[test]
    fn unified_vram_stays_in_the_mem_bar() {
        let g = 1024 * 1024 * 1024;
        let tree = tree_with_gpu(&mem::GpuPool {
            vram_used: Some(g / 2),
            vram_total: Some(g),
            gtt_total: Some(30 * g),
            gtt_used: None,
        });
        assert!(tree.unified_memory);
        let text = mem_header_line(&tree, 100).0.to_string();
        assert!(!text.contains("VRAM ["), "{text}");
        assert_eq!(text.chars().count(), 100);
        // The bars carry no legend; `?` shows a swatch for every segment.
        let key = bar_key()
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        for label in [
            "usr", "sys", "wait", "vram", "gtt", "zram", "shm", "kernel", "anon", "other", "cache",
            "slab", "buf",
        ] {
            assert!(key.contains(label), "{label} missing from {key}");
        }
        // Every segment is told apart by its colour first.
        let colours: HashSet<Color> = mem_key().iter().map(|k| k.1).collect();
        assert_eq!(colours.len(), mem_key().len());
    }

    #[test]
    fn tank_widths_always_sum_to_the_row() {
        for width in [0, 1, 79, 80, 100, 201] {
            for tanks in 1..=3 {
                let w = tank_widths(width, tanks);
                assert_eq!(w.len(), tanks);
                assert_eq!(w.iter().sum::<usize>(), width, "{width}/{tanks}");
            }
        }
        // MEM keeps the remainder: a side tank needs a fixed 32 whatever the
        // terminal is, and an even split halved the CPU bar along with it.
        assert_eq!(tank_widths(101, 2), vec![69, 32]);
        // Two side tanks want 64, but the half-row cap binds first, so MEM
        // still keeps half rather than a third.
        assert_eq!(tank_widths(120, 3), vec![60, 30, 30]);
        assert_eq!(tank_widths(200, 2), vec![168, 32], "MEM takes the slack");
        // Narrow enough that the fixed budget would starve MEM: back to an
        // even split rather than a bar with nothing in it.
        assert_eq!(tank_widths(40, 2), vec![20, 20]);
        assert_eq!(tank_widths(60, 3), vec![30, 15, 15]);
        assert_eq!(tank_widths(80, 1), vec![80], "no side tanks, no split");
    }

    /// The machine this was written on has `SwapTotal: 0`, and there the header
    /// must be byte-identical to the one heft draws with no swap row.
    #[test]
    fn a_swapless_host_gets_no_swap_tank() {
        let tree = tree_with_gpu(&mem::GpuPool::default());
        assert_eq!(tree.swap.swap_total_bytes, 0);
        let text = mem_header_line(&tree, 100).0.to_string();
        assert!(!text.contains("SWAP"), "{text}");
        assert!(text.starts_with(" MEM ["), "no swap, no padding: {text}");
        assert_eq!(text.chars().count(), 100);
    }

    /// Labels are right-aligned to the longest, so the opening bracket lands
    /// in one column on every row: a bar that starts a column further along
    /// than the one above it reads as a different scale.
    ///
    /// To the longest *on screen*, though. Most machines have neither swap nor
    /// a discrete card, and there the header must be the one heft draws with no
    /// swap row rather than one carrying a column of padding for a label that
    /// is not drawn.
    #[test]
    fn a_plain_machine_pads_nothing() {
        let tree = tree_with_gpu(&mem::GpuPool::default());
        assert_eq!(tree.swap.swap_total_bytes, 0);
        assert_eq!(label_width(&tree), 3);
        let (mem, bar_w) = mem_header_line(&tree, 120);
        assert!(mem.to_string().starts_with(" MEM ["), "{mem}");
        let cpu = cpu_header_line(&tree, 120, bar_w).to_string();
        assert!(cpu.starts_with(" CPU ["), "{cpu}");
        assert_eq!(mem.to_string().find('[').unwrap(), 5);
        assert_eq!(cpu.find('[').unwrap(), 5);
        // A discrete card brings VRAM, which is as long as SWAP, so the pad
        // arrives for that too rather than only for swap.
        let mut vram = tree.clone();
        vram.unified_memory = false;
        vram.vram_total_bytes = Some(12 * 1024 * 1024 * 1024);
        assert_eq!(label_width(&vram), 4);
        assert!(
            mem_header_line(&vram, 120)
                .0
                .to_string()
                .starts_with("  MEM [")
        );
    }

    #[test]
    fn every_header_bar_opens_in_the_same_column() {
        let g = 1024 * 1024 * 1024;
        let mut tree = tree_with_gpu(&mem::GpuPool::default());
        tree.swap.swap_total_bytes = 8 * g;
        tree.swap.swap_used_bytes = 2 * g;
        let (mem, bar_w) = mem_header_line(&tree, 120);
        let rows = [
            cpu_header_line(&tree, 120, bar_w).to_string(),
            mem.to_string(),
            swap_header_line(&tree, 120, bar_w)
                .expect("a row")
                .to_string(),
        ];
        let opens: Vec<usize> = rows.iter().map(|r| r.find('[').expect("a bar")).collect();
        assert_eq!(opens, vec![6, 6, 6], "{rows:#?}");
        // And the closing brackets already stacked, which is what the shared
        // bar width is for; both ends line up now.
        let closes: Vec<usize> = rows.iter().map(|r| r.find(']').expect("a bar")).collect();
        assert_eq!(closes[0], closes[1]);
        assert_eq!(closes[1], closes[2]);
    }

    /// Swap is a device, not a slice of `MemTotal`: painting it inside the MEM
    /// bar would put pages that are not in RAM into the RAM figure.
    #[test]
    fn swap_is_never_a_segment_of_the_mem_bar() {
        let g = 1024 * 1024 * 1024;
        let mut tree = tree_with_gpu(&mem::GpuPool::default());
        tree.swap.swap_total_bytes = 8 * g;
        tree.swap.swap_used_bytes = 2 * g;
        let mem = mem_header_line(&tree, 100).0.to_string();
        assert!(mem.contains("8.0G/32.0G"), "RAM only: {mem}");
        assert!(!mem.contains("SWAP"), "{mem}");
        assert_eq!(mem.chars().count(), 100);
        let swap = swap_header_line(&tree, 100, 40).expect("a row").to_string();
        assert!(swap.contains("2.0G/8.0G"), "{swap}");
        assert_eq!(swap.chars().count(), 100);
    }

    /// Swap has its own row, so the bars above keep their swapless width.
    #[test]
    fn swap_costs_the_mem_and_cpu_bars_nothing() {
        let g = 1024 * 1024 * 1024;
        let mut swapped = tree_with_gpu(&mem::GpuPool::default());
        let plain = mem_header_line(&swapped, 120).1;
        swapped.swap.swap_total_bytes = 8 * g;
        swapped.swap.swap_used_bytes = 2 * g;
        let with_swap = mem_header_line(&swapped, 120).1;
        // One column, and that one is the label pad that lines `[` up with
        // SWAP's -- not a share of the row. The even split made it 24.
        assert_eq!(with_swap, plain - 1, "MEM went {plain} -> {with_swap}");
        // All three brackets stack in one column.
        let cpu = cpu_header_line(&swapped, 120, with_swap).to_string();
        let swap = swap_header_line(&swapped, 120, with_swap).expect("a row");
        let bar_of = |s: &str| {
            s.split_once('[')
                .unwrap()
                .1
                .split_once(']')
                .unwrap()
                .0
                .chars()
                .count()
        };
        assert_eq!(bar_of(&cpu), with_swap);
        assert_eq!(bar_of(&swap.to_string()), with_swap);
        assert_eq!(cpu.chars().count(), 120);
        assert_eq!(swap.to_string().chars().count(), 120);
    }

    fn flat(depth: u16, name: &str) -> Flat {
        Flat {
            search: None,
            id: name.to_string(),
            depth,
            name: name.to_string(),
            nproc: 1,
            metrics: Metrics::default(),
            expandable: false,
            trimmable: true,
        }
    }

    fn test_app() -> App {
        let view = View::default();
        App {
            cols: Columns::from_view(&view),
            filter_re: Filter::new(&view.filter),
            filter_ok: true,
            tree: HostTree::default(),
            cursor: 0,
            row_off: 0,
            row_vis: 10,
            expand: HashSet::new(),
            view,
            filter_edit: false,
            goto_edit: false,
            goto: String::new(),
            want_id: None,
            col_off: 0,
            status: String::new(),
            overlay: Overlay::None,
            paused: None,
            history: HashMap::new(),
            kgp: None,
            trend: Trend::Chars,
            sixel_out: None,
            sorted_by: String::new(),
            trend_w: TREND,
        }
    }

    /// No Ctrl or Alt combination reaches its bare binding: Ctrl-C must not
    /// move the sort, Ctrl-D must not flip `desc`, and Ctrl-S must not write
    /// `view.json`. Raw mode turns ISIG off, so nothing else catches these.
    #[test]
    fn a_modified_key_never_reaches_its_bare_binding() {
        let ctrl = KeyModifiers::CONTROL;
        let rows = filter_rows();

        for (key, what) in [
            ('d', "sort direction"),
            ('s', "view save"),
            ('H', "hide column"),
            ('u', "unhide column"),
            ('g', "goto pid"),
            ('n', "filter match"),
        ] {
            let mut app = test_app();
            let before = (
                app.view.sort.clone(),
                app.view.desc,
                app.view.hide_columns.clone(),
            );
            let quit = handle_key(&mut app, KeyCode::Char(key), ctrl, &rows).unwrap();
            assert_eq!(
                (
                    app.view.sort.clone(),
                    app.view.desc,
                    app.view.hide_columns.clone()
                ),
                before,
                "ctrl-{key} reached the {what} binding"
            );
            assert!(!quit, "ctrl-{key} quit");
            assert!(!app.goto_edit, "ctrl-{key} opened goto");
            assert!(app.want_id.is_none(), "ctrl-{key} set want_id");
            assert_eq!(app.cursor, 0, "ctrl-{key} moved the cursor");
        }

        // Alt and Super are dropped outright; neither quits nor acts.
        let mut app = test_app();
        assert!(!handle_key(&mut app, KeyCode::Char('d'), KeyModifiers::ALT, &rows).unwrap());
        assert_eq!(app.view.desc, View::default().desc);

        // A capital is how you type one: SHIFT must still reach the bindings.
        let mut app = test_app();
        app.filter_edit = true;
        handle_key(&mut app, KeyCode::Char('A'), KeyModifiers::SHIFT, &rows).unwrap();
        assert_eq!(app.view.filter, "A");

        // SHIFT on an arrow changes the sort and must not fall through to the
        // bare arrow's column scroll; `]` and `[` do the same unshifted.
        let mut app = test_app();
        handle_key(&mut app, KeyCode::Right, KeyModifiers::SHIFT, &rows).unwrap();
        let shifted = app.view.sort.clone();
        assert_ne!(shifted, View::default().sort);
        assert_eq!(app.col_off, 0);
        handle_key(&mut app, KeyCode::Char('['), KeyModifiers::NONE, &rows).unwrap();
        assert_eq!(app.view.sort, View::default().sort);
        handle_key(&mut app, KeyCode::Char(']'), KeyModifiers::NONE, &rows).unwrap();
        assert_eq!(app.view.sort, shifted);

        // And Ctrl-C quits out of the filter editor too, rather than typing.
        let mut app = test_app();
        app.filter_edit = true;
        assert!(handle_key(&mut app, KeyCode::Char('c'), ctrl, &rows).unwrap());
        assert!(app.view.filter.is_empty(), "ctrl-c must not type a `c`");
        assert!(
            app.expand.is_empty(),
            "ctrl-c must not collapse to default_expand"
        );
    }

    #[test]
    fn hide_hides_the_sort_column_and_u_puts_it_back() {
        let rows = filter_rows();
        let none = KeyModifiers::NONE;
        let mut app = test_app();
        assert_eq!(app.view.sort, "pss");
        handle_key(&mut app, KeyCode::Char('H'), none, &rows).unwrap();
        assert_eq!(
            app.view.hide_columns.last().map(String::as_str),
            Some("pss")
        );
        assert_eq!(app.view.sort, "swap");
        handle_key(&mut app, KeyCode::Char('u'), none, &rows).unwrap();
        assert_eq!(app.view.hide_columns, View::default().hide_columns);
        assert!(app.cols.iter().any(|c| c.label == "pss"));
    }

    #[test]
    fn the_footer_marker_tracks_every_edit_to_the_pattern() {
        let rows: Vec<Flat> = Vec::new();
        let none = KeyModifiers::NONE;
        let mut app = test_app();
        app.filter_edit = true;

        // Half-written: the table keeps the last pattern that worked, and the
        // footer has to say so.
        for c in ['a', 'p', 'p', '['] {
            handle_key(&mut app, KeyCode::Char(c), none, &rows).unwrap();
        }
        assert!(!app.filter_ok, "`app[` is not a pattern");

        handle_key(&mut app, KeyCode::Char('a'), none, &rows).unwrap();
        handle_key(&mut app, KeyCode::Char(']'), none, &rows).unwrap();
        assert!(app.filter_ok, "`app[a]` is one");

        // Backspacing back into a broken pattern brings it back.
        handle_key(&mut app, KeyCode::Backspace, none, &rows).unwrap();
        assert!(!app.filter_ok, "backspace put it back to `app[a`");

        // Esc empties the pattern, and an empty one filters nothing and
        // compiles fine.
        handle_key(&mut app, KeyCode::Esc, none, &rows).unwrap();
        assert!(app.view.filter.is_empty());
        assert!(app.filter_ok, "an empty pattern is not a broken one");
    }

    fn names(rows: &[Flat]) -> Vec<&str> {
        rows.iter().map(|r| r.name.as_str()).collect()
    }

    /// Host / alice / {Applications / [firefox, cursor], User Services / pipewire}
    /// and Host / bob / Applications / vim.
    fn filter_rows() -> Vec<Flat> {
        vec![
            flat(0, "Host"),
            flat(1, "alice"),
            flat(2, "Applications"),
            flat(3, "firefox"),
            flat(3, "cursor"),
            flat(2, "User Services"),
            flat(3, "pipewire"),
            flat(1, "bob"),
            flat(2, "Applications"),
            flat(3, "vim"),
        ]
    }

    fn f(pattern: &str) -> Filter {
        Filter::new(pattern).expect("test patterns compile")
    }

    #[test]
    fn keep_matches_keeps_the_path_to_a_leaf() {
        let mut rows = filter_rows();
        keep_rows(&mut rows, &f("firefox"));
        assert_eq!(names(&rows), ["Host", "alice", "Applications", "firefox"]);
    }

    #[test]
    fn keep_matches_drops_shallower_rows_that_are_not_ancestors() {
        // A match under bob keeps bob's chain only; alice's folders are
        // shallower than the match but sit on another branch, so they must not
        // survive as empty headers.
        let mut rows = filter_rows();
        keep_rows(&mut rows, &f("vim"));
        assert_eq!(names(&rows), ["Host", "bob", "Applications", "vim"]);
    }

    #[test]
    fn keep_matches_drops_children_of_a_matching_folder() {
        let mut rows = filter_rows();
        keep_rows(&mut rows, &f("applications"));
        assert_eq!(
            names(&rows),
            ["Host", "alice", "Applications", "bob", "Applications"]
        );
    }

    /// A bare substring has always matched regardless of case, and every saved
    /// `view.json` was written against that, so the regex is case-insensitive
    /// unless the pattern turns it off.
    #[test]
    fn a_filter_ignores_case_unless_the_pattern_says_otherwise() {
        let mut rows = filter_rows();
        keep_rows(&mut rows, &f("user services"));
        assert_eq!(names(&rows), ["Host", "alice", "User Services"]);

        let mut rows = filter_rows();
        keep_rows(&mut rows, &f("Firefox"));
        assert_eq!(names(&rows), ["Host", "alice", "Applications", "firefox"]);

        let mut rows = filter_rows();
        keep_rows(&mut rows, &f("(?-i)Firefox"));
        assert!(rows.is_empty(), "(?-i) turns the default back off");
    }

    /// The reason for the engine at all: a substring cannot say "these two and
    /// nothing else", and `--filter chrome` matching `chrome-sandbox` is the
    /// case that made the column noisy.
    #[test]
    fn a_filter_can_anchor_and_alternate() {
        let mut rows = filter_rows();
        keep_rows(&mut rows, &f("^(firefox|vim)$"));
        assert_eq!(
            names(&rows),
            [
                "Host",
                "alice",
                "Applications",
                "firefox",
                "bob",
                "Applications",
                "vim"
            ]
        );

        // An anchored name that only appears as a substring elsewhere.
        let mut rows = filter_rows();
        keep_rows(&mut rows, &f("^app"));
        assert_eq!(
            names(&rows),
            ["Host", "alice", "Applications", "bob", "Applications"]
        );
    }

    #[test]
    fn an_unusable_pattern_compiles_to_nothing_rather_than_panicking() {
        assert!(Filter::new("[").is_none());
        assert!(Filter::new("a(").is_none());
        assert!(Filter::new("").is_some(), "an empty pattern is legal");
    }

    fn ident(id: &str) -> IdentNode {
        IdentNode {
            id: id.into(),
            nproc: 1,
            metrics: Metrics::default(),
            instances: Vec::new(),
            containers: Vec::new(),
            scope: None,
        }
    }

    fn apps_tree(apps: Vec<IdentNode>) -> HostTree {
        use crate::types::UserNode;
        HostTree {
            users: vec![UserNode {
                uid: cpu::euid(),
                name: "me".into(),
                applications: apps,
                ..UserNode::default()
            }],
            ..HostTree::default()
        }
    }

    /// Every folder row exists for every user and for the host, but only the
    /// set HUMANS.md documents opens on a fresh start.
    #[test]
    fn default_expand_opens_only_the_documented_folders() {
        use crate::types::UserNode;
        let me = cpu::euid();
        let user = |uid: u32, name: &str| UserNode {
            uid,
            name: name.into(),
            applications: vec![ident("app")],
            user_services: vec![ident("svc")],
            containers: vec![ident("ctr")],
            ..UserNode::default()
        };
        let tree = HostTree {
            users: vec![user(me, "me"), user(me + 1, "other")],
            containers: vec![ident("hostctr")],
            system: vec![ident("kthread")],
            ..HostTree::default()
        };
        let rows = flatten(&tree, &default_expand(), &View::default(), None);
        let got: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
        assert_eq!(
            got,
            [
                "host".to_string(),
                format!("user:{me}"),
                format!("user:{me}/apps"),
                format!("user:{me}/apps/app"),
                format!("user:{me}/services"),
                format!("user:{me}/agents"),
                format!("user:{me}/containers"),
                format!("user:{me}/containers/ctr"),
                format!("user:{}", me + 1),
                "host/containers".to_string(),
                "host/system".to_string(),
            ]
        );
    }

    /// On a user with no containers, `user:{uid}/containers` is in the default
    /// expand set, so the empty folder would draw the expanded marker over
    /// nothing. A folder with no identities is not expandable; the id
    /// stays in the set so the first container that appears still opens.
    #[test]
    fn empty_folders_do_not_draw_as_expanded() {
        use crate::types::UserNode;
        let me = cpu::euid();
        let tree = HostTree {
            users: vec![UserNode {
                uid: me,
                name: "me".into(),
                applications: vec![ident("app")],
                ..UserNode::default()
            }],
            ..HostTree::default()
        };
        let rows = flatten(&tree, &default_expand(), &View::default(), None);
        let find = |suffix: &str| {
            let id = format!("user:{me}/{suffix}");
            rows.iter()
                .find(|r| r.id == id)
                .unwrap_or_else(|| panic!("missing {id}"))
        };
        assert!(find("apps").expandable);
        assert_eq!(find("apps").name, "Applications (1)");
        assert!(!find("services").expandable);
        assert_eq!(find("services").name, "User Services (0)");
        assert!(!find("containers").expandable);
        assert_eq!(find("containers").name, "Containers (0)");
        assert_eq!(
            rows.iter()
                .find(|r| r.id == format!("user:{me}"))
                .unwrap()
                .name,
            "me"
        );
        assert_eq!(
            rows.iter()
                .find(|r| r.id == "host/containers")
                .unwrap()
                .name,
            "Containers (0)"
        );
        assert_eq!(
            rows.iter().find(|r| r.id == "host/system").unwrap().name,
            "System (0)"
        );
        assert!(
            !rows
                .iter()
                .any(|r| r.id.starts_with(&format!("user:{me}/containers/"))),
            "an empty Containers folder must not grow child rows"
        );
        assert!(default_expand().contains(&format!("user:{me}/containers")));
    }

    fn proc_tree(parent: u32, child: u32) -> HostTree {
        use crate::types::InstanceNode;
        apps_tree(vec![IdentNode {
            id: "firefox".into(),
            nproc: 2,
            instances: vec![InstanceNode {
                key: "firefox/1".into(),
                nproc: 2,
                processes: vec![ProcNode {
                    pid: parent,
                    name: "firefox".into(),
                    children: vec![ProcNode {
                        pid: child,
                        name: "worker".into(),
                        ..ProcNode::default()
                    }],
                    ..ProcNode::default()
                }],
                ..InstanceNode::default()
            }],
            ..IdentNode::default()
        }])
    }

    #[test]
    fn prune_expand_drops_a_pid_the_tree_no_longer_has() {
        let tree = proc_tree(10, 11);
        let me = cpu::euid();
        let live = format!("user:{me}/apps/firefox/i/firefox/1/p/10");
        let dead = format!("user:{me}/apps/firefox/i/firefox/1/p/99");
        let mut expand = HashSet::from([live.clone(), dead.clone()]);
        prune_expand(&tree, &mut expand);
        assert!(expand.contains(&live));
        assert!(!expand.contains(&dead));
    }

    #[test]
    fn goto_expands_ancestors_and_sets_want_id() {
        let none = KeyModifiers::NONE;
        let tree = proc_tree(10, 11);
        let mut app = test_app();
        app.tree = tree.clone();
        app.expand = default_expand();
        let expand_before = app.expand.clone();
        let cursor_before = app.cursor;
        handle_key(&mut app, KeyCode::Char('g'), none, &[]).unwrap();
        for c in ['1', '1'] {
            handle_key(&mut app, KeyCode::Char(c), none, &[]).unwrap();
        }
        handle_key(&mut app, KeyCode::Enter, none, &[]).unwrap();
        let id = app.want_id.as_deref().expect("want_id");
        assert!(id.ends_with("/p/11"), "{id}");
        let me = cpu::euid();
        let inst = format!("user:{me}/apps/firefox/i/firefox/1");
        for ancestor in [
            "host".to_string(),
            format!("user:{me}"),
            format!("user:{me}/apps"),
            format!("user:{me}/apps/firefox"),
            inst.clone(),
            format!("{inst}/p/10"),
        ] {
            assert!(app.expand.contains(&ancestor), "missing {ancestor}");
        }
        let cursor_id = app.want_id.take().unwrap();
        let rows = flatten(&app.tree, &app.expand, &app.view, None);
        app.cursor = remap_cursor(&rows, &cursor_id);
        assert_eq!(row_pid(&rows[app.cursor].id), Some(11));

        let mut app = test_app();
        app.tree = tree;
        app.expand = expand_before.clone();
        app.cursor = cursor_before;
        handle_key(&mut app, KeyCode::Char('g'), none, &[]).unwrap();
        handle_key(&mut app, KeyCode::Char('9'), none, &[]).unwrap();
        handle_key(&mut app, KeyCode::Enter, none, &[]).unwrap();
        assert!(app.want_id.is_none());
        assert_eq!(app.expand, expand_before);
        assert_eq!(app.cursor, cursor_before);
        assert!(app.status.contains('9'), "{}", app.status);
    }

    #[test]
    fn next_and_prev_filter_match_skip_headers_and_wrap() {
        let none = KeyModifiers::NONE;
        let tree = apps_tree(vec![ident("firefox"), ident("foot")]);
        let mut app = test_app();
        app.tree = tree;
        app.expand = default_expand();
        app.view.filter = "f".into();
        app.filter_re = Filter::new("f");
        let rows = flatten(&app.tree, &app.expand, &app.view, app.filter_re.as_ref());
        app.cursor = 0;
        assert!(!rows[0].trimmable, "Host is the starting row");
        handle_key(&mut app, KeyCode::Char('n'), none, &rows).unwrap();
        assert!(rows[app.cursor].trimmable);
        let first = app.cursor;
        handle_key(&mut app, KeyCode::Char('n'), none, &rows).unwrap();
        let second = app.cursor;
        assert_ne!(first, second);
        assert!(rows[second].trimmable);
        handle_key(&mut app, KeyCode::Char('N'), none, &rows).unwrap();
        assert_eq!(app.cursor, first);
        handle_key(&mut app, KeyCode::Char('N'), none, &rows).unwrap();
        assert_eq!(app.cursor, second);

        app.view.filter.clear();
        let stuck = app.cursor;
        handle_key(&mut app, KeyCode::Char('n'), none, &rows).unwrap();
        assert_eq!(app.cursor, stuck);
        assert_eq!(app.want_id.as_deref(), Some(rows[stuck].id.as_str()));
    }

    #[test]
    fn expand_all_reveals_hidden_processes_and_c_restores_default() {
        let none = KeyModifiers::NONE;
        let tree = proc_tree(10, 11);
        let mut app = test_app();
        app.tree = tree;
        app.expand = default_expand();
        let hidden = flatten(&app.tree, &app.expand, &View::default(), None);
        assert!(hidden.iter().all(|r| row_pid(&r.id).is_none()));
        handle_key(&mut app, KeyCode::Char('E'), none, &hidden).unwrap();
        let shown = flatten(&app.tree, &app.expand, &View::default(), None);
        assert!(shown.iter().any(|r| row_pid(&r.id) == Some(10)));
        assert!(shown.iter().any(|r| row_pid(&r.id) == Some(11)));
        handle_key(&mut app, KeyCode::Char('c'), none, &shown).unwrap();
        assert_eq!(app.expand, default_expand());
    }

    #[test]
    fn a_failed_view_save_is_a_status_not_an_error() {
        let msg = view_save_status(Err("permission denied".into()));
        assert!(msg.starts_with("save failed: "), "{msg}");
        assert!(msg.contains("permission denied"), "{msg}");
        let ok = view_save_status(Ok(()));
        assert!(ok.starts_with("saved "), "{ok}");
    }
}
