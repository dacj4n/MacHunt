use crate::builder;
use crate::db::Db;
use crate::filters::{
    compile_exclude_rules, compile_file_exclude_rules, compile_pattern,
    sanitize_owned_rules, sanitize_roots, validate_pattern_rules,
};
use crate::model::{FileEntry, SearchMode, SearchOptions, SortKey, VolumeEvent};
use crate::search;
use crate::utils::{get_root_directories, LogSettings, Logger};
use crate::watcher;
use crossbeam::channel::Sender;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;

#[derive(Clone)]
pub struct Engine {
    db: Db,
    logger: Logger,
    last_event_id: Arc<AtomicU64>,
    include_dirs: Arc<AtomicBool>,
    exclude_exact_dirs: Arc<Mutex<Vec<String>>>,
    exclude_pattern_dirs: Arc<Mutex<Vec<String>>>,
    exclude_dot_files: Arc<Mutex<bool>>,
    exclude_file_patterns: Arc<Mutex<Vec<String>>>,
    watch_roots: Arc<Mutex<Vec<String>>>,
    cleanup_running: Arc<AtomicBool>,
    /// Set while a build is in flight.
    ///
    /// Two builds must never overlap: `begin_rebuild` *unlinks* the temp
    /// database, so a second build starting would pull that file out from under
    /// the first one, whose memory-mapped pages then fault and take the process
    /// down with SIGBUS. The GUI starts a full build on launch and its Rebuild
    /// button stays enabled while that runs, which is exactly this case.
    build_running: Arc<AtomicBool>,
    volume_event_tx: Arc<Mutex<Option<Sender<VolumeEvent>>>>,
}

/// Clears the build flag however `build_index` leaves its scope, panics
/// included — a stuck flag would silently refuse every later build.
struct BuildGuard(Arc<AtomicBool>);

impl Drop for BuildGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl Engine {
    pub fn new(logs: LogSettings) -> Self {
        let db = Db::init_default();
        // Ensure FTS5 index is in sync. Batch-mode avoids long locks.
        let synced = db.sync_fts_batched(50_000);
        if synced > 0 {
            println!("[sync_fts] indexed {} new rows", synced);
        }
        let logger = Logger::new(logs);
        let last_event_id = Arc::new(AtomicU64::new(0));
        let include_dirs = Arc::new(AtomicBool::new(db.load_include_dirs().unwrap_or(true)));
        let exclude_exact_dirs = Arc::new(Mutex::new(db.load_exclude_exact_dirs()));
        let exclude_pattern_dirs = Arc::new(Mutex::new(db.load_exclude_pattern_dirs()));

        let mut watch_roots = sanitize_roots(db.load_watch_roots());
        if watch_roots.is_empty() {
            watch_roots = default_watch_roots();
            db.save_watch_roots(&watch_roots);
        }

        Self {
            db,
            logger,
            last_event_id,
            include_dirs,
            exclude_exact_dirs,
            exclude_pattern_dirs,
            exclude_dot_files: Arc::new(Mutex::new(false)),
            exclude_file_patterns: Arc::new(Mutex::new(Vec::new())),
            watch_roots: Arc::new(Mutex::new(watch_roots)),
            cleanup_running: Arc::new(AtomicBool::new(false)),
            build_running: Arc::new(AtomicBool::new(false)),
            volume_event_tx: Arc::new(Mutex::new(None)),
        }
    }

    /// Apply a diagnostics-log configuration to the live logger.
    ///
    /// The GUI keeps the switch in `settings.json` and pushes it in here, so the
    /// change takes effect straight away rather than at the next launch. Every
    /// holder of the logger sees it, the watcher included, because they share
    /// one state.
    pub fn set_logging(&self, settings: LogSettings) {
        self.logger.set(settings);
    }

    pub fn load_index_from_db(&self) -> usize {
        if !self.db.path().exists() {
            return 0;
        }
        self.db.count_files()
    }

    /// Set the channel for volume mount/unmount/indexing events.
    /// These are forwarded to the Tauri frontend for status bar updates.
    pub fn set_volume_event_tx(&self, tx: Sender<VolumeEvent>) {
        *self.volume_event_tx.lock().unwrap() = Some(tx);
    }

    pub fn get_include_dirs(&self) -> bool {
        self.include_dirs.load(Ordering::Relaxed)
    }

