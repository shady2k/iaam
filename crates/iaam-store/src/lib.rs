//! Store: SQLite as the complete working state (§3.3).
//!
//! The crate is synchronous and blocking. Asynchrony lives in `iaam-app`,
//! which calls the store through a dedicated blocking executor:
//! `rusqlite` blocks the thread, and calling it directly from an axum handler
//! stops the executor (§3.2).

/// The kill harness (ADR 0042 point 7) is a test fixture, never a production
/// surface: a release build that enables it is refused.
#[cfg(all(feature = "test-support", not(debug_assertions)))]
compile_error!(
    "iaam-store feature `test-support` requires debug assertions and cannot be enabled in release builds"
);

pub mod broker_access;
pub mod broker_egress;
pub mod broker_operation_kinds;
pub mod broker_snapshot;
pub mod market;
pub mod market_source_codes;

pub mod bundle;
pub mod categories;
pub mod decisions;
pub mod documents;
/// Named stop points for the child-process kill harness (ADR 0042 point 7).
///
/// Test-only, like the raw connection: it exists under `cfg(test)` or the
/// `test-support` feature, and the feature is refused in release builds.
#[cfg(any(test, feature = "test-support"))]
pub mod fault;
pub mod import_session;
pub mod journal;
pub mod reference;
pub mod rules;
pub mod schedule;
pub mod schema;
pub mod snapshots;
pub mod source_profiles;
pub mod sync_refusals;
pub mod tinvest_diagnostic;
pub mod tokens;

