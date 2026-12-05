use std::{path::Path, time::Duration};

use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::{engine::key, *};

/// A local controller gets five seconds to finish a small append transaction.
const BUSY_TIMEOUT_MS: u64 = 5_000;
/// Every attempt can exit once and the run can be cancelled once after ordinary capacity.
const JOURNAL_ROWS_MAX: u32 = COMMANDS_MAX + STARTS_MAX + 1;

pub struct RunStore {
    connection: Connection,
}

#[derive(Serialize, Deserialize)]
struct StoredSpec {
    version: u32,
    spec: RunSpec,
}

/// Version changes must fail closed before commands are interpreted.
const FORMAT_VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
struct Entry {
    request: Request,
    receipt: Receipt,
}

impl RunStore {
    pub fn open(path: &Path) -> Result<Self, Error> {
        let connection = Connection::open(path)?;
        connection.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))?;
        connection.execute_batch(
            "PRAGMA synchronous = FULL;
             CREATE TABLE IF NOT EXISTS swarm_runs (
                 run_id TEXT PRIMARY KEY NOT NULL, spec TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS swarm_commands (
                 run_id TEXT NOT NULL, sequence INTEGER NOT NULL,
                 request_id TEXT NOT NULL, entry TEXT NOT NULL,
                 PRIMARY KEY(run_id, sequence), UNIQUE(run_id, request_id));",
        )?;
        Ok(Self { connection })
    }

    pub fn create(&mut self, spec: &RunSpec) -> Result<(), Error> {
        spec.validate()?;
        let body = serde_json::to_string(&StoredSpec {
            version: FORMAT_VERSION,
            spec: spec.clone(),
        })?;
        require(body.len() <= REQUEST_BYTES_MAX, "run spec too large")?;
        self.connection.execute(
            "INSERT INTO swarm_runs (run_id, spec) VALUES (?1, ?2)",
            params![spec.run_id, body],
        )?;
        Ok(())
    }

    pub fn state(&mut self, run_id: &str) -> Result<Run, Error> {
        key(run_id)?;
        let transaction = self.connection.transaction()?;
        let (run, _) = replay(&transaction, run_id)?;
        transaction.commit()?;
        Ok(run)
    }

    /// Commit before returning. Only a fresh BeginLaunch can authorize a host spawn.
    pub fn execute(&mut self, run_id: &str, request: &Request) -> Result<Execution, Error> {
        key(run_id)?;
        request.validate()?;
        let request_bytes = serde_json::to_vec(request)?;
        require(
            request_bytes.len() <= REQUEST_BYTES_MAX,
            "request too large",
        )?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (mut run, entries) = replay(&transaction, run_id)?;
        if let Some(entry) = entries
            .iter()
            .find(|entry| entry.request.request_id == request.request_id)
        {
            require(
                entry.request == *request,
                "request key reused with different content",
            )?;
            let receipt = entry.receipt.clone();
            transaction.commit()?;
            return Ok(Execution {
                receipt,
                is_duplicate: true,
            });
        }
        require(
            entries.len() < JOURNAL_ROWS_MAX as usize,
            "journal capacity exhausted",
        )?;
        let receipt = run.apply(request)?;
        let entry = serde_json::to_string(&Entry {
            request: request.clone(),
            receipt: receipt.clone(),
        })?;
        // Encoding the receipt adds a bounded numeric ID and envelope to a bounded request.
        require(entry.len() <= ENTRY_BYTES_MAX, "entry too large")?;
        let sequence = u32::try_from(entries.len()).expect("journal rows bounded") + 1;
        transaction.execute(
            "INSERT INTO swarm_commands (run_id, sequence, request_id, entry) VALUES (?1, ?2, ?3, ?4)",
            params![run_id, sequence, request.request_id, entry],
        )?;
        transaction.commit()?;
        Ok(Execution {
            receipt,
            is_duplicate: false,
        })
    }
}

/// One serialized receipt plus JSON envelope fits in 128 bytes beyond its request.
const ENTRY_BYTES_MAX: usize = REQUEST_BYTES_MAX + 128;

fn bounded_text(row: &rusqlite::Row<'_>, index: usize) -> Result<String, Error> {
    row.get::<_, Option<String>>(index)?
        .ok_or_else(|| Error::Corrupt("oversized journal value".into()))
}

fn replay(connection: &Connection, run_id: &str) -> Result<(Run, Vec<Entry>), Error> {
    let spec = connection
        .query_row(
            "SELECT CASE WHEN length(CAST(spec AS BLOB)) <= ?2 THEN spec END
         FROM swarm_runs WHERE run_id = ?1",
            params![run_id, REQUEST_BYTES_MAX as u32],
            |row| row.get::<_, Option<String>>(0),
        )?
        .ok_or_else(|| Error::Corrupt("oversized run spec".into()))?;
    let stored: StoredSpec = serde_json::from_str(&spec)?;
    if stored.version != FORMAT_VERSION {
        return Err(Error::Corrupt("unsupported swarm format version".into()));
    }
    let spec = stored.spec;
    if spec.run_id != run_id {
        return Err(Error::Corrupt("run identity mismatch".into()));
    }
    let mut run = Run::new(spec).map_err(|error| Error::Corrupt(error.to_string()))?;
    let mut statement = connection.prepare(
        "SELECT sequence, CASE WHEN length(CAST(request_id AS BLOB)) <= ?4 THEN request_id END,
            CASE WHEN length(CAST(entry AS BLOB)) <= ?2 THEN entry END
         FROM swarm_commands WHERE run_id = ?1 ORDER BY sequence LIMIT ?3",
    )?;
    let mut rows = statement.query(params![
        run_id,
        ENTRY_BYTES_MAX as u32,
        JOURNAL_ROWS_MAX + 1,
        KEY_BYTES_MAX as u32
    ])?;
    let mut entries: Vec<Entry> = Vec::new();
    while let Some(row) = rows.next()? {
        if entries.len() == JOURNAL_ROWS_MAX as usize {
            return Err(Error::Corrupt("journal row limit exceeded".into()));
        }
        let sequence: u32 = row.get(0)?;
        if sequence != u32::try_from(entries.len()).expect("bounded journal") + 1 {
            return Err(Error::Corrupt("journal sequence gap".into()));
        }
        let request_id = bounded_text(row, 1)?;
        let entry: Entry = serde_json::from_str(&bounded_text(row, 2)?)?;
        if request_id != entry.request.request_id {
            return Err(Error::Corrupt("request identity mismatch".into()));
        }
        let receipt = run
            .apply(&entry.request)
            .map_err(|error| Error::Corrupt(error.to_string()))?;
        if receipt != entry.receipt {
            return Err(Error::Corrupt("receipt differs on replay".into()));
        }
        entries.push(entry);
    }
    assert!(entries.len() <= JOURNAL_ROWS_MAX as usize);
    Ok((run, entries))
}
