//! Connection wrapper, open modes, and the high-level entry point.

use std::path::{Path, PathBuf};

use rusqlite::Connection;

use crate::migrate;
use crate::store_error::{Error, Result};

/// Open-mode flags for [`Store::open`].
#[derive(Debug, Clone, Copy)]
pub struct OpenOptions {
    /// Open the database read-only. SQLite will refuse any write attempt.
    pub read_only: bool,
    /// Run `PRAGMA integrity_check` after opening a writable store.
    pub integrity_check: bool,
}

impl Default for OpenOptions {
    fn default() -> Self {
        Self {
            read_only: false,
            integrity_check: true,
        }
    }
}

impl OpenOptions {
    pub const fn read_only() -> Self {
        Self {
            read_only: true,
            integrity_check: false,
        }
    }

    /// Writable query hotpath open: apply migrations and allow small writes,
    /// but skip the full DB integrity scan reserved for index writers.
    pub const fn query_writer() -> Self {
        Self {
            read_only: false,
            integrity_check: false,
        }
    }
}

/// Handle to an open graph store.
///
/// A `Store` owns a single `rusqlite::Connection`. It is **not** `Clone` —
/// cloning a connection across threads requires `Send + Sync`, which
/// `rusqlite::Connection` provides only behind a `Mutex`. We deliberately
/// keep the type single-threaded; a `StorePool` handles
/// concurrent reads.
pub struct Store {
    conn: Connection,
    // Shared lifecycle lease prevents GC from renaming/removing the workspace
    // directory for as long as this SQLite handle is alive. In-memory and
    // non-workspace test databases legitimately have no lease.
    _lifecycle: Option<greppy_core::cache::FileLock>,
    overlay: Option<OverlayInfo>,
    joined: std::cell::Cell<Option<Joined>>,
}

#[derive(Debug, Clone)]
struct OverlayInfo {
    base_path: PathBuf,
    reuse_identity: std::sync::OnceLock<Option<crate::BaseStoreIdentity>>,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store").finish_non_exhaustive()
    }
}

