use std::borrow::Cow;
use std::cmp::Ordering;
use std::io::{self, Write};
use std::time::Duration;
use unicode_truncate::UnicodeTruncateStr;
use unicode_width::UnicodeWidthStr;

use serde::Serialize;

use crate::config::{self, View};
use crate::num::f64_of;
use crate::proc;
use crate::types::{
    Error, Folder, HostTree, IdentNode, InstanceNode, MemberContainer, Metrics, ProcNode, UserNode,
    folder_nproc, host_metrics, sum_idents, tree_host_nproc, user_metrics, user_nproc,
};

/// One table column. Adding a column here is the whole change: it reaches the
/// `--once` table, the TUI table, and the sort cycle at once.
pub(crate) struct Column {
    /// Persisted in the saved view, so renaming one invalidates that sort.
    pub(crate) label: &'static str,
    pub(crate) header: &'static str,
    pub(crate) width: u16,
    pub(crate) fmt: fn(&str, u32, &Metrics) -> String,
    /// A percentage, full at 100 whatever else is on screen (`Sort::trend_full`).
    pub(crate) pct: bool,
    /// One of the stall trio: alarmed in the TUI (`ui::alarming`) and hidden
    /// by default (`config::default_hidden`).
    pub(crate) stall: bool,
    /// `None` on the name column: it has no numeric key, and it inverts the
    /// sort direction so the numeric default of high-to-low still reads A-Z.
    /// The inner `None` is a metric heft could not read (EACCES), which is not
    /// a zero and sorts last in either direction.
    pub(crate) key: Option<fn(u32, &Metrics) -> Option<f64>>,
}

/// What ordering needs from a row. Identity, instance, member container and
/// process rows all reduce to the three values the table already formats, so
/// one comparator orders every level of the tree.
type Row<'a> = (&'a str, u32, &'a Metrics);

pub(crate) const COLUMNS: &[Column] = &[
    Column {
        label: "name",
        header: "NAME",
        width: 28,
        fmt: |name, _, _| name.to_string(),
        pct: false,
        stall: false,
        key: None,
    },
    // A picture of the sort metric's recent history, against the scale
    // `ui::trend_scale` gives the frame. Its `fmt`
    // is empty and the TUI substitutes the drawn cell: `--once` and `--json`
    // take two walks and have no history, so a blank there is the truth
    // rather than a gap. `key: None` and not in the sort cycle — a trend has
    // no order.
    Column {
        label: "spark",
        header: "TREND",
        width: 9,
        fmt: |_, _, _| String::new(),
        pct: false,
        stall: false,
        key: None,
    },
    Column {
        label: "nproc",
        header: "N",
        width: 4,
        fmt: |_, n, _| n.to_string(),
        pct: false,
        stall: false,
        key: Some(|n, _| Some(f64::from(n))),
    },
    // `N` counts processes, so a thread leak was invisible: one process with
    // 4000 threads and one with none rendered identically.
    Column {
        label: "threads",
        header: "THR",
        width: 5,
        fmt: |_, _, m| m.threads.map_or_default(|t| t.to_string()),
        pct: false,
        stall: false,
        key: Some(|_, m| opt_u(m.threads)),
    },
    // Open fds. Blank on a kernel thread and until the first fd scan; between
    // scans the count is the one `proc` already held, the way PSS is.
    Column {
        label: "fds",
        header: "FD",
        width: 5,
        fmt: |_, _, m| m.fds.map_or_default(|n| n.to_string()),
        pct: false,
        stall: false,
        key: Some(|_, m| opt_u(m.fds)),
    },
    // Oldest, not a sum — see `Metrics::age_secs`.
    Column {
        label: "age",
        header: "AGE",
        width: 5,
        fmt: |_, _, m| fmt_age(m.age_secs),
        pct: false,
        stall: false,
        key: Some(|_, m| opt_u(m.age_secs)),
    },
    Column {
        label: "state",
        header: "STATE",
        width: 5,
        fmt: |_, _, m| m.state.map_or_default(String::from),
        pct: false,
        stall: false,
        key: Some(|_, m| m.state.map(|c| f64::from(u32::from(c)))),
    },
    Column {
        label: "core",
        header: "%CORE",
        width: 7,
        fmt: |_, _, m| fmt_pct(m.cpu_core_pct),
        pct: true,
        stall: false,
        key: Some(|_, m| Some(m.cpu_core_pct)),
    },
    Column {
        label: "machine",
        header: "%MACH",
        width: 7,
        fmt: |_, _, m| fmt_pct(m.cpu_machine_pct),
        pct: true,
        stall: false,
        key: Some(|_, m| Some(m.cpu_machine_pct)),
    },
    Column {
        label: "pss",
        header: "PSS",
        width: 8,
        fmt: |_, _, m| fmt_bytes(m.pss_bytes),
        pct: false,
        stall: false,
        key: Some(|_, m| opt_u(m.pss_bytes)),
    },
    Column {
        label: "rss",
        header: "RSS",
        width: 8,
        fmt: |_, _, m| fmt_bytes(m.rss_bytes),
        pct: false,
        stall: false,
        key: Some(|_, m| opt_u(m.rss_bytes)),
    },
    // Blank, not 0, on a machine with no swap: `SwapTotal: 0` means no figure
    // exists rather than nothing being paged out, the same distinction the
    // NETNS columns draw below.
    Column {
        label: "swap",
        header: "SWAP",
        width: 6,
        fmt: |_, _, m| fmt_bytes(m.swap_bytes),
        pct: false,
        stall: false,
        key: Some(|_, m| opt_u(m.swap_bytes)),
    },
    Column {
        label: "cgmem",
        header: "CG MEM",
        width: 11,
        fmt: |_, _, m| fmt_cg_mem(m),
        pct: false,
        stall: false,
        key: Some(|_, m| opt_u(m.cgroup_mem_current_bytes)),
    },
    Column {
        label: "vram",
        header: "VRAM",
        width: 8,
        fmt: |_, _, m| fmt_bytes(m.vram_bytes),
        pct: false,
        stall: false,
        key: Some(|_, m| opt_u(m.vram_bytes)),
    },
    Column {
        label: "gtt",
        header: "GTT",
        width: 8,
        fmt: |_, _, m| fmt_bytes(m.gtt_bytes),
        pct: false,
        stall: false,
        key: Some(|_, m| opt_u(m.gtt_bytes)),
    },
    Column {
        label: "gfx",
        header: "GFX",
        width: 5,
        fmt: |_, _, m| fmt_opt_pct(m.gfx_pct),
        pct: true,
        stall: false,
        key: Some(|_, m| m.gfx_pct),
    },
    Column {
        label: "compute",
        header: "CMP",
        width: 5,
        fmt: |_, _, m| fmt_opt_pct(m.compute_pct),
        pct: true,
        stall: false,
        key: Some(|_, m| m.compute_pct),
    },
    Column {
        label: "diskr",
        header: "DISK R",
        width: 8,
        fmt: |_, _, m| fmt_rate(m.disk_r_bps),
        pct: false,
        stall: false,
        key: Some(|_, m| m.disk_r_bps),
    },
    Column {
        label: "diskw",
        header: "DISK W",
        width: 8,
        fmt: |_, _, m| fmt_rate(m.disk_w_bps),
        pct: false,
        stall: false,
        key: Some(|_, m| m.disk_w_bps),
    },
    // NETNS, not NET: the counter belongs to a network namespace. Naming the
    // column after the resource would make a blank cell read as "this process
    // moved no bytes" when it means no figure exists (EACCES, or a process
    // that shares a container netns already billed on the container row) —
    // the blank contract every other column already uses.
    // Stall, not PSI: the column says what the number means to someone who has
    // never heard of pressure stall information. It is a percentage of the
    // interval the cgroup had at least one task waiting, so it answers what
    // %CORE and PSS cannot — this row is slow because it is *not* running.
    // Blank on every row that is not exactly one non-root cgroup, which is the
    // NETNS blank contract again: no figure exists, rather than a zero.
    Column {
        label: "cpustall",
        header: "CPU ST",
        width: 6,
        fmt: |_, _, m| fmt_opt_pct(m.cpu_stall_pct),
        pct: true,
        stall: true,
        key: Some(|_, m| m.cpu_stall_pct),
    },
    Column {
        label: "iostall",
        header: "IO ST",
        width: 6,
        fmt: |_, _, m| fmt_opt_pct(m.io_stall_pct),
        pct: true,
        stall: true,
        key: Some(|_, m| m.io_stall_pct),
    },
    Column {
        label: "memstall",
        header: "MEM ST",
        width: 6,
        fmt: |_, _, m| fmt_opt_pct(m.mem_stall_pct),
        pct: true,
        stall: true,
        key: Some(|_, m| m.mem_stall_pct),
    },
    Column {
        label: "netns_rx",
        header: "NETNS RX",
        width: 8,
        fmt: |_, _, m| fmt_rate(m.net_rx_bps),
        pct: false,
        stall: false,
        key: Some(|_, m| m.net_rx_bps),
    },
    Column {
        label: "netns_tx",
        header: "NETNS TX",
        width: 8,
        fmt: |_, _, m| fmt_rate(m.net_tx_bps),
        pct: false,
        stall: false,
        key: Some(|_, m| m.net_tx_bps),
    },
];

/// Byte counts stay exact in f64 out past 9 PB, so one key type covers the
/// integer and rate columns alike.
fn opt_u(v: Option<u64>) -> Option<f64> {
    v.map(f64_of)
}

/// The columns one surface renders, as indices into `COLUMNS` in display
/// order.
///
/// Visibility is resolved once, here, so no render site branches on it — and
/// nothing about it reaches sampling: heft reads `/proc` files, not columns, so
/// a hidden column costs exactly the same walk and the roll-up invariants still
/// hold over every metric.
pub(crate) struct Columns(Vec<usize>);

impl Columns {
    /// The one-shot surfaces' columns: everything except `spark`, which draws
    /// a history two `/proc` walks cannot have. A column that is blank on
    /// every row of every `--once` is noise, not a blank contract.
    pub(crate) fn from_view(view: &View) -> Self {
        Self::resolve(view, false)
    }

    /// The TUI's columns. Only a continuous surface accumulates the samples
    /// `spark` draws.
    pub(crate) fn for_tui(view: &View) -> Self {
        Self::resolve(view, true)
    }

