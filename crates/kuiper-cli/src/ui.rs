//! Terminal output for kuiper.

use std::cell::{Cell, RefCell};
use std::fmt::Display;
use std::io::{self, IsTerminal, Write};
use std::rc::Rc;

mod problem;
pub use problem::Problem;

pub const SYM_STEP: &str = "›";
pub const SYM_UPGRADED: &str = "↑";
pub const SYM_ADDED: &str = "+";
pub const SYM_REMOVED: &str = "-";
pub const SYM_FETCH: &str = "↓";
pub const SYM_DONE: &str = "✓";
pub const SYM_WARN: &str = "!";
pub const SYM_ERROR: &str = "✗";
pub const SYM_SERVICE: &str = "⚙";

/// Starts every escape code; only [`Style`] writes them, and the width
/// helpers below skip them.
const ESC: char = '\x1b';

/// Colours text for one stream, or leaves it plain.
#[derive(Debug, Clone, Copy, Default)]
pub struct Style {
    on: bool,
}

impl Style {
    fn wrap(self, code: &str, x: &str) -> String {
        if !self.on || x.is_empty() {
            return x.to_owned();
        }
        format!("{ESC}[{code}m{x}{}", Self::reset())
    }

    /// The code that ends a colour [`Style::wrap`] began.
    const fn reset() -> &'static str {
        "\x1b[0m"
    }

    pub fn bold(self, x: &str) -> String {
        self.wrap("1", x)
    }
    pub fn dim(self, x: &str) -> String {
        self.wrap("2", x)
    }
    pub fn green(self, x: &str) -> String {
        self.wrap("32", x)
    }
    pub fn cyan(self, x: &str) -> String {
        self.wrap("36", x)
    }
    pub fn red(self, x: &str) -> String {
        self.wrap("31", x)
    }
    pub fn yellow(self, x: &str) -> String {
        self.wrap("33", x)
    }

    /// Back to the start of the line and erase it: the status line's
    /// reset. Written only when stderr is a terminal ([`Live`]).
    const fn clear_line() -> &'static str {
        "\r\x1b[2K"
    }
}

/// The live area at the bottom of a terminal: one status line for steps,
/// or several lines of progress. Both streams hold it, so whatever either
/// prints first erases it, and the next update draws it again below.
struct Live {
    /// Steps share the status line: stderr is a terminal and `-v` wasn't
    /// given.
    on: Cell<bool>,
    /// stderr is a terminal that can erase lines, so progress can be
    /// drawn, `-v` or not.
    tty: bool,
    /// How many lines are on screen, the last without its newline.
    shown: Cell<usize>,
    /// Where it is drawn: stderr.
    w: RefCell<Box<dyn Write>>,
    width: usize,
    height: usize,
}

impl Live {
    #[cfg(test)]
    fn off() -> Self {
        Self {
            on: Cell::new(false),
            tty: false,
            shown: Cell::new(0),
            w: RefCell::new(Box::new(io::sink())),
            width: 0,
            height: 0,
        }
    }

    /// The codes that erase what is on screen, leaving the cursor where
    /// its first line began.
    fn erase(&self) -> String {
        match self.shown.replace(0) {
            0 => String::new(),
            1 => Style::clear_line().to_owned(),
            n => format!("\r{ESC}[{}A{ESC}[J", n - 1),
        }
    }

    fn clear(&self) {
        let erase = self.erase();
        if !erase.is_empty() {
            let mut w = self.w.borrow_mut();
            let _ = write!(w, "{erase}");
            let _ = w.flush();
        }
    }

    /// Replaces the live area with `lines`, each cut to the terminal so
    /// none wraps, in one write so it doesn't flicker.
    fn draw(&self, lines: &[String]) {
        let mut out = self.erase();
        let lines: Vec<_> = lines
            .iter()
            .take(self.height.saturating_sub(1).max(1))
            .map(|l| format!("  {}", truncate(l, self.width.saturating_sub(3))))
            .collect();
        out.push_str(&lines.join("\n"));
        let mut w = self.w.borrow_mut();
        let _ = write!(w, "{out}");
        let _ = w.flush();
        self.shown.set(lines.len());
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.clear();
    }
}

