//! Import sessions: observations accumulated before anything is committed.
//!
//! **Pre-journal state.** Nothing this module writes is a fact, and nothing it
//! writes reaches `events`. That is the line the whole design rests on: nothing
//! in the journal is provisional, and nothing provisional is in the journal.
//!
//! `payload`, `question`, `answer` and the two receipts are opaque JSON here,
//! exactly as a classification rule's matcher is (see [`crate::rules`]): the
//! store keeps them and the application reads them. It validates that they
//! parse, because a payload the application cannot read must not be written
//! silently.
//!
//! **A request is one transaction and a repeat of it is recognised.** The rows
//! of one intake, their questions and the answer the request gave are written
//! through this module inside one caller's transaction, and so are the answers,
//! the rule they minted and the stamps on the rows it settled; the answer each
//! request gave is kept beside what it wrote, so a caller repeating an identical
//! request after a lost response is answered rather than refused (ADR 0042
//! points 1 and 4).

use iaam_core::event::provenance::RawHash;
use iaam_core::ids::{
    AccountId, ClassificationRuleId, ImportId, ImportQuestionId, ImportSessionId, OwnerId, SourceId,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::{SqliteStore, StoreError, now};

/// Where a session is in its life.
///
/// It leaves `Open` once and never returns: committing writes facts that cannot
/// be unwritten, and abandoning is the owner saying the rows were wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    Open,
    Committed,
    Abandoned,
}

impl SessionState {
    /// Stored code. One place, so two tables cannot spell it differently.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Committed => "committed",
            Self::Abandoned => "abandoned",
        }
    }

    /// The code back, refusing anything that is not one of the three.
    ///
    /// An unknown code is an error rather than a default: a session silently
    /// read as `Open` because its state did not parse would accept observations
    /// after it was committed.
    fn parse(value: &str) -> Result<Self, StoreError> {
        match value {
            "open" => Ok(Self::Open),
            "committed" => Ok(Self::Committed),
            "abandoned" => Ok(Self::Abandoned),
            other => Err(StoreError::InvalidValue {
                field: "import session state",
                value: other.to_owned(),
            }),
        }
    }
}

/// A stored session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredSession {
    pub id: ImportSessionId,
    pub owner: OwnerId,
    pub state: SessionState,
    /// The account the declaration named, when it named one.
    ///
    /// Stored beside `source` and `import` rather than derived from them: both
    /// of those are one-way hashes of the account, so a session that kept only
    /// them could not say afterwards which account it was declared for — and
    /// therefore could not refuse a row for a different one.
    pub account: Option<AccountId>,
    pub source: Option<SourceId>,
    pub import: Option<ImportId>,
    pub opened_at: String,
    pub closed_at: Option<String>,
}

/// What the commit that closed a session answered, kept with the session.
///
/// Both halves are opaque here. `revision` is the application's stamp of the
/// reading the commit was planned from, and `receipt` is its answer; the store
/// neither mints nor reads either, exactly as it neither mints nor reads an
/// observation's payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredCommitReceipt {
    pub revision: String,
    pub receipt: String,
}

/// A session in a listing, with how much it holds.
///
/// Two counts, and not the rows themselves. A listing carrying the rows would
/// be a second rendering of what a session holds beside the one
/// `list_import_observations` already answers; the counts are what tells an
/// import still under way from one that is finished, and a number cannot
/// disagree with a row about what that row would become.
///
/// Counted in the statement that reads the sessions rather than by a query per
/// session: this listing returns every import the owner has ever run, and a
/// reader that must ask twice more per entry is a reader that does not ask.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredSessionSummary {
    pub session: StoredSession,
    /// How many lines the session holds, conclusive and observed together.
    ///
    /// `row_count` and not `rows`, for the reason the application publishes it
    /// under that name: a plural noun reads as the list of rows, and this is a
    /// number.
    pub row_count: usize,
    /// How many of its questions are still unanswered.
    pub unanswered: usize,
}

/// The standing rule the owner's own answer minted, and the version it was
/// minted at.
///
/// **One value and never two nullable columns' worth of fields.** A rule held
/// as something a caller can get half-right — an identifier with no version, a
/// version naming no rule — is a state with no truthful answer, and `iaam-r0qk`
/// is what it cost the last time one existed. The pair makes it
/// unrepresentable.
///
/// The version is the one that stood **when the rule was minted**, and it is the
/// only one that rule will ever carry: a version is the owner's decision number
/// in sequence, and an edit retires the rule and writes a new one under a new
/// identifier and the next number rather than raising the old one's. Recording
/// it beside the identifier is therefore not a guard against a number that
/// moves — it is what lets a reader say which decision of his filed the row
/// without consulting the rules, including once that rule has been retired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoredAnswerRule {
    pub rule: ClassificationRuleId,
    pub version: u32,
}

/// One submitted line held in a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredObservation {
    pub row: u32,
    pub row_key: Option<String>,
    /// Whether the caller submitted a conclusion rather than an observation.
    pub concluded: bool,
    pub payload: String,
    pub answer: Option<String>,
    /// The rule the owner's answer to this row minted, where it minted one.
    ///
    /// `None` on every row nobody answered, on every row whose answer
    /// generalised into nothing, and on every row recorded before the columns
    /// existed — nothing is back-filled, so silence here is silence and never a
    /// claim.
    pub answer_rule: Option<StoredAnswerRule>,
}

/// One row held in a session, with the answer its intake request gave.
///
/// The pair is what a repeat of the request is recognised by (`iaam-mkbfh.9.1`,
/// ADR 0042 point 4): the row carries the command — the payload it was written
/// from — and `receipt` carries what the first call answered, opaque JSON this
/// crate neither mints nor reads. A row with no answer is a row no request of
/// this build has answered yet, which is every row written before the column
/// existed; a caller that has no answer to give must build one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredHeldRow {
    pub observation: StoredObservation,
    /// What the request that wrote this row answered for it, as it answered it.
    pub receipt: Option<String>,
}

/// A question about to be written: its typed form, its alternatives, its wording.
///
/// The three travel together because they are one question. Passed separately
/// they are three strings whose order a caller can get wrong, and two of them
/// are JSON while the third is prose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewQuestion {
    pub question: String,
    pub alternatives: String,
    pub prompt: String,
}

/// One question put to the owner about one row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredQuestion {
    pub id: ImportQuestionId,
    pub session: ImportSessionId,
    pub row: u32,
    pub question: String,
    pub alternatives: String,
    pub prompt: String,
    pub asked_at: String,
    pub answered_at: Option<String>,
    pub answer: Option<String>,
    pub rule: Option<String>,
}

impl StoredQuestion {
    /// Whether the owner has answered it.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.answered_at.is_none()
    }
}

/// The control section a source printed for one account and currency.
///
/// Opaque to this crate in the same way a payload is: the store keeps the four
/// figures and the interval, and the application decides what they mean and what
/// they are compared with. What the store does enforce is the key — one section
/// per account and currency in a session — because two sections for one account
/// would let the assessment compare against whichever it read first.
///
/// Every figure is separately nullable, and NULL means «the source did not print
/// it», never zero (§4.9).
///
/// One type for both directions: nothing here is minted or derived by the store.
/// `stated_at` is on the table and not on this struct, because it is the store's
/// own clock reading and nothing above reads it — it is there for the same
/// reason `asked_at` is, so that a session can be looked at afterwards and told
/// in what order it was assembled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredControlFigures {
    pub account: String,
    pub currency: String,
    pub period_from: String,
    pub period_to: String,
    pub opening: Option<i64>,
    pub closing: Option<i64>,
    pub debit_turnover: Option<i64>,
    pub credit_turnover: Option<i64>,
}

