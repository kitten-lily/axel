//! The usage pane: what each agent spent, laid out for the room it has.
//!
//! One row per agent. Columns join as the pane widens, most needed first:
//! the last 24 hours, a chart of the last hour, 24-hour estimated cost, how full
//! its context is, then the 24 hours' cache reads. Token figures are the
//! headline (input, cache writes and output); cache reads, which re-read the
//! whole conversation on every call, stand apart, dimmed, as "cached". The chart takes what's left, up to a bar a minute (two
//! to a cell, in braille), on one scale for every agent so their bars
//! compare. Plan rows take priority over their heading, gap and the total.
//! Short panes omit the header and thread section. One row high, or under
//! [`BOX_MIN_WIDTH`] columns, the pane shows the last hour's tokens, today's
//! cost and the fullest plan window when it fits.

use axel_i18n::t;
use axel_store::LimitWindow;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::model::{AgentSpend, LimitRow, PlanRow, UsageData};
use crate::theme;
use crate::util::{ellipsize, format_tokens, pad_end, pad_start, text_width};

/// Below this many rows there's no box: a summary line, then a row per
/// agent (one row is the summary alone).
pub const BOX_MIN_HEIGHT: u16 = 6;
/// …or below this many columns.
pub const BOX_MIN_WIDTH: u16 = 20;
/// Narrowest chart worth drawing.
const SPARK_MIN: usize = 6;
/// Minutes in the chart: at most a bar each, two bars to a cell.
const SPARK_MINUTES: usize = 60;
/// Widest an agent's name gets.
const NAME_MAX: usize = 10;

/// A column after the name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Col {
    Day,
    /// The 24 hours' cache reads.
    Cached,
    DayCost,
    Context,
    Spark,
}

/// The order columns join in as the pane widens.
const BY_NEED: [Col; 5] = [Col::Day, Col::Spark, Col::DayCost, Col::Context, Col::Cached];
/// The order they're shown in.
const SHOWN: [Col; 5] = [Col::Day, Col::Cached, Col::DayCost, Col::Context, Col::Spark];

impl Col {
    fn label(self) -> &'static str {
        match self {
            Col::Day => "24h",
            Col::Cached => t!("cached"),
            Col::DayCost => "~$ 24h",
            Col::Context => "ctx",
            Col::Spark => t!("last hour"),
        }
    }

    /// Its width; the sparkline's is its narrowest.
    fn width(self) -> usize {
        match self {
            Col::Day => 6,
            Col::Cached => 6,
            Col::DayCost => 7,
            Col::Context => 4,
            Col::Spark => SPARK_MIN,
        }
    }
}

/// The columns that fit in `width` after a name of `name` columns, in the
/// order shown, and the chart's width (0 when there's none): what's left,
/// up to a bar a minute. The cache reads (`cached`: someone read from the
/// cache) take only room the chart, at its widest, leaves over.
fn columns(width: usize, name: usize, cached: bool) -> (Vec<Col>, usize) {
    let mut used = name;
    let mut chosen = Vec::new();
    for c in BY_NEED {
        if c == Col::Cached {
            let chart_room = if chosen.contains(&Col::Spark) { SPARK_MINUTES / 2 - SPARK_MIN } else { 0 };
            if !cached || used + chart_room + 1 + c.width() > width {
                continue;
            }
        }
        if used + 1 + c.width() <= width {
            used += 1 + c.width();
            chosen.push(c);
        }
    }
    let spark = if chosen.contains(&Col::Spark) {
        (width - used + SPARK_MIN).min(SPARK_MINUTES / 2)
    } else {
        0
    };
    (SHOWN.into_iter().filter(|c| chosen.contains(c)).collect(), spark)
}

pub fn render(frame: &mut Frame, data: &UsageData, area: Rect) {
    if area.height == 1 || area.width < BOX_MIN_WIDTH {
        frame.render_widget(Paragraph::new(summary(data, area.width)), area);
        return;
    }
    // Short (beside the composer): no box, the labelled table, then the
    // plan limits with rows to spare.
    if area.height < BOX_MIN_HEIGHT {
        frame.render_widget(Paragraph::new(lines(data, area.width as usize, area.height as usize, true)), area);
        return;
    }
    // No box of its own: the Rex pane is the frame. A header line, "Axel"
    // at the left and 24-hour estimated cost at the right, then the table, one column in.
    let inner = Rect { x: area.x + 1, y: area.y, width: area.width.saturating_sub(2), height: area.height };
    let today = format!("{} 24h", cost(data.last_day.cost_usd));
    let mut header = vec![Span::styled("Axel", theme::accent_bold())];
    let room = usize::from(inner.width);
    if room >= "Axel".len() + text_width(&today) + 2 {
        header.push(Span::raw(" ".repeat(room - "Axel".len() - text_width(&today))));
        header.push(Span::styled(today, theme::dim()));
    }
    frame.render_widget(Paragraph::new(Line::from(header)), Rect { height: 1, ..inner });
    let body = Rect { y: inner.y + 1, height: inner.height.saturating_sub(1), ..inner };
    frame.render_widget(Paragraph::new(lines(data, body.width as usize, body.height as usize, false)), body);
}