/// stdout or stderr, with its own colour decision.
pub struct Stream {
    w: Box<dyn Write>,
    pub style: Style,
    /// `-v`: lists whole, generation numbers, every step kept.
    pub verbose: bool,
    live: Rc<Live>,
}

impl Stream {
    /// Colour follows anstream's rules, the same ones clap uses: on for a
    /// terminal, off for pipes, `NO_COLOR` and `TERM=dumb`, forced on by
    /// `CLICOLOR_FORCE`.
    fn terminal<W: Write + IsTerminal + anstream::stream::RawStream + 'static>(
        w: W,
        live: Rc<Live>,
    ) -> Self {
        let colour = anstream::AutoStream::choice(&w) != anstream::ColorChoice::Never;
        Self {
            w: Box::new(w),
            style: Style { on: colour },
            verbose: false,
            live,
        }
    }

    /// Writes one indented line. A closed pipe (`kuiper list | head -1`) is not
    /// an error worth reporting, so write failures are dropped.
    pub fn line(&mut self, text: impl Display) {
        self.live.clear();
        let _ = writeln!(self.w, "  {text}");
    }

    /// A step: on the status line when there is one, else a line of its
    /// own.
    pub fn status(&mut self, text: impl Display) {
        if self.live.on.get() {
            self.live.draw(&[text.to_string()]);
        } else {
            self.line(text);
        }
    }

    /// `↓ what  detail`, something fetched: a step.
    pub fn fetched(&mut self, what: &str, detail: &str) {
        let st = self.style;
        let detail = if detail.is_empty() {
            String::new()
        } else {
            format!("  {}", st.dim(detail))
        };
        self.status(format_args!("{} {what}{detail}", st.cyan(SYM_FETCH)));
    }

    /// A line that starts with its kind's symbol. Continuation lines are
    /// indented past the symbol, so a message of several lines stays one
    /// block.
    pub fn symbol(&mut self, sym: &str, msg: impl Display) {
        let msg = msg.to_string().replace('\n', "\n    ");
        self.line(format_args!("{sym} {msg}"));
    }

    pub fn blank(&mut self) {
        self.live.clear();
        let _ = writeln!(self.w);
    }

    /// A text block that already carries its own indentation (help).
    pub fn raw(&mut self, text: impl Display) {
        self.live.clear();
        let _ = write!(self.w, "{text}");
    }

    /// An `info`-style row: the key dim and padded to 11 columns. Empty
    /// values are skipped, as in nx 0.x.
    pub fn row(&mut self, key: &str, value: &str) {
        if !value.is_empty() {
            let key = self.style.dim(&pad(key, 11));
            self.line(format_args!("{key} {value}"));
        }
    }
}

/// Both streams.
pub struct Ui {
    /// Results.
    pub out: Stream,
    /// Progress, steps, warnings, errors.
    pub err: Stream,
}

impl Ui {
    /// The process's own stdout and stderr. Steps share a status line when
    /// stderr is a terminal that can erase one.
    pub fn new() -> Self {
        let stderr = io::stderr();
        let dumb = std::env::var_os("TERM").is_none_or(|t| t == "dumb");
        let tty = stderr.is_terminal() && !dumb;
        let (width, height) = size();
        let live = Rc::new(Live {
            on: Cell::new(tty),
            tty,
            shown: Cell::new(0),
            w: RefCell::new(Box::new(io::stderr())),
            width,
            height,
        });
        Self {
            out: Stream::terminal(io::stdout(), Rc::clone(&live)),
            err: Stream::terminal(stderr, live),
        }
    }

    /// `-v`: every step on a line of its own, lists whole, generation
    /// numbers in the results. Progress stays live at the bottom.
    pub fn set_verbose(&mut self, verbose: bool) {
        self.out.verbose = verbose;
        self.err.verbose = verbose;
        if verbose {
            self.err.live.clear();
            self.err.live.on.set(false);
        }
    }