impl Store {
    /// Open an in-memory database and run migrations.
    pub fn open_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::from_connection(conn)
    }

    /// Open a database at `path`. Creates the file if it does not exist.
    pub fn open(path: &Path) -> Result<Self> {
        let opts = OpenOptions::default();
        Self::open_with(path, opts)
    }

    /// Open with explicit options.
    pub fn open_with(path: &Path, opts: OpenOptions) -> Result<Self> {
        let lifecycle = workspace_lifecycle_for_path(path, opts.read_only)?;
        let conn = if opts.read_only {
            Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(
                |e| Error::Io {
                    context: format!("open read-only {}", path.display()),
                    source: std::io::Error::other(e.to_string()),
                },
            )?
        } else {
            Connection::open(path).map_err(|e| Error::Io {
                context: format!("open {}", path.display()),
                source: std::io::Error::other(e.to_string()),
            })?
        };
        if let Some(parent) = path.parent() {
            greppy_core::cache::touch_last_used_dir(parent);
        }
        Self::from_connection_with_options_and_lease(conn, opts, lifecycle)
    }

    fn from_connection(conn: Connection) -> Result<Self> {
        Self::from_connection_with_options(conn, OpenOptions::default())
    }

    fn from_connection_with_options(conn: Connection, opts: OpenOptions) -> Result<Self> {
        Self::from_connection_with_options_and_lease(conn, opts, None)
    }

    fn from_connection_with_options_and_lease(
        conn: Connection,
        opts: OpenOptions,
        lifecycle: Option<greppy_core::cache::FileLock>,
    ) -> Result<Self> {
        // Performance pragmas for the WRITE path (i.e. `greppy index`).
        // Default SQLite is journal_mode=DELETE + synchronous=FULL, which
        // fsyncs on every transaction commit. The indexer commits once per
        // file (batching), so a 423-file repo paid ~423 fsyncs — the
        // dominant cost of cold indexing (measured: ~1.2 s of a 2.65 s
        // python_large index was fsync). WAL + synchronous=NORMAL is the
        // standard crash-safe bulk-write configuration: it fsyncs only at
        // checkpoints, not per commit, and WAL is atomic so a crash can never
        // corrupt the DB (worst case loses the last checkpoint, and the index
        // is a rebuildable cache anyway). temp_store=MEMORY keeps FTS merge
        // scratch off disk. Readers don't set these (they open read-only and
        // tolerate whatever the DB has).
        if !opts.read_only {
            // journal_mode returns a row; use query_row, not execute.
            let _: String = conn
                .query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))
                .unwrap_or_default();
            let _ = conn.execute_batch(
                "PRAGMA synchronous = NORMAL; PRAGMA temp_store = MEMORY; PRAGMA cache_size = -16000;",
            );
        }
        // Apply pending migrations up-front — but only on writers.
        // A read-only open against a DB whose persisted
        // `schema_version` is older than `CURRENT_VERSION` would
        // attempt to CREATE / ALTER tables on a read-only
        // connection and fail (this is what the
        // `freshness-probe` bench was tripping on 2026-06-29).
        // Readers tolerate whatever schema the DB has; the
        // `greppy index` writer upgrades on the next write.
        if !opts.read_only {
            migrate::migrate(&conn)?;
        }
        let s = Self {
            conn,
            _lifecycle: lifecycle,
            joined: std::cell::Cell::new(None),
            overlay: None,
        };
        // Verify integrity on WRITE opens (i.e. `greppy index`) only.
        // `PRAGMA integrity_check` is O(db-size) — hundreds of ms on a large
        // store — so running it on every READ-ONLY open (the query hotpath:
        // who-calls / find-usages / trace / the grep freshness gate) would make
        // every greppy invocation pay that scan. The writer verifies before
        // it mutates; a read-only query against a genuinely corrupt DB still
        // fails loudly at the offending statement (SQLite errors on a malformed
        // image), so it never silently returns wrong data. This keeps the
        // agent-facing query path fast (the token-efficiency benchmark showed
        // per-open integrity_check was the dominant query latency).
        if !opts.read_only && opts.integrity_check {
            s.integrity_check()?;
        }
        if !opts.read_only {
            // Evidence packs are intentionally ephemeral. Prune them on every
            // writable maintenance/open path so an actively used workspace
            // cannot retain expired payloads indefinitely.
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let _ = s
                .conn
                .execute("DELETE FROM expand_packs WHERE expires_at <= ?1", [now]);
        }
        Ok(s)
    }

    /// Drop the indexes of earlier versions that another one covers or that no
    /// query uses. They took a tenth of the file, and each write kept them
    /// up to date. The schema version stays: every version reads both.
    pub fn drop_redundant_indexes(&self) -> Result<()> {
        self.conn
            .execute_batch(
                "DROP INDEX IF EXISTS main.idx_edges_source;
                 DROP INDEX IF EXISTS main.idx_edges_url_path;
                 DROP INDEX IF EXISTS main.idx_raw_edges_project;
                 DROP INDEX IF EXISTS main.idx_file_state_project;",
            )
            .map_err(|e| Error::Store(format!("drop redundant indexes: {e}")))
    }

    /// Returns the current schema version recorded in `schema_meta`.
    pub fn schema_version(&self) -> Result<u32> {
        let v: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM schema_meta WHERE key = 'schema_version'",
                [],
                |row| row.get(0),
            )
            .ok();
        Ok(v.and_then(|s| s.parse().ok()).unwrap_or(0))
    }

    /// Run SQLite's built-in `PRAGMA integrity_check`. Returns `Ok(())`
    /// when the database reports `ok`, otherwise returns the diagnostic
    /// text as an error.
    pub fn integrity_check(&self) -> Result<()> {
        let rows = self.integrity_check_messages()?;
        match rows.as_slice() {
            [single] if single == "ok" => Ok(()),
            other => Err(Error::Store(format!("integrity_check reported: {other:?}"))),
        }
    }

    /// Return SQLite's raw `PRAGMA integrity_check` messages.
    ///
    /// Diagnostics use this instead of [`Store::integrity_check`] so they can
    /// report an unhealthy store without hiding the exact SQLite messages
    /// behind an early error.
    pub fn integrity_check_messages(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare("PRAGMA integrity_check")?;
        let rows: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Borrow the underlying connection.
    ///
    /// Public so peer crates (search, freshness, …) can issue raw SQL
    /// without us wrapping every query in a typed method. Callers must
    /// treat the returned `&Connection` as read-only-by-convention; the
    /// store's own helpers (`insert_node`, `insert_edge`, …) own the
    /// write paths.
    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    /// Tests install SQLite hooks, which require an exclusive connection borrow.
    #[cfg(test)]
    pub(crate) fn conn_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    /// Open a writable private Delta with an immutable Base attached behind
    /// one set of TEMP views. Existing read queries continue to address the
    /// ordinary table names; writes must explicitly target `main.<table>`.
    pub fn open_overlay(
        base_path: &Path,
        delta_path: &Path,
        visibility: &crate::VisibilityIndex,
    ) -> Result<Self> {
        Self::open_overlay_with(
            base_path,
            delta_path,
            visibility,
            OpenOptions::query_writer(),
        )
    }

    /// Open an immutable Base and private Delta for the query hot path.
    /// TEMP tables and views remain writable even though the persisted Delta
    /// connection is read-only, avoiding migrations and write-path PRAGMAs on
    /// every command invocation.
    pub fn open_overlay_read_only(
        base_path: &Path,
        delta_path: &Path,
        visibility: &crate::VisibilityIndex,
    ) -> Result<Self> {
        Self::open_overlay_with(base_path, delta_path, visibility, OpenOptions::read_only())
    }

    fn open_overlay_with(
        base_path: &Path,
        delta_path: &Path,
        visibility: &crate::VisibilityIndex,
        options: OpenOptions,
    ) -> Result<Self> {
        Self::open_with(delta_path, options)?.attach_overlay(base_path, visibility)
    }

    /// Attach an immutable Base to an already-open Delta. Query callers use
    /// this after reading the persisted visibility from the same read-only
    /// connection, avoiding a second SQLite open on every overlay command.
    pub fn attach_overlay(
        mut self,
        base_path: &Path,
        visibility: &crate::VisibilityIndex,
    ) -> Result<Self> {
        // Pre-v17 read-only Delta readers have no override rows yet. Empty
        // indexed TEMP tables preserve reads until the next writer migrates.
        for (table, column) in [
            ("definition_identity_overrides", "qualified_name"),
            ("js_ts_reference_override_files", "file_path"),
        ] {
            let present: i64 = self.conn.query_row(
                "SELECT COUNT(*) FROM main.sqlite_master WHERE name=?1",
                [table],
                |row| row.get(0),
            )?;
            if present == 0 {
                self.conn.execute_batch(&format!("CREATE TEMP TABLE {table}(project TEXT NOT NULL, {column} TEXT NOT NULL, PRIMARY KEY(project,{column}));"))?;
            }
        }
        // Indexed TEMP facts keep schema17 Base IDs and vectors immutable.
        self.conn.execute_batch(
            "CREATE TEMP TABLE base_node_span_overrides (
                project TEXT NOT NULL,node_id INTEGER NOT NULL,qualified_name TEXT NOT NULL,
                old_start_line INTEGER NOT NULL,old_end_line INTEGER NOT NULL,
                start_line INTEGER NOT NULL,end_line INTEGER NOT NULL,
                PRIMARY KEY(project,node_id));
             INSERT INTO base_node_span_overrides
             SELECT json_extract(j.value,'$[0]'),json_extract(j.value,'$[1]'),json_extract(j.value,'$[2]'),
                    json_extract(j.value,'$[3]'),json_extract(j.value,'$[4]'),json_extract(j.value,'$[5]'),json_extract(j.value,'$[6]')
             FROM main.schema_meta m,json_each(m.value) j
             WHERE m.key='greppy.base_node_span_overrides.v1';"
        )?;
        let base_uri = sqlite_read_only_uri(base_path)?;
        self.conn
            .execute("ATTACH DATABASE ?1 AS greppy_base", [base_uri])?;
        self.conn.execute_batch(
            "CREATE TEMP TABLE greppy_hidden_paths (
                 path TEXT PRIMARY KEY
             ) WITHOUT ROWID;",
        )?;
        if visibility.changed_count() != 0 {
            let tx = self.conn.transaction()?;
            {
                let mut insert = tx.prepare("INSERT INTO greppy_hidden_paths(path) VALUES (?1)")?;
                for path in visibility.dirty_paths().chain(visibility.deleted_paths()) {
                    insert.execute([path])?;
                }
            }
            tx.commit()?;
        }
        self.conn.execute_batch(OVERLAY_VIEWS_SQL)?;
        self.overlay = Some(OverlayInfo {
            base_path: base_path.to_path_buf(),
            // Optional content reuse must not add manifest/digest reads to
            // basic graph opens. Both successful validation and misses are
            // memoized for this attached immutable Base only, on first use.
            reuse_identity: std::sync::OnceLock::new(),
        });
        Ok(self)
    }

    pub fn is_overlay(&self) -> bool {
        self.overlay.is_some()
    }

    pub fn overlay_base_path(&self) -> Option<&Path> {
        self.overlay.as_ref().map(|info| info.base_path.as_path())
    }

    pub(crate) fn overlay_reuse_identity(&self) -> Option<&crate::BaseStoreIdentity> {
        let overlay = self.overlay.as_ref()?;
        overlay
            .reuse_identity
            .get_or_init(|| {
                crate::BaseStoreLayout::read_verified_graph_manifest(&overlay.base_path)
                    .ok()
                    .map(|manifest| manifest.identity)
            })
            .as_ref()
    }

    /// Run `write` in one transaction that every transaction in it joins.
    /// If one of them does not commit, or `write` fails, nothing is kept and
    /// the result is an error.
    pub fn in_one_transaction<T, E: From<Error>>(
        &mut self,
        write: impl FnOnce(&mut Self) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E> {
        if !self.conn.is_autocommit() {
            return write(self);
        }
        let run = |store: &Self, sql| store.conn.execute_batch(sql).map_err(Error::from);
        run(self, "BEGIN")?;
        self.joined.set(Some(Joined::Whole));
        let written = write(self).and_then(|value| {
            if self.joined.get() == Some(Joined::Broken) {
                return Err(Error::Store("a part of the transaction failed".into()).into());
            }
            run(self, "COMMIT")?;
            Ok(value)
        });
        self.joined.set(None);
        if written.is_err() && !self.conn.is_autocommit() {
            run(self, "ROLLBACK")?;
        }
        written
    }

    /// Begin a write transaction. Rolls back on drop if neither
    /// `commit()` nor `rollback()` is called explicitly.
    pub fn transaction(&mut self) -> Result<Transaction<'_>> {
        let tx = if self.joined.get().is_some() {
            // A savepoint per call would cost more than what is written: the
            // journal of all statements in it is walked after each of them.
            WriteScope::Part(Part {
                conn: &self.conn,
                joined: &self.joined,
                complete: false,
            })
        } else if self.conn.is_autocommit() {
            WriteScope::Transaction(self.conn.transaction()?)
        } else {
            WriteScope::Savepoint(self.conn.savepoint()?)
        };
        Ok(Transaction { tx })
    }
}