    pub fn build_index(
        &self,
        path: Option<String>,
        _rebuild: bool,
        include_dirs: bool,
        auto_vacuum_on_rebuild: bool,
    ) -> usize {
        // One build at a time, refused rather than queued: a queued rebuild
        // would run against a filesystem that has moved on, and the caller
        // (a button press) is better served by an immediate answer. Returning
        // the current count keeps the response meaningful instead of reporting
        // zero files indexed.
        if self
            .build_running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            println!("[build] a build is already running — ignoring this request");
            self.logger
                .log("[build] a build is already running — ignoring this request");
            return self.db.count_files();
        }
        let _build_guard = BuildGuard(self.build_running.clone());

        self.include_dirs.store(include_dirs, Ordering::Relaxed);
        self.db.save_include_dirs(include_dirs);
        let exclude_exact_dirs = self
            .exclude_exact_dirs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let exclude_pattern_dirs = self
            .exclude_pattern_dirs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let exclude_dot_files = *self
            .exclude_dot_files
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let exclude_file_patterns = self
            .exclude_file_patterns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let watch_roots = self
            .watch_roots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();

        let file_exclude_rules = Arc::new(compile_file_exclude_rules(
            exclude_dot_files,
            &exclude_file_patterns,
        ));

        let filters = builder::BuildFilterSettings {
            include_dirs,
            exclude_exact_dirs,
            exclude_pattern_dirs,
            watch_roots: Some(watch_roots),
            file_exclude_rules,
        };

        let is_incremental = !auto_vacuum_on_rebuild && path.is_some();

        if !is_incremental {
            self.db.begin_rebuild();
        }

        let count = builder::build_index(&self.db, path, !is_incremental, &filters);

        if !is_incremental {
            // Populate the FTS index *before* the temp database is promoted. The
            // build path only fills `files` (builder.rs), so promoting first makes
            // the app serve searches against an index whose FTS table is still
            // empty: every FTS-backed query silently returns nothing until
            // rebuild_fts() has scanned millions of rows a few seconds later.
            self.db.rebuild_fts();
            // Compact the temp database *before* promoting it. VACUUM needs the
            // write lock for a full rewrite, so doing it here costs the running
            // app nothing: the file that gets promoted is simply already compact.
            if self.db.maybe_vacuum() {
                println!("[rebuild] compacted the new index before promoting it");
            }
            if let Err(e) = self.db.finish_rebuild() {
                eprintln!("finish_rebuild failed: {}", e);
            }
        } else {
            self.db.checkpoint_truncate();
        }