    /// `view.hide_columns` and `view.column_order` applied to `COLUMNS`.
    ///
    /// An unknown or duplicate label warns and is ignored, the way a malformed
    /// rules.d file warns and leaves grouping alone: a monitor that refuses
    /// to start over a stale config entry is worse than one with no config.
    /// This is deliberately not `Sort::from_label`'s silent fallback — a
    /// mistyped sort still produces a usable table, a mistyped hide or order
    /// entry would hide nothing / move nothing and say nothing.
    fn resolve(view: &View, live: bool) -> Self {
        let path = config::view_path();
        let mut hidden: Vec<&str> = Vec::new();
        for label in &view.hide_columns {
            if label == COLUMNS[0].label {
                eprintln!(
                    "heft: {} cannot be hidden; a table of numbers with no labels is unreadable",
                    COLUMNS[0].label
                );
            } else if let Some(c) = COLUMNS.iter().find(|c| c.label == label.as_str()) {
                if hidden.contains(&c.label) {
                    eprintln!(
                        "heft: ignoring duplicate column {label:?} in {}",
                        path.display()
                    );
                } else {
                    hidden.push(c.label);
                }
            } else {
                eprintln!(
                    "heft: ignoring unknown column {label:?} in {}",
                    path.display()
                );
            }
        }
        let mut used = vec![false; COLUMNS.len()];
        let mut listed = Vec::new();
        for label in &view.column_order {
            match COLUMNS.iter().position(|c| c.label == label.as_str()) {
                Some(i) if used[i] => {
                    eprintln!(
                        "heft: ignoring duplicate column {label:?} in {}",
                        path.display()
                    );
                }
                Some(i) => {
                    used[i] = true;
                    listed.push(i);
                }
                None => {
                    eprintln!(
                        "heft: ignoring unknown column {label:?} in {}",
                        path.display()
                    );
                }
            }
        }
        let mut idxs = Vec::with_capacity(COLUMNS.len());
        // `name` stays first unless the list placed it. `--order pss` then
        // reads as "pss after the tree names", not a table with no labels on
        // the left.
        if !used[0] {
            idxs.push(0);
            used[0] = true;
        }
        idxs.extend(listed);
        idxs.extend((0..COLUMNS.len()).filter(|&i| !used[i]));
        Self(
            idxs.into_iter()
                .filter(|&i| !hidden.contains(&COLUMNS[i].label))
                .filter(|&i| live || COLUMNS[i].label != "spark")
                .collect(),
        )
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &'static Column> + '_ {
        self.0.iter().map(|&i| &COLUMNS[i])
    }
}

/// Whether a stall column is shown or sorts the table, so pressure must be
/// sampled. `--json` samples regardless: its shape is a contract.
pub(crate) fn shows_stalls(cols: &Columns, view: &View) -> bool {
    cols.iter().any(|c| c.stall) || COLUMNS.iter().any(|c| c.stall && c.label == view.sort)
}

/// The PSI sampler also fills `CG MEM` from that cgroup directory, so the
/// walk runs when either the stall trio or this column is on screen / sorts.
pub(crate) fn samples_cgroup(cols: &Columns, view: &View) -> bool {
    shows_stalls(cols, view) || cols.iter().any(|c| c.label == "cgmem") || view.sort == "cgmem"
}

/// Index into `COLUMNS`; the saved view stores that column's label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Sort(usize);

impl Sort {
    /// Only the tests enumerate the sorts; `step` and `from_label` index
    /// `COLUMNS` directly.
    #[cfg(test)]
    fn all() -> Vec<Self> {
        (0..COLUMNS.len()).map(Sort).collect()
    }

    pub(crate) const fn label(self) -> &'static str {
        COLUMNS[self.0].label
    }

    /// This column's numeric value for a row, or `None` where the column has
    /// no ordering (`name`, `spark`) or the metric could not be read. The
    /// TUI's trend buffer needs the same number the sort uses, so both come
    /// from the one `key` the column already defines.
    pub(crate) fn value(self, nproc: u32, m: &Metrics) -> Option<f64> {
        (COLUMNS[self.0].key?)(nproc, m)
    }

    /// The value a full-height trend mark stands for, when the metric has one
    /// that does not depend on what else is on screen. A percentage does: it
    /// is full at 100 whatever the rest of the machine is doing, and a row
    /// above that pins to the top rather than rescaling every row beside it.
    /// Bytes, counts and rates do not, so they return `None` and the caller
    /// scales against the heaviest row it is drawing.
    pub(crate) fn trend_full(self) -> Option<f64> {
        COLUMNS[self.0].pct.then_some(100.0)
    }

    fn exact(s: &str) -> Option<Self> {
        COLUMNS.iter().position(|c| c.label == s).map(Sort)
    }

    pub(crate) fn from_label(s: &str) -> Self {
        // An unknown label means a saved view from another column set; PSS is
        // the documented default.
        Self::exact(s)
            .or_else(|| Self::exact("pss"))
            .unwrap_or(Self(0))
    }

    /// The next visible column, or the previous one when `back`, wrapping.
    /// Cycling onto a hidden one would move the sort somewhere the reader
    /// cannot watch it happen.
    pub(crate) fn step(self, cols: &Columns, back: bool) -> Self {
        let n = cols.0.len();
        // A saved view may legally sort by a column it also hides; the cycle
        // then restarts at the first visible one, or the last going back.
        let start = match (cols.0.iter().position(|&i| i == self.0), back) {
            (Some(p), false) => p + 1,
            (Some(p), true) => p + n - 1,
            (None, false) => 0,
            (None, true) => n - 1,
        };
        // Skips a column that cannot be ordered — `spark` draws a trend, and
        // there is no ordering of pictures. `name` has no numeric key either
        // but sorts alphabetically, so it stays in the cycle.
        for k in 0..n {
            let i = cols.0[if back { start + n - k } else { start + k } % n];
            if i == 0 || COLUMNS[i].key.is_some() {
                return Self(i);
            }
        }
        Self(cols.0[start % n])
    }
}

/// Every column label, in compiled order. `--order` takes all of them: moving
/// a column is presentation, so it is not limited to the ones a sort can use.
#[must_use]
pub fn column_labels() -> Vec<&'static str> {
    COLUMNS.iter().map(|c| c.label).collect()
}

/// Every hideable label, so `--hide` can name the valid ones in its usage
/// error. `name` is not among them: a table of numbers with no labels is
/// unreadable.
#[must_use]
pub fn hideable_labels() -> Vec<&'static str> {
    COLUMNS.iter().skip(1).map(|c| c.label).collect()
}

/// Hide `label` for this session. `false` when it is `name` or not a column.
/// A label already hidden is still `true`: `H` is not how you unhide, `u` is.
pub(crate) fn hide_column(view: &mut View, label: &str) -> bool {
    if label == COLUMNS[0].label || COLUMNS.iter().all(|c| c.label != label) {
        return false;
    }
    if !view.hide_columns.iter().any(|h| h == label) {
        view.hide_columns.push(label.to_string());
    }
    true
}

/// Every sort label, so `--sort` can name the valid ones in its usage error.
#[must_use]
pub fn sort_labels() -> Vec<&'static str> {
    COLUMNS
        .iter()
        .filter(|c| c.key.is_some() || c.label == "name")
        .map(|c| c.label)
        .collect()
}

/// A compiled `--filter` pattern.
///
/// Case-insensitive by default, via a `(?i)` the pattern never sees: a bare
/// `code` has always matched `Code`, and a regex that quietly became
/// case-sensitive would break every filter anyone had saved. `(?-i)` turns it
/// back off for whoever wants that. Multi-line too, via the same `(?m)`: the
/// haystack is one line per argv and one per working directory, so `^` and
/// `$` anchor to one of those, and `(?-m)` restores whole-text anchors.
///
/// `regex-lite` rather than `regex`: the full engine's extra size and crates
/// buy SIMD literal search, which a few hundred process names matched once a
/// tick do not need. `regex-lite` gives up only Unicode character classes.
pub struct Filter(regex_lite::Regex);

impl Filter {
    /// `None` when the pattern does not compile. Every caller decides what
    /// that means for it: a usage error on the command line, a warning for a
    /// stale saved view, and nothing at all mid-keystroke in the TUI.
    pub fn new(pattern: &str) -> Option<Self> {
        regex_lite::Regex::new(&format!("(?im){pattern}"))
            .ok()
            .map(Filter)
    }

    pub(crate) fn matches(&self, text: &str) -> bool {
        self.0.is_match(text)
    }
}

/// Keeps a row when its own name matches `filter`, or when it is an ancestor
/// of a row below that does. The match is the `Filter`'s own, so the case rule
/// lives with the pattern rather than here.
///
/// One definition for every surface: the TUI reads it over the flattened rows
/// it draws, `--once` over the rows it prints. Ancestor rows keep the metrics
/// they were built with, so a filtered Host line still totals the machine
/// rather than the match.
///
/// `want` is the depth still needed to complete the ancestor chain of the
/// nearest match below. Tightening it to each kept row's own depth is what
/// limits the walk to that chain: a shallower row on another branch is always
/// preceded by the deeper rows of its own subtree, which do not match and do
/// not lower `want`, so it never becomes an empty header.
pub(crate) fn keep_matches<T>(rows: &mut Vec<T>, filter: &Filter, row: impl Fn(&T) -> (u16, &str)) {
    let mut want = 0;
    let mut keep = vec![false; rows.len()];
    for (i, r) in rows.iter().enumerate().rev() {
        let (d, name) = row(r);
        if filter.0.is_match(name) || d < want {
            keep[i] = true;
            want = d;
        }
    }
    let mut flags = keep.into_iter();
    rows.retain(|_| flags.next() == Some(true));
}

fn cmp_row(a: Row<'_>, b: Row<'_>, sort: Sort, desc: bool) -> Ordering {
    let Some(key) = COLUMNS[sort.0].key else {
        let ord = a.0.cmp(b.0);
        return if desc { ord } else { ord.reverse() };
    };
    let ord = match (key(a.1, a.2), key(b.1, b.2)) {
        (Some(left), Some(right)) => {
            let by_metric = left.total_cmp(&right);
            if desc { by_metric.reverse() } else { by_metric }
        }
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (None, None) => Ordering::Equal,
    };
    // Name breaks a metric tie in both directions; below that the sort is
    // stable over the pid order `group::proc_forest` builds, so equal rows do
    // not shuffle between ticks.
    ord.then_with(|| a.0.cmp(b.0))
}

/// Orders every sibling group in the tree: identity rows, their instances and
/// member containers, and the process forests under both.
pub(crate) fn sort_tree(tree: &mut HostTree, sort: Sort, desc: bool) {
    for u in &mut tree.users {
        for v in [
            &mut u.applications,
            &mut u.user_services,
            &mut u.agent_sessions,
            &mut u.containers,
        ] {
            sort_idents(v, sort, desc);
        }
    }
    sort_idents(&mut tree.containers, sort, desc);
    sort_idents(&mut tree.system, sort, desc);
}

/// Every level of the tree orders through `cmp_row`; the extractor is all
/// that differs, so it is a `fn` pointer rather than a generic closure.
fn sort_rows<T>(rows: &mut [T], sort: Sort, desc: bool, row: fn(&T) -> Row<'_>) {
    rows.sort_by(|a, b| cmp_row(row(a), row(b), sort, desc));
}

