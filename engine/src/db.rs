use std::path::Path;

use rusqlite::Connection;

use crate::task::tree_summary;
use crate::{
    Error, NewTask, Placement, Query, Rollup, Sort, Status, StatusKind, StatusMove, Task, TaskMove,
    TaskSnapshot, task::SnapshotNode,
};

/// Runs inside the transaction `migrate` opens, so it has no BEGIN or
/// COMMIT of its own.
const MIGRATION_V1: &str = "
CREATE TABLE statuses (
  id            INTEGER PRIMARY KEY,
  label         TEXT    NOT NULL,
  kind          TEXT    NOT NULL,
  color         TEXT    NOT NULL,
  key           TEXT    NOT NULL,
  display_order INTEGER NOT NULL,
  is_default    INTEGER NOT NULL DEFAULT 0
);

INSERT INTO statuses (label, kind, color, key, display_order, is_default) VALUES
  ('Todo',      'open',      'gray',      't', 0, 1),
  ('Ready',     'open',      'cyan',      'r', 1, 0),
  ('Doing',     'open',      'yellow',    'd', 2, 0),
  ('Done',      'done',      'green',     'x', 3, 0),
  ('Cancelled', 'cancelled', 'dark_gray', 'c', 4, 0);

CREATE TABLE tasks (
  id            INTEGER PRIMARY KEY,
  parent_id     INTEGER REFERENCES tasks(id) ON DELETE CASCADE,
  display_order INTEGER NOT NULL,
  status_id     INTEGER NOT NULL REFERENCES statuses(id),
  title         TEXT    NOT NULL,
  due           TEXT,
  note          TEXT    NOT NULL DEFAULT '',
  created_at    TEXT    NOT NULL,
  updated_at    TEXT    NOT NULL
);
CREATE INDEX idx_tasks_parent ON tasks(parent_id, display_order);
PRAGMA user_version = 1;
";

/// Rebuilds both tables (SQLite's 12-step procedure, run with foreign keys
/// off by `migrate`):
/// - `id` becomes AUTOINCREMENT, so a deleted id is never handed out again
///   and history that names rows by id cannot hit a newer row. Copying the
///   rows sets `sqlite_sequence` to the highest id.
/// - `tasks.status_id` loses NOT NULL, so a task can be a plain category.
///
/// Like MIGRATION_V1, it runs inside `migrate`'s transaction.
const MIGRATION_V2: &str = "
CREATE TABLE statuses_v2 (
  id            INTEGER PRIMARY KEY AUTOINCREMENT,
  label         TEXT    NOT NULL,
  kind          TEXT    NOT NULL,
  color         TEXT    NOT NULL,
  key           TEXT    NOT NULL,
  display_order INTEGER NOT NULL,
  is_default    INTEGER NOT NULL DEFAULT 0
);
INSERT INTO statuses_v2 (id, label, kind, color, key, display_order, is_default)
  SELECT id, label, kind, color, key, display_order, is_default FROM statuses;

CREATE TABLE tasks_v2 (
  id            INTEGER PRIMARY KEY AUTOINCREMENT,
  parent_id     INTEGER REFERENCES tasks(id) ON DELETE CASCADE,
  display_order INTEGER NOT NULL,
  status_id     INTEGER REFERENCES statuses(id),
  title         TEXT    NOT NULL,
  due           TEXT,
  note          TEXT    NOT NULL DEFAULT '',
  created_at    TEXT    NOT NULL,
  updated_at    TEXT    NOT NULL
);
INSERT INTO tasks_v2 (id, parent_id, display_order, status_id, title, due, note, created_at, updated_at)
  SELECT id, parent_id, display_order, status_id, title, due, note, created_at, updated_at FROM tasks;

DROP TABLE tasks;
DROP TABLE statuses;
ALTER TABLE statuses_v2 RENAME TO statuses;
ALTER TABLE tasks_v2 RENAME TO tasks;
CREATE INDEX idx_tasks_parent ON tasks(parent_id, display_order);

-- Shared undo history: one linear list of steps for every process.
-- `session` identifies the process that made a step (ownership checks);
-- `actor` only labels it for display. `undone_by` is the session that
-- undid it. The CHECKs pin every value replay interprets.
CREATE TABLE undo_steps (
  id          INTEGER PRIMARY KEY AUTOINCREMENT,
  actor       TEXT    NOT NULL,
  session     TEXT    NOT NULL,
  description TEXT    NOT NULL,
  state       TEXT    NOT NULL CHECK (state IN ('done', 'undone')),
  undone_by   TEXT
);
-- One row change per entry: the operation and the row as it was before,
-- as JSON (NULL for an insert). Replay turns them into fixed SQL
-- templates, so nothing stored here is ever executed as SQL.
CREATE TABLE undo_log (
  seq     INTEGER PRIMARY KEY AUTOINCREMENT,
  step_id INTEGER NOT NULL REFERENCES undo_steps(id) ON DELETE CASCADE,
  op      TEXT    NOT NULL CHECK (op IN ('insert', 'update', 'delete')),
  tbl     TEXT    NOT NULL CHECK (tbl IN ('tasks', 'statuses')),
  rid     INTEGER NOT NULL,
  row     TEXT
);
CREATE INDEX undo_log_step ON undo_log(step_id, seq);
PRAGMA user_version = 2;
";

/// How many steps the shared history keeps; the oldest go first.
const HISTORY_LIMIT: i64 = 1000;

/// What an undo or redo just did, so the UI can show the change: name it in
/// a message and bring the touched tasks into view.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct UndoOutcome {
    /// Description of the original action, e.g. `delete "design the API"`.
    pub description: String,
    /// Ids of the task rows the replay touched (deduplicated). Some may no
    /// longer exist — undoing a create removes the task again.
    pub affected_task_ids: Vec<i64>,
    /// Who made the step, e.g. "tui" or "mcp:claude-code".
    pub actor: String,
    /// Whether this handle made the step itself.
    pub own: bool,
}

/// Everything the UI shows, read in one transaction so that statuses and
/// tasks always come from the same committed state, even while another
/// connection is writing. `non_exhaustive` so fields can be added in a
/// minor release; only the engine builds it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Snapshot {
    /// In display order, like [`Db::list_statuses`].
    pub statuses: Vec<Status>,
    /// Sibling groups contiguous and in display order, like [`Db::list_all`].
    pub tasks: Vec<Task>,
    pub default_status_id: i64,
}

/// An open undo sub-session (e.g. while a modal editor is showing). Only the
/// boundary lives here, in memory; a scope abandoned by a crash leaves the
/// stored history as ordinary steps.
struct UndoScope {
    /// Highest step id when the scope opened. Inside the scope, undo and
    /// redo only reach this session's steps above it.
    boundary: i64,
}

#[derive(Clone, Copy)]
enum Direction {
    Undo,
    Redo,
}

/// Whether a history call may replay a step another session made (undo)
/// or undid (redo).
#[derive(Clone, Copy)]
enum Permission {
    Anyone,
    OwnOnly,
}

/// The step an undo or redo targets.
struct HistoryStep {
    id: i64,
    actor: String,
    session: String,
    description: String,
    undone_by: Option<String>,
}

/// Why replaying a step stopped.
enum ReplayError {
    /// A row no longer matches the history (it is gone, or a restored id is
    /// taken), because something wrote without recording it.
    Diverged,
    Failed(Error),
}

impl From<rusqlite::Error> for ReplayError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Failed(err.into())
    }
}

pub struct Db {
    conn: Connection,
    /// Who this handle acts for, e.g. "tui" or "mcp:claude-code". Stored
    /// with every undo step, for display only.
    actor: String,
    /// Unique per open handle. Ownership checks ("is this my step?") compare
    /// sessions, never actors: two TUIs share an actor but not a session.
    session: String,
    // RefCell because the scope is interior to methods that take &self; the
    // connection is single-threaded anyway.
    undo_scope: std::cell::RefCell<Option<UndoScope>>,
}

impl Db {
    /// Opens the database at `path`, acting as `actor` (shown next to the
    /// undo steps this handle records).
    pub fn open(path: &Path, actor: &str) -> Result<Self, Error> {
        Self::init(Connection::open(path)?, actor)
    }

    pub fn open_in_memory(actor: &str) -> Result<Self, Error> {
        Self::init(Connection::open_in_memory()?, actor)
    }

    fn init(conn: Connection, actor: &str) -> Result<Self, Error> {
        // FK enforcement is per-connection opt-in in SQLite; the bundled build
        // happens to default it on, but we must not depend on that.
        conn.execute_batch("PRAGMA foreign_keys = ON")?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        migrate(&conn)?;
        // After migrate, so that refusing a newer schema leaves the file
        // untouched.
        enable_wal(&conn)?;
        create_undo_log(&conn)?;
        Ok(Self {
            conn,
            actor: actor.to_string(),
            session: new_session_id(),
            undo_scope: std::cell::RefCell::new(None),
        })
    }

    /// Runs one user action as one transaction and, if it changed any rows,
    /// as one step of the shared history. The step row is written first so
    /// the triggers can file every row change under it; a failure rolls all
    /// of it back, so no half-recorded step can exist.
    ///
    /// Actions take their timestamps (`now_timestamp`) inside the closure,
    /// under the write lock, so that `updated_at` follows commit order even
    /// when a write had to wait for another process.
    ///
    /// The action returns its value together with the step's description.
    /// Building the description inside the transaction means the titles and
    /// labels it names are the ones the action actually changed.
    fn with_action<T>(
        &self,
        action: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<(T, String), Error>,
    ) -> Result<T, Error> {
        let tx = self.begin_write()?;
        tx.execute(
            "INSERT INTO undo_steps (actor, session, description, state)
             VALUES (?1, ?2, '', 'done')",
            rusqlite::params![self.actor, self.session],
        )?;
        let step_id = tx.last_insert_rowid();
        set_undo_ctx(&tx, Some(step_id))?;
        let (value, description) = action(&tx)?;
        let logged: i64 = tx.query_row(
            "SELECT COUNT(*) FROM undo_log WHERE step_id = ?1",
            [step_id],
            |row| row.get(0),
        )?;
        if logged == 0 {
            // Nothing changed (e.g. a move at the edge of its group). Rolling
            // back drops the empty step, so undo never visibly does nothing,
            // and other processes see no commit to reload for.
            return Ok(value);
        }
        tx.execute(
            "UPDATE undo_steps SET description = ?1 WHERE id = ?2",
            rusqlite::params![description, step_id],
        )?;
        // History is one line for everyone: a new edit ends every redo.
        tx.execute("DELETE FROM undo_steps WHERE state = 'undone'", [])?;
        tx.execute(
            "DELETE FROM undo_steps WHERE id IN
               (SELECT id FROM undo_steps ORDER BY id DESC LIMIT -1 OFFSET ?1)",
            [HISTORY_LIMIT],
        )?;
        set_undo_ctx(&tx, None)?;
        tx.commit()?;
        Ok(value)
    }