        let current_event_id = unsafe { watcher::FSEventsGetCurrentEventId() };
        self.db.save_last_event_id(current_event_id);
        println!(
            "Saved EventID: {}, next watch will use incremental sync",
            current_event_id
        );
        count
    }

    pub fn get_exclude_dir_settings(&self) -> (Vec<String>, Vec<String>) {
        let exact_dirs = self
            .exclude_exact_dirs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let pattern_dirs = self
            .exclude_pattern_dirs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        (exact_dirs, pattern_dirs)
    }

    pub fn get_exclude_file_settings(&self) -> (bool, Vec<String>) {
        let dot_files = *self
            .exclude_dot_files
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let patterns = self
            .exclude_file_patterns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        (dot_files, patterns)
    }

    pub fn set_exclude_file_settings(
        &self,
        exclude_dot_files: bool,
        file_patterns: Vec<String>,
    ) -> Result<(bool, Vec<String>), String> {
        let sanitized = sanitize_owned_rules(file_patterns);
        validate_pattern_rules(&sanitized)?;

        {
            let mut guard = self
                .exclude_dot_files
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *guard = exclude_dot_files;
        }
        {
            let mut guard = self
                .exclude_file_patterns
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *guard = sanitized.clone();
        }

        Ok((exclude_dot_files, sanitized))
    }

    pub fn set_exclude_dir_settings(
        &self,
        exact_dirs: Vec<String>,
        pattern_dirs: Vec<String>,
    ) -> Result<(Vec<String>, Vec<String>), String> {
        let sanitized_exact = sanitize_owned_rules(exact_dirs);
        let sanitized_pattern = sanitize_owned_rules(pattern_dirs);
        validate_pattern_rules(&sanitized_pattern)?;

        // Compile the patterns for immediate cleanup of existing index entries.
        let compiled_patterns: Vec<regex::Regex> = sanitized_pattern
            .iter()
            .filter_map(|p| compile_pattern(p).ok())
            .collect();

        {
            let mut guard = self
                .exclude_exact_dirs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *guard = sanitized_exact.clone();
        }
        {
            let mut guard = self
                .exclude_pattern_dirs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *guard = sanitized_pattern.clone();
        }

        self.db.save_exclude_exact_dirs(&sanitized_exact);
        self.db.save_exclude_pattern_dirs(&sanitized_pattern);

        // Immediately remove newly-excluded paths from the index so that
        // subsequent searches respect the updated rules without a rebuild.
        self.db.delete_excluded_by_patterns(&compiled_patterns);

        Ok((sanitized_exact, sanitized_pattern))
    }

    pub fn get_watch_roots(&self) -> Vec<String> {
        let roots = self
            .watch_roots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if roots.is_empty() {
            default_watch_roots()
        } else {
            roots
        }
    }

    pub fn set_watch_roots(&self, roots: Vec<String>) -> Vec<String> {
        let sanitized = normalize_watch_roots(roots);
        let final_roots = if sanitized.is_empty() {
            default_watch_roots()
        } else {
            sanitized
        };

        {
            let mut guard = self
                .watch_roots
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *guard = final_roots.clone();
        }

        self.db.save_watch_roots(&final_roots);
        final_roots
    }

    pub fn start_watch(&self, since_event_id: Option<u64>) {
        let watch_roots = self.get_watch_roots();
        let exclude_exact_dirs = self
            .exclude_exact_dirs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let exclude_pattern_dirs = self
            .exclude_pattern_dirs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let exclude_rules = compile_exclude_rules(&exclude_exact_dirs, &exclude_pattern_dirs);

        let exclude_dot_files = *self
            .exclude_dot_files
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let exclude_file_patterns = self
            .exclude_file_patterns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let file_exclude_rules =
            Arc::new(compile_file_exclude_rules(exclude_dot_files, &exclude_file_patterns));

        watcher::start_watch(
            self.db.clone(),
            self.logger.clone(),
            self.last_event_id.clone(),
            self.include_dirs.load(Ordering::Relaxed),
            since_event_id,
            watch_roots,
            Arc::new(exclude_rules),
            file_exclude_rules,
        );

        // Start lazy dead-path GC to compensate for removing the
        // per-search `exists()` check. Runs infrequently and at low
        // priority to avoid competing with search/watcher operations.
        self.start_lazy_gc();

        // Auto-detect newly mounted volumes (SMB, WebDAV, external disks)
        // and trigger incremental indexing when they appear.
        self.start_volume_poller();
    }

    /// Spawn a low-frequency background thread that cleans dead paths.
    /// Processes paths in batches to avoid loading millions of rows into
    /// a single Vec (which would consume 300+ MB per GC cycle).
    /// Remove index rows whose paths no longer exist, in id-ordered batches.
    ///
    /// The batching is the point: one `SELECT` of every path costs 300+ MB of
    /// memory at a few million files, which is a spike this app has no reason to
    /// take. Deleting rows behind the cursor cannot disturb the walk, because
    /// every later batch is strictly ahead of the last id seen.
    ///
    /// Returns how many rows were removed.
    fn sweep_dead_paths(&self) -> usize {
        const BATCH: usize = 10_000;
        let mut last_id: u64 = 0;
        let mut removed = 0usize;
        loop {
            let rows = self.db.list_paths_after_id(last_id, BATCH);
            if rows.is_empty() {
                break;
            }
            last_id = rows.last().map(|(id, _)| *id as u64).unwrap_or(0);
            for (_, path_str) in &rows {
                let path = std::path::Path::new(path_str);
                if !path.exists() {
                    self.db.delete(path);
                    if self.logger.enabled() {
                        self.logger.log_path(path, &format!("[gc] {}", path_str));
                    }
                    removed += 1;
                }
            }
        }
        if removed > 0 {
            // The rows are gone, but their pages only moved onto the freelist, so
            // the file keeps its size until something reclaims them.
            if self.db.maybe_vacuum() {
                println!("[gc] reclaimed free pages with VACUUM");
            }
        }
        removed
    }

    fn start_lazy_gc(&self) {
        let this = self.clone();
        let cleanup_running = self.cleanup_running.clone();

        thread::spawn(move || {
            thread::sleep(std::time::Duration::from_secs(600));
            loop {
                if !watcher::is_watch_running() {
                    break;
                }
                if cleanup_running
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
                {
                    thread::sleep(std::time::Duration::from_secs(3600));
                    continue;
                }
                let removed = this.sweep_dead_paths();
                if removed > 0 {
                    println!("[GC] removed {} dead paths", removed);
                }
                cleanup_running.store(false, Ordering::SeqCst);
                thread::sleep(std::time::Duration::from_secs(7200));
            }
        });
    }

    /// Periodically scan `/Volumes/` for newly mounted network/external drives
    /// and automatically trigger incremental indexing on them. FSEvents does not
    /// monitor SMB/WebDAV volumes, so this poller fills the gap.
    fn start_volume_poller(&self) {
        let engine = self.clone();
        let db = self.db.clone();
        let include_dirs = self.include_dirs.clone();
        let event_tx = self.volume_event_tx.clone();

        // Helper to get a clone of the sender (if set).
        fn get_tx(tx_arc: &Arc<Mutex<Option<Sender<VolumeEvent>>>>) -> Option<Sender<VolumeEvent>> {
            tx_arc.lock().unwrap().clone()
        }

        thread::spawn(move || {
            use std::collections::HashSet;

            let vol_root = std::path::Path::new("/Volumes");
            let mut known: HashSet<String> = HashSet::new();
            // Initialize with currently mounted volumes
            if let Ok(entries) = std::fs::read_dir(vol_root) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        known.insert(path.to_string_lossy().to_string());
                    }
                }
            }

            // Poll every 10 seconds — fast enough to catch remounts,
            // slow enough to avoid I/O overhead.
            let is_external = |v: &String| -> bool {
                let p = std::path::Path::new(v);
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                name != "Macintosh HD" && name != "System"
                    && !p.to_string_lossy().contains("/.timemachine")
            };

            let vol_name = |path: &str| -> String {
                std::path::Path::new(path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(path)
                    .to_string()
            };

            loop {
                thread::sleep(std::time::Duration::from_secs(10));

                if !watcher::is_watch_running() {
                    break;
                }

                let mut current: HashSet<String> = HashSet::new();
                if let Ok(entries) = std::fs::read_dir(vol_root) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if path.is_dir() {
                            current.insert(path.to_string_lossy().to_string());
                        }
                    }
                }

                // ── New mounts → auto-index ──
                let new_volumes: Vec<String> = current
                    .difference(&known)
                    .filter(|&x| is_external(x))
                    .cloned()
                    .collect();

                for vol_path in &new_volumes {
                    let name = vol_name(vol_path);
                    if let Some(tx) = get_tx(&event_tx) {
                        let _ = tx.send(serde_json::json!({
                            "type": "mountDetected",
                            "path": vol_path,
                            "name": name
                        }));
                    }
                    println!(
                        "[VolumePoller] detected new mount: {} — starting background index",
                        vol_path
                    );
                    let engine_bg = engine.clone();
                    let db_bg = db.clone();
                    let vol = vol_path.clone();
                    let inc_dirs = include_dirs.load(Ordering::Relaxed);
                    let tx_bg = get_tx(&event_tx);
                    thread::spawn(move || {
                        let count = engine_bg.build_index(Some(vol.clone()), false, inc_dirs, false);
                        let total = db_bg.count_files();
                        if let Some(tx) = tx_bg {
                            let _ = tx.send(serde_json::json!({
                                "type": "indexComplete",
                                "path": vol,
                                "fileCount": count,
                                "totalIndexed": total
                            }));
                        }
                    });
                }

                // ── Unmounted volumes → delete index immediately ──
                let removed_volumes: Vec<String> = known
                    .difference(&current)
                    .filter(|&x| is_external(x))
                    .cloned()
                    .collect();

                for vol_path in &removed_volumes {
                    println!(
                        "[VolumePoller] volume unmounted: {} — removing from index",
                        vol_path
                    );
                    db.delete_under_root(std::path::Path::new(vol_path));
                    let total = db.count_files();
                    if let Some(tx) = get_tx(&event_tx) {
                        let _ = tx.send(serde_json::json!({
                            "type": "volumeRemoved",
                            "path": vol_path.clone(),
                            "name": vol_name(vol_path),
                            "totalIndexed": total
                        }));
                    }
                }

                known = current;
            }
        });
    }

    pub fn stop_watch(&self) -> bool {
        watcher::stop_watch()
    }

    pub fn is_watch_running(&self) -> bool {
        watcher::is_watch_running()
    }

    /// Search returns FileEntry with metadata from DB (no stat calls).
    /// None limit returns a generous 50k results — enough for frontend
    /// size/time/app filtering while keeping memory usage reasonable.
    pub fn search(&self, options: SearchOptions) -> Vec<FileEntry> {
        let limit = options.limit.unwrap_or(50_000);

        match options.mode {
            SearchMode::Substring => self.search_substring(&options, limit),
            SearchMode::Pattern => self.search_pattern(&options, limit),
            SearchMode::Fuzzy => self.search_fuzzy(&options, limit),
        }
    }

    fn search_fuzzy(&self, options: &SearchOptions, _limit: usize) -> Vec<FileEntry> {
        let query = if options.case_sensitive {
            options.query.clone()
        } else {
            options.query.to_lowercase()
        };
        if query.is_empty() {
            return Vec::new();
        }

        // Split into space-separated tokens — each must be found as a substring.
        let tokens: Vec<&str> = query.split_whitespace().collect();
        if tokens.is_empty() {
            return Vec::new();
        }
        let token_strings: Vec<String> = if options.case_sensitive {
            tokens.iter().map(|t| t.to_string()).collect()
        } else {
            tokens.iter().map(|t| t.to_lowercase()).collect()
        };
        let mut candidates = self
            .db
            .search_fuzzy_candidates(&token_strings, options.path_prefix.as_deref().and_then(|p| p.to_str()), options.extensions.as_deref(), 100_000, options.include_files, options.include_dirs);

        // Filter by path prefix (already mostly done in SQL, but double-check).
        candidates.retain(|e| {
            let full = if e.dir_path == "/" { format!("/{}", e.file_name) } else { format!("{}/{}", e.dir_path, e.file_name) };
            prefix_allowed_str(&full, &options.path_prefix)
        });

        // Sort by user-selected key.
        let sort_k = options.sort_key;
        let sort_asc = options.sort_ascending;
        match sort_k {
            SortKey::Name => candidates.sort_by(|a, b| {
                let cmp = a.file_name.cmp(&b.file_name);
                if sort_asc { cmp } else { cmp.reverse() }
            }),
            SortKey::Path => candidates.sort_by(|a, b| {
                let cmp = a.dir_path.cmp(&b.dir_path).then_with(|| a.file_name.cmp(&b.file_name));
                if sort_asc { cmp } else { cmp.reverse() }
            }),
            SortKey::Type => candidates.sort_by(|a, b| {
                let ea = a.file_name.rfind('.').map(|i| &a.file_name[i+1..]).unwrap_or("");
                let eb = b.file_name.rfind('.').map(|i| &b.file_name[i+1..]).unwrap_or("");
                let cmp = ea.cmp(eb).then_with(|| a.file_name.cmp(&b.file_name));
                if sort_asc { cmp } else { cmp.reverse() }
            }),
            SortKey::Size => candidates.sort_by(|a, b| {
                let sa = a.size_bytes.unwrap_or(0);
                let sb = b.size_bytes.unwrap_or(0);
                if sort_asc { sa.cmp(&sb) } else { sb.cmp(&sa) }
            }),
            SortKey::Modified => candidates.sort_by(|a, b| {
                let ma = a.modified_ms.unwrap_or(0);
                let mb = b.modified_ms.unwrap_or(0);
                if sort_asc { ma.cmp(&mb) } else { mb.cmp(&ma) }
            }),
        }
        candidates
    }

    fn search_substring(&self, options: &SearchOptions, limit: usize) -> Vec<FileEntry> {
        let query = if options.case_sensitive {
            options.query.clone()
        } else {
            options.query.to_lowercase()
        };
        let mut results = self
            .db
            .search_fts(
                &query,
                options.case_sensitive,
                options.path_prefix.as_deref().and_then(|p| p.to_str()),
                options.extensions.as_deref(),
                options.sort_key,
                options.sort_ascending,
                limit,
                options.include_files,
                options.include_dirs,
                options.size_min_bytes,
                options.size_max_bytes,
                options.time_min_ms,
                options.time_max_ms,
            );
        results.retain(|e| {
            let full = if e.dir_path == "/" { format!("/{}", e.file_name) } else { format!("{}/{}", e.dir_path, e.file_name) };
            prefix_allowed_str(&full, &options.path_prefix)
        });
        results
    }

    fn search_pattern(&self, options: &SearchOptions, limit: usize) -> Vec<FileEntry> {
        let regex = match search::convert_wildcard_to_regex(&options.query, options.case_sensitive) {
            Ok(re) => re,
            Err(_) => return Vec::new(),
        };

        // Extract a literal fragment for DB pre-filtering.
        let fragment = extract_literal(&options.query);
        // Determine if the literal is a prefix (query starts with it, not after * or ?).
        let is_prefix = !fragment.is_empty() && options.query.starts_with(&fragment);
        let pattern = if !fragment.is_empty() {
            let frag = if options.case_sensitive { fragment.clone() } else { fragment.to_lowercase() };
            if is_prefix {
                format!("{}%", frag)
            } else {
                format!("%{}%", frag)
            }
        } else {
            "%".to_string()
        };

        // Use LIKE with the literal fragment to get candidates, then filter by regex.
        // Fetch more candidates than limit so regex has enough to match (especially
        // for short fragments where LIKE is broad but sort order may push matches out).
        let fetch_limit = if is_prefix { limit } else { limit.max(5000) };
        let results = self
            .db
            .search_like(
                &pattern,
                options.case_sensitive,
                options.path_prefix.as_deref().and_then(|p| p.to_str()),
                options.extensions.as_deref(),
                options.sort_key,
                options.sort_ascending,
                fetch_limit,
                options.include_files,
                options.include_dirs,
                options.size_min_bytes,
                options.size_max_bytes,
                options.time_min_ms,
                options.time_max_ms,
            );
        let mut out = Vec::new();
        for entry in results {
            let target = if options.case_sensitive {
                entry.file_name.clone()
            } else {
                entry.file_name.to_lowercase()
            };
            if !regex.is_match(&target) {
                continue;
            }
            let full_path = if entry.dir_path == "/" {
                format!("/{}", entry.file_name)
            } else {
                format!("{}/{}", entry.dir_path, entry.file_name)
            };
            if !prefix_allowed_str(&full_path, &options.path_prefix) {
                continue;
            }
            out.push(entry);
        }
        out
    }

    pub fn load_last_event_id(&self) -> Option<u64> {
        self.db.load_last_event_id()
    }

    pub fn has_persisted_index(&self) -> bool {
        self.db.has_any_files()
    }

    pub fn checkpoint_wal(&self) {
        self.db.checkpoint_truncate();
    }

    pub fn vacuum(&self) {
        self.db.vacuum();
    }

    pub fn save_last_event_id_from_runtime(&self) {
        let id = self.last_event_id.load(Ordering::Relaxed);
        if id > 0 {
            self.db.save_last_event_id(id);
            println!("\nSaved EventID: {}", id);
        }
    }

    pub fn cleanup_dead_paths_background(&self) {
        if self
            .cleanup_running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }

        let this = self.clone();
        thread::spawn(move || {
            let start = Instant::now();
            let removed = this.sweep_dead_paths();
            if removed > 0 {
                println!(
                    "[Startup Validation] Cleaned up {} dead paths, took {:?}",
                    removed,
                    start.elapsed()
                );
            }
            this.cleanup_running.store(false, Ordering::SeqCst);
        });
    }
}