/// One line: the last hour's tokens, 24-hour estimated cost and, when it fits, the
/// fullest plan window.
fn summary(data: &UsageData, width: u16) -> Line<'static> {
    {
        let mut spans = vec![
            Span::styled(format_tokens(data.last_hour.tokens()), theme::bold()),
            Span::styled(if width < 19 { " · " } else { " 1h · " }, theme::dim()),
            Span::styled(cost(data.last_day.cost_usd), theme::bold()),
            Span::styled(" 24h", theme::dim()),
        ];
        let remaining = usize::from(width).saturating_sub(Line::from(spans.clone()).width() + 3);
        if let Some(fullest) = fullest_limit(&data.limits, remaining, data.limits.len() > 1) {
            spans.push(Span::styled(" · ", theme::dim()));
            spans.extend(fullest);
        }
        if data.last_hour.cache_read() > 0 {
            let cached = format!(" · {}", t!("{n} cached", n = format_tokens(data.last_hour.cache_read())));
            if Line::from(spans.clone()).width() + text_width(&cached) <= usize::from(width) {
                spans.push(Span::styled(cached, theme::dim()));
            }
        }
        Line::from(spans)
    }
}

/// The pane's lines for an inside of `width` × `rows`. `tight` (beside the
/// composer): spare space after the labels can hold the limits when
/// there are no rows below the agents. No thread section.
fn lines(data: &UsageData, width: usize, rows: usize, tight: bool) -> Vec<Line<'static>> {
    if data.agents.is_empty() {
        return no_agents_lines(data, width, rows);
    }
    // Harnesses name rows only when the plan limits get rows of their own.
    let harnesses = data.limits.iter().filter(|_| !tight).map(|p| text_width(&p.harness));
    let longest = data.agents.iter().map(|a| text_width(&a.name)).chain(harnesses).max().unwrap_or(0);
    let name_w = longest.clamp(3, NAME_MAX).min(width.saturating_sub(7).max(3));
    let cached = data.agents.iter().any(|a| a.last_day.cache_read() > 0);
    let (cols, spark_w) = columns(width, name_w, cached);
    let n = data.agents.len();
    let mut out = Vec::new();
    // Labels when there's a row to spare for them.
    let labels = rows > n && !cols.is_empty();
    if labels {
        out.push(label_line(data, &cols, name_w, spark_w, width, tight && rows == n + 1));
    }
    // One scale for every agent's chart.
    let spark_max = data.agents.iter().map(|a| super::chart::peak(&hour(&a.spark), spark_w)).max().unwrap_or(0);
    let room = rows - usize::from(labels);
    // Agents first; one that doesn't fit is counted on the last row.
    let shown = if n > room { room.saturating_sub(1) } else { n };
    for a in &data.agents[..shown] {
        out.push(agent_line(a, &cols, name_w, spark_w, spark_max));
    }
    if shown < n {
        out.push(Line::styled(t!("+{n} more", n = n - shown), theme::dim()));
        return out;
    }
    let mut left = room - shown;
    left -= plans(&mut out, &data.limits, width, left, name_w);
    if !tight && n > 1 && left > 0 {
        out.push(all_line(data, &cols, name_w));
        left -= 1;
    }
    // The threads that spent in 24 hours: a gap, a label, at least one.
    if !tight && !data.threads.is_empty() && left >= 3 {
        thread_lines(&mut out, data, width, left);
    }
    out
}

/// Nobody has spent yet: say so, then the plan limits if there's room.
fn no_agents_lines(data: &UsageData, width: usize, rows: usize) -> Vec<Line<'static>> {
    let mut out = vec![Line::styled(t!("no tokens spent yet"), theme::dim())];
    let name_w = data.limits.iter().map(|p| text_width(&p.harness)).max().unwrap_or(0).min(NAME_MAX);
    plans(&mut out, &data.limits, width, rows.saturating_sub(1), name_w);
    out
}

/// The column labels; beside the composer (`tight`) the plan limits ride
/// on the label row, right of the labels, when they fit.
fn label_line(data: &UsageData, cols: &[Col], name_w: usize, spark_w: usize, width: usize, fold: bool) -> Line<'static> {
    let mut spans = vec![Span::raw(" ".repeat(name_w))];
    for &c in cols {
        let w = if c == Col::Spark { spark_w } else { c.width() };
        let text = match c {
            Col::Spark if w < text_width(c.label()) => format!(" {}", pad_end("1h", w)),
            Col::Spark => format!(" {}", pad_end(c.label(), w)),
            _ => format!(" {}", pad_start(c.label(), w)),
        };
        spans.push(Span::styled(text, theme::dim()));
    }
    if fold {
        let used = Line::from(spans.clone()).width();
        if let Some(limits) = folded_limits(&data.limits, width.saturating_sub(used + 2), data.limits.len() > 1) {
            let gap = width - used - Line::from(limits.clone()).width();
            spans.push(Span::raw(" ".repeat(gap)));
            spans.extend(limits);
        }
    }
    Line::from(spans)
}

/// Every agent together, dimmed, without a chart.
fn all_line(data: &UsageData, cols: &[Col], name_w: usize) -> Line<'static> {
    let all = AgentSpend {
        name: t!("all").into(),
        last_hour: data.last_hour.clone(),
        last_day: data.last_day.clone(),
        total: data.total.clone(),
        ..Default::default()
    };
    let mut line = agent_line(&all, cols, name_w, 0, 0);
    line.spans.iter_mut().for_each(|s| s.style = s.style.add_modifier(Modifier::DIM));
    line
}