fn sqlite_read_only_uri(path: &Path) -> Result<String> {
    let absolute = std::path::absolute(path).map_err(|error| Error::Io {
        context: format!("resolve immutable Base path {}", path.display()),
        source: error,
    })?;
    let raw = absolute.to_str().ok_or_else(|| {
        Error::Store(format!(
            "immutable Base path is not valid UTF-8: {}",
            absolute.display()
        ))
    })?;
    let mut encoded = String::with_capacity(raw.len() + 32);
    for character in raw.chars() {
        match character {
            '%' => encoded.push_str("%25"),
            '?' => encoded.push_str("%3F"),
            '#' => encoded.push_str("%23"),
            ' ' => encoded.push_str("%20"),
            _ => encoded.push(character),
        }
    }
    Ok(format!("file:{encoded}?mode=ro&immutable=1"))
}

/// Base ids are negated while Delta ids remain positive. SQLite AUTOINCREMENT
/// starts at one, so the two namespaces cannot collide.
const OVERLAY_VIEWS_SQL: &str = r#"
CREATE TEMP VIEW projects AS
SELECT * FROM main.projects
UNION ALL
SELECT b.* FROM greppy_base.projects b
WHERE NOT EXISTS (SELECT 1 FROM main.projects d WHERE d.name = b.name);

