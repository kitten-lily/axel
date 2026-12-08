//! axel-store: the event log and its projections, shared by CLI, hooks and TUI.
//!
//! A thread is an append-only log of signed envelopes ([`Envelope`]); every
//! table that describes threads, sessions, status and usage is a projection of
//! that log and can be rebuilt with [`Store::rebuild_projections`].  Two
//! replicas merge by exchanging envelopes ([`Store::events_since`] →
//! [`Store::append`]) and converge to identical projections whatever the
//! arrival order.  See docs/DESIGN.md "Multiplayer" and docs/CONTRACTS.md.
//!
//! Local-only state (this machine's environment, projects, agent registry and
//! read frontiers) lives next to the log and is never an envelope.
//!
//! ```no_run
//! use axel_store::{Store, Keypair};
//! let store = Store::open_default()?;
//! let owner = Keypair::generate();
//! let thread = store.create_thread(&owner, "Ship it", "Make the release", None)?;
//! assert_eq!(store.participants(&thread.id)?.len(), 1);
//! # Ok::<(), axel_store::Error>(())
//! ```

mod error;
mod guard;
mod items;
mod local;
mod native_usage;
mod log;
mod model_requests;
mod declutter;
mod devices;
mod owner;
mod policy;
mod team;
mod reads;
mod schedule;
mod inspected;
mod providers;
mod usage_hours;
mod remote;
pub mod pricing;
pub mod schema;
mod types;
pub mod wire;
mod writers;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod owner_tests;
#[cfg(test)]
mod schedule_tests;
#[cfg(test)]
mod team_tests;

use std::path::{Path, PathBuf};

use rusqlite::Connection;

pub use axel_identity::Keypair;
pub use axel_inbox::{Envelope, EnvelopeBuilder};
pub use error::Error;
pub use log::author;
pub use remote::{ItemChange, OwnerRecords, SyncStream};
pub use owner::{AnnounceWire, DeviceRecord, ProfileWire, TeamPolicyWire, TeamWire, PRINCIPAL_DEPTH_MAX};
pub use team::{
    TEAM_MEMBERS_MAX, TEAM_NAME_BYTES_MAX, TEAM_ROLE_BYTES_MAX, TEAM_SKILLS_MAX, TEAM_SKILL_SOURCE_BYTES_MAX, TEAMS_MAX,
    is_valid_team_name,
};
pub use policy::{
    AgentPolicy, Budget, DEFAULT_MAX_DEPTH, EffectiveReach, Reach, Refusal, SpendLimit, SummonCheck, SummonDestination, TeamReachPart,
    local_day_start, narrower,
};
pub use guard::{SCHEMA_BACKUPS_KEPT_MAX, schema_backup_path};
pub use schema::SCHEMA_VERSION;
pub use types::{
    AttachmentUse, Agent, AgentColor, AgentProfile, Appended, Declutter, NewTeam, Team, TeamEdit, TeamMember, TeamReach, Device, DeviceOp, PairingRoute, BlockedKind, ConversationItem, Effort, Environment, Harness, HostSchema, ItemKind, parse_harness_model,
    ItemStatus, NewAgent, NewItem, NewSession, Participant, ParticipantRole, Project, Relationship,
    RuntimeMode, Session, SessionFilter, SessionRuntime, SessionState, SessionUpdate, Status,
    StatusReport, StatusState, Thread, ThreadFilter, ThreadProject, ThreadState, ThreadSummary,
    ThreadWorkspace, Turn, TurnChanges, TurnMark, FileChange, ChangeStatus, TurnSummary, Usage, UsageDelta, UsageSample, UsageTotals, UsageWindows, NativeUsage, SessionContext, LimitWindow, PlanLimit, WorkspaceKind,
};
pub use model_requests::{
    CONTEXT_PARTS_MAX, ContextBreakdown, ContextKind, ContextPart, MODEL_REQUESTS_LIMIT_MAX, ModelProvider, ModelRequest,
    ModelRequestFilter, RequestOutcome,
};
pub use inspected::INSPECTED_THREADS_MAX;
pub use providers::Provider;
pub use usage_hours::{USAGE_HOURS_MAX, UsageHour};
pub use wire::kind;
pub use schedule::{
    FinishReason, INTERVAL_SECS_MAX, INTERVAL_SECS_MIN, NEW_THREAD_PROJECTS_MAX, NewThreadSpec, PROMPT_BYTES_MAX,
    RUNS_MAX_DEFAULT, RUNS_MAX_LIMIT, RunCheck, RunThread, SCHEDULE_ID_CHARS_MAX, SCHEDULE_RUN_TAG,
    SCHEDULES_LIST_MAX, Schedule, ScheduleAction, ScheduleRun, ScheduleSpec, ScheduleWhen, ScheduleWire,
    TIMESTAMP_MAX, TZ_OFFSET_MINUTES_MAX, parse_run_tag, plan_run, run_tag, run_text,
};

