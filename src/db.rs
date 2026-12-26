use parking_lot::Mutex;
use rusqlite::{params, Connection};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::model::{FileEntry, SortKey};

#[derive(Clone)]
pub struct Db {
    path: PathBuf,
    conn: Arc<Mutex<Connection>>,
}

impl Db {
    pub fn init_default() -> Self {
        let data_dir = crate::utils::data_dir();
        // A directory we have to create is one Time Machine has never seen, so
        // this is the moment to mark it excluded — before any bulk data lands in
        // it. Existing users hit this on the upgrade that moves the index.
        let fresh_dir = !data_dir.exists();
        let _ = fs::create_dir_all(&data_dir);
        Self::migrate_out_of_caches(&data_dir);
        if fresh_dir {
            Self::exclude_from_backup(&data_dir);
        }
        let db_path = data_dir.join("index.db");

        let mut conn = Connection::open(&db_path).unwrap();
        Self::apply_pragmas(&conn);
        Self::ensure_schema(&mut conn);

        Self {
            path: db_path,
            conn: Arc::new(Mutex::new(conn)),
        }
    }

    /// Move the index out of `~/Library/Caches/MacHunt`, where it lived up to
    /// 0.6.7.
    ///
    /// The index is persistent data with a real rebuild cost — a full filesystem
    /// scan — so it does not belong in a directory macOS may purge whenever it
    /// wants space back. Moving the files preserves an existing index instead of
    /// throwing away hundreds of megabytes of work.
    ///
    /// The SQLite sidecars have to travel with the database: a `-wal` left
    /// behind strands committed transactions that were never checkpointed into
    /// the main file, and `-shm` is the shared-memory index that `-wal` needs.
    fn migrate_out_of_caches(data_dir: &Path) {
        let legacy_dir = crate::utils::cache_dir();
        let legacy_db = legacy_dir.join("index.db");
        // An index already in place wins — never overwrite it with an older one.
        if data_dir.join("index.db").exists() || !legacy_db.exists() {
            return;
        }

        // Sidecars first, database last: if this is interrupted, a database that
        // has not arrived yet is an empty index that the next scan refills,
        // whereas a database that arrived without its WAL would be missing
        // committed transactions.
        for suffix in ["-wal", "-shm", ""] {
            let from = legacy_dir.join(format!("index.db{suffix}"));
            if !from.exists() {
                continue;
            }
            let to = data_dir.join(format!("index.db{suffix}"));
            match fs::rename(&from, &to) {
                Ok(()) => println!("Moved index to {}", to.display()),
                // A partial move stays usable: the schema is recreated and any
                // missing rows come back on the next scan, so keep going rather
                // than abort the migration over one sidecar.
                Err(err) => eprintln!("Failed to move {}: {}", from.display(), err),
            }
        }
        // `index.db.new` is the rebuild scratch file. A leftover one is an
        // unfinished database, so it is deliberately not carried across.
    }

    /// Keep the index out of Time Machine.
    ///
    /// `~/Library/Caches` is on macOS's default backup-exclusion list, so the
    /// index was never backed up there. `Application Support` is included by
    /// default, and a 750 MB file that is rewritten continuously would put a
    /// large payload in every backup. `tmutil` is Apple's own tool for this, so
    /// the marker stays correct instead of hardcoding the xattr payload.
    fn exclude_from_backup(dir: &Path) {
        match std::process::Command::new("/usr/bin/tmutil")
            .arg("addexclusion")
            .arg(dir)
            .status()
        {
            Ok(status) if status.success() => {}
            Ok(status) => eprintln!(
                "tmutil addexclusion {} exited with {}",
                dir.display(),
                status
            ),
            Err(err) => eprintln!("Could not exclude {} from backups: {}", dir.display(), err),
        }
    }

    fn apply_pragmas(conn: &Connection) {
        conn.execute_batch(
            "
            PRAGMA journal_mode=WAL;
            PRAGMA synchronous=NORMAL;
            PRAGMA cache_size=-8192;
            PRAGMA temp_store=MEMORY;
            -- Memory mapping is off on purpose. This application replaces and
            -- unlinks its own database files at run time (begin_rebuild swaps in
            -- a temp database, finish_rebuild renames over the live one), and a
            -- page still mapped from a file that was swapped underneath faults
            -- with SIGBUS. SQLite's own cache, sized below, serves the same
            -- purpose without that failure mode.
            PRAGMA mmap_size=0;
            PRAGMA foreign_keys=ON;
        ",
        )
        .unwrap();
    }

    fn ensure_schema(conn: &mut Connection) {
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS meta (
                key   TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
        ",
        )
        .unwrap();

        if !Self::table_exists(conn, "files") {
            Self::create_v2_tables(conn);
            Self::save_schema_version(conn, 2);
        } else if Self::files_has_column(conn, "path") {
            Self::migrate_v1_to_v2(conn);
        } else {
            Self::create_v2_tables(conn);
            Self::save_schema_version(conn, 2);
        }
        Self::ensure_name_lower_column(conn);
        Self::ensure_is_dir_column(conn);
        Self::ensure_metadata_columns(conn);

        // v1 leftover index; no longer used.
        let _ = conn.execute("DROP INDEX IF EXISTS idx_name", []);
        Self::ensure_fts5(conn);
    }

