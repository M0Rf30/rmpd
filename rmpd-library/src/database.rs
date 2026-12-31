// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

use camino::Utf8PathBuf;
use icu_collator::{CollatorBorrowed, CollatorPreferences};
use rmpd_core::error::{Result, RmpdError};
use rmpd_core::song::{Song, intern_tag_key};
use rmpd_core::tag::tag_fallback_chain;
use rmpd_core::time::system_time_to_unix_secs;
use rusqlite::{Connection, OptionalExtension, Row, functions::FunctionFlags, params};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

/// Compare two optional strings using ICU root-locale collation: None sorts before Some.
/// Matches MPD's compare_utf8_string() + IcuCollate() behaviour.
fn icu_cmp_opt(col: &CollatorBorrowed<'_>, a: Option<&str>, b: Option<&str>) -> Ordering {
    match (a, b) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (Some(a), Some(b)) => col.compare(a, b),
    }
}

/// Sort comparator matching MPD's song_cmp: Album (ICU, None-first) → Disc → Track → Filename (ICU).
/// Extracted so both `list_directory` and `walk_dir` share the same closure body.
fn song_cmp(a: &Song, b: &Song, col: &CollatorBorrowed<'_>) -> Ordering {
    let album_ord = icu_cmp_opt(col, a.tag("album"), b.tag("album"));
    if album_ord != Ordering::Equal {
        return album_ord;
    }
    let disc_a: u32 = a.tag("disc").and_then(|v| v.parse().ok()).unwrap_or(0);
    let disc_b: u32 = b.tag("disc").and_then(|v| v.parse().ok()).unwrap_or(0);
    let disc_ord = disc_a.cmp(&disc_b);
    if disc_ord != Ordering::Equal {
        return disc_ord;
    }
    let track_a: u32 = a.tag("track").and_then(|v| v.parse().ok()).unwrap_or(0);
    let track_b: u32 = b.tag("track").and_then(|v| v.parse().ok()).unwrap_or(0);
    let track_ord = track_a.cmp(&track_b);
    if track_ord != Ordering::Equal {
        return track_ord;
    }
    let a_name = a.path.file_name().unwrap_or(a.path.as_str());
    let b_name = b.path.file_name().unwrap_or(b.path.as_str());
    col.compare(a_name, b_name)
}

/// An entry yielded during a recursive directory walk.
pub enum WalkEntry<'a> {
    /// A song file.
    Song(&'a Song),
    /// A directory (path, mtime) emitted before its contents are visited.
    Directory(&'a str, i64),
}

/// SELECT columns for song audio properties (no tags — those come from song_tags).
/// NOTE: `concat!()` only accepts string literals, not named `const` variables, so
/// `format!("{SONG_COLUMNS} ...")` is the correct form for all queries using this list.
const SONG_COLUMNS: &str = "id, path, duration, sample_rate, channels, bits_per_sample, bitrate,
     replay_gain_track_gain, replay_gain_track_peak,
     replay_gain_album_gain, replay_gain_album_peak,
     added_at, last_modified, range_start, range_end";

/// Construct a Song (without tags) from a database row.
/// Tags are loaded separately via `load_tags_for_songs`.
fn song_from_row(row: &Row<'_>) -> rusqlite::Result<Song> {
    let range_start: Option<f64> = row.get(13)?;
    let range_end: Option<f64> = row.get(14)?;
    Ok(Song {
        id: row.get::<_, i64>(0)? as u64,
        path: row.get::<_, String>(1)?.into(),
        duration: row.get::<_, Option<f64>>(2)?.map(Duration::from_secs_f64),
        sample_rate: row.get(3)?,
        channels: row.get(4)?,
        bits_per_sample: row.get(5)?,
        bitrate: row.get(6)?,
        replay_gain_track_gain: row.get(7)?,
        replay_gain_track_peak: row.get(8)?,
        replay_gain_album_gain: row.get(9)?,
        replay_gain_album_peak: row.get(10)?,
        added_at: row.get(11)?,
        last_modified: row.get(12)?,
        range: range_start.zip(range_end),
        tags: Vec::new(),
    })
}

/// Open a SQLite connection configured for rmpd: WAL journaling (lets readers
/// run concurrently with a writer), a busy timeout (writers wait under WAL
/// contention instead of erroring), and foreign-key enforcement.
fn open_connection(path: &str) -> Result<Connection> {
    let conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON;",
    )?;
    conn.create_scalar_function(
        "regexp",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            // Cache the compiled pattern on the statement (rusqlite's per-argument
            // auxiliary data) so a `=~` filter compiles the regex once instead of
            // once per candidate row.
            let saved: Option<Arc<regex::Regex>> = ctx.get_aux(0)?;
            let re = match saved {
                Some(re) => re,
                None => {
                    let pattern: String = ctx.get(0)?;
                    let re = regex::Regex::new(&pattern)
                        .map_err(|e| rusqlite::Error::UserFunctionError(Box::new(e)))?;
                    ctx.set_aux(0, re)?
                }
            };
            let text: String = ctx.get(1)?;
            Ok(re.is_match(&text))
        },
    )?;
    Ok(conn)
}

/// Half-open byte range `[lower, upper)` covering every path strictly below
/// directory `dir` (`dir/…`). `'0'` is the byte after `'/'`.
///
/// SQLite `LIKE` folds ASCII case, so `Rock/%` would also match `rock/…` on a
/// case-sensitive filesystem; the `BINARY`-collation range is case-exact, needs
/// no wildcard escaping, and can use the `UNIQUE(path)` index.
fn dir_range(dir: &str) -> (String, String) {
    let dir = dir.trim_end_matches('/');
    (format!("{dir}/"), format!("{dir}0"))
}

/// Sticker domain for songs (the only domain pre-0.24 stickers had).
pub const STICKER_TYPE_SONG: &str = "song";

/// Escape `%`, `_`, and `\` for a SQL `LIKE ... ESCAPE '\'` value and append a
/// `%` wildcard: a plain string-prefix pattern (no path-boundary semantics).
fn like_string_prefix(value: &str) -> String {
    format!(
        "{}%",
        value
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_")
    )
}

/// A pool of reusable SQLite connections.
///
/// Opening a connection per command is expensive: SQLite re-probes the
/// `-wal`/`-journal`/`-shm` sidecar files on every open, and rmpd additionally
/// re-ran schema init each time. Reusing pooled connections removes that
/// per-command cost (a chatty client otherwise pegs a core opening the DB).
#[derive(Debug)]
pub struct DbPool {
    path: String,
    idle: Mutex<Vec<Connection>>,
    max_idle: usize,
}

/// What [`Database::mirror_local_library`] changed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MirrorStats {
    pub added: usize,
    pub updated: usize,
    pub removed: usize,
}

impl MirrorStats {
    pub fn changed(&self) -> bool {
        *self != Self::default()
    }
}

/// Whether two rows for the same path carry the same metadata, as far as the
/// MPD protocol transmits it (no ReplayGain, no bitrate; durations in ms).
fn same_protocol_metadata(a: &Song, b: &Song) -> bool {
    let close = |a: Option<Duration>, b: Option<Duration>| match (a, b) {
        (Some(a), Some(b)) => a.abs_diff(b) < Duration::from_millis(1),
        (a, b) => a == b,
    };
    a.last_modified == b.last_modified
        && a.sample_rate == b.sample_rate
        && a.channels == b.channels
        && a.bits_per_sample == b.bits_per_sample
        && a.range == b.range
        && close(a.duration, b.duration)
        && a.tags == b.tags
}

impl DbPool {
    /// Create a pool for `path`, running schema migration/initialisation once.
    pub fn new(path: &str) -> Result<Arc<Self>> {
        let conn = open_connection(path)?;
        // Run migration + schema setup exactly once, on this connection.
        let db = Database {
            conn: DbConn::Direct(conn),
            hide_playlist_targets: true,
        };
        db.migrate_schema()?;
        db.init_schema()?;
        let DbConn::Direct(conn) = db.conn else {
            unreachable!("constructed as Direct above")
        };
        Ok(Arc::new(Self {
            path: path.to_owned(),
            idle: Mutex::new(vec![conn]),
            max_idle: 8,
        }))
    }

    /// Check out a connection, reusing an idle one when available.
    pub fn checkout(self: &Arc<Self>) -> Result<PooledConn> {
        let reused = self.idle.lock().unwrap_or_else(|e| e.into_inner()).pop();
        let conn = match reused {
            Some(conn) => conn,
            None => open_connection(&self.path)?,
        };
        Ok(PooledConn {
            conn: Some(conn),
            pool: Arc::clone(self),
        })
    }

    fn checkin(&self, conn: Connection) {
        let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        if idle.len() < self.max_idle {
            idle.push(conn);
        }
        // Otherwise drop the connection: the pool is already at capacity.
    }
}

/// A connection borrowed from a [`DbPool`], returned to it on drop.
#[derive(Debug)]
pub struct PooledConn {
    conn: Option<Connection>,
    pool: Arc<DbPool>,
}

impl Drop for PooledConn {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            self.pool.checkin(conn);
        }
    }
}

/// Connection backing a [`Database`]: either standalone or borrowed from a pool.
#[derive(Debug)]
enum DbConn {
    Direct(Connection),
    Pooled(PooledConn),
}

impl std::ops::Deref for DbConn {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        match self {
            DbConn::Direct(conn) => conn,
            DbConn::Pooled(pooled) => pooled.conn.as_ref().expect("pooled connection in use"),
        }
    }
}

#[derive(Debug)]
pub struct Database {
    conn: DbConn,
    /// Mirrors MPD's `hide_playlist_targets` database option (default
    /// `true`, `SimpleDatabasePlugin.cxx`): hides a song from directory
    /// listings/find/search when it is the physical file underlying
    /// embedded-cue virtual tracks (`crate::embedded_cue`) or an external
    /// `.cue`-style target -- it's still directly addressable/playable by
    /// its exact path. See `Directory::Walk`'s `song.in_playlist` check.
    hide_playlist_targets: bool,
}

impl Database {
    /// Open a standalone database connection (used by the scanner/watcher and
    /// tests). Runs schema migration/initialisation.
    pub fn open(path: &str) -> Result<Self> {
        let conn = open_connection(path)?;
        let db = Self {
            conn: DbConn::Direct(conn),
            hide_playlist_targets: true,
        };
        db.migrate_schema()?;
        db.init_schema()?;
        Ok(db)
    }

    /// Override the `hide_playlist_targets` default (see the struct doc).
    #[must_use]
    pub fn with_hide_playlist_targets(mut self, hide: bool) -> Self {
        self.hide_playlist_targets = hide;
        self
    }

