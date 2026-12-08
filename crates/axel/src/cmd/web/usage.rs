//! The usage dashboard's model: every hour of usage ([`Store::usage_hours`])
//! summed into four periods (today, 7 days, 30 days, all), each with its
//! totals, the period before it, a series for the dotted chart, rankings of
//! agents, models, threads and days, and when in the day and week it went.
//!
//! [`dashboard`] is pure, so the numbers are tested without a server; the
//! page only draws them.

use std::collections::HashMap;

use anyhow::Result;
use axel_store::{Store, UsageHour, UsageTotals};
use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, TimeZone, Timelike};
use serde_json::{Value, json};

/// How far back the dashboard reads: "all" is at most this much.
const HISTORY_DAYS_MAX: i64 = 400;
/// Rows of each ranking sent to the page, which shows the top 8 by the
/// measure picked (tokens or cost) and sums the rest: deep enough that a
/// row costly but light on tokens still ranks.  The rest is one "others" row.
const RANKED_MAX: usize = 32;
/// Columns the dotted chart gets for "all": past this, days are merged.
const ALL_BUCKETS_MAX: i64 = 120;

const SECONDS_PER_HOUR: i64 = 3600;
const SECONDS_PER_DAY: i64 = 86_400;

/// The periods the page switches between.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Period {
    Today,
    Week,
    Month,
    All,
}

impl Period {
    const ALL: [Period; 4] = [Period::Today, Period::Week, Period::Month, Period::All];

    fn key(self) -> &'static str {
        match self {
            Period::Today => "today",
            Period::Week => "week",
            Period::Month => "month",
            Period::All => "all",
        }
    }

    /// Whole local days the period covers, today included; `None` for all.
    fn days(self) -> Option<i64> {
        match self {
            Period::Today => Some(1),
            Period::Week => Some(7),
            Period::Month => Some(30),
            Period::All => None,
        }
    }
}

/// Names for the keys the rows carry.
#[derive(Default)]
pub struct Names {
    /// Agent public key to (name, colour name).
    pub agents: HashMap<String, (String, Option<String>)>,
    /// Thread id to title.
    pub threads: HashMap<String, String>,
}

/// Read and build the dashboard at `now`.
pub fn load(store: &Store, now: DateTime<Local>) -> Result<Value> {
    let since = now.timestamp() - HISTORY_DAYS_MAX * SECONDS_PER_DAY;
    let hours = store.usage_hours(since)?;
    let mut names = Names::default();
    for agent in store.list_agents()? {
        names.agents.insert(agent.pubkey.clone(), (agent.name.clone(), agent.color.map(|c| c.as_str().to_string())));
    }
    let mut view = dashboard(&hours, &names, now);
    // Only the threads a ranking shows get a title: a lookup each.
    let mut titles = HashMap::new();
    for period in view["periods"].as_object_mut().into_iter().flat_map(|p| p.values_mut()) {
        for row in period["threads"]["rows"].as_array_mut().into_iter().flatten() {
            let Some(id) = row["key"].as_str().map(String::from) else { continue };
            if !titles.contains_key(&id) {
                let title = store.get_thread(&id)?.map(|t| t.title);
                titles.insert(id.clone(), title);
            }
            if let Some(Some(title)) = titles.get(&id) {
                row["name"] = json!(title);
            }
        }
    }
    Ok(view)
}

/// The dashboard for `hours` at `now`.
pub fn dashboard(hours: &[UsageHour], names: &Names, now: DateTime<Local>) -> Value {
    let today = local_midnight(now.date_naive());
    let first = hours.iter().map(|h| h.hour).min();
    let mut periods = serde_json::Map::new();
    for period in Period::ALL {
        periods.insert(period.key().into(), period_view(period, hours, names, now, today, first));
    }
    json!({
        "now": now.timestamp(),
        "first": first,
        "periods": periods,
    })
}

/// Where a period starts and ends, how its chart is bucketed, and the
/// stretch it is compared with.
struct Span {
    start: i64,
    end: i64,
    bucket_secs: i64,
    previous: Option<(i64, i64)>,
    days: i64,
}