CREATE TEMP VIEW nodes AS
SELECT * FROM main.nodes
UNION ALL
SELECT -b.id AS id, b.project, b.label, b.name, b.qualified_name,
       b.file_path, COALESCE(s.start_line,b.start_line),
       COALESCE(s.end_line,b.end_line), b.properties
FROM greppy_base.nodes b
LEFT JOIN base_node_span_overrides s ON s.project=b.project AND s.node_id=b.id
 AND s.qualified_name=b.qualified_name AND s.old_start_line=b.start_line
 AND s.old_end_line=b.end_line
WHERE NOT EXISTS (
    SELECT 1 FROM definition_identity_overrides q
    WHERE q.project = b.project AND q.qualified_name = b.qualified_name
)
AND NOT EXISTS (
    SELECT 1 FROM greppy_hidden_paths h WHERE h.path = b.file_path
)
AND NOT EXISTS (
    SELECT 1 FROM main.nodes d
    WHERE d.project = b.project AND d.qualified_name = b.qualified_name
);

CREATE TEMP VIEW raw_edges AS
SELECT * FROM main.raw_edges
UNION ALL
SELECT -b.id AS id, b.project, b.file_path, b.source_qname,
       b.target_qname, b.edge_type, b.properties
FROM greppy_base.raw_edges b
WHERE NOT EXISTS (
    SELECT 1 FROM js_ts_reference_override_files f
    WHERE f.project = b.project AND f.file_path = b.file_path
)
AND NOT EXISTS (
    SELECT 1 FROM greppy_hidden_paths h WHERE h.path = b.file_path
)
AND NOT (b.edge_type IN ('USAGE','CALLS') AND EXISTS (
 SELECT 1 FROM main.schema_meta m, json_each(CASE WHEN json_valid(m.value) THEN m.value ELSE '[]' END) f
 WHERE m.key=CASE b.edge_type WHEN 'CALLS' THEN 'greppy.js_ts_caller_override_files.' ELSE 'greppy.js_ts_usage_override_files.' END || b.project AND f.value=b.file_path
))
AND NOT (b.edge_type IN ('USAGE', 'CALLS') AND EXISTS (
    SELECT 1 FROM main.schema_meta m, json_each(CASE WHEN json_valid(m.value) THEN m.value ELSE '[]' END) f
    WHERE m.key = CASE b.edge_type WHEN 'CALLS' THEN 'greppy.rust_caller_override_files.' ELSE 'greppy.rust_usage_override_files.' END || b.project AND f.value = b.file_path
))
UNION ALL
SELECT -2305843009213693951 + row_number() OVER (ORDER BY m.key, CAST(r.key AS INTEGER)) AS id,
       substr(m.key, length('greppy.js_ts_usage_override_rows.') + 1) AS project,
       json_extract(r.value, '$.file_path') AS file_path,
       json_extract(r.value, '$.source_qname') AS source_qname,
       json_extract(r.value, '$.target_qname') AS target_qname,
       'USAGE' AS edge_type, json_extract(r.value, '$.properties') AS properties
FROM main.schema_meta m, json_each(CASE WHEN json_valid(m.value) THEN m.value ELSE '[]' END) r
WHERE substr(m.key, 1, length('greppy.js_ts_usage_override_rows.')) = 'greppy.js_ts_usage_override_rows.'
  AND NOT EXISTS (
      SELECT 1 FROM greppy_hidden_paths h WHERE h.path = json_extract(r.value, '$.file_path')
  )