fn sort_idents(idents: &mut [IdentNode], sort: Sort, desc: bool) {
    for i in idents.iter_mut() {
        for inst in &mut i.instances {
            sort_procs(&mut inst.processes, sort, desc);
        }
        sort_rows(&mut i.instances, sort, desc, |x| {
            (&x.key, x.nproc, &x.metrics)
        });
        for m in &mut i.containers {
            sort_procs(&mut m.processes, sort, desc);
        }
        sort_rows(&mut i.containers, sort, desc, |x| {
            (&x.id, x.nproc, &x.metrics)
        });
    }
    sort_rows(idents, sort, desc, |x| (&x.id, x.nproc, &x.metrics));
}

fn sort_procs(procs: &mut [ProcNode], sort: Sort, desc: bool) {
    for p in procs.iter_mut() {
        sort_procs(&mut p.children, sort, desc);
    }
    // A process row counts as one, the same way the table renders it.
    sort_rows(procs, sort, desc, |x| (&x.name, 1, &x.metrics));
}

/// The fixed-width layout: name left-aligned wherever it sits, every other
/// column right, one space between. Header and body share it so they cannot
/// drift apart. Padded by column rather than by `{:<w$}`, which counts chars:
/// the two differ for any wide character and the table is built to land on
/// exact columns.
fn layout(cols: &Columns, cell: impl Fn(&Column) -> String) -> String {
    let mut line = String::new();
    for (i, col) in cols.iter().enumerate() {
        if i > 0 {
            line.push(' ');
        }
        let w = usize::from(col.width);
        let text = cell(col);
        let pad = w.saturating_sub(text.width());
        if col.label == "name" {
            line.push_str(&text);
            line.extend(std::iter::repeat_n(' ', pad));
        } else {
            line.extend(std::iter::repeat_n(' ', pad));
            line.push_str(&text);
        }
    }
    line
}

/// Keep the `n` heaviest rows under each parent, at every depth.
///
/// A row-level trim, deliberately, and not a tree one. Rows are built from the
/// whole tree first, so a surviving parent still shows the total it was built
/// with rather than the total of what it kept — the same contract `--filter`
/// has, and the reason `Host` does not start claiming the machine holds three
/// applications. Dropping a row drops its subtree with it: a child of a row
/// nobody can see is not a row.
///
/// Generic over the row type for the same reason `keep_matches` is: the TUI
/// trims its flattened rows and `--once` trims the ones it prints, and `--top`
/// has to mean one thing on both.
pub(crate) fn keep_top<T>(rows: &mut Vec<T>, n: usize, row: impl Fn(&T) -> (u16, bool)) {
    if n == 0 || rows.is_empty() {
        return;
    }
    // Siblings kept so far, indexed by depth. Seeing a row at depth `d` means
    // every deeper parent has been left behind, so those counts are discarded
    // and the next child under the new parent starts from zero.
    let mut kept: Vec<usize> = Vec::new();
    let mut pruned_at: Option<u16> = None;
    let mut keep = Vec::with_capacity(rows.len());
    for r in rows.iter() {
        let (d, trimmable) = row(r);
        if let Some(cut) = pruned_at {
            if d > cut {
                keep.push(false);
                continue;
            }
            pruned_at = None;
        }
        let i = usize::from(d);
        if kept.len() <= i {
            kept.resize(i + 1, 0);
        }
        // Moving back up leaves every deeper parent behind, so the next child
        // under the new one starts counting from zero.
        kept.truncate(i + 1);
        if !trimmable {
            keep.push(true);
            continue;
        }
        kept[i] += 1;
        let over = kept[i] > n;
        if over {
            pruned_at = Some(d);
        }
        keep.push(!over);
    }
    let mut flags = keep.into_iter();
    rows.retain(|_| flags.next() == Some(true));
}

/// Drop every User node but the ones named, on every surface.
///
/// A prune, not a `keep_matches` filter, and the two deliberately disagree
/// about what happens to the Host row. `--filter` builds every row from the
/// whole tree and drops rows afterwards, so an ancestor keeps the total it
/// always had: you need that to see what fraction of a browser the matching
/// helper is. `--json` drops the nodes (`keep_filtered`) and still leaves
/// those totals on whoever survived. This cuts branches out of the tree
/// before any row is built, so the Host row totals what is left — which is
/// what someone who asked for one user wants the top row to mean.
///
/// System and Host-level Containers stay either way. They are the machine's
/// cost and belong to nobody, so hiding them would leave a tree that no longer
/// explains the header above it.
pub(crate) fn keep_users(tree: &mut HostTree, uids: &[u32]) {
    if uids.is_empty() {
        return;
    }
    if tree.walked_threads.is_none() {
        tree.walked_threads = host_metrics(tree).threads;
    }
    tree.users.retain(|u| uids.contains(&u.uid));
}

/// Drop processes the filter misses, keeping each match and its ancestors.
///
/// Same keep as `/` and the `--once` table: a node stays when its name
/// matches, or a process's argv or working directory matches, or a descendant
/// does. A child that does not match is dropped even when its parent matched.
/// Metrics and `nproc` on a survivor are left as built, so a parent still
/// totals the subtree it had.
///
/// The flat table applies that with `keep_matches` after the rows exist.
/// `--json` emits the tree itself, so the cut has to happen on the nodes.
/// `walked_threads` is taken from the whole tree first, as `keep_users` does,
/// so a coverage warning still describes the walk rather than the matches.
pub(crate) fn keep_filtered(tree: &mut HostTree, filter: &Filter) {
    if tree.walked_threads.is_none() {
        tree.walked_threads = host_metrics(tree).threads;
    }
    tree.users.retain_mut(|user| prune_user(user, filter));
    prune_idents(&mut tree.containers, filter);
    prune_idents(&mut tree.system, filter);
}

fn prune_user(user: &mut UserNode, filter: &Filter) -> bool {
    let apps = prune_idents(&mut user.applications, filter);
    let services = prune_idents(&mut user.user_services, filter);
    let agents = prune_idents(&mut user.agent_sessions, filter);
    let containers = prune_idents(&mut user.containers, filter);
    apps || services || agents || containers || filter.matches(&user.name)
}

fn prune_idents(idents: &mut Vec<IdentNode>, filter: &Filter) -> bool {
    idents.retain_mut(|ident| {
        let instances = prune_instances(&mut ident.instances, filter);
        let members = prune_members(&mut ident.containers, filter);
        instances || members || filter.matches(&ident.id)
    });
    !idents.is_empty()
}

fn prune_instances(instances: &mut Vec<InstanceNode>, filter: &Filter) -> bool {
    instances.retain_mut(|inst| {
        let procs = prune_procs(&mut inst.processes, filter);
        procs || filter.matches(&inst.key)
    });
    !instances.is_empty()
}

fn prune_members(members: &mut Vec<MemberContainer>, filter: &Filter) -> bool {
    members.retain_mut(|member| {
        let procs = prune_procs(&mut member.processes, filter);
        procs || filter.matches(&member.id)
    });
    !members.is_empty()
}

fn prune_procs(procs: &mut Vec<ProcNode>, filter: &Filter) -> bool {
    procs.retain_mut(|proc| {
        let kids = prune_procs(&mut proc.children, filter);
        kids || proc_matches(filter, proc)
    });
    !procs.is_empty()
}

/// Name, argv, and working directory of this process alone. Descendants are
/// a separate decision: a match below keeps this node as an ancestor, and a
/// match here does not keep a child that missed.
fn proc_matches(filter: &Filter, proc: &ProcNode) -> bool {
    let mut text = String::from(&proc.name);
    if !is_invoker(proc.pid) {
        push_proc_lines(&mut text, &proc.cmdline, &proc.cwd);
    }
    filter.matches(&text)
}

/// One table on stdout, from two `/proc` walks an `--interval` apart.
///
/// # Errors
///
/// Returns an error if writing the table to stdout fails.
pub fn print_table(interval: Duration, view: &View) -> Result<(), Error> {
    let cols = Columns::from_view(view);
    let tree = proc::sample_world(interval, samples_cgroup(&cols, view));
    render_table(&mut io::stdout(), &tree, view, &cols)
}

/// One table per `--interval`, forever. Each sample reprints its own header
/// rather than repeating one at the top, so any line of the stream still says
/// which machine state it belongs to and a blank line separates the samples.
///
/// # Errors
///
/// Returns an error if a sample cannot be written.
pub fn follow_table(interval: Duration, pss_interval: Duration, view: &View) -> Result<(), Error> {
    let cols = Columns::from_view(view);
    let mut out = io::stdout();
    proc::sample_stream(
        interval,
        pss_interval,
        samples_cgroup(&cols, view),
        |tree| {
            render_table(&mut out, tree, view, &cols)?;
            writeln!(out)?;
            out.flush()?;
            Ok(())
        },
    )
}

fn render_table(
    out: &mut impl Write,
    tree: &HostTree,
    view: &View,
    cols: &Columns,
) -> Result<(), Error> {
    let mut tree = tree.clone();
    keep_users(&mut tree, &view.users);
    sort_tree(&mut tree, Sort::from_label(&view.sort), view.desc);
    // A saved view must not stop the monitor, so an unusable pattern warns and
    // the table prints unfiltered — the same call `hide_columns` makes, and not
    // `--filter`'s, which is an argument just typed.
    let filter = if view.filter.is_empty() {
        None
    } else {
        let f = Filter::new(&view.filter);
        if f.is_none() {
            eprintln!(
                "heft: ignoring unusable filter {:?} in {}",
                view.filter,
                crate::config::view_path().display()
            );
        }
        f
    };
    // The filter haystack is built only for the tick that searches it.
    let mut rows = table_rows(&tree, filter.is_some());
    if let Some(f) = &filter {
        keep_matches(&mut rows, f, TableRow::filter_key);
    }
    // After the filter, so `--filter chrome --top 3` is the three heaviest
    // rows that match rather than whatever of the top three happened to.
    if let Some(n) = view.top {
        keep_top(&mut rows, n, |r| (r.depth, r.trimmable));
    }
    writeln!(
        out,
        "HOST  cpu {:>5}%  usr {:>4} sys {:>4} wait {:>4}  mem {} / {}{}  nproc {}{}",
        fmt_pct(tree.cpu_pct),
        fmt_pct(tree.cpu_user_pct),
        fmt_pct(tree.cpu_system_pct),
        fmt_pct(tree.cpu_wait_pct),
        fmt_bytes(Some(tree.mem_used_bytes)),
        fmt_bytes(Some(tree.mem_total_bytes)),
        host_swap(&tree),
        tree.nproc,
        crate::psi::header_tail(&tree)
    )?;
    if let Some(wording) = coverage_warning(&tree) {
        writeln!(out, "WARN {wording}")?;
    }
    write_header(out, cols)?;
    write_rows(out, cols, &rows)?;
    Ok(())
}