fn span(period: Period, now: DateTime<Local>, today: i64, first: Option<i64>) -> Span {
    let now = now.timestamp();
    let elapsed = now - today;
    match period.days() {
        // Today against yesterday up to the same time of day.
        Some(1) => Span { start: today, end: today + SECONDS_PER_DAY, bucket_secs: SECONDS_PER_HOUR, previous: Some((today - SECONDS_PER_DAY, today - SECONDS_PER_DAY + elapsed)), days: 1 },
        Some(days) => {
            let start = today - (days - 1) * SECONDS_PER_DAY;
            let bucket_secs = if days <= 7 { SECONDS_PER_HOUR } else { 4 * SECONDS_PER_HOUR };
            Span { start, end: today + SECONDS_PER_DAY, bucket_secs, previous: Some((start - days * SECONDS_PER_DAY, start)), days }
        }
        None => {
            let start = first.map_or(today, |f| local_midnight(Local.timestamp_opt(f, 0).single().map_or(Local::now().date_naive(), |d| d.date_naive())));
            let days = ((today - start) / SECONDS_PER_DAY + 1).max(1);
            let per_bucket = (days + ALL_BUCKETS_MAX - 1) / ALL_BUCKETS_MAX;
            Span { start, end: today + SECONDS_PER_DAY, bucket_secs: per_bucket.max(1) * SECONDS_PER_DAY, previous: None, days }
        }
    }
}

fn period_view(period: Period, hours: &[UsageHour], names: &Names, now: DateTime<Local>, today: i64, first: Option<i64>) -> Value {
    let span = span(period, now, today, first);
    assert!(span.start < span.end && span.bucket_secs > 0, "a period is a stretch of time");
    let inside: Vec<&UsageHour> = hours.iter().filter(|h| h.hour >= span.start && h.hour < span.end).collect();
    let totals = sum(inside.iter().map(|h| &h.totals));
    let previous = span.previous.map(|(from, to)| sum(hours.iter().filter(|h| h.hour >= from && h.hour < to).map(|h| &h.totals)));

    let buckets = usize::try_from((span.end - span.start + span.bucket_secs - 1) / span.bucket_secs).expect("a period has buckets");
    let (mut sent, mut received) = (vec![0_i64; buckets], vec![0_i64; buckets]);
    let mut by_hour = [0_i64; 24];
    let mut by_weekday_hour = [[0_i64; 24]; 7];
    let mut by_day: HashMap<NaiveDate, UsageTotals> = HashMap::new();
    for h in &inside {
        let bucket = usize::try_from((h.hour - span.start) / span.bucket_secs).expect("inside the period");
        sent[bucket] += h.totals.input_tokens + h.totals.cache_read_tokens + h.totals.cache_write_tokens;
        received[bucket] += h.totals.output_tokens;
        let Some(local) = Local.timestamp_opt(h.hour, 0).single() else { continue };
        let hour = usize::try_from(local.hour()).expect("an hour of the day");
        let weekday = usize::try_from(local.weekday().num_days_from_monday()).expect("a day of the week");
        by_hour[hour] += h.totals.tokens();
        by_weekday_hour[weekday][hour] += h.totals.tokens();
        add(by_day.entry(local.date_naive()).or_default(), &h.totals);
    }

    let agent_name = |key: &str| names.agents.get(key).map_or_else(|| short_key(key), |(name, _)| name.clone());
    let agents = ranked(group(&inside, |h| h.agent_pubkey.clone()), |key, row| {
        row["name"] = json!(agent_name(key));
        row["color"] = json!(names.agents.get(key).and_then(|(_, c)| c.clone()));
    });
    let models = ranked(group(&inside, |h| h.model.clone().unwrap_or_default()), |key, row| {
        row["name"] = json!(if key.is_empty() { "unknown model" } else { key });
    });
    let threads = ranked(group(&inside, |h| h.thread_id.clone()), |key, row| {
        row["name"] = json!(names.threads.get(key).cloned().unwrap_or_else(|| short_key(key)));
    });
    let mut days: Vec<(NaiveDate, UsageTotals)> = by_day.into_iter().collect();
    let active_days = days.len();
    days.sort_by(|a, b| b.1.tokens().cmp(&a.1.tokens()).then(b.0.cmp(&a.0)));
    // Every day of the period (at most `HISTORY_DAYS_MAX`): the page ranks them.
    let top_days: Vec<Value> = days.iter().map(|(day, t)| json!({ "date": day.to_string(), "weekday": day.weekday().num_days_from_monday(), "totals": totals_json(t) })).collect();

    json!({
        "key": period.key(),
        "start": span.start,
        "end": span.end,
        "days": span.days,
        "totals": totals_json(&totals),
        "previous": previous.as_ref().map(totals_json),
        "average": { "tokens": totals.tokens() / span.days, "cost": totals.cost_usd / span.days as f64 },
        "series": { "start": span.start, "bucket_secs": span.bucket_secs, "sent": sent, "received": received },
        "hours": by_hour,
        "week": by_weekday_hour,
        "active_days": active_days,
        "agents": agents,
        "models": models,
        "threads": threads,
        "top_days": top_days,
    })
}