/// The threads that spent in 24 hours: a gap, a label, as many as fit in `left` rows.
fn thread_lines(out: &mut Vec<Line<'static>>, data: &UsageData, width: usize, left: usize) {
    assert!(left >= 3, "the caller leaves room for a gap, a label and a thread");
    out.push(Line::raw(""));
    let left = left - 2;
    let money = width >= 24;
    let cached = width >= 32 && data.threads.iter().any(|t| t.last_day.cache_read() > 0);
    let title_w = width.saturating_sub(7 + if money { 8 } else { 0 } + if cached { 7 } else { 0 }).max(4);
    // With the cache reads beside the tokens, the label names their column.
    let label = if cached { format!("{} {}", pad_end(t!("threads · 24h"), title_w + 7), pad_start(t!("cached"), 6)) } else { t!("threads · 24h").to_string() };
    out.push(Line::styled(label, theme::dim()));
    let fits = data.threads.len().min(left);
    for t in &data.threads[..fits] {
        let mut spans = vec![
            Span::raw(pad_end(&ellipsize(&t.title, title_w), title_w)),
            Span::styled(format!(" {:>6}", format_tokens(t.last_day.tokens())), theme::bold()),
        ];
        if cached {
            spans.push(Span::styled(format!(" {:>6}", format_tokens(t.last_day.cache_read())), theme::dim()));
        }
        if money {
            spans.push(Span::styled(format!(" {:>7}", cost(t.last_day.cost_usd)), theme::dim()));
        }
        out.push(Line::from(spans));
    }
}

/// Give each plan a row before adding the heading or the gap above it.
fn plans(out: &mut Vec<Line<'static>>, plans: &[PlanRow], width: usize, left: usize, name_w: usize) -> usize {
    if plans.is_empty() || left == 0 {
        return 0;
    }
    let start = out.len();
    if left >= plans.len() {
        let spare = left - plans.len();
        if spare >= 2 {
            out.push(Line::raw(""));
        }
        if spare >= 1 {
            out.push(Line::styled(t!("plan limits"), theme::dim()));
        }
        let longest = plans.iter().map(|p| text_width(&p.harness)).max().unwrap_or(0);
        let name_w = longest.max(name_w).min(width.saturating_sub(9));
        if let Some(lines) = aligned_plan_lines(plans, width, name_w) {
            out.extend(lines);
        } else {
            out.extend(plans.iter().map(|p| plan_line(p, width, name_w)));
        }
    } else if left == 1 {
        out.extend(limits_strip(plans, width));
    } else {
        let mut remaining = plans;
        for row in 0..left {
            if remaining.is_empty() {
                break;
            }
            if row == left - 1 {
                out.extend(limits_strip(remaining, width));
                break;
            }
            let mut shown = 0;
            let mut line = None;
            for count in 1..=remaining.len() {
                let Some(spans) = fitting_fold(&remaining[..count], width, true) else {
                    break;
                };
                shown = count;
                line = Some(Line::from(spans));
            }
            out.push(line.unwrap_or_else(|| plan_line(&remaining[0], width, name_w)));
            remaining = &remaining[shown.max(1)..];
        }
    }
    out.len() - start
}

/// Every plan window on one centered line: each with as much detail as the
/// width allows, with each plan named. Fall back to the fullest window.
fn limits_strip(plans: &[PlanRow], width: usize) -> Option<Line<'static>> {
    if plans.is_empty() {
        return None;
    }
    let centered = |mut spans: Vec<Span<'static>>| -> Option<Line<'static>> {
        // The window spans start with two spaces of their own.
        if let Some(first) = spans.first_mut()
            && let Some(rest) = first.content.strip_prefix("  ")
        {
            first.content = rest.to_string().into();
        }
        let w = Line::from(spans.clone()).width();
        if w > width {
            return None;
        }
        spans.insert(0, Span::raw(" ".repeat((width - w) / 2)));
        Some(Line::from(spans))
    };
    for detail in [Detail::Bar, Detail::Reset] {
        let mut spans: Vec<Span<'static>> = Vec::new();
        for (i, p) in plans.iter().enumerate() {
            if i > 0 {
                spans.push(Span::styled("  ·", theme::dim()));
            }
            spans.push(Span::styled(format!("  {}", p.harness), theme::dim()));
            for w in &p.windows {
                spans.extend(window_spans(w, detail));
            }
        }
        if let Some(line) = centered(spans) {
            return Some(line);
        }
    }
    centered(folded_limits(plans, width, true)?)
}

fn folded_limits(plans: &[PlanRow], width: usize, named: bool) -> Option<Vec<Span<'static>>> {
    fitting_fold(plans, width, named).or_else(|| fullest_limit(plans, width, named))
}