use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use rusqlite::{Connection, OpenFlags};
use thiserror::Error;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// Write timestamp in RFC 3339, UTC.
///
/// One for the entire crate: previously, this function existed as a copy in
/// `reference.rs` and `tokens.rs`, and the two copies of the same formatting
/// could silently diverge — the `created_at` columns in different tables would
/// start using different formats, leaving nothing to compare them with.
///
/// A formatting failure neither panics nor returns an empty string: an empty
/// `created_at` is indistinguishable from “field missing”, while an epoch is at
/// least clearly implausible and therefore noticeable.
pub(crate) fn now() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| String::from("1970-01-01T00:00:00Z"))
}

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("invalid instrument metadata JSON: {0}")]
    InstrumentMetadataJson(#[from] serde_json::Error),
    #[error("failed to serialize event: {0}")]
    EventEncode(#[source] serde_json::Error),
    #[error("failed to parse snapshot: {0}")]
    SnapshotDecode(String),
    #[error("failed to serialize snapshot: {0}")]
    SnapshotEncode(String),
    #[error("database schema version {found} is newer than supported version {supported}")]
    SchemaTooNew { found: u32, supported: u32 },
    /// The archive's `schema_version` was written under a different schema
    /// numbering than this build implements (iaam-k3gh.9.5): the collapse
    /// that produced `0001_schema.sql` reset the counter once already, so the
    /// same bare integer can name two different schemas depending which
    /// numbering wrote it. Comparing `found` against `current` here the way
    /// [`StoreError::SchemaTooNew`] compares versions would be exactly the
    /// false acceptance this variant exists to refuse instead: two equal
    /// generation numbers mean the versions beside them are comparable, and
    /// two unequal ones mean they are not, regardless of which is larger.
    #[error(
        "archive schema numbering (generation {found}) does not match this build's schema \
         numbering (generation {current}): its schema_version was written under a different \
         numbering than this build's counter, so the two are not comparable and the archive \
         cannot be safely restored"
    )]
    SchemaGenerationMismatch { found: u32, current: u32 },
    #[error("record {what} {id} not found in database")]
    NotFound { what: &'static str, id: String },
    /// No database file exists at the path this command resolved. Separate
    /// from `Sqlite` so the message can say who may create the file: only
    /// `iaam claim` does, and a command that opened with create-if-missing
    /// would leave an empty database in the place a lost portfolio would
    /// look exactly like.
    #[error("no database at {path}")]
    DatabaseMissing { path: String },
    /// The database's place could not be examined (for example, permission
    /// denied on a directory above it). Kept apart from `DatabaseMissing` so
    /// an existing portfolio behind a permission error is never reported as
    /// absent, which would send the owner to create a new one.
    #[error("cannot reach the database at {path}: {source}")]
    DatabaseInaccessible {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("active alias {namespace}:{value} not found for instrument {instrument}")]
    AliasNotFoundForInstrument {
        namespace: &'static str,
        value: String,
        instrument: String,
    },
    #[error("split conflict: {detail}")]
    SplitConflict { detail: String },
    #[error("archived bundle is corrupted: {detail}")]
    BundleCorrupted { detail: String },
    /// A migration left a child row pointing at a parent that is not there.
    ///
    /// Raised only from the migration path, and only after `PRAGMA
    /// foreign_key_check` has said so inside the transaction that would have
    /// committed the damage. The database is rolled back to what it was.
    #[error(
        "migration {version} would leave {violations} row(s) referencing a parent that is not \
         there; the database was rolled back and is unchanged"
    )]
    MigrationBrokeReferences { version: u32, violations: usize },
    #[error("saved document {id} cannot be read: {detail}")]
    DocumentDecode { id: String, detail: String },
    #[error("row number {row} cannot be stored")]
    RowNumberOutOfRange { row: u64 },
    /// An active record already exists. Separate from `Sqlite` because
    /// this is the owner's response, not a failure: the text “UNIQUE
    #[error("{what} already exists: revoke the active one first")]
    AlreadyExists { what: &'static str },
    #[error("category group {id} is retired")]
    CategoryGroupRetired { id: String },
    #[error("invalid value for {field}: {value}")]
    InvalidValue { field: &'static str, value: String },
    /// The broker account number the caller offered is already bound to
    /// another of the same owner's accounts. Separate from `Sqlite` because
    /// this is the owner's answer, not a failure: the sync and the binding
    /// route both exist to keep one broker number on one iaam account, and
    /// the account that holds the binding is named so the caller can read
    /// where the number already points.
    #[error("broker account is already bound to account {account}")]
    BrokerAccountBindingHeld { account: String },
    /// Another run of the series holds its lease.
    ///
    /// Carries the lease's expiry, because the honest answer to a caller
    /// refused this way is when the same call is worth making again: the lease
    /// is an availability limit, not a data-safety one, and a sync killed
    /// between taking its lease and publishing its run holds it until it
    /// expires.
    #[error(
        "a synchronization run is already in progress for {source_id}/{dataset}/{series_key}, \
         until {lease_expires_at}"
    )]
    LeaseHeld {
        source_id: String,
        dataset: String,
        series_key: String,
        lease_expires_at: OffsetDateTime,
    },
    #[error("synchronization run lease has expired")]
    LeaseExpired,
    #[error("synchronization run not found or lease token is invalid")]
    RunNotFound,
    /// The form of a write that runs inside the caller's transaction was
    /// called with no transaction open.
    ///
    /// ADR 0042 point 1: one request is one transaction, opened by the scenario
    /// once the network is done. Outside one, each of these writes would commit
    /// statement by statement — the partial write the decision removed — so
    /// they refuse rather than run. The name of the method travels with the
    /// refusal: the caller is a scenario's closure that has not been given a
    /// transaction, and the method is what it must stop calling there.
    #[error(
        "{method} must run inside the caller's transaction: outside one it would commit each \
         statement of the request on its own (ADR 0042 point 1)"
    )]
    NoTransaction { method: &'static str },
    #[error("classification rule field {field} is not JSON: {source}")]
    RuleNotJson {
        field: &'static str,
        #[source]
        source: serde_json::Error,
    },
    /// A correction chain that comes back to a fact it already holds.
    ///
    /// `iaam_core::event::correction::resolve` refuses to write one, so a
    /// database holding one is corrupt. It is an error rather than a shorter
    /// chain because the two are indistinguishable to whoever reads the answer:
    /// a fragment of a history returned as though it were the whole of it is a
    /// wrong answer given confidently, and the walk would keep giving it.
    #[error(
        "the correction chain returns to event {event}: the journal holds a cycle, \
         and no whole history can be read out of it"
    )]
    CorrectionChainCycle { event: String },
    /// The insert primitive's own postcondition (spec §D6, §5): reading the
    /// event back inside the same transaction, right before commit, found it
    /// missing or found it reconstructed unequal to what was given to write.
    ///
    /// Not a tamper check and not a hash. A foreign key proves a child row
    /// has its parent; nothing in SQLite proves a parent has all its required
    /// children, and there is no cross-table `ASSERTION`. This is the runtime
    /// postcondition standing in for that: the one thing that catches a
    /// mapper that returned `Ok` having simply forgotten a leg, a detail row,
    /// or an optional field. The transaction rolls back, so no row of the
    /// event survives in any table.
    #[error(
        "event {event} could not be read back as written inside its own write transaction: \
         the write was incomplete"
    )]
    IncompleteWrite { event: String },
}
/// Why the instrument could not be resolved by external code.
///
/// The three cases are intentionally distinguished. Merging them into one `NotFound`
/// would give the caller a message that cannot
/// distinguish a new security from a corrupted document date.
#[derive(Debug, thiserror::Error)]
pub enum ResolveError {
    #[error("code {value} in namespace {namespace} is unknown")]
    Unknown {
        namespace: &'static str,
        value: String,
    },
    #[error(
        "code {value} in namespace {namespace} is known, but not on {on}: \
         active from {known_from} through {known_to}"
    )]
    NotOnDate {
        namespace: &'static str,
        value: String,
        on: String,
        known_from: String,
        known_to: String,
    },
    /// The `instrument_aliases_do_not_overlap` trigger fired: this is a defect
    /// of the schema, not the data, and must not be ignored.
    #[error("code {value} in namespace {namespace} on {on} resolves to {candidates} instruments")]
    Ambiguous {
        namespace: &'static str,
        value: String,
        on: String,
        candidates: usize,
    },
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// How long a connection waits for a lock another connection holds.
///
/// Also the budget for [`enable_wal`], so that one opening waits once, not twice.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Pause between attempts to switch the journal mode. Long enough that a refused connection
/// is not spinning, short enough that the usual case—the other connection is a moment away
/// from finishing its own switch—costs one pause rather than a visible delay.
const RETRY_PAUSE: Duration = Duration::from_millis(10);

