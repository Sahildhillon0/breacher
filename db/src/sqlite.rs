//! [`SqliteStore`]: Breacher's sessions in one SQLite file (Stage 5).
//!
//! * One connection, owned by a dedicated thread: every call is sent to it as a job, so no
//!   blocking SQLite call ever runs on the async runtime. A dropped call's job still runs to the
//!   end, so a write is never left half-done; only a search nobody waits for is skipped.
//! * WAL mode and a busy timeout, so two Breacher instances can use the same file.
//! * Forward-only migrations embedded in the binary, tracked with `PRAGMA user_version`, each
//!   in its own transaction. A file with a newer schema is refused before anything is written; a
//!   record of a kind only a newer Breacher knows is noticed when its session is loaded.
//! * Messages and action records are stored as their exact JSON; only what is queried has a
//!   real column (D-054). Search is FTS5 over the text of `Content::Text` messages (D-055).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::channel::oneshot;
use rusqlite::{Connection, ErrorCode, OptionalExtension, TransactionBehavior, params};

use breacher_contracts::{
    AccountRef, AccountUsage, ActionRecord, Content, Engagement, EngagementId, EvidenceId, EvidenceItem, EvidenceKind,
    Message, NewEngagement, NewEvidence, NewSession, Role, SearchHit, SessionId, SessionInfo, SessionRecord, Store,
    StoreError, Timestamp, UsageRecord, WorkspaceInfo,
};

/// How long a write waits for another Breacher instance holding the database.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
/// How long to sleep between tries where SQLite doesn't wait by itself.
const BUSY_RETRY: Duration = Duration::from_millis(10);
/// At most this many sessions come back from one search.
const SEARCH_LIMIT: usize = 50;
/// Words of context in a search snippet.
const SNIPPET_WORDS: u32 = 12;

/// The schema, one forward-only step per entry. Step `n` (0-based) takes `user_version` from
/// `n` to `n + 1`. Never edit a released step; add a new one.
const MIGRATIONS: &[&str] = &[
    // 1: sessions, messages, action records, and the transcript index.
    "
    CREATE TABLE sessions (
        id            TEXT PRIMARY KEY,
        workspace     TEXT NOT NULL,     -- WorkspaceInfo as JSON
        account       TEXT NOT NULL,     -- AccountRef as JSON
        started_at    INTEGER NOT NULL,  -- ms since the epoch
        first_message TEXT               -- the first user text, for the session list
    );
    CREATE INDEX sessions_by_start ON sessions (started_at DESC);

    CREATE TABLE messages (
        seq        INTEGER PRIMARY KEY AUTOINCREMENT,  -- append order
        session_id TEXT NOT NULL REFERENCES sessions (id),
        text       TEXT,                               -- set for Content::Text only (searched)
        body       TEXT NOT NULL                       -- the Message as JSON, exactly as given
    );
    CREATE INDEX messages_by_session ON messages (session_id, seq);

    CREATE TABLE actions (
        seq        INTEGER PRIMARY KEY AUTOINCREMENT,
        session_id TEXT NOT NULL REFERENCES sessions (id),
        body       TEXT NOT NULL                       -- the ActionRecord as JSON
    );
    CREATE INDEX actions_by_session ON actions (session_id, seq);

    -- Case-insensitive word search (unicode61 folds case and, with 2, diacritics).
    CREATE VIRTUAL TABLE messages_fts USING fts5 (
        text, content = 'messages', content_rowid = 'seq', tokenize = 'unicode61 remove_diacritics 2'
    );
    -- Messages are append-only, so inserting is the only change to mirror.
    CREATE TRIGGER messages_fts_insert AFTER INSERT ON messages WHEN new.text IS NOT NULL BEGIN
        INSERT INTO messages_fts (rowid, text) VALUES (new.seq, new.text);
    END;
    ",
    // 2: each think step's usage, for per-account totals (D-103).
    "
    CREATE TABLE usage (
        seq        INTEGER PRIMARY KEY AUTOINCREMENT,
        session_id TEXT NOT NULL REFERENCES sessions (id),
        account    TEXT NOT NULL,                      -- the AccountRef as JSON, to group by
        body       TEXT NOT NULL                       -- the UsageRecord as JSON
    );
    CREATE INDEX usage_by_account ON usage (account);
    ",
    // 3: engagements (Stage 18, #19). The full Engagement is JSON in `body`; id and created_at are
    //    columns so a load is a point lookup and a list is newest-first.
    "
    CREATE TABLE engagements (
        id         TEXT PRIMARY KEY,
        created_at INTEGER NOT NULL,                   -- ms since the epoch
        body       TEXT NOT NULL                       -- the Engagement as JSON
    );
    CREATE INDEX engagements_by_created ON engagements (created_at DESC);
    ",
    // 4: the engagement a session works on; NULL for an ordinary one, and for every older one.
    "
    ALTER TABLE sessions ADD COLUMN engagement_id TEXT REFERENCES engagements (id);
    ",
    // 5: an engagement's evidence set (Stage 21, #24/#25). The EvidenceKind is JSON in `body`; the
    //    random id, engagement and time are columns. `seq` gives append order, like messages and
    //    actions, so the index loads an engagement's set oldest-first.
    "
    CREATE TABLE evidence (
        seq           INTEGER PRIMARY KEY AUTOINCREMENT,  -- append order
        id            TEXT NOT NULL UNIQUE,               -- the random EvidenceId
        engagement_id TEXT NOT NULL REFERENCES engagements (id),
        at            INTEGER NOT NULL,                   -- ms since the epoch
        body          TEXT NOT NULL                       -- the EvidenceKind as JSON
    );
    CREATE INDEX evidence_by_engagement ON evidence (engagement_id, seq);
    ",
];

