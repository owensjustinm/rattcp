//! The live full-screen dashboard. `render` only builds text; the caller
//! writes the frame to the terminal (one write per frame).
//!
//! Every line is built through `Line`, which counts visible columns (escape
//! sequences are zero-width, each emitted char is one column) and refuses to
//! go past its limit, so no line can wrap. `Ctx::emit` refuses to go past
//! `rows - 1` lines, so the frame never scrolls.

use std::fmt::Write as _;

use crate::model::{Snapshot, StreamView, VERSION};
use crate::units::{fmt_bytes, fmt_micros, fmt_rate, fmt_time, rate_parts};

/// Hides the cursor and clears the screen. No alternate screen, so the last
/// frame stays in the scrollback.
pub const ENTER: &str = "\x1b[?25l\x1b[H\x1b[2J";
/// Shows the cursor, resets attributes and ends the line.
pub const LEAVE: &str = "\x1b[?25h\x1b[0m\n";

const ACCENT: &str = "36";
const DIM: &str = "2";
const BOLD: &str = "1";
const NORMAL: &str = "39";
const GREEN: &str = "32";
const YELLOW: &str = "33";
const RED: &str = "31";

const FULL: char = '\u{2588}';
const SHADE: char = '\u{2591}';

// ---------------------------------------------------------------- helpers

/// NaN, infinities and negatives become 0.
fn clean(value: f64) -> f64 {
    if value.is_finite() && value > 0.0 { value } else { 0.0 }
}

/// A float in 0..=limit, rounded, as usize.
fn to_count(value: f64, limit: usize) -> usize {
    let v = clean(value).round();
    let top = limit as f64;
    if v >= top { limit } else { v as usize }
}

/// A block `eighths`/8 tall (0 is blank).
fn level_char(eighths: usize) -> char {
    match eighths {
        0 => ' ',
        1 => '\u{2581}',
        2 => '\u{2582}',
        3 => '\u{2583}',
        4 => '\u{2584}',
        5 => '\u{2585}',
        6 => '\u{2586}',
        7 => '\u{2587}',
        _ => FULL,
    }
}

/// A left-aligned block `eighths`/8 wide (0 is blank).
fn partial_char(eighths: usize) -> char {
    match eighths {
        1 => '\u{258F}',
        2 => '\u{258E}',
        3 => '\u{258D}',
        4 => '\u{258C}',
        5 => '\u{258B}',
        6 => '\u{258A}',
        7 => '\u{2589}',
        _ => ' ',
    }
}

/// Loss as a percentage of the datagrams sent, guarded for zero.
fn loss_pct(lost: u64, packets: u64) -> f64 {
    let total = packets.saturating_add(lost);
    if total == 0 { 0.0 } else { lost as f64 * 100.0 / total as f64 }
}

fn pct_text(pct: f64) -> String {
    let mut s = String::new();
    let _ = write!(s, "{}%", to_count(pct, 1_000_000));
    s
}

fn state_color(state: &str) -> &'static str {
    if state == "running" || state == "done" {
        GREEN
    } else if state == "connecting" || state == "finishing" {
        YELLOW
    } else {
        RED
    }
}

fn loss_color(pct: f64) -> &'static str {
    if pct <= 0.0 {
        GREEN
    } else if pct < 1.0 {
        YELLOW
    } else {
        RED
    }
}

fn retrans_color(retrans: u64) -> &'static str {
    if retrans == 0 { GREEN } else { YELLOW }
}

fn cpu_color(pct: f64) -> &'static str {
    if pct >= 90.0 {
        RED
    } else if pct >= 70.0 {
        YELLOW
    } else {
        NORMAL
    }
}