impl SqliteStore {
    /// Open a session, or return the open one this declaration already has.
    ///
    /// Reuse rather than a second session, because two sessions over one
    /// declared import would split that statement's questions across two places
    /// and the owner would answer one of them.
    ///
    /// Recognition is keyed on the **whole** declaration and not on the import
    /// alone (iaam-zv54). A batch that declared a source and no label names no
    /// import, so keying on the import recognised nothing and opened a fresh
    /// session on every call — splitting one declaration's questions across as
    /// many sessions as the caller made calls, which is the very failure the
    /// reuse exists to prevent. A batch that declared nothing at all still gets
    /// a session of its own every time, and must: there is nothing to recognise
    /// it by.
    ///
    /// **No unique index guards the source-only case**, unlike
    /// `import_sessions_by_import`. It cannot be added: this behaviour has
    /// already produced databases holding several open sessions for one source,
    /// and a migration creating the index over them would refuse to apply and
    /// leave the store unopenable. The race it would close is closed anyway —
    /// the lookup and the insert share one `Immediate` transaction, so two
    /// concurrent opens serialise — and across processes the worst outcome is
    /// the state every such database is already in.
    ///
    /// `account` is stored and nothing here derives from it, and it is stored
    /// **as well as** `source` and `import` rather than instead of them: those
    /// two are what the journal is stamped with, and both are one-way hashes of
    /// this account together with the channel and the label.
    ///
    /// A reused session keeps the account it was opened with and **this
    /// argument is dropped**. What makes that sound is not a property of the
    /// import path or of the source path but of what it takes to be a key at
    /// all, so it is stated once on `standing_session`, the dispatch that
    /// chooses between them — including the single case where it is a tolerance
    /// rather than an equality.
    pub fn open_import_session(
        &mut self,
        owner: OwnerId,
        account: Option<AccountId>,
        source: Option<SourceId>,
        import: Option<ImportId>,
    ) -> Result<StoredSession, StoreError> {
        let transaction = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(existing) = standing_session(&transaction, owner, source, import)? {
            transaction.commit()?;
            return Ok(existing);
        }
        let session = StoredSession {
            id: ImportSessionId::new_random(),
            owner,
            state: SessionState::Open,
            account,
            source,
            import,
            opened_at: now(),
            closed_at: None,
        };
        transaction.execute(
            "INSERT INTO import_sessions
                 (id, owner, state, account, source, import, opened_at, closed_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL)",
            params![
                session.id.inner().to_string(),
                owner.inner().to_string(),
                session.state.code(),
                account.map(|id| id.inner().to_string()),
                source.map(|id| id.inner().to_string()),
                import.map(|id| id.inner().to_string()),
                session.opened_at,
            ],
        )?;
        transaction.commit()?;
        Ok(session)
    }

