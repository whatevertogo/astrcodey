//! Shared SQLite WAL database lifecycle helpers for disposable derived read-models.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, ErrorCode, OpenFlags};

/// Configuration for opening or recreating a versioned SQLite WAL database.
#[derive(Debug, Clone, Copy)]
pub struct WalInitOptions<'a> {
    pub schema_version: i32,
    pub schema_sql: &'a str,
    pub busy_timeout_ms: u64,
    pub configure_pragmas: &'a str,
    /// When `true`, explicitly re-applies `PRAGMA journal_mode = WAL;` even on existing up-to-date
    /// databases so concurrent read-only connections always observe WAL mode.
    pub ensure_wal_on_existing: bool,
    /// Short label for warning logs when corruption triggers recreation.
    pub label: &'a str,
}

/// Removes the main SQLite file together with its `-wal` and `-shm` sidecar files.
pub fn remove_db_files(db_path: &Path) {
    let _ = std::fs::remove_file(db_path);
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = db_path.as_os_str().to_os_string();
        sidecar.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(sidecar));
    }
}

/// Returns `true` when `error` indicates recoverable SQLite corruption or schema mismatch.
pub fn is_recoverable_sqlite_error(error: &rusqlite::Error) -> bool {
    match error {
        rusqlite::Error::SqliteFailure(ffi_err, message) => {
            matches!(
                ffi_err.code,
                ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase | ErrorCode::SchemaChanged
            ) || message.as_deref().is_some_and(|msg| {
                let lower = msg.to_ascii_lowercase();
                lower.contains("malformed")
                    || lower.contains("not a database")
                    || lower.contains("no such table")
                    || lower.contains("no such column")
            })
        },
        _ => false,
    }
}

/// Best-effort bounded page reclamation for WAL databases configured with
/// `auto_vacuum = INCREMENTAL`. Safe no-op on pre-existing databases with `auto_vacuum = NONE`.
pub fn incremental_vacuum(conn: &Connection, pages: usize, label: &str) {
    if let Err(error) = conn.execute_batch(&format!("PRAGMA incremental_vacuum({pages});")) {
        tracing::debug!(db = label, pages, %error, "sqlite incremental_vacuum failed");
    }
}

/// Opens a read-only WAL connection configured for concurrent readers.
pub fn open_read_only_wal(db_path: &Path, busy_timeout_ms: u64) -> rusqlite::Result<Connection> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_millis(busy_timeout_ms))?;
    conn.execute_batch(
        "PRAGMA query_only = ON;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -16000;",
    )?;
    Ok(conn)
}

/// Opens a file-backed SQLite WAL database, recreating it on schema mismatch or recoverable
/// corruption.
///
/// Returns `(connection, freshly_initialized)` where `freshly_initialized` is `true` whenever the
/// database was newly created, upgraded, or recreated after corruption.
pub fn open_or_recreate_wal(
    db_path: &Path,
    options: WalInitOptions<'_>,
    mut verify: impl FnMut(&Connection) -> rusqlite::Result<()>,
) -> rusqlite::Result<(Connection, bool)> {
    match open_and_initialize_wal(db_path, options, &mut verify) {
        Ok(result) => Ok(result),
        Err(error) if is_recoverable_sqlite_error(&error) => {
            tracing::warn!(
                path = %db_path.display(),
                db = options.label,
                %error,
                "corrupted or incompatible sqlite database detected on open; recreating"
            );
            remove_db_files(db_path);
            let (conn, _) = open_and_initialize_wal(db_path, options, &mut verify)?;
            Ok((conn, true))
        },
        Err(error) => Err(error),
    }
}

fn open_and_initialize_wal(
    db_path: &Path,
    options: WalInitOptions<'_>,
    verify: &mut impl FnMut(&Connection) -> rusqlite::Result<()>,
) -> rusqlite::Result<(Connection, bool)> {
    if let Some(parent) = db_path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        std::fs::create_dir_all(parent).map_err(|error| {
            rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
                Some(format!(
                    "failed to create sqlite parent directory '{}': {error}",
                    parent.display()
                )),
            )
        })?;
    }
    let conn = open_configured_writer(db_path, options)?;
    let current_version: i32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if current_version == options.schema_version {
        if options.ensure_wal_on_existing {
            conn.execute_batch("PRAGMA journal_mode = WAL;")?;
        }
        verify(&conn)?;
        return Ok((conn, false));
    }

    let mut conn = if current_version != 0 {
        drop(conn);
        remove_db_files(db_path);
        open_configured_writer(db_path, options)?
    } else {
        conn
    };
    // `auto_vacuum = INCREMENTAL` must execute before `journal_mode = WAL` and DDL on a fresh
    // database so SQLite persists incremental vacuum mode in page 1.
    conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL; PRAGMA journal_mode = WAL;")?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    tx.execute_batch(options.schema_sql)?;
    tx.pragma_update(None, "user_version", options.schema_version)?;
    tx.commit()?;
    verify(&conn)?;
    Ok((conn, true))
}

