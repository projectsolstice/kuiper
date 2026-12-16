//! The change list kuiper prints before activating a generation: one row
//! per package added, upgraded or removed. While the new paths download,
//! the same rows are the progress display (each row's bar counts its own
//! outputs, one more row counts the dependencies), and once everything is
//! in, they settle into the final list with each row's download size.

use crate::ui::{self, Style, Ui, pad, pad_left};
use anyhow::{Result, anyhow};
use kuiper_store::fetch::{self, Fetcher, Plan};
use kuiper_store::store_name;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

/// One row of the change list.
pub struct Change {
    pub sym: &'static str,
    pub attr: String,
    pub version: String,
    pub detail: String,
    /// The store paths this change brings in. Their downloads count on
    /// this row; any other download is a dependency.
    pub outputs: Vec<String>,
}

/// Work faster than this shows no progress at all, so it can't flicker.
const QUIET: Duration = Duration::from_millis(150);
/// How often progress is redrawn.
const FRAME: Duration = Duration::from_millis(100);
/// How often a log (no terminal) hears how a long download is going.
const HEARTBEAT: Duration = Duration::from_secs(10);

/// Column widths shared by every row, so a row's bar and its final
/// detail start in the same column.
struct Layout {
    name: usize,
    version: usize,
    detail: usize,
    /// Which row each download counts on; `None` for dependencies.
    owner: Vec<Option<usize>>,
    /// Bytes each row downloads, then the dependencies'.
    sizes: Vec<u64>,
    deps: usize,
}

impl Layout {
    fn new(changes: &[Change], plan: Option<&Plan>) -> Self {
        let downloads = plan.map_or(&[][..], |p| &p.downloads);
        let owner: Vec<_> = downloads
            .iter()
            .map(|d| changes.iter().position(|c| c.outputs.contains(&d.path)))
            .collect();
        let mut sizes = vec![0; changes.len() + 1];
        for (d, o) in downloads.iter().zip(&owner) {
            sizes[o.unwrap_or(changes.len())] += d.file_size;
        }
        let longest =
            |f: fn(&Change) -> usize, min| changes.iter().map(f).max().unwrap_or(0).max(min) + 2;
        let details = changes.iter().any(|c| !c.detail.is_empty());
        Self {
            name: longest(|c| c.attr.len(), 12),
            version: longest(|c| c.version.chars().count(), 6),
            // Room for a bar when there's no detail to line up with.
            detail: if details {
                longest(|c| c.detail.chars().count(), 16)
            } else {
                14
            },
            deps: owner.iter().filter(|o| o.is_none()).count(),
            owner,
            sizes,
        }
    }

    /// `+ name  version  `: the start every row of a change shares.
    fn head(&self, st: Style, c: &Change) -> String {
        let sym = match c.sym {
            ui::SYM_REMOVED => st.red(c.sym),
            ui::SYM_UPGRADED => st.yellow(c.sym),
            _ => st.green(c.sym),
        };
        format!(
            "{sym} {}{}",
            pad(&st.bold(&c.attr), self.name),
            pad(&st.dim(&c.version), self.version)
        )
    }

    /// `· 8 dependencies`, as wide as a row's head.
    fn deps_head(&self, st: Style) -> String {
        let noun = if self.deps == 1 {
            "dependency"
        } else {
            "dependencies"
        };
        let label = st.dim(&format!("· {} {noun}", self.deps));
        pad(&label, self.name + self.version + 2)
    }

    /// A settled row's tail: its detail, then its download size.
    fn settled(&self, st: Style, detail: &str, size: u64) -> String {
        if size == 0 {
            return st.dim(detail);
        }
        format!(
            "{}{}",
            pad(&st.dim(detail), self.detail),
            pad_left(&st.dim(&ui::bytes(size)), 8)
        )
    }

    /// A downloading row's tail: a bar where the detail goes, then how far.
    fn downloading(&self, st: Style, done: u64, total: u64) -> String {
        let w = self.detail.saturating_sub(2).clamp(10, 22);
        format!(
            "{}  {}",
            ui::bar(st, done as f64 / total as f64, w),
            st.dim(&ui::ratio(done, total))
        )
    }