/// One `--once` line before it is formatted, in the depth-and-name shape
/// `keep_matches` reads, so `--filter` means the same thing here and in the TUI.
struct TableRow {
    depth: u16,
    name: String,
    nproc: u32,
    metrics: Metrics,
    /// False for Host, a User, and a folder header. `--top` never trims those:
    /// they are the shape of the tree rather than entries competing to be
    /// heaviest, and neither Users nor the host-level folders are ordered by
    /// the sort at all, so "the top two" of them would cut whichever ones
    /// `assemble` happened to build first.
    trimmable: bool,
    /// What `--filter` matches instead of `name`, when a filter is live: the
    /// title plus the argv and working directory of every process under the
    /// row. `None` everywhere else, so a tick with no filter allocates
    /// nothing for it.
    search: Option<String>,
}

impl TableRow {
    /// The `(depth, text)` pair `keep_matches` reads.
    fn filter_key(&self) -> (u16, &str) {
        (
            self.depth,
            self.search.as_deref().unwrap_or(self.name.as_str()),
        )
    }
}

fn table_rows(tree: &HostTree, deep: bool) -> Vec<TableRow> {
    let mut rows = vec![TableRow {
        depth: 0,
        name: "Host".into(),
        nproc: tree_host_nproc(tree),
        metrics: host_metrics(tree),
        trimmable: false,
        search: None,
    }];
    for user in &tree.users {
        rows.push(TableRow {
            depth: 1,
            name: user.name.clone(),
            nproc: user_nproc(user),
            metrics: user_metrics(user),
            trimmable: false,
            search: None,
        });
        push_folder(&mut rows, 2, Folder::Applications, &user.applications, deep);
        push_folder(
            &mut rows,
            2,
            Folder::UserServices,
            &user.user_services,
            deep,
        );
        push_folder(
            &mut rows,
            2,
            Folder::AgentSessions,
            &user.agent_sessions,
            deep,
        );
        push_folder(&mut rows, 2, Folder::Containers, &user.containers, deep);
    }
    push_folder(&mut rows, 1, Folder::Containers, &tree.containers, deep);
    push_folder(&mut rows, 1, Folder::System, &tree.system, deep);
    rows
}

fn push_folder(
    rows: &mut Vec<TableRow>,
    depth: u16,
    folder: Folder,
    idents: &[IdentNode],
    deep: bool,
) {
    rows.push(TableRow {
        depth,
        name: format!("{} ({})", folder.title(), idents.len()),
        nproc: folder_nproc(idents),
        metrics: sum_idents(idents),
        trimmable: false,
        search: None,
    });
    for ident in idents {
        rows.push(TableRow {
            depth: depth + 1,
            name: ident.title(),
            nproc: ident.nproc,
            metrics: ident.metrics.clone(),
            trimmable: true,
            search: deep.then(|| ident_haystack(ident)),
        });
        for member in &ident.containers {
            rows.push(TableRow {
                depth: depth + 2,
                name: member.id.clone(),
                nproc: member.nproc,
                metrics: member.metrics.clone(),
                trimmable: true,
                search: deep.then(|| haystack(&member.id, &member.processes)),
            });
        }
    }
}

/// Everything a filter searches on one row: the title it displays, then each
/// process's argv and working directory. `name` is an exe basename, so without
/// argv no pattern can tell four identical workers apart by the `--port` they
/// hold, and without the directory a process whose repo is only that path
/// matches nothing.
pub(crate) fn haystack(title: &str, procs: &[ProcNode]) -> String {
    let mut s = String::from(title);
    push_cmdlines(&mut s, procs);
    s
}

pub(crate) fn ident_haystack(ident: &IdentNode) -> String {
    let mut s = String::from(ident.id.as_str());
    for inst in &ident.instances {
        push_cmdlines(&mut s, &inst.processes);
    }
    for member in &ident.containers {
        push_cmdlines(&mut s, &member.processes);
    }
    s
}

/// Newline-separated so a pattern anchored with `$` cannot run off the end of
/// one process's argv into its working directory, or into the next process.
fn push_cmdlines(out: &mut String, procs: &[ProcNode]) {
    for p in procs {
        if !is_invoker(p.pid) {
            push_proc_lines(out, &p.cmdline, &p.cwd);
        }
        push_cmdlines(out, &p.children);
    }
}

/// heft and the shells above it carry the typed `--filter` pattern in their
/// own argv, so matching their argv would make every pattern find itself. They
/// still match by name. Pid 1 is left out: its argv is a real target, not the
/// command line that launched heft. Another machine's pids (`--proc-root`)
/// are not ours.
fn is_invoker(pid: u32) -> bool {
    static CHAIN: std::sync::OnceLock<Vec<u32>> = std::sync::OnceLock::new();
    CHAIN
        .get_or_init(|| {
            let mut chain = vec![];
            if !crate::root::prefix().is_empty() {
                return chain;
            }
            let mut p = std::process::id();
            while p > 1 && !chain.contains(&p) {
                chain.push(p);
                let Ok(stat) = std::fs::read_to_string(format!("/proc/{p}/stat")) else {
                    break;
                };
                // comm may hold spaces and parens: fields start after the last `)`.
                p = stat
                    .rsplit_once(')')
                    .and_then(|(_, rest)| rest.split_whitespace().nth(1))
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
            }
            chain
        })
        .contains(&pid)
}

fn push_proc_lines(out: &mut String, cmdline: &str, cwd: &str) {
    out.push('\n');
    out.push_str(cmdline);
    if !cwd.is_empty() {
        out.push('\n');
        out.push_str(cwd);
    }
}

/// Below this share of the machine's threads, heft says so. Above it the gap
/// is the ordinary skew between reading `/proc/loadavg` and finishing the
/// walk: threads are created and reaped throughout, and heft's own walk holds
/// several.
const VISIBLE_OK: f64 = 0.9;

/// `  seeing 4% of 4537 threads`, or nothing when heft can account for the
/// machine.
///
/// heft can only bill a pid it can walk, so on a `hidepid` mount, inside a
/// PID namespace, or against another user's processes the tree is quietly
/// smaller than the machine. The kernel's global thread count is not a walk,
/// so it still answers, and
/// the two together turn "the tree looks small" into a figure.
pub(crate) fn coverage_tail(tree: &HostTree) -> String {
    let seen = tree.walked_threads.or_else(|| host_metrics(tree).threads);
    let (Some(total), Some(seen)) = (tree.kernel_threads, seen) else {
        return String::new();
    };
    if total == 0 {
        return String::new();
    }
    let share = f64_of(seen) / f64_of(total);
    if share >= VISIBLE_OK {
        return String::new();
    }
    format!("  seeing {:.0}% of {total} threads", share * 100.0)
}

/// The coverage sentence the `--once` `WARN` line prints, or nothing when
/// heft can account for the machine. `--json` uses the same sentence.
fn coverage_warning(tree: &HostTree) -> Option<String> {
    let coverage = coverage_tail(tree);
    let wording = coverage.trim_start();
    if wording.is_empty() {
        None
    } else {
        Some(wording.to_string())
    }
}

/// `  swap used / total`, or nothing at all on a machine with no swap: an
/// unconditional ` swap 0 / 0` would be a field about a device that is not
/// there.
fn host_swap(tree: &HostTree) -> String {
    if tree.swap.swap_total_bytes == 0 {
        return String::new();
    }
    format!(
        "  swap {} / {}",
        fmt_bytes(Some(tree.swap.swap_used_bytes)),
        fmt_bytes(Some(tree.swap.swap_total_bytes))
    )
}

/// # Errors
///
/// Returns an error if the tree cannot be serialized or stdout cannot be written.
pub fn print_json(interval: Duration, view: &View) -> Result<(), Error> {
    let tree = proc::sample_world(interval, true);
    let text = json_text(&tree, view, true, interval, None)?;
    writeln!(io::stdout(), "{text}")?;
    Ok(())
}

/// One JSON document per line per `--interval`, forever: NDJSON, so a reader
/// can take a line at a time without a streaming parser. Compact rather than
/// pretty for the same reason — a document that spans lines is not a record.
///
/// # Errors
///
/// Returns an error if a sample cannot be serialized or written.
pub fn follow_json(interval: Duration, pss_interval: Duration, view: &View) -> Result<(), Error> {
    let mut out = io::stdout();
    proc::sample_stream(interval, pss_interval, true, |tree| {
        let text = json_text(tree, view, false, interval, Some(pss_interval))?;
        writeln!(out, "{text}")?;
        out.flush()?;
        Ok(())
    })
}

/// `pss_interval` is `Some` only for `--json --follow`. One-shot `--json`
/// always reads PSS, so it has no second cadence to publish.
fn json_text(
    tree: &HostTree,
    view: &View,
    pretty: bool,
    interval: Duration,
    pss_interval: Option<Duration>,
) -> Result<String, Error> {
    let mut tree = tree.clone();
    keep_users(&mut tree, &view.users);
    // A pattern that does not compile never reaches here from the command
    // line (`main::check_filter` already exited). An empty one keeps the tree.
    if !view.filter.is_empty()
        && let Some(filter) = Filter::new(&view.filter)
    {
        keep_filtered(&mut tree, &filter);
    }
    sort_tree(&mut tree, Sort::from_label(&view.sort), view.desc);
    // A struct serializes in field order, so `schema` is first. `host` still
    // goes through `Value` so its keys stay the alphabetical byte shape.
    // `warnings` is omitted when empty, and `pss_interval_secs` when this is
    // not a follow sample: the other optional arrays in the tree do the same.
    #[derive(Serialize)]
    struct Envelope {
        schema: u8,
        host: serde_json::Value,
        interval_secs: f64,
        #[serde(skip_serializing_if = "Option::is_none")]
        pss_interval_secs: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        warnings: Option<[String; 1]>,
    }
    let doc = Envelope {
        schema: 1,
        host: serde_json::to_value(&tree)?,
        interval_secs: interval.as_secs_f64(),
        pss_interval_secs: pss_interval.map(|pss| pss.as_secs_f64()),
        warnings: coverage_warning(&tree).map(|wording| [wording]),
    };
    // `println!` panics when the reader closes, and the release profile is
    // `panic = abort`, so `heft --json | head` would abort. Serialize first,
    // then write through `io::Write`: serializing into the stream instead
    // would bury the EPIPE inside a `serde_json::Error`, which `main` cannot
    // recognise as a closed pipe.
    Ok(if pretty {
        serde_json::to_string_pretty(&doc)?
    } else {
        serde_json::to_string(&doc)?
    })
}

fn write_header(out: &mut impl Write, cols: &Columns) -> io::Result<()> {
    writeln!(out, "{}", layout(cols, |c| c.header.to_string()))
}

fn write_rows(out: &mut impl Write, cols: &Columns, rows: &[TableRow]) -> io::Result<()> {
    for r in rows {
        let indent = "  ".repeat(usize::from(r.depth));
        // The name column pads but never clips, so the label is cut to fit
        // first.
        let label = trunc(
            &format!("{indent}{}", printable(&r.name)),
            usize::from(COLUMNS[0].width),
        );
        writeln!(
            out,
            "{}",
            layout(cols, |c| (c.fmt)(&label, r.nproc, &r.metrics))
        )?;
    }
    Ok(())
}

