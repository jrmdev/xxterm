//! Explicit, non-destructive import of the reference SQLite database.
use crate::session_store::SessionStore;
use rusqlite::{
    backup::{Backup, StepResult},
    Connection, OpenFlags,
};
use std::{
    fs::{self, OpenOptions},
    path::{Path, PathBuf},
};

/// Serialize first-launch database creation across app processes. A process
/// crash releases the OS file lock; stale snapshots are removed only after a
/// later process owns that lock.
pub fn open_native_store(
    source: &Path,
    destination: &Path,
) -> Result<(SessionStore, bool), String> {
    use fs2::FileExt;

    if source.exists() && destination.exists() && same_file(source, destination)? {
        return Err("Reference and native database paths must refer to different files".into());
    }

    let parent = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .ok_or("Destination must have a parent directory")?;
    fs::create_dir_all(parent)
        .map_err(|error| format!("Cannot create database directory: {error}"))?;
    let lock_path = parent.join(".xxterm-migration.lock");
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path)
        .map_err(|error| format!("Cannot open database migration lock: {error}"))?;
    FileExt::lock_exclusive(&lock)
        .map_err(|error| format!("Cannot lock database migration: {error}"))?;

    remove_abandoned_snapshots(parent);
    remove_abandoned_snapshots(&parent.join("backups"));
    let imported = if destination.exists() || !source.exists() {
        false
    } else {
        import_database(source, destination)?;
        true
    };
    if destination.exists() {
        let version = database_schema_version(destination)?;
        if version < crate::session_store::SCHEMA_VERSION {
            preserve_pre_migration_database(destination, parent, version)?;
        }
    }
    let runtime_lease = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(parent.join(".xxterm-running.lock"))
        .map_err(|error| format!("Cannot open database runtime lease: {error}"))?;
    FileExt::lock_shared(&runtime_lease)
        .map_err(|error| format!("Cannot acquire database runtime lease: {error}"))?;
    let store = SessionStore::open_with_runtime_lease(destination, runtime_lease)?;
    Ok((store, imported))
}

fn same_file(left: &Path, right: &Path) -> Result<bool, String> {
    if fs::canonicalize(left)
        .map_err(|error| format!("Cannot resolve reference database path: {error}"))?
        == fs::canonicalize(right)
            .map_err(|error| format!("Cannot resolve native database path: {error}"))?
    {
        return Ok(true);
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let left_metadata = fs::metadata(left)
            .map_err(|error| format!("Cannot inspect reference database file: {error}"))?;
        let right_metadata = fs::metadata(right)
            .map_err(|error| format!("Cannot inspect native database file: {error}"))?;
        Ok(left_metadata.dev() == right_metadata.dev()
            && left_metadata.ino() == right_metadata.ino())
    }
    #[cfg(windows)]
    {
        use std::{fs::File, os::windows::io::AsRawHandle};
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        };
        let left_file = File::open(left)
            .map_err(|error| format!("Cannot open reference database file: {error}"))?;
        let right_file = File::open(right)
            .map_err(|error| format!("Cannot open native database file: {error}"))?;
        let mut left_info = BY_HANDLE_FILE_INFORMATION::default();
        let mut right_info = BY_HANDLE_FILE_INFORMATION::default();
        let left_ok =
            unsafe { GetFileInformationByHandle(left_file.as_raw_handle(), &mut left_info) };
        if left_ok == 0 {
            return Err(format!(
                "Cannot identify reference database file: {}",
                std::io::Error::last_os_error()
            ));
        }
        let right_ok =
            unsafe { GetFileInformationByHandle(right_file.as_raw_handle(), &mut right_info) };
        if right_ok == 0 {
            return Err(format!(
                "Cannot identify native database file: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(matches!(
            (
                left_info.dwVolumeSerialNumber,
                left_info.nFileIndexHigh,
                left_info.nFileIndexLow,
                right_info.dwVolumeSerialNumber,
                right_info.nFileIndexHigh,
                right_info.nFileIndexLow
            ),
            (left_volume, left_high, left_low, right_volume, right_high, right_low)
                if left_volume == right_volume
                    && left_high == right_high
                    && left_low == right_low
        ))
    }
    #[cfg(not(any(unix, windows)))]
    {
        Ok(false)
    }
}