    /// Uncoloured output into buffers, for tests.
    #[cfg(test)]
    pub fn plain(out: SharedBuf, err: SharedBuf) -> Self {
        let live = Rc::new(Live::off());
        Self {
            out: Stream {
                w: Box::new(out),
                style: Style::default(),
                verbose: false,
                live: Rc::clone(&live),
            },
            err: Stream {
                w: Box::new(err),
                style: Style::default(),
                verbose: false,
                live,
            },
        }
    }

    /// [`Ui::plain`] with a status line drawn into `err`, as on a terminal
    /// `width` columns wide.
    #[cfg(test)]
    pub fn live(out: SharedBuf, err: SharedBuf, width: usize) -> Self {
        let ui = Self::plain(out, err.clone());
        let live = Rc::new(Live {
            on: Cell::new(true),
            tty: true,
            shown: Cell::new(0),
            w: RefCell::new(Box::new(err)),
            width,
            height: 24,
        });
        Self {
            out: Stream {
                live: Rc::clone(&live),
                ..ui.out
            },
            err: Stream { live, ..ui.err },
        }
    }

    /// Announces something about to take a while: a step, replaced by the
    /// next one on a terminal.
    pub fn step(&mut self, msg: impl Display) {
        let sym = self.err.style.cyan(SYM_STEP);
        let msg = msg.to_string().replace('\n', "\n    ");
        self.err.status(format_args!("{sym} {msg}"));
    }

    /// Whether [`Ui::progress`] draws anything: stderr is a terminal.
    pub fn is_live(&self) -> bool {
        self.err.live.tty
    }

    /// Replaces the live area with `lines` on a terminal (indented like
    /// every other line); does nothing elsewhere. An empty slice clears it.
    pub fn progress(&mut self, lines: &[String]) {
        if !self.err.live.tty {
            return;
        }
        if lines.is_empty() {
            self.err.live.clear();
        } else {
            self.err.live.draw(lines);
        }
    }

    /// How many lines the live area can hold without scrolling.
    pub fn live_height(&self) -> usize {
        self.err.live.height.saturating_sub(1).max(1)
    }

    /// Reports success, on stdout.
    pub fn done(&mut self, msg: impl Display) {
        let sym = self.out.style.green(SYM_DONE);
        self.out.symbol(&sym, msg);
    }

    /// Reports something odd that didn't stop the work.
    pub fn warn(&mut self, msg: impl Display) {
        let sym = self.err.style.yellow(SYM_WARN);
        self.err.symbol(&sym, msg);
    }

    /// Reports a failure as a block: `✗` headline, reasons, fixes.
    pub fn problem(&mut self, p: &Problem) {
        let sym = self.err.style.red(SYM_ERROR);
        self.block(&sym, p);
    }

    fn block(&mut self, sym: &str, p: &Problem) {
        let s = &mut self.err;
        let st = s.style;
        s.symbol(sym, &p.headline);
        for r in &p.reasons {
            s.line(format_args!("  {}", r.replace('\n', "\n    ")));
        }
        if !p.more.is_empty() {
            if s.verbose {
                for d in &p.more {
                    s.line(format_args!("    {}", st.dim(d)));
                }
            } else {
                s.line(format_args!(
                    "  {}",
                    st.dim(&format!("… {} more (-v shows them)", p.more.len()))
                ));
            }
        }
        if p.fixes.is_empty() {
            return;
        }
        if !p.reasons.is_empty() || !p.more.is_empty() {
            s.blank();
        }
        let w = p
            .fixes
            .iter()
            .map(|f| f.say.chars().count())
            .max()
            .unwrap_or(0);
        for f in &p.fixes {
            if f.say.is_empty() {
                s.line(format_args!("  {}", st.bold(&f.run)));
            } else {
                s.line(format_args!(
                    "  {}  {}",
                    st.dim(&pad(&f.say, w)),
                    st.bold(&f.run)
                ));
            }
        }
    }
}

/// A string's width on screen in columns, ignoring colour codes; wide
/// characters (CJK, most emoji) count two.
pub fn visible_len(s: &str) -> usize {
    let mut n = 0;
    let mut esc = false;
    for c in s.chars() {
        if esc {
            esc = !ends_escape(c);
        } else if c == ESC {
            esc = true;
        } else {
            n += unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        }
    }
    n
}