/// The schema version this build writes.
fn latest() -> i64 {
    MIGRATIONS.len() as i64
}

type Job = Box<dyn FnOnce(&mut Connection) + Send>;

/// Each account's usage so far and the last `usage.seq` counted in it, by the account's JSON.
type Totals = HashMap<String, (i64, AccountUsage)>;

/// A [`Store`] in a SQLite file (or in memory, for tests).
pub struct SqliteStore {
    jobs: mpsc::Sender<Job>,
    /// Rows are only ever added, so a total needs only the rows after the last one it counted.
    totals: Arc<Mutex<Totals>>,
}

impl std::fmt::Debug for SqliteStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteStore").finish_non_exhaustive()
    }
}

impl SqliteStore {
    /// Opens the database at `path`, creating it (and its folder) if needed, and brings its
    /// schema up to date. On Unix a new file is readable by its owner only.
    ///
    /// A file that isn't a database, or is damaged, or was written by a newer Breacher, is an
    /// error naming the path; the file is left exactly as it was.
    pub async fn open(path: impl Into<PathBuf>) -> Result<Self, StoreError> {
        let path = path.into();
        Self::start(move || open_file(&path)).await
    }

    /// A private in-memory database, gone when the store is dropped.
    pub async fn in_memory() -> Result<Self, StoreError> {
        Self::start(|| {
            let mut conn = Connection::open_in_memory().map_err(backend)?;
            prepare(&mut conn, Path::new(":memory:"))?;
            Ok(conn)
        })
        .await
    }