    /// One session of the owner's, by identifier.
    ///
    /// The owner is in the query rather than checked afterwards: an identifier
    /// is not an access right, and a session read without its owner lets anyone
    /// holding the identifier read someone else's import (§14).
    pub fn load_import_session(
        &self,
        owner: OwnerId,
        id: ImportSessionId,
    ) -> Result<Option<StoredSession>, StoreError> {
        self.conn
            .query_row(
                "SELECT id, state, account, source, import, opened_at, closed_at
                 FROM import_sessions WHERE owner = ?1 AND id = ?2",
                params![owner.inner().to_string(), id.inner().to_string()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, Option<String>>(6)?,
                    ))
                },
            )
            .optional()?
            .map(|row| session_from(owner, row))
            .transpose()
    }

    /// Every session of the owner's, newest first, with how much each holds.
    ///
    /// This is what makes a question survive the response that carried it: a
    /// caller that lost the response finds the session here and the question in
    /// it.
    ///
    /// The two counts are read in this statement rather than by a query per
    /// session, and that is what lets every reader of the listing have them.
    /// The action queue reads this list to find the imports still under way; a
    /// count it had to fetch per session would have been a count it fetched for
    /// none of them.
    pub fn list_import_sessions(
        &self,
        owner: OwnerId,
    ) -> Result<Vec<StoredSessionSummary>, StoreError> {
        let mut statement = self.conn.prepare(
            "SELECT s.id, s.state, s.account, s.source, s.import, s.opened_at, s.closed_at,
                    (SELECT COUNT(*) FROM import_observations o WHERE o.session = s.id),
                    (SELECT COUNT(*) FROM import_questions q
                      WHERE q.session = s.id AND q.answered_at IS NULL)
             FROM import_sessions s WHERE s.owner = ?1
             ORDER BY s.opened_at DESC, s.id",
        )?;
        let rows = statement.query_map([owner.inner().to_string()], |row| {
            Ok((
                (
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, Option<String>>(6)?,
                ),
                row.get::<_, i64>(7)?,
                row.get::<_, i64>(8)?,
            ))
        })?;
        let mut sessions = Vec::new();
        for row in rows {
            let (columns, row_count, unanswered) = row?;
            sessions.push(StoredSessionSummary {
                session: session_from(owner, columns)?,
                row_count: count_from(row_count, "import observation count")?,
                unanswered: count_from(unanswered, "unanswered import question count")?,
            });
        }
        Ok(sessions)
    }

    /// Add one submitted line, or return the row it already occupies.
    ///
    /// The row number is assigned in the same transaction as the insert, for the
    /// reason the journal's sequence is: separate "read the maximum" and "write"
    /// steps give two concurrent submissions one row number.
    ///
    /// A session that is no longer open refuses: an observation added after
    /// commit would sit in a session whose facts are already written and would
    /// never be written itself.
    ///
    /// **What the number counts, said here because this is where it is
    /// decided** (`iaam-f6y4`). `MAX(row) + 1` over this session makes it the
    /// row's position among what the session **took**, in submission order; the
    /// idempotent return above makes it stable across a re-reading of the same
    /// document. It is not a line of any file, and a record the reader refused
    /// never reaches this function — so the document's line and this number
    /// diverge by the refusals between them. The line is the `locator` the
    /// reading publishes; decision 0035 §4 is the whole of it.
    pub fn add_import_observation(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        row_key: Option<&str>,
        concluded: bool,
        payload: &str,
    ) -> Result<StoredObservation, StoreError> {
        check_json(payload, "observation payload")?;
        let transaction = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_open(&transaction, owner, session)?;
        if let Some(key) = row_key
            && let Some(existing) = observation_by_key(&transaction, session, key)?
        {
            transaction.commit()?;
            return Ok(existing.observation);
        }
        let stored = insert_observation(&transaction, session, row_key, concluded, payload)?;
        transaction.commit()?;
        Ok(stored.observation)
    }

    /// Hold one submitted line inside the caller's transaction, and say what
    /// answer the request that wrote it gave (`iaam-mkbfh.9.1`, ADR 0042
    /// point 4).
    ///
    /// The same row [`Self::add_import_observation`] writes, and the same
    /// idempotent answer for a key this session already holds — the row it
    /// occupies, unchanged — with one addition: the answer its request recorded,
    /// which the caller compares its own command against and gives back.
    ///
    /// **Inside the caller's transaction and nowhere else**: the row is one
    /// write of a request whose other writes are its question and its answer,
    /// and a commit of its own would leave a row whose request never finished
    /// (ADR 0042 point 1). Called with no transaction open it refuses, naming
    /// itself (`StoreError::NoTransaction`).
    pub fn hold_import_row_within(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        row_key: Option<&str>,
        concluded: bool,
        payload: &str,
    ) -> Result<StoredHeldRow, StoreError> {
        self.require_transaction("hold_import_row_within")?;
        check_json(payload, "observation payload")?;
        // The key is looked for **before the state is consulted**, and that is
        // the point of the method (ADR 0042 point 4): a request repeated after
        // its session was closed is still a repeat of a request that ran, and
        // the row it wrote is what answers it. Only a row this session does not
        // hold needs an open session.
        require_owner(&self.conn, owner, session)?;
        if let Some(key) = row_key
            && let Some(existing) = observation_by_key(&self.conn, session, key)?
        {
            return Ok(existing);
        }
        require_open(&self.conn, owner, session)?;
        insert_observation(&self.conn, session, row_key, concluded, payload)
    }

    /// Find a held row before resolving any mutable account reference.
    pub fn find_import_row(
        &self,
        owner: OwnerId,
        session: ImportSessionId,
        key: &str,
    ) -> Result<Option<StoredHeldRow>, StoreError> {
        require_owner(&self.conn, owner, session)?;
        observation_by_key(&self.conn, session, key)
    }

    /// Receipt for an import into this owner's session, open or closed.
    pub fn import_document_receipt(
        &self,
        owner: OwnerId,
        session: ImportSessionId,
        document_hash: &RawHash,
    ) -> Result<Option<String>, StoreError> {
        Ok(self
            .conn
            .query_row(
                "SELECT r.receipt FROM import_document_receipts r
             JOIN import_sessions s ON s.id = r.session
             WHERE s.owner = ?1 AND r.session = ?2 AND r.document_hash = ?3",
                params![
                    owner.inner().to_string(),
                    session.inner().to_string(),
                    document_hash.as_str()
                ],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Keep the first document answer together with its rows and account findings.
    pub fn record_import_document_receipt_within(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        document_hash: &RawHash,
        receipt: &str,
        unresolved: &[(String, u32)],
    ) -> Result<(), StoreError> {
        self.require_transaction("record_import_document_receipt_within")?;
        require_open(&self.conn, owner, session)?;
        check_json(receipt, "document intake answer")?;
        self.conn.execute(
            "INSERT INTO import_document_receipts (session, document_hash, receipt)
             VALUES (?1, ?2, ?3)",
            params![session.inner().to_string(), document_hash.as_str(), receipt],
        )?;
        crate::documents::replace_unresolved_accounts(
            &self.conn,
            owner,
            document_hash,
            session.inner(),
            unresolved,
        )?;
        #[cfg(any(test, feature = "test-support"))]
        crate::fault::write_completed();
        Ok(())
    }

    /// Keep the answer one intake request gave for one row.
    ///
    /// Written after the row it answers, in the same transaction, so a kill
    /// leaves neither a row whose request never answered it nor an answer to a
    /// row that is not there. `receipt` is opaque JSON, checked only for
    /// parsing, exactly as a payload is.
    ///
    /// **Inside the caller's transaction and nowhere else** for the reason
    /// [`Self::hold_import_row_within`] states.
    pub fn record_intake_receipt_within(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        row: u32,
        receipt: &str,
    ) -> Result<(), StoreError> {
        self.require_transaction("record_intake_receipt_within")?;
        check_json(receipt, "intake answer")?;
        require_open(&self.conn, owner, session)?;
        let updated = self.conn.execute(
            "UPDATE import_observations SET intake_receipt = ?3
              WHERE session = ?1 AND row = ?2",
            params![session.inner().to_string(), row, receipt],
        )?;
        if updated == 0 {
            return Err(StoreError::NotFound {
                what: "an import row",
                id: row.to_string(),
            });
        }
        #[cfg(any(test, feature = "test-support"))]
        crate::fault::write_completed();
        Ok(())
    }

    /// A session's lines in submission order.
    pub fn list_import_observations(
        &self,
        session: ImportSessionId,
    ) -> Result<Vec<StoredObservation>, StoreError> {
        let mut statement = self.conn.prepare(
            "SELECT row, row_key, concluded, payload, answer, answer_rule, answer_rule_version
             FROM import_observations WHERE session = ?1 ORDER BY row",
        )?;
        let rows = statement.query_map([session.inner().to_string()], |row| {
            Ok((
                StoredObservation {
                    row: row.get(0)?,
                    row_key: row.get(1)?,
                    concluded: row.get::<_, i64>(2)? != 0,
                    payload: row.get(3)?,
                    answer: row.get(4)?,
                    answer_rule: None,
                },
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<u32>>(6)?,
            ))
        })?;
        rows.map(|row| row.map_err(StoreError::from).and_then(with_answer_rule))
            .collect()
    }

    /// Record the question one row raises, or return the one it already raised.
    ///
    /// One question per row, enforced by the index rather than by the caller
    /// remembering: a row asked about twice would be answered twice, and the two
    /// answers could differ.
    pub fn record_import_question(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        row: u32,
        asking: &NewQuestion,
    ) -> Result<StoredQuestion, StoreError> {
        check_json(&asking.question, "question")?;
        check_json(&asking.alternatives, "question alternatives")?;
        let transaction = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_open(&transaction, owner, session)?;
        let stored = write_question(&transaction, session, row, asking)?;
        transaction.commit()?;
        Ok(stored)
    }

    /// The same question inside the caller's transaction (ADR 0042 point 1).
    ///
    /// The intake request writes one row and the question it raised in one
    /// transaction, so a kill leaves neither the row without its question nor a
    /// question about a row that is not there. The question a row already raised
    /// is returned unchanged, exactly as [`Self::record_import_question`] does:
    /// a repeat of a request that wrote it finds it here.
    ///
    /// **Inside the caller's transaction and nowhere else** for the reason
    /// [`Self::hold_import_row_within`] states.
    pub fn record_import_question_within(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        row: u32,
        asking: &NewQuestion,
    ) -> Result<StoredQuestion, StoreError> {
        self.require_transaction("record_import_question_within")?;
        check_json(&asking.question, "question")?;
        check_json(&asking.alternatives, "question alternatives")?;
        require_open(&self.conn, owner, session)?;
        write_question(&self.conn, session, row, asking)
    }

    /// A session's questions, in row order.
    pub fn list_import_questions(
        &self,
        session: ImportSessionId,
    ) -> Result<Vec<StoredQuestion>, StoreError> {
        let mut statement = self.conn.prepare(
            "SELECT id, row, question, alternatives, prompt, asked_at, answered_at, answer, rule
             FROM import_questions WHERE session = ?1 ORDER BY row",
        )?;
        let rows = statement.query_map([session.inner().to_string()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, u32>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<String>>(8)?,
            ))
        })?;
        let mut questions = Vec::new();
        for row in rows {
            let (id, row_number, question, alternatives, prompt, asked, answered, answer, rule) =
                row?;
            questions.push(StoredQuestion {
                id: ImportQuestionId(parse_uuid(&id, "import question")?),
                session,
                row: row_number,
                question,
                alternatives,
                prompt,
                asked_at: asked,
                answered_at: answered,
                answer,
                rule,
            });
        }
        Ok(questions)
    }

    /// Record the owner's answer on the question and on the row it is about.
    ///
    /// Both writes happen in one transaction: commit reads the observation and a
    /// question answered without its observation updated would be a session that
    /// looks settled and commits nothing.
    ///
    /// A question that is already answered is refused rather than overwritten.
    /// The owner changing their mind is a different act — the rule the first
    /// answer created is what carries it, and amending that rule replans the
    /// history it already classified.
    ///
    /// **The rule is not written here, and that is `iaam-77hk`.** It used to be:
    /// the caller created the standing rule first and passed its identifier in,
    /// so a failure of this call left the owner holding a rule for an answer no
    /// session shows — a rule whose origin he never sees, and which he cannot
    /// reach from the question that made it. The answer is the fact he gave and
    /// it is written first; what it generalised into is named afterwards by
    /// [`Self::attach_import_question_rule`].
    pub fn answer_import_question(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        question: ImportQuestionId,
        answer: &str,
    ) -> Result<StoredQuestion, StoreError> {
        check_json(answer, "answer")?;
        let transaction = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_open(&transaction, owner, session)?;
        let stored = write_answer(&transaction, session, question, answer)?;
        transaction.commit()?;
        Ok(stored)
    }

    /// The same answer inside the caller's transaction (ADR 0042 point 1).
    ///
    /// One answer request writes several answers — the row it addressed and
    /// every row its reach settled — the rule they generalised into and the
    /// rows that rule was stamped on. All of it in one transaction, so a kill
    /// leaves none of it, and the answer's own receipt is kept beside it
    /// (ADR 0042 point 4).
    ///
    /// **Inside the caller's transaction and nowhere else** for the reason
    /// [`Self::hold_import_row_within`] states.
    pub fn answer_import_question_within(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        question: ImportQuestionId,
        answer: &str,
    ) -> Result<StoredQuestion, StoreError> {
        self.require_transaction("answer_import_question_within")?;
        check_json(answer, "answer")?;
        require_open(&self.conn, owner, session)?;
        write_answer(&self.conn, session, question, answer)
    }
    /// Withdraw a retired rule's answer from an open session.
    ///
    /// The question and all observations this answer settled are mutable
    /// pre-journal state. They are cleared together so a later commit cannot
    /// claim that the withdrawn answer still filed a row. The rule itself is
    /// historical and remains retired; committed journal facts are outside this
    /// operation's boundary.
    pub fn withdraw_import_answer(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        question: ImportQuestionId,
    ) -> Result<StoredQuestion, StoreError> {
        let transaction = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_open(&transaction, owner, session)?;
        let rule: String = transaction
            .query_row(
                "SELECT rule FROM import_questions
                 WHERE session = ?1 AND id = ?2
                   AND answered_at IS NOT NULL AND rule IS NOT NULL",
                params![session.inner().to_string(), question.inner().to_string()],
                |row| row.get(0),
            )
            .map_err(|error| match error {
                rusqlite::Error::QueryReturnedNoRows => StoreError::NotFound {
                    what: "an answered import question with a standing rule",
                    id: question.inner().to_string(),
                },
                other => StoreError::from(other),
            })?;
        let shared = transaction
            .query_row(
                "SELECT id FROM import_questions
                 WHERE session = ?1 AND rule = ?2 AND id <> ?3
                 LIMIT 1",
                params![
                    session.inner().to_string(),
                    rule,
                    question.inner().to_string()
                ],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        if shared.is_some() {
            return Err(StoreError::AlreadyExists {
                what: "a second import question names the same minted rule",
            });
        }
        // The answer this request gave goes with it: a reopened question is
        // one a caller may answer again, and a receipt left standing would
        // answer the new request with the old answer (`iaam-mkbfh.9.1`,
        // ADR 0042 point 4).
        transaction.execute(
            "UPDATE import_questions
             SET answered_at = NULL, answer = NULL, rule = NULL, answer_receipt = NULL
             WHERE session = ?1 AND id = ?2",
            params![session.inner().to_string(), question.inner().to_string()],
        )?;
        transaction.execute(
            "UPDATE import_observations
             SET answer = NULL, answer_rule = NULL, answer_rule_version = NULL
             WHERE session = ?1
               AND (answer_rule = ?2 OR row = (
                   SELECT row FROM import_questions
                   WHERE session = ?1 AND id = ?3
               ))",
            params![
                session.inner().to_string(),
                rule,
                question.inner().to_string()
            ],
        )?;
        let stored =
            question_by_id(&transaction, session, question)?.ok_or(StoreError::NotFound {
                what: "an import question",
                id: question.inner().to_string(),
            })?;
        transaction.commit()?;
        Ok(stored)
    }

    /// Withdraw an unruled answer (and any sibling questions settled by the
    /// same receipt) inside the caller's transaction.
    ///
    /// Refuses unless the session is open, every named question is answered
    /// with `rule IS NULL`, and every corresponding observation has
    /// `answer_rule IS NULL`. Clears the questions' answer state and receipt
    /// together with their observations' answers so the caller can re-answer
    /// them in the same session without tripping the repeat-answer receipt.
    pub fn withdraw_unruled_import_answer_within(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        question: ImportQuestionId,
        settled: &[ImportQuestionId],
    ) -> Result<StoredQuestion, StoreError> {
        self.require_transaction("withdraw_unruled_import_answer_within")?;
        require_open(&self.conn, owner, session)?;
        let mut ids: std::collections::BTreeSet<ImportQuestionId> =
            settled.iter().copied().collect();
        ids.insert(question);
        let session_str = session.inner().to_string();
        let mut rows = Vec::with_capacity(ids.len());
        for id in &ids {
            let id_str = id.inner().to_string();
            let (row, answered_at, rule): (u32, Option<String>, Option<String>) = self
                .conn
                .query_row(
                    "SELECT row, answered_at, rule FROM import_questions
                     WHERE session = ?1 AND id = ?2",
                    params![&session_str, &id_str],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .map_err(|error| match error {
                    rusqlite::Error::QueryReturnedNoRows => StoreError::NotFound {
                        what: "an import question",
                        id: id_str.clone(),
                    },
                    other => StoreError::from(other),
                })?;
            if rule.is_some() {
                return Err(StoreError::AlreadyExists {
                    what: "the import question carries a standing rule",
                });
            }
            if answered_at.is_none() {
                return Err(StoreError::AlreadyExists {
                    what: "the import question is already open",
                });
            }
            let obs_rule: Option<String> = self
                .conn
                .query_row(
                    "SELECT answer_rule FROM import_observations
                     WHERE session = ?1 AND row = ?2",
                    params![&session_str, row],
                    |r| r.get(0),
                )
                .map_err(|error| match error {
                    rusqlite::Error::QueryReturnedNoRows => StoreError::NotFound {
                        what: "an import observation",
                        id: row.to_string(),
                    },
                    other => StoreError::from(other),
                })?;
            if obs_rule.is_some() {
                return Err(StoreError::AlreadyExists {
                    what: "an import observation is stamped with a standing rule",
                });
            }
            rows.push((*id, row));
        }
        for (id, row) in rows {
            let id_str = id.inner().to_string();
            let updated_q = self.conn.execute(
                "UPDATE import_questions
                 SET answered_at = NULL, answer = NULL, rule = NULL, answer_receipt = NULL
                 WHERE session = ?1 AND id = ?2
                   AND answered_at IS NOT NULL AND rule IS NULL",
                params![&session_str, &id_str],
            )?;
            if updated_q != 1 {
                return Err(StoreError::AlreadyExists {
                    what: "the import question changed while withdrawing",
                });
            }
            let updated_obs = self.conn.execute(
                "UPDATE import_observations
                 SET answer = NULL, answer_rule = NULL, answer_rule_version = NULL
                 WHERE session = ?1 AND row = ?2 AND answer_rule IS NULL",
                params![&session_str, row],
            )?;
            if updated_obs != 1 {
                return Err(StoreError::AlreadyExists {
                    what: "the import observation changed while withdrawing",
                });
            }
        }
        question_by_id(&self.conn, session, question)?.ok_or(StoreError::NotFound {
            what: "an import question",
            id: question.inner().to_string(),
        })
    }

    /// Name the standing rule an answer was generalised into.
    ///
    /// A second write rather than a column of [`Self::answer_import_question`],
    /// because the two facts are written by two different ports and only one of
    /// them is this store's: the rule lives behind `ClassificationRuleStore`.
    /// Since `iaam-mkbfh.9.1` the caller runs both inside one
    /// [`Self::attach_import_question_rule_within`]'s transaction (ADR 0042
    /// point 1), so no failure can leave a standing rule the question does not
    /// name — the order alone is what carries it for a caller that is not one
    /// transaction, and the answer is still durable before the rule exists.
    ///
    /// `answered_at IS NOT NULL AND rule IS NULL` is the condition, so this
    /// cannot invent a rule for an open question and cannot overwrite one
    /// already named. A question that no longer meets it is a `NotFound` for the
    /// same reason the answer's own update is: the row this call was told about
    /// is not the row it found.
    pub fn attach_import_question_rule(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        question: ImportQuestionId,
        rule: &str,
    ) -> Result<StoredQuestion, StoreError> {
        let transaction = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_open(&transaction, owner, session)?;
        let stored = name_question_rule(&transaction, session, question, rule)?;
        transaction.commit()?;
        Ok(stored)
    }

    /// The same naming inside the caller's transaction (ADR 0042 point 1).
    ///
    /// The rule an answer minted is written with the answer that minted it, so a
    /// kill cannot leave a standing rule whose question says the owner
    /// generalised nothing. **Inside the caller's transaction and nowhere
    /// else** for the reason [`Self::hold_import_row_within`] states.
    pub fn attach_import_question_rule_within(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        question: ImportQuestionId,
        rule: &str,
    ) -> Result<StoredQuestion, StoreError> {
        self.require_transaction("attach_import_question_rule_within")?;
        require_open(&self.conn, owner, session)?;
        name_question_rule(&self.conn, session, question, rule)
    }

    /// Stamp the rule one answer minted onto every row that answer settled.
    ///
    /// The observation and not the question, and that is decision §3.4. Commit
    /// reads the answer off the **observation**, so the rule has to be recorded
    /// where the answer already is. Attaching it to the sibling *questions*
    /// would carry it too, and it would change what the assessment says about
    /// each of them — a question that reported no recorded generalisation would
    /// start reporting one, and the owner would be told a dozen times that a
    /// rule was written from one answer.
    ///
    /// All the rows in one transaction, for the reason
    /// [`Self::state_import_control_figures`] writes a statement's sections
    /// together: the rows are one decision of his. Half of them stamped would
    /// split the group in two, and «show me everything this decision did» would
    /// answer with part of it.
    ///
    /// `answer IS NOT NULL AND answer_rule IS NULL` is the condition, the same
    /// one [`Self::attach_import_question_rule`] writes under and for the same
    /// reason: this may not invent a generalisation for a row nobody answered,
    /// and it may not overwrite one already recorded. A row that no longer meets
    /// it is a `NotFound`, and the refusal takes the whole call with it.
    ///
    /// The version is the caller's, taken at the moment the rule was minted, and
    /// it is deliberately not read back from the rule store at commit. Not
    /// because it could have changed — a rule keeps the version it was written
    /// under, since an edit retires it and writes a new rule with a new
    /// identifier — but because the pair the answer established is the whole of
    /// what this records. Reading it back would make the write depend on a rule
    /// the owner may since have retired.
    pub fn attach_import_answer_rule(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        rows: &[u32],
        rule: ClassificationRuleId,
        version: u32,
    ) -> Result<(), StoreError> {
        let transaction = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_open(&transaction, owner, session)?;
        stamp_answer_rule(&transaction, session, rows, rule, version)?;
        transaction.commit()?;
        Ok(())
    }

    /// The same stamping inside the caller's transaction (ADR 0042 point 1).
    ///
    /// The rows an answer settled are stamped with the rule it minted, and both
    /// are written with the answer, so a kill leaves either the whole decision
    /// or none of it. **Inside the caller's transaction and nowhere else** for
    /// the reason [`Self::hold_import_row_within`] states.
    pub fn attach_import_answer_rule_within(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        rows: &[u32],
        rule: ClassificationRuleId,
        version: u32,
    ) -> Result<(), StoreError> {
        self.require_transaction("attach_import_answer_rule_within")?;
        require_open(&self.conn, owner, session)?;
        stamp_answer_rule(&self.conn, session, rows, rule, version)
    }

    /// What the answer request that answered this question answered, as it
    /// answered it.
    ///
    /// An answer is recognised by the session and the question, so a repeat
    /// after a lost response finds the first answer here instead of being
    /// refused as «already answered» (`iaam-mkbfh.9.1`, ADR 0042 point 4).
    /// `None` on every question no answer request of this build has answered —
    /// a question still open, one answered before this column existed, and one
    /// in a session that is not this owner's (§14: the two read as one absence,
    /// exactly as [`Self::import_commit_receipt`] does). A caller that finds
    /// nothing has no first answer to give and says so.
    pub fn import_answer_receipt(
        &self,
        owner: OwnerId,
        session: ImportSessionId,
        question: ImportQuestionId,
    ) -> Result<Option<String>, StoreError> {
        self.conn
            .query_row(
                "SELECT q.answer_receipt
                   FROM import_questions q
                   JOIN import_sessions s ON s.id = q.session
                  WHERE s.owner = ?1 AND q.session = ?2 AND q.id = ?3",
                params![
                    owner.inner().to_string(),
                    session.inner().to_string(),
                    question.inner().to_string()
                ],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .map(Option::flatten)
            .map_err(StoreError::from)
    }

    /// Keep the answer one answer request gave, with the question it addressed.
    ///
    /// Written after the answers it describes, in the same transaction, so a
    /// kill leaves neither an answered question whose request recorded no answer
    /// nor an answer to a question nothing answered. `receipt` is opaque JSON,
    /// checked only for parsing, exactly as a payload is.
    ///
    /// **Inside the caller's transaction and nowhere else** for the reason
    /// [`Self::hold_import_row_within`] states.
    pub fn record_answer_receipt_within(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        question: ImportQuestionId,
        receipt: &str,
    ) -> Result<(), StoreError> {
        self.require_transaction("record_answer_receipt_within")?;
        check_json(receipt, "answer receipt")?;
        require_owner(&self.conn, owner, session)?;
        let updated = self.conn.execute(
            "UPDATE import_questions SET answer_receipt = ?3
              WHERE session = ?1 AND id = ?2",
            params![
                session.inner().to_string(),
                question.inner().to_string(),
                receipt,
            ],
        )?;
        if updated == 0 {
            return Err(StoreError::NotFound {
                what: "an import question",
                id: question.inner().to_string(),
            });
        }
        #[cfg(any(test, feature = "test-support"))]
        crate::fault::write_completed();
        Ok(())
    }

    /// Record what a source printed about itself, replacing what it printed
    /// before.
    ///
    /// Replacement rather than a second row, and rather than a refusal: a
    /// section already stated and stated again is a transcription corrected, and
    /// the correction is the figure the owner now wants checked. The alternative
    /// — refusing the second — would leave a session pinned to a typo with no
    /// way out but abandoning every row in it.
    ///
    /// All of a call's sections are written in one transaction. A statement's
    /// control section is one thing; half of it written and half refused would
    /// be compared against the rows as though the source had printed only half.
    ///
    /// A session that is no longer open refuses, exactly as adding a row does:
    /// figures stated after the commit would be compared against nothing and
    /// written nowhere.
    pub fn state_import_control_figures(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        figures: &[StoredControlFigures],
    ) -> Result<Vec<StoredControlFigures>, StoreError> {
        let transaction = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_open(&transaction, owner, session)?;
        let stated_at = now();
        for figure in figures {
            transaction.execute(
                "INSERT INTO import_control_figures
                     (session, account, currency, period_from, period_to,
                      opening, closing, debit_turnover, credit_turnover, stated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT (session, account, currency) DO UPDATE SET
                     period_from = excluded.period_from,
                     period_to = excluded.period_to,
                     opening = excluded.opening,
                     closing = excluded.closing,
                     debit_turnover = excluded.debit_turnover,
                     credit_turnover = excluded.credit_turnover,
                     stated_at = excluded.stated_at",
                params![
                    session.inner().to_string(),
                    figure.account,
                    figure.currency,
                    figure.period_from,
                    figure.period_to,
                    figure.opening,
                    figure.closing,
                    figure.debit_turnover,
                    figure.credit_turnover,
                    stated_at,
                ],
            )?;
        }
        let stated = control_figures(&transaction, session)?;
        transaction.commit()?;
        Ok(stated)
    }

    /// A session's control sections, in account and currency order.
    pub fn list_import_control_figures(
        &self,
        session: ImportSessionId,
    ) -> Result<Vec<StoredControlFigures>, StoreError> {
        control_figures(&self.conn, session)
    }

    /// The answer the commit that closed a session gave, or nothing.
    ///
    /// A commit is recognised by the session and by the revision its caller
    /// read, so a repeat after a lost response finds the first answer here and
    /// is not refused as «session not open» (ADR 0042 point 4). `revision` is
    /// the stamp the commit was planned from, written by the same statement that
    /// closed the session; `receipt` is opaque JSON, kept for
    /// [`Self::commit_import_session_within`]'s reason.
    ///
    /// `None` on every session that commit did not close — an open one, an
    /// abandoned one, and one committed before this column existed. A caller
    /// that finds nothing has no first answer to give and must say so.
    pub fn import_commit_receipt(
        &self,
        owner: OwnerId,
        session: ImportSessionId,
    ) -> Result<Option<StoredCommitReceipt>, StoreError> {
        let found: Option<(Option<String>, Option<String>)> = self
            .conn
            .query_row(
                "SELECT commit_revision, commit_receipt FROM import_sessions
                 WHERE owner = ?1 AND id = ?2",
                params![owner.inner().to_string(), session.inner().to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        match found {
            Some((Some(revision), Some(receipt))) => {
                Ok(Some(StoredCommitReceipt { revision, receipt }))
            }
            // A session with one column set and the other not cannot exist: both
            // are written by one statement. Reading it as «no receipt» would
            // answer a retried commit with a refusal it did not earn, so the
            // half-written pair is an error rather than an absence.
            Some((None, None)) | None => Ok(None),
            Some(_) => Err(StoreError::InvalidValue {
                field: "import commit receipt",
                value: session.inner().to_string(),
            }),
        }
    }

    /// Close a session as committed, recording what the commit answered.
    ///
    /// **Inside the caller's transaction and nowhere else**: the answer is
    /// written with the rows it describes, so a kill cannot leave a closed
    /// session whose commit wrote nothing, nor a commit whose answer was lost
    /// (ADR 0042 points 1 and 4). Called with no transaction open it refuses,
    /// naming itself (`StoreError::NoTransaction`).
    ///
    /// `revision` is the stamp the commit was planned from and `receipt` is the
    /// answer it gives, opaque JSON whose only property this crate checks is
    /// that it parses — the same rule a payload follows, and for the same
    /// reason: a receipt nothing above can read must not be written silently.
    ///
    /// Only an open session closes. The state is in the statement rather than
    /// read before it, as [`Self::close_import_session`] puts it there, so two
    /// writers cannot both close one session.
    pub fn commit_import_session_within(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        revision: &str,
        receipt: &str,
    ) -> Result<StoredSession, StoreError> {
        self.require_transaction("commit_import_session_within")?;
        if serde_json::from_str::<serde_json::Value>(receipt).is_err() {
            return Err(StoreError::InvalidValue {
                field: "import commit receipt",
                value: "a value that does not parse as JSON".to_owned(),
            });
        }
        let updated = self.conn.execute(
            "UPDATE import_sessions
                SET state = 'committed', closed_at = ?3,
                    commit_revision = ?4, commit_receipt = ?5
              WHERE owner = ?1 AND id = ?2 AND state = 'open'",
            params![
                owner.inner().to_string(),
                session.inner().to_string(),
                now(),
                revision,
                receipt,
            ],
        )?;
        if updated == 0 {
            return Err(StoreError::NotFound {
                what: "an open import session",
                id: session.inner().to_string(),
            });
        }
        #[cfg(any(test, feature = "test-support"))]
        crate::fault::write_completed();
        self.load_import_session(owner, session)?
            .ok_or(StoreError::NotFound {
                what: "an import session",
                id: session.inner().to_string(),
            })
    }

    /// Close a session, committed or abandoned.
    ///
    /// Only an open session closes, and the check is part of the same statement
    /// rather than a read before it: two concurrent calls would otherwise both
    /// see `open` and both close it, one of them as committed and one as
    /// abandoned.
    ///
    /// Abandoning leaves the session's rows exactly where they are and marks it.
    /// It does not read or write the journal — that is the property being kept —
    /// and it does not delete the observations either: what the owner rejected is
    /// worth being able to look at.
    pub fn close_import_session(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        state: SessionState,
    ) -> Result<StoredSession, StoreError> {
        if state == SessionState::Open {
            return Err(StoreError::InvalidValue {
                field: "import session state",
                value: state.code().to_owned(),
            });
        }
        let transaction = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let updated = transaction.execute(
            "UPDATE import_sessions SET state = ?3, closed_at = ?4
             WHERE owner = ?1 AND id = ?2 AND state = 'open'",
            params![
                owner.inner().to_string(),
                session.inner().to_string(),
                state.code(),
                now(),
            ],
        )?;
        if updated == 0 {
            return Err(StoreError::NotFound {
                what: "an open import session",
                id: session.inner().to_string(),
            });
        }
        transaction.commit()?;
        self.load_import_session(owner, session)?
            .ok_or(StoreError::NotFound {
                what: "an import session",
                id: session.inner().to_string(),
            })
    }
}

fn control_figures(
    conn: &Connection,
    session: ImportSessionId,
) -> Result<Vec<StoredControlFigures>, StoreError> {
    let mut statement = conn.prepare(
        "SELECT account, currency, period_from, period_to,
                opening, closing, debit_turnover, credit_turnover
         FROM import_control_figures WHERE session = ?1
         ORDER BY account, currency",
    )?;
    let rows = statement.query_map([session.inner().to_string()], |row| {
        Ok(StoredControlFigures {
            account: row.get(0)?,
            currency: row.get(1)?,
            period_from: row.get(2)?,
            period_to: row.get(3)?,
            opening: row.get(4)?,
            closing: row.get(5)?,
            debit_turnover: row.get(6)?,
            credit_turnover: row.get(7)?,
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(StoreError::from)
}

/// The session an import already has open, when it has one.
fn open_session_for_import(
    conn: &Connection,
    owner: OwnerId,
    import: ImportId,
) -> Result<Option<StoredSession>, StoreError> {
    conn.query_row(
        "SELECT id, state, account, source, import, opened_at, closed_at
         FROM import_sessions
         WHERE owner = ?1 AND import = ?2 AND state = 'open'",
        params![owner.inner().to_string(), import.inner().to_string()],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, Option<String>>(6)?,
            ))
        },
    )
    .optional()?
    .map(|row| session_from(owner, row))
    .transpose()
}

/// The open session one declared source has while naming no import.
///
/// Ordered oldest first and taken one at a time, unlike the lookup above: the
/// import case is unique by index, while this one is not and this behaviour has
/// left databases holding several. The oldest is the one that has been open
/// longest and therefore the one holding whatever has already been answered, so
/// picking it is what the refusal above it means to describe.
fn open_session_for_source(
    conn: &Connection,
    owner: OwnerId,
    source: SourceId,
) -> Result<Option<StoredSession>, StoreError> {
    conn.query_row(
        "SELECT id, state, account, source, import, opened_at, closed_at
         FROM import_sessions
         WHERE owner = ?1 AND source = ?2 AND import IS NULL AND state = 'open'
         ORDER BY opened_at, id
         LIMIT 1",
        params![owner.inner().to_string(), source.inner().to_string()],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, Option<String>>(6)?,
            ))
        },
    )
    .optional()?
    .map(|row| session_from(owner, row))
    .transpose()
}

/// The open session a declaration already has, whatever it declared.
///
/// One place, so the store and the scenario that refuses a half-imported
/// session cannot disagree about which session a declaration reaches. A
/// declaration naming an import is recognised by it; one naming only a source
/// is recognised by that; one naming neither is recognised by nothing, which is
/// the honest answer and not an oversight.
///
/// **What every arm here relies on: a key names an account.**
/// [`SqliteStore::open_import_session`] hands back the session this function
/// finds and drops the account it was given, which is only safe while two calls
/// producing one key cannot have named two accounts. Both keys carry that:
/// `SourceId::declared` hashes owner, account and channel, and
/// `ImportId::declared` hashes owner, account, channel and label, so one key is
/// one account. The same rule seen from the other side: a key derived from no
/// account — `SourceId::new_random()`, which the undeclared ingest path mints
/// per request — is a fresh value on every call, matches no stored session, and
/// therefore reuses nothing.
///
/// Stated on the dispatch and not once per arm on purpose. The import arm and
/// the source arm satisfy this for two different reasons that read like two
/// local arguments, and a third arm added below would have neither of them to
/// copy; what it has to satisfy is this one sentence, and reuse keyed on
/// anything that is not derived from an account would hand a caller a session
/// opened for a different one.
///
/// **One exception, and it is deliberate.** A session opened before
/// `0024_import_session_account.sql` stored no account, so this function can
/// hand a NULL-account session to a caller that did declare one — a caller that
/// followed the new rule reaching a session which structurally cannot check its
/// rows against an account, because the check is against what the session
/// recorded and it recorded nothing. That is the tolerance the migration chose:
/// such a session «keeps exactly the behaviour it was opened under rather than
/// acquiring a rule it never agreed to». It is bounded — the set of such
/// sessions is fixed and drains as they commit or are abandoned — and the
/// alternative is refusing an import over when the session it names happened to
/// be opened.
pub(crate) fn standing_session(
    conn: &Connection,
    owner: OwnerId,
    source: Option<SourceId>,
    import: Option<ImportId>,
) -> Result<Option<StoredSession>, StoreError> {
    match (source, import) {
        (_, Some(import)) => open_session_for_import(conn, owner, import),
        (Some(source), None) => open_session_for_source(conn, owner, source),
        (None, None) => Ok(None),
    }
}

/// Refuse to touch a session that is no longer open.
fn require_open(
    conn: &Connection,
    owner: OwnerId,
    session: ImportSessionId,
) -> Result<(), StoreError> {
    let state: Option<String> = conn
        .query_row(
            "SELECT state FROM import_sessions WHERE owner = ?1 AND id = ?2",
            params![owner.inner().to_string(), session.inner().to_string()],
            |row| row.get(0),
        )
        .optional()?;
    match state.as_deref() {
        Some("open") => Ok(()),
        // A missing session and a closed one produce one error: different
        // answers would tell an outsider that such a session exists.
        _ => Err(StoreError::NotFound {
            what: "an open import session",
            id: session.inner().to_string(),
        }),
    }
}

/// Refuse a session that is not this owner's, whatever state it is in.
///
/// The check [`require_open`] makes without the state: a row or an answer is
/// recognised on a session that has since been closed, because the request being
/// repeated wrote it while the session was open (`iaam-mkbfh.9.1`, ADR 0042
/// point 4) — but no owner reads another's (§14).
fn require_owner(
    conn: &Connection,
    owner: OwnerId,
    session: ImportSessionId,
) -> Result<(), StoreError> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM import_sessions WHERE owner = ?1 AND id = ?2",
            params![owner.inner().to_string(), session.inner().to_string()],
            |row| row.get(0),
        )
        .optional()?;
    match found {
        Some(_) => Ok(()),
        None => Err(StoreError::NotFound {
            what: "an import session",
            id: session.inner().to_string(),
        }),
    }
}

fn observation_by_key(
    conn: &Connection,
    session: ImportSessionId,
    key: &str,
) -> Result<Option<StoredHeldRow>, StoreError> {
    let found = conn
        .query_row(
            "SELECT row, row_key, concluded, payload, answer, answer_rule, answer_rule_version,
                    intake_receipt
             FROM import_observations WHERE session = ?1 AND row_key = ?2",
            params![session.inner().to_string(), key],
            |row| {
                Ok((
                    (
                        StoredObservation {
                            row: row.get(0)?,
                            row_key: row.get(1)?,
                            concluded: row.get::<_, i64>(2)? != 0,
                            payload: row.get(3)?,
                            answer: row.get(4)?,
                            answer_rule: None,
                        },
                        row.get::<_, Option<String>>(5)?,
                        row.get::<_, Option<u32>>(6)?,
                    ),
                    row.get::<_, Option<String>>(7)?,
                ))
            },
        )
        .optional()
        .map_err(StoreError::from)?;
    found
        .map(|((observation, rule, version), receipt)| {
            with_answer_rule((observation, rule, version)).map(|observation| StoredHeldRow {
                observation,
                receipt,
            })
        })
        .transpose()
}

/// Write one line, and report it as a row whose request has not answered it
/// yet.
///
/// The insert and the "which row number is next" read share the caller's
/// transaction, so two concurrent submissions cannot take one number. A caller
/// that must find a line its key already holds reads it first — the two callers
/// of this function do, and on a caller's transaction that read sees what the
/// same request already wrote (ADR 0042 point 2).
fn insert_observation(
    conn: &Connection,
    session: ImportSessionId,
    row_key: Option<&str>,
    concluded: bool,
    payload: &str,
) -> Result<StoredHeldRow, StoreError> {
    let used: Option<u32> = conn.query_row(
        "SELECT MAX(row) FROM import_observations WHERE session = ?1",
        [session.inner().to_string()],
        |row| row.get(0),
    )?;
    let stored = StoredObservation {
        row: used.map_or(1, |value| value.saturating_add(1)),
        row_key: row_key.map(str::to_owned),
        concluded,
        payload: payload.to_owned(),
        answer: None,
        // Nothing is minted at intake, and nothing is back-filled: a row names
        // a rule only once an answer of his has written one.
        answer_rule: None,
    };
    conn.execute(
        "INSERT INTO import_observations (session, row, row_key, concluded, payload, answer)
         VALUES (?1, ?2, ?3, ?4, ?5, NULL)",
        params![
            session.inner().to_string(),
            stored.row,
            stored.row_key,
            i64::from(concluded),
            stored.payload,
        ],
    )?;
    #[cfg(any(test, feature = "test-support"))]
    crate::fault::write_completed();
    Ok(StoredHeldRow {
        observation: stored,
        receipt: None,
    })
}

/// Write the question one row raises, or return the one it already raised.
fn write_question(
    conn: &Connection,
    session: ImportSessionId,
    row: u32,
    asking: &NewQuestion,
) -> Result<StoredQuestion, StoreError> {
    if let Some(existing) = question_for_row(conn, session, row)? {
        return Ok(existing);
    }
    let stored = StoredQuestion {
        id: ImportQuestionId::new_random(),
        session,
        row,
        question: asking.question.clone(),
        alternatives: asking.alternatives.clone(),
        prompt: asking.prompt.clone(),
        asked_at: now(),
        answered_at: None,
        answer: None,
        rule: None,
    };
    conn.execute(
        "INSERT INTO import_questions
             (id, session, row, question, alternatives, prompt, asked_at,
              answered_at, answer, rule)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, NULL, NULL)",
        params![
            stored.id.inner().to_string(),
            session.inner().to_string(),
            row,
            stored.question,
            stored.alternatives,
            stored.prompt,
            stored.asked_at,
        ],
    )?;
    #[cfg(any(test, feature = "test-support"))]
    crate::fault::write_completed();
    Ok(stored)
}

/// Record the owner's answer on one question and on the row it is about.
fn write_answer(
    conn: &Connection,
    session: ImportSessionId,
    question: ImportQuestionId,
    answer: &str,
) -> Result<StoredQuestion, StoreError> {
    let answered_at = now();
    let updated = conn.execute(
        "UPDATE import_questions SET answered_at = ?3, answer = ?4
         WHERE session = ?1 AND id = ?2 AND answered_at IS NULL",
        params![
            session.inner().to_string(),
            question.inner().to_string(),
            answered_at,
            answer,
        ],
    )?;
    if updated == 0 {
        return Err(StoreError::NotFound {
            what: "an unanswered import question",
            id: question.inner().to_string(),
        });
    }
    conn.execute(
        "UPDATE import_observations SET answer = ?3
         WHERE session = ?1
           AND row = (SELECT row FROM import_questions WHERE id = ?2)",
        params![
            session.inner().to_string(),
            question.inner().to_string(),
            answer,
        ],
    )?;
    let stored = question_by_id(conn, session, question)?.ok_or(StoreError::NotFound {
        what: "an import question",
        id: question.inner().to_string(),
    })?;
    #[cfg(any(test, feature = "test-support"))]
    crate::fault::write_completed();
    Ok(stored)
}

/// Name the standing rule an answered question was generalised into.
fn name_question_rule(
    conn: &Connection,
    session: ImportSessionId,
    question: ImportQuestionId,
    rule: &str,
) -> Result<StoredQuestion, StoreError> {
    let updated = conn.execute(
        "UPDATE import_questions SET rule = ?3
         WHERE session = ?1 AND id = ?2 AND answered_at IS NOT NULL AND rule IS NULL",
        params![
            session.inner().to_string(),
            question.inner().to_string(),
            rule,
        ],
    )?;
    if updated == 0 {
        return Err(StoreError::NotFound {
            what: "an answered import question without a rule",
            id: question.inner().to_string(),
        });
    }
    let stored = question_by_id(conn, session, question)?.ok_or(StoreError::NotFound {
        what: "an import question",
        id: question.inner().to_string(),
    })?;
    #[cfg(any(test, feature = "test-support"))]
    crate::fault::write_completed();
    Ok(stored)
}

/// Stamp the rule one answer minted onto every row that answer settled.
fn stamp_answer_rule(
    conn: &Connection,
    session: ImportSessionId,
    rows: &[u32],
    rule: ClassificationRuleId,
    version: u32,
) -> Result<(), StoreError> {
    for row in rows {
        let updated = conn.execute(
            "UPDATE import_observations SET answer_rule = ?3, answer_rule_version = ?4
             WHERE session = ?1 AND row = ?2
               AND answer IS NOT NULL AND answer_rule IS NULL",
            params![
                session.inner().to_string(),
                row,
                rule.inner().to_string(),
                version,
            ],
        )?;
        if updated == 0 {
            return Err(StoreError::NotFound {
                what: "an answered import row without a minted rule",
                id: row.to_string(),
            });
        }
        #[cfg(any(test, feature = "test-support"))]
        crate::fault::write_completed();
    }
    Ok(())
}

fn question_for_row(
    conn: &Connection,
    session: ImportSessionId,
    row: u32,
) -> Result<Option<StoredQuestion>, StoreError> {
    question_row(
        conn,
        session,
        "SELECT id, row, question, alternatives, prompt, asked_at, answered_at, answer, rule
         FROM import_questions WHERE session = ?1 AND row = ?2",
        params![session.inner().to_string(), row],
    )
}

fn question_by_id(
    conn: &Connection,
    session: ImportSessionId,
    id: ImportQuestionId,
) -> Result<Option<StoredQuestion>, StoreError> {
    question_row(
        conn,
        session,
        "SELECT id, row, question, alternatives, prompt, asked_at, answered_at, answer, rule
         FROM import_questions WHERE session = ?1 AND id = ?2",
        params![session.inner().to_string(), id.inner().to_string()],
    )
}

fn question_row(
    conn: &Connection,
    session: ImportSessionId,
    sql: &str,
    args: impl rusqlite::Params,
) -> Result<Option<StoredQuestion>, StoreError> {
    let row = conn
        .query_row(sql, args, |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, u32>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<String>>(8)?,
            ))
        })
        .optional()?;
    let Some((id, number, question, alternatives, prompt, asked, answered, answer, rule)) = row
    else {
        return Ok(None);
    };
    Ok(Some(StoredQuestion {
        id: ImportQuestionId(parse_uuid(&id, "import question")?),
        session,
        row: number,
        question,
        alternatives,
        prompt,
        asked_at: asked,
        answered_at: answered,
        answer,
        rule,
    }))
}