/// Fit every window in the group. The packer uses this without a fallback.
fn fitting_fold(plans: &[PlanRow], width: usize, named: bool) -> Option<Vec<Span<'static>>> {
    let mut all = Vec::new();
    for p in plans {
        if !all.is_empty() {
            all.push(Span::styled(" · ", theme::dim()));
        }
        if named {
            all.push(Span::styled(format!("{} ", p.harness), theme::dim()));
        }
        for (i, w) in p.windows.iter().enumerate() {
            if i > 0 {
                all.push(Span::raw("  "));
            }
            all.extend(compact_window(w, w.used_pct.is_some_and(|pct| pct >= 100.0)));
        }
    }
    (!all.is_empty() && Line::from(all.clone()).width() <= width).then_some(all)
}

fn fullest_limit(plans: &[PlanRow], width: usize, named: bool) -> Option<Vec<Span<'static>>> {
    let (plan, window, _) = plans.iter()
        .flat_map(|p| p.windows.iter().filter_map(move |w| Some((p, w, w.used_pct?))))
        .max_by(|a, b| a.2.total_cmp(&b.2))?;
    for reset in [true, false] {
        let mut spans = Vec::new();
        if named {
            spans.push(Span::styled(format!("{} ", plan.harness), theme::dim()));
        }
        spans.extend(compact_window(window, reset));
        if Line::from(spans.clone()).width() <= width {
            return Some(spans);
        }
    }
    None
}

fn compact_window(w: &LimitRow, reset: bool) -> Vec<Span<'static>> {
    let Some(pct) = w.used_pct else {
        return vec![Span::styled(format!("{} {}", w.window.short(), t!("new")), theme::dim())];
    };
    let mut spans = vec![Span::styled(format!("{} ", w.window.short()), theme::dim()), Span::styled(format!("{pct:.0}%"), pct_style(pct))];
    if reset && let Some(s) = w.resets_in {
        spans.push(Span::styled(format!(" ↻{}", until(s)), theme::dim()));
    }
    spans
}

/// Use the same detail and window positions for every plan in the block.
fn aligned_plan_lines(plans: &[PlanRow], width: usize, name_w: usize) -> Option<Vec<Line<'static>>> {
    let columns = [LimitWindow::FiveHour, LimitWindow::Week, LimitWindow::Month];
    for detail in [Detail::Bar, Detail::Reset, Detail::Share] {
        let rows: Vec<_> = plans.iter().map(|plan| {
            columns.map(|column| plan.windows.iter().find(|w| w.window == column)
                .map(|w| Line::from(window_spans(w, detail))))
        }).collect();
        let widths: [usize; 3] = std::array::from_fn(|i| {
            rows.iter().filter_map(|row| row[i].as_ref()).map(Line::width).max()
                .map_or(0, |used| {
                    // Allow for a full reading even if the whole column is new.
                    let reading = 4 + if detail == Detail::Bar { BAR_CELLS + 1 } else { 0 };
                    used.max(3 + text_width(columns[i].short()) + reading)
                })
        });
        let lines: Vec<_> = plans.iter().zip(rows).map(|(plan, row)| {
            let mut spans = vec![plan_name(plan, name_w)];
            let end = row.iter().rposition(Option::is_some).map_or(0, |i| i + 1);
            for (i, cell) in row.into_iter().take(end).enumerate() {
                let used = cell.as_ref().map_or(0, Line::width);
                spans.extend(cell.into_iter().flat_map(|line| line.spans));
                if i + 1 < end && used < widths[i] {
                    spans.push(Span::raw(" ".repeat(widths[i] - used)));
                }
            }
            Line::from(spans)
        }).collect();
        if lines.iter().all(|line| line.width() <= width) {
            return Some(lines);
        }
    }
    None
}

fn plan_name(p: &PlanRow, name_w: usize) -> Span<'static> {
    Span::styled(pad_end(&ellipsize(&p.harness, name_w), name_w), theme::dim())
}

/// One harness's windows, as much of each as fits: a bar, the share used
/// and the time to the reset, then without the bar, then the share alone.
fn plan_line(p: &PlanRow, width: usize, name_w: usize) -> Line<'static> {
    let name = plan_name(p, name_w);
    for detail in [Detail::Bar, Detail::Reset, Detail::Share] {
        let mut spans = vec![name.clone()];
        for w in &p.windows {
            spans.extend(window_spans(w, detail));
        }
        let line = Line::from(spans);
        if line.width() <= width && text_width(&p.harness) <= name_w {
            return line;
        }
    }
    if let Some(spans) = folded_limits(std::slice::from_ref(p), width, true) {
        return Line::from(spans);
    }
    let mut spans = vec![name];
    for w in &p.windows {
        spans.extend(window_spans(w, Detail::Share));
    }
    Line::from(spans)
}

/// How much of a plan window to show.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Detail {
    Bar,
    Reset,
    Share,
}

const BAR_CELLS: usize = 5;

fn window_spans(w: &LimitRow, detail: Detail) -> Vec<Span<'static>> {
    let mut spans = vec![Span::styled(format!("  {} ", w.window.short()), theme::dim())];
    let Some(pct) = w.used_pct else {
        // Started over since it was reported: unknown until the next report.
        spans.push(Span::styled(format!(" {}", t!("new")), theme::dim()));
        return spans;
    };
    if detail == Detail::Bar {
        let full = ((pct / 100.0 * BAR_CELLS as f64).round() as usize).min(BAR_CELLS);
        spans.push(Span::styled("▰".repeat(full), pct_style(pct)));
        spans.push(Span::styled(format!("{} ", "▱".repeat(BAR_CELLS - full)), theme::dim()));
    }
    spans.push(Span::styled(format!("{:>3.0}%", pct), pct_style(pct)));
    // A window used up stops every agent on that plan: when it comes back is
    // the one thing worth knowing, so it stays even when nothing else fits.
    if (detail != Detail::Share || pct >= 100.0)
        && let Some(s) = w.resets_in
    {
        spans.push(Span::styled(format!(" ↻{:<3}", until(s)), theme::dim()));
    }
    spans
}