fn open_configured_writer(
    db_path: &Path,
    options: WalInitOptions<'_>,
) -> rusqlite::Result<Connection> {
    let conn = Connection::open(db_path)?;
    conn.busy_timeout(std::time::Duration::from_millis(options.busy_timeout_ms))?;
    conn.execute_batch(options.configure_pragmas)?;
    Ok(conn)
}

#[cfg(test)]
mod tests {
    use rusqlite::{Connection, OptionalExtension};

    use super::{WalInitOptions, incremental_vacuum, open_or_recreate_wal};

    const TEST_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS items (id INTEGER PRIMARY KEY) STRICT;";

    fn test_options() -> WalInitOptions<'static> {
        WalInitOptions {
            schema_version: 2,
            schema_sql: TEST_SCHEMA,
            busy_timeout_ms: 5_000,
            configure_pragmas: "PRAGMA synchronous = NORMAL; PRAGMA temp_store = MEMORY;",
            ensure_wal_on_existing: true,
            label: "test_wal",
        }
    }

    fn verify_items_table(conn: &Connection) -> rusqlite::Result<()> {
        let _: Option<i64> = conn
            .query_row("SELECT 1 FROM items LIMIT 1", [], |row| row.get(0))
            .optional()?;
        Ok(())
    }

    #[test]
    fn corrupt_existing_db_with_matching_user_version_is_caught_by_verify_and_recreated() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("index.sqlite3");

        let (conn, fresh) =
            open_or_recreate_wal(&db_path, test_options(), verify_items_table).unwrap();
        assert!(fresh);
        conn.execute("INSERT INTO items (id) VALUES (1)", [])
            .unwrap();
        drop(conn);

        // Existing valid DB opens cleanly without recreation.
        let (conn, fresh) =
            open_or_recreate_wal(&db_path, test_options(), verify_items_table).unwrap();
        assert!(!fresh);
        drop(conn);

        // Corrupt the schema while keeping user_version equal to schema_version.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch("DROP TABLE items; PRAGMA user_version = 2;")
                .unwrap();
        }

        let (conn, fresh) =
            open_or_recreate_wal(&db_path, test_options(), verify_items_table).unwrap();
        assert!(
            fresh,
            "verify failure on an existing DB with matching user_version must recreate it"
        );
        verify_items_table(&conn).unwrap();
    }

    #[test]
    fn create_dir_all_failure_is_propagated_instead_of_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("not-a-directory");
        std::fs::write(&blocker, b"file").unwrap();

        let err = open_or_recreate_wal(
            &blocker.join("index.sqlite3"),
            test_options(),
            verify_items_table,
        )
        .unwrap_err();
        assert!(
            matches!(
                err,
                rusqlite::Error::SqliteFailure(ffi_err, _)
                    if ffi_err.code == rusqlite::ErrorCode::CannotOpen
            ),
            "expected CannotOpen error, got {err:?}"
        );
    }

    #[test]
    fn fresh_wal_db_enables_incremental_auto_vacuum_and_reclaims_freelist_pages() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("incremental.sqlite3");
        let options = WalInitOptions {
            schema_version: 1,
            schema_sql: "CREATE TABLE IF NOT EXISTS blobs (id INTEGER PRIMARY KEY, body TEXT NOT \
                         NULL) STRICT;",
            busy_timeout_ms: 5_000,
            configure_pragmas: "PRAGMA synchronous = NORMAL; PRAGMA temp_store = MEMORY;",
            ensure_wal_on_existing: true,
            label: "test_incremental",
        };

        let (conn, fresh) = open_or_recreate_wal(&db_path, options, |_| Ok(())).unwrap();
        assert!(fresh);
        let mode: i64 = conn
            .query_row("PRAGMA auto_vacuum;", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, 2, "expected SQLite auto_vacuum = INCREMENTAL (2)");

        // Allocate enough pages that deleting rows creates free pages for incremental_vacuum.
        let payload = "x".repeat(4096);
        conn.execute_batch("BEGIN;").unwrap();
        for idx in 0..64 {
            conn.execute(
                "INSERT INTO blobs (id, body) VALUES (?1, ?2)",
                rusqlite::params![idx, &payload],
            )
            .unwrap();
        }
        conn.execute_batch("COMMIT;").unwrap();
        conn.execute("DELETE FROM blobs", []).unwrap();

        let freelist_before: i64 = conn
            .query_row("PRAGMA freelist_count;", [], |row| row.get(0))
            .unwrap();
        assert!(
            freelist_before > 0,
            "deleting bulk rows should leave freelist pages before vacuum"
        );

        incremental_vacuum(&conn, 128, "test_incremental");

        let freelist_after: i64 = conn
            .query_row("PRAGMA freelist_count;", [], |row| row.get(0))
            .unwrap();
        assert!(
            freelist_after < freelist_before,
            "expected incremental_vacuum to shrink freelist ({freelist_before} -> \
             {freelist_after})"
        );
    }

    #[test]
    fn incremental_vacuum_is_noop_on_legacy_auto_vacuum_none_db() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("legacy.sqlite3");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("CREATE TABLE items (id INTEGER PRIMARY KEY);")
            .unwrap();
        let mode: i64 = conn
            .query_row("PRAGMA auto_vacuum;", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, 0);
        incremental_vacuum(&conn, 64, "legacy");
    }
}