fn database_schema_version(path: &Path) -> Result<i64, String> {
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| format!("Cannot inspect database schema version: {error}"))?;
    connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(|error| format!("Cannot read database schema version: {error}"))
}

fn preserve_pre_migration_database(
    source_path: &Path,
    parent: &Path,
    version: i64,
) -> Result<(), String> {
    let backup_dir = parent.join("backups");
    fs::create_dir_all(&backup_dir)
        .map_err(|error| format!("Cannot create database backup directory: {error}"))?;
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|error| format!("System clock is before the Unix epoch: {error}"))?
        .as_nanos();
    let backup_path = backup_dir.join(format!(
        "xxterm-before-schema-v{version}-to-v{}-{timestamp}.db",
        crate::session_store::SCHEMA_VERSION
    ));
    let temp = tempfile::Builder::new()
        .prefix(".xxterm-rollback-")
        .tempfile_in(&backup_dir)
        .map_err(|error| format!("Cannot create rollback snapshot: {error}"))?
        .into_temp_path();
    let source = Connection::open_with_flags(
        source_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| format!("Cannot open database for rollback snapshot: {error}"))?;
    source
        .busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|error| format!("Cannot configure rollback snapshot lock wait: {error}"))?;
    snapshot_database(&source, &temp)?;
    drop(source);
    verify_database_integrity(&temp)?;
    temp.persist_noclobber(&backup_path).map_err(|error| {
        format!(
            "Cannot install rollback snapshot without overwriting another file: {}",
            error.error
        )
    })?;
    Ok(())
}

fn remove_abandoned_snapshots(parent: &Path) {
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !(name.starts_with(".xxterm-import-")
            || name.starts_with(".xxterm-rollback-")
            || name.starts_with(".xxterm-restore-")
            || name.starts_with(".xxterm-recovery-"))
        {
            continue;
        }
        if entry.file_type().is_ok_and(|file_type| file_type.is_file()) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Make a consistent SQLite snapshot, migrate the copy, validate it, and install
/// it only if the destination does not already exist. The caller chooses both
/// paths; this function does not discover or modify a user's original database.
pub fn import_database(source: &Path, destination: &Path) -> Result<(), String> {
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or("Destination must have a parent directory")?;
    let source = Connection::open_with_flags(
        source,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("Cannot open source database read-only: {e}"))?;
    source
        .busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|e| format!("Cannot configure source database lock wait: {e}"))?;
    for table in ["sessions", "groups", "port_forwards", "settings"] {
        let present: bool = source
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
                [table],
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())?;
        if !present {
            return Err(format!("Source is missing required table {table}"));
        }
    }
    let temp = tempfile::Builder::new()
        .prefix(".xxterm-import-")
        .tempfile_in(parent)
        .map_err(|e| format!("Cannot create import file: {e}"))?
        .into_temp_path();
    snapshot_database(&source, &temp)?;
    drop(source);
    // Run schema migrations only on the snapshot; no partially migrated target
    // can become visible if validation fails.
    let imported = SessionStore::open(&temp)?;
    // Prepare and execute the same queries the app needs before installing the
    // file. A database with matching table names but an incompatible schema is
    // not a successful import.
    imported.list_groups()?;
    imported.list_sessions()?;
    imported.list_port_forwards(0)?;
    imported.get_setting("master_password")?;
    drop(imported);
    verify_database_integrity(&temp)?;
    temp.persist_noclobber(destination).map_err(|e| {
        format!(
            "Cannot install database without overwriting destination: {}",
            e.error
        )
    })?;
    Ok(())
}