type SessionColumns = (
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    Option<String>,
);

fn session_from(owner: OwnerId, row: SessionColumns) -> Result<StoredSession, StoreError> {
    let (id, state, account, source, import, opened_at, closed_at) = row;
    Ok(StoredSession {
        id: ImportSessionId(parse_uuid(&id, "import session")?),
        owner,
        state: SessionState::parse(&state)?,
        account: account
            .as_deref()
            .map(|value| parse_uuid(value, "account"))
            .transpose()?
            .map(AccountId),
        source: source
            .as_deref()
            .map(|value| parse_uuid(value, "source"))
            .transpose()?
            .map(SourceId),
        import: import
            .as_deref()
            .map(|value| parse_uuid(value, "import"))
            .transpose()?
            .map(ImportId),
        opened_at,
        closed_at,
    })
}

/// A `COUNT(*)` as the application counts things.
///
/// An error rather than a saturating cast: SQLite counts in `i64` and this
/// crate hands out `usize`, and a count that did not fit would be published as
/// some other number — a session reported as holding no rows is exactly the
/// answer this listing exists to stop being wrong about.
fn count_from(value: i64, field: &'static str) -> Result<usize, StoreError> {
    usize::try_from(value).map_err(|_| StoreError::InvalidValue {
        field,
        value: value.to_string(),
    })
}

