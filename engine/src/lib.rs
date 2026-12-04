mod db;
mod query;
mod rollup;
mod status;
mod task;

pub use db::{Db, Snapshot, UndoOutcome};
pub use query::{Filter, Query, Sort};
pub use rollup::Rollup;
pub use status::{Status, StatusKind, StatusMove};
pub use task::{NewTask, Placement, Task, TaskMove, TaskSnapshot};

/// A failure reported by SQLite. Opaque so that the rusqlite version stays
/// out of the public API: updating rusqlite must not force a major release.
/// The original error is still reachable through [`std::error::Error::source`].
#[derive(Debug)]
pub struct SqliteError(rusqlite::Error);

impl std::fmt::Display for SqliteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("sqlite error")
    }
}

impl std::error::Error for SqliteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

/// `non_exhaustive` so that new failure kinds can be added in a minor
/// release; callers must keep a catch-all arm.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error(transparent)]
    Sqlite(SqliteError),
    /// The referenced task does not exist. Surfaced instead of silently
    /// updating zero rows so callers holding a stale id notice the bug.
    #[error("task {0} not found")]
    TaskNotFound(i64),
    /// Re-parenting a task under itself or one of its descendants would
    /// disconnect the subtree into a cycle unreachable from any root.
    #[error(
        "cannot move task {task} under {new_parent}: it is the task itself or one of its descendants"
    )]
    CycleDetected { task: i64, new_parent: i64 },
    /// A task cannot be placed relative to itself (`reparent(id,
    /// Placement::After(id))`).
    #[error("task {0} cannot be placed after itself")]
    InvalidPlacement(i64),
    /// A node of `Db::create_tree` names as its parent a node that does not
    /// come before it.
    #[error("node {index} must name an earlier node as its parent")]
    InvalidNodeParent { index: usize },
    /// Due dates must be real calendar days written exactly as YYYY-MM-DD.
    /// The canonical form is enforced on write so stored dates compare
    /// correctly as plain strings (ordering, overdue checks).
    #[error("invalid date `{0}` (expected YYYY-MM-DD)")]
    InvalidDate(String),
    /// The referenced status does not exist. Same rationale as TaskNotFound.
    #[error("status {0} not found")]
    StatusNotFound(i64),
    /// Deleting this status would orphan the tasks that reference it. The
    /// count lets the UI tell the user the size of the conflict.
    #[error("status is used by {count} task(s)")]
    StatusInUse { count: i64 },
    /// Tasks always need a status to be created with, so at least one status
    /// row must survive.
    #[error("the last remaining status cannot be deleted")]
    CannotDeleteLastStatus,
    /// Exactly one status must stay flagged as default; the user has to move
    /// the default elsewhere before deleting this row.
    #[error("the default status cannot be deleted")]
    CannotDeleteDefaultStatus,
    /// The database was migrated by a newer stask. Opening it is refused
    /// before anything is written, so the newer version can still use it.
    #[error("database schema version {found} is newer than this stask supports (max {supported})")]
    UnsupportedSchema { found: i64, supported: i64 },
    /// Migrating to a newer schema found rows that break a foreign key, so
    /// the migration was rolled back and the database left untouched. The
    /// rows have to be fixed by hand (see `PRAGMA foreign_key_check`).
    #[error("cannot migrate the database: {violations} row(s) reference missing tasks or statuses")]
    MigrationFailed { violations: i64 },
    /// Undo or redo found the data no longer matching the history (a write
    /// that was not recorded, e.g. by hand or by stask 1.x). Nothing was
    /// replayed; the history that can no longer replay was cleared, so the
    /// next undo works again.
    #[error("undo history no longer matches the data; the affected history was cleared")]
    HistoryDiverged { step_id: i64 },
    /// `undo_own` / `redo_own` (or any undo inside an undo scope) found that
    /// the step belongs to someone else. Nothing changed.
    #[error("the latest step was made by {actor}, not by this session")]
    NotOwnStep { actor: String },
    /// Undo scopes do not nest. Opening a second one would silently make the
    /// matching end fold edits from the wrong boundary, so it fails loudly
    /// at the call that broke the pairing.
    #[error("an undo scope is already active")]
    UndoScopeAlreadyActive,
    /// Closing an undo scope requires one to be open; same rationale as
    /// UndoScopeAlreadyActive.
    #[error("no undo scope is active")]
    UndoScopeNotActive,
}

impl Error {
    /// Whether the database was locked by another connection for longer than
    /// the busy timeout. The operation changed nothing and can be retried.
    /// Whether a UI can show this error and carry on after reloading: the
    /// operation changed nothing, and the cause is the data or another
    /// process (a lock, a task deleted meanwhile, history that no longer
    /// matches), not a bug. An unrecorded write (`unlogged write`) is
    /// deliberately not recoverable, so that bug is never papered over.
    pub fn is_recoverable(&self) -> bool {
        match self {
            Self::Sqlite(SqliteError(rusqlite::Error::SqliteFailure(failure, _))) => {
                failure.code == rusqlite::ErrorCode::DatabaseBusy
                    || failure.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY
            }
            Self::Sqlite(_) => false,
            Self::TaskNotFound(_)
            | Self::StatusNotFound(_)
            | Self::CycleDetected { .. }
            | Self::InvalidPlacement(_)
            | Self::InvalidNodeParent { .. }
            | Self::InvalidDate(_)
            | Self::StatusInUse { .. }
            | Self::CannotDeleteLastStatus
            | Self::CannotDeleteDefaultStatus
            | Self::HistoryDiverged { .. }
            | Self::NotOwnStep { .. } => true,
            Self::UnsupportedSchema { .. }
            | Self::MigrationFailed { .. }
            | Self::UndoScopeAlreadyActive
            | Self::UndoScopeNotActive => false,
        }
    }