/// Text a process chose, made safe for a terminal: every C0 control, DEL and
/// C1 control (`char::is_control`) is written as its escape (`\u{1b}`, `\t`),
/// so a name or argv cannot send a sequence to whoever reads heft's stdout.
/// Applied where text is printed, never to the tree: `--json` is escaped by
/// serde, and the TUI's ratatui drops control characters itself.
pub(crate) fn printable(s: &str) -> Cow<'_, str> {
    if !s.chars().any(char::is_control) {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        if c.is_control() {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

/// Cut to an exact number of terminal *columns*, not chars: a CJK or emoji
/// name is one char per two columns, and counting chars pushed every column
/// right of the name out by the difference. The ellipsis is one column, so it
/// costs one; a wide character that will not fit in what is left is dropped
/// rather than half-drawn. Cutting on grapheme clusters rather than chars is
/// what keeps a combining mark attached to the base it modifies.
pub(crate) fn trunc(s: &str, width: usize) -> String {
    if s.width() <= width {
        return s.to_string();
    }
    let (head, _) = s.unicode_truncate(width.saturating_sub(1));
    format!("{head}{}", crate::glyph::ellipsis())
}
/// 1024-scale suffix, or None below 1 KiB where the caller decides: a byte
/// count prints exactly, a rate rounds.
fn scale_1024(x: f64) -> Option<String> {
    const K: f64 = 1024.0;
    if x >= K * K * K {
        Some(format!("{:.1}G", x / (K * K * K)))
    } else if x >= K * K {
        Some(format!("{:.1}M", x / (K * K)))
    } else if x >= K {
        Some(format!("{:.1}K", x / K))
    } else {
        None
    }
}

pub(crate) fn fmt_bytes(n: Option<u64>) -> String {
    let Some(b) = n else {
        return String::new();
    };
    scale_1024(f64_of(b)).unwrap_or_else(|| b.to_string())
}

/// `current/max`; unlimited `memory.max` is `-`. Blank when current was not
/// readable, the same contract as SWAP on a swapless host.
fn fmt_cg_mem(m: &Metrics) -> String {
    let Some(cur) = m.cgroup_mem_current_bytes else {
        return String::new();
    };
    let max = match m.cgroup_mem_max_bytes {
        Some(b) => fmt_bytes(Some(b)),
        None => "-".into(),
    };
    format!("{}/{max}", fmt_bytes(Some(cur)))
}

fn fmt_rate(n: Option<f64>) -> String {
    n.map_or_default(|v| {
        if v <= 0.0 {
            "0".into()
        } else {
            format!("{}/s", scale_1024(v).unwrap_or_else(|| format!("{v:.0}")))
        }
    })
}
/// One unit, largest that fits: `45s`, `12m`, `3h`, `9d`. A duration is read
/// at a glance to place a process in time, so the coarse unit is the whole
/// point — `2d` beats `191243s` and beats a start timestamp, which would make
/// the reader do the subtraction.
fn fmt_age(secs: Option<u64>) -> String {
    const MIN: u64 = 60;
    const HOUR: u64 = 60 * MIN;
    const DAY: u64 = 24 * HOUR;
    let Some(s) = secs else {
        return String::new();
    };
    if s >= DAY {
        format!("{}d", s / DAY)
    } else if s >= HOUR {
        format!("{}h", s / HOUR)
    } else if s >= MIN {
        format!("{}m", s / MIN)
    } else {
        format!("{s}s")
    }
}

pub(crate) fn fmt_pct(v: f64) -> String {
    format!("{v:.1}")
}

fn fmt_opt_pct(v: Option<f64>) -> String {
    v.map_or_default(fmt_pct)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{InstanceNode, ProcNode, UserNode};

    fn metrics(pss: Option<u64>, cpu: f64) -> Metrics {
        Metrics {
            cpu_machine_pct: cpu,
            pss_bytes: pss,
            ..Metrics::default()
        }
    }

    fn proc_node(pid: u32, pss: Option<u64>) -> ProcNode {
        ProcNode {
            pid,
            cmdline: String::new(),
            cwd: String::new(),
            name: format!("p{pid}"),
            metrics: metrics(pss, 0.0),
            children: Vec::new(),
        }
    }

    /// One identity, two instances whose CPU order is the reverse of their PSS
    /// order, and a process forest in pid order with one unreadable PSS.
    #[test]
    fn keep_users_prunes_users_and_spares_the_machine() {
        let mut tree = ordering_tree();
        tree.users.push(UserNode {
            uid: 0,
            name: "root".into(),
            ..UserNode::default()
        });
        tree.system = vec![IdentNode {
            id: "kthread".into(),
            nproc: 1,
            metrics: metrics(Some(1), 0.0),
            ..IdentNode::default()
        }];

        // An empty list is "no --user was given", never "keep nobody".
        let mut untouched = tree.clone();
        keep_users(&mut untouched, &[]);
        assert_eq!(untouched.users.len(), 2);

        keep_users(&mut tree, &[1000]);
        assert_eq!(
            tree.users.iter().map(|u| u.uid).collect::<Vec<_>>(),
            vec![1000]
        );
        assert_eq!(tree.system.len(), 1, "System is nobody's and always stays");
    }

    fn ordering_tree() -> HostTree {
        let inst = |key: &str, pss: u64, cpu: f64, procs: Vec<ProcNode>| InstanceNode {
            key: key.into(),
            nproc: 1,
            metrics: metrics(Some(pss), cpu),
            processes: procs,
        };
        HostTree {
            users: vec![UserNode {
                uid: 1000,
                name: "u".into(),
                applications: vec![IdentNode {
                    id: "app".into(),
                    nproc: 4,
                    metrics: metrics(Some(1000), 10.0),
                    instances: vec![
                        inst("busy-cpu", 100, 9.0, Vec::new()),
                        inst(
                            "big-pss",
                            900,
                            1.0,
                            vec![
                                proc_node(1, Some(10)),
                                proc_node(2, Some(500)),
                                proc_node(3, None),
                            ],
                        ),
                    ],
                    containers: Vec::new(),
                    scope: None,
                }],
                ..UserNode::default()
            }],
            ..HostTree::default()
        }
    }

    fn instance_keys(tree: &HostTree) -> Vec<&str> {
        tree.users[0].applications[0]
            .instances
            .iter()
            .map(|i| i.key.as_str())
            .collect()
    }

    fn pids(tree: &HostTree) -> Vec<u32> {
        tree.users[0].applications[0]
            .instances
            .iter()
            .find(|i| i.key == "big-pss")
            .expect("big-pss instance")
            .processes
            .iter()
            .map(|p| p.pid)
            .collect()
    }

    /// The sort keys have to reach below an identity row, and an
    /// unreadable metric is not a zero: it sits last whichever way the sort
    /// runs.
    #[test]
    fn sort_tree_orders_instances_and_processes() {
        let mut tree = ordering_tree();
        sort_tree(&mut tree, Sort::from_label("pss"), true);
        assert_eq!(instance_keys(&tree), ["big-pss", "busy-cpu"]);
        assert_eq!(pids(&tree), [2, 1, 3]);

        sort_tree(&mut tree, Sort::from_label("pss"), false);
        assert_eq!(instance_keys(&tree), ["busy-cpu", "big-pss"]);
        assert_eq!(pids(&tree), [1, 2, 3]);

        sort_tree(&mut tree, Sort::from_label("machine"), true);
        assert_eq!(instance_keys(&tree), ["busy-cpu", "big-pss"]);
    }

    /// The default view hides the stall trio, so pressure is not sampled for
    /// it; showing one or sorting by one is what turns it back on.
    #[test]
    fn stalls_are_sampled_only_when_a_stall_column_is_shown_or_sorts() {
        let v = View::default();
        assert!(!shows_stalls(&Columns::from_view(&v), &v));
        let sorted = View {
            sort: "iostall".into(),
            ..View::default()
        };
        assert!(shows_stalls(&Columns::from_view(&sorted), &sorted));
        let shown = View {
            hide_columns: Vec::new(),
            ..View::default()
        };
        assert!(shows_stalls(&Columns::from_view(&shown), &shown));
    }

    #[test]
    fn default_sort_is_pss_desc() {
        let v = View::default();
        assert_eq!(v.sort, "pss");
        assert!(v.desc);
        assert_eq!(Sort::from_label("").label(), "pss");
        assert_eq!(Sort::from_label("machine").label(), "machine");
    }

    #[test]
    fn sort_labels_round_trip() {
        for s in Sort::all() {
            assert_eq!(Sort::from_label(s.label()), s, "label {}", s.label());
        }
    }

    fn every_column() -> Columns {
        Columns::from_view(&View {
            hide_columns: Vec::new(),
            ..View::default()
        })
    }

    #[test]
    fn the_table_lands_on_columns_not_chars() {
        // Two chars, four columns: counting chars is what pushed everything
        // right of a CJK or emoji name out by the difference.
        for s in [
            "abcdef",
            "\u{65e5}\u{672c}\u{8a9e}\u{3067}\u{3059}",
            "a\u{65e5}b\u{672c}c",
            "\u{1f642}\u{1f642}\u{1f642}",
        ] {
            for w in 1..=10 {
                assert!(trunc(s, w).width() <= w, "{s:?} truncated to {w} columns");
            }
        }
        // A name that already fits keeps every character.
        assert_eq!(trunc("\u{65e5}\u{672c}", 4), "\u{65e5}\u{672c}");

        // A cluster is cut whole. Summing each char's own width, a joiner
        // and its partner were two separate steps, so the budget could run
        // out between them and leave the name ending on a joiner whose
        // partner had been dropped -- which is also the width the early
        // return above disagreed with, since a ZWJ sequence measures 2 as a
        // string and 6 char by char.
        let name = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}abc";
        for w in 2..=4 {
            let cut = trunc(name, w);
            let head = &cut[..cut.len() - crate::glyph::ellipsis().len_utf8()];
            assert!(
                !head.ends_with('\u{200d}'),
                "{w} columns left a dangling joiner: {cut:?}"
            );
        }

        // Every rendered line is the same column count whatever the name is.
        let cols = every_column();
        let plain = layout(&cols, |c| {
            if c.label == "name" {
                "app".to_string()
            } else {
                String::new()
            }
        });
        let wide = layout(&cols, |c| {
            if c.label == "name" {
                "\u{65e5}\u{672c}".to_string()
            } else {
                String::new()
            }
        });
        assert_eq!(
            plain.width(),
            wide.width(),
            "a wide name changed the layout"
        );
    }

    /// The cycle visits every sortable column and comes back round. `spark` is
    /// not among them: it draws a trend, and there is no ordering of pictures.
    #[test]
    fn sort_next_cycles_every_variant() {
        let all: Vec<Sort> = Sort::all()
            .into_iter()
            .filter(|s| s.0 == 0 || COLUMNS[s.0].key.is_some())
            .collect();
        let cols = every_column();
        let mut s = all[0];
        let mut seen = Vec::new();
        for _ in 0..all.len() {
            s = s.step(&cols, false);
            seen.push(s);
        }
        let mut expect: Vec<Sort> = all[1..].to_vec();
        expect.push(all[0]);
        assert_eq!(seen, expect);
        for want in seen.iter().rev().skip(1) {
            s = s.step(&cols, true);
            assert_eq!(s, *want);
        }
    }

    /// The TUI's sort keys can see `spark`, so the skip has to hold there too --
    /// that is the surface the column exists on.
    #[test]
    fn the_sort_cycle_never_lands_on_the_trend() {
        let cols = Columns::for_tui(&View::default());
        let mut s = Sort::from_label("name");
        for _ in 0..cols.iter().count() + 2 {
            s = s.step(&cols, false);
            assert_ne!(s.label(), "spark", "the sort cycle landed on a picture");
        }
    }

    fn labels(cols: &Columns) -> Vec<&'static str> {
        cols.iter().map(|c| c.label).collect()
    }

    /// What the one-shot surfaces resolve to: every column but `spark`, which
    /// only the TUI accumulates history for.
    fn all_labels() -> Vec<&'static str> {
        COLUMNS
            .iter()
            .map(|c| c.label)
            .filter(|l| *l != "spark")
            .collect()
    }

    fn hiding(hide: &[&str]) -> Columns {
        Columns::from_view(&View {
            hide_columns: hide.iter().map(|s| (*s).to_string()).collect(),
            ..View::default()
        })
    }

    /// A default view shows the whole set, a stale or malicious entry cannot
    /// take the labels away, and an unknown one leaves the table alone.
    #[test]
    fn hidden_columns_leave_the_rest_in_table_order() {
        assert_eq!(labels(&every_column()), all_labels());
        assert_eq!(
            labels(&hiding(&["gtt", "vram", "netns_rx", "netns_tx"])),
            [
                "name", "nproc", "threads", "fds", "age", "state", "core", "machine", "pss", "rss",
                "swap", "cgmem", "gfx", "compute", "diskr", "diskw", "cpustall", "iostall",
                "memstall"
            ]
        );
        assert_eq!(labels(&hiding(&["name"])), all_labels());
        assert_eq!(labels(&hiding(&["cpu", ""])), all_labels());
    }

    #[test]
    fn column_order_pins_listed_after_name() {
        let cols = Columns::from_view(&View {
            column_order: vec!["pss".into(), "rss".into()],
            hide_columns: Vec::new(),
            ..View::default()
        });
        let got = labels(&cols);
        assert_eq!(&got[..4], ["name", "pss", "rss", "nproc"]);
        assert_eq!(got.len(), all_labels().len());
        assert_eq!(got.iter().filter(|l| **l == "pss").count(), 1);
    }

    #[test]
    fn column_order_can_move_name() {
        let cols = Columns::from_view(&View {
            column_order: vec!["pss".into(), "name".into()],
            ..View::default()
        });
        assert_eq!(&labels(&cols)[..3], ["pss", "name", "nproc"]);
    }

    #[test]
    fn column_order_then_hide_drops_the_pinned_column() {
        let cols = Columns::from_view(&View {
            column_order: vec!["pss".into(), "rss".into()],
            hide_columns: vec!["rss".into()],
            ..View::default()
        });
        assert_eq!(&labels(&cols)[..3], ["name", "pss", "nproc"]);
        assert!(!labels(&cols).contains(&"rss"));
    }

    #[test]
    fn hide_column_refuses_name_and_unhide_pops() {
        // The stall trio is opt-in: a default view never draws it.
        let default = labels(&Columns::from_view(&View::default()));
        assert!(!default.iter().any(|l| l.ends_with("stall")), "{default:?}");
        let mut view = View {
            hide_columns: Vec::new(),
            ..View::default()
        };
        assert!(!hide_column(&mut view, "name"));
        assert!(view.hide_columns.is_empty());
        assert!(!hide_column(&mut view, "not-a-column"));
        assert!(hide_column(&mut view, "vram"));
        assert!(hide_column(&mut view, "vram"));
        assert_eq!(view.hide_columns, ["vram"]);
        assert!(hide_column(&mut view, "gtt"));
        assert_eq!(view.hide_columns.pop().as_deref(), Some("gtt"));
        assert_eq!(view.hide_columns.pop().as_deref(), Some("vram"));
        assert_eq!(view.hide_columns.pop(), None);
        assert_eq!(hideable_labels().len(), COLUMNS.len() - 1);
        assert!(!hideable_labels().contains(&"name"));
    }

    #[test]
    fn hiding_the_sort_column_lands_on_the_next_in_display_order() {
        let cols = every_column();
        assert_eq!(Sort::from_label("pss").step(&cols, false).label(), "rss");
        let cols = Columns::from_view(&View {
            column_order: vec!["pss".into(), "core".into()],
            ..View::default()
        });
        assert_eq!(Sort::from_label("pss").step(&cols, false).label(), "core");
        let cols = hiding(&["netns_tx"]);
        assert_eq!(
            Sort::from_label("netns_tx").step(&cols, false).label(),
            "name"
        );
    }

    /// Hiding is presentation: the cells disappear, the widths of what is left
    /// do not move, and nothing about the metrics behind them changes.
    #[test]
    fn hiding_a_column_only_removes_its_cells() {
        let mut out = Vec::new();
        let cols = hiding(&[
            "nproc", "threads", "fds", "age", "state", "diskr", "diskw", "gfx", "compute", "cgmem",
            "cpustall", "iostall", "memstall", "netns_rx", "netns_tx",
        ]);
        write_header(&mut out, &cols).unwrap();
        write_rows(&mut out, &cols, &folder_rows(1536.0)).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "NAME                           %CORE   %MACH      PSS      RSS   SWAP     VRAM      GTT\n  Applications (1)              12.2     1.5     1.5K     2.0K            1.0M         \n    an-identity-name-long-e\u{2026}    12.2     1.5     1.5K     2.0K            1.0M         \n"
        );
    }

    /// The cycle has to skip what it cannot show, or Shift-arrow moves the sort to a
    /// column the reader has no way to see.
    #[test]
    fn sort_cycle_skips_hidden_columns() {
        let cols = hiding(&["nproc", "threads"]);
        assert_eq!(Sort::from_label("name").step(&cols, false).label(), "fds");
        // A saved view may sort by a column it also hides; the cycle restarts
        // rather than stalling on it.
        assert_eq!(Sort::from_label("nproc").step(&cols, false).label(), "name");
    }

    fn sample_ident(disk_r_bps: f64) -> IdentNode {
        IdentNode {
            id: "an-identity-name-long-enough-to-truncate".into(),
            nproc: 7,
            metrics: Metrics {
                cpu_core_pct: 12.25,
                cpu_machine_pct: 1.5,
                rss_bytes: Some(2048),
                pss_bytes: Some(1536),
                // A swapless host: the whole column is blank, not a column of
                // zeros, which is the layout most machines print.
                swap_bytes: None,
                threads: Some(19),
                fds: None,
                age_secs: Some(3 * 3600 + 12),
                disk_r_bps: Some(disk_r_bps),
                disk_w_bps: None,
                vram_bytes: Some(1024 * 1024),
                gtt_bytes: None,
                gfx_pct: Some(3.0),
                compute_pct: None,
                // An Applications row can never carry a netns rate; the blank
                // pair is the layout this table shows for every non-container.
                net_rx_bps: None,
                net_tx_bps: None,
                // One cgroup, so this row does carry a stall — the mixed case
                // (a figure here, blanks in the pair above) is what the width
                // and truncation assertions need to see.
                cpu_stall_pct: Some(0.5),
                io_stall_pct: Some(12.0),
                mem_stall_pct: None,
                state: None,
                cgroup_mem_current_bytes: None,
                cgroup_mem_max_bytes: None,
            },
            instances: Vec::new(),
            containers: Vec::new(),
            scope: None,
        }
    }

    /// `--once` shares the TUI's filter, so the table keeps the ancestors of a
    /// match and drops the siblings — and an ancestor keeps the total it was
    /// built with, not the total of whatever survived, exactly as the TUI's
    /// Host line does under `/`.
    #[test]
    fn once_filter_keeps_ancestors_and_their_totals() {
        let named = |id: &str| IdentNode {
            id: id.into(),
            ..sample_ident(1536.0)
        };
        let tree = HostTree {
            users: vec![UserNode {
                uid: 1000,
                name: "u".into(),
                applications: vec![named("firefox"), named("vim")],
                ..UserNode::default()
            }],
            ..HostTree::default()
        };
        let mut rows = table_rows(&tree, false);
        assert_eq!(rows[0].metrics.pss_bytes, Some(3072));
        let filter = Filter::new("firefox").expect("test patterns compile");
        keep_matches(&mut rows, &filter, |r| (r.depth, r.name.as_str()));
        let kept: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(kept, ["Host", "u", "Applications (2)", "firefox"]);
        assert_eq!(rows[0].metrics.pss_bytes, Some(3072));
    }

    /// A row title is an exe basename, so four identical workers differ only in
    /// their argv. The haystack is built for the filtering tick only, which is
    /// what `deep` gates — with it off the search field stays `None` and the
    /// filter falls back to the name, matching nothing here.
    #[test]
    fn a_filter_reaches_an_argument_no_row_title_carries() {
        let worker = |port: &str| IdentNode {
            id: "python3".into(),
            instances: vec![InstanceNode {
                key: "1".into(),
                nproc: 1,
                metrics: Metrics::default(),
                processes: vec![ProcNode {
                    cmdline: format!("/usr/bin/python3 serve.py --port {port}"),
                    ..proc_node(1, None)
                }],
            }],
            ..sample_ident(1.0)
        };
        let tree = HostTree {
            users: vec![UserNode {
                uid: 1000,
                name: "u".into(),
                applications: vec![worker("8080"), worker("9090")],
                ..UserNode::default()
            }],
            ..HostTree::default()
        };
        let filter = Filter::new("--port 8080").expect("test patterns compile");
        let matched = |deep: bool| {
            let mut rows = table_rows(&tree, deep);
            keep_matches(&mut rows, &filter, TableRow::filter_key);
            rows.len()
        };
        // Host, the user, the folder header, and the one worker that holds it.
        assert_eq!(matched(true), 4);
        assert_eq!(matched(false), 0);
    }

    /// The row title and argv are the binary name. The repo is only the
    /// working directory, so `/` matches that line and nothing about the
    /// sibling whose directory has no slash.
    #[test]
    fn a_cwd_only_repo_matches_slash() {
        let worker = |cwd: &str| IdentNode {
            id: "python3".into(),
            instances: vec![InstanceNode {
                key: cwd.into(),
                nproc: 1,
                metrics: Metrics::default(),
                processes: vec![ProcNode {
                    cmdline: "python3".into(),
                    cwd: cwd.into(),
                    ..proc_node(1, None)
                }],
            }],
            ..sample_ident(1.0)
        };
        let tree = HostTree {
            users: vec![UserNode {
                uid: 1000,
                name: "u".into(),
                applications: vec![worker("/home/u/repo"), worker("relative")],
                ..UserNode::default()
            }],
            ..HostTree::default()
        };
        let filter = Filter::new("/").expect("test patterns compile");
        let mut rows = table_rows(&tree, true);
        keep_matches(&mut rows, &filter, TableRow::filter_key);
        let kept: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(kept, ["Host", "u", "Applications (2)", "python3"]);
        let hay = haystack(
            "python3",
            &tree.users[0].applications[0].instances[0].processes,
        );
        assert!(Filter::new("^python3$").unwrap().0.is_match(&hay));
        assert!(Filter::new("^/home/u/repo$").unwrap().0.is_match(&hay));
        assert!(!Filter::new("^python3 /home").unwrap().0.is_match(&hay));
    }

    fn kernel_tree(kernel: Option<u64>) -> HostTree {
        HostTree {
            kernel_threads: kernel,
            users: vec![UserNode {
                uid: 1000,
                name: "u".into(),
                applications: vec![sample_ident(1.0)],
                ..UserNode::default()
            }],
            ..HostTree::default()
        }
    }

    /// Silent when heft can account for the machine; a figure when it cannot.
    /// The warning exists for a `hidepid` mount or a PID namespace, where the
    /// tree is quietly smaller than the machine and nothing else says so.
    #[test]
    fn coverage_speaks_only_when_the_tree_is_short() {
        // sample_ident carries threads: Some(19), so one app is 19 threads.
        // Seeing 19 of 20 is ordinary skew, not a blind spot.
        assert_eq!(coverage_tail(&kernel_tree(Some(20))), "");
        assert_eq!(coverage_tail(&kernel_tree(Some(19))), "");
        // Seeing 19 of 1900 is the case the warning is for.
        assert_eq!(
            coverage_tail(&kernel_tree(Some(1900))),
            "  seeing 1% of 1900 threads"
        );
        // No kernel figure, or a nonsense one, says nothing rather than
        // dividing by zero or inventing a share.
        assert_eq!(coverage_tail(&kernel_tree(None)), "");
        assert_eq!(coverage_tail(&kernel_tree(Some(0))), "");
    }

    /// `--json` and `--json --follow` both go through `json_text`. The warning
    /// is the sentence the table prints, and it is absent once coverage is fine.
    /// The kernel and walked counters stay off the host object.
    #[test]
    fn json_warns_with_the_table_coverage_sentence() {
        let short = kernel_tree(Some(1900));
        let mut table = Vec::new();
        render_table(
            &mut table,
            &short,
            &View::default(),
            &Columns::from_view(&View::default()),
        )
        .unwrap();
        let table = String::from_utf8(table).unwrap();
        let wording = table
            .lines()
            .find_map(|line| line.strip_prefix("WARN "))
            .expect("table prints the coverage warning");
        assert_eq!(wording, "seeing 1% of 1900 threads");

        for pretty in [true, false] {
            let text = json_text(
                &short,
                &View::default(),
                pretty,
                Duration::from_secs(1),
                None,
            )
            .unwrap();
            let doc: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(doc["warnings"], serde_json::json!([wording]));
            assert!(doc["host"].get("kernel_threads").is_none());
            assert!(doc["host"].get("walked_threads").is_none());
        }

        let fine = json_text(
            &kernel_tree(Some(20)),
            &View::default(),
            true,
            Duration::from_secs(1),
            None,
        )
        .unwrap();
        let fine: serde_json::Value = serde_json::from_str(&fine).unwrap();
        assert!(fine.get("warnings").is_none());
        assert!(fine["host"].get("kernel_threads").is_none());
    }

    /// `--json` publishes the interval it was sampled against. `--json --follow`
    /// also publishes the PSS cadence; a one-shot document has no second one.
    #[test]
    fn json_interval_secs_matches_the_duration_passed_in() {
        let tree = HostTree::default();
        let interval = Duration::from_secs_f64(1.5);
        let pss = Duration::from_secs(5);
        for pretty in [true, false] {
            let once_text = json_text(&tree, &View::default(), pretty, interval, None).unwrap();
            assert!(
                once_text.starts_with("{\n  \"schema\":") || once_text.starts_with("{\"schema\":"),
                "schema is the first key: {once_text}"
            );
            let once: serde_json::Value = serde_json::from_str(&once_text).unwrap();
            assert_eq!(once["schema"], 1);
            assert_eq!(once["interval_secs"].as_f64(), Some(interval.as_secs_f64()));
            assert!(once.get("pss_interval_secs").is_none());
            assert!(once.get("warnings").is_none());
            assert!(once["host"].get("kernel_threads").is_none());
            assert!(once["host"].get("walked_threads").is_none());

            let follow: serde_json::Value = serde_json::from_str(
                &json_text(&tree, &View::default(), pretty, interval, Some(pss)).unwrap(),
            )
            .unwrap();
            assert_eq!(follow["schema"], 1);
            assert_eq!(
                follow["interval_secs"].as_f64(),
                Some(interval.as_secs_f64())
            );
            assert_eq!(
                follow["pss_interval_secs"].as_f64(),
                Some(pss.as_secs_f64())
            );
            assert!(follow.get("warnings").is_none());
            assert!(follow["host"].get("kernel_threads").is_none());
            assert!(follow["host"].get("walked_threads").is_none());
        }
    }

    fn branch(
        id: &str,
        pss: u64,
        threads: u64,
        nproc: u32,
        processes: Vec<ProcNode>,
        containers: Vec<crate::types::MemberContainer>,
    ) -> IdentNode {
        IdentNode {
            id: id.into(),
            nproc,
            metrics: Metrics {
                pss_bytes: Some(pss),
                threads: Some(threads),
                ..Metrics::default()
            },
            instances: vec![InstanceNode {
                key: "win".into(),
                nproc,
                metrics: Metrics {
                    pss_bytes: Some(pss),
                    threads: Some(threads),
                    ..Metrics::default()
                },
                processes,
            }],
            containers,
            ..IdentNode::default()
        }
    }

    /// One machine: firefox with a matching process, a child that only matches
    /// its own argv, a sibling process, a member container, and a vim identity
    /// beside it. `^firefox$` has to drop every one of those except the
    /// matching process and the ancestors above it.
    fn filter_fixture(kernel: u64) -> HostTree {
        let firefox = named_proc(
            10,
            "firefox",
            "/usr/lib/firefox/firefox",
            "/home/ada",
            vec![
                named_proc(11, "Web Content", "contentproc", "", Vec::new()),
                named_proc(12, "RDD", "rdd", "", Vec::new()),
            ],
        );
        HostTree {
            kernel_threads: Some(kernel),
            users: vec![UserNode {
                uid: 1000,
                name: "ada".into(),
                applications: vec![
                    branch(
                        "firefox",
                        3000,
                        19,
                        2,
                        vec![
                            firefox,
                            named_proc(13, "plugin-container", "plugin-container", "", Vec::new()),
                        ],
                        vec![crate::types::MemberContainer {
                            id: "sandbox".into(),
                            nproc: 1,
                            metrics: metrics(Some(10), 0.0),
                            processes: vec![named_proc(14, "bwrap", "bwrap", "", Vec::new())],
                        }],
                    ),
                    branch(
                        "vim",
                        100,
                        19,
                        1,
                        vec![named_proc(20, "vim", "vim notes.txt", "/tmp", Vec::new())],
                        Vec::new(),
                    ),
                ],
                ..UserNode::default()
            }],
            system: vec![branch(
                "systemd",
                50,
                0,
                1,
                vec![named_proc(1, "systemd", "systemd", "", Vec::new())],
                Vec::new(),
            )],
            ..HostTree::default()
        }
    }

    fn named_proc(
        pid: u32,
        name: &str,
        cmdline: &str,
        cwd: &str,
        children: Vec<ProcNode>,
    ) -> ProcNode {
        ProcNode {
            pid,
            name: name.into(),
            cmdline: cmdline.into(),
            cwd: cwd.into(),
            metrics: metrics(Some(1), 0.0),
            children,
        }
    }

    fn table_text(tree: &HostTree, view: &View) -> String {
        let mut out = Vec::new();
        render_table(&mut out, tree, view, &Columns::from_view(view)).unwrap();
        String::from_utf8(out).unwrap()
    }

    fn body_row<'a>(text: &'a str, name: &str) -> Option<&'a str> {
        text.lines().find(|line| {
            let body = line.trim_start();
            body.starts_with(name) && body.as_bytes().get(name.len()).is_none_or(|b| *b == b' ')
        })
    }

    fn proc_names(value: &serde_json::Value, out: &mut Vec<String>) {
        match value {
            serde_json::Value::Array(items) => {
                for item in items {
                    proc_names(item, out);
                }
            }
            serde_json::Value::Object(map) => {
                if map.contains_key("pid")
                    && let Some(name) = map.get("name").and_then(|n| n.as_str())
                {
                    out.push(name.to_string());
                }
                for child in map.values() {
                    proc_names(child, out);
                }
            }
            _ => {}
        }
    }

    /// `--once --filter` and `--json --filter` (including the compact document
    /// `--json --follow` writes) omit a subtree the pattern misses. Ancestors
    /// of a match stay, with the totals they were built with. A short walk
    /// still warns from the uncut tree, and the kernel counters stay off the
    /// document.
    #[test]
    fn once_and_json_filter_omit_nonmatching_subtrees() {
        let tree = filter_fixture(40);
        let plain = View::default();
        let filtered = View {
            filter: "^firefox$".into(),
            ..View::default()
        };
        let whole = table_text(&tree, &plain);
        let cut = table_text(&tree, &filtered);
        assert!(body_row(&whole, "vim").is_some(), "{whole}");
        assert!(body_row(&cut, "vim").is_none(), "{cut}");
        assert!(body_row(&cut, "firefox").is_some(), "{cut}");
        assert_eq!(body_row(&whole, "Host"), body_row(&cut, "Host"));
        assert!(body_row(&cut, "Applications (2)").is_some(), "{cut}");

        let mut whole_names = Vec::new();
        let whole_doc: serde_json::Value = serde_json::from_str(
            &json_text(&tree, &plain, true, Duration::from_secs(1), None).unwrap(),
        )
        .unwrap();
        proc_names(&whole_doc, &mut whole_names);
        for missing in ["vim", "plugin-container", "Web Content", "bwrap", "systemd"] {
            assert!(whole_names.iter().any(|n| n == missing), "{whole_names:?}");
        }

        for pretty in [true, false] {
            let doc: serde_json::Value = serde_json::from_str(
                &json_text(&tree, &filtered, pretty, Duration::from_secs(1), None).unwrap(),
            )
            .unwrap();
            let mut names = Vec::new();
            proc_names(&doc, &mut names);
            assert_eq!(names, ["firefox"]);
            let app = &doc["host"]["users"][0]["applications"];
            assert_eq!(app.as_array().map(Vec::len), Some(1));
            assert_eq!(app[0]["id"], "firefox");
            assert_eq!(app[0]["nproc"], 2);
            assert_eq!(app[0]["pss_bytes"], 3000);
            assert!(app[0].get("containers").is_none());
            assert!(doc["host"]["system"].as_array().is_some_and(Vec::is_empty));
            assert!(doc.get("warnings").is_none(), "38 of 40 threads is enough");
            assert!(doc["host"].get("kernel_threads").is_none());
            assert!(doc["host"].get("walked_threads").is_none());
        }

        let child = View {
            filter: "^RDD$".into(),
            ..View::default()
        };
        let doc: serde_json::Value = serde_json::from_str(
            &json_text(&tree, &child, true, Duration::from_secs(1), None).unwrap(),
        )
        .unwrap();
        let mut names = Vec::new();
        proc_names(&doc, &mut names);
        assert_eq!(names, ["firefox", "RDD"]);

        let short = filter_fixture(1900);
        let wording = json_text(&short, &plain, true, Duration::from_secs(1), None).unwrap();
        let wording: serde_json::Value = serde_json::from_str(&wording).unwrap();
        let filtered_short =
            json_text(&short, &filtered, false, Duration::from_secs(1), None).unwrap();
        let filtered_short: serde_json::Value = serde_json::from_str(&filtered_short).unwrap();
        assert_eq!(filtered_short["warnings"], wording["warnings"]);
        assert_eq!(filtered_short["warnings"][0], "seeing 2% of 1900 threads");
        assert!(filtered_short["host"].get("kernel_threads").is_none());
        assert!(filtered_short["host"].get("walked_threads").is_none());
    }

    /// Visibility belongs to the walk, not to the rows `--user` kept: cutting
    /// to one user of two must not read as `/proc` hiding half the machine,
    /// while a walk that really was short still says so after the cut.
    #[test]
    fn a_user_cut_does_not_read_as_hidden_pids() {
        // sample_ident carries threads: Some(19), so each user is 19 threads.
        let tree = |kernel: u64| HostTree {
            kernel_threads: Some(kernel),
            users: [1000, 0]
                .map(|uid| UserNode {
                    uid,
                    name: uid.to_string(),
                    applications: vec![sample_ident(1.0)],
                    ..UserNode::default()
                })
                .into(),
            ..HostTree::default()
        };
        let mut whole = tree(38);
        keep_users(&mut whole, &[0]);
        assert_eq!(coverage_tail(&whole), "");

        let mut short = tree(3800);
        keep_users(&mut short, &[0]);
        assert_eq!(coverage_tail(&short), "  seeing 1% of 3800 threads");
    }

    fn table_row(depth: u16, name: &str, trimmable: bool) -> TableRow {
        TableRow {
            search: None,
            depth,
            name: name.into(),
            nproc: 1,
            metrics: Metrics::default(),
            trimmable,
        }
    }

    /// `--top` counts per parent, not per depth: two folders each keep their
    /// own N. Structural rows never count and are never cut, since Users and
    /// the host-level folders are not ordered by the sort at all, so "the top
    /// two" of them would drop whichever ones came last for no reason a reader
    /// could see — losing the whole System section to a machine that happened
    /// to have two users.
    #[test]
    fn top_counts_siblings_under_each_parent_and_spares_the_shape() {
        let mut rows = vec![
            table_row(0, "Host", false),
            table_row(1, "alice", false),
            table_row(2, "Applications", false),
            table_row(3, "a1", true),
            table_row(3, "a2", true),
            table_row(3, "a3", true),
            table_row(2, "User Services", false),
            table_row(3, "s1", true),
            table_row(3, "s2", true),
            table_row(1, "System", false),
            table_row(2, "k1", true),
            table_row(2, "k2", true),
        ];
        keep_top(&mut rows, 2, |r| (r.depth, r.trimmable));
        assert_eq!(
            rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            [
                "Host",
                "alice",
                "Applications",
                "a1",
                "a2",
                "User Services",
                "s1",
                "s2",
                "System",
                "k1",
                "k2"
            ]
        );
    }

    /// A child of a row nobody can see is not a row.
    #[test]
    fn top_drops_the_subtree_of_a_row_it_cut() {
        let mut rows = vec![
            table_row(0, "Host", false),
            table_row(1, "kept", true),
            table_row(2, "kept-child", true),
            table_row(1, "cut", true),
            table_row(2, "cut-child", true),
            table_row(3, "cut-grandchild", true),
        ];
        keep_top(&mut rows, 1, |r| (r.depth, r.trimmable));
        assert_eq!(
            rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            ["Host", "kept", "kept-child"]
        );
    }

    fn folder_rows(disk_r_bps: f64) -> Vec<TableRow> {
        let mut rows = Vec::new();
        push_folder(
            &mut rows,
            1,
            Folder::Applications,
            &[sample_ident(disk_r_bps)],
            false,
        );
        rows
    }

    /// `--once` is a fixed-width table other tools slice by column, so the
    /// exact byte layout is the contract, not just the values. The second case
    /// is a cell wider than its column: it pushes the line out rather than
    /// clipping, and downstream slicing has always had to cope with that.
    #[test]
    fn once_rows_keep_their_byte_layout() {
        let mut out = Vec::new();
        let cols = every_column();
        write_header(&mut out, &cols).unwrap();
        write_rows(&mut out, &cols, &folder_rows(1536.0)).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "NAME                            N   THR    FD   AGE STATE   %CORE   %MACH      PSS      RSS   SWAP      CG MEM     VRAM      GTT   GFX   CMP   DISK R   DISK W CPU ST  IO ST MEM ST NETNS RX NETNS TX\n  Applications (1)              7    19          3h          12.2     1.5     1.5K     2.0K                        1.0M            3.0         1.5K/s                                                \n    an-identity-name-long-e\u{2026}    7    19          3h          12.2     1.5     1.5K     2.0K                        1.0M            3.0         1.5K/s             0.5   12.0                         \n"
        );

        let mut out = Vec::new();
        write_rows(&mut out, &cols, &folder_rows(1_030_963.0)).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "  Applications (1)              7    19          3h          12.2     1.5     1.5K     2.0K                        1.0M            3.0       1006.8K/s                                                \n    an-identity-name-long-e\u{2026}    7    19          3h          12.2     1.5     1.5K     2.0K                        1.0M            3.0       1006.8K/s             0.5   12.0                         \n"
        );
    }

    /// A process picks its own name, so another user can plant an escape
    /// sequence in whatever `--once` prints to someone else's terminal.
    #[test]
    fn a_control_character_in_a_name_prints_visibly() {
        let mut rows = folder_rows(0.0);
        rows[1].name = "e\x1b[\u{9b}".into();
        let mut out = Vec::new();
        write_rows(&mut out, &every_column(), &rows).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains(r"    e\u{1b}[\u{9b} "), "{text:?}");
        assert!(
            !text.chars().any(|c| c.is_control() && c != '\n'),
            "{text:?}"
        );
    }

    #[test]
    fn printable_escapes_every_control_and_borrows_clean_text() {
        assert!(matches!(printable("zoë 日本\u{a0}"), Cow::Borrowed(_)));
        assert_eq!(
            printable("a\x1bb\x7f\u{9b}\tc\n"),
            r"a\u{1b}b\u{7f}\u{9b}\tc\n"
        );
    }

    /// The haystack is a title then one argv per line, so an anchor that
    /// spanned the whole text could never match a row with processes under it.
    #[test]
    fn filter_anchors_hold_per_process_line() {
        let row = "node\n/usr/bin/node server.js\nclaude";
        assert!(Filter::new("^claude$").unwrap().0.is_match(row));
        assert!(
            Filter::new("^/usr/bin/node server")
                .unwrap()
                .0
                .is_match(row)
        );
        assert!(!Filter::new("(?-m)^claude$").unwrap().0.is_match(row));
    }

    #[test]
    fn scaling_keeps_byte_counts_exact_and_rates_fractional() {
        assert_eq!(fmt_bytes(None), "");
        assert_eq!(fmt_bytes(Some(0)), "0");
        assert_eq!(fmt_bytes(Some(1023)), "1023");
        assert_eq!(fmt_bytes(Some(1024)), "1.0K");
        assert_eq!(fmt_bytes(Some(1024 * 1024)), "1.0M");
        assert_eq!(fmt_bytes(Some(1024 * 1024 * 1024)), "1.0G");
        assert_eq!(fmt_rate(None), "");
        assert_eq!(fmt_rate(Some(0.0)), "0");
        assert_eq!(fmt_rate(Some(-1.0)), "0");
        // the fraction survives instead of truncating through u64
        assert_eq!(fmt_rate(Some(1536.0)), "1.5K/s");
        assert_eq!(fmt_rate(Some(900.6)), "901/s");
    }

    #[test]
    fn age_takes_the_largest_unit_that_fits() {
        assert_eq!(fmt_age(None), "");
        assert_eq!(fmt_age(Some(0)), "0s");
        assert_eq!(fmt_age(Some(59)), "59s");
        assert_eq!(fmt_age(Some(60)), "1m");
        assert_eq!(fmt_age(Some(3599)), "59m");
        assert_eq!(fmt_age(Some(3600)), "1h");
        assert_eq!(fmt_age(Some(86_399)), "23h");
        assert_eq!(fmt_age(Some(86_400)), "1d");
        assert_eq!(fmt_age(Some(191_243)), "2d");
    }

    /// An identity row's age is the oldest process on it, and its threads are
    /// every process's threads. Age must not behave like the summing columns
    /// beside it: two hour-old processes make an hour-old row, not two.
    #[test]
    fn threads_sum_but_age_takes_the_oldest() {
        let row = |threads, age| Metrics {
            threads: Some(threads),
            age_secs: Some(age),
            pss_bytes: Some(10),
            ..Metrics::default()
        };
        let mut m = row(4, 3600);
        m.accumulate(&row(6, 3600));
        assert_eq!(m.threads, Some(10));
        assert_eq!(m.age_secs, Some(3600));

        m.accumulate(&row(1, 90_000));
        assert_eq!(m.threads, Some(11));
        assert_eq!(m.age_secs, Some(90_000));

        // A blank on either side stays out of the way of a real figure.
        let mut blank = Metrics::default();
        blank.accumulate(&row(3, 42));
        assert_eq!((blank.threads, blank.age_secs), (Some(3), Some(42)));
        blank.accumulate(&Metrics::default());
        assert_eq!((blank.threads, blank.age_secs), (Some(3), Some(42)));
    }
}