UNION ALL
SELECT -1152921504606846975 + row_number() OVER (ORDER BY m.key, CAST(r.key AS INTEGER)) AS id,
       substr(m.key, length('greppy.js_ts_caller_override_rows.') + 1) AS project,
       json_extract(r.value, '$.file_path') AS file_path,
       json_extract(r.value, '$.source_qname') AS source_qname,
       json_extract(r.value, '$.target_qname') AS target_qname,
       'CALLS' AS edge_type, json_extract(r.value, '$.properties') AS properties
FROM main.schema_meta m, json_each(CASE WHEN json_valid(m.value) THEN m.value ELSE '[]' END) r
WHERE substr(m.key, 1, length('greppy.js_ts_caller_override_rows.')) = 'greppy.js_ts_caller_override_rows.'
  AND NOT EXISTS (
      SELECT 1 FROM greppy_hidden_paths h WHERE h.path = json_extract(r.value, '$.file_path')
  )
UNION ALL
SELECT -9223372036854775807 + row_number() OVER (ORDER BY m.key, CAST(r.key AS INTEGER)) AS id,
       substr(m.key, length('greppy.rust_usage_override_rows.') + 1) AS project,
       json_extract(r.value, '$.file_path') AS file_path,
       json_extract(r.value, '$.source_qname') AS source_qname,
       json_extract(r.value, '$.target_qname') AS target_qname,
       'USAGE' AS edge_type, json_extract(r.value, '$.properties') AS properties
FROM main.schema_meta m, json_each(CASE WHEN json_valid(m.value) THEN m.value ELSE '[]' END) r
WHERE substr(m.key, 1, length('greppy.rust_usage_override_rows.')) = 'greppy.rust_usage_override_rows.'
  AND NOT EXISTS (
      SELECT 1 FROM greppy_hidden_paths h WHERE h.path = json_extract(r.value, '$.file_path')
  )
UNION ALL
SELECT -4611686018427387903 + row_number() OVER (ORDER BY m.key, CAST(r.key AS INTEGER)) AS id,
       substr(m.key, length('greppy.rust_caller_override_rows.') + 1) AS project,
       json_extract(r.value, '$.file_path') AS file_path,
       json_extract(r.value, '$.source_qname') AS source_qname,
       json_extract(r.value, '$.target_qname') AS target_qname,
       'CALLS' AS edge_type, json_extract(r.value, '$.properties') AS properties
FROM main.schema_meta m, json_each(CASE WHEN json_valid(m.value) THEN m.value ELSE '[]' END) r
WHERE substr(m.key, 1, length('greppy.rust_caller_override_rows.')) = 'greppy.rust_caller_override_rows.'
  AND NOT EXISTS (
      SELECT 1 FROM greppy_hidden_paths h WHERE h.path = json_extract(r.value, '$.file_path')
  );

CREATE TEMP VIEW edges AS
SELECT d.id, d.project, visible_source.id AS source_id,
       visible_target.id AS target_id, d.edge_type, d.properties,
       json_extract(d.properties, '$.url_path') AS url_path_gen
FROM main.overlay_edges d
JOIN nodes visible_source
  ON visible_source.project = d.project
 AND visible_source.qualified_name = d.source_qualified_name
JOIN nodes visible_target
  ON visible_target.project = d.project
 AND visible_target.qualified_name = d.target_qualified_name
UNION ALL
SELECT -e.id AS id, e.project, visible_source.id AS source_id,
       visible_target.id AS target_id, e.edge_type, e.properties,
       e.url_path_gen
FROM greppy_base.edges e
JOIN greppy_base.nodes base_source ON base_source.id = e.source_id
JOIN greppy_base.nodes base_target ON base_target.id = e.target_id
JOIN nodes visible_source
  ON visible_source.project = base_source.project
 AND visible_source.qualified_name = base_source.qualified_name
JOIN nodes visible_target
  ON visible_target.project = base_target.project
 AND visible_target.qualified_name = base_target.qualified_name
WHERE NOT EXISTS (
    SELECT 1 FROM js_ts_reference_override_files f
    WHERE f.project = e.project AND f.file_path = base_source.file_path
)
AND NOT EXISTS (
    SELECT 1 FROM greppy_hidden_paths h WHERE h.path = base_source.file_path
)
AND NOT (e.edge_type IN ('USAGE','CALLS') AND EXISTS (
 SELECT 1 FROM main.schema_meta m, json_each(CASE WHEN json_valid(m.value) THEN m.value ELSE '[]' END) f
 WHERE m.key=CASE e.edge_type WHEN 'CALLS' THEN 'greppy.js_ts_caller_override_files.' ELSE 'greppy.js_ts_usage_override_files.' END || e.project AND f.value=base_source.file_path
))
AND NOT (e.edge_type IN ('USAGE', 'CALLS') AND EXISTS (
    SELECT 1 FROM main.schema_meta m, json_each(CASE WHEN json_valid(m.value) THEN m.value ELSE '[]' END) f
    WHERE m.key = CASE e.edge_type WHEN 'CALLS' THEN 'greppy.rust_caller_override_files.' ELSE 'greppy.rust_usage_override_files.' END || e.project AND f.value = base_source.file_path
))
AND NOT EXISTS (
    SELECT 1 FROM main.overlay_edges d
    WHERE d.project = e.project
      AND d.source_qualified_name = base_source.qualified_name
      AND d.target_qualified_name = base_target.qualified_name
      AND d.edge_type = e.edge_type
);