/// Closer to the limit, louder.
fn pct_style(pct: f64) -> Style {
    if pct >= 80.0 {
        theme::danger()
    } else if pct >= 60.0 {
        theme::accent()
    } else {
        Style::default()
    }
}

/// `secs` as its largest unit: `45m`, `3h`, `5d`.
fn until(secs: i64) -> String {
    match secs {
        s if s < 3600 => format!("{}m", (s / 60).max(1)),
        s if s < 86_400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86_400),
    }
}

fn agent_line(a: &AgentSpend, cols: &[Col], name_w: usize, spark_w: usize, spark_max: i64) -> Line<'static> {
    let mut spans = vec![Span::styled(pad_end(&ellipsize(&a.name.to_uppercase(), name_w), name_w), Style::default().fg(theme::agent_color(a.color)))];
    for &c in cols {
        if c == Col::Spark {
            spans.push(Span::raw(" "));
            spans.extend(super::chart::activity(&hour(&a.spark), spark_w, spark_max, Style::default().fg(theme::agent_color(a.color))));
            continue;
        }
        spans.push(match c {
            Col::Day => tokens(a.last_day.tokens(), true),
            Col::Cached => Span::styled(format!(" {:>6}", if a.last_day.cache_read() == 0 { "·".to_string() } else { format_tokens(a.last_day.cache_read()) }), theme::dim()),
            Col::DayCost => Span::styled(format!(" {:>7}", cost(a.last_day.cost_usd)), theme::dim()),
            Col::Context => match a.context {
                Some((used, size)) if size > 0 => {
                    let pct = (used * 100 / size).clamp(0, 100);
                    let style = if pct >= 80 {
                        theme::danger()
                    } else if pct >= 60 {
                        theme::accent()
                    } else {
                        theme::dim()
                    };
                    Span::styled(format!(" {:>4}", format!("{pct}%")), style)
                }
                _ => Span::raw(" ".repeat(5)),
            },
            Col::Spark => unreachable!("drawn above"),
        });
    }
    Line::from(spans)
}

fn tokens(n: i64, bold: bool) -> Span<'static> {
    let text = format!(" {:>6}", if n == 0 { "·".to_string() } else { format_tokens(n) });
    Span::styled(text, if bold && n > 0 { theme::bold() } else if n == 0 { theme::dim() } else { Style::default() })
}

/// Dollars, to the cent below $100.
fn cost(usd: f64) -> String {
    if usd < 100.0 { format!("~${usd:.2}") } else { format!("~${:.0}", usd) }
}

/// The last hour, a minute a sample: a short series is quiet minutes before.
fn hour(series: &[i64]) -> Vec<i64> {
    let mut h = vec![0; SPARK_MINUTES.saturating_sub(series.len())];
    h.extend(series.iter().rev().take(SPARK_MINUTES).rev());
    h
}

#[cfg(test)]
mod tests {
    use super::*;
    use axel_store::UsageTotals;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn totals(tokens: i64, cost_usd: f64) -> UsageTotals {
        UsageTotals { input_tokens: tokens, cost_usd, turns: 1, ..Default::default() }
    }

    fn data() -> UsageData {
        let mut spark = vec![0; 60];
        spark[59] = 900;
        spark[30] = 300;
        let terra = AgentSpend { name: "terra".into(), last_hour: totals(12_400, 0.4), last_day: totals(310_000, 4.2), total: totals(2_300_000, 31.0), spark, context: Some((150_000, 200_000)), ..Default::default() };
        let opus = AgentSpend { name: "opus".into(), last_hour: totals(0, 0.0), last_day: totals(88_000, 1.1), total: totals(400_000, 6.0), spark: vec![0; 60], ..Default::default() };
        UsageData {
            last_hour: totals(12_400, 0.4),
            last_day: totals(398_000, 5.3),
            total: totals(2_700_000, 37.0),
            agents: vec![terra, opus],
            threads: vec![
                crate::model::ThreadSpend { title: "webhook retries".into(), last_day: totals(300_000, 4.0), total: totals(300_000, 4.0) },
                crate::model::ThreadSpend { title: "review".into(), last_day: totals(98_000, 1.3), total: totals(98_000, 1.3) },
            ],
            limits: vec![],
        }
    }