    /// Every row, settled.
    fn rows(&self, st: Style, changes: &[Change]) -> Vec<String> {
        let mut rows: Vec<_> = changes
            .iter()
            .zip(&self.sizes)
            .map(|(c, &size)| format!("{}{}", self.head(st, c), self.settled(st, &c.detail, size)))
            .collect();
        if self.deps > 0 {
            let size = self.sizes[changes.len()];
            rows.push(format!(
                "{}{}",
                self.deps_head(st),
                self.settled(st, "", size)
            ));
        }
        rows
    }
}

/// The change list as results, on stdout. With a plan, each row carries
/// its download size; a dry run ends with what it would download.
pub fn print(ui: &mut Ui, changes: &[Change], plan: Option<&Plan>, dry_run: bool) {
    let st = ui.out.style;
    if dry_run {
        ui.out.line(st.dim("Would apply:"));
    }
    for row in Layout::new(changes, plan).rows(st, changes) {
        ui.out.line(row.trim_end());
    }
    if dry_run && let Some(plan) = plan.filter(|p| !p.downloads.is_empty()) {
        ui.out.line(st.dim(&format!(
            "Would download {}, {} on disk",
            ui::bytes(plan.file_size()),
            ui::bytes(plan.nar_size())
        )));
    }
}

/// Downloads `plan` while the change list shows how far each row has
/// got, then prints the settled list. On a terminal the rows redraw in
/// place; in a log there is one line to say what is downloading and
/// another every 10s; `-v` adds a line per finished path either way.
pub fn download(
    ui: &mut Ui,
    changes: &[Change],
    fetcher: &impl Fetcher,
    store: &Path,
    plan: &Plan,
) -> Result<()> {
    if plan.downloads.is_empty() {
        print(ui, changes, Some(plan), false);
        return Ok(());
    }
    let mut view = View::new(Layout::new(changes, Some(plan)), plan);
    if !ui.is_live() {
        let st = ui.err.style;
        ui.err.line(format_args!(
            "{} Downloading {} {}",
            st.cyan(ui::SYM_FETCH),
            ui::plural(plan.downloads.len(), "path"),
            st.dim(&format!("({})", ui::bytes(view.total)))
        ));
    }
    let counters: Vec<AtomicU64> = plan.downloads.iter().map(|_| AtomicU64::new(0)).collect();
    let progress = |i: usize, n: u64| {
        if let Some(c) = counters.get(i) {
            c.fetch_add(n, Ordering::Relaxed);
        }
    };
    let result = thread::scope(|s| {
        let worker = s.spawn(|| fetch::realise(fetcher, store, plan, &progress));
        while !worker.is_finished() {
            thread::sleep(Duration::from_millis(20));
            view.tick(ui, changes, plan, &counters);
        }
        worker.join()
    });
    ui.progress(&[]);
    result.map_err(|_| anyhow!("a download worker panicked"))??;
    view.finish(ui, plan);
    print(ui, changes, Some(plan), false);
    Ok(())
}

/// What download progress has drawn so far.
struct View {
    layout: Layout,
    total: u64,
    started: Instant,
    drawn: Option<Instant>,
    /// Bytes at the last frame, for the rate.
    last: u64,
    /// Smoothed bytes per second.
    rate: f64,
    beat: Instant,
    /// Downloads `-v` has already listed.
    listed: Vec<bool>,
}

impl View {
    fn new(layout: Layout, plan: &Plan) -> Self {
        let now = Instant::now();
        Self {
            layout,
            total: plan.file_size(),
            started: now,
            drawn: None,
            last: 0,
            rate: 0.0,
            beat: now,
            listed: vec![false; plan.downloads.len()],
        }
    }