    /// Starts a transaction that takes the write lock up front. A deferred
    /// transaction that has already read gets SQLITE_BUSY at once when it
    /// tries to write while another connection holds the lock, without
    /// waiting on the busy timeout; taking the lock first makes every write
    /// wait instead. `new_unchecked` because the methods take `&self`.
    fn begin_write(&self) -> Result<rusqlite::Transaction<'_>, Error> {
        Ok(rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?)
    }

    /// Starts a read-only transaction so that a read made of several
    /// statements sees one committed state; in WAL mode each autocommit
    /// statement could otherwise see a different one. It writes nothing,
    /// so dropping it simply ends the read.
    fn begin_read(&self) -> Result<rusqlite::Transaction<'_>, Error> {
        Ok(self.conn.unchecked_transaction()?)
    }

    /// Renames who this handle acts for, for the steps it records from now
    /// on.
    pub fn set_actor(&mut self, actor: &str) {
        self.actor = actor.to_string();
    }

    /// Creates a whole tree of tasks, the roots at `placement`, as one undo
    /// step. Returns the new ids in the order of `nodes`.
    pub fn create_tree(&self, placement: Placement, nodes: &[NewTask]) -> Result<Vec<i64>, Error> {
        if let Some(index) = nodes
            .iter()
            .enumerate()
            .position(|(index, node)| node.parent.is_some_and(|parent| parent >= index))
        {
            return Err(Error::InvalidNodeParent { index });
        }
        let first_title = nodes.first().map_or("", |node| node.title.as_str());
        let description = format!("create {}", tree_summary(first_title, nodes.len()));
        self.with_action(|tx| Ok((insert_tree(tx, placement, nodes)?, description)))
    }

    /// A counter that changes whenever another connection commits a change
    /// to the database file; this connection's own commits leave it alone.
    /// Polling it tells a long-running UI when to reload.
    pub fn data_version(&self) -> Result<i64, Error> {
        Ok(self
            .conn
            .query_row("PRAGMA data_version", [], |row| row.get(0))?)
    }

    /// Opens an undo sub-session: until the matching end_undo_scope, undo
    /// and redo only reach this session's steps recorded inside the scope.
    /// Scopes do not nest.
    pub fn begin_undo_scope(&self) -> Result<(), Error> {
        let mut scope = self.undo_scope.borrow_mut();
        if scope.is_some() {
            return Err(Error::UndoScopeAlreadyActive);
        }
        let boundary =
            self.conn
                .query_row("SELECT COALESCE(MAX(id), 0) FROM undo_steps", [], |row| {
                    row.get(0)
                })?;
        *scope = Some(UndoScope { boundary });
        Ok(())
    }

    /// Closes the current undo scope. This session's steps undone inside it
    /// are dropped (with every redo after them), so they cannot be redone
    /// from outside. Its surviving
    /// steps are merged into one step described by `description` — one per
    /// unbroken run, since another session's step in between must stay
    /// separately undoable.
    pub fn end_undo_scope(&self, description: &str) -> Result<(), Error> {
        let Some(scope) = self.undo_scope.borrow_mut().take() else {
            return Err(Error::UndoScopeNotActive);
        };
        let recorded: bool = self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM undo_steps WHERE id > ?1)",
            [scope.boundary],
            |row| row.get(0),
        )?;
        if !recorded {
            // Nothing to fold; not writing keeps read-only databases usable.
            return Ok(());
        }
        let tx = self.begin_write()?;
        // Undone steps are always the newest, so the redo tail is cut from
        // this session's first one: a later step of another session logged
        // rows that still contain the edit undone here, and redoing it would
        // bring that edit back.
        tx.execute(
            "DELETE FROM undo_steps WHERE state = 'undone' AND id >= (
               SELECT MIN(id) FROM undo_steps
               WHERE id > ?1 AND session = ?2 AND state = 'undone')",
            rusqlite::params![scope.boundary, self.session],
        )?;
        let steps: Vec<(i64, bool)> = {
            let mut stmt = tx.prepare(
                "SELECT id, session = ?2 AND state = 'done' FROM undo_steps
                 WHERE id > ?1 ORDER BY id",
            )?;
            stmt.query_map(rusqlite::params![scope.boundary, self.session], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<Result<_, _>>()?
        };
        for run in steps.chunk_by(|a, b| a.1 == b.1) {
            if run[0].1 {
                let ids: Vec<i64> = run.iter().map(|&(id, _)| id).collect();
                merge_steps(&tx, &ids, description)?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Reverts the most recent step in the shared history, whoever made it.
    /// Returns None when there is nothing to undo — inside an undo scope,
    /// that includes every step older than the scope.
    pub fn undo(&self) -> Result<Option<UndoOutcome>, Error> {
        self.apply_history(Direction::Undo, Permission::Anyone)
    }

    /// Re-applies the most recently undone step, whoever undid it. Returns
    /// None when there is nothing to redo.
    pub fn redo(&self) -> Result<Option<UndoOutcome>, Error> {
        self.apply_history(Direction::Redo, Permission::Anyone)
    }

    /// Like undo, but only when this handle made the most recent step;
    /// otherwise fails with NotOwnStep and changes nothing. For agents,
    /// which must not take back what someone else did.
    pub fn undo_own(&self) -> Result<Option<UndoOutcome>, Error> {
        self.apply_history(Direction::Undo, Permission::OwnOnly)
    }

    /// Like redo, but only when this handle undid the step; a step a person
    /// undid stays undone.
    pub fn redo_own(&self) -> Result<Option<UndoOutcome>, Error> {
        self.apply_history(Direction::Redo, Permission::OwnOnly)
    }

    /// Picks the step, checks the caller may replay it, replays it and flips
    /// its state, all in one write transaction so no other process can slip
    /// a step in between.
    fn apply_history(
        &self,
        direction: Direction,
        permission: Permission,
    ) -> Result<Option<UndoOutcome>, Error> {
        let tx = self.begin_write()?;
        let Some(step) = history_target(&tx, direction)? else {
            return Ok(None);
        };
        let boundary = self.undo_scope.borrow().as_ref().map(|s| s.boundary);
        if boundary.is_some_and(|boundary| step.id <= boundary) {
            return Ok(None);
        }
        let owner = match direction {
            Direction::Undo => Some(&step.session),
            Direction::Redo => step.undone_by.as_ref(),
        };
        let own_only = boundary.is_some() || matches!(permission, Permission::OwnOnly);
        if own_only && owner != Some(&self.session) {
            return Err(Error::NotOwnStep { actor: step.actor });
        }
        let affected_task_ids = match replay(&tx, step.id) {
            Ok(ids) => ids,
            Err(ReplayError::Failed(err)) => return Err(err),
            Err(ReplayError::Diverged) => {
                // The step can never replay, and neither can the ones beyond
                // it; dropping them in the same transaction keeps undo from
                // getting stuck on it, in every process.
                let sql = match direction {
                    Direction::Undo => "DELETE FROM undo_steps WHERE state = 'done' AND id <= ?1",
                    Direction::Redo => "DELETE FROM undo_steps WHERE state = 'undone' AND id >= ?1",
                };
                tx.execute(sql, [step.id])?;
                tx.commit()?;
                return Err(Error::HistoryDiverged { step_id: step.id });
            }
        };
        match direction {
            Direction::Undo => tx.execute(
                "UPDATE undo_steps SET state = 'undone', undone_by = ?1 WHERE id = ?2",
                rusqlite::params![self.session, step.id],
            )?,
            Direction::Redo => tx.execute(
                "UPDATE undo_steps SET state = 'done', undone_by = NULL WHERE id = ?1",
                [step.id],
            )?,
        };
        set_undo_ctx(&tx, None)?;
        tx.commit()?;
        Ok(Some(UndoOutcome {
            description: step.description,
            affected_task_ids,
            own: step.session == self.session,
            actor: step.actor,
        }))
    }

    /// Creates a task at `placement`. `status_id` must reference a row in
    /// `statuses` (FK-enforced); None makes a plain category.
    pub fn create_task(
        &self,
        placement: Placement,
        title: &str,
        status_id: Option<i64>,
    ) -> Result<Task, Error> {
        self.with_action(|tx| {
            let now = now_timestamp();
            let (parent_id, display_order) = place(tx, placement, None)?;
            let id = insert_task(tx, parent_id, display_order, title, "", status_id, &now)?;
            let task = Task {
                id,
                parent_id,
                display_order,
                title: title.to_string(),
                status_id,
                due: None,
                note: String::new(),
                created_at: now.clone(),
                updated_at: now,
            };
            Ok((task, format!("create \"{title}\"")))
        })
    }

    pub fn rename_task(&self, id: i64, title: &str) -> Result<(), Error> {
        self.with_action(|tx| {
            let now = now_timestamp();
            let old = task_title(tx, id)?;
            tx.execute(
                "UPDATE tasks SET title = ?1, updated_at = ?2 WHERE id = ?3",
                rusqlite::params![title, now, id],
            )?;
            Ok(((), format!("rename \"{old}\" → \"{title}\"")))
        })
    }

    /// Sets the task's status, or clears it (None) to make the task a plain
    /// category. `status_id` must reference a row in `statuses`
    /// (FK-enforced).
    pub fn set_status(&self, id: i64, status_id: Option<i64>) -> Result<(), Error> {
        use rusqlite::OptionalExtension;
        self.with_action(|tx| {
            let now = now_timestamp();
            let title = task_title(tx, id)?;
            let description = match status_id {
                None => format!("clear status of \"{title}\""),
                Some(status_id) => {
                    // A missing status is reported by the FK check below,
                    // not here, so the label lookup must not fail first.
                    let label: Option<String> = tx
                        .query_row(
                            "SELECT label FROM statuses WHERE id = ?1",
                            [status_id],
                            |row| row.get(0),
                        )
                        .optional()?;
                    let label = label.unwrap_or_default();
                    format!("set status of \"{title}\" to \"{label}\"")
                }
            };
            tx.execute(
                "UPDATE tasks SET status_id = ?1, updated_at = ?2 WHERE id = ?3",
                rusqlite::params![status_id, now, id],
            )?;
            Ok(((), description))
        })
    }

    /// Sets or clears the task's due date. Dates must be real calendar days
    /// written exactly as `YYYY-MM-DD`; anything else is rejected with
    /// InvalidDate before the database is touched.
    pub fn set_due(&self, id: i64, due: Option<&str>) -> Result<(), Error> {
        if let Some(date) = due {
            // Round-tripping through the parsed date also rejects valid but
            // non-canonical spellings like `2026-9-5`, which chrono accepts;
            // only canonical dates keep string comparison of dates correct.
            let canonical = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
                .map(|d| d.format("%Y-%m-%d").to_string());
            if canonical.as_deref() != Ok(date) {
                return Err(Error::InvalidDate(date.to_string()));
            }
        }
        self.with_action(|tx| {
            let now = now_timestamp();
            let title = task_title(tx, id)?;
            tx.execute(
                "UPDATE tasks SET due = ?1, updated_at = ?2 WHERE id = ?3",
                rusqlite::params![due, now, id],
            )?;
            Ok(((), format!("set due \"{title}\"")))
        })
    }

    /// Replaces the task's whole note, e.g. after an external-editor session.
    pub fn set_note(&self, id: i64, text: &str) -> Result<(), Error> {
        self.with_action(|tx| {
            let now = now_timestamp();
            let title = task_title(tx, id)?;
            tx.execute(
                "UPDATE tasks SET note = ?1, updated_at = ?2 WHERE id = ?3",
                rusqlite::params![text, now, id],
            )?;
            Ok(((), format!("edit note \"{title}\"")))
        })
    }

    /// Reads statuses, tasks and the default status as one consistent
    /// snapshot.
    pub fn load_all(&self) -> Result<Snapshot, Error> {
        let tx = self.begin_read()?;
        Ok(Snapshot {
            statuses: query_statuses(&tx)?,
            tasks: query_all_tasks(&tx)?,
            default_status_id: query_default_status_id(&tx)?,
        })
    }

    pub fn list_statuses(&self) -> Result<Vec<Status>, Error> {
        query_statuses(&self.conn)
    }

    /// Returns the id of the status applied to newly created tasks. The app
    /// keeps exactly one row flagged as default at all times.
    pub fn default_status_id(&self) -> Result<i64, Error> {
        query_default_status_id(&self.conn)
    }

    /// Creates a status appended at the end of the display order. New
    /// statuses are never the default; that flag only moves explicitly.
    pub fn create_status(
        &self,
        label: &str,
        kind: StatusKind,
        color: &str,
        key: char,
    ) -> Result<Status, Error> {
        self.with_action(|tx| {
            // MAX + 1 instead of COUNT: deletions leave gaps, so COUNT could
            // collide with an existing order.
            let display_order: i64 = tx.query_row(
                "SELECT COALESCE(MAX(display_order) + 1, 0) FROM statuses",
                [],
                |row| row.get(0),
            )?;
            tx.execute(
                "INSERT INTO statuses (label, kind, color, key, display_order, is_default)
                 VALUES (?1, ?2, ?3, ?4, ?5, 0)",
                rusqlite::params![label, kind.as_str(), color, key.to_string(), display_order],
            )?;
            let id = tx.last_insert_rowid();
            let status = Status {
                id,
                label: label.to_string(),
                kind,
                color: color.to_string(),
                key,
                display_order,
                is_default: false,
            };
            Ok((status, format!("create status \"{label}\"")))
        })
    }

    pub fn update_status_label(&self, id: i64, label: &str) -> Result<(), Error> {
        self.update_status_column(id, "label", &label, |old| {
            format!("rename status \"{old}\" → \"{label}\"")
        })
    }

    pub fn update_status_kind(&self, id: i64, kind: StatusKind) -> Result<(), Error> {
        self.update_status_column(id, "kind", &kind.as_str(), |old| {
            format!("update status \"{old}\"")
        })
    }

    pub fn update_status_color(&self, id: i64, color: &str) -> Result<(), Error> {
        self.update_status_column(id, "color", &color, |old| {
            format!("update status \"{old}\"")
        })
    }

    pub fn update_status_key(&self, id: i64, key: char) -> Result<(), Error> {
        self.update_status_column(id, "key", &key.to_string(), |old| {
            format!("update status \"{old}\"")
        })
    }

    /// `describe` receives the status's label as it was before the update.
    fn update_status_column(
        &self,
        id: i64,
        column: &str,
        value: &dyn rusqlite::ToSql,
        describe: impl FnOnce(&str) -> String,
    ) -> Result<(), Error> {
        self.with_action(|tx| {
            let old = status_label(tx, id)?;
            // `column` only ever comes from the fixed set above, never from
            // user input, so interpolating it is safe.
            tx.execute(
                &format!("UPDATE statuses SET {column} = ?1 WHERE id = ?2"),
                rusqlite::params![value, id],
            )?;
            Ok(((), describe(&old)))
        })
    }

    pub fn count_tasks_with_status(&self, id: i64) -> Result<i64, Error> {
        let count = self.conn.query_row(
            "SELECT COUNT(*) FROM tasks WHERE status_id = ?1",
            [id],
            |row| row.get(0),
        )?;
        Ok(count)
    }

    /// Deletes a status unless tasks still reference it, it is the last row,
    /// or it is the current default. Each refusal carries its reason so the
    /// UI can tell the user what to change first.
    pub fn delete_status(&self, id: i64) -> Result<(), Error> {
        self.with_action(|tx| {
            let label = status_label(tx, id)?;
            let is_default: bool = tx
                .query_row(
                    "SELECT is_default FROM statuses WHERE id = ?1",
                    [id],
                    |row| row.get(0),
                )
                .map_err(|e| status_not_found(e, id))?;
            let in_use: i64 = tx.query_row(
                "SELECT COUNT(*) FROM tasks WHERE status_id = ?1",
                [id],
                |row| row.get(0),
            )?;
            if in_use > 0 {
                return Err(Error::StatusInUse { count: in_use });
            }
            let total: i64 = tx.query_row("SELECT COUNT(*) FROM statuses", [], |row| row.get(0))?;
            if total <= 1 {
                return Err(Error::CannotDeleteLastStatus);
            }
            if is_default {
                return Err(Error::CannotDeleteDefaultStatus);
            }
            tx.execute("DELETE FROM statuses WHERE id = ?1", [id])?;
            Ok(((), format!("delete status \"{label}\"")))
        })
    }

    /// Swaps the status with its display-order neighbour; a no-op at either
    /// end of the list.
    pub fn move_status(&self, id: i64, direction: StatusMove) -> Result<(), Error> {
        use rusqlite::OptionalExtension;
        self.with_action(|tx| {
            let label = status_label(tx, id)?;
            let order: i64 = tx
                .query_row(
                    "SELECT display_order FROM statuses WHERE id = ?1",
                    [id],
                    |row| row.get(0),
                )
                .map_err(|e| status_not_found(e, id))?;
            let neighbour_sql = match direction {
                StatusMove::Down => {
                    "SELECT id, display_order FROM statuses
                     WHERE display_order > ?1 ORDER BY display_order ASC LIMIT 1"
                }
                StatusMove::Up => {
                    "SELECT id, display_order FROM statuses
                     WHERE display_order < ?1 ORDER BY display_order DESC LIMIT 1"
                }
            };
            let neighbour: Option<(i64, i64)> = tx
                .query_row(neighbour_sql, [order], |row| Ok((row.get(0)?, row.get(1)?)))
                .optional()?;
            if let Some((neighbour_id, neighbour_order)) = neighbour {
                tx.execute(
                    "UPDATE statuses SET display_order = ?1 WHERE id = ?2",
                    rusqlite::params![neighbour_order, id],
                )?;
                tx.execute(
                    "UPDATE statuses SET display_order = ?1 WHERE id = ?2",
                    rusqlite::params![order, neighbour_id],
                )?;
            }
            Ok(((), format!("move status \"{label}\"")))
        })
    }

    /// Moves the default flag to `id`. The old flag is only dropped in the
    /// same transaction that sets the new one, so exactly one default row
    /// survives any outcome.
    pub fn set_default_status(&self, id: i64) -> Result<(), Error> {
        self.with_action(|tx| {
            // Also guards the blanket UPDATE below: run with a nonexistent
            // id, it would clear every flag.
            let label = status_label(tx, id)?;
            tx.execute("UPDATE statuses SET is_default = (id = ?1)", [id])?;
            Ok(((), format!("set default status \"{label}\"")))
        })
    }

    /// Swaps the task with its display-order neighbour within the same
    /// sibling group; a no-op at either end of the group.
    pub fn move_task(&self, id: i64, direction: TaskMove) -> Result<(), Error> {
        use rusqlite::OptionalExtension;
        self.with_action(|tx| {
            let title = task_title(tx, id)?;
            let (parent_id, order): (Option<i64>, i64) = tx
                .query_row(
                    "SELECT parent_id, display_order FROM tasks WHERE id = ?1",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .map_err(|e| task_not_found(e, id))?;
            let neighbour_sql = match direction {
                TaskMove::Down => {
                    "SELECT id, display_order FROM tasks
                     WHERE parent_id IS ?1 AND display_order > ?2
                     ORDER BY display_order ASC LIMIT 1"
                }
                TaskMove::Up => {
                    "SELECT id, display_order FROM tasks
                     WHERE parent_id IS ?1 AND display_order < ?2
                     ORDER BY display_order DESC LIMIT 1"
                }
            };
            let neighbour: Option<(i64, i64)> = tx
                .query_row(neighbour_sql, rusqlite::params![parent_id, order], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .optional()?;
            if let Some((neighbour_id, neighbour_order)) = neighbour {
                tx.execute(
                    "UPDATE tasks SET display_order = ?1 WHERE id = ?2",
                    rusqlite::params![neighbour_order, id],
                )?;
                tx.execute(
                    "UPDATE tasks SET display_order = ?1 WHERE id = ?2",
                    rusqlite::params![order, neighbour_id],
                )?;
            }
            Ok(((), format!("move \"{title}\"")))
        })
    }

    /// Counts the tasks in the subtree rooted at `id`, the root included.
    pub fn count_subtree(&self, id: i64) -> Result<i64, Error> {
        let tx = self.begin_read()?;
        ensure_task_exists(&tx, id)?;
        Ok(collect_subtree_ids(&tx, id)?.len() as i64)
    }

    /// Captures the subtree rooted at `id` as a detached snapshot: titles,
    /// notes and shape, in preorder with siblings in display order. Reads
    /// only, so it records no undo step.
    pub fn snapshot_subtree(&self, id: i64) -> Result<TaskSnapshot, Error> {
        // One read transaction: a row moved out of the subtree between
        // statements would otherwise be captured as an extra root.
        let tx = self.begin_read()?;
        ensure_task_exists(&tx, id)?;
        let ids = collect_subtree_ids(&tx, id)?;
        let mut stmt = tx.prepare(
            "SELECT parent_id, title, note, status_id IS NOT NULL FROM tasks WHERE id = ?1",
        )?;
        let mut index_of = std::collections::HashMap::with_capacity(ids.len());
        let mut nodes = Vec::with_capacity(ids.len());
        for (index, &task_id) in ids.iter().enumerate() {
            let (parent_id, title, note, had_status): (Option<i64>, String, String, bool) = stmt
                .query_row([task_id], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })?;
            // Preorder visits every parent first, so its index is always
            // known here; the root's own parent lies outside the subtree.
            let parent = if index == 0 {
                None
            } else {
                parent_id.and_then(|p| index_of.get(&p).copied())
            };
            index_of.insert(task_id, index);
            nodes.push(SnapshotNode {
                parent,
                title,
                note,
                had_status,
            });
        }
        Ok(TaskSnapshot { nodes })
    }

    /// Recreates a snapshot as new tasks under `parent_id`, placed like
    /// create_task places a new task (right after display_order `after`, or
    /// at the tail), and returns the new root's id. Every copy that had a
    /// status gets `status_id` (categories stay without one), no due date
    /// and fresh timestamps. One undo step.
    pub fn paste_subtree(
        &self,
        snapshot: &TaskSnapshot,
        placement: Placement,
        status_id: i64,
    ) -> Result<i64, Error> {
        let nodes: Vec<NewTask> = snapshot
            .nodes
            .iter()
            .map(|node| NewTask {
                parent: node.parent,
                title: node.title.clone(),
                note: node.note.clone(),
                status_id: node.had_status.then_some(status_id),
            })
            .collect();
        self.with_action(|tx| {
            let ids = insert_tree(tx, placement, &nodes)?;
            Ok((ids, format!("paste {}", snapshot.summary())))
        })
        // Indexing relies on the snapshot invariant: snapshot_subtree, its
        // only constructor, always records the root as node 0.
        .map(|ids| ids[0])
    }

    /// Moves the task under `new_parent` (None = root level). Within the new
    /// sibling group it lands right after display_order `after`, or at the
    /// tail when `after` is None. The old sibling group is compacted.
    pub fn reparent(&self, id: i64, placement: Placement) -> Result<(), Error> {
        if placement == Placement::After(id) {
            return Err(Error::InvalidPlacement(id));
        }
        self.with_action(|tx| {
            let now = now_timestamp();
            let title = task_title(tx, id)?;
            let (old_parent, old_order): (Option<i64>, i64) = tx
                .query_row(
                    "SELECT parent_id, display_order FROM tasks WHERE id = ?1",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .map_err(|e| task_not_found(e, id))?;
            let new_parent = match placement {
                Placement::Tail { parent } => parent,
                Placement::After(sibling) => parent_of(tx, sibling)?,
            };
            // Attaching a task inside its own subtree would detach that
            // subtree into a cycle unreachable from any root, so refuse up
            // front.
            if let Some(parent_id) = new_parent
                && (parent_id == id || is_in_subtree(tx, id, parent_id)?)
            {
                return Err(Error::CycleDetected {
                    task: id,
                    new_parent: parent_id,
                });
            }
            tx.execute(
                "UPDATE tasks SET display_order = display_order - 1
                 WHERE parent_id IS ?1 AND display_order > ?2",
                rusqlite::params![old_parent, old_order],
            )?;
            // After the old group is compacted, so a sibling in that same
            // group is found at its new position.
            let (_, new_order) = place(tx, placement, Some(id))?;
            tx.execute(
                "UPDATE tasks SET parent_id = ?1, display_order = ?2, updated_at = ?3 WHERE id = ?4",
                rusqlite::params![new_parent, new_order, now, id],
            )?;
            Ok(((), format!("move \"{title}\"")))
        })
    }

    /// Deletes the subtree rooted at `id` and returns how many tasks were
    /// removed. Rows are deleted one by one, deepest first: relying on
    /// ON DELETE CASCADE would tie correctness (and trigger-based undo
    /// recording) to SQLite's recursive-trigger settings and their depth
    /// limit.
    pub fn delete_subtree(&self, id: i64) -> Result<i64, Error> {
        self.with_action(|tx| {
            let title = task_title(tx, id)?;
            let ids = collect_subtree_ids(tx, id)?;
            let mut deleted = 0i64;
            // Preorder reversed puts every task before its ancestors, so no
            // DELETE ever triggers a cascade onto a still-pending row — and
            // replaying the logged reverse INSERTs backwards restores every
            // parent before its children, keeping the FK satisfied.
            for &task_id in ids.iter().rev() {
                deleted += tx.execute("DELETE FROM tasks WHERE id = ?1", [task_id])? as i64;
            }
            Ok((deleted, format!("delete \"{title}\"")))
        })
    }

    pub fn list_children(&self, parent_id: Option<i64>) -> Result<Vec<Task>, Error> {
        let mut stmt = self.conn.prepare(
            "SELECT id, parent_id, display_order, title, status_id, due, note, created_at, updated_at
             FROM tasks WHERE parent_id IS ?1 ORDER BY display_order",
        )?;
        let tasks = stmt
            .query_map([parent_id], task_from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(tasks)
    }

    /// Returns every task. Sibling groups are kept contiguous and in display
    /// order so callers can build tree views without further sorting.
    pub fn list_all(&self) -> Result<Vec<Task>, Error> {
        query_all_tasks(&self.conn)
    }

    /// Runs one search/filter/sort request and returns the matching tasks as
    /// a flat list. Everything is read once and filtered in memory: at
    /// personal-tool scale that costs milliseconds, needs no index to keep
    /// in sync, and lets filters use the same `Rollup` as every other view.
    ///
    /// Text matches titles and notes as a literal substring, ignoring case
    /// for ASCII letters only (the rule SQLite's LIKE used before).
    /// `today` (as `YYYY-MM-DD`) is passed in so overdue filtering stays a
    /// pure function of its inputs.
    pub fn search(&self, query: &Query, today: &str) -> Result<Vec<Task>, Error> {
        let Snapshot {
            statuses, tasks, ..
        } = self.load_all()?;
        let rollup = Rollup::compute(&tasks, &statuses);
        let needle = query.text.as_deref().map(str::to_ascii_lowercase);
        let contains =
            |haystack: &str, needle: &str| haystack.to_ascii_lowercase().contains(needle);
        let position = (query.sort == Sort::TreeOrder).then(|| tree_order_positions(&tasks));
        let mut found: Vec<Task> = tasks
            .iter()
            .filter(|task| {
                needle
                    .as_deref()
                    .is_none_or(|n| contains(&task.title, n) || contains(&task.note, n))
            })
            .filter(|task| rollup.matches(task, query.filter, today))
            .cloned()
            .collect();
        // Stored dates and timestamps are canonical fixed-width strings, so
        // plain string ordering is correct for all of them. The id tiebreak
        // keeps equal-key orders stable.
        match query.sort {
            // Matches can sit at any depth, so their relative order is the
            // whole tree's depth-first order.
            Sort::TreeOrder => {
                let position = position.unwrap_or_default();
                found.sort_by_key(|task| position.get(&task.id).copied().unwrap_or(usize::MAX));
            }
            Sort::Due => found.sort_by(|a, b| {
                (a.due.is_none(), &a.due, a.id).cmp(&(b.due.is_none(), &b.due, b.id))
            }),
            Sort::Updated => {
                found.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then(a.id.cmp(&b.id)))
            }
            Sort::Created => {
                found.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(a.id.cmp(&b.id)))
            }
            Sort::Title => found.sort_by(|a, b| (&a.title, a.id).cmp(&(&b.title, b.id))),
        }
        Ok(found)
    }
}

/// Maps every task id to its position in a depth-first walk of the whole
/// tree (parents before children, siblings by display order). Walks with
/// an explicit stack because tree depth is unbounded.
fn tree_order_positions(tasks: &[Task]) -> std::collections::HashMap<i64, usize> {
    let mut children: std::collections::HashMap<Option<i64>, Vec<&Task>> =
        std::collections::HashMap::new();
    for task in tasks {
        children.entry(task.parent_id).or_default().push(task);
    }
    // Descending display order, so popping off the stack yields siblings in
    // ascending order.
    for group in children.values_mut() {
        group.sort_by_key(|task| std::cmp::Reverse(task.display_order));
    }
    let mut position = std::collections::HashMap::new();
    let mut stack = children.remove(&None).unwrap_or_default();
    while let Some(task) = stack.pop() {
        position.insert(task.id, position.len());
        if let Some(group) = children.remove(&Some(task.id)) {
            stack.extend(group);
        }
    }
    position
}

fn query_statuses(conn: &Connection) -> Result<Vec<Status>, Error> {
    let mut stmt = conn.prepare(
        "SELECT id, label, kind, color, key, display_order, is_default
         FROM statuses ORDER BY display_order",
    )?;
    let statuses = stmt
        .query_map([], status_from_row)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(statuses)
}

fn query_default_status_id(conn: &Connection) -> Result<i64, Error> {
    Ok(
        conn.query_row("SELECT id FROM statuses WHERE is_default = 1", [], |row| {
            row.get(0)
        })?,
    )
}

fn query_all_tasks(conn: &Connection) -> Result<Vec<Task>, Error> {
    let mut stmt = conn.prepare(
        "SELECT id, parent_id, display_order, title, status_id, due, note, created_at, updated_at
         FROM tasks ORDER BY parent_id, display_order",
    )?;
    let tasks = stmt
        .query_map([], task_from_row)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(tasks)
}

/// A value no other open handle has. The process id separates processes;
/// the time and a counter separate handles within one process. Random
/// would do too, but needs no extra crate this way.
fn new_session_id() -> String {
    static OPENED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let count = OPENED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{}-{nanos}-{count}", std::process::id())
}

/// The current time as stored in `created_at` / `updated_at`.
fn now_timestamp() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// The task's title, for building action descriptions.
fn task_title(conn: &Connection, id: i64) -> Result<String, Error> {
    conn.query_row("SELECT title FROM tasks WHERE id = ?1", [id], |row| {
        row.get(0)
    })
    .map_err(|e| task_not_found(e, id))
}

/// Fails with TaskNotFound unless the task exists. Needed before subtree
/// walks, which would otherwise treat a missing root as a childless one.
fn ensure_task_exists(conn: &Connection, id: i64) -> Result<(), Error> {
    conn.query_row("SELECT id FROM tasks WHERE id = ?1", [id], |_| Ok(()))
        .map_err(|e| task_not_found(e, id))
}

/// The status's label, for building action descriptions.
fn status_label(conn: &Connection, id: i64) -> Result<String, Error> {
    conn.query_row("SELECT label FROM statuses WHERE id = ?1", [id], |row| {
        row.get(0)
    })
    .map_err(|e| status_not_found(e, id))
}

/// Turns the no-rows case of a status lookup into StatusNotFound while
/// passing every other sqlite failure through unchanged.
fn status_not_found(err: rusqlite::Error, id: i64) -> Error {
    match err {
        rusqlite::Error::QueryReturnedNoRows => Error::StatusNotFound(id),
        other => other.into(),
    }
}

/// Resolves `placement` to the parent and display_order a task takes there,
/// shifting later siblings down to make room. `moving` is a task being
/// re-parented: its own stale row is neither shifted nor counted.
fn place(
    conn: &Connection,
    placement: Placement,
    moving: Option<i64>,
) -> Result<(Option<i64>, i64), Error> {
    match placement {
        Placement::Tail { parent } => {
            if let Some(parent) = parent {
                ensure_task_exists(conn, parent)?;
            }
            // MAX + 1 instead of COUNT: subtree deletion leaves the sibling
            // orders untouched, so gaps exist and COUNT could collide with
            // an existing order.
            let order = conn.query_row(
                "SELECT COALESCE(MAX(display_order) + 1, 0) FROM tasks
                 WHERE parent_id IS ?1 AND id IS NOT ?2",
                rusqlite::params![parent, moving],
                |row| row.get(0),
            )?;
            Ok((parent, order))
        }
        Placement::After(sibling) => {
            let (parent, order): (Option<i64>, i64) = conn
                .query_row(
                    "SELECT parent_id, display_order FROM tasks WHERE id = ?1",
                    [sibling],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .map_err(|e| task_not_found(e, sibling))?;
            conn.execute(
                "UPDATE tasks SET display_order = display_order + 1
                 WHERE parent_id IS ?1 AND display_order > ?2 AND id IS NOT ?3",
                rusqlite::params![parent, order, moving],
            )?;
            Ok((parent, order + 1))
        }
    }
}

fn parent_of(conn: &Connection, id: i64) -> Result<Option<i64>, Error> {
    conn.query_row("SELECT parent_id FROM tasks WHERE id = ?1", [id], |row| {
        row.get(0)
    })
    .map_err(|e| task_not_found(e, id))
}

/// Inserts a flat list of new tasks whose parents always come first (the
/// caller checks; the parent_id foreign key needs it), the parentless ones
/// at `placement` in list order, and returns their ids in the same order.
/// Copies start fresh sibling groups, so each child simply takes the next
/// order within its parent.
fn insert_tree(
    conn: &Connection,
    placement: Placement,
    nodes: &[NewTask],
) -> Result<Vec<i64>, Error> {
    let now = now_timestamp();
    let mut ids: Vec<i64> = Vec::with_capacity(nodes.len());
    let mut next_child_order = vec![0i64; nodes.len()];
    let mut last_root: Option<i64> = None;
    for node in nodes {
        let (parent, display_order) = match node.parent {
            // Each later root goes right after the previous one; placing
            // them all at `placement` would put them in reverse.
            None => place(conn, last_root.map_or(placement, Placement::After), None)?,
            Some(index) => {
                let order = next_child_order[index];
                next_child_order[index] += 1;
                (Some(ids[index]), order)
            }
        };
        let id = insert_task(
            conn,
            parent,
            display_order,
            &node.title,
            &node.note,
            node.status_id,
            &now,
        )?;
        if node.parent.is_none() {
            last_root = Some(id);
        }
        ids.push(id);
    }
    Ok(ids)
}

/// Inserts a fresh task row (no due date, both timestamps `now`) and
/// returns its id.
fn insert_task(
    conn: &Connection,
    parent_id: Option<i64>,
    display_order: i64,
    title: &str,
    note: &str,
    status_id: Option<i64>,
    now: &str,
) -> Result<i64, Error> {
    conn.execute(
        "INSERT INTO tasks (parent_id, display_order, title, status_id, note, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
        rusqlite::params![parent_id, display_order, title, status_id, note, now],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Collects the ids of the subtree rooted at `id`, the root first and every
/// parent before its descendants (preorder). Walks with an explicit stack
/// because tree depth is unbounded and recursion would tie stack usage to
/// user data.
fn collect_subtree_ids(conn: &Connection, id: i64) -> Result<Vec<i64>, Error> {
    let mut stmt =
        conn.prepare("SELECT id FROM tasks WHERE parent_id = ?1 ORDER BY display_order DESC")?;
    let mut ids = Vec::new();
    let mut stack = vec![id];
    while let Some(current) = stack.pop() {
        ids.push(current);
        let children = stmt
            .query_map([current], |row| row.get::<_, i64>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        stack.extend(children);
    }
    Ok(ids)
}

/// Whether `candidate` lies strictly inside the subtree rooted at `root`.
fn is_in_subtree(conn: &Connection, root: i64, candidate: i64) -> Result<bool, Error> {
    let mut stmt = conn.prepare("SELECT id FROM tasks WHERE parent_id = ?1")?;
    let mut stack = vec![root];
    while let Some(current) = stack.pop() {
        let children = stmt
            .query_map([current], |row| row.get::<_, i64>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        if children.contains(&candidate) {
            return Ok(true);
        }
        stack.extend(children);
    }
    Ok(false)
}

/// Turns the no-rows case of a task lookup into TaskNotFound while passing
/// every other sqlite failure through unchanged.
fn task_not_found(err: rusqlite::Error, id: i64) -> Error {
    match err {
        rusqlite::Error::QueryReturnedNoRows => Error::TaskNotFound(id),
        other => other.into(),
    }
}

/// Maps invalid stored text (kind, key) to a conversion error instead of
/// panicking; such rows can only appear through outside edits of the file.
fn column_error(index: usize, message: &str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        index,
        rusqlite::types::Type::Text,
        message.to_string().into(),
    )
}

fn status_from_row(row: &rusqlite::Row<'_>) -> Result<Status, rusqlite::Error> {
    let kind_text: String = row.get(2)?;
    let kind = StatusKind::parse(&kind_text)
        .ok_or_else(|| column_error(2, &format!("unknown status kind `{kind_text}`")))?;
    let key_text: String = row.get(4)?;
    let key = key_text
        .chars()
        .next()
        .ok_or_else(|| column_error(4, "empty status key"))?;
    Ok(Status {
        id: row.get(0)?,
        label: row.get(1)?,
        kind,
        color: row.get(3)?,
        key,
        display_order: row.get(5)?,
        is_default: row.get(6)?,
    })
}

fn task_from_row(row: &rusqlite::Row<'_>) -> Result<Task, rusqlite::Error> {
    Ok(Task {
        id: row.get(0)?,
        parent_id: row.get(1)?,
        display_order: row.get(2)?,
        title: row.get(3)?,
        status_id: row.get(4)?,
        due: row.get(5)?,
        note: row.get(6)?,
        created_at: row.get(7)?,
        updated_at: row.get(8)?,
    })
}

/// Columns of each undoable table besides `id`, in table order. Both the
/// triggers and the replay templates are built from these lists only.
const TASK_COLUMNS: &[&str] = &[
    "parent_id",
    "display_order",
    "status_id",
    "title",
    "due",
    "note",
    "created_at",
    "updated_at",
];
const STATUS_COLUMNS: &[&str] = &[
    "label",
    "kind",
    "color",
    "key",
    "display_order",
    "is_default",
];

fn table_columns(table: &str) -> Option<&'static [&'static str]> {
    match table {
        "tasks" => Some(TASK_COLUMNS),
        "statuses" => Some(STATUS_COLUMNS),
        _ => None,
    }
}

/// Creates this connection's recording machinery: TEMP triggers that file
/// every row change under the step named in the TEMP `undo_ctx`.
///
/// TEMP rather than stored triggers, so that only stask 2.x writes through
/// this connection get recorded, under this connection's session; hand-made
/// SQL or another program's writes are never filed under someone's step.
///
/// While no step is set, a write is refused with `unlogged write`: a write
/// path that forgot `with_action` fails loudly in tests instead of silently
/// leaving history that no longer matches the data.
///
/// The triggers name `undo_log` unqualified (trigger bodies cannot qualify
/// names), which resolves to the main table only because no TEMP table of
/// that name exists. Never create one.
fn create_undo_log(conn: &Connection) -> Result<(), Error> {
    conn.execute_batch(
        "CREATE TEMP TABLE undo_ctx (step_id INTEGER);
         INSERT INTO undo_ctx (step_id) VALUES (NULL);",
    )?;
    conn.execute_batch(&undo_triggers_sql("tasks", TASK_COLUMNS))?;
    conn.execute_batch(&undo_triggers_sql("statuses", STATUS_COLUMNS))?;
    Ok(())
}

/// Builds the three TEMP triggers recording one table's row changes. The
/// row before an update or delete is stored as a JSON object of all its
/// columns, `id` included.
fn undo_triggers_sql(table: &str, columns: &[&str]) -> String {
    let old_row = std::iter::once("id")
        .chain(columns.iter().copied())
        .map(|c| format!("'{c}', OLD.{c}"))
        .collect::<Vec<_>>()
        .join(", ");
    let trigger = |event: &str, op: &str, rid: &str, row: &str| {
        format!(
            "CREATE TEMP TRIGGER undo_{table}_{op} AFTER {event} ON {table} BEGIN
               SELECT RAISE(ABORT, 'unlogged write')
                 WHERE (SELECT step_id FROM undo_ctx) IS NULL;
               INSERT INTO undo_log (step_id, op, tbl, rid, row)
                 VALUES ((SELECT step_id FROM undo_ctx), '{op}', '{table}', {rid}, {row});
             END;"
        )
    };
    let row = format!("json_object({old_row})");
    [
        trigger("INSERT", "insert", "NEW.id", "NULL"),
        trigger("UPDATE", "update", "OLD.id", &row),
        trigger("DELETE", "delete", "OLD.id", &row),
    ]
    .concat()
}

/// Sets (or clears) the step the triggers file row changes under.
fn set_undo_ctx(conn: &Connection, step_id: Option<i64>) -> Result<(), Error> {
    conn.execute("UPDATE undo_ctx SET step_id = ?1", [step_id])?;
    Ok(())
}

/// The step undo (newest done) or redo (oldest undone) would replay. The
/// history is linear, so ids always run: all done steps, then all undone.
fn history_target(conn: &Connection, direction: Direction) -> Result<Option<HistoryStep>, Error> {
    use rusqlite::OptionalExtension;
    let sql = match direction {
        Direction::Undo => {
            "SELECT id, actor, session, description, undone_by FROM undo_steps
             WHERE state = 'done' ORDER BY id DESC LIMIT 1"
        }
        Direction::Redo => {
            "SELECT id, actor, session, description, undone_by FROM undo_steps
             WHERE state = 'undone' ORDER BY id ASC LIMIT 1"
        }
    };
    Ok(conn
        .query_row(sql, [], |row| {
            Ok(HistoryStep {
                id: row.get(0)?,
                actor: row.get(1)?,
                session: row.get(2)?,
                description: row.get(3)?,
                undone_by: row.get(4)?,
            })
        })
        .optional()?)
}

/// Reverses every row change of the step, newest first, and records the
/// reversal under the same step, so replaying it again flips it back. Newest
/// first keeps the parent_id foreign key intact: a subtree is deleted
/// children-first, so its reversal inserts every parent before its children.
///
/// Every statement must hit exactly one row; anything else means the data
/// no longer matches the history, and the replay is undone back to the
/// savepoint. Returns the ids of the task rows it touched.
fn replay(conn: &Connection, step_id: i64) -> Result<Vec<i64>, ReplayError> {
    conn.execute_batch("SAVEPOINT replay")?;
    match replay_entries(conn, step_id) {
        Ok(ids) => {
            conn.execute_batch("RELEASE replay")?;
            Ok(ids)
        }
        Err(ReplayError::Diverged) => {
            conn.execute_batch("ROLLBACK TO replay; RELEASE replay")?;
            Err(ReplayError::Diverged)
        }
        Err(err) => Err(err),
    }
}

fn replay_entries(conn: &Connection, step_id: i64) -> Result<Vec<i64>, ReplayError> {
    let entries: Vec<(String, String, i64, Option<String>)> = {
        let mut stmt = conn.prepare(
            "SELECT op, tbl, rid, row FROM undo_log WHERE step_id = ?1 ORDER BY seq DESC",
        )?;
        stmt.query_map([step_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<Result<_, _>>()?
    };
    conn.execute("DELETE FROM undo_log WHERE step_id = ?1", [step_id])?;
    set_undo_ctx(conn, Some(step_id)).map_err(ReplayError::Failed)?;
    let mut affected_task_ids = Vec::new();
    for (op, tbl, rid, row) in &entries {
        let sql = reverse_sql(op, tbl).ok_or(ReplayError::Diverged)?;
        let changed = match op.as_str() {
            "insert" => conn.execute(&sql, [rid]),
            _ => conn.execute(&sql, rusqlite::params![rid, row]),
        };
        match changed {
            Ok(1) => {}
            Ok(_) => return Err(ReplayError::Diverged),
            Err(rusqlite::Error::SqliteFailure(failure, _))
                if failure.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                return Err(ReplayError::Diverged);
            }
            Err(err) => return Err(err.into()),
        }
        if tbl == "tasks" && !affected_task_ids.contains(rid) {
            affected_task_ids.push(*rid);
        }
    }
    Ok(affected_task_ids)
}

/// The fixed SQL that reverses one logged change: `?1` is the row id and
/// `?2` the JSON of the row before the change. Built only from the column
/// lists above, never from stored text, so nothing in the database file can
/// make undo run SQL of its choosing.
fn reverse_sql(op: &str, table: &str) -> Option<String> {
    let columns = table_columns(table)?;
    let extract = |c: &&str| format!("json_extract(?2, '$.{c}')");
    match op {
        "insert" => Some(format!("DELETE FROM {table} WHERE id = ?1")),
        "update" => {
            let assignments = columns
                .iter()
                .map(|c| format!("{c} = {}", extract(c)))
                .collect::<Vec<_>>()
                .join(", ");
            Some(format!("UPDATE {table} SET {assignments} WHERE id = ?1"))
        }
        "delete" => {
            let names = columns.join(", ");
            let values = columns.iter().map(extract).collect::<Vec<_>>().join(", ");
            Some(format!(
                "INSERT INTO {table} (id, {names}) VALUES (?1, {values})"
            ))
        }
        _ => None,
    }
}

/// Folds consecutive steps into the last of them: their log entries move
/// over (seq order is kept, so replay order is too) and the rest go.
fn merge_steps(conn: &Connection, ids: &[i64], description: &str) -> Result<(), Error> {
    let Some((&target, rest)) = ids.split_last() else {
        return Ok(());
    };
    for &id in rest {
        conn.execute(
            "UPDATE undo_log SET step_id = ?1 WHERE step_id = ?2",
            [target, id],
        )?;
        conn.execute("DELETE FROM undo_steps WHERE id = ?1", [id])?;
    }
    conn.execute(
        "UPDATE undo_steps SET description = ?1 WHERE id = ?2",
        rusqlite::params![description, target],
    )?;
    Ok(())
}

/// Switches the database to WAL so that readers (the TUI, an MCP server)
/// never block on a writer. The mode is stored in the file, so it only has
/// to succeed once: if another process holds the lock right now, opening
/// carries on instead of failing. In-memory databases stay in "memory" mode,
/// and read-only files keep whatever mode they have.
fn enable_wal(conn: &Connection) -> Result<(), Error> {
    // Switching writes the file header. A read-only file keeps its current
    // mode, which is still fine for browsing.
    if conn.is_readonly(rusqlite::MAIN_DB)? {
        return Ok(());
    }
    match conn.query_row("PRAGMA journal_mode = WAL", [], |row| {
        row.get::<_, String>(0)
    }) {
        Ok(_) => Ok(()),
        Err(err) => {
            let err = Error::from(err);
            if err.is_busy() { Ok(()) } else { Err(err) }
        }
    }
}

/// How long a write waits for another process (the TUI, an MCP server) to
/// release the lock before failing with a busy error. Set explicitly
/// because rusqlite documents its own default as subject to change.
const BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Newest `PRAGMA user_version` this code can read and write.
const SCHEMA_VERSION: i64 = 2;

fn migrate(conn: &Connection) -> Result<(), Error> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version > SCHEMA_VERSION {
        return Err(Error::UnsupportedSchema {
            found: version,
            supported: SCHEMA_VERSION,
        });
    }
    if version == SCHEMA_VERSION {
        // Nothing to write, so no transaction: read-only files still open.
        return Ok(());
    }
    // Table rebuilds need foreign keys off, and the pragma is a no-op inside
    // a transaction, so it is toggled around it, and always switched back.
    conn.execute_batch("PRAGMA foreign_keys = OFF")?;
    let migrated = run_migrations(conn, version);
    let restored = conn.execute_batch("PRAGMA foreign_keys = ON");
    migrated?;
    Ok(restored?)
}

/// Applies every migration after `version` in one transaction, so a failure
/// leaves the file exactly as it was.
fn run_migrations(conn: &Connection, version: i64) -> Result<(), Error> {
    let tx = conn.unchecked_transaction()?;
    if version < 1 {
        tx.execute_batch(MIGRATION_V1)?;
    }
    if version < 2 {
        tx.execute_batch(MIGRATION_V2)?;
        // Foreign keys are off during the rebuild, so check them before
        // committing; returning early rolls everything back.
        let violations: i64 =
            tx.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
                row.get(0)
            })?;
        if violations > 0 {
            return Err(Error::MigrationFailed { violations });
        }
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Filter, NewTask};

    /// Runs a direct write inside an undo step of `db`, as every write
    /// must be; for test set-ups no public method makes.
    fn logged<T>(
        db: &Db,
        write: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> Result<T, Error> {
        db.with_action(|tx| Ok((write(tx)?, "test write".to_string())))
    }

    fn tail(parent: Option<i64>) -> Placement {
        Placement::Tail { parent }
    }

    fn default_status(db: &Db) -> i64 {
        db.default_status_id().unwrap()
    }

    /// Picks a seeded status other than the default, for tests that must
    /// observe a status actually changing.
    fn non_default_status(db: &Db) -> i64 {
        db.list_statuses()
            .unwrap()
            .into_iter()
            .find(|s| !s.is_default)
            .unwrap()
            .id
    }

    // Tests that creating a task with an unknown status id is rejected.
    // Given: a fresh database (seeded status ids do not include 999)
    // When: create_task is called with status_id = 999
    // Then: it fails with a foreign key violation instead of storing a task
    //       that references no status
    #[test]
    fn create_task_with_unknown_status_id_violates_fk() {
        let db = Db::open_in_memory("test").unwrap();

        let result = db.create_task(tail(None), "t", Some(999));

        assert!(
            matches!(result, Err(Error::Sqlite(_))),
            "create with unknown status id should fail, got {result:?}"
        );
        let count: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM tasks", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0, "no task row must be left behind");
    }

    // Tests that opening a fresh database applies every migration.
    // Given: a brand-new in-memory database
    // When: Db::open_in_memory is called
    // Then: user_version is the latest schema version and the tasks table
    //       exists
    #[test]
    fn open_migrates_fresh_db_to_latest() {
        let db = Db::open_in_memory("test").unwrap();

        let version: i64 = db
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        let count: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'tasks'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "table `tasks` should exist");
    }

    /// Writes the full v1 schema plus `extra_sql`, then stamps the file with
    /// a schema version newer than this code knows, as a future stask would
    /// leave it. Starting from real v1 tables means only the version guard
    /// can make `Db::open` fail.
    fn create_newer_db(path: &Path, extra_sql: &str) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(MIGRATION_V1).unwrap();
        conn.execute_batch(extra_sql).unwrap();
        conn.execute_batch(&format!("PRAGMA user_version = {}", SCHEMA_VERSION + 1))
            .unwrap();
    }

    fn count_rows(conn: &Connection, table: &str) -> i64 {
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap()
    }

    /// Creates a schema-v1 database file, as stask 1.x left it, then runs
    /// `extra_sql` on it with foreign keys off so tests can plant any row.
    fn create_v1_db(path: &Path, extra_sql: &str) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(MIGRATION_V1).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        conn.execute_batch(extra_sql).unwrap();
    }

    /// Every column of every row of `table`, rendered as text in id order,
    /// so two schema versions' contents can be compared directly.
    fn dump_rows(conn: &Connection, table: &str) -> Vec<Vec<String>> {
        let mut stmt = conn
            .prepare(&format!("SELECT * FROM {table} ORDER BY id"))
            .unwrap();
        let columns = stmt.column_count();
        stmt.query_map([], |row| {
            (0..columns)
                .map(|i| {
                    let value: rusqlite::types::Value = row.get(i)?;
                    Ok(format!("{value:?}"))
                })
                .collect()
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
    }

    // Tests that migrating a v1 database to v2 keeps every value.
    // Given: a v1 database with a custom status, a parent task and a child
    //        task carrying a note, a due date, a non-default status and
    //        fixed timestamps
    // When: Db::open migrates it
    // Then: user_version is 2, and every column of every status and task
    //       row is unchanged, ids included
    #[test]
    fn migration_to_v2_keeps_all_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stask.db");
        create_v1_db(
            &path,
            "INSERT INTO statuses (id, label, kind, color, key, display_order, is_default)
               VALUES (9, 'Waiting', 'open', 'blue', 'w', 5, 0);
             INSERT INTO tasks (id, parent_id, display_order, status_id, title, due, note, created_at, updated_at)
               VALUES (3, NULL, 0, 1, 'parent', NULL, '', '2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z'),
                      (7, 3, 0, 9, 'child', '2026-02-03', 'a note', '2026-01-03T00:00:00Z', '2026-01-04T00:00:00Z');",
        );
        let (statuses_before, tasks_before) = {
            let conn = Connection::open(&path).unwrap();
            (dump_rows(&conn, "statuses"), dump_rows(&conn, "tasks"))
        };

        let db = Db::open(&path, "test").unwrap();

        let version: i64 = db
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 2);
        assert_eq!(dump_rows(&db.conn, "statuses"), statuses_before);
        assert_eq!(dump_rows(&db.conn, "tasks"), tasks_before);
    }

    // Tests that ids are never reused after the migration. Undo history
    // refers to rows by id, so a reused id would make it hit the wrong row.
    // Given: a migrated v1 database holding tasks 1 and 2, and a custom
    //        status that has the highest status id
    // When: the task and the status with the highest ids are deleted and
    //       a new task and a new status are created
    // Then: the new rows get ids above the deleted ones
    #[test]
    fn ids_are_not_reused_after_migration_to_v2() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stask.db");
        create_v1_db(
            &path,
            "INSERT INTO statuses (id, label, kind, color, key, display_order, is_default)
               VALUES (9, 'Waiting', 'open', 'blue', 'w', 5, 0);
             INSERT INTO tasks (id, parent_id, display_order, status_id, title, note, created_at, updated_at)
               VALUES (1, NULL, 0, 1, 'a', '', '', ''), (2, NULL, 1, 1, 'b', '', '', '');",
        );
        let db = Db::open(&path, "test").unwrap();

        db.delete_subtree(2).unwrap();
        db.delete_status(9).unwrap();
        let task = db
            .create_task(tail(None), "new", Some(default_status(&db)))
            .unwrap();
        let status = db
            .create_status("New", StatusKind::Open, "red", 'n')
            .unwrap();

        assert!(task.id > 2, "task id {} was reused", task.id);
        assert!(status.id > 9, "status id {} was reused", status.id);
    }

    // Tests that the v2 schema lets a task have no status.
    // Given: a database opened at the latest version
    // When: a task row with status_id NULL is inserted directly in SQL
    // Then: the insert succeeds and the row reads back with a NULL status
    #[test]
    fn v2_schema_accepts_tasks_without_status() {
        let db = Db::open_in_memory("test").unwrap();

        logged(&db, |c| c.execute(
                "INSERT INTO tasks (parent_id, display_order, status_id, title, created_at, updated_at)
                 VALUES (NULL, 0, NULL, 'category', '', '')",
                [],
            ))
            .unwrap();

        let status: Option<i64> = db
            .conn
            .query_row("SELECT status_id FROM tasks", [], |row| row.get(0))
            .unwrap();
        assert_eq!(status, None);
    }

    // Tests that the v2 schema holds the shared undo history tables and that
    // their CHECK constraints reject values replay does not understand.
    // Given: a database opened at the latest version
    // When: sqlite_master is inspected and rows with an unknown step state,
    //       log op and log table are inserted
    // Then: undo_steps, undo_log and undo_log_step exist, and each of the
    //       three inserts fails
    #[test]
    fn v2_schema_has_checked_undo_history_tables() {
        let db = Db::open_in_memory("test").unwrap();
        let exists = |name: &str| -> bool {
            db.conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE name = ?1",
                    [name],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap()
                == 1
        };

        assert!(exists("undo_steps"));
        assert!(exists("undo_log"));
        assert!(exists("undo_log_step"));
        db.conn
            .execute(
                "INSERT INTO undo_steps (id, actor, session, description, state)
                 VALUES (1, 'a', 's', 'd', 'done')",
                [],
            )
            .unwrap();
        let rejected = |sql: &str| db.conn.execute(sql, []).is_err();
        assert!(rejected(
            "INSERT INTO undo_steps (actor, session, description, state)
             VALUES ('a', 's', 'd', 'gone')"
        ));
        assert!(rejected(
            "INSERT INTO undo_log (step_id, op, tbl, rid) VALUES (1, 'drop', 'tasks', 1)"
        ));
        assert!(rejected(
            "INSERT INTO undo_log (step_id, op, tbl, rid) VALUES (1, 'insert', 'undo_steps', 1)"
        ));
    }

    // Tests that a v1 database whose rows break a foreign key is not
    // migrated at all, so nothing is lost and the user can fix it by hand.
    // Given: a v1 database holding a task whose status 999 does not exist
    // When: Db::open tries to migrate it
    // Then: it fails with MigrationFailed reporting one violation, and the
    //       file is still at user_version 1 with the task row intact
    #[test]
    fn migration_with_foreign_key_violation_fails_and_keeps_v1() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stask.db");
        create_v1_db(
            &path,
            "INSERT INTO tasks (id, parent_id, display_order, status_id, title, note, created_at, updated_at)
               VALUES (1, NULL, 0, 999, 'orphan', '', '', '');",
        );

        let err = Db::open(&path, "test").map(|_| ()).unwrap_err();

        assert!(
            matches!(err, Error::MigrationFailed { violations: 1 }),
            "got {err:?}"
        );
        let conn = Connection::open(&path).unwrap();
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 1);
        assert_eq!(count_rows(&conn, "tasks"), 1);
    }

    // Tests that a database written by a newer schema is rejected unchanged.
    // Given: a file database holding the full v1 schema, one task, and a
    //        `marker` table with one row, stamped one version newer than
    //        SCHEMA_VERSION
    // When: Db::open is called on it
    // Then: it fails with UnsupportedSchema, the file bytes are identical to
    //       before, and a raw reopen still sees the newer version, the
    //       marker row, and the task row
    #[test]
    fn open_rejects_newer_schema_without_modifying_db() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stask.db");
        create_newer_db(
            &path,
            "CREATE TABLE marker(x);
             INSERT INTO marker (x) VALUES ('future');
             INSERT INTO tasks (display_order, status_id, title, created_at, updated_at)
               VALUES (0, 1, 'kept', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');",
        );
        let before = std::fs::read(&path).unwrap();

        let result = Db::open(&path, "test");

        assert!(
            matches!(result, Err(Error::UnsupportedSchema { .. })),
            "newer schema must be rejected, got: {:?}",
            result.as_ref().map(|_| ())
        );
        drop(result);
        assert!(
            std::fs::read(&path).unwrap() == before,
            "rejected open must not modify the database file"
        );
        let conn = Connection::open(&path).unwrap();
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION + 1);
        assert_eq!(count_rows(&conn, "marker"), 1);
        assert_eq!(count_rows(&conn, "tasks"), 1);
    }

    // Tests that every open handle gets its own session, which ownership
    // checks rely on.
    // Given: nothing
    // When: two in-memory databases are opened with the same actor
    // Then: their sessions differ and each keeps the given actor
    #[test]
    fn each_open_handle_has_its_own_session() {
        let first = Db::open_in_memory("tui").unwrap();
        let second = Db::open_in_memory("tui").unwrap();

        assert_ne!(first.session, second.session);
        assert_eq!(first.actor, "tui");
    }

    // Tests that opening a file database switches it to WAL mode.
    // Given: a fresh file database path
    // When: Db::open is called, and the file is then inspected through a
    //       separate connection
    // Then: the journal mode stored in the file is "wal"
    #[test]
    fn open_switches_file_database_to_wal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stask.db");
        let _db = Db::open(&path, "test").unwrap();

        let conn = Connection::open(&path).unwrap();
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();

        assert_eq!(mode, "wal");
    }

    // Tests that a write waits for another connection's lock instead of
    // failing. A deferred transaction that reads before writing would get
    // SQLITE_BUSY at once, without the busy handler, when it tries to
    // upgrade; move_task reads the row before it writes, so it exercises
    // exactly that upgrade.
    // Given: a file database with root tasks "first" and "second", and a
    //        second connection holding a write transaction
    // When: move_task("first", Down) runs on another thread, and while it
    //       waits the second connection inserts "middle" right after
    //       "first" and commits
    // Then: move_task was still waiting when the lock was released, then
    //       succeeds, and swaps "first" with "middle" — the neighbour in
    //       the state it waited for, not the one it would have read before
    #[test]
    fn write_waits_for_other_connection_instead_of_failing_busy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stask.db");
        let db = Db::open(&path, "test").unwrap();
        let first = db
            .create_task(tail(None), "first", Some(default_status(&db)))
            .unwrap();
        db.create_task(tail(None), "second", Some(default_status(&db)))
            .unwrap();
        let other = Connection::open(&path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();

        let writer = std::thread::spawn(move || {
            let result = db.move_task(first.id, TaskMove::Down);
            (db, result)
        });
        // Gives the writer time to start and block on the lock; if it has not
        // started yet, the test merely passes without exercising the wait.
        std::thread::sleep(std::time::Duration::from_millis(300));
        let still_waiting = !writer.is_finished();
        other
            .execute_batch(
                "UPDATE tasks SET display_order = 2 WHERE title = 'second';
                 INSERT INTO tasks (parent_id, display_order, title, status_id, created_at, updated_at)
                 VALUES (NULL, 1, 'middle', 1, '', '');
                 COMMIT;",
            )
            .unwrap();
        let (db, result) = writer.join().unwrap();

        assert!(
            still_waiting,
            "move_task returned before the lock was released"
        );
        result.expect("move_task must wait for the lock, not fail busy");
        assert_eq!(
            titles_of(&db.list_children(None).unwrap()),
            ["middle", "first", "second"]
        );
    }

    // Tests the undo description of every action not covered by a
    // dedicated test, so moving the description reads around cannot change
    // the messages the TUI shows.
    // Given: an in-memory database with the seeded statuses, two root
    //        tasks "a" and "b", and a freshly created status "New"
    // When: each action is performed and immediately undone
    // Then: each undo outcome carries the expected description
    #[test]
    fn undo_descriptions_name_the_action_and_its_target() {
        let db = Db::open_in_memory("test").unwrap();
        let a = db
            .create_task(tail(None), "a", Some(default_status(&db)))
            .unwrap();
        db.create_task(tail(None), "b", Some(default_status(&db)))
            .unwrap();
        let done = db
            .list_statuses()
            .unwrap()
            .into_iter()
            .find(|s| s.label == "Done")
            .unwrap();
        let undo_description = || db.undo().unwrap().expect("action was recorded").description;

        db.set_status(a.id, Some(done.id)).unwrap();
        assert_eq!(undo_description(), "set status of \"a\" to \"Done\"");
        db.move_task(a.id, TaskMove::Down).unwrap();
        assert_eq!(undo_description(), "move \"a\"");
        db.reparent(a.id, tail(None)).unwrap();
        assert_eq!(undo_description(), "move \"a\"");
        db.update_status_kind(done.id, StatusKind::Open).unwrap();
        assert_eq!(undo_description(), "update status \"Done\"");
        db.update_status_color(done.id, "red").unwrap();
        assert_eq!(undo_description(), "update status \"Done\"");
        db.update_status_key(done.id, 'z').unwrap();
        assert_eq!(undo_description(), "update status \"Done\"");
        db.move_status(done.id, StatusMove::Up).unwrap();
        assert_eq!(undo_description(), "move status \"Done\"");
        db.set_default_status(done.id).unwrap();
        assert_eq!(undo_description(), "set default status \"Done\"");
        let new = db
            .create_status("New", StatusKind::Open, "blue", 'n')
            .unwrap();
        db.delete_status(new.id).unwrap();
        assert_eq!(undo_description(), "delete status \"New\"");
        assert_eq!(undo_description(), "create status \"New\"");
    }

    // Tests that data_version reports changes made by other connections only.
    // Given: two Db handles opened on the same file database
    // When: the first handle writes, and then the second handle writes
    // Then: the first handle's data_version is unchanged by its own write
    //       and changes after the second handle's write
    #[test]
    fn data_version_changes_only_on_other_connections_commits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stask.db");
        let db = Db::open(&path, "test").unwrap();
        let other = Db::open(&path, "test").unwrap();
        let initial = db.data_version().unwrap();

        db.create_task(tail(None), "own", Some(default_status(&db)))
            .unwrap();
        let after_own_write = db.data_version().unwrap();
        other
            .create_task(tail(None), "other", Some(default_status(&other)))
            .unwrap();
        let after_other_write = db.data_version().unwrap();

        assert_eq!(after_own_write, initial);
        assert_ne!(after_other_write, after_own_write);
    }

    // Tests that load_all returns the same data as the individual queries.
    // Given: an in-memory database with the seeded statuses, a non-default
    //        default status, and a parent task with one child
    // When: load_all is called
    // Then: its statuses, tasks and default status id equal what
    //       list_statuses, list_all and default_status_id return
    #[test]
    fn load_all_matches_the_individual_queries() {
        let db = Db::open_in_memory("test").unwrap();
        db.set_default_status(non_default_status(&db)).unwrap();
        let parent = db
            .create_task(tail(None), "parent", Some(default_status(&db)))
            .unwrap();
        db.create_task(tail(Some(parent.id)), "child", Some(default_status(&db)))
            .unwrap();

        let snapshot = db.load_all().unwrap();

        assert_eq!(snapshot.statuses, db.list_statuses().unwrap());
        assert_eq!(snapshot.tasks, db.list_all().unwrap());
        assert_eq!(snapshot.default_status_id, db.default_status_id().unwrap());
    }

    // Tests that a read-only database file that is not in WAL mode still
    // opens. Switching to WAL has to write the file header, which a
    // read-only file refuses; stask 1.x opened such files for browsing.
    // Given: a database at the latest schema version in rollback-journal
    //        mode, made read-only
    // When: Db::open is called on it and its tasks are listed
    // Then: both succeed and the file stays in "delete" journal mode
    #[test]
    fn open_read_only_rollback_journal_database_succeeds() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stask.db");
        Connection::open(&path)
            .unwrap()
            .execute_batch(&format!(
                "PRAGMA foreign_keys = OFF; {MIGRATION_V1} {MIGRATION_V2}"
            ))
            .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();

        let result = Db::open(&path, "test").and_then(|db| db.list_all());

        let conn = Connection::open(&path).unwrap();
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert!(result.is_ok(), "read-only open failed: {result:?}");
        assert_eq!(mode, "delete");
    }

    // Tests that failing to switch to WAL because of a lock does not fail
    // the open: the mode is stored in the file, so a later open retries.
    // Given: a v1 database in rollback-journal mode, another connection
    //        holding a write transaction on it, and a connection with a
    //        zero busy timeout
    // When: enable_wal runs on that connection
    // Then: it returns Ok and the file stays in "delete" mode
    #[test]
    fn enable_wal_tolerates_a_locked_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stask.db");
        Connection::open(&path)
            .unwrap()
            .execute_batch(MIGRATION_V1)
            .unwrap();
        let other = Connection::open(&path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        let conn = Connection::open(&path).unwrap();
        conn.busy_timeout(std::time::Duration::ZERO).unwrap();

        let result = enable_wal(&conn);

        other.execute_batch("COMMIT").unwrap();
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert!(result.is_ok(), "busy must be tolerated: {result:?}");
        assert_eq!(mode, "delete");
    }

    // Tests that writes wait a fixed time for another process's lock instead
    // of relying on rusqlite's default, which it may change.
    // Given: a freshly opened in-memory database
    // When: its busy timeout is read back
    // Then: it is 5000 milliseconds
    #[test]
    fn open_sets_a_five_second_busy_timeout() {
        let db = Db::open_in_memory("test").unwrap();

        let timeout: i64 = db
            .conn
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .unwrap();

        assert_eq!(timeout, 5000);
    }

    // Tests that a write blocked by another connection's lock reports busy.
    // Given: a file database, a second connection holding a write
    //        transaction on it, and the Db's busy timeout set to zero
    // When: the Db tries to rename a task
    // Then: it fails with an error whose is_busy() is true
    #[test]
    fn write_blocked_by_other_connection_is_busy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stask.db");
        let db = Db::open(&path, "test").unwrap();
        let task = db
            .create_task(tail(None), "t", Some(default_status(&db)))
            .unwrap();
        let other = Connection::open(&path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        db.conn.busy_timeout(std::time::Duration::ZERO).unwrap();

        let err = db.rename_task(task.id, "renamed").unwrap_err();

        assert!(err.is_busy(), "expected a busy error, got {err:?}");
    }

    // Tests that a sqlite failure other than a lock is not reported as busy.
    // Given: an in-memory database without status 999
    // When: create_task is called with status 999, which violates the
    //       foreign key inside sqlite
    // Then: the error is a sqlite error and is_busy() is false
    #[test]
    fn sqlite_failure_other_than_busy_is_not_busy() {
        let db = Db::open_in_memory("test").unwrap();

        let err = db.create_task(tail(None), "t", Some(999)).unwrap_err();

        assert!(matches!(err, Error::Sqlite(_)), "got {err:?}");
        assert!(!err.is_busy());
    }

    // Tests that a write that failed busy changed nothing and can be retried.
    // Given: a file database with task "t", another connection holding a
    //        write transaction, and the Db's busy timeout set to zero
    // When: rename_task fails busy, the other connection commits, and the
    //       rename is retried
    // Then: the failed attempt left the title and the undo history alone,
    //       the retry succeeds, and one undo reverts it back to "t"
    #[test]
    fn busy_write_changes_nothing_and_can_be_retried() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stask.db");
        let db = Db::open(&path, "test").unwrap();
        let task = db
            .create_task(tail(None), "t", Some(default_status(&db)))
            .unwrap();
        let other = Connection::open(&path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        db.conn.busy_timeout(std::time::Duration::ZERO).unwrap();

        let failed = db.rename_task(task.id, "renamed");
        other.execute_batch("COMMIT").unwrap();
        let title_after_failure = db.list_all().unwrap()[0].title.clone();
        let retried = db.rename_task(task.id, "renamed");
        let undone = db.undo().unwrap().expect("the retry was recorded");

        assert!(failed.unwrap_err().is_busy());
        assert_eq!(title_after_failure, "t");
        retried.unwrap();
        assert_eq!(undone.description, "rename \"t\" → \"renamed\"");
        assert_eq!(db.list_all().unwrap()[0].title, "t");
        assert_eq!(
            db.undo().unwrap().map(|o| o.description),
            Some("create \"t\"".to_string()),
            "the failed attempt must not have added a step"
        );
    }

    // Tests that an undo that fails busy keeps the step for a later retry.
    // Given: a file database where "t" was renamed to "renamed", another
    //        connection holding a write transaction, and the Db's busy
    //        timeout set to zero
    // When: undo fails busy, the other connection commits, and undo is
    //       called again
    // Then: the second undo reverts the rename, so no history was lost
    #[test]
    fn busy_undo_keeps_the_step() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stask.db");
        let db = Db::open(&path, "test").unwrap();
        let task = db
            .create_task(tail(None), "t", Some(default_status(&db)))
            .unwrap();
        db.rename_task(task.id, "renamed").unwrap();
        let other = Connection::open(&path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        db.conn.busy_timeout(std::time::Duration::ZERO).unwrap();

        let failed = db.undo();
        other.execute_batch("COMMIT").unwrap();
        let retried = db.undo().unwrap().expect("the step must still be there");

        assert!(failed.unwrap_err().is_busy());
        assert_eq!(retried.description, "rename \"t\" → \"renamed\"");
        assert_eq!(db.list_all().unwrap()[0].title, "t");
    }

    // Tests that load_all does not keep its read snapshot open afterwards.
    // A leaked read transaction would pin this connection to old data and
    // the TUI would never see other processes' changes.
    // Given: two Db handles on the same file database, the first having
    //        already called load_all
    // When: the second handle creates a task, and the first calls load_all
    //       again and then writes
    // Then: the new task is in the second snapshot and the write succeeds
    #[test]
    fn load_all_sees_other_connections_later_commits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stask.db");
        let db = Db::open(&path, "test").unwrap();
        let other = Db::open(&path, "test").unwrap();
        db.load_all().unwrap();

        let created = other
            .create_task(tail(None), "from other", Some(default_status(&other)))
            .unwrap();
        let snapshot = db.load_all().unwrap();
        let write = db.rename_task(created.id, "renamed");

        assert!(snapshot.tasks.iter().any(|t| t.id == created.id));
        write.unwrap();
    }

    // Tests that the rejection names the version found and the one supported.
    // Given: a file database holding the full v1 schema but stamped one
    //        version newer than SCHEMA_VERSION
    // When: Db::open is called on it
    // Then: it fails with UnsupportedSchema carrying both versions, and its
    //       message names them and says the database is newer
    #[test]
    fn open_newer_schema_error_names_both_versions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stask.db");
        create_newer_db(&path, "");

        let err = Db::open(&path, "test").map(|_| ()).unwrap_err();

        let newer = SCHEMA_VERSION + 1;
        assert!(
            matches!(err, Error::UnsupportedSchema { found, supported }
                if found == newer && supported == SCHEMA_VERSION),
            "got {err:?}"
        );
        assert_eq!(
            err.to_string(),
            format!(
                "database schema version {newer} is newer than this stask supports (max {SCHEMA_VERSION})"
            )
        );
    }

    // Tests the lower edge of the version guard: a database whose version
    // equals the supported one must still open, with its data intact.
    // Given: a file database created by Db::open (at the supported
    //        version) holding one task, then closed
    // When: Db::open is called on it again
    // Then: it opens and still lists that task
    #[test]
    fn open_accepts_current_schema_version_and_keeps_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stask.db");
        {
            let db = Db::open(&path, "test").unwrap();
            db.create_task(tail(None), "kept", Some(default_status(&db)))
                .unwrap();
        }

        let db = Db::open(&path, "test").unwrap();

        let titles: Vec<String> = db
            .list_all()
            .unwrap()
            .into_iter()
            .map(|t| t.title)
            .collect();
        assert_eq!(titles, ["kept"]);
    }

    // Tests that a fresh database is seeded with the stock statuses.
    // Given: a brand-new in-memory database
    // When: Db::open_in_memory is called
    // Then: the statuses table holds exactly 5 seeded rows, of which exactly
    //       one is marked as the default
    #[test]
    fn open_seeds_statuses_with_single_default() {
        let db = Db::open_in_memory("test").unwrap();

        let total: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM statuses", [], |row| row.get(0))
            .unwrap();
        assert_eq!(total, 5);

        let defaults: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM statuses WHERE is_default = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(defaults, 1);
    }

    // Tests that list_statuses returns the seeded rows in display order.
    // Given: a fresh database whose seeded display orders are rearranged so
    //        that row order and display order disagree
    // When: list_statuses is called
    // Then: statuses come back sorted by display_order with every field
    //       (label/kind/color/key/is_default) populated from the table
    #[test]
    fn list_statuses_returns_all_in_display_order() {
        let db = Db::open_in_memory("test").unwrap();
        // Move the last seeded status ("Cancelled") to the front.
        logged(&db, |c| {
            c.execute(
                "UPDATE statuses SET display_order = -1 WHERE label = 'Cancelled'",
                [],
            )
        })
        .unwrap();

        let statuses = db.list_statuses().unwrap();

        assert_eq!(statuses.len(), 5);
        let labels: Vec<&str> = statuses.iter().map(|s| s.label.as_str()).collect();
        assert_eq!(labels, ["Cancelled", "Todo", "Ready", "Doing", "Done"]);
        let first = &statuses[0];
        assert_eq!(first.kind, StatusKind::Cancelled);
        assert_eq!(first.color, "dark_gray");
        assert_eq!(first.key, 'c');
        assert!(!first.is_default);
        assert!(statuses[1].is_default, "Todo is the seeded default");
    }

    // Tests that default_status_id resolves the is_default row.
    // Given: a fresh database, then the default flag moved to another row
    // When: default_status_id is called before and after the move
    // Then: it returns the id of whichever row currently has is_default = 1
    #[test]
    fn default_status_id_follows_the_default_flag() {
        let db = Db::open_in_memory("test").unwrap();
        let statuses = db.list_statuses().unwrap();
        let seeded_default = statuses.iter().find(|s| s.is_default).unwrap().id;
        assert_eq!(db.default_status_id().unwrap(), seeded_default);

        let other = statuses.iter().find(|s| !s.is_default).unwrap().id;
        logged(&db, |c| {
            c.execute("UPDATE statuses SET is_default = (id = ?1)", [other])
        })
        .unwrap();

        assert_eq!(db.default_status_id().unwrap(), other);
    }

    // Tests that foreign key enforcement is enabled on the connection.
    // Given: an open database with no rows in tasks
    // When: a task is inserted with a parent_id that does not exist
    // Then: the insert fails with a foreign key violation
    #[test]
    fn insert_with_missing_parent_violates_fk() {
        let db = Db::open_in_memory("test").unwrap();

        let result = logged(&db, |c| {
            c.execute(
            "INSERT INTO tasks (parent_id, display_order, title, status_id, created_at, updated_at)
             VALUES (999, 0, 't', 1, '', '')",
            [],
        )
        });

        let err = format!("{:?}", result.unwrap_err());
        assert!(
            err.contains("FOREIGN KEY constraint failed"),
            "insert with missing parent should fail on the foreign key, got {err}"
        );
    }

    // Tests that root-level tasks are appended with sequential display orders.
    // Given: an empty database
    // When: three tasks are created under the root (parent_id = None) with no
    //       insertion position (after = None)
    // Then: their display_order values are 0, 1, 2 in creation order
    #[test]
    fn create_task_appends_display_order_at_tail() {
        let db = Db::open_in_memory("test").unwrap();

        let a = db
            .create_task(tail(None), "a", Some(default_status(&db)))
            .unwrap();
        let b = db
            .create_task(tail(None), "b", Some(default_status(&db)))
            .unwrap();
        let c = db
            .create_task(tail(None), "c", Some(default_status(&db)))
            .unwrap();

        assert_eq!(a.display_order, 0);
        assert_eq!(b.display_order, 1);
        assert_eq!(c.display_order, 2);
    }

    // Tests that After follows the sibling wherever it is now: the parent is
    // read from the sibling when the write happens.
    // Given: two handles on one file; roots p and q, and task x under p
    // When: the MCP handle moves x under q, and the TUI then creates a task
    //       right after x
    // Then: the new task sits under q, right after x
    #[test]
    fn after_follows_a_sibling_moved_by_another_process() {
        let (_dir, tui, mcp) = two_handles();
        let status = default_status(&tui);
        let p = tui.create_task(tail(None), "p", Some(status)).unwrap();
        let q = tui.create_task(tail(None), "q", Some(status)).unwrap();
        let x = tui
            .create_task(tail(Some(p.id)), "x", Some(status))
            .unwrap();
        mcp.reparent(x.id, tail(Some(q.id))).unwrap();

        let new = tui
            .create_task(Placement::After(x.id), "new", Some(status))
            .unwrap();

        assert_eq!(new.parent_id, Some(q.id));
        assert_eq!(
            titles_of(&tui.list_children(Some(q.id)).unwrap()),
            ["x", "new"]
        );
    }

    // Tests placing after a task that no longer exists.
    // Given: an in-memory database without task 999
    // When: a task is created, a snapshot pasted, and a task moved, each
    //       after task 999
    // Then: each fails with TaskNotFound(999) and nothing is recorded
    #[test]
    fn placing_after_a_missing_task_is_task_not_found() {
        let db = Db::open_in_memory("test").unwrap();
        let status = default_status(&db);
        let t = db.create_task(tail(None), "t", Some(status)).unwrap();
        let snapshot = db.snapshot_subtree(t.id).unwrap();
        let before = history_rows(&db);

        let created = db.create_task(Placement::After(999), "new", Some(status));
        let pasted = db.paste_subtree(&snapshot, Placement::After(999), status);
        let moved = db.reparent(t.id, Placement::After(999));

        assert!(
            matches!(created, Err(Error::TaskNotFound(999))),
            "{created:?}"
        );
        assert!(
            matches!(pasted, Err(Error::TaskNotFound(999))),
            "{pasted:?}"
        );
        assert!(matches!(moved, Err(Error::TaskNotFound(999))), "{moved:?}");
        assert_eq!(history_rows(&db), before);
    }

    // Tests that a task cannot be moved to right after itself.
    // Given: a root task t
    // When: t is re-parented to After(t)
    // Then: it fails with InvalidPlacement(t) and t stays where it was
    #[test]
    fn reparent_after_itself_is_invalid() {
        let db = Db::open_in_memory("test").unwrap();
        let t = db
            .create_task(tail(None), "t", Some(default_status(&db)))
            .unwrap();

        let result = db.reparent(t.id, Placement::After(t.id));

        assert!(matches!(result, Err(Error::InvalidPlacement(id)) if id == t.id));
        assert_eq!(db.list_all().unwrap()[0], t);
    }

    // Tests that After a task's own descendant is a cycle.
    // Given: a chain a > b > c
    // When: a is re-parented to right after c (which would put a under b)
    // Then: it fails with CycleDetected and nothing moves
    #[test]
    fn reparent_after_own_descendant_is_a_cycle() {
        let db = Db::open_in_memory("test").unwrap();
        let status = default_status(&db);
        let a = db.create_task(tail(None), "a", Some(status)).unwrap();
        let b = db.create_task(tail(Some(a.id)), "b", Some(status)).unwrap();
        let c = db.create_task(tail(Some(b.id)), "c", Some(status)).unwrap();
        let before = db.list_all().unwrap();

        let result = db.reparent(a.id, Placement::After(c.id));

        assert!(
            matches!(result, Err(Error::CycleDetected { task, new_parent }) if task == a.id && new_parent == b.id),
            "{result:?}"
        );
        assert_eq!(db.list_all().unwrap(), before);
    }

    // Tests that a task can be inserted between existing siblings.
    // Given: three root tasks a(0), b(1), c(2)
    // When: a task is created right after b
    // Then: the new task gets display_order b+1 (= 2), the following sibling
    //       c is shifted to 3, and the resulting order is a, b, new, c
    #[test]
    fn create_task_after_a_sibling_lands_right_after_it() {
        let db = Db::open_in_memory("test").unwrap();
        db.create_task(tail(None), "a", Some(default_status(&db)))
            .unwrap();
        let b = db
            .create_task(tail(None), "b", Some(default_status(&db)))
            .unwrap();
        db.create_task(tail(None), "c", Some(default_status(&db)))
            .unwrap();

        let new = db
            .create_task(Placement::After(b.id), "new", Some(default_status(&db)))
            .unwrap();

        assert_eq!(new.display_order, b.display_order + 1);
        let roots = db.list_children(None).unwrap();
        let titles: Vec<&str> = roots.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(titles, ["a", "b", "new", "c"]);
        let orders: Vec<i64> = roots.iter().map(|t| t.display_order).collect();
        assert_eq!(orders, [0, 1, 2, 3], "orders must stay dense after shift");
    }

    // Tests that inserting after a sibling only shifts that sibling group.
    // Given: root tasks r1(0), r2(1) and children of r1: x(0), y(1)
    // When: a task is created under r1 with after = x's display_order
    // Then: r1's children become x, new, y while root orders are untouched
    #[test]
    fn create_task_insert_shifts_only_same_sibling_group() {
        let db = Db::open_in_memory("test").unwrap();
        let r1 = db
            .create_task(tail(None), "r1", Some(default_status(&db)))
            .unwrap();
        db.create_task(tail(None), "r2", Some(default_status(&db)))
            .unwrap();
        let x = db
            .create_task(tail(Some(r1.id)), "x", Some(default_status(&db)))
            .unwrap();
        db.create_task(tail(Some(r1.id)), "y", Some(default_status(&db)))
            .unwrap();

        db.create_task(Placement::After(x.id), "new", Some(default_status(&db)))
            .unwrap();

        let children = db.list_children(Some(r1.id)).unwrap();
        let titles: Vec<&str> = children.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(titles, ["x", "new", "y"]);
        let root_orders: Vec<i64> = db
            .list_children(None)
            .unwrap()
            .iter()
            .map(|t| t.display_order)
            .collect();
        assert_eq!(root_orders, [0, 1], "root siblings must not shift");
    }

    // Tests the field values of a newly created task.
    // Given: a fresh database and a non-default status picked from the seeds
    // When: a task is created with a title and that status id
    // Then: the caller-provided status id is stored and returned, due is
    //       NULL, note is empty, and created_at/updated_at are equal RFC 3339
    //       UTC timestamps
    #[test]
    fn create_task_stores_given_status_and_defaults() {
        let db = Db::open_in_memory("test").unwrap();
        let ready = non_default_status(&db);

        let task = db.create_task(tail(None), "t", Some(ready)).unwrap();

        assert_eq!(task.status_id, Some(ready));
        let stored: i64 = db
            .conn
            .query_row(
                "SELECT status_id FROM tasks WHERE id = ?1",
                [task.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored, ready);
        assert_eq!(task.due, None);
        assert_eq!(task.note, "");
        assert_eq!(task.created_at, task.updated_at);
        let parsed = chrono::DateTime::parse_from_rfc3339(&task.created_at).unwrap();
        assert_eq!(
            parsed.offset().local_minus_utc(),
            0,
            "timestamp must be UTC"
        );
    }

    // Tests that renaming updates the title and bumps updated_at only.
    // Given: a task whose created_at/updated_at are backdated to a fixed
    //        past timestamp (second-precision timestamps would otherwise be
    //        indistinguishable within one test run)
    // When: rename_task is called with a new title
    // Then: the stored title changes, updated_at moves off the old value,
    //       and created_at keeps the old value
    #[test]
    fn rename_task_updates_title_and_updated_at() {
        let db = Db::open_in_memory("test").unwrap();
        let task = db
            .create_task(tail(None), "old", Some(default_status(&db)))
            .unwrap();
        let past = "2000-01-01T00:00:00Z";
        logged(&db, |c| {
            c.execute(
                "UPDATE tasks SET created_at = ?1, updated_at = ?1 WHERE id = ?2",
                rusqlite::params![past, task.id],
            )
        })
        .unwrap();

        db.rename_task(task.id, "new").unwrap();

        let renamed = db
            .list_children(None)
            .unwrap()
            .into_iter()
            .find(|t| t.id == task.id)
            .unwrap();
        assert_eq!(renamed.title, "new");
        assert_eq!(renamed.created_at, past);
        assert_ne!(renamed.updated_at, past);
    }

    // Tests that renaming a nonexistent task is reported as an error.
    // Given: an empty database
    // When: rename_task is called with an id that matches no row
    // Then: it fails with TaskNotFound instead of silently updating nothing,
    //       so callers holding a stale id notice immediately
    #[test]
    fn rename_task_with_unknown_id_fails() {
        let db = Db::open_in_memory("test").unwrap();

        let result = db.rename_task(999, "new");

        assert!(matches!(result, Err(Error::TaskNotFound(999))));
    }

    // Tests that set_status updates the status and bumps updated_at only.
    // Given: a task whose created_at/updated_at are backdated to a fixed
    //        past timestamp (second-precision timestamps would otherwise be
    //        indistinguishable within one test run)
    // When: set_status is called with a non-default seeded status id
    // Then: the stored status id becomes that id, updated_at moves off the
    //       old value, and created_at keeps the old value
    #[test]
    fn set_status_updates_status_and_updated_at() {
        let db = Db::open_in_memory("test").unwrap();
        let doing = non_default_status(&db);
        let task = db
            .create_task(tail(None), "t", Some(default_status(&db)))
            .unwrap();
        let past = "2000-01-01T00:00:00Z";
        logged(&db, |c| {
            c.execute(
                "UPDATE tasks SET created_at = ?1, updated_at = ?1 WHERE id = ?2",
                rusqlite::params![past, task.id],
            )
        })
        .unwrap();

        db.set_status(task.id, Some(doing)).unwrap();

        let updated = db
            .list_children(None)
            .unwrap()
            .into_iter()
            .find(|t| t.id == task.id)
            .unwrap();
        assert_eq!(updated.status_id, Some(doing));
        assert_eq!(updated.created_at, past);
        assert_ne!(updated.updated_at, past);
    }

    // Tests that setting the status of a nonexistent task is an error.
    // Given: an empty database
    // When: set_status is called with an id that matches no row
    // Then: it fails with TaskNotFound instead of silently updating nothing,
    //       so callers holding a stale id notice immediately
    #[test]
    fn set_status_with_unknown_id_fails() {
        let db = Db::open_in_memory("test").unwrap();

        let result = db.set_status(999, Some(1));

        assert!(matches!(result, Err(Error::TaskNotFound(999))));
    }

    // Tests that set_due stores the date and bumps updated_at only.
    // Given: a task whose created_at/updated_at are backdated to a fixed
    //        past timestamp (second-precision timestamps would otherwise be
    //        indistinguishable within one test run)
    // When: set_due is called with a valid YYYY-MM-DD date
    // Then: the stored due becomes that date, updated_at moves off the old
    //       value, and created_at keeps the old value
    #[test]
    fn set_due_stores_date_and_updates_updated_at() {
        let db = Db::open_in_memory("test").unwrap();
        let task = db
            .create_task(tail(None), "t", Some(default_status(&db)))
            .unwrap();
        let past = "2000-01-01T00:00:00Z";
        logged(&db, |c| {
            c.execute(
                "UPDATE tasks SET created_at = ?1, updated_at = ?1 WHERE id = ?2",
                rusqlite::params![past, task.id],
            )
        })
        .unwrap();

        db.set_due(task.id, Some("2026-09-15")).unwrap();

        let updated = db
            .list_children(None)
            .unwrap()
            .into_iter()
            .find(|t| t.id == task.id)
            .unwrap();
        assert_eq!(updated.due.as_deref(), Some("2026-09-15"));
        assert_eq!(updated.created_at, past);
        assert_ne!(updated.updated_at, past);
    }

    // Tests that set_due(None) clears an existing due date.
    // Given: a task with due = 2026-09-15
    // When: set_due is called with None
    // Then: the stored due is NULL again
    #[test]
    fn set_due_with_none_clears_the_date() {
        let db = Db::open_in_memory("test").unwrap();
        let task = db
            .create_task(tail(None), "t", Some(default_status(&db)))
            .unwrap();
        db.set_due(task.id, Some("2026-09-15")).unwrap();

        db.set_due(task.id, None).unwrap();

        assert_eq!(db.list_all().unwrap()[0].due, None);
    }

    // Tests that malformed or impossible dates are rejected up front.
    // Given: a task with no due date
    // When: set_due is called with a wrong separator, a day that does not
    //       exist, and a non-zero-padded (non-canonical) form
    // Then: each fails with InvalidDate carrying the input, and the stored
    //       due stays NULL (canonical storage keeps string comparison of
    //       dates correct)
    #[test]
    fn set_due_rejects_invalid_dates() {
        let db = Db::open_in_memory("test").unwrap();
        let task = db
            .create_task(tail(None), "t", Some(default_status(&db)))
            .unwrap();

        for bad in ["2026/09/15", "2026-02-30", "2026-9-5", "someday"] {
            let result = db.set_due(task.id, Some(bad));
            assert!(
                matches!(result, Err(Error::InvalidDate(ref d)) if d == bad),
                "`{bad}` should be rejected, got {result:?}"
            );
        }
        assert_eq!(db.list_all().unwrap()[0].due, None);
    }

    // Tests that setting the due date of a nonexistent task is an error.
    // Given: an empty database
    // When: set_due is called with an id that matches no row
    // Then: it fails with TaskNotFound instead of silently updating nothing,
    //       so callers holding a stale id notice immediately
    #[test]
    fn set_due_with_unknown_id_fails() {
        let db = Db::open_in_memory("test").unwrap();

        let result = db.set_due(999, Some("2026-09-15"));

        assert!(matches!(result, Err(Error::TaskNotFound(999))));
    }

    // Tests that set_note replaces the whole note.
    // Given: a task with an existing note and backdated timestamps
    // When: set_note is called with a new full text
    // Then: the stored note is exactly the new text, updated_at moves off
    //       the old value, and created_at keeps it
    #[test]
    fn set_note_replaces_note_and_updates_updated_at() {
        let db = Db::open_in_memory("test").unwrap();
        let task = db
            .create_task(tail(None), "t", Some(default_status(&db)))
            .unwrap();
        db.set_note(task.id, "old entry\n").unwrap();
        let past = "2000-01-01T00:00:00Z";
        logged(&db, |c| {
            c.execute(
                "UPDATE tasks SET created_at = ?1, updated_at = ?1 WHERE id = ?2",
                rusqlite::params![past, task.id],
            )
        })
        .unwrap();

        db.set_note(task.id, "# rewritten\n").unwrap();

        let updated = db.list_all().unwrap()[0].clone();
        assert_eq!(updated.note, "# rewritten\n");
        assert_eq!(updated.created_at, past);
        assert_ne!(updated.updated_at, past);
    }

    // Tests that replacing the note of a nonexistent task is an error.
    // Given: an empty database
    // When: set_note is called with an id that matches no row
    // Then: it fails with TaskNotFound instead of silently updating nothing
    #[test]
    fn set_note_with_unknown_id_fails() {
        let db = Db::open_in_memory("test").unwrap();

        let result = db.set_note(999, "text");

        assert!(matches!(result, Err(Error::TaskNotFound(999))));
    }

    // Tests that note edits are undoable actions.
    // Given: a task whose note was written once and then rewritten
    // When: undo runs twice
    // Then: the first undo restores the first text, the second restores the
    //       empty note, and each outcome names the task
    #[test]
    fn undo_of_note_edits_restores_previous_text() {
        let db = Db::open_in_memory("test").unwrap();
        let task = db
            .create_task(tail(None), "設計", Some(default_status(&db)))
            .unwrap();
        db.set_note(task.id, "entry\n").unwrap();
        db.set_note(task.id, "rewritten\n").unwrap();

        let outcome = db.undo().unwrap().expect("undo the rewrite");
        assert_eq!(outcome.description, "edit note \"設計\"");
        assert_eq!(db.list_all().unwrap()[0].note, "entry\n");

        let outcome = db.undo().unwrap().expect("undo the first write");
        assert_eq!(outcome.description, "edit note \"設計\"");
        assert_eq!(db.list_all().unwrap()[0].note, "");
    }

    // Tests that a due-date change is an undoable action.
    // Given: a task whose due was set to one date and then another
    // When: undo runs once
    // Then: the first date is back and the outcome names the task; a second
    //       undo restores the original NULL
    #[test]
    fn undo_of_set_due_restores_previous_value() {
        let db = Db::open_in_memory("test").unwrap();
        let task = db
            .create_task(tail(None), "設計", Some(default_status(&db)))
            .unwrap();
        db.set_due(task.id, Some("2026-09-15")).unwrap();
        db.set_due(task.id, Some("2026-10-01")).unwrap();

        let outcome = db.undo().unwrap().expect("undo the second set_due");
        assert_eq!(db.list_all().unwrap()[0].due.as_deref(), Some("2026-09-15"));
        assert_eq!(outcome.description, "set due \"設計\"");
        assert_eq!(outcome.affected_task_ids, [task.id]);

        db.undo().unwrap().expect("undo the first set_due");
        assert_eq!(db.list_all().unwrap()[0].due, None);
    }

    // Tests that list_all returns every task across all depths.
    // Given: two root tasks, a child under the first root, and a grandchild
    //        under that child
    // When: list_all is called
    // Then: all four tasks are returned, ordered by (parent_id, display_order)
    //       so sibling groups come out contiguous and in display order
    #[test]
    fn list_all_returns_every_task() {
        let db = Db::open_in_memory("test").unwrap();
        let r1 = db
            .create_task(tail(None), "r1", Some(default_status(&db)))
            .unwrap();
        db.create_task(tail(None), "r2", Some(default_status(&db)))
            .unwrap();
        let child = db
            .create_task(tail(Some(r1.id)), "child", Some(default_status(&db)))
            .unwrap();
        db.create_task(
            tail(Some(child.id)),
            "grandchild",
            Some(default_status(&db)),
        )
        .unwrap();

        let all = db.list_all().unwrap();

        let titles: Vec<&str> = all.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(titles, ["r1", "r2", "child", "grandchild"]);
    }

    // Tests that list_children(None) returns root tasks ordered by display_order.
    // Given: three root tasks whose display orders are rearranged to c(0), a(1), b(2),
    //        plus one child task under "a"
    // When: list_children(None) is called
    // Then: it returns exactly [c, a, b] (display_order, no child tasks)
    #[test]
    fn list_children_returns_roots_in_display_order() {
        let db = Db::open_in_memory("test").unwrap();
        let a = db
            .create_task(tail(None), "a", Some(default_status(&db)))
            .unwrap();
        let b = db
            .create_task(tail(None), "b", Some(default_status(&db)))
            .unwrap();
        let c = db
            .create_task(tail(None), "c", Some(default_status(&db)))
            .unwrap();
        db.create_task(tail(Some(a.id)), "child", Some(default_status(&db)))
            .unwrap();
        for (id, key) in [(c.id, 0), (a.id, 1), (b.id, 2)] {
            logged(&db, |c| {
                c.execute(
                    "UPDATE tasks SET display_order = ?1 WHERE id = ?2",
                    rusqlite::params![key, id],
                )
            })
            .unwrap();
        }

        let roots = db.list_children(None).unwrap();

        let titles: Vec<&str> = roots.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(titles, ["c", "a", "b"]);
    }

    /// Creates a small tree for structure-editing tests:
    /// roots a(0), b(1), c(2); children of b: x(0), y(1); child of x: leaf.
    /// Returns (a, b, c, x, y, leaf).
    fn structure_fixture(db: &Db) -> (Task, Task, Task, Task, Task, Task) {
        let status = default_status(db);
        let a = db.create_task(tail(None), "a", Some(status)).unwrap();
        let b = db.create_task(tail(None), "b", Some(status)).unwrap();
        let c = db.create_task(tail(None), "c", Some(status)).unwrap();
        let x = db.create_task(tail(Some(b.id)), "x", Some(status)).unwrap();
        let y = db.create_task(tail(Some(b.id)), "y", Some(status)).unwrap();
        let leaf = db
            .create_task(tail(Some(x.id)), "leaf", Some(status))
            .unwrap();
        (a, b, c, x, y, leaf)
    }

    fn titles_of(tasks: &[Task]) -> Vec<String> {
        tasks.iter().map(|t| t.title.clone()).collect()
    }

    fn orders_of(tasks: &[Task]) -> Vec<i64> {
        tasks.iter().map(|t| t.display_order).collect()
    }

    // Tests moving a task down within its sibling group.
    // Given: roots a(0), b(1), c(2) where b has children (which must not move)
    // When: a is moved down
    // Then: the root order becomes b, a, c with dense orders 0, 1, 2, and
    //       b's children keep their own display orders
    #[test]
    fn move_task_down_swaps_with_next_sibling() {
        let db = Db::open_in_memory("test").unwrap();
        let (a, b, ..) = structure_fixture(&db);

        db.move_task(a.id, TaskMove::Down).unwrap();

        let roots = db.list_children(None).unwrap();
        assert_eq!(titles_of(&roots), ["b", "a", "c"]);
        assert_eq!(orders_of(&roots), [0, 1, 2]);
        let children = db.list_children(Some(b.id)).unwrap();
        assert_eq!(orders_of(&children), [0, 1], "child group must not shift");
    }

    // Tests moving a task up within its sibling group.
    // Given: children of b: x(0), y(1)
    // When: y is moved up
    // Then: the child order becomes y, x while the root group is untouched
    #[test]
    fn move_task_up_swaps_with_previous_sibling() {
        let db = Db::open_in_memory("test").unwrap();
        let (_, b, _, _, y, _) = structure_fixture(&db);

        db.move_task(y.id, TaskMove::Up).unwrap();

        let children = db.list_children(Some(b.id)).unwrap();
        assert_eq!(titles_of(&children), ["y", "x"]);
        assert_eq!(titles_of(&db.list_children(None).unwrap()), ["a", "b", "c"]);
    }

    // Tests moving at the edges of a sibling group.
    // Given: roots a(0), b(1), c(2)
    // When: a is moved up and c is moved down
    // Then: both calls succeed as no-ops and the order is unchanged
    #[test]
    fn move_task_at_edges_is_noop() {
        let db = Db::open_in_memory("test").unwrap();
        let (a, _, c, ..) = structure_fixture(&db);

        db.move_task(a.id, TaskMove::Up).unwrap();
        db.move_task(c.id, TaskMove::Down).unwrap();

        let roots = db.list_children(None).unwrap();
        assert_eq!(titles_of(&roots), ["a", "b", "c"]);
        assert_eq!(orders_of(&roots), [0, 1, 2]);
    }

    // Tests that sibling movement never crosses into another group.
    // Given: root b's last child y, with root c following b at the root level
    // When: y is moved down (no next sibling within b)
    // Then: the call is a no-op; y does not swap with anything outside b
    #[test]
    fn move_task_does_not_cross_sibling_groups() {
        let db = Db::open_in_memory("test").unwrap();
        let (_, b, _, _, y, _) = structure_fixture(&db);

        db.move_task(y.id, TaskMove::Down).unwrap();

        assert_eq!(
            titles_of(&db.list_children(Some(b.id)).unwrap()),
            ["x", "y"]
        );
        assert_eq!(titles_of(&db.list_children(None).unwrap()), ["a", "b", "c"]);
    }

    // Tests moving a nonexistent task.
    // Given: an id (999) that matches no task row
    // When: move_task is called
    // Then: it fails with TaskNotFound
    #[test]
    fn move_unknown_task_fails() {
        let db = Db::open_in_memory("test").unwrap();

        let result = db.move_task(999, TaskMove::Down);

        assert!(matches!(result, Err(Error::TaskNotFound(999))));
    }

    /// Builds a parent chain of `depth` tasks and returns (topmost, deepest).
    /// Deep enough that recursive traversal would risk the call stack, which
    /// is why the engine walks trees with an explicit stack.
    fn deep_chain(db: &Db, depth: usize) -> (Task, Task) {
        let status = default_status(db);
        let top = db.create_task(tail(None), "level 0", Some(status)).unwrap();
        let mut current = top.clone();
        for level in 1..depth {
            current = db
                .create_task(
                    tail(Some(current.id)),
                    &format!("level {level}"),
                    Some(status),
                )
                .unwrap();
        }
        (top, current)
    }

    // Tests counting a subtree of mixed shapes.
    // Given: roots a, b, c where b > {x > leaf, y}
    // When: count_subtree is called for a leaf, for x and for b
    // Then: it returns 1 (self only), 2 (x + leaf) and 4 (b, x, y, leaf);
    //       unrelated roots are never counted
    #[test]
    fn count_subtree_includes_self_and_all_descendants() {
        let db = Db::open_in_memory("test").unwrap();
        let (a, b, _, x, ..) = structure_fixture(&db);

        assert_eq!(db.count_subtree(a.id).unwrap(), 1);
        assert_eq!(db.count_subtree(x.id).unwrap(), 2);
        assert_eq!(db.count_subtree(b.id).unwrap(), 4);
    }

    // Tests counting a nonexistent subtree.
    // Given: an id (999) that matches no task row
    // When: count_subtree is called
    // Then: it fails with TaskNotFound
    #[test]
    fn count_subtree_of_unknown_task_fails() {
        let db = Db::open_in_memory("test").unwrap();

        let result = db.count_subtree(999);

        assert!(matches!(result, Err(Error::TaskNotFound(999))));
    }

    /// Flattens a snapshot into (parent index, title, note) triples so
    /// tests can compare its whole shape at once.
    fn snapshot_shape(snapshot: &TaskSnapshot) -> Vec<(Option<usize>, &str, &str)> {
        snapshot
            .nodes
            .iter()
            .map(|n| (n.parent, n.title.as_str(), n.note.as_str()))
            .collect()
    }

    // Tests snapshotting a single task.
    // Given: a leaf task with a note
    // When: snapshot_subtree is called on it
    // Then: the snapshot holds exactly one root node carrying the title and
    //       the note
    #[test]
    fn snapshot_of_leaf_holds_one_node_with_title_and_note() {
        let db = Db::open_in_memory("test").unwrap();
        let task = db
            .create_task(tail(None), "a", Some(default_status(&db)))
            .unwrap();
        db.set_note(task.id, "line 1\nline 2").unwrap();

        let snapshot = db.snapshot_subtree(task.id).unwrap();

        assert_eq!(snapshot_shape(&snapshot), [(None, "a", "line 1\nline 2")]);
    }

    // Tests that a snapshot records the subtree's shape in preorder.
    // Given: root > {x > leaf, z} where the sibling orders have a gap
    //        (x(0), z(2)) left by a deleted y, plus an unrelated root "keep"
    // When: snapshot_subtree is called on root
    // Then: the nodes are root, x, leaf, z (preorder, siblings in display
    //       order), each parent index points at the right node, and "keep"
    //       is not included
    #[test]
    fn snapshot_keeps_preorder_sibling_order_and_parent_links() {
        let db = Db::open_in_memory("test").unwrap();
        let root = subtree_fixture(&db);

        let snapshot = db.snapshot_subtree(root).unwrap();

        assert_eq!(
            snapshot_shape(&snapshot),
            [
                (None, "root", ""),
                (Some(0), "x", ""),
                (Some(1), "leaf", ""),
                (Some(0), "z", ""),
            ]
        );
    }

    // Tests snapshotting a nonexistent subtree.
    // Given: an id (999) that matches no task row
    // When: snapshot_subtree is called
    // Then: it fails with TaskNotFound
    #[test]
    fn snapshot_of_unknown_task_fails() {
        let db = Db::open_in_memory("test").unwrap();

        let result = db.snapshot_subtree(999);

        assert!(matches!(result, Err(Error::TaskNotFound(999))));
    }

    // Tests that taking a snapshot is not an undoable action.
    // Given: a subtree built by several creates (each one undo step)
    // When: snapshot_subtree is called
    // Then: the undo stack is exactly as long as before
    #[test]
    fn snapshot_records_no_undo_step() {
        let db = Db::open_in_memory("test").unwrap();
        let root = subtree_fixture(&db);
        let before = undo_descriptions(&db);

        db.snapshot_subtree(root).unwrap();

        assert_eq!(undo_descriptions(&db), before);
    }

    /// Every task of the subtree rooted at `id`, in preorder.
    fn subtree_tasks(db: &Db, id: i64) -> Vec<Task> {
        let all = db.list_all().unwrap();
        collect_subtree_ids(&db.conn, id)
            .unwrap()
            .into_iter()
            .map(|task_id| all.iter().find(|t| t.id == task_id).unwrap().clone())
            .collect()
    }

    // Tests pasting right after a given sibling.
    // Given: roots a(0), b(1), c(2) and a snapshot of b's child x
    // When: it is pasted right after a
    // Then: the copy lands between a and b, and b and c shift down so the
    //       orders stay dense
    #[test]
    fn paste_after_inserts_and_shifts_following_siblings() {
        let db = Db::open_in_memory("test").unwrap();
        let (a, _, _, x, ..) = structure_fixture(&db);
        let snapshot = db.snapshot_subtree(x.id).unwrap();

        db.paste_subtree(&snapshot, Placement::After(a.id), default_status(&db))
            .unwrap();

        let roots = db.list_children(None).unwrap();
        assert_eq!(titles_of(&roots), ["a", "x", "b", "c"]);
        assert_eq!(orders_of(&roots), [0, 1, 2, 3]);
    }

    // Tests pasting without a position.
    // Given: b with children x(0), y(1) and a snapshot of root a
    // When: it is pasted under b with after = None
    // Then: the copy becomes b's last child
    #[test]
    fn paste_without_after_appends_as_last_child() {
        let db = Db::open_in_memory("test").unwrap();
        let (a, b, ..) = structure_fixture(&db);
        let snapshot = db.snapshot_subtree(a.id).unwrap();

        db.paste_subtree(&snapshot, tail(Some(b.id)), default_status(&db))
            .unwrap();

        let children = db.list_children(Some(b.id)).unwrap();
        assert_eq!(titles_of(&children), ["x", "y", "a"]);
        assert_eq!(orders_of(&children), [0, 1, 2]);
    }

    // Tests what a pasted copy keeps and what it resets.
    // Given: root > {x > leaf, z} with a note on leaf, a due date on z, a
    //        sibling order gap, and every timestamp backdated to a fixed past
    //        value (second-precision timestamps would otherwise be
    //        indistinguishable within one test run)
    // When: the subtree is snapshotted and pasted at the root level with a
    //       non-default status
    // Then: the copy has the same shape, titles, notes and sibling order;
    //       every copied task has that status, no due date and equal fresh
    //       timestamps, and the copied sibling orders are dense (0, 1)
    #[test]
    fn paste_copies_content_and_resets_status_due_and_timestamps() {
        let db = Db::open_in_memory("test").unwrap();
        let root = subtree_fixture(&db);
        let leaf = subtree_tasks(&db, root)[2].id;
        db.set_note(leaf, "check twice").unwrap();
        let past = "2000-01-01T00:00:00Z";
        logged(&db, |c| {
            c.execute("UPDATE tasks SET created_at = ?1, updated_at = ?1", [past])
        })
        .unwrap();
        let ready = non_default_status(&db);
        let snapshot = db.snapshot_subtree(root).unwrap();

        let new_root = db.paste_subtree(&snapshot, tail(None), ready).unwrap();

        assert_eq!(db.snapshot_subtree(new_root).unwrap(), snapshot);
        let copies = subtree_tasks(&db, new_root);
        assert_eq!(copies.len(), 4);
        for copy in &copies {
            assert_eq!(copy.status_id, Some(ready));
            assert_eq!(copy.due, None);
            assert_eq!(copy.created_at, copy.updated_at);
            assert_ne!(copy.created_at, past);
        }
        let root_children: Vec<i64> = copies
            .iter()
            .filter(|t| t.parent_id == Some(new_root))
            .map(|t| t.display_order)
            .collect();
        assert_eq!(root_children, [0, 1]);
    }

    // Tests that a whole paste is a single undo step.
    // Given: the subtree fixture (4 tasks) and its snapshot
    // When: the snapshot is pasted, then undone, then redone
    // Then: the paste is recorded as one step described by the snapshot
    //       summary, undo restores the pre-paste rows exactly, and redo
    //       brings the whole copy back
    #[test]
    fn paste_is_one_undo_step_and_redo_recreates_it() {
        let db = Db::open_in_memory("test").unwrap();
        let root = subtree_fixture(&db);
        let snapshot = db.snapshot_subtree(root).unwrap();
        let tasks_before = db.list_all().unwrap();
        let steps_before = undo_descriptions(&db).len();

        let new_root = db
            .paste_subtree(&snapshot, tail(None), default_status(&db))
            .unwrap();
        let descriptions = undo_descriptions(&db);
        let undone = db.undo().unwrap().expect("there is a step to undo");
        let tasks_after_undo = db.list_all().unwrap();
        db.redo().unwrap().expect("there is a step to redo");

        assert_eq!(descriptions.len(), steps_before + 1);
        assert_eq!(undone.description, "paste \"root\" (4 tasks)");
        assert_eq!(tasks_after_undo, tasks_before);
        assert_eq!(db.snapshot_subtree(new_root).unwrap(), snapshot);
    }

    // Tests that a snapshot does not depend on its source tasks.
    // Given: a snapshot of the subtree fixture, after which the original
    //        subtree is deleted
    // When: the snapshot is pasted
    // Then: the full copy is created anyway
    #[test]
    fn paste_works_after_the_original_is_deleted() {
        let db = Db::open_in_memory("test").unwrap();
        let root = subtree_fixture(&db);
        let snapshot = db.snapshot_subtree(root).unwrap();
        db.delete_subtree(root).unwrap();

        let new_root = db
            .paste_subtree(&snapshot, tail(None), default_status(&db))
            .unwrap();

        assert_eq!(db.snapshot_subtree(new_root).unwrap(), snapshot);
    }

    // Tests snapshotting and pasting a chain deep enough to threaten a
    // recursive implementation's call stack.
    // Given: a 3000-level parent chain
    // When: it is snapshotted and pasted at the root level
    // Then: the copy holds all 3000 tasks (the walk, the snapshot's flat
    //       node list and the insert loop never recurse)
    #[test]
    fn paste_survives_deep_hierarchy() {
        let db = Db::open_in_memory("test").unwrap();
        let (top, _) = deep_chain(&db, 3000);
        let snapshot = db.snapshot_subtree(top.id).unwrap();

        let new_root = db
            .paste_subtree(&snapshot, tail(None), default_status(&db))
            .unwrap();

        assert_eq!(db.count_subtree(new_root).unwrap(), 3000);
    }

    // Tests pasting under a nonexistent parent.
    // Given: a snapshot of a task and an id (999) that matches no task row
    // When: the snapshot is pasted under 999
    // Then: it fails with TaskNotFound, no row is added and no undo step is
    //       recorded
    #[test]
    fn paste_under_unknown_parent_fails_without_undo_step() {
        let db = Db::open_in_memory("test").unwrap();
        let (a, ..) = structure_fixture(&db);
        let snapshot = db.snapshot_subtree(a.id).unwrap();
        let steps_before = undo_descriptions(&db);

        let result = db.paste_subtree(&snapshot, tail(Some(999)), default_status(&db));

        assert!(matches!(result, Err(Error::TaskNotFound(999))));
        assert_eq!(db.list_all().unwrap().len(), 6);
        assert_eq!(undo_descriptions(&db), steps_before);
    }

    // Tests re-parenting to the tail of another sibling group.
    // Given: roots a(0), b(1), c(2) where b has children x(0), y(1)
    // When: c is re-parented under b with after = None
    // Then: c becomes b's last child (order 2), the root group compacts to
    //       a(0), b(1), and c keeps its subtree-free fields intact
    #[test]
    fn reparent_appends_at_tail_and_compacts_old_group() {
        let db = Db::open_in_memory("test").unwrap();
        let (_, b, c, ..) = structure_fixture(&db);

        db.reparent(c.id, tail(Some(b.id))).unwrap();

        let roots = db.list_children(None).unwrap();
        assert_eq!(titles_of(&roots), ["a", "b"]);
        assert_eq!(orders_of(&roots), [0, 1], "old group must be compacted");
        let children = db.list_children(Some(b.id)).unwrap();
        assert_eq!(titles_of(&children), ["x", "y", "c"]);
        assert_eq!(orders_of(&children), [0, 1, 2]);
    }

    // Tests re-parenting into the middle of another sibling group.
    // Given: roots a(0), b(1), c(2) where b has children x(0), y(1)
    // When: a is re-parented to right after x (under b)
    // Then: b's children become x(0), a(1), y(2) and the root group
    //       compacts to b(0), c(1)
    #[test]
    fn reparent_inserts_after_given_order_and_shifts_new_group() {
        let db = Db::open_in_memory("test").unwrap();
        let (a, b, _, x, ..) = structure_fixture(&db);

        db.reparent(a.id, Placement::After(x.id)).unwrap();

        let children = db.list_children(Some(b.id)).unwrap();
        assert_eq!(titles_of(&children), ["x", "a", "y"]);
        assert_eq!(orders_of(&children), [0, 1, 2]);
        let roots = db.list_children(None).unwrap();
        assert_eq!(titles_of(&roots), ["b", "c"]);
        assert_eq!(orders_of(&roots), [0, 1]);
    }

    // Tests re-parenting up to the root level (the outdent shape).
    // Given: roots a(0), b(1), c(2) where b has children x(0), y(1)
    // When: x is re-parented to right after b (the root level)
    // Then: the roots become a(0), b(1), x(2), c(3), x keeps its own child,
    //       and b's remaining child compacts to y(0)
    #[test]
    fn reparent_to_root_level_lands_after_old_parent() {
        let db = Db::open_in_memory("test").unwrap();
        let (_, b, _, x, ..) = structure_fixture(&db);

        db.reparent(x.id, Placement::After(b.id)).unwrap();

        let roots = db.list_children(None).unwrap();
        assert_eq!(titles_of(&roots), ["a", "b", "x", "c"]);
        assert_eq!(orders_of(&roots), [0, 1, 2, 3]);
        assert_eq!(titles_of(&db.list_children(Some(b.id)).unwrap()), ["y"]);
        assert_eq!(orders_of(&db.list_children(Some(b.id)).unwrap()), [0]);
        let x_children = db.list_children(Some(x.id)).unwrap();
        assert_eq!(titles_of(&x_children), ["leaf"], "subtree moves with x");
    }

    // Tests the self-cycle guard.
    // Given: any task b
    // When: b is re-parented under itself
    // Then: it fails with CycleDetected and nothing changes
    #[test]
    fn reparent_under_itself_is_rejected() {
        let db = Db::open_in_memory("test").unwrap();
        let (_, b, ..) = structure_fixture(&db);

        let result = db.reparent(b.id, tail(Some(b.id)));

        assert!(matches!(
            result,
            Err(Error::CycleDetected { task, new_parent }) if task == b.id && new_parent == b.id
        ));
        assert_eq!(titles_of(&db.list_children(None).unwrap()), ["a", "b", "c"]);
    }

    // Tests the descendant-cycle guard.
    // Given: b > x > leaf
    // When: b is re-parented under its grandchild leaf
    // Then: it fails with CycleDetected and the tree is unchanged
    #[test]
    fn reparent_under_own_descendant_is_rejected() {
        let db = Db::open_in_memory("test").unwrap();
        let (_, b, _, x, _, leaf) = structure_fixture(&db);

        let result = db.reparent(b.id, tail(Some(leaf.id)));

        assert!(matches!(result, Err(Error::CycleDetected { .. })));
        assert_eq!(titles_of(&db.list_children(None).unwrap()), ["a", "b", "c"]);
        assert_eq!(titles_of(&db.list_children(Some(x.id)).unwrap()), ["leaf"]);
    }

    // Tests the cycle guard on a chain deep enough to threaten a recursive
    // implementation's call stack.
    // Given: a 3000-level parent chain
    // When: the topmost task is re-parented under the deepest one
    // Then: it fails with CycleDetected without overflowing (the descendant
    //       check walks with an explicit stack)
    #[test]
    fn reparent_cycle_check_survives_deep_hierarchy() {
        let db = Db::open_in_memory("test").unwrap();
        let (top, deepest) = deep_chain(&db, 3000);

        let result = db.reparent(top.id, tail(Some(deepest.id)));

        assert!(matches!(result, Err(Error::CycleDetected { .. })));
    }

    // Tests that a deep subtree can itself be re-parented.
    // Given: a 3000-level chain and a separate root task
    // When: the chain's second level (a 2999-task subtree) moves under that
    //       root
    // Then: the move succeeds; the subtree is not part of the new parent's
    //       ancestry, so no cycle is reported
    #[test]
    fn reparent_deep_subtree_under_unrelated_task_succeeds() {
        let db = Db::open_in_memory("test").unwrap();
        let (top, _) = deep_chain(&db, 3000);
        let other = db
            .create_task(tail(None), "other", Some(default_status(&db)))
            .unwrap();

        db.reparent(top.id, tail(Some(other.id))).unwrap();

        let children = db.list_children(Some(other.id)).unwrap();
        assert_eq!(titles_of(&children), ["level 0"]);
    }

    // Tests re-parenting a nonexistent task.
    // Given: an id (999) that matches no task row
    // When: reparent is called
    // Then: it fails with TaskNotFound
    #[test]
    fn reparent_unknown_task_fails() {
        let db = Db::open_in_memory("test").unwrap();

        let result = db.reparent(999, tail(None));

        assert!(matches!(result, Err(Error::TaskNotFound(999))));
    }

    // Tests creating at the tail after a deletion left an order gap.
    // Given: roots a(0), b(1), c(2) with the middle sibling b deleted
    //        (deletion leaves the survivors' orders 0 and 2 untouched)
    // When: a task is created at the root tail (after = None)
    // Then: it comes last and no two roots share a display_order
    #[test]
    fn create_task_after_delete_still_lands_at_tail() {
        let db = Db::open_in_memory("test").unwrap();
        let (_, b, ..) = structure_fixture(&db);
        db.delete_subtree(b.id).unwrap();

        let created = db
            .create_task(tail(None), "new", Some(default_status(&db)))
            .unwrap();

        let roots = db.list_children(None).unwrap();
        assert_eq!(roots.last().unwrap().id, created.id);
        let mut orders = orders_of(&roots);
        orders.dedup();
        assert_eq!(orders.len(), roots.len(), "orders must be unique");
    }

    // Tests re-parenting to the tail of a group with an order gap.
    // Given: roots a(0), b(1), c(2) with the middle sibling b deleted
    //        (survivor orders 0 and 2), where b had child x with child leaf
    //        — recreated as root "extra" with child "child" for this test
    // When: the nested child is re-parented to the root tail (after = None)
    // Then: it comes last and no two roots share a display_order
    #[test]
    fn reparent_to_tail_after_delete_keeps_orders_unique() {
        let db = Db::open_in_memory("test").unwrap();
        let status = default_status(&db);
        let (_, b, ..) = structure_fixture(&db);
        db.delete_subtree(b.id).unwrap();
        let extra = db.create_task(tail(None), "extra", Some(status)).unwrap();
        let child = db
            .create_task(tail(Some(extra.id)), "child", Some(status))
            .unwrap();

        db.reparent(child.id, tail(None)).unwrap();

        let roots = db.list_children(None).unwrap();
        assert_eq!(roots.last().unwrap().id, child.id);
        let mut orders = orders_of(&roots);
        orders.dedup();
        assert_eq!(orders.len(), roots.len(), "orders must be unique");
    }

    // Tests deleting a 3-level subtree while its siblings survive.
    // Given: roots a(0), b(1), c(2) where b > {x > leaf, y}
    // When: delete_subtree is called on b
    // Then: it reports 4 deleted tasks (each row removed individually, not
    //       via cascade), only a and c remain, and their display orders are
    //       untouched (a keeps 0, c keeps 2)
    #[test]
    fn delete_subtree_removes_three_levels_and_keeps_siblings() {
        let db = Db::open_in_memory("test").unwrap();
        let (a, b, c, ..) = structure_fixture(&db);

        let deleted = db.delete_subtree(b.id).unwrap();

        assert_eq!(deleted, 4);
        let remaining = db.list_all().unwrap();
        let ids: Vec<i64> = remaining.iter().map(|t| t.id).collect();
        assert_eq!(ids, [a.id, c.id]);
        assert_eq!(
            orders_of(&remaining),
            [0, 2],
            "sibling display orders must be left untouched"
        );
    }

    // Tests deleting a single leaf.
    // Given: the leaf task under b > x
    // When: delete_subtree is called on it
    // Then: it reports 1 deleted task and its parent x survives
    #[test]
    fn delete_subtree_on_leaf_deletes_one() {
        let db = Db::open_in_memory("test").unwrap();
        let (_, _, _, x, _, leaf) = structure_fixture(&db);

        let deleted = db.delete_subtree(leaf.id).unwrap();

        assert_eq!(deleted, 1);
        assert!(db.list_all().unwrap().iter().any(|t| t.id == x.id));
    }

    // Tests deleting a nonexistent subtree.
    // Given: an id (999) that matches no task row
    // When: delete_subtree is called
    // Then: it fails with TaskNotFound and nothing is deleted
    #[test]
    fn delete_subtree_of_unknown_task_fails() {
        let db = Db::open_in_memory("test").unwrap();
        structure_fixture(&db);

        let result = db.delete_subtree(999);

        assert!(matches!(result, Err(Error::TaskNotFound(999))));
        assert_eq!(db.list_all().unwrap().len(), 6);
    }

    // Tests deleting a chain deep enough to threaten a recursive
    // implementation's call stack.
    // Given: a 3000-level parent chain
    // When: delete_subtree is called on the topmost task
    // Then: all 3000 tasks are reported deleted and none remain (the walk
    //       and the deepest-first deletion use an explicit stack)
    #[test]
    fn delete_subtree_survives_deep_hierarchy() {
        let db = Db::open_in_memory("test").unwrap();
        let (top, _) = deep_chain(&db, 3000);

        let deleted = db.delete_subtree(top.id).unwrap();

        assert_eq!(deleted, 3000);
        assert!(db.list_all().unwrap().is_empty());
    }

    /// A seeded status that is neither the default nor referenced by any
    /// task, i.e. one that delete_status must accept.
    fn deletable_status(db: &Db) -> Status {
        db.list_statuses()
            .unwrap()
            .into_iter()
            .find(|s| !s.is_default)
            .unwrap()
    }

    // Tests that a created status is appended at the end of the list.
    // Given: a fresh database with the 5 seeded statuses
    // When: create_status is called with label/kind/color/key
    // Then: the returned status carries those fields, is not the default,
    //       and list_statuses shows it as the last of now 6 rows
    #[test]
    fn create_status_appends_at_tail() {
        let db = Db::open_in_memory("test").unwrap();

        let created = db
            .create_status("レビュー待ち", StatusKind::Open, "magenta", 'w')
            .unwrap();

        assert_eq!(created.label, "レビュー待ち");
        assert_eq!(created.kind, StatusKind::Open);
        assert_eq!(created.color, "magenta");
        assert_eq!(created.key, 'w');
        assert!(!created.is_default);
        let statuses = db.list_statuses().unwrap();
        assert_eq!(statuses.len(), 6);
        assert_eq!(statuses.last().unwrap().id, created.id);
    }

    // Tests that creation still appends at the tail after a deletion left a
    // gap in the display orders.
    // Given: the seeds with one middle status deleted
    // When: a new status is created
    // Then: it comes last in list_statuses and no two rows share a
    //       display_order (orders must stay unique for reordering to work)
    #[test]
    fn create_status_after_delete_still_lands_at_tail() {
        let db = Db::open_in_memory("test").unwrap();
        db.delete_status(deletable_status(&db).id).unwrap();

        let created = db
            .create_status("new", StatusKind::Open, "gray", 'z')
            .unwrap();

        let statuses = db.list_statuses().unwrap();
        assert_eq!(statuses.last().unwrap().id, created.id);
        let mut orders: Vec<i64> = statuses.iter().map(|s| s.display_order).collect();
        orders.dedup();
        assert_eq!(orders.len(), statuses.len(), "orders must be unique");
    }

    // Tests that every per-field status update persists.
    // Given: a seeded non-default status
    // When: label, kind, color and key are each updated
    // Then: the reloaded status carries all four new values
    #[test]
    fn update_status_fields_persist() {
        let db = Db::open_in_memory("test").unwrap();
        let id = deletable_status(&db).id;

        db.update_status_label(id, "renamed").unwrap();
        db.update_status_kind(id, StatusKind::Done).unwrap();
        db.update_status_color(id, "blue").unwrap();
        db.update_status_key(id, 'z').unwrap();

        let status = db
            .list_statuses()
            .unwrap()
            .into_iter()
            .find(|s| s.id == id)
            .unwrap();
        assert_eq!(status.label, "renamed");
        assert_eq!(status.kind, StatusKind::Done);
        assert_eq!(status.color, "blue");
        assert_eq!(status.key, 'z');
    }

    // Tests that updating a nonexistent status is reported as an error.
    // Given: an id (999) that matches no status row
    // When: each update method is called with it
    // Then: every call fails with StatusNotFound instead of silently
    //       updating nothing
    #[test]
    fn update_status_with_unknown_id_fails() {
        let db = Db::open_in_memory("test").unwrap();

        let results = [
            db.update_status_label(999, "x"),
            db.update_status_kind(999, StatusKind::Done),
            db.update_status_color(999, "red"),
            db.update_status_key(999, 'x'),
        ];

        for result in results {
            assert!(matches!(result, Err(Error::StatusNotFound(999))));
        }
    }

    // Tests the per-status task count used by the delete guard.
    // Given: two tasks on the default status and one on another status
    // When: count_tasks_with_status is called for each of those and for an
    //       unused third status
    // Then: it returns 2, 1 and 0 respectively
    #[test]
    fn count_tasks_with_status_counts_only_that_status() {
        let db = Db::open_in_memory("test").unwrap();
        let default = default_status(&db);
        let other = deletable_status(&db).id;
        let unused = db
            .list_statuses()
            .unwrap()
            .into_iter()
            .find(|s| !s.is_default && s.id != other)
            .unwrap()
            .id;
        db.create_task(tail(None), "a", Some(default)).unwrap();
        db.create_task(tail(None), "b", Some(default)).unwrap();
        db.create_task(tail(None), "c", Some(other)).unwrap();

        assert_eq!(db.count_tasks_with_status(default).unwrap(), 2);
        assert_eq!(db.count_tasks_with_status(other).unwrap(), 1);
        assert_eq!(db.count_tasks_with_status(unused).unwrap(), 0);
    }

    // Tests deleting a status that nothing protects.
    // Given: a seeded non-default status with no tasks referencing it
    // When: delete_status is called
    // Then: the row is gone and the other 4 seeded rows remain
    #[test]
    fn delete_status_removes_unused_non_default_row() {
        let db = Db::open_in_memory("test").unwrap();
        let victim = deletable_status(&db);

        db.delete_status(victim.id).unwrap();

        let statuses = db.list_statuses().unwrap();
        assert_eq!(statuses.len(), 4);
        assert!(statuses.iter().all(|s| s.id != victim.id));
    }

    // Tests the in-use guard of delete_status.
    // Given: a non-default status referenced by two tasks
    // When: delete_status is called
    // Then: it fails with StatusInUse carrying the count 2, and the status
    //       row survives
    #[test]
    fn delete_status_in_use_is_rejected_with_count() {
        let db = Db::open_in_memory("test").unwrap();
        let status = deletable_status(&db);
        db.create_task(tail(None), "a", Some(status.id)).unwrap();
        db.create_task(tail(None), "b", Some(status.id)).unwrap();

        let result = db.delete_status(status.id);

        assert!(matches!(result, Err(Error::StatusInUse { count: 2 })));
        assert_eq!(db.list_statuses().unwrap().len(), 5);
    }

    // Tests the default-row guard of delete_status.
    // Given: the seeded default status, unused by any task
    // When: delete_status is called on it
    // Then: it fails with CannotDeleteDefaultStatus and the row survives
    #[test]
    fn delete_default_status_is_rejected() {
        let db = Db::open_in_memory("test").unwrap();
        let default = default_status(&db);

        let result = db.delete_status(default);

        assert!(matches!(result, Err(Error::CannotDeleteDefaultStatus)));
        assert_eq!(db.default_status_id().unwrap(), default);
    }

    // Tests the last-row guard of delete_status.
    // Given: all statuses deleted down to a single remaining row
    // When: delete_status is called on that row
    // Then: it fails with CannotDeleteLastStatus (reported as "last", the
    //       more fundamental reason, even though the survivor is also the
    //       default) and the row survives
    #[test]
    fn delete_last_status_is_rejected() {
        let db = Db::open_in_memory("test").unwrap();
        for status in db.list_statuses().unwrap() {
            if !status.is_default {
                db.delete_status(status.id).unwrap();
            }
        }
        let last = db.list_statuses().unwrap();
        assert_eq!(last.len(), 1);

        let result = db.delete_status(last[0].id);

        assert!(matches!(result, Err(Error::CannotDeleteLastStatus)));
        assert_eq!(db.list_statuses().unwrap().len(), 1);
    }

    // Tests deleting a nonexistent status.
    // Given: an id (999) that matches no status row
    // When: delete_status is called
    // Then: it fails with StatusNotFound
    #[test]
    fn delete_unknown_status_fails() {
        let db = Db::open_in_memory("test").unwrap();

        let result = db.delete_status(999);

        assert!(matches!(result, Err(Error::StatusNotFound(999))));
    }

    // Tests moving a status one place down.
    // Given: the 5 seeded statuses in seed order
    // When: the first status is moved down
    // Then: it swaps places with the second; everything else stays put
    #[test]
    fn move_status_down_swaps_with_next() {
        let db = Db::open_in_memory("test").unwrap();
        let first = db.list_statuses().unwrap()[0].id;

        db.move_status(first, StatusMove::Down).unwrap();

        let labels: Vec<String> = db
            .list_statuses()
            .unwrap()
            .into_iter()
            .map(|s| s.label)
            .collect();
        assert_eq!(labels, ["Ready", "Todo", "Doing", "Done", "Cancelled"]);
    }

    // Tests moving a status one place up.
    // Given: the 5 seeded statuses in seed order
    // When: the last status is moved up
    // Then: it swaps places with the one before it
    #[test]
    fn move_status_up_swaps_with_previous() {
        let db = Db::open_in_memory("test").unwrap();
        let last = db.list_statuses().unwrap().last().unwrap().id;

        db.move_status(last, StatusMove::Up).unwrap();

        let labels: Vec<String> = db
            .list_statuses()
            .unwrap()
            .into_iter()
            .map(|s| s.label)
            .collect();
        assert_eq!(labels, ["Todo", "Ready", "Doing", "Cancelled", "Done"]);
    }

    // Tests reordering at the list boundaries.
    // Given: the 5 seeded statuses in seed order
    // When: the first is moved up and the last is moved down
    // Then: both calls succeed as no-ops and the order is unchanged
    #[test]
    fn move_status_at_edges_is_noop() {
        let db = Db::open_in_memory("test").unwrap();
        let statuses = db.list_statuses().unwrap();

        db.move_status(statuses[0].id, StatusMove::Up).unwrap();
        db.move_status(statuses.last().unwrap().id, StatusMove::Down)
            .unwrap();

        let ids: Vec<i64> = db.list_statuses().unwrap().iter().map(|s| s.id).collect();
        let expected: Vec<i64> = statuses.iter().map(|s| s.id).collect();
        assert_eq!(ids, expected);
    }

    // Tests moving a nonexistent status.
    // Given: an id (999) that matches no status row
    // When: move_status is called
    // Then: it fails with StatusNotFound
    #[test]
    fn move_unknown_status_fails() {
        let db = Db::open_in_memory("test").unwrap();

        let result = db.move_status(999, StatusMove::Down);

        assert!(matches!(result, Err(Error::StatusNotFound(999))));
    }

    // Tests that changing the default status keeps the invariant of exactly
    // one default row.
    // Given: the seeded statuses with Todo as the default
    // When: set_default_status is called with another status id
    // Then: that status becomes the default, exactly one row carries the
    //       flag, and default_status_id agrees
    #[test]
    fn set_default_status_moves_flag_and_keeps_single_default() {
        let db = Db::open_in_memory("test").unwrap();
        let new_default = deletable_status(&db).id;

        db.set_default_status(new_default).unwrap();

        let statuses = db.list_statuses().unwrap();
        let defaults: Vec<i64> = statuses
            .iter()
            .filter(|s| s.is_default)
            .map(|s| s.id)
            .collect();
        assert_eq!(defaults, [new_default], "exactly one default row");
        assert_eq!(db.default_status_id().unwrap(), new_default);
    }

    // Tests that a failed default change leaves the old default intact.
    // Given: an id (999) that matches no status row
    // When: set_default_status is called with it
    // Then: it fails with StatusNotFound and the previous default row still
    //       carries the flag (the flag is never dropped without a successor)
    #[test]
    fn set_default_status_with_unknown_id_keeps_old_default() {
        let db = Db::open_in_memory("test").unwrap();
        let old_default = default_status(&db);

        let result = db.set_default_status(999);

        assert!(matches!(result, Err(Error::StatusNotFound(999))));
        assert_eq!(db.default_status_id().unwrap(), old_default);
    }

    /// The shared undo_log entries of every step, oldest first.
    fn logged_entries(db: &Db) -> Vec<(String, String, i64, Option<String>)> {
        db.conn
            .prepare("SELECT op, tbl, rid, row FROM undo_log ORDER BY seq")
            .unwrap()
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    }

    /// Runs `sql` directly, filed under a fresh step of this handle, the
    /// way with_action would; for tests that need a row change no public
    /// method makes.
    fn logged_write(db: &Db, sql: &str) {
        db.with_action(|tx| {
            tx.execute_batch(sql)?;
            Ok(((), "raw write".to_string()))
        })
        .unwrap();
    }

    /// Two handles on one file database, as the TUI and an MCP server
    /// would hold them.
    fn two_handles() -> (tempfile::TempDir, Db, Db) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stask.db");
        let tui = Db::open(&path, "tui").unwrap();
        let mcp = Db::open(&path, "mcp:test").unwrap();
        (dir, tui, mcp)
    }

    fn task_by_id(db: &Db, id: i64) -> Option<Task> {
        db.list_all().unwrap().into_iter().find(|t| t.id == id)
    }

    // Tests that an action changing nothing leaves no trace anywhere: no
    // step, and no commit another process would reload for.
    // Given: two handles on one file, and a single root task
    // When: the first handle moves the task up, which is a no-op
    // Then: the history is unchanged and the other handle's data_version
    //       did not move
    #[test]
    fn noop_action_is_invisible_to_other_processes() {
        let (_dir, tui, mcp) = two_handles();
        let task = tui
            .create_task(tail(None), "only", Some(default_status(&tui)))
            .unwrap();
        let history = history_rows(&tui);
        let version = mcp.data_version().unwrap();

        tui.move_task(task.id, TaskMove::Up).unwrap();

        assert_eq!(history_rows(&tui), history);
        assert_eq!(mcp.data_version().unwrap(), version);
    }

    // Tests the history cap: past HISTORY_LIMIT steps, the oldest go.
    // Given: an in-memory database
    // When: HISTORY_LIMIT + 1 tasks are created, one step each
    // Then: exactly HISTORY_LIMIT steps remain and the first create is the
    //       one that was dropped
    #[test]
    fn history_keeps_only_the_newest_steps() {
        let db = Db::open_in_memory("test").unwrap();
        let status = default_status(&db);

        for n in 0..=HISTORY_LIMIT {
            db.create_task(tail(None), &format!("t{n}"), Some(status))
                .unwrap();
        }

        let descriptions = undo_descriptions(&db);
        assert_eq!(descriptions.len() as i64, HISTORY_LIMIT);
        assert_eq!(descriptions[0], "create \"t1\"");
    }

    // Tests R3 case 1: undo never writes back columns someone else changed
    // after the step, because it always takes back the newest step first.
    // Given: the TUI renamed a task, then the MCP handle set its due date
    // When: the TUI undoes once
    // Then: the due date (the newest step) is removed and the rename stays;
    //       a second undo then restores the title
    #[test]
    fn undo_does_not_clobber_a_later_change_by_another_process() {
        let (_dir, tui, mcp) = two_handles();
        let task = tui
            .create_task(tail(None), "old", Some(default_status(&tui)))
            .unwrap();
        tui.rename_task(task.id, "new").unwrap();
        mcp.set_due(task.id, Some("2026-12-31")).unwrap();

        tui.undo().unwrap().expect("undo the due date");
        let after_first = task_by_id(&tui, task.id).unwrap();
        tui.undo().unwrap().expect("undo the rename");
        let after_second = task_by_id(&tui, task.id).unwrap();

        assert_eq!((after_first.title.as_str(), after_first.due), ("new", None));
        assert_eq!(after_second.title, "old");
    }

    // Tests R3 case 2: undoing a delete never collides with a task another
    // process created meanwhile.
    // Given: the TUI created and deleted task "a" (the highest id), then the
    //        MCP handle created task "b"
    // When: the TUI undoes twice
    // Then: "b" got a fresh id, the first undo removes "b", and the second
    //       brings "a" back under its old id
    #[test]
    fn undo_of_a_delete_does_not_collide_with_a_new_task() {
        let (_dir, tui, mcp) = two_handles();
        let a = tui
            .create_task(tail(None), "a", Some(default_status(&tui)))
            .unwrap();
        tui.delete_subtree(a.id).unwrap();
        let b = mcp
            .create_task(tail(None), "b", Some(default_status(&mcp)))
            .unwrap();

        tui.undo().unwrap().expect("undo the create of b");
        tui.undo().unwrap().expect("undo the delete of a");

        assert_ne!(b.id, a.id);
        assert!(task_by_id(&tui, b.id).is_none());
        assert_eq!(task_by_id(&tui, a.id).unwrap().title, "a");
    }

    // Tests R3 case 3: every undo reported as done really changes the data.
    // Given: the TUI created a task and the MCP handle deleted it
    // When: the TUI undoes twice
    // Then: the first undo brings the task back (undoing the delete), and
    //       the second removes it again (undoing the create)
    #[test]
    fn every_reported_undo_changes_the_data() {
        let (_dir, tui, mcp) = two_handles();
        let task = tui
            .create_task(tail(None), "t", Some(default_status(&tui)))
            .unwrap();
        mcp.delete_subtree(task.id).unwrap();

        tui.undo().unwrap().expect("undo the delete");
        let after_first = task_by_id(&tui, task.id);
        tui.undo().unwrap().expect("undo the create");
        let after_second = task_by_id(&tui, task.id);

        assert!(after_first.is_some());
        assert!(after_second.is_none());
    }

    // Tests that the history survives a restart.
    // Given: a file database where a task was renamed, then closed
    // When: it is reopened and undo is called
    // Then: the rename is undone
    #[test]
    fn history_survives_reopening_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stask.db");
        {
            let db = Db::open(&path, "tui").unwrap();
            let task = db
                .create_task(tail(None), "old", Some(default_status(&db)))
                .unwrap();
            db.rename_task(task.id, "new").unwrap();
        }
        let db = Db::open(&path, "tui").unwrap();

        let outcome = db.undo().unwrap().expect("the rename is still there");

        assert_eq!(outcome.description, "rename \"old\" → \"new\"");
        assert_eq!(db.list_all().unwrap()[0].title, "old");
    }

    // Tests how an undo of someone else's step is reported.
    // Given: the MCP handle created a task, then the TUI created one
    // When: the TUI undoes twice
    // Then: the first outcome is the TUI's own step (own = true), and the
    //       second names the MCP actor with own = false
    #[test]
    fn undo_outcome_names_the_actor_and_ownership() {
        let (_dir, tui, mcp) = two_handles();
        mcp.create_task(tail(None), "from mcp", Some(default_status(&mcp)))
            .unwrap();
        tui.create_task(tail(None), "from tui", Some(default_status(&tui)))
            .unwrap();

        let first = tui.undo().unwrap().unwrap();
        let second = tui.undo().unwrap().unwrap();

        assert_eq!((first.actor.as_str(), first.own), ("tui", true));
        assert_eq!((second.actor.as_str(), second.own), ("mcp:test", false));
    }

    // Tests that undo stops safely when the data no longer matches the
    // history, and clears that history so undo is not stuck on it.
    // Given: tasks "a" and "b" created through the Db, then "b" deleted by
    //        a plain connection that records nothing
    // When: undo is called twice
    // Then: the first fails with HistoryDiverged and leaves the tasks as
    //       they were ("a" only) with no done step left; the second returns
    //       None instead of failing again
    #[test]
    fn undo_after_an_unrecorded_write_reports_divergence_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stask.db");
        let db = Db::open(&path, "test").unwrap();
        let status = default_status(&db);
        let a = db.create_task(tail(None), "a", Some(status)).unwrap();
        let b = db.create_task(tail(None), "b", Some(status)).unwrap();
        Connection::open(&path)
            .unwrap()
            .execute("DELETE FROM tasks WHERE id = ?1", [b.id])
            .unwrap();

        let first = db.undo();
        let tasks = db.list_all().unwrap();
        let second = db.undo();

        assert!(
            matches!(first, Err(Error::HistoryDiverged { .. })),
            "got {first:?}"
        );
        assert_eq!(tasks.iter().map(|t| t.id).collect::<Vec<_>>(), [a.id]);
        assert!(undo_descriptions(&db).is_empty());
        assert_eq!(second.unwrap(), None);
    }

    // Tests divergence on redo: a restored id that is already taken.
    // Given: a created task whose create was undone, and a plain connection
    //        that then inserted another row under the same id
    // When: redo is called twice
    // Then: the first fails with HistoryDiverged and keeps the outside row,
    //       and the second returns None
    #[test]
    fn redo_into_a_taken_id_reports_divergence_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stask.db");
        let db = Db::open(&path, "test").unwrap();
        let task = db
            .create_task(tail(None), "t", Some(default_status(&db)))
            .unwrap();
        db.undo().unwrap().expect("undo the create");
        Connection::open(&path)
            .unwrap()
            .execute(
                "INSERT INTO tasks (id, display_order, title, status_id, created_at, updated_at)
                 VALUES (?1, 0, 'outside', 1, '', '')",
                [task.id],
            )
            .unwrap();

        let first = db.redo();
        let title = task_by_id(&db, task.id).unwrap().title;
        let second = db.redo();

        assert!(
            matches!(first, Err(Error::HistoryDiverged { .. })),
            "got {first:?}"
        );
        assert_eq!(title, "outside");
        assert_eq!(second.unwrap(), None);
    }

    // Tests that an agent cannot take back someone else's step.
    // Given: the MCP handle created a task, then the TUI renamed it
    // When: the MCP handle calls undo_own
    // Then: it fails with NotOwnStep naming the TUI, and the rename stays
    #[test]
    fn undo_own_refuses_another_sessions_step() {
        let (_dir, tui, mcp) = two_handles();
        let task = mcp
            .create_task(tail(None), "old", Some(default_status(&mcp)))
            .unwrap();
        tui.rename_task(task.id, "new").unwrap();

        let result = mcp.undo_own();

        assert!(
            matches!(&result, Err(Error::NotOwnStep { actor }) if actor == "tui"),
            "got {result:?}"
        );
        assert_eq!(task_by_id(&tui, task.id).unwrap().title, "new");
    }

    // Tests that an agent cannot redo a step a person undid.
    // Given: the MCP handle created a task and the TUI undid that create
    // When: the MCP handle calls redo_own
    // Then: it fails with NotOwnStep and the task stays removed
    #[test]
    fn redo_own_refuses_a_step_someone_else_undid() {
        let (_dir, tui, mcp) = two_handles();
        let task = mcp
            .create_task(tail(None), "t", Some(default_status(&mcp)))
            .unwrap();
        tui.undo()
            .unwrap()
            .expect("the TUI undoes the agent's create");

        let result = mcp.redo_own();

        assert!(
            matches!(result, Err(Error::NotOwnStep { .. })),
            "got {result:?}"
        );
        assert!(task_by_id(&tui, task.id).is_none());
    }

    // Tests that an agent can undo and redo its own step.
    // Given: the MCP handle created a task
    // When: it calls undo_own and then redo_own
    // Then: the undo removes the task, the redo brings it back, and both
    //       outcomes are its own
    #[test]
    fn undo_own_and_redo_own_work_on_own_steps() {
        let (_dir, _tui, mcp) = two_handles();
        let task = mcp
            .create_task(tail(None), "t", Some(default_status(&mcp)))
            .unwrap();

        let undone = mcp.undo_own().unwrap().unwrap();
        let gone = task_by_id(&mcp, task.id).is_none();
        let redone = mcp.redo_own().unwrap().unwrap();

        assert!(gone);
        assert!(undone.own && redone.own);
        assert!(task_by_id(&mcp, task.id).is_some());
    }

    // Tests that an edit undone inside a scope cannot come back through a
    // later redo step of another process. That step's logged rows were
    // taken after the edit, so replaying it would reapply the edit.
    // Given: in the TUI's scope, status "Ready" was renamed; then the MCP
    //        handle made Ready the default (logging every status row) and
    //        undid that; then the TUI undid its rename and closed the scope
    // When: the MCP handle calls redo_own
    // Then: there is nothing to redo, and the label stays "Ready"
    #[test]
    fn redo_after_a_scope_cannot_bring_back_an_edit_undone_inside_it() {
        let (_dir, tui, mcp) = two_handles();
        let ready = tui
            .list_statuses()
            .unwrap()
            .into_iter()
            .find(|s| s.label == "Ready")
            .unwrap()
            .id;
        tui.begin_undo_scope().unwrap();
        tui.update_status_label(ready, "TUI-EDIT").unwrap();
        mcp.set_default_status(ready).unwrap();
        mcp.undo_own()
            .unwrap()
            .expect("the agent takes its step back");
        tui.undo().unwrap().expect("the TUI takes its rename back");
        tui.end_undo_scope("edit statuses").unwrap();

        let redone = mcp.redo_own().unwrap();

        let label = tui
            .list_statuses()
            .unwrap()
            .into_iter()
            .find(|s| s.id == ready)
            .unwrap()
            .label;
        assert_eq!(redone, None);
        assert_eq!(label, "Ready");
    }

    // Tests that opening and closing the status editor without edits does
    // not write, so it works on a read-only database.
    // Given: a read-only database file at the latest schema version
    // When: an undo scope is opened and closed with no edit in between
    // Then: closing succeeds
    #[test]
    fn empty_scope_closes_on_a_read_only_database() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stask.db");
        drop(Db::open(&path, "test").unwrap());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        let db = Db::open(&path, "test").unwrap();

        db.begin_undo_scope().unwrap();
        let result = db.end_undo_scope("edit statuses");

        assert!(result.is_ok(), "got {result:?}");
    }

    // Tests a scope that another process writes into: its step must stay
    // separately undoable, so the scope's own steps merge per unbroken run.
    // Inside the scope, undo refuses the other process's newer step.
    // Given: the TUI opened a scope and edited a status label, then the MCP
    //        handle created a task
    // When: the TUI tries to undo inside the scope, then edits two more
    //       status fields, and the scope ends
    // Then: the in-scope undo fails with NotOwnStep, and the history ends
    //       with three steps: "edit statuses", the MCP create, and one
    //       "edit statuses" holding both later edits
    #[test]
    fn scope_keeps_another_processes_step_separate() {
        let (_dir, tui, mcp) = two_handles();
        let first = deletable_status(&tui).id;
        let second = non_default_status(&tui);
        tui.begin_undo_scope().unwrap();
        tui.update_status_label(first, "one").unwrap();
        mcp.create_task(tail(None), "from mcp", Some(default_status(&mcp)))
            .unwrap();
        let refused = tui.undo();
        tui.update_status_label(second, "two").unwrap();
        tui.update_status_color(second, "red").unwrap();

        tui.end_undo_scope("edit statuses").unwrap();

        assert!(
            matches!(refused, Err(Error::NotOwnStep { .. })),
            "got {refused:?}"
        );
        let history = undo_descriptions(&tui);
        assert_eq!(
            history[history.len() - 3..],
            ["edit statuses", "create \"from mcp\"", "edit statuses"]
        );
    }

    // Tests clearing a task's status (a plain category) and undoing it.
    // Given: a task with the default status
    // When: its status is set to None, then the change is undone
    // Then: after the clear the task reads back with no status and the
    //       step is described as clearing it; after the undo the default
    //       status is back
    #[test]
    fn set_status_none_clears_it_and_undo_restores_it() {
        let db = Db::open_in_memory("test").unwrap();
        let status = default_status(&db);
        let task = db.create_task(tail(None), "t", Some(status)).unwrap();

        db.set_status(task.id, None).unwrap();
        let cleared = db.list_all().unwrap()[0].status_id;
        let undone = db.undo().unwrap().unwrap();

        assert_eq!(cleared, None);
        assert_eq!(undone.description, "clear status of \"t\"");
        assert_eq!(db.list_all().unwrap()[0].status_id, Some(status));
    }

    // Tests that a write outside any undo step is refused, so a write path
    // that skips the history fails loudly instead of desynchronising it.
    // Given: a database with one task, written through its connection with
    //        no step set
    // When: the task's title is updated directly
    // Then: the update fails with "unlogged write" and the title is kept
    #[test]
    fn write_without_an_undo_step_is_refused() {
        let db = Db::open_in_memory("test").unwrap();
        let task = db
            .create_task(tail(None), "kept", Some(default_status(&db)))
            .unwrap();

        let result = db
            .conn
            .execute("UPDATE tasks SET title = 'lost' WHERE id = ?1", [task.id]);

        let err = result.unwrap_err().to_string();
        assert!(err.contains("unlogged write"), "got {err}");
        assert_eq!(db.list_all().unwrap()[0].title, "kept");
    }

    // Tests what one update records: the operation and the whole row as it
    // was, as JSON whose NULLs, integers and text read back unchanged.
    // Given: a status (integer is_default 0) and a task with due NULL and a
    //        title "old"
    // When: both rows are updated inside one step
    // Then: undo_log gains an 'update' entry per row whose JSON holds the
    //       old values with their SQL types
    #[test]
    fn update_logs_the_previous_row_as_json() {
        let db = Db::open_in_memory("test").unwrap();
        let task = db
            .create_task(tail(None), "old", Some(default_status(&db)))
            .unwrap();
        let status = non_default_status(&db);
        let before = logged_entries(&db).len();

        logged_write(
            &db,
            &format!(
                "UPDATE tasks SET title = 'new', due = '2026-01-01' WHERE id = {};
                 UPDATE statuses SET is_default = is_default WHERE id = {status};",
                task.id
            ),
        );

        let entries = &logged_entries(&db)[before..];
        assert_eq!(entries.len(), 2);
        assert_eq!(
            (entries[0].0.as_str(), entries[0].1.as_str()),
            ("update", "tasks")
        );
        assert_eq!(entries[0].2, task.id);
        let field = |json: &str, path: &str| -> rusqlite::types::Value {
            db.conn
                .query_row("SELECT json_extract(?1, ?2)", [json, path], |row| {
                    row.get(0)
                })
                .unwrap()
        };
        let task_row = entries[0].3.as_deref().unwrap();
        assert_eq!(
            field(task_row, "$.title"),
            rusqlite::types::Value::Text("old".into())
        );
        assert_eq!(field(task_row, "$.due"), rusqlite::types::Value::Null);
        assert_eq!(
            field(task_row, "$.id"),
            rusqlite::types::Value::Integer(task.id)
        );
        assert_eq!(
            (entries[1].0.as_str(), entries[1].1.as_str()),
            ("update", "statuses")
        );
        let status_row = entries[1].3.as_deref().unwrap();
        assert_eq!(
            field(status_row, "$.is_default"),
            rusqlite::types::Value::Integer(0)
        );
    }

    // Tests the known limit of JSON logging: a BLOB value cannot be logged,
    // so a row holding one cannot be changed. Only outside edits of the
    // file can put a BLOB there.
    // Given: a file database whose task note was set to a BLOB by a plain
    //        connection without the triggers
    // When: the task is renamed through the Db
    // Then: the rename fails and the title is unchanged
    #[test]
    fn row_holding_a_blob_cannot_be_changed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stask.db");
        let db = Db::open(&path, "test").unwrap();
        let task = db
            .create_task(tail(None), "t", Some(default_status(&db)))
            .unwrap();
        Connection::open(&path)
            .unwrap()
            .execute("UPDATE tasks SET note = x'00ff' WHERE id = ?1", [task.id])
            .unwrap();

        let result = db.rename_task(task.id, "renamed");

        assert!(result.is_err());
        let title: String = db
            .conn
            .query_row("SELECT title FROM tasks", [], |row| row.get(0))
            .unwrap();
        assert_eq!(title, "t");
    }

    // Tests that undoing restores every column exactly, for each kind of
    // change on both tables — including NULLs and text that looks like
    // SQL or JSON.
    // Given: a status and a task chain with a due date, a NULL due, and
    //        titles containing quotes and JSON-like text
    // When: an insert, an update and a delete are each made and undone, on
    //       tasks and on statuses
    // Then: after each undo both tables equal their state before the change
    #[test]
    fn undo_restores_rows_exactly_for_every_change_kind() {
        let db = Db::open_in_memory("test").unwrap();
        let status = default_status(&db);
        let parent = db
            .create_task(tail(None), "it's \"quoted\" {\"a\":1}", Some(status))
            .unwrap();
        let child = db
            .create_task(tail(Some(parent.id)), "child", Some(status))
            .unwrap();
        db.set_due(child.id, Some("2026-09-30")).unwrap();
        let custom = db
            .create_status("x'y", StatusKind::Open, "red", 'z')
            .unwrap();
        let state = |db: &Db| (db.list_all().unwrap(), db.list_statuses().unwrap());
        let changes: [&dyn Fn(&Db); 6] = [
            &|db| {
                db.create_task(tail(Some(parent.id)), "new", Some(status))
                    .unwrap();
            },
            &|db| db.rename_task(child.id, "renamed").unwrap(),
            &|db| {
                db.delete_subtree(parent.id).unwrap();
            },
            &|db| {
                db.create_status("s", StatusKind::Done, "blue", 'q')
                    .unwrap();
            },
            &|db| db.update_status_color(custom.id, "green").unwrap(),
            &|db| db.delete_status(custom.id).unwrap(),
        ];

        for (index, change) in changes.iter().enumerate() {
            let before = state(&db);
            change(&db);
            db.undo().unwrap().expect("the change was recorded");
            assert_eq!(state(&db), before, "change #{index}");
        }
    }

    /// Descriptions of the done steps in the shared history, oldest first.
    fn undo_descriptions(db: &Db) -> Vec<String> {
        db.conn
            .prepare("SELECT description FROM undo_steps WHERE state = 'done' ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn history_rows(db: &Db) -> (i64, i64) {
        (
            count_rows(&db.conn, "undo_steps"),
            count_rows(&db.conn, "undo_log"),
        )
    }

    // Tests that each mutating call becomes one undo step with a
    // description naming what it did.
    // Given: a fresh database
    // When: a task is created, renamed and deleted
    // Then: the undo stack holds three steps whose descriptions carry the
    //       operation and the task title involved
    #[test]
    fn mutations_push_described_undo_steps() {
        let db = Db::open_in_memory("test").unwrap();
        let task = db
            .create_task(tail(None), "設計", Some(default_status(&db)))
            .unwrap();

        db.rename_task(task.id, "実装").unwrap();
        db.delete_subtree(task.id).unwrap();

        assert_eq!(
            undo_descriptions(&db),
            [
                "create \"設計\"",
                "rename \"設計\" → \"実装\"",
                "delete \"実装\""
            ]
        );
    }

    // Tests replaying logged SQL whose text values resemble SQL syntax.
    // Given: a task renamed away from a title containing a quote, a
    //        parameter marker and a comment marker
    // When: the rename is undone
    // Then: the original title is restored verbatim — logged values are
    //       quoted literals that the replay never re-interprets as
    //       parameters or comments
    #[test]
    fn undo_restores_titles_containing_sql_syntax() {
        let db = Db::open_in_memory("test").unwrap();
        let tricky = "it's ?1 -- 100%";
        let task = db
            .create_task(tail(None), tricky, Some(default_status(&db)))
            .unwrap();
        db.rename_task(task.id, "plain").unwrap();

        db.undo().unwrap().expect("undo the rename");

        assert_eq!(db.list_all().unwrap()[0].title, tricky);
    }

    // Tests that an action changing no rows leaves the history alone.
    // Given: a single root task (moving it up has no neighbour to swap with)
    // When: move_task(Up) runs as a no-op
    // Then: no undo step is pushed — undoing it would visibly do nothing,
    //       which reads as a broken undo
    #[test]
    fn noop_action_pushes_no_undo_step() {
        let db = Db::open_in_memory("test").unwrap();
        let task = db
            .create_task(tail(None), "only", Some(default_status(&db)))
            .unwrap();
        let before = history_rows(&db);

        db.move_task(task.id, TaskMove::Up).unwrap();

        assert_eq!(history_rows(&db), before);
    }

    // Tests that a failed action leaves no trace in the history.
    // Given: a task chain a > b (re-parenting a under b is a cycle)
    // When: the reparent fails with CycleDetected
    // Then: no undo step and no log entry is left behind (the transaction
    //       rollback discards them)
    #[test]
    fn failed_action_pushes_no_undo_step() {
        let db = Db::open_in_memory("test").unwrap();
        let status = default_status(&db);
        let a = db.create_task(tail(None), "a", Some(status)).unwrap();
        let b = db.create_task(tail(Some(a.id)), "b", Some(status)).unwrap();
        let before = history_rows(&db);

        let result = db.reparent(a.id, tail(Some(b.id)));

        assert!(matches!(result, Err(Error::CycleDetected { .. })));
        assert_eq!(history_rows(&db), before);
    }

    // Tests that status edits are undoable actions too.
    // Given: a fresh database
    // When: a status is created and then relabelled
    // Then: both actions land on the undo stack with descriptions naming
    //       the labels involved
    #[test]
    fn status_mutations_push_described_undo_steps() {
        let db = Db::open_in_memory("test").unwrap();
        let created = db
            .create_status("review", StatusKind::Open, "magenta", 'w')
            .unwrap();

        db.update_status_label(created.id, "waiting").unwrap();

        assert_eq!(
            undo_descriptions(&db),
            [
                "create status \"review\"",
                "rename status \"review\" → \"waiting\""
            ]
        );
    }

    /// Builds the trickiest shape for delete/undo: a three-level subtree
    /// with a sibling display-order gap on the middle level and a mix of
    /// NULL and non-NULL due dates. Returns the subtree root's id.
    fn subtree_fixture(db: &Db) -> i64 {
        let status = default_status(db);
        let root = db.create_task(tail(None), "root", Some(status)).unwrap();
        db.create_task(tail(None), "keep", Some(status)).unwrap();
        let x = db
            .create_task(tail(Some(root.id)), "x", Some(status))
            .unwrap();
        let y = db
            .create_task(tail(Some(root.id)), "y", Some(status))
            .unwrap();
        let z = db
            .create_task(tail(Some(root.id)), "z", Some(status))
            .unwrap();
        db.create_task(tail(Some(x.id)), "leaf", Some(status))
            .unwrap();
        // A gap in the middle sibling group: orders become x(0), z(2).
        db.delete_subtree(y.id).unwrap();
        db.set_due(z.id, Some("2026-10-01")).unwrap();
        root.id
    }

    // Tests the core promise of trigger-based undo: a deleted subtree comes
    // back exactly as it was.
    // Given: a three-level subtree with a sibling display-order gap and
    //        mixed NULL/non-NULL due dates (plus an untouched outside
    //        task), fully snapshotted
    // When: the subtree is deleted and the deletion is undone
    // Then: every task row (ids, orders, timestamps included) equals the
    //       pre-delete snapshot exactly
    #[test]
    fn undo_of_subtree_delete_restores_all_rows_exactly() {
        let db = Db::open_in_memory("test").unwrap();
        let root_id = subtree_fixture(&db);
        let tasks_before = db.list_all().unwrap();

        db.delete_subtree(root_id).unwrap();
        let outcome = db.undo().unwrap().expect("there is a step to undo");

        assert_eq!(db.list_all().unwrap(), tasks_before);
        assert_eq!(outcome.description, "delete \"root\"");
        assert!(outcome.affected_task_ids.contains(&root_id));
    }

    // Tests undoing a creation.
    // Given: a single created task
    // When: undo runs
    // Then: the task row is gone again, and the outcome still reports its
    //       id (the UI uses this to notice nothing is left to select)
    #[test]
    fn undo_of_create_removes_the_task() {
        let db = Db::open_in_memory("test").unwrap();
        let task = db
            .create_task(tail(None), "t", Some(default_status(&db)))
            .unwrap();

        let outcome = db.undo().unwrap().expect("there is a step to undo");

        assert!(db.list_all().unwrap().is_empty());
        assert_eq!(outcome.description, "create \"t\"");
        assert_eq!(outcome.affected_task_ids, [task.id]);
    }

    // Tests that undo and redo are symmetric.
    // Given: the subtree fixture, deleted
    // When: undo, redo and undo again run
    // Then: redo removes the subtree exactly as the delete did, the second
    //       undo restores the full snapshot again, and every outcome carries
    //       the original action's description
    #[test]
    fn undo_redo_undo_round_trips() {
        let db = Db::open_in_memory("test").unwrap();
        let root_id = subtree_fixture(&db);
        let tasks_before = db.list_all().unwrap();
        db.delete_subtree(root_id).unwrap();
        let tasks_deleted = db.list_all().unwrap();

        db.undo().unwrap().expect("undo the delete");
        let redone = db.redo().unwrap().expect("redo the delete");
        assert_eq!(db.list_all().unwrap(), tasks_deleted);
        assert_eq!(redone.description, "delete \"root\"");

        let undone = db.undo().unwrap().expect("undo the redone delete");
        assert_eq!(db.list_all().unwrap(), tasks_before);
        assert_eq!(undone.description, "delete \"root\"");
    }

    // Tests linear history: editing after an undo discards the redo branch.
    // Given: a renamed task whose rename was undone
    // When: a new edit (another rename) happens
    // Then: redo returns None — the undone rename is no longer reachable
    #[test]
    fn new_edit_after_undo_discards_redo() {
        let db = Db::open_in_memory("test").unwrap();
        let task = db
            .create_task(tail(None), "a", Some(default_status(&db)))
            .unwrap();
        db.rename_task(task.id, "b").unwrap();
        db.undo().unwrap().expect("undo the rename");

        db.rename_task(task.id, "c").unwrap();

        assert!(db.redo().unwrap().is_none());
        assert_eq!(db.list_all().unwrap()[0].title, "c");
    }

    // Tests undoing a status deletion.
    // Given: the seeded statuses with one non-default row deleted
    // When: undo runs
    // Then: the full status list equals the pre-delete snapshot (same id,
    //       label, kind, color, key, order) and no task ids are reported
    #[test]
    fn undo_of_status_delete_restores_the_row() {
        let db = Db::open_in_memory("test").unwrap();
        let statuses_before = db.list_statuses().unwrap();
        let victim = deletable_status(&db);

        db.delete_status(victim.id).unwrap();
        let outcome = db.undo().unwrap().expect("there is a step to undo");

        assert_eq!(db.list_statuses().unwrap(), statuses_before);
        assert_eq!(
            outcome.description,
            format!("delete status \"{}\"", victim.label)
        );
        assert!(outcome.affected_task_ids.is_empty());
    }

    // Tests undoing a default-status change.
    // Given: the default flag moved from the seeded default to another row
    // When: undo runs
    // Then: the old default carries the flag again and exactly one row is
    //       flagged (the blanket flag update is replayed row by row)
    #[test]
    fn undo_of_set_default_keeps_exactly_one_default() {
        let db = Db::open_in_memory("test").unwrap();
        let old_default = default_status(&db);
        db.set_default_status(deletable_status(&db).id).unwrap();

        db.undo().unwrap().expect("there is a step to undo");

        assert_eq!(db.default_status_id().unwrap(), old_default);
        let defaults: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM statuses WHERE is_default = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(defaults, 1);
    }

    // Tests undo and redo on empty stacks.
    // Given: a fresh database with no actions performed
    // When: undo and redo run
    // Then: both return None and change nothing
    #[test]
    fn undo_and_redo_on_empty_stacks_return_none() {
        let db = Db::open_in_memory("test").unwrap();

        assert!(db.undo().unwrap().is_none());
        assert!(db.redo().unwrap().is_none());
        assert_eq!(db.list_statuses().unwrap().len(), 5);
    }

    // Tests that a scope's surviving edits fold into one outer undo step.
    // Given: an undo scope in which a status is relabelled and recolored
    // When: the scope ends with the description "edit statuses" and a
    //       single undo runs afterwards
    // Then: that one undo reverts both edits (full status snapshot match)
    //       and its outcome carries the scope's description
    #[test]
    fn scope_folds_surviving_edits_into_one_outer_step() {
        let db = Db::open_in_memory("test").unwrap();
        let statuses_before = db.list_statuses().unwrap();
        let victim = deletable_status(&db).id;

        db.begin_undo_scope().unwrap();
        db.update_status_label(victim, "renamed").unwrap();
        db.update_status_color(victim, "blue").unwrap();
        db.end_undo_scope("edit statuses").unwrap();
        let outcome = db.undo().unwrap().expect("the folded step is undoable");

        assert_eq!(db.list_statuses().unwrap(), statuses_before);
        assert_eq!(outcome.description, "edit statuses");
        assert!(outcome.affected_task_ids.is_empty());
    }

    // Tests that the folded scope step redoes atomically.
    // Given: a closed scope holding two status edits, undone from outside
    // When: redo runs
    // Then: both edits are applied again in one step, and undoing once more
    //       reverts both again (multi-range replay is symmetric)
    #[test]
    fn outer_redo_reapplies_the_whole_scope_session() {
        let db = Db::open_in_memory("test").unwrap();
        let statuses_before = db.list_statuses().unwrap();
        let victim = deletable_status(&db).id;
        db.begin_undo_scope().unwrap();
        db.update_status_label(victim, "renamed").unwrap();
        db.update_status_color(victim, "blue").unwrap();
        db.end_undo_scope("edit statuses").unwrap();
        let statuses_edited = db.list_statuses().unwrap();
        db.undo().unwrap().expect("undo the folded step");

        let redone = db.redo().unwrap().expect("the folded step is redoable");
        assert_eq!(db.list_statuses().unwrap(), statuses_edited);
        assert_eq!(redone.description, "edit statuses");

        db.undo().unwrap().expect("undo the redone step");
        assert_eq!(db.list_statuses().unwrap(), statuses_before);
    }

    // Tests that scoped undo never descends into pre-scope history.
    // Given: a task rename done before the scope and one status edit inside
    // When: undo runs twice inside the scope
    // Then: the first undo reverts the in-scope edit, the second returns
    //       None, and the pre-scope rename stays applied
    #[test]
    fn scoped_undo_stops_at_the_scope_boundary() {
        let db = Db::open_in_memory("test").unwrap();
        let task = db
            .create_task(tail(None), "old", Some(default_status(&db)))
            .unwrap();
        db.rename_task(task.id, "new").unwrap();
        let victim = deletable_status(&db);

        db.begin_undo_scope().unwrap();
        db.update_status_label(victim.id, "renamed").unwrap();
        db.undo().unwrap().expect("the in-scope edit is undoable");
        assert!(db.undo().unwrap().is_none(), "must stop at the boundary");

        assert_eq!(db.list_all().unwrap()[0].title, "new");
        let label = db
            .list_statuses()
            .unwrap()
            .into_iter()
            .find(|s| s.id == victim.id)
            .unwrap()
            .label;
        assert_eq!(label, victim.label);
    }

    // Tests fine-grained undo/redo inside a scope.
    // Given: an open scope with one status edit
    // When: the edit is undone and then redone inside the scope
    // Then: the undo reverts it, the redo reapplies it, and both outcomes
    //       name the original edit
    #[test]
    fn scoped_undo_then_redo_is_symmetric() {
        let db = Db::open_in_memory("test").unwrap();
        let victim = deletable_status(&db);
        db.begin_undo_scope().unwrap();
        db.update_status_label(victim.id, "renamed").unwrap();

        let undone = db.undo().unwrap().expect("undo the in-scope edit");
        let label_after_undo = db
            .list_statuses()
            .unwrap()
            .into_iter()
            .find(|s| s.id == victim.id)
            .unwrap()
            .label;
        let redone = db.redo().unwrap().expect("redo the in-scope edit");
        let label_after_redo = db
            .list_statuses()
            .unwrap()
            .into_iter()
            .find(|s| s.id == victim.id)
            .unwrap()
            .label;

        assert_eq!(label_after_undo, victim.label);
        assert_eq!(label_after_redo, "renamed");
        let expected = format!("rename status \"{}\" → \"renamed\"", victim.label);
        assert_eq!(undone.description, expected);
        assert_eq!(redone.description, expected);
    }

    // Tests a scope whose edits were all undone (U2: the outer redo is not
    // brought back, since the edit inside already ended that redo branch).
    // Given: an outer rename undone before the scope, then a scope whose
    //        only edit gets undone inside it
    // When: the scope ends
    // Then: the scope leaves no step behind, the outer redo is gone, and
    //       undo reaches the step before the scope
    #[test]
    fn scope_with_every_edit_undone_leaves_no_step_and_no_outer_redo() {
        let db = Db::open_in_memory("test").unwrap();
        let task = db
            .create_task(tail(None), "old", Some(default_status(&db)))
            .unwrap();
        db.rename_task(task.id, "new").unwrap();
        db.undo().unwrap().expect("undo the rename");
        let victim = deletable_status(&db).id;

        db.begin_undo_scope().unwrap();
        db.update_status_label(victim, "renamed").unwrap();
        db.undo().unwrap().expect("undo the in-scope edit");
        db.end_undo_scope("edit statuses").unwrap();

        assert_eq!(db.redo().unwrap(), None);
        assert_eq!(
            db.undo().unwrap().map(|o| o.description),
            Some("create \"old\"".to_string())
        );
    }

    // Tests a scope in which nothing was edited at all.
    // Given: one pre-scope task creation, then a scope opened and closed
    //        without any edit
    // When: undo runs after the scope ends
    // Then: it reverts the pre-scope creation, not an empty scope step
    #[test]
    fn scope_without_edits_pushes_nothing() {
        let db = Db::open_in_memory("test").unwrap();
        db.create_task(tail(None), "t", Some(default_status(&db)))
            .unwrap();

        db.begin_undo_scope().unwrap();
        db.end_undo_scope("edit statuses").unwrap();
        let outcome = db.undo().unwrap().expect("the creation is undoable");

        assert_eq!(outcome.description, "create \"t\"");
        assert!(db.list_all().unwrap().is_empty());
    }

    // Tests that closing a scope with surviving edits leaves no redo.
    // Given: an outer rename undone before the scope (redo stack non-empty)
    //        and a scope whose edit survives, with one in-scope undo/redo
    //        cycle producing in-scope redo entries along the way
    // When: the scope ends
    // Then: redo returns None — the session counts as a fresh edit, so the
    //       outer redo branch is gone, and in-scope counters do not leak out
    #[test]
    fn redo_after_closing_a_scope_with_edits_is_empty() {
        let db = Db::open_in_memory("test").unwrap();
        let task = db
            .create_task(tail(None), "old", Some(default_status(&db)))
            .unwrap();
        db.rename_task(task.id, "new").unwrap();
        db.undo().unwrap().expect("undo the rename");
        let victim = deletable_status(&db).id;

        db.begin_undo_scope().unwrap();
        db.update_status_label(victim, "renamed").unwrap();
        db.undo().unwrap().expect("undo the in-scope edit");
        db.redo().unwrap().expect("redo the in-scope edit");
        db.end_undo_scope("edit statuses").unwrap();

        assert!(db.redo().unwrap().is_none());
    }

    // Tests that undo scopes refuse to nest.
    // Given: an already open undo scope
    // When: begin_undo_scope is called again
    // Then: it fails with UndoScopeAlreadyActive, and the original scope is
    //       still functional (its end succeeds)
    #[test]
    fn begin_undo_scope_twice_is_an_error() {
        let db = Db::open_in_memory("test").unwrap();
        db.begin_undo_scope().unwrap();

        let result = db.begin_undo_scope();

        assert!(matches!(result, Err(Error::UndoScopeAlreadyActive)));
        db.end_undo_scope("edit statuses").unwrap();
    }

    // Tests closing a scope that was never opened.
    // Given: a database with no active undo scope
    // When: end_undo_scope is called
    // Then: it fails with UndoScopeNotActive
    #[test]
    fn end_undo_scope_without_begin_is_an_error() {
        let db = Db::open_in_memory("test").unwrap();

        let result = db.end_undo_scope("edit statuses");

        assert!(matches!(result, Err(Error::UndoScopeNotActive)));
    }

    // Tests that replaying a big deletion backwards never breaks the
    // parent_id foreign key, which stays enforced during undo.
    // Given: a 3000-level parent chain, deleted deepest-first
    // When: undo runs (replay inserts each parent before its children)
    // Then: all 3000 tasks are back and redo removes them again
    #[test]
    fn undo_of_deep_subtree_delete_respects_foreign_keys() {
        let db = Db::open_in_memory("test").unwrap();
        let (top, _) = deep_chain(&db, 3000);
        db.delete_subtree(top.id).unwrap();

        db.undo().unwrap().expect("there is a step to undo");
        assert_eq!(db.list_all().unwrap().len(), 3000);

        db.redo().unwrap().expect("there is a step to redo");
        assert!(db.list_all().unwrap().is_empty());
    }

    /// A fixed "today" for the search tests, so they never depend on the
    /// clock.
    const TODAY: &str = "2026-09-13";

    fn search_titles(db: &Db, query: &Query) -> Vec<String> {
        db.search(query, TODAY)
            .unwrap()
            .into_iter()
            .map(|t| t.title)
            .collect()
    }

    fn text_query(text: &str) -> Query {
        Query {
            text: Some(text.to_string()),
            filter: Filter::All,
            ..Query::default()
        }
    }

    /// The seeded status id whose kind is done ("Done").
    fn done_status(db: &Db) -> i64 {
        db.list_statuses()
            .unwrap()
            .into_iter()
            .find(|s| s.kind == StatusKind::Done)
            .unwrap()
            .id
    }

    // Tests that pasting keeps categories as categories (U1): only "has no
    // status" survives a copy; every task that had one gets the given one.
    // Given: category c over a done task d, which has a category child e
    // When: c's subtree is copied and pasted at the root with the default
    //       status
    // Then: the copies of c and e have no status, and the copy of d has the
    //       default status, not Done
    #[test]
    fn paste_keeps_categories_without_status() {
        let db = Db::open_in_memory("test").unwrap();
        let c = db.create_task(tail(None), "c", None).unwrap();
        let d = db
            .create_task(tail(Some(c.id)), "d", Some(done_status(&db)))
            .unwrap();
        db.create_task(tail(Some(d.id)), "e", None).unwrap();
        let snapshot = db.snapshot_subtree(c.id).unwrap();

        let root = db
            .paste_subtree(&snapshot, tail(None), default_status(&db))
            .unwrap();

        let copies: Vec<(String, Option<i64>)> = db
            .list_all()
            .unwrap()
            .into_iter()
            .filter(|t| t.id >= root)
            .map(|t| (t.title, t.status_id))
            .collect();
        assert_eq!(
            copies,
            [
                ("c".to_string(), None),
                ("d".to_string(), Some(default_status(&db))),
                ("e".to_string(), None),
            ]
        );
    }

    fn new_task(parent: Option<usize>, title: &str, status_id: Option<i64>) -> NewTask {
        NewTask {
            parent,
            title: title.to_string(),
            note: String::new(),
            status_id,
        }
    }

    // Tests building a tree from a flat list in one step.
    // Given: nodes [root, a (under root), b (under root), a1 (under a)],
    //        where root is a category with a note
    // When: they are created at the root level
    // Then: the tree has that shape and order, root keeps its note and
    //       has no status, and one undo removes all four tasks
    #[test]
    fn create_tree_builds_nested_tasks_as_one_step() {
        let db = Db::open_in_memory("test").unwrap();
        let todo = Some(default_status(&db));
        let mut root = new_task(None, "root", None);
        root.note = "plan".to_string();
        let nodes = [
            root,
            new_task(Some(0), "a", todo),
            new_task(Some(0), "b", todo),
            new_task(Some(1), "a1", todo),
        ];

        let ids = db.create_tree(tail(None), &nodes).unwrap();

        let tasks = db.list_all().unwrap();
        let by_id = |id: i64| tasks.iter().find(|t| t.id == id).unwrap();
        assert_eq!(ids.len(), 4);
        assert_eq!(by_id(ids[0]).note, "plan");
        assert_eq!(by_id(ids[0]).status_id, None);
        assert_eq!(
            titles_of(&db.list_children(Some(ids[0])).unwrap()),
            ["a", "b"]
        );
        assert_eq!(by_id(ids[3]).parent_id, Some(ids[1]));
        let undone = db.undo().unwrap().unwrap();
        assert_eq!(undone.description, "create \"root\" (4 tasks)");
        assert!(db.list_all().unwrap().is_empty());
    }

    // Tests several parentless nodes placed after a sibling: they keep
    // their list order.
    // Given: root tasks a and z, and nodes [r1, r2] without parents
    // When: they are created right after a
    // Then: the roots read a, r1, r2, z
    #[test]
    fn create_tree_keeps_the_order_of_several_roots() {
        let db = Db::open_in_memory("test").unwrap();
        let todo = Some(default_status(&db));
        let a = db.create_task(tail(None), "a", todo).unwrap();
        db.create_task(tail(None), "z", todo).unwrap();
        let nodes = [new_task(None, "r1", todo), new_task(None, "r2", todo)];

        db.create_tree(Placement::After(a.id), &nodes).unwrap();

        assert_eq!(
            titles_of(&db.list_children(None).unwrap()),
            ["a", "r1", "r2", "z"]
        );
    }

    // Tests that a node must come after its parent.
    // Given: nodes [x (under node 1), y]
    // When: they are created
    // Then: it fails with InvalidNodeParent for node 0 and creates nothing
    #[test]
    fn create_tree_rejects_a_parent_that_comes_later() {
        let db = Db::open_in_memory("test").unwrap();
        let todo = Some(default_status(&db));
        let nodes = [new_task(Some(1), "x", todo), new_task(None, "y", todo)];

        let result = db.create_tree(tail(None), &nodes);

        assert!(
            matches!(result, Err(Error::InvalidNodeParent { index: 0 })),
            "{result:?}"
        );
        assert!(db.list_all().unwrap().is_empty());
    }

    // Tests the actor of a handle can be changed after opening, as the MCP
    // server does once the client says who it is.
    // Given: a handle opened as "mcp"
    // When: its actor is set to "mcp:claude-code" and a task is created
    // Then: undoing that task names "mcp:claude-code"
    #[test]
    fn set_actor_names_later_steps() {
        let mut db = Db::open_in_memory("mcp").unwrap();

        db.set_actor("mcp:claude-code");
        db.create_task(tail(None), "t", None).unwrap();

        assert_eq!(db.undo().unwrap().unwrap().actor, "mcp:claude-code");
    }

    // Tests that tasks without a status are found like any other.
    // Given: a category (no status) and a todo task
    // When: searching with no text and Filter::All
    // Then: both come back
    #[test]
    fn search_all_includes_tasks_without_status() {
        let db = Db::open_in_memory("test").unwrap();
        db.create_task(tail(None), "category", None).unwrap();
        db.create_task(tail(None), "task", Some(default_status(&db)))
            .unwrap();

        assert_eq!(search_titles(&db, &Query::default()), ["category", "task"]);
    }

    // Tests the NoStatus filter.
    // Given: a category (no status) and a todo task
    // When: searching with Filter::NoStatus
    // Then: only the category comes back
    #[test]
    fn search_no_status_filter_keeps_only_categories() {
        let db = Db::open_in_memory("test").unwrap();
        db.create_task(tail(None), "category", None).unwrap();
        db.create_task(tail(None), "task", Some(default_status(&db)))
            .unwrap();
        let query = Query {
            filter: Filter::NoStatus,
            ..Query::default()
        };

        assert_eq!(search_titles(&db, &query), ["category"]);
    }

    // Tests the case rule of text matching, the same as SQLite's LIKE:
    // ASCII letters match regardless of case, other letters only exactly.
    // Given: tasks titled "Design", "ÄRGER" and "ärger"
    // When: searching for "design" and for "ärger"
    // Then: "design" finds "Design", and "ärger" finds only "ärger"
    #[test]
    fn search_ignores_case_for_ascii_letters_only() {
        let db = Db::open_in_memory("test").unwrap();
        let status = Some(default_status(&db));
        for title in ["Design", "ÄRGER", "ärger"] {
            db.create_task(tail(None), title, status).unwrap();
        }

        assert_eq!(search_titles(&db, &text_query("design")), ["Design"]);
        assert_eq!(search_titles(&db, &text_query("ärger")), ["ärger"]);
    }

    // Tests that the Open filter uses effective openness: a category is
    // open only while a child still needs work.
    // Given: category "open cat" over a todo task, and category "closed cat"
    //        over a done task
    // When: searching with Filter::Open
    // Then: "open cat" and its todo task come back, "closed cat" does not
    #[test]
    fn search_open_filter_judges_categories_by_their_children() {
        let db = Db::open_in_memory("test").unwrap();
        let open_cat = db.create_task(tail(None), "open cat", None).unwrap();
        db.create_task(tail(Some(open_cat.id)), "todo", Some(default_status(&db)))
            .unwrap();
        let closed_cat = db.create_task(tail(None), "closed cat", None).unwrap();
        db.create_task(tail(Some(closed_cat.id)), "done", Some(done_status(&db)))
            .unwrap();
        let query = Query {
            filter: Filter::Open,
            ..Query::default()
        };

        assert_eq!(search_titles(&db, &query), ["open cat", "todo"]);
    }

    // Tests that search text matches both titles and notes.
    // Given: one task whose title contains "設計" and another whose note
    //       contains the same word (a two-character Japanese word, which a
    //       tokenizing search would miss), plus an unrelated task
    // When: searching for "設計" without a filter
    // Then: exactly the title match and the note match come back
    #[test]
    fn search_matches_japanese_word_in_title_or_note() {
        let db = Db::open_in_memory("test").unwrap();
        let status = default_status(&db);
        db.create_task(tail(None), "API 設計", Some(status))
            .unwrap();
        let noted = db.create_task(tail(None), "auth", Some(status)).unwrap();
        db.set_note(noted.id, "JWT の設計を検討した").unwrap();
        db.create_task(tail(None), "unrelated", Some(status))
            .unwrap();

        let titles = search_titles(&db, &text_query("設計"));

        assert_eq!(titles, ["API 設計", "auth"]);
    }

    // Tests that LIKE wildcards in the search text are taken literally.
    // Given: tasks titled "off 50%" / "off 50x" and "a_b" / "axb"
    // When: searching for "50%" and for "a_b"
    // Then: each search matches only the task containing the literal
    //       characters; % and _ do not act as wildcards
    #[test]
    fn search_treats_like_wildcards_literally() {
        let db = Db::open_in_memory("test").unwrap();
        let status = default_status(&db);
        db.create_task(tail(None), "off 50%", Some(status)).unwrap();
        db.create_task(tail(None), "off 50x", Some(status)).unwrap();
        db.create_task(tail(None), "a_b", Some(status)).unwrap();
        db.create_task(tail(None), "axb", Some(status)).unwrap();

        assert_eq!(search_titles(&db, &text_query("50%")), ["off 50%"]);
        assert_eq!(search_titles(&db, &text_query("a_b")), ["a_b"]);
    }

    // Tests that the escape character itself is matched literally.
    // Given: a task whose title contains a backslash and one without
    // When: searching for the backslash-containing fragment
    // Then: only the task with the literal backslash matches
    #[test]
    fn search_treats_escape_character_literally() {
        let db = Db::open_in_memory("test").unwrap();
        let status = default_status(&db);
        db.create_task(tail(None), "path C:\\dir", Some(status))
            .unwrap();
        db.create_task(tail(None), "path C:dir", Some(status))
            .unwrap();

        assert_eq!(search_titles(&db, &text_query("C:\\dir")), ["path C:\\dir"]);
    }

    // Tests the open filter against the default.
    // Given: one task on the default (open) status and one on a done status
    // When: searching with no text and Filter::Open
    // Then: only the open task comes back; the default query (Filter::All)
    //       returns both
    #[test]
    fn search_open_filter_hides_finished_tasks() {
        let db = Db::open_in_memory("test").unwrap();
        db.create_task(tail(None), "open task", Some(default_status(&db)))
            .unwrap();
        db.create_task(tail(None), "done task", Some(done_status(&db)))
            .unwrap();

        let open_only = search_titles(
            &db,
            &Query {
                filter: Filter::Open,
                ..Query::default()
            },
        );
        assert_eq!(open_only, ["open task"]);

        let all = search_titles(&db, &Query::default());
        assert_eq!(all, ["open task", "done task"]);
    }

    // Tests filtering by one specific status.
    // Given: tasks on two different open statuses
    // When: searching with Filter::Status of one of them
    // Then: only the task on that exact status comes back
    #[test]
    fn search_status_filter_matches_exactly_that_status() {
        let db = Db::open_in_memory("test").unwrap();
        let ready = non_default_status(&db);
        db.create_task(tail(None), "default", Some(default_status(&db)))
            .unwrap();
        db.create_task(tail(None), "ready", Some(ready)).unwrap();

        let titles = search_titles(
            &db,
            &Query {
                filter: Filter::Status(ready),
                ..Query::default()
            },
        );

        assert_eq!(titles, ["ready"]);
    }

    // Tests the overdue filter.
    // Given: open tasks due before/on/after the fixed today, an open task
    //        without a due date, and a done task due in the past
    // When: searching with Filter::Overdue
    // Then: only the open task whose due date lies strictly before today
    //       comes back
    #[test]
    fn search_overdue_filter_keeps_only_open_past_due_tasks() {
        let db = Db::open_in_memory("test").unwrap();
        let status = default_status(&db);
        let overdue = db.create_task(tail(None), "overdue", Some(status)).unwrap();
        db.set_due(overdue.id, Some("2026-09-12")).unwrap();
        let today_task = db
            .create_task(tail(None), "due today", Some(status))
            .unwrap();
        db.set_due(today_task.id, Some(TODAY)).unwrap();
        let future = db.create_task(tail(None), "future", Some(status)).unwrap();
        db.set_due(future.id, Some("2026-09-14")).unwrap();
        db.create_task(tail(None), "no due", Some(status)).unwrap();
        let done = db
            .create_task(tail(None), "done late", Some(done_status(&db)))
            .unwrap();
        db.set_due(done.id, Some("2026-09-01")).unwrap();

        let titles = search_titles(
            &db,
            &Query {
                filter: Filter::Overdue,
                ..Query::default()
            },
        );

        assert_eq!(titles, ["overdue"]);
    }

    // Tests the due-date sort.
    // Given: tasks due late, early, and without a due date
    // When: searching sorted by due
    // Then: dated tasks come first in ascending order, undated ones last
    #[test]
    fn search_due_sort_is_ascending_with_nulls_last() {
        let db = Db::open_in_memory("test").unwrap();
        let status = default_status(&db);
        let late = db.create_task(tail(None), "late", Some(status)).unwrap();
        db.set_due(late.id, Some("2026-12-01")).unwrap();
        db.create_task(tail(None), "undated", Some(status)).unwrap();
        let early = db.create_task(tail(None), "early", Some(status)).unwrap();
        db.set_due(early.id, Some("2026-09-20")).unwrap();

        let titles = search_titles(
            &db,
            &Query {
                sort: Sort::Due,
                ..Query::default()
            },
        );

        assert_eq!(titles, ["early", "late", "undated"]);
    }

    // Tests the updated/created sorts.
    // Given: three tasks whose created_at/updated_at are backdated so that
    //        creation order and update order disagree
    // When: searching sorted by updated and by created
    // Then: both orders are newest-first of their respective timestamp
    #[test]
    fn search_updated_and_created_sorts_are_newest_first() {
        let db = Db::open_in_memory("test").unwrap();
        let status = default_status(&db);
        for (title, created, updated) in [
            ("a", "2026-01-01T00:00:00Z", "2026-03-01T00:00:00Z"),
            ("b", "2026-02-01T00:00:00Z", "2026-01-01T00:00:00Z"),
            ("c", "2026-03-01T00:00:00Z", "2026-02-01T00:00:00Z"),
        ] {
            let task = db.create_task(tail(None), title, Some(status)).unwrap();
            logged(&db, |c| {
                c.execute(
                    "UPDATE tasks SET created_at = ?1, updated_at = ?2 WHERE id = ?3",
                    rusqlite::params![created, updated, task.id],
                )
            })
            .unwrap();
        }

        let by_updated = search_titles(
            &db,
            &Query {
                sort: Sort::Updated,
                ..Query::default()
            },
        );
        assert_eq!(by_updated, ["a", "c", "b"]);

        let by_created = search_titles(
            &db,
            &Query {
                sort: Sort::Created,
                ..Query::default()
            },
        );
        assert_eq!(by_created, ["c", "b", "a"]);
    }

    // Tests the title sort.
    // Given: tasks titled out of alphabetical order
    // When: searching sorted by title
    // Then: they come back in ascending title order
    #[test]
    fn search_title_sort_is_ascending() {
        let db = Db::open_in_memory("test").unwrap();
        let status = default_status(&db);
        for title in ["banana", "apple", "cherry"] {
            db.create_task(tail(None), title, Some(status)).unwrap();
        }

        let titles = search_titles(
            &db,
            &Query {
                sort: Sort::Title,
                ..Query::default()
            },
        );

        assert_eq!(titles, ["apple", "banana", "cherry"]);
    }

    // Tests the tree-order sort.
    // Given: roots B(order 0) and A(order 1), each with two children whose
    //        display orders disagree with their creation order
    // When: searching everything sorted by tree order
    // Then: results follow a depth-first walk: each root immediately
    //       followed by its children in display order
    #[test]
    fn search_tree_order_flattens_depth_first_by_display_order() {
        let db = Db::open_in_memory("test").unwrap();
        let status = default_status(&db);
        let b = db.create_task(tail(None), "B", Some(status)).unwrap();
        let a = db.create_task(tail(None), "A", Some(status)).unwrap();
        db.create_task(tail(Some(a.id)), "A2", Some(status))
            .unwrap();
        let a2 = db.list_children(Some(a.id)).unwrap()[0].clone();
        db.create_task(tail(Some(a.id)), "A1", Some(status))
            .unwrap();
        // Swap the children so display order disagrees with insertion order.
        db.move_task(a2.id, TaskMove::Down).unwrap();
        db.create_task(tail(Some(b.id)), "B1", Some(status))
            .unwrap();

        let titles = search_titles(&db, &Query::default());

        assert_eq!(titles, ["B", "B1", "A", "A1", "A2"]);
    }

    // Tests combining text, filter and sort in one query.
    // Given: tasks "x report" (open, due late), "y report" (open, due
    //        early), "z report" (done) and "other" (open)
    // When: searching for "report" with the open filter, sorted by due
    // Then: only the open report tasks come back, earliest due first
    #[test]
    fn search_combines_text_filter_and_sort() {
        let db = Db::open_in_memory("test").unwrap();
        let status = default_status(&db);
        let x = db
            .create_task(tail(None), "x report", Some(status))
            .unwrap();
        db.set_due(x.id, Some("2026-10-01")).unwrap();
        let y = db
            .create_task(tail(None), "y report", Some(status))
            .unwrap();
        db.set_due(y.id, Some("2026-09-20")).unwrap();
        db.create_task(tail(None), "z report", Some(done_status(&db)))
            .unwrap();
        db.create_task(tail(None), "other", Some(status)).unwrap();

        let titles = search_titles(
            &db,
            &Query {
                text: Some("report".to_string()),
                filter: Filter::Open,
                sort: Sort::Due,
            },
        );

        assert_eq!(titles, ["y report", "x report"]);
    }
}