/// A compact rate for the graph's axis: "951M", "95.1M", "1.25G".
fn short_rate(bps: f64) -> String {
    let v = clean(bps);
    let (scaled, unit) = if v >= 1e12 {
        (v / 1e12, "T")
    } else if v >= 1e9 {
        (v / 1e9, "G")
    } else if v >= 1e6 {
        (v / 1e6, "M")
    } else if v >= 1e3 {
        (v / 1e3, "K")
    } else {
        (v, "")
    };
    let mut s = String::new();
    if scaled >= 100.0 || unit.is_empty() {
        let _ = write!(s, "{}{}", to_count(scaled, 1_000_000), unit);
    } else if scaled >= 10.0 {
        let _ = write!(s, "{:.1}{}", scaled, unit);
    } else {
        let _ = write!(s, "{:.2}{}", scaled, unit);
    }
    s
}

/// The lowest rate, or "-" while there is none worth showing.
fn low_text(snap: &Snapshot) -> String {
    let low = snap.low_bps;
    if !low.is_finite() || low < 0.0 || low > clean(snap.peak_bps) {
        String::from("-")
    } else {
        fmt_rate(low)
    }
}

fn is_udp(snap: &Snapshot) -> bool {
    snap.proto == "UDP"
}

fn is_tx(snap: &Snapshot) -> bool {
    snap.role == "TX"
}

// ---------------------------------------------------------------- lines

/// One line under construction, with its visible width.
struct Line {
    buf: String,
    col: usize,
    limit: usize,
    color: bool,
}

impl Line {
    fn new(limit: usize, color: bool) -> Line {
        Line { buf: String::with_capacity(256), col: 0, limit, color }
    }

    /// Appends one visible char, unless the line is full.
    fn ch(&mut self, c: char) {
        if self.col < self.limit {
            self.buf.push(c);
            self.col += 1;
        }
    }

    /// Appends trusted text (our own literals and numbers).
    fn text(&mut self, s: &str) {
        for c in s.chars() {
            self.ch(c);
        }
    }

    /// Appends untrusted text: control and non-ASCII chars become '?'.
    fn text_safe(&mut self, s: &str) {
        for c in s.chars() {
            if c.is_ascii() && !c.is_control() {
                self.ch(c);
            } else {
                self.ch('?');
            }
        }
    }

    /// Repeats `c` until the visible column reaches `col`.
    fn fill_to(&mut self, c: char, col: usize) {
        while self.col < col && self.col < self.limit {
            self.ch(c);
        }
    }

    /// An SGR code; nothing at all when colour is off.
    fn sgr(&mut self, code: &str) {
        if self.color {
            self.buf.push_str("\x1b[");
            self.buf.push_str(code);
            self.buf.push('m');
        }
    }

    fn reset(&mut self) {
        self.sgr("0");
    }

    fn styled(&mut self, code: &str, s: &str) {
        self.sgr(code);
        self.text(s);
        self.reset();
    }

    /// A dim label, then a space.
    fn label(&mut self, name: &str) {
        self.styled(DIM, name);
        self.ch(' ');
    }
}

/// The frame being built: width, colour and how many lines are left.
struct Ctx {
    w: usize,
    color: bool,
    max_lines: usize,
    lines: usize,
}

impl Ctx {
    /// A line inside the box: left border and a space already written.
    fn row(&self) -> Line {
        let mut line = Line::new(self.w.saturating_sub(2), self.color);
        line.styled(DIM, "\u{2502}");
        line.ch(' ');
        line
    }

    /// The width available to a row's content.
    fn inner(&self) -> usize {
        self.w.saturating_sub(4)
    }

    /// Ends the line and adds it to the frame, if there is room.
    fn emit(&mut self, out: &mut String, line: &Line) {
        if self.lines >= self.max_lines {
            return;
        }
        out.push_str(line.buf.as_str());
        if self.color {
            out.push_str("\x1b[0m");
        }
        out.push_str("\x1b[K\n");
        self.lines += 1;
    }

    /// Pads a row to the right border, closes it and emits it.
    fn emit_row(&mut self, out: &mut String, mut line: Line) {
        line.reset();
        let end = self.w.saturating_sub(1);
        line.limit = end;
        line.fill_to(' ', end);
        line.limit = self.w;
        line.styled(DIM, "\u{2502}");
        self.emit(out, &line);
    }

