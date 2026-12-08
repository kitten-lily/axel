//! Usage by the hour, for the usage dashboard: one row per hour, agent,
//! model and thread that spent anything, read in one grouped pass over
//! `effective_usage_log` (every session's usage, proxied or not).  Rankings,
//! peaks and charts are sums over these rows, done by the caller.

use rusqlite::params;

use crate::{Error, Store, UsageTotals, sql_limit};

/// The most rows one read returns.  A year of a busy owner (24 hours, a
/// handful of agents, models and threads an hour) is under 100 000; past
/// the cap the oldest hours are left out, never the newest.
pub const USAGE_HOURS_MAX: usize = 200_000;

const SECONDS_PER_HOUR: i64 = 3600;

/// What was spent in one hour by one agent, on one model, in one thread.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UsageHour {
    /// The hour's start, Unix seconds (a multiple of 3600).
    pub hour: i64,
    pub agent_pubkey: String,
    pub model: Option<String>,
    pub thread_id: String,
    pub totals: UsageTotals,
}

impl Store {
    /// Every hour since `since` (Unix seconds) that spent anything, newest
    /// first, at most [`USAGE_HOURS_MAX`] rows.
    pub fn usage_hours(&self, since: i64) -> Result<Vec<UsageHour>, Error> {
        let mut statement = self.conn.prepare(
            "SELECT (at / ?2) * ?2 AS hour, agent_pubkey, model, thread_id,
                    SUM(input_tokens), SUM(output_tokens), SUM(cache_read_tokens), SUM(cache_write_tokens),
                    SUM(reasoning_tokens), SUM(turns), SUM(cost_usd_est)
             FROM effective_usage_log WHERE at >= ?1
             GROUP BY hour, agent_pubkey, model, thread_id
             ORDER BY hour DESC LIMIT ?3",
        )?;
        let rows = statement.query_map(params![since, SECONDS_PER_HOUR, sql_limit(USAGE_HOURS_MAX)], |r| {
            Ok(UsageHour {
                hour: r.get(0)?,
                agent_pubkey: r.get(1)?,
                model: r.get(2)?,
                thread_id: r.get(3)?,
                totals: UsageTotals {
                    input_tokens: r.get(4)?,
                    output_tokens: r.get(5)?,
                    cache_read_tokens: r.get(6)?,
                    cache_write_tokens: r.get(7)?,
                    reasoning_tokens: r.get(8)?,
                    turns: r.get(9)?,
                    cost_usd: r.get(10)?,
                },
            })
        })?;
        let hours: Vec<UsageHour> = rows.collect::<Result<_, _>>()?;
        debug_assert!(hours.len() <= USAGE_HOURS_MAX);
        debug_assert!(hours.iter().all(|h| h.hour % SECONDS_PER_HOUR == 0 && h.hour >= since - SECONDS_PER_HOUR));
        Ok(hours)
    }

    /// A value that moves whenever usage is recorded: the newest row of
    /// each half of `effective_usage_log`.  Two index reads.
    pub fn usage_marker(&self) -> Result<(i64, i64), Error> {
        Ok(self.conn.query_row(
            "SELECT (SELECT COALESCE(MAX(rowid), 0) FROM usage_log), (SELECT COALESCE(MAX(rowid), 0) FROM native_usage)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    }
}

#[cfg(test)]
mod tests {
    use crate::Store;

    fn record(store: &Store, at: i64, agent: &str, model: Option<&str>, thread: &str, input: i64, cost: f64) {
        store
            .connection()
            .execute(
                "INSERT INTO usage_log (event_id, session_id, thread_id, agent_pubkey, at, model, input_tokens, output_tokens,
                    cache_read_tokens, cache_write_tokens, reasoning_tokens, turns, cost_usd_est)
                 VALUES (?1, 'S', ?2, ?3, ?4, ?5, ?6, 1, 2, 3, 0, 1, ?7)",
                rusqlite::params![format!("e{at}{agent}{thread}"), thread, agent, at, model, input, cost],
            )
            .unwrap();
    }

    #[test]
    fn usage_is_summed_by_hour_agent_model_and_thread_newest_first() {
        let store = Store::open_memory().unwrap();
        record(&store, 7200 + 5, "A", Some("opus"), "T1", 10, 0.5);
        record(&store, 7200 + 900, "A", Some("opus"), "T1", 20, 0.25);
        record(&store, 7200 + 901, "B", None, "T1", 1, 0.0);
        record(&store, 3600 + 1, "A", Some("opus"), "T2", 4, 0.0);
        record(&store, 10, "A", Some("opus"), "T2", 99, 0.0);
        let hours = store.usage_hours(3600).unwrap();
        assert_eq!(hours.len(), 3, "the first hour is before `since`");
        assert_eq!((hours[0].hour, hours[0].agent_pubkey.as_str(), hours[0].model.as_deref()), (7200, "A", Some("opus")));
        assert_eq!(hours[0].totals.input_tokens, 30);
        assert_eq!(hours[0].totals.turns, 2);
        assert!((hours[0].totals.cost_usd - 0.75).abs() < 1e-9);
        assert_eq!((hours[1].agent_pubkey.as_str(), hours[1].model.as_deref()), ("B", None));
        assert_eq!((hours[2].hour, hours[2].thread_id.as_str()), (3600, "T2"));
        assert_eq!(hours[2].totals.tokens(), 4 + 1 + 3, "input, output and cache writes; cache reads aside");
        assert_eq!(hours[2].totals.cache_read(), 2);
    }

    #[test]
    fn the_marker_moves_when_usage_is_recorded() {
        let store = Store::open_memory().unwrap();
        let before = store.usage_marker().unwrap();
        record(&store, 100, "A", None, "T", 1, 0.0);
        assert_ne!(store.usage_marker().unwrap(), before);
    }
}