CREATE TEMP VIEW file_state AS
SELECT * FROM main.file_state
UNION ALL
SELECT b.* FROM greppy_base.file_state b
WHERE NOT EXISTS (
    SELECT 1 FROM greppy_hidden_paths h WHERE h.path = b.rel_path
);

CREATE TEMP VIEW file_content AS
SELECT * FROM main.file_content
UNION ALL
SELECT -b.id AS id, b.project, b.rel_path, b.line, b.snippet, b.file_path
FROM greppy_base.file_content b
WHERE NOT EXISTS (
    SELECT 1 FROM greppy_hidden_paths h WHERE h.path = b.file_path
);

CREATE TEMP VIEW vector_embeddings AS
SELECT * FROM main.vector_embeddings
UNION ALL
SELECT -b.id AS id, b.project, b.model_id, b.prompt_version, b.task,
       CASE WHEN b.node_id IS NULL THEN NULL ELSE -b.node_id END AS node_id,
       b.chunk_idx, b.qualified_name, b.file_path, b.start_line, b.end_line,
       b.content_sha256, b.graph_generation, b.dim, b.vector_norm,
       b.vector, b.created_at, b.vector_i8, b.i8_scale
FROM greppy_base.vector_embeddings b
WHERE NOT EXISTS (
    SELECT 1 FROM main.vector_embeddings d
    WHERE d.project = b.project AND d.model_id = b.model_id
      AND d.prompt_version = b.prompt_version AND d.task = b.task
      AND d.qualified_name = b.qualified_name AND d.chunk_idx = b.chunk_idx
      AND d.content_sha256 = b.content_sha256
)
AND NOT EXISTS (
    SELECT 1 FROM definition_identity_overrides q
    WHERE q.project = b.project AND q.qualified_name = b.qualified_name
)
AND NOT EXISTS (
    SELECT 1 FROM greppy_hidden_paths h WHERE h.path = b.file_path
);

CREATE TEMP VIEW provider_state AS
SELECT * FROM main.provider_state
UNION ALL
SELECT b.* FROM greppy_base.provider_state b
WHERE NOT EXISTS (
    SELECT 1 FROM main.provider_state d
    WHERE d.project = b.project AND d.language = b.language
);

CREATE TEMP VIEW index_skips AS
SELECT * FROM main.index_skips
UNION ALL
SELECT b.* FROM greppy_base.index_skips b
WHERE NOT EXISTS (
    SELECT 1 FROM greppy_hidden_paths h WHERE h.path = b.rel_path
);

CREATE TEMP VIEW file_identity AS
SELECT * FROM main.file_identity
UNION ALL
SELECT b.* FROM greppy_base.file_identity b
WHERE NOT EXISTS (
    SELECT 1 FROM greppy_hidden_paths h WHERE h.path = b.rel_path
);

CREATE TEMP VIEW workspace_state AS
SELECT * FROM main.workspace_state
UNION ALL
SELECT b.* FROM greppy_base.workspace_state b
WHERE NOT EXISTS (
    SELECT 1 FROM main.workspace_state d WHERE d.root_path = b.root_path
);
"#;

fn workspace_lifecycle_for_path(
    path: &Path,
    nonblocking: bool,
) -> Result<Option<greppy_core::cache::FileLock>> {
    let Some(parent) = path.parent() else {
        return Ok(None);
    };
    let Ok(manifest) = greppy_core::cache::read_store_manifest(parent) else {
        return Ok(None);
    };
    let lease = greppy_core::cache::acquire_workspace_lifecycle(
        &manifest.canonical_root,
        greppy_core::cache::LockMode::Shared,
        nonblocking,
    )
    .map_err(|source| Error::Io {
        context: format!("acquire lifecycle lease for {}", path.display()),
        source,
    })?;
    if lease.is_none() {
        return Err(Error::Lock(format!(
            "workspace index lifecycle is busy for {}; retry this query after the active maintenance operation finishes",
            manifest.canonical_root.display()
        )));
    }
    Ok(lease)
}

/// A write transaction. Use `Store::transaction()` to acquire.
pub struct Transaction<'a> {
    tx: WriteScope<'a>,
}

enum WriteScope<'a> {
    Transaction(rusqlite::Transaction<'a>),
    Savepoint(rusqlite::Savepoint<'a>),
    Part(Part<'a>),
}

/// What [`Store::in_one_transaction`] knows about the transactions in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Joined {
    Whole,
    Broken,
}

/// A transaction that is part of a larger one.
struct Part<'a> {
    conn: &'a Connection,
    joined: &'a std::cell::Cell<Option<Joined>>,
    complete: bool,
}