    /// A horizontal rule such as `├─ streams ───┤`.
    fn rule(&mut self, out: &mut String, left: &str, label: &str, right: &str) {
        let mut line = Line::new(self.w.saturating_sub(1), self.color);
        line.sgr(DIM);
        line.text(left);
        line.ch('\u{2500}');
        if !label.is_empty() {
            line.ch(' ');
            line.reset();
            line.styled(ACCENT, label);
            line.sgr(DIM);
            line.ch(' ');
        }
        let end = line.limit;
        line.fill_to('\u{2500}', end);
        line.limit = self.w;
        line.text(right);
        line.reset();
        self.emit(out, &line);
    }
}

// ---------------------------------------------------------------- layout

/// Which parts fit on the screen, and how tall the stretchy ones are.
struct Plan {
    config: bool,
    progress: bool,
    sep: bool,
    note: bool,
    remote: bool,
    big: bool,
    graph: usize,
    /// Rows in the stream table, the "more" row included. 0 hides the table.
    streams: usize,
}

fn claim(avail: &mut usize, n: usize) -> bool {
    if *avail >= n {
        *avail -= n;
        true
    } else {
        false
    }
}

fn grow(value: &mut usize, cap: usize, avail: &mut usize) {
    while *value < cap && *avail > 0 {
        *value += 1;
        *avail -= 1;
    }
}

/// Title, readout, footer rule, totals and bottom border always count.
fn plan(snap: &Snapshot, inner: usize, max_lines: usize) -> Plan {
    let mut avail = max_lines.saturating_sub(5);
    let mut p = Plan {
        config: false,
        progress: false,
        sep: false,
        note: false,
        remote: false,
        big: false,
        graph: 0,
        streams: 0,
    };
    p.progress = claim(&mut avail, 1);
    p.config = claim(&mut avail, 1);
    if p.progress || p.config {
        p.sep = claim(&mut avail, 1);
    }
    p.note = !snap.note.is_empty() && claim(&mut avail, 1);
    p.remote = snap.remote.is_some() && claim(&mut avail, 1);
    if inner >= 24 && claim(&mut avail, 3) {
        p.graph = 3;
    }
    let n = snap.streams.len();
    // The table needs its rule, its header and one row.
    if n >= 2 && claim(&mut avail, 3) {
        p.streams = 1;
    }
    if inner >= big_width(snap) && claim(&mut avail, 2) {
        p.big = true;
    }
    if p.graph > 0 {
        grow(&mut p.graph, 6, &mut avail);
    }
    if p.streams > 0 {
        grow(&mut p.streams, n.min(8), &mut avail);
    }
    if p.graph > 0 {
        grow(&mut p.graph, 12, &mut avail);
    }
    if p.streams > 0 {
        grow(&mut p.streams, n, &mut avail);
    }
    if p.graph > 0 {
        grow(&mut p.graph, 20, &mut avail);
    }
    p
}

// ---------------------------------------------------------------- sections

fn title(out: &mut String, ctx: &mut Ctx, snap: &Snapshot) {
    let w = ctx.w;
    let mut line = Line::new(w.saturating_sub(1), ctx.color);
    line.styled(DIM, "\u{256D}\u{2500} ");
    line.sgr(BOLD);
    line.sgr(ACCENT);
    line.text("rattcp");
    line.reset();
    line.ch(' ');
    line.styled(DIM, VERSION);
    line.styled(DIM, " \u{2500} ");
    line.text_safe(snap.proto);
    line.ch(' ');
    line.styled(BOLD, snap.role);
    line.text(if is_tx(snap) { " \u{2192} " } else { " \u{2190} " });
    if snap.peer.is_empty() {
        line.text("-");
    } else {
        line.text_safe(snap.peer.as_str());
    }
    line.ch(' ');
    // Right-aligned " ● state " then "─╮".
    let state_len = snap.state.chars().count();
    let target = w.saturating_sub(2).saturating_sub(state_len.saturating_add(4));
    line.sgr(DIM);
    line.fill_to('\u{2500}', target);
    line.reset();
    if line.col == target {
        line.ch(' ');
        line.styled(state_color(snap.state), "\u{25CF}");
        line.ch(' ');
        line.text_safe(snap.state);
        line.ch(' ');
    }
    line.sgr(DIM);
    let end = line.limit;
    line.fill_to('\u{2500}', end);
    line.limit = w;
    line.ch('\u{256E}');
    line.reset();
    ctx.emit(out, &line);
}