/// The final byte of a CSI escape code (`\x1b[1m`).
fn ends_escape(c: char) -> bool {
    ('@'..='~').contains(&c) && c != '['
}

/// Right-pads `s` with spaces to `w` visible columns.
pub fn pad(s: &str, w: usize) -> String {
    let n = visible_len(s);
    if n >= w {
        return s.to_owned();
    }
    format!("{s}{}", " ".repeat(w - n))
}

/// Left-pads `s` with spaces to `w` visible columns: right-aligns it.
pub fn pad_left(s: &str, w: usize) -> String {
    format!("{}{s}", " ".repeat(w.saturating_sub(visible_len(s))))
}

/// How long ago, roughly: `just now`, `5m ago`, `2h ago`, `3d ago`,
/// `5w ago`, `4mo ago`, `2y ago`.
pub fn ago(secs: u64) -> String {
    const H: u64 = 3600;
    const D: u64 = 24 * H;
    match secs {
        0..60 => "just now".to_owned(),
        60..H => format!("{}m ago", secs / 60),
        H..D => format!("{}h ago", secs / H),
        _ if secs < 14 * D => format!("{}d ago", secs / D),
        _ if secs < 60 * D => format!("{}w ago", secs / (7 * D)),
        _ if secs < 365 * D => format!("{}mo ago", secs / (30 * D)),
        _ => format!("{}y ago", secs / (365 * D)),
    }
}

/// `plural(1, "package")` is "1 package", `plural(2, "match")` "2 matches".
pub fn plural(n: usize, word: &str) -> String {
    let suffix = match n {
        1 => "",
        _ if ["s", "x", "ch", "sh"].iter().any(|e| word.ends_with(e)) => "es",
        _ => "s",
    };
    format!("{n} {word}{suffix}")
}

/// Cuts text that may carry colour codes to `w` visible columns, with an
/// ellipsis, and resets the colour if the cut fell inside one.
pub fn truncate(s: &str, w: usize) -> String {
    if visible_len(s) <= w {
        return s.to_owned();
    }
    let (mut out, mut n, mut esc, mut coloured) = (String::new(), 0, false, false);
    for c in s.chars() {
        if esc {
            out.push(c);
            esc = !ends_escape(c);
            continue;
        }
        if c == ESC {
            (esc, coloured) = (true, true);
            out.push(c);
            continue;
        }
        let cw = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        // One column stays for the ellipsis.
        if n + cw >= w {
            break;
        }
        out.push(c);
        n += cw;
    }
    out.push('…');
    if coloured {
        out.push_str(Style::reset());
    }
    out
}

/// stderr's size as (columns, rows); else `COLUMNS`/`LINES`, else 100
/// by 24 as in nx 0.x.
fn size() -> (usize, usize) {
    let env = |var: &str, min: usize| {
        std::env::var(var)
            .ok()
            .and_then(|c| c.parse().ok())
            .filter(|&n| n > min)
    };
    match terminal_size::terminal_size_of(io::stderr()) {
        Some((w, h)) if w.0 > 20 => (usize::from(w.0), usize::from(h.0)),
        _ => (
            env("COLUMNS", 20).unwrap_or(100),
            env("LINES", 2).unwrap_or(24),
        ),
    }
}

/// Bytes for people: `40 kB`, `8.3 MB`, `412 MB`, `1.2 GB`.
pub fn bytes(n: u64) -> String {
    let (unit, div) = unit(n);
    format!("{} {unit}", decimal(n as f64 / div))
}

/// `4.1 / 8.3 MB`, in the total's unit, with the done part padded to the
/// total's width so a redrawn line doesn't jitter.
pub fn ratio(done: u64, total: u64) -> String {
    let (unit, div) = unit(total);
    let t = decimal(total as f64 / div);
    let d = decimal(done.min(total) as f64 / div);
    format!("{d:>w$} / {t} {unit}", w = t.len())
}