fn group<F: Fn(&UsageHour) -> String>(rows: &[&UsageHour], key: F) -> Vec<(String, UsageTotals)> {
    let mut groups: HashMap<String, UsageTotals> = HashMap::new();
    for row in rows {
        add(groups.entry(key(row)).or_default(), &row.totals);
    }
    // Turns that recorded no usage (a harness that reports none) rank nowhere.
    let mut groups: Vec<(String, UsageTotals)> = groups.into_iter().filter(|(_, t)| t.tokens() > 0 || t.cost_usd > 0.0).collect();
    groups.sort_by(|a, b| b.1.tokens().cmp(&a.1.tokens()).then_with(|| a.0.cmp(&b.0)));
    groups
}

/// The first [`RANKED_MAX`] groups, then the rest as one row; `name` fills
/// in each row's name.
fn ranked(groups: Vec<(String, UsageTotals)>, name: impl Fn(&str, &mut Value)) -> Value {
    let mut rows: Vec<Value> = Vec::with_capacity(RANKED_MAX + 1);
    let mut others = UsageTotals::default();
    let mut others_count = 0_usize;
    for (index, (key, totals)) in groups.iter().enumerate() {
        if index < RANKED_MAX {
            let mut row = json!({ "key": key, "totals": totals_json(totals) });
            name(key, &mut row);
            rows.push(row);
        } else {
            add(&mut others, totals);
            others_count += 1;
        }
    }
    json!({ "rows": rows, "others": (others_count > 0).then(|| json!({ "count": others_count, "totals": totals_json(&others) })) })
}

fn totals_json(t: &UsageTotals) -> Value {
    json!({
        "tokens": t.tokens(),
        "input": t.input_tokens,
        "cache_read": t.cache_read_tokens,
        "cache_write": t.cache_write_tokens,
        "output": t.output_tokens,
        "reasoning": t.reasoning_tokens,
        "turns": t.turns,
        "cost": t.cost_usd,
    })
}

fn sum<'a>(totals: impl Iterator<Item = &'a UsageTotals>) -> UsageTotals {
    let mut sum = UsageTotals::default();
    for t in totals {
        add(&mut sum, t);
    }
    sum
}

fn add(into: &mut UsageTotals, t: &UsageTotals) {
    into.input_tokens = into.input_tokens.saturating_add(t.input_tokens);
    into.output_tokens = into.output_tokens.saturating_add(t.output_tokens);
    into.cache_read_tokens = into.cache_read_tokens.saturating_add(t.cache_read_tokens);
    into.cache_write_tokens = into.cache_write_tokens.saturating_add(t.cache_write_tokens);
    into.reasoning_tokens = into.reasoning_tokens.saturating_add(t.reasoning_tokens);
    into.turns = into.turns.saturating_add(t.turns);
    into.cost_usd += t.cost_usd;
}

/// A key with no name (an agent or thread since deleted): its first characters.
fn short_key(key: &str) -> String {
    key.chars().take(8).collect()
}