fn config_line(out: &mut String, ctx: &mut Ctx, snap: &Snapshot) {
    let mut line = ctx.row();
    line.label("buf");
    line.text(fmt_bytes(snap.buflen as u64).as_str());
    line.text("  ");
    line.label("win");
    if snap.window_req == 0 {
        line.text("auto");
    } else {
        line.text(fmt_bytes(snap.window_req as u64).as_str());
    }
    line.styled(DIM, " \u{2192} ");
    line.label("snd");
    line.text(buf_text(snap.sndbuf).as_str());
    line.text(" ");
    line.label("rcv");
    line.text(buf_text(snap.rcvbuf).as_str());
    line.text("  ");
    if !is_udp(snap) {
        line.label("mss");
        if snap.mss == 0 {
            line.text("-");
        } else {
            let mut s = String::new();
            let _ = write!(s, "{}", snap.mss);
            line.text(s.as_str());
        }
        line.text("  ");
    }
    line.label("rate");
    if snap.rate_limit_bps == 0 {
        line.text("unlimited");
    } else {
        line.text(fmt_rate(snap.rate_limit_bps as f64).as_str());
    }
    line.text("  ");
    line.label("streams");
    let mut s = String::new();
    let _ = write!(s, "{}", snap.streams.len());
    line.text(s.as_str());
    ctx.emit_row(out, line);
}

fn buf_text(bytes: u64) -> String {
    if bytes == 0 { String::from("-") } else { fmt_bytes(bytes) }
}

fn progress_line(out: &mut String, ctx: &mut Ctx, snap: &Snapshot) {
    let mut line = ctx.row();
    let elapsed = clean(snap.elapsed);
    let duration = clean(snap.duration);
    let mut tail = String::new();
    if duration <= 0.0 {
        let _ = write!(tail, "elapsed {}", fmt_time(elapsed));
        line.text(tail.as_str());
        ctx.emit_row(out, line);
        return;
    }
    let frac = (elapsed / duration).min(1.0);
    let left = (duration - elapsed).max(0.0);
    let _ = write!(
        tail,
        "{:>4}  {} / {}  {} left",
        pct_text(frac * 100.0),
        fmt_time(elapsed),
        fmt_time(duration),
        fmt_time(left)
    );
    let tail_len = tail.chars().count();
    let bar_w = ctx.inner().saturating_sub(tail_len.saturating_add(3));
    if bar_w >= 5 {
        line.styled(DIM, "\u{2595}");
        draw_bar(&mut line, frac, bar_w);
        line.styled(DIM, "\u{258F}");
        line.ch(' ');
    }
    line.text(tail.as_str());
    ctx.emit_row(out, line);
}

/// A horizontal bar `width` columns wide, filled to `frac` with eighth steps.
fn draw_bar(line: &mut Line, frac: f64, width: usize) {
    let total = width.saturating_mul(8);
    let eighths = to_count(frac * total as f64, total);
    let full = eighths / 8;
    let part = eighths % 8;
    let start = line.col;
    line.sgr(ACCENT);
    line.fill_to(FULL, start.saturating_add(full));
    if part > 0 {
        line.ch(partial_char(part));
    }
    line.reset();
    line.sgr(DIM);
    line.fill_to(SHADE, start.saturating_add(width));
    line.reset();
}