    fn screen(w: u16, h: u16, d: &UsageData) -> Vec<String> {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| render(f, d, f.area())).unwrap();
        let buf = term.backend().buffer();
        (0..h).map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>().trim_end().to_string()).collect()
    }

    #[test]
    fn a_sliver_of_a_pane_is_one_line() {
        assert_eq!(screen(30, 1, &data()), vec!["12k 1h · ~$5.30 24h"]);
        assert_eq!(screen(18, 6, &data())[0], "12k · ~$5.30 24h", "too narrow for the box too");
    }

    #[test]
    fn a_small_pane_shows_each_agents_day_and_hour() {
        let s = screen(24, 6, &data());
        assert_eq!(s[0], " Axel        ~$5.30 24h", "no box: a header line, 24-hour estimated cost at its right");
        assert_eq!(s[1], "          24h last hour");
        assert_eq!(s[2], " TERRA   310k     ⣠   ⣸", "two more columns than the box left, so a wider chart");
        assert_eq!(s[3], " OPUS     88k", "a quiet hour stays blank");
        assert_eq!(screen(20, 6, &data())[0], " Axel    ~$5.30 24h", "too narrow for the cost: the header waits for room");
    }

    #[test]
    fn a_wider_pane_adds_cost_and_context() {
        let s = screen(90, 8, &data());
        assert!(s[0].contains("~$5.30 24h"), "{s:?}");
        assert!(s[1].contains("24h") && s[1].contains("~$ 24h") && s[1].contains("ctx") && s[1].contains("last hour") && !s[1].contains(" all"), "labels: {s:?}");
        assert!(s[2].contains("TERRA") && s[2].contains("310k") && s[2].contains("~$4.20") && s[2].contains("75%"), "{s:?}");
        assert!(s[4].contains("ALL") && s[4].contains("398k"), "everyone together: {s:?}");
    }

    #[test]
    fn the_chart_starts_under_its_label() {
        let s = screen(90, 6, &data());
        let at = s[1].find("last hour").expect("label");
        assert_eq!(s[2][at..].chars().next(), Some(' '), "{s:?}");
        assert!(s[2].trim_end_matches(['│', ' ']).ends_with('⣸'), "the newest minute at the chart's right: {s:?}");
    }

    #[test]
    fn a_tall_pane_lists_todays_threads() {
        let s = screen(40, 10, &data());
        let at = s.iter().position(|l| l.contains("threads · 24h")).expect("threads section");
        assert!(s[at + 1].contains("webhook retries") && s[at + 1].contains("300k"), "{s:?}");
        assert!(s[at + 2].contains("review"), "{s:?}");
    }

    #[test]
    fn agents_that_dont_fit_are_counted() {
        let mut d = data();
        for i in 0..5 {
            d.agents.push(AgentSpend { name: format!("a{i}"), ..Default::default() });
        }
        let s = screen(30, 6, &d);
        assert_eq!(s[5], " +3 more", "{s:?}");
    }

    #[test]
    fn plan_rows_take_priority_over_heading_gap_and_total() {
        let d = with_limits(data());
        let s = screen(45, 6, &d);
        assert!(s[4].contains("claude") && s[4].contains("5h  84% ↻2h") && s[4].contains("wk   9% ↻5d"), "{s:?}");
        assert!(s[5].contains("codex"), "{s:?}");
        let s = screen(60, 7, &d);
        assert!(s[4].contains("plan limits") && s[5].contains("claude") && s[6].contains("codex"), "{s:?}");
        let s = screen(60, 8, &d);
        assert!(s[4].is_empty() && s[5].contains("plan limits") && s[7].contains("codex"), "{s:?}");
        let s = screen(60, 9, &d);
        assert!(s[7].contains("codex") && s[8].trim_start().starts_with("ALL"), "{s:?}");
    }

    #[test]
    fn nothing_spent_says_so() {
        assert!(screen(30, 6, &UsageData::default())[1].contains("no tokens spent yet"));
    }

    #[test]
    fn beside_the_composer_its_a_labelled_table() {
        // 300px or so wide, as tall as the composer: no box, no summary line.
        let s = screen(36, 4, &with_limits(data()));
        assert_eq!(s[0], "         24h  ~$ 24h  ctx last hour", "every number has a label");
        assert_eq!(s[1], "TERRA   310k  ~$4.20  75%      ⣄   ⣸");
        assert!(s[2].starts_with("OPUS"), "{s:?}");
        assert_eq!(s[3].trim_start(), "claude 5h 84%  wk 9% · codex 5h new", "the plan limits on one line: {s:?}");
        let s = screen(150, 3, &with_limits(data()));
        assert!(s[0].ends_with("claude 5h 84%  wk 9% · codex 5h new"), "on the label row when it fits: {s:?}");
    }

    fn with_limits(mut d: UsageData) -> UsageData {
        use axel_store::LimitWindow;
        d.limits = vec![
            PlanRow { harness: "claude".into(), windows: vec![
                LimitRow { window: LimitWindow::FiveHour, used_pct: Some(84.0), resets_in: Some(2 * 3600 + 60) },
                LimitRow { window: LimitWindow::Week, used_pct: Some(9.0), resets_in: Some(5 * 86_400) },
            ] },
            PlanRow { harness: "codex".into(), windows: vec![LimitRow { window: LimitWindow::FiveHour, used_pct: None, resets_in: None }] },
        ];
        d
    }

    #[test]
    fn plan_limits_show_as_much_as_the_width_allows() {
        let d = with_limits(data());
        let wide = screen(60, 12, &d);
        let at = wide.iter().position(|l| l.contains("plan limits")).expect("limits section");
        assert!(wide[at + 1].contains("claude") && wide[at + 1].contains("5h ▰▰▰▰▱  84% ↻2h") && wide[at + 1].contains("wk ▱▱▱▱▱   9% ↻5d"), "{wide:?}");
        assert!(wide[at + 2].contains("codex") && wide[at + 2].contains("5h  new"), "a window that started over: {wide:?}");
        let mid = screen(40, 12, &d);
        let at = mid.iter().position(|l| l.contains("plan limits")).unwrap();
        assert!(mid[at + 1].contains("5h  84% ↻2h") && !mid[at + 1].contains('▰'), "no room for bars: {mid:?}");
        let narrow = screen(26, 12, &d);
        let at = narrow.iter().position(|l| l.contains("plan limits")).unwrap();
        assert!(narrow[at + 1].contains("5h  84%") && !narrow[at + 1].contains('↻'), "{narrow:?}");
        // Used up: the reset time stays however narrow the pane.
        let mut gone = d.clone();
        gone.limits[0].windows[0].used_pct = Some(100.0);
        let narrow = screen(26, 12, &gone);
        let at = narrow.iter().position(|l| l.contains("plan limits")).unwrap();
        assert!(narrow[at + 1].contains("5h 100% ↻2h"), "{narrow:?}");
    }

    fn with_accounts(d: UsageData) -> UsageData {
        let mut d = with_limits(d);
        d.limits[0].harness = "claude · adora".into();
        let mut catra = d.limits[0].clone();
        catra.harness = "claude · catra".into();
        catra.windows[1].used_pct = Some(100.0);
        d.limits.push(catra);
        d.limits[1].windows.push(LimitRow {
            window: axel_store::LimitWindow::Week,
            used_pct: Some(6.0),
            resets_in: None,
        });
        d
    }

    #[test]
    fn three_plans_get_three_rows_without_a_heading() {
        let mut d = with_accounts(data());
        let rows = lines(&d, 80, 6, false);
        assert_eq!(rows.len(), 6);
        for (row, label) in rows[3..].iter().zip(["claude · adora", "codex", "claude · catra"]) {
            let row = row.to_string();
            assert!(row.contains(label) && row.contains("5h") && row.contains("wk"), "{row}");
        }
        d.agents.clear();
        let s = screen(38, 4, &d);
        assert!(s[0].contains("no tokens spent yet") && s[1].contains("claude · adora"), "{s:?}");
        assert!(s[2].contains("codex") && s[3].contains("claude · catra"), "{s:?}");
        assert!(s[3].contains("100% ↻5d"), "{s:?}");
    }

    #[test]
    fn long_account_labels_keep_bars_and_align_with_other_plans() {
        let mut d = with_accounts(data());
        d.limits[2].harness = "claude · entrapta".into();
        let s = screen(100, 12, &d);
        let at = s.iter().position(|row| row.contains("plan limits")).unwrap();
        let plans = &s[at + 1..at + 4];
        assert!(plans[2].contains("claude · entrapta  5h ▰▰▰▰▱  84% ↻2h"), "{plans:?}");
        let window_column = |row: &str| text_width(row.split_once("5h").unwrap().0);
        assert!(plans.iter().all(|row| window_column(row) == window_column(&plans[2])), "{plans:?}");
    }

    #[test]
    fn weekly_limits_align_after_new_and_resetless_windows() {
        let mut d = with_accounts(data());
        d.limits[2].windows[0].resets_in = None;
        d.limits[2].windows[1].used_pct = Some(80.0);
        for width in [65, 48, 34] {
            let s = screen(width, 12, &d);
            let at = s.iter().position(|row| row.contains("plan limits")).unwrap();
            let plans = &s[at + 1..at + 4];
            let weekly_column = |row: &str| text_width(row.split_once("wk").unwrap().0);
            for row in plans {
                assert_eq!(weekly_column(row), weekly_column(&plans[0]), "{plans:?}");
            }
        }
    }

    #[test]
    fn compact_limits_keep_the_fullest_accounts_name_and_reset() {
        let d = with_accounts(data());
        let single = screen(31, 4, &d);
        assert!(single[3].contains("claude · catra wk 100% ↻5d"), "{single:?}");
        let packed = screen(42, 6, &d);
        assert!(packed[4].contains("claude · adora") && packed[5].contains("claude · catra"), "{packed:?}");
        assert!(packed[5].contains("100% ↻5d"), "{packed:?}");
        let packed = screen(65, 6, &d);
        assert!(packed[4].contains("claude · adora") && packed[4].contains("codex"), "{packed:?}");
        assert!(packed[5].contains("claude · catra"), "{packed:?}");
        let summary = screen(48, 1, &d);
        assert!(summary[0].contains("claude · catra wk 100% ↻5d"), "{summary:?}");
        let summary = screen(44, 1, &d);
        assert!(summary[0].ends_with("claude · catra wk 100%"), "{summary:?}");
        let s = screen(87, 3, &d);
        assert!(s[0].ends_with("claude · catra wk 100% ↻5d"), "{s:?}");
    }

    #[test]
    fn a_single_plan_keeps_its_windows_and_summary() {
        let mut d = with_limits(data());
        d.limits.truncate(1);
        let s = screen(45, 6, &d);
        assert!(s[5].contains("claude") && s[5].contains("84%") && s[5].contains("9%"), "{s:?}");
        assert_eq!(screen(29, 1, &d), vec!["12k 1h · ~$5.30 24h · 5h 84%"]);
    }

    #[test]
    fn antigravitys_buckets_are_named_in_full_beside_claude_and_codex() {
        use axel_store::LimitWindow;
        let mut d = with_limits(data());
        let gemini = PlanRow { harness: "agy gemini".into(), windows: vec![LimitRow { window: LimitWindow::Week, used_pct: Some(100.0), resets_in: Some(86_400) }] };
        let others = PlanRow { harness: "agy claude/gpt".into(), windows: vec![
            LimitRow { window: LimitWindow::FiveHour, used_pct: Some(1.0), resets_in: Some(3 * 3600) },
            LimitRow { window: LimitWindow::Week, used_pct: Some(1.0), resets_in: Some(7 * 86_400) },
        ] };
        d.limits.splice(0..0, [others, gemini]);
        let s = screen(70, 16, &d);
        let row = |l: &str| l.trim_start_matches(['│', ' ']).to_string();
        let at = s.iter().position(|l| l.contains("plan limits")).expect("limits section");
        assert!(row(&s[at + 1]).starts_with("agy claude/gpt  5h"), "{s:?}");
        let (first, second) = (&s[at + 1], &s[at + 2]);
        assert!(row(second).starts_with("agy gemini") && second.contains("wk ▰▰▰▰▰ 100%"), "{s:?}");
        let weekly_column = |row: &str| text_width(row.split_once("wk").unwrap().0);
        assert_eq!(weekly_column(first), weekly_column(second), "{s:?}");
        assert!(row(&s[at + 3]).starts_with("claude          5h ▰▰▰▰▱  84%"), "{s:?}");
        assert!(row(&s[at + 4]).starts_with("codex           5h  new"), "{s:?}");
        assert!(s.iter().any(|l| row(l).starts_with("TERRA        310k")), "the agents' names keep their own width: {s:?}");
        // Folded onto one line, each is named too.
        let s = screen(150, 3, &d);
        assert!(s[0].contains("agy claude/gpt 5h 1%  wk 1% · agy gemini wk 100% ↻1d · claude 5h 84%"), "{s:?}");
    }

    #[test]
    fn cache_reads_stand_apart_from_the_tokens() {
        let mut d = data();
        let reads = |t: &mut UsageTotals, n: i64| t.cache_read_tokens = n;
        reads(&mut d.last_hour, 4_000_000);
        reads(&mut d.agents[0].last_day, 4_000_000);
        reads(&mut d.threads[0].last_day, 3_000_000);
        // Only read from the cache: no headline, but still a row.
        d.agents.push(AgentSpend { name: "fable".into(), last_day: UsageTotals { cache_read_tokens: 900_000, turns: 1, ..Default::default() }, spark: vec![0; 60], ..Default::default() });
        assert_eq!(screen(40, 1, &d), vec!["12k 1h · ~$5.30 24h · 4.0M cached"], "the headline leaves them out");
        let s = screen(90, 16, &d);
        let row = |l: &str| l.trim_start_matches(['│', ' ']).to_string();
        assert!(s.iter().any(|l| l.contains("24h cached")), "{s:?}");
        assert!(s.iter().any(|l| row(l).starts_with("TERRA   310k   4.0M")), "{s:?}");
        assert!(s.iter().any(|l| row(l).starts_with("FABLE      ·   900k")), "{s:?}");
        assert!(s.iter().any(|l| l.contains("threads · 24h") && l.contains("cached")), "{s:?}");
        assert!(s.iter().any(|l| l.contains("webhook retries") && l.contains("300k") && l.contains("3.0M")), "{s:?}");
    }

    #[test]
    fn one_line_names_the_fullest_window() {
        assert_eq!(screen(40, 1, &with_limits(data())), vec!["12k 1h · ~$5.30 24h · claude 5h 84% ↻2h"]);
        assert_eq!(screen(22, 1, &with_limits(data())), vec!["12k 1h · ~$5.30 24h"], "when it fits");
    }

    #[test]
    fn limits_show_before_anything_is_spent() {
        let s = screen(50, 8, &with_limits(UsageData::default()));
        assert!(s[1].contains("no tokens spent yet") && s.iter().any(|l| l.contains("84%")), "{s:?}");
    }

    #[test]
    fn the_chart_takes_whats_left_up_to_a_bar_a_minute() {
        assert_eq!(columns(200, 6, false).1, 30, "a bar a minute, two to a cell, no wider");
        assert_eq!(columns(48, 5, false).1, 22, "otherwise all that's left");
        assert_eq!(columns(48, 5, true), columns(48, 5, false), "the cache reads never squeeze the chart");
        assert!(columns(200, 6, true).0.contains(&Col::Cached) && !columns(200, 6, false).0.contains(&Col::Cached), "and show only when there are some");
    }

    #[test]
    fn every_agent_is_charted_on_one_scale() {
        let mut d = data();
        d.agents[1].spark[59] = 9_000;
        let s = screen(60, 6, &d);
        assert!(s[3].contains('⣸') && !s[2].contains('⣸'), "the busier agent sets the scale: {s:?}");
    }
}