/// The read-frontier scope used by [`Store::unread_count`] and [`Store::mark_read`].
pub const INBOX_SCOPE: &str = "inbox";

/// How long `usage_samples` rows are kept, in seconds.
pub const USAGE_SAMPLE_RETENTION_SECS: i64 = SECONDS_PER_DAY;

pub(crate) const SECONDS_PER_HOUR: i64 = 60 * 60;
pub(crate) const SECONDS_PER_DAY: i64 = 24 * SECONDS_PER_HOUR;

/// How long a connection waits on another process's write lock before
/// failing with `SQLITE_BUSY`.  Writes are single small transactions, so
/// five seconds only runs out when something holds the lock abnormally.
const BUSY_TIMEOUT_MS: u64 = 5_000;

/// Current Unix time in seconds.
pub(crate) fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// A row count or limit as SQLite's `i64`.  Saturates: no table comes near
/// `i64::MAX` rows, so the clamp never changes a result.
pub(crate) fn sql_limit(limit: usize) -> i64 {
    i64::try_from(limit).unwrap_or(i64::MAX)
}

/// An unsigned value for an SQLite integer column, refused (as `what`) when
/// it does not fit in an `i64` rather than wrapped to a negative number.
pub(crate) fn sql_integer(value: u64, what: &str) -> Result<i64, Error> {
    i64::try_from(value).map_err(|_| Error::Invalid(format!("{what} {value} is out of range")))
}

/// An integer column read as an unsigned (or narrower) type; a stored value
/// out of its range is an error, not a wrapped number.
pub(crate) fn get_integer<T: TryFrom<i64>>(
    row: &rusqlite::Row<'_>,
    column: &str,
) -> rusqlite::Result<T> {
    let value: i64 = row.get(column)?;
    match T::try_from(value) {
        Ok(converted) => Ok(converted),
        Err(_) => Err(rusqlite::Error::IntegralValueOutOfRange(
            row.as_ref().column_index(column)?,
            value,
        )),
    }
}

/// A fresh ULID string (26 chars, Crockford base32, time-ordered).
pub fn new_id() -> String {
    ulid::Ulid::new().to_string()
}

/// Handle to one open database.  Not `Sync`: open one per thread.
pub struct Store {
    conn: Connection,
    /// The newer schema version [`Store::check_schema`] found, once it has:
    /// from then on every write fails without looking again.
    upgraded: std::cell::Cell<Option<i64>>,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store").finish_non_exhaustive()
    }
}