/// Three rows of a big digit, drawn with half blocks.
fn glyph(c: char) -> (&'static str, &'static str, &'static str) {
    match c {
        '0' => ("\u{2588}\u{2580}\u{2588}", "\u{2588} \u{2588}", "\u{2580}\u{2580}\u{2580}"),
        '1' => ("\u{2580}\u{2588} ", " \u{2588} ", "\u{2580}\u{2580}\u{2580}"),
        '2' => ("\u{2580}\u{2580}\u{2588}", "\u{2588}\u{2580}\u{2580}", "\u{2580}\u{2580}\u{2580}"),
        '3' => ("\u{2580}\u{2580}\u{2588}", "\u{2580}\u{2580}\u{2588}", "\u{2580}\u{2580}\u{2580}"),
        '4' => ("\u{2588} \u{2588}", "\u{2580}\u{2580}\u{2588}", "  \u{2580}"),
        '5' => ("\u{2588}\u{2580}\u{2580}", "\u{2580}\u{2580}\u{2588}", "\u{2580}\u{2580}\u{2580}"),
        '6' => ("\u{2588}\u{2580}\u{2580}", "\u{2588}\u{2580}\u{2588}", "\u{2580}\u{2580}\u{2580}"),
        '7' => ("\u{2580}\u{2580}\u{2588}", "  \u{2588}", "  \u{2580}"),
        '8' => ("\u{2588}\u{2580}\u{2588}", "\u{2588}\u{2580}\u{2588}", "\u{2580}\u{2580}\u{2580}"),
        '9' => ("\u{2588}\u{2580}\u{2588}", "\u{2580}\u{2580}\u{2588}", "\u{2580}\u{2580}\u{2580}"),
        '.' => (" ", " ", "\u{2580}"),
        _ => ("   ", "   ", "   "),
    }
}

fn glyph_row(c: char, row: usize) -> &'static str {
    let g = glyph(c);
    match row {
        0 => g.0,
        1 => g.1,
        _ => g.2,
    }
}

/// Columns used by the big readout, so the plan can tell if it fits.
fn big_width(snap: &Snapshot) -> usize {
    let (number, _) = rate_parts(snap.cur_bps);
    let mut width: usize = 1;
    for c in number.chars() {
        width = width.saturating_add(glyph_row(c, 0).chars().count() + 1);
    }
    // gap, unit, gap, "peak" label, value
    width.saturating_add(2 + 4 + 4 + 5 + 12)
}

fn big_readout(out: &mut String, ctx: &mut Ctx, snap: &Snapshot) {
    let (number, unit) = rate_parts(snap.cur_bps);
    let mut row = 0;
    while row < 3 {
        let mut line = ctx.row();
        line.ch(' ');
        line.sgr(BOLD);
        line.sgr(ACCENT);
        for c in number.chars() {
            line.text(glyph_row(c, row));
            line.ch(' ');
        }
        line.reset();
        line.ch(' ');
        let unit_col = line.col;
        if row == 0 {
            line.styled(BOLD, unit);
        }
        // Stats sit at the right edge, but never closer than 8 columns to the unit.
        let right = line.limit.saturating_sub(18).max(unit_col.saturating_add(8));
        line.fill_to(' ', right);
        let (name, value) = match row {
            0 => ("avg ", fmt_rate(snap.avg_bps)),
            1 => ("peak", fmt_rate(snap.peak_bps)),
            _ => ("low ", low_text(snap)),
        };
        line.label(name);
        let mut s = String::new();
        let _ = write!(s, "{:>12}", value);
        line.text(s.as_str());
        ctx.emit_row(out, line);
        row += 1;
    }
}

fn small_readout(out: &mut String, ctx: &mut Ctx, snap: &Snapshot) {
    let mut line = ctx.row();
    line.sgr(BOLD);
    line.sgr(ACCENT);
    line.text(fmt_rate(snap.cur_bps).as_str());
    line.reset();
    line.text("   ");
    line.label("avg");
    line.text(fmt_rate(snap.avg_bps).as_str());
    line.text("  ");
    line.label("peak");
    line.text(fmt_rate(snap.peak_bps).as_str());
    line.text("  ");
    line.label("low");
    line.text(low_text(snap).as_str());
    ctx.emit_row(out, line);
}