    fn table_exists(conn: &Connection, table_name: &str) -> bool {
        conn.query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
            params![table_name],
            |_| Ok(()),
        )
        .is_ok()
    }

    fn files_has_column(conn: &Connection, column_name: &str) -> bool {
        let mut stmt = conn.prepare("PRAGMA table_info(files)").unwrap();
        let names = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .flatten()
            .collect::<Vec<_>>();
        names.into_iter().any(|name| name == column_name)
    }

    fn create_v2_tables(conn: &Connection) {
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS dirs (
                id   INTEGER PRIMARY KEY,
                path TEXT NOT NULL UNIQUE
            );

            CREATE TABLE IF NOT EXISTS files (
                id     INTEGER PRIMARY KEY,
                name   TEXT NOT NULL,
                name_lower TEXT NOT NULL,
                dir_id INTEGER NOT NULL REFERENCES dirs(id) ON DELETE CASCADE,
                is_dir INTEGER NOT NULL DEFAULT 0,
                size   INTEGER DEFAULT NULL,
                mtime_ms INTEGER DEFAULT NULL,
                UNIQUE(dir_id, name)
            );
        ",

        )
        .unwrap();
    }

    fn ensure_name_lower_column(conn: &Connection) {
        let mut needs_backfill = false;
        if !Self::files_has_column(conn, "name_lower") {
            let _ = conn.execute("ALTER TABLE files ADD COLUMN name_lower TEXT", []);
            needs_backfill = true;
        }

        let backfill_done = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'name_lower_backfill_done'",
                [],
                |row| row.get::<_, String>(0),
            )
            .map(|v| v == "1")
            .unwrap_or(false);

        if needs_backfill || !backfill_done {
            let _ = conn.execute(
                "UPDATE files SET name_lower = LOWER(name) WHERE name_lower IS NULL OR name_lower = ''",
                [],
            );
            let _ = conn.execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES ('name_lower_backfill_done', '1')",
                [],
            );
        }
    }

    fn ensure_is_dir_column(conn: &Connection) {
        if Self::files_has_column(conn, "is_dir") {
            return;
        }
        let _ = conn.execute("ALTER TABLE files ADD COLUMN is_dir INTEGER NOT NULL DEFAULT 0", []);
        // Try to backfill is_dir from the filesystem for existing entries.
        // Entries whose path no longer exist remain as 0 (file).
        let mut stmt = conn
            .prepare(
                "SELECT f.id, d.path, f.name FROM files f
                 JOIN dirs d ON d.id = f.dir_id",
            )
            .unwrap();
        let rows: Vec<(i64, String, String)> = stmt
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();
        for (id, dir_path, name) in rows {
            let full = if dir_path == "/" {
                format!("/{}", name)
            } else {
                format!("{}/{}", dir_path, name)
            };
            let is_dir = std::path::Path::new(&full).is_dir() as i32;
            if is_dir != 0 {
                let _ = conn.execute("UPDATE files SET is_dir = 1 WHERE id = ?1", params![id]);
            }
        }
    }

    fn ensure_metadata_columns(conn: &Connection) {
        if !Self::files_has_column(conn, "size") {
            let _ = conn.execute("ALTER TABLE files ADD COLUMN size INTEGER DEFAULT NULL", []);
        }
        if !Self::files_has_column(conn, "mtime_ms") {
            let _ = conn.execute("ALTER TABLE files ADD COLUMN mtime_ms INTEGER DEFAULT NULL", []);
        }
    }

    fn save_schema_version(conn: &Connection, version: i64) {
        let _ = conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('schema_version', ?1)",
            params![version.to_string()],
        );
    }

    fn parent_key(path: &Path) -> String {
        path.parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default()
    }

    fn parent_key_from_str(path: &str) -> String {
        Path::new(path)
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default()
    }

    fn derive_name(path: &Path, fallback: &str) -> String {
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(fallback)
            .to_string()
    }

    fn migrate_v1_to_v2(conn: &mut Connection) {
        println!("Migrating index database schema to v2 (dirs/files)...");

        let tx = conn.transaction().unwrap();
        tx.execute_batch(
            "
            DROP TABLE IF EXISTS files_v2;
            DROP TABLE IF EXISTS dirs;

            CREATE TABLE dirs (
                id   INTEGER PRIMARY KEY,
                path TEXT NOT NULL UNIQUE
            );

            CREATE TABLE files_v2 (
                id     INTEGER PRIMARY KEY,
                name   TEXT NOT NULL,
                name_lower TEXT NOT NULL,
                dir_id INTEGER NOT NULL REFERENCES dirs(id) ON DELETE CASCADE,
                is_dir INTEGER NOT NULL DEFAULT 0,
                UNIQUE(dir_id, name)
            );
        ",
        )
        .unwrap();

        let mut select_stmt = tx.prepare("SELECT path FROM files").unwrap();
        let mut rows = select_stmt.query([]).unwrap();

        let mut insert_dir_stmt = tx
            .prepare_cached("INSERT OR IGNORE INTO dirs (path) VALUES (?1)")
            .unwrap();
        let mut select_dir_stmt = tx
            .prepare_cached("SELECT id FROM dirs WHERE path = ?1")
            .unwrap();
        let mut insert_file_stmt = tx
            .prepare_cached(
                "INSERT OR IGNORE INTO files_v2 (name, name_lower, dir_id, is_dir) VALUES (?1, ?2, ?3, ?4)",
            )
            .unwrap();

        let mut dir_cache: HashMap<String, i64> = HashMap::new();
        let mut migrated = 0usize;

        while let Some(row) = rows.next().unwrap() {
            let path_str: String = match row.get(0) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if path_str.is_empty() {
                continue;
            }

            let path = Path::new(&path_str);
            let name = match path.file_name().and_then(|n| n.to_str()) {
                Some(v) => v,
                None => continue,
            };
            let name_lower = name.to_lowercase();
            let dir_path = Self::parent_key_from_str(&path_str);

            let dir_id = if let Some(id) = dir_cache.get(&dir_path) {
                *id
            } else {
                let _ = insert_dir_stmt.execute(params![dir_path.as_str()]);
                let id: i64 =
                    match select_dir_stmt.query_row(params![dir_path.as_str()], |r| r.get(0)) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                dir_cache.insert(dir_path.clone(), id);
                id
            };

            let is_dir = path.is_dir() as i32;
            let _ = insert_file_stmt.execute(params![name, name_lower, dir_id, is_dir]);
            migrated += 1;

            if migrated.is_multiple_of(500_000) {
                println!("Migrated {} rows...", migrated);
            }
        }

        drop(rows);
        drop(select_stmt);
        drop(insert_file_stmt);
        drop(select_dir_stmt);
        drop(insert_dir_stmt);

        tx.execute("DROP TABLE files", []).unwrap();
        tx.execute("ALTER TABLE files_v2 RENAME TO files", [])
            .unwrap();
        let _ = tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('schema_version', '2')",
            [],
        );
        tx.commit().unwrap();

        println!(
            "Schema migration to v2 finished, migrated {} rows",
            migrated
        );
    }

    pub fn path(&self) -> &PathBuf {
        &self.path
    }

    pub fn clear_files(&self) {
        let conn = self.conn.lock();
        let _ = conn.execute_batch(
            "DELETE FROM files_fts; DELETE FROM files; DELETE FROM dirs;",
        );
    }

    /// The path of a SQLite sidecar next to `path` (`-wal`, `-shm`).
    ///
    /// These must be appended, not produced with `Path::with_extension`: that
    /// replaces the last extension, so `index.db` with `"db-wal"` would name the
    /// *main* database's WAL instead of a sibling, and `index.db.new` with
    /// `"db-wal"` would produce the nonexistent `index.db.db-wal`.
    fn sidecar(path: &Path, suffix: &str) -> PathBuf {
        let mut raw = path.as_os_str().to_os_string();
        raw.push(suffix);
        PathBuf::from(raw)
    }

    /// Replace the current connection with a fresh temp database
    /// (at index.db.new). All subsequent inserts go to the temp DB.
    pub fn begin_rebuild(&self) {
        let temp_path = self.path.with_extension("db.new");
        let _ = fs::remove_file(&temp_path);
        let _ = fs::remove_file(Self::sidecar(&temp_path, "-wal"));
        let _ = fs::remove_file(Self::sidecar(&temp_path, "-shm"));

        let mut temp_conn = Connection::open(&temp_path).unwrap();
        Self::apply_pragmas(&temp_conn);
        Self::ensure_schema(&mut temp_conn);

        let mut guard = self.conn.lock();
        // Swap: old connection dropped → old DB fd closed.
        let _old = std::mem::replace(&mut *guard, temp_conn);
    }

    /// Atomically promote the temp database to the main one.
    pub fn finish_rebuild(&self) -> Result<(), String> {
        let temp_path = self.path.with_extension("db.new");

        // The connection lock is held for the whole swap on purpose. Releasing it
        // in the middle (as this used to) opens a window in which another thread
        // — the FSEvents watcher, typically — grabs the lock and writes into a
        // throwaway in-memory database. Those writes report success, are never
        // retried, and FSEvents will not deliver the event again, so the file
        // silently never reaches the index. Blocking for the few milliseconds the
        // rename takes is strictly better than losing data.
        let mut guard = self.conn.lock();

        guard
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .map_err(|e| e.to_string())?;

        // Move the temp connection out so its file handle is closed before the
        // rename. The placeholder is only ever observed by this thread, because
        // the lock is still held here.
        let temp_conn = std::mem::replace(&mut *guard, Connection::open_in_memory().unwrap());
        drop(temp_conn);

        // The temp database's own sidecars, removed before the swap. The main
        // database's `-wal`/`-shm` are left alone: they are not ours to delete,
        // and the old connection was already checkpointed and closed under this
        // guard.
        let _ = fs::remove_file(Self::sidecar(&temp_path, "-wal"));
        let _ = fs::remove_file(Self::sidecar(&temp_path, "-shm"));

        // Atomic swap on APFS (same volume).
        let rename_result = if temp_path.exists() {
            fs::rename(&temp_path, &self.path)
        } else {
            Ok(())
        };

        // Reopen under the same guard: either the promoted temp DB, or the
        // untouched old one if the rename failed. Never leave the placeholder in
        // place — that would send every later write to a database nobody reads.
        let new_conn = Connection::open(&self.path).map_err(|e| e.to_string())?;
        Self::apply_pragmas(&new_conn);
        *guard = new_conn;

        rename_result.map_err(|e| e.to_string())
    }

    /// Update the stored size/mtime of an already indexed path.
    ///
    /// Returns whether a row was updated. A path that is not indexed is left
    /// alone on purpose: metadata-only notifications can be frequent (Spotlight,
    /// backups and sync clients touch xattrs), and they must not grow the index.
    pub fn refresh_metadata(
        &self,
        path: &Path,
        size_bytes: Option<u64>,
        modified_ms: Option<u64>,
    ) -> bool {
        let conn = self.conn.lock();
        let dir_path = Self::parent_key(path);
        let file_name = match path.file_name().and_then(|n| n.to_str()) {
            Some(name) => name,
            None => return false,
        };
        let size = size_bytes.map(|s| s as i64).unwrap_or(-1i64);
        let mtime = modified_ms.map(|m| m as i64).unwrap_or(-1i64);

        conn.execute(
            "UPDATE files SET size = ?1, mtime_ms = ?2
             WHERE name = ?3
               AND dir_id = (SELECT id FROM dirs WHERE path = ?4)",
            params![size, mtime, file_name, dir_path.as_str()],
        )
        .map(|changed| changed > 0)
        .unwrap_or(false)
    }

    /// Insert a single entry, or refresh it when the path is already indexed.
    ///
    /// `size_bytes` / `modified_ms` are `None` when they are not meaningful (a
    /// directory, or a path that vanished); they are then stored as `-1`, which
    /// is the same sentinel `insert_batch` uses for the build path — otherwise a
    /// size filter would treat build-indexed and watcher-indexed entries
    /// differently.
    pub fn insert(
        &self,
        fallback_name: &str,
        path: &Path,
        is_dir: bool,
        size_bytes: Option<u64>,
        modified_ms: Option<u64>,
    ) -> Option<i64> {
        let conn = self.conn.lock();
        let dir_path = Self::parent_key(path);
        let stored_name = Self::derive_name(path, fallback_name);
        let stored_name_lower = if fallback_name.is_empty() {
            stored_name.to_lowercase()
        } else {
            fallback_name.to_string()
        };
        if stored_name.is_empty() {
            return None;
        }

        let size = size_bytes.map(|s| s as i64).unwrap_or(-1i64);
        let mtime = modified_ms.map(|m| m as i64).unwrap_or(-1i64);

        let _ = conn.execute(
            "INSERT OR IGNORE INTO dirs (path) VALUES (?1)",
            params![dir_path.as_str()],
        );

        let dir_id: Option<i64> = conn
            .query_row(
                "SELECT id FROM dirs WHERE path = ?1",
                params![dir_path.as_str()],
                |row| row.get(0),
            )
            .ok();

        if let Some(dir_id) = dir_id {
            let changed = conn
                .execute(
                    "INSERT OR IGNORE INTO files (name, name_lower, dir_id, is_dir, size, mtime_ms) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        stored_name,
                        stored_name_lower,
                        dir_id,
                        is_dir as i32,
                        size,
                        mtime
                    ],
                )
                .unwrap_or(0);
            if changed > 0 {
                return Some(conn.last_insert_rowid());
            }
            // Already indexed: this is a modification, so refresh the metadata
            // before reporting the existing rowid for FTS sync. Without this a
            // file edited after indexing would keep a stale size/mtime forever,
            // and size/time filters and sorting would be wrong for it.
            let _ = conn.execute(
                "UPDATE files SET size = ?1, mtime_ms = ?2, is_dir = ?3 \
                 WHERE name = ?4 AND dir_id = ?5",
                params![size, mtime, is_dir as i32, stored_name.as_str(), dir_id],
            );
            return conn
                .query_row(
                    "SELECT id FROM files WHERE name = ?1 AND dir_id = ?2",
                    params![stored_name.as_str(), dir_id],
                    |row| row.get(0),
                )
                .ok();
        }
        None
    }

    pub fn delete(&self, path: &Path) {
        let conn = self.conn.lock();
        let dir_path = Self::parent_key(path);
        let file_name = match path.file_name().and_then(|n| n.to_str()) {
            Some(v) => v,
            None => return,
        };

        // Get the file id for FTS cleanup.
        let file_id: Option<i64> = conn
            .query_row(
                "SELECT f.id FROM files f
                 JOIN dirs d ON d.id = f.dir_id
                 WHERE f.name = ?1 AND d.path = ?2",
                params![file_name, dir_path.as_str()],
                |row| row.get(0),
            )
            .ok();

        let _ = conn.execute(
            "DELETE FROM files
             WHERE name = ?1
               AND dir_id = (SELECT id FROM dirs WHERE path = ?2)",
            params![file_name, dir_path.as_str()],
        );

        // Remove from FTS index.
        if let Some(id) = file_id {
            let _ = conn.execute(
                "INSERT INTO files_fts(files_fts, rowid, name_lower) VALUES('delete', ?1, '')",
                params![id],
            );
        }

        let _ = conn.execute(
            "DELETE FROM dirs
             WHERE path = ?1
               AND NOT EXISTS (SELECT 1 FROM files WHERE files.dir_id = dirs.id LIMIT 1)",
            params![dir_path.as_str()],
        );
    }

    /// Delete all file and directory entries whose path matches any of the
    /// given regex patterns. Used after the user updates exclude rules so that
    /// newly-excluded files are removed from the index immediately without
    /// requiring a full rebuild.
    pub fn delete_excluded_by_patterns(&self, regex_dirs: &[regex::Regex]) {
        if regex_dirs.is_empty() {
            return;
        }
        let conn = self.conn.lock();

        // Collect affected directory IDs
        let mut affected_dir_ids: Vec<i64> = Vec::new();

        // Query all paths from dirs table (small enough to iterate in memory)
        if let Ok(mut stmt) =
            conn.prepare("SELECT id, path FROM dirs")
        {
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            });
            if let Ok(iter) = rows {
                for row in iter.flatten() {
                    let (dir_id, dir_path) = row;
                    let mut match_path = dir_path.clone();
                    match_path.push('/');
                    if regex_dirs.iter().any(|re| re.is_match(&match_path)) {
                        affected_dir_ids.push(dir_id);
                    }
                }
            }
        }

        if !affected_dir_ids.is_empty() {
            // Remove files in excluded dirs from FTS
            for chunk in affected_dir_ids.chunks(500) {
                let placeholders: Vec<String> =
                    chunk.iter().enumerate().map(|(i, _)| format!("?{}", i + 1)).collect();
                let sql = format!(
                    "INSERT INTO files_fts(files_fts, rowid, name_lower) \
                     SELECT 'delete', f.id, '' FROM files f \
                     WHERE f.dir_id IN ({})",
                    placeholders.join(",")
                );
                let mut stmt = conn.prepare(&sql).ok();
                if let Some(ref mut s) = stmt {
                    let params: Vec<&dyn rusqlite::types::ToSql> =
                        chunk.iter().map(|id| id as &dyn rusqlite::types::ToSql).collect();
                    let _ = s.execute(params.as_slice());
                }
            }

            // Delete files in excluded dirs
            for chunk in affected_dir_ids.chunks(500) {
                let placeholders: Vec<String> =
                    chunk.iter().enumerate().map(|(i, _)| format!("?{}", i + 1)).collect();
                let sql = format!(
                    "DELETE FROM files WHERE dir_id IN ({})",
                    placeholders.join(",")
                );
                let mut stmt = conn.prepare(&sql).ok();
                if let Some(ref mut s) = stmt {
                    let params: Vec<&dyn rusqlite::types::ToSql> =
                        chunk.iter().map(|id| id as &dyn rusqlite::types::ToSql).collect();
                    let _ = s.execute(params.as_slice());
                }
            }

            // Delete excluded dirs
            for chunk in affected_dir_ids.chunks(500) {
                let placeholders: Vec<String> =
                    chunk.iter().enumerate().map(|(i, _)| format!("?{}", i + 1)).collect();
                let sql = format!(
                    "DELETE FROM dirs WHERE id IN ({})",
                    placeholders.join(",")
                );
                let mut stmt = conn.prepare(&sql).ok();
                if let Some(ref mut s) = stmt {
                    let params: Vec<&dyn rusqlite::types::ToSql> =
                        chunk.iter().map(|id| id as &dyn rusqlite::types::ToSql).collect();
                    let _ = s.execute(params.as_slice());
                }
            }
        }
    }

    pub fn delete_under_root(&self, root: &Path) {
        let conn = self.conn.lock();
        if root == Path::new("/") {
            let _ = conn.execute_batch(
                "DELETE FROM files_fts; DELETE FROM files; DELETE FROM dirs;",
            );
            return;
        }

        let root_text = root.to_string_lossy().trim_end_matches('/').to_string();
        if root_text.is_empty() {
            return;
        }
        let prefix = format!("{}/%", root_text);

        // Delete FTS entries for affected files.
        let _ = conn.execute(
            "INSERT INTO files_fts(files_fts, rowid, name_lower)
             SELECT 'delete', f.id, ''
             FROM files f
             JOIN dirs d ON d.id = f.dir_id
             WHERE d.path = ?1 OR d.path LIKE ?2",
            params![root_text, prefix],
        );

        let _ = conn.execute(
            "DELETE FROM files WHERE dir_id IN (
                SELECT id FROM dirs WHERE path = ?1 OR path LIKE ?2
            )",
            params![root_text, prefix],
        );

        let _ = conn.execute(
            "DELETE FROM dirs WHERE path = ?1 OR path LIKE ?2",
            params![root_text, prefix],
        );
    }

    pub fn insert_batch(&self, entries: &[crate::builder::BatchEntry]) {
        if entries.is_empty() {
            return;
        }

        let mut conn = self.conn.lock();
        let _ = conn.execute_batch("PRAGMA synchronous=OFF;");
        let tx = conn.transaction().unwrap();

        {
            let mut insert_dir_stmt = tx
                .prepare_cached("INSERT OR IGNORE INTO dirs (path) VALUES (?1)")
                .unwrap();
            let mut select_dir_stmt = tx
                .prepare_cached("SELECT id FROM dirs WHERE path = ?1")
                .unwrap();
            let mut insert_file_stmt = tx
                .prepare_cached(
                    "INSERT OR IGNORE INTO files (name, name_lower, dir_id, is_dir, size, mtime_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )
                .unwrap();

            let mut dir_cache: HashMap<String, i64> = HashMap::new();

            for (fallback_name, path, is_dir, size_bytes, modified_ms) in entries {
                let stored_name = Self::derive_name(path, fallback_name);
                let stored_name_lower = if fallback_name.is_empty() {
                    stored_name.to_lowercase()
                } else {
                    fallback_name.clone()
                };
                if stored_name.is_empty() {
                    continue;
                }

                let dir_path = Self::parent_key(path.as_path());
                let dir_id = if let Some(id) = dir_cache.get(&dir_path) {
                    *id
                } else {
                    let _ = insert_dir_stmt.execute(params![dir_path.as_str()]);
                    let id: i64 =
                        match select_dir_stmt.query_row(params![dir_path.as_str()], |r| r.get(0)) {
                            Ok(v) => v,
                            Err(_) => continue,
                        };
                    dir_cache.insert(dir_path.clone(), id);
                    id
                };

                let _ = insert_file_stmt.execute(params![
                    stored_name,
                    stored_name_lower,
                    dir_id,
                    *is_dir as i32,
                    size_bytes.map(|s| s as i64).unwrap_or(-1i64),
                    modified_ms.map(|m| m as i64).unwrap_or(-1i64),
                ]);
            }
        }

        tx.commit().unwrap();
        let _ = conn.execute_batch("PRAGMA synchronous=NORMAL;");
    }

    pub fn count_files(&self) -> usize {
        let conn = self.conn.lock();
        conn.query_row("SELECT COUNT(*) FROM files", [], |row| row.get::<_, i64>(0))
            .unwrap_or(0) as usize
    }

    pub fn has_any_files(&self) -> bool {
        let conn = self.conn.lock();
        conn.query_row("SELECT EXISTS(SELECT 1 FROM files LIMIT 1)", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap_or(0)
            != 0
    }

    pub fn list_all_paths(&self) -> Vec<(i64, String)> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT f.id,
                    CASE
                        WHEN d.path = '' THEN f.name
                        WHEN d.path = '/' THEN '/' || f.name
                        ELSE d.path || '/' || f.name
                    END AS full_path
                 FROM files f
                 JOIN dirs d ON d.id = f.dir_id",
            )
            .unwrap();
        let rows = stmt
            .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)))
            .unwrap();
        rows.filter_map(|r| r.ok()).collect()
    }

    pub fn list_paths_after_id(&self, last_id: u64, limit: usize) -> Vec<(i64, String)> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT f.id,
                    CASE
                        WHEN d.path = '' THEN f.name
                        WHEN d.path = '/' THEN '/' || f.name
                        ELSE d.path || '/' || f.name
                    END AS full_path
                 FROM files f
                 JOIN dirs d ON d.id = f.dir_id
                 WHERE f.id > ?1
                 ORDER BY f.id ASC
                 LIMIT ?2",
            )
            .unwrap();
        let rows = stmt
            .query_map(params![last_id as i64, limit as i64], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .unwrap();
        rows.filter_map(|r| r.ok()).collect()
    }

    pub fn save_last_event_id(&self, event_id: u64) {
        let conn = self.conn.lock();
        let _ = conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('last_event_id', ?1)",
            params![event_id.to_string()],
        );
    }

    pub fn load_last_event_id(&self) -> Option<u64> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT value FROM meta WHERE key = 'last_event_id'",
            [],
            |row| row.get::<_, String>(0),
        )
        .ok()
        .and_then(|s| s.parse().ok())
    }

    pub fn save_include_dirs(&self, include_dirs: bool) {
        let conn = self.conn.lock();
        let value = if include_dirs { "1" } else { "0" };
        let _ = conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('include_dirs', ?1)",
            params![value],
        );
    }

    pub fn load_include_dirs(&self) -> Option<bool> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT value FROM meta WHERE key = 'include_dirs'",
            [],
            |row| row.get::<_, String>(0),
        )
        .ok()
        .map(|v| v == "1")
    }

    pub fn save_exclude_exact_dirs(&self, dirs: &[String]) {
        let conn = self.conn.lock();
        let value = serde_json::to_string(dirs).unwrap_or_else(|_| "[]".to_string());
        let _ = conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('exclude_exact_dirs', ?1)",
            params![value],
        );
    }

    pub fn load_exclude_exact_dirs(&self) -> Vec<String> {
        let conn = self.conn.lock();
        let raw = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'exclude_exact_dirs'",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap_or_else(|_| "[]".to_string());
        serde_json::from_str::<Vec<String>>(&raw).unwrap_or_default()
    }

    pub fn save_exclude_pattern_dirs(&self, dirs: &[String]) {
        let conn = self.conn.lock();
        let value = serde_json::to_string(dirs).unwrap_or_else(|_| "[]".to_string());
        let _ = conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('exclude_pattern_dirs', ?1)",
            params![value],
        );
    }

    pub fn save_watch_roots(&self, roots: &[String]) {
        let conn = self.conn.lock();
        let value = serde_json::to_string(roots).unwrap_or_else(|_| "[]".to_string());
        let _ = conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('watch_roots', ?1)",
            params![value],
        );
    }

    pub fn load_watch_roots(&self) -> Vec<String> {
        let conn = self.conn.lock();
        let raw = conn
            .query_row("SELECT value FROM meta WHERE key = 'watch_roots'", [], |row| {
                row.get::<_, String>(0)
            })
            .unwrap_or_else(|_| "[]".to_string());
        serde_json::from_str::<Vec<String>>(&raw).unwrap_or_default()
    }

    pub fn load_exclude_pattern_dirs(&self) -> Vec<String> {
        let conn = self.conn.lock();
        let raw = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'exclude_pattern_dirs'",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap_or_else(|_| "[]".to_string());
        serde_json::from_str::<Vec<String>>(&raw).unwrap_or_default()
    }

    pub fn checkpoint_truncate(&self) {
        let conn = self.conn.lock();
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }

    /// VACUUM rewrites the entire file while holding the write lock, so it only
    /// pays off once enough pages are actually free. Below any of these bounds
    /// the reclaimable space is not worth stalling readers for.
    const VACUUM_MIN_FILE_BYTES: u64 = 32 * 1024 * 1024;
    const VACUUM_MIN_FREE_PAGES: u64 = 2_000;
    const VACUUM_MIN_FREE_RATIO: f64 = 0.15;

    /// Reclaim free pages if the database has grown well past what it holds.
    ///
    /// Deleting rows only moves their pages onto the freelist: SQLite reuses that
    /// space for later inserts, but the file itself never shrinks, so a database
    /// that has had a lot removed stays at its high-water mark. `VACUUM` rewrites
    /// it down to size, and that needs the write lock for the whole rewrite —
    /// which is why it is gated on how much would actually be reclaimed.
    ///
    /// Returns whether it ran.
    pub fn maybe_vacuum(&self) -> bool {
        self.vacuum_if_worthwhile(
            Self::VACUUM_MIN_FILE_BYTES,
            Self::VACUUM_MIN_FREE_PAGES,
            Self::VACUUM_MIN_FREE_RATIO,
        )
    }

    /// `maybe_vacuum` with the thresholds spelled out, so the reclaim path can be
    /// exercised without first building a 32 MiB database.
    pub(crate) fn vacuum_if_worthwhile(
        &self,
        min_file_bytes: u64,
        min_free_pages: u64,
        min_free_ratio: f64,
    ) -> bool {
        let file_size = fs::metadata(&self.path).map(|meta| meta.len()).unwrap_or(0);
        if file_size < min_file_bytes {
            return false;
        }

        let (page_count, freelist_count, page_size) = {
            let conn = self.conn.lock();
            let page_count = conn
                .query_row("PRAGMA page_count", [], |row| row.get::<_, i64>(0))
                .unwrap_or(0)
                .max(0) as u64;
            let freelist_count = conn
                .query_row("PRAGMA freelist_count", [], |row| row.get::<_, i64>(0))
                .unwrap_or(0)
                .max(0) as u64;
            let page_size = conn
                .query_row("PRAGMA page_size", [], |row| row.get::<_, i64>(0))
                .unwrap_or(0)
                .max(0) as u64;
            (page_count, freelist_count, page_size)
        };

        if page_count == 0 || freelist_count < min_free_pages || page_size == 0 {
            return false;
        }

        let free_ratio = freelist_count as f64 / page_count as f64;
        if free_ratio < min_free_ratio {
            return false;
        }

        self.vacuum();
        true
    }

    pub fn vacuum(&self) {
        let conn = self.conn.lock();
        let _ = conn.execute_batch("VACUUM;");
        // The rewrite lands in the WAL, so the file only actually shrinks once
        // the WAL is checkpointed back into it.
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }

    // ── FTS5 trigram search ──

    /// Create the FTS5 trigram virtual table (idempotent).
    fn ensure_fts5(conn: &Connection) {
        let _ = conn.execute_batch(
            "CREATE VIRTUAL TABLE IF NOT EXISTS files_fts USING fts5(
                name_lower,
                content='',
                tokenize='trigram'
            );",
        );
    }

    /// Insert a single entry into the FTS index. rowid must match files.id.
    pub fn insert_fts(&self, rowid: i64, name_lower: &str) {
        let conn = self.conn.lock();
        let _ = conn.execute(
            "INSERT INTO files_fts(rowid, name_lower) VALUES (?1, ?2)",
            params![rowid, name_lower],
        );
    }

    /// Delete a single entry from the FTS index by rowid.
    pub fn delete_fts(&self, rowid: i64) {
        let conn = self.conn.lock();
        let _ = conn.execute(
            "INSERT INTO files_fts(files_fts, rowid, name_lower) VALUES('delete', ?1, '')",
            params![rowid],
        );
    }

    /// Rebuild FTS index from the files table (used after full rebuild).
    pub fn rebuild_fts(&self) {
        let conn = self.conn.lock();
        let _ = conn.execute_batch("DELETE FROM files_fts;");
        let _ = conn.execute_batch(
            "INSERT INTO files_fts(rowid, name_lower) SELECT id, name_lower FROM files;",
        );
    }

    /// Incrementally sync FTS: insert into files_fts for any files not yet indexed.
    /// Uses LEFT JOIN instead of NOT IN for O(n) complexity on large tables.
    pub fn sync_fts(&self) {
        let conn = self.conn.lock();
        let _ = conn.execute_batch(
            "INSERT OR IGNORE INTO files_fts(rowid, name_lower)
             SELECT f.id, f.name_lower
             FROM files f LEFT JOIN files_fts ft ON f.id = ft.rowid
             WHERE ft.rowid IS NULL;",
        );
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }

    /// Sync FTS in batches to avoid long-lived locks on huge tables.
    pub fn sync_fts_batched(&self, batch_size: usize) -> usize {
        let conn = self.conn.lock();
        let batch = batch_size as i64;
        let mut total = 0usize;
        loop {
            let n = conn
                .execute(
                    "INSERT OR IGNORE INTO files_fts(rowid, name_lower)
                     SELECT f.id, f.name_lower
                     FROM files f LEFT JOIN files_fts ft ON f.id = ft.rowid
                     WHERE ft.rowid IS NULL
                     LIMIT ?",
                    rusqlite::params![batch],
                )
                .unwrap_or(0);
            total += n;
            if n == 0 {
                break;
            }
        }
        total
    }

    fn map_row(row: &rusqlite::Row) -> rusqlite::Result<FileEntry> {
        let size: Option<i64> = row.get(2).ok();
        let mtime: Option<i64> = row.get(3).ok();
        let is_dir_int: i32 = row.get(4).unwrap_or(0);
        Ok(FileEntry {
            dir_path: row.get(0)?,
            file_name: row.get(1)?,
            is_dir: is_dir_int != 0,
            size_bytes: size.and_then(|s| if s >= 0 { Some(s as u64) } else { None }),
            modified_ms: mtime.and_then(|m| if m >= 0 { Some(m as u64) } else { None }),
        })
    }

    /// Execute a name/path query and collect results into a Vec,
    /// with or without a path-prefix parameter.
    fn exec_name_query<P1>(
        conn: &rusqlite::Connection,
        sql: &str,
        name_param: P1,
        path_param: &Option<String>,
        limit: i64,
    ) -> Vec<FileEntry>
    where
        P1: rusqlite::types::ToSql,
    {
        let mut stmt = match conn.prepare(sql) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        if let Some(ref pp) = path_param {
            stmt.query_map(params![name_param, pp, limit], Self::map_row as fn(&rusqlite::Row) -> _)
        } else {
            stmt.query_map(params![name_param, limit], Self::map_row as fn(&rusqlite::Row) -> _)
        }
        .unwrap()
        .filter_map(|r| r.ok())
        .collect()
    }

    /// Returns a SQL fragment to filter by size range.
    fn size_sql(min_bytes: Option<u64>, max_bytes: Option<u64>) -> String {
        match (min_bytes, max_bytes) {
            (Some(min), Some(max)) => format!(" AND COALESCE(f.size, 0) >= {} AND COALESCE(f.size, 0) <= {}", min as i64, max as i64),
            (Some(min), None) => format!(" AND COALESCE(f.size, 0) >= {}", min as i64),
            (None, Some(max)) => format!(" AND COALESCE(f.size, 0) <= {}", max as i64),
            (None, None) => String::new(),
        }
    }

    /// Returns a SQL fragment to filter by time range (mtime_ms).
    fn time_sql(min_ms: Option<u64>, max_ms: Option<u64>) -> String {
        match (min_ms, max_ms) {
            (Some(min), Some(max)) => format!(" AND COALESCE(f.mtime_ms, 0) >= {} AND COALESCE(f.mtime_ms, 0) <= {}", min as i64, max as i64),
            (Some(min), None) => format!(" AND COALESCE(f.mtime_ms, 0) >= {}", min as i64),
            (None, Some(max)) => format!(" AND COALESCE(f.mtime_ms, 0) <= {}", max as i64),
            (None, None) => String::new(),
        }
    }

    /// Returns (sql_clause, param_value) for path-prefix filtering, or empty if none.
    /// Returns a SQL fragment to filter by file/directory type.
    fn is_dir_sql(include_files: bool, include_dirs: bool) -> &'static str {
        match (include_files, include_dirs) {
            (true, true) => "",
            (true, false) => " AND f.is_dir = 0",
            (false, true) => " AND f.is_dir = 1",
            (false, false) => " AND 0",
        }
    }

    /// Escape GLOB special characters (*, ?, [, ]) by wrapping them in brackets.
    fn escape_glob(s: &str) -> String {
        let mut out = String::with_capacity(s.len() * 2);
        for ch in s.chars() {
            match ch {
                '*' => out.push_str("[*]"),
                '?' => out.push_str("[?]"),
                '[' => out.push_str("[[]"),
                ']' => out.push_str("[]]"),
                _ => out.push(ch),
            }
        }
        out
    }

    /// Escape LIKE special characters (% and _) with the default escape char \.
    fn escape_like(s: &str) -> String {
        let mut out = String::with_capacity(s.len() * 2);
        for ch in s.chars() {
            match ch {
                '%' => out.push_str("\\%"),
                '_' => out.push_str("\\_"),
                '\\' => out.push_str("\\\\"),
                _ => out.push(ch),
            }
        }
        out
    }

    fn path_prefix_clause(prefix: Option<&str>) -> (String, Option<String>) {
        match prefix {
            Some(p) if !p.is_empty() => {
                let escaped = p.replace('%', "\\%").replace('_', "\\_");
                (
                    " AND d.path LIKE ? ESCAPE '\\'".to_string(),
                    Some(format!("{}%", escaped)),
                )
            }
            _ => (String::new(), None),
        }
    }

    /// Build an extension filter clause for SQL.
    /// Returns SQL like ` AND (f.name_lower LIKE '%.pdf' OR f.name_lower LIKE '%.png')`.
    fn extension_sql(extensions: Option<&[String]>) -> String {
        match extensions {
            Some(exts) if !exts.is_empty() => {
                let conditions: Vec<String> = exts
                    .iter()
                    .map(|ext| format!("f.name_lower LIKE '%.{}'", ext.replace('\'', "''")))
                    .collect();
                format!(" AND ({})", conditions.join(" OR "))
            }
            _ => String::new(),
        }
    }

    /// Build an ORDER BY clause from sort key and direction.
    fn sort_clause(key: SortKey, ascending: bool) -> String {
        let dir = if ascending { "ASC" } else { "DESC" };
        match key {
            SortKey::Name => format!("ORDER BY f.name_lower {}, d.path {}", dir, dir),
            SortKey::Path => format!("ORDER BY d.path {}, f.name_lower {}", dir, dir),
            SortKey::Type => format!(
                "ORDER BY CASE WHEN INSTR(f.name_lower, '.') > 0 THEN SUBSTR(f.name_lower, INSTR(f.name_lower, '.') + 1) ELSE '' END {}, f.name_lower {}",
                dir, dir
            ),
            SortKey::Size => format!("ORDER BY COALESCE(f.size, 0) {}, f.name_lower ASC", dir),
            SortKey::Modified => format!("ORDER BY COALESCE(f.mtime_ms, 0) {}, f.name_lower ASC", dir),
        }
    }

    /// Search via FTS5 trigram. Returns FileEntry with metadata from DB.
    /// Falls back to LIKE/GLOB for short / non-alphanumeric queries.
    #[allow(clippy::too_many_arguments)]
    pub fn search_fts(
        &self,
        query: &str,
        case_sensitive: bool,
        path_prefix: Option<&str>,
        extensions: Option<&[String]>,
        sort_key: SortKey,
        sort_ascending: bool,
        limit: usize,
        include_files: bool,
        include_dirs: bool,
        size_min_bytes: Option<u64>,
        size_max_bytes: Option<u64>,
        time_min_ms: Option<u64>,
        time_max_ms: Option<u64>,
    ) -> Vec<FileEntry> {
        let conn = self.conn.lock();
        let q = query.trim();
        if q.is_empty() || limit == 0 {
            return Vec::new();
        }

        let (path_clause, path_param) = Self::path_prefix_clause(path_prefix);
        let ext_clause = Self::extension_sql(extensions);
        let sort = Self::sort_clause(sort_key, sort_ascending);
        let type_clause = Self::is_dir_sql(include_files, include_dirs);
        let size_clause = Self::size_sql(size_min_bytes, size_max_bytes);
        let time_clause = Self::time_sql(time_min_ms, time_max_ms);
        let lim = limit as i64;

        // Fall back to LIKE/GLOB when FTS5 trigram is unreliable:
        // - 3 or fewer characters (2 CJK chars = 0 trigrams; 3-char "png" may miss tokenized extensions)
        // - Non-ASCII (CJK, etc. — trigram tokenizer may not handle well)
        // - ASCII with special characters (dots, hyphens — tokenizer splits on these)
        if q.chars().count() <= 3 || !q.is_ascii() || !q.chars().all(|c| c.is_alphanumeric()) {
            if case_sensitive {
                let sql = format!(
                    "SELECT d.path, f.name, f.size, f.mtime_ms, f.is_dir FROM files f
                     JOIN dirs d ON d.id = f.dir_id
                     WHERE f.name GLOB ?{}{}{}{}{} {} LIMIT ?",
                    path_clause, ext_clause, type_clause, size_clause, time_clause, sort
                );
                let pattern = format!("*{}*", Self::escape_glob(q));
                return Self::exec_name_query(&conn, &sql, pattern, &path_param, lim);
            } else {
                let sql = format!(
                    "SELECT d.path, f.name, f.size, f.mtime_ms, f.is_dir FROM files f
                     JOIN dirs d ON d.id = f.dir_id
                     WHERE f.name_lower LIKE ? ESCAPE '\\'{}{}{}{}{} {} LIMIT ?",
                    path_clause, ext_clause, type_clause, size_clause, time_clause, sort
                );
                let pattern = format!("%{}%", Self::escape_like(&q.to_lowercase()));
                return Self::exec_name_query(&conn, &sql, pattern, &path_param, lim);
            }
        }

        // FTS5 trigram search.
        if case_sensitive {
            let sql = format!(
                "SELECT d.path, f.name, f.size, f.mtime_ms, f.is_dir FROM files_fts
                 JOIN files f ON f.id = files_fts.rowid
                 JOIN dirs d ON d.id = f.dir_id
                 WHERE files_fts MATCH ? AND f.name GLOB ?{}{}{}{}{} {} LIMIT ?",
                path_clause, ext_clause, type_clause, size_clause, time_clause, sort
            );
            let lowered = q.to_lowercase();
            let pattern = format!("*{}*", q);
            let mut stmt = match conn.prepare(&sql) {
                Ok(s) => s,
                Err(_) => return Vec::new(),
            };
            if let Some(ref pp) = path_param {
                stmt.query_map(params![lowered, pattern, pp, lim], Self::map_row as fn(&rusqlite::Row) -> _)
            } else {
                stmt.query_map(params![lowered, pattern, lim], Self::map_row as fn(&rusqlite::Row) -> _)
            }
            .unwrap()
            .filter_map(|r| r.ok())
            .collect()
        } else {
            let sql = format!(
                "SELECT d.path, f.name, f.size, f.mtime_ms, f.is_dir FROM files_fts
                 JOIN files f ON f.id = files_fts.rowid
                 JOIN dirs d ON d.id = f.dir_id
                 WHERE files_fts MATCH ?{}{}{}{}{} {} LIMIT ?",
                path_clause, ext_clause, type_clause, size_clause, time_clause, sort
            );
            let mut stmt = match conn.prepare(&sql) {
                Ok(s) => s,
                Err(_) => return Vec::new(),
            };
            if let Some(ref pp) = path_param {
                stmt.query_map(params![q, pp, lim], Self::map_row as fn(&rusqlite::Row) -> _)
            } else {
                stmt.query_map(params![q, lim], Self::map_row as fn(&rusqlite::Row) -> _)
            }
            .unwrap()
            .filter_map(|r| r.ok())
            .collect()
        }
    }

    /// LIKE/GLOB-based candidate search — returns FileEntry with metadata.
    /// Used as fallback for non-ASCII queries and regex/pattern filtering.
    #[allow(clippy::too_many_arguments)]
    pub fn search_like(
        &self,
        pattern: &str,
        case_sensitive: bool,
        path_prefix: Option<&str>,
        extensions: Option<&[String]>,
        sort_key: SortKey,
        sort_ascending: bool,
        limit: usize,
        include_files: bool,
        include_dirs: bool,
        size_min_bytes: Option<u64>,
        size_max_bytes: Option<u64>,
        time_min_ms: Option<u64>,
        time_max_ms: Option<u64>,
    ) -> Vec<FileEntry> {
        let conn = self.conn.lock();
        let (path_clause, path_param) = Self::path_prefix_clause(path_prefix);
        let ext_clause = Self::extension_sql(extensions);
        let sort = Self::sort_clause(sort_key, sort_ascending);
        let type_clause = Self::is_dir_sql(include_files, include_dirs);
        let size_clause = Self::size_sql(size_min_bytes, size_max_bytes);
        let time_clause = Self::time_sql(time_min_ms, time_max_ms);
        let lim = limit as i64;
        if case_sensitive {
            let sql = format!(
                "SELECT d.path, f.name, f.size, f.mtime_ms, f.is_dir FROM files f
                 JOIN dirs d ON d.id = f.dir_id
                 WHERE f.name GLOB ?{}{}{}{}{} {} LIMIT ?",
                path_clause, ext_clause, type_clause, size_clause, time_clause, sort
            );
            Self::exec_name_query(
                &conn, &sql,
                pattern.replace('%', "*").replace('_', "?"), &path_param, lim,
            )
        } else {
            let sql = format!(
                "SELECT d.path, f.name, f.size, f.mtime_ms, f.is_dir FROM files f
                 JOIN dirs d ON d.id = f.dir_id
                 WHERE f.name_lower LIKE ?{}{}{}{}{} {} LIMIT ?",
                path_clause, ext_clause, type_clause, size_clause, time_clause, sort
            );
            // The pattern passed in already contains LIKE wildcards (%)
            // and the literal fragment from extract_literal has no wildcard chars.
            Self::exec_name_query(
                &conn, &sql,
                pattern.to_string(), &path_param, lim,
            )
        }
    }

    /// List all files in a directory (by dir path). Used for rename cleanup.
    pub fn list_files_in_dir(&self, dir_path: &str) -> Vec<(String, String)> {
        let conn = self.conn.lock();
        let mut stmt = match conn.prepare(
            "SELECT f.name,
                    CASE
                        WHEN d.path = '/' THEN '/' || f.name
                        ELSE d.path || '/' || f.name
                    END AS full_path
                 FROM files f
                 JOIN dirs d ON d.id = f.dir_id
                 WHERE d.path = ?1",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let result: Vec<_> = match stmt.query_map(params![dir_path], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        }) {
            Ok(rows) => rows.filter_map(|r| r.ok()).collect(),
            Err(_) => Vec::new(),
        };
        result
    }

    /// Delete a file entry by directory path and file name.
    pub fn delete_by_dir_and_name(&self, dir_path: &str, name: &str) {
        let conn = self.conn.lock();
        // Get file id for FTS cleanup.
        let file_id: Option<i64> = conn
            .query_row(
                "SELECT f.id FROM files f
                 JOIN dirs d ON d.id = f.dir_id
                 WHERE d.path = ?1 AND f.name = ?2",
                params![dir_path, name],
                |row| row.get(0),
            )
            .ok();

        let _ = conn.execute(
            "DELETE FROM files
             WHERE name = ?1
               AND dir_id = (SELECT id FROM dirs WHERE path = ?2)",
            params![name, dir_path],
        );

        if let Some(id) = file_id {
            let _ = conn.execute(
                "INSERT INTO files_fts(files_fts, rowid, name_lower) VALUES('delete', ?1, '')",
                params![id],
            );
        }
    }

    /// Broad query for fuzzy search: prefix-anchored LIKE + length filter.
    /// Levenshtein in engine.rs does the actual fuzzy scoring.
    pub fn search_fuzzy_candidates(
        &self,
        tokens: &[String],
        path_prefix: Option<&str>,
        extensions: Option<&[String]>,
        limit: usize,
        include_files: bool,
        include_dirs: bool,
    ) -> Vec<FileEntry> {
        let conn = self.conn.lock();
        if tokens.is_empty() || limit == 0 {
            return Vec::new();
        }
        let (path_clause, path_param) = Self::path_prefix_clause(path_prefix);
        let ext_clause = Self::extension_sql(extensions);
        let type_clause = Self::is_dir_sql(include_files, include_dirs);
        let lim = if limit >= i64::MAX as usize {
            i64::MAX
        } else {
            limit as i64
        };

        // Build LIKE conditions for every token — all must appear as substrings.
        // Escape LIKE wildcards (% and _) so they match literally.
        let like_conditions: Vec<String> = tokens
            .iter()
            .map(|t| format!("f.name_lower LIKE '%{}%' ESCAPE '\\'", Self::escape_like(t)))
            .collect();
        let like_clause = like_conditions.join(" AND ");

        let sql = format!(
            "SELECT d.path, f.name, f.size, f.mtime_ms, f.is_dir FROM files f
             JOIN dirs d ON d.id = f.dir_id
             WHERE {}{}{}{} LIMIT ?",
            like_clause, path_clause, ext_clause, type_clause
        );
        let mut stmt = conn.prepare(&sql).unwrap();
        if let Some(ref pp) = path_param {
            stmt.query_map(
                params![pp, lim],
                Self::map_row as fn(&rusqlite::Row) -> _,
            )
        } else {
            stmt.query_map(
                params![lim],
                Self::map_row as fn(&rusqlite::Row) -> _,
            )
        }
        .unwrap()
        .filter_map(|r| r.ok())
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sidecars must be appended, not built with `with_extension` (which
    /// replaces the final extension and ends up naming the main DB's WAL).
    #[test]
    fn sidecar_appends_instead_of_replacing_extension() {
        let db = Path::new("/tmp/index.db");
        assert_eq!(Db::sidecar(db, "-wal"), PathBuf::from("/tmp/index.db-wal"));
        let temp = db.with_extension("db.new");
        assert_eq!(
            Db::sidecar(&temp, "-wal"),
            PathBuf::from("/tmp/index.db.new-wal")
        );
        assert_eq!(
            Db::sidecar(&temp, "-shm"),
            PathBuf::from("/tmp/index.db.new-shm")
        );
    }
}
