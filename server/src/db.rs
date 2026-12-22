// SQLite caching layer.
//
// The cache holds everything *except* the raw audio bytes: per-track tag
// metadata (artist, title, lyrics, DATE_ADDED), embedded cover art, waveform
// peaks, and the users' accounts, libraries and playlists. Requests serve from here so the
// (potentially slow) audio files are only ever touched to stream audio. A
// background scan keeps the `tracks` table in sync, re-reading tags only for
// files whose mtime/size changed.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::{params, OptionalExtension};

pub type Pool = r2d2::Pool<SqliteConnectionManager>;
pub type Conn = r2d2::PooledConnection<SqliteConnectionManager>;

// Cover art as cached for a track: (has_cover, bytes, mime). `has_cover ==
// false` is a cached negative result, so missing art is never re-probed.
pub type CachedCover = (bool, Option<Vec<u8>>, Option<String>);

// Waveform peaks as cached for a track. `Unavailable` is a cached negative
// result — the file was decoded once and yielded nothing (an unsupported codec,
// say) — so an undecodable track isn't re-decoded on every play. It lasts only
// until the next start, though: which codecs are decodable is a property of the
// installed decoders, not of the file (see the purge in `init_schema`).
#[derive(Debug, Clone, PartialEq)]
pub enum CachedWaveform {
  Peaks(Vec<u8>),
  Unavailable,
}

// Technical audio properties read from the file's stream, as opposed to its
// tags: playback length, bitrate, sample rate, bit depth, channel count, and
// a human-readable container/format name. Every field is optional because
// lofty can't always determine them (and older cache rows predate these
// columns); `format == None` doubles as "not yet populated", triggering a
// lazy backfill in the detail endpoint.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AudioProps {
  pub duration_secs: Option<i64>,
  pub bitrate_kbps: Option<i64>,
  pub sample_rate_hz: Option<i64>,
  pub bit_depth: Option<i64>,
  pub channels: Option<i64>,
  pub format: Option<String>,
}

// Everything cached for a single track. `path` is the canonicalization-free
// on-disk path used both as the primary key and to locate the file for
// streaming. `mtime`/`size` drive incremental rescans.
pub struct CachedTrack {
  pub path: String,
  pub mtime: i64,
  pub size: i64,
  // Every credited artist as its own entry, stored as a JSON array in the
  // `artists` column. Files with a single artist yield a one-element list.
  pub artists: Vec<String>,
  pub title: String,
  // Every genre the track is tagged with, stored as a JSON array in the
  // `genres` column. Empty for tracks without a genre tag.
  pub genres: Vec<String>,
  // Release year from the file's date tag, `None` when it carries none that
  // parses. Stored in the `year` column.
  pub year: Option<i64>,
  // The same date tag as the display-ready string it stores ("1968",
  // "1968-05", "1968-05-03"), so the detail view can show the full date rather
  // than just the year it was reduced to. `None` exactly when `year` is.
  // Stored in the `release_date` column.
  pub release_date: Option<String>,
  pub lyrics: Option<String>,
  pub date_added: Option<String>,
  pub has_cover: bool,
  pub cover_blob: Option<Vec<u8>>,
  pub cover_mime: Option<String>,
  pub props: AudioProps,
}

const SCHEMA_VERSION: i64 = 1;

// Version of the tag-reading logic. Every cached row records the version that
// produced it (`tracks.tags_v`); the scan re-reads any file whose stored
// version is older, independent of whether its mtime/size changed. Bump this
// whenever `read_track_tags` starts extracting something it previously missed
// so existing caches heal on the next scan. v1 introduced multi-artist parsing
// (multiple ARTIST fields were previously truncated to the first artist).
// v2 introduced genre extraction (the GENRE tag was previously ignored).
// v3 introduced the release year (the date tags were previously ignored).
pub const CURRENT_TAGS_VERSION: i64 = 3;

// Open (creating if needed) a pooled connection to the database. WAL
// mode lets readers (cover/detail endpoints) proceed while the background
// scan writes. `foreign_keys` is per-connection, so it's set on every checkout
// via `with_init` — required for the playlist ON DELETE CASCADE to fire.
pub fn open_pool(db_path: &Path) -> Result<Pool, Box<dyn std::error::Error>> {
  // Ensure the parent directory exists so a configured path with a missing
  // directory (e.g. a fresh ~/Library/Application Support/Tunediver) just works.
  if let Some(parent) = db_path.parent() {
    if !parent.as_os_str().is_empty() {
      std::fs::create_dir_all(parent)?;
    }
  }
  let manager = SqliteConnectionManager::file(db_path).with_init(|c| {
    c.execute_batch(
      "PRAGMA journal_mode=WAL;\
       PRAGMA synchronous=NORMAL;\
       PRAGMA foreign_keys=ON;\
       PRAGMA busy_timeout=5000;",
    )
  });
  let pool = r2d2::Pool::new(manager)?;
  init_schema(&pool.get()?)?;
  Ok(pool)
}