/// The throughput history: newest sample at the right, scaled to the
/// highest visible sample, `rows` tall with eighth-block resolution.
fn graph(out: &mut String, ctx: &mut Ctx, snap: &Snapshot, rows: usize) {
    let gutter = 9;
    let gw = ctx.inner().saturating_sub(gutter + 1);
    let n = snap.history.len();
    let count = n.min(gw);
    let first = n - count;
    let pad = gw - count;
    let mut scale = 0.0;
    let mut i = first;
    while i < n {
        if let Some(v) = snap.history.get(i) {
            let v = clean(*v);
            if v > scale {
                scale = v;
            }
        }
        i += 1;
    }
    if scale <= 0.0 {
        scale = clean(snap.peak_bps);
    }
    let total = rows.saturating_mul(8);
    let mut heights: Vec<usize> = Vec::with_capacity(count);
    i = first;
    while i < n {
        let v = match snap.history.get(i) {
            Some(v) => clean(*v),
            None => 0.0,
        };
        let mut h = if scale > 0.0 { to_count(v / scale * total as f64, total) } else { 0 };
        if h == 0 && v > 0.0 {
            h = 1;
        }
        heights.push(h);
        i += 1;
    }
    let mid = rows / 2;
    let mut r = 0;
    while r < rows {
        let mut line = ctx.row();
        let label = if r == 0 {
            short_rate(scale)
        } else if r + 1 == rows {
            String::from("0")
        } else if rows >= 5 && r == mid {
            short_rate(scale * (rows - r) as f64 / rows as f64)
        } else {
            String::new()
        };
        let mut s = String::new();
        let _ = write!(s, "{:>7} ", label);
        line.sgr(DIM);
        line.text(s.as_str());
        line.ch(if label.is_empty() { '\u{2502}' } else { '\u{2524}' });
        line.reset();
        let floor = (rows - 1 - r).saturating_mul(8);
        if count == 0 && r == mid {
            line.styled(DIM, " waiting for samples\u{2026}");
        } else {
            let start = line.col;
            line.fill_to(' ', start.saturating_add(pad));
            line.sgr(ACCENT);
            for h in heights.iter() {
                let fill = (*h).saturating_sub(floor).min(8);
                line.ch(level_char(fill));
            }
            line.reset();
        }
        ctx.emit_row(out, line);
        r += 1;
    }
}

/// Which extra columns the stream table has.
#[derive(Clone, Copy, PartialEq)]
enum Extra {
    Plain,
    TcpTx,
    Udp,
}

fn extra_kind(snap: &Snapshot) -> Extra {
    if is_udp(snap) {
        Extra::Udp
    } else if is_tx(snap) {
        Extra::TcpTx
    } else {
        Extra::Plain
    }
}

/// Width of the share bar: what is left after the fixed columns, at most 30.
fn share_width(inner: usize, extra: Extra) -> usize {
    // "  #" + " " + rate(12) + " " + pct(4) + " " + bytes(10) + " "
    let fixed: usize = 3 + 1 + 12 + 1 + 4 + 1 + 10 + 1;
    let more: usize = match extra {
        Extra::Plain => 0,
        Extra::TcpTx => 8 + 7 + 10,
        Extra::Udp => 11 + 9 + 10,
    };
    let bar = inner.saturating_sub(fixed + more + 1).min(30);
    if bar < 4 { 0 } else { bar }
}

fn stream_header(out: &mut String, ctx: &mut Ctx, extra: Extra, bar: usize) {
    let mut line = ctx.row();
    let mut s = String::new();
    let _ = write!(s, "{:>3} {:>12} ", "#", "rate");
    if bar > 0 {
        s.push_str("share");
        let mut k = 5;
        while k < bar + 1 {
            s.push(' ');
            k += 1;
        }
    }
    let _ = write!(s, "{:>4} {:>10}", "", "bytes");
    match extra {
        Extra::TcpTx => {
            let _ = write!(s, " {:>7} {:>6} {:>9}", "retrans", "cwnd", "rtt");
        }
        Extra::Udp => {
            let _ = write!(s, " {:>10} {:>8} {:>9}", "packets", "lost", "jitter");
        }
        Extra::Plain => {}
    }
    line.styled(DIM, s.as_str());
    ctx.emit_row(out, line);
}