/// Restore a validated native SQLite backup while no app instance is using the
/// database. The running app holds a shared lease; this operation requires an
/// exclusive lease and therefore refuses to race a live instance.
pub fn restore_native_database(database: &Path, backup_path: &Path) -> Result<PathBuf, String> {
    use fs2::FileExt;

    let parent = database
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .ok_or("Native database must have a parent directory")?;
    if !database.exists() {
        return Err("Native database does not exist; there is nothing to restore".into());
    }
    if !backup_path.exists() {
        return Err("Selected database backup does not exist".into());
    }
    if same_file(database, backup_path)? {
        return Err("Selected backup is the active native database".into());
    }

    fs::create_dir_all(parent)
        .map_err(|error| format!("Cannot create native database directory: {error}"))?;
    let migration_lock = open_lock_file(parent.join(".xxterm-migration.lock"), "migration")?;
    FileExt::lock_exclusive(&migration_lock)
        .map_err(|error| format!("Cannot lock database maintenance: {error}"))?;
    let runtime_lease = open_lock_file(parent.join(".xxterm-running.lock"), "runtime lease")?;
    if let Err(error) = FileExt::try_lock_exclusive(&runtime_lease) {
        let already_running = error.kind() == std::io::ErrorKind::WouldBlock;
        #[cfg(windows)]
        let already_running = already_running || error.raw_os_error() == Some(33);
        if already_running {
            return Err("Close every xxterm window before restoring a database backup".into());
        }
        return Err(format!(
            "Cannot acquire exclusive database runtime lease: {error}"
        ));
    }

    let backup_dir = parent.join("backups");
    fs::create_dir_all(&backup_dir)
        .map_err(|error| format!("Cannot create database backup directory: {error}"))?;
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|error| format!("System clock is before the Unix epoch: {error}"))?
        .as_nanos();
    let temp = tempfile::Builder::new()
        .prefix(".xxterm-restore-")
        .tempfile_in(parent)
        .map_err(|error| format!("Cannot create restore snapshot: {error}"))?
        .into_temp_path();
    let source = Connection::open_with_flags(
        backup_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| format!("Cannot open selected backup read-only: {error}"))?;
    source
        .busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|error| format!("Cannot configure backup lock wait: {error}"))?;
    validate_application_tables(&source)?;
    snapshot_database(&source, &temp)?;
    drop(source);

    let staged = SessionStore::open(&temp)?;
    staged.list_groups()?;
    staged.list_sessions()?;
    staged.list_port_forwards(0)?;
    staged.get_setting("master_password")?;
    drop(staged);
    verify_database_integrity(&temp)?;

    let current_version = database_schema_version(database)?;
    let rollback_path = backup_dir.join(format!(
        "xxterm-before-restore-v{current_version}-{timestamp}.db"
    ));
    let current = Connection::open_with_flags(
        database,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| format!("Cannot open current database for rollback: {error}"))?;
    let rollback_temp = tempfile::Builder::new()
        .prefix(".xxterm-rollback-")
        .tempfile_in(&backup_dir)
        .map_err(|error| format!("Cannot create pre-restore rollback snapshot: {error}"))?
        .into_temp_path();
    snapshot_database(&current, &rollback_temp)?;
    drop(current);
    verify_database_integrity(&rollback_temp)?;
    rollback_temp
        .persist_noclobber(&rollback_path)
        .map_err(|error| {
            format!(
                "Cannot install pre-restore snapshot without overwriting another file: {}",
                error.error
            )
        })?;

    checkpoint_database_for_replacement(database)?;
    if let Err(error) = temp.persist(database) {
        return Err(format!(
            "Cannot install restored database; current data is preserved at {}: {}",
            rollback_path.display(),
            error.error
        ));
    }
    if let Err(error) = validate_restored_database(database) {
        let rollback = tempfile::Builder::new()
            .prefix(".xxterm-recovery-")
            .tempfile_in(parent)
            .map_err(|recovery_error| {
                format!(
                    "Restored database validation failed ({error}); cannot stage rollback ({recovery_error}); pre-restore snapshot: {}",
                    rollback_path.display()
                )
            })?
            .into_temp_path();
        let rollback_source = Connection::open_with_flags(
            &rollback_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|recovery_error| {
            format!(
                "Restored database validation failed ({error}); cannot open rollback snapshot ({recovery_error}); snapshot: {}",
                rollback_path.display()
            )
        })?;
        snapshot_database(&rollback_source, &rollback).map_err(|recovery_error| {
            format!(
                "Restored database validation failed ({error}); cannot stage rollback ({recovery_error}); snapshot: {}",
                rollback_path.display()
            )
        })?;
        drop(rollback_source);
        rollback.persist(database).map_err(|recovery_error| {
            format!(
                "Restored database validation failed ({error}); rollback install failed ({}); snapshot: {}",
                recovery_error.error,
                rollback_path.display()
            )
        })?;
        return Err(format!(
            "Restored database failed validation and the previous database was reinstated: {error}"
        ));
    }
    Ok(rollback_path)
}