fn unit(n: u64) -> (&'static str, f64) {
    [("GB", 1e9), ("MB", 1e6), ("kB", 1e3)]
        .into_iter()
        .find(|(_, d)| n as f64 >= d * 0.995)
        .unwrap_or(("B", 1.0))
}

/// One decimal under ten, none above: `8.3`, `41`.
fn decimal(x: f64) -> String {
    if x < 9.95 {
        format!("{x:.1}")
    } else {
        format!("{x:.0}")
    }
}

/// `7s`, `1m 05s`.
pub fn duration(secs: f64) -> String {
    let s = secs.round() as u64;
    if s < 60 {
        format!("{s}s")
    } else {
        format!("{}m {:02}s", s / 60, s % 60)
    }
}

/// A `━━━━╸───` bar `w` columns wide, filled to `frac`.
pub fn bar(st: Style, frac: f64, w: usize) -> String {
    let filled = frac.clamp(0.0, 1.0) * w as f64;
    let full = (filled as usize).min(w);
    let half = usize::from(filled - full as f64 >= 0.5 && full < w);
    format!(
        "{}{}",
        st.cyan(&format!("{}{}", "━".repeat(full), "╸".repeat(half))),
        st.dim(&"─".repeat(w - full - half))
    )
}

/// A cloneable in-memory writer for tests.
#[cfg(test)]
#[derive(Clone, Default)]
pub struct SharedBuf(std::rc::Rc<std::cell::RefCell<Vec<u8>>>);

#[cfg(test)]
impl SharedBuf {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.borrow()).into_owned()
    }
}

#[cfg(test)]
impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draws_symbol_and_problem_in_plain_output() {
        let out = SharedBuf::default();
        let err = SharedBuf::default();
        let mut ui = Ui::plain(out.clone(), err.clone());
        ui.done("Generation 2");
        ui.problem(&Problem::new("could not install").reason("download failed"));
        assert_eq!(out.text(), "  ✓ Generation 2\n");
        assert_eq!(err.text(), "  ✗ could not install\n    download failed\n");
    }

    #[test]
    fn live_progress_clears_before_result() {
        let out = SharedBuf::default();
        let err = SharedBuf::default();
        let mut ui = Ui::live(out.clone(), err.clone(), 80);
        ui.step("Installing");
        ui.done("Generation 2");
        assert!(err.text().contains("  › Installing"));
        assert!(err.text().ends_with(Style::clear_line()));
        assert_eq!(out.text(), "  ✓ Generation 2\n");
    }

    #[test]
    fn live_area_of_several_lines_is_erased_whole() {
        let out = SharedBuf::default();
        let err = SharedBuf::default();
        let mut ui = Ui::live(out.clone(), err.clone(), 80);
        ui.progress(&["one".into(), "two".into(), "three".into()]);
        assert!(err.text().ends_with("  one\n  two\n  three"));
        ui.done("Done");
        assert!(err.text().ends_with("\r\x1b[2A\x1b[J"));
        // Nothing is drawn where stderr isn't a terminal.
        let quiet = SharedBuf::default();
        let mut ui = Ui::plain(SharedBuf::default(), quiet.clone());
        ui.progress(&["one".into()]);
        assert_eq!(quiet.text(), "");
    }

    #[test]
    fn formats_sizes_and_progress() {
        assert_eq!(bytes(40_000), "40 kB");
        assert_eq!(bytes(8_300_000), "8.3 MB");
        assert_eq!(bytes(1_234_000_000), "1.2 GB");
        assert_eq!(bytes(12), "12 B");
        assert_eq!(ratio(4_100_000, 412_000_000), "4.1 / 412 MB");
        assert_eq!(ratio(170_000_000, 412_000_000), "170 / 412 MB");
        assert_eq!(duration(65.0), "1m 05s");
        assert_eq!(ago(30), "just now");
        assert_eq!(ago(7_200), "2h ago");
        assert_eq!(ago(20 * 86_400), "2w ago");
        assert_eq!(bar(Style::default(), 0.55, 10), "━━━━━╸────");
    }
}