fn stream_row(out: &mut String, ctx: &mut Ctx, s: &StreamView, share: f64, extra: Extra, bar: usize) {
    let mut line = ctx.row();
    let mut t = String::new();
    let _ = write!(t, "{:>3} ", s.id);
    line.styled(if s.done { DIM } else { NORMAL }, t.as_str());
    t.clear();
    let _ = write!(t, "{:>12} ", fmt_rate(s.bps));
    line.text(t.as_str());
    if bar > 0 {
        draw_bar(&mut line, share, bar);
        line.ch(' ');
    }
    t.clear();
    let _ = write!(t, "{:>4} {:>10}", pct_text(share * 100.0), fmt_bytes(s.bytes));
    line.text(t.as_str());
    match extra {
        Extra::TcpTx => {
            t.clear();
            let _ = write!(t, " {:>7}", s.retrans);
            line.styled(retrans_color(s.retrans), t.as_str());
            t.clear();
            let _ = write!(t, " {:>6} {:>9}", s.cwnd, fmt_micros(s.rtt_us));
            line.text(t.as_str());
        }
        Extra::Udp => {
            t.clear();
            let _ = write!(t, " {:>10}", s.packets);
            line.text(t.as_str());
            t.clear();
            let _ = write!(t, " {:>8}", s.lost);
            line.styled(loss_color(loss_pct(s.lost, s.packets)), t.as_str());
            t.clear();
            let _ = write!(t, " {:>9}", fmt_micros(s.jitter_us));
            line.text(t.as_str());
        }
        Extra::Plain => {}
    }
    ctx.emit_row(out, line);
}

/// The stream table: `rows` lines, the last one "N more streams" if they don't all fit.
fn streams(out: &mut String, ctx: &mut Ctx, snap: &Snapshot, rows: usize) {
    ctx.rule(out, "\u{251C}", "streams", "\u{2524}");
    let extra = extra_kind(snap);
    let bar = share_width(ctx.inner(), extra);
    stream_header(out, ctx, extra, bar);
    let mut sum_bps = 0.0;
    let mut sum_bytes: u64 = 0;
    for s in snap.streams.iter() {
        sum_bps += clean(s.bps);
        sum_bytes = sum_bytes.saturating_add(s.bytes);
    }
    let n = snap.streams.len();
    let shown = if rows >= n { n } else { rows.saturating_sub(1) };
    let mut i = 0;
    while i < shown {
        if let Some(s) = snap.streams.get(i) {
            let share = if sum_bps > 0.0 {
                clean(s.bps) / sum_bps
            } else if sum_bytes > 0 {
                s.bytes as f64 / sum_bytes as f64
            } else {
                0.0
            };
            stream_row(out, ctx, s, share, extra, bar);
        }
        i += 1;
    }
    if shown < n {
        let mut line = ctx.row();
        let mut t = String::new();
        let _ = write!(t, "  \u{2026} {} more streams", n - shown);
        line.styled(DIM, t.as_str());
        ctx.emit_row(out, line);
    }
}

fn cpu_field(line: &mut Line, pct: f64) {
    line.label("cpu");
    line.styled(cpu_color(pct), pct_text(pct).as_str());
}

fn totals(out: &mut String, ctx: &mut Ctx, snap: &Snapshot) {
    let mut line = ctx.row();
    line.label("total");
    line.text(fmt_bytes(snap.total_bytes).as_str());
    line.text("   ");
    let mut t = String::new();
    if is_udp(snap) {
        let pct = loss_pct(snap.lost, snap.packets);
        line.label("loss");
        let _ = write!(t, "{:.2}%", pct);
        line.styled(loss_color(pct), t.as_str());
        t.clear();
        let _ = write!(t, " ({}/{})", snap.lost, snap.packets.saturating_add(snap.lost));
        line.styled(DIM, t.as_str());
        line.text("   ");
        if snap.out_of_order > 0 {
            line.label("ooo");
            t.clear();
            let _ = write!(t, "{}", snap.out_of_order);
            line.text(t.as_str());
            line.text("   ");
        }
        line.label("jitter");
        line.text(fmt_micros(snap.jitter_us).as_str());
        line.text("   ");
    } else {
        line.label("retrans");
        let _ = write!(t, "{}", snap.retrans);
        line.styled(retrans_color(snap.retrans), t.as_str());
        line.text("   ");
        if snap.rtt_us > 0 {
            line.label("rtt");
            line.text(fmt_micros(snap.rtt_us).as_str());
            line.text("   ");
        }
        if snap.cwnd > 0 {
            line.label("cwnd");
            t.clear();
            let _ = write!(t, "{}", snap.cwnd);
            line.text(t.as_str());
            line.text("   ");
        }
    }
    cpu_field(&mut line, snap.cpu_pct);
    ctx.emit_row(out, line);
}