fn open_lock_file(path: PathBuf, label: &str) -> Result<std::fs::File, String> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .map_err(|error| format!("Cannot open database {label}: {error}"))
}

fn validate_application_tables(connection: &Connection) -> Result<(), String> {
    for table in ["sessions", "groups", "port_forwards", "settings"] {
        let present: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
                [table],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        if !present {
            return Err(format!("Database is missing required table {table}"));
        }
    }
    Ok(())
}

fn checkpoint_database_for_replacement(path: &Path) -> Result<(), String> {
    let connection = Connection::open(path)
        .map_err(|error| format!("Cannot prepare current database for replacement: {error}"))?;
    connection
        .busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|error| format!("Cannot configure current database lock wait: {error}"))?;
    let (busy, _, _): (i64, i64, i64) = connection
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .map_err(|error| format!("Cannot checkpoint current database: {error}"))?;
    if busy != 0 {
        return Err("Current database is still busy; no restore was performed".into());
    }
    let journal_mode: String = connection
        .query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))
        .map_err(|error| format!("Cannot close current database journal: {error}"))?;
    if !journal_mode.eq_ignore_ascii_case("delete") {
        return Err(format!(
            "Cannot switch current database journal to delete mode (got {journal_mode})"
        ));
    }
    drop(connection);
    for suffix in ["-wal", "-shm"] {
        let mut sidecar_name = path.as_os_str().to_os_string();
        sidecar_name.push(suffix);
        let sidecar = PathBuf::from(sidecar_name);
        if sidecar.exists() {
            fs::remove_file(&sidecar)
                .map_err(|error| format!("Cannot remove stale SQLite sidecar: {error}"))?;
        }
    }
    Ok(())
}

fn validate_restored_database(path: &Path) -> Result<(), String> {
    verify_database_integrity(path)?;
    let store = SessionStore::open(path)?;
    store.list_groups()?;
    store.list_sessions()?;
    store.list_port_forwards(0)?;
    store.get_setting("master_password")?;
    Ok(())
}

fn snapshot_database(source: &Connection, destination: &Path) -> Result<(), String> {
    let mut copy = Connection::open(destination).map_err(|error| error.to_string())?;
    let backup = Backup::new(source, &mut copy).map_err(|error| error.to_string())?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match backup
            .step(128)
            .map_err(|error| format!("SQLite backup failed: {error}"))?
        {
            StepResult::Done => return Ok(()),
            StepResult::More => (),
            StepResult::Busy | StepResult::Locked => {
                if std::time::Instant::now() >= deadline {
                    return Err("SQLite backup remained locked for 30 seconds".into());
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            other => return Err(format!("SQLite backup did not finish: {other:?}")),
        }
    }
}

fn verify_database_integrity(path: &Path) -> Result<(), String> {
    let check = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| error.to_string())?;
    let result: String = check
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .map_err(|error| error.to_string())?;
    if result != "ok" {
        return Err(format!(
            "Database snapshot failed integrity check: {result}"
        ));
    }
    Ok(())
}