    /// Starts the database thread, which opens the connection with `open` and then runs jobs
    /// until the store is dropped.
    async fn start(open: impl FnOnce() -> Result<Connection, StoreError> + Send + 'static) -> Result<Self, StoreError> {
        let (jobs, inbox) = mpsc::channel::<Job>();
        let (ready, opened) = oneshot::channel();
        std::thread::Builder::new()
            .name("breacher-db".into())
            .spawn(move || {
                let mut conn = match open() {
                    Ok(conn) => {
                        let _ = ready.send(Ok(()));
                        conn
                    }
                    Err(err) => {
                        let _ = ready.send(Err(err));
                        return;
                    }
                };
                while let Ok(job) = inbox.recv() {
                    job(&mut conn);
                }
            })
            .map_err(|err| StoreError::Backend(format!("could not start the database thread: {err}")))?;
        opened.await.map_err(|_| closed())??;
        Ok(Self { jobs, totals: Arc::default() })
    }

    /// Runs `f` on the database thread and waits for its answer.
    async fn call<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<T, StoreError> + Send + 'static,
    ) -> Result<T, StoreError> {
        let (reply, answer) = oneshot::channel();
        let job: Job = Box::new(move |conn| {
            let _ = reply.send(f(conn));
        });
        self.jobs.send(job).map_err(|_| closed())?;
        answer.await.map_err(|_| closed())?
    }

    /// Like [`call`](Self::call), for a read: skipped if the caller has gone before its turn
    /// comes, so searches replaced by a newer one don't hold up a turn's writes.
    async fn call_if_wanted<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<T, StoreError> + Send + 'static,
    ) -> Result<T, StoreError> {
        let (reply, answer) = oneshot::channel();
        let job: Job = Box::new(move |conn| {
            if !reply.is_canceled() {
                let _ = reply.send(f(conn));
            }
        });
        self.jobs.send(job).map_err(|_| closed())?;
        answer.await.map_err(|_| closed())?
    }
}

fn closed() -> StoreError {
    StoreError::Backend("the database thread stopped".into())
}

fn backend(err: rusqlite::Error) -> StoreError {
    StoreError::Backend(err.to_string())
}

fn json_err(err: serde_json::Error) -> StoreError {
    StoreError::Backend(format!("a stored record could not be read or written: {err}"))
}

/// A stored message or action that can't be read. Well-formed JSON that isn't a record this build
/// knows most likely has a kind of action or content added since: the schema version doesn't
/// change for those.
fn unknown_record(err: serde_json::Error) -> StoreError {
    if !err.is_data() {
        return json_err(err);
    }
    StoreError::Backend(format!(
        "this session holds a record this version of Breacher doesn't know, probably written by a newer Breacher. \
         It was left as it is; updating Breacher should open it ({err})"
    ))
}

/// Creates the file with owner-only permissions if it doesn't exist, then opens and prepares it.
fn open_file(path: &Path) -> Result<Connection, StoreError> {
    let shown = path.display();
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)
            .map_err(|err| StoreError::Backend(format!("could not create {}: {err}", dir.display())))?;
    }
    create_private(path).map_err(|err| StoreError::Backend(format!("could not create {shown}: {err}")))?;
    let mut conn =
        Connection::open(path).map_err(|err| StoreError::Backend(format!("could not open {shown}: {err}")))?;
    prepare(&mut conn, path)?;
    Ok(conn)
}

/// Creates an empty file readable by its owner only; an existing file is left untouched.
#[cfg(unix)]
fn create_private(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path) {
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        other => other.map(drop),
    }
}

/// Creates an empty file (it inherits the per-user data folder's permissions); an existing file
/// is left untouched.
#[cfg(not(unix))]
fn create_private(path: &Path) -> std::io::Result<()> {
    match std::fs::OpenOptions::new().write(true).create_new(true).open(path) {
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        other => other.map(drop),
    }
}

/// Checks the file is a database this build can use, then sets the connection up and migrates.
/// Nothing is written before the version check passes.
fn prepare(conn: &mut Connection, path: &Path) -> Result<(), StoreError> {
    let shown = path.display();
    conn.busy_timeout(BUSY_TIMEOUT).map_err(backend)?;
    let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0)).map_err(|err| {
        StoreError::Backend(format!(
            "{shown} can't be read as Breacher's history ({err}). It was left as it is; move it away to start a new history."
        ))
    })?;
    refuse_newer(version, path)?;
    use_wal(conn)?;
    conn.pragma_update(None, "synchronous", "NORMAL").map_err(backend)?;
    conn.pragma_update(None, "foreign_keys", true).map_err(backend)?;
    migrate(conn, path)
}