fn init_schema(conn: &Conn) -> rusqlite::Result<()> {
  conn.execute_batch(
    "CREATE TABLE IF NOT EXISTS tracks (
       path       TEXT PRIMARY KEY,
       mtime      INTEGER NOT NULL,
       size       INTEGER NOT NULL,
       artists    TEXT NOT NULL,
       title      TEXT NOT NULL,
       genres     TEXT,
       year       INTEGER,
       release_date TEXT,
       lyrics     TEXT,
       date_added TEXT,
       has_cover  INTEGER NOT NULL DEFAULT 0,
       duration_secs   INTEGER,
       bitrate_kbps    INTEGER,
       sample_rate_hz  INTEGER,
       bit_depth       INTEGER,
       channels        INTEGER,
       format          TEXT,
       tags_v          INTEGER
     );
     CREATE TABLE IF NOT EXISTS users (
       id            INTEGER PRIMARY KEY,
       name          TEXT NOT NULL UNIQUE COLLATE NOCASE,
       password_hash TEXT NOT NULL,
       -- Whether songs found by a scan go straight to the user's library.
       gets_new_songs INTEGER NOT NULL DEFAULT 0,
       created_at    INTEGER NOT NULL
     );
     CREATE TABLE IF NOT EXISTS sessions (
       token_hash TEXT PRIMARY KEY,
       user_id    INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
       created_at INTEGER NOT NULL
     );
     CREATE TABLE IF NOT EXISTS user_tracks (
       user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
       path    TEXT NOT NULL REFERENCES tracks(path) ON DELETE CASCADE,
       PRIMARY KEY (user_id, path)
     ) WITHOUT ROWID;
     CREATE INDEX IF NOT EXISTS user_tracks_path ON user_tracks (path);
     CREATE TABLE IF NOT EXISTS playlists (
       id         TEXT PRIMARY KEY,
       name       TEXT NOT NULL,
       created_at INTEGER NOT NULL,
       updated_at INTEGER NOT NULL,
       position   INTEGER NOT NULL,
       sort_order TEXT,
       user_id    INTEGER REFERENCES users(id) ON DELETE CASCADE
     );
     CREATE TABLE IF NOT EXISTS playlist_tracks (
       playlist_id TEXT NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
       position    INTEGER NOT NULL,
       artist      TEXT NOT NULL,
       title       TEXT NOT NULL,
       added_at    TEXT,
       PRIMARY KEY (playlist_id, position)
     );
     CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT);
     CREATE TABLE IF NOT EXISTS track_covers (
       path       TEXT PRIMARY KEY REFERENCES tracks(path) ON DELETE CASCADE,
       cover_blob BLOB NOT NULL,
       cover_mime TEXT
     );
     CREATE TABLE IF NOT EXISTS track_waveforms (
       path    TEXT PRIMARY KEY REFERENCES tracks(path) ON DELETE CASCADE,
       mtime   INTEGER NOT NULL,
       size    INTEGER NOT NULL,
       buckets INTEGER NOT NULL,
       peaks   BLOB,
       peaks_v INTEGER
     );",
  )?;
  // Migrate databases created before `tracks.artist` became the JSON-array
  // `tracks.artists`. The rename preserves the old single-string values in
  // place; `load_catalog` parses them via a `split_artists` fallback, and a
  // subsequent rescan rewrites each row as a proper JSON array.
  if column_exists(conn, "tracks", "artist")?
    && !column_exists(conn, "tracks", "artists")?
  {
    conn.execute("ALTER TABLE tracks RENAME COLUMN artist TO artists", [])?;
  }
  // Migrate databases created before `playlist_tracks.added_at` existed.
  // `CREATE TABLE IF NOT EXISTS` leaves an existing table untouched, so add the
  // column explicitly; ignore the error raised when it is already present.
  if !column_exists(conn, "playlist_tracks", "added_at")? {
    conn.execute("ALTER TABLE playlist_tracks ADD COLUMN added_at TEXT", [])?;
  }
  // Migrate databases created before refs could pin one specific file among
  // several sharing (artist, title). NULL means "unpinned".
  if !column_exists(conn, "playlist_tracks", "slug")? {
    conn.execute("ALTER TABLE playlist_tracks ADD COLUMN slug TEXT", [])?;
  }
  // Migrate databases created before `playlists.sort_order` existed. Holds the
  // last-selected display sort for each playlist ("index" / "added-asc" /
  // "added-desc"); NULL means the client falls back to its default.
  if !column_exists(conn, "playlists", "sort_order")? {
    conn.execute("ALTER TABLE playlists ADD COLUMN sort_order TEXT", [])?;
  }
  // Migrate databases created before playlists had an owner. NULL is the owner
  // in single-user mode; the first account created takes those playlists over
  // (see `create_user`).
  if !column_exists(conn, "playlists", "user_id")? {
    conn.execute(
      "ALTER TABLE playlists ADD COLUMN user_id INTEGER
         REFERENCES users(id) ON DELETE CASCADE",
      [],
    )?;
  }
  // Migrate databases whose playlist ids still carry the legacy `pl_` prefix
  // (dropped in favour of bare hex ids). Ids are opaque, so stripping the
  // prefix from both the parent row and its referencing tracks preserves every
  // link; only externally bookmarked `pl_`-prefixed URLs stop resolving.
  // Foreign-key enforcement is toggled off for the rewrite because
  // `playlist_tracks.playlist_id` references `playlists(id)` with the default
  // NO ACTION on update, which would otherwise reject repointing the key. If
  // the process dies between the two UPDATEs the result still converges: a
  // re-run skips the already-stripped parent and finishes the child rows.
  conn.execute_batch(
    "PRAGMA foreign_keys=OFF;
     UPDATE playlists SET id = substr(id, 4) WHERE substr(id, 1, 3) = 'pl_';
     UPDATE playlist_tracks SET playlist_id = substr(playlist_id, 4)
       WHERE substr(playlist_id, 1, 3) = 'pl_';
     PRAGMA foreign_keys=ON;",
  )?;
  // Migrate waveform rows cached before `peaks_v` recorded which version of
  // the extractor produced them. NULL reads as older than any version, so
  // those rows are recomputed on their next request.
  if !column_exists(conn, "track_waveforms", "peaks_v")? {
    conn
      .execute("ALTER TABLE track_waveforms ADD COLUMN peaks_v INTEGER", [])?;
  }
  // Migrate databases created before the genres, release-year and technical
  // audio-property columns existed. Existing rows get NULLs; audio properties
  // are backfilled lazily by the detail endpoint (see `get_track_properties`),
  // genres and the year by the tags_v-driven re-read on the next scan.
  // `tags_v` records which tag-reading version produced each row (see
  // CURRENT_TAGS_VERSION); existing rows default to NULL, which reads as older
  // than any version and so triggers a one-time re-read on the next scan.
  // `release_date` deliberately does *not* come with a tags_v bump: re-reading
  // every file on a large library sitting on slow removable storage costs
  // hours, and the string is derivable from the very tag the row's `year`
  // already came from. The detail endpoint backfills it per track on first
  // view instead (see `update_track_release_date`).
  for (column, ty) in [
    ("genres", "TEXT"),
    ("year", "INTEGER"),
    ("release_date", "TEXT"),
    ("duration_secs", "INTEGER"),
    ("bitrate_kbps", "INTEGER"),
    ("sample_rate_hz", "INTEGER"),
    ("bit_depth", "INTEGER"),
    ("channels", "INTEGER"),
    ("format", "TEXT"),
    ("tags_v", "INTEGER"),
  ] {
    if !column_exists(conn, "tracks", column)? {
      conn
        .execute(&format!("ALTER TABLE tracks ADD COLUMN {column} {ty}"), [])?;
    }
  }
  // Migrate databases whose cover art still lives inline in `tracks`. Storing
  // ~tens-of-KB cover BLOBs in the hot table forced every full-table scan —
  // notably the per-scan stamp load (`load_track_stamps`) — to page through
  // gigabytes of image data just to reach a few small columns, which is why an
  // initial scan could crawl for hours. Move the art into the `track_covers`
  // side table (created above), then drop the dead columns and reclaim the
  // freed space. `INSERT OR IGNORE` makes the copy idempotent so a crash
  // between the copy and the column drops converges on re-run. `ALTER TABLE
  // DROP COLUMN` rewrites each row without the BLOB; VACUUM then shrinks the
  // file from the freed pages.
  if column_exists(conn, "tracks", "cover_blob")? {
    conn.execute_batch(
      "INSERT OR IGNORE INTO track_covers (path, cover_blob, cover_mime)
         SELECT path, cover_blob, cover_mime FROM tracks
         WHERE cover_blob IS NOT NULL;
       ALTER TABLE tracks DROP COLUMN cover_blob;
       ALTER TABLE tracks DROP COLUMN cover_mime;",
    )?;
    // VACUUM must run outside any transaction, hence its own batch.
    conn.execute_batch("VACUUM")?;
  }
  // Drop the negative half of the waveform cache on every start. A NULL `peaks`
  // row means "this file could not be decoded", but that verdict depends on the
  // decoders available at the time, not on the file: a track whose codec needs
  // the ffmpeg fallback (Opus, WMA) records as undecodable when ffmpeg is
  // missing — or merely unreachable, as under launchd's bare PATH — and would
  // otherwise keep reading as undecodable forever once the tool is there.
  // Re-deciding costs one decode attempt per genuinely-undecodable file per
  // start, and only when something actually asks for its waveform; the
  // successful rows, which are the expensive ones, are left alone.
  conn.execute("DELETE FROM track_waveforms WHERE peaks IS NULL", [])?;
  conn.execute(
    "INSERT INTO meta (key, value) VALUES ('schema_version', ?1)
     ON CONFLICT(key) DO NOTHING",
    params![SCHEMA_VERSION.to_string()],
  )?;
  Ok(())
}

// Whether `table` has a column named `column`, via `PRAGMA table_info`.
fn column_exists(
  conn: &Conn,
  table: &str,
  column: &str,
) -> rusqlite::Result<bool> {
  let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
  let mut rows = stmt.query([])?;
  while let Some(row) = rows.next()? {
    let name: String = row.get(1)?;
    if name == column {
      return Ok(true);
    }
  }
  Ok(false)
}

// Track cache -----------------------------------------------------------------

// Path -> (mtime, size, tags_v) for every cached track, used by the scan to
// decide which files to re-read. A row is re-read when its mtime/size changed
// *or* its `tags_v` is older than CURRENT_TAGS_VERSION (NULL, from a row that
// predates the column, reads as 0 — older than any version). `TagStamp` gives
// these three the same name at both ends.
pub type TagStamp = (i64, i64, i64);

pub fn load_track_stamps(
  conn: &Conn,
) -> rusqlite::Result<HashMap<String, TagStamp>> {
  let mut stmt =
    conn.prepare("SELECT path, mtime, size, tags_v FROM tracks")?;
  let rows = stmt.query_map([], |r| {
    Ok((
      r.get::<_, String>(0)?,
      (
        r.get::<_, i64>(1)?,
        r.get::<_, i64>(2)?,
        // NULL (pre-column rows) → 0, which is older than CURRENT_TAGS_VERSION.
        r.get::<_, Option<i64>>(3)?.unwrap_or(0),
      ),
    ))
  })?;
  let mut map = HashMap::new();
  for row in rows {
    let (path, stamp) = row?;
    map.insert(path, stamp);
  }
  Ok(map)
}