/// Switch the file to WAL, waiting out a connection that is switching it at the same moment.
///
/// Changing the journal mode needs a brief exclusive lock, and this is the one place where
/// SQLite reports SQLITE_BUSY without consulting `busy_timeout`—so the wait has to be written
/// out here. Two processes opening a fresh file at the same instant both find it in the
/// default mode and both attempt the switch; the one that is refused retries, and by then the
/// file is in WAL already and the pragma is a no-op. The mode is a property of the file, not
/// of the connection, so there is nothing else to reconcile.
fn enable_wal(conn: &Connection) -> Result<(), StoreError> {
    let deadline = Instant::now() + BUSY_TIMEOUT;
    loop {
        match conn.pragma_update(None, "journal_mode", "WAL") {
            Ok(()) => return Ok(()),
            Err(error) => {
                let busy = matches!(
                    error,
                    rusqlite::Error::SqliteFailure(inner, _)
                        if inner.code == rusqlite::ErrorCode::DatabaseBusy
                            || inner.code == rusqlite::ErrorCode::DatabaseLocked
                );
                if !busy || Instant::now() >= deadline {
                    return Err(error.into());
                }
                thread::sleep(RETRY_PAUSE);
            }
        }
    }
}

/// Database connection.
///
/// Owns the connection exclusively: `rusqlite::Connection` is not `Sync`,
/// and a pool is unnecessary in stage 1—the writer is single-threaded, while reads run on the same
/// blocking executor.
pub struct SqliteStore {
    conn: Connection,
    append_history: Option<(iaam_core::ids::OwnerId, Vec<iaam_core::event::Event>)>,
    append_aliases: std::cell::RefCell<Option<Vec<reference::AliasRecord>>>,
}