/// Switches the file to WAL mode. SQLite doesn't apply the busy timeout to this change, so another
/// instance setting up the same new file would make it fail at once: wait for that one here.
fn use_wal(conn: &Connection) -> Result<(), StoreError> {
    let start = Instant::now();
    loop {
        match conn.pragma_update_and_check(None, "journal_mode", "WAL", |_| Ok(())) {
            Err(err) if err.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) && start.elapsed() < BUSY_TIMEOUT => {
                std::thread::sleep(BUSY_RETRY);
            }
            done => return done.map_err(backend),
        }
    }
}

fn refuse_newer(version: i64, path: &Path) -> Result<(), StoreError> {
    if version > latest() {
        return Err(StoreError::Backend(format!(
            "{} was written by a newer Breacher (history format {version}; this one reads up to {}). \
             It was left as it is; update Breacher to use it.",
            path.display(),
            latest()
        )));
    }
    Ok(())
}

/// Applies every step the file hasn't had, each in its own transaction. The version is read
/// again inside the transaction, so two instances opening a new file at once migrate it once.
fn migrate(conn: &mut Connection, path: &Path) -> Result<(), StoreError> {
    loop {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(backend)?;
        let version: i64 = tx.pragma_query_value(None, "user_version", |row| row.get(0)).map_err(backend)?;
        refuse_newer(version, path)?;
        let Some(step) = usize::try_from(version).ok().and_then(|v| MIGRATIONS.get(v)) else {
            return Ok(());
        };
        tx.execute_batch(step)
            .map_err(|err| StoreError::Backend(format!("updating {} failed: {err}", path.display())))?;
        tx.pragma_update(None, "user_version", version + 1).map_err(backend)?;
        tx.commit().map_err(backend)?;
    }
}

fn not_found(id: &SessionId) -> StoreError {
    StoreError::NotFound(id.clone())
}

fn timestamp(value: i64) -> Timestamp {
    Timestamp(u64::try_from(value).unwrap_or_default())
}

fn millis(at: Timestamp) -> i64 {
    i64::try_from(at.0).unwrap_or(i64::MAX)
}

/// Milliseconds since the epoch, for an evidence item's capture time (its `at` is assigned by the
/// store, which [`NewEvidence`] does not carry).
fn now_millis() -> i64 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
}

/// One `sessions` row, its columns as in [`SESSION_COLUMNS`].
type SessionRow = (String, String, String, i64, Option<String>, Option<String>);

fn session_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRow> {
    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?))
}

fn session_info(
    (id, workspace, account, started_at, first_message, engagement): SessionRow,
) -> Result<SessionInfo, StoreError> {
    Ok(SessionInfo {
        id: SessionId::new(id),
        workspace: serde_json::from_str::<WorkspaceInfo>(&workspace).map_err(json_err)?,
        account: serde_json::from_str::<AccountRef>(&account).map_err(json_err)?,
        started_at: timestamp(started_at),
        first_message,
        engagement: engagement.map(EngagementId::new),
    })
}

const SESSION_COLUMNS: &str = "id, workspace, account, started_at, first_message, engagement_id";