pub fn upsert_track(conn: &Conn, t: &CachedTrack) -> rusqlite::Result<()> {
  // The credited artists are stored as a JSON array so the multi-artist list
  // round-trips without a delimiter that could collide with an artist name.
  let artists_json =
    serde_json::to_string(&t.artists).unwrap_or_else(|_| "[]".to_string());
  let genres_json =
    serde_json::to_string(&t.genres).unwrap_or_else(|_| "[]".to_string());
  // The tag/property columns and the cover BLOB live in separate tables, so an
  // upsert touches both. A transaction keeps them consistent: a track is never
  // left with a stale cover, and the `track_covers` insert always finds its
  // parent `tracks` row (the FK it references).
  let tx = conn.unchecked_transaction()?;
  tx.execute(
    "INSERT INTO tracks
       (path, mtime, size, artists, title, genres, year, release_date, lyrics,
        date_added, has_cover, duration_secs, bitrate_kbps, sample_rate_hz,
        bit_depth, channels, format, tags_v)
     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
     ON CONFLICT(path) DO UPDATE SET
       mtime=excluded.mtime, size=excluded.size, artists=excluded.artists,
       title=excluded.title, genres=excluded.genres, year=excluded.year,
       release_date=excluded.release_date,
       lyrics=excluded.lyrics, date_added=excluded.date_added,
       has_cover=excluded.has_cover, duration_secs=excluded.duration_secs,
       bitrate_kbps=excluded.bitrate_kbps, sample_rate_hz=excluded.sample_rate_hz,
       bit_depth=excluded.bit_depth, channels=excluded.channels, format=excluded.format,
       tags_v=excluded.tags_v",
    params![
      t.path,
      t.mtime,
      t.size,
      artists_json,
      t.title,
      genres_json,
      t.year,
      t.release_date,
      t.lyrics,
      t.date_added,
      t.has_cover as i64,
      t.props.duration_secs,
      t.props.bitrate_kbps,
      t.props.sample_rate_hz,
      t.props.bit_depth,
      t.props.channels,
      t.props.format,
      CURRENT_TAGS_VERSION,
    ],
  )?;
  // Only tracks with embedded art get a `track_covers` row; a re-scan that no
  // longer finds a cover (or a known-no-cover track) removes any stale one so
  // the negative cache — `has_cover = 0`, no cover row — stays accurate.
  match &t.cover_blob {
    Some(blob) => tx.execute(
      "INSERT INTO track_covers (path, cover_blob, cover_mime) VALUES (?1, ?2, ?3)
       ON CONFLICT(path) DO UPDATE SET
         cover_blob=excluded.cover_blob, cover_mime=excluded.cover_mime",
      params![t.path, blob, t.cover_mime],
    )?,
    None => {
      tx.execute("DELETE FROM track_covers WHERE path = ?1", params![t.path])?
    }
  };
  tx.commit()?;
  Ok(())
}

pub fn delete_track(conn: &Conn, path: &str) -> rusqlite::Result<()> {
  conn.execute("DELETE FROM tracks WHERE path = ?1", params![path])?;
  Ok(())
}

// Read a value from the `meta` key-value table, `None` if the key is absent.
pub fn get_meta(conn: &Conn, key: &str) -> rusqlite::Result<Option<String>> {
  conn
    .query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| {
      r.get::<_, String>(0)
    })
    .optional()
}

// Upsert a value into the `meta` key-value table.
pub fn set_meta(conn: &Conn, key: &str, value: &str) -> rusqlite::Result<()> {
  conn.execute(
    "INSERT INTO meta (key, value) VALUES (?1, ?2)
     ON CONFLICT(key) DO UPDATE SET value=excluded.value",
    params![key, value],
  )?;
  Ok(())
}

// Build the in-memory catalog projection. Ordered by path so IDs (the row
// index) stay deterministic across restarts, matching the previous
// `build_catalog` behavior.
pub fn load_catalog(conn: &Conn) -> rusqlite::Result<crate::Catalog> {
  let mut stmt = conn.prepare(
    "SELECT artists, title, genres, year, release_date, path
     FROM tracks ORDER BY path",
  )?;
  let rows = stmt.query_map([], |r| {
    Ok((
      r.get::<_, String>(0)?,
      r.get::<_, String>(1)?,
      r.get::<_, Option<String>>(2)?,
      r.get::<_, Option<i64>>(3)?,
      r.get::<_, Option<String>>(4)?,
      r.get::<_, String>(5)?,
    ))
  })?;
  let mut tracks = Vec::new();
  for (id, row) in rows.enumerate() {
    let (artists_raw, title, genres_raw, year, release_date, path) = row?;
    // Fresh rows hold a JSON array; rows migrated from the old single-string
    // `artist` column are parsed with the same separator logic used at read
    // time. Either way, never leave the list empty.
    let mut artists = serde_json::from_str::<Vec<String>>(&artists_raw)
      .unwrap_or_else(|_| crate::split_artists(&artists_raw));
    if artists.is_empty() {
      artists.push(crate::UNKNOWN_ARTIST.to_string());
    }
    // NULL (a row that predates the column, healed on the next scan via the
    // tags_v bump) reads as "no genres" rather than failing the load.
    let genres = genres_raw
      .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
      .unwrap_or_default();
    tracks.push(crate::Track {
      id,
      artists,
      title,
      genres,
      // Same story as genres: NULL on rows that predate the column, healed by
      // the tags_v bump on the next scan.
      year: year.map(|y| y as i32),
      // NULL on rows cached before this column was backfilled — unlike
      // `year`/`genres` no tags_v bump heals those, so the song list falls
      // back to the year (see `track_to_song`).
      release_date,
      path: PathBuf::from(path),
      // Filled in by `assign_track_slugs` below, once all tracks are loaded
      // and (artist, title) collisions can be detected.
      slug: String::new(),
    });
  }
  crate::assign_track_slugs(&mut tracks);
  Ok(crate::Catalog { tracks })
}

// Lyrics + DATE_ADDED + release date for the song-detail endpoint. Returns
// None if the track has not been cached yet (e.g. an in-flight initial scan).
// A `None` release date on a row whose `year` is set means the row predates
// the column, signaling the caller to backfill it from disk.
pub type TrackDetail = (Option<String>, Option<String>, Option<String>);