fn check_json(value: &str, field: &'static str) -> Result<(), StoreError> {
    serde_json::from_str::<serde_json::Value>(value)
        .map(|_| ())
        .map_err(|source| StoreError::RuleNotJson { field, source })
}

/// Put the two stored columns back together into the one value they are.
///
/// A rule with no version, or a version naming no rule, is a half-written row
/// this store never writes — both columns are set in one statement — so it is
/// refused here rather than handed on as a pair a reader has to second-guess.
fn with_answer_rule(
    (observation, rule, version): (StoredObservation, Option<String>, Option<u32>),
) -> Result<StoredObservation, StoreError> {
    let answer_rule = match (rule, version) {
        (None, None) => None,
        (Some(rule), Some(version)) => Some(StoredAnswerRule {
            rule: ClassificationRuleId(parse_uuid(&rule, "a minted classification rule")?),
            version,
        }),
        (rule, version) => {
            return Err(StoreError::InvalidValue {
                field: "answer_rule",
                value: format!("{rule:?} at version {version:?}"),
            });
        }
    };
    Ok(StoredObservation {
        answer_rule,
        ..observation
    })
}

fn parse_uuid(value: &str, what: &'static str) -> Result<uuid::Uuid, StoreError> {
    uuid::Uuid::parse_str(value).map_err(|_| StoreError::NotFound {
        what,
        id: value.to_owned(),
    })
}