/// A snippet made safe to draw on one line: control characters (newlines included) become
/// spaces, and runs of whitespace collapse.
fn one_line(snippet: &str) -> String {
    let spaced: String = snippet.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    spaced.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Turns what the user typed into an FTS5 query: every word must appear, the last one may be
/// the start of a word (so results follow typing), and nothing is read as FTS5 syntax.
fn fts_query(typed: &str) -> Option<String> {
    let words: Vec<String> =
        typed.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(|w| format!("\"{w}\"")).collect();
    let last = words.len().checked_sub(1)?;
    let mut query = words;
    query[last].push('*');
    Some(query.join(" "))
}

/// The snippets of the messages `best` names, by `seq`. Made only for these: a common word
/// matches nearly every message, and a snippet for each took most of a search's time.
/// The `+` keeps FTS5 from looking the rows up one by one, which would run the whole match again
/// for each.
fn snippets(conn: &Connection, query: &str, best: &[(i64, String)]) -> Result<HashMap<i64, String>, StoreError> {
    let wanted = best.iter().map(|(seq, _)| seq.to_string()).collect::<Vec<_>>().join(",");
    let mut statement = conn
        .prepare(&format!(
            "SELECT rowid, snippet(messages_fts, 0, '', '', '…', {SNIPPET_WORDS})
             FROM messages_fts WHERE messages_fts MATCH ?1 AND +rowid IN ({wanted})"
        ))
        .map_err(backend)?;
    let rows = statement.query_map([query], |row| Ok((row.get(0)?, row.get(1)?))).map_err(backend)?;
    rows.collect::<Result<_, _>>().map_err(backend)
}

#[async_trait]
impl Store for SqliteStore {
    async fn create_session(&self, new: NewSession) -> Result<SessionInfo, StoreError> {
        let workspace = serde_json::to_string(&new.workspace).map_err(json_err)?;
        let account = serde_json::to_string(&new.account).map_err(json_err)?;
        self.call(move |conn| {
            if let Some(engagement) = &new.engagement {
                conn.query_row("SELECT 1 FROM engagements WHERE id = ?1", [engagement.as_str()], |_| Ok(()))
                    .optional()
                    .map_err(backend)?
                    .ok_or_else(|| StoreError::EngagementNotFound(engagement.clone()))?;
            }
            let id: String = conn
                .query_row(
                    "INSERT INTO sessions (id, workspace, account, started_at, engagement_id)
                     VALUES (lower(hex(randomblob(8))), ?1, ?2, ?3, ?4) RETURNING id",
                    params![workspace, account, millis(new.started_at), new.engagement.as_ref().map(|e| e.as_str())],
                    |row| row.get(0),
                )
                .map_err(backend)?;
            Ok(SessionInfo {
                id: SessionId::new(id),
                workspace: new.workspace,
                account: new.account,
                started_at: new.started_at,
                first_message: None,
                engagement: new.engagement,
            })
        })
        .await
    }

    async fn load_session(&self, id: &SessionId) -> Result<SessionRecord, StoreError> {
        let id = id.clone();
        self.call(move |conn| {
            // One read transaction: the messages and actions are from the same moment.
            let tx = conn.transaction().map_err(backend)?;
            let row = tx
                .query_row(&format!("SELECT {SESSION_COLUMNS} FROM sessions WHERE id = ?1"), [id.as_str()], session_row)
                .optional()
                .map_err(backend)?
                .ok_or_else(|| not_found(&id))?;
            let info = session_info(row)?;
            let mut messages = Vec::new();
            let mut query =
                tx.prepare("SELECT body FROM messages WHERE session_id = ?1 ORDER BY seq").map_err(backend)?;
            for body in query.query_map([id.as_str()], |row| row.get::<_, String>(0)).map_err(backend)? {
                messages.push(serde_json::from_str::<Message>(&body.map_err(backend)?).map_err(unknown_record)?);
            }
            let mut actions = Vec::new();
            let mut query =
                tx.prepare("SELECT body FROM actions WHERE session_id = ?1 ORDER BY seq").map_err(backend)?;
            for body in query.query_map([id.as_str()], |row| row.get::<_, String>(0)).map_err(backend)? {
                actions.push(serde_json::from_str::<ActionRecord>(&body.map_err(backend)?).map_err(unknown_record)?);
            }
            Ok(SessionRecord { info, messages, actions })
        })
        .await
    }

    async fn append_message(&self, id: &SessionId, message: Message) -> Result<(), StoreError> {
        let id = id.clone();
        let body = serde_json::to_string(&message).map_err(json_err)?;
        let text = match message.content {
            Content::Text { text } => Some(text),
            _ => None,
        };
        let first = text.clone().filter(|_| message.role == Role::User);
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(backend)?;
            let added = tx
                .execute(
                    "INSERT INTO messages (session_id, text, body)
                     SELECT ?1, ?2, ?3 WHERE EXISTS (SELECT 1 FROM sessions WHERE id = ?1)",
                    params![id.as_str(), text, body],
                )
                .map_err(backend)?;
            if added == 0 {
                return Err(not_found(&id));
            }
            if let Some(first) = first {
                tx.execute(
                    "UPDATE sessions SET first_message = ?2 WHERE id = ?1 AND first_message IS NULL",
                    params![id.as_str(), first],
                )
                .map_err(backend)?;
            }
            tx.commit().map_err(backend)
        })
        .await
    }

    async fn append_action(&self, id: &SessionId, record: ActionRecord) -> Result<(), StoreError> {
        let id = id.clone();
        let body = serde_json::to_string(&record).map_err(json_err)?;
        self.call(move |conn| {
            let added = conn
                .execute(
                    "INSERT INTO actions (session_id, body)
                     SELECT ?1, ?2 WHERE EXISTS (SELECT 1 FROM sessions WHERE id = ?1)",
                    params![id.as_str(), body],
                )
                .map_err(backend)?;
            if added == 0 { Err(not_found(&id)) } else { Ok(()) }
        })
        .await
    }

    async fn list_sessions(&self) -> Result<Vec<SessionInfo>, StoreError> {
        self.call(|conn| {
            let mut query = conn
                .prepare(&format!("SELECT {SESSION_COLUMNS} FROM sessions ORDER BY started_at DESC, rowid DESC"))
                .map_err(backend)?;
            let rows = query.query_map([], session_row).map_err(backend)?;
            rows.map(|row| session_info(row.map_err(backend)?)).collect()
        })
        .await
    }

    async fn record_usage(&self, id: &SessionId, record: UsageRecord) -> Result<(), StoreError> {
        let id = id.clone();
        let account = serde_json::to_string(&record.account).map_err(json_err)?;
        let body = serde_json::to_string(&record).map_err(json_err)?;
        self.call(move |conn| {
            let added = conn
                .execute(
                    "INSERT INTO usage (session_id, account, body)
                     SELECT ?1, ?2, ?3 WHERE EXISTS (SELECT 1 FROM sessions WHERE id = ?1)",
                    params![id.as_str(), account, body],
                )
                .map_err(backend)?;
            if added == 0 { Err(not_found(&id)) } else { Ok(()) }
        })
        .await
    }

    async fn usage_by_account(&self) -> Result<Vec<AccountUsage>, StoreError> {
        self.call(|conn| {
            let mut query = conn.prepare("SELECT body FROM usage ORDER BY seq").map_err(backend)?;
            let mut rows: Vec<AccountUsage> = Vec::new();
            for body in query.query_map([], |row| row.get::<_, String>(0)).map_err(backend)? {
                let record: UsageRecord = serde_json::from_str(&body.map_err(backend)?).map_err(json_err)?;
                let row = match rows.iter().position(|r| r.account == record.account) {
                    Some(i) => &mut rows[i],
                    None => {
                        rows.push(AccountUsage::new(record.account.clone()));
                        let last = rows.len() - 1;
                        &mut rows[last]
                    }
                };
                row.add(record.usage.as_ref());
            }
            rows.sort_by_cached_key(|row| row.account.to_string());
            Ok(rows)
        })
        .await
    }

    async fn usage_of_account(&self, account: &AccountRef) -> Result<AccountUsage, StoreError> {
        let account = account.clone();
        let key = serde_json::to_string(&account).map_err(json_err)?;
        let totals = self.totals.clone();
        self.call(move |conn| {
            let mut totals = totals.lock().unwrap();
            let (mut seen, mut total) = totals.get(&key).cloned().unwrap_or((0, AccountUsage::new(account)));
            let mut query = conn
                .prepare("SELECT seq, body FROM usage WHERE account = ?1 AND seq > ?2 ORDER BY seq")
                .map_err(backend)?;
            let rows = query
                .query_map(params![key, seen], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)))
                .map_err(backend)?;
            for row in rows {
                let (seq, body) = row.map_err(backend)?;
                let record: UsageRecord = serde_json::from_str(&body).map_err(json_err)?;
                total.add(record.usage.as_ref());
                seen = seq;
            }
            totals.insert(key, (seen, total.clone()));
            Ok(total)
        })
        .await
    }

    async fn usage_of_session(&self, id: &SessionId) -> Result<Vec<AccountUsage>, StoreError> {
        let id = id.clone();
        self.call(move |conn| {
            let mut query =
                conn.prepare("SELECT body FROM usage WHERE session_id = ?1 ORDER BY seq").map_err(backend)?;
            let mut records: Vec<UsageRecord> = Vec::new();
            for body in query.query_map(params![id.as_str()], |row| row.get::<_, String>(0)).map_err(backend)? {
                records.push(serde_json::from_str(&body.map_err(backend)?).map_err(json_err)?);
            }
            Ok(AccountUsage::per_account(&records))
        })
        .await
    }

    /// Best match first, one hit per session (its best-matching message).
    async fn search(&self, query: &str) -> Result<Vec<SearchHit>, StoreError> {
        let Some(query) = fts_query(query) else { return Ok(Vec::new()) };
        self.call_if_wanted(move |conn| {
            // One read transaction: both steps see the same messages.
            let tx = conn.transaction().map_err(backend)?;
            let mut ranked = tx
                .prepare(
                    "SELECT m.seq, m.session_id
                     FROM messages_fts JOIN messages m ON m.seq = messages_fts.rowid
                     WHERE messages_fts MATCH ?1 ORDER BY rank",
                )
                .map_err(backend)?;
            let rows = ranked
                .query_map([&query], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)))
                .map_err(backend)?;
            let mut best: Vec<(i64, String)> = Vec::new();
            for row in rows {
                let (seq, session) = row.map_err(backend)?;
                if best.iter().any(|(_, found)| *found == session) {
                    continue;
                }
                best.push((seq, session));
                if best.len() == SEARCH_LIMIT {
                    break;
                }
            }
            let mut texts = snippets(&tx, &query, &best)?;
            let hits = best
                .into_iter()
                .filter_map(|(seq, session)| {
                    let snippet = one_line(&texts.remove(&seq)?);
                    Some(SearchHit { session: SessionId::new(session), snippet })
                })
                .collect();
            Ok(hits)
        })
        .await
    }

    async fn create_engagement(&self, new: NewEngagement) -> Result<Engagement, StoreError> {
        self.call(move |conn| {
            let tx = conn.transaction().map_err(backend)?;
            // The id comes from the database, like a session's, so two users never share one.
            let id: String = tx
                .query_row(
                    "INSERT INTO engagements (id, created_at, body)
                     VALUES (lower(hex(randomblob(8))), ?1, '') RETURNING id",
                    params![millis(new.created_at)],
                    |row| row.get(0),
                )
                .map_err(backend)?;
            let engagement = Engagement {
                id: EngagementId::new(id.clone()),
                kind: new.kind,
                title: new.title,
                workspace: new.workspace,
                targets: new.targets,
                scope: new.scope,
                toolkit: new.toolkit,
                flag_format: new.flag_format,
                created_at: new.created_at,
            };
            let body = serde_json::to_string(&engagement).map_err(json_err)?;
            tx.execute("UPDATE engagements SET body = ?1 WHERE id = ?2", params![body, id]).map_err(backend)?;
            tx.commit().map_err(backend)?;
            Ok(engagement)
        })
        .await
    }

    async fn load_engagement(&self, id: &EngagementId) -> Result<Engagement, StoreError> {
        let id = id.clone();
        self.call(move |conn| {
            let body: Option<String> = conn
                .query_row("SELECT body FROM engagements WHERE id = ?1", params![id.as_str()], |row| row.get(0))
                .optional()
                .map_err(backend)?;
            match body {
                Some(body) => serde_json::from_str(&body).map_err(json_err),
                None => Err(StoreError::EngagementNotFound(id)),
            }
        })
        .await
    }

    async fn list_engagements(&self) -> Result<Vec<Engagement>, StoreError> {
        self.call(move |conn| {
            let mut query = conn.prepare("SELECT body FROM engagements ORDER BY created_at DESC").map_err(backend)?;
            let mut out = Vec::new();
            for body in query.query_map([], |row| row.get::<_, String>(0)).map_err(backend)? {
                out.push(serde_json::from_str(&body.map_err(backend)?).map_err(json_err)?);
            }
            Ok(out)
        })
        .await
    }

    async fn update_engagement(&self, engagement: &Engagement) -> Result<(), StoreError> {
        let body = serde_json::to_string(engagement).map_err(json_err)?;
        let id = engagement.id.clone();
        self.call(move |conn| {
            let changed = conn
                .execute("UPDATE engagements SET body = ?1 WHERE id = ?2", params![body, id.as_str()])
                .map_err(backend)?;
            if changed == 0 {
                return Err(StoreError::EngagementNotFound(id));
            }
            Ok(())
        })
        .await
    }

    async fn append_evidence(&self, new: NewEvidence) -> Result<EvidenceItem, StoreError> {
        let NewEvidence { engagement, kind } = new;
        let body = serde_json::to_string(&kind).map_err(json_err)?;
        let at = Timestamp(u64::try_from(now_millis()).unwrap_or_default());
        self.call(move |conn| {
            conn.query_row("SELECT 1 FROM engagements WHERE id = ?1", [engagement.as_str()], |_| Ok(()))
                .optional()
                .map_err(backend)?
                .ok_or_else(|| StoreError::EngagementNotFound(engagement.clone()))?;
            // The id comes from the database, like an engagement's, so two users never share one.
            let id: String = conn
                .query_row(
                    "INSERT INTO evidence (id, engagement_id, at, body)
                     VALUES (lower(hex(randomblob(8))), ?1, ?2, ?3) RETURNING id",
                    params![engagement.as_str(), millis(at), body],
                    |row| row.get(0),
                )
                .map_err(backend)?;
            Ok(EvidenceItem { id: EvidenceId::new(id), engagement, kind, at })
        })
        .await
    }

    async fn load_evidence(&self, engagement: &EngagementId) -> Result<Vec<EvidenceItem>, StoreError> {
        let engagement = engagement.clone();
        self.call(move |conn| {
            let mut query = conn
                .prepare("SELECT id, at, body FROM evidence WHERE engagement_id = ?1 ORDER BY seq")
                .map_err(backend)?;
            let rows = query
                .query_map([engagement.as_str()], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, String>(2)?))
                })
                .map_err(backend)?;
            let mut out = Vec::new();
            for row in rows {
                let (id, at, body) = row.map_err(backend)?;
                out.push(EvidenceItem {
                    id: EvidenceId::new(id),
                    engagement: engagement.clone(),
                    kind: serde_json::from_str::<EvidenceKind>(&body).map_err(json_err)?,
                    at: timestamp(at),
                });
            }
            Ok(out)
        })
        .await
    }
}

#[cfg(test)]
mod tests;