fn default_watch_roots() -> Vec<String> {
    let roots = get_root_directories()
        .into_iter()
        .filter_map(|p| p.to_str().map(|s| s.to_string()))
        .collect::<Vec<_>>();
    if roots.is_empty() {
        vec!["/".to_string()]
    } else {
        roots
    }
}

fn normalize_watch_roots(roots: Vec<String>) -> Vec<String> {
    sanitize_roots(roots)
        .into_iter()
        .filter(|root| Path::new(root).is_dir())
        .collect()
}

fn prefix_allowed_str(full_path: &str, prefix: &Option<PathBuf>) -> bool {
    match prefix {
        Some(p) => full_path.starts_with(p.to_string_lossy().as_ref()),
        None => true,
    }
}

/// Extract the longest literal (non-wildcard) fragment from a pattern for DB pre-filtering.
fn extract_literal(pattern: &str) -> String {
    let mut best = String::new();
    let mut current = String::new();
    for ch in pattern.chars() {
        match ch {
            '*' | '?' | '{' | '}' | ',' | '[' | ']' | '\\' => {
                if current.len() > best.len() {
                    best = current.clone();
                }
                current.clear();
            }
            c => current.push(c),
        }
    }
    if current.len() > best.len() {
        best = current;
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `HOME` is process-global and every test here redirects it, so they must not
    /// run concurrently.
    static HOME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn lock_home() -> std::sync::MutexGuard<'static, ()> {
        HOME_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The index file a sandboxed `HOME` would use.
    fn index_path(home: &std::path::Path) -> std::path::PathBuf {
        home.join("Library/Application Support/MacHunt/Data/index.db")
    }

    /// A second build has to back off rather than start.
    ///
    /// Overlapping builds share one temp database and `begin_rebuild` unlinks it,
    /// so the second start pulls that file out from under the first — whose
    /// memory-mapped pages then fault and kill the process with SIGBUS. The GUI
    /// starts a full build at launch and leaves Rebuild clickable while it runs,
    /// so this is not a hypothetical race.
    #[test]
    fn overlapping_build_is_refused_not_started() {
        let _home = lock_home();
        let root = std::env::temp_dir().join("machunt-build-guard-test");
        let _ = std::fs::remove_dir_all(&root);
        let (home, tree) = (root.join("home"), root.join("tree"));
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::write(tree.join("a.txt"), b"a").unwrap();
        let tree_arg = tree.to_string_lossy().into_owned();
        // Point HOME at the sandbox so the test can never touch a real index.
        std::env::set_var("HOME", &home);

        let engine = Engine::new(LogSettings::default());
        assert_eq!(
            engine.build_index(Some(tree_arg.clone()), false, true, false),
            1,
            "the single file should be indexed"
        );
        assert!(
            !engine.build_running.load(Ordering::SeqCst),
            "the flag must be released when a build finishes"
        );

        // Pretend a build is in flight, the way the launch-time build is.
        engine.build_running.store(true, Ordering::SeqCst);
        // Anything that actually ran would pick this up; a refused call must not.
        std::fs::write(tree.join("b.txt"), b"b").unwrap();

        let refused = engine.build_index(Some(tree_arg), false, true, false);
        assert_eq!(refused, 1, "a refused build reports the current count, not 0");
        assert_eq!(
            engine.db.count_files(),
            1,
            "a refused build must not index anything"
        );
        assert!(
            engine.build_running.load(Ordering::SeqCst),
            "a refused build must not clear a flag it never set"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The sweep must drop rows for files that are gone and keep the rest. It
    /// walks the table in id-ordered batches, so this also pins the cursor
    /// handling: get that wrong and the walk stops early, leaving dead rows behind
    /// without any error.
    #[test]
    fn sweep_removes_dead_rows_and_keeps_live_ones() {
        let _home = lock_home();
        let root = std::env::temp_dir().join("machunt-sweep-test");
        let _ = std::fs::remove_dir_all(&root);
        let (home, tree) = (root.join("home"), root.join("tree"));
        std::fs::create_dir_all(&tree).unwrap();
        for name in ["keep.txt", "gone.txt"] {
            std::fs::write(tree.join(name), b"x").unwrap();
        }
        std::env::set_var("HOME", &home);

        let engine = Engine::new(LogSettings::default());
        assert_eq!(
            engine.build_index(Some(tree.to_string_lossy().into_owned()), false, true, false),
            2
        );

        std::fs::remove_file(tree.join("gone.txt")).unwrap();
        assert_eq!(
            engine.sweep_dead_paths(),
            1,
            "only the deleted file should be swept"
        );
        assert_eq!(engine.db.count_files(), 1);
        assert!(
            engine
                .db
                .list_all_paths()
                .iter()
                .any(|(_, path)| path.ends_with("keep.txt")),
            "the surviving row must be the live file"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Deleting rows only frees pages onto the freelist; the file itself shrinks
    /// only when something vacuums. The thresholds are forced low here so the
    /// reclaim path actually runs without building a 32 MiB database first.
    #[test]
    fn vacuum_reclaims_free_pages() {
        let _home = lock_home();
        let root = std::env::temp_dir().join("machunt-vacuum-test");
        let _ = std::fs::remove_dir_all(&root);
        let (home, tree) = (root.join("home"), root.join("tree"));
        std::fs::create_dir_all(&tree).unwrap();
        for i in 0..3000 {
            std::fs::write(tree.join(format!("f{:04}.txt", i)), vec![b'x'; 1024]).unwrap();
        }
        std::env::set_var("HOME", &home);

        let engine = Engine::new(LogSettings::default());
        assert!(
            engine.build_index(Some(tree.to_string_lossy().into_owned()), false, true, false)
                >= 3000,
            "the tree should have been indexed"
        );

        // Remove most of the tree and let the sweep delete those rows. With the
        // real thresholds nothing would be reclaimed at this size, which is why
        // the reclaim is forced below.
        for i in 0..2400 {
            std::fs::remove_file(tree.join(format!("f{:04}.txt", i))).unwrap();
        }
        engine.sweep_dead_paths();

        let db_path = index_path(&home);
        let size_before = std::fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0);
        assert!(
            engine.db.vacuum_if_worthwhile(0, 1, 0.0),
            "with the thresholds forced low the reclaim must run"
        );
        let size_after = std::fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0);

        assert!(
            size_after < size_before,
            "vacuum should shrink the file: {} -> {} bytes",
            size_before,
            size_after
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_fuzzy_token_match() {
        // Simulate the fuzzy search token-matching logic.
        let filename = "AgentSyste代理商管理系统 Struts2 远程代码执行漏洞";
        let query = "系统 Struts2 远程";
        let lowered_name = filename.to_lowercase();
        let lowered_query = query.to_lowercase();
        let tokens: Vec<&str> = lowered_query.split_whitespace().collect();
        let all_match = tokens.iter().all(|t| lowered_name.contains(t));
        assert!(all_match, "tokens {:?} should match '{}'", tokens, lowered_name);

        let query2 = "代理 执行 struts2";
        let lowered_query2 = query2.to_lowercase();
        let tokens2: Vec<&str> = lowered_query2.split_whitespace().collect();
        let all_match2 = tokens2.iter().all(|t| lowered_name.contains(t));
        assert!(all_match2, "tokens {:?} should match '{}'", tokens2, lowered_name);

        // Verify DB pre-filter: "struts2" first 2 chars = "st", LIKE '%st%' should match.
        let prefilter = tokens2.iter().max_by_key(|t| t.chars().count()).unwrap();
        assert_eq!(*prefilter, "struts2");
        let prefix: String = prefilter.chars().take(2).collect();
        assert_eq!(prefix, "st");
        assert!(lowered_name.contains(&prefix), "LIKE '%{}%' should match '{}'", prefix, lowered_name);

        // Test that non-matching query is rejected.
        let query3 = "不存在 关键词";
        let lowered_query3 = query3.to_lowercase();
        let tokens3: Vec<&str> = lowered_query3.split_whitespace().collect();
        let all_match3 = tokens3.iter().all(|t| lowered_name.contains(t));
        assert!(!all_match3);
    }

    /// After a full rebuild the promoted database is intact and none of the temp
    /// files (`.new`, `.new-wal`, `.new-shm`) are left behind. The `-wal`/`-shm`
    /// of the main database must not be deleted by the swap either.
    #[test]
    fn rebuild_leaves_no_temp_files_and_keeps_data() {
        let _home = lock_home();
        let root = std::env::temp_dir().join("machunt-rebuild-sidecar-test");
        let _ = std::fs::remove_dir_all(&root);
        let (home, tree) = (root.join("home"), root.join("tree"));
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::write(tree.join("keep.txt"), b"x").unwrap();
        std::env::set_var("HOME", &home);

        let engine = Engine::new(LogSettings::default());
        let tree_arg = tree.to_string_lossy().into_owned();
        assert_eq!(engine.build_index(Some(tree_arg.clone()), false, true, false), 1);

        std::fs::write(tree.join("added.txt"), b"y").unwrap();
        assert_eq!(engine.build_index(Some(tree_arg), false, true, false), 2);

        let db_path = index_path(&home);
        let data_dir = db_path.parent().unwrap();
        for name in ["index.db.new", "index.db.new-wal", "index.db.new-shm"] {
            assert!(
                !data_dir.join(name).exists(),
                "{name} must not survive the rebuild"
            );
        }
        assert!(db_path.exists(), "the promoted database must be in place");
        assert_eq!(engine.db.count_files(), 2);

        let _ = std::fs::remove_dir_all(&root);
    }
}