impl Drop for Part<'_> {
    fn drop(&mut self) {
        if !self.complete {
            self.joined.set(Some(Joined::Broken));
        }
    }
}

impl<'a> Transaction<'a> {
    pub fn commit(self) -> Result<()> {
        match self.tx {
            WriteScope::Transaction(tx) => tx.commit(),
            WriteScope::Savepoint(tx) => tx.commit(),
            WriteScope::Part(mut part) => {
                part.complete = true;
                Ok(())
            }
        }
        .map_err(Error::Sqlite)
    }

    pub fn rollback(self) -> Result<()> {
        match self.tx {
            WriteScope::Transaction(tx) => tx.rollback(),
            WriteScope::Savepoint(mut tx) => tx.rollback(),
            WriteScope::Part(_) => Ok(()),
        }
        .map_err(Error::Sqlite)
    }

    /// Borrow the underlying rusqlite transaction. Crate-internal.
    pub(crate) fn raw(&self) -> &rusqlite::Connection {
        match &self.tx {
            WriteScope::Transaction(tx) => tx,
            WriteScope::Savepoint(tx) => tx,
            WriteScope::Part(part) => part.conn,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redundant_indexes_are_neither_made_nor_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("graph.db");
        let made = |store: &Store| {
            let mut all = store
                .conn()
                .prepare("SELECT name FROM sqlite_master WHERE type='index' ORDER BY name")
                .unwrap();
            let names = all.query_map([], |row| row.get::<_, String>(0)).unwrap();
            names.collect::<rusqlite::Result<Vec<_>>>().unwrap()
        };
        let fresh = {
            let store = Store::open(&path).unwrap();
            let fresh = made(&store);
            // As earlier versions left it.
            store
                .conn()
                .execute_batch(
                    "CREATE INDEX idx_edges_source ON edges(source_id, edge_type);
                     CREATE INDEX idx_edges_url_path ON edges(project, url_path_gen);
                     CREATE INDEX idx_raw_edges_project ON raw_edges(project);
                     CREATE INDEX idx_file_state_project ON file_state(project);",
                )
                .unwrap();
            fresh
        };
        let store = Store::open(&path).unwrap();
        assert_eq!(made(&store).len(), fresh.len() + 4);
        store.drop_redundant_indexes().unwrap();
        assert_eq!(made(&store), fresh);
        assert_eq!(store.schema_version().unwrap(), migrate::CURRENT_VERSION);
        // Each lookup still has an index that begins with what it asks for.
        for (query, index) in [
            (
                "SELECT 1 FROM edges WHERE source_id=1 AND edge_type='CALLS'",
                "sqlite_autoindex_edges_1",
            ),
            (
                "SELECT 1 FROM edges WHERE target_id=1 AND edge_type='CALLS'",
                "idx_edges_target",
            ),
            (
                "SELECT 1 FROM edges WHERE project='p' AND source_id=1 AND edge_type='CALLS'",
                "idx_edges_source_type",
            ),
            (
                "SELECT 1 FROM raw_edges WHERE project='p'",
                "idx_raw_edges_file",
            ),
            (
                "SELECT 1 FROM file_state WHERE project='p'",
                "sqlite_autoindex_file_state_1",
            ),
        ] {
            let plan: String = store
                .conn()
                .query_row(&format!("EXPLAIN QUERY PLAN {query}"), [], |row| row.get(3))
                .unwrap();
            assert!(plan.contains(index), "{query}: {plan}");
        }
    }

    #[test]
    fn transactions_join_one_and_fail_as_one() {
        let mut store = Store::open_memory().unwrap();
        let write = |store: &mut Store, name: &str, commit: bool| {
            let tx = store.transaction().unwrap();
            tx.raw()
                .execute(
                    "INSERT INTO projects(name,indexed_at,root_path) VALUES(?1,'','')",
                    [name],
                )
                .unwrap();
            if commit {
                tx.commit().unwrap();
            }
        };
        let projects = |store: &Store| -> i64 {
            store
                .conn()
                .query_row("SELECT COUNT(*) FROM projects", [], |row| row.get(0))
                .unwrap()
        };

        store
            .in_one_transaction(|store| -> Result<()> {
                write(store, "a", true);
                write(store, "b", true);
                Ok(())
            })
            .unwrap();
        assert_eq!(projects(&store), 2);

        // A part that was dropped fails the whole, also when nobody said so.
        let failed = store.in_one_transaction(|store| -> Result<()> {
            write(store, "c", true);
            write(store, "d", false);
            Ok(())
        });
        assert!(failed.is_err());
        assert_eq!(projects(&store), 2);

        // And the store is as usable as before.
        write(&mut store, "e", false);
        assert_eq!(projects(&store), 2);
        write(&mut store, "e", true);
        assert_eq!(projects(&store), 3);
    }

    #[test]
    fn a_read_only_uri_keeps_every_letter_of_the_path() {
        assert_eq!(
            sqlite_read_only_uri(Path::new("/home/Jörg/Büro 1/100%/a#b?/数据.db")).unwrap(),
            "file:/home/Jörg/Büro%201/100%25/a%23b%3F/数据.db?mode=ro&immutable=1"
        );
    }

    #[test]
    fn read_only_open_refuses_held_lifecycle_and_recovers_after_release() {
        let root = tempfile::tempdir().unwrap();
        let store_dir = greppy_core::cache::ensure_workspace_store(root.path()).unwrap();
        let path = store_dir.join("graph.db");
        drop(Store::open(&path).unwrap());
        let exclusive = greppy_core::cache::acquire_workspace_lifecycle(
            root.path(),
            greppy_core::cache::LockMode::Exclusive,
            false,
        )
        .unwrap()
        .unwrap();
        let error = Store::open_with(&path, OpenOptions::read_only()).unwrap_err();
        assert!(matches!(&error, Error::Lock(message) if message.contains("retry this query")));
        let core_error: greppy_core::Error = error.into();
        assert!(matches!(core_error, greppy_core::Error::Lock(_)));
        drop(exclusive);
        drop(Store::open_with(&path, OpenOptions::read_only()).unwrap());
        std::fs::remove_dir_all(store_dir).unwrap();
    }

    #[test]
    fn read_only_pre_override_schema_overlay_stays_readable_until_writer_upgrade() {
        let scratch = tempfile::tempdir().unwrap();
        let base_path = scratch.path().join("base.db");
        let delta_path = scratch.path().join("delta.db");
        drop(Store::open(&base_path).unwrap());
        {
            let delta = Store::open(&delta_path).unwrap();
            delta.conn().execute_batch("DROP TABLE definition_identity_overrides; DROP TABLE js_ts_reference_override_files; UPDATE schema_meta SET value='16' WHERE key='schema_version';").unwrap();
        }
        let overlay = Store::open_overlay_read_only(
            &base_path,
            &delta_path,
            &crate::VisibilityIndex::default(),
        )
        .unwrap();
        assert!(
            overlay
                .overlay
                .as_ref()
                .unwrap()
                .reuse_identity
                .get()
                .is_none(),
            "basic overlay open eagerly validated optional content reuse"
        );
        assert!(overlay.list_nodes("p", "", "", 0, 10).unwrap().is_empty());
        assert!(
            overlay
                .overlay
                .as_ref()
                .unwrap()
                .reuse_identity
                .get()
                .is_none(),
            "ordinary graph read validated optional content reuse"
        );
        assert!(overlay.overlay_reuse_identity().is_none());
        assert!(
            overlay
                .overlay
                .as_ref()
                .unwrap()
                .reuse_identity
                .get()
                .is_some(),
            "failed optional validation was not memoized"
        );
        assert!(overlay.overlay_reuse_identity().is_none());
        assert_eq!(overlay.schema_version().unwrap(), 16);
        drop(overlay);
        let upgraded = Store::open(&delta_path).unwrap();
        assert_eq!(
            upgraded.schema_version().unwrap(),
            crate::migrate::CURRENT_VERSION
        );
    }

    #[test]
    fn open_memory_creates_db_with_schema() {
        let s = Store::open_memory().unwrap();
        // Schema is at CURRENT_VERSION after migrations run.
        assert_eq!(s.schema_version().unwrap(), crate::migrate::CURRENT_VERSION);
    }

    #[test]
    fn integrity_check_passes_on_fresh_db() {
        let s = Store::open_memory().unwrap();
        s.integrity_check().unwrap();
    }

    #[test]
    fn open_persistent_path_round_trip() {
        let tmp = tempdir_via_env();
        let path = tmp.join("test.db");
        {
            let s = Store::open(&path).unwrap();
            assert_eq!(s.schema_version().unwrap(), crate::migrate::CURRENT_VERSION);
        }
        let s2 = Store::open(&path).unwrap();
        assert_eq!(
            s2.schema_version().unwrap(),
            crate::migrate::CURRENT_VERSION
        );
        s2.integrity_check().unwrap();
    }

    #[test]
    fn read_only_overlay_can_build_temp_views_but_not_mutate_delta() {
        let tmp = tempdir_via_env();
        let base_path = tmp.join("base.db");
        let delta_path = tmp.join("delta.db");
        drop(Store::open(&base_path).unwrap());
        drop(Store::open(&delta_path).unwrap());

        let delta = Store::open_with(&delta_path, OpenOptions::read_only()).unwrap();
        let store = delta
            .attach_overlay(&base_path, &crate::VisibilityIndex::default())
            .unwrap();
        let projects: i64 = store
            .conn()
            .query_row("SELECT COUNT(*) FROM projects", [], |row| row.get(0))
            .unwrap();
        assert_eq!(projects, 0);
        assert!(store
            .conn()
            .execute("DELETE FROM main.projects", [])
            .is_err());
    }

    fn tempdir_via_env() -> std::path::PathBuf {
        let base = std::env::temp_dir();
        let unique = format!(
            "greppy-store-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let p = base.join(unique);
        std::fs::create_dir_all(&p).unwrap();
        p
    }
}