    fn tick(&mut self, ui: &mut Ui, changes: &[Change], plan: &Plan, counters: &[AtomicU64]) {
        let done: Vec<u64> = counters.iter().map(|c| c.load(Ordering::Relaxed)).collect();
        if ui.err.verbose {
            self.list(ui, plan, &done);
        }
        let now = Instant::now();
        if now - self.started < QUIET || self.drawn.is_some_and(|t| now - t < FRAME) {
            return;
        }
        let sum: u64 = done.iter().sum();
        if let Some(t) = self.drawn {
            let inst = (sum - self.last.min(sum)) as f64 / (now - t).as_secs_f64();
            self.rate = if self.rate == 0.0 {
                inst
            } else {
                self.rate * 0.8 + inst * 0.2
            };
        }
        self.drawn = Some(now);
        self.last = sum;
        let st = ui.err.style;
        if ui.is_live() {
            let lines = self.frame(st, changes, plan, &done, sum, ui.live_height());
            ui.progress(&lines);
        } else if now - self.beat >= HEARTBEAT {
            self.beat = now;
            let pct = sum * 100 / self.total.max(1);
            ui.err.line(format_args!(
                "{} {pct}%  {}",
                st.cyan(ui::SYM_FETCH),
                self.meta(st, sum, false)
            ));
        }
    }

    /// `-v`: one line per download as it finishes.
    fn list(&mut self, ui: &mut Ui, plan: &Plan, done: &[u64]) {
        for (i, d) in plan.downloads.iter().enumerate() {
            if !self.listed[i] && done[i] >= d.file_size {
                self.listed[i] = true;
                let name = store_name(&d.path).map_or(d.path.as_str(), |n| &n[33..]);
                ui.err.fetched(name, &ui::bytes(d.file_size));
            }
        }
    }

    /// Lists, under `-v`, whatever finished after the last tick.
    fn finish(&mut self, ui: &mut Ui, plan: &Plan) {
        if ui.err.verbose {
            let sizes: Vec<u64> = plan.downloads.iter().map(|d| d.file_size).collect();
            self.list(ui, plan, &sizes);
        }
    }

    /// `5.6 / 11 MB · 2.6 MB/s · 2s left`
    fn meta(&self, st: Style, sum: u64, eta: bool) -> String {
        let mut parts = vec![ui::ratio(sum, self.total)];
        if self.rate >= 1.0 {
            parts.push(format!("{}/s", ui::bytes(self.rate as u64)));
            let left = (self.total - sum.min(self.total)) as f64 / self.rate;
            if eta && left >= 1.0 {
                parts.push(format!("{} left", ui::duration(left)));
            }
        }
        st.dim(&parts.join(" · "))
    }

    /// The rows, each with its bar until its downloads are in, and a
    /// footer with the totals. Rows that don't fit leave the finished
    /// ones out first.
    fn frame(
        &self,
        st: Style,
        changes: &[Change],
        plan: &Plan,
        done: &[u64],
        sum: u64,
        height: usize,
    ) -> Vec<String> {
        let l = &self.layout;
        let mut got = vec![0; changes.len() + 1];
        for ((d, o), n) in plan.downloads.iter().zip(&l.owner).zip(done) {
            got[o.unwrap_or(changes.len())] += (*n).min(d.file_size);
        }
        let tail = |i: usize, detail: &str| {
            let (g, total) = (got[i], l.sizes[i]);
            let busy = total > 0 && g < total;
            let tail = if busy {
                l.downloading(st, g, total)
            } else {
                l.settled(st, detail, total)
            };
            (busy, tail)
        };
        let mut rows: Vec<(bool, String)> = changes
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let (busy, t) = tail(i, &c.detail);
                (busy, format!("{}{t}", l.head(st, c)))
            })
            .collect();
        if l.deps > 0 {
            let (busy, t) = tail(changes.len(), "");
            rows.push((busy, format!("{}{t}", l.deps_head(st))));
        }
        let room = height.saturating_sub(1);
        let mut lines: Vec<String> = if rows.len() <= room {
            rows.into_iter().map(|(_, r)| r).collect()
        } else {
            let total = rows.len();
            let mut busy: Vec<String> = rows
                .into_iter()
                .filter(|(b, _)| *b)
                .map(|(_, r)| r)
                .take(room.saturating_sub(1))
                .collect();
            busy.push(st.dim(&format!("… {} more", total - busy.len())));
            busy
        };
        lines.push(format!(
            "{} {}",
            st.cyan(ui::SYM_FETCH),
            self.meta(st, sum, true)
        ));
        lines
    }
}