impl Store {
    /// `$AXEL_DB`, else `$AXEL_HOME/axel.db`, else `~/.axel/axel.db`
    /// (`./.axel/axel.db` if there is no home directory).
    pub fn default_path() -> PathBuf {
        if let Some(p) = std::env::var_os("AXEL_DB")
            && !p.is_empty()
        {
            return PathBuf::from(p);
        }
        if let Some(home) = std::env::var_os("AXEL_HOME")
            && !home.is_empty()
        {
            return PathBuf::from(home).join("axel.db");
        }
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".axel")
            .join("axel.db")
    }

    /// Open (creating if needed) the database at `path`, set pragmas and run migrations.
    ///
    /// Opening never loses data: a database this build is about to upgrade is
    /// first copied to [`schema_backup_path`]; one from a newer or a different
    /// build is refused untouched; and a `-wal`/`-shm` left behind by a deleted
    /// database is moved aside rather than read into the new one.
    pub fn open(path: &Path) -> Result<Store, Error> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|source| Error::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        guard::set_aside_orphaned_sidecars(path)?;
        let conn = Connection::open(path)?;
        Store::init(conn, Some(path)).map_err(|error| match error {
            Error::SchemaTooNew { found, supported, backup: None } => {
                let candidate = schema_backup_path(path, supported);
                let backup = candidate.try_exists().unwrap_or(false).then_some(candidate);
                Error::SchemaTooNew { found, supported, backup }
            }
            other => other,
        })
    }

    /// [`Store::open`] at [`Store::default_path`].
    pub fn open_default() -> Result<Store, Error> {
        Store::open(&Store::default_path())
    }

    /// A private in-memory database with the full schema.  Used by tests and dry runs.
    pub fn open_memory() -> Result<Store, Error> {
        Store::init(Connection::open_in_memory()?, None)
    }

    /// A transaction that takes the write lock up front (`BEGIN IMMEDIATE`).
    /// A deferred one that reads first and then writes can get `SQLITE_BUSY`
    /// at once, without waiting out the busy timeout, when another
    /// connection wrote in between: its read snapshot can't be upgraded.
    ///
    /// The schema is checked once the lock is held ([`Store::check_schema`]),
    /// so a migration can't commit between the check and the writes: a
    /// process older than the database never writes with stale SQL.
    pub(crate) fn write_tx(&self) -> Result<rusqlite::Transaction<'_>, Error> {
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, rusqlite::TransactionBehavior::Immediate)?;
        self.check_schema()?;
        Ok(tx)
    }

    /// Run `f`'s writes in one [`Store::write_tx`], or in the transaction
    /// already open on this connection (which checked the schema as it began).
    pub(crate) fn write<T>(&self, f: impl FnOnce(&Connection) -> Result<T, Error>) -> Result<T, Error> {
        if !self.conn.is_autocommit() {
            self.check_schema()?;
            return f(&self.conn);
        }
        let tx = self.write_tx()?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    /// One write statement, through [`Store::write`].
    pub(crate) fn exec(&self, sql: &str, params: impl rusqlite::Params) -> Result<usize, Error> {
        self.write(|conn| Ok(conn.execute(sql, params)?))
    }

    /// Fail with [`Error::SchemaUpgraded`] once another process has migrated
    /// the database past [`SCHEMA_VERSION`].  Latched: the database never
    /// goes back, so after the first hit it fails without reading.
    pub fn check_schema(&self) -> Result<(), Error> {
        if let Some(found) = self.upgraded.get() {
            return Err(Error::SchemaUpgraded { found, supported: SCHEMA_VERSION });
        }
        let found = schema::current_version(&self.conn)?;
        if found > SCHEMA_VERSION {
            self.upgraded.set(Some(found));
            return Err(Error::SchemaUpgraded { found, supported: SCHEMA_VERSION });
        }
        Ok(())
    }

    /// `disk` is the file `conn` was opened from, or `None` in memory.
    fn init(mut conn: Connection, disk: Option<&Path>) -> Result<Store, Error> {
        conn.busy_timeout(std::time::Duration::from_millis(BUSY_TIMEOUT_MS))?;
        if disk.is_some() {
            // Returns the resulting mode; "wal" on success, something else on
            // filesystems that cannot do WAL — not an error for us.
            let _: String =
                conn.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get(0))?;
            conn.pragma_update(None, "synchronous", "NORMAL")?;
        }
        conn.pragma_update(None, "foreign_keys", "ON")?;
        // One upgrader at a time: the others wait, then find the file
        // current and neither copy nor migrate it (`guard`).  A database
        // already current, or new, needs no lock.
        let version = schema::current_version(&conn)?;
        let _upgrading = match disk {
            Some(path) if version > 0 && version < schema::SCHEMA_VERSION => Some(guard::upgrade_lock(path)?),
            _ => None,
        };
        if let Some(path) = disk {
            // A failed copy stops the upgrade: better an error today than a
            // migration that can't be undone.  It reads the version again,
            // now that no one else is upgrading.
            guard::backup_before_upgrade(&conn, path)?;
        }
        schema::migrate(&mut conn)?;
        Ok(Store { conn, upgraded: std::cell::Cell::new(None) })
    }

    /// Wrap an already-migrated connection (tests stage older schemas this way).
    #[cfg(test)]
    pub(crate) fn from_connection(conn: Connection) -> Store {
        Store { conn, upgraded: std::cell::Cell::new(None) }
    }

    /// The schema version of the database now: [`SCHEMA_VERSION`] after open,
    /// higher once a newer axel has migrated it since.
    pub fn schema_version(&self) -> Result<i64, Error> {
        schema::current_version(&self.conn)
    }

    /// Raw connection, for ad-hoc queries by the `axel` binary.
    pub fn connection(&self) -> &Connection {
        &self.conn
    }
}