pub fn get_track_detail(
  conn: &Conn,
  path: &str,
) -> rusqlite::Result<Option<TrackDetail>> {
  conn
    .query_row(
      "SELECT lyrics, date_added, release_date FROM tracks WHERE path = ?1",
      params![path],
      |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .optional()
}

// Paths of cached tracks whose release date is missing although the row has a
// year — the two come from the same tag, so that combination means the row was
// written before the column existed. The scan re-reads exactly these files to
// backfill the full date (see `backfill_release_dates`); rows with no year have
// no date to find and are left alone.
pub fn paths_missing_release_date(
  conn: &Conn,
) -> rusqlite::Result<Vec<String>> {
  let mut stmt = conn.prepare(
    "SELECT path FROM tracks
     WHERE release_date IS NULL AND year IS NOT NULL
     ORDER BY path",
  )?;
  let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
  rows.collect()
}

// Lazily backfill the release-date column for an already-cached track, leaving
// every other column (tags, cover, stamps) untouched. Used when the detail
// endpoint reads a row written before the column existed; adding it via a
// tags_v bump would re-read the whole library instead.
pub fn update_track_release_date(
  conn: &Conn,
  path: &str,
  release_date: Option<&str>,
) -> rusqlite::Result<()> {
  conn.execute(
    "UPDATE tracks SET release_date=?2 WHERE path=?1",
    params![path, release_date],
  )?;
  Ok(())
}

// Technical audio properties + on-disk file size for the song-detail endpoint,
// or None if the track has not been cached yet. `format == None` means the
// row predates these columns (or the file couldn't be probed), signaling the
// caller to backfill from disk.
pub fn get_track_properties(
  conn: &Conn,
  path: &str,
) -> rusqlite::Result<Option<(AudioProps, i64)>> {
  conn
    .query_row(
      "SELECT duration_secs, bitrate_kbps, sample_rate_hz, bit_depth, channels,
              format, size
       FROM tracks WHERE path = ?1",
      params![path],
      |r| {
        Ok((
          AudioProps {
            duration_secs: r.get(0)?,
            bitrate_kbps: r.get(1)?,
            sample_rate_hz: r.get(2)?,
            bit_depth: r.get(3)?,
            channels: r.get(4)?,
            format: r.get(5)?,
          },
          r.get(6)?,
        ))
      },
    )
    .optional()
}

// Lazily backfill the audio-property columns for an already-cached track,
// leaving all other columns (tags, cover, stamps) untouched. Used when the
// detail endpoint reads a row that predates these columns.
pub fn update_track_properties(
  conn: &Conn,
  path: &str,
  props: &AudioProps,
) -> rusqlite::Result<()> {
  conn.execute(
    "UPDATE tracks SET duration_secs=?2, bitrate_kbps=?3, sample_rate_hz=?4,
       bit_depth=?5, channels=?6, format=?7 WHERE path=?1",
    params![
      path,
      props.duration_secs,
      props.bitrate_kbps,
      props.sample_rate_hz,
      props.bit_depth,
      props.channels,
      props.format,
    ],
  )?;
  Ok(())
}

// Cover art for the cover endpoint. Returns None if the track has not been
// cached yet (distinct from a known-no-cover track, where `has_cover` is false).
pub fn get_cover(
  conn: &Conn,
  path: &str,
) -> rusqlite::Result<Option<CachedCover>> {
  // The cover BLOB lives in `track_covers`; a LEFT JOIN yields NULL blob/mime
  // for known-no-cover tracks (`has_cover = 0`, no cover row). A missing
  // `tracks` row still means "not scanned yet" and returns None.
  conn
    .query_row(
      "SELECT t.has_cover, c.cover_blob, c.cover_mime
       FROM tracks t LEFT JOIN track_covers c ON c.path = t.path
       WHERE t.path = ?1",
      params![path],
      |r| Ok((r.get::<_, i64>(0)? != 0, r.get(1)?, r.get(2)?)),
    )
    .optional()
}

// Waveform values for the waveform endpoint, or None when nothing usable is
// cached. Unlike tags, waveforms are computed lazily on first request rather
// than by the scan, so the row carries its own stamps: `mtime`/`size` catch an
// edited file, `buckets` a resolution change, and `peaks_v` a change to how the
// shape is measured. A mismatch on any of them reads as uncached and triggers a
// recompute, so an algorithm change heals old rows instead of leaving the
// library drawn half one way and half the other.
pub fn get_waveform(
  conn: &Conn,
  path: &str,
  mtime: i64,
  size: i64,
  buckets: i64,
  peaks_v: i64,
) -> rusqlite::Result<Option<CachedWaveform>> {
  let cached = conn
    .query_row(
      "SELECT peaks FROM track_waveforms
       WHERE path = ?1 AND mtime = ?2 AND size = ?3 AND buckets = ?4
         AND peaks_v = ?5",
      params![path, mtime, size, buckets, peaks_v],
      |r| r.get::<_, Option<Vec<u8>>>(0),
    )
    .optional()?;
  Ok(cached.map(|peaks| match peaks {
    Some(peaks) => CachedWaveform::Peaks(peaks),
    None => CachedWaveform::Unavailable,
  }))
}

// Cache a track's waveform, or `None` to record that the file couldn't be
// decoded.
pub fn set_waveform(
  conn: &Conn,
  path: &str,
  mtime: i64,
  size: i64,
  buckets: i64,
  peaks_v: i64,
  peaks: Option<&[u8]>,
) -> rusqlite::Result<()> {
  conn.execute(
    "INSERT INTO track_waveforms (path, mtime, size, buckets, peaks_v, peaks)
     VALUES (?1, ?2, ?3, ?4, ?5, ?6)
     ON CONFLICT(path) DO UPDATE SET
       mtime=excluded.mtime, size=excluded.size, buckets=excluded.buckets,
       peaks_v=excluded.peaks_v, peaks=excluded.peaks",
    params![path, mtime, size, buckets, peaks_v, peaks],
  )?;
  Ok(())
}

// Playlists -------------------------------------------------------------------

// The playlists of `owner`: a user's id, or `None` for the playlists of a
// single-user instance. `IS` rather than `=` so that NULL matches NULL.
pub fn load_playlists(
  conn: &Conn,
  owner: Option<i64>,
) -> rusqlite::Result<Vec<crate::Playlist>> {
  let mut stmt = conn.prepare(
    "SELECT id, name, created_at, updated_at, sort_order FROM playlists
     WHERE user_id IS ?1 ORDER BY position",
  )?;
  let metas: Vec<(String, String, i64, i64, Option<String>)> = stmt
    .query_map(params![owner], |r| {
      Ok((
        r.get::<_, String>(0)?,
        r.get::<_, String>(1)?,
        r.get::<_, i64>(2)?,
        r.get::<_, i64>(3)?,
        r.get::<_, Option<String>>(4)?,
      ))
    })?
    .collect::<rusqlite::Result<Vec<_>>>()?;
  drop(stmt);

  let mut playlists = Vec::with_capacity(metas.len());
  for (id, name, created_at, updated_at, sort_order) in metas {
    let tracks = load_playlist_tracks(conn, &id)?;
    playlists.push(crate::Playlist {
      id,
      name,
      tracks,
      created_at: created_at as u64,
      updated_at: updated_at as u64,
      sort_order,
    });
  }
  Ok(playlists)
}

fn load_playlist_tracks(
  conn: &Conn,
  playlist_id: &str,
) -> rusqlite::Result<Vec<crate::TrackRef>> {
  let mut stmt = conn.prepare(
    "SELECT artist, title, added_at, slug FROM playlist_tracks WHERE playlist_id = ?1 ORDER BY position",
  )?;
  let rows = stmt.query_map(params![playlist_id], |r| {
    Ok(crate::TrackRef {
      artist: r.get(0)?,
      title: r.get(1)?,
      added_at: r.get(2)?,
      slug: r.get(3)?,
    })
  })?;
  rows.collect()
}

// Whether the database is still untouched, i.e. a legacy import may run.
pub fn may_import_playlists(conn: &Conn) -> rusqlite::Result<bool> {
  conn.query_row(
    "SELECT NOT EXISTS (SELECT 1 FROM playlists)
       AND NOT EXISTS (SELECT 1 FROM users)",
    [],
    |r| r.get(0),
  )
}

// Persist the full playlist set of `owner` (see `load_playlists`), leaving
// everybody else's alone. A user's collection is small and only one
// writer ever runs, so a delete-all + reinsert inside a transaction is the
// simplest correct approach. The playlist_tracks rows are removed via the
// ON DELETE CASCADE foreign key.
pub fn save_playlists(
  conn: &Conn,
  owner: Option<i64>,
  playlists: &[crate::Playlist],
) -> rusqlite::Result<()> {
  let tx = conn.unchecked_transaction()?;
  tx.execute("DELETE FROM playlists WHERE user_id IS ?1", params![owner])?;
  for (pos, p) in playlists.iter().enumerate() {
    tx.execute(
      "INSERT INTO playlists (id, name, created_at, updated_at, position, sort_order, user_id)
       VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
      params![
        p.id,
        p.name,
        p.created_at as i64,
        p.updated_at as i64,
        pos as i64,
        p.sort_order,
        owner
      ],
    )?;
    for (tpos, t) in p.tracks.iter().enumerate() {
      tx.execute(
        "INSERT INTO playlist_tracks (playlist_id, position, artist, title, added_at, slug)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![p.id, tpos as i64, t.artist, t.title, t.added_at, t.slug],
      )?;
    }
  }
  tx.commit()?;
  Ok(())
}

// Users ----------------------------------------------------------------------
//
// Accounts only matter when the server runs with `require_login`. The catalog
// (`tracks`) is shared by everybody; `user_tracks` holds which of its tracks
// each user has in their library.

#[derive(Debug, Clone, PartialEq)]
pub struct User {
  pub id: i64,
  pub name: String,
}

// An account as listed by the `user list` command.
pub struct UserOverview {
  pub name: String,
  pub gets_new_songs: bool,
  pub songs: i64,
  pub playlists: i64,
}

// Create an account. The first one takes over what a single-user instance had:
// its playlists and all songs, including those that later scans find. Everybody
// else starts empty and picks songs from the catalog.
pub fn create_user(
  conn: &Conn,
  name: &str,
  password_hash: &str,
  now: i64,
) -> rusqlite::Result<User> {
  let tx = conn.unchecked_transaction()?;
  let is_first: bool =
    tx.query_row("SELECT NOT EXISTS (SELECT 1 FROM users)", [], |r| r.get(0))?;
  tx.execute(
    "INSERT INTO users (name, password_hash, gets_new_songs, created_at)
     VALUES (?1, ?2, ?3, ?4)",
    params![name, password_hash, is_first, now],
  )?;
  let id = tx.last_insert_rowid();
  if is_first {
    tx.execute(
      "UPDATE playlists SET user_id = ?1 WHERE user_id IS NULL",
      params![id],
    )?;
    tx.execute(
      "INSERT INTO user_tracks (user_id, path) SELECT ?1, path FROM tracks",
      params![id],
    )?;
  }
  tx.commit()?;
  Ok(User {
    id,
    name: name.to_string(),
  })
}

pub fn list_users(conn: &Conn) -> rusqlite::Result<Vec<UserOverview>> {
  let mut stmt = conn.prepare(
    "SELECT name, gets_new_songs,
       (SELECT COUNT(*) FROM user_tracks WHERE user_id = users.id),
       (SELECT COUNT(*) FROM playlists WHERE user_id = users.id)
     FROM users ORDER BY id",
  )?;
  let rows = stmt.query_map([], |r| {
    Ok(UserOverview {
      name: r.get(0)?,
      gets_new_songs: r.get(1)?,
      songs: r.get(2)?,
      playlists: r.get(3)?,
    })
  })?;
  rows.collect()
}

// The account called `name` (ignoring ASCII case) and its password hash.
pub fn find_user(
  conn: &Conn,
  name: &str,
) -> rusqlite::Result<Option<(User, String)>> {
  conn
    .query_row(
      "SELECT id, name, password_hash FROM users WHERE name = ?1",
      params![name],
      |r| {
        Ok((
          User {
            id: r.get(0)?,
            name: r.get(1)?,
          },
          r.get(2)?,
        ))
      },
    )
    .optional()
}

// Change a password and end the user's sessions, except the one it was changed
// from (if any).
pub fn set_password(
  conn: &Conn,
  user_id: i64,
  password_hash: &str,
  keep_session: Option<&str>,
) -> rusqlite::Result<()> {
  let tx = conn.unchecked_transaction()?;
  tx.execute(
    "UPDATE users SET password_hash = ?2 WHERE id = ?1",
    params![user_id, password_hash],
  )?;
  tx.execute(
    "DELETE FROM sessions WHERE user_id = ?1 AND token_hash IS NOT ?2",
    params![user_id, keep_session],
  )?;
  tx.commit()
}

// Delete an account with its sessions, library and playlists (by cascade).
pub fn delete_user(conn: &Conn, user_id: i64) -> rusqlite::Result<()> {
  conn.execute("DELETE FROM users WHERE id = ?1", params![user_id])?;
  Ok(())
}

// Record a session, and drop those created before `expired_before`.
pub fn create_session(
  conn: &Conn,
  token_hash: &str,
  user_id: i64,
  now: i64,
  expired_before: i64,
) -> rusqlite::Result<()> {
  conn.execute(
    "DELETE FROM sessions WHERE created_at < ?1",
    params![expired_before],
  )?;
  conn.execute(
    "INSERT INTO sessions (token_hash, user_id, created_at)
     VALUES (?1, ?2, ?3)",
    params![token_hash, user_id, now],
  )?;
  Ok(())
}

pub fn session_user(
  conn: &Conn,
  token_hash: &str,
  expired_before: i64,
) -> rusqlite::Result<Option<User>> {
  conn
    .query_row(
      "SELECT users.id, users.name
       FROM sessions JOIN users ON users.id = sessions.user_id
       WHERE token_hash = ?1 AND sessions.created_at >= ?2",
      params![token_hash, expired_before],
      |r| {
        Ok(User {
          id: r.get(0)?,
          name: r.get(1)?,
        })
      },
    )
    .optional()
}

pub fn delete_session(conn: &Conn, token_hash: &str) -> rusqlite::Result<()> {
  conn.execute(
    "DELETE FROM sessions WHERE token_hash = ?1",
    params![token_hash],
  )?;
  Ok(())
}

// Paths of the tracks in a user's library.
pub fn load_library(
  conn: &Conn,
  user_id: i64,
) -> rusqlite::Result<HashSet<String>> {
  let mut stmt =
    conn.prepare("SELECT path FROM user_tracks WHERE user_id = ?1")?;
  let rows = stmt.query_map(params![user_id], |r| r.get(0))?;
  rows.collect()
}

pub fn is_in_library(
  conn: &Conn,
  user_id: i64,
  path: &str,
) -> rusqlite::Result<bool> {
  conn.query_row(
    "SELECT EXISTS
       (SELECT 1 FROM user_tracks WHERE user_id = ?1 AND path = ?2)",
    params![user_id, path],
    |r| r.get(0),
  )
}

// Add tracks to a user's library; returns how many weren't in it yet.
pub fn add_to_library(
  conn: &Conn,
  user_id: i64,
  paths: &[String],
) -> rusqlite::Result<usize> {
  let tx = conn.unchecked_transaction()?;
  let mut added = 0;
  {
    // Selecting from `tracks` skips a path that a concurrent scan just pruned,
    // which would otherwise violate the foreign key.
    let mut stmt = tx.prepare(
      "INSERT OR IGNORE INTO user_tracks (user_id, path)
       SELECT ?1, path FROM tracks WHERE path = ?2",
    )?;
    for path in paths {
      added += stmt.execute(params![user_id, path])?;
    }
  }
  tx.commit()?;
  Ok(added)
}

// Remove tracks from a user's library; returns how many were in it.
pub fn remove_from_library(
  conn: &Conn,
  user_id: i64,
  paths: &[String],
) -> rusqlite::Result<usize> {
  let tx = conn.unchecked_transaction()?;
  let mut removed = 0;
  {
    let mut stmt =
      tx.prepare("DELETE FROM user_tracks WHERE user_id = ?1 AND path = ?2")?;
    for path in paths {
      removed += stmt.execute(params![user_id, path])?;
    }
  }
  tx.commit()?;
  Ok(removed)
}

// Add a track that a scan just found to the libraries that get new songs.
pub fn add_new_track(conn: &Conn, path: &str) -> rusqlite::Result<()> {
  conn.execute(
    "INSERT OR IGNORE INTO user_tracks (user_id, path)
     SELECT id, ?1 FROM users WHERE gets_new_songs",
    params![path],
  )?;
  Ok(())
}

// Give everybody who has the track at `old_path` the one at `new_path` as well,
// for a file that was moved on disk.
pub fn copy_library_entries(
  conn: &Conn,
  old_path: &str,
  new_path: &str,
) -> rusqlite::Result<()> {
  conn.execute(
    "INSERT OR IGNORE INTO user_tracks (user_id, path)
     SELECT user_id, ?2 FROM user_tracks WHERE path = ?1",
    params![old_path, new_path],
  )?;
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  // A fresh, isolated on-disk database per test. A unique name avoids clashes
  // between tests running in parallel; a file (rather than `:memory:`) is used
  // because each pooled connection to an in-memory database is a *separate*
  // database. The pool is capped at one connection so the test always talks to
  // the same database. Stale files from a previous run are removed first.
  fn temp_pool(name: &str) -> Pool {
    let mut path = std::env::temp_dir();
    path.push(format!("tunediver-test-{name}.db"));
    for suffix in ["", "-wal", "-shm"] {
      let p = PathBuf::from(format!("{}{}", path.display(), suffix));
      let _ = std::fs::remove_file(&p);
    }
    let manager = SqliteConnectionManager::file(&path)
      .with_init(|c| c.execute_batch("PRAGMA foreign_keys=ON;"));
    let pool = r2d2::Pool::builder().max_size(1).build(manager).unwrap();
    init_schema(&pool.get().unwrap()).unwrap();
    pool
  }

  fn sample_track(path: &str) -> CachedTrack {
    CachedTrack {
      path: path.to_string(),
      mtime: 100,
      size: 200,
      artists: vec!["Artist".to_string()],
      title: "Title".to_string(),
      genres: Vec::new(),
      year: None,
      release_date: None,
      lyrics: None,
      date_added: None,
      has_cover: false,
      cover_blob: None,
      cover_mime: None,
      props: AudioProps::default(),
    }
  }

  #[test]
  fn load_catalog_orders_by_path_with_sequential_ids() {
    let pool = temp_pool("catalog_order");
    let conn = pool.get().unwrap();
    // Insert out of order; load_catalog must sort by path and assign ids 0..n.
    for p in ["/m/c.mp3", "/m/a.mp3", "/m/b.mp3"] {
      upsert_track(&conn, &sample_track(p)).unwrap();
    }
    let catalog = load_catalog(&conn).unwrap();
    let rows: Vec<(usize, String)> = catalog
      .tracks
      .iter()
      .map(|t| (t.id, t.path.to_string_lossy().into_owned()))
      .collect();
    assert_eq!(
      rows,
      vec![
        (0, "/m/a.mp3".to_string()),
        (1, "/m/b.mp3".to_string()),
        (2, "/m/c.mp3".to_string()),
      ]
    );
  }

  #[test]
  fn artists_round_trip_as_json_and_legacy_string_falls_back() {
    let pool = temp_pool("artists_json");
    let conn = pool.get().unwrap();

    // A multi-artist, multi-genre track round-trips through the JSON columns.
    let mut t = sample_track("/m/collab.mp3");
    t.artists = vec!["Kenny Garrett".to_string(), "Brad Mehldau".to_string()];
    t.genres = vec!["Jazz".to_string(), "Post-Bop".to_string()];
    upsert_track(&conn, &t).unwrap();

    // A row left behind by the pre-JSON schema: a single delimited string in
    // the (now renamed) column and no genres column value. load_catalog must
    // split the artists via the fallback and read the genres as empty.
    conn
      .execute(
        "INSERT INTO tracks (path, mtime, size, artists, title)
         VALUES ('/m/legacy.mp3', 1, 2, 'Bobby McFerrin / Chick Corea', 'X')",
        [],
      )
      .unwrap();

    let catalog = load_catalog(&conn).unwrap();
    let by_path = |p: &str| {
      catalog
        .tracks
        .iter()
        .find(|t| t.path.to_string_lossy() == p)
        .unwrap()
    };
    assert_eq!(
      by_path("/m/collab.mp3").artists,
      vec!["Kenny Garrett".to_string(), "Brad Mehldau".to_string()]
    );
    assert_eq!(
      by_path("/m/collab.mp3").genres,
      vec!["Jazz".to_string(), "Post-Bop".to_string()]
    );
    assert_eq!(
      by_path("/m/legacy.mp3").artists,
      vec!["Bobby McFerrin".to_string(), "Chick Corea".to_string()]
    );
    assert!(by_path("/m/legacy.mp3").genres.is_empty());
  }

  #[test]
  fn stale_tags_version_flags_row_for_reread() {
    let pool = temp_pool("tags_v");
    let conn = pool.get().unwrap();

    // A freshly upserted row records the current tag-reading version.
    upsert_track(&conn, &sample_track("/m/fresh.mp3")).unwrap();
    // A row left by the pre-`tags_v` schema: NULL version, which must read
    // back as 0 (older than any version) so the scan re-reads it.
    conn
      .execute(
        "INSERT INTO tracks (path, mtime, size, artists, title)
         VALUES ('/m/legacy.mp3', 5, 6, '[\"A\"]', 'T')",
        [],
      )
      .unwrap();

    let stamps = load_track_stamps(&conn).unwrap();
    assert_eq!(
      stamps.get("/m/fresh.mp3"),
      Some(&(100, 200, CURRENT_TAGS_VERSION))
    );
    // Legacy row: stamps preserved, version reads as 0 → re-read next scan.
    assert_eq!(stamps.get("/m/legacy.mp3"), Some(&(5, 6, 0)));
    assert!(0 < CURRENT_TAGS_VERSION);
  }

  #[test]
  fn upsert_replaces_existing_row_by_path() {
    let pool = temp_pool("upsert_replace");
    let conn = pool.get().unwrap();
    upsert_track(&conn, &sample_track("/m/song.mp3")).unwrap();
    let mut updated = sample_track("/m/song.mp3");
    updated.title = "New Title".to_string();
    updated.mtime = 999;
    upsert_track(&conn, &updated).unwrap();

    let catalog = load_catalog(&conn).unwrap();
    assert_eq!(catalog.tracks.len(), 1, "same path must not duplicate");
    assert_eq!(catalog.tracks[0].title, "New Title");

    let stamps = load_track_stamps(&conn).unwrap();
    assert_eq!(
      stamps.get("/m/song.mp3"),
      Some(&(999, 200, CURRENT_TAGS_VERSION))
    );
  }

  #[test]
  fn track_stamps_drive_change_detection() {
    let pool = temp_pool("stamps");
    let conn = pool.get().unwrap();
    let mut a = sample_track("/m/a.mp3");
    a.mtime = 10;
    a.size = 20;
    upsert_track(&conn, &a).unwrap();
    let stamps = load_track_stamps(&conn).unwrap();
    assert_eq!(
      stamps.get("/m/a.mp3"),
      Some(&(10, 20, CURRENT_TAGS_VERSION))
    );
    assert_eq!(stamps.get("/m/missing.mp3"), None);
  }

  #[test]
  fn delete_track_removes_row() {
    let pool = temp_pool("delete");
    let conn = pool.get().unwrap();
    upsert_track(&conn, &sample_track("/m/a.mp3")).unwrap();
    delete_track(&conn, "/m/a.mp3").unwrap();
    assert!(load_catalog(&conn).unwrap().tracks.is_empty());
  }

  #[test]
  fn track_detail_returns_cached_values_or_none() {
    let pool = temp_pool("detail");
    let conn = pool.get().unwrap();
    let mut t = sample_track("/m/a.mp3");
    t.lyrics = Some("la la".to_string());
    t.date_added = Some("2024-01-01".to_string());
    t.release_date = Some("1968-05-03".to_string());
    upsert_track(&conn, &t).unwrap();

    let got = get_track_detail(&conn, "/m/a.mp3").unwrap();
    assert_eq!(
      got,
      Some((
        Some("la la".to_string()),
        Some("2024-01-01".to_string()),
        Some("1968-05-03".to_string()),
      ))
    );
    // Unknown path → None (e.g. an in-flight initial scan).
    assert_eq!(get_track_detail(&conn, "/m/missing.mp3").unwrap(), None);
  }

  #[test]
  fn release_date_backfills_without_touching_other_columns() {
    let pool = temp_pool("release_date_backfill");
    let conn = pool.get().unwrap();
    // A row as written before the column existed: a year, but no date string.
    let mut t = sample_track("/m/a.mp3");
    t.year = Some(1968);
    t.lyrics = Some("la la".to_string());
    upsert_track(&conn, &t).unwrap();

    update_track_release_date(&conn, "/m/a.mp3", Some("1968-05-03")).unwrap();
    assert_eq!(
      get_track_detail(&conn, "/m/a.mp3").unwrap(),
      Some((
        Some("la la".to_string()),
        None,
        Some("1968-05-03".to_string())
      ))
    );
    assert_eq!(load_catalog(&conn).unwrap().tracks[0].year, Some(1968));
  }

  #[test]
  fn missing_release_dates_lists_only_dated_rows_without_a_date_string() {
    let pool = temp_pool("missing_release_dates");
    let conn = pool.get().unwrap();

    // Pre-column row: a year, no date string — needs the backfill.
    let mut stale = sample_track("/m/stale.mp3");
    stale.year = Some(1968);
    upsert_track(&conn, &stale).unwrap();
    // Already backfilled — nothing to do.
    let mut fresh = sample_track("/m/fresh.mp3");
    fresh.year = Some(1975);
    fresh.release_date = Some("1975-02-11".to_string());
    upsert_track(&conn, &fresh).unwrap();
    // Untagged: no year means there is no date on disk to find, so re-reading
    // it every scan would be pure waste.
    upsert_track(&conn, &sample_track("/m/undated.mp3")).unwrap();

    assert_eq!(
      paths_missing_release_date(&conn).unwrap(),
      vec!["/m/stale.mp3".to_string()]
    );

    // Once backfilled the pass finds nothing, so it does not repeat.
    update_track_release_date(&conn, "/m/stale.mp3", Some("1968-05-03"))
      .unwrap();
    assert!(paths_missing_release_date(&conn).unwrap().is_empty());
  }

  #[test]
  fn cover_positive_and_negative_cache() {
    let pool = temp_pool("cover");
    let conn = pool.get().unwrap();

    // Track with embedded art.
    let mut with = sample_track("/m/with.mp3");
    with.has_cover = true;
    with.cover_blob = Some(vec![1, 2, 3]);
    with.cover_mime = Some("image/png".to_string());
    upsert_track(&conn, &with).unwrap();

    // Track known to have no art (negative cache).
    upsert_track(&conn, &sample_track("/m/without.mp3")).unwrap();

    assert_eq!(
      get_cover(&conn, "/m/with.mp3").unwrap(),
      Some((true, Some(vec![1, 2, 3]), Some("image/png".to_string())))
    );
    let (has, blob, _) = get_cover(&conn, "/m/without.mp3").unwrap().unwrap();
    assert!(!has, "no-cover track must be cached as has_cover=false");
    assert!(blob.is_none());
    // Not-yet-scanned track → None (distinct from a known-no-cover track).
    assert_eq!(get_cover(&conn, "/m/missing.mp3").unwrap(), None);
  }

  #[test]
  fn init_schema_keeps_waveforms_but_drops_undecodable_marks() {
    let pool = temp_pool("waveform_negative_cache");
    let conn = pool.get().unwrap();
    upsert_track(&conn, &sample_track("/m/decoded.mp3")).unwrap();
    upsert_track(&conn, &sample_track("/m/undecodable.opus")).unwrap();
    set_waveform(&conn, "/m/decoded.mp3", 100, 200, 400, 2, Some(&[1, 2, 3]))
      .unwrap();
    set_waveform(&conn, "/m/undecodable.opus", 100, 200, 400, 2, None).unwrap();

    // A restart re-decides which files are undecodable, since that verdict
    // depends on the decoders installed rather than on the file itself.
    init_schema(&conn).unwrap();

    assert!(matches!(
      get_waveform(&conn, "/m/decoded.mp3", 100, 200, 400, 2).unwrap(),
      Some(CachedWaveform::Peaks(ref peaks)) if peaks == &[1, 2, 3]
    ));
    assert_eq!(
      get_waveform(&conn, "/m/undecodable.opus", 100, 200, 400, 2).unwrap(),
      None
    );
  }

  #[test]
  fn rescan_without_cover_clears_stale_cover_row() {
    let pool = temp_pool("cover_removal");
    let conn = pool.get().unwrap();

    // A track that first had embedded art...
    let mut t = sample_track("/m/a.mp3");
    t.has_cover = true;
    t.cover_blob = Some(vec![9, 9, 9]);
    t.cover_mime = Some("image/jpeg".to_string());
    upsert_track(&conn, &t).unwrap();
    assert_eq!(
      get_cover(&conn, "/m/a.mp3").unwrap(),
      Some((true, Some(vec![9, 9, 9]), Some("image/jpeg".to_string())))
    );

    // ...loses it on a later re-scan (art stripped from the file). The stale
    // cover row must be removed so the negative cache is accurate.
    let plain = sample_track("/m/a.mp3");
    upsert_track(&conn, &plain).unwrap();
    let (has, blob, _) = get_cover(&conn, "/m/a.mp3").unwrap().unwrap();
    assert!(!has);
    assert!(blob.is_none());
    let cover_rows: i64 = conn
      .query_row("SELECT COUNT(*) FROM track_covers", [], |r| r.get(0))
      .unwrap();
    assert_eq!(cover_rows, 0, "cover row must not linger after removal");
  }

  #[test]
  fn init_schema_migrates_inline_covers_to_side_table() {
    // Build a pool WITHOUT init_schema so we can stand up a legacy `tracks`
    // table whose cover art still lives inline, exactly as older databases had.
    let mut path = std::env::temp_dir();
    path.push("tunediver-test-cover_migration.db");
    for suffix in ["", "-wal", "-shm"] {
      let _ = std::fs::remove_file(format!("{}{}", path.display(), suffix));
    }
    let manager = SqliteConnectionManager::file(&path)
      .with_init(|c| c.execute_batch("PRAGMA foreign_keys=ON;"));
    let pool = r2d2::Pool::builder().max_size(1).build(manager).unwrap();
    let conn = pool.get().unwrap();
    conn
      .execute_batch(
        "CREATE TABLE tracks (
           path TEXT PRIMARY KEY, mtime INTEGER NOT NULL, size INTEGER NOT NULL,
           artists TEXT NOT NULL, title TEXT NOT NULL,
           has_cover INTEGER NOT NULL DEFAULT 0, cover_blob BLOB, cover_mime TEXT
         );
         INSERT INTO tracks (path, mtime, size, artists, title, has_cover, cover_blob, cover_mime)
           VALUES ('/m/art.mp3', 1, 2, '[\"A\"]', 'T', 1, x'0102', 'image/png');
         INSERT INTO tracks (path, mtime, size, artists, title, has_cover)
           VALUES ('/m/plain.mp3', 3, 4, '[\"B\"]', 'U', 0);",
      )
      .unwrap();

    // Running init_schema performs the one-time split.
    init_schema(&conn).unwrap();

    // The dead columns are gone from the hot table...
    assert!(!column_exists(&conn, "tracks", "cover_blob").unwrap());
    assert!(!column_exists(&conn, "tracks", "cover_mime").unwrap());
    // ...and only the track that had art carries a cover row.
    let cover_rows: i64 = conn
      .query_row("SELECT COUNT(*) FROM track_covers", [], |r| r.get(0))
      .unwrap();
    assert_eq!(cover_rows, 1);
    assert_eq!(
      get_cover(&conn, "/m/art.mp3").unwrap(),
      Some((true, Some(vec![1, 2]), Some("image/png".to_string())))
    );
    let (has, blob, _) = get_cover(&conn, "/m/plain.mp3").unwrap().unwrap();
    assert!(!has);
    assert!(blob.is_none());

    // Idempotent: a second run (columns already dropped) is a no-op.
    init_schema(&conn).unwrap();
    assert_eq!(
      get_cover(&conn, "/m/art.mp3").unwrap(),
      Some((true, Some(vec![1, 2]), Some("image/png".to_string())))
    );
  }

  #[test]
  fn audio_properties_round_trip_and_backfill() {
    let pool = temp_pool("audio_props");
    let conn = pool.get().unwrap();

    // A freshly scanned track carries its properties through the upsert.
    let mut t = sample_track("/m/a.mp3");
    t.props = AudioProps {
      duration_secs: Some(215),
      bitrate_kbps: Some(320),
      sample_rate_hz: Some(44_100),
      bit_depth: None, // lossy formats report no bit depth
      channels: Some(2),
      format: Some("MP3".to_string()),
    };
    upsert_track(&conn, &t).unwrap();
    let (props, size) =
      get_track_properties(&conn, "/m/a.mp3").unwrap().unwrap();
    assert_eq!(props, t.props);
    assert_eq!(size, 200);

    // A row that predates these columns reads back a default (format == None),
    // and update_track_properties backfills it without touching other columns.
    upsert_track(&conn, &sample_track("/m/b.mp3")).unwrap();
    let (empty, _) = get_track_properties(&conn, "/m/b.mp3").unwrap().unwrap();
    assert_eq!(empty.format, None);
    let backfilled = AudioProps {
      duration_secs: Some(10),
      bitrate_kbps: Some(1000),
      sample_rate_hz: Some(48_000),
      bit_depth: Some(24),
      channels: Some(1),
      format: Some("FLAC".to_string()),
    };
    update_track_properties(&conn, "/m/b.mp3", &backfilled).unwrap();
    let (got, _) = get_track_properties(&conn, "/m/b.mp3").unwrap().unwrap();
    assert_eq!(got, backfilled);

    // Not-yet-scanned track → None.
    assert_eq!(get_track_properties(&conn, "/m/missing.mp3").unwrap(), None);
  }

  #[test]
  fn playlists_round_trip_preserves_order() {
    let pool = temp_pool("pl_round_trip");
    let conn = pool.get().unwrap();
    let playlists = vec![
      crate::Playlist {
        id: "b".to_string(),
        name: "Second".to_string(),
        tracks: vec![crate::TrackRef {
          artist: "Fred".to_string(),
          title: "Robot Poetry".to_string(),
          added_at: Some("2016-08-19T20:09:09Z".to_string()),
          slug: Some("Robot Poetry (0badc0de)".to_string()),
        }],
        created_at: 5,
        updated_at: 6,
        sort_order: Some("added-asc".to_string()),
      },
      crate::Playlist {
        id: "a".to_string(),
        name: "First".to_string(),
        tracks: vec![
          crate::TrackRef {
            artist: "A".to_string(),
            title: "One".to_string(),
            added_at: None,
            slug: None,
          },
          crate::TrackRef {
            artist: "B".to_string(),
            title: "Two".to_string(),
            added_at: None,
            slug: None,
          },
        ],
        created_at: 1,
        updated_at: 2,
        sort_order: None,
      },
    ];
    save_playlists(&conn, None, &playlists).unwrap();

    let loaded = load_playlists(&conn, None).unwrap();
    // Playlist insertion order is preserved via the `position` column...
    let names: Vec<&str> = loaded.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, vec!["Second", "First"]);
    // ...as is the per-playlist track order.
    let second = &loaded[1];
    assert_eq!(second.id, "a");
    assert_eq!(second.created_at, 1);
    let tracks: Vec<(&str, &str)> = second
      .tracks
      .iter()
      .map(|t| (t.artist.as_str(), t.title.as_str()))
      .collect();
    assert_eq!(tracks, vec![("A", "One"), ("B", "Two")]);

    // The per-track `added_at` timestamp survives the round-trip, including
    // the `None` case (tracks with no known add time).
    let first = &loaded[0];
    assert_eq!(
      first.tracks[0].added_at.as_deref(),
      Some("2016-08-19T20:09:09Z")
    );
    assert_eq!(second.tracks[0].added_at, None);

    // A file pin survives the round-trip; unpinned refs stay unpinned.
    assert_eq!(
      first.tracks[0].slug.as_deref(),
      Some("Robot Poetry (0badc0de)")
    );
    assert_eq!(second.tracks[0].slug, None);

    // The per-playlist sort preference survives the round-trip, including the
    // `None` case (sort never changed).
    assert_eq!(first.sort_order.as_deref(), Some("added-asc"));
    assert_eq!(second.sort_order, None);
  }

  #[test]
  fn save_playlists_replaces_previous_set() {
    let pool = temp_pool("pl_replace");
    let conn = pool.get().unwrap();
    save_playlists(
      &conn,
      None,
      &[crate::Playlist {
        id: "old".to_string(),
        name: "Old".to_string(),
        tracks: vec![crate::TrackRef {
          artist: "X".to_string(),
          title: "Y".to_string(),
          added_at: None,
          slug: None,
        }],
        created_at: 1,
        updated_at: 1,
        sort_order: None,
      }],
    )
    .unwrap();
    // Saving a new set replaces the old; cascade clears orphaned tracks.
    save_playlists(
      &conn,
      None,
      &[crate::Playlist {
        id: "new".to_string(),
        name: "New".to_string(),
        tracks: vec![],
        created_at: 2,
        updated_at: 2,
        sort_order: None,
      }],
    )
    .unwrap();

    let loaded = load_playlists(&conn, None).unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].id, "new");

    // No orphaned playlist_tracks rows remain (ON DELETE CASCADE fired).
    let orphans: i64 = conn
      .query_row("SELECT COUNT(*) FROM playlist_tracks", [], |r| r.get(0))
      .unwrap();
    assert_eq!(orphans, 0);
  }

  #[test]
  fn init_schema_strips_legacy_pl_prefix() {
    let pool = temp_pool("pl_prefix_migration");
    let conn = pool.get().unwrap();
    // Simulate a pre-migration database by inserting rows that still carry the
    // legacy `pl_` prefix, including a referencing playlist_tracks row. Foreign
    // keys are on for this connection, so the child row must be inserted with a
    // parent that exists.
    conn
      .execute(
        "INSERT INTO playlists (id, name, created_at, updated_at, position)
         VALUES ('pl_deadbeef', 'Legacy', 1, 1, 0)",
        [],
      )
      .unwrap();
    conn
      .execute(
        "INSERT INTO playlist_tracks
           (playlist_id, position, artist, title, added_at)
         VALUES ('pl_deadbeef', 0, 'A', 'One', NULL)",
        [],
      )
      .unwrap();

    // Re-running init_schema applies the one-time prefix-stripping migration.
    init_schema(&conn).unwrap();

    let loaded = load_playlists(&conn, None).unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].id, "deadbeef");
    // The referencing track row was repointed to the stripped id, so the
    // playlist still loads with its track intact.
    assert_eq!(loaded[0].tracks.len(), 1);
    let child_id: String = conn
      .query_row("SELECT playlist_id FROM playlist_tracks", [], |r| r.get(0))
      .unwrap();
    assert_eq!(child_id, "deadbeef");
  }

  #[test]
  fn first_user_adopts_songs_and_playlists() {
    let pool = temp_pool("first_user");
    let conn = pool.get().unwrap();
    for p in ["/m/a.mp3", "/m/b.mp3"] {
      upsert_track(&conn, &sample_track(p)).unwrap();
    }
    let playlist = |id: &str| crate::Playlist {
      id: id.to_string(),
      name: id.to_string(),
      tracks: vec![],
      created_at: 1,
      updated_at: 1,
      sort_order: None,
    };
    save_playlists(&conn, None, &[playlist("p")]).unwrap();

    let me = create_user(&conn, "me", "h", 1).unwrap();
    let dad = create_user(&conn, "dad", "h", 2).unwrap();

    assert_eq!(load_library(&conn, me.id).unwrap().len(), 2);
    assert!(load_library(&conn, dad.id).unwrap().is_empty());

    // Saving one user's playlists leaves the others' alone.
    save_playlists(&conn, Some(dad.id), &[playlist("q")]).unwrap();
    save_playlists(&conn, Some(dad.id), &[playlist("r")]).unwrap();
    let ids = |owner| -> Vec<String> {
      let playlists = load_playlists(&conn, owner).unwrap();
      playlists.into_iter().map(|p| p.id).collect()
    };
    assert_eq!(ids(Some(me.id)), vec!["p"]);
    assert_eq!(ids(Some(dad.id)), vec!["r"]);
    assert!(ids(None).is_empty());

    // Names are unique regardless of case.
    assert!(create_user(&conn, "DAD", "h", 4).is_err());

    // Deleting an account takes its data along, but not the songs.
    delete_user(&conn, dad.id).unwrap();
    assert!(ids(Some(dad.id)).is_empty());
    assert!(load_library(&conn, dad.id).unwrap().is_empty());
    assert_eq!(load_catalog(&conn).unwrap().tracks.len(), 2);
  }

  #[test]
  fn library_survives_rescans_but_not_deletion() {
    let pool = temp_pool("library");
    let conn = pool.get().unwrap();
    upsert_track(&conn, &sample_track("/m/a.mp3")).unwrap();
    upsert_track(&conn, &sample_track("/m/new.mp3")).unwrap();
    create_user(&conn, "me", "h", 1).unwrap();
    let dad = create_user(&conn, "dad", "h", 1).unwrap();

    let paths = ["/m/a.mp3".to_string(), "/m/unknown.mp3".to_string()];
    assert_eq!(add_to_library(&conn, dad.id, &paths).unwrap(), 1);
    assert_eq!(add_to_library(&conn, dad.id, &paths).unwrap(), 0);

    // A changed file is upserted in place and keeps its place in libraries.
    upsert_track(&conn, &sample_track("/m/a.mp3")).unwrap();
    assert!(is_in_library(&conn, dad.id, "/m/a.mp3").unwrap());

    // A moved one is copied over before its old row is pruned.
    copy_library_entries(&conn, "/m/a.mp3", "/m/new.mp3").unwrap();
    delete_track(&conn, "/m/a.mp3").unwrap();
    assert_eq!(
      load_library(&conn, dad.id).unwrap(),
      HashSet::from(["/m/new.mp3".to_string()])
    );
    let new = ["/m/new.mp3".to_string()];
    assert_eq!(remove_from_library(&conn, dad.id, &new).unwrap(), 1);
    assert!(!is_in_library(&conn, dad.id, "/m/new.mp3").unwrap());
  }

  #[test]
  fn sessions_expire_and_end_on_password_change() {
    let pool = temp_pool("sessions");
    let conn = pool.get().unwrap();
    let me = create_user(&conn, "me", "h", 1).unwrap();
    create_session(&conn, "one", me.id, 100, 0).unwrap();
    create_session(&conn, "two", me.id, 200, 0).unwrap();

    assert_eq!(session_user(&conn, "one", 100).unwrap(), Some(me.clone()));
    assert_eq!(session_user(&conn, "one", 101).unwrap(), None);
    assert_eq!(session_user(&conn, "other", 0).unwrap(), None);

    set_password(&conn, me.id, "new", Some("two")).unwrap();
    assert_eq!(session_user(&conn, "one", 0).unwrap(), None);
    assert!(session_user(&conn, "two", 0).unwrap().is_some());
    set_password(&conn, me.id, "newer", None).unwrap();
    assert_eq!(session_user(&conn, "two", 0).unwrap(), None);
    assert_eq!(find_user(&conn, "ME").unwrap().unwrap().1, "newer");
  }
}