    pub fn is_busy(&self) -> bool {
        matches!(
            self,
            Self::Sqlite(SqliteError(rusqlite::Error::SqliteFailure(failure, _)))
                if failure.code == rusqlite::ErrorCode::DatabaseBusy
        )
    }
}

// Lets the engine use `?` on rusqlite results. Hidden because it names a
// rusqlite type: it is not part of the supported API, so updating rusqlite
// stays a non-breaking change.
#[doc(hidden)]
impl From<rusqlite::Error> for Error {
    fn from(err: rusqlite::Error) -> Self {
        Self::Sqlite(SqliteError(err))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error as _;

    // Tests which sqlite result codes count as busy. Every SQLITE_BUSY
    // variant means "another connection holds the lock, retry later";
    // SQLITE_LOCKED is a conflict within one connection and is not.
    // Given: sqlite failures built from extended result codes
    // When: is_busy() is asked for each
    // Then: BUSY, BUSY_SNAPSHOT, BUSY_RECOVERY and BUSY_TIMEOUT are busy;
    //       LOCKED and READONLY are not
    #[test]
    fn is_busy_covers_every_busy_result_code() {
        use rusqlite::ffi;
        let failure =
            |code| -> Error { rusqlite::Error::SqliteFailure(ffi::Error::new(code), None).into() };

        for code in [
            ffi::SQLITE_BUSY,
            ffi::SQLITE_BUSY_SNAPSHOT,
            ffi::SQLITE_BUSY_RECOVERY,
            ffi::SQLITE_BUSY_TIMEOUT,
        ] {
            assert!(failure(code).is_busy(), "code {code} must be busy");
        }
        for code in [ffi::SQLITE_LOCKED, ffi::SQLITE_READONLY] {
            assert!(!failure(code).is_busy(), "code {code} must not be busy");
        }
    }

    // Tests which errors a UI may recover from by reloading.
    // Given: one error of every kind
    // When: is_recoverable() is asked for each
    // Then: lock timeouts, data that changed under the caller (missing
    //       task or status, a broken foreign key, diverged history, a
    //       step that is not ours) and user mistakes are recoverable; an
    //       unrecorded write, schema problems, undo scope misuse and other
    //       sqlite failures are not
    #[test]
    fn is_recoverable_separates_data_problems_from_bugs() {
        use rusqlite::ffi;
        let sqlite = |code, message: &str| -> Error {
            rusqlite::Error::SqliteFailure(ffi::Error::new(code), Some(message.to_string())).into()
        };
        let recoverable = [
            sqlite(ffi::SQLITE_BUSY, "database is locked"),
            sqlite(
                ffi::SQLITE_CONSTRAINT_FOREIGNKEY,
                "FOREIGN KEY constraint failed",
            ),
            Error::TaskNotFound(1),
            Error::StatusNotFound(1),
            Error::CycleDetected {
                task: 1,
                new_parent: 2,
            },
            Error::InvalidPlacement(1),
            Error::InvalidDate("x".to_string()),
            Error::StatusInUse { count: 1 },
            Error::CannotDeleteLastStatus,
            Error::CannotDeleteDefaultStatus,
            Error::HistoryDiverged { step_id: 1 },
            Error::NotOwnStep {
                actor: "tui".to_string(),
            },
        ];
        let fatal = [
            sqlite(ffi::SQLITE_CONSTRAINT_TRIGGER, "unlogged write"),
            sqlite(ffi::SQLITE_CORRUPT, "database disk image is malformed"),
            Error::UnsupportedSchema {
                found: 3,
                supported: 2,
            },
            Error::MigrationFailed { violations: 1 },
            Error::UndoScopeAlreadyActive,
            Error::UndoScopeNotActive,
        ];

        for err in &recoverable {
            assert!(err.is_recoverable(), "{err:?} should be recoverable");
        }
        for err in &fatal {
            assert!(!err.is_recoverable(), "{err:?} should not be recoverable");
        }
    }

    // Tests that the opaque SqliteError still exposes the rusqlite error it wraps.
    // Given: a SqliteError wrapping rusqlite's QueryReturnedNoRows
    // When: its source is downcast to rusqlite::Error
    // Then: the downcast succeeds and yields the very same error
    #[test]
    fn sqlite_error_source_is_the_wrapped_rusqlite_error() {
        let err = SqliteError(rusqlite::Error::QueryReturnedNoRows);

        let source = err.source().expect("SqliteError must expose its source");

        assert!(matches!(
            source.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::QueryReturnedNoRows)
        ));
    }
}