/// The Unix second `day` begins at here; the day's first valid instant when
/// midnight itself doesn't exist (a DST change at midnight).
fn local_midnight(day: NaiveDate) -> i64 {
    let midnight = day.and_hms_opt(0, 0, 0).expect("midnight is a time");
    Local.from_local_datetime(&midnight).earliest().map_or_else(|| (midnight + Duration::hours(1)).and_utc().timestamp(), |d| d.timestamp())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hour(at: DateTime<Local>, agent: &str, model: &str, thread: &str, input: i64, output: i64, cost: f64) -> UsageHour {
        let hour = at.timestamp() / SECONDS_PER_HOUR * SECONDS_PER_HOUR;
        UsageHour {
            hour,
            agent_pubkey: agent.into(),
            model: Some(model.into()),
            thread_id: thread.into(),
            totals: UsageTotals { input_tokens: input, output_tokens: output, cache_read_tokens: input * 10, turns: 1, cost_usd: cost, ..Default::default() },
        }
    }

    fn at(day: u32, hour: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(2026, 12, day, hour, 30, 0).single().unwrap()
    }

    #[test]
    fn periods_sum_what_falls_inside_them() {
        let now = at(7, 16);
        let rows = vec![
            hour(at(7, 15), "A", "opus", "T1", 100, 10, 1.0),
            hour(at(7, 9), "B", "gpt", "T2", 50, 5, 0.5),
            hour(at(6, 10), "A", "opus", "T1", 30, 3, 0.25),
            hour(at(6, 18), "A", "opus", "T1", 1000, 1, 9.0),
            hour(at(1, 10), "A", "opus", "T3", 7, 0, 0.0),
            hour(at(1, 10) - Duration::days(30), "A", "opus", "T3", 9, 0, 0.0),
        ];
        let mut names = Names::default();
        names.agents.insert("A".into(), ("atlas".into(), Some("purple".into())));
        let view = dashboard(&rows, &names, now);
        let today = &view["periods"]["today"];
        assert_eq!(today["totals"]["input"], 150);
        // The headline leaves cache reads out (they stand beside it).
        assert_eq!(today["totals"]["tokens"], 150 + 15);
        assert_eq!(today["totals"]["cache_read"], 1500);
        // Yesterday up to 16:30 holds the 10:30 hour, not the 18:30 one.
        assert_eq!(today["previous"]["input"], 30);
        assert_eq!(today["series"]["bucket_secs"], 3600);
        assert_eq!(today["series"]["sent"].as_array().unwrap().len(), 24);
        assert_eq!(today["series"]["sent"][15], 100 + 1000);
        assert_eq!(today["series"]["received"][9], 5);
        assert_eq!(today["hours"][15], 100 + 10);
        assert_eq!(view["periods"]["week"]["totals"]["input"], 100 + 50 + 30 + 1000 + 7);
        assert_eq!(view["periods"]["week"]["active_days"], 3);
        assert_eq!(view["periods"]["all"]["totals"]["input"], 100 + 50 + 30 + 1000 + 7 + 9);
        assert!(view["periods"]["all"]["previous"].is_null());
    }

    #[test]
    fn rankings_name_their_rows_and_sum_the_rest() {
        let now = at(7, 16);
        let mut rows: Vec<UsageHour> = (0..RANKED_MAX + 3).map(|i| hour(at(7, 10), "A", &format!("m{i:02}"), "T", 100 - i as i64, 0, 0.0)).collect();
        rows.push(hour(at(7, 11), "unnamed-agent-key", "m00", "T", 1, 0, 0.0));
        rows.push(UsageHour { hour: rows[0].hour, agent_pubkey: "A".into(), model: None, thread_id: "T".into(), totals: UsageTotals { turns: 9, ..Default::default() } });
        let mut names = Names::default();
        names.agents.insert("A".into(), ("atlas".into(), Some("purple".into())));
        let today = &dashboard(&rows, &names, now)["periods"]["today"];
        let models = &today["models"];
        assert_eq!(models["rows"].as_array().unwrap().len(), RANKED_MAX);
        assert_eq!(models["rows"][0]["name"], "m00", "largest first");
        assert_eq!(models["others"]["count"], 3, "the model-less turns that spent nothing aren't ranked");
        let agents = today["agents"]["rows"].as_array().unwrap();
        assert_eq!((agents[0]["name"].as_str(), agents[0]["color"].as_str()), (Some("atlas"), Some("purple")));
        assert_eq!(agents[1]["name"], "unnamed-", "an unknown key shows its start");
        assert!(today["agents"]["others"].is_null());
    }

    #[test]
    fn peaks_and_days_are_in_local_time() {
        let now = at(7, 23);
        let rows = vec![hour(at(7, 22), "A", "m", "T", 10, 0, 0.0), hour(at(5, 22), "A", "m", "T", 30, 0, 0.0), hour(at(5, 9), "A", "m", "T", 5, 0, 0.0)];
        let week = &dashboard(&rows, &Names::default(), now)["periods"]["week"];
        assert_eq!(week["hours"][22], 10 + 30, "headline tokens: cache reads aside");
        let saturday = usize::try_from(at(5, 22).weekday().num_days_from_monday()).unwrap();
        assert_eq!(week["week"][saturday][22], 30);
        assert_eq!(week["top_days"][0]["date"], "2026-12-05");
        assert_eq!(week["top_days"].as_array().unwrap().len(), 2);
        assert_eq!(week["average"]["tokens"], (10 + 30 + 5) / 7);
    }

    #[test]
    fn no_usage_is_an_empty_dashboard_not_an_error() {
        let view = dashboard(&[], &Names::default(), at(7, 12));
        for period in Period::ALL {
            let p = &view["periods"][period.key()];
            assert_eq!(p["totals"]["tokens"], 0);
            assert!(p["agents"]["rows"].as_array().unwrap().is_empty());
            assert!(!p["series"]["sent"].as_array().unwrap().is_empty());
        }
        assert!(view["first"].is_null());
    }
}