    /// SQL fragment excluding a song that is itself the container of at
    /// least one embedded-cue virtual track (its own path equals a
    /// directory that holds a range-restricted child row), when
    /// `hide_playlist_targets` is enabled. `song_path_expr` is the SQL
    /// expression for the candidate song's path in the enclosing query
    /// (e.g. `"path"` or `"s.path"`).
    fn hide_playlist_targets_clause(&self, song_path_expr: &str) -> String {
        if self.hide_playlist_targets {
            format!(
                "AND NOT EXISTS (
                    SELECT 1 FROM directories d
                    JOIN songs c ON c.directory_id = d.id AND c.range_start IS NOT NULL
                    WHERE d.path = {song_path_expr}
                )"
            )
        } else {
            String::new()
        }
    }

    /// Run `f` inside a SQL transaction: commits on `Ok`, rolls back on `Err`.
    /// Callers that issue several statements per logical unit of work (e.g.
    /// a batch scan insert loop) use this instead of autocommitting once per
    /// statement.
    pub fn with_transaction<T>(&self, f: impl FnOnce(&Self) -> Result<T>) -> Result<T> {
        // IMMEDIATE takes the write lock up front: a deferred BEGIN that
        // starts with a read and then upgrades fails with SQLITE_BUSY
        // immediately (busy_timeout is not honoured for the upgrade) when
        // another connection wrote in between.
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        match f(self) {
            Ok(v) => match self.conn.execute_batch("COMMIT") {
                Ok(()) => Ok(v),
                Err(commit_err) => {
                    // A failed COMMIT (e.g. SQLITE_BUSY) leaves the transaction
                    // open; roll it back so a pooled connection is never
                    // returned to the pool mid-transaction.
                    if let Err(rollback_err) = self.conn.execute_batch("ROLLBACK") {
                        tracing::warn!(
                            error = %rollback_err,
                            "ROLLBACK failed after COMMIT error"
                        );
                    }
                    Err(commit_err.into())
                }
            },
            Err(e) => {
                if let Err(rollback_err) = self.conn.execute_batch("ROLLBACK") {
                    tracing::warn!(
                        error = %rollback_err,
                        "ROLLBACK failed after transaction error"
                    );
                }
                Err(e)
            }
        }
    }

    /// Construct a database backed by a pooled connection. The pool already ran
    /// schema setup, so this just borrows a ready connection.
    pub fn from_pool(pool: &Arc<DbPool>) -> Result<Self> {
        Ok(Self {
            conn: DbConn::Pooled(pool.checkout()?),
            hide_playlist_targets: true,
        })
    }

    /// Perform schema migrations for existing databases.
    ///   v1→v2: Remove UNIQUE(song_id, tag, value) from song_tags to allow duplicate tag values
    ///   v2→v3: Add songs.source column for remote catalog origin
    ///   v3→v4: (retired) songs_fts rebuild; the FTS index itself is dropped in v7→v8
    ///   v4→v5: Add songs.file_size column so change detection can catch a
    ///          same-mtime content swap, not just an advanced mtime
    fn migrate_schema(&self) -> Result<()> {
        // Check if song_tags already exists with the old UNIQUE constraint.
        // We detect this by looking at sqlite_master for the table definition.
        let table_sql: Option<String> = self
            .conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='song_tags'",
                [],
                |row| row.get(0),
            )
            .optional()?;

        if let Some(sql) = table_sql {
            // If the table was created with a UNIQUE constraint, migrate it.
            if sql.contains("UNIQUE") {
                // `PRAGMA foreign_keys` is a no-op inside a transaction, so toggle
                // it around one. A failure rolls back and always re-enables
                // enforcement, so `open` never returns mid-transaction or with
                // foreign keys off.
                self.conn.execute_batch("PRAGMA foreign_keys = OFF;")?;
                let migrated = self.with_transaction(|db| {
                    db.conn.execute_batch(
                        "
                        CREATE TABLE song_tags_new (
                            song_id INTEGER NOT NULL REFERENCES songs(id) ON DELETE CASCADE,
                            tag TEXT NOT NULL,
                            value TEXT NOT NULL DEFAULT ''
                        );
                        INSERT INTO song_tags_new SELECT song_id, tag, value FROM song_tags;
                        DROP TABLE song_tags;
                        ALTER TABLE song_tags_new RENAME TO song_tags;
                        -- Reset all song mtimes to 0 so the next scan re-reads tags
                        UPDATE songs SET last_modified = 0;
                        ",
                    )?;
                    Ok(())
                });
                self.conn.execute_batch("PRAGMA foreign_keys = ON;")?;
                migrated?;
            }
        }

        // v2→v3: add songs.source for remote catalog origin (NULL = local, non-NULL = "<scheme>:<name>").
        // Guard: only run ALTER when the songs table exists (it may not on a fresh DB where
        // migrate_schema runs before init_schema). On fresh DBs init_schema creates the column.
        let songs_table_exists: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='songs'",
            [],
            |r| r.get(0),
        )?;
        if songs_table_exists > 0 {
            let has_source: i64 = self.conn.query_row(
                "SELECT COUNT(*) FROM pragma_table_info('songs') WHERE name='source'",
                [],
                |r| r.get(0),
            )?;
            if has_source == 0 {
                self.conn
                    .execute("ALTER TABLE songs ADD COLUMN source TEXT", [])?;
            }
        }

        // v4→v5: add songs.file_size for change-detection (see FileInfo/scanner).
        if songs_table_exists > 0 {
            let has_file_size: i64 = self.conn.query_row(
                "SELECT COUNT(*) FROM pragma_table_info('songs') WHERE name='file_size'",
                [],
                |r| r.get(0),
            )?;
            if has_file_size == 0 {
                self.conn
                    .execute("ALTER TABLE songs ADD COLUMN file_size INTEGER", [])?;
            }
        }

        // v5→v6: add songs.range_start/range_end for embedded-cue virtual
        // tracks (see `crate::embedded_cue`). A non-NULL pair marks a local
        // row as a range-restricted slice of another song's file rather than
        // an independent audio stream; `list_local_song_paths_under` excludes
        // them from prune candidacy (they never exist as on-disk files), and
        // `sync_container_tracks`/`delete_song(s)_by_path` manage their
        // lifecycle explicitly instead.
        if songs_table_exists > 0 {
            let has_range: i64 = self.conn.query_row(
                "SELECT COUNT(*) FROM pragma_table_info('songs') WHERE name='range_start'",
                [],
                |r| r.get(0),
            )?;
            if has_range == 0 {
                self.conn
                    .execute("ALTER TABLE songs ADD COLUMN range_start REAL", [])?;
                self.conn
                    .execute("ALTER TABLE songs ADD COLUMN range_end REAL", [])?;
                // FLACs scanned by an older version never had their embedded cue sheet
                // read, and an ordinary `update` skips unchanged files. Reset their
                // modification stamp so the next scan (including startup auto-update)
                // re-reads them once, like MPD rescans after a database format change.
                self.conn.execute(
                    "UPDATE songs SET last_modified = 0
                     WHERE source IS NULL AND lower(path) LIKE '%.flac'",
                    [],
                )?;
            }
        }

        // v6→v7: stickers gain a `type` column (MPD 0.24 sticker domains:
        // song, playlist, filter, tag names) and uniqueness moves from
        // (uri, name) to (type, uri, name). SQLite cannot alter a UNIQUE
        // constraint, so rebuild the table; every pre-existing row was a song
        // sticker. Guarded on the table existing (fresh DBs get the new shape
        // from `init_schema`) and on the column being absent (idempotent).
        let stickers_exists: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='stickers'",
            [],
            |r| r.get(0),
        )?;
        if stickers_exists > 0 {
            let has_type: i64 = self.conn.query_row(
                "SELECT COUNT(*) FROM pragma_table_info('stickers') WHERE name='type'",
                [],
                |r| r.get(0),
            )?;
            if has_type == 0 {
                self.with_transaction(|db| {
                    db.conn.execute_batch(
                        "CREATE TABLE stickers_new (
                            id INTEGER PRIMARY KEY,
                            type TEXT NOT NULL DEFAULT 'song',
                            uri TEXT NOT NULL,
                            name TEXT NOT NULL,
                            value TEXT NOT NULL,
                            UNIQUE(type, uri, name)
                        );
                        INSERT INTO stickers_new (id, type, uri, name, value)
                            SELECT id, 'song', uri, name, value FROM stickers;
                        DROP TABLE stickers;
                        ALTER TABLE stickers_new RENAME TO stickers;",
                    )?;
                    Ok(())
                })?;
            }
        }

        // v7→v8: drop the unused stored-playlist tables. Stored playlists live
        // as files in `playlist_directory`; the DB copies had no callers and
        // their `song_id ON DELETE SET NULL` link would silently empty playlists
        // whenever a source resync deleted and re-inserted remote songs.
        self.conn.execute_batch(
            "DROP TABLE IF EXISTS playlist_items;
             DROP TABLE IF EXISTS playlists;",
        )?;

        // Drop the never-queried FTS index (no live command used it, yet every
        // song insert paid for it, and its contentless_delete requirement made
        // opening old databases fragile). The delete trigger goes first: it
        // references the table.
        self.conn.execute_batch(
            "DROP TRIGGER IF EXISTS songs_fts_delete;
             DROP TABLE IF EXISTS songs_fts;
             DROP TABLE IF EXISTS albums;
             DROP TABLE IF EXISTS artists;",
        )?;

        Ok(())
    }

    pub fn init_schema(&self) -> Result<()> {
        // Songs table — audio properties only, no tag columns
        self.conn.execute(
            "CREATE TABLE IF NOT EXISTS songs (
                id INTEGER PRIMARY KEY,
                path TEXT NOT NULL UNIQUE,
                directory_id INTEGER NOT NULL,
                mtime INTEGER NOT NULL,
                duration REAL,
                sample_rate INTEGER,
                channels INTEGER,
                bits_per_sample INTEGER,
                bitrate INTEGER,
                replay_gain_track_gain REAL,
                replay_gain_track_peak REAL,
                replay_gain_album_gain REAL,
                replay_gain_album_peak REAL,
                added_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
                last_modified INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
                source TEXT,
                file_size INTEGER,
                range_start REAL,
                range_end REAL,
                FOREIGN KEY (directory_id) REFERENCES directories(id)
            )",
            [],
        )?;

        // Normalized tag storage — one row per (song, tag, value) triple
        self.conn.execute(
            "CREATE TABLE IF NOT EXISTS song_tags (
                song_id INTEGER NOT NULL REFERENCES songs(id) ON DELETE CASCADE,
                tag TEXT NOT NULL,
                value TEXT NOT NULL DEFAULT ''
            )",
            [],
        )?;
        // Directories table
        self.conn.execute(
            "CREATE TABLE IF NOT EXISTS directories (
                id INTEGER PRIMARY KEY,
                path TEXT NOT NULL UNIQUE,
                parent_id INTEGER,
                mtime INTEGER NOT NULL,
                FOREIGN KEY (parent_id) REFERENCES directories(id)
            )",
            [],
        )?;

        // Key/value store for database-wide facts (e.g. `db_update`).
        self.conn.execute(
            "CREATE TABLE IF NOT EXISTS db_meta (
                key TEXT PRIMARY KEY,
                value INTEGER NOT NULL
            )",
            [],
        )?;

        // Stickers (arbitrary key-value metadata)
        self.conn.execute(
            "CREATE TABLE IF NOT EXISTS stickers (
                id INTEGER PRIMARY KEY,
                type TEXT NOT NULL DEFAULT 'song',
                uri TEXT NOT NULL,
                name TEXT NOT NULL,
                value TEXT NOT NULL,
                UNIQUE(type, uri, name)
            )",
            [],
        )?;

        // Artwork table (album art cache)
        self.conn.execute(
            "CREATE TABLE IF NOT EXISTS artwork (
                id INTEGER PRIMARY KEY,
                song_path TEXT NOT NULL,
                picture_type TEXT NOT NULL,
                mime_type TEXT NOT NULL,
                data BLOB NOT NULL,
                size INTEGER NOT NULL,
                hash TEXT NOT NULL,
                UNIQUE(song_path, picture_type),
                FOREIGN KEY (song_path) REFERENCES songs(path) ON DELETE CASCADE
            )",
            [],
        )?;

        // Remote (provider-fetched) artwork cache, keyed by album identity
        // rather than song path so every track of an album shares one entry
        // and no `songs` row is required. `data IS NULL` is a negative
        // entry, valid until `fetched_at + ttl_secs`.
        self.conn.execute(
            "CREATE TABLE IF NOT EXISTS remote_artwork (
                cache_key TEXT PRIMARY KEY,
                mime_type TEXT NOT NULL DEFAULT '',
                data BLOB,
                hash TEXT NOT NULL DEFAULT '',
                fetched_at INTEGER NOT NULL,
                ttl_secs INTEGER NOT NULL DEFAULT 0
            )",
            [],
        )?;

        // Indexes on song_tags
        self.conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_song_tags_tag_value ON song_tags(tag, value)",
            [],
        )?;
        self.conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_song_tags_song_id ON song_tags(song_id)",
            [],
        )?;

        // Indexes on songs
        self.conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_songs_directory ON songs(directory_id)",
            [],
        )?;
        self.conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_songs_source ON songs(source) WHERE source IS NOT NULL",
            [],
        )?;

        // Indexes on directories
        self.conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_directories_parent ON directories(parent_id)",
            [],
        )?;

        // Indexes on artwork
        self.conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_artwork_path ON artwork(song_path)",
            [],
        )?;
        self.conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_artwork_hash ON artwork(hash)",
            [],
        )?;

        Ok(())
    }

    /// Load tags for a single song by id.
    fn load_tags_for_song(
        &self,
        song_id: u64,
    ) -> Result<Vec<(std::borrow::Cow<'static, str>, String)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT tag, value FROM song_tags WHERE song_id = ?1 ORDER BY rowid")?;
        let tags = stmt
            .query_map(params![song_id as i64], |row| {
                let tag: String = row.get(0)?;
                let value: String = row.get(1)?;
                Ok((intern_tag_key(&tag), value))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(tags)
    }

    /// Load tags for a batch of songs in-place.
    fn load_tags_for_songs(&self, songs: &mut [Song]) -> Result<()> {
        if songs.is_empty() {
            return Ok(());
        }
        // Query tags with `IN` lists of bounded size: one unbounded list per call
        // exceeds SQLite's statement-length limit on very large libraries.
        const CHUNK: usize = 500;
        let mut rows: Vec<(i64, String, String)> = Vec::new();
        for chunk in songs.chunks(CHUNK) {
            let id_list = chunk
                .iter()
                .map(|s| s.id.to_string())
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT song_id, tag, value FROM song_tags WHERE song_id IN ({id_list}) ORDER BY song_id, rowid"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let chunk_rows = stmt
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows.extend(chunk_rows);
        }

        // Build a map of song_id -> index in songs slice
        let mut id_to_idx: Vec<(u64, usize)> =
            songs.iter().enumerate().map(|(i, s)| (s.id, i)).collect();
        id_to_idx.sort_by_key(|(id, _)| *id);

        for (song_id, tag, value) in rows {
            let sid = song_id as u64;
            if let Ok(pos) = id_to_idx.binary_search_by_key(&sid, |(id, _)| *id) {
                let idx = id_to_idx[pos].1;
                songs[idx].tags.push((intern_tag_key(&tag), value));
            }
        }
        Ok(())
    }

    pub fn add_song(&self, song: &Song) -> Result<u64> {
        self.add_song_with_size(song, None)
    }

    /// Same as [`Self::add_song`] but also records the on-disk file size,
    /// used by change detection (a same-mtime file with a different size is
    /// still stale — see `get_song_size_by_path`). `file_size` is `NULL` when
    /// unknown (e.g. tests, remote/virtual songs).
    pub fn add_song_with_size(&self, song: &Song, file_size: Option<u64>) -> Result<u64> {
        let root_path = Utf8PathBuf::from("/");
        let dir_path = song.path.parent().unwrap_or(root_path.as_path());
        let dir_id = self.get_or_create_directory(dir_path)?;

        // The upsert below keeps the row (so `artwork`'s ON DELETE CASCADE never
        // fires): drop the cached cover whenever the file changed on disk, or a
        // replaced embedded picture would be served from the cache forever.
        let new_size = file_size.map(|s| s as i64);
        let previous: Option<(i64, Option<i64>)> = self
            .conn
            .prepare_cached("SELECT last_modified, file_size FROM songs WHERE path = ?1")?
            .query_row(params![song.path.as_str()], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()?;
        if let Some((old_mtime, old_size)) = previous
            && (old_mtime != song.last_modified || old_size != new_size)
        {
            self.conn
                .prepare_cached("DELETE FROM artwork WHERE song_path = ?1")?
                .execute(params![song.path.as_str()])?;
        }

        // Insert or update the song row (audio properties only).
        // On conflict (same path): update audio props and last_modified, but preserve added_at.
        // RETURNING id avoids the extra SELECT query (SQLite >=3.43, already required).
        let song_id: u64 = self.conn.query_row(
            "INSERT INTO songs (
                path, directory_id, mtime, duration,
                sample_rate, channels, bits_per_sample, bitrate,
                replay_gain_track_gain, replay_gain_track_peak,
                replay_gain_album_gain, replay_gain_album_peak,
                last_modified, file_size, range_start, range_end
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?3, ?13, ?14, ?15)
            ON CONFLICT(path) DO UPDATE SET
                directory_id = excluded.directory_id,
                mtime = excluded.mtime,
                duration = excluded.duration,
                sample_rate = excluded.sample_rate,
                channels = excluded.channels,
                bits_per_sample = excluded.bits_per_sample,
                bitrate = excluded.bitrate,
                replay_gain_track_gain = excluded.replay_gain_track_gain,
                replay_gain_track_peak = excluded.replay_gain_track_peak,
                replay_gain_album_gain = excluded.replay_gain_album_gain,
                replay_gain_album_peak = excluded.replay_gain_album_peak,
                last_modified = excluded.mtime,
                file_size = excluded.file_size,
                range_start = excluded.range_start,
                range_end = excluded.range_end
            RETURNING id",
            params![
                song.path.as_str(),
                dir_id,
                song.last_modified,
                song.duration.map(|d| d.as_secs_f64()),
                song.sample_rate,
                song.channels,
                song.bits_per_sample,
                song.bitrate,
                song.replay_gain_track_gain,
                song.replay_gain_track_peak,
                song.replay_gain_album_gain,
                song.replay_gain_album_peak,
                new_size,
                song.range.map(|(s, _)| s),
                song.range.map(|(_, e)| e),
            ],
            |row| row.get::<_, i64>(0),
        )? as u64;

        // Delete old tags (in case of replace)
        self.conn.execute(
            "DELETE FROM song_tags WHERE song_id = ?1",
            params![song_id as i64],
        )?;

        // Insert all tags
        let mut tag_stmt = self
            .conn
            .prepare("INSERT INTO song_tags (song_id, tag, value) VALUES (?1, ?2, ?3)")?;
        for (tag, value) in &song.tags {
            tag_stmt.execute(params![song_id as i64, tag, value])?;
        }

        Ok(song_id)
    }

    /// Replace every embedded-cue virtual track (`song.range.is_some()`, see
    /// `crate::embedded_cue`) stored under `container_path` with `tracks`.
    /// Always deletes first, so a cue sheet that shrank, grew, or was removed
    /// entirely (`tracks` empty) leaves exactly `tracks` behind rather than a
    /// stale mix of both track sets. Callers are the scanner (`scan_recursive`)
    /// and the filesystem watcher's create/modify handler, both of which
    /// process one container file at a time; issues plain (non-transactional)
    /// statements so it composes with the scanner's own outer `with_transaction`
    /// batch instead of nesting a second `BEGIN`.
    pub fn sync_container_tracks(&self, container_path: &str, tracks: &[Song]) -> Result<()> {
        self.conn.execute(
            "DELETE FROM songs WHERE range_start IS NOT NULL
               AND directory_id = (SELECT id FROM directories WHERE path = ?1)",
            params![container_path],
        )?;
        if tracks.is_empty() {
            // No virtual tracks left: the container is a plain file again, so
            // its (now empty) virtual directory row must not linger.
            self.delete_directory_by_path(container_path)?;
        }
        for track in tracks {
            self.add_song_with_size(track, None)?;
        }
        Ok(())
    }

    /// Stored `(last_modified, file_size)` for change detection, from a single
    /// cached statement (`None` if no row exists; the size is `None` when it
    /// was never recorded, e.g. a pre-migration row). Cheaper than
    /// `get_song_by_path`, which also loads every tag.
    pub fn get_song_change_stamp(&self, path: &str) -> Result<Option<(i64, Option<u64>)>> {
        Ok(self
            .conn
            .prepare_cached("SELECT last_modified, file_size FROM songs WHERE path = ?1")?
            .query_row(params![path], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, Option<i64>>(1)?))
            })
            .optional()?
            .map(|(mtime, size)| (mtime, size.map(|s| s as u64))))
    }

    /// Stored file size for change detection (`None` if the song row doesn't
    /// exist or its size was never recorded, e.g. a pre-migration row).
    pub fn get_song_size_by_path(&self, path: &str) -> Result<Option<u64>> {
        Ok(self
            .conn
            .query_row(
                "SELECT file_size FROM songs WHERE path = ?1",
                params![path],
                |row| row.get::<_, Option<i64>>(0),
            )
            .optional()?
            .flatten()
            .map(|s| s as u64))
    }

    pub fn get_song(&self, id: u64) -> Result<Option<Song>> {
        let query = format!("SELECT {SONG_COLUMNS} FROM songs WHERE id = ?1");
        let song = self
            .conn
            .query_row(&query, params![id as i64], song_from_row)
            .optional()?;
        match song {
            Some(mut s) => {
                s.tags = self.load_tags_for_song(s.id)?;
                Ok(Some(s))
            }
            None => Ok(None),
        }
    }

    pub fn get_song_by_path(&self, path: &str) -> Result<Option<Song>> {
        let query = format!("SELECT {SONG_COLUMNS} FROM songs WHERE path = ?1");
        let song = self
            .conn
            .query_row(&query, params![path], song_from_row)
            .optional()?;
        match song {
            Some(mut s) => {
                s.tags = self.load_tags_for_song(s.id)?;
                Ok(Some(s))
            }
            None => Ok(None),
        }
    }

    /// Find songs whose path equals `prefix` (exact match as a song) or starts with `prefix/` (directory prefix).
    /// Returns songs sorted by path, matching MPD's behavior for `playlistadd <directory>`.
    /// An empty `prefix` is the whole library.
    pub fn find_songs_by_prefix(&self, prefix: &str) -> Result<Vec<Song>> {
        let mut songs: Vec<Song> = if prefix.is_empty() {
            let query = format!("SELECT {SONG_COLUMNS} FROM songs ORDER BY path");
            let mut stmt = self.conn.prepare(&query)?;
            stmt.query_map([], song_from_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?
        } else {
            let (lower, upper) = dir_range(prefix);
            let query = format!(
                "SELECT {SONG_COLUMNS} FROM songs
                 WHERE path = ?1 OR (path >= ?2 AND path < ?3) ORDER BY path"
            );
            let mut stmt = self.conn.prepare(&query)?;
            stmt.query_map(params![prefix, lower, upper], song_from_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        self.load_tags_for_songs(&mut songs)?;
        Ok(songs)
    }

    pub fn count_songs(&self) -> Result<u32> {
        Ok(self
            .conn
            .query_row("SELECT COUNT(*) FROM songs", [], |row| row.get(0))?)
    }

    pub fn count_artists(&self) -> Result<u32> {
        Ok(self.conn.query_row(
            "SELECT COUNT(DISTINCT value) FROM song_tags WHERE tag = 'artist' AND value != ''",
            [],
            |row| row.get(0),
        )?)
    }

    pub fn count_albums(&self) -> Result<u32> {
        Ok(self.conn.query_row(
            "SELECT COUNT(DISTINCT value) FROM song_tags WHERE tag = 'album' AND value != ''",
            [],
            |row| row.get(0),
        )?)
    }

    /// Record that the library content just changed (scan, watcher update,
    /// prune), which is what MPD's `db_update` stat reports.
    pub fn touch_db_update(&self) -> Result<()> {
        self.conn.execute(
            "INSERT INTO db_meta (key, value) VALUES ('db_update', strftime('%s', 'now'))
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [],
        )?;
        Ok(())
    }

    /// Get all database statistics.
    /// Returns (songs, artists, albums, playtime_secs, last_update). Songs
    /// and playtime count visible songs only (MPD does not count a cue/
    /// embedded-cue container alongside its tracks); `last_update` is the
    /// last `touch_db_update`, falling back to the newest `added_at` for
    /// databases that predate it.
    pub fn get_stats(&self) -> Result<(u32, u32, u32, u64, i64)> {
        let sql = format!(
            "SELECT COUNT(*), COALESCE(SUM(s.duration), 0.0) FROM songs s WHERE 1 {}",
            self.hide_playlist_targets_clause("s.path")
        );
        let (song_count, playtime): (u32, f64) = self
            .conn
            .query_row(&sql, [], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let last_update: i64 = self.conn.query_row(
            "SELECT COALESCE(
                 (SELECT value FROM db_meta WHERE key = 'db_update'),
                 (SELECT MAX(added_at) FROM songs),
                 0)",
            [],
            |row| row.get(0),
        )?;
        let artists: u32 = self.count_artists()?;
        let albums: u32 = self.count_albums()?;
        Ok((
            song_count,
            artists,
            albums,
            playtime.floor() as u64,
            last_update,
        ))
    }

    fn get_or_create_directory(&self, path: &camino::Utf8Path) -> Result<i64> {
        self.get_or_create_directory_with_mtime(path, None)
    }

    /// Get or create a directory record. `dir_mtime` is the filesystem mtime (None → use now).
    pub fn get_or_create_directory_with_mtime(
        &self,
        path: &camino::Utf8Path,
        dir_mtime: Option<i64>,
    ) -> Result<i64> {
        if let Some((id, stored_mtime)) = self
            .conn
            .query_row(
                "SELECT id, mtime FROM directories WHERE path = ?1",
                params![path.as_str()],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()?
        {
            // Keep the stored mtime tracking the filesystem so a directory's
            // `Last-Modified` in `lsinfo` doesn't freeze at first-scan time.
            if let Some(mtime) = dir_mtime
                && mtime != stored_mtime
            {
                self.conn.execute(
                    "UPDATE directories SET mtime = ?1 WHERE id = ?2",
                    params![mtime, id],
                )?;
            }
            return Ok(id);
        }
        let parent_id = if let Some(parent) = path.parent() {
            Some(self.get_or_create_directory(parent)?)
        } else {
            None
        };

        let mtime = dir_mtime.unwrap_or_else(|| system_time_to_unix_secs(SystemTime::now()));
        self.conn.execute(
            "INSERT INTO directories (path, parent_id, mtime) VALUES (?1, ?2, ?3)",
            params![path.as_str(), parent_id, mtime],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// SQL yielding one `(value, dur)` row per tag value of every song, with
    /// MPD's fallback semantics (`Song::tag_values_with_fallback`): a song's
    /// values come from the *first* tag of `chain` that has any `song_tags`
    /// row (even an empty value), and a song with no row anywhere in the chain
    /// contributes a single `''`. Songs that are the container of embedded-cue
    /// tracks are skipped when `hide_playlist_targets` is on. Parameters
    /// `?1..?n` are the chain's tag names.
    fn tag_value_rows_sql(&self, chain: &[&str]) -> String {
        let mut chosen = String::from("CASE");
        for i in 1..=chain.len() {
            chosen.push_str(&format!(
                " WHEN EXISTS (SELECT 1 FROM song_tags x WHERE x.song_id = s.id AND x.tag = ?{i}) THEN ?{i}"
            ));
        }
        chosen.push_str(" END");
        format!(
            "SELECT COALESCE(st.value, '') AS value, p.dur AS dur FROM (
                 SELECT s.id AS id, COALESCE(s.duration, 0) AS dur, {chosen} AS chosen
                 FROM songs s WHERE 1 {hide}
             ) p LEFT JOIN song_tags st ON st.song_id = p.id AND st.tag = p.chosen",
            hide = self.hide_playlist_targets_clause("s.path"),
        )
    }

    /// List unique values for any tag, with MPD-style fallback (see
    /// `tag_value_rows_sql`). Sorted bytewise (MPD keeps these in a
    /// `std::map<std::string>`), the empty value first.
    pub fn list_tag_values(&self, tag: &str) -> Result<Vec<String>> {
        let tag_lower = tag.to_lowercase();
        let chain = tag_fallback_chain(&tag_lower);
        let sql = format!(
            "SELECT DISTINCT value FROM ({}) ORDER BY value",
            self.tag_value_rows_sql(&chain)
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let values = stmt
            .query_map(rusqlite::params_from_iter(chain.iter()), |row| row.get(0))?
            .collect::<std::result::Result<Vec<String>, _>>()?;
        Ok(values)
    }

    /// `(value, occurrences, total duration in seconds)` for every value of
    /// `tag`, with the same per-song fallback, `''` and hiding semantics as
    /// [`Self::list_tag_values`]. A song with several values of the tag counts
    /// once, and adds its duration once, per value. Sorted bytewise by value.
    pub fn count_by_tag(&self, tag: &str) -> Result<Vec<(String, u64, f64)>> {
        let tag_lower = tag.to_lowercase();
        let chain = tag_fallback_chain(&tag_lower);
        let sql = format!(
            "SELECT value, COUNT(*), SUM(dur) FROM ({}) GROUP BY value ORDER BY value",
            self.tag_value_rows_sql(&chain)
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(chain.iter()), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)? as u64,
                    row.get::<_, f64>(2)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Get all songs from the database.
    /// Thin delegator to [`Self::list_all_songs`]; kept because callers in rmpd-protocol use
    /// this name. The previously-duplicated body has been removed.
    #[inline]
    pub fn get_all_songs(&self) -> Result<Vec<Song>> {
        self.list_all_songs()
    }

    pub fn find_songs(&self, tag: &str, value: &str) -> Result<Vec<Song>> {
        let tag_lower = tag.to_lowercase();
        // `file` is a pseudo-tag matching the path column, not song_tags
        if tag_lower == "file" {
            let sql = format!("SELECT {SONG_COLUMNS} FROM songs WHERE path = ?1 ORDER BY path");
            let mut stmt = self.conn.prepare(&sql)?;
            let mut songs: Vec<Song> = stmt
                .query_map(params![value], song_from_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            self.load_tags_for_songs(&mut songs)?;
            return Ok(songs);
        }
        let sql = if value.is_empty() {
            // MPD semantics: empty value matches songs with no value for this tag
            // (i.e. no song_tags row with this tag, or explicit empty-value row)
            format!(
                "SELECT {SONG_COLUMNS} FROM songs
 WHERE id NOT IN (SELECT song_id FROM song_tags WHERE tag = ?1 AND value != '')
 ORDER BY path"
            )
        } else {
            format!(
                "SELECT {SONG_COLUMNS} FROM songs
 WHERE id IN (SELECT song_id FROM song_tags WHERE tag = ?1 AND value = ?2)
 ORDER BY path"
            )
        };
        let mut stmt = self.conn.prepare(&sql)?;
        let mut songs: Vec<Song> = if value.is_empty() {
            stmt.query_map(params![tag_lower], song_from_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?
        } else {
            stmt.query_map(params![tag_lower, value], song_from_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        self.load_tags_for_songs(&mut songs)?;
        Ok(songs)
    }

    /// Find songs using filter expression. Default order (no `sort TAG`
    /// override applied by the caller) matches MPD's database tree walk —
    /// see `rmpd_core::path::compare_db_path` — not a plain path string sort.
    pub fn find_songs_filter(
        &self,
        filter_expr: &rmpd_core::filter::FilterExpression,
    ) -> Result<Vec<Song>> {
        let (where_clause, filter_params) = filter_expr.to_sql();

        let hide_clause = self.hide_playlist_targets_clause("songs.path");
        let sql = format!("SELECT {SONG_COLUMNS} FROM songs WHERE {where_clause} {hide_clause}");

        let mut stmt = self.conn.prepare(&sql)?;

        let params_refs: Vec<&dyn rusqlite::ToSql> = filter_params
            .iter()
            .map(|s| {
                let r: &dyn rusqlite::ToSql = s;
                r
            })
            .collect();

        let mut songs: Vec<Song> = stmt
            .query_map(params_refs.as_slice(), song_from_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        self.load_tags_for_songs(&mut songs)?;
        songs.sort_by(|a, b| rmpd_core::path::compare_db_path(a.path.as_str(), b.path.as_str()));
        Ok(songs)
    }

    /// Default order matches MPD's database tree walk (see
    /// `find_songs_filter`'s doc comment), not a plain path string sort.
    pub fn list_all_songs(&self) -> Result<Vec<Song>> {
        let sql = format!("SELECT {SONG_COLUMNS} FROM songs");
        let mut stmt = self.conn.prepare(&sql)?;
        let mut songs: Vec<Song> = stmt
            .query_map([], song_from_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        self.load_tags_for_songs(&mut songs)?;
        songs.sort_by(|a, b| rmpd_core::path::compare_db_path(a.path.as_str(), b.path.as_str()));
        Ok(songs)
    }

    /// Deletes a local song row. When `path` is an embedded-cue container
    /// (see `crate::embedded_cue`), also drops every virtual track stored
    /// under it (their `directory_id` resolves to `path` itself, since a
    /// container's virtual tracks live at `<path>/trackNNNN`) so deleting the
    /// physical file never leaves orphaned range rows behind, nor the
    /// container's own (now empty) virtual directory row.
    pub fn delete_song_by_path(&self, path: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM songs WHERE range_start IS NOT NULL
               AND directory_id = (SELECT id FROM directories WHERE path = ?1)",
            params![path],
        )?;
        self.conn.execute(
            "DELETE FROM songs WHERE path = ?1 AND source IS NULL",
            params![path],
        )?;
        self.delete_directory_by_path(path)?;
        self.touch_db_update()
    }

    /// Delete every local embedded-cue virtual track (`range_start` set) at or
    /// under `prefix`, as `embedded_cue_as_directory = false` requires, and
    /// return their paths. The containers' virtual directory rows are left to
    /// the empty-directory pruning that follows a scan.
    pub fn delete_local_range_tracks_under(&self, prefix: &str) -> Result<Vec<String>> {
        let (lower, upper) = dir_range(prefix);
        let mut stmt = self.conn.prepare(
            "DELETE FROM songs
             WHERE source IS NULL AND range_start IS NOT NULL
               AND (?1 = '' OR path = ?1 OR (path >= ?2 AND path < ?3))
             RETURNING path",
        )?;
        let paths = stmt
            .query_map(params![prefix, lower, upper], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(paths)
    }

    /// List the paths of every local song at or under `prefix`, ordered by path.
    ///
    /// `prefix` is a database-relative directory path (`""` means the whole
    /// library); a row matches when its path equals `prefix` or starts with
    /// `prefix/`, the same rule as `find_songs_by_prefix`, but only `path` is
    /// read — no tags are loaded. `source IS NULL` is the predicate
    /// `delete_songs_by_paths` guards its `DELETE` with, so remote catalog rows
    /// inserted by `add_source_song` are never returned. `range_start IS NULL`
    /// excludes embedded-cue virtual tracks (`crate::embedded_cue`): they have
    /// no corresponding on-disk file at their own path, so `prune_missing`
    /// would otherwise delete them every scan; their lifecycle is instead
    /// managed by `sync_container_tracks`/`delete_song(s)_by_path`.
    pub fn list_local_song_paths_under(&self, prefix: &str) -> Result<Vec<String>> {
        if prefix.is_empty() {
            let mut stmt = self.conn.prepare(
                "SELECT path FROM songs WHERE source IS NULL AND range_start IS NULL ORDER BY path",
            )?;
            let paths = stmt
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            return Ok(paths);
        }

        let (lower, upper) = dir_range(prefix);
        let mut stmt = self.conn.prepare(
            "SELECT path FROM songs
             WHERE source IS NULL AND range_start IS NULL
               AND (path = ?1 OR (path >= ?2 AND path < ?3))
             ORDER BY path",
        )?;
        let paths = stmt
            .query_map(params![prefix, lower, upper], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(paths)
    }

    /// Delete local song rows for `paths` in a single transaction.
    ///
    /// One commit for the whole batch instead of one per row, which matters when
    /// a scan prunes a large number of vanished files. Carries the same
    /// `source IS NULL` guard as `delete_song_by_path`, so remote catalog rows
    /// are never evicted. Returns the paths whose row was actually deleted, in
    /// input order, so the caller can emit one `SongDeleted` per real deletion.
    pub fn delete_songs_by_paths(&self, paths: &[String]) -> Result<Vec<String>> {
        let tx = self.conn.unchecked_transaction()?;
        let mut deleted = Vec::with_capacity(paths.len());
        {
            let mut container_stmt = tx.prepare(
                "DELETE FROM songs WHERE range_start IS NOT NULL
                   AND directory_id = (SELECT id FROM directories WHERE path = ?1)",
            )?;
            let mut stmt = tx.prepare("DELETE FROM songs WHERE path = ?1 AND source IS NULL")?;
            // The container's own virtual directory row, once its tracks are gone.
            let mut dir_stmt = tx.prepare(
                "DELETE FROM directories WHERE path = ?1 AND parent_id IS NOT NULL
                   AND NOT EXISTS (SELECT 1 FROM songs s WHERE s.directory_id = directories.id)
                   AND NOT EXISTS (SELECT 1 FROM directories c WHERE c.parent_id = directories.id)",
            )?;
            for path in paths {
                // Drop this path's own embedded-cue virtual tracks first (see
                // `delete_song_by_path`'s doc comment) so a vanished container
                // never leaves orphaned range rows behind.
                container_stmt.execute(params![path])?;
                if stmt.execute(params![path])? > 0 {
                    deleted.push(path.clone());
                    dir_stmt.execute(params![path])?;
                }
            }
        }
        if !deleted.is_empty() {
            self.touch_db_update()?;
        }
        tx.commit()?;
        Ok(deleted)
    }

    /// Make the local library exactly `songs` (and `dirs`, as `(path, mtime)`,
    /// parents first) in one transaction: the mirror of another server's
    /// database (`[database] mode = "proxy"`). Rows that did not change are
    /// left alone, so ids and cached artwork survive a resync; rows of music
    /// sources are never touched.
    ///
    /// An empty catalog over a populated one is refused: that is a server
    /// still scanning, or missing its disk, far more often than a deleted
    /// library.
    pub fn mirror_local_library(
        &self,
        songs: &[Song],
        dirs: &[(String, i64)],
    ) -> Result<MirrorStats> {
        self.with_transaction(|db| {
            let mut existing: Vec<Song> = db
                .conn
                .prepare(&format!(
                    "SELECT {SONG_COLUMNS} FROM songs WHERE source IS NULL ORDER BY id"
                ))?
                .query_map([], song_from_row)?
                .collect::<std::result::Result<_, _>>()?;
            if songs.is_empty() && !existing.is_empty() {
                return Err(RmpdError::Library(format!(
                    "the server returned an empty database; keeping {} songs",
                    existing.len()
                )));
            }
            db.load_tags_for_songs(&mut existing)?;
            let mut existing: HashMap<String, Song> = existing
                .into_iter()
                .map(|s| (s.path.as_str().to_owned(), s))
                .collect();
            let source_paths: HashSet<String> = db
                .conn
                .prepare("SELECT path FROM songs WHERE source IS NOT NULL")?
                .query_map([], |row| row.get(0))?
                .collect::<std::result::Result<_, _>>()?;

            let mut stats = MirrorStats::default();
            for (path, mtime) in dirs {
                db.get_or_create_directory_with_mtime(
                    path.as_str().into(),
                    (*mtime > 0).then_some(*mtime),
                )?;
            }
            for song in songs {
                if source_paths.contains(song.path.as_str()) {
                    continue;
                }
                match existing.remove(song.path.as_str()) {
                    Some(old) if same_protocol_metadata(&old, song) => continue,
                    Some(_) => stats.updated += 1,
                    None => stats.added += 1,
                }
                // No file has size 0: if this database is ever scanned
                // locally again, the scan re-reads the file and fills in what
                // the protocol lacks (ReplayGain, bitrate).
                let id = db.add_song_with_size(song, Some(0))?;
                if song.added_at > 0 {
                    db.conn
                        .prepare_cached("UPDATE songs SET added_at = ?1 WHERE id = ?2")?
                        .execute(params![song.added_at, id as i64])?;
                }
            }
            for path in existing.keys() {
                stats.removed += db
                    .conn
                    .prepare_cached("DELETE FROM songs WHERE path = ?1 AND source IS NULL")?
                    .execute(params![path])?;
            }

            let kept: HashSet<&str> = dirs.iter().map(|(path, _)| path.as_str()).collect();
            // Deleting a leaf can leave its parent empty: repeat until stable.
            loop {
                let stale: Vec<String> = db
                    .list_empty_directory_paths()?
                    .into_iter()
                    .filter(|path| !kept.contains(path.as_str()))
                    .collect();
                if stale.is_empty() {
                    break;
                }
                for path in &stale {
                    db.delete_directory_by_path(path)?;
                }
            }
            if stats.changed() {
                db.touch_db_update()?;
            }
            Ok(stats)
        })
    }

    /// Delete the tracks of external cue sheets (`<sheet>.cue/trackNNNN`) that
    /// [`Self::mirror_local_library`] copied from an MPD server. A local scan
    /// never creates such rows, so it would never remove them either.
    pub fn remove_mirrored_cue_sheets(&self) -> Result<usize> {
        self.with_transaction(|db| {
            let sheets: Vec<String> = db
                .conn
                .prepare(
                    "SELECT DISTINCT d.path FROM directories d
                       JOIN songs s ON s.directory_id = d.id
                      WHERE s.source IS NULL AND s.range_start IS NOT NULL
                        AND d.path LIKE '%.cue'",
                )?
                .query_map([], |row| row.get(0))?
                .collect::<std::result::Result<_, _>>()?;
            for sheet in &sheets {
                db.conn.execute(
                    "DELETE FROM songs WHERE source IS NULL AND directory_id =
                       (SELECT id FROM directories WHERE path = ?1)",
                    params![sheet],
                )?;
                db.delete_directory_by_path(sheet)?;
            }
            if !sheets.is_empty() {
                db.touch_db_update()?;
            }
            Ok(sheets.len())
        })
    }

    /// Delete every local song row (embedded-cue virtual tracks included) and
    /// every directory row left empty, in one transaction. Remote catalog rows
    /// and the directories holding them stay. Used when local files are served
    /// from the filesystem (`[database] mode = "filesystem"`), so stale rows
    /// from an earlier scan never show up in `find`/`search`. Returns the
    /// number of songs deleted.
    pub fn clear_local_library(&self) -> Result<usize> {
        let tx = self.conn.unchecked_transaction()?;
        let deleted = tx.execute("DELETE FROM songs WHERE source IS NULL", [])?;
        // Deleting a leaf can leave its parent empty: repeat until stable.
        while tx.execute(
            "DELETE FROM directories WHERE parent_id IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM songs s WHERE s.directory_id = directories.id)
               AND NOT EXISTS (SELECT 1 FROM directories c WHERE c.parent_id = directories.id)",
            [],
        )? > 0
        {}
        self.touch_db_update()?;
        tx.commit()?;
        Ok(deleted)
    }

    /// Directory rows, deepest first, that hold no songs and no child directory
    /// rows. The root row (`parent_id IS NULL`) is never returned.
    ///
    /// Deepest first so that a caller deleting all of them empties a subtree
    /// bottom-up in one pass: once a leaf is gone its parent qualifies on the
    /// next iteration. Emptiness counts songs of any origin, so a mount point
    /// carrying remote catalog rows is never reported as empty.
    pub fn list_empty_directory_paths(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT d.path FROM directories d
             WHERE d.parent_id IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM songs s WHERE s.directory_id = d.id)
               AND NOT EXISTS (SELECT 1 FROM directories c WHERE c.parent_id = d.id)
             ORDER BY length(d.path) DESC, d.path",
        )?;
        let paths = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(paths)
    }

    /// Delete the directory row at `path`. A row that still has songs or child
    /// directories is left alone: the foreign keys would reject it anyway, and
    /// callers pair this with `list_empty_directory_paths`.
    pub fn delete_directory_by_path(&self, path: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM directories WHERE path = ?1 AND parent_id IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM songs s WHERE s.directory_id = directories.id)
               AND NOT EXISTS (SELECT 1 FROM directories c WHERE c.parent_id = directories.id)",
            params![path],
        )?;
        Ok(())
    }

    /// Delete every empty directory row strictly below `mount` (a source's
    /// top-level directory), collapsing emptied subtrees bottom-up. Returns the
    /// number of rows deleted.
    ///
    /// `clear_source` removes a source's *songs* only; the synthetic directory
    /// chain `add_source_song` built for them stays behind. When a resync
    /// changes the virtual paths (a server-side rename, or a different Subsonic
    /// `layout`), the previous chain would otherwise linger as empty folders in
    /// `lsinfo`. A directory still holding a song (of any origin) or a child
    /// directory is kept, and the `mount` row itself is never touched.
    pub fn prune_empty_source_directories(&self, mount: &str) -> Result<usize> {
        if mount.is_empty() {
            return Ok(0);
        }
        // Every path below the mount sorts in ["<mount>/", "<mount>0"): '0' is
        // the byte after '/'. A range scan over the UNIQUE(path) index needs
        // no LIKE escaping (mount names may contain `%` or `_`).
        let lower = format!("{mount}/");
        let upper = format!("{mount}0");
        let mut total = 0usize;
        loop {
            let deleted = self.conn.execute(
                "DELETE FROM directories WHERE path >= ?1 AND path < ?2
                   AND parent_id IS NOT NULL
                   AND NOT EXISTS (SELECT 1 FROM songs s WHERE s.directory_id = directories.id)
                   AND NOT EXISTS (SELECT 1 FROM directories c WHERE c.parent_id = directories.id)",
                params![lower, upper],
            )?;
            if deleted == 0 {
                return Ok(total);
            }
            total += deleted;
        }
    }

    /// Ensure the root directory (path="", parent_id=NULL) exists and return its id.
    /// Local scans create this automatically via `get_or_create_directory`; this
    /// method creates it on first use in a remote-only deployment.
    fn ensure_root_dir(&self) -> Result<i64> {
        if let Some(id) = self
            .conn
            .query_row(
                "SELECT id FROM directories WHERE parent_id IS NULL LIMIT 1",
                [],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
        {
            return Ok(id);
        }
        let mtime = system_time_to_unix_secs(SystemTime::now());
        self.conn.execute(
            "INSERT INTO directories (path, parent_id, mtime) VALUES ('', NULL, ?1)",
            params![mtime],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Get or create a directory row with an explicit parent_id.
    /// Used by `add_source_song` to build virtual path chains without going through
    /// `get_or_create_directory`, which mis-handles `://` authority segments.
    fn get_or_create_dir_with_parent(&self, path: &str, parent_id: i64) -> Result<i64> {
        if let Some(id) = self
            .conn
            .query_row(
                "SELECT id FROM directories WHERE path = ?1",
                params![path],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
        {
            return Ok(id);
        }
        let mtime = system_time_to_unix_secs(SystemTime::now());
        self.conn.execute(
            "INSERT INTO directories (path, parent_id, mtime) VALUES (?1, ?2, ?3)",
            params![path, parent_id, mtime],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Insert or update a song from a remote music source.
    ///
    /// Like `add_song` but (a) sets `source = source_token` on the row so local
    /// filesystem scans never touch it, and (b) builds the synthetic directory
    /// chain from the mount-style virtual path explicitly (one row per segment),
    /// setting the song's `directory_id` to the leaf directory.
    ///
    /// The virtual path convention is mount-style `<name>/<seg>.../<leaf>` (no
    /// `scheme://`): the first segment is the mount point shown at the library
    /// root, and the final segment is the song leaf (`<id>[.<suffix>]`).
    pub fn add_source_song(&self, song: &Song, source_token: &str) -> Result<i64> {
        // Mount-style virtual path: "<name>/<seg>/.../<leaf>" (no scheme://).
        // The first segment is the mount point (a child of root); every segment
        // except the final leaf forms the synthetic browse-directory chain, with
        // each directory's `path` being the segments joined so far.
        let path_str = song.path.as_str();
        let segments: Vec<&str> = path_str.split('/').collect();

        let root_id = self.ensure_root_dir()?;
        let mut parent_id = root_id;
        let mut current_path = String::new();
        // All segments except the final leaf are directories.
        let dir_count = segments.len().saturating_sub(1);
        for seg in &segments[..dir_count] {
            if current_path.is_empty() {
                current_path.push_str(seg);
            } else {
                current_path.push('/');
                current_path.push_str(seg);
            }
            parent_id = self.get_or_create_dir_with_parent(&current_path, parent_id)?;
        }
        let leaf_dir_id = parent_id;

        // Upsert the song row with the source column set.
        // RETURNING id avoids the extra SELECT (SQLite >=3.43).
        let song_id: i64 = self.conn.query_row(
            "INSERT INTO songs (
                path, directory_id, mtime, duration,
                sample_rate, channels, bits_per_sample, bitrate,
                replay_gain_track_gain, replay_gain_track_peak,
                replay_gain_album_gain, replay_gain_album_peak,
                last_modified, source
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?3, ?13)
            ON CONFLICT(path) DO UPDATE SET
                directory_id = excluded.directory_id,
                mtime = excluded.mtime,
                duration = excluded.duration,
                sample_rate = excluded.sample_rate,
                channels = excluded.channels,
                bits_per_sample = excluded.bits_per_sample,
                bitrate = excluded.bitrate,
                replay_gain_track_gain = excluded.replay_gain_track_gain,
                replay_gain_track_peak = excluded.replay_gain_track_peak,
                replay_gain_album_gain = excluded.replay_gain_album_gain,
                replay_gain_album_peak = excluded.replay_gain_album_peak,
                last_modified = excluded.mtime,
                source = excluded.source
            RETURNING id",
            params![
                song.path.as_str(),
                leaf_dir_id,
                song.last_modified,
                song.duration.map(|d| d.as_secs_f64()),
                song.sample_rate,
                song.channels,
                song.bits_per_sample,
                song.bitrate,
                song.replay_gain_track_gain,
                song.replay_gain_track_peak,
                song.replay_gain_album_gain,
                song.replay_gain_album_peak,
                source_token,
            ],
            |row| row.get(0),
        )?;

        // Refresh tags (same as add_song).
        self.conn
            .execute("DELETE FROM song_tags WHERE song_id = ?1", params![song_id])?;
        let mut tag_stmt = self
            .conn
            .prepare("INSERT INTO song_tags (song_id, tag, value) VALUES (?1, ?2, ?3)")?;
        for (tag, value) in &song.tags {
            tag_stmt.execute(params![song_id, tag.as_ref(), value])?;
        }
        Ok(song_id)
    }

    /// Delete all songs belonging to `source_token` (format `"<scheme>:<name>"`).
    ///
    /// `ON DELETE CASCADE` removes the associated `song_tags` and `artwork` rows.
    /// Returns the number of songs deleted. Used for atomic resync: call
    /// `clear_source` then repopulate with `add_source_song` inside a transaction.
    pub fn clear_source(&self, source_token: &str) -> Result<usize> {
        let count = self
            .conn
            .execute("DELETE FROM songs WHERE source = ?1", params![source_token])?;
        Ok(count)
    }

    // Artwork methods
    pub fn get_artwork(&self, path: &str, picture_type: &str) -> Result<Option<(Vec<u8>, String)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT data, mime_type FROM artwork WHERE song_path = ?1 AND picture_type = ?2",
                params![path, picture_type],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }

    /// Caches the picture of the song at `path`. Stores nothing when there is
    /// no such song.
    pub fn store_artwork(
        &self,
        path: &str,
        picture_type: &str,
        mime_type: &str,
        data: &[u8],
        hash: &str,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO artwork (song_path, picture_type, mime_type, data, size, hash)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6
             WHERE EXISTS (SELECT 1 FROM songs WHERE path = ?1)",
            params![path, picture_type, mime_type, data, data.len() as i64, hash],
        )?;
        Ok(())
    }

    pub fn has_artwork(&self, path: &str, picture_type: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM artwork WHERE song_path = ?1 AND picture_type = ?2)",
            params![path, picture_type],
            |row| row.get(0),
        )?)
    }

    /// Look up a remote-artwork cache entry (positive or negative).
    pub fn get_remote_artwork(&self, cache_key: &str) -> Result<Option<RemoteArtEntry>> {
        Ok(self
            .conn
            .query_row(
                "SELECT data, mime_type, fetched_at, ttl_secs FROM remote_artwork
                 WHERE cache_key = ?1",
                params![cache_key],
                |row| {
                    let data: Option<Vec<u8>> = row.get(0)?;
                    let mime: String = row.get(1)?;
                    Ok(RemoteArtEntry {
                        image: data.map(|d| (d, mime)),
                        fetched_at: row.get(2)?,
                        ttl_secs: row.get(3)?,
                    })
                },
            )
            .optional()?)
    }

    /// Cache fetched remote artwork (replaces any previous entry).
    pub fn store_remote_artwork(
        &self,
        cache_key: &str,
        mime_type: &str,
        data: &[u8],
        hash: &str,
        now: i64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO remote_artwork
                 (cache_key, mime_type, data, hash, fetched_at, ttl_secs)
             VALUES (?1, ?2, ?3, ?4, ?5, 0)",
            params![cache_key, mime_type, data, hash, now],
        )?;
        Ok(())
    }

    /// Record a negative cache entry valid for `ttl_secs` from `now`.
    pub fn store_remote_artwork_miss(
        &self,
        cache_key: &str,
        now: i64,
        ttl_secs: i64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO remote_artwork
                 (cache_key, mime_type, data, hash, fetched_at, ttl_secs)
             VALUES (?1, '', NULL, '', ?2, ?3)",
            params![cache_key, now, ttl_secs],
        )?;
        Ok(())
    }

    /// List directory contents (songs + subdirectories)
    pub fn list_directory(&self, path: &str) -> Result<DirectoryListing> {
        let dir_id = self.resolve_dir_id(path)?;

        // If the path is non-empty and not found, the directory does not exist.
        if !path.is_empty() && path != "/" && dir_id.is_none() {
            return Err(RmpdError::Library("No such directory".to_string()));
        }

        // Get subdirectories
        let mut directories = Vec::new();
        if let Some(id) = dir_id {
            let mut stmt = self.conn.prepare(
                "SELECT path, mtime FROM directories WHERE parent_id = ?1 ORDER BY path",
            )?;
            let rows = stmt.query_map(params![id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?;
            for row in rows {
                directories.push(row?);
            }
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT path, mtime FROM directories WHERE parent_id IS NULL ORDER BY path",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?;
            for row in rows {
                directories.push(row?);
            }
        }

        // Get songs in this directory (no ORDER BY; sort in Rust after loading tags)
        let hide_clause = self.hide_playlist_targets_clause("songs.path");
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {SONG_COLUMNS} FROM songs WHERE directory_id = ?1 {hide_clause}"
        ))?;
        let mut songs: Vec<Song> = stmt
            .query_map(params![dir_id.unwrap_or(0)], song_from_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        self.load_tags_for_songs(&mut songs)?;

        // Sort to match MPD's song_cmp: Album (ICU) -> Disc -> Track -> Filename (ICU)
        let col = CollatorBorrowed::try_new(CollatorPreferences::default(), Default::default())
            .map_err(|e| RmpdError::Library(format!("ICU collator unavailable: {e}")))?;
        songs.sort_by(|a, b| song_cmp(a, b, &col));

        Ok(DirectoryListing { directories, songs })
    }

    /// List all songs under a directory recursively, in MPD's database
    /// tree-walk order (see `rmpd_core::path::compare_db_path`) — used by
    /// `add DIRECTORY` / `add /`.
    pub fn list_directory_recursive(&self, path: &str) -> Result<Vec<Song>> {
        let mut songs: Vec<Song> = if path.is_empty() || path == "/" {
            let sql = format!("SELECT {SONG_COLUMNS} FROM songs");
            let mut stmt = self.conn.prepare(&sql)?;
            stmt.query_map([], song_from_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?
        } else {
            let (lower, upper) = dir_range(path);
            let sql = format!(
                "SELECT {SONG_COLUMNS} FROM songs
                 WHERE path = ?1 OR (path >= ?2 AND path < ?3)"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            stmt.query_map(params![path, lower, upper], song_from_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        self.load_tags_for_songs(&mut songs)?;
        songs.sort_by(|a, b| rmpd_core::path::compare_db_path(a.path.as_str(), b.path.as_str()));
        Ok(songs)
    }

    /// Resolve a path to a directory id, or None if not found.
    fn resolve_dir_id(&self, path: &str) -> Result<Option<i64>> {
        if path.is_empty() || path == "/" {
            Ok(self
                .conn
                .query_row(
                    "SELECT id FROM directories WHERE parent_id IS NULL LIMIT 1",
                    [],
                    |row| row.get(0),
                )
                .optional()?)
        } else {
            Ok(self
                .conn
                .query_row(
                    "SELECT id FROM directories WHERE path = ?1",
                    params![path],
                    |row| row.get(0),
                )
                .optional()?)
        }
    }

    /// Get the mtime of a directory by its path (empty path = root).
    pub fn get_directory_mtime(&self, path: &str) -> Result<Option<i64>> {
        if path.is_empty() || path == "/" {
            Ok(self
                .conn
                .query_row(
                    "SELECT mtime FROM directories WHERE parent_id IS NULL LIMIT 1",
                    [],
                    |row| row.get(0),
                )
                .optional()?)
        } else {
            Ok(self
                .conn
                .query_row(
                    "SELECT mtime FROM directories WHERE path = ?1",
                    params![path],
                    |row| row.get(0),
                )
                .optional()?)
        }
    }

    /// Walk a directory tree recursively in DFS order, matching MPD's traversal.
    pub fn walk_recursive(
        &self,
        path: &str,
        visitor: &mut impl FnMut(WalkEntry<'_>) -> Result<()>,
    ) -> Result<()> {
        let dir_id = self.resolve_dir_id(path)?;
        // If path is non-empty and not found in DB, report the error.
        if !path.is_empty() && path != "/" && dir_id.is_none() {
            return Err(RmpdError::Library("No such directory".to_string()));
        }
        // Build the ICU collator once here; walk_dir passes it down to avoid
        // recreating it on every recursive directory visit.
        let col = CollatorBorrowed::try_new(CollatorPreferences::default(), Default::default())
            .map_err(|e| RmpdError::Library(format!("ICU collator unavailable: {e}")))?;
        self.walk_dir(dir_id, visitor, &col)
    }

    fn walk_dir(
        &self,
        dir_id: Option<i64>,
        visitor: &mut impl FnMut(WalkEntry<'_>) -> Result<()>,
        col: &CollatorBorrowed<'_>,
    ) -> Result<()> {
        let id = match dir_id {
            Some(id) => id,
            None => return Ok(()),
        };

        // Get songs in this directory
        let hide_clause = self.hide_playlist_targets_clause("songs.path");
        let sql = format!("SELECT {SONG_COLUMNS} FROM songs WHERE directory_id = ?1 {hide_clause}");
        let mut stmt = self.conn.prepare(&sql)?;
        let mut songs: Vec<Song> = stmt
            .query_map(params![id], song_from_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        self.load_tags_for_songs(&mut songs)?;

        // Sort to match MPD's song_cmp: (album NULL-first, disc, track, filename)
        songs.sort_by(|a, b| song_cmp(a, b, col));

        for song in &songs {
            visitor(WalkEntry::Song(song))?;
        }

        // Collect immediate subdirectories, sorted by path
        let mut dir_stmt = self.conn.prepare(
            "SELECT id, path, mtime FROM directories WHERE parent_id = ?1 ORDER BY path",
        )?;
        let subdirs: Vec<(i64, String, i64)> = dir_stmt
            .query_map(params![id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        for (child_id, child_path, child_mtime) in &subdirs {
            visitor(WalkEntry::Directory(child_path.as_str(), *child_mtime))?;
            self.walk_dir(Some(*child_id), visitor, col)?;
        }

        Ok(())
    }

    // Sticker methods
    //
    // Stickers are keyed by (type, uri, name) like MPD's `sticker` table. The
    // un-suffixed methods operate on the `song` domain; the `*_typed` ones take
    // the domain explicitly (`song`, `playlist`, `filter`, or a canonical tag
    // name such as `Album`).

    pub fn get_sticker(&self, uri: &str, name: &str) -> Result<Option<String>> {
        self.get_sticker_typed(STICKER_TYPE_SONG, uri, name)
    }

    pub fn set_sticker(&self, uri: &str, name: &str, value: &str) -> Result<()> {
        self.set_sticker_typed(STICKER_TYPE_SONG, uri, name, value)
    }

    pub fn delete_sticker(&self, uri: &str, name: Option<&str>) -> Result<()> {
        self.delete_sticker_typed(STICKER_TYPE_SONG, uri, name)
            .map(|_| ())
    }

    pub fn list_stickers(&self, uri: &str) -> Result<Vec<(String, String)>> {
        self.list_stickers_typed(STICKER_TYPE_SONG, uri)
    }

    pub fn find_stickers(&self, uri: &str, name: &str) -> Result<Vec<(String, String)>> {
        self.find_stickers_typed(STICKER_TYPE_SONG, uri, name)
    }

    pub fn get_sticker_typed(
        &self,
        sticker_type: &str,
        uri: &str,
        name: &str,
    ) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT value FROM stickers WHERE type = ?1 AND uri = ?2 AND name = ?3",
                params![sticker_type, uri, name],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn set_sticker_typed(
        &self,
        sticker_type: &str,
        uri: &str,
        name: &str,
        value: &str,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO stickers (type, uri, name, value) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(type, uri, name) DO UPDATE SET value = excluded.value",
            params![sticker_type, uri, name, value],
        )?;
        Ok(())
    }

    /// Add `delta` to a sticker's integer value (a missing or non-numeric
    /// value counts as 0), inserting the sticker when it does not exist yet.
    /// A single upsert, so concurrent connections cannot lose an update.
    pub fn adjust_sticker_typed(
        &self,
        sticker_type: &str,
        uri: &str,
        name: &str,
        delta: i64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO stickers (type, uri, name, value) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(type, uri, name) DO UPDATE
             SET value = CAST(stickers.value AS INTEGER) + ?4",
            params![sticker_type, uri, name, delta],
        )?;
        Ok(())
    }

    /// Delete one sticker (`name` given) or every sticker of the object.
    /// Returns whether any row was removed.
    pub fn delete_sticker_typed(
        &self,
        sticker_type: &str,
        uri: &str,
        name: Option<&str>,
    ) -> Result<bool> {
        let affected = if let Some(sticker_name) = name {
            self.conn.execute(
                "DELETE FROM stickers WHERE type = ?1 AND uri = ?2 AND name = ?3",
                params![sticker_type, uri, sticker_name],
            )?
        } else {
            self.conn.execute(
                "DELETE FROM stickers WHERE type = ?1 AND uri = ?2",
                params![sticker_type, uri],
            )?
        };
        Ok(affected > 0)
    }

    pub fn list_stickers_typed(
        &self,
        sticker_type: &str,
        uri: &str,
    ) -> Result<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT name, value FROM stickers WHERE type = ?1 AND uri = ?2 ORDER BY name",
        )?;
        let sticker_rows = stmt.query_map(params![sticker_type, uri], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
        let mut stickers = Vec::new();
        for row in sticker_rows {
            stickers.push(row?);
        }
        Ok(stickers)
    }

    /// Find `(uri, value)` for every sticker called `name` in the domain.
    ///
    /// `song` matches `uri` as a directory (equal, or below it as a subtree).
    /// Every other domain matches `uri` as a plain case-insensitive string
    /// prefix (MPD's `uri LIKE (? || '%')`; the empty string matches all),
    /// with LIKE wildcards in `uri` taken literally.
    pub fn find_stickers_typed(
        &self,
        sticker_type: &str,
        uri: &str,
        name: &str,
    ) -> Result<Vec<(String, String)>> {
        let sticker_rows: Vec<(String, String)> = if uri.is_empty() {
            let mut stmt = self.conn.prepare(
                "SELECT uri, value FROM stickers WHERE type = ?1 AND name = ?2 ORDER BY uri",
            )?;
            stmt.query_map(params![sticker_type, name], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?
        } else if sticker_type == STICKER_TYPE_SONG {
            let (lower, upper) = dir_range(uri);
            let mut stmt = self.conn.prepare(
                "SELECT uri, value FROM stickers
                 WHERE type = ?1 AND (uri = ?2 OR (uri >= ?3 AND uri < ?4)) AND name = ?5
                 ORDER BY uri",
            )?;
            stmt.query_map(params![sticker_type, uri, lower, upper, name], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT uri, value FROM stickers
                 WHERE type = ?1 AND uri LIKE ?2 ESCAPE '\\' AND name = ?3
                 ORDER BY uri",
            )?;
            stmt.query_map(
                params![sticker_type, like_string_prefix(uri), name],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?
        };

        Ok(sticker_rows)
    }

    /// All distinct sticker names across every URI, matching MPD's global
    /// `stickernames` command (`SELECT DISTINCT name FROM sticker ORDER BY name`).
    pub fn list_all_sticker_names(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT DISTINCT name FROM stickers ORDER BY name")?;
        let rows = stmt.query_map([], |row| row.get(0))?;
        let mut names = Vec::new();
        for row in rows {
            names.push(row?);
        }
        Ok(names)
    }

    /// Distinct `(name, type)` pairs, optionally limited to one domain, like
    /// MPD's `stickernamestypes` (`GROUP BY name,type ORDER BY name`).
    pub fn list_sticker_names_types(
        &self,
        sticker_type: Option<&str>,
    ) -> Result<Vec<(String, String)>> {
        let mut out = Vec::new();
        if let Some(t) = sticker_type {
            let mut stmt = self.conn.prepare(
                "SELECT name, type FROM stickers WHERE type = ?1
                 GROUP BY name, type ORDER BY name",
            )?;
            for row in stmt.query_map(params![t], |r| Ok((r.get(0)?, r.get(1)?)))? {
                out.push(row?);
            }
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT name, type FROM stickers GROUP BY name, type ORDER BY name, type",
            )?;
            for row in stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))? {
                out.push(row?);
            }
        }
        Ok(out)
    }

    /// Whether at least one database song matches `filter_expr`. Used to
    /// validate tag/filter sticker URIs without loading every song.
    pub fn filter_matches_any(
        &self,
        filter_expr: &rmpd_core::filter::FilterExpression,
    ) -> Result<bool> {
        let (where_clause, filter_params) = filter_expr.to_sql();
        let hide_clause = self.hide_playlist_targets_clause("songs.path");
        let sql = format!(
            "SELECT EXISTS (SELECT 1 FROM songs WHERE {where_clause} {hide_clause} LIMIT 1)"
        );
        let params_refs: Vec<&dyn rusqlite::ToSql> = filter_params
            .iter()
            .map(|s| {
                let r: &dyn rusqlite::ToSql = s;
                r
            })
            .collect();
        let found: i64 = self
            .conn
            .query_row(&sql, params_refs.as_slice(), |row| row.get(0))?;
        Ok(found != 0)
    }
}

/// One row of the remote-artwork cache (see `Database::get_remote_artwork`).
#[derive(Debug, Clone)]
pub struct RemoteArtEntry {
    /// Image bytes and MIME type; `None` for a negative entry.
    pub image: Option<(Vec<u8>, String)>,
    /// Unix time the entry was written.
    pub fetched_at: i64,
    /// Validity of a negative entry, in seconds (unused for positive rows).
    pub ttl_secs: i64,
}

/// Directory listing result
#[derive(Debug)]
pub struct DirectoryListing {
    pub directories: Vec<(String, i64)>,
    pub songs: Vec<Song>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(path: &str, title: Option<&str>) -> Song {
        Song {
            id: 0,
            path: path.into(),
            duration: None,
            sample_rate: None,
            channels: None,
            bits_per_sample: None,
            bitrate: None,
            replay_gain_track_gain: None,
            replay_gain_track_peak: None,
            replay_gain_album_gain: None,
            replay_gain_album_peak: None,
            added_at: 0,
            last_modified: 0,
            range: None,
            tags: title
                .map(|t| vec![(intern_tag_key("title"), t.to_owned())])
                .unwrap_or_default(),
        }
    }

    fn open_temp() -> (tempfile::TempDir, Database) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("t.db");
        let db = Database::open(path.to_str().expect("utf8")).expect("open");
        (dir, db)
    }

    /// Clearing the local library drops scanned songs and their emptied
    /// directories, and keeps a source's songs and mount.
    #[test]
    fn clear_local_library_keeps_remote_catalog() {
        let (_dir, db) = open_temp();
        db.add_song(&song("Artist/Album/a.flac", Some("A")))
            .expect("add");
        db.add_song(&song("b.flac", Some("B"))).expect("add");
        db.add_source_song(&song("srv/Remote/x.flac", Some("X")), "subsonic:srv")
            .expect("add remote");

        assert_eq!(db.clear_local_library().expect("clear"), 2);

        assert!(db.get_song_by_path("b.flac").expect("get").is_none());
        assert!(db.find_songs("title", "A").expect("find").is_empty());
        assert!(
            db.get_song_by_path("srv/Remote/x.flac")
                .expect("get")
                .is_some()
        );
        let root = db.list_directory("").expect("root");
        let dirs: Vec<&str> = root.directories.iter().map(|(d, _)| d.as_str()).collect();
        assert_eq!(dirs, ["srv"]);
        assert!(root.songs.is_empty());
    }

    /// `_` and `%` in a directory name are literals in a prefix lookup, not
    /// wildcards, and the lookup must actually match that directory.
    #[test]
    fn prefix_lookups_treat_like_metacharacters_literally() {
        let (_dir, db) = open_temp();
        for p in [
            "Artist_Name/a.flac",
            "ArtistXName/b.flac",
            "100%/c.flac",
            "100x/d.flac",
        ] {
            db.add_song(&song(p, None)).expect("add");
        }

        let found = |prefix: &str| -> Vec<String> {
            db.find_songs_by_prefix(prefix)
                .expect("find")
                .into_iter()
                .map(|s| s.path.to_string())
                .collect()
        };
        assert_eq!(found("Artist_Name"), vec!["Artist_Name/a.flac"]);
        assert_eq!(found("100%"), vec!["100%/c.flac"]);

        assert_eq!(
            db.list_local_song_paths_under("Artist_Name").expect("list"),
            vec!["Artist_Name/a.flac"]
        );
        assert_eq!(
            db.list_local_song_paths_under("100%").expect("list"),
            vec!["100%/c.flac"]
        );
    }

    /// Listing more songs than one `IN (...)` chunk holds must still load every
    /// song's tags.
    #[test]
    fn tags_load_for_more_songs_than_one_chunk() {
        let (_dir, db) = open_temp();
        let total = 1200;
        db.with_transaction(|db| {
            for i in 0..total {
                db.add_song(&song(&format!("d/{i:05}.flac"), Some(&format!("t{i}"))))?;
            }
            Ok(())
        })
        .expect("seed");

        let songs = db.list_all_songs().expect("list");
        assert_eq!(songs.len(), total);
        for s in &songs {
            let stem = s.path.file_stem().expect("stem").trim_start_matches('0');
            let n: usize = if stem.is_empty() {
                0
            } else {
                stem.parse().expect("n")
            };
            assert_eq!(s.tag("title"), Some(format!("t{n}").as_str()), "{}", s.path);
        }
    }

    /// A COMMIT that fails (here: a deferred foreign-key violation) must roll the
    /// transaction back instead of leaving the connection mid-transaction, which
    /// a pooled connection would carry into its next checkout.
    #[test]
    fn failed_commit_rolls_back() {
        let (_dir, db) = open_temp();
        let result = db.with_transaction(|db| {
            db.conn.execute_batch(
                "PRAGMA defer_foreign_keys = ON;
                 INSERT INTO song_tags (song_id, tag, value) VALUES (424242, 'title', 'x');",
            )?;
            Ok(())
        });
        assert!(
            result.is_err(),
            "COMMIT must fail on the dangling reference"
        );
        assert!(
            db.conn.is_autocommit(),
            "connection must not be left inside a transaction"
        );
    }

    /// Databases created before the stored-playlist code was removed lose its
    /// tables on open.
    #[test]
    fn open_drops_legacy_stored_playlist_tables() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("t.db");
        let path = path.to_str().expect("utf8");
        {
            let conn = Connection::open(path).expect("raw open");
            conn.execute_batch(
                "CREATE TABLE playlists (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE, mtime INTEGER);
                 CREATE TABLE playlist_items (id INTEGER PRIMARY KEY, playlist_id INTEGER NOT NULL,
                     position INTEGER NOT NULL, song_id INTEGER, uri TEXT NOT NULL);",
            )
            .expect("legacy schema");
        }
        let db = Database::open(path).expect("open");
        let remaining: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type='table' AND name IN ('playlists', 'playlist_items')",
                [],
                |r| r.get(0),
            )
            .expect("query");
        assert_eq!(remaining, 0);
    }

    /// Directory prefixes are case-exact: `Rock` must not pull in `rock/…`
    /// (SQLite `LIKE` would), and an empty prefix is the whole library.
    #[test]
    fn prefix_lookups_are_case_exact() {
        let (_dir, db) = open_temp();
        for p in ["Rock/a.flac", "rock/b.flac", "Rock2/c.flac", "top.flac"] {
            db.add_song(&song(p, None)).expect("add");
        }
        let paths =
            |v: Vec<Song>| -> Vec<String> { v.into_iter().map(|s| s.path.to_string()).collect() };

        assert_eq!(
            paths(db.find_songs_by_prefix("Rock").expect("find")),
            ["Rock/a.flac"]
        );
        assert_eq!(
            paths(db.find_songs_by_prefix("rock/").expect("find")),
            ["rock/b.flac"]
        );
        assert_eq!(
            paths(db.list_directory_recursive("Rock").expect("walk")),
            ["Rock/a.flac"]
        );
        assert_eq!(
            db.list_local_song_paths_under("Rock").expect("list"),
            ["Rock/a.flac"]
        );
        assert_eq!(db.find_songs_by_prefix("").expect("all").len(), 4);
    }

    /// A rescanned song whose file changed must not keep serving its old cached
    /// cover; an unchanged re-add keeps it.
    #[test]
    fn changed_file_invalidates_cached_artwork() {
        let (_dir, db) = open_temp();
        let mut s = song("a.flac", Some("A"));
        s.last_modified = 100;
        db.add_song_with_size(&s, Some(10)).expect("add");
        db.store_artwork("a.flac", "front", "image/png", b"old", "h")
            .expect("store");

        db.add_song_with_size(&s, Some(10))
            .expect("re-add unchanged");
        assert!(db.has_artwork("a.flac", "front").expect("has"));

        s.last_modified = 200;
        db.add_song_with_size(&s, Some(10)).expect("re-add mtime");
        assert!(!db.has_artwork("a.flac", "front").expect("has"));

        db.store_artwork("a.flac", "front", "image/png", b"new", "h2")
            .expect("store");
        db.add_song_with_size(&s, Some(11)).expect("re-add size");
        assert!(!db.has_artwork("a.flac", "front").expect("has"));
    }

    #[test]
    fn store_artwork_without_a_song_row_stores_nothing() {
        let (_dir, db) = open_temp();
        db.store_artwork("missing.flac", "front", "image/png", b"PNG", "hash")
            .expect("store");
        assert!(!db.has_artwork("missing.flac", "front").expect("has"));
    }

    #[test]
    fn change_stamp_reports_mtime_and_size() {
        let (_dir, db) = open_temp();
        assert_eq!(db.get_song_change_stamp("a.flac").expect("stamp"), None);
        let mut s = song("a.flac", None);
        s.last_modified = 42;
        db.add_song_with_size(&s, Some(7)).expect("add");
        assert_eq!(
            db.get_song_change_stamp("a.flac").expect("stamp"),
            Some((42, Some(7)))
        );
    }

    #[test]
    fn existing_directory_mtime_follows_the_filesystem() {
        let (_dir, db) = open_temp();
        let dir = camino::Utf8Path::new("Album");
        db.get_or_create_directory_with_mtime(dir, Some(100))
            .expect("create");
        db.get_or_create_directory_with_mtime(dir, Some(250))
            .expect("update");
        assert_eq!(db.get_directory_mtime("Album").expect("mtime"), Some(250));
        // A caller without an mtime must not clobber it.
        db.get_or_create_directory(dir).expect("get");
        assert_eq!(db.get_directory_mtime("Album").expect("mtime"), Some(250));
    }

    fn tagged(path: &str, duration_secs: u64, tags: &[(&str, &str)]) -> Song {
        let mut s = song(path, None);
        s.duration = Some(std::time::Duration::from_secs(duration_secs));
        s.tags = tags
            .iter()
            .map(|(k, v)| (intern_tag_key(k), (*v).to_owned()))
            .collect();
        s
    }

    /// `list`/`count group` use the first fallback level that has any row:
    /// `albumartistsort` is not a union of its 4-level chain, a song without
    /// any row contributes one `""`, and values are deduplicated and sorted.
    #[test]
    fn tag_values_follow_per_song_fallback_chain() {
        let (_dir, db) = open_temp();
        db.add_song(&tagged(
            "1.flac",
            10,
            &[("albumartistsort", "Zed"), ("artist", "Alpha")],
        ))
        .unwrap();
        db.add_song(&tagged(
            "2.flac",
            20,
            &[("albumartist", "Beta"), ("artist", "Alpha")],
        ))
        .unwrap();
        db.add_song(&tagged("3.flac", 30, &[("artist", "Alpha")]))
            .unwrap();
        db.add_song(&tagged("4.flac", 40, &[("title", "t")]))
            .unwrap();
        db.add_song(&tagged("5.flac", 50, &[("albumartistsort", "")]))
            .unwrap();

        assert_eq!(
            db.list_tag_values("albumartistsort").unwrap(),
            ["", "Alpha", "Beta", "Zed"]
        );
        assert_eq!(
            db.count_by_tag("albumartistsort").unwrap(),
            [
                ("".to_owned(), 2, 90.0),
                ("Alpha".to_owned(), 1, 30.0),
                ("Beta".to_owned(), 1, 20.0),
                ("Zed".to_owned(), 1, 10.0),
            ]
        );
    }

    /// A multi-valued tag counts (and sums the song's duration) once per value.
    #[test]
    fn count_by_tag_counts_each_value_row() {
        let (_dir, db) = open_temp();
        db.add_song(&tagged("1.flac", 10, &[("genre", "A"), ("genre", "B")]))
            .unwrap();
        db.add_song(&tagged("2.flac", 5, &[("genre", "A")]))
            .unwrap();
        assert_eq!(
            db.count_by_tag("genre").unwrap(),
            [("A".to_owned(), 2, 15.0), ("B".to_owned(), 1, 10.0)]
        );
    }

    fn container_with_track(db: &Database) {
        db.add_song(&song("x.flac", Some("X"))).unwrap();
        let mut track = song("x.flac/track0001", Some("T"));
        track.range = Some((0.0, 1.0));
        db.sync_container_tracks("x.flac", &[track]).unwrap();
        assert!(db.get_directory_mtime("x.flac").unwrap().is_some());
    }

    #[test]
    fn stats_count_visible_songs_and_track_db_update() {
        let (_dir, db) = open_temp();
        container_with_track(&db);
        db.add_song(&song("plain.flac", None)).unwrap();
        let (songs, ..) = db.get_stats().unwrap();
        assert_eq!(
            songs, 2,
            "container is hidden, its track and a plain file count"
        );

        db.with_transaction(|db| {
            db.conn.execute(
                "INSERT INTO db_meta (key, value) VALUES ('db_update', 1234)",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        assert_eq!(db.get_stats().unwrap().4, 1234);
        db.delete_song_by_path("plain.flac").unwrap();
        assert!(db.get_stats().unwrap().4 > 1234, "deleting bumps db_update");
    }

    /// Deleting an embedded-cue container leaves neither virtual tracks nor
    /// the container's own empty virtual directory row.
    #[test]
    fn deleting_a_container_removes_its_virtual_directory() {
        let (_dir, db) = open_temp();
        container_with_track(&db);
        db.delete_song_by_path("x.flac").unwrap();
        assert!(db.get_song_by_path("x.flac/track0001").unwrap().is_none());
        assert!(db.get_directory_mtime("x.flac").unwrap().is_none());

        container_with_track(&db);
        db.delete_songs_by_paths(&["x.flac".to_owned()]).unwrap();
        assert!(db.get_directory_mtime("x.flac").unwrap().is_none());

        container_with_track(&db);
        db.sync_container_tracks("x.flac", &[]).unwrap();
        assert!(db.get_directory_mtime("x.flac").unwrap().is_none());
        assert!(db.get_song_by_path("x.flac").unwrap().is_some());
    }

    #[test]
    fn range_tracks_are_deleted_only_under_the_prefix() {
        let (_dir, db) = open_temp();
        for container in ["a/x.flac", "b/y.flac"] {
            db.add_song(&song(container, None)).unwrap();
            let mut track = song(&format!("{container}/track0001"), None);
            track.range = Some((0.0, 1.0));
            db.sync_container_tracks(container, &[track]).unwrap();
        }
        assert_eq!(
            db.delete_local_range_tracks_under("a").unwrap(),
            ["a/x.flac/track0001"]
        );
        assert!(db.get_song_by_path("b/y.flac/track0001").unwrap().is_some());
        assert!(db.get_song_by_path("a/x.flac").unwrap().is_some());
        assert_eq!(db.delete_local_range_tracks_under("").unwrap().len(), 1);
    }
}