impl SqliteStore {
    /// Opens the database file and applies migrations.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        let conn = Connection::open(path)?;
        Self::prepare(conn)
    }

    /// Opens an existing database file and applies migrations, and never
    /// creates one.
    ///
    /// SQLite's create-if-missing open ([`Self::open`]) would answer a
    /// command whose database is simply somewhere else with a brand-new
    /// empty database under the default path — a lost portfolio made of
    /// silence. Only one command in the product may create a database;
    /// every other caller opens with this and receives
    /// [`StoreError::DatabaseMissing`], naming the place it looked at. The
    /// flags say `READ_WRITE` without `CREATE` so that even a race with the
    /// file's deletion cannot make SQLite manufacture an empty one. The
    /// command-facing refusal lives with the commands, which know the
    /// command that creates.
    pub fn open_existing(path: &Path) -> Result<Self, StoreError> {
        // One flag, not the default set: `READ_WRITE` without `CREATE` is
        // the whole contract. The `URI` flag of a default open would parse
        // `?` in an ordinary filename, and the store owns its connection
        // exclusively, so the extra mutex mode buys nothing here.
        let conn = Self::connect_existing(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        Self::prepare(conn)
    }

    /// Opens an existing database file for reading only, and never migrates it.
    ///
    /// A diagnostic keeps to the data it was handed: this open passes
    /// `READ_ONLY` without `CREATE` and without `URI`, so the file cannot be
    /// written or replaced, and the `query_only` pragma makes the connection
    /// itself refuse a write even if a caller disables the open flag's effect
    /// by mistake. Migrations are skipped because applying one writes.
    pub fn open_read_only(path: &Path) -> Result<Self, StoreError> {
        let conn = Self::connect_existing(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.pragma_update(None, "query_only", "ON")?;
        Ok(Self {
            conn,
            append_history: None,
            append_aliases: std::cell::RefCell::new(None),
        })
    }

    fn connect_existing(path: &Path, flags: OpenFlags) -> Result<Connection, StoreError> {
        // `metadata`, not `is_file`: `is_file` answers `false` for a
        // permission error too, and an existing portfolio behind one must
        // not be reported as absent.
        match std::fs::metadata(path) {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => {
                return Err(StoreError::DatabaseMissing {
                    path: path.display().to_string(),
                });
            }
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                return Err(StoreError::DatabaseMissing {
                    path: path.display().to_string(),
                });
            }
            Err(source) => {
                return Err(StoreError::DatabaseInaccessible {
                    path: path.display().to_string(),
                    source,
                });
            }
        }
        // Only the requested access mode, without CREATE and without URI
        // parsing: an ordinary filename holding `?` must stay a filename.
        Ok(Connection::open_with_flags(path, flags)?)
    }

    /// In-memory database. Needed by tests: a file-based database leaves
    /// residue in the test and makes tests dependent on one another.
    pub fn open_in_memory() -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory()?;
        Self::prepare(conn)
    }

    fn prepare(conn: Connection) -> Result<Self, StoreError> {
        // Set first, before anything touches the file: by default a locked database
        // returns SQLITE_BUSY at once, so the server starting and a CLI command run a
        // moment later turn a wait of milliseconds into a hard failure. Five seconds is
        // far longer than any write this program makes—the longest is migrating an empty
        // file—and short enough that a holder that is genuinely stuck is reported rather
        // than waited on forever.
        conn.busy_timeout(BUSY_TIMEOUT)?;
        // foreign_keys are disabled by default in SQLite: without this line
        // declared foreign keys are not checked at all.
        conn.pragma_update(None, "foreign_keys", "ON")?;
        // WAL: a reader does not block a writer. For a single user,
        // this is not about load, but about preventing a report from failing during a write.
        enable_wal(&conn)?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        let store = Self {
            conn,
            append_history: None,
            append_aliases: std::cell::RefCell::new(None),
        };
        schema::migrate(&store.conn)?;
        Ok(store)
    }

    /// The raw connection, unmediated by any typed method.
    ///
    /// Behind a test-only surface on purpose (spec §D6): append-only is a
    /// property of what this crate's API publishes, not of the file, and a
    /// production caller with the raw connection can write, update or delete
    /// any row this type's methods would otherwise refuse to. No in-process
    /// production code needs that — the one caller that used to reach for
    /// `connection_mut()` for transaction control (`iaam-app`'s owner-claim
    /// race guard) now uses [`Self::with_immediate_transaction`] instead,
    /// which cannot be used to bypass a write method's own checks. What
    /// remains is tests: setting up fixtures the public API has no
    /// constructor for, and probing invariants (row counts, fault injection)
    /// the public API does not report.
    #[must_use]
    #[cfg(any(test, feature = "test-support"))]
    pub const fn connection(&self) -> &Connection {
        &self.conn
    }

    /// See [`Self::connection`]: same reasoning, mutable access.
    #[must_use]
    #[cfg(any(test, feature = "test-support"))]
    pub const fn connection_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    /// Runs `work` inside one `BEGIN IMMEDIATE` transaction, committing on
    /// success and rolling back otherwise.
    ///
    /// For a caller outside this crate that needs to demarcate a transaction
    /// around several of this store's own typed calls — `iaam-app`'s
    /// owner-claim race guard is the one today (ADR-0003) — without reaching
    /// for the raw connection. `work` receives `&mut Self` rather than a
    /// borrowed `rusqlite::Transaction`: the guard's own work is itself a
    /// sequence of calls back into typed `SqliteStore` methods, and a
    /// `Transaction<'_>` borrows the connection in a way that would make that
    /// impossible. The transaction is therefore demarcated with explicit
    /// `BEGIN`/`COMMIT`/`ROLLBACK` statements rather than the `Transaction`
    /// type — the same trade `in_immediate_transaction` made before this
    /// method existed to replace it.
    ///
    /// `convert` turns this call's own transaction-control failure (opening,
    /// committing) into the caller's error type: this crate does not know
    /// `iaam-app`'s `AppError`, or any other caller's error type, so it
    /// cannot implement `From<StoreError>` for it.
    ///
    /// An unwind out of `work` is a rollback too (ADR 0042 point 3): the panic
    /// is caught only long enough to `ROLLBACK` and is then resumed, so a
    /// caller's panic still reaches it while the database returns to what it
    /// held before the transaction opened. The connection is left out of a
    /// transaction either way, so the store stays usable.
    pub fn with_immediate_transaction<T, E>(
        &mut self,
        convert: impl Fn(StoreError) -> E,
        work: impl FnOnce(&mut Self) -> Result<T, E>,
    ) -> Result<T, E> {
        self.append_history = None;
        *self.append_aliases.get_mut() = None;
        self.end_abandoned_transaction().map_err(&convert)?;
        self.conn
            .execute_batch("BEGIN IMMEDIATE")
            .map_err(|error| convert(error.into()))?;
        #[cfg(any(test, feature = "test-support"))]
        crate::fault::transaction_began();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(self)));
        self.append_history = None;
        *self.append_aliases.get_mut() = None;
        match outcome {
            Ok(Ok(value)) => {
                #[cfg(any(test, feature = "test-support"))]
                crate::fault::transaction_point(crate::fault::BEFORE_COMMIT);
                match self.conn.execute_batch("COMMIT") {
                    Ok(()) => {
                        #[cfg(any(test, feature = "test-support"))]
                        crate::fault::transaction_point(crate::fault::AFTER_COMMIT);
                        Ok(value)
                    }
                    Err(error) => {
                        let _ = self.conn.execute_batch("ROLLBACK");
                        Err(convert(error.into()))
                    }
                }
            }
            Ok(Err(error)) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(error)
            }
            Err(payload) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                std::panic::resume_unwind(payload)
            }
        }
    }

    /// Return the connection to autocommit before a new transaction begins.
    ///
    /// SQLite refuses `BEGIN` inside a transaction, and ignoring that refusal
    /// would leave the connection inside the abandoned one: every later `BEGIN`
    /// fails the same way and nothing outside it can ever commit. So an open
    /// transaction found here is rolled back first, and that is logged at error
    /// level — no caller of [`Self::with_immediate_transaction`] should leave
    /// one open, and a run that does has lost work the log must account for.
    ///
    /// A `ROLLBACK` that itself fails is returned rather than swallowed: the
    /// connection is then in a state nothing asked for, and running the caller's
    /// work inside somebody else's transaction is the worse answer.
    fn end_abandoned_transaction(&mut self) -> Result<(), StoreError> {
        if self.conn.is_autocommit() {
            return Ok(());
        }
        tracing::error!(
            "the connection was inside a transaction when another was begun: rolling it back \
             first, because BEGIN inside a transaction is refused and the connection would \
             otherwise stay inside the abandoned one"
        );
        self.conn.execute_batch("ROLLBACK")?;
        Ok(())
    }

    /// Refuse a write that only makes sense inside the caller's transaction.
    ///
    /// The `*_within` methods exist for one caller: a scenario's closure, run
    /// by [`Self::with_immediate_transaction`], where the whole request is one
    /// transaction (ADR 0042 point 1). Called with no transaction open they
    /// would run in autocommit and commit each statement on its own, which is
    /// the second way to publish this branch closed — so the refusal is here,
    /// where the method meets the connection, rather than in a doc comment.
    pub(crate) fn require_transaction(&self, method: &'static str) -> Result<(), StoreError> {
        if self.conn.is_autocommit() {
            return Err(StoreError::NoTransaction { method });
        }
        Ok(())
    }

    /// Sets the connection's busy-wait budget.
    ///
    /// Exists for the same caller as [`Self::with_immediate_transaction`]:
    /// the owner-claim race guard raises the wait budget just before entering
    /// the transaction, so the loser of the race waits for the winner rather
    /// than failing at once with `SQLITE_BUSY`.
    pub fn set_busy_timeout(&mut self, timeout: Duration) -> Result<(), StoreError> {
        self.conn.busy_timeout(timeout).map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_recorded_moment_is_a_parsable_utc_timestamp() {
        // An empty string and arbitrary text in `created_at` are indistinguishable
        // from “field is missing”: the timestamp must be parsed back.
        let stamp = now();
        let parsed = OffsetDateTime::parse(&stamp, &Rfc3339).expect("timestamp parses back");
        assert!(stamp.ends_with('Z'), "timestamp is written in UTC: {stamp}");
        assert!(
            parsed.year() >= 2025,
            "timestamp is not from a previous century: {stamp}"
        );
    }

    /// A commit SQLite refuses is rolled back and returned, and the connection
    /// is out of the transaction: the caller learns the work did not land and
    /// can run the next one.
    ///
    /// `defer_foreign_keys` postpones the check to the commit, which is the one
    /// way the transaction's `COMMIT` fails where none of its statements did.
    #[test]
    fn a_refused_commit_is_rolled_back_and_reported() {
        let mut store = SqliteStore::open_in_memory().expect("in-memory database");
        let outcome: Result<(), StoreError> = store.with_immediate_transaction(
            |error| error,
            |store| {
                store
                    .connection()
                    .execute_batch("PRAGMA defer_foreign_keys = ON")?;
                store.connection().execute(
                    "INSERT INTO price_observations
                         (instrument_id, board, session, trade_date, kind, source_id,
                          observed_at, price, currency, quotation_basis, basis_evidence,
                          executability, raw_hash, sync_run_id)
                     VALUES ('missing-instrument', 'TQBR', 1, '2026-08-03', 'close',
                             'moex-iss', '2026-08-03T09:00:00Z', '100.00', 'RUB',
                             'money_per_unit', 'test:refused-commit', 'executable',
                             'raw', 'missing-run')",
                    [],
                )?;
                Ok(())
            },
        );

        let error = outcome.expect_err("the deferred foreign key fails the commit");
        assert!(
            matches!(&error, StoreError::Sqlite(source) if source.to_string().contains("FOREIGN KEY")),
            "the commit's own refusal is kept: {error}"
        );
        assert!(
            store.connection().is_autocommit(),
            "the connection is out of the refused transaction"
        );
        let written: i64 = store
            .connection()
            .query_row("SELECT COUNT(*) FROM price_observations", [], |row| {
                row.get(0)
            })
            .expect("row count");
        assert_eq!(written, 0, "the rolled-back row is not there");
    }

    #[test]
    fn open_existing_keeps_the_cause_when_the_database_cannot_be_reached() {
        use std::os::unix::fs::PermissionsExt;
        let parent = std::env::temp_dir().join(format!(
            "iaam-store-open-existing-blocked-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&parent).unwrap();
        let path = parent.join("iaam.sqlite");
        drop(SqliteStore::open(&path).unwrap());
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o000)).unwrap();

        let result = SqliteStore::open_existing(&path);

        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir_all(&parent).unwrap();
        match result {
            Err(StoreError::DatabaseInaccessible {
                path: named,
                source,
            }) => {
                assert!(named.contains("iaam.sqlite"), "{named}");
                assert_eq!(source.kind(), std::io::ErrorKind::PermissionDenied);
            }
            Err(other) => panic!("the cause must be kept, got {other}"),
            Ok(_) => panic!("an unreachable database must not open"),
        }
    }

    #[test]
    fn open_existing_refuses_a_missing_database_and_creates_nothing() {
        let path = std::env::temp_dir().join(format!(
            "iaam-store-open-existing-{}.sqlite",
            uuid::Uuid::new_v4()
        ));

        let error = match SqliteStore::open_existing(&path) {
            Ok(_) => panic!("a missing database is refused, never created"),
            Err(error) => error,
        };

        let text = error.to_string();
        assert!(
            text.contains(&path.display().to_string()),
            "names the path: {text}"
        );
        assert!(
            matches!(error, StoreError::DatabaseMissing { .. }),
            "a missing file is missing, not unreachable: {text}"
        );
        assert!(!path.exists(), "the refused open must not create the file");
    }

    #[test]
    fn open_existing_reports_a_directory_in_the_databases_place_as_missing() {
        let path = std::env::temp_dir().join(format!(
            "iaam-store-open-existing-directory-{}.sqlite",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&path).unwrap();

        let result = SqliteStore::open_existing(&path);

        std::fs::remove_dir_all(&path).unwrap();
        assert!(
            matches!(result, Err(StoreError::DatabaseMissing { .. })),
            "a directory is not a database"
        );
    }

    #[test]
    fn open_existing_opens_a_database_open_created() {
        let path = std::env::temp_dir().join(format!(
            "iaam-store-open-existing-existing-{}.sqlite",
            uuid::Uuid::new_v4()
        ));
        drop(SqliteStore::open(&path).expect("creating open"));

        SqliteStore::open_existing(&path).expect("existing database opens");

        std::fs::remove_file(&path).expect("cleanup");
    }

    #[test]
    fn open_read_only_applies_no_migration_and_refuses_every_write() {
        let path = std::env::temp_dir().join(format!(
            "iaam-store-open-read-only-{}.sqlite",
            uuid::Uuid::new_v4()
        ));
        {
            let store = SqliteStore::open(&path).expect("creating open");
            store
                .connection()
                .execute_batch("CREATE TABLE fixture (value INTEGER NOT NULL) STRICT;")
                .expect("fixture table");
            store
                .connection()
                .execute("INSERT INTO fixture (value) VALUES (42)", [])
                .expect("fixture row");
        }
        let before = std::fs::read(&path).expect("read written file");
        let store = SqliteStore::open_read_only(&path).expect("read-only open");
        let query_only: bool = store
            .connection()
            .pragma_query_value(None, "query_only", |row| row.get(0))
            .expect("query_only");
        assert!(query_only, "the connection refuses writes by pragma");
        let value: i64 = store
            .connection()
            .query_row("SELECT value FROM fixture", [], |row| row.get(0))
            .expect("read");
        assert_eq!(value, 42);
        assert!(
            store
                .connection()
                .execute("DELETE FROM fixture", [])
                .is_err(),
            "a delete is refused"
        );
        // Prove the open flag independently of the connection pragma.
        store
            .connection()
            .pragma_update(None, "query_only", "OFF")
            .expect("pragma off");
        assert!(
            store
                .connection()
                .execute("DELETE FROM fixture", [])
                .is_err(),
            "the file itself is opened read-only"
        );
        drop(store);
        assert_eq!(std::fs::read(&path).expect("read after"), before);
        std::fs::remove_file(&path).expect("cleanup");
    }

    #[test]
    fn open_read_only_does_not_create_a_database() {
        let path = std::env::temp_dir().join(format!(
            "iaam-store-open-read-only-missing-{}.sqlite",
            uuid::Uuid::new_v4()
        ));
        let result = SqliteStore::open_read_only(&path);
        assert!(
            matches!(result, Err(StoreError::DatabaseMissing { .. })),
            "a missing file stays missing"
        );
        assert!(!path.exists());
    }
}