fn remote_line(out: &mut String, ctx: &mut Ctx, snap: &Snapshot) {
    let r = match &snap.remote {
        Some(r) => r,
        None => return,
    };
    let mut line = ctx.row();
    line.label("remote");
    line.styled(BOLD, if is_tx(snap) { "RX" } else { "TX" });
    line.text("   ");
    line.text(fmt_bytes(r.bytes).as_str());
    line.text("   ");
    let secs = clean(r.seconds);
    let bps = if secs > 0.0 { r.bytes as f64 * 8.0 / secs } else { 0.0 };
    line.text(fmt_rate(bps).as_str());
    line.text("   ");
    cpu_field(&mut line, r.cpu_pct);
    line.text("   ");
    let mut t = String::new();
    if is_udp(snap) {
        let pct = loss_pct(r.lost, r.packets);
        line.label("loss");
        let _ = write!(t, "{:.2}%", pct);
        line.styled(loss_color(pct), t.as_str());
    } else {
        line.label("retrans");
        let _ = write!(t, "{}", r.retrans);
        line.styled(retrans_color(r.retrans), t.as_str());
    }
    ctx.emit_row(out, line);
}

fn note_line(out: &mut String, ctx: &mut Ctx, snap: &Snapshot) {
    let mut line = ctx.row();
    line.styled(YELLOW, "! ");
    line.sgr(YELLOW);
    line.text_safe(snap.note.as_str());
    line.reset();
    ctx.emit_row(out, line);
}

// ---------------------------------------------------------------- render

/// Builds one complete frame into `frame` (cleared first): cursor home, at most
/// `rows - 1` lines each ending in erase-to-end-of-line, then erase-below.
/// `cols`/`rows` of 0 mean 80×24. With `color` false no SGR codes are emitted.
pub fn render(frame: &mut String, snap: &Snapshot, cols: usize, rows: usize, color: bool) {
    frame.clear();
    frame.push_str("\x1b[H");
    let w = if cols == 0 { 80 } else { cols };
    let h = if rows == 0 { 24 } else { rows };
    let mut ctx = Ctx { w, color, max_lines: h - 1, lines: 0 };
    let p = plan(snap, ctx.inner(), ctx.max_lines);

    title(frame, &mut ctx, snap);
    if p.config {
        config_line(frame, &mut ctx, snap);
    }
    if p.progress {
        progress_line(frame, &mut ctx, snap);
    }
    if p.sep {
        ctx.rule(frame, "\u{251C}", "throughput", "\u{2524}");
    }
    if p.big {
        big_readout(frame, &mut ctx, snap);
    } else {
        small_readout(frame, &mut ctx, snap);
    }
    if p.graph > 0 {
        graph(frame, &mut ctx, snap, p.graph);
    }
    if p.streams > 0 {
        streams(frame, &mut ctx, snap, p.streams);
    }
    ctx.rule(frame, "\u{251C}", "", "\u{2524}");
    totals(frame, &mut ctx, snap);
    if p.remote {
        remote_line(frame, &mut ctx, snap);
    }
    if p.note {
        note_line(frame, &mut ctx, snap);
    }
    ctx.rule(frame, "\u{2570}", "", "\u{256F}");
    frame.push_str("\x1b[J");
}
